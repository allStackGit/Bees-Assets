//! Opt-in authenticated LAN multiplayer transport for one native Level.
//!
//! Every peer is bound to the player side authenticated by its secret token.
//! Two side tokens permit opposing source-authored human players; one token
//! permits cooperative control of the local player side. The wire transport
//! submits the SAME typed NativePlayerInput as local play and replay.
//! There is no remote physics, command director, policy state or shadow roster.
//!
//! Protocol: newline-delimited JSON. Hello {kind:"hello", token}; then
//! {kind:"input", request_id:u64, action:NativePlayerInput}. The host replies
//! with kind:"input_result" and projects side-filtered kind:"world_state".
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::net::TcpListener;
use std::sync::Arc;
use rustls::ServerConfig;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bees_sim::collision::Aabb;
use bees_sim::combat_world::CombatEvent;
use bees_sim::level_discovery::DiscoveryKind;
use bees_sim::obstacle::ObstacleKind;
use bees_sim::physics::ShipShape;
use bees_sim::ship_assets::{ShipAssetCatalog, HUMAN_TARGET_TYPE, SHIP_TYPE_COUNT};
use bees_sim::geometry::Vec2;
use bees_sim::simulation::WorldId;
use bees_gameplay::player_inputs::{NativeHeldFireAction, NativePlayerHeldFire};
use bees_hivemind::session::SquadLifetime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::notification_file::NativeDiagnosticMeasurements;
use crate::player_trace::NativePlayerInput;
use crate::remote_tls::{server_tls_from_environment, RemoteSocket};
use crate::presentation::fog_visibility::{player_fog_source_radius, FogSight, FogVisibility};
use crate::presentation::{next_battle_speed, NativeRenderWorldView, BATTLE_SPEEDS};
use crate::unity_scene_snapshot::{NativeCameraMotion, NativeMusicLocation, NativeMapBackdrop};

// Four normal commanders retain their original capacity even when
// view-only observers join. Spectators have a separate bounded allocation.
const MAX_PLAYER_PEERS: usize = 4;
const MAX_SPECTATOR_PEERS: usize = 2;
// Unauthenticated TCP sockets cannot consume seats reserved for
// authenticated commanders/observers. Keep a separate short-lived
// handshake budget and the existing ten-second authentication deadline.
const MAX_UNAUTHENTICATED_PEERS: usize = 2;
const MAX_PEERS: usize =
    MAX_PLAYER_PEERS + MAX_SPECTATOR_PEERS + MAX_UNAUTHENTICATED_PEERS;
const MAX_ACCEPTS_PER_POLL: usize = 8;
const MAX_ORDERS_PER_PEER_POLL: usize = 8;
const MAX_LINE: usize = 64 * 1024;
const MAX_PENDING: usize = 4 * 1024 * 1024;
const MAX_RELIABLE_PENDING: usize = 256 * 1024;
const READ_BYTES_PER_POLL: usize = 128 * 1024;
const WRITE_BYTES_PER_FLUSH: usize = 256 * 1024;
const MAX_ORDERS_PER_POLL: usize = 64;
const MAX_PENDING_INPUT_REPLIES: usize = 256;
const STATE_EVERY_TICKS: u64 = 5;
const SPECTATOR_IDLE_STATE_EVERY_TICKS: u64 = STATE_EVERY_TICKS * 2;
// Keep a fresh replaceable state in flight during congestion without
// repeatedly encoding every intermediate World for a peer that cannot drain.
const CONGESTED_STATE_EVERY_TICKS: u64 = STATE_EVERY_TICKS * 4;
const MAX_PENDING_AUDIO_EVENTS: usize = 32;
const MAX_PENDING_SHIP_INSPECTIONS: usize = 16;
// Optional weapon-range interest is client-selected and is rechecked on
// every projected frame. Bound work independently of JSON line size.
const MAX_WEAPON_OVERLAY_SQUADS: usize = 128;
// No physical tick runs while one human faction is absent. A surviving
// commander can explicitly adjudicate a FORFEIT after this wall-clock grace.
// The grace resets on host recovery; never infer an expired timer from a
// stale or untrusted client timestamp.
const FORFEIT_GRACE: Duration = Duration::from_secs(180);

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WireInput {
    Hello {
        token: String,
        #[serde(default)] resume_session_id: Option<String>,
        #[serde(default)] spectator: bool,
    },
    /// After authenticated welcome, a new client may opt in to compressed
    /// replaceable snapshots. Old hosts never receive this variant.
    StateCompression { codec: String },
    Input { request_id: u64, action: NativePlayerInput },
    /// Transport liveness only. Runs even during a paused World and never
    /// occupies the gameplay request-ID or durable command stream.
    Ping { nonce: u64 },
    /// Replaceable presentation interest, not a physical World input.
    WeaponOverlay { request_id: u64, world_id: u64,
        episode_revision: u64, squads: Vec<SquadLifetime> },
    /// On-demand player-owned FleetShip career inspection. No gameplay
    /// command, simulation state, or enemy fleet information is sent.
    InspectShip { request_id: u64, world_id: u64,
        episode_revision: u64, ship_id: i64 },
    /// UI acknowledgment only, without an alternative gameplay clock.
    BriefingReady { request_id: u64, world_id: u64,
        episode_revision: u64, sequence: u32 },
    /// Per-connection commander admission to a two-sided dedicated match.
    /// The existing World is held at tick zero until both sides are ready.
    LobbyReady { request_id: u64, world_id: u64,
        episode_revision: u64 },
    /// Request authoritative surrender of an absent opponent. The client
    /// never supplies a victim side or a claimed absence duration.
    ClaimForfeit { request_id: u64, world_id: u64,
        episode_revision: u64 },
    /// An authenticated commander's time-control vote. Not a gameplay
    /// order: the one authoritative World simply stops advancing ticks.
    Pause { request_id: u64, world_id: u64,
        episode_revision: u64, paused: bool },
    /// Explicit single fixed-step request while this remote commander
    /// owns a live pause; it has no alternative simulation or input path.
    Step { request_id: u64, world_id: u64,
        episode_revision: u64 },
    /// Source GameMenus.ChangeGameSpeed cycles the common battle clock:
    /// 1x -> 1.5x -> 2x -> 1x, without changing physical fixed dt.
    CycleSpeed { request_id: u64, world_id: u64,
        episode_revision: u64 },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteOrder {
    pub peer: u64,
    pub side: i32,
    pub request_id: u64,
    pub action: NativePlayerInput,
    /// Adjudicated by the host after a timed opponent absence. The action
    /// itself remains the ONE canonical World surrender implementation.
    #[serde(default)]
    pub host_forfeit: bool,
}

/// One authenticated peer's gesture, independent of every other peer.
/// The native Level owns the actual live weapons keyed by the same peer ID,
/// never a duplicate target cache or independent physics simulation.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct HeldFireLease {
    peer: u64,
    side: i32,
    world_id: WorldId,
    episode_revision: u64,
    begin_request_id: u64,
}

impl HeldFireLease {
    fn matches(self, peer: u64, side: i32, input: &NativePlayerHeldFire) -> bool {
        self.peer == peer && self.side == side &&
        self.world_id == input.world_id &&
        self.episode_revision == input.episode_revision
    }

    fn release(self) -> RemoteOrder {
        RemoteOrder {
            peer: self.peer, side: self.side, request_id: 0,
            host_forfeit: false,
            action: NativePlayerInput::HeldFire(NativePlayerHeldFire {
                world_id: self.world_id,
                episode_revision: self.episode_revision,
                controller_id: self.peer,
                action: NativeHeldFireAction::End,
            }),
        }
    }
}

struct Peer {
    id: u64,
    socket: RemoteSocket,
    side: Option<i32>,
    // Spectators authenticate with independent view-only secrets for
    // their authorized faction. A side's commander token is never a
    // substitute and cannot elevate a spectator into command authority.
    spectator: bool,
    /// Capability negotiated in authenticated Hello; reset on every TCP
    /// connection. Never send this encoding to an older unmodified client.
    compressed_world_state: bool,
    last_request_id: u64,
    weapon_overlay: Option<(u64, u64, Vec<SquadLifetime>)>,
    inspect_requests: VecDeque<(u64, u64, i64, u64)>,
    incoming: Vec<u8>,
    // At most one frame is on the socket. Reliable replies queue separately
    // and are never discarded, while stale unsent state is replaceable.
    // Immutable bytes may be shared by all authorized peers receiving the
    // same source view. Only the byte cursor belongs to this TCP seat.
    outgoing: Arc<[u8]>,
    written: usize,
    writing_state: Option<SnapshotCues>,
    reliable: VecDeque<Vec<u8>>,
    reliable_bytes: usize,
    newest_state: Option<QueuedSnapshot>,
    // Ordered input receipts may be resolved later than later requests
    // because successful gameplay commands require a durable World checkpoint.
    // Hold each result behind its preceding unresolved input on THIS peer.
    input_replies: VecDeque<(u64, Option<Value>)>,
    archived_terminal: bool,
    close_after_flush: bool,
    closed: bool,
    accepted_at: Instant,
    /// Only authenticated inbound traffic renews a live TCP seat. The
    /// matching client sends transport pings even while physics is paused.
    last_inbound_at: Instant,
    /// Older terminal viewers do not transmit transport pings. Keep their
    /// pre-existing lifetime rules; idle leases apply to heartbeat peers.
    heartbeat_enabled: bool,
}

struct SnapshotCues {
    episode: (u64, u64),
    events: Arc<[Value]>,
}

struct QueuedSnapshot {
    line: Arc<[u8]>,
    cues: SnapshotCues,
}

impl Peer {
    fn snapshot_backlogged(&self, tick: u64) -> bool {
        self.writing_state.is_some() && self.written > 0 &&
            self.newest_state.is_some() &&
            tick % CONGESTED_STATE_EVERY_TICKS != 0
    }

    fn replaceable_snapshot_cues(&self, episode: (u64, u64)) -> Option<&Arc<[Value]>> {
        let outgoing = self.writing_state.as_ref().filter(|_| self.written == 0);
        outgoing.or_else(|| self.newest_state.as_ref().map(|state| &state.cues))
            .filter(|cues| cues.episode == episode && !cues.events.is_empty())
            .map(|cues| &cues.events)
    }

    fn begin_input(&mut self, request_id: u64) -> bool {
        if self.input_replies.len() >= MAX_PENDING_INPUT_REPLIES {
            return false;
        }
        self.input_replies.push_back((request_id, None));
        true
    }

    fn finish_input(&mut self, request_id: u64, message: Value) {
        let Some((_, reply)) = self.input_replies.iter_mut()
            .find(|(id, _)| *id == request_id) else { return };
        if reply.is_some() { return; }
        *reply = Some(message);
        // The client verifies strictly increasing input-result IDs.
        // Negative answers may be ready before earlier checkpointed
        // positive answers; only send the ready prefix in request order.
        while self.input_replies.front()
            .is_some_and(|(_, value)| value.is_some()) {
            let (_, response) = self.input_replies.pop_front()
                .expect("checked ready input receipt");
            let _ = self.enqueue(&response.expect("checked ready response"));
            if self.closed { break; }
        }
    }

    fn enqueue(&mut self, message: &Value) -> io::Result<()> {
        let mut data = serde_json::to_vec(message)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        data.push(b'\n');
        if data.len() > MAX_RELIABLE_PENDING ||
            self.reliable_bytes + data.len() > MAX_RELIABLE_PENDING {
            self.closed = true;
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                "remote peer cannot keep up with authoritative replies"));
        }
        self.reliable_bytes += data.len();
        self.reliable.push_back(data);
        // A terminal result or command acknowledgement must not wait behind
        // an entire unsent, replaceable world snapshot. If the socket has
        // already written part of a JSON line, it MUST finish that line
        // before sending any other payload. Otherwise the next flush may
        // start with the oldest reliable frame, without mixing framing.
        if self.written == 0 && self.writing_state.is_some() {
            // Keep the most recent unsent state for AFTER reliable replies.
            // A later snapshot may still replace it without touching TCP
            // framing or postponing a terminal receipt.
            let line = std::mem::take(&mut self.outgoing);
            let cues = self.writing_state.take().expect("unsent state owns its cues");
            if self.newest_state.is_none() {
                self.newest_state = Some(QueuedSnapshot { line, cues });
            }
        }
        Ok(())
    }

    /// State is lossy presentation data. Preserve the current partially
    /// transmitted line (TCP framing), but replace any *unsent* old state
    /// with the latest tick. Reply messages never participate in coalescing.
    fn enqueue_state(&mut self, state: QueuedSnapshot) -> bool {
        // State is already newline-delimited and bounded by the producing
        // side/privilege cache. No full-frame copy is required per peer.
        if state.line.len() > MAX_PENDING {
            self.closed = true;
            return false;
        }
        if self.writing_state.is_some() && self.written == 0 {
            self.outgoing = state.line;
            self.writing_state = Some(state.cues);
            return true;
        }
        self.newest_state.replace(state).is_some()
    }

    /// Returns application state bytes admitted to the socket/TLS layer.
    /// A partially written JSON line is always finished before another one.
    fn flush(&mut self) -> u64 {
        let mut bytes = 0u64;
        // TLS may still own encrypted output after the last JSON byte has
        // entered its bounded writer. This drain makes even idle reliable
        // receipts progress while physical simulation is paused.
        if self.socket.flush().is_err() {
            self.closed = true;
            return 0;
        }
        let mut budget = WRITE_BYTES_PER_FLUSH;
        while !self.closed && budget > 0 {
            if self.written == self.outgoing.len() {
                self.outgoing = Arc::default();
                self.written = 0;
                self.writing_state = None;
                if let Some(message) = self.reliable.pop_front() {
                    self.reliable_bytes -= message.len();
                    self.outgoing = Arc::from(message);
                } else if let Some(state) = self.newest_state.take() {
                    self.outgoing = state.line;
                    self.writing_state = Some(state.cues);
                } else {
                    if self.close_after_flush &&
                        !self.socket.has_pending_output() {
                        self.closed = true;
                    }
                    break;
                }
            }
            let end = (self.written + budget).min(self.outgoing.len());
            match self.socket.write(&self.outgoing[self.written..end]) {
                Ok(0) => { self.closed = true; break; }
                Ok(n) => {
                    self.written += n;
                    budget -= n;
                    if self.writing_state.is_some() { bytes += n as u64; }
                }
                Err(ref error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => { self.closed = true; break; }
            }
        }
        if !self.closed && self.socket.flush().is_err() {
            self.closed = true;
        }
        bytes
    }
}

/// Terminal delivery is read-only. The original World and checkpoint no
/// longer exist in this process, and the immutable run_final is the owner.
pub struct NativeArchivedBattleReceipt {
    pub session_id: String,
    /// Player sides authorized by the ORIGINAL committed host, not merely
    /// sides for which the replacement host has a credential.
    pub authorized_sides: Vec<i32>,
    /// Old receipts predate the side list. Their original checkpoint
    /// already binds the COMPLETE token map; only exact matching
    /// credentials can authenticate those legacy participants.
    pub legacy_credentials_sha256: Option<[u8; 32]>,
    // This physical match never had a player commander. Recovered
    // terminal results can be delivered only through view-only credentials.
    pub spectator_only: bool,
    pub battle_result: Value,
    pub campaign_outcome: Option<Value>,
    pub banked_minerals: Option<u64>,
    /// Observed original campaign-score delta from the committed World.
    /// Older runs omit it; never estimate score from survivor counts.
    pub campaign_score_delta: Option<i64>,
    pub scored_player_side: Option<i32>,
    pub player_score: Option<i64>,
    pub player_match_counts: Option<(u64, u64, u64)>,
    pub player_loss_types: Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>,
    pub player_minerals_mined: Option<u64>,
    pub opposing_scored_side: Option<i32>,
    pub opposing_player_score: Option<i64>,
    pub opposing_player_match_counts: Option<(u64, u64, u64)>,
    pub opposing_loss_types: Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>,
    pub opposing_minerals_mined: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RemotePlayMeasurements {
    pub connections_accepted: u64,
    /// Accepted TLS sockets, not yet authenticated to a World faction.
    #[serde(default)]
    pub encrypted_connections_accepted: u64,
    /// Successfully authenticated peers after TLS certificate/handshake.
    #[serde(default)]
    pub encrypted_peers_authenticated: u64,
    pub authenticated_peers: u64,
    /// Actual side-scoped view-only authentications, not inferred
    /// from sockets or client-declared role flags.
    #[serde(default)]
    pub authenticated_spectators: u64,
    #[serde(default)]
    pub spectator_commands_rejected: u64,
    #[serde(default)]
    pub spectator_snapshots_encoded: u64,
    /// Spectator frames omitted without dropping a source sound or
    /// starving an initial/terminal result.
    #[serde(default)]
    pub spectator_idle_frames_deferred: u64,
    pub rejected_connections: u64,
    #[serde(default)]
    pub rejected_spectator_seats: u64,
    #[serde(default)]
    pub rejected_player_seats: u64,
    #[serde(default)]
    pub rejected_handshake_slots: u64,
    pub orders_received: u64,
    /// Authenticated transport replies, independent of world snapshots.
    #[serde(default)]
    pub heartbeat_replies: u64,
    /// Dead TCP sockets cannot hold a commander seat, pause vote or
    /// manually firing weapon indefinitely after a network partition.
    #[serde(default)]
    pub idle_authenticated_peers_reaped: u64,
    pub orders_processed: u64,
    pub orders_rejected: u64,
    /// Remote direct-fire requests for MapObjects, including attempts that
    /// fail liveness, attacker-side, or authoritative fog visibility checks.
    #[serde(default)]
    pub map_object_fire_visibility_checks: u64,
    /// MapObject fire requests refused by the authoritative visibility gate.
    #[serde(default)]
    pub map_object_fire_visibility_denied: u64,
    /// Poll intervals that deferred at least one complete authenticated
    /// request to preserve throughput fairness instead of dropping its TCP seat.
    #[serde(default)]
    pub input_budget_deferred_polls: u64,
    #[serde(default)]
    pub input_buffer_peak_bytes: usize,
    /// Input receipts covered by a single authoritative host checkpoint,
    /// not merely synced to an independently replayable player trace.
    #[serde(default)]
    pub committed_input_checkpoint_batches: u64,
    #[serde(default)]
    pub committed_input_checkpoint_commands: u64,
    /// Commands refused before gameplay because the last batch still lacks
    /// a safe checkpoint boundary (for example, during HiveMind inflight).
    #[serde(default)]
    pub checkpoint_backpressure_rejections: u64,
    #[serde(default)]
    pub briefing_ready_acks: u64,
    #[serde(default)]
    pub briefing_rejected_acks: u64,
    #[serde(default)]
    pub briefing_wait_polls: u64,
    #[serde(default)]
    pub briefing_release_snapshots: u64,
    #[serde(default)]
    pub lobby_ready_acks: u64,
    #[serde(default)]
    pub lobby_ready_rejections: u64,
    #[serde(default)]
    pub lobby_wait_polls: u64,
    /// Physical ticks held while an authenticated side has no connected
    /// commander. This is a host admission gate, not another simulation.
    #[serde(default)]
    pub reconnect_wait_polls: u64,
    #[serde(default)]
    pub forfeit_claims_received: u64,
    #[serde(default)]
    pub forfeit_claims_admitted: u64,
    #[serde(default)]
    pub forfeit_claims_rejected: u64,
    #[serde(default)]
    pub commander_pause_requests: u64,
    #[serde(default)]
    pub commander_pause_rejections: u64,
    /// Time-control input from a view-only Fish Tank viewer is permitted
    /// only when there is no player-controlled faction in this World.
    #[serde(default)]
    pub spectator_pause_requests: u64,
    #[serde(default)]
    pub spectator_step_requests: u64,
    #[serde(default)]
    pub spectator_step_ticks: u64,
    #[serde(default)]
    pub spectator_speed_changes: u64,
    #[serde(default)]
    pub commander_paused_polls: u64,
    #[serde(default)]
    pub paused_input_refresh_requests: u64,
    #[serde(default)]
    pub spectator_paused_polls: u64,
    #[serde(default)]
    pub commander_step_requests: u64,
    #[serde(default)]
    pub commander_step_rejections: u64,
    #[serde(default)]
    pub commander_step_ticks: u64,
    #[serde(default)]
    pub commander_speed_changes: u64,
    #[serde(default)]
    pub commander_speed_rejections: u64,
    pub state_frames: u64,
    pub state_bytes: u64,
    pub states_superseded: u64,
    #[serde(default)]
    pub snapshot_cue_carries: u64,
    #[serde(default)]
    pub snapshot_cue_carry_drops: u64,
    /// Congested clients already had a complete unsent state behind a partial
    /// TCP frame; skipped redundant projections while preserving key updates.
    #[serde(default)]
    pub congested_snapshots_deferred: u64,
    /// Actual time spent accepting/parsing/authenticating remote inputs at
    /// fixed-tick boundaries; does not include simulation or render work.
    pub input_poll_wall_seconds: f64,
    /// Count one projection/JSON encoding per distinct authenticated
    /// (side, authority) seat, never once per cooperative peer.
    pub snapshot_unique_encoded_bytes: u64,
    /// Recipients that reused an immutable side/privilege/codec frame
    /// rather than allocating and copying an entire per-peer JSON line.
    #[serde(default)]
    pub snapshot_shared_frame_reuses: u64,
    #[serde(default)]
    pub snapshot_shared_payload_bytes_avoided: u64,
    /// Active physical roster size and ships admitted to each authorized
    /// side projection; visibility filtering remains measurable under fog.
    #[serde(default)]
    pub snapshot_active_ships: u64,
    #[serde(default)]
    pub snapshot_visible_ships: u64,
    /// Actual replacement frames submitted for compressed client seats.
    /// Original and encoded byte totals share the same frame denominator;
    /// superseded frames can be omitted before socket transmission.
    #[serde(default)]
    pub compressed_state_frames_queued: u64,
    #[serde(default)]
    pub compressed_state_raw_bytes_queued: u64,
    #[serde(default)]
    pub compressed_state_wire_bytes_queued: u64,
    #[serde(default)]
    pub compressed_state_encoding_wall_seconds: f64,
    #[serde(default)]
    pub asteroid_pieces_projected: u64,
    #[serde(default)]
    pub asteroid_pieces_fog_culled: u64,
    pub snapshot_projection_wall_seconds: f64,
    #[serde(default)]
    pub weapon_status_slots_projected: u64,
    #[serde(default)]
    pub beacon_alert_grid_candidates: u64,
    #[serde(default)]
    pub beacon_alert_hull_tests: u64,
    #[serde(default)]
    pub beacon_alert_grid_cells_indexed: u64,
    #[serde(default)]
    pub beacon_alert_grid_buckets_reused: u64,
    #[serde(default)]
    pub weapon_overlay_requests: u64,
    /// On-demand, authority-checked native FleetShip inspections, separate
    /// from full-frame projection and physical simulation throughput.
    #[serde(default)]
    pub ship_inspection_requests: u64,
    #[serde(default)]
    pub ship_inspection_replies: u64,
    #[serde(default)]
    pub fleet_career_inspection_samples: u64,
    #[serde(default)]
    pub weapon_overlay_geometry_queries: u64,
    #[serde(default)]
    pub weapon_overlay_visible_contacts: u64,
    #[serde(default)]
    pub weapon_overlay_obstructed_contacts: u64,
    #[serde(default)]
    pub command_target_markers_projected: u64,
    #[serde(default)]
    pub point_fire_markers_projected: u64,
    #[serde(default)]
    pub attached_bombs_projected: u64,
    /// Includes only enqueue and nonblocking write attempts made during
    /// snapshot broadcast, not later terminal drain or reliable replies.
    pub snapshot_socket_wall_seconds: f64,
    /// Final side-filtered state bytes drained after the last physical tick.
    pub terminal_drain_wall_seconds: f64,
    /// Connected peers whose terminal state remained queued at the drain deadline.
    pub terminal_state_pending_peers: usize,
    /// Complete Level outcomes queued on the reliable channel after the
    /// battle finalization boundary, not inferred from presentation frames.
    pub battle_result_receipts: u64,
    /// One-time read-only previous-session archive work, separate from
    /// current-battle commands, snapshots, and physics throughput.
    #[serde(default)]
    pub archived_receipts_loaded: u64,
    #[serde(default)]
    pub archived_terminal_receipts_sent: u64,
    #[serde(default)]
    pub archived_campaign_receipts_sent: u64,
    pub interrupted_battle_notices: u64,
    pub disconnected_peers: u64,
    /// A previously checkpointed host incarnation was resumed on this
    /// authoritative World without reusing its dead TCP sockets.
    pub recovered_sessions: u64,
    pub recovered_peer_connections: u64,
    /// New player authentications after checkpointed host recovery,
    /// distinct from sockets lost during the original process restart.
    #[serde(default)]
    pub post_recovery_authenticated_peers: u64,
    pub recovered_held_fire_releases: u64,
    pub held_fire_requests: u64,
    pub held_fire_rejected: u64,
    pub held_fire_disconnect_releases: u64,
    pub held_fire_no_live_weapons_releases: u64,
    pub concurrent_held_fire_peak: usize,
    /// Work for side-filtered snapshots, never physics or policy perception.
    /// Includes only distinct side snapshots, not repeated cooperative peers.
    pub fog_visibility_queries: u64,
    pub fog_visibility_candidate_checks: u64,
    pub fog_visibility_sources_indexed: u64,
    pub fog_visibility_grid_queries: u64,
    /// Measured CPU wall time and construction calls for source-vision
    /// query views (not a derived utilization estimate).
    #[serde(default)]
    pub fog_query_views_built: u64,
    #[serde(default)]
    pub fog_query_view_build_wall_seconds: f64,
    /// Actual side-scoped visibility views omitted on quiet physical ticks.
    /// Counts skipped allocations/index preparations, not estimated time.
    #[serde(default)]
    pub fog_query_views_skipped_no_output: u64,
    /// Side-scoped fog indexes not built because the authored battle
    /// exposes all ships. Count actual avoided constructions, not CPU time.
    #[serde(default)]
    pub fog_query_views_skipped_clear_sight: u64,
    /// Source-authored shrinking vision masks, sampled only for connected sides.
    pub fog_fading_source_ticks: u64,
    pub fog_fading_sources_peak: usize,
    pub audio_events_queued: u64,
    pub audio_events_dropped: u64,
    /// Physical WeaponFired events whose shots had already retired before
    /// the host projected the current tick. These preserve a real launch
    /// cue without resurrecting a projectile or fabricating an impact.
    #[serde(default)]
    pub retired_weapon_launch_cues: u64,
    /// A real ship death displaced one cosmetic projectile cue when a
    /// busy battle had already filled its fixed outbound event budget.
    pub ship_deaths_prioritized: u64,
    /// Presentation-only physical hits admitted and discarded by LAN cue budget.
    pub combat_impacts_queued: u64,
    pub combat_impacts_dropped: u64,
    #[serde(default)]
    pub asteroid_plumes_queued: u64,
    #[serde(default)]
    pub asteroid_plumes_dropped: u64,
}

/// Transport ownership carried in the SAME durable host transaction as
/// the actual World. Sockets are intentionally not recoverable: a crashed
/// host must require a fresh authentication, and old held-fire controllers
/// are released through the regular authoritative input dispatcher.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRemotePlayRecoveryCheckpoint {
    schema_version: u32,
    host_session_id: String,
    side_credentials_sha256: [u8; 32],
    // This checkpoint's exact authoritatively selected seat class. Older
    // checkpoints lack these fields and recover under the original World
    // permissions, never under a client-provided role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spectator_only_host: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    spectator_credentials_sha256: Option<[u8; 32]>,
    next_peer: u64,
    connected_peers: usize,
    held_fire: Vec<HeldFireLease>,
    pending_releases: Vec<RemoteOrder>,
    measurements: RemotePlayMeasurements,
}

