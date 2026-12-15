//! Native player inputs shared by the client, trace recorder, and playback.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use bees_gameplay::player_inputs::{
    NativePlayerHeldFire, NativePlayerSquadCeaseFire, NativePlayerSquadCommands, NativePlayerSquadFire,
    NativePlayerSquadMoves, NativePlayerSquadSpecial, NativePlayerSquadMatchSpeed,
    NativePlayerSquadShooting, NativePlayerSquadLockOn,
    NativePlayerSquadChase, NativePlayerSquadSelection,
};
use bees_sim::simulation::WorldId;
use bees_hivemind::session::SquadLifetime;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "input", rename_all = "snake_case")]
pub enum NativePlayerInput {
    Move(NativePlayerSquadMoves),
    Support(NativePlayerSquadCommands),
    Fire(NativePlayerSquadFire),
    HeldFire(NativePlayerHeldFire),
    CeaseFire(NativePlayerSquadCeaseFire),
    Special(NativePlayerSquadSpecial),
    MatchSpeed(NativePlayerSquadMatchSpeed),
    Shooting(NativePlayerSquadShooting),
    LockOn(NativePlayerSquadLockOn),
    Chase(NativePlayerSquadChase),
    Select(NativePlayerSquadSelection),
    PlutoFleetPractice {
        world_id: WorldId, episode_revision: u64, side: i32, sequence: u32,
        phase: bees_gameplay::campaign_dialogue::PlutoFleetPractice,
    },
    PlutoPushbackCombatReady {
        world_id: WorldId, episode_revision: u64, side: i32, sequence: u32,
    },
    /// Authenticated original-game retreat button. The canonical World
    /// opens its existing exit trigger; ships still have to fly through it.
    ActivateRetreat { world_id: WorldId, episode_revision: u64, side: i32 },
    Surrender { world_id: WorldId, episode_revision: u64, side: i32 },
}

impl NativePlayerInput {
    /// Exact submitted lifetimes for network-side authorization.
    /// A held-fire Begin carries owners; subsequent Aim/End inputs are
    /// authorized using the transport's authenticated peer gesture lease.
    pub fn squad_owners(&self) -> Option<&[SquadLifetime]> {
        match self {
            Self::Move(v) => Some(&v.squads),
            Self::Support(v) => Some(&v.squads),
            Self::Fire(v) => Some(&v.squads),
            Self::HeldFire(value) => match &value.action {
                bees_gameplay::player_inputs::NativeHeldFireAction::Begin { squads, .. } =>
                    Some(squads),
                _ => None,
            },
            Self::CeaseFire(v) => Some(&v.squads),
            Self::Special(v) => Some(&v.squads),
            Self::MatchSpeed(v) => Some(&v.squads),
            Self::Shooting(v) => Some(&v.squads),
            Self::LockOn(v) => Some(&v.squads),
            Self::Chase(v) => Some(&v.squads),
            Self::Select(v) => Some(&v.squads),
            Self::PlutoFleetPractice { .. } | Self::PlutoPushbackCombatReady { .. } |
            Self::ActivateRetreat { .. } |
            Self::Surrender { .. } => None,
        }
    }

