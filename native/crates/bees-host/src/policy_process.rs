//! Cross-platform, resident-process inference backend for REAL v26 weights.
//!
//! One fixed-size binary frame per entire native model batch. The child
//! process keeps the neural network resident on CPU or ROCm/CUDA. Only
//! observation and action buffers cross the process boundary; game/episode
//! state, RL reward ownership and HiveMind remain in the shared native host.
//! No fake actions, floating-point JSON or per-agent process invocation.
//!
//! A worker MUST complete a versioned v26 ABI handshake, honor every route's
//! model_slot and action mask, and return exactly the matching batch ID.
//! Any I/O/protocol error permanently invalidates this backend instance:
//! a timed-out or partial action stream is never consumed by another step.
//! The native inference layer independently validates every model action.

use std::ffi::OsStr;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::path::Path;
use std::time::{Duration, Instant};
use sha2::{Digest, Sha256};

use bees_gameplay::inference::{BEHAVIOR_STATS_PER_ROW, NativePolicyInference, NativePolicyRoute};
use bees_sim::policy::{CONTINUOUS_ACTIONS, DISCRETE_BRANCHES, OBSERVATION_FLOATS};
use bees_sim::policy_batch::{PolicyActionMask, PolicyAgentKey};
use bees_sim::policy::{validate_model_abi, PolicyAbiError};

const PROTOCOL_VERSION: u32 = 4;
const SAMPLER_SNAPSHOT_REQUEST: &[u8; 4] = b"BRNG";
const SAMPLER_SNAPSHOT_RESPONSE: &[u8; 4] = b"BRNS";
const SAMPLER_RESTORE_REQUEST: &[u8; 4] = b"BWNG";
const SAMPLER_RESTORE_RESPONSE: &[u8; 4] = b"BRNA";
const MAX_SAMPLER_CHECKPOINT_BYTES: usize = 1_048_576;
const MAX_MANIFEST_BYTES: usize = 1_048_576;
const CONTROL_RELOAD_MAGIC: &[u8; 4] = b"BMOD";
const CONTROL_RELOAD_ACK: &[u8; 4] = b"MACK";
const CONTROL_RELOAD_REJECTED: &[u8; 4] = b"MNOK";
const MAX_MANIFEST_PATH_BYTES: usize = 4096;
const MANIFEST_DIGEST_BYTES: usize = 32;
const REQUEST_MAGIC: &[u8; 4] = b"BINF";
/// Game and holdout inference do not consume raw PPO action samples or
/// log-probabilities. Preserve the exact model sampler/action validation,
/// but send only applied environment actions over the resident worker pipe.
const PLAY_REQUEST_MAGIC: &[u8; 4] = b"BPLY";
const RESPONSE_MAGIC: &[u8; 4] = b"BOUT";
const BEHAVIOR_RESPONSE_MAGIC: &[u8; 4] = b"BTRN";
const READY_MAGIC: &[u8; 4] = b"BHOK";
const PER_ROW_HEADER_BYTES: usize = 16;
const DISCRETE_ACTIONS: usize = DISCRETE_BRANCHES.len();

#[derive(Debug)]
pub enum PolicyProcessError {
    Io(io::Error),
    MissingPipe(&'static str),
    InvalidHandshake,
    ManifestMismatch,
    Abi(PolicyAbiError),
    InvalidBatch,
    WrongResponse,
    RequestSequenceExhausted,
    InvalidReloadPath,
    ReloadRejected,
    Unavailable,
}

impl From<io::Error> for PolicyProcessError {
    fn from(value: io::Error) -> Self { Self::Io(value) }
}

/// Measured time spent installing a new resident policy artifact. Reload
/// never runs in the physics hot loop; successful commits advance the
/// generation while rejected updates keep the previous weights in place.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct PolicyReloadMeasurements {
    pub attempts: u64,
    pub committed: u64,
    pub rejected: u64,
    pub failed: u64,
    pub total_wall_seconds: f64,
    pub last_wall_seconds: f64,
}