fn credential_digest(tokens: &HashMap<i32, String>) -> [u8; 32] {
    let mut sorted = tokens.iter().collect::<Vec<_>>();
    sorted.sort_unstable_by_key(|entry| *entry.0);
    let mut digest = Sha256::new();
    for (side, secret) in sorted {
        digest.update(side.to_le_bytes());
        digest.update((secret.len() as u64).to_le_bytes());
        digest.update(secret.as_bytes());
    }
    digest.finalize().into()
}

/// Host-owned private token files keep multiplayer secrets out of both
/// packaged releases and process environment strings. The exact same token
/// validation applies to legacy inline JSON and disk-backed credentials.
fn read_private_remote_tokens(path: &Path, label: &str)
    -> io::Result<HashMap<i32, String>>
{
    #[cfg(windows)]
    bees_private_permissions::protect_private_file(path)?;
    let (metadata, raw) = crate::private_file::read_bounded_regular_file(path, 4096, label)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                format!("{label} must not be readable by group or other users")));
        }
    }
    serde_json::from_slice(&raw).map_err(|error|
        io::Error::new(io::ErrorKind::InvalidInput,
            format!("{label} has invalid JSON token mapping: {error}")))
}

pub struct NativeRemotePlay {
    listener: TcpListener,
    /// Transport encryption does not alter authenticated player authority,
    /// owned World commands, or the durable host recovery checkpoint.
    tls: Option<Arc<ServerConfig>>,
    // Identifies this one authoritative host session across TCP reconnects.
    // A restarted process cannot silently claim to resume a different
    // physical World just because it uses the same player-side tokens.
    host_session_id: String,
    recovered_session: bool,
    // Read-only terminal listener: authenticate old session identities but
    // never admit new gameplay commands without an authoritative World.
    archive_only: bool,
    // A source-authored AI-vs-AI World has no commander seats. Keep
    // spectator credentials independent, and do not let a player token
    // grant time control or unblock a nonexistent player lobby.
    spectator_only_host: bool,
    // Immutable authored session length, used only to annotate physical
    // episode revisions in Fish Tank snapshots. The Level owns resets.
    spectator_series_episodes: u32,
    spectator_series_sides: [i32; 2], // Bees, Humans
    spectator_series_history: Option<crate::presentation::FishTankScore>,
    // Cached presentation-only projection of the original durable
    // EpisodeFinal sink; not command authority or game result ownership.
    // [finished, Bees wins, Human wins, draws]
    spectator_series_results: [u64; 4],
    /// A graphical local host already owns its own briefing pacing.
    /// Only dedicated LAN hosting needs remote viewer acknowledgment.
    dedicated_briefing_gate: bool,
    side_tokens: HashMap<i32, String>,
    spectator_tokens: HashMap<i32, String>,
    archived_receipts: HashMap<String, NativeArchivedBattleReceipt>,
    peers: Vec<Peer>,
    next_peer: u64,
    last_state: Option<(u64, u64)>,
    last_published_briefing: Option<(i32, u32)>,
    local_briefing_ack: Option<(WorldId, u64, u32)>,
    // A newly authenticated player needs the next authoritative snapshot
    // immediately, even if the fixed tick is between normal state pulses.
    force_initial_state: bool,
    // Cosmetic cues only, not a duplicate gameplay event store.
    pending_audio: HashMap<i32, Vec<Value>>,
    /// A pause-state broadcast can repeat the same physical tick.
    /// Consume its audio events once, regardless of extra UI snapshots.
    last_audio_tick: Option<(u64,u64,u64)>,
    // Each authenticated side has only presentation vision masks; no
    // second gameplay visibility or historical enemy positions are stored.
    fog_by_side: HashMap<i32, RemoteFogSight>,
    /// Reused scratch storage for side-authorized Beacon proximity snapshots.
    beacon_alert_workspace: crate::presentation::BeaconAlertWorkspace,
    music_location: Option<NativeMusicLocation>,
    activate_audio: bool,
    /// Public source map identity shared by every authenticated spectator
    /// and player; never coupled to independently changing soundtrack.
    map_background: Option<NativeMapBackdrop>,
    /// Authored Map.MinZoom/MaxZoom; presentation metadata, not player authority.
    camera_zoom: Option<(f32, f32)>,
    camera_motion: Option<NativeCameraMotion>,
    /// Source Stage.UseMouseScrolling default, never a remote command.
    camera_edge_scrolling: Option<bool>,
    held_fire: HashMap<u64, HeldFireLease>,
    pending_releases: Vec<RemoteOrder>,
    /// Per-connection source briefing acknowledgment, never gameplay.
    briefing_ready: HashMap<u64,(u64,u64,u32)>,
    /// Pure transport admission for the current World episode. Readiness
    /// belongs to authenticated live peer IDs and is never replayed or
    /// persisted as gameplay; restart requires both sides to rejoin.
    lobby_episode: Option<(u64, u64)>,
    lobby_ready_peers: HashSet<u64>,
    /// Only the currently absent side and host-monotonic timestamp. This
    /// is not persisted as game state; reconnect/recovery renews the grace.
    forfeit_absence: Option<(i32, Instant)>,
    forfeit_announced: bool,
    /// Cooperative human peers pause the same World, never its renderer
    /// or an independent simulation. Their votes expire on episode change
    /// and disconnect, with no durable replay/gameplay side effects.
    pause_episode: Option<(u64, u64)>,
    pause_peers: HashSet<u64>,
    /// At most one admitted step on the active authoritative World.
    /// The requesting pause owner must remain connected until execution.
    paused_step_owner: Option<u64>,
    /// Original authored Stage.TimeScale is the initial host clock.
    /// Player speed changes override only presentation pacing.
    source_game_speed: f32,
    game_speed_override: Option<u8>,
    measurements: RemotePlayMeasurements,
}