    pub fn episode(&self) -> (WorldId, u64) {
        match self {
            Self::Move(input) => (input.world_id, input.episode_revision),
            Self::Support(input) => (input.world_id, input.episode_revision),
            Self::Fire(input) => (input.world_id, input.episode_revision),
            Self::HeldFire(input) => (input.world_id, input.episode_revision),
            Self::CeaseFire(input) => (input.world_id, input.episode_revision),
            Self::Special(input) => (input.world_id, input.episode_revision),
            Self::MatchSpeed(input) => (input.world_id, input.episode_revision),
            Self::Shooting(input) => (input.world_id, input.episode_revision),
            Self::LockOn(input) => (input.world_id, input.episode_revision),
            Self::Chase(input) => (input.world_id, input.episode_revision),
            Self::Select(input) => (input.world_id, input.episode_revision),
            Self::PlutoFleetPractice { world_id, episode_revision, .. } |
            Self::PlutoPushbackCombatReady { world_id, episode_revision, .. } |
            Self::ActivateRetreat { world_id, episode_revision, .. } |
            Self::Surrender { world_id, episode_revision, .. } => (*world_id, *episode_revision),
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct NativeTraceLevel {
    pub world_id: u64,
    pub level_id: i64,
    pub scene_sha256: String,
    pub seed: Option<u64>,
    pub episode_seeds: Option<Vec<u64>>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TraceRecord {
    PlayerInputTrace {
        schema_version: u32,
        run_config_sha256: String,
        gameplay_config_sha256: String,
        policy_manifest_sha256: Option<String>,
        levels: Vec<NativeTraceLevel>,
        #[serde(default)]
        hivemind_start_checkpoint_sha256: Option<String>,
        /// Schema6 live HiveMind requests follow rendered Level timer pulses.
        #[serde(default)]
        source_timer_rendered: bool,
    },
    /// Exact side-effecting authenticated ingress at the same physical
    /// boundary as player input. The initial connection checkpoint and
    /// source scheduler reconstruct the outgoing request identities.
    HivemindSetup { round: u64, request_hash: i64, server_game_id: i64 },
    HivemindFrame { round: u64, request_hash: i64, frame: String },
    HivemindTimer { round: u64, level_ids: Vec<i32>, before_checkpoint: bool },
    PlayerInput {
        round: u64, tick: u64, action: NativePlayerInput,
        /// Absent in old/local traces. Replayed remote orders use the
        /// original authenticated side, never the local window's side.
        #[serde(default)]
        remote_side: Option<i32>,
    },
    /// Schema4 adds a gameplay/command/faction-memory signature.
    /// Older traces have no gameplay_sha256 and remain readable.
    PhysicalStateCheckpoint {
        round: u64, world_id: u64, episode_revision: u64,
        tick: u64, sha256: String, gameplay_sha256: Option<String>,
    },
    PlayerInputTraceEnd {
        rounds: u64,
        failed_window: Option<String>,
        // Legacy trace versions did not record the window-close flag.
        // A modern partial recording is not eligible for direct playback,
        // even if its last physical checkpoint is well formed.
        #[serde(default)]
        user_closed: bool,
        policy_actions_sha256: Option<String>,
    },
}

pub struct NativeTraceInput {
    pub round: u64,
    pub tick: u64,
    pub action: NativePlayerInput,
    pub remote_side: Option<i32>,
}

pub struct NativeTraceCheckpoint {
    pub round: u64,
    pub world_id: WorldId,
    pub episode_revision: u64,
    pub tick: u64,
    pub sha256: String,
    pub gameplay_sha256: Option<String>,
}

#[derive(Debug)]
pub enum NativeTraceNetworkEvent {
    Setup { round: u64, request_hash: i64, server_game_id: i64 },
    Frame { round: u64, request_hash: i64, frame: String },
    SourceTimer { round: u64, level_ids: Vec<i32>, before_checkpoint: bool },
}

impl NativeTraceNetworkEvent {
    fn round(&self) -> u64 {
        match self {
            Self::Setup { round, .. } | Self::Frame { round, .. } |
            Self::SourceTimer { round, .. } => *round,
        }
    }
}

/// Preserve the real interleaving of multiplayer inputs and server
/// responses when a paused player window processes several network events
/// without advancing the physical round.
pub enum NativeTraceAction {
    Input(NativeTraceInput),
    Network(NativeTraceNetworkEvent),
}

impl NativeTraceAction {
    pub fn round(&self) -> u64 {
        match self {
            Self::Input(value) => value.round,
            Self::Network(value) => value.round(),
        }
    }
}

/// Source-validation and bounded-memory replay coverage; measured once
/// per file record, never in the fixed simulation step.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct NativeTraceStreamMeasurements {
    pub validated_inputs: u64,
    pub validated_checkpoints: u64,
    pub validated_network_events: u64,
    pub loaded_inputs: u64,
    pub loaded_checkpoints: u64,
    pub loaded_network_events: u64,
    pub peak_round_events: usize,
    pub largest_record_bytes: usize,
}

/// A validated trace is read only through the current battle round.
/// A first linear scan checks the complete file and its finalization before
/// gameplay startup, then seeks back to the first event. Playback retains at
/// most one lookahead record and one round of actions/checkpoints; long
/// recordings never become an unbounded in-memory input queue.
pub struct NativePlayerTrace {
    pub actions: VecDeque<NativeTraceAction>,
    pub checkpoints: VecDeque<NativeTraceCheckpoint>,
    pub end_round: u64,
    pub policy_actions_sha256: Option<String>,
    pub hivemind_start_checkpoint_sha256: Option<String>,
    pub source_timer_rendered: bool,
    reader: BufReader<File>,
    line: String,
    next: Option<TraceRecord>,
    reached_end: bool,
    measurements: NativeTraceStreamMeasurements,
}

fn trace_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

// A HiveMind trace frame is already limited to 8 MiB. Allow room for
// the surrounding record and level manifest without trusting a corrupt
// file to allocate unbounded memory before replay validation starts.
pub const MAX_TRACE_RECORD_BYTES: u64 = 16 * 1024 * 1024;

fn read_record(reader: &mut BufReader<File>, line: &mut String)
    -> io::Result<Option<TraceRecord>>
{
    line.clear();
    // BufRead::read_line alone can grow without limit on an unterminated
    // record. Take preserves the buffered reader's next-record position
    // while bounding both the validation pass and streaming playback.
    let read = reader.take(MAX_TRACE_RECORD_BYTES + 1).read_line(line)?;
    if read == 0 { return Ok(None); }
    if read as u64 > MAX_TRACE_RECORD_BYTES {
        return Err(trace_error("player trace record exceeds maximum size"));
    }
    serde_json::from_str(line).map(Some).map_err(io::Error::from)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl NativePlayerTrace {
    /// Validate the complete recorded sequence *before* accepting any
    /// gameplay inputs, without allocating one Vec per trace line.
    /// Backward-compatible schema1 traces have no physical checkpoints.
    /// Schema2 requires sampled physical checkpoints; schema3 adds final
    /// per-World coverage; schema4 includes the authoritative gameplay
    /// fingerprint in each physical checkpoint. Schema5 also captures
    /// canonical HiveMind ingress from an original connection checkpoint;
    /// it never infers server replies from recorded player movements.
    pub fn read(
        path: &Path, config_sha256: &str, gameplay_sha256: &str, expected_levels: &[NativeTraceLevel],
        expected_model: Option<&str>, expected_hivemind: bool,
    ) -> io::Result<Self> {
        let mut reader = BufReader::new(File::open(path)?);
        let mut line = String::new();
        let (schema_version, hivemind_start_checkpoint_sha256, source_timer_rendered) =
            match read_record(&mut reader, &mut line)? {
            Some(TraceRecord::PlayerInputTrace { schema_version, run_config_sha256,
                gameplay_config_sha256, policy_manifest_sha256, levels,
                hivemind_start_checkpoint_sha256, source_timer_rendered })
                if (1..=6).contains(&schema_version) &&
                    run_config_sha256 == config_sha256 &&
                    gameplay_config_sha256 == gameplay_sha256 && levels == expected_levels &&
                    policy_manifest_sha256.as_deref() == expected_model &&
                    hivemind_start_checkpoint_sha256.is_some() == expected_hivemind &&
                    hivemind_start_checkpoint_sha256.as_deref().is_none_or(valid_sha256) &&
                    (!expected_hivemind || schema_version >= 5) &&
                    (!source_timer_rendered || (schema_version >= 6 && expected_hivemind)) =>
                    (schema_version, hivemind_start_checkpoint_sha256, source_timer_rendered),
            _ => return Err(trace_error(
                "player trace does not match the offline battle configuration",
            )),
        };
        let expected_worlds = expected_levels.iter()
            .map(|level| level.world_id).collect::<HashSet<_>>();
        if expected_worlds.len() != expected_levels.len() {
            return Err(trace_error("player trace has duplicate expected World IDs"));
        }
        let largest_header = line.len();
        let data_start = reader.stream_position()?;
        let mut measurements = NativeTraceStreamMeasurements {
            largest_record_bytes: largest_header,
            ..NativeTraceStreamMeasurements::default()
        };
        let mut previous_round = 0;
        let mut saw_checkpoint = false;
        // A terminal checkpoint per World proves the complete run was
        // compared; an intermediate sample cannot certify its final steps.
        // Memory scales with world count, never with trace length.
        let mut last_checkpoint_round = HashMap::<u64, u64>::new();
        loop {
            let next_record = read_record(&mut reader, &mut line)?;
            measurements.largest_record_bytes =
                measurements.largest_record_bytes.max(line.len());
            match next_record {
                Some(TraceRecord::PlayerInput { round, tick, .. })
                    if round >= previous_round && tick <= round => {
                    previous_round = round;
                    measurements.validated_inputs += 1;
                }
                Some(TraceRecord::PhysicalStateCheckpoint {
                    round, world_id, tick, sha256, gameplay_sha256, ..
                }) if schema_version >= 2 && round >= previous_round && tick <= round &&
                    valid_sha256(&sha256) &&
                    (schema_version < 4 || gameplay_sha256.as_deref().is_some_and(valid_sha256)) &&
                    expected_worlds.contains(&world_id) => {
                    saw_checkpoint = true;
                    previous_round = round;
                    measurements.validated_checkpoints += 1;
                    last_checkpoint_round.insert(world_id, round);
                }
                Some(TraceRecord::HivemindSetup { round, request_hash, server_game_id })
                    if schema_version >= 5 && expected_hivemind &&
                        round >= previous_round && request_hash > 0 && server_game_id > 0 => {
                    previous_round = round;
                    measurements.validated_network_events += 1;
                }
                Some(TraceRecord::HivemindFrame { round, request_hash, frame })
                    if schema_version >= 5 && expected_hivemind &&
                        round >= previous_round && request_hash > 0 &&
                        frame.len() <= 8 * 1024 * 1024 &&
                        serde_json::from_str::<serde_json::Value>(&frame).is_ok() => {
                    previous_round = round;
                    measurements.validated_network_events += 1;
                }
                Some(TraceRecord::HivemindTimer { round, level_ids, .. })
                    if schema_version >= 6 && expected_hivemind && source_timer_rendered &&
                        round >= previous_round && !level_ids.is_empty() && {
                            let mut seen = HashSet::with_capacity(level_ids.len());
                            level_ids.iter().all(|id| *id > 0 && seen.insert(*id) &&
                                expected_levels.iter().any(|level|
                                    i64::from(*id) == level.level_id))
                        } => {
                    previous_round = round;
                    measurements.validated_network_events += 1;
                }
                Some(TraceRecord::PlayerInputTraceEnd {
                    rounds, failed_window: None, user_closed: false,
                    policy_actions_sha256,
                }) if rounds >= previous_round &&
                    policy_actions_sha256.is_some() == expected_model.is_some() &&
                    policy_actions_sha256.as_deref().is_none_or(valid_sha256) => {
                    if read_record(&mut reader, &mut line)?.is_some() {
                        return Err(trace_error(
                            "records follow the end of the player trace",
                        ));
                    }
                    if schema_version >= 2 && !saw_checkpoint {
                        return Err(trace_error(
                            "versioned player trace has no physical state checkpoints",
                        ));
                    }
                    if schema_version >= 3 && expected_levels.iter().any(|level|
                        last_checkpoint_round.get(&level.world_id).copied() != Some(rounds)
                    ) {
                        return Err(trace_error(
                            "player trace is missing a final physical checkpoint for a World",
                        ));
                    }
                    reader.seek(SeekFrom::Start(data_start))?;
                    return Ok(Self {
                        actions: VecDeque::new(),
                        checkpoints: VecDeque::new(),
                        end_round: rounds,
                        policy_actions_sha256,
                        hivemind_start_checkpoint_sha256,
                        source_timer_rendered,
                        reader,
                        line: String::new(),
                        next: None,
                        reached_end: false,
                        measurements,
                    });
                }
                Some(_) => return Err(trace_error(
                    "invalid, out-of-order, or failed player trace",
                )),
                None => return Err(trace_error(
                    "player trace is missing its final record",
                )),
            }
        }
    }

    pub fn measurements(&self) -> NativeTraceStreamMeasurements {
        self.measurements
    }

    /// Load only the events occurring at the caller's current physical
    /// round. The launcher must consume them before advancing simulation.
    /// Reading forward beyond this boundary would pre-allocate huge
    /// traces and lose the precise input/observation ordering.
    pub fn load_round(&mut self, round: u64) -> io::Result<()> {
        if self.actions.front().is_some_and(|entry| entry.round() < round) ||
            self.checkpoints.front().is_some_and(|entry| entry.round < round) {
            return Err(trace_error("unconsumed native trace events before round"));
        }
        if self.reached_end { return Ok(()); }
        loop {
            let record = match self.next.take() {
                Some(record) => record,
                None => read_record(&mut self.reader, &mut self.line)?
                    .ok_or_else(|| trace_error(
                        "player trace truncated after validation",
                    ))?,
            };
            let event_round = match &record {
                TraceRecord::PlayerInput { round, .. } |
                TraceRecord::PhysicalStateCheckpoint { round, .. } |
                TraceRecord::HivemindSetup { round, .. } |
                TraceRecord::HivemindFrame { round, .. } |
                TraceRecord::HivemindTimer { round, .. } => *round,
                TraceRecord::PlayerInputTraceEnd { .. } => {
                    self.reached_end = true;
                    break;
                }
                TraceRecord::PlayerInputTrace { .. } =>
                    return Err(trace_error("unexpected player trace header")),
            };
            if event_round > round {
                self.next = Some(record);
                break;
            }
            if event_round < round {
                return Err(trace_error("player trace event missed its assigned round"));
            }
            match record {
                TraceRecord::PlayerInput { round, tick, action, remote_side } => {
                    self.actions.push_back(NativeTraceAction::Input(
                        NativeTraceInput { round, tick, action, remote_side },
                    ));
                    self.measurements.loaded_inputs += 1;
                }
                TraceRecord::PhysicalStateCheckpoint {
                    round, world_id, episode_revision, tick, sha256, gameplay_sha256,
                } => {
                    self.checkpoints.push_back(NativeTraceCheckpoint {
                        round, world_id: WorldId(world_id), episode_revision, tick,
                        sha256, gameplay_sha256,
                    });
                    self.measurements.loaded_checkpoints += 1;
                }
                TraceRecord::HivemindSetup { round, request_hash, server_game_id } => {
                    self.actions.push_back(NativeTraceAction::Network(
                        NativeTraceNetworkEvent::Setup { round, request_hash, server_game_id },
                    ));
                    self.measurements.loaded_network_events += 1;
                }
                TraceRecord::HivemindFrame { round, request_hash, frame } => {
                    self.actions.push_back(NativeTraceAction::Network(
                        NativeTraceNetworkEvent::Frame { round, request_hash, frame },
                    ));
                    self.measurements.loaded_network_events += 1;
                }
                TraceRecord::HivemindTimer { round, level_ids, before_checkpoint } => {
                    self.actions.push_back(NativeTraceAction::Network(
                        NativeTraceNetworkEvent::SourceTimer {
                            round, level_ids, before_checkpoint,
                        },
                    ));
                    self.measurements.loaded_network_events += 1;
                }
                _ => unreachable!("validated trace event"),
            }
            self.measurements.peak_round_events =
                self.measurements.peak_round_events.max(
                    self.actions.len() + self.checkpoints.len(),
                );
        }
        Ok(())
    }
}