/// The child is allowed to read/write binary data only on stdin/stdout.
/// Send diagnostics to stderr. This backend holds both pipe handles for
/// its whole lifetime; no spawning or loading weights in a simulation tick.
pub struct ResidentPolicyProcess {
    child: Child,
    input: Option<BufWriter<ChildStdin>>,
    output: BufReader<ChildStdout>,
    sequence: u64,
    /// Monotonic process-local model generation. Capture with the run ID
    /// and manifest SHA to identify policy versions in learner trajectories.
    model_generation: u64,
    /// Hash of the exact manifest bytes accepted by the resident worker,
    /// not merely the operator-provided path to a potentially moving file.
    manifest_digest: [u8; MANIFEST_DIGEST_BYTES],
    unavailable: bool,
    // Reused model route/action-mask packet, 16 bytes per agent.
    row_headers: Vec<u8>,
    behavior_statistics: Vec<f32>,
    collect_behavior: bool,
    reload_measurements: PolicyReloadMeasurements,
}

/// Owns a freshly spawned child until its pipes have been transferred into
/// the resident backend. This closes the small pre-backend failure window:
/// `Child` alone does not terminate a process when dropped.
struct SpawnedChild(Option<Child>);

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

impl ResidentPolicyProcess {
    /// Supply a Command with script and model manifest arguments configured.
    /// The implementation forces binary pipes and inherited stderr.
    pub fn spawn(mut command: Command) -> Result<Self, PolicyProcessError> {
        command.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = SpawnedChild(Some(command.spawn()?));
        let running = child.0.as_mut().expect("spawned child is present");
        let input = running.stdin.take()
            .ok_or(PolicyProcessError::MissingPipe("stdin"))?;
        let output = running.stdout.take()
            .ok_or(PolicyProcessError::MissingPipe("stdout"))?;
        let mut backend = Self {
            child: child.0.take().expect("spawned child is present"),
            input: Some(BufWriter::new(input)),
            output: BufReader::new(output),
            sequence: 0,
            model_generation: 0,
            manifest_digest: [0_u8; MANIFEST_DIGEST_BYTES],
            unavailable: false,
            row_headers: Vec::new(),
            behavior_statistics: Vec::new(),
            collect_behavior: true,
            reload_measurements: PolicyReloadMeasurements::default(),
        };
        backend.read_handshake()?;
        Ok(backend)
    }

    pub fn python_worker(
        python: impl AsRef<OsStr>,
        script: impl AsRef<OsStr>,
        manifest: impl AsRef<OsStr>,
        collect_behavior: bool,
    ) -> Result<Self, PolicyProcessError> {
        // Bind the READY handshake to the exact manifest passed to this
        // process. A replaced file between launch and worker load must
        // fail before this backend can send any gameplay action.
        let mut expected = [0_u8; MANIFEST_DIGEST_BYTES];
        expected.copy_from_slice(&Sha256::digest(
            read_manifest_bytes(Path::new(manifest.as_ref()))?,
        ));
        let mut command = Command::new(python);
        command.arg(script).arg("--manifest").arg(manifest);
        let mut backend = Self::spawn(command)?;
        if backend.manifest_digest != expected {
            backend.unavailable = true;
            return Err(PolicyProcessError::ManifestMismatch);
        }
        backend.collect_behavior = collect_behavior;
        Ok(backend)
    }

    fn read_handshake(&mut self) -> Result<(), PolicyProcessError> {
        let mut header = [0_u8; 14];
        self.output.read_exact(&mut header)?;
        if &header[..4] != READY_MAGIC ||
            u32::from_le_bytes(header[4..8].try_into().unwrap())
                != PROTOCOL_VERSION
        {
            return Err(PolicyProcessError::InvalidHandshake);
        }
        let abi = u32::from_le_bytes(header[8..12].try_into().unwrap());
        let size = usize::from(u16::from_le_bytes(
            header[12..14].try_into().unwrap(),
        ));
        if size == 0 || size > 8192 {
            return Err(PolicyProcessError::InvalidHandshake);
        }
        let mut signature = vec![0_u8; size];
        self.output.read_exact(&mut signature)?;
        let signature = std::str::from_utf8(&signature)
            .map_err(|_| PolicyProcessError::InvalidHandshake)?;
        validate_model_abi(abi, signature).map_err(PolicyProcessError::Abi)?;
        self.output.read_exact(&mut self.manifest_digest)?;
        Ok(())
    }

