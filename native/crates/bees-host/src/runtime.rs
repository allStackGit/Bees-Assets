//! One executable lifecycle for a rendered native Level or headless worker.
//! Both run the SAME simulation, batched policy model, HiveMind correlation
//! session and durable notification sink. No placeholder actions, alternate
//! physics, or shadow command queues live here.

use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;
use bees_gameplay::inference::NativePolicyInference;
use bees_gameplay::level_host::{
    NativeHiveMindFrameDelivery, NativeLevelActivationContext,
    NativeLevelBatchDriver, NativeLevelDriverError, NativeLevelDriverResetError,
    NativeLevelNotificationSink, NativeLevelObservationContext,
    NativeLevelRoutingError, NativeLevelStopDelivery, NativeLevelStopError,
    NativeLevelStopKind, NativeLevelWindowCounts, NativeLevelWindowError,
    NativeRuntimeStatus,
};
use bees_gameplay::level_rules::{
    NativeLevelCommandContext, NativeLevelRewardMetadata, NativeLevelRules, NativeLevelState,
    NativeLevelWorldRecoveryCheckpoint, NativeLevelRecoveryError,
    checkpoint_native_level_world,
};
use bees_gameplay::level_host::NativeLevelDriverRecoveryCheckpoint;
use sha2::{Digest, Sha256};
use bees_gameplay::squads::SquadRosterError;
use bees_gameplay::squad_targeting::{NativeSourceTargetingBatch, NativeTargetingSourceError};
use bees_hivemind::outcomes::OutcomeBatch;
use bees_hivemind::protocol::{
    GetStrategyRequest, GetTargetingRequest, StoreCommandsRequest,
};
use bees_hivemind::session::{SquadLifetime, TargetingReceipt};
use bees_sim::simulation::{RandomStream, Simulation, World};
use bees_sim::telemetry::Measurements;
use crate::checkpoint_file::{CheckpointFileError, NativeHostCheckpointFile};
use crate::durable_connection::{DurableConnectionError, DurableHiveMindConnection};
use crate::status::{NativeHostStatusInterval, NativeStatusSampler};
use crate::presentation::NativeRenderWorldView;
use bees_gameplay::player_inputs::{NativeLevelPlayerContext, NativePlayerMove,
    NativePlayerMovePlan, NativePlayerInputError, NativePlayerAuthority,
    NativePlayerSquadMoves, NativePlayerMoveCounts};

#[derive(Debug)]
pub enum HostPlayerInputError {
    Gameplay(NativePlayerInputError),
    Connection(DurableConnectionError),
    Driver(NativeLevelDriverError),
}

impl From<NativePlayerInputError> for HostPlayerInputError {
    fn from(error: NativePlayerInputError) -> Self {
        Self::Gameplay(error)
    }
}