impl NativeRemotePlay {
    pub fn from_environment(local_side: i32, dedicated: bool)
        -> io::Result<Option<Self>> {
        let Ok(address) = std::env::var("BEES_NATIVE_REMOTE_LISTEN") else {
            return Ok(None);
        };
        // One token keeps the original cooperative single-side mode.
        // Explicit side tokens enable independently authenticated human
        // players only where the imported Level actually grants each
        // side source player control.
        let side_file = std::env::var_os("BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE");
        let inline_sides = std::env::var("BEES_NATIVE_REMOTE_SIDE_TOKENS").ok();
        let old_token = std::env::var("BEES_NATIVE_REMOTE_TOKEN").ok();
        let supplied = usize::from(side_file.is_some()) +
            usize::from(inline_sides.is_some()) + usize::from(old_token.is_some());
        if supplied != 1 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "choose exactly one remote commander credential source: token file, side JSON, or legacy token"));
        }
        let side_tokens: HashMap<i32, String> = if let Some(path) = side_file {
            read_private_remote_tokens(
                Path::new(&path), "BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE",
            )?
        } else if let Some(raw) = inline_sides {
            serde_json::from_str(&raw).map_err(|error|
                io::Error::new(io::ErrorKind::InvalidInput,
                    format!("invalid BEES_NATIVE_REMOTE_SIDE_TOKENS: {error}")))?
        } else {
            HashMap::from([(local_side, old_token.expect("one source selected"))])
        };
        if side_tokens.is_empty() || side_tokens.len() > 2 ||
            side_tokens.iter().any(|(&side, token)|
                !(1..=2).contains(&side) || token.len() < 24 ||
                token.len() > 256 || token.chars().any(|ch| ch.is_control())) ||
            { let unique: HashSet<_> = side_tokens.values().collect();
              unique.len() != side_tokens.len() }
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "remote player sides must be 1 or 2 with unique 24-256 character tokens"));
        }
        // Viewers still receive only their own faction's existing
        // fog-filtered projection. They MUST have independent credentials,
        // not a commander token with an opt-in client-side "read only" flag.
        let spectator_file =
            std::env::var_os("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE");
        let inline_spectators =
            std::env::var("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS").ok();
        if spectator_file.is_some() && inline_spectators.is_some() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "choose spectator credentials from a private file or inline JSON, not both"));
        }
        let spectator_tokens: HashMap<i32, String> =
            if let Some(path) = spectator_file {
                read_private_remote_tokens(
                    Path::new(&path), "BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE",
                )?
            } else if let Some(raw) = inline_spectators {
                serde_json::from_str(&raw).map_err(|error|
                    io::Error::new(io::ErrorKind::InvalidInput,
                        format!("invalid BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS: {error}")))?
            } else {
                HashMap::new()
            };
        if spectator_tokens.len() > 2 ||
            spectator_tokens.iter().any(|(&side, token)|
                !(1..=2).contains(&side) || !side_tokens.contains_key(&side) ||
                !(24..=256).contains(&token.len()) ||
                token.chars().any(|ch| ch.is_control())) ||
            spectator_tokens.values().collect::<HashSet<_>>().len() != spectator_tokens.len() ||
            spectator_tokens.values().any(|secret|
                side_tokens.values().any(|player| player == secret))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "spectator credentials require unique 24-256 character view-only tokens for existing commander sides"));
        }
        let mut session_nonce = [0u8; 16];
        getrandom::getrandom(&mut session_nonce)
            .map_err(|error| io::Error::new(io::ErrorKind::Other,
                format!("native multiplayer host session entropy unavailable: {error}")))?;
        let host_session_id = session_nonce.iter()
            .map(|byte| format!("{byte:02x}")).collect::<String>();
        let tls = server_tls_from_environment()?;
        let listener = TcpListener::bind(&address)?;
        listener.set_nonblocking(true)?;
        let mut configured_sides = side_tokens.keys().copied().collect::<Vec<_>>();
        configured_sides.sort_unstable();
        let mut spectator_sides = spectator_tokens.keys().copied().collect::<Vec<_>>();
        spectator_sides.sort_unstable();
        println!("{}", json!({
            "kind": "native_remote_listening",
            "address": listener.local_addr()?.to_string(),
            "max_peers": if spectator_tokens.is_empty() {
                MAX_PLAYER_PEERS + MAX_UNAUTHENTICATED_PEERS
            } else { MAX_PEERS },
            "max_player_peers": MAX_PLAYER_PEERS,
            "max_spectator_peers": if spectator_tokens.is_empty() {
                0
            } else { MAX_SPECTATOR_PEERS },
            "max_pending_authentications": MAX_UNAUTHENTICATED_PEERS,
            "mode": if side_tokens.len() > 1 { "independent_player_sides" }
                    else { "shared_player_authority" },
            "transport": if tls.is_some() { "tls_1_2_or_later" } else { "private_network_tcp" },
            "configured_sides": configured_sides,
            "spectator_sides": spectator_sides,
        }));
        Ok(Some(Self {
            listener, tls, host_session_id, recovered_session: false,
            archive_only: false, spectator_only_host: false,
            spectator_series_episodes: 1, spectator_series_sides: [1, 2],
            spectator_series_history: None,
            spectator_series_results: [0; 4], dedicated_briefing_gate: dedicated,
            side_tokens, spectator_tokens,
            archived_receipts: HashMap::new(), peers: Vec::new(),
            next_peer: 1, last_state: None, force_initial_state: false,
            last_published_briefing: None, local_briefing_ack: None,
            pending_audio: HashMap::new(), last_audio_tick: None,
            fog_by_side: HashMap::new(),
            beacon_alert_workspace: crate::presentation::BeaconAlertWorkspace::default(),
            music_location: None, activate_audio: true,
            map_background: None, camera_zoom: None,
            camera_motion: None, camera_edge_scrolling: None,
            held_fire: HashMap::new(), pending_releases: Vec::new(),
            briefing_ready: HashMap::new(),
            lobby_episode: None, lobby_ready_peers: HashSet::new(),
            forfeit_absence: None, forfeit_announced: false,
            pause_episode: None, pause_peers: HashSet::new(),
            paused_step_owner: None,
            source_game_speed: 1.0, game_speed_override: None,
            measurements: RemotePlayMeasurements::default(),
        }))
    }

    pub fn measurements(&self) -> &RemotePlayMeasurements {
        &self.measurements
    }

    /// Called from the same authored Stage metadata used by the launcher's
    /// initial fixed-tick wall clock. No separate time-scale authority.
    pub fn set_source_game_speed(&mut self, value: f32) -> io::Result<()> {
        if !value.is_finite() || value <= 0.0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "source Stage time scale must be finite and positive"));
        }
        self.source_game_speed = value;
        Ok(())
    }

    pub fn game_speed_override(&self) -> Option<u8> {
        self.game_speed_override
    }

    fn actual_game_speed(&self) -> f32 {
        self.game_speed_override.map_or(self.source_game_speed, |index|
            BATTLE_SPEEDS[usize::from(index)])
    }

    /// Immutable identity persisted alongside an authoritative terminal
    /// receipt. A subsequent LAN host must not invent an old session ID.
    pub fn session_id(&self) -> &str {
        &self.host_session_id
    }

    /// Persist player sides authorized by the original host configuration.
    /// This grants receipt access, not proof that a side connected or won.
    pub fn authorized_sides(&self) -> Vec<i32> {
        let mut sides = self.side_tokens.keys().copied().collect::<Vec<_>>();
        sides.sort_unstable();
        sides
    }

    pub fn spectator_only(&self) -> bool {
        self.spectator_only_host
    }

    /// Reuse the authenticated nonblocking LAN protocol for committed
    /// results even when no battle is running. No World is created here.
    pub fn serve_archived_only(&mut self) {
        self.archive_only = true;
    }

    /// The launcher supplies only committed results from this game's own
    /// battle archive. No recipient can retrieve one without its original
    /// session ID and an authenticated side token for the current host.
    pub fn install_archived_receipts(
        &mut self, receipts: Vec<NativeArchivedBattleReceipt>,
    ) -> io::Result<()> {
        // Validate the entire archive admission batch before publishing
        // any receipt. A damaged later session must not leave an incomplete
        // subset available to authenticated peers or skew recovery counters.
        let mut admitted = HashMap::with_capacity(receipts.len());
        for receipt in receipts {
            if (receipt.authorized_sides.is_empty() !=
                    receipt.legacy_credentials_sha256.is_some()) ||
                (receipt.spectator_only && receipt.authorized_sides.is_empty()) ||
                receipt.authorized_sides.len() > 2 ||
                receipt.authorized_sides.iter().any(|side|
                    !(1..=2).contains(side)) ||
                receipt.authorized_sides.windows(2).any(|pair|
                    pair[0] >= pair[1]) ||
                receipt.campaign_outcome.as_ref().is_some_and(|outcome|
                    !matches!(outcome["player_side"].as_i64(), Some(1 | 2)) ||
                    (!receipt.authorized_sides.is_empty() &&
                        !receipt.authorized_sides.contains(
                            &(outcome["player_side"].as_i64().unwrap_or(0) as i32)))) ||
                receipt.session_id == self.host_session_id ||
                self.archived_receipts.contains_key(&receipt.session_id) ||
                admitted.contains_key(&receipt.session_id)
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "duplicate or active native terminal session identity"));
            }
            admitted.insert(receipt.session_id.clone(), receipt);
        }
        self.measurements.archived_receipts_loaded += admitted.len() as u64;
        self.archived_receipts.extend(admitted);
        Ok(())
    }

    /// Called before serializing the same host checkpoint that will own
    /// these commands. If persistence fails, no successful reply is sent.
    /// If persistence succeeds, these counters recover with the World.
    pub fn record_input_checkpoint(&mut self, accepted_commands: usize) {
        if accepted_commands == 0 { return; }
        self.measurements.committed_input_checkpoint_batches += 1;
        self.measurements.committed_input_checkpoint_commands += accepted_commands as u64;
    }

    pub fn record_checkpoint_backpressure(&mut self) {
        self.measurements.checkpoint_backpressure_rejections += 1;
    }

    /// Save only transport-side command ownership and cumulative counters;
    /// no World, policies or player permissions are duplicated here.
    pub fn recovery_checkpoint(
        &self, world_id: WorldId, revision: u64,
    ) -> NativeRemotePlayRecoveryCheckpoint {
        let mut held_fire = self.held_fire.values().copied()
            .filter(|lease| lease.world_id == world_id &&
                lease.episode_revision == revision)
            .collect::<Vec<_>>();
        held_fire.sort_unstable_by_key(|lease| lease.peer);
        NativeRemotePlayRecoveryCheckpoint {
            schema_version: 1,
            host_session_id: self.host_session_id.clone(),
            side_credentials_sha256: credential_digest(&self.side_tokens),
            // Ordinary commander checkpoints retain their original v1
            // serialized fields. Only a real AI-only World needs these
            // additional durable spectator authorization bindings.
            spectator_only_host: self.spectator_only_host.then_some(true),
            spectator_credentials_sha256: self.spectator_only_host
                .then(|| credential_digest(&self.spectator_tokens)),
            next_peer: self.next_peer,
            connected_peers: self.peers.iter().filter(|peer| !peer.closed).count(),
            held_fire,
            pending_releases: self.pending_releases.iter()
                .filter(|order| order.action.episode() == (world_id, revision))
                .cloned().collect(),
            measurements: self.measurements.clone(),
        }
    }

    /// Rebind a restarted listener to the actual recovered World. The
    /// previous TCP sockets are gone; release their real live gestures at
    /// the next fixed-tick input boundary, before admitting new commands.
    pub fn restore_recovery_checkpoint(
        &mut self, saved: NativeRemotePlayRecoveryCheckpoint,
        world_id: WorldId, revision: u64,
    ) -> io::Result<()> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "native remote session does not match the recovered World and side owners");
        if saved.schema_version != 1 ||
            saved.host_session_id.len() != 32 ||
            !saved.host_session_id.bytes().all(|ch|
                ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch)) ||
            saved.next_peer == 0 ||
            saved.next_peer == u64::MAX ||
            saved.connected_peers > MAX_PEERS ||
            saved.held_fire.len() > saved.connected_peers ||
            (self.spectator_only_host &&
                (!saved.held_fire.is_empty() || !saved.pending_releases.is_empty())) ||
            saved.side_credentials_sha256 != credential_digest(&self.side_tokens) ||
            saved.spectator_only_host.is_some_and(|prior|
                prior != self.spectator_only_host) ||
            saved.spectator_credentials_sha256.is_some() &&
                !self.spectator_only_host ||
            saved.spectator_only_host == Some(true) &&
                saved.spectator_credentials_sha256 !=
                    Some(credential_digest(&self.spectator_tokens)) ||
            saved.held_fire.len() > MAX_PLAYER_PEERS ||
            saved.pending_releases.len() > MAX_ORDERS_PER_POLL
        {
            return Err(invalid());
        }
        let mut previous = HashSet::new();
        for lease in &saved.held_fire {
            if lease.peer == 0 || lease.peer >= saved.next_peer ||
                !previous.insert(lease.peer) ||
                !self.side_tokens.contains_key(&lease.side) ||
                lease.world_id != world_id ||
                lease.episode_revision != revision
            {
                return Err(invalid());
            }
        }
        let mut released = HashSet::new();
        for order in &saved.pending_releases {
            if order.peer == 0 || order.peer >= saved.next_peer ||
                !released.insert(order.peer) || previous.contains(&order.peer) ||
                !self.side_tokens.contains_key(&order.side) ||
                order.request_id != 0 ||
                !matches!(&order.action,
                    NativePlayerInput::HeldFire(input) if
                        input.world_id == world_id &&
                        input.episode_revision == revision &&
                        input.controller_id == order.peer &&
                        matches!(&input.action, NativeHeldFireAction::End))
            {
                return Err(invalid());
            }
        }
        // Every lease represented a peer-owned active weapon at the
        // checkpoint. Its socket did not survive the process, so End must
        // be applied against the restored CombatWorld, not a fresh World.
        let mut releases = saved.pending_releases;
        for lease in saved.held_fire {
            releases.push(lease.release());
        }
        self.host_session_id = saved.host_session_id;
        self.recovered_session = true;
        self.next_peer = saved.next_peer;
        self.pending_releases = releases;
        // The recovered World retains its authored cue. The old TCP
        // peers cannot acknowledge on behalf of newly authenticated ones.
        self.briefing_ready.clear();
        self.local_briefing_ack = None;
        self.last_published_briefing = None;
        self.lobby_episode = None;
        self.lobby_ready_peers.clear();
        self.forfeit_absence = None;
        self.forfeit_announced = false;
        self.pause_peers.clear();
        self.pause_episode = None;
        self.paused_step_owner = None;
        self.last_audio_tick = None;
        self.measurements = saved.measurements;
        self.measurements.held_fire_disconnect_releases += previous.len() as u64;
        self.measurements.disconnected_peers += saved.connected_peers as u64;
        self.measurements.recovered_sessions += 1;
        self.measurements.recovered_peer_connections += saved.connected_peers as u64;
        self.measurements.recovered_held_fire_releases += previous.len() as u64;
        self.last_state = None;
        self.force_initial_state = true;
        Ok(())
    }

    /// The authored Level selects music, never a network client's request.
    pub fn set_map_background(&mut self, background: Option<NativeMapBackdrop>) {
        self.map_background = background;
    }

    pub fn set_music_location(&mut self, location: Option<NativeMusicLocation>) {
        self.music_location = location;
    }

    pub fn set_game_audio_enabled(&mut self, enabled: bool) {
        self.activate_audio = enabled;
        if !enabled { self.music_location = None; }
    }

    /// Set once from the validated authored Level, including after process
    /// recovery; peer reconnects receive it in normal replaceable snapshots.
    pub fn set_camera_zoom_limits(&mut self, limits: Option<(f32, f32)>) {
        self.camera_zoom = limits.filter(|(min, max)|
            min.is_finite() && max.is_finite() && *min > 0.0 && *max >= *min);
    }

    pub fn set_camera_motion(&mut self, motion: Option<NativeCameraMotion>) {
        self.camera_motion = motion;
    }

    pub fn set_camera_edge_scrolling(&mut self, enabled: Option<bool>) {
        self.camera_edge_scrolling = enabled;
    }

    pub fn configured_sides(&self) -> impl Iterator<Item = i32> + '_ {
        self.side_tokens.keys().copied()
    }

    /// Set once, before admitting peers, when the actual native Level
    /// contains no user-controlled squads. The side map still binds this
    /// host's durable session identity; only separately authenticated
    /// spectator seats can enter its live World.
    pub fn require_spectator_only(&mut self) -> io::Result<()> {
        if self.spectator_tokens.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "AI-vs-AI hosting requires independent spectator credentials"));
        }
        if self.peers.iter().any(|peer| peer.side.is_some()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "cannot change remote authority after authentication"));
        }
        self.spectator_only_host = true;
        let mut spectator_sides = self.spectator_tokens.keys().copied().collect::<Vec<_>>();
        spectator_sides.sort_unstable();
        println!("{}", json!({
            "kind": "native_remote_spectator_only",
            "spectator_sides": spectator_sides,
        }));
        Ok(())
    }

    /// Record the authored AI-only session length before admitting viewers.
    /// This is presentation metadata, not a second scheduler or episode
    /// counter: every episode still comes from the one CombatWorld reset.
    pub fn configure_spectator_series(
        &mut self, episodes: u32, sides: [i32; 2],
        history: Option<crate::presentation::FishTankScore>,
    ) -> io::Result<()> {
        if !self.spectator_only_host || !(1..=64).contains(&episodes) ||
            !matches!(sides, [1, 2] | [2, 1]) ||
            self.peers.iter().any(|peer| peer.side.is_some())
        {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                "Fish Tank series needs 1..64 episodes and spectator-only authority"));
        }
        self.spectator_series_episodes = episodes;
        self.spectator_series_sides = sides;
        self.spectator_series_history = history;
        Ok(())
    }

    /// Rehydrate/reconcile the Fish Tank score directly from committed
    /// EpisodeFinal counters, including after durable host recovery.
    /// No score prediction, separate tally, or per-client game state.
    pub fn refresh_spectator_series_results(
        &mut self, observed: &NativeDiagnosticMeasurements,
    ) -> io::Result<()> {
        if !self.spectator_only_host { return Ok(()); }
        let crate::presentation::FishTankScore { bees, humans, draws } =
            crate::presentation::FishTankScore::from_ledger(observed, self.spectator_series_sides);
        if observed.episodes_finished > u64::from(self.spectator_series_episodes) ||
            observed.victories_by_side.keys().any(|&side| !matches!(side, 1 | 2)) ||
            bees.checked_add(humans).and_then(|wins| wins.checked_add(draws))
                != Some(observed.episodes_finished)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                "Fish Tank progress disagrees with the authoritative EpisodeFinal ledger"));
        }
        self.spectator_series_results =
            [observed.episodes_finished, bees, humans, draws];
        Ok(())
    }

    fn spectator_series_scoreboard(&self, view: &NativeRenderWorldView<'_>) -> Option<Value> {
        if !self.spectator_only_host { return None; }
        let [completed, bees, humans, draws] = self.spectator_series_results;
        let mut score = json!({
            "episode": view.episode_revision.saturating_add(1).min(u64::from(self.spectator_series_episodes)),
            "total": self.spectator_series_episodes,
            "completed": completed,
            "bees_wins": bees,
            "human_wins": humans,
            "draws": draws,
        });
        if let Some(history) = self.spectator_series_history {
            let total = history.with_series(crate::presentation::FishTankScore { bees, humans, draws });
            score["all_runs"] = json!({
                "bees_wins": total.bees, "human_wins": total.humans, "draws": total.draws,
            });
        }
        Some(score)
    }

    /// Poll at the authoritative world's fixed-tick boundary. An expired
    /// episode cannot retain a peer's old gesture lease. Disconnect releases
    /// are returned as canonical inputs before newly received player orders.
    pub fn poll(&mut self, world_id: WorldId, revision: u64,
                live_controllers: &[u64], briefing: Option<(i32,u32)>) -> Vec<RemoteOrder> {
        let poll_started = Instant::now();
        if self.lobby_episode != Some((world_id.0, revision)) {
            self.lobby_episode = Some((world_id.0, revision));
            self.lobby_ready_peers.clear();
            self.forfeit_absence = None;
            self.forfeit_announced = false;
            self.force_initial_state = true;
        }
        if self.pause_episode != Some((world_id.0, revision)) {
            self.pause_episode = Some((world_id.0, revision));
            self.pause_peers.clear();
            self.paused_step_owner = None;
            self.force_initial_state = true;
        }
        let mut retired_no_live = Vec::new();
        self.held_fire.retain(|&peer, lease| {
            if lease.world_id != world_id || lease.episode_revision != revision {
                return false;
            }
            if !live_controllers.contains(&peer) {
                retired_no_live.push(*lease);
                return false;
            }
            true
        });
        self.measurements.held_fire_no_live_weapons_releases +=
            retired_no_live.len() as u64;
        let mut orders = std::mem::take(&mut self.pending_releases);
        orders.retain(|order| order.action.episode() == (world_id, revision));
        // A casualty can retire the transport lease before the input
        // dispatcher has dropped its controller entry. Clear that entry
        // before accepting a replacement Begin in this same poll.
        retired_no_live.sort_unstable_by_key(|lease| lease.peer);
        orders.extend(retired_no_live.iter().map(|lease| lease.release()));
        // A still-connected player must learn that its final held weapon
        // died. Otherwise it keeps sending Aim for a retired gesture.
        // Episode turnover is already handled by the new-world snapshot.
        for peer in &mut self.peers {
            if !peer.closed && retired_no_live.iter().any(|lease| lease.peer == peer.id) {
                let _ = peer.enqueue(&json!({
                    "kind": "held_fire_released",
                    "reason": "no_live_weapons",
                }));
            }
        }
        // Defer forfeit adjudication until every socket has been polled and
        // reaped: a reconnect in this very batch defeats an earlier claim.
        let mut forfeit_claims = Vec::new();
        // A connection flood must not monopolize the authoritative game
        // tick. Unaccepted sockets remain queued by the OS.
        for _ in 0..MAX_ACCEPTS_PER_POLL {
            let (socket, _) = match self.listener.accept() {
                Ok(accepted) => accepted,
                Err(ref error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            };
            // Command acknowledgements and side-filtered state are small
            // interactive frames. Nagle buffering here would defer replies
            // despite the client's already-low-latency socket settings.
            let pending = self.peers.iter().filter(|peer|
                !peer.closed && peer.side.is_none()).count();
            let maximum = if self.spectator_tokens.is_empty() {
                MAX_PLAYER_PEERS + MAX_UNAUTHENTICATED_PEERS
            } else { MAX_PEERS };
            if self.peers.len() >= maximum ||
                pending >= MAX_UNAUTHENTICATED_PEERS ||
                socket.set_nonblocking(true).is_err() ||
                socket.set_nodelay(true).is_err()
            {
                self.measurements.rejected_connections += 1;
                if pending >= MAX_UNAUTHENTICATED_PEERS {
                    self.measurements.rejected_handshake_slots += 1;
                }
                continue;
            }
            let socket = if let Some(tls) = &self.tls {
                match RemoteSocket::server(socket, Arc::clone(tls)) {
                    Ok(connection) => connection,
                    Err(_) => {
                        self.measurements.rejected_connections += 1;
                        continue;
                    }
                }
            } else {
                RemoteSocket::plain(socket)
            };
            let id = self.next_peer;
            self.next_peer += 1;
            self.measurements.connections_accepted += 1;
            if socket.is_tls() {
                self.measurements.encrypted_connections_accepted += 1;
            }
            self.peers.push(Peer {
                id, socket, side: None, spectator: false,
                compressed_world_state: false,
                last_request_id: 0, incoming: Vec::new(),
                weapon_overlay: None, inspect_requests: VecDeque::new(),
                outgoing: Arc::default(), written: 0, writing_state: None,
                reliable: VecDeque::new(), reliable_bytes: 0,
                newest_state: None, input_replies: VecDeque::new(),
                archived_terminal: false, close_after_flush: false,
                closed: false, accepted_at: Instant::now(),
                last_inbound_at: Instant::now(),
                heartbeat_enabled: false,
            });
        }

        let mut newly_authenticated = false;
        // Count only current authenticated seats; untrusted Hello
        // messages cannot claim either class until their role-specific
        // secret has been verified by the host.
        let mut active_players = self.peers.iter().filter(|peer|
            !peer.closed && peer.side.is_some() && !peer.spectator).count();
        let mut active_spectators = self.peers.iter().filter(|peer|
            !peer.closed && peer.side.is_some() && peer.spectator).count();
        for peer in &mut self.peers {
            if peer.closed { continue; }
            // An old session receives only its immutable terminal result.
            // It may not submit orders into the replacement live World.
            if peer.archived_terminal {
                self.measurements.state_bytes += peer.flush();
                continue;
            }
            let mut peer_orders = 0;
            // Never allow an unauthenticated socket to occupy a slot forever.
            if peer.side.is_none() && peer.accepted_at.elapsed().as_secs() > 10 {
                peer.closed = true;
                continue;
            }
            let mut budget = READ_BYTES_PER_POLL;
            let mut chunk = [0u8; 8192];
            while budget > 0 {
                // Stop reading when the bounded per-peer buffer is full;
                // process complete frames before accepting more socket data.
                // Bursts of small valid commands are not oversized frames.
                let room = (MAX_LINE * 2).saturating_sub(peer.incoming.len());
                if room == 0 { break; }
                let limit = budget.min(chunk.len()).min(room);
                match peer.socket.read(&mut chunk[..limit]) {
                    Ok(0) => { peer.closed = true; break; }
                    Ok(n) => {
                        budget -= n;
                        peer.last_inbound_at=Instant::now();
                        peer.incoming.extend_from_slice(&chunk[..n]);
                        self.measurements.input_buffer_peak_bytes = self.measurements
                            .input_buffer_peak_bytes.max(peer.incoming.len());
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => { peer.closed = true; break; }
                }
            }
            if peer.side.is_some() && peer.heartbeat_enabled &&
                peer.last_inbound_at.elapsed()>=Duration::from_secs(60) {
                // A half-open socket might never report EOF. Retire it
                // through the SAME reaper as an explicit disconnect so its
                // pause vote and held-fire gesture cannot strand gameplay.
                peer.closed=true;
                self.measurements.idle_authenticated_peers_reaped+=1;
                continue;
            }
            let mut start = 0;
            while !peer.closed {
                // A legitimate burst must not disconnect a commander merely
                // because the host spent longer than usual in a tick. Leave
                // complete unprocessed lines in the bounded TCP read buffer
                // for the next fixed-tick poll, preserving request order.
                if peer.side.is_some() && (peer_orders >= MAX_ORDERS_PER_PEER_POLL ||
                    orders.len() + forfeit_claims.len() >= MAX_ORDERS_PER_POLL ||
                    peer.input_replies.len() >= MAX_PENDING_INPUT_REPLIES) {
                    if peer.incoming[start..].contains(&b'\n') {
                        self.measurements.input_budget_deferred_polls += 1;
                    }
                    break;
                }
                let Some(end) = peer.incoming[start..].iter()
                    .position(|&c| c == b'\n').map(|i| start + i) else { break };
                if end - start > MAX_LINE {
                    peer.closed = true;
                    break;
                }
                let message: Result<WireInput, _> =
                    serde_json::from_slice(&peer.incoming[start..end]);
                start = end + 1;
                match message {
                    Ok(WireInput::Hello { token, resume_session_id, spectator })
                        if peer.side.is_none() => {
                        // An AI-versus-AI source has no player command
                        // authority, even for a valid commander credential.
                        // Require an independent view-only invitation rather
                        // than promoting that secret into presentation access.
                        if self.spectator_only_host && !spectator {
                            self.measurements.rejected_connections += 1;
                            peer.closed = true;
                            break;
                        }
                        let credentials = if spectator {
                            &self.spectator_tokens
                        } else { &self.side_tokens };
                        let side = credentials.iter().find_map(|(&side, secret)|
                            constant_time_matches(secret.as_bytes(), token.as_bytes())
                                .then_some(side));
                        if let Some(side) = side {
                            let at_capacity = if spectator {
                                active_spectators >= MAX_SPECTATOR_PEERS
                            } else { active_players >= MAX_PLAYER_PEERS };
                            if at_capacity {
                                self.measurements.rejected_connections += 1;
                                if spectator {
                                    self.measurements.rejected_spectator_seats += 1;
                                } else {
                                    self.measurements.rejected_player_seats += 1;
                                }
                                peer.closed = true;
                                break;
                            }
                            // In the results-only listener there is no
                            // active World to authenticate into. Only a
                            // previously committed session can join.
                            if self.archive_only && resume_session_id.as_deref()
                                .is_none_or(|id| !self.archived_receipts.contains_key(id))
                            {
                                peer.closed = true;
                                break;
                            }
                            peer.side = Some(side);
                            peer.spectator = spectator;
                            if !spectator && self.forfeit_absence
                                .is_some_and(|(absent,_)| absent == side)
                            {
                                // A live authenticated rejoin clears the
                                // previous absence even if its new TCP seat
                                // disconnects again during this same poll.
                                self.forfeit_absence = None;
                                self.forfeit_announced = false;
                            }
                            if spectator {
                                active_spectators += 1;
                            } else { active_players += 1; }
                            self.measurements.authenticated_peers += 1;
                            if peer.socket.is_tls() {
                                self.measurements.encrypted_peers_authenticated += 1;
                            }
                            if spectator {
                                self.measurements.authenticated_spectators += 1;
                            }
                            if let Some(original) = resume_session_id.as_deref()
                                .filter(|id| *id != self.host_session_id)
                            {
                                // The peer asked for its earlier physical
                                // match, not this process's replacement
                                // World. Only a committed same-game receipt
                                // may satisfy that session identity.
                                let Some(receipt) = self.archived_receipts.get(original)
                                    .filter(|receipt|
                                        (!receipt.spectator_only || spectator) &&
                                        (receipt.authorized_sides.contains(&side) ||
                                        (!spectator &&
                                            receipt.legacy_credentials_sha256.is_some_and(|prior|
                                                prior == credential_digest(&self.side_tokens)))))
                                else {
                                    peer.closed = true;
                                    break;
                                };
                                let _ = peer.enqueue(&json!({
                                    "kind": "welcome", "protocol": 1,
                                    "mode": if spectator { "authenticated_spectator" }
                                        else { "authenticated_player_side" },
                                    "spectator": spectator, "side": side,
                                    "host_session_id": original,
                                    "recovered_host": true,
                                    "hosted_time_control": false,
                                    "state_codecs": ["lz4"],
                                }));
                                if let Some(outcome) = receipt.campaign_outcome.as_ref()
                                    .filter(|outcome| !spectator &&
                                        outcome["player_side"].as_i64()
                                            == Some(i64::from(side)))
                                {
                                    let _ = peer.enqueue(&json!({
                                        "kind": "campaign_receipt",
                                        "campaign_outcome": outcome,
                                        "banked_minerals": receipt.banked_minerals,
                                        "campaign_score_delta": receipt.campaign_score_delta,
                                    }));
                                    self.measurements.archived_campaign_receipts_sent += 1;
                                }
                                let mut result = receipt.battle_result.clone();
                                result["viewer_side"] = json!(side);
                                if spectator {
                                    if let Some(fields) = result.as_object_mut() {
                                        for name in ["player_score", "player_match_counts",
                                            "player_minerals_mined", "campaign_outcome",
                                            "banked_minerals", "campaign_score_delta"]
                                        {
                                            fields.remove(name);
                                        }
                                    }
                                }
                                let (score, counts, loss_types, mined) = if receipt.scored_player_side ==
                                    Some(side)
                                {
                                    (receipt.scored_player_side.zip(receipt.player_score),
                                     receipt.player_match_counts, receipt.player_loss_types,
                                     receipt.player_minerals_mined)
                                } else {
                                    (receipt.opposing_scored_side.zip(receipt.opposing_player_score),
                                     receipt.opposing_player_match_counts,
                                     receipt.opposing_loss_types, receipt.opposing_minerals_mined)
                                };
                                if !spectator {
                                    Self::attach_authorized_match_score(
                                        &mut result, side, score, counts, loss_types, mined,
                                    );
                                }
                                let _ = peer.enqueue(&result);
                                self.measurements.archived_terminal_receipts_sent += 1;
                                peer.archived_terminal = true;
                                peer.close_after_flush = true;
                                break;
                            }
                            newly_authenticated = true;
                            if self.recovered_session {
                                self.measurements.post_recovery_authenticated_peers += 1;
                            }
                            let _ = peer.enqueue(&json!({
                                "kind": "welcome", "protocol": 1,
                                "mode": if spectator { "authenticated_spectator" }
                                    else { "authenticated_player_side" },
                                "spectator": spectator, "side": side,
                                "host_session_id": self.host_session_id,
                                "recovered_host": self.recovered_session,
                                "hosted_time_control": self.dedicated_briefing_gate &&
                                    !self.archive_only &&
                                    (spectator == self.spectator_only_host),
                                "state_codecs": ["lz4"],
                            }));
                        } else {
                            peer.closed = true;
                        }
                    }
                    Ok(WireInput::StateCompression { codec }) if peer.side.is_some() => {
                        // Transport-only opt-in. Never changes an input
                        // request ID, physical tick, replay or campaign state.
                        if codec != "lz4" || peer.compressed_world_state {
                            peer.closed = true;
                            break;
                        }
                        peer.compressed_world_state = true;
                        peer_orders += 1;
                    }
                    Ok(WireInput::Ping { nonce }) if peer.side.is_some() => {
                        peer.heartbeat_enabled=true;
                        // Reply through the bounded reliable queue. A stalled
                        // client may drop an old state frame, never this pong.
                        // No physical tick, source timer or command replay.
                        peer_orders += 1;
                        if peer.enqueue(&json!({"kind":"pong","nonce":nonce})).is_ok() {
                            self.measurements.heartbeat_replies += 1;
                        }
                    }
                    Ok(WireInput::BriefingReady {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision, sequence,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id {
                            self.measurements.briefing_rejected_acks += 1;
                            let _ = peer.enqueue(&json!({
                                "kind":"briefing_result","request_id":request_id,
                                "processed":false,
                                "feedback":"duplicate or out-of-order briefing acknowledgment",
                            }));
                            continue;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        let valid = !peer.spectator &&
                            claimed_world == world_id.0 &&
                            claimed_revision == revision &&
                            briefing == Some((peer.side.expect("authenticated"),sequence));
                        if valid {
                            self.briefing_ready.insert(peer.id,
                                (claimed_world,claimed_revision,sequence));
                            self.measurements.briefing_ready_acks += 1;
                        } else {
                            self.measurements.briefing_rejected_acks += 1;
                        }
                        let _ = peer.enqueue(&json!({
                            "kind":"briefing_result","request_id":request_id,
                            "processed":valid,
                            "feedback":if valid {
                                "Campaign briefing acknowledged"
                            } else { "Stale or unauthorized campaign briefing" },
                        }));
                    }
                    Ok(WireInput::LobbyReady {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id {
                            self.measurements.lobby_ready_rejections += 1;
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        let accepted = self.dedicated_briefing_gate &&
                            self.side_tokens.len() == 2 && !self.archive_only &&
                            !peer.spectator && claimed_world == world_id.0 &&
                            claimed_revision == revision;
                        if accepted {
                            if self.lobby_ready_peers.insert(peer.id) {
                                self.force_initial_state = true;
                            }
                            self.measurements.lobby_ready_acks += 1;
                        } else {
                            self.measurements.lobby_ready_rejections += 1;
                        }
                        let _ = peer.enqueue(&json!({
                            "kind": "lobby_ready_result",
                            "request_id": request_id,
                            "processed": accepted,
                            "feedback": if accepted {
                                "Commander ready for the current match"
                            } else {
                                "Two-sided dedicated lobby unavailable or stale"
                            },
                        }));
                    }
                    Ok(WireInput::ClaimForfeit {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id ||
                            !peer.begin_input(request_id) {
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        self.measurements.forfeit_claims_received += 1;
                        forfeit_claims.push((
                            peer.id, peer.side.expect("authenticated forfeit caller"),
                            request_id, claimed_world, claimed_revision,
                            peer.spectator,
                        ));
                    }
                    Ok(WireInput::Pause {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision, paused,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id {
                            self.measurements.commander_pause_rejections += 1;
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        let accepted = (peer.spectator == self.spectator_only_host) &&
                            !self.archive_only && claimed_world == world_id.0 &&
                            claimed_revision == revision;
                        if accepted {
                            if peer.spectator {
                                self.measurements.spectator_pause_requests += 1;
                            }
                            let changed = if paused {
                                self.pause_peers.insert(peer.id)
                            } else {
                                self.pause_peers.remove(&peer.id)
                            };
                            if changed {
                                self.force_initial_state = true;
                                if !paused && self.paused_step_owner == Some(peer.id) {
                                    self.paused_step_owner = None;
                                }
                            }
                            self.measurements.commander_pause_requests += 1;
                        } else {
                            self.measurements.commander_pause_rejections += 1;
                        }
                        let _ = peer.enqueue(&json!({
                            "kind": "pause_result",
                            "request_id": request_id,
                            "processed": accepted,
                            "owned": self.pause_peers.contains(&peer.id),
                            "paused": !self.pause_peers.is_empty(),
                        }));
                    }
                    Ok(WireInput::Step {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id {
                            self.measurements.commander_step_rejections += 1;
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        let permitted = self.dedicated_briefing_gate &&
                            (peer.spectator == self.spectator_only_host) &&
                            !self.archive_only &&
                            claimed_world == world_id.0 &&
                            claimed_revision == revision &&
                            self.pause_peers.contains(&peer.id) &&
                            self.paused_step_owner.is_none();
                        if permitted {
                            self.paused_step_owner = Some(peer.id);
                            self.measurements.commander_step_requests += 1;
                            if peer.spectator {
                                self.measurements.spectator_step_requests += 1;
                            }
                        } else {
                            self.measurements.commander_step_rejections += 1;
                        }
                        let _ = peer.enqueue(&json!({
                            "kind": "step_result",
                            "request_id": request_id,
                            "processed": permitted,
                            "feedback": if permitted {
                                "One authoritative fixed tick admitted"
                            } else {
                                "Step requires an idle dedicated host and your own active pause"
                            },
                        }));
                    }
                    Ok(WireInput::CycleSpeed {
                        request_id, world_id: claimed_world,
                        episode_revision: claimed_revision,
                    }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id {
                            self.measurements.commander_speed_rejections += 1;
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        let accepted = (peer.spectator == self.spectator_only_host) &&
                            !self.archive_only && self.dedicated_briefing_gate &&
                            claimed_world == world_id.0 &&
                            claimed_revision == revision;
                        if accepted {
                            if peer.spectator {
                                self.measurements.spectator_speed_changes += 1;
                            }
                            let current = self.game_speed_override.map_or(self.source_game_speed,
                                |index| BATTLE_SPEEDS[usize::from(index)]);
                            self.game_speed_override = Some(next_battle_speed(current));
                            self.force_initial_state = true;
                            self.measurements.commander_speed_changes += 1;
                        } else {
                            self.measurements.commander_speed_rejections += 1;
                        }
                        let scale = self.game_speed_override.map_or(self.source_game_speed, |index|
                            BATTLE_SPEEDS[usize::from(index)]);
                        let _ = peer.enqueue(&json!({
                            "kind": "speed_result",
                            "request_id": request_id,
                            "processed": accepted,
                            "speed": scale,
                        }));
                    }
                    Ok(WireInput::WeaponOverlay { request_id, world_id: claimed_world,
                        episode_revision: claimed_revision, squads }) if peer.side.is_some() => {
                        // A spectator has no player-owned squad or private
                        // turret-interest authority. Decline this optional
                        // input before retaining an attacker-supplied list
                        // of SquadLifetimes or scanning it on each snapshot.
                        if peer.spectator {
                            peer.closed = true;
                            self.measurements.spectator_commands_rejected += 1;
                            break;
                        }
                        if request_id <= peer.last_request_id {
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        if claimed_world == world_id.0 && claimed_revision == revision {
                            // Ownership is checked against the live roster at
                            // projection, not against client assertions.
                            // Prevent an untrusted peer from retaining huge,
                            // repeated interest vectors that scale each later
                            // visibility and geometry pass independently of
                            // the bounded incoming TCP frame.
                            if squads.len() > MAX_WEAPON_OVERLAY_SQUADS {
                                peer.closed = true;
                                break;
                            }
                            let mut distinct = HashSet::with_capacity(squads.len());
                            let squads = squads.into_iter()
                                .filter(|owner| distinct.insert(*owner))
                                .collect::<Vec<_>>();
                            let interest = (claimed_world, claimed_revision, squads);
                            if !interest.2.is_empty() && peer.weapon_overlay.as_ref() != Some(&interest) &&
                                self.pause_episode == Some((claimed_world, claimed_revision)) &&
                                !self.pause_peers.is_empty()
                            {
                                // A held range overlay must appear without
                                // stepping a commander-paused battle.
                                self.force_initial_state = true;
                            }
                            peer.weapon_overlay = Some(interest);
                            self.measurements.weapon_overlay_requests += 1;
                        }
                    }
                    Ok(WireInput::InspectShip { request_id,
                        world_id: claimed_world, episode_revision: claimed_revision,
                        ship_id }) if peer.side.is_some() => {
                        if request_id <= peer.last_request_id || peer.spectator {
                            peer.closed = true;
                            if peer.spectator {
                                self.measurements.spectator_commands_rejected += 1;
                            }
                            break;
                        }
                        peer.last_request_id = request_id;
                        peer_orders += 1;
                        self.measurements.ship_inspection_requests += 1;
                        if !self.archive_only && ship_id > 0 &&
                            claimed_world == world_id.0 &&
                            claimed_revision == revision &&
                            peer.inspect_requests.len() < MAX_PENDING_SHIP_INSPECTIONS
                        {
                            peer.inspect_requests.push_back((
                                claimed_world, claimed_revision, ship_id, request_id,
                            ));
                            // The World may be paused, so an inspection must
                            // trigger its own next presentation boundary.
                            self.force_initial_state = true;
                        } else {
                            let _ = peer.enqueue(&json!({
                                "kind": "ship_inspection_result",
                                "request_id": request_id,
                                "world_id": claimed_world,
                                "episode_revision": claimed_revision,
                                "ship_id": ship_id, "processed": false, "tick": null,
                                "stats": null, "in_combat": null,
                                "career": null,
                                "minerals_mined_this_level": null,
                            }));
                            self.measurements.ship_inspection_replies += 1;
                        }
                    }
                    Ok(WireInput::Input { request_id, mut action }) if peer.side.is_some() => {
                        // No delayed/doubled request may reissue a movement
                        // or special under the same authenticated connection.
                        if request_id <= peer.last_request_id {
                            // A repeated input ID cannot be safely
                            // acknowledged ahead of its original deferred
                            // checkpoint receipt. Require a fresh peer seat.
                            self.measurements.orders_rejected += 1;
                            peer.closed = true;
                            break;
                        }
                        peer.last_request_id = request_id;
                        // Spectator credentials are not a weakened player
                        // authority: refuse every command before it reaches
                        // the canonical player-input journal or held-fire
                        // lease table. Retain the same monotonic request
                        // acknowledgment stream for malformed clients.
                        if peer.spectator {
                            if !peer.begin_input(request_id) {
                                unreachable!("input receipt capacity checked before admission");
                            }
                            peer.finish_input(request_id, json!({
                                "kind": "input_result", "request_id": request_id,
                                "processed": false,
                                "feedback": "spectator seat has no command authority",
                            }));
                            self.measurements.orders_rejected += 1;
                            self.measurements.spectator_commands_rejected += 1;
                            peer_orders += 1;
                            continue;
                        }
                        // The outer admission gate retains the complete
                        // frame in the bounded buffer while checkpointed
                        // receipts are pending. This cannot overflow here.
                        if !peer.begin_input(request_id) {
                            unreachable!("input receipt capacity was checked before admission");
                        }
                        let side = peer.side.expect("checked authenticated peer");
                        // Point fire and held fire use the same peer-scoped
                        // canonical weapon ownership. Never accept a
                        // controller identity supplied by the network.
                        if let NativePlayerInput::Fire(input) = &mut action {
                            input.controller_id = peer.id;
                        }
                        if let NativePlayerInput::HeldFire(input) = &mut action {
                            // Wire-supplied controller identifiers are never
                            // trusted. The server binds gesture identity to
                            // the authenticated TCP peer before dispatch and
                            // before the deterministic player trace records it.
                            input.controller_id = peer.id;
                            self.measurements.held_fire_requests += 1;
                            let permitted = match &input.action {
                                NativeHeldFireAction::Begin { squads, target } => {
                                    if squads.is_empty() || !target.is_finite() ||
                                        input.world_id != world_id ||
                                        input.episode_revision != revision ||
                                        self.held_fire.contains_key(&peer.id) { false }
                                    else {
                                        self.held_fire.insert(peer.id, HeldFireLease {
                                            peer: peer.id, side, world_id, episode_revision: revision,
                                            begin_request_id: request_id,
                                        });
                                        self.measurements.concurrent_held_fire_peak =
                                            self.measurements.concurrent_held_fire_peak
                                                .max(self.held_fire.len());
                                        true
                                    }
                                }
                                NativeHeldFireAction::Aim { target } =>
                                    target.is_finite() && self.held_fire.get(&peer.id)
                                        .is_some_and(|lease| lease.matches(peer.id, side, input)),
                                NativeHeldFireAction::End => {
                                    if self.held_fire.get(&peer.id)
                                        .is_some_and(|lease| lease.matches(peer.id, side, input)) {
                                        self.held_fire.remove(&peer.id);
                                        true
                                    } else { false }
                                }
                            };
                            if !permitted {
                                self.measurements.orders_rejected += 1;
                                self.measurements.held_fire_rejected += 1;
                                peer.finish_input(request_id, json!({
                                    "kind": "input_result", "request_id": request_id,
                                    "processed": false,
                                    "feedback": "held fire belongs to another player or episode",
                                }));
                                continue;
                            }
                        }
                        peer_orders += 1;
                        self.measurements.orders_received += 1;
                        orders.push(RemoteOrder {
                            peer: peer.id, side: peer.side.expect("checked authenticated peer"),
                            request_id, action, host_forfeit: false,
                        });
                    }
                    _ => { peer.closed = true; break; }
                }
            }
            if start > 0 { peer.incoming.drain(..start); }
            // Reject an oversized unterminated frame; many individually
            // valid queued commands may legitimately exceed MAX_LINE in total.
            if peer.incoming.len() > MAX_LINE &&
                !peer.incoming.contains(&b'\n') { peer.closed = true; }
            if !peer.closed { self.measurements.state_bytes += peer.flush(); }
        }
        if newly_authenticated {
            self.force_initial_state = true;
        }
        self.reap();
        // An actual reconnect arriving in this poll takes precedence over
        // a pending claim. All choices are host-authenticated and checked
        // against the same timed absence; clients cannot name the loser.
        let mut forfeit_granted = false;
        for (id, claimant, request_id, claimed_world, claimed_revision, spectator)
            in forfeit_claims
        {
            let missing_side = 3 - claimant;
            let claimant_live = self.peers.iter().any(|peer|
                peer.id == id && !peer.closed && !peer.spectator &&
                peer.side == Some(claimant));
            let opponent_live = self.peers.iter().any(|peer|
                !peer.closed && !peer.spectator &&
                peer.side == Some(missing_side));
            let admitted = !forfeit_granted && claimant_live && !opponent_live &&
                !spectator && self.dedicated_briefing_gate &&
                self.side_tokens.len() == 2 && !self.archive_only &&
                claimed_world == world_id.0 && claimed_revision == revision &&
                self.forfeit_absence.is_some_and(|(side, since)|
                    side == missing_side && since.elapsed() >= FORFEIT_GRACE);
            if admitted {
                forfeit_granted = true;
                self.measurements.forfeit_claims_admitted += 1;
                orders.push(RemoteOrder {
                    peer: id, side: missing_side, request_id, host_forfeit: true,
                    action: NativePlayerInput::Surrender {
                        world_id, episode_revision: revision, side: missing_side,
                    },
                });
            } else {
                self.measurements.forfeit_claims_rejected += 1;
                if let Some(peer) = self.peers.iter_mut().find(|peer|peer.id == id) {
                    peer.finish_input(request_id, json!({
                        "kind": "input_result", "request_id": request_id,
                        "processed": false,
                        "feedback": "Opponent has reconnected or forfeit grace is not complete",
                    }));
                }
            }
        }
        // A peer that was already firing when it disconnected must release
        // before another peer's new Begin at this same tick boundary. But
        // a newly admitted Begin from a peer that disconnected mid-poll
        // must run before THAT peer's release. Preserve each peer's order
        // while allowing an unrelated player to take over a freed squad.
        let mut before = Vec::new();
        let mut after = Vec::new();
        for release in self.pending_releases.drain(..).filter(|order|
            order.action.episode() == (world_id, revision)) {
            if orders.iter().any(|order|
                order.peer == release.peer &&
                matches!(&order.action, NativePlayerInput::HeldFire(input)
                    if matches!(&input.action, NativeHeldFireAction::Begin { .. }))) {
                after.push(release);
            } else {
                before.push(release);
            }
        }
        before.extend(orders);
        before.extend(after);
        self.measurements.input_poll_wall_seconds +=
            poll_started.elapsed().as_secs_f64();
        before
    }

    /// Only the already-authenticated campaign viewers can release the
    /// original physical World from its source briefing. A disconnected
    /// viewer cannot hold up the mission after their socket is reaped.
    /// A two-sided dedicated match cannot begin while a player is still
    /// joining or deciding whether to start. One authenticated live
    /// commander per configured side is sufficient; spectators never count.
    /// Called after poll(), so disconnected peers have already been reaped.
    pub fn lobby_waiting(&mut self, world_id: WorldId, revision: u64,
        tick: u64) -> bool
    {
        if tick != 0 || !self.dedicated_briefing_gate ||
            self.side_tokens.len() != 2 || self.archive_only || self.spectator_only_host {
            return false;
        }
        let ready = self.lobby_episode == Some((world_id.0, revision)) &&
            self.side_tokens.keys().all(|&side|
                self.peers.iter().any(|peer|
                    !peer.closed && !peer.spectator &&
                    peer.side == Some(side) &&
                    self.lobby_ready_peers.contains(&peer.id)));
        if !ready { self.measurements.lobby_wait_polls += 1; }
        !ready
    }

    /// If a two-sided match loses every live commander for a faction,
    /// withhold the NEXT physical tick until that faction reauthenticates.
    /// Existing host checkpoint and World are unchanged; no synthetic
    /// input or inferred forfeit is issued on transient network failure.
    pub fn reconnect_waiting(&mut self, tick: u64) -> bool {
        if tick == 0 || !self.dedicated_briefing_gate ||
            self.side_tokens.len() != 2 || self.archive_only || self.spectator_only_host {
            self.forfeit_absence = None;
            self.forfeit_announced = false;
            return false;
        }
        let mut missing = None;
        let mut connected = 0;
        for &side in self.side_tokens.keys() {
            if self.peers.iter().any(|peer|
                !peer.closed && !peer.spectator && peer.side == Some(side)) {
                connected += 1;
            } else {
                missing = Some(side);
            }
        }
        // Two absent sides do not adjudicate one another. Begin a new
        // grace when exactly one commander side is live, even after a
        // host crash or when both factions briefly left the session.
        let absent = if connected == 1 { missing } else { None };
        if self.forfeit_absence.map(|(side,_)|side) != absent {
            self.forfeit_absence = absent.map(|side|(side,Instant::now()));
            self.forfeit_announced = false;
        }
        if self.forfeit_absence.is_some_and(|(_,since)|
            since.elapsed() >= FORFEIT_GRACE) && !self.forfeit_announced {
            self.forfeit_announced = true;
            // This is a same-physical-tick presentation update, not a
            // phantom gameplay step or a second simulation clock.
            self.force_initial_state = true;
        }
        let waiting = connected < self.side_tokens.len();
        if waiting { self.measurements.reconnect_wait_polls += 1; }
        waiting
    }

    pub fn sync_local_campaign_briefing(&mut self, view: &NativeRenderWorldView<'_>, complete: bool) {
        self.local_briefing_ack = view.active_campaign_briefing().filter(|_| complete)
            .map(|(_, sequence)| (view.world_id, view.episode_revision, sequence));
    }

    fn pending_campaign_briefing(&self, view: &NativeRenderWorldView<'_>) -> Option<(i32, u32)> {
        let briefing @ (owner, sequence) = view.active_campaign_briefing()?;
        if self.spectator_only_host { return None; }
        if !self.dedicated_briefing_gate {
            return (self.local_briefing_ack != Some((view.world_id, view.episode_revision, sequence)))
                .then_some(briefing);
        }

        let required = (view.world_id.0, view.episode_revision, sequence);
        let mut owner_peers = self.peers.iter()
            .filter(|peer| !peer.closed && !peer.spectator && peer.side == Some(owner))
            .peekable();
        (owner_peers.peek().is_none() ||
            owner_peers.any(|peer| self.briefing_ready.get(&peer.id) != Some(&required)))
            .then_some(briefing)
    }

    pub fn campaign_briefing_waiting(&mut self, view: &NativeRenderWorldView<'_>) -> bool {
        let waiting = self.pending_campaign_briefing(view).is_some();
        if waiting && self.dedicated_briefing_gate {
            self.measurements.briefing_wait_polls += 1;
        }
        waiting
    }

    /// No repeated large idle snapshots. A newly authenticated viewer
    /// receives the usual host-fog-filtered current World on connection.
    pub fn broadcast_initial_if_pending(&mut self,
        view: &NativeRenderWorldView<'_>, bounds: Aabb)
    {
        if self.force_initial_state ||
            self.last_published_briefing != self.pending_campaign_briefing(view)
        {
            self.broadcast(view, bounds);
        }
    }

    pub fn held_fire_active(&self) -> bool { !self.held_fire.is_empty() }

    /// Queried at the host's fixed-tick boundary AFTER polling sockets.
    /// A paused host still polls and authenticates inputs but never calls
    /// CombatWorld::step. Votes are in-memory player UI state only.
    pub fn commander_paused(&mut self, world_id: WorldId, revision: u64) -> bool {
        let paused = self.pause_episode == Some((world_id.0, revision)) &&
            !self.pause_peers.is_empty();
        if paused {
            self.measurements.commander_paused_polls += 1;
            if self.spectator_only_host {
                self.measurements.spectator_paused_polls += 1;
            }
        }
        paused
    }

    /// Claim at most one normal physical tick from an active paused
    /// session. The launcher still uses its only CombatWorld::run_window
    /// path, including real HiveMind scheduling and replay receipts.
    pub fn take_paused_step(&mut self) -> bool {
        let Some(owner) = self.paused_step_owner.take() else { return false };
        if !self.pause_peers.contains(&owner) { return false; }
        self.measurements.commander_step_ticks += 1;
        if self.spectator_only_host {
            self.measurements.spectator_step_ticks += 1;
        }
        // Render the result even if that tick is not a normal every-fifth
        // multiplayer snapshot; other clients see the exact same World.
        self.force_initial_state = true;
        true
    }

    pub fn reply(&mut self, peer_id: u64, request_id: u64, result: Result<&str, &str>) {
        // Authoritative Begin rejection must revoke its provisional lease,
        // or one invalid squad selection could lock out all other clients.
        if self.held_fire.get(&peer_id).is_some_and(|lease|
            (lease.begin_request_id == request_id && result.is_err()) ||
            matches!(result, Err("No selected weapons accepted held fire"))) {
            self.held_fire.remove(&peer_id);
            self.measurements.held_fire_rejected += 1;
        }
        let Some(peer) = self.peers.iter_mut()
            .find(|peer| peer.id == peer_id && peer.side.is_some()) else { return };
        if result.is_ok() {
            self.measurements.orders_processed += 1;
            if request_id != 0 && !peer.closed && !self.pause_peers.is_empty() {
                // Replies for recoverable games arrive here after commit.
                // Publish the resulting orders at the same physical tick;
                // the paused host must not wait for simulation to resume.
                self.force_initial_state = true;
                self.measurements.paused_input_refresh_requests += 1;
            }
        } else {
            self.measurements.orders_rejected += 1;
        }
        let reply = match result {
            Ok(feedback) => json!({
                "kind": "input_result", "request_id": request_id,
                "processed": true, "feedback": feedback,
            }),
            Err(message) => json!({
                "kind": "input_result", "request_id": request_id,
                "processed": false, "feedback": message,
            }),
        };
        peer.finish_input(request_id, reply);
        self.measurements.state_bytes += peer.flush();
    }

    /// Admit object- and squad-targeted commands against the same live
    /// faction view sent to this peer. Point movement, manual aim and
    /// untargeted commands deliberately have no visibility requirement.
    /// Called only at a player input boundary, before durable recording.
    pub fn support_target_visible(&mut self, view: &NativeRenderWorldView<'_>,
        side: i32, action: &NativePlayerInput) -> bool
    {
        use bees_gameplay::player_inputs::NativePlayerSupportAction as Action;
        let (support, map_object_target) = match action {
            NativePlayerInput::Support(input) => {
                if matches!(&input.action, Action::Hold | Action::Patrol { .. }) { return true; }
                (Some(&input.action), None)
            }
            NativePlayerInput::Fire(input) if input.target_map_object_id.is_some() => {
                let Some(target) = input.target_map_object_id.filter(|_| input.target.is_none())
                    else {
                        self.measurements.map_object_fire_visibility_denied += 1;
                        return false;
                    };
                if view.demolition.is_some_and(|objective|
                    target == objective.target_map_object_id && side != objective.attacking_side) {
                    self.measurements.map_object_fire_visibility_denied += 1;
                    return false;
                }
                let Some(_) = view.combat.obstacle_body(target)
                    .filter(|body| body.active &&
                        view.combat.map_object(target).is_some_and(|object| object.health > 0))
                    else {
                        self.measurements.map_object_fire_visibility_denied += 1;
                        return false;
                    };
                (None, Some(target))
            }
            _ => return true,
        };
        let fog = view.player_authority.player_fog_of_war_enabled();
        // Do not use fading sources from another World/episode.
        if fog && self.last_state != Some((view.world_id.0, view.episode_revision)) &&
            support.is_some()
        { return false; }
        if let Some(target) = map_object_target {
            self.measurements.map_object_fire_visibility_checks += 1;
            let visible = if fog {
                view.combat.range_visible_map_objects_for_side(side)
                    .is_some_and(|ids| ids.contains(&target))
            } else {
                view.combat.range_visible_map_object_ids().contains(&target)
            };
            if !visible {
                self.measurements.map_object_fire_visibility_denied += 1;
            }
            return visible;
        }
        let sources = if fog {
            let sight = self.fog_by_side.entry(side).or_default();
            // Command admission may run before the next presentation
            // broadcast. It must independently refresh authoritative
            // source sight rather than trusting a stale query index.
            sight.advance(view, side, &mut self.measurements);
            Some(sight.sources(view, &mut self.measurements))
        } else { None };
        let mut ship_visible = |id: i64, friendly: bool, ship_type: Option<u8>| {
            let Some(ship) = view.combat.ship(id) else { return false };
            let Some(body) = view.combat.ship_body(id) else { return false };
            if ship.vitals.is_dead() || !body.active || (ship.side == side) != friendly ||
                ship_type.is_some_and(|kind| kind != ship.ship_type) {
                return false;
            }
            if view.roster.owning_squad(id).is_some_and(|owner| owns_player_side(view, owner, side)) {
                return true;
            }
            sources.as_ref().is_none_or(|sight|
                sight.covers(body.motion.position, &mut self.measurements))
        };
        match support.expect("object-targeted fire handled above") {
            Action::Attack { target } | Action::Circle { target } |
            Action::RightSwipe { target } | Action::LeftSwipe { target } |
            Action::InAndOut { target } => view.roster.get(*target).is_some_and(|squad|
                squad.members.iter().copied().any(|id| ship_visible(id, false, None))),
            Action::Guard { target } => view.roster.get(*target).is_some_and(|squad|
                squad.members.iter().copied().any(|id| ship_visible(id, true, None))),
            Action::Heal { beehive_ids } => !beehive_ids.is_empty() &&
                beehive_ids.iter().copied().all(|id| ship_visible(id, true,
                    Some(bees_sim::combat_world::BEEHIVE_TYPE))),
            Action::FullRetreat { warp_gate_id } => ship_visible(*warp_gate_id, true,
                Some(bees_sim::combat_world::WARP_GATE_TYPE)),
            Action::Mining { asteroid_id } => view.combat.mining_asteroid_position(*asteroid_id)
                .is_some_and(|point| sources.as_ref().is_none_or(|sight|
                    sight.covers(point, &mut self.measurements))),
            Action::Hold | Action::Patrol { .. } => true,
        }
    }

    pub fn broadcast(&mut self, view: &NativeRenderWorldView<'_>, bounds: Aabb) {
        // A disconnected side must not retain old live vision or resurrect
        // decaying death masks when its player authenticates again much
        // later. Keep only currently authenticated, connected side caches;
        // cooperative peers of the same side continue sharing one mask.
        let sides=self.peers.iter().filter(|peer|!peer.closed)
            .filter_map(|peer|peer.side).collect::<HashSet<_>>();
        if sides.is_empty() {
            self.pending_audio.clear();
            self.fog_by_side.clear();
            return;
        }
        let episode = (view.world_id.0, view.episode_revision);
        if self.last_state.is_some_and(|previous| previous != episode) {
            self.pending_audio.clear();
            self.fog_by_side.clear();
            self.last_audio_tick = None;
        }
        self.fog_by_side.retain(|side,_|sides.contains(side));
        self.pending_audio.retain(|side,_|sides.contains(side));
        // Source sight and death fades advance every physical tick. The
        // temporary spatial index is only built when an event or snapshot
        // needs a visibility lookup; quiet interpolation ticks allocate none.
        for &side in &sides {
            self.fog_by_side.entry(side).or_default().advance(
                view, side, &mut self.measurements,
            );
        }
        let has_events = !view.combat.events().is_empty();
        let pending_briefing = self.pending_campaign_briefing(view);
        let briefing_changed = self.last_published_briefing != pending_briefing;
        let force_view = self.last_state != Some(episode) || briefing_changed ||
            view.terminal_result.is_some() || self.force_initial_state;
        let publish_frame = force_view ||
            view.tick % STATE_EVERY_TICKS == 0;
        if !has_events && !publish_frame {
            self.measurements.fog_query_views_skipped_no_output += sides.len() as u64;
            return;
        }
        // With only view-only clients connected there is no commander
        // projection to produce on alternating idle publish ticks. Keep
        // advancing the REAL fog fade above, but avoid generating a
        // temporary vision grid or allocating any serializable World view
        // until the next spectator frame. Never skip accumulated sound,
        // first join, or a terminal receipt.
        if publish_frame && !force_view && !has_events &&
            view.tick % SPECTATOR_IDLE_STATE_EVERY_TICKS != 0 &&
            self.pending_audio.values().all(Vec::is_empty) &&
            self.peers.iter().all(|peer|
                peer.closed || peer.side.is_none() || peer.spectator)
        {
            self.measurements.spectator_idle_frames_deferred +=
                self.peers.iter().filter(|peer|
                    !peer.closed && peer.spectator && peer.side.is_some()
                ).count() as u64;
            self.measurements.fog_query_views_skipped_no_output += sides.len() as u64;
            return;
        }
        // When every authenticated viewer is blocked behind an unfinished
        // TCP state plus one replaceable queued state, a quiet physical tick
        // cannot deliver anything new. Skip even the fog-query index and
        // JSON construction; authoritative sight above still advanced.
        // Never defer first joins, terminal transitions, audio, or queued
        // on-demand inspections. Those must remain visible while paused.
        if !force_view && !has_events &&
            self.pending_audio.values().all(Vec::is_empty) &&
            self.peers.iter().filter(|peer|
                !peer.closed && peer.side.is_some()).all(|peer|
                peer.snapshot_backlogged(view.tick) ||
                (peer.spectator &&
                    view.tick % SPECTATOR_IDLE_STATE_EVERY_TICKS != 0)) &&
            self.peers.iter().all(|peer| peer.inspect_requests.is_empty())
        {
            self.measurements.congested_snapshots_deferred +=
                self.peers.iter().filter(|peer| !peer.closed &&
                    peer.side.is_some() && peer.snapshot_backlogged(view.tick)
                ).count() as u64;
            self.measurements.fog_query_views_skipped_no_output += sides.len() as u64;
            return;
        }
        let fog_enabled = view.player_authority.player_fog_of_war_enabled();
        let mut vision = HashMap::<i32, RemoteFogSources>::new();
        for &side in &sides {
            // A slow opposing viewer must not force an unrelated fast
            // commander's side to spend CPU constructing that viewer's
            // entire fog index. This only applies to quiet frames without
            // audio or a forced state transition. Every recipient on the
            // skipped side already has a complete replacement snapshot
            // queued behind the current socket frame.
            if !force_view && !has_events &&
                self.pending_audio.get(&side).is_none_or(Vec::is_empty) &&
                self.peers.iter().filter(|peer|
                    !peer.closed && peer.side == Some(side)).all(|peer|
                    peer.snapshot_backlogged(view.tick) ||
                    (peer.spectator &&
                        view.tick % SPECTATOR_IDLE_STATE_EVERY_TICKS != 0))
            {
                self.measurements.fog_query_views_skipped_no_output += 1;
                continue;
            }
            // A clear-sight game still uses the same audio and state
            // projection, but never queries or transmits source fog circles.
            // Avoid copying, sorting, and indexing them on every LAN frame.
            let source = if fog_enabled {
                self.fog_by_side.get(&side)
                    .expect("authenticated side has live sight")
                    .sources(view, &mut self.measurements)
            } else {
                self.measurements.fog_query_views_skipped_clear_sight += 1;
                RemoteFogSources::default()
            };
            vision.insert(side, source);
        }
        // Carry short-lived sounds to the next presentation frame.
        if has_events &&
            self.last_audio_tick != Some((view.world_id.0, view.episode_revision, view.tick))
        {
            self.last_audio_tick = Some((
                view.world_id.0, view.episode_revision, view.tick,
            ));
            // Audio events already carry exact projectile IDs. Look up
            // only those physical shots in CombatWorld's existing live
            // identity index; do not allocate and hash every active shot
            // just because one weapon fired during a crowded battle.
            for &side in &sides {
                collect_remote_audio(view, side,
                    vision.get(&side).expect("authenticated side has sight"),
                    self.pending_audio.entry(side).or_default(),
                    &mut self.measurements);
            }
        }
        if !publish_frame { return; }
        if self.last_state == Some(episode) && self.last_published_briefing.is_some() &&
            pending_briefing.is_none()
        {
            self.measurements.briefing_release_snapshots += 1;
        }
        self.last_state = Some(episode);
        self.last_published_briefing = pending_briefing;
        self.force_initial_state = false;
        // Audio is lossy presentation; authoritative orders and replies keep
        // their existing reliable, bounded channel.
        let pending_audio: HashMap<_, Arc<[Value]>> = std::mem::take(&mut self.pending_audio)
            .into_iter().map(|(side, cues)| (side, cues.into())).collect();
        let empty_cues: Arc<[Value]> = Arc::default();
        let music_location = self.music_location;
        let activate_audio = self.activate_audio;
        let map_background = self.map_background;
        let camera_zoom = self.camera_zoom;
        let camera_motion = self.camera_motion;
        let camera_edge_scrolling = self.camera_edge_scrolling;
        let commander_paused = !self.pause_peers.is_empty();
        let game_speed = self.actual_game_speed();
        let spectator_series_scoreboard = self.spectator_series_scoreboard(view);
        let two_sided = self.dedicated_briefing_gate &&
            self.side_tokens.len() == 2 && !self.archive_only && !self.spectator_only_host;
        let mut connected_commander_sides = Vec::new();
        if two_sided {
            for peer in &self.peers {
                if !peer.closed && !peer.spectator {
                    if let Some(side) = peer.side {
                        connected_commander_sides.push(side);
                    }
                }
            }
            connected_commander_sides.sort_unstable();
            connected_commander_sides.dedup();
        }
        let waiting_for_reconnect = two_sided && view.tick > 0 &&
            view.terminal_result.is_none() &&
            view.combat.surrendered_side().is_none() &&
            connected_commander_sides.len() < self.side_tokens.len();
        let claim_forfeit_side = if waiting_for_reconnect {
            self.forfeit_absence.filter(|(_,since)|
                since.elapsed() >= FORFEIT_GRACE).map(|(missing,_)| 3-missing)
        } else { None };
        let lobby_active = self.dedicated_briefing_gate &&
            self.side_tokens.len() == 2 && view.tick == 0 &&
            view.terminal_result.is_none() && !self.archive_only &&
            !self.spectator_only_host;
        let mut lobby_required_sides = Vec::new();
        let mut lobby_ready_sides = Vec::new();
        if lobby_active {
            lobby_required_sides.extend(self.side_tokens.keys().copied());
            lobby_required_sides.sort_unstable();
            for peer in &self.peers {
                if !peer.closed && !peer.spectator &&
                    self.lobby_ready_peers.contains(&peer.id) {
                    if let Some(side) = peer.side {
                        lobby_ready_sides.push(side);
                    }
                }
            }
            lobby_ready_sides.sort_unstable();
            lobby_ready_sides.dedup();
        }
        // The source's introductory and mid-mission briefings prevent
        // either side issuing physical orders. Local windows pace their
        // source dialogue; dedicated servers require authenticated ACKs
        // before the same single physical game can advance.
        let briefing_paused = pending_briefing.is_some();
        let requires_briefing_ack = self.dedicated_briefing_gate && briefing_paused;
        // Cooperative peers share one encoded side snapshot. Union only
        // currently requested, authorized squad lifetimes; no per-peer
        // collision pass and no retained gameplay state.
        let mut overlay_by_side = HashMap::<i32, HashSet<SquadLifetime>>::new();
        for peer in self.peers.iter().filter(|peer|
            !peer.closed && !peer.spectator
        ) {
            let Some(side) = peer.side else { continue };
            let Some((world, revision, squads)) = &peer.weapon_overlay else { continue };
            if (*world, *revision) != episode { continue; }
            overlay_by_side.entry(side).or_default().extend(squads.iter().copied()
                .filter(|&owner| owns_player_side(view, owner, side) &&
                    view.player_authority.player_permissions(owner)
                        .is_some_and(|permission| permission.can_accept_input)));
        }
        // Encode at most one projection per (faction, privilege).
        // Spectators share the identical source fog and visible physics,
        // but never inherit the authenticated commander's private match
        // score, campaign dialogue, or surrender capability. A player seat
        // cannot be upgraded by requesting the observer snapshot.
        let mut projections = HashMap::<(i32, bool), Value>::new();
        let mut snapshots = HashMap::<(i32, bool), Vec<u8>>::new();
        // The codec sees only the already fog-filtered side/privilege JSON.
        // Cache its optional compressed form once per unique authorized
        // projection rather than once for each cooperative TCP recipient.
        let mut compressed = HashMap::<(i32, bool), Option<Vec<u8>>>::new();
        // The actual newline-terminated frame is allocated only once for
        // each side/privilege/codec combination, regardless of peers.
        let mut shared_frames = HashMap::<(i32, bool, bool), Arc<[u8]>>::new();
        // Cooperative commanders inspecting the same active hull share its
        // read-only ranking sample within this presentation boundary.
        let mut career_samples = HashMap::new();
        let beacon_alert_workspace = &mut self.beacon_alert_workspace;
        let measurements = &mut self.measurements;
        for peer in &mut self.peers {
            let Some(side) = peer.side.filter(|_| !peer.closed) else { continue };
            let spectator = peer.spectator;
            if spectator && !force_view &&
                view.tick % SPECTATOR_IDLE_STATE_EVERY_TICKS != 0 &&
                pending_audio.get(&side).is_none_or(|cues| cues.is_empty())
            {
                // A spectator cannot issue orders, and an unchanged view
                // need not be encoded every commander's presentation tick.
                // Audio-bearing and terminal frames retain normal delivery
                // so watching never silently erases game events.
                measurements.spectator_idle_frames_deferred += 1;
                continue;
            }
            while let Some((requested_world, requested_revision, ship_id, request_id)) =
                peer.inspect_requests.pop_front()
            {
                let permitted = !spectator &&
                    (requested_world, requested_revision) == episode &&
                    view.combat.ship(ship_id).is_some_and(|ship|
                        !ship.vitals.is_dead() && ship.side == side) &&
                    view.combat.ship_body(ship_id).is_some_and(|body| body.active) &&
                    view.roster.owning_squad(ship_id)
                        .is_some_and(|owner| owns_player_side(view, owner, side));
                let stats = permitted.then(||
                    view.player_authority.player_ship_battle_statistics(ship_id)
                ).flatten();
                let minerals = stats.and_then(|item| item.minerals_mined_this_level);
                let career = if permitted {
                    career_samples.entry((side, ship_id)).or_insert_with(|| {
                        let career = view.inspect_fleet_ship_career(side, ship_id);
                        measurements.fleet_career_inspection_samples += u64::from(career.is_some());
                        career
                    }).as_ref()
                } else { None };
                let in_combat = permitted.then(||
                    view.combat.ship_in_combat(ship_id)
                ).flatten();
                let _ = peer.enqueue(&json!({
                    "kind": "ship_inspection_result",
                    "request_id": request_id,
                    "world_id": requested_world,
                    "episode_revision": requested_revision,
                    "ship_id": ship_id,
                    "processed": permitted,
                    "tick": view.tick,
                    "stats": stats,
                    "career": career,
                    "in_combat": in_combat,
                    "minerals_mined_this_level": minerals,
                }));
                measurements.ship_inspection_replies += 1;
            }
            // The TCP stream may still be draining a partially written
            // snapshot, with another complete snapshot already queued for
            // replacement. Re-encoding each intervening world only wastes
            // CPU and memory bandwidth. Every fourth normal state pulse
            // refreshes that queued frame; first joins, terminal outcomes,
            // briefing/lobby transitions and audible events remain immediate.
            if !force_view && peer.snapshot_backlogged(view.tick) &&
                pending_audio.get(&side).is_none_or(|cues| cues.is_empty())
            {
                measurements.congested_snapshots_deferred += 1;
                continue;
            }
            if !vision.contains_key(&side) {
                // The quiet side has no eligible presentation recipient.
                // Queued inspections and urgent changes prevent its source
                // vision from being omitted above.
                continue;
            }
            let current_cues = pending_audio.get(&side).unwrap_or(&empty_cues);
            let state = projections.entry((side, spectator)).or_insert_with(|| {
                let started = Instant::now();
                let mut state = current_state(
                    view, bounds, side, music_location, activate_audio, map_background, camera_zoom,
                    camera_motion, camera_edge_scrolling, current_cues.as_ref(),
                    vision.get(&side).expect("authenticated side has sight"),
                    briefing_paused,
                    !spectator && requires_briefing_ack &&
                        view.campaign_dialogue_side==Some(side),
                    if spectator { None } else { overlay_by_side.get(&side) },
                    spectator, beacon_alert_workspace, measurements,
                );
                state["commander_paused"] = json!(commander_paused);
                state["game_speed"] = json!(game_speed);
                if let Some(score) = &spectator_series_scoreboard {
                    state["fish_tank_series"] = score.clone();
                }
                if two_sided {
                    state["connected_commander_sides"] = json!(&connected_commander_sides);
                    state["waiting_for_player_reconnect"] = json!(waiting_for_reconnect);
                    state["forfeit_claim_available"] = json!(
                        !spectator && claim_forfeit_side == Some(side)
                    );
                }
                if lobby_active {
                    state["lobby"] = json!({
                        "required_sides": lobby_required_sides,
                        "ready_sides": lobby_ready_sides,
                        "waiting": lobby_ready_sides.len() < lobby_required_sides.len(),
                    });
                }
                if spectator {
                    measurements.spectator_snapshots_encoded += 1;
                    // Objective-specific tactical story fields are still
                    // private to their campaign's commander, even when
                    // the entire authenticated friendly fleet is visible.
                    // Other private fields, commands and weapon status are
                    // never constructed for spectators in current_state.
                    // Some campaign objective fields are intentionally
                    // available only to the controlling commander, even
                    // when a same-side observer is entitled to see the
                    // physical friendly hulls through normal source fog.
                    // Do not reuse the player's private objective overlay
                    // for read-only seats.
                    if let Some(objective) =
                        state["campaign_objective"].as_object_mut()
                    {
                        for private in [
                            "barge_ids", "barges_remaining",
                            "scout_selected", "combat_released",
                            "honeybee_spotted", "gunship_arrived",
                            "gunship_briefed", "honeybee_destroyed",
                        ] {
                            objective.remove(private);
                        }
                    }
                }
                measurements.snapshot_projection_wall_seconds +=
                    started.elapsed().as_secs_f64();
                state
            });
            let (line, events) = if let Some(earlier) = peer.replaceable_snapshot_cues(episode) {
                let dropped = (earlier.len() + current_cues.len()).saturating_sub(MAX_PENDING_AUDIO_EVENTS);
                measurements.snapshot_cue_carries += earlier.len().saturating_sub(dropped) as u64;
                measurements.snapshot_cue_carry_drops += dropped as u64;
                let events: Arc<[Value]> = if current_cues.is_empty() {
                    Arc::clone(earlier)
                } else {
                    earlier.iter().chain(current_cues.iter())
                        .skip(dropped).cloned().collect::<Vec<_>>().into()
                };
                // Only a congested peer needs a distinct encoding. The
                // shared projection owns the same side/fog filter either way.
                let original = std::mem::replace(&mut state["audio_events"], Value::Array(events.to_vec()));
                let encoded = encode_snapshot(state, measurements);
                state["audio_events"] = original;
                let compressed = peer.compressed_world_state
                    .then(|| compress_snapshot(&encoded, measurements)).flatten();
                let payload = compressed.as_deref().unwrap_or(&encoded);
                count_snapshot_compression(payload, &encoded, measurements);
                (snapshot_line(payload), events)
            } else {
                let encoded = snapshots.entry((side, spectator))
                    .or_insert_with(|| encode_snapshot(state, measurements)).as_slice();
                let payload = if peer.compressed_world_state {
                    compressed.entry((side, spectator)).or_insert_with(||
                        compress_snapshot(encoded, measurements)
                    ).as_deref().unwrap_or(encoded)
                } else {
                    encoded
                };
                count_snapshot_compression(payload, encoded, measurements);
                let key = (side, spectator, payload.len() != encoded.len());
                if shared_frames.contains_key(&key) {
                    measurements.snapshot_shared_frame_reuses += 1;
                    measurements.snapshot_shared_payload_bytes_avoided += payload.len() as u64 + 1;
                }
                let line = shared_frames.entry(key).or_insert_with(|| snapshot_line(payload));
                (Arc::clone(line), Arc::clone(current_cues))
            };
            let socket_started = Instant::now();
            if peer.enqueue_state(QueuedSnapshot { line, cues: SnapshotCues { episode, events } }) {
                measurements.states_superseded += 1;
            }
            if !peer.closed {
                measurements.state_bytes += peer.flush();
            }
            measurements.snapshot_socket_wall_seconds +=
                socket_started.elapsed().as_secs_f64();
        }
        self.measurements.state_frames += 1;
        self.reap();
    }

    /// Notify only the authenticated campaign owner after the immutable
    /// battle receipt has been synced and committed. No pending, defeated,
    /// or replay-only battle can be presented as saved progress. An opposing
    /// multiplayer side cannot inspect the player's career rewards.
    pub fn publish_campaign_receipt(
        &mut self, player_side: i32, outcome: &Value, banked_minerals: Option<u64>,
        campaign_score_delta: Option<i64>,
    ) {
        let receipt = json!({
            "kind": "campaign_receipt",
            "campaign_outcome": outcome,
            "banked_minerals": banked_minerals,
            "campaign_score_delta": campaign_score_delta,
        });
        for peer in self.peers.iter_mut().filter(|peer|
            !peer.closed && !peer.spectator && peer.side == Some(player_side)
        ) {
            let _ = peer.enqueue(&receipt);
            if !peer.closed {
                self.measurements.state_bytes += peer.flush();
            }
        }
        self.reap();
    }

    /// This is the same immutable source result sent on the wire and
    /// recorded in the completed run summary; it is not a shadow outcome.
    pub fn authoritative_battle_receipt(view: &NativeRenderWorldView<'_>) -> Option<Value> {
        let result = view.terminal_result?;
        Some(json!({
            "kind": "battle_result",
            "protocol": 1,
            "world_id": view.world_id.0,
            "episode_revision": view.episode_revision,
            // The final reliable receipt must stand on its own after
            // recovery: a lossy world_state may never have reached a peer.
            // Mission identity is public; private campaign rewards remain
            // in the separately authorized campaign receipt.
            "campaign_mission": view.campaign_objective,
            "winner_side": result.winner_side,
            "label": crate::presentation::battle_outcome_label(result),
            "reason": crate::presentation::battle_outcome_reason(view, result),
        }))
    }

    pub fn session_battle_receipt(&self, view: &NativeRenderWorldView<'_>) -> Option<Value> {
        let mut receipt = Self::authoritative_battle_receipt(view)?;
        if let Some(score) = self.spectator_series_scoreboard(view) {
            receipt["fish_tank_series"] = score;
        }
        Some(receipt)
    }

    fn attach_authorized_match_score(
        receipt: &mut Value, viewer_side: i32,
        score: Option<(i32, i64)>, counts: Option<(u64, u64, u64)>,
        loss_types: Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>,
        minerals_mined: Option<u64>,
    ) {
        let Some((owner, value)) = score.filter(|(side, _)| *side == viewer_side)
            else { return };
        debug_assert_eq!(owner, viewer_side);
        receipt["player_score"] = json!(value);
        if let Some((lost, returned, kills)) = counts {
            receipt["player_match_counts"] = json!({
                "ships_lost": lost,
                "ships_returned": returned,
                "ships_destroyed_by_player": kills,
                "ships_lost_by_type": loss_types,
                "player_minerals_mined": minerals_mined,
            });
        }
    }

    /// Deliver the Level's existing terminal result independently of lossy
    /// world snapshots. This is called only AFTER successful finalization
    /// and the durable summary commit, alongside the campaign receipt.
    /// The same actual Level result and source labels used by local play
    /// remain authoritative for both authenticated opposing commanders.
    pub fn publish_battle_result(&mut self, view: &NativeRenderWorldView<'_>) {
        let Some(base_receipt) = self.session_battle_receipt(view) else { return };
        for peer in self.peers.iter_mut().filter(|peer|
            !peer.closed && peer.side.is_some()
        ) {
            // Score is private to its authenticated side. Never reuse a
            // previously decorated receipt for a different recipient.
            let mut receipt = base_receipt.clone();
            receipt["viewer_side"] = json!(peer.side);
            let owner = peer.side.expect("authenticated terminal recipient");
            let player_match = view.player_match_for_side(owner);
            if !peer.spectator {
                Self::attach_authorized_match_score(
                    &mut receipt, owner,
                    player_match.map(|(score, _)| (owner, score)),
                    player_match.and_then(|(_, counts)| counts),
                    view.loss_types_for_side(owner),
                    view.minerals_mined_for_side(owner),
                );
            }
            let _ = peer.enqueue(&receipt);
            if !peer.closed {
                self.measurements.battle_result_receipts += 1;
                self.measurements.state_bytes += peer.flush();
            }
        }
        self.reap();
    }

    /// A failed or budget-exhausted host must explicitly distinguish its
    /// interrupted lifecycle from the source Level's genuine terminal
    /// outcome. Never manufacture a winner or campaign progression.
    pub fn publish_interrupted_battle(&mut self) {
        for peer in self.peers.iter_mut().filter(|peer|
            !peer.closed && peer.side.is_some()
        ) {
            let _ = peer.enqueue(&json!({
                "kind": "battle_interrupted",
                "protocol": 1,
                "viewer_side": peer.side,
                "reason": "Host ended before an authoritative battle result",
            }));
            if !peer.closed {
                self.measurements.interrupted_battle_notices += 1;
                self.measurements.state_bytes += peer.flush();
            }
        }
        self.reap();
    }

    /// After the authoritative Level finishes, the host no longer advances
    /// ticks. Give its already-queued final world_state a bounded opportunity
    /// to leave each nonblocking socket before the transport is dropped.
    /// This does not acknowledge a campaign transaction, replay simulation,
    /// or hold up the game indefinitely for an unresponsive viewer.
    pub fn drain_terminal_output(&mut self, deadline: Duration) {
        let start = Instant::now();
        let pending = loop {
            let mut pending = 0_usize;
            for peer in &mut self.peers {
                if peer.closed || peer.side.is_none() { continue; }
                self.measurements.state_bytes += peer.flush();
                if !peer.closed && (
                    peer.written < peer.outgoing.len() ||
                    !peer.reliable.is_empty() ||
                    peer.newest_state.is_some() ||
                    peer.socket.has_pending_output()
                ) {
                    pending += 1;
                }
            }
            if pending == 0 || start.elapsed() >= deadline {
                break pending;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        self.measurements.terminal_drain_wall_seconds = start.elapsed().as_secs_f64();
        self.measurements.terminal_state_pending_peers = pending;
        self.reap();
    }

    fn reap(&mut self) {
        let disconnected: Vec<_> = self.held_fire.keys().copied()
            .filter(|&owner| self.peers.iter().any(|peer|
                peer.id == owner && peer.closed))
            .collect();
        for owner in disconnected {
            let lease = self.held_fire.remove(&owner)
                .expect("disconnected owner was present");
            // Queued on the authoritative thread, never on the socket.
            // Each release clears only its owner's real live weapons.
            self.pending_releases.push(lease.release());
            self.measurements.held_fire_disconnect_releases += 1;
        }
        let before = self.peers.len();
        self.peers.retain(|peer| !peer.closed);
        self.briefing_ready.retain(|peer,_|
            self.peers.iter().any(|client| client.id==*peer));
        let ready_before = self.lobby_ready_peers.len();
        self.lobby_ready_peers.retain(|peer|
            self.peers.iter().any(|client| client.id == *peer &&
                client.side.is_some() && !client.spectator));
        if ready_before != self.lobby_ready_peers.len() {
            self.force_initial_state = true;
        }
        if before != self.peers.len() {
            // When the last commander disconnects, a new same-tick world
            // projection must tell remaining viewers why physics stopped.
            self.force_initial_state = true;
        }
        let paused_before = self.pause_peers.len();
        self.pause_peers.retain(|peer|
            self.peers.iter().any(|client| client.id==*peer &&
                client.side.is_some() &&
                client.spectator == self.spectator_only_host));
        if paused_before != self.pause_peers.len() {
            self.force_initial_state = true;
        }
        if self.paused_step_owner.is_some_and(|owner|
            !self.pause_peers.contains(&owner)) {
            self.paused_step_owner = None;
        }
        self.measurements.disconnected_peers += (before - self.peers.len()) as u64;
    }
}

fn constant_time_matches(expected: &[u8], actual: &[u8]) -> bool {
    let mut difference = expected.len() ^ actual.len();
    for index in 0..expected.len() {
        difference |= usize::from(expected[index] != actual.get(index).copied().unwrap_or(0));
    }
    difference == 0
}

#[derive(Default)]
struct RemoteFogSight(FogSight);

impl RemoteFogSight {
    /// Advance the faction's sight on every physical tick. The spatial
    /// index is built only when a snapshot, command or audio cue needs it.
    fn advance(&mut self, view: &NativeRenderWorldView<'_>, side: i32,
        measurements: &mut RemotePlayMeasurements,
    ) {
        if !view.player_authority.player_fog_of_war_enabled() {
            self.0.clear();
            return;
        }
        self.0.advance(view.tick, view.fixed_step_seconds, view.combat, |ship_id|
            player_fog_source_radius(view.roster, view.player_authority, side, ship_id));
        let fading = self.0.fading_count();
        measurements.fog_fading_source_ticks += fading as u64;
        measurements.fog_fading_sources_peak = measurements.fog_fading_sources_peak.max(fading);
    }

    fn sources(&self, view: &NativeRenderWorldView<'_>,
        measurements: &mut RemotePlayMeasurements,
    ) -> RemoteFogSources {
        let circles = self.0.circles(view.tick, view.fixed_step_seconds).collect();
        RemoteFogSources::new(circles, measurements)
    }
}

/// The host checks immutable world-space fog before projecting a snapshot.
#[derive(Default)]
struct RemoteFogSources(FogVisibility);

impl RemoteFogSources {
    fn new(sources: Vec<(Vec2, f32)>, stats: &mut RemotePlayMeasurements) -> Self {
        let started = Instant::now();
        let visibility = FogVisibility::new(sources);
        stats.fog_visibility_sources_indexed += visibility.indexed_sources();
        stats.fog_query_views_built += 1;
        stats.fog_query_view_build_wall_seconds += started.elapsed().as_secs_f64();
        Self(visibility)
    }

    fn covers(&self, target: Vec2, stats: &mut RemotePlayMeasurements) -> bool {
        let probe = self.0.probe(target);
        stats.fog_visibility_queries += 1;
        stats.fog_visibility_grid_queries += u64::from(probe.used_grid);
        stats.fog_visibility_candidate_checks += probe.candidates;
        probe.covered
    }
}

/// State snapshots are a read-only projection of the same live CombatWorld.
/// Source FogOfWar restricts ship coordinates to ships actually within live
/// friendly sight masks; previous discoveries alone do not reveal position.
fn owns_player_side(view: &NativeRenderWorldView<'_>, owner: SquadLifetime, side: i32) -> bool {
    view.roster.get(owner).is_some_and(|squad| squad.side == side &&
        view.player_authority.player_permissions(owner)
            .is_some_and(|permission| permission.user_controlled))
}

/// Host-only ephemeral cues, restricted to the same visibility as combat
/// geometry. Unlocalized events are deliberately not sent to opponents.
fn collect_remote_audio(
    view: &NativeRenderWorldView<'_>, side: i32,
    sources: &RemoteFogSources,
    pending: &mut Vec<Value>, measurements: &mut RemotePlayMeasurements,
) {
    // Track at most the previous admitted source turret volley. The
    // canonical firing loop emits DualCannon barrels consecutively;
    // this avoids a per-tick allocation for an audio-only hash set.
    let mut last_mount_launch: Option<(i64, u8, i64)> = None;
    for event in view.combat.events() {
        if let CombatEvent::GameWeaponFired { ship_id, slot, projectile_id } |
            CombatEvent::PolicyWeaponFired { ship_id, slot, projectile_id } = event
        {
            if let Some((prior_ship, prior_slot, prior_id)) = last_mount_launch {
                if prior_ship == *ship_id && prior_slot == *slot &&
                    prior_id.checked_add(1) == Some(*projectile_id) &&
                    view.combat.weapon_is_dual_cannon(*ship_id, *slot)
                {
                    // One source sound covers both real barrels. Keep the
                    // second projectile identity on the same side-filtered
                    // cue so the LAN client's live-shot fallback cannot
                    // replay it as a separate sound on the next snapshot.
                    // Other high-priority cues may have displaced the
                    // first barrel's buffered event. Only pair with that
                    // exact surviving projectile ID; never attach the
                    // second barrel to an unrelated cue at a stale index.
                    if let Some(cue) = pending.iter_mut().rev().find(|cue|
                        cue["projectile_id"].as_i64() == Some(prior_id))
                    {
                        cue["paired_projectile_id"] = json!(projectile_id);
                        continue;
                    }
                    // The first cue was dropped. Fall through and allow
                    // this real second launch to play its one volley sound.
                }
            }
        }
        let mut launched = None;
        let mut source_sound_type = None;
        let mut source_sound_variant = false;
        let mut retired_launch = false;
        let mut impact = None;
        let mut asteroid_plume = None;
        let (effect, point) = match event {
            CombatEvent::AsteroidPlume { .. } => {
                let cue: Option<crate::presentation::AsteroidPlumeCue> =
                    crate::presentation::asteroid_plume_cue(view.combat, event);
                let Some(plume) = cue else { continue };
                let point = plume.position;
                asteroid_plume = Some(plume);
                ("asteroid_plume", Some(point))
            },
            CombatEvent::Hit(hit) if hit.delta.applied_damage > 0 => {
                // No separate hit simulation on LAN clients. Send only
                // authenticated host damage with the same fog predicate as
                // visible physical ships, over the bounded cue stream.
                impact = Some((hit.projectile_id, hit.target_id, hit.delta.killed));
                ("impact", view.combat.ship_body(hit.target_id)
                    .map(|body| body.motion.position))
            },
            CombatEvent::StaticObstacleImpact { projectile_id, obstacle_id } |
            CombatEvent::AsteroidDamaged { projectile_id, obstacle_id, .. } |
            CombatEvent::MapObjectDamaged {
                projectile_id, object_id: obstacle_id, ..
            } => {
                impact = Some((*projectile_id, *obstacle_id, false));
                ("impact", view.combat.obstacle_body(*obstacle_id)
                    .map(|body| body.pose.position))
            },
            CombatEvent::ShipDied { victim_id, end_kill: false, .. } => (
                view.combat.ship(*victim_id)
                    .map(|ship| {
                        // Keep the death receipt for remote hull/remains
                        // visuals without playing a second Fire Barge
                        // nuclear sound. Its true FireTankExploded event
                        // below carries the sole explosion audio.
                        if ship.ship_type == 10 { "silent_explosion" }
                        else { crate::presentation::NativeShipExplosionSound::
                            for_ship_type(ship.ship_type).wire_name() }
                    })
                    .unwrap_or("explosion"),
                view.combat.ship_body(*victim_id)
                    .map(|body| body.motion.position),
            ),
            // Retiring a Beehive with EndKill must also remove its old
            // healing-cross visuals. Unlike combat death this has no
            // ordinary ship-explosion cue, but the physical retirement is
            // still authoritative and side-filtered.
            CombatEvent::ShipDied { victim_id, end_kill: true, .. }
                if view.combat.ship(*victim_id).is_some_and(|ship|
                    ship.ship_type == bees_sim::combat_world::BEEHIVE_TYPE) => (
                        "healing_cross_retired",
                        view.combat.ship_body(*victim_id)
                            .map(|body| body.motion.position),
                    ),
            // Source Heal.HealShips emits a cosmetic pulse once per live
            // Beehive in that command. Project only the actual host position.
            CombatEvent::CommandHealingCross { beehive_id, .. } => (
                "healing_cross",
                view.combat.ship_body(*beehive_id).map(|body| body.motion.position),
            ),
            CombatEvent::StrikerBombDropped { ship_id, .. } => (
                "striker_bomb",
                view.combat.ship_body(*ship_id).map(|body| body.motion.position),
            ),
            CombatEvent::ShipWarped { ship_id, .. } => (
                "warp",
                view.combat.ship_body(*ship_id).map(|body| body.motion.position),
            ),
            // Captures real launches even when a shot dies between two
            // five-tick presentation snapshots. The existing client sound
            // table remains the one authority for projectile sound families.
            CombatEvent::GameWeaponFired { ship_id, slot, projectile_id } |
            CombatEvent::PolicyWeaponFired { ship_id, slot, projectile_id } => {
                // The same fixed tick can fire and destroy a small shot.
                // Its physical launch is already in CombatEvent, but the
                // living projectile inventory cannot supply its type/pose.
                // Resolve the installed authentic turret rather than
                // losing this cue or inventing a projectile in the world.
                let source = view.combat.render_projectile(*projectile_id)
                    .map(|(shot, body)| (shot.projectile_type, body.motion.position));
                let Some((kind, point)) = source.or_else(|| {
                    let kind = view.combat.weapon_projectile_type(*ship_id, *slot)?;
                    let point = view.combat.ship_body(*ship_id)?.motion.position;
                    Some((kind, point))
                }) else { continue };
                retired_launch = source.is_none();
                source_sound_type = view.combat.weapon_sound_type(*ship_id, *slot);
                source_sound_variant = crate::presentation::mounted_weapon_clip_variant(
                    *ship_id, *slot, view.world_id.0, view.episode_revision,
                );
                launched = Some((*projectile_id, kind));
                ("projectile", Some(point))
            },
            CombatEvent::FireTankExploded {
                origin, explosion_projectile_id, ..
            } => (
                "huge_explosion",
                // New events carry the physical source spawn directly;
                // old persisted events may still need a live shot lookup.
                (*origin).or_else(|| view.combat.render_projectile(
                    *explosion_projectile_id,
                ).map(|(_, body)| body.motion.position)),
            ),
            CombatEvent::BombDetonated {
                projectile_id, target_id, origin, ..
            } => {
                impact = Some((*projectile_id, *target_id, false));
                ("explosion", (*origin).or_else(||
                    view.combat.ship_body(*target_id).map(|body| body.motion.position)))
            },
            CombatEvent::FireTankObstacleBrokenApart { origin, bounds, .. } => {
                // Never disclose a hidden tank through a visible wall or
                // a hidden wall through an explosion at a visible tank.
                if view.player_authority.player_fog_of_war_enabled() &&
                    !sources.covers(*origin, measurements) { continue; }
                ("obstacle_debris", Some((bounds.min + bounds.max) * 0.5))
            },
            _ => continue,
        };
        let Some(point) = point.filter(|point| point.is_finite()) else { continue };
        // A player must see effects on their own last vision-providing
        // ship. Death or departure may retire its roster membership and
        // vision during this exact tick. The canonical world preserves the
        // physical ship's side after retirement, so the authenticated side
        // can still receive its own effect without restoring dead roster
        // entries or leaking any enemy's hidden position.
        // Enemy effects still require the current fog predicate.
        let affected_ship = match event {
            CombatEvent::Hit(hit) => Some(hit.target_id),
            CombatEvent::BombDetonated { target_id, .. } => Some(*target_id),
            CombatEvent::ShipDied { victim_id, .. } => Some(*victim_id),
            CombatEvent::CommandHealingCross { beehive_id, .. } => Some(*beehive_id),
            CombatEvent::StrikerBombDropped { ship_id, .. } |
            CombatEvent::ShipWarped { ship_id, .. } |
            CombatEvent::GameWeaponFired { ship_id, .. } |
            CombatEvent::PolicyWeaponFired { ship_id, .. } => Some(*ship_id),
            _ => None,
        };
        let own_ship_event = affected_ship
            .and_then(|id| view.combat.ship(id))
            .is_some_and(|ship| ship.side == side);
        if !own_ship_event && view.player_authority.player_fog_of_war_enabled() &&
            !sources.covers(point, measurements) { continue; }
        if let Some((id, _)) = launched {
            if pending.iter().any(|cue| cue["projectile_id"].as_i64() == Some(id)) {
                continue;
            }
        }
        // Silent collision plumes and impact flashes are lower priority than sound cues; an
        // active large battle must not lose a death or launch sound simply
        // because thirty-two physical hits filled the cosmetic buffer.
        let displaced = if pending.len() == MAX_PENDING_AUDIO_EVENTS {
            if matches!(event, CombatEvent::ShipDied { .. }) {
                pending.iter().position(|cue| cue["effect"] == "asteroid_plume")
                    .or_else(|| pending.iter().position(|cue| cue["effect"] == "impact"))
                    .or_else(|| pending.iter().position(|cue|
                        cue["effect"] == "projectile"))
            } else if effect != "asteroid_plume" && effect != "impact" && effect != "healing_cross" &&
                effect != "healing_cross_retired" {
                pending.iter().position(|cue| cue["effect"] == "asteroid_plume")
                    .or_else(|| pending.iter().position(|cue| cue["effect"] == "impact"))
            } else { None }
        } else { None };
        if pending.len() < MAX_PENDING_AUDIO_EVENTS || displaced.is_some() {
            let mut cue = json!({
                "effect": effect, "x": point.x, "y": point.y, "tick": view.tick,
            });
            if let CombatEvent::ShipDied { victim_id, end_kill: false, .. } = event {
                if view.combat.ship(*victim_id).is_some_and(|ship|
                    ship.ship_type == bees_sim::combat_world::BEEHIVE_TYPE)
                {
                    let delay_ticks = (crate::presentation::BEEHIVE_FINAL_BLAST_SECONDS /
                        view.fixed_step_seconds)
                        .ceil().max(0.0).min(u64::MAX as f32) as u64;
                    cue["play_at_tick"] = json!(view.tick.saturating_add(delay_ticks));
                }
            }
            if let Some((id, kind)) = launched {
                cue["projectile_id"] = json!(id);
                cue["projectile_type"] = json!(kind);
                cue["weapon_sound_variant"] = json!(source_sound_variant);
                if let Some(sound) = source_sound_type {
                    // Presentation metadata from the same physical weapon
                    // installation, never an independent client guess.
                    cue["weapon_sound_type"] = json!(sound);
                }
            }
            if effect == "healing_cross_retired" {
                if let CombatEvent::ShipDied { victim_id, .. } = event {
                    cue["healing_cross_retired"] = json!({"beehive_id": victim_id});
                }
            }
            if let CombatEvent::CommandHealingCross { beehive_id, source_ship_id } = event {
                cue["healing_cross"] = json!({
                    "beehive_id": beehive_id, "source_ship_id": source_ship_id,
                });
            }
            if let Some((projectile_id, target_id, fatal)) = impact {
                cue["combat_impact"] = json!({
                    "projectile_id": projectile_id,
                    "target_id": target_id,
                    "fatal": fatal,
                });
                if let CombatEvent::BombDetonated { target_local_offset, .. } = event {
                    cue["combat_impact"]["projectile_type"] = json!(12);
                    if let Some(offset) = target_local_offset {
                        cue["combat_impact"]["target_local_offset"] = json!([offset.x, offset.y]);
                    }
                } else if let Some((kind, origin)) = crate::presentation::projectile_splash(
                    view.combat, projectile_id,
                ).filter(|(_, origin)|
                    !view.player_authority.player_fog_of_war_enabled() ||
                    sources.covers(*origin, measurements))
                {
                    cue["combat_impact"]["projectile_type"] = json!(kind);
                    cue["combat_impact"]["position"] = json!([origin.x, origin.y]);
                }
            }
            if let Some(plume) = asteroid_plume {
                cue["asteroid_plume"] = json!({
                    "id": plume.asteroid_id,
                    "clip": plume.clip,
                    "delay_seconds": plume.delay_seconds,
                });
            }
            // The host already buffers these side-filtered audio cues
            // across its five-tick state cadence. Attach an optional
            // authenticated visual death receipt to that same bounded
            // event, rather than sampling only the latest frame (which
            // misses four out of five short-lived combat death events).
            if let CombatEvent::ShipDied { victim_id, .. } = event {
                if let (Some(ship), Some(body)) = (
                    view.combat.ship(*victim_id),
                    view.combat.ship_body(*victim_id),
                ) {
                    let radius = body.primary_bounds()
                        .map(|bounds| (bounds.max.x - bounds.min.x)
                            .max(bounds.max.y - bounds.min.y) * 0.5)
                        .unwrap_or(3.0);
                    cue["ship_death"] = json!({
                        "id": victim_id,
                        "type": ship.ship_type, "side": ship.side,
                        "x": body.motion.position.x,
                        "y": body.motion.position.y,
                        "rotation": body.motion.rotation_degrees,
                        "radius": radius,
                        "color_rgb": view.roster.owning_squad(*victim_id)
                            .and_then(|owner|
                                view.player_authority.player_squad_color_rgb(owner)),
                    });
                }
            }
            if let CombatEvent::FireTankObstacleBrokenApart {
                obstacle_id, origin, bounds, debris, ..
            } = event {
                cue["obstacle_debris"] = json!({
                    "id": obstacle_id, "origin": [origin.x, origin.y],
                    "bounds": [[bounds.min.x, bounds.min.y], [bounds.max.x, bounds.max.y]],
                });
                if let Some(config) = debris {
                    cue["obstacle_debris"]["settings"] = json!(config);
                }
            }
            if let Some(index) = displaced {
                let removed = pending.remove(index);
                measurements.audio_events_dropped += 1;
                if removed["combat_impact"].is_object() {
                    measurements.combat_impacts_dropped += 1;
                }
                if removed["asteroid_plume"].is_object() {
                    measurements.asteroid_plumes_dropped += 1;
                }
                if matches!(event, CombatEvent::ShipDied { .. }) {
                    measurements.ship_deaths_prioritized += 1;
                }
            }
            pending.push(cue);
            if let CombatEvent::GameWeaponFired { ship_id, slot, projectile_id } |
                CombatEvent::PolicyWeaponFired { ship_id, slot, projectile_id } = event
            {
                last_mount_launch = Some((*ship_id, *slot, *projectile_id));
            }
            measurements.audio_events_queued += 1;
            measurements.retired_weapon_launch_cues += u64::from(retired_launch);
            if impact.is_some() { measurements.combat_impacts_queued += 1; }
            if effect == "asteroid_plume" { measurements.asteroid_plumes_queued += 1; }
        } else {
            measurements.audio_events_dropped += 1;
            if impact.is_some() { measurements.combat_impacts_dropped += 1; }
            if effect == "asteroid_plume" { measurements.asteroid_plumes_dropped += 1; }
        }
    }
}

/// Read-only projection of the authoritative primary physics hull. The
/// same bounded collider schema is used by ships and obstacles: LAN cursor
/// selection must not substitute a fixed-size point for wide live hulls.
fn wire_primary_hull(shape: &ShipShape) -> Value {
    const MAX_REMOTE_HULL_VERTICES: usize = 8192;
    match shape {
        ShipShape::Circle { offset, radius } =>
            json!({"kind":"circle","offset":[offset.x,offset.y],"radius":radius}),
        ShipShape::Box { offset, half_extents } =>
            json!({"kind":"box","offset":[offset.x,offset.y],
                   "half_extents":[half_extents.x,half_extents.y]}),
        ShipShape::Polygon(vertices) if vertices.len() <= MAX_REMOTE_HULL_VERTICES =>
            json!({"kind":"polygon","vertices":vertices.iter()
                .map(|point|[point.x,point.y]).collect::<Vec<_>>()}),
        // The caller also emits exact bounds if invalid geometry ever reaches
        // the transport. Never truncate a valid source hull.
        ShipShape::Polygon(_) => Value::Null,
        ShipShape::CompoundPolygon(paths)
            if paths.iter().map(|path| path.len()).sum::<usize>() <= MAX_REMOTE_HULL_VERTICES =>
        {
            json!({"kind":"compound_polygon","paths":paths.iter().map(|path|
                path.iter().map(|point|[point.x,point.y]).collect::<Vec<_>>()
            ).collect::<Vec<_>>()})
        }
        // The caller also emits exact cached bounds, never a truncated hull.
        ShipShape::CompoundPolygon(_) => Value::Null,
    }
}

fn source_ship_names() -> &'static [String] {
    // Read the same immutable source catalog as native scene construction,
    // once per host process rather than parsing assets per network frame.
    // Do not maintain a separate LAN-only list of classes or progression.
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| ShipAssetCatalog::embedded()
        .expect("native game requires valid embedded ship assets")
        .ships().iter().map(|ship| ship.name.clone()).collect())
}

fn source_codex_entry(
    kind: usize, names: &[String],
    live: Option<(i32, i32, Option<i32>, Option<i32>)>,
) -> Value {
    json!({
        "ship_type": kind as u8,
        "name": names[kind].as_str(),
        "live": live.map(|(health, max_health, tsv, max_tsv)| json!({
            "health": health, "max_health": max_health,
            "tsv": tsv, "max_tsv": max_tsv,
        })),
    })
}

fn encode_snapshot(state: &Value, measurements: &mut RemotePlayMeasurements) -> Vec<u8> {
    let started = Instant::now();
    let encoded = serde_json::to_vec(state).unwrap_or_default();
    measurements.snapshot_projection_wall_seconds += started.elapsed().as_secs_f64();
    measurements.snapshot_unique_encoded_bytes += encoded.len() as u64;
    encoded
}

fn compress_snapshot(encoded: &[u8], measurements: &mut RemotePlayMeasurements) -> Option<Vec<u8>> {
    let started = Instant::now();
    let compressed = crate::remote_state_codec::compress_world_state(encoded);
    measurements.compressed_state_encoding_wall_seconds += started.elapsed().as_secs_f64();
    compressed
}

fn count_snapshot_compression(payload: &[u8], raw: &[u8], measurements: &mut RemotePlayMeasurements) {
    if payload.len() == raw.len() { return; }
    measurements.compressed_state_frames_queued += 1;
    measurements.compressed_state_raw_bytes_queued += raw.len() as u64;
    measurements.compressed_state_wire_bytes_queued += payload.len() as u64;
}

fn snapshot_line(payload: &[u8]) -> Arc<[u8]> {
    let mut bytes = Vec::with_capacity(payload.len() + 1);
    bytes.extend_from_slice(payload);
    bytes.push(b'\n');
    bytes.into()
}

fn current_state(
    view: &NativeRenderWorldView<'_>, bounds: Aabb, side: i32,
    music_location: Option<NativeMusicLocation>,
    activate_audio: bool,
    map_background: Option<NativeMapBackdrop>,
    camera_zoom: Option<(f32, f32)>,
    camera_motion: Option<NativeCameraMotion>,
    camera_edge_scrolling: Option<bool>, audio_events: &[Value], sources: &RemoteFogSources, briefing_paused: bool,
    requires_briefing_ack: bool, overlay_squads: Option<&HashSet<SquadLifetime>>,
    spectator: bool, beacon_workspace: &mut crate::presentation::BeaconAlertWorkspace,
    measurements: &mut RemotePlayMeasurements,
) -> Value {
    let viewer = Some(side);
    let source_fog = view.player_authority.player_fog_of_war_enabled();
    let finale_focus = (!spectator).then(|| view.pluto_finale_focus_for(side)).flatten();
    let fog = source_fog && finale_focus.is_none();
    let rendered_ships: Vec<_> = view.combat.render_ships().collect();
    let beacon_counts = crate::presentation::beacon_alerts_for(view,
        &rendered_ships, rendered_ships.iter().filter_map(|(ship, _)| {
            (!spectator && ship.ship_type == bees_sim::ship_assets::BEACON_TYPE &&
                view.roster.owning_squad(ship.entity_id)
                    .is_some_and(|owner| owns_player_side(view, owner, side)))
                .then_some(ship.entity_id)
        }), beacon_workspace,
    );
    measurements.beacon_alert_grid_candidates += beacon_counts.0 as u64;
    measurements.beacon_alert_hull_tests += beacon_counts.1 as u64;
    measurements.beacon_alert_grid_cells_indexed += beacon_counts.2 as u64;
    measurements.beacon_alert_grid_buckets_reused += beacon_counts.3 as u64;
    // Only fogged battles require a visibility index. In clear battles
    // every real ship is visible; avoid building and hashing an entire
    // ship roster on every network state projection. Fogged contacts still
    // share one precomputed visibility set with ships and squad overlays.
    let visible_ids: Option<HashSet<i64>> = if fog {
        Some(rendered_ships.iter().copied()
            .filter(|(ship, body)|
                view.roster.owning_squad(ship.entity_id)
                    .is_some_and(|owner| owns_player_side(view, owner, side)) ||
                sources.covers(body.motion.position, measurements))
            .map(|(ship, _)| ship.entity_id).collect())
    } else { None };
    measurements.snapshot_active_ships += rendered_ships.len() as u64;
    let mut visible_ship_types = [false; SHIP_TYPE_COUNT];
    let mut visible_class_vitals: [Option<(i32, i32, Option<i32>, Option<i32>)>;
        SHIP_TYPE_COUNT] = [None; SHIP_TYPE_COUNT];
    let ships: Vec<_> = rendered_ships.iter().copied().filter_map(|(ship, body)| {
        if visible_ids.as_ref().is_some_and(|ids| !ids.contains(&ship.entity_id)) { return None; }
        let owner = view.roster.owning_squad(ship.entity_id);
        let owned = !spectator && owner.is_some_and(|owner|
            owns_player_side(view, owner, side));
        if !spectator {
            let kind = usize::from(ship.ship_type);
            if let Some(live) = visible_class_vitals.get_mut(kind) {
                // The Codex may name a visible enemy class and display
                // its public health, but the owner's TSV/cargo remain
                // private. Prefer an owned sample if one is present.
                if live.is_none() || (owned && live.as_ref()
                    .is_some_and(|previous| previous.2.is_none())) {
                    *live = Some((
                        ship.vitals.health(), ship.vitals.max_health(),
                        owned.then(|| ship.vitals.tsv()),
                        owned.then(|| ship.vitals.max_tsv()),
                    ));
                }
            }
            if view.campaign_codex.is_none() {
                if let Some(seen) = visible_ship_types.get_mut(kind) {
                    *seen = true;
                }
            }
        }
        let overlay = owned && owner.is_some_and(|owner|
            overlay_squads.is_some_and(|squads| squads.contains(&owner)));
        let discovered = viewer.is_some_and(|side|
            view.combat.discovery().has(side, DiscoveryKind::Ship, ship.entity_id));
        // Presentation status is emitted only for already-visible ships;
        // it cannot bypass the host's authoritative fog or ownership.
        // Timers remain in CombatWorld, never in a remote shadow game.
        let animation = view.ship_animation_phase(ship.ship_type, ship.entity_id);
        // Compact fixed-slot presentation data for owned weapons only.
        // These are real collider and timer values, not nominal ranges
        // from the artwork catalog or a client-side weapon simulation.
        let weapons: Vec<_> = if owned {
            (0..5).filter_map(|slot| {
                let range = view.combat.weapon_range(ship.entity_id, slot).ok().flatten();
                let charge = view.combat.weapon_charge(ship.entity_id, slot).ok().flatten();
                let marker = view.combat.weapon_targeting_marker(ship.entity_id, slot)
                    .filter(|&point| !fog || sources.covers(point, measurements));
                if range.is_none() && charge.is_none() && marker.is_none() { return None; }
                let aim = view.combat.weapon_automatic_status(ship.entity_id, slot)
                    .ok().flatten().and_then(|status| status.asteroid_aim_point)
                    .filter(|&point| !fog || sources.covers(point, measurements));
                // Use the post-physics indexed contacts, exactly as the
                // local overlay. Do not query hidden targets or scan fleets.
                let mut lines = Vec::new();
                if overlay && range.is_some_and(|range| range.enabled) {
                    if let (Some(has_obstacles), Ok(Some(contacts))) =
                        (view.player_authority.weapon_obstacles_enabled(),
                            view.combat.weapon_range_contacts(ship.entity_id, slot))
                    {
                        for &target_id in contacts.ship_ids {
                            if visible_ids.as_ref().is_some_and(|ids| !ids.contains(&target_id)) { continue; }
                            measurements.weapon_overlay_geometry_queries += 1;
                            let Ok(Some(geometry)) = view.combat.query_weapon_target_geometry(
                                ship.entity_id, slot, target_id, view.collision_matrix, has_obstacles)
                            else { continue };
                            if !geometry.enemy_hull_overlaps_range { continue; }
                            let point = geometry.closest_hull_point;
                            if fog && !sources.covers(point, measurements) { continue; }
                            let target_aim = view.combat.weapon_target_point(ship.entity_id, slot, target_id)
                                .ok().filter(|&point| !fog || sources.covers(point, measurements));
                            lines.push(json!([point.x, point.y, geometry.line_obstructed,
                                target_aim.map(|aim| [aim.x, aim.y])]));
                            measurements.weapon_overlay_visible_contacts += 1;
                            measurements.weapon_overlay_obstructed_contacts +=
                                u64::from(geometry.line_obstructed);
                        }
                    }
                }
                measurements.weapon_status_slots_projected += 1;
                Some(json!({
                    "slot": slot,
                    "range": range.map(|range| {
                        let offset = range.center - body.motion.position;
                        json!([offset.x, offset.y, range.radius, range.enabled])
                    }),
                    "charge": charge.map(|charge| [
                        json!(charge.elapsed_seconds), json!(charge.event_seconds), json!(charge.paused),
                    ]),
                    "aim": aim.map(|point| [point.x, point.y]),
                    "marker": marker.map(|point| [point.x, point.y]),
                    "origin": range.filter(|_| !lines.is_empty())
                        .map(|range| [range.origin.x, range.origin.y]),
                    "contacts": lines,
                }))
            }).collect()
        } else { Vec::new() };
        let render_position = finale_focus
            .and_then(|_| view.player_authority.pluto_finale_ship_position(ship.entity_id))
            .unwrap_or(body.motion.position);
        let attack_marker_age = if spectator || view.player_attack_markers.is_empty() {
            None
        } else {
            view.attack_marker_age(side, ship.entity_id)
        };
        measurements.command_target_markers_projected += u64::from(attack_marker_age.is_some());
        let render_offset = render_position - body.motion.position;
        let mut snapshot = json!({
            "id": ship.entity_id,
            "side": ship.side, "ship_type": ship.ship_type,
            "weapons": weapons,
            // The original Beacon sprite reflects a genuine physical
            // enemy trigger. Only its command-authorized local owner can
            // receive the warning; it never discloses hidden ship IDs.
            "beacon_alert": if owned && ship.ship_type == bees_sim::ship_assets::BEACON_TYPE {
                Some(beacon_workspace.alerts.contains(&ship.entity_id))
            } else { None },
            "scout_beacon_charge_percent": if owned && ship.ship_type == bees_sim::combat_world::SCOUT_TYPE {
                view.combat.game_scout_beacon_charge_percent(ship.entity_id)
            } else { None },
            "striker_bomb_ready": if ship.ship_type == 19 {
                view.combat.game_striker_bomb_ready(ship.entity_id)
                    .or_else(|| view.combat.policy_striker_bomb_ready(ship.entity_id))
            } else { None },
            "weapon_eye_aiming_mask": matches!(ship.ship_type, 15 | 17 | 21)
                .then(|| view.combat.weapon_eye_aiming_mask(ship.entity_id)),
            "weapon_mount_poses": crate::presentation::weapon_mount_poses(view.combat, ship.entity_id, ship.ship_type),
            "weapon_charge_seconds": view.combat.ship_weapon_charge_seconds(ship.entity_id, ship.ship_type),
            "rocket_flare_bank": if crate::presentation::has_rocket_flare_art(ship.ship_type) {
                view.combat.ship_rocket_flare_bank(ship.entity_id, &body.motion)
            } else { None },
            // Only physical, already fog-visible ships expose their real
            // Barge charge visual phase. The LAN viewer never runs its
            // own charge timer or a parallel client-side combat machine.
            "barge_charge": if ship.ship_type == 0 {
                view.combat.barge_charge_visual_phase(ship.entity_id)
            } else { None },
            // A queued player input is private command intent, unlike the
            // visually observable charge animation. Never disclose it to
            // opponents or spectators, even when the hull is fog-visible.
            "barge_charge_queued": if owned && ship.ship_type == 0 {
                Some(view.combat.player_game_barge_charge_queued(ship.entity_id))
            } else { None },
            "barge_charge_input_available": if owned && ship.ship_type == 0 {
                Some(view.combat.player_game_barge_charge_ready(ship.entity_id))
            } else { None },
            "x": render_position.x, "y": render_position.y,
            "rotation": body.motion.rotation_degrees,
            "collider": wire_primary_hull(body.shape()),
            // Source CheckClickCollision also includes the Beehive
            // HealCollider. Keep it read-only and separately typed:
            // this is a click target, NEVER an enlarged combat hull.
            "input_healing_zone": body.input_healing_zone_shape()
                .map(wire_primary_hull),
            "collider_bounds": body.primary_bounds().map(|bounds| [
                [bounds.min.x + render_offset.x, bounds.min.y + render_offset.y],
                [bounds.max.x + render_offset.x, bounds.max.y + render_offset.y],
            ]),
            "animation_variant": animation.map(|(variant, _)| variant),
            "animation_seconds": animation.map(|(_, seconds)| seconds),
            // The audio wire timeline includes the opening; the sprite
            // timeline restarts when the physical gate reaches its loop.
            "warp_audio_elapsed_seconds": if ship.ship_type == bees_sim::combat_world::WARP_GATE_TYPE {
                view.combat.game_warp_gate_animation_elapsed(ship.entity_id)
            } else { None },
            "destination": if owned && body.motion.mobile && body.motion.has_target_coordinates {
                view.combat.ship_game_destination(ship.entity_id)
                    .map(|destination| [destination.x, destination.y])
            } else { None },
            "health": ship.vitals.health(), "max_health": ship.vitals.max_health(),
            // Source FleetShip TSV and mined cargo belong to the player's
            // owned physical fleet. Opposing commanders may inspect the
            // already-visible health bars, not private mineral income and
            // per-ship career value. No client-side scoring estimate.
            "tsv": owned.then(|| ship.vitals.tsv()),
            "base_tsv": owned.then(|| ship.vitals.max_tsv()),
            "mined_cargo": owned.then(|| ship.vitals.mined_cargo()),
            // Source Squad.SetColor uses a stable RGB independent of side.
            // Only already-fog-visible ships receive their visual color;
            // this is not a new command permission or roster disclosure.
            "color_rgb": view.roster.owning_squad(ship.entity_id)
                .and_then(|owner| view.player_authority.player_squad_color_rgb(owner)),
            // Allegiance is not command permission. AI-owned allies must
            // remain friendly in the remote view but never become selectable.
            "friendly": ship.side == side,
            "owned": owned, "discovered": discovered,
        });
        if let Some(age) = attack_marker_age {
            snapshot["attack_marker_age_seconds"] = json!(age);
        }
        Some(snapshot)
    }).collect();
    measurements.snapshot_visible_ships += ships.len() as u64;
    // The local native Codex records genuinely encountered ship classes
    // in non-campaign matches. A remote client can retain only these
    // already-fog-visible identities as presentation history; it must not
    // manufacture campaign unlocks or see unknown opposing fleet classes.
    let visible_ship_classes = (!spectator && view.campaign_codex.is_none()).then(|| {
        let names = source_ship_names();
        visible_ship_types.iter().enumerate().filter_map(|(kind, &seen)| {
            (seen && kind != usize::from(HUMAN_TARGET_TYPE))
                .then(|| source_codex_entry(kind, names, visible_class_vitals[kind]))
        }).collect::<Vec<_>>()
    });
    let obstacles: Vec<_> = view.combat.render_obstacles().filter_map(|(object, body)| {
        // These are canonical collision/level objects, not an approximate
        // client-side resource map. Missing or depleted mining rock bodies
        // cannot appear in selectable remote objectives.
        let map = view.combat.map_object(object.entity_id);
        // The host already owns the collider used by movement, weapons
        // and navigation. Send its small render-only description so
        // remote players can see genuine walls and mining asteroid hulls,
        // not fabricated point-sized obstacles. Unusually large polygon
        // paths use bounds-only fallback to limit per-frame bandwidth.
        let hull=wire_primary_hull(body.shape());
        let collider_bounds = body.primary_bounds().map(|bounds| [
            [bounds.min.x, bounds.min.y], [bounds.max.x, bounds.max.y],
        ]);
        let range_visible = map.is_some() && if fog {
            view.combat.range_visible_map_objects_for_side(side)
                .is_some_and(|visible| visible.contains(&object.entity_id))
        } else {
            // Source no-fog games use one global weapon-trigger union.
            // Keep the LAN view consistent with the local renderer.
            view.combat.range_visible_map_object_ids().contains(&object.entity_id)
        };
        // Unity's MapObject visibility is driven by weapon RangeCollider
        // contacts independently of ship fog. Preserve that disclosure for
        // LAN clients even when a large object's center is outside the fog
        // stencil; other hidden obstacles remain filtered.
        if fog && !range_visible && !sources.covers(body.pose.position, measurements) {
            return None;
        }
        // The original mission banner exposes a center-visible demolition
        // target's HP even without weapon-range contact. This objective
        // disclosure is distinct from the ordinary MapObject health bar.
        let disclose_health = range_visible || view.demolition
            .is_some_and(|objective| objective.target_map_object_id == object.entity_id);
        let mut projection = json!({
            "id": object.entity_id,
            "kind": object.kind as u8,
            "collider": hull,
            "collider_bounds": collider_bounds,
            "mining": object.kind == ObstacleKind::MiningAsteroid,
            "x": body.pose.position.x, "y": body.pose.position.y,
            "rotation": body.pose.rotation_degrees,
            // Source-authored collision asteroid atlas identity. A remote
            // player draws this same prefab sprite, never inferred art
            // from obstacle radius, health, or user-facing map category.
            "asteroid_prefab": if object.kind == ObstacleKind::CollisionAsteroid {
                body.source_asteroid_prefab_number
            } else { None },
            "mining_prefab": if object.kind == ObstacleKind::MiningAsteroid {
                body.source_mining_prefab_number
            } else { None },
            "health": if map.is_some() && !disclose_health {
                None
            } else {
                object.vitals.map(|v| v.health).or_else(|| map.map(|v| v.health))
            },
            "map_object_kind": map.map(|object| object.kind as u8),
            "max_health": map.filter(|_| disclose_health).map(|object| object.max_health),
            "range_visible": range_visible,
        });
        // Only the composite source terrain carries this cosmetic identity.
        // Avoid adding a null field to every asteroid and wall on each frame.
        if let Some(visual) = body.source_terrain_visual {
            projection["terrain_visual"] = json!(visual);
        }
        if let Some(visual) = &body.source_visual {
            projection["source_visual"] = json!({
                "collider": wire_primary_hull(&visual.shape),
                "color": visual.color,
                "alpha": visual.alpha,
            });
        }
        if object.kind == ObstacleKind::CollisionAsteroid &&
            object.vitals.is_some_and(|vitals|
                (vitals.health as f32 / vitals.effective_max_health as f32) < 0.5)
        {
            projection["asteroid_cracked"] = json!(true);
        }
        // Only FireTanks need the optional source damage frame; omit
        // the key for thousands of ordinary rocks/walls in large maps.
        if let Some(stage) = map
            .filter(|object| object.kind == bees_sim::map_object::MapObjectKind::FireTank)
            .and_then(|object| crate::presentation::fire_tank_sprite_stage(
                object.health, object.max_health,
            ))
        {
            projection["fire_tank_stage"] = json!(stage);
            if let Some(variant) = map.and_then(|object| object.fire_tank_sprite_variant) {
                projection["fire_tank_sprite_variant"] = json!(variant);
            }
            if let Some(positions) = map.and_then(|object| object.fire_tank_smoke_positions) {
                projection["fire_tank_smoke_positions"] = json!(positions);
                projection["fire_tank_smoke_frames_per_second"] = json!(
                    map.and_then(|object| object.fire_tank_smoke_frames_per_second));
                projection["fire_tank_has_smoke"] = json!(
                    map.and_then(|object| object.fire_tank_has_smoke));
            }
            if let Some(elapsed) = map.and_then(|object|
                object.fire_tank_smoke_elapsed_seconds)
            {
                projection["fire_tank_smoke_elapsed_seconds"] = json!(elapsed);
            }
        }
        Some(projection)
    }).collect();
    // Active non-colliding fragments already have authoritative IDs,
    // pooled prefab identities, poses and fade state. Do not send their
    // velocities, RNG, parents or hidden positions to the presentation.
    // Colliding child shards remain in the existing obstacle projection.
    let asteroid_pieces: Vec<_> = view.combat.render_asteroid_pieces()
        .filter_map(|piece| {
            let point = piece.pose.position;
            if fog && !sources.covers(point, measurements) {
                measurements.asteroid_pieces_fog_culled += 1;
                return None;
            }
            measurements.asteroid_pieces_projected += 1;
            Some(json!({
                "id": piece.entity_id,
                "prefab": piece.prototype.prefab_number,
                "x": point.x, "y": point.y,
                "rotation": piece.pose.rotation_degrees,
                "opacity": piece.sprite_opacity(),
            }))
        }).collect();
    // Visual-only projectiles are sampled from the authoritative physical
    // world after the completed step, never simulated by the remote client.
    // The source fog restricts shots just as it restricts enemy hulls.
    let mut audible_beam_ids = Vec::new();
    let mut has_bomb_attachments = false;
    let projectiles: Vec<_> = view.combat.render_projectiles().filter_map(|(shot, body)| {
        let pose = view.combat.projectile_display_pose(shot, body)?;
        let position = pose.position;
        let shot_visible = !fog || sources.covers(position, measurements);
        // Unity emits the sound at the cannon, even after the growing
        // beam's center leaves view. A hidden shot and hidden shooter do
        // not disclose a projectile identity to the other side.
        if shot.projectile_type == 8 &&
            (shot_visible || shot.owner.shooter_side == side ||
                visible_ids.as_ref().is_some_and(|ids| ids.contains(&shot.owner.shooter_id)))
        {
            audible_beam_ids.push(shot.entity_id);
        }
        if !shot_visible { return None; }
        let mut snapshot = json!({
            "id": shot.entity_id,
            "type": shot.projectile_type,
            "x": position.x, "y": position.y,
            "rotation": pose.rotation_degrees,
            // The shared CombatWorld owns each mutable projectile's true
            // collider, including stretched beams and growing explosions.
            // Never approximate combat range from a static projectile type.
            "collider": body.shape().map(wire_primary_hull),
            "collider_bounds": body.primary_bounds().map(|bounds| [
                [bounds.min.x, bounds.min.y],
                [bounds.max.x, bounds.max.y],
            ]),
        });
        if let Some(age) = shot.artwork_elapsed_seconds(body, view.fixed_step_seconds) {
            snapshot["artwork_age_seconds"] = json!(age);
        }
        if let Some((target, offset, rotation)) = shot.display_bomb_attachment()
            .filter(|(target, _, _)| visible_ids.as_ref().is_none_or(|ids| ids.contains(target)))
        {
            // Never reveal the identity or local frame of a hull whose
            // current pose was withheld from this faction.
            snapshot["bomb_attachment"] = json!({
                "ship_id": target, "offset": [offset.x, offset.y], "rotation": rotation,
            });
            measurements.attached_bombs_projected += 1;
            has_bomb_attachments = true;
        }
        if shot.projectile_type == 8 {
            if let Some(rgb) = view.beam_color(shot.owner.shooter_id) {
                snapshot["beam_color_rgb"] = json!(rgb);
            }
        }
        Some(snapshot)
    }).collect();
    audible_beam_ids.sort_unstable();
    // Preserve the authoritative source registration order for LAN tab,
    // type-selection and keyboard cycling, including dynamically admitted
    // source squads. Retired lifetimes are skipped by the same live roster.
    let squads: Vec<_> = view.roster.source_order().iter().copied().filter_map(|owner| {
        let squad = view.roster.get(owner)?;
        let owned = !spectator && owns_player_side(view, owner, side);
        let members: Vec<_> = squad.members.iter().copied()
            .filter(|id| owned || visible_ids.as_ref().map_or(true, |ids| ids.contains(id))).collect();
        if members.is_empty() { return None; }
        // Gameplay and remote HUD read the SAME live command director and
        // mutable source player preferences. No network-side squad state.
        let command = if owned { view.commands.current_kind(owner)
            .map(|kind| format!("{kind:?}")) } else { None };
        let permissions = view.player_authority.player_permissions(owner);
        // The optional Python client links selected squads to their live
        // orders using only already-disclosed hulls.
        let command_targets: Vec<_> = if owned &&
            view.commands.current_selection(owner).is_some_and(|selection|
                matches!(selection.origin(),
                    bees_gameplay::commands::NativeCommandOrigin::Local(local)
                    if local.source == bees_gameplay::commands::NativeLocalCommandSource::Player) &&
                matches!(selection.kind(),
                    bees_hivemind::dispatch::LocalCommandKind::Aggressive |
                    bees_hivemind::dispatch::LocalCommandKind::BombingRun))
        {
            view.commands.selected_enemy(owner).and_then(|target| view.roster.get(target))
                .into_iter().flat_map(|target| target.members.iter().copied())
                .filter(|id| visible_ids.as_ref().map_or(true, |ids| ids.contains(id))).collect()
        } else { Vec::new() };
        let controllable = owned && permissions.is_some_and(|p| p.can_accept_input);
        let mut projection = json!({
            "owner": owner, "side": squad.side, "owned": owned,
            "command_targets": command_targets,
            "controllable": controllable,
            "carrier_squad": owned && view.player_authority.player_carrier_squad(owner) == Some(true),
            "scout_beacon_enabled": owned && view.squad_has_beacon_enabled_scout(owner),
            // Source Ctrl+A selects only top-level player squads. A live
            // Queen/Carrier child may be individually controllable, but
            // mass selection must not silently include every dependent
            // drone in addition to its source parent.
            "source_root": owned && squad.mother_squad.is_none(),
            "locked_on": if owned { permissions.map(|p| p.locked_on) } else { None },
            "members": members,
            // The locally controllable squad's original lead ship class
            // drives its player-facing tab. Do not expose hidden enemy
            // composition or create a second network-only squad registry.
            "lead_ship_type": if owned {
                squad.members.first().and_then(|&id|
                    view.combat.ship(id).map(|ship| ship.ship_type))
            } else { None },
            "source_number": if owned { squad.source_hotkey_number } else { None },
            "source_name": if owned { squad.source_name.as_deref() } else { None },
            // Source LevelInputManager wraps 1..0 against the original
            // squad count, not the number of survivors visible today.
            "original_squad_count": if owned { squad.original_squad_count } else { None },
            "command": command,
            "cease_fire": if owned { view.player_authority.player_cease_fire(owner) } else { None },
            "chasing": if owned { Some(view.player_authority.player_should_chase(owner)) } else { None },
            "match_speed": if owned {
                Some(view.player_authority.player_matched_speed(owner).is_some())
            } else { None },
            "shooting": if owned { view.player_authority.player_shooting_strategy(owner)
                .map(|strategy| strategy.id) } else { None },
        });
        if controllable && !view.point_fire_ships.is_empty() {
            let mut seen = HashSet::new();
            let fire_orders: Vec<_> = squad.members.iter().filter_map(|&id| {
                let aim = view.point_fire_aim(id)?;
                let demolition = aim.object.is_some();
                if !seen.insert(crate::presentation::fire_marker_key(aim.point, demolition)) ||
                    (fog && !aim.visible(|point| sources.covers(point, measurements)))
                { return None; }
                Some(([aim.point.x, aim.point.y], demolition, aim.object.map(|(id, _)| id)))
            }).collect();
            if !fire_orders.is_empty() {
                measurements.point_fire_markers_projected += fire_orders.len() as u64;
                projection["fire_orders"] = json!(fire_orders);
            }
        }
        Some(projection)
    }).collect();
    // The commander receipt, squad command plan, turret internals, and
    // persistent career knowledge are never placed in observer JSON.
    // Public nearby allied hulls still use the SAME source-side fog.
    let player_match = if spectator { None } else {
        view.player_match_for_side(side)
    };
    json!({
        "kind": "world_state", "protocol": 1,
        "world_id": view.world_id.0,
        "episode_revision": view.episode_revision,
        "tick": view.tick, "fixed_step_seconds": view.fixed_step_seconds,
        "music_location": music_location, "activate_audio": activate_audio,
        "map_background": map_background,
        "camera_zoom": camera_zoom, "camera_motion": camera_motion,
        "camera_edge_scrolling": camera_edge_scrolling, "audio_events": audio_events,
        "audible_beam_ids": audible_beam_ids,
        "has_bomb_attachments": has_bomb_attachments,
        "viewer_side": viewer,
        "human_side": view.player_authority.player_human_side(),
        // Only the authenticated side's live scoreboard, projected with
        // the same per-side privacy boundary as visible ships/commands.
        // No separate client-side tally or full-World event replay.
        "player_score": player_match.map(|(score, _)| score),
        "player_match_counts": player_match.and_then(|(_, counts)| counts)
            .map(|(lost, returned, kills)| json!({
                "ships_lost": lost,
                "ships_returned": returned,
                "ships_destroyed_by_player": kills,
                "ships_lost_by_type": view.loss_types_for_side(side),
            })),
        "player_minerals_mined": if spectator { None } else {
            view.minerals_mined_for_side(side)
        },
        "campaign_mining_progress": if spectator { None } else {
            view.campaign_mining_progress_for_side(side)
                .map(|(mined, capacity)| json!({ "mined": mined, "capacity": capacity }))
        },
        // Source-owned story pacing, including genuine encounters
        // that occur after the first physics tick.
        "briefing_requires_ack": requires_briefing_ack,
        // Both sides use the one authoritative Level clock. The opposing
        // side sees only this pause flag, never the owner's private story.
        "briefing_paused": briefing_paused,
        "can_surrender": !spectator && view.can_surrender(side),
        "can_activate_retreat":
            !spectator && view.can_activate_retreat(side),
        "targeted_map_object_fire": true,
        "targeted_demolition_fire": true,
        // Only authenticated side-owned vision and its authored fading
        // masks are sent. The remote window reuses the native pixel stencil
        // instead of revealing old sprites outside the current host sight.
        "fog_enabled": source_fog,
        "fog_sources": if source_fog { sources.0.circles().iter().map(|(position, radius)|
            json!({"x": position.x, "y": position.y, "radius": radius})
        ).collect::<Vec<_>>() } else { Vec::new() },
        "map_bounds": [[bounds.min.x, bounds.min.y], [bounds.max.x, bounds.max.y]],
        "terminal_result": view.terminal_result.map(|result| result.winner_side),
        // Preserve the source distinction between timeout/draw, elimination
        // and successful extraction, instead of guessing from winner_side.
        "terminal_outcome": view.terminal_result.map(|result| json!({
            "winner_side": result.winner_side,
            "timed_out": result.timed_out,
            "extraction_victory": result.extraction_victory,
            "duration_seconds": result.duration_seconds,
            "bee_side_eliminated": result.bee_side_eliminated,
            "human_side_eliminated": result.human_side_eliminated,
            "label": crate::presentation::battle_outcome_label(result),
            "reason": crate::presentation::battle_outcome_reason(view, result),
        })),
        // Present the SAME authored Level cue as local play. Story text is
        // restricted to its campaign player's view, never broadcast to an
        // independently authenticated opposing side.
        "campaign_dialogue": if !spectator &&
            view.campaign_dialogue_side == Some(side) {
            // Dedicated multiplayer hosts have no local viewer. Protect
            // the source-authored story with its own immutable campaign
            // owner, never with a temporary local/remote input override.
            view.campaign_dialogue.map(|(sequence, cue)| json!({
                "sequence": sequence,
                "cue": cue,
                "line_count": crate::presentation::campaign_dialogue::line_count(cue),
                "briefing_line_count": crate::presentation::campaign_dialogue::briefing_line_count(cue),
                "carrier_tutorial": view.offers_carrier_tutorial(side),
                "camera_ship": view.campaign_camera_subject_for(side).map(|(id, _)| id),
                "scout_alarm": view.campaign_scout_alarm,
                "scout_moved_from_start": view.pluto_scout_tutorial_for(side),
                "reinforcements_scout": view.pluto_reinforcements_scout_for(side),
                "pluto_fleet_practice": view.pluto_fleet_practice,
                "gunship_attack_prompt": view.campaign_gunship_attack_prompt_for(side),
                "finale_focus": finale_focus.map(|point| [point.x, point.y]),
                "opening_hud_locked": view.campaign_opening_hud_locked_for(side),
                "mining_sites": view.briefing_mining_sites(side)
                    .map(|site| [site.x, site.y]).collect::<Vec<_>>(),
                "lines": crate::presentation::campaign_dialogue::
                    displayed_lines(cue).collect::<Vec<_>>(),
            }))
        } else { None },
        // The authored story state machine supplies a stable mission ID
        // independently of the physical win-condition kind below. Remote
        // clients can identify all twelve campaigns, including those with
        // extraction, survival, or rescue objectives, without private cues.
        "campaign_mission": view.campaign_objective,
        // Mission rules and target IDs are public to both authenticated
        // sides just as in local play. Positions, health and visibility
        // still come ONLY from the host's fog-filtered ship/obstacle list.
        // Mission dialogue remains independently restricted above.
        "campaign_objective": if let Some(objective) = view.survival {
            Some(json!({
                "kind": "survival",
                "titania_defense": view.campaign_objective == Some(
                    bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaBeenoculars),
                "pluto_evacuation": view.campaign_objective == Some(
                    bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoEvacuation),
                "protected_ship_id": objective.protected_ship_id,
                "defending_side": objective.defending_side,
                "elapsed_seconds": objective.elapsed_seconds,
                "duration_seconds": objective.duration_seconds,
                "seconds_remaining": objective.seconds_remaining,
                "reinforcements_pending": view.reinforcement_waves_pending,
                "next_reinforcement_tick": view.next_reinforcement_tick,
                "last_reinforcement_tick": view.last_reinforcement_tick,
            }))
        } else if let Some(objective) = view.demolition {
            Some(json!({
                "kind": "demolition",
                "attacking_side": objective.attacking_side,
                "target_map_object_id": objective.target_map_object_id,
                "duration_seconds": objective.duration_seconds,
                "seconds_remaining": objective.seconds_remaining,
            }))
        } else if let Some(objective) = view.escort {
            Some(json!({
                "kind": "escort",
                "escorting_side": objective.escorting_side,
                "escorted_ship_id": objective.escorted_ship_id,
                "duration_seconds": objective.duration_seconds,
                "seconds_remaining": objective.seconds_remaining,
            }))
        } else if let Some((exiting_side, _, escort)) =
            view.combat.extraction_objective()
        {
            (!escort).then(|| json!({
                "kind": "extraction",
                "exiting_side": exiting_side,
                "retreat_on_exit": view.combat.extraction_is_withdrawal(),
                "titania_minesweeper": view.campaign_objective ==
                    Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaMinesweeper),
                "mine_and_withdraw": matches!(view.campaign_objective,
                    Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::UranusDefensive |
                         bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptuneProduction)),
            }))
        } else if let Some(exiting_side) =
            view.combat.pending_player_retreat_side()
        {
            // The source retreat button is visible before the player
            // creates its physical Zone. Opponents know the mission,
            // never the not-yet-present trigger's private geometry.
            Some(json!({
                "kind": "withdrawal_pending",
                "exiting_side": exiting_side,
            }))
        } else if let Some(barges) = view.rescue_barges {
            // Original rescue squad identities are private to the
            // authenticated campaign owner; the opponent sees only
            // the public mission objective, not hidden hull casualties.
            let own = view.campaign_dialogue_side == Some(side);
            Some(json!({
                "kind": "barge_rescue",
                "rescuer_side": view.campaign_dialogue_side,
                "barges_remaining": if own {
                    Some(barges.iter().filter(|id| view.combat.ship(**id)
                        .is_some_and(|ship| !ship.vitals.is_dead())).count())
                } else { None },
                // The player's actual three rescue hull IDs are needed for
                // mission highlighting, but never identify hidden targets
                // to an opposing authenticated commander.
                "barge_ids": if own { Some(barges) } else { None },
            }))
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoReinforcements,
        ) {
            // The tutorial selection is part of the human campaign, not
            // an opponent's tactical input, and is shared only with the
            // authenticated owner. The enemy wave remains physical.
            let owner = view.campaign_dialogue_side == Some(side);
            Some(json!({
                "kind": "pluto_reinforcements",
                "player_side": view.campaign_dialogue_side,
                "scout_selected": owner.then(|| view.campaign_dialogue
                    .is_some_and(|(_, cue)| matches!(cue,
                        bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsScoutSelected |
                        bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsCombatReady))),
                "combat_released": owner.then(|| view.campaign_dialogue
                    .is_some_and(|(_, cue)| matches!(cue,
                        bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsCombatReady))),
            }))
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoAnomaly,
        ) {
            Some(json!({
                "kind": "pluto_anomaly",
                "player_side": view.campaign_dialogue_side,
                "honeybee_spotted": view.campaign_dialogue_side
                    .filter(|owner| *owner == side)
                    .map(|_| view.campaign_dialogue.is_some_and(|(_, cue)|
                        matches!(cue,
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeSpotted |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutWithdrawing |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutReport |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutReportComplete |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipArrived |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipApproaching |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipContact |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipBriefingComplete |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeDestroyed))),
                "gunship_arrived": view.campaign_dialogue_side
                    .filter(|owner| *owner == side)
                    .map(|_| view.campaign_dialogue.is_some_and(|(_, cue)|
                        matches!(cue,
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipArrived |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipApproaching |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipContact |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipBriefingComplete |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeDestroyed))),
                "gunship_briefed": view.campaign_dialogue_side
                    .filter(|owner| *owner == side)
                    .map(|_| view.campaign_dialogue.is_some_and(|(_, cue)|
                        matches!(cue,
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipBriefingComplete |
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeDestroyed))),
                "honeybee_destroyed": view.campaign_dialogue_side
                    .filter(|owner| *owner == side)
                    .map(|_| view.campaign_dialogue.is_some_and(|(_, cue)|
                        matches!(cue,
                            bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeDestroyed))),
            }))
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoPushback,
        ) {
            Some(json!({
                "kind": "pluto_pushback",
                "player_side": view.campaign_dialogue_side,
            }))
        } else if matches!(view.campaign_objective,
            Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptuneSeizeMeans |
                 bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptunePressingForward |
                 bees_gameplay::campaign_dialogue::CampaignObjectiveKind::UranusOffensive)
        ) {
            // All three campaigns use the same physical elimination rule.
            // Their public story identity is carried separately above;
            // do not duplicate its mapping in transport-specific code.
            Some(json!({
                "kind": "campaign_elimination",
                "attacking_side": view.campaign_dialogue_side,
            }))
        } else if let Some(target) = view.target_ship {
            // Goal identity is public mission rules, but current target
            // HP and coordinates still obey the normal fog-filtered ship
            // projection and are never copied into this summary.
            Some(json!({
                "kind": "target_ship",
                "attacking_side": target.attacking_side,
                "target_ship_id": target.target_ship_id,
            }))
        } else { None },
        // An authored exit is also public to both opponents in the local
        // native game; it cannot disclose a hidden hull or current position.
        "escort_destination": view.escort.and_then(|_|
            view.combat.escorted_destination_bounds().map(|bounds| [
                [bounds.min.x, bounds.min.y],
                [bounds.max.x, bounds.max.y],
            ])
        ),
        "extraction_destination": view.visible_extraction_objective()
            .filter(|(_, _, escort)| !*escort)
            .map(|(_, bounds, _)| [
                [bounds.min.x, bounds.min.y],
                [bounds.max.x, bounds.max.y],
            ]),
        // Every authenticated commander sees Level-owned wave activity,
        // without exposing reserved ship identities or mission story cues.
        "reinforcements": Some(json!({
            "pending": view.reinforcement_waves_pending,
            "next_tick": view.next_reinforcement_tick,
            "last_arrival_tick": view.last_reinforcement_tick,
        })),
        // Codex is original campaign progression, not a fog-visibility
        // shortcut. Publish classes only to the authenticated source
        // player. An opponent may not inherit this owner's career.
        "campaign_codex_gate": !spectator && view.campaign_codex.is_some(),
        "campaign_codex_types": view.campaign_codex
            .filter(|(player_side, _)| !spectator && *player_side == side)
            .map(|(_, allowed)| allowed.iter().enumerate()
                .filter_map(|(kind, &known)| known.then_some(kind as u8))
                .collect::<Vec<_>>()),
        "campaign_codex_entries": view.campaign_codex
            .filter(|(player_side, _)| !spectator && *player_side == side)
            .map(|(_, allowed)| {
                let names = source_ship_names();
                allowed.iter().enumerate().filter_map(|(kind, &known)| {
                    (known && kind != usize::from(HUMAN_TARGET_TYPE))
                        .then(|| source_codex_entry(kind, names, visible_class_vitals[kind]))
                }).collect::<Vec<_>>()
            }),
        "visible_ship_classes": visible_ship_classes,
        "ships": ships, "squads": squads, "obstacles": obstacles,
        "projectiles": projectiles,
        "asteroid_pieces": asteroid_pieces,
    })
}