    fn exchange(
        &mut self,
        routes: &[NativePolicyRoute],
        observations: &[f32],
        masks: &[PolicyActionMask],
        continuous: &mut [f32],
        discrete: &mut [u8],
    ) -> Result<(), PolicyProcessError> {
        let rows = routes.len();
        self.behavior_statistics.clear();
        let rows32 = u32::try_from(rows)
            .map_err(|_| PolicyProcessError::InvalidBatch)?;
        if observations.len() != rows.checked_mul(OBSERVATION_FLOATS)
                .ok_or(PolicyProcessError::InvalidBatch)? ||
            masks.len() != rows ||
            continuous.len() != rows.checked_mul(CONTINUOUS_ACTIONS)
                .ok_or(PolicyProcessError::InvalidBatch)? ||
            discrete.len() != rows.checked_mul(DISCRETE_ACTIONS)
                .ok_or(PolicyProcessError::InvalidBatch)?
        {
            return Err(PolicyProcessError::InvalidBatch);
        }
        if rows == 0 {
            return Ok(());
        }
        // Reserve the expected behavior payload length before beginning a
        // binary exchange. All InvalidBatch exits must precede pipe writes.
        let behavior_count = rows.checked_mul(BEHAVIOR_STATS_PER_ROW)
            .ok_or(PolicyProcessError::InvalidBatch)?;
        let seq = self.sequence.checked_add(1)
            .ok_or(PolicyProcessError::RequestSequenceExhausted)?;
        // Validate and stage the entire route/mask frame before touching
        // the resident worker's pipe. Previously the request header was
        // written first; a later invalid mask stranded Python waiting for
        // an observation payload and poisoned every subsequent forward.
        // This retains the original single mask pass and binary ABI.
        let input = self.input.as_mut().ok_or(PolicyProcessError::Unavailable)?;
        // One contiguous 16-byte route/mask header per agent. No per-row
        // write calls or heap allocation after the maximum batch grows.
        let header_bytes = rows.checked_mul(PER_ROW_HEADER_BYTES)
            .ok_or(PolicyProcessError::InvalidBatch)?;
        self.row_headers.resize(header_bytes, 0);
        for (index, (route, mask)) in routes.iter().zip(masks).enumerate() {
            if !mask.valid() {
                return Err(PolicyProcessError::InvalidBatch);
            }
            let header = &mut self.row_headers[
                index * PER_ROW_HEADER_BYTES..(index + 1) * PER_ROW_HEADER_BYTES
            ];
            header[..4].copy_from_slice(&route.model_slot.to_le_bytes());
            header[4] = route.team_id;
            for (output, &enabled) in header[5..10].iter_mut().zip(mask.fire.iter()) {
                *output = u8::from(enabled);
            }
            for (output, &enabled) in header[10..15].iter_mut().zip(mask.special.iter()) {
                *output = u8::from(enabled);
            }
            header[15] = 0;
        }
        self.sequence = seq;
        input.write_all(if self.collect_behavior {
            REQUEST_MAGIC
        } else {
            PLAY_REQUEST_MAGIC
        })?;
        input.write_all(&PROTOCOL_VERSION.to_le_bytes())?;
        input.write_all(&seq.to_le_bytes())?;
        input.write_all(&rows32.to_le_bytes())?;
        input.write_all(&self.row_headers)?;
        write_floats(input, observations)?;
        input.flush()?;

        let mut response = [0_u8; 20];
        self.output.read_exact(&mut response)?;
        let has_behavior = &response[0..4] == BEHAVIOR_RESPONSE_MAGIC;
        if (!has_behavior && &response[0..4] != RESPONSE_MAGIC) ||
            (self.collect_behavior != has_behavior) ||
            u32::from_le_bytes(response[4..8].try_into().unwrap())
                != PROTOCOL_VERSION ||
            u64::from_le_bytes(response[8..16].try_into().unwrap()) != seq ||
            u32::from_le_bytes(response[16..20].try_into().unwrap()) != rows32
        {
            return Err(PolicyProcessError::WrongResponse);
        }
        read_floats(&mut self.output, continuous)?;
        self.output.read_exact(discrete)?;
        if has_behavior {
            self.behavior_statistics.resize(behavior_count, 0.0);
            read_floats(&mut self.output, &mut self.behavior_statistics)?;
        }
        Ok(())
    }