/// Typed result of one authoritative player-input dispatch. The client,
/// offline replay, and a future authenticated network owner can all use
/// the same host entry point without duplicating gameplay routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativePlayerInputOutcome {
    Move(NativePlayerMoveCounts),
    Support(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    Fire(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    HeldFire(&'static str),
    CeaseFire(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    Special(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    MatchSpeed(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    Shooting(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    LockOn(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    Chase(bees_gameplay::player_inputs::NativePlayerCommandCounts),
    Select(usize),
    PlutoFleetPractice,
    PlutoPushbackCombatReady,
    RetreatActivated,
    Surrender,
}

#[derive(Debug)]
pub enum HostInitError {
    Driver(NativeLevelDriverError),
    Status(NativeLevelRoutingError),
}

#[derive(Debug)]
pub enum HostWindowError<Source, Model, Sink> {
    Connection(DurableConnectionError),
    Window(NativeLevelWindowError<Source, Model, Sink>),
    WindowAndConnection {
        window: NativeLevelWindowError<Source, Model, Sink>,
        connection: DurableConnectionError,
    },
}

#[derive(Debug)]
pub enum HostStopError<E> {
    Connection(DurableConnectionError),
    Stop(NativeLevelStopError<E>),
    StopAndConnection { stop: NativeLevelStopError<E>, connection: DurableConnectionError },
}

#[derive(Debug)]
pub enum HostRegistrationError {
    Simulation(&'static str),
    Driver(NativeLevelDriverError),
}

#[derive(Debug)]
pub enum HostResetError {
    Connection(DurableConnectionError),
    Reset(NativeLevelDriverResetError),
}

/// Every recognized non-setup frame has already reached the authoritative
/// Level/connection. Targeting and ban application still return to their
/// gameplay owner; automatic stale-reservation discard is already durable.
#[derive(Debug)]
pub enum NativeHostSocketEvent {
    SetupAccepted { request_hash: i64, server_game_id: i64 },
    ServerFrame {
        request_hash: i64,
        delivery: Option<NativeHiveMindFrameDelivery>,
        /// Recognized replies are already routed. Other authenticated
        /// features retain their exact bytes for the caller's real owner.
        unhandled_frame: Option<Vec<u8>>,
        /// Original authenticated server bytes, retained for the same
        /// authoritative input recorder used by native battle playback.
        raw_frame: Vec<u8>,
    },
}

#[derive(Debug)]
pub enum HostNetworkError {
    Connection(DurableConnectionError),
    Transport {
        error: crate::socket_worker::NativeSocketWorkerError,
        unresolved_requests: Vec<i64>,
        retirement_error: Option<DurableConnectionError>,
    },
}

/// Source Hive Mind's 0.25s queue-timer handoff. Counters are aggregated
/// only on timer pulses, not during per-ship physics or inference steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeSourceCommandPulse {
    pub eligible: usize,
    pub issued: usize,
    pub out_of_bounds: usize,
    pub home_moves: usize,
    pub home_unreachable: usize,
    pub unauthored_minions: usize,
    /// Rebuild each side's live ship-type mask once per due World/side.
    pub enemy_type_scans: usize,
    pub enemy_type_scan_reuses: usize,
}

#[derive(Debug)]
pub enum HostSourceCommandError {
    MissingStageAuthorization { index: usize },
    MissingSquadAuthorization(SquadLifetime),
    InvalidSquadSide(SquadLifetime),
    Geometry {
        owner: SquadLifetime,
        error: bees_sim::combat_world::CombatWorldError,
    },
    SourceOrder {
        owner: SquadLifetime,
        error: bees_gameplay::commands::GameCommandError,
    },
    TargetingSource { owner: SquadLifetime, error: NativeTargetingSourceError },
    Connection(DurableConnectionError),
    Driver(NativeLevelRoutingError),
    DriverFailure(bees_gameplay::level_host::NativeLevelDriverError),
}

/// A native Level's authored source metadata must be recovered with its
/// physical World. A missing implementation cannot silently substitute
/// initial FleetShip credit, player authority, exploration or policy agents.
/// Prepared restoration must be side-effect-free until commit.
pub trait NativeHostRecoverableMetadata {
    type Prepared;
    fn recovery_metadata_checkpoint(&self) -> Result<serde_json::Value, &'static str>;
    fn prepare_metadata_recovery(
        &self, snapshot: serde_json::Value,
    ) -> Result<Self::Prepared, &'static str>;
    fn validate_staged_level(
        &self,
        prepared: &Self::Prepared,
        level: &bees_gameplay::level_rules::NativeLevelRecoveryPrepared,
    ) -> Result<(), &'static str>;
    fn commit_metadata_recovery(&mut self, prepared: Self::Prepared);
}

/// A journal must be recovered together with its exact Level outbox cursor;
/// replaying accepted notifications into a fresh sink duplicates outcomes.
pub trait NativeHostRecoverableNotifications: NativeLevelNotificationSink {
    fn recovery_notifications_checkpoint(&mut self) -> Result<serde_json::Value, String>;
    fn validate_notifications_recovery(
        &self, saved: &serde_json::Value,
    ) -> Result<(), String>;
}

/// Only the identity and allocation count of authenticated HiveMind Level
/// setup may advance beyond a committed World. Every other change to the
/// canonical connection ledger still prevents recovery of that World.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeConnectionSetupRecovery {
    ledger_sha256: [u8; 32],
    allocator_prefix: u32,
    allocator_counter: u32,
    setup_attempts: u64,
    run_identity: Option<String>,
    game_id: Option<i64>,
}

/// Hash the one canonical connection checkpoint. The reduced fingerprint is
/// solely a proof that StoreCommands, journal progress and reconciliation
/// are unchanged; it does not replace or duplicate their durable ownership.
fn connection_recovery_identity(
    connection: &DurableHiveMindConnection,
) -> Result<([u8; 32], NativeConnectionSetupRecovery), HostRecoveryError> {
    let (prefix, counter, attempts, run_identity, game_id) =
        connection.connection().setup_checkpoint_position();
    let mut canonical = serde_json::to_value(connection.connection().checkpoint())
        .map_err(HostRecoveryError::ConnectionEncoding)?;
    let exact = <[u8; 32]>::from(Sha256::digest(
        serde_json::to_vec(&canonical)
            .map_err(HostRecoveryError::ConnectionEncoding)?,
    ));
    let fields = canonical.as_object_mut()
        .ok_or(HostRecoveryError::ConnectionChanged)?;
    fields.remove("hashes");
    fields.remove("setup_binding");
    fields.remove("setup_attempts");
    let ledger_sha256 = Sha256::digest(
        serde_json::to_vec(&canonical)
            .map_err(HostRecoveryError::ConnectionEncoding)?,
    ).into();
    Ok((exact, NativeConnectionSetupRecovery {
        ledger_sha256, allocator_prefix: prefix, allocator_counter: counter,
        setup_attempts: attempts, run_identity: run_identity.map(str::to_owned),
        game_id,
    }))
}

/// One durable host-owned fixed-step checkpoint spanning every registered
/// authoritative native Level and the real model/connection identities.
/// A separate socket writer persists the exact connection journal; the
/// digest binds it to this checkpoint without duplicating request storage.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeHostRecoveryCheckpoint {
    schema_version: u32,
    worlds: Vec<NativeLevelWorldRecoveryCheckpoint>,
    metadata: Vec<serde_json::Value>,
    driver: NativeLevelDriverRecoveryCheckpoint,
    simulation_measurements: Measurements,
    model_generation: u64,
    model_sha256: [u8; 32],
    /// Exact resident policy RNG state, not just a weight/manifest hash.
    /// Empty only for an explicitly model-free inference backend.
    sampling_state: Vec<u8>,
    connection_sha256: [u8; 32],
    // Optional for checkpoint compatibility. A new checkpoint records only
    // enough evidence to distinguish setup-only Hash advances from changed
    // gameplay/StoreCommands/journal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection_setup_recovery: Option<NativeConnectionSetupRecovery>,
    notifications: serde_json::Value,
    /// Authoritative launcher-owned round/allocator/campaign progress.
    /// The host does not interpret the concrete owner's schema.
    launcher: serde_json::Value,
}

impl NativeHostRecoveryCheckpoint {
    pub fn notifications(&self) -> &serde_json::Value { &self.notifications }
    pub fn launcher(&self) -> &serde_json::Value { &self.launcher }

    /// Authorize rewinding post-checkpoint diagnostic bytes only when the
    /// independently write-ahead persisted network ledger has NOT changed.
    /// An acknowledged outcome or transmitted new request changes this
    /// digest and forbids silently abandoning its associated game actions.
    pub fn validate_connection_for_recovery(
        &self, connection: &DurableHiveMindConnection,
    ) -> Result<bool, HostRecoveryError> {
        if !connection.is_available() ||
            connection.connection().pending_request_count() != 0
        {
            return Err(HostRecoveryError::Unavailable);
        }
        let (exact, current) = connection_recovery_identity(connection)?;
        if exact == self.connection_sha256 {
            return Ok(false);
        }
        let saved = self.connection_setup_recovery.as_ref()
            .ok_or(HostRecoveryError::ConnectionChanged)?;
        // The round-zero checkpoint may precede the FIRST setup request.
        // Identify that original run using its immutable launcher cursor:
        // a previous unrelated Game bound to this connection is never
        // mistaken for the World that owns this checkpoint.
        let run_id = self.launcher.get("run_id").and_then(serde_json::Value::as_str);
        let config_sha = self.launcher.get("config_sha256")
            .and_then(serde_json::Value::as_str);
        let expected = run_id.zip(config_sha)
            .map(|(run, digest)| format!("{run}:{digest}"));
        let same_original_run = expected.as_deref() == current.run_identity.as_deref();
        // A setup-only advance can allocate new Hashes, or can acknowledge
        // an already-pending setup without consuming another Hash. The
        // authoritative allocator's entire advance must still equal exactly
        // the count of durable setup reservations; no unrelated request
        // or StoreCommands/journal change can be ignored here.
        let hash_advance = current.allocator_counter
            .checked_sub(saved.allocator_counter).map(u64::from);
        let setup_advance = current.setup_attempts
            .checked_sub(saved.setup_attempts);
        let same_game = saved.game_id.is_none() ||
            saved.game_id == current.game_id &&
            saved.run_identity == current.run_identity;
        let matching_binding = saved.run_identity == current.run_identity ||
            saved.run_identity.is_none() && saved.game_id.is_none();
        if !same_original_run || !matching_binding || !same_game ||
            current.ledger_sha256 != saved.ledger_sha256 ||
            current.allocator_prefix != saved.allocator_prefix ||
            current.game_id.is_none() ||
            hash_advance.is_none() || hash_advance != setup_advance
        {
            return Err(HostRecoveryError::ConnectionChanged);
        }
        Ok(true)
    }

    pub fn with_launcher(mut self, launcher: serde_json::Value) -> Self {
        self.launcher = launcher;
        self
    }
}

#[derive(Debug)]
pub enum HostRecoveryError {
    Unavailable,
    ModelIdentityUnavailable,
    ModelSamplingUnavailable,
    ModelChanged,
    ConnectionChanged,
    ConnectionEncoding(serde_json::Error),
    Notifications(String),
    File(CheckpointFileError),
    MissingCheckpoint,
    Metadata { index: usize, error: &'static str },
    WorldCountMismatch,
    SimulationMeasurements(&'static str),
    World { index: usize, error: &'static str },
    Level { index: usize, error: NativeLevelRecoveryError },
    Driver(NativeLevelDriverError),
}

/// Accepts actual authored Level metadata and a loaded, real inference
/// backend. Its one notification sink must commit accepted notifications
/// durably before returning Ok to the shared Level driver.
pub struct NativeHostRuntime<M, A, B, S>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    simulation: Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    driver: NativeLevelBatchDriver,
    model: B,
    connection: DurableHiveMindConnection,
    sink: S,
    sampler: NativeStatusSampler,
    fleet_careers: Option<crate::fleet_inventory::NativeFleetStandings>,
    source_targeting_scratch: SourceTargetingPulseScratch,
}

/// Reused at the source's quarter-second command pulse. A live host keeps
/// the high-water capacity across pulses instead of allocating per World,
/// request group, and return-home formation every timer beat.
#[derive(Default)]
struct SourceTargetingPulseScratch {
    issue: Vec<(usize, SquadLifetime, u64)>,
    home: Vec<(usize, SquadLifetime)>,
    staged: Vec<(SquadLifetime, u64, bees_gameplay::squad_targeting::NativeTargetingRequestInputs)>,
    home_members: Vec<bees_sim::squad_movement::SquadFormationMember>,
}

/// Unity's no-opponent GetStrategy request does not offer combat tactics.
/// Keep this rule shared by the canonical targeting continuation and the
/// lower-level request entry point so neither can leak impossible strategies.
fn add_no_enemy_strategy_bans(has_enemy: bool, bans: Vec<String>) -> Vec<String> {
    if has_enemy { return bans; }
    use bees_hivemind::dispatch::LocalCommandKind as Kind;
    bees_gameplay::squad_composition::banned_strategy_names(
        &[Kind::Aggressive, Kind::Retreat, Kind::CircleSquad,
            Kind::RightSwipe, Kind::LeftSwipe, Kind::InAndOut,
            Kind::FullRetreat, Kind::Hold],
        bans,
    )
}

/// Hot policy changes are separate from PPO hyperparameter changes. A
/// successful resident worker reload advances model generation and the
/// SHA-256 identity used by the same replay/recovery and action journals.
/// Failure to checkpoint the new identity is a recovery failure, not a
/// successful durable model update.
#[derive(Debug)]
pub enum HostPolicyReloadError {
    Model(crate::policy_process::PolicyProcessError),
    Checkpoint(HostRecoveryError),
}

impl<M, A, S> NativeHostRuntime<M, A, crate::policy_process::ResidentPolicyProcess, S>
where
    M: NativeLevelRewardMetadata + NativeLevelActivationContext +
        NativeLevelObservationContext + NativeHostRecoverableMetadata,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    S: NativeLevelNotificationSink + NativeHostRecoverableNotifications,
{
    /// Switch to an independently optimized real model between completed
    /// native game/rollout windows, then commit the new model digest,
    /// generation, sampler, World and notification ownership together.
    /// Nothing in the canonical physics, active squad commands, reward
    /// semantics or per-episode policy schedule is reset by this handoff.
    /// Callers must treat a checkpoint error as failed durable update:
    /// do not advance another window before persistence is reconciled.
    pub fn reload_policy_and_checkpoint(
        &mut self,
        manifest: &std::path::Path,
        checkpoint_file: &NativeHostCheckpointFile,
    ) -> Result<u64, HostPolicyReloadError> {
        let generation = self.model.reload_manifest(manifest)
            .map_err(HostPolicyReloadError::Model)?;
        self.persist_recovery_checkpoint(checkpoint_file)
            .map_err(HostPolicyReloadError::Checkpoint)?;
        Ok(generation)
    }

    /// Source measurements from the resident process, including rejected
    /// artifact updates and actual wall time. Sampling this value performs
    /// no model I/O and does not touch any training or simulation batch.
    pub fn policy_reload_measurements(
        &self,
    ) -> crate::policy_process::PolicyReloadMeasurements {
        self.model.reload_measurements()
    }
}

impl<M, A, B, S> NativeHostRuntime<M, A, B, S>
where
    M: NativeLevelRewardMetadata + NativeLevelActivationContext +
       NativeLevelObservationContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    B: NativePolicyInference,
    S: NativeLevelNotificationSink,
{
    /// Build once after registering all initial Level worlds with Simulation.
    /// The driver seeds per-episode model identity from each world RNG.
    pub fn new(
        mut simulation: Simulation<NativeLevelState<M, A>, NativeLevelRules>,
        model: B,
        connection: DurableHiveMindConnection,
        sink: S,
    ) -> Result<Self, HostInitError> {
        let driver = NativeLevelBatchDriver::from_simulation(&mut simulation)
            .map_err(HostInitError::Driver)?;
        let baseline = driver.runtime_status(&simulation, connection.connection())
            .map_err(HostInitError::Status)?;
        Ok(Self {
            simulation, driver, model, connection, sink,
            sampler: NativeStatusSampler::new(baseline),
            fleet_careers: None,
            source_targeting_scratch: SourceTargetingPulseScratch::default(),
        })
    }

    /// Store all registered worlds at one completed host boundary. The
    /// HiveMind socket ledger remains independently write-ahead persisted.
    pub fn persist_recovery_checkpoint(
        &mut self, checkpoint_file: &NativeHostCheckpointFile,
    ) -> Result<(), HostRecoveryError>
    where
        M: NativeHostRecoverableMetadata,
        S: NativeHostRecoverableNotifications,
    {
        let snapshot = self.recovery_checkpoint()?;
        checkpoint_file.persist(&snapshot).map_err(HostRecoveryError::File)
    }

    pub fn persist_recovery_checkpoint_with_launcher(
        &mut self, checkpoint_file: &NativeHostCheckpointFile,
        launcher: serde_json::Value,
    ) -> Result<(), HostRecoveryError>
    where
        M: NativeHostRecoverableMetadata,
        S: NativeHostRecoverableNotifications,
    {
        let snapshot = self.recovery_checkpoint()?.with_launcher(launcher);
        checkpoint_file.persist(&snapshot).map_err(HostRecoveryError::File)
    }

    /// Resume only from a committed cohort file. Missing or malformed
    /// data is fatal for recovery, never interpreted as a fresh episode.
    pub fn restore_recovery_file(
        &mut self, checkpoint_file: &NativeHostCheckpointFile,
    ) -> Result<(), HostRecoveryError>
    where
        M: NativeHostRecoverableMetadata,
        S: NativeHostRecoverableNotifications,
    {
        let saved = checkpoint_file.load().map_err(HostRecoveryError::File)?
            .ok_or(HostRecoveryError::MissingCheckpoint)?;
        self.restore_recovery_checkpoint(saved)
    }

    /// Capture every live World and its one native inference driver at a
    /// synchronous host boundary. Do not snapshot in-flight, uncorrelated
    /// strategy/targeting requests: the connection cannot revive them.
    pub fn recovery_checkpoint(&mut self) -> Result<NativeHostRecoveryCheckpoint, HostRecoveryError>
    where
        M: NativeHostRecoverableMetadata,
        S: NativeHostRecoverableNotifications,
    {
        if !self.connection.is_available() {
            return Err(HostRecoveryError::Unavailable);
        }
        if self.connection.connection().pending_request_count() != 0 {
            return Err(HostRecoveryError::ConnectionChanged);
        }
        let model_sha256 = self.model.checkpoint_model_digest()
            .ok_or(HostRecoveryError::ModelIdentityUnavailable)?;
        let notifications = self.sink.recovery_notifications_checkpoint()
            .map_err(HostRecoveryError::Notifications)?;
        let sampling_state = self.model.checkpoint_sampling_state()
            .map_err(|_| HostRecoveryError::ModelSamplingUnavailable)?
            .ok_or(HostRecoveryError::ModelSamplingUnavailable)?;
        if self.driver.registered_world_count() != self.simulation.world_count() {
            return Err(HostRecoveryError::WorldCountMismatch);
        }
        let worlds = (0..self.simulation.world_count()).map(|index|
            checkpoint_native_level_world(
                self.simulation.world(index).expect("bounded world index"),
            )
        ).collect();
        let mut metadata = Vec::with_capacity(self.simulation.world_count());
        for index in 0..self.simulation.world_count() {
            let world = self.simulation.world(index).expect("bounded world index");
            metadata.push(world.state.metadata.recovery_metadata_checkpoint()
                .map_err(|error| HostRecoveryError::Metadata { index, error })?);
        }
        let (connection_sha256, connection_setup_recovery) =
            connection_recovery_identity(&self.connection)?;
        Ok(NativeHostRecoveryCheckpoint {
            schema_version: 5, worlds, metadata,
            driver: self.driver.recovery_checkpoint(),
            simulation_measurements: self.simulation.measurements(),
            model_generation: self.model.model_generation(),
            model_sha256, sampling_state,
            connection_sha256,
            connection_setup_recovery: Some(connection_setup_recovery),
            notifications, launcher: serde_json::Value::Null,
        })
    }

    /// Preflight *every* world, complete gameplay Level, inference driver,
    /// model artifact/generation and independently persisted HiveMind ledger.
    /// No owner changes until the complete cohort has passed validation.
    pub fn restore_recovery_checkpoint(
        &mut self, checkpoint: NativeHostRecoveryCheckpoint,
    ) -> Result<(), HostRecoveryError>
    where
        M: NativeHostRecoverableMetadata,
        S: NativeHostRecoverableNotifications,
    {
        if checkpoint.schema_version != 5 ||
            checkpoint.metadata.len() != checkpoint.worlds.len() ||
            checkpoint.worlds.len() != self.simulation.world_count() ||
            self.driver.registered_world_count() != self.simulation.world_count() {
            return Err(HostRecoveryError::WorldCountMismatch);
        }
        if !self.connection.is_available() ||
            self.connection.connection().pending_request_count() != 0 {
            return Err(HostRecoveryError::Unavailable);
        }
        let model_sha256 = self.model.checkpoint_model_digest()
            .ok_or(HostRecoveryError::ModelIdentityUnavailable)?;
        if checkpoint.model_sha256 != model_sha256 ||
            checkpoint.model_generation != self.model.model_generation() {
            return Err(HostRecoveryError::ModelChanged);
        }
        checkpoint.validate_connection_for_recovery(&self.connection)?;

        // The cumulative Simulation counters span retired episodes; the
        // current Worlds cannot have contributed more successful ticks
        // than this aggregate. Preflight before installing any owner.
        let active_ticks = checkpoint.worlds.iter().try_fold(0_u64, |sum, world|
            sum.checked_add(world.measurements().ticks)
        ).ok_or(HostRecoveryError::SimulationMeasurements(
            "native World tick counters overflow"))?;
        if active_ticks > checkpoint.simulation_measurements.ticks ||
            checkpoint.simulation_measurements.sampled_ticks >
                checkpoint.simulation_measurements.ticks ||
            checkpoint.simulation_measurements.sampled_failed_steps >
                checkpoint.simulation_measurements.failed_steps
        {
            return Err(HostRecoveryError::SimulationMeasurements(
                "native simulation totals disagree with recovered Worlds"));
        }

        let mut staged = Vec::with_capacity(checkpoint.worlds.len());
        let mut layout = Vec::with_capacity(checkpoint.worlds.len());
        for (index, (snapshot, metadata)) in checkpoint.worlds.into_iter()
            .zip(checkpoint.metadata.into_iter()).enumerate()
        {
            let world = self.simulation.world(index)
                .ok_or(HostRecoveryError::WorldCountMismatch)?;
            world.validate_owner_checkpoint(&snapshot)
                .map_err(|error| HostRecoveryError::World { index, error })?;
            layout.push((snapshot.world_id(), snapshot.episode_revision()));
            let (clock, owners) = snapshot.split_state();
            let level = world.state.prepare_recovery_owners(owners, clock.tick())
                .map_err(|error| HostRecoveryError::Level { index, error })?;
            let metadata = world.state.metadata.prepare_metadata_recovery(metadata)
                .map_err(|error| HostRecoveryError::Metadata { index, error })?;
            world.state.metadata.validate_staged_level(
                &metadata, &level,
            ).map_err(|error| HostRecoveryError::Metadata { index, error })?;
            staged.push((clock, level, metadata));
        }
        let driver = NativeLevelBatchDriver::prepare_recovery_for_layout(
            checkpoint.driver, layout,
        ).map_err(HostRecoveryError::Driver)?;
        self.sink.validate_notifications_recovery(&checkpoint.notifications)
            .map_err(HostRecoveryError::Notifications)?;

        // The resident worker owns stochastic action sampling. Restore it
        // only after every World/Level/metadata/driver preflight succeeds,
        // but before mutating any gameplay owner. A failed worker exchange
        // invalidates recovery without partially installing a Level.
        if !self.model.restore_sampling_state(&checkpoint.sampling_state)
            .map_err(|_| HostRecoveryError::ModelSamplingUnavailable)?
        {
            return Err(HostRecoveryError::ModelSamplingUnavailable);
        }

        // No fallible operation below. Reuse the original World instances,
        // native game engine and model process; do not restart either the
        // physics simulation or the resident policy by inference alone.
        for (index, (clock, level, metadata)) in staged.into_iter().enumerate() {
            let world = self.simulation.world_mut(index)
                .expect("validated registered world index");
            world.state.commit_recovery_owners(level);
            world.state.metadata.commit_metadata_recovery(metadata);
            world.state.restore_scripted_weapon_authority();
            if let Some(dialogue) = world.state.campaign_dialogue.as_ref() {
                world.state.metadata.sync_campaign_player_permissions(
                    dialogue, world.state.events.roster(),
                );
                if dialogue.current().1 == bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyVictory {
                    world.state.metadata.stage_pluto_finale(
                        &world.state.combat, world.state.events.roster(), 3 - dialogue.player_side(),
                    );
                }
            }
            // Original Pluto II HiveMind is activated only when the
            // checkpointed Scout-selection tutorial releases its real
            // enemy squad wave. Re-derive this transition from the one
            // authoritative dialogue owner; do not persist an additional
            // possibly divergent HiveMind boolean.
            if world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.pluto_reinforcements_progress())
                .is_some_and(|(_, combat_released)| combat_released)
            {
                world.state.metadata.observe_campaign_cue(
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsCombatReady,
                );
            }
            world.state.prune_player_fire();
            world.commit_owner_checkpoint(clock);
        }
        self.driver = driver;
        self.simulation.commit_recovered_measurements(checkpoint.simulation_measurements);
        // Rebase the status delta against the newly installed counters;
        // failure to sample must not roll back a committed game owner.
        if let Ok(status) = self.driver.runtime_status(
            &self.simulation, self.connection.connection(),
        ) {
            self.sampler = NativeStatusSampler::new(status);
        }
        Ok(())
    }

    /// Add an independently seeded authored Level after runtime startup.
    /// Preflight before modifying Simulation so a rejected Level cannot
    /// leave the model driver and world indices out of sync.
    pub fn add_world(
        &mut self,
        world: World<NativeLevelState<M, A>>,
    ) -> Result<usize, HostRegistrationError> {
        if self.driver.registered_world_count() != self.simulation.world_count() {
            return Err(HostRegistrationError::Driver(
                NativeLevelDriverError::IndexOutOfOrder,
            ));
        }
        if world.tick() != 0 || world.is_failed() ||
            world.state.events.is_failed() || world.state.events.completed()
        {
            return Err(HostRegistrationError::Driver(
                NativeLevelDriverError::UnstartedWorldRequired,
            ));
        }
        let index = self.simulation.add_world(world)
            .map_err(HostRegistrationError::Simulation)?;
        self.driver.register_added_world(&mut self.simulation, index)
            .map_err(HostRegistrationError::Driver)?;
        Ok(index)
    }

    /// Game/editor/scenario input may change the true Level state between
    /// synchronous inference/physics windows. Borrow only state and its
    /// world-owned RandomStream, not the World identity or reset methods.
    /// Invalidate observation-side environment projections on every edit;
    /// the caller must still preserve gameplay/asset invariants.
    pub fn edit_level<R>(
        &mut self,
        index: usize,
        edit: impl FnOnce(&mut NativeLevelState<M, A>, &mut RandomStream) -> R,
    ) -> Result<R, NativeLevelDriverError> {
        self.driver.invalidate_environment(index)?;
        let world = self.simulation.world_mut(index)
            .ok_or(NativeLevelDriverError::MissingWorld)?;
        Ok(edit(&mut world.state, &mut world.random))
    }

    /// Mark the next client catch-up batch as one rendered frame for
    /// Level-owned ScaledTimer callbacks. This transient clock boundary
    /// does not change physics, observations, or recoverable Level state.
    pub fn schedule_rendered_frame(
        &mut self, index: usize, fixed_steps: u32,
    ) -> Result<(), &'static str> {
        let world = self.simulation.world_mut(index)
            .ok_or("rendered frame selected a missing Level")?;
        world.state.combat.use_rendered_game_clocks();
        world.state.schedule_rendered_frame(fixed_steps)
    }

    /// Match ordinary Unity Scout cooldowns to real elapsed time, independent
    /// of pause state and the selected game speed. Policy Scout cooldowns
    /// remain on the simulation's fixed-step clock.
    pub fn advance_realtime_game_scout_cooldowns(
        &mut self, index: usize, wall_delta_seconds: f32,
    ) -> Result<(), &'static str> {
        let world = self.simulation.world_mut(index)
            .ok_or("rendered frame selected a missing Level")?;
        world.state.combat.advance_realtime_game_scout_cooldowns(wall_delta_seconds);
        Ok(())
    }

    /// Add one rendered frame's scaled game time to the selected Level.
    /// Frames without a due fixed tick remain queued for its next safe
    /// post-physics timer callback.
    pub fn accumulate_rendered_frame_time(
        &mut self, index: usize, delta_seconds: f32,
        timer_callback_deferred: bool,
    ) -> Result<(), String> {
        let world = self.simulation.world_mut(index)
            .ok_or_else(|| "rendered frame selected a missing Level".to_owned())?;
        let changed = world.state.accumulate_rendered_frame_time(
            delta_seconds, timer_callback_deferred, &mut world.random,
        )?;
        if changed {
            self.driver.invalidate_environment(index)
                .map_err(|error| format!("invalidating rendered-frame environment: {error:?}"))?;
        }
        Ok(())
    }

    /// Close the client frame after its simulation window. A terminal or
    /// failed Level drops unconsumed frame time; a live partial window keeps
    /// elapsed time for the next safe timer boundary.
    pub fn finish_rendered_frame(&mut self, index: usize) -> Result<(), String> {
        let world = self.simulation.world_mut(index)
            .ok_or_else(|| "rendered frame selected a missing Level".to_owned())?;
        let terminal = world.is_failed() || world.state.events.completed();
        let completed_tick = world.tick();
        let changed = world.state.finish_rendered_frame(
            terminal, completed_tick, &mut world.random,
        )?;
        if changed {
            self.driver.invalidate_environment(index)
                .map_err(|error| format!("invalidating rendered-frame environment: {error:?}"))?;
        }
        Ok(())
    }

    /// One player-input authority boundary for the window, replay, and
    /// future transport adapters. The existing typed methods remain the
    /// ONLY executors; this dispatch does not cache intents, allocate an
    /// alternate command queue, or modify network ownership.
    ///
    /// Replaying an input still requires the caller's exact fixed-tick
    /// ordering, world and episode identities. Authentication of any
    /// remote sender must happen BEFORE calling this method.
    pub fn apply_player_input(
        &mut self, input: &crate::player_trace::NativePlayerInput,
    ) -> Result<NativePlayerInputOutcome, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use crate::player_trace::NativePlayerInput as Input;
        use NativePlayerInputOutcome as Outcome;
        match input {
            Input::Move(value) => self.player_move_squads(value.clone()).map(Outcome::Move),
            Input::Support(value) => self.player_command_squads(value).map(Outcome::Support),
            Input::Fire(value) => self.player_fire_squads(value).map(Outcome::Fire),
            Input::HeldFire(value) => self.player_held_fire(value.clone()).map(Outcome::HeldFire),
            Input::CeaseFire(value) => self.player_cease_fire_squads(value).map(Outcome::CeaseFire),
            Input::Special(value) => self.player_special_squads(value).map(Outcome::Special),
            Input::MatchSpeed(value) => self.player_match_speed_squads(value).map(Outcome::MatchSpeed),
            Input::Shooting(value) => self.player_shooting_squads(value).map(Outcome::Shooting),
            Input::LockOn(value) => self.player_lock_on_squads(value).map(Outcome::LockOn),
            Input::Chase(value) => self.player_chase_squads(value).map(Outcome::Chase),
            Input::Select(value) => self.player_select_squads(value).map(Outcome::Select),
            Input::PlutoFleetPractice { world_id, episode_revision, side, sequence, phase } => {
                let index = (0..self.simulation.world_count()).find(|&index|
                    self.simulation.world(index).is_some_and(|world| world.id == *world_id)
                ).ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
                let world = self.simulation.world_mut(index).expect("located world");
                if world.episode_revision() != *episode_revision {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
                }
                if world.is_failed() || world.state.events.is_failed() || world.state.events.completed() {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InactiveWorld));
                }
                let state = &mut world.state;
                if state.metadata.player_viewer_side() != Some(*side) ||
                    !state.campaign_dialogue.as_mut().is_some_and(|dialogue|
                        dialogue.player_side() == *side && dialogue.set_pluto_fleet_practice(*sequence, *phase))
                {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::NotControllable));
                }
                Ok(Outcome::PlutoFleetPractice)
            },
            Input::PlutoPushbackCombatReady {
                world_id, episode_revision, side, sequence,
            } => {
                let index = (0..self.simulation.world_count()).find(|&index|
                    self.simulation.world(index).is_some_and(|world| world.id == *world_id)
                ).ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
                let world = self.simulation.world_mut(index).expect("located world");
                if world.episode_revision() != *episode_revision {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
                }
                if world.is_failed() || world.state.events.is_failed() || world.state.events.completed() {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InactiveWorld));
                }
                let state = &mut world.state;
                if state.metadata.player_viewer_side() != Some(*side) ||
                    !state.campaign_dialogue.as_mut().is_some_and(|dialogue|
                        dialogue.player_side() == *side &&
                            dialogue.set_pluto_pushback_combat_ready(*sequence))
                {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::NotControllable));
                }
                Ok(Outcome::PlutoPushbackCombatReady)
            },
            Input::ActivateRetreat { world_id, episode_revision, side } => {
                let index = (0..self.simulation.world_count()).find(|&index|
                    self.simulation.world(index).is_some_and(|world|
                        world.id == *world_id)
                ).ok_or(HostPlayerInputError::Gameplay(
                    NativePlayerInputError::StaleWorld
                ))?;
                let world = self.simulation.world(index).expect("located world");
                if world.episode_revision() != *episode_revision {
                    return Err(HostPlayerInputError::Gameplay(
                        NativePlayerInputError::StaleWorld
                    ));
                }
                if world.is_failed() || world.state.events.is_failed() ||
                    world.state.events.completed() {
                    return Err(HostPlayerInputError::Gameplay(
                        NativePlayerInputError::InactiveWorld
                    ));
                }
                let state = &world.state;
                if state.metadata.player_viewer_side() != Some(*side) ||
                    !state.events.roster().active_lifetimes().any(|owner|
                        state.events.roster().get(owner).is_some_and(|squad|
                            squad.side == *side &&
                            state.metadata.player_owns_squad(owner, *side) &&
                            state.metadata.player_permissions(owner)
                                .is_some_and(|p| p.can_accept_input))) ||
                    !state.combat.retreat_activation_available(*side)
                {
                    return Err(HostPlayerInputError::Gameplay(
                        NativePlayerInputError::NotControllable
                    ));
                }
                self.driver.invalidate_environment(index)
                    .map_err(HostPlayerInputError::Driver)?;
                if !self.simulation.world_mut(index).expect("located world")
                    .state.combat.activate_player_retreat(*side)
                {
                    return Err(HostPlayerInputError::Gameplay(
                        NativePlayerInputError::InvalidAction
                    ));
                }
                Ok(Outcome::RetreatActivated)
            }
            Input::Surrender { world_id, episode_revision, side } => {
                let index = (0..self.simulation.world_count()).find(|&index|
                    self.simulation.world(index).is_some_and(|world| world.id == *world_id)
                ).ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
                let world = self.simulation.world(index).expect("located world");
                if world.episode_revision() != *episode_revision {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
                }
                if world.is_failed() || world.state.events.is_failed() ||
                    world.state.events.completed() {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InactiveWorld));
                }
                let state = &world.state;
                if state.metadata.player_viewer_side() != Some(*side) ||
                    !state.events.roster().active_lifetimes().any(|owner|
                        state.events.roster().get(owner).is_some_and(|squad|
                            squad.side == *side && state.metadata.player_owns_squad(owner, *side) &&
                            state.metadata.player_permissions(owner)
                                .is_some_and(|p| p.can_accept_input))) ||
                    state.campaign_dialogue.as_ref().is_some_and(|d| !d.allows_surrender()) ||
                    state.combat.surrendered_side().is_some() {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::NotControllable));
                }
                self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
                if !self.simulation.world_mut(index).expect("located world")
                    .state.combat.request_player_surrender(*side) {
                    return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction));
                }
                Ok(Outcome::Surrender)
            },
        }
    }

    /// Record a real selection by one authenticated player. Selection
    /// alone never issues a movement command or retires HiveMind actions;
    /// original tutorial missions may advance their checkpointed story
    /// after the selected source squad is proven live and controllable.
    pub fn player_select_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadSelection,
    ) -> Result<usize, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id)
        ).ok_or(HostPlayerInputError::Gameplay(
            NativePlayerInputError::StaleWorld
        ))?;
        let world = self.simulation.world_mut(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        if world.is_failed() || world.state.events.is_failed() ||
            world.state.events.completed() || input.squads.len() > 1024
        {
            return Err(HostPlayerInputError::Gameplay(
                NativePlayerInputError::InactiveWorld
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        let mut selected_members = Vec::new();
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let squad = world.state.events.roster().get(owner)
                .ok_or(HostPlayerInputError::Gameplay(
                    NativePlayerInputError::MissingSquad
                ))?;
            if !world.state.metadata.player_owns_squad(owner, squad.side) ||
                !world.state.metadata.player_permissions(owner)
                    .is_some_and(|permission| permission.can_accept_input)
            {
                return Err(HostPlayerInputError::Gameplay(
                    NativePlayerInputError::NotControllable
                ));
            }
            selected_members.extend_from_slice(&squad.members);
        }
        if let Some(dialogue) = world.state.campaign_dialogue.as_mut() {
            dialogue.observe_player_selection(&selected_members);
        }
        Ok(seen.len())
    }

    pub fn player_move(&mut self, input: NativePlayerMove)
        -> Result<bool, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        let plan = NativePlayerMovePlan::prepare(world, input)
            .map_err(HostPlayerInputError::Gameplay)?;
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        let world = self.simulation.world_mut(index).expect("located world");
        plan.execute_with_retirement(world, |owner|
            self.connection.retire_player_requests(owner).map_err(HostPlayerInputError::Connection))
    }

    /// Chosen player support actions use the same authority, command director,
    /// request retirement and durable settlement path as graphical movement.
    pub fn player_command(&mut self,
        input: bees_gameplay::player_inputs::NativePlayerCommand<'_>,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandOutcome, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let plan = bees_gameplay::player_inputs::NativePlayerCommandPlan::prepare(
            self.simulation.world_mut(index).expect("located world"), input)
            .map_err(HostPlayerInputError::Gameplay)?;
        if plan.retires_pending_authority() {
            self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        }
        let world = self.simulation.world_mut(index).expect("located world");
        plan.execute_with_retirement(world, |owner|
            self.connection.retire_player_requests(owner).map_err(HostPlayerInputError::Connection))
    }

    /// Source MoveSquads selection order; duplicate lifetimes execute once.
    /// Unavailable/locked squads are skipped without commandeering AI ships.
    /// Prepare every eligible squad before retiring or issuing its first order.
    pub fn player_move_squads(&mut self, input: NativePlayerSquadMoves)
        -> Result<NativePlayerMoveCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        if !input.destination.is_finite() {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidDestination));
        }
        let mut counts = NativePlayerMoveCounts::default();
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        let mut plans = Vec::with_capacity(input.squads.len());
        for owner in input.squads {
            if !seen.insert(owner) { continue; }
            let Some(ship_id) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerMovePlan::prepare(world, NativePlayerMove {
                world_id: input.world_id, episode_revision: input.episode_revision,
                selected_ship: ship_id, destination: input.destination,
            }) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            let world = self.simulation.world_mut(index).expect("located world");
            match plan.execute_with_retirement(world, |owner|
                self.connection.retire_player_requests(owner).map_err(HostPlayerInputError::Connection))
            {
                Ok(true) => counts.accepted_squads += 1,
                Ok(false) => counts.unreachable_squads += 1,
                Err(HostPlayerInputError::Gameplay(error)) if error.is_rejection() =>
                    counts.rejected_squads += 1,
                Err(error) => return Err(error),
            }
        }
        Ok(counts)
    }

    /// Preflight the selected lifetimes in selection order before issuing the
    /// first support action. Repeated identities execute once; each actual
    /// activation re-reads shared resource/target state after its predecessor.
    pub fn player_command_squads(&mut self,
        input: &bees_gameplay::player_inputs::NativePlayerSquadCommands,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{NativePlayerCommand, NativePlayerCommandPlan,
            NativePlayerCommandCounts, NativePlayerSupportAction};
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world_mut(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        // The UI identifies a clicked Beehive, but the authoritative live
        // squad owns GetShips order and membership. Resolve once per input
        // (including replay), before any existing orders are retired.
        let resolved_heal;
        let action = if let NativePlayerSupportAction::Heal { beehive_ids } = &input.action {
            let roster = world.state.events.roster();
            let combat = &world.state.combat;
            let valid_hive = |id| combat.ship(id).is_some_and(|ship|
                ship.ship_type == bees_sim::combat_world::BEEHIVE_TYPE &&
                !ship.vitals.is_dead()) &&
                combat.ship_body(id).is_some_and(|body| body.active);
            let target = beehive_ids.first().copied().filter(|&id| valid_hive(id))
                .and_then(|id| roster.owning_squad(id))
                .and_then(|owner| roster.get(owner).map(|squad| (owner, squad)))
                .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction))?;
            if beehive_ids.iter().any(|&id| !valid_hive(id) ||
                roster.owning_squad(id) != Some(target.0)) {
                return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction));
            }
            resolved_heal = NativePlayerSupportAction::Heal {
                beehive_ids: target.1.members.iter().copied().filter(|&id| valid_hive(id)).collect(),
            };
            &resolved_heal
        } else { &input.action };
        let mut counts = NativePlayerCommandCounts::default();
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        let mut plans = Vec::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerCommandPlan::prepare(world, NativePlayerCommand {
                world_id: input.world_id, episode_revision: input.episode_revision,
                selected_ship, action: action.as_local_action(),
            }) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        if input.action == bees_gameplay::player_inputs::NativePlayerSupportAction::Hold ||
            plans.iter().any(|plan| plan.retires_pending_authority())
        {
            // Hold changes persistent ShouldChase even when no Aggressive
            // command needs retirement; invalidate stale environment views
            // before the first metadata mutation.
            self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        }
        for plan in plans {
            let owner = plan.owner();
            let replacing_command = plan.retires_pending_authority();
            let world = self.simulation.world_mut(index).expect("located world");
            let outcome = match plan.execute_with_retirement(world, |owner|
                self.connection.retire_player_requests(owner).map_err(HostPlayerInputError::Connection))
            {
                Ok(outcome) => outcome,
                Err(HostPlayerInputError::Gameplay(error)) if error.is_rejection() => {
                    counts.rejected_squads += 1;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let stopped_chase = matches!(
                outcome,
                bees_gameplay::player_inputs::NativePlayerCommandOutcome::StopChasing { stopped: true },
            );
            match outcome {
                bees_gameplay::player_inputs::NativePlayerCommandOutcome::Command(
                    bees_gameplay::commands::Activation::Applied { .. }) |
                bees_gameplay::player_inputs::NativePlayerCommandOutcome::Move { reachable: true } =>
                    counts.accepted_squads += 1,
                bees_gameplay::player_inputs::NativePlayerCommandOutcome::StopChasing { stopped } => {
                    counts.accepted_squads += 1;
                    counts.stopped_chases += usize::from(stopped);
                },
                _ => counts.unavailable_squads += 1,
            }
            // A replaced command finalizes immediately even when the
            // game is paused. Timed completions are handled by Level.step.
            if replacing_command || stopped_chase {
                self.simulation.world_mut(index).expect("located world")
                    .state.metadata.set_player_locked_on(owner, false)
                    .map_err(|error| HostPlayerInputError::Gameplay(
                        NativePlayerInputError::Source(error)
                    ))?;
            }
            if input.action == bees_gameplay::player_inputs::NativePlayerSupportAction::Hold {
                // Unity StopChasing disables the preference even if no
                // Aggressive command happened to be active at this instant.
                self.simulation.world_mut(index).expect("located world")
                    .state.metadata.set_player_chasing(owner, false)
                    .map_err(|error| HostPlayerInputError::Gameplay(
                        NativePlayerInputError::Source(error)
                    ))?;
            }
        }
        Ok(counts)
    }

    pub fn set_timing_sample_period(&mut self, every: Option<NonZeroU32>) {
        self.simulation.set_timing_sample_period(every);
    }

    /// Manual aim changes weapon input only. Existing squad commands and
    /// pending strategic requests retain their own source lifecycle.
    pub fn player_fire_squads(&mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadFire)
        -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        self.apply_player_fire(input, false, input.controller_id)
    }

    pub fn player_held_fire(&mut self, input: bees_gameplay::player_inputs::NativePlayerHeldFire)
        -> Result<&'static str, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{NativeHeldFireAction, NativePlayerSquadFire};
        let target = match input.action {
            NativeHeldFireAction::Begin { squads, target } => {
                let counts = self.apply_player_fire(&NativePlayerSquadFire {
                    world_id: input.world_id, episode_revision: input.episode_revision, squads,
                    controller_id: input.controller_id, target: Some(target), target_map_object_id: None,
                }, true, input.controller_id)?;
                return Ok(if counts.accepted_squads == 0 { "No selected weapons accepted held fire" }
                    else { "Manual fire active" });
            }
            NativeHeldFireAction::Aim { target } if target.is_finite() => Some(target),
            NativeHeldFireAction::Aim { .. } => return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction)),
            NativeHeldFireAction::End => None,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id &&
                world.episode_revision() == input.episode_revision))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.is_failed() || world.state.events.is_failed() || world.state.events.completed() {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InactiveWorld));
        }
        if !world.state.has_held_fire_for(input.controller_id) {
            return Ok(if target.is_some() { "No selected weapons accepted held fire" } else { "Manual fire released" });
        }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        let world = self.simulation.world_mut(index).expect("located world");
        world.state.update_held_fire(input.controller_id, target)
            .map_err(HostPlayerInputError::Gameplay)?;
        Ok(if target.is_none() { "Manual fire released" }
            else if world.state.has_live_held_fire_for(input.controller_id) {
                "Manual fire active"
            } else {
                "No selected weapons accepted held fire"
            })
    }

    fn apply_player_fire(&mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadFire,
                         held: bool, controller_id: u64)
        -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{NativePlayerFirePlan, NativePlayerCommandCounts};
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        if input.target.is_some_and(|point| !point.is_finite()) {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction));
        }
        let attacking_side = if let Some(target) = input.target_map_object_id {
            if held || input.target.is_some() ||
                world.state.combat.map_object_aim_point(target).is_none() {
                return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::InvalidAction));
            }
            world.state.events.demolition_status()
                .filter(|objective| objective.target_map_object_id == target)
                .map(|objective| objective.attacking_side)
        } else { None };
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .filter(|squad| attacking_side.is_none_or(|side| squad.side == side))
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerFirePlan::prepare(world, input.world_id, input.episode_revision,
                selected_ship, input.target) {
                Ok(plan) => {
                    // Independent players share the same physical ships,
                    // but never one another's continuous weapon targets.
                    if plan.ship_ids().any(|id|
                        world.state.ship_held_by_other(controller_id, id)) {
                        counts.rejected_squads += 1;
                    } else {
                        plans.push(plan);
                    }
                },
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() && (!held || !world.state.has_held_fire_for(controller_id)) {
            return Ok(counts);
        }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        let world = self.simulation.world_mut(index).expect("located world");
        if held {
            world.state.update_held_fire(controller_id, None)
                .map_err(HostPlayerInputError::Gameplay)?;
        }
        for plan in plans {
            let result = if held { plan.begin_held_fire(world, controller_id) }
                else if let Some(target) = input.target_map_object_id {
                    plan.execute_map_object(world, controller_id, target)
                }
                else { plan.execute_as(world, controller_id) };
            if result.map_err(HostPlayerInputError::Gameplay)? > 0 {
                counts.accepted_squads += 1;
            } else { counts.unavailable_squads += 1; }
        }
        Ok(counts)
    }

    /// Player Cease Fire / Attack on Sight sets the SAME ship weapon flag
    /// consumed by the canonical projectile scheduler, without replacing
    /// an active squad command or touching HiveMind reservation authority.
    pub fn player_cease_fire_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadCeaseFire,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerCeaseFirePlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerCeaseFirePlan::prepare(
                world, input.world_id, input.episode_revision,
                selected_ship, input.cease_fire,
            ) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            if plan.execute(self.simulation.world_mut(index).expect("located world"))
                .map_err(HostPlayerInputError::Gameplay)? > 0 {
                counts.accepted_squads += 1;
            } else {
                counts.unavailable_squads += 1;
            }
        }
        Ok(counts)
    }

    /// Enable or disable the original one-second source CheckChase timer
    /// behavior for user squads without replacing an active command.
    pub fn player_chase_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadChase,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerChasePlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerChasePlan::prepare(world, input.world_id,
                input.episode_revision, selected_ship, input.chasing) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            plan.execute(self.simulation.world_mut(index).expect("located world"))
                .map_err(HostPlayerInputError::Gameplay)?;
            counts.accepted_squads += 1;
        }
        Ok(counts)
    }

    /// Unity SquadActionBox.LockOn: selected squads with a live enemy
    /// command can lock/unlock independently of movement. Preflight the
    /// whole selection before applying; no socket request is retired.
    pub fn player_lock_on_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadLockOn,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerLockOnPlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerLockOnPlan::prepare(world, input.world_id,
                input.episode_revision, selected_ship, input.locked) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            plan.execute(self.simulation.world_mut(index).expect("located world"))
                .map_err(HostPlayerInputError::Gameplay)?;
            counts.accepted_squads += 1;
        }
        Ok(counts)
    }

    /// Change the original squad's chosen shooting priority, including
    /// the currently active command's effective weapon ranking. This
    /// requires neither a HiveMind reservation nor command supersession.
    /// The host preflights all participants before invalidating the
    /// driver's borrowed environment view and executing any mutation.
    pub fn player_shooting_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadShooting,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerShootingPlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerShootingPlan::prepare(
                world, input.world_id, input.episode_revision,
                selected_ship, input.strategy_id,
            ) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            plan.execute(self.simulation.world_mut(index).expect("located world"))
                .map_err(HostPlayerInputError::Gameplay)?;
            counts.accepted_squads += 1;
        }
        Ok(counts)
    }

    /// Source MatchSpeed / UnmatchSpeed changes the already-authored
    /// current speed on each live ship, not its immutable base speed or
    /// the squad's active AI/strategic command. Preflight all squads before
    /// mutating the first; an actual execution failure marks the world failed.
    pub fn player_match_speed_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadMatchSpeed,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerMatchSpeedPlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerMatchSpeedPlan::prepare(
                world, input.world_id, input.episode_revision,
                selected_ship, input.match_speed,
            ) {
                Ok(plan) => plans.push(plan),
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        let shared_slowest_speed = plans.iter()
            .map(NativePlayerMatchSpeedPlan::slowest_authored_speed)
            .fold(f32::INFINITY, f32::min);
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        for plan in plans {
            if plan.execute(self.simulation.world_mut(index).expect("located world"),
                shared_slowest_speed)
                .map_err(HostPlayerInputError::Gameplay)? > 0 {
                counts.accepted_squads += 1;
            } else { counts.unavailable_squads += 1; }
        }
        Ok(counts)
    }

    /// Physical Scout/Fire Barge player specials do not replace any active
    /// command. The shared combat simulation defers their effects to its
    /// next fixed-step event boundary so roster, reward and death consumers
    /// see exactly the same transaction as AI and policy actions.
    pub fn player_special_squads(
        &mut self, input: &bees_gameplay::player_inputs::NativePlayerSquadSpecial,
    ) -> Result<bees_gameplay::player_inputs::NativePlayerCommandCounts, HostPlayerInputError>
    where M: NativeLevelPlayerContext
    {
        use bees_gameplay::player_inputs::{
            NativePlayerSpecialPlan, NativePlayerCommandCounts,
        };
        let index = (0..self.simulation.world_count()).find(|&index|
            self.simulation.world(index).is_some_and(|world| world.id == input.world_id))
            .ok_or(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld))?;
        let world = self.simulation.world(index).expect("located world");
        if world.episode_revision() != input.episode_revision {
            return Err(HostPlayerInputError::Gameplay(NativePlayerInputError::StaleWorld));
        }
        let mut counts = NativePlayerCommandCounts::default();
        let mut plans = Vec::with_capacity(input.squads.len());
        let mut seen = std::collections::HashSet::with_capacity(input.squads.len());
        for &owner in &input.squads {
            if !seen.insert(owner) { continue; }
            let Some(selected_ship) = world.state.events.roster().get(owner)
                .and_then(|squad| squad.members.first()).copied() else {
                counts.rejected_squads += 1;
                continue;
            };
            match NativePlayerSpecialPlan::prepare(world, input.world_id,
                input.episode_revision, selected_ship, input.kind) {
                Ok(plan) if plan.is_available() => plans.push(plan),
                Ok(_) => counts.unavailable_squads += 1,
                Err(error) if error.is_rejection() => counts.rejected_squads += 1,
                Err(error) => return Err(HostPlayerInputError::Gameplay(error)),
            }
        }
        if plans.is_empty() { return Ok(counts); }
        self.driver.invalidate_environment(index).map_err(HostPlayerInputError::Driver)?;
        // No HiveMind request retirement or squad command finalization:
        // pressing DropBeacon/Detonate is orthogonal to that strategy.
        for plan in plans {
            if plan.execute(self.simulation.world_mut(index).expect("located world"))
                .map_err(HostPlayerInputError::Gameplay)? > 0 {
                counts.accepted_squads += 1;
            } else {
                counts.unavailable_squads += 1;
            }
        }
        Ok(counts)
    }

    /// Schema1 compatibility: only runs registered in the original
    /// connection checkpoint may be replayed. Normal journals use schema2.
    pub fn recover_prior_outcome_journal(
        &mut self, path: &std::path::Path, expected_run_id: &str,
    ) -> Result<crate::journal_recovery::JournalRecoveryCounts,
        crate::journal_recovery::JournalRecoveryError<DurableConnectionError>> {
        crate::journal_recovery::replay_command_outcomes(path, expected_run_id, |recorded|
            self.connection.queue_journal_outcomes(recorded).map(|request| request.is_some()))
    }

    /// A notification sink exposes only batches already journaled to stable
    /// storage. Checkpoint each original batch into the connection's one
    /// StoreCommands retry ledger BEFORE the sink releases it. The socket
    /// uses pending_store_hashes/retry_payload to transmit those exact
    /// hashes; this method never equates queueing with server commit.
    fn checkpoint_prepared_outcomes(&mut self) -> Result<(), DurableConnectionError> {
        while let Some(batch) = self.sink.first_prepared_outcomes() {
            self.connection.queue_prepared_outcomes(batch)?;
            self.sink.prepared_outcomes_queued();
        }
        Ok(())
    }

    /// Rendered and headless windows use the same model, world rules and
    /// durable store-credit owner. Serial remains the default for small
    /// battles; parallel physics is explicit and requires Send world state.
    pub fn run_window(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<
            <M as NativeLevelObservationContext>::Error, B::Error, S::Error,
        >>
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    /// Client-only read-only event observation at completed fixed-step
    /// boundaries. This uses the same notification and durable outcome
    /// handoff as the ordinary window; an observer never owns a game tick.
    pub fn run_window_observing<F>(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        observe: F,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<
            <M as NativeLevelObservationContext>::Error, B::Error, S::Error,
        >>
    where F: FnMut(&Simulation<NativeLevelState<M, A>, NativeLevelRules>)
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_observing(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every, observe,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    /// Parallel physical execution after one shared inference batch. The
    /// same ordered sink flush and checkpoint protocol runs after workers
    /// join; neither the connection nor the model crosses worker threads.
    pub fn run_window_parallel(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        workers: NonZeroUsize,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<
            <M as NativeLevelObservationContext>::Error, B::Error, S::Error,
        >>
    where
        M: Send,
        A: Send,
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_parallel(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every, workers,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    pub fn run_window_selected(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        selected: &[bool],
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<<M as NativeLevelObservationContext>::Error, B::Error, S::Error>>
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_selected(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every, selected,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    pub fn run_window_selected_observing<F>(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        selected: &[bool],
        observe: F,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<<M as NativeLevelObservationContext>::Error, B::Error, S::Error>>
    where
        F: FnMut(&Simulation<NativeLevelState<M, A>, NativeLevelRules>),
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_selected_observing(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every, selected, observe,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    pub fn run_window_parallel_selected(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        workers: NonZeroUsize,
        selected: &[bool],
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<<M as NativeLevelObservationContext>::Error, B::Error, S::Error>>
    where M: Send, A: Send
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_parallel_selected(
                &mut self.simulation, &mut self.model, connection,
                &mut self.sink, rounds, delivery_every, workers, selected,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    /// Return at newly completed headless arenas so the caller can reset
    /// them without waiting for the rest of the configured window.
    pub fn run_window_recycling(
        &mut self,
        rounds: NonZeroU32,
        delivery_every: NonZeroU32,
        workers: NonZeroUsize,
        selected: Option<&[bool]>,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<<M as NativeLevelObservationContext>::Error, B::Error, S::Error>>
    where M: Send, A: Send
    {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.run_window_recycling(
                &mut self.simulation, &mut self.model, connection, &mut self.sink,
                rounds, delivery_every, workers, selected,
            )
        ).map_err(HostWindowError::Connection)?;
        self.finish_window(result)
    }

    fn finish_window(
        &mut self,
        result: Result<NativeLevelWindowCounts,
            NativeLevelWindowError<
                <M as NativeLevelObservationContext>::Error, B::Error, S::Error,
            >>,
    ) -> Result<NativeLevelWindowCounts,
        HostWindowError<
            <M as NativeLevelObservationContext>::Error, B::Error, S::Error,
        >>
    {
        // Even when a later world step failed, earlier completed episodes
        // may already have durably published prepared credits in this window.
        // Checkpoint those before returning either the window result or its
        // failure to the operator.
        let queued = self.checkpoint_prepared_outcomes();
        match (result, queued) {
            (Ok(counts), Ok(())) => {
                self.sampler.record_window(&counts);
                Ok(counts)
            }
            (Err(window), Ok(())) => Err(HostWindowError::Window(window)),
            (Ok(_), Err(connection)) => Err(HostWindowError::Connection(connection)),
            (Err(window), Err(connection)) =>
                Err(HostWindowError::WindowAndConnection { window, connection }),
        }
    }

    /// Cancel or abort an episode and durably deliver all source-owned
    /// reservation/PPO discard obligations before replacement is allowed.
    pub fn stop_world(
        &mut self, index: usize, kind: NativeLevelStopKind,
    ) -> Result<NativeLevelStopDelivery, HostStopError<S::Error>> {
        let result = self.connection.with_level_lifecycle(|connection|
            self.driver.stop_world_and_deliver(
                &mut self.simulation, index, kind, connection, &mut self.sink,
            )
        ).map_err(HostStopError::Connection)?;
        let queued = self.checkpoint_prepared_outcomes();
        match (result, queued) {
            (Ok(delivery), Ok(())) => Ok(delivery),
            (Err(stop), Ok(())) => Err(HostStopError::Stop(stop)),
            (Ok(_), Err(connection)) => Err(HostStopError::Connection(connection)),
            (Err(stop), Err(connection)) =>
                Err(HostStopError::StopAndConnection { stop, connection }),
        }
    }

    /// Caller must settle earlier notifications and all Squad lifetimes.
    pub fn reset_world(
        &mut self, index: usize, seed: u64, replacement: NativeLevelState<M, A>,
    ) -> Result<(), HostResetError> {
        if !self.connection.is_available() {
            return Err(HostResetError::Connection(DurableConnectionError::Unavailable));
        }
        self.checkpoint_prepared_outcomes()
            .map_err(HostResetError::Connection)?;
        self.driver.reset_world_after_delivery(
            &mut self.simulation, index, seed, replacement,
        ).map_err(HostResetError::Reset)
    }

    /// Invoke at the owning Stage's SOURCE 0.25-second HiveMind timer
    /// pulse, after its InitialCommandDelay. The caller supplies the
    /// real per-Level (IsLevelSetupOnServer && !State.IsPaused) condition.
    /// A shared socket setup does NOT imply every native Level is setup.
    ///
    /// This inspects ONLY the canonical roster, command director, imported
    /// source authorization and connection's in-flight session. It does not
    /// allocate a second gameplay queue or rerun selection during physics.
    /// Newly issued requests are already durably persisted; use
    /// poll_network_and_continue_source_commands to transmit them and
    /// chain their exact matching strategy response.
    ///
    /// Source out-of-bounds squads are not sent to the Hive Mind. When
    /// their members have no existing target coordinates, this host issues
    /// the original move-to-start-position order using the imported Stage
    /// position and the shared native formation/navigation path. Failed
    /// routes remain visible in the pulse measurements.
    pub fn issue_due_source_targeting(
        &mut self,
        worker: &crate::socket_worker::NativeSocketWorker,
        max_new_requests: usize,
        level_is_ready: impl FnMut(i64) -> bool,
    ) -> Result<NativeSourceCommandPulse, HostSourceCommandError> {
        self.issue_due_source_targeting_when_ready(
            worker.ready(), max_new_requests, level_is_ready,
        )
    }

    /// The same authoritative request allocator and source squad logic is
    /// also driven by an authenticated recording's setup boundary. Only the
    /// readiness predicate changes; replay never creates a shadow command.
    pub fn issue_due_source_targeting_when_ready(
        &mut self,
        ready: bool,
        max_new_requests: usize,
        mut level_is_ready: impl FnMut(i64) -> bool,
    ) -> Result<NativeSourceCommandPulse, HostSourceCommandError> {
        let mut scratch = std::mem::take(&mut self.source_targeting_scratch);
        let result = self.issue_due_source_targeting_with_scratch(
            ready, max_new_requests, &mut level_is_ready, &mut scratch,
        );
        self.source_targeting_scratch = scratch;
        result
    }

    fn issue_due_source_targeting_with_scratch(
        &mut self,
        ready: bool,
        max_new_requests: usize,
        level_is_ready: &mut impl FnMut(i64) -> bool,
        scratch: &mut SourceTargetingPulseScratch,
    ) -> Result<NativeSourceCommandPulse, HostSourceCommandError> {
        let mut counts = NativeSourceCommandPulse::default();
        if !ready || max_new_requests == 0 {
            return Ok(counts);
        }
        if self.driver.registered_world_count() != self.simulation.world_count() {
            return Err(HostSourceCommandError::Driver(
                NativeLevelRoutingError::UnregisteredWorldCount,
            ));
        }
        // Only lifetime and opponent ID cross preflight. The canonical Level
        // side pair and roster stay together while deriving faction bans.
        // Requests use their ORIGINAL connection allocator.
        scratch.issue.clear();
        scratch.home.clear();
        // Preserve the former bounded first-pulse reservation. Once the
        // high-water mark is reached, later timer beats reuse it directly.
        let request_capacity = max_new_requests.min(64);
        if scratch.issue.capacity() < request_capacity {
            scratch.issue.reserve(request_capacity);
        }
        if scratch.staged.capacity() < request_capacity {
            scratch.staged.reserve(request_capacity);
        }
        let issue = &mut scratch.issue;
        let home = &mut scratch.home;
        for index in 0..self.simulation.world_count() {
            let world = self.simulation.world_mut(index)
                .expect("validated number of registered native worlds");
            if world.is_failed() || world.state.events.is_failed() ||
                world.state.events.completed() || world.state.events.was_aborted()
            {
                continue;
            }
            let stage_enabled = world.state.metadata.source_hivemind_active()
                .ok_or(HostSourceCommandError::MissingStageAuthorization { index })?;
            if !stage_enabled { continue; }
            let state = &mut world.state;
            let [bee_side, human_side] = state.events.sides();
            let roster = state.events.roster();
            for &owner in roster.source_order() {
                let squad = roster.get(owner)
                    .ok_or(HostSourceCommandError::MissingSquadAuthorization(owner))?;
                let Some(source) = state.metadata.source_hivemind_squad(
                    owner, &state.combat, roster,
                ) else {
                    if squad.mother_squad.is_some() {
                        // A child whose parent has no verified source
                        // authority cannot inherit an invented identity.
                        counts.unauthored_minions += 1;
                        continue;
                    }
                    return Err(HostSourceCommandError::MissingSquadAuthorization(owner));
                };
                if !source.can_request() || !level_is_ready(owner.level_id) ||
                    state.events.commands().has_active(owner) ||
                    self.connection.connection().session().has_live_request_for(owner)
                {
                    continue;
                }
                counts.eligible += 1;
                // Squad.IsInBounds calls each real Ship.IsInBounds, which
                // performs lazy persistent bounds latching in CombatWorld.
                let mut in_bounds = true;
                for &ship_id in &squad.members {
                    if !state.combat.ship_is_in_bounds(ship_id)
                        .map_err(|error| HostSourceCommandError::Geometry {
                            owner, error,
                        })? {
                        in_bounds = false;
                        break;
                    }
                }
                if !in_bounds {
                    counts.out_of_bounds += 1;
                    // Source GetHiveMindCommands invokes Squad.Move(home)
                    // only when no squad member still has target coordinates.
                    if !squad.members.iter().any(|&ship_id|
                        state.combat.ship_body(ship_id)
                            .is_some_and(|body| body.motion.has_target_coordinates)
                    ) {
                        home.push((index, owner));
                    }
                    continue;
                }
                // Network admission is bounded, but the source timer must
                // still inspect later squads for local return-home orders.
                // Validate enemy routing only for requests admitted this
                // pulse; exhausted-budget squads have no wire destination.
                if issue.len() < max_new_requests {
                    if squad.side != bee_side && squad.side != human_side {
                        return Err(HostSourceCommandError::InvalidSquadSide(owner));
                    }
                    issue.push((index, owner, source.opponent_id));
                }
            }
        }
        // Reuse one formation buffer across all home moves on this pulse.
        // A large battle should not allocate one Vec per squad requeue.
        let home_members = &mut scratch.home_members;
        for &(index, owner) in home.iter() {
            if self.issue_source_return_home(index, owner, home_members)? {
                counts.home_moves += 1;
            } else {
                counts.home_unreachable += 1;
            }
        }
        // Complete source validation once per World and target-side type
        // mask. Process Worlds and squads in canonical request order;
        // only the existing connection allocates/persists hashes.
        scratch.staged.clear();
        let staged = &mut scratch.staged;
        let mut cursor = 0;
        while cursor < issue.len() {
            let index = issue[cursor].0;
            let mut end = cursor + 1;
            while end < issue.len() && issue[end].0 == index { end += 1; }
            staged.clear();
            {
                let world = self.simulation.world(index)
                    .expect("validated registered source World");
                let mut batch = NativeSourceTargetingBatch::new(
                    &world.state.combat, world.state.events.roster(),
                    world.state.events.sides(),
                ).map_err(|error| HostSourceCommandError::TargetingSource {
                    owner: issue[cursor].1, error,
                })?;
                for &(_, owner, opponent_id) in &issue[cursor..end] {
                    let inputs = batch.build(owner)
                        .map_err(|error| HostSourceCommandError::TargetingSource {
                            owner, error,
                        })?;
                    staged.push((owner, opponent_id, inputs));
                }
                counts.enemy_type_scans += batch.enemy_type_scans();
                counts.enemy_type_scan_reuses +=
                    (end - cursor).saturating_sub(batch.enemy_type_scans());
            }
            for (owner, opponent_id, inputs) in staged.drain(..) {
                self.connection.request_targeting(
                    owner, inputs.ships, opponent_id, inputs.banned,
                ).map_err(HostSourceCommandError::Connection)?;
                counts.issued += 1;
            }
            cursor = end;
        }
        Ok(counts)
    }

    /// The actual source Squad.Move(startingPosition), using the same
    /// reusable authored formations, native navigation and CombatWorld as
    /// gameplay commands and rendered player movement. Never teleport
    /// or substitute a synthetic arena-center destination.
    fn issue_source_return_home(
        &mut self, index: usize, owner: SquadLifetime,
        members: &mut Vec<bees_sim::squad_movement::SquadFormationMember>,
    ) -> Result<bool, HostSourceCommandError> {
        // Return-home is the same real movement mutation as a player
        // command, but is issued on an external source timer. An inference
        // boundary at this tick must see the updated navigation state.
        self.driver.invalidate_environment(index)
            .map_err(HostSourceCommandError::DriverFailure)?;
        let world = self.simulation.world_mut(index)
            .expect("preflighted live world index");
        let state = &mut world.state;
        let squad = state.events.roster().get(owner)
            .ok_or(HostSourceCommandError::MissingSquadAuthorization(owner))?;
        let home = state.metadata.source_hivemind_starting_position(squad.side)
            .ok_or(HostSourceCommandError::MissingSquadAuthorization(owner))?;
        let fail = |error| HostSourceCommandError::SourceOrder { owner, error };
        let inputs = state.metadata.strategy_inputs(
            &state.combat, state.events.roster(), owner, None,
        ).map_err(fail)?;
        let order = bees_gameplay::level_inputs::native_squad_order_from_catalog(
            &state.combat, squad, state.metadata.targeting_ship_catalog(),
            inputs.formation, None, None,
            |id| state.metadata.stored_formation_offset(id),
            |id| state.metadata.current_path_clearance(id),
            members,
        ).map_err(fail)?;
        let asteroids = state.metadata.collision_asteroids_enabled();
        let navigation = state.metadata.navigation_mut();
        let static_changed = state.combat.static_navigation_needs_refresh(navigation);
        state.combat.refresh_world_navigation(navigation, static_changed, asteroids)
            .map_err(|error| fail(error.into()))?;
        bees_sim::squad_movement::issue_squad_move(
            &mut state.combat, navigation, order.members, home,
            inputs.formation,
        ).map(|result| result.is_some())
            .map_err(|error| fail(error.into()))
    }

    /// Nonblocking socket pump for BOTH graphical and headless callers.
    /// Call between shared simulation windows, with a caller-bounded event
    /// budget. Network I/O stays on the worker; outcome ownership stays here.
    /// Returning one event at a time preserves targeting/ban obligations even
    /// if the next frame or output operation fails.
    pub fn poll_network(
        &mut self, worker: &mut crate::socket_worker::NativeSocketWorker,
    ) -> Result<Option<NativeHostSocketEvent>, HostNetworkError> {
        self.checkpoint_prepared_outcomes().map_err(HostNetworkError::Connection)?;
        let transport = (|| {
            worker.queue_pending_stores(&self.connection)?;
            worker.poll_event()
        })();
        let event = match transport {
            Ok(event) => event,
            Err(error) => return Err(self.retire_transport_after_error(error)),
        };
        match event {
            None => Ok(None),
            Some(crate::socket::HiveMindSocketEvent::SetupAccepted { request_hash, server_game_id }) =>
                Ok(Some(NativeHostSocketEvent::SetupAccepted { request_hash, server_game_id })),
            Some(crate::socket::HiveMindSocketEvent::ServerFrame { request_hash, frame, .. }) => {
                let delivery = self.receive_frame(&frame).map_err(HostNetworkError::Connection)?;
                let unhandled_frame = delivery.is_none().then(|| frame.clone());
                Ok(Some(NativeHostSocketEvent::ServerFrame {
                    request_hash, delivery, unhandled_frame, raw_frame: frame,
                }))
            }
        }
    }

    fn retire_transport_after_error(
        &mut self, error: crate::socket_worker::NativeSocketWorkerError,
    ) -> HostNetworkError {
        let (unresolved_requests, retirement_error) =
            match self.connection.retire_socket() {
                Ok(hashes) => (hashes, None),
                Err(error) => (Vec::new(), Some(error)),
            };
        HostNetworkError::Transport {
            error, unresolved_requests, retirement_error,
        }
    }

    /// Native gameplay network pump. An accepted GetMatchupStrategy reply
    /// continues to source-built GetStrategy with the ORIGINAL opponent
    /// identity. The one connection still owns its hashes and reservations;
    /// the socket worker holds only bounded send flow-control.
    ///
    /// Call between simulation windows in lieu of poll_network when using
    /// source-imported ordinary gameplay. The legacy poll_network remains
    /// a lower-level receive-only adapter for explicit host-controlled
    /// request sequences and independent protocol qualification.
    ///
    /// Pending requests that cannot enter a full send channel remain
    /// correlation-owned by the original session; subsequent pumps retry
    /// without minting new hashes. A source-validation failure is surfaced
    /// and must be handled by the operator, not treated as a successful
    /// strategy selection or fabricated StoreCommands credit.
    pub fn poll_network_and_continue_source_commands(
        &mut self,
        worker: &mut crate::socket_worker::NativeSocketWorker,
    ) -> Result<Option<NativeHostSocketEvent>, HostNetworkError> {
        let event = self.poll_network(worker)?;
        if let Some(NativeHostSocketEvent::ServerFrame {
            delivery: Some(NativeHiveMindFrameDelivery::Targeting(targeting)), ..
        }) = event.as_ref() {
            if let TargetingReceipt::Accepted { owner, .. } = &targeting.receipt {
                self.request_live_strategy(*owner, targeting.opponent_id)
                    .map_err(HostNetworkError::Connection)?;
            }
        }
        worker.queue_pending_hivemind_requests(&self.connection)
            .map_err(|error| self.retire_transport_after_error(error))?;
        Ok(event)
    }

    /// Pass only authenticated WebSocket frames. StoreCommands 200/409
    /// changes are persisted before the acknowledgement is returned.
    pub fn receive_frame(
        &mut self, frame: &[u8],
    ) -> Result<Option<NativeHiveMindFrameDelivery>, DurableConnectionError> {
        self.connection.receive_frame(
            &mut self.driver, &mut self.simulation, frame,
        )
    }

    pub fn request_strategy(
        &mut self, owner: SquadLifetime, enemy: Option<SquadLifetime>,
        matchup: String, shooting: String, opponent: u64,
        banned: Arc<[String]>,
    ) -> Result<GetStrategyRequest, DurableConnectionError> {
        let banned = self.driver.strategy_request_bans(&self.simulation, owner, banned.iter().cloned())
            .map_err(DurableConnectionError::GameplayRequest)?;
        let banned = add_no_enemy_strategy_bans(enemy.is_some(), banned);
        self.connection.request_strategy(
            owner, enemy, matchup, shooting, opponent, banned,
        )
    }

    /// Continue an accepted GetMatchupStrategy reply into a real
    /// GetStrategy request. Both request-local learning keys and the
    /// enemy lifecycle come from the canonical live Level, never a
    /// host-supplied string or recycled Squad.ItemId.
    ///
    /// The driver supplies all source bans from canonical Level state:
    /// composition, ClosestFriendly occupancy, live warp-gates, shared
    /// Beehive healing slots, miner/asteroid availability, and the original
    /// exported Level.ActivateMining flag. The no-target bans are included.
    /// Legacy scene exports without that flag fail closed before allocating
    /// a request hash rather than silently changing server strategy choices.
    /// The exact returned durable request goes to send_strategy on the
    /// existing socket worker; retries must use its original Hash.
    ///
    /// None means the selected enemy had no visible potential ships,
    /// matching Unity's requeue-without-command behavior.
    pub fn request_live_strategy(
        &mut self, owner: SquadLifetime, opponent: u64,
    ) -> Result<Option<GetStrategyRequest>, DurableConnectionError> {
        let Some(source) = self.driver.source_strategy_matchup_inputs(
            &mut self.simulation, owner,
        ).map_err(DurableConnectionError::GameplayRequest)? else {
            return Ok(None);
        };
        let matchup = source.matchup;
        let mut bans = self.driver.strategy_request_bans(
            &self.simulation, owner, std::iter::empty::<String>(),
        ).map_err(DurableConnectionError::GameplayRequest)?;
        bans = add_no_enemy_strategy_bans(matchup.enemy.is_some(), bans);
        self.connection.request_strategy(
            owner, matchup.enemy, matchup.matchup,
            matchup.shooting_matchup, opponent, bans,
        ).map(Some)
    }

    pub fn request_targeting(
        &mut self, owner: SquadLifetime, ships: String, opponent: u64,
        banned: impl IntoIterator<Item=String>,
    ) -> Result<GetTargetingRequest, DurableConnectionError> {
        self.connection.request_targeting(
            owner, ships, opponent, banned.into_iter().collect::<Vec<_>>().into(),
        )
    }

    /// Source Squad.MakeMatchupStrat request: never trust a caller-built
    /// Ships/Banned pair for ordinary gameplay. The Level has already
    /// determined that this squad is eligible and in bounds; preflight
    /// confirms its live lifecycle, complete roster, authored type letters
    /// and current enemy-side type bans BEFORE allocating/persisting a hash.
    /// The opposite faction side comes from the canonical two-side roster;
    /// the banned type universe is the fixed source Type A-X registry.
    ///
    /// Send the returned persisted request using NativeSocketWorker::send_targeting.
    /// Transport retries must reuse the original request/hash.
    pub fn request_source_targeting(
        &mut self, owner: SquadLifetime, opponent: u64,
    ) -> Result<GetTargetingRequest, DurableConnectionError> {
        let inputs = self.driver.targeting_request_inputs(
            &self.simulation, owner,
        ).map_err(DurableConnectionError::GameplayTargetingRequest)?;
        self.connection.request_targeting(
            owner, inputs.ships, opponent, inputs.banned,
        )
    }

    pub fn queue_outcomes(
        &mut self, batch: OutcomeBatch,
    ) -> Result<StoreCommandsRequest, DurableConnectionError> {
        self.connection.queue_outcomes(batch)
    }

    pub fn set_fleet_careers(
        &mut self, careers: Option<crate::fleet_inventory::NativeFleetStandings>,
    ) {
        self.fleet_careers = careers;
    }

    /// Borrow one immutable, live World for rendering. Only the actual
    /// active combat/physics bodies are exposed, with their exact original
    /// IDs/poses. The borrow prevents stepping or resetting this world
    /// during the render pass, without allocating a second snapshot.
    pub fn render_world(
        &self, index: usize,
    ) -> Option<NativeRenderWorldView<'_>>
    where M: NativePlayerAuthority
    {
        let world = self.simulation.world(index)?;
        Some(NativeRenderWorldView {
            world_id: world.id,
            episode_revision: world.episode_revision(),
            tick: world.tick(),
            fixed_step_seconds: self.simulation.world_fixed_step_seconds(index)?,
            terminal_result: world.state.events.latest_finalized_episode().map(|episode| episode.result),
            #[cfg(feature = "client")]
            local_held_fire_active: world.state.has_held_fire_for(0),
            point_fire_ships: world.state.point_fire_ships(),
            campaign_allows_surrender: world.state.campaign_dialogue.as_ref()
                .is_none_or(|dialogue| dialogue.allows_surrender()),
            campaign_dialogue: world.state.campaign_dialogue.as_ref().map(|dialogue| dialogue.current()),
            campaign_tactical_panel_unlocked: world.state.campaign_dialogue.as_ref()
                .is_some_and(|dialogue| dialogue.tactical_panel_unlocked()),
            campaign_dialogue_side: world.state.campaign_dialogue.as_ref().map(|dialogue| dialogue.player_side()),
            campaign_camera_ship: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.camera_subject()),
            campaign_scout_alarm: world.state.campaign_dialogue.as_ref()
                .is_some_and(|dialogue| dialogue.pluto_scout_alarm_active(world.tick())),
            pluto_scout_tutorial: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.pluto_scout_tutorial()),
            pluto_fleet_practice: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.pluto_fleet_practice()),
            pluto_reinforcements_scout: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.unselected_pluto_reinforcements_scout()),
            campaign_gunship_handoff: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.pluto_gunship_command_handoff()),
            campaign_score: world.state.metadata.campaign_score_snapshot(),
            campaign_codex: world.state.metadata.campaign_codex_classes(),
            fleet_careers: self.fleet_careers.as_ref(),
            player_match_counts: world.state.metadata.player_match_counts(),
            player_loss_types: world.state.metadata.player_loss_types(),
            player_minerals_mined: world.state.metadata.player_minerals_mined(),
            campaign_mining_capacity: world.state.metadata.campaign_mining_capacity(),
            opponent_score: world.state.metadata.opponent_score_snapshot(),
            opponent_match_counts: world.state.metadata.opponent_match_counts(),
            opponent_loss_types: world.state.metadata.opponent_loss_types(),
            opponent_minerals_mined: world.state.metadata.opponent_minerals_mined(),
            campaign_objective: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.objective_kind()),
            rescue_barges: world.state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.rescue_barges()),
            survival: world.state.events.survival_status(),
            demolition: world.state.events.demolition_status(),
            target_ship: world.state.events.target_ship_objective(),
            escort: world.state.events.escort_status(),
            reinforcement_waves_pending:
                world.state.metadata.pending_reinforcement_waves(),
            next_reinforcement_tick:
                world.state.metadata.next_reinforcement_tick(),
            last_reinforcement_tick:
                world.state.events.last_reinforcement_tick(),
            combat: &world.state.combat,
            collision_matrix: &self.simulation.rules().collision_matrix,
            roster: world.state.events.roster(),
            commands: world.state.events.commands(),
            player_authority: &world.state.metadata,
            pending_notifications:
                world.state.events.pending_notifications(),
            player_attack_markers: world.state.events.player_attack_markers(),
        })
    }

    /// Read-only world access; mutation always uses the canonical driver.
    pub fn simulation(&self)
        -> &Simulation<NativeLevelState<M, A>, NativeLevelRules>
    {
        &self.simulation
    }

    /// Model weights and result sink can be swapped/consumed between
    /// synchronous windows, never while an inference batch is in flight.
    pub fn model_mut(&mut self) -> &mut B { &mut self.model }
    pub fn sink_mut(&mut self) -> &mut S { &mut self.sink }

    pub fn terminal_observations(
        &mut self, index: usize,
    ) -> Result<Vec<bees_gameplay::level_host::NativeTerminalObservation>,
        bees_gameplay::level_host::NativeLevelSourceError<<M as NativeLevelObservationContext>::Error>>
    {
        let world = self.simulation.world(index).ok_or(
            bees_gameplay::level_host::NativeLevelSourceError::MissingRegisteredWorld,
        )?;
        self.driver.policy_boundary_observations(index, world)
    }

    /// Expose only the fail-closed persistent connection API, not its raw
    /// hash allocator or mutable session.
    pub fn connection_mut(&mut self) -> &mut DurableHiveMindConnection {
        &mut self.connection
    }

    pub fn runtime_status(&self) -> Result<NativeRuntimeStatus, NativeLevelRoutingError> {
        self.driver.runtime_status(&self.simulation, self.connection.connection())
    }

    /// True host wall seconds, world steps/s, inferred rows/s, sampled
    /// physics/model timings and live backlog gauges without step histories.
    pub fn sample_status(
        &mut self,
    ) -> Result<Option<NativeHostStatusInterval>, NativeLevelRoutingError> {
        let status = self.runtime_status()?;
        Ok(self.sampler.sample(status))
    }
}