    /// Swap genuine model artifacts without restarting the shared
    /// simulation or poisoning previously loaded weights on a normal
    /// validation rejection. The worker verifies all artifacts and the
    /// exact v26 signature, and requires identical policy slot IDs.
    ///
    /// &mut self guarantees this transaction cannot interleave with a
    /// batch forward. Rejected model updates preserve the old generation;
    /// malformed/partial wire exchanges permanently invalidate the stream.
    pub fn reload_measurements(&self) -> PolicyReloadMeasurements {
        self.reload_measurements
    }

    pub fn reload_manifest(&mut self, manifest: &Path)
        -> Result<u64, PolicyProcessError>
    {
        let started = Instant::now();
        let result = self.reload_manifest_inner(manifest);
        let metrics = &mut self.reload_measurements;
        metrics.attempts = metrics.attempts.saturating_add(1);
        match &result {
            Ok(_) => metrics.committed = metrics.committed.saturating_add(1),
            Err(PolicyProcessError::ReloadRejected |
                PolicyProcessError::InvalidReloadPath |
                PolicyProcessError::InvalidBatch) =>
                metrics.rejected = metrics.rejected.saturating_add(1),
            Err(_) => metrics.failed = metrics.failed.saturating_add(1),
        }
        metrics.last_wall_seconds = started.elapsed().as_secs_f64();
        metrics.total_wall_seconds += metrics.last_wall_seconds;
        result
    }

    fn reload_manifest_inner(&mut self, manifest: &Path)
        -> Result<u64, PolicyProcessError>
    {
        if self.unavailable {
            return Err(PolicyProcessError::Unavailable);
        }
        let path = manifest.canonicalize()
            .map_err(PolicyProcessError::Io)?;
        let bytes = path.to_str()
            .ok_or(PolicyProcessError::InvalidReloadPath)?.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_MANIFEST_PATH_BYTES {
            return Err(PolicyProcessError::InvalidReloadPath);
        }
        // The worker verifies this digest against the bytes it loads
        // before reading any model artifacts. A replaced schedule path
        // cannot silently activate a different checkpoint.
        let manifest_bytes = read_manifest_bytes(&path)?;
        let mut expected_digest = [0_u8; MANIFEST_DIGEST_BYTES];
        expected_digest.copy_from_slice(&Sha256::digest(&manifest_bytes));
        let seq = self.sequence.checked_add(1)
            .ok_or(PolicyProcessError::RequestSequenceExhausted)?;
        let next_generation = self.model_generation.checked_add(1)
            .ok_or(PolicyProcessError::RequestSequenceExhausted)?;
        let exchanged = (|| -> Result<bool, PolicyProcessError> {
            let input = self.input.as_mut().ok_or(PolicyProcessError::Unavailable)?;
            input.write_all(CONTROL_RELOAD_MAGIC)?;
            input.write_all(&PROTOCOL_VERSION.to_le_bytes())?;
            input.write_all(&seq.to_le_bytes())?;
            input.write_all(&((bytes.len() + MANIFEST_DIGEST_BYTES) as u32).to_le_bytes())?;
            input.write_all(&expected_digest)?;
            input.write_all(bytes)?;
            input.flush()?;
            let mut response = [0_u8; 20];
            self.output.read_exact(&mut response)?;
            if u32::from_le_bytes(response[4..8].try_into().unwrap()) !=
                    PROTOCOL_VERSION ||
                u64::from_le_bytes(response[8..16].try_into().unwrap()) != seq
            {
                return Err(PolicyProcessError::WrongResponse);
            }
            let status = &response[..4];
            let count = u32::from_le_bytes(response[16..20].try_into().unwrap());
            if status == CONTROL_RELOAD_ACK && count > 0 {
                let mut confirmed = [0_u8; MANIFEST_DIGEST_BYTES];
                self.output.read_exact(&mut confirmed)?;
                if confirmed != expected_digest {
                    return Err(PolicyProcessError::WrongResponse);
                }
                Ok(true)
            } else if status == CONTROL_RELOAD_REJECTED && count == 0 {
                Ok(false)
            } else {
                Err(PolicyProcessError::WrongResponse)
            }
        })();
        self.sequence = seq;
        match exchanged {
            Ok(true) => {
                self.model_generation = next_generation;
                self.manifest_digest = expected_digest;
                Ok(next_generation)
            }
            Ok(false) => Err(PolicyProcessError::ReloadRejected),
            Err(error) => {
                self.unavailable = true;
                Err(error)
            }
        }
    }

    /// Read exact Python, NumPy and PyTorch sampler state between completed
    /// model batches. Checkpointing is infrequent and never touches the
    /// per-agent forward hot path.
    pub fn sampler_checkpoint(&mut self) -> Result<Vec<u8>, PolicyProcessError> {
        if self.unavailable {
            return Err(PolicyProcessError::Unavailable);
        }
        let seq = self.sequence.checked_add(1)
            .ok_or(PolicyProcessError::RequestSequenceExhausted)?;
        let result = (|| -> Result<Vec<u8>, PolicyProcessError> {
            let input = self.input.as_mut().ok_or(PolicyProcessError::Unavailable)?;
            input.write_all(SAMPLER_SNAPSHOT_REQUEST)?;
            input.write_all(&PROTOCOL_VERSION.to_le_bytes())?;
            input.write_all(&seq.to_le_bytes())?;
            input.write_all(&0_u32.to_le_bytes())?;
            input.flush()?;
            let mut response = [0_u8; 20];
            self.output.read_exact(&mut response)?;
            let length = u32::from_le_bytes(response[16..20].try_into().unwrap()) as usize;
            if &response[..4] != SAMPLER_SNAPSHOT_RESPONSE ||
                u32::from_le_bytes(response[4..8].try_into().unwrap()) != PROTOCOL_VERSION ||
                u64::from_le_bytes(response[8..16].try_into().unwrap()) != seq ||
                length == 0 || length > MAX_SAMPLER_CHECKPOINT_BYTES
            {
                return Err(PolicyProcessError::WrongResponse);
            }
            let mut snapshot = vec![0_u8; length];
            self.output.read_exact(&mut snapshot)?;
            Ok(snapshot)
        })();
        self.sequence = seq;
        if result.is_err() {
            self.unavailable = true;
        }
        result
    }

    /// Restore the worker RNG before any resumed model forward. A rejected
    /// or partial restore poisons this process: no uncheckpointed actions
    /// can be applied to the recovered physical world.
    pub fn restore_sampler_checkpoint(
        &mut self, snapshot: &[u8],
    ) -> Result<(), PolicyProcessError> {
        if self.unavailable {
            return Err(PolicyProcessError::Unavailable);
        }
        if snapshot.is_empty() || snapshot.len() > MAX_SAMPLER_CHECKPOINT_BYTES {
            return Err(PolicyProcessError::InvalidBatch);
        }
        let seq = self.sequence.checked_add(1)
            .ok_or(PolicyProcessError::RequestSequenceExhausted)?;
        let result = (|| -> Result<(), PolicyProcessError> {
            let input = self.input.as_mut().ok_or(PolicyProcessError::Unavailable)?;
            input.write_all(SAMPLER_RESTORE_REQUEST)?;
            input.write_all(&PROTOCOL_VERSION.to_le_bytes())?;
            input.write_all(&seq.to_le_bytes())?;
            input.write_all(&(snapshot.len() as u32).to_le_bytes())?;
            input.write_all(snapshot)?;
            input.flush()?;
            let mut response = [0_u8; 20];
            self.output.read_exact(&mut response)?;
            if &response[..4] != SAMPLER_RESTORE_RESPONSE ||
                u32::from_le_bytes(response[4..8].try_into().unwrap()) != PROTOCOL_VERSION ||
                u64::from_le_bytes(response[8..16].try_into().unwrap()) != seq ||
                u32::from_le_bytes(response[16..20].try_into().unwrap()) != 0
            {
                return Err(PolicyProcessError::WrongResponse);
            }
            Ok(())
        })();
        self.sequence = seq;
        if result.is_err() {
            self.unavailable = true;
        }
        result
    }

    /// After launching a new worker with the checkpoint's exact resident
    /// model manifest, rebind the historical generation before the first
    /// resumed inference batch. The host verifies the model digest and
    /// sampling stream independently before committing any Level state.
    pub fn bind_recovered_generation(
        &mut self, generation: u64,
    ) -> Result<(), PolicyProcessError> {
        if self.unavailable || self.sequence != 0 || self.model_generation != 0 {
            return Err(PolicyProcessError::Unavailable);
        }
        self.model_generation = generation;
        Ok(())
    }

    pub fn model_generation(&self) -> u64 { self.model_generation }

    pub fn model_manifest_sha256(&self) -> String {
        let mut hex = String::with_capacity(MANIFEST_DIGEST_BYTES * 2);
        for byte in self.manifest_digest {
            hex.push_str(&format!("{byte:02x}"));
        }
        hex
    }

    pub fn is_available(&self) -> bool { !self.unavailable }

    /// On a completed frame boundary, EOF lets the resident Python worker
    /// emit its final counters and exit. No additional wire request or
    /// simulation step is necessary. Never wait indefinitely for backend
    /// interpreter/driver teardown; Drop still kills an unresponsive child.
    pub fn finish(mut self, timeout: Duration) -> bool {
        if self.unavailable { return false; }
        drop(self.input.take());
        let started = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if started.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(10));
                },
                _ => return false,
            }
        }
    }
}

fn read_manifest_bytes(path: &Path) -> Result<Vec<u8>, PolicyProcessError> {
    let mut reader = std::fs::File::open(path)?
        .take((MAX_MANIFEST_BYTES + 1) as u64);
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(PolicyProcessError::InvalidReloadPath);
    }
    Ok(bytes)
}

impl NativePolicyInference for ResidentPolicyProcess {
    type Error = PolicyProcessError;

    fn behavior_statistics(&self) -> &[f32] {
        &self.behavior_statistics
    }

    fn model_generation(&self) -> u64 { self.model_generation }

    fn checkpoint_model_digest(&self) -> Option<[u8; 32]> {
        (!self.unavailable && self.manifest_digest != [0_u8; 32])
            .then_some(self.manifest_digest)
    }

    fn checkpoint_sampling_state(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        self.sampler_checkpoint().map(Some)
    }

    fn restore_sampling_state(&mut self, saved: &[u8]) -> Result<bool, Self::Error> {
        self.restore_sampler_checkpoint(saved)?;
        Ok(true)
    }

    fn forward(
        &mut self,
        keys: &[PolicyAgentKey],
        routes: &[NativePolicyRoute],
        observations: &[f32],
        action_masks: &[PolicyActionMask],
        continuous: &mut [f32],
        discrete: &mut [u8],
    ) -> Result<(), Self::Error> {
        if self.unavailable {
            return Err(PolicyProcessError::Unavailable);
        }
        if keys.len() != routes.len() {
            return Err(PolicyProcessError::InvalidBatch);
        }
        // A malformed response or partial write poisons the stream.
        // Recreate the backend and model session; do not retry the tick.
        match self.exchange(
            routes, observations, action_masks, continuous, discrete,
        ) {
            Ok(()) => Ok(()),
            // Shape/mask errors are rejected before the first byte is sent.
            // The worker remains synchronized and its loaded weights valid.
            Err(error @ PolicyProcessError::InvalidBatch) => Err(error),
            Err(error) => {
                self.unavailable = true;
                Err(error)
            }
        }
    }
}

impl Drop for ResidentPolicyProcess {
    fn drop(&mut self) {
        // The subprocess may be blocked on a partial frame or accelerator.
        // Do not leave orphaned policy workers when the game shuts down.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// Little-endian x86-64/ARM64 has a zero-copy, aligned slice view. Big
// endian hosts transcode floats rather than quietly corrupting a model.
pub(crate) fn write_floats<W: Write>(writer: &mut W, values: &[f32])
    -> io::Result<()>
{
    #[cfg(target_endian = "little")]
    {
        writer.write_all(bytemuck::cast_slice(values))
    }
    #[cfg(target_endian = "big")]
    {
        for value in values {
            writer.write_all(&value.to_le_bytes())?;
        }
        Ok(())
    }
}

pub(crate) fn read_floats<R: Read>(reader: &mut R, values: &mut [f32])
    -> io::Result<()>
{
    #[cfg(target_endian = "little")]
    {
        reader.read_exact(bytemuck::cast_slice_mut(values))
    }
    #[cfg(target_endian = "big")]
    {
        let mut bytes = [0_u8; 4];
        for value in values {
            reader.read_exact(&mut bytes)?;
            *value = f32::from_le_bytes(bytes);
        }
        Ok(())
    }
}
