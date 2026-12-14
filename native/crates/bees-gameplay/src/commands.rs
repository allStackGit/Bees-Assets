//! Native gameplay command execution at the HiveMind / CombatWorld boundary.
//!
//! This is NOT a second simulation implementation. The command director
//! invokes the same shared physics world and formation navigation used by
//! user orders, the render client, and headless evaluation.
//!
//! The authored movement and timer phases share one CombatWorld across
//! ordinary squad orders, resource commands and attacking strategies.
//! Striker BombingRun and Barge Charge use the shared combat world and
//! require authentic Level-supplied carrier, contact and weapon inputs.
//! Missing authored inputs fail closed; unsupported commands are not credited.
//! Fleet credits remain Level-owned, and source shooting/targeting rewards
//! are never fabricated by the command director.

use std::collections::{BTreeMap, HashMap, HashSet};

use bees_hivemind::dispatch::{
    resolve_hivemind_command, LocalCommandKind, ResolvedHiveMindCommand,
    SquadCommandComposition,
};
use bees_hivemind::outcomes::{
    FinalizedCommand, OutcomeSettlement,
};
use bees_hivemind::protocol::{
    HiveMindProtocolError, ValidatedStrategySelection, ValidatedTargetingSelection,
    StrategyIdentity, TARGETING_STRATEGIES,
};
use bees_hivemind::session::StrategyReceipt;
use bees_hivemind::session::SquadLifetime;
use bees_sim::collision::Aabb;
use bees_sim::combat_world::{CombatWorld, CombatWorldError, CombatRecoveryView, GamePointOrder};
use bees_sim::geometry::Vec2;
use bees_sim::navigation_runtime::NavigationRuntime;
use bees_sim::simulation::RandomStream;
use bees_sim::squad_movement::{
    issue_squad_move, issue_squad_tracked_move, set_squad_game_speed,
    stop_squad_game_movement, SquadFormationMember,
    SquadFormationOptions, SquadOrderError,
};
use bees_sim::timer::ScaledTimer;
use crate::squads::{NativeSquadEntry, NativeSquadRoster};
use crate::squad_geometry::SquadMemberOffset;

mod mining;
mod identity;
pub use identity::{NativeCommandSelection, NativeCommandSelectionCheckpoint, NativeCommandOrigin,
    NativeLocalCommandIdentity, NativeLocalCommandSource, NativeLocalCommandAction};
mod heal;
mod scouting;
mod full_retreat;
mod circle;
mod swipe;
mod targeting;
mod in_and_out;
mod aggressive;
mod bombing;
mod charge;
pub use self::charge::NativeChargeTimerSnapshot;
use self::charge::NativeChargeRun;
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct NativeMiningInitialState {
    pub target_id: i64,
    pub destination_offset: Vec2,
    pub eligible: Vec<i64>,
    pub currently_mining: Vec<i64>,
    /// Per-ship source animation time at the physical scene handoff.
    /// Older Unity exports omit it and resume their enrolled animations at zero.
    pub animation_elapsed: Vec<(i64, f32)>,
    pub has_found_all: bool,
    pub mined_tsv: i64,
    pub mining_timer: Option<ScaledTimer>,
    pub stop_moving_timer: Option<ScaledTimer>,
}

#[derive(Clone, Copy)]
pub struct NativeCircleInitialState {
    pub reached_enemy: bool,
    pub has_set_ideal_distance: bool,
    pub ideal_distance: f32,
    pub last_destination: Vec2,
}
pub use self::bombing::{
    NativeBombWeapon, NativeBombingActivation, NativeBombingTimerSnapshot,
    NativeBombingRun, assign_initial_bombing_run_targets,
};
use self::bombing::defenseless_carrier_strikers;
pub use self::aggressive::{
    NativeAggressiveCommandSnapshot, NativeAggressiveSnapshotPhase,
    assemble_aggressive_snapshot_from_live_weapons,
};
use self::aggressive::AggressiveRun;
pub use self::aggressive::ImportedAggressiveState;
pub use self::targeting::{
    NativeCommandTargetQueue, NativeEnemyTargetStats,
    sort_native_command_targets, sort_native_game_bomb_targets,
    select_native_game_bomb_target,
};
pub use self::circle::{
    NativeCircleCommandSnapshot, assemble_circle_snapshot_from_live_weapons,
};
pub use self::swipe::{
    NativeSwipeCommandSnapshot, assemble_swipe_snapshot_from_live_weapons,
};
use self::swipe::SwipeRun;
use self::in_and_out::InAndOutRun;
use self::circle::CircleRun;
use self::full_retreat::FullRetreatRun;
use self::mining::MiningRun;
use self::heal::HealRun;
use self::scouting::ScoutingRun;

const COMMAND_FREQUENCY_SECONDS: f32 = 3.0;
const RANDOM_POSITION_ATTEMPTS: usize = 35;
const RANDOM_MIN_DISTANCE: f32 = 32.0;
const GUARD_PADDING: f32 = 4.0;
const MINING_RATE_SECONDS: f32 = 5.0;
const MINING_COMMAND_TIMEOUT_SECONDS: f32 = 600.0;
const GUARD_SPEED_MATCH_DISTANCE_SQUARED: f32 = 1.5 * 1.5;

#[derive(Clone, Copy, Debug)]
pub struct NativeSquadOrder<'a> {
    pub targeting: Option<crate::squad_targeting::NativeInstalledTargeting>,
    /// Captured exact squad lifecycle (distinct from numeric entity ID).
    pub owner: SquadLifetime,
    pub members: &'a [SquadFormationMember],
    /// Unity Squad.GetPosition: world-coordinate center of live bounds.
    /// Supply the actual bounding-box center; do not average ship centers.
    pub squad_center: Vec2,
    pub formation: SquadFormationOptions,
    /// Live, command-targeted enemy squad obtained from the same Level.
    /// The native core never invents an opponent from training data.
    pub enemy: Option<NativeEnemySquad>,
    /// Required only for Scouting: real Squad.MaxSight and the source
    /// ConfigData.Configuration.HumanSide, supplied by the owning Level.
    pub scouting: Option<NativeScoutingContext>,
}

/// Owned form used only while importing an active source command. The
/// scene builder turns it into the borrowed order expected by the command
/// director after the full native roster exists.
pub struct NativeAggressiveImportOrder {
    pub owner: SquadLifetime,
    pub targeting: Option<crate::squad_targeting::NativeInstalledTargeting>,
    pub enemy: NativeEnemySquad,
    pub squad_center: Vec2,
    pub formation: SquadFormationOptions,
    pub members: Vec<SquadFormationMember>,
}

pub struct NativeSquadImportOrder {
    pub owner: SquadLifetime,
    pub squad_center: Vec2,
    pub formation: SquadFormationOptions,
    pub members: Vec<SquadFormationMember>,
}

#[derive(Clone)]
pub struct NativeScoutingInitialState {
    pub scout_ids: Vec<i64>,
    pub beacon_timer: Option<ScaledTimer>,
    pub after_sighting: Option<ScaledTimer>,
}

#[derive(Clone)]
pub struct NativeHealInitialState {
    pub hives: Vec<i64>,
    pub pending: Vec<i64>,
    pub assigned: Vec<(i64, i64)>,
    pub waiting: Vec<i64>,
    pub healing: Vec<i64>,
    pub healing_timer: Option<ScaledTimer>,
    pub earned_tsv: i64,
}

#[derive(Clone)]
pub struct NativeFullRetreatInitialState {
    pub gate_id: i64,
    pub participants: Vec<i64>,
    pub waiting: Vec<i64>,
    pub warp_poll: ScaledTimer,
    pub wait_precedes_timeout: bool,
    pub gate_opening_elapsed: f32,
    pub gate_ready_loop_elapsed: f32,
    pub earned_tsv: i64,
}

#[derive(Clone)]
pub struct NativeSwipeInitialState {
    pub reached_enemy: bool,
    pub destination: Vec2,
    pub target_original_queue: Vec<i64>,
    pub target_pending_queue: Vec<i64>,
    pub retained_targets: Vec<(i64, i64)>,
}

#[derive(Clone)]
pub struct NativeInAndOutInitialState {
    pub reached_enemy: bool,
    pub return_point: Vec2,
    pub target_original_queue: Vec<i64>,
    pub target_pending_queue: Vec<i64>,
    pub retained_targets: Vec<(i64, i64)>,
}

#[derive(Clone)]
pub struct NativeRetreatInitialState {
    pub already_safe: bool,
    pub command_poll: Option<ScaledTimer>,
    pub delay_finalize: Option<ScaledTimer>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeScoutingContext {
    pub max_sight: f32,
    pub human_side: i32,
}

impl NativeScoutingContext {
    pub fn valid(self) -> bool {
        self.max_sight.is_finite() && self.max_sight >= 0.0 &&
            self.human_side > 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeEnemySquad {
    /// Exact enemy lifecycle captured at command activation, not the
    /// numeric pooled Squad ID alone. This prevents target substitution
    /// before the attack command's first source timer callback.
    pub owner: SquadLifetime,
    pub position: Vec2,
    pub max_range: f32,
    pub is_alive: bool,
}

impl NativeEnemySquad {
    pub fn valid(self) -> bool {
        self.owner.valid() && self.position.is_finite() &&
            self.max_range.is_finite() && self.max_range >= 0.0
    }
}

/// Current Level.State.Squads entry. The owner contains the full lifecycle,
/// so a pooled squad reusing an ItemId is never the previous follow target.
/// Callers provide entries in actual Level.State.Squads iteration order.
#[derive(Clone, Copy, Debug)]
pub struct NativeFriendlySquad {
    pub owner: SquadLifetime,
    pub side: i32,
    pub position: Vec2,
    pub is_alive: bool,
    /// Current Unity command kind (including player/scripted commands),
    /// derived from the live Level registry, not this director alone.
    pub active_command: Option<LocalCommandKind>,
    /// For active Guards: the exact protected squad lifecycle.
    pub guarded_squad: Option<SquadLifetime>,
    /// Live Squad.GetWidth()/GetHeight(), not an inferred point radius.
    pub width: f32,
    pub height: f32,
    /// Unity Squad.GetSlowestShipSpeed() from authored ship Speed values.
    pub slowest_ship_speed: f32,
}

impl NativeFriendlySquad {
    pub fn valid(self) -> bool {
        self.owner.valid() && self.position.is_finite() &&
        self.width.is_finite() && self.width >= 0.0 &&
        self.height.is_finite() && self.height >= 0.0 &&
        self.slowest_ship_speed.is_finite() &&
        self.slowest_ship_speed >= 0.0 &&
        match (self.active_command, self.guarded_squad) {
            (Some(LocalCommandKind::Guard), Some(target)) =>
                target.valid() && target.level_id == self.owner.level_id,
            (Some(LocalCommandKind::Guard), None) => false,
            (_, None) => true,
            (_, Some(_)) => false,
        }
    }
}

impl NativeSquadOrder<'_> {
    pub fn valid(self) -> bool {
        self.owner.valid() && self.squad_center.is_finite() &&
        self.formation.valid() && !self.members.is_empty() &&
            self.enemy.is_none_or(|enemy|
                enemy.valid() && enemy.owner.level_id == self.owner.level_id
            ) &&
            self.scouting.is_none_or(NativeScoutingContext::valid)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HiveMindCommandSettings {
    /// From server-loaded ConfigData.StandardMaxCommandTime.
    pub max_command_seconds: f32,
    /// From ConfigData.Configuration.AIRandomMovementMaxDistance.
    pub ai_random_max_distance: f32,
    /// From ConfigData.Configuration.AIPatrolMaxSize.
    pub ai_patrol_max_size: f32,
    /// From ConfigData.Configuration.AISquadPatrolTime.
    pub ai_squad_patrol_seconds: f32,
    /// From ConfigData.Configuration.AISquadFollowingTime.
    pub ai_squad_following_seconds: f32,
    /// From ConfigData.Configuration.AISquadGuardTime.
    pub ai_squad_guard_seconds: f32,
}

impl HiveMindCommandSettings {
    pub fn valid(self) -> bool {
        self.max_command_seconds.is_finite() &&
        self.max_command_seconds > 0.0 &&
        self.ai_random_max_distance.is_finite() &&
        self.ai_random_max_distance >= 0.0 &&
        self.ai_patrol_max_size.is_finite() &&
        self.ai_patrol_max_size >= 0.0 &&
        self.ai_squad_patrol_seconds.is_finite() &&
        self.ai_squad_patrol_seconds > 0.0 &&
        self.ai_squad_following_seconds.is_finite() &&
        self.ai_squad_following_seconds > 0.0 &&
        self.ai_squad_guard_seconds.is_finite() &&
        self.ai_squad_guard_seconds > 0.0
    }
}

#[derive(Debug)]
pub enum GameCommandError {
    InvalidShootingStrategy,
    InvalidCommandOrigin,
    LocalCommandIdExhausted,
    InvalidSquad,
    SquadGeometry(crate::squad_geometry::SquadGeometryError),
    InvalidSettings,
    InvalidDelta,
    InvalidEnemy,
    InvalidFriendlies,
    MissingCombatSnapshot,
    InvalidCombatSnapshot,
    InvalidMiningTarget,
    InvalidCapabilityAccounting,
    MissingOriginalShipHealth(i64),
    MissingScoutingContext,
    MissingGameScoutConfiguration(i64),
    Squad(SquadOrderError),
    World(CombatWorldError),
}

impl From<SquadOrderError> for GameCommandError {
    fn from(value: SquadOrderError) -> Self { Self::Squad(value) }
}

impl From<CombatWorldError> for GameCommandError {
    fn from(value: CombatWorldError) -> Self { Self::World(value) }
}

/// The only safe outcome of receiving a strategy for a dead/superseded
/// squad is explicit reservation settlement. The shared HiveMind session
/// has already checked the request hash and lifecycle identity.
#[derive(Debug)]
pub enum StrategyReceiptAction {
    Applied(Activation),
    DiscardReservations(Vec<i64>),
    /// Host applies each authored ban to its current Squad.BannedStrats
    /// and discards both unearned server reservations.
    BanAndDiscardReservations {
        reservation_ids: Vec<i64>,
        strategies: Vec<LocalCommandKind>,
    },
}

#[derive(Debug)]
pub struct StrategyReceiptFailure {
    /// Transport/client must retain the original server reservations if
    /// gameplay execution could not be installed. Do not silently lose
    /// these OutcomeIds on an error path.
    pub selection: ValidatedStrategySelection,
    pub cause: StrategyReceiptFailureCause,
}

#[derive(Debug)]
pub enum StrategyReceiptFailureCause {
    InvalidSquad(GameCommandError),
    InvalidStrategy(HiveMindProtocolError),
    /// A completed predecessor cannot be safely replaced unless its
    /// settlement obligation fits in the owning Level's durable outbox.
    OutputBackpressure,
    Credit(crate::command_credit::CommandCreditError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CommandFinishCause {
    Timeout,
    ReachedRandomDestination,
    ReachedSpecifiedDestination,
    ReachedRetreatDestination,
    MovementRouteUnavailable,
    AlreadySafe,
    FriendlyGone,
    GuardTargetGone,
    GuardFinished,
    EnemySquadGone,
    /// Unity BombingRun.EndBombingRun reports a completed run when its
    /// current enemy is gone; it is not a failed attack-target selection.
    BombingRunCompleted,
    BombardmentTargetGone,
    ChargeCompleted,
    NoEnemyTargets,
    SwipeFinished,
    ReturnedToStart,
    LevelEnded,
    Superseded,
    SquadRetired,
    MiningAsteroidDestroyed,
    NoMiningShipsRemain,
    HealingBeehivesDestroyed,
    HealingCompleted,
    ScoutingFoundShips,
    WarpGateDestroyed,
    AllWarpParticipantsGone,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinishedNativeCommand {
    pub targeting: Option<ValidatedTargetingSelection>,
    pub targeting_targeted_enemy: bool,
    pub owner: SquadLifetime,
    pub selection: NativeCommandSelection,
    pub cause: CommandFinishCause,
    /// Unity GameState.StoreCommands sends shooting-command credit only
    /// when the issued command selected an enemy and uses that enemy for
    /// targeting (Retreat expressly excluded). Snapshot at activation,
    /// not from a replacement command at finalization.
    pub shooting_targeted_enemy: bool,
    /// Unity Mining.Mine and Heal.HealShips add their actual minerals or
    /// recovered TSV to Command.Tsv. Physical outcomes are not inferable
    /// from the final ship state at command settlement.
    pub capability_command_tsv: Option<i64>,
}

impl FinishedNativeCommand {
    /// The actual gameplay and damage-accounting layer decides whether
    /// shooting/targeting influenced the outcome. The supplied command_tsv
    /// excludes authored capability TSV (but includes real damage or
    /// other command TSV). Mining.Mine and Heal.HealShips add earned value. Inactive
    /// reservations are explicitly discarded, not given synthetic credit.
    /// Local completions retain their identity/value without inventing
    /// command/shooting reservations. An independently issued targeting
    /// reservation is preserved for either origin.
    pub fn settle(
        self,
        command_tsv: i64,
        shooting_tsv: Option<i64>,
        targeting: Option<(&ValidatedTargetingSelection, Option<i64>)>,
    ) -> NativeCommandSettlement {
        let shooting_tsv = if self.shooting_targeted_enemy {
            shooting_tsv
        } else { None };
        let targeting = targeting.map(|(selection, tsv)| match tsv {
            Some(tsv) => OutcomeSettlement::Credit { outcome_id: selection.outcome_id, tsv },
            None => OutcomeSettlement::Discard { outcome_id: selection.outcome_id },
        });
        let command_tsv = command_tsv.saturating_add(self.capability_command_tsv.unwrap_or(0));
        let selection = match self.selection.origin() {
            NativeCommandOrigin::HiveMind(selection) => selection,
            NativeCommandOrigin::Local(identity) => return NativeCommandSettlement::Local {
                identity: *identity, command_tsv, shooting_tsv, targeting,
            },
        };
        NativeCommandSettlement::HiveMind(FinalizedCommand {
            command: OutcomeSettlement::Credit {
                outcome_id: selection.command_outcome_id,
                tsv: command_tsv,
            },
            shooting: match shooting_tsv {
                Some(tsv) => OutcomeSettlement::Credit {
                    outcome_id: selection.shooting_outcome_id, tsv,
                },
                None => OutcomeSettlement::Discard {
                    outcome_id: selection.shooting_outcome_id,
                },
            },
            targeting,
        })
    }
}

#[derive(Debug)]
pub enum NativeCommandSettlement {
    HiveMind(FinalizedCommand),
    Local {
        identity: NativeLocalCommandIdentity,
        command_tsv: i64,
        shooting_tsv: Option<i64>,
        /// Targeting has its own server reservation and lifetime even when
        /// the enclosing movement/attack command originated locally.
        targeting: Option<OutcomeSettlement>,
    },
}

#[derive(Debug)]
pub enum Activation {
    /// All supported movement effects applied; the caller still owns the
    /// separate shooting/targeting setup and learning-data attribution.
    Applied {
        command: LocalCommandKind,
        issued_move: bool,
        superseded: Option<FinishedNativeCommand>,
    },
    /// No side effects. HiveMind origins must reconcile their real
    /// reservations; local origins have no server reservations.
    Unsupported(NativeCommandSelection),
    /// Unity ClosestFriendly/Guard cannot install without a valid target.
    /// No server reservation has earned learning credit.
    Unavailable(NativeCommandSelection),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct PatrolRoute {
    /// Unity's destination queue starts with top-left. On each timer tick,
    /// an arrived squad rotates the head to the tail and moves to the new
    /// head, so the first immediate tick chooses top-right.
    corners: [Vec2; 4],
    current: usize,
    members: Vec<SquadFormationMember>,
    formation: SquadFormationOptions,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct FollowingFriendly {
    target: SquadLifetime,
    side: i32,
    members: Vec<SquadFormationMember>,
    formation: SquadFormationOptions,
    /// None = ClosestFriendly; Some(slot) = Guard. Guard's slot is assigned
    /// only once, by the number of existing guards of this specific target.
    guard_slot: Option<usize>,
}

fn checkpoint_members_match(
    members: &[SquadFormationMember], expected_ids: &[i64], exact_order: bool,
) -> bool {
    if members.is_empty() || (exact_order && members.len() != expected_ids.len()) {
        return false;
    }
    let mut seen = HashSet::with_capacity(members.len());
    members.iter().enumerate().all(|(index, member)| {
        if member.ship_id <= 0 || member.clearance < 0 ||
            !member.offset_from_center.is_finite() || !seen.insert(member.ship_id) {
            return false;
        }
        if exact_order {
            expected_ids.get(index) == Some(&member.ship_id)
        } else {
            expected_ids.contains(&member.ship_id)
        }
    })
}

/// One canonical command's source state. Physics and cargo belong
/// exclusively to CombatWorld, not to this timer/movement controller.
struct ActiveNativeCommand {
    targeting: Option<ValidatedTargetingSelection>,
    selected_enemy: Option<SquadLifetime>,
    preferred_weapon_enemy: Option<SquadLifetime>,
    bombard_map_object: Option<i64>,
    selection: NativeCommandSelection,
    // Retreat has no time limit while moving; other commands may have
    // their own one-shot timeout or delayed finalization timer.
    timeout: Option<ScaledTimer>,
    command_poll: Option<ScaledTimer>,
    patrol: Option<PatrolRoute>,
    following: Option<FollowingFriendly>,
    circle: Option<CircleRun>,
    swipe: Option<SwipeRun>,
    in_and_out: Option<InAndOutRun>,
    aggressive: Option<AggressiveRun>,
    bombing: Option<NativeBombingRun>,
    charge: Option<NativeChargeRun>,
    mining: Option<MiningRun>,
    heal: Option<HealRun>,
    scouting: Option<ScoutingRun>,
    full_retreat: Option<FullRetreatRun>,
    /// Authoritative game-owned member snapshot at command issue.
    /// The Level must retire/reissue on squad composition changes.
    member_ids: Vec<i64>,
    movement_route_unavailable: bool,
}

impl ActiveNativeCommand {
    fn targeting_eligible(&self) -> bool {
        self.selected_enemy.is_some() && matches!(self.selection.kind(),
            LocalCommandKind::Aggressive | LocalCommandKind::BombingRun | LocalCommandKind::Charge |
            LocalCommandKind::Retreat | LocalCommandKind::CircleSquad | LocalCommandKind::RightSwipe |
            LocalCommandKind::LeftSwipe | LocalCommandKind::InAndOut)
    }
}

/// Cheap command metrics for an experiment dashboard. Cumulative counts and
/// current active-command gauges never retain per-tick histories or timings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandMeasurements {
    pub updates: u64,
    pub commands_examined: u64,
    pub command_timer_callbacks: u64,
    pub timeout_callbacks: u64,
    /// Successful Guard writes to the source squad's CurrentSpeed.
    #[serde(default)]
    pub guard_speed_changes: u64,
    #[serde(default)]
    pub movement_routes_unavailable: u64,
    /// Swipe and In And Out movement polls that bypass live weapon queries.
    #[serde(default)]
    pub attack_maneuver_movement_polls: u64,
    /// Authoritative Aggressive Level snapshots requested, including
    /// per-ship coroutine resumes. A reused due-timer snapshot counts once.
    pub aggressive_snapshot_requests: u64,
    /// Coroutine-only snapshots that require no squad weapon-range queries.
    #[serde(default)]
    pub aggressive_pursuit_snapshot_requests: u64,
    /// Subset requiring Unity's all-own/all-enemy weapon range predicate.
    /// This is only requested for due position-hold timer callbacks.
    pub aggressive_all_target_snapshot_requests: u64,
    /// In-flight pursuit cursors adjusted after an earlier member was lost.
    #[serde(default)]
    pub aggressive_pursuit_cursor_adjustments: u64,
    /// Successful authored Fire Barge proximity snapshots on due timers.
    pub bombing_snapshot_requests: u64,
    #[serde(default)]
    pub bombardment_targets_removed: u64,
    /// Total (ship,target) trigger pairs supplied by those snapshots.
    /// No raw per-tick contacts or additional histories are retained.
    pub bombing_proximity_pairs: u64,
    pub bombing_retarget_snapshots: u64,
    pub bombing_retarget_enemies_supplied: u64,
    pub bombing_retarget_weapons_supplied: u64,
    pub charge_snapshot_requests: u64,
    pub charge_eligible_barges_supplied: u64,
    pub charge_retarget_snapshots: u64,
    /// Sparse cumulative counters; no per-step logging or history.
    pub mining_extractions: u64,
    pub minerals_mined: u64,
    /// Actual per-ship healing actions (not elapsed timer callbacks).
    pub healing_actions: u64,
    #[serde(default)]
    pub healing_reservations_reused: u64,
    /// Distinct ship-to-Beehive routes that exhausted retries during Heal.
    #[serde(default)]
    pub healing_blocked_routes_released: u64,
    pub healing_tsv: u64,
    pub scouting_beacons_dropped: u64,
    pub scouting_first_sightings: u64,
    pub full_retreat_warps: u64,
    /// Travellers released because they could not reach the gate center.
    #[serde(default)]
    pub full_retreat_routes_unavailable: u64,
    #[serde(default)]
    pub full_retreat_deferred_completions: u64,
    /// Current lifecycle-owned commands requiring fresh friendly geometry.
    pub active_following: usize,
    /// Current lifecycle-owned FullRetreat commands needing warp settlement.
    pub active_full_retreat: usize,
    /// Server selections without an implemented native command executor.
    pub unsupported: u64,
    /// Supported commands with no eligible live target or resource.
    pub unavailable: u64,
    pub activated: u64,
    pub completed: u64,
    pub superseded: u64,
    pub retired: u64,
    /// Commands aborted after an irrecoverable world step. These may
    /// not be credited with a fabricated final TSV.
    pub aborted: u64,
    pub peak_active: usize,
}

/// One source-order command registration and its complete timer/controller
/// state, including stalled and partly completed movements. No gameplay
/// action is replayed when this checkpoint is installed.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveCommandCheckpoint {
    owner: SquadLifetime,
    targeting: Option<(u8, i64)>,
    selected_enemy: Option<SquadLifetime>,
    preferred_weapon_enemy: Option<SquadLifetime>,
    #[serde(default)]
    bombard_map_object: Option<i64>,
    selection: NativeCommandSelectionCheckpoint,
    timeout: Option<ScaledTimer>,
    command_poll: Option<ScaledTimer>,
    patrol: Option<PatrolRoute>,
    following: Option<FollowingFriendly>,
    circle: Option<CircleRun>,
    swipe: Option<SwipeRun>,
    in_and_out: Option<InAndOutRun>,
    aggressive: Option<AggressiveRun>,
    bombing: Option<NativeBombingRun>,
    charge: Option<NativeChargeRun>,
    mining: Option<MiningRun>,
    heal: Option<HealRun>,
    scouting: Option<ScoutingRun>,
    full_retreat: Option<FullRetreatRun>,
    member_ids: Vec<i64>,
    #[serde(default)]
    movement_route_unavailable: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeferredWarpSettlement {
    finished: FinishedNativeCommand,
    gate_id: i64,
    ships: Vec<i64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandDirectorCheckpoint {
    schema_version: u32,
    active: Vec<ActiveCommandCheckpoint>,
    #[serde(default)]
    deferred_warp_settlements: Vec<DeferredWarpSettlement>,
    #[serde(default)]
    pending_squad_speeds: Vec<(SquadLifetime, f32)>,
    measurements: CommandMeasurements,
}

/// Deterministic trace state for command controllers without experiment
/// counters. Active callback timers and controller state affect gameplay
/// even when their selected command identity is unchanged.
#[derive(serde::Serialize)]
pub struct NativeCommandDirectorTraceState {
    schema_version: u32,
    active: Vec<ActiveCommandCheckpoint>,
    deferred_warp_settlements: Vec<DeferredWarpSettlement>,
    pending_squad_speeds: Vec<(SquadLifetime, f32)>,
}

impl ActiveCommandCheckpoint {
    fn capture(owner: SquadLifetime, command: &ActiveNativeCommand) -> Self {
        Self {
            owner,
            targeting: command.targeting.map(|target|
                (target.strategy.id, target.outcome_id)),
            selected_enemy: command.selected_enemy,
            preferred_weapon_enemy: command.preferred_weapon_enemy,
            bombard_map_object: command.bombard_map_object,
            selection: command.selection.checkpoint(),
            timeout: command.timeout,
            command_poll: command.command_poll,
            patrol: command.patrol.clone(),
            following: command.following.clone(),
            circle: command.circle.clone(),
            swipe: command.swipe.clone(),
            in_and_out: command.in_and_out.clone(),
            aggressive: command.aggressive.clone(),
            bombing: command.bombing.clone(),
            charge: command.charge.clone(),
            mining: command.mining.clone(),
            heal: command.heal.clone(),
            scouting: command.scouting.clone(),
            full_retreat: command.full_retreat.clone(),
            member_ids: command.member_ids.clone(),
            movement_route_unavailable: command.movement_route_unavailable,
        }
    }

    fn restore(self, roster: &NativeSquadRoster, world: &impl CombatRecoveryView)
        -> Result<(SquadLifetime, ActiveNativeCommand), GameCommandError>
    {
        let owner = self.owner;
        let squad = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        let valid_lifetime = |candidate: SquadLifetime| {
            candidate.valid() && candidate.level_id == owner.level_id
        };
        if self.member_ids.is_empty() ||
            self.member_ids.iter().any(|&id|
                id <= 0 || !world.ship(id).is_some_and(|ship|
                    ship.side == squad.side
                )
            ) || self.selected_enemy.is_some_and(|id| !valid_lifetime(id)) ||
            self.preferred_weapon_enemy.is_some_and(|id| !valid_lifetime(id))
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut unique = HashSet::with_capacity(self.member_ids.len());
        if self.member_ids.iter().any(|id| !unique.insert(*id)) ||
            self.timeout.is_some_and(|timer| !timer.valid_recovery()) ||
            self.command_poll.is_some_and(|timer| !timer.valid_recovery()) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let targeting = self.targeting.map(|(id, outcome_id)| {
            let name = usize::from(id).checked_sub(1)
                .and_then(|index| TARGETING_STRATEGIES.get(index).copied())
                .ok_or(GameCommandError::InvalidCommandOrigin)?;
            if outcome_id <= 0 {
                return Err(GameCommandError::InvalidCommandOrigin);
            }
            Ok(ValidatedTargetingSelection {
                strategy: StrategyIdentity { id, name }, outcome_id,
            })
        }).transpose()?;
        let selection = NativeCommandSelection::from_checkpoint(self.selection)?;
        let kind = selection.kind();
        let command_poll_required = matches!(kind,
            LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom |
            LocalCommandKind::Patrol | LocalCommandKind::Mining |
            LocalCommandKind::Heal | LocalCommandKind::Scouting |
            LocalCommandKind::FullRetreat | LocalCommandKind::ClosestFriendly |
            LocalCommandKind::Guard | LocalCommandKind::CircleSquad |
            LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe |
            LocalCommandKind::InAndOut | LocalCommandKind::Aggressive |
            LocalCommandKind::BombingRun | LocalCommandKind::Charge
        ) || (kind == LocalCommandKind::Retreat && self.timeout.is_none());
        let command_state_missing = match kind {
            LocalCommandKind::Patrol => self.patrol.is_none(),
            LocalCommandKind::ClosestFriendly | LocalCommandKind::Guard =>
                self.following.is_none(),
            LocalCommandKind::CircleSquad => self.circle.is_none(),
            LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe =>
                self.swipe.is_none(),
            LocalCommandKind::InAndOut => self.in_and_out.is_none(),
            LocalCommandKind::Aggressive => self.aggressive.is_none(),
            LocalCommandKind::BombingRun => self.bombing.is_none(),
            LocalCommandKind::Charge => self.charge.is_none(),
            LocalCommandKind::Mining => self.mining.is_none(),
            LocalCommandKind::Heal => self.heal.is_none(),
            LocalCommandKind::Scouting => self.scouting.is_none(),
            LocalCommandKind::FullRetreat => self.full_retreat.is_none(),
            _ => false,
        };
        let enemy_required = matches!(kind,
            LocalCommandKind::Aggressive | LocalCommandKind::BombingRun |
            LocalCommandKind::Charge | LocalCommandKind::Retreat |
            LocalCommandKind::CircleSquad | LocalCommandKind::RightSwipe |
            LocalCommandKind::LeftSwipe | LocalCommandKind::InAndOut
        );
        let weapon_enemy_required = matches!(kind,
            LocalCommandKind::Aggressive | LocalCommandKind::BombingRun |
            LocalCommandKind::Charge | LocalCommandKind::CircleSquad |
            LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe |
            LocalCommandKind::InAndOut
        );
        let player_hold = kind == LocalCommandKind::Hold && matches!(
            selection.origin(),
            NativeCommandOrigin::Local(identity)
                if identity.source == NativeLocalCommandSource::Player
        );
        let controller_target_mismatch = self.selected_enemy.is_some_and(|target|
            self.circle.as_ref().is_some_and(|run| run.enemy_owner() != target) ||
            self.swipe.as_ref().is_some_and(|run| run.enemy_owner() != target) ||
            self.in_and_out.as_ref().is_some_and(|run| run.enemy_owner() != target) ||
            self.aggressive.as_ref().is_some_and(|run| run.enemy_owner() != target) ||
            self.bombing.as_ref().is_some_and(|run| run.enemy_owner() != target) ||
            self.charge.as_ref().is_some_and(|run| run.enemy_owner() != target)
        );
        let malformed_patrol = self.patrol.as_ref().is_some_and(|route|
            route.current >= route.corners.len() ||
            route.corners.iter().any(|point| !point.is_finite()) ||
            !route.formation.valid() ||
            !checkpoint_members_match(&route.members, &self.member_ids, true)
        );
        let malformed_following = self.following.as_ref().is_some_and(|following|
            !following.target.valid() || following.target.level_id != owner.level_id ||
            following.side != squad.side ||
            following.guard_slot.is_some_and(|slot| slot >= 4) ||
            following.guard_slot.is_some() != (kind == LocalCommandKind::Guard) ||
            !following.formation.valid() ||
            !checkpoint_members_match(&following.members, &self.member_ids, true)
        );
        let malformed_controller_state =
            self.circle.as_ref().is_some_and(|run|
                !run.valid_recovery() ||
                !checkpoint_members_match(&run.members, &self.member_ids, true)) ||
            self.swipe.as_ref().is_some_and(|run|
                !run.valid_recovery(kind) ||
                !checkpoint_members_match(&run.members, &self.member_ids, true)) ||
            self.in_and_out.as_ref().is_some_and(|run|
                !run.valid_recovery() ||
                !checkpoint_members_match(&run.members, &self.member_ids, true)) ||
            self.bombing.as_ref().is_some_and(|run|
                !run.valid_recovery() ||
                !checkpoint_members_match(&run.members, &self.member_ids, true)) ||
            self.charge.as_ref().is_some_and(|run|
                !run.valid_recovery() ||
                !checkpoint_members_match(&run.members, &self.member_ids, true)) ||
            self.aggressive.as_ref().is_some_and(|run|
                !run.valid_recovery() ||
                !checkpoint_members_match(&run.members, &self.member_ids, false)) ||
            self.mining.as_ref().is_some_and(|run|
                !run.valid_recovery(&self.member_ids) ||
                !checkpoint_members_match(&run.members, &self.member_ids, false)) ||
            self.heal.as_ref().is_some_and(|run|
                !run.valid_recovery(&self.member_ids)) ||
            self.scouting.as_ref().is_some_and(|run|
                !run.valid_recovery(&self.member_ids) ||
                !checkpoint_members_match(&run.members, &self.member_ids, false)) ||
            self.full_retreat.as_ref().is_some_and(|run|
                !checkpoint_members_match(&run.members, &self.member_ids, false));
        // A restored command may retain historical dead ship identities,
        // but it cannot execute the controller for another command kind.
        if command_state_missing ||
            player_hold ||
            controller_target_mismatch ||
            malformed_patrol ||
            malformed_following ||
            malformed_controller_state ||
            command_poll_required != self.command_poll.is_some() ||
            enemy_required != self.selected_enemy.is_some() ||
            (weapon_enemy_required &&
                self.preferred_weapon_enemy != self.selected_enemy) ||
            (!weapon_enemy_required && self.preferred_weapon_enemy.is_some()) ||
            self.movement_route_unavailable && !matches!(kind,
                LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom |
                LocalCommandKind::Retreat
            ) ||
            self.bombard_map_object.is_some_and(|id| id <= 0 ||
            kind != LocalCommandKind::Hold || !matches!(selection.origin(),
                NativeCommandOrigin::Local(identity)
                    if identity.source == NativeLocalCommandSource::Scripted
            ))
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        if (self.patrol.is_some() && kind != LocalCommandKind::Patrol) ||
            (self.following.is_some() && !matches!(kind,
                LocalCommandKind::ClosestFriendly | LocalCommandKind::Guard)) ||
            (self.circle.is_some() && kind != LocalCommandKind::CircleSquad) ||
            (self.swipe.is_some() && !matches!(kind,
                LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe)) ||
            (self.in_and_out.is_some() && kind != LocalCommandKind::InAndOut) ||
            (self.aggressive.is_some() && kind != LocalCommandKind::Aggressive) ||
            (self.bombing.is_some() && kind != LocalCommandKind::BombingRun) ||
            (self.charge.is_some() && kind != LocalCommandKind::Charge) ||
            (self.mining.is_some() && kind != LocalCommandKind::Mining) ||
            (self.heal.is_some() && kind != LocalCommandKind::Heal) ||
            (self.scouting.is_some() && kind != LocalCommandKind::Scouting) ||
            self.full_retreat.as_ref().is_some_and(|run|
                kind != LocalCommandKind::FullRetreat || !run.valid_recovery())
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let command = ActiveNativeCommand {
            targeting,
            selected_enemy: self.selected_enemy,
            preferred_weapon_enemy: self.preferred_weapon_enemy,
            bombard_map_object: self.bombard_map_object,
            selection,
            timeout: self.timeout,
            command_poll: self.command_poll,
            patrol: self.patrol,
            following: self.following,
            circle: self.circle,
            swipe: self.swipe,
            in_and_out: self.in_and_out,
            aggressive: self.aggressive,
            bombing: self.bombing,
            charge: self.charge,
            mining: self.mining,
            heal: self.heal,
            scouting: self.scouting,
            full_retreat: self.full_retreat,
            member_ids: self.member_ids,
            movement_route_unavailable: self.movement_route_unavailable,
        };
        Ok((owner, command))
    }
}

#[derive(Default)]
pub struct NativeSquadCommandDirector {
    /// Sorted by (level, squad, lifecycle), matching the deterministic
    /// native ordering while avoiding a per-frame key sort.
    active: BTreeMap<SquadLifetime, ActiveNativeCommand>,
    /// A retired order still owns credit for its already accepted departures.
    deferred_warp_settlements: Vec<DeferredWarpSettlement>,
    /// SetSquadSpeed writes ship speeds immediately. Level consumes the
    /// last squad-level speed write at its next ownership boundary.
    pending_squad_speeds: BTreeMap<SquadLifetime, f32>,
    measurements: CommandMeasurements,
    /// Reused callback completions for timer-driven command updates.
    completed_scratch: Vec<(SquadLifetime, CommandFinishCause)>,
}

impl NativeSquadCommandDirector {
    pub fn new() -> Self { Self::default() }

    /// Attach an imported movement controller to movement state
    /// already imported into the same CombatWorld. This restores timers and
    /// ownership without reissuing the physical order or firing callbacks.
    pub fn restore_imported_move_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &impl CombatRecoveryView,
        owner: SquadLifetime,
        sequence: u64,
        command_kind: LocalCommandKind,
        shooting: StrategyIdentity,
        scripted: bool,
        command_poll: ScaledTimer,
        timeout: ScaledTimer,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&owner) || sequence == u64::MAX ||
            squad.members.is_empty() ||
            !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring ||
            !timeout.valid_recovery() || timeout.canceled ||
            timeout.recurring ||
            squad.members.iter().any(|&id|
                id <= 0 || !world.ship(id).is_some_and(|ship|
                    ship.side == squad.side && !ship.vitals.is_dead()
                )
            )
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        if !matches!(command_kind,
            LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom) {
            return Err(GameCommandError::InvalidCommandOrigin);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: if scripted || command_kind == LocalCommandKind::MoveToRandom {
                    NativeLocalCommandSource::Scripted
                } else {
                    NativeLocalCommandSource::Player
                },
                sequence,
            },
            command_kind,
            shooting,
        )?;
        self.active.insert(owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: Some(timeout),
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    /// Attach a source Aggressive controller to the physical movement and
    /// target queues already imported into the same CombatWorld. It does
    /// not reissue ship movement or restart target selection.
    pub(crate) fn restore_imported_aggressive_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: ImportedAggressiveState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.is_empty() ||
            order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let aggressive = AggressiveRun::restore_imported(world, order, state)?
            .ok_or(GameCommandError::InvalidEnemy)?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Aggressive,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: Some(aggressive),
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_circle_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: NativeCircleInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        let expected_poll = if state.reached_enemy { 0.25 } else { 3.0 };
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring ||
            (command_poll.length_seconds - expected_poll).abs() > 0.001 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let circle = CircleRun::restore_imported(world, order, state)?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::CircleSquad,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: Some(circle),
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_friendly_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        target: SquadLifetime,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        timeout: Option<ScaledTimer>,
        guard_slot: Option<usize>,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        let protected = roster.get(target).ok_or(GameCommandError::InvalidFriendlies)?;
        let kind = if guard_slot.is_some() {
            LocalCommandKind::Guard
        } else {
            LocalCommandKind::ClosestFriendly
        };
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            target == order.owner || protected.side != squad.side || protected.members.is_empty() ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring ||
            (command_poll.length_seconds - 3.0).abs() > 0.001 ||
            guard_slot.is_some_and(|slot| slot >= 4) ||
            timeout.is_some_and(|timer| !timer.valid_recovery() || timer.canceled ||
                timer.recurring || timer.length_seconds <= 0.0) ||
            (kind == LocalCommandKind::ClosestFriendly) != timeout.is_some() ||
            order.members.iter().any(|member|
                world.validate_ship_game_order(member.ship_id).is_err()
            ) || !protected.members.iter().any(|&ship_id|
                world.ship(ship_id).is_some_and(|ship|
                    !ship.vitals.is_dead() && ship.side == protected.side
                )
            ) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            kind,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout,
            command_poll: Some(command_poll),
            patrol: None,
            following: Some(FollowingFriendly {
                target,
                side: squad.side,
                members: order.members.to_vec(),
                formation: order.formation,
                guard_slot,
            }),
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_charge_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        timeout: ScaledTimer,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring || !timeout.valid_recovery() || timeout.canceled ||
            timeout.recurring
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let charge = NativeChargeRun::restore_imported(world, order)?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Charge,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: Some(timeout),
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: Some(charge),
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_bombing_run_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        fast_poll: bool,
        timer_loops: u64,
        striker_states: &[(i64, bool, bool)],
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring ||
            ((command_poll.length_seconds - if fast_poll { 0.25 } else { 2.0 }).abs() > 0.001)
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let bombing = NativeBombingRun::restore_imported(
            world, order, fast_poll, timer_loops, striker_states,
        )?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::BombingRun,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: Some(bombing),
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_mining_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: NativeMiningInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || !command_poll.recurring {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mining = MiningRun::restore_imported(world, order, &command_poll, state)?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Mining,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: Some(mining),
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_patrol_command(
        &mut self,
        roster: &NativeSquadRoster,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        corners: [Vec2; 4],
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring || (command_poll.length_seconds - 3.0).abs() > 0.001 ||
            corners.iter().any(|corner| !corner.is_finite()) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Patrol,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: Some(PatrolRoute {
                corners,
                current: 0,
                members: order.members.to_vec(),
                formation: order.formation,
            }),
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_hold_command(
        &mut self,
        roster: &NativeSquadRoster,
        owner: SquadLifetime,
        sequence: u64,
        shooting: StrategyIdentity,
        timeout: ScaledTimer,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&owner) || sequence == u64::MAX ||
            squad.members.is_empty() || !timeout.valid_recovery() || timeout.canceled ||
            timeout.recurring || timeout.length_seconds <= 0.0 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Hold,
            shooting,
        )?;
        self.active.insert(owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: Some(timeout),
            command_poll: None,
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_scouting_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        timeout: Option<ScaledTimer>,
        state: NativeScoutingInitialState,
        max_random_distance: f32,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring || (command_poll.length_seconds - 5.0).abs() > 0.001 ||
            timeout.is_some_and(|timer| !timer.valid_recovery() || timer.canceled ||
                timer.recurring || (timer.length_seconds - 300.0).abs() > 0.001) ||
            (timeout.is_some() == state.after_sighting.is_some()) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let scouting = ScoutingRun::restore_imported(
            world, order, max_random_distance, state,
        )?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Scouting,
            shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: Some(scouting),
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_heal_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &mut CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: NativeHealInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring || (command_poll.length_seconds - 3.0).abs() > 0.001 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::Heal,
            shooting,
        )?;
        let heal = HealRun::restore_imported(world, order, state)?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: Some(heal),
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_full_retreat_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &mut CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        timeout: ScaledTimer,
        state: NativeFullRetreatInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)|
                member.ship_id == id
            ) || !command_poll.valid_recovery() || command_poll.canceled ||
            !command_poll.recurring || (command_poll.length_seconds - 3.0).abs() > 0.001 ||
            !timeout.valid_recovery() || timeout.canceled || timeout.recurring ||
            timeout.length_seconds <= 0.0 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity {
                source: NativeLocalCommandSource::Scripted,
                sequence,
            },
            LocalCommandKind::FullRetreat,
            shooting,
        )?;
        let retreat = FullRetreatRun::restore_imported(world, order, state)?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: None,
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: Some(timeout),
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: Some(retreat),
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.active_full_retreat += 1;
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_swipe_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        kind: LocalCommandKind,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: NativeSwipeInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)| member.ship_id == id) ||
            !command_poll.valid_recovery() || command_poll.canceled || !command_poll.recurring ||
            (command_poll.length_seconds - COMMAND_FREQUENCY_SECONDS).abs() > 0.001 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let swipe = SwipeRun::restore_imported(
            world, order, kind, state.reached_enemy, state.destination,
            state.target_original_queue, state.target_pending_queue,
            state.retained_targets,
        )?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity { source: NativeLocalCommandSource::Scripted, sequence },
            kind, shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: Some(swipe),
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_in_and_out_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        command_poll: ScaledTimer,
        state: NativeInAndOutInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)| member.ship_id == id) ||
            !command_poll.valid_recovery() || command_poll.canceled || !command_poll.recurring ||
            (command_poll.length_seconds - COMMAND_FREQUENCY_SECONDS).abs() > 0.001 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        let run = InAndOutRun::restore_imported(world, order, state)?;
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity { source: NativeLocalCommandSource::Scripted, sequence },
            LocalCommandKind::InAndOut, shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: Some(enemy.owner),
            bombard_map_object: None,
            selection,
            timeout: None,
            command_poll: Some(command_poll),
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: Some(run),
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    pub(crate) fn restore_imported_retreat_command(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        sequence: u64,
        shooting: StrategyIdentity,
        state: NativeRetreatInitialState,
    ) -> Result<(), GameCommandError> {
        let squad = roster.get(order.owner).ok_or(GameCommandError::InvalidSquad)?;
        let timer_state_valid = if state.already_safe {
            state.command_poll.is_none() && state.delay_finalize.is_some_and(|timer|
                timer.valid_recovery() && !timer.canceled && !timer.recurring &&
                (timer.length_seconds - 3.0).abs() <= 0.001
            )
        } else {
            state.delay_finalize.is_none() && state.command_poll.is_some_and(|timer|
                timer.valid_recovery() && !timer.canceled && timer.recurring &&
                (timer.length_seconds - COMMAND_FREQUENCY_SECONDS).abs() <= 0.001
            )
        };
        if self.active.contains_key(&order.owner) || sequence == u64::MAX ||
            squad.members.is_empty() || order.members.len() != squad.members.len() ||
            !order.members.iter().zip(&squad.members).all(|(member, &id)| member.ship_id == id) ||
            !timer_state_valid {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = order.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        for member in order.members {
            world.validate_ship_game_order(member.ship_id)?;
        }
        let selection = NativeCommandSelection::local(
            NativeLocalCommandIdentity { source: NativeLocalCommandSource::Scripted, sequence },
            LocalCommandKind::Retreat, shooting,
        )?;
        self.active.insert(order.owner, ActiveNativeCommand {
            targeting: None,
            selected_enemy: Some(enemy.owner),
            preferred_weapon_enemy: None,
            bombard_map_object: None,
            selection,
            timeout: state.delay_finalize,
            command_poll: state.command_poll,
            patrol: None,
            following: None,
            circle: None,
            swipe: None,
            in_and_out: None,
            aggressive: None,
            bombing: None,
            charge: None,
            mining: None,
            heal: None,
            scouting: None,
            full_retreat: None,
            member_ids: squad.members.clone(),
            movement_route_unavailable: false,
        });
        self.measurements.activated += 1;
        self.measurements.peak_active = self.measurements.peak_active.max(self.active.len());
        Ok(())
    }

    /// Capture all active source command controllers at a fixed-step
    /// boundary. The world retains physical orders/leases; the director
    /// alone owns command issue state and exact callback timers.
    pub fn checkpoint(&self) -> NativeCommandDirectorCheckpoint {
        NativeCommandDirectorCheckpoint {
            schema_version: 1,
            active: self.active.iter().map(|(&owner, command)|
                ActiveCommandCheckpoint::capture(owner, command),
            ).collect(),
            deferred_warp_settlements: self.deferred_warp_settlements.clone(),
            pending_squad_speeds: self.pending_squad_speeds.iter()
                .map(|(&owner, &speed)| (owner, speed)).collect(),
            measurements: self.measurements,
        }
    }

    /// Capture gameplay-owned command state for trace hashing. Command
    /// counters are omitted so telemetry cannot alter the authoritative hash.
    pub fn trace_state(&self) -> NativeCommandDirectorTraceState {
        NativeCommandDirectorTraceState {
            schema_version: 1,
            active: self.active.iter().map(|(&owner, command)|
                ActiveCommandCheckpoint::capture(owner, command),
            ).collect(),
            deferred_warp_settlements: self.deferred_warp_settlements.clone(),
            pending_squad_speeds: self.pending_squad_speeds.iter()
                .map(|(&owner, &speed)| (owner, speed)).collect(),
        }
    }

    /// Stage the entire command director without replaying activation,
    /// moving ships, stealing physical reservations or advancing timers.
    /// Restored native squad lifetimes are supplied by the same Level.
    pub fn prepare_restore(
        checkpoint: NativeCommandDirectorCheckpoint,
        roster: &NativeSquadRoster,
        world: &impl CombatRecoveryView,
    ) -> Result<Self, GameCommandError> {
        if checkpoint.schema_version != 1 {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut active = BTreeMap::new();
        for saved in checkpoint.active {
            let (owner, command) = saved.restore(roster, world)?;
            if active.insert(owner, command).is_some() {
                return Err(GameCommandError::InvalidSquad);
            }
        }
        let following = active.values().filter(|command|
            command.following.is_some()
        ).count();
        let full_retreat = active.values().filter(|command|
            command.full_retreat.is_some()
        ).count();
        if checkpoint.measurements.active_following != following ||
            checkpoint.measurements.active_full_retreat != full_retreat ||
            checkpoint.measurements.peak_active < active.len() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut pending_squad_speeds = BTreeMap::new();
        for (owner, speed) in checkpoint.pending_squad_speeds {
            if roster.get(owner).is_none() || !speed.is_finite() || speed < 0.0 ||
                pending_squad_speeds.insert(owner, speed).is_some() {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
        }
        let mut deferred_ships = HashSet::new();
        for deferred in &checkpoint.deferred_warp_settlements {
            let owner = deferred.finished.owner;
            let squad = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
            if deferred.finished.selection.kind() != LocalCommandKind::FullRetreat ||
                deferred.ships.is_empty() || deferred.ships.iter().any(|&ship|
                    !deferred_ships.insert(ship) || !squad.members.contains(&ship) ||
                    !world.has_committed_game_warp(ship, deferred.gate_id)) {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
        }
        Ok(Self {
            active,
            deferred_warp_settlements: checkpoint.deferred_warp_settlements,
            pending_squad_speeds,
            measurements: checkpoint.measurements,
            completed_scratch: Vec::new(),
        })
    }

    pub fn restore_checkpoint(
        &mut self, checkpoint: NativeCommandDirectorCheckpoint,
        roster: &NativeSquadRoster,
        world: &impl CombatRecoveryView,
    ) -> Result<(), GameCommandError> {
        let prepared = Self::prepare_restore(checkpoint, roster, world)?;
        *self = prepared;
        Ok(())
    }

    pub fn active_count(&self) -> usize { self.active.len() }

    pub(crate) fn take_squad_speed_changes(&mut self) -> BTreeMap<SquadLifetime, f32> {
        std::mem::take(&mut self.pending_squad_speeds)
    }

    pub(crate) fn supersede_squad_speed_change(&mut self, owner: SquadLifetime) {
        self.pending_squad_speeds.remove(&owner);
    }

    /// Observations use the true MiningAsteroid.SquadsMining cardinality:
    /// count unique live command-owning squads already enrolled by an
    /// actual collider contact. The active BTreeMap has one command per
    /// SquadLifetime, so no duplicate-ship count is possible. One
    /// ephemeral aggregate is updated per world/tick, not per agent.
    /// Renderer-only read of the real mining command's entered-asteroid
    /// membership. Headless worlds never query this visual state.
    pub fn ship_mining_animation_elapsed(&self, owner: SquadLifetime, ship_id: i64) -> Option<f32> {
        self.active.get(&owner).and_then(|active| active.mining.as_ref())
            .and_then(|run| run.animation_elapsed(ship_id))
    }

    pub fn collect_mining_squad_counts(
        &self, output: &mut HashMap<i64, u32>,
    ) {
        output.clear();
        for active in self.active.values() {
            if let Some(asteroid_id) = active.mining.as_ref()
                .and_then(MiningRun::enrolled_target)
            {
                *output.entry(asteroid_id).or_insert(0) += 1;
            }
        }
    }

    /// Most commands do not require a source ship-to-ship trigger input.
    /// Poll the small active-command map instead of creating another
    /// independent roster or checking every game ship every fixed tick.
    pub fn needs_bomber_contacts(&self, world: &CombatWorld) -> bool {
        self.active.values().any(|command|
            command.bombing.as_ref().is_some_and(|bombing|
                bombing.needs_contact_events(world)
            )
        )
    }

    /// Snapshot measurements without resetting totals. Consumers can
    /// calculate experiment/window deltas by subtracting earlier snapshots.
    pub fn measurements(&self) -> CommandMeasurements {
        self.measurements
    }

    pub fn has_active(&self, owner: SquadLifetime) -> bool {
        self.active.contains_key(&owner)
    }

    /// Source Squad.StopChasing finalizes an Aggressive command only.
    /// Do not treat every active strategy as a chase or install a Hold
    /// command in its place.
    /// Update the effective shooting priority of an existing command
    /// without superseding/retiring it or changing the command identity.
    /// A squad without an active command uses its metadata's chosen
    /// strategy through automatic_weapon_inputs.
    pub fn set_player_shooting(
        &mut self, owner: SquadLifetime,
        shooting: bees_hivemind::protocol::StrategyIdentity,
    ) -> Result<(), GameCommandError> {
        NativeCommandSelection::validate_shooting(shooting)?;
        if let Some(command) = self.active.get_mut(&owner) {
            command.selection.set_shooting(shooting)?;
        }
        Ok(())
    }

    // Circle, Swipe, InAndOut and BombingRun deliberately retain their
    // own movement speeds. Unity's close pursuit check excludes them.
    pub(crate) fn collect_pursuit_targets(
        &self, world: &CombatWorld, roster: &NativeSquadRoster,
        mut visit: impl FnMut(i64, i64),
    ) {
        for (&owner, command) in &self.active {
            if let Some(aggressive) = &command.aggressive {
                for (ship, target) in aggressive.approach.retained_targets() {
                    if roster.owning_squad(ship) == Some(owner) {
                        visit(ship, target);
                    }
                }
            }
            if let Some(charge) = &command.charge {
                for member in &charge.members {
                    if roster.owning_squad(member.ship_id) == Some(owner) &&
                        world.game_barge_charge_completed(member.ship_id).is_none()
                    {
                        if let Some(target) = world.game_bomb_current_target(member.ship_id) {
                            visit(member.ship_id, target);
                        }
                    }
                }
            }
        }
    }

    pub fn current_kind(&self, owner: SquadLifetime) -> Option<LocalCommandKind> {
        self.active.get(&owner).map(|active| active.selection.kind())
    }

    pub fn is_chasing_command(&self, owner: SquadLifetime) -> bool {
        self.current_kind(owner) == Some(LocalCommandKind::Aggressive)
    }

    pub fn automatic_weapon_input(&self, owner: SquadLifetime)
        -> Option<bees_sim::combat_world::NativeAutomaticWeaponInputs>
    {
        let active = self.active.get(&owner)?;
        let selection = &active.selection;
        let key = match selection.origin() {
            NativeCommandOrigin::HiveMind(value) => (0, value.command_outcome_id as u64),
            NativeCommandOrigin::Local(value) => (match value.source {
                NativeLocalCommandSource::Player => 1, NativeLocalCommandSource::Scripted => 2,
            }, value.sequence),
        };
        Some(bees_sim::combat_world::NativeAutomaticWeaponInputs {
            strategy_id: selection.shooting().id, has_command: true, command_key: Some(key),
            bombard_map_object: active.bombard_map_object,
        })
    }

    pub fn scripted_bombardment_target(&self, owner: SquadLifetime) -> Option<i64> {
        self.active.get(&owner)?.bombard_map_object
    }

    pub(crate) fn restore_legacy_bombardment(&mut self, owner: SquadLifetime, target_id: i64) {
        if let Some(command) = self.active.get_mut(&owner).filter(|command|
            target_id > 0 && command.bombard_map_object.is_none() &&
            command.selection.kind() == LocalCommandKind::Hold &&
            matches!(command.selection.origin(), NativeCommandOrigin::Local(identity)
                if identity.source == NativeLocalCommandSource::Scripted))
        {
            command.bombard_map_object = Some(target_id);
        }
    }

    pub fn preferred_weapon_enemy(&self, owner: SquadLifetime) -> Option<SquadLifetime> {
        self.active.get(&owner)?.preferred_weapon_enemy
    }

    pub fn selected_enemy(&self, owner: SquadLifetime) -> Option<SquadLifetime> {
        self.active.get(&owner)?.selected_enemy
    }

    pub fn first_targeted_enemy(
        &self, world: &CombatWorld, roster: &NativeSquadRoster, side: i32,
    ) -> Option<SquadLifetime> {
        for &owner in roster.source_order() {
            let Some(ally) = roster.get(owner) else { continue; };
            if ally.side != side { continue; }
            let Some(target) = self.active.get(&owner)
                .and_then(|command| command.selected_enemy) else {
                continue;
            };
            if roster.get(target).is_some_and(|enemy|
                enemy.side != side &&
                enemy.members.iter().any(|&id| world.ship(id).is_some_and(|ship|
                    !ship.vitals.is_dead()
                ))
            ) {
                return Some(target);
            }
        }
        None
    }

    pub fn current_server_outcome(&self, owner: SquadLifetime) -> Option<i64> {
        self.active.get(&owner)?.selection.server_outcome()
    }

    pub fn current_selection(&self, owner: SquadLifetime) -> Option<&NativeCommandSelection> {
        self.active.get(&owner).map(|command| &command.selection)
    }

    pub fn current_kind_and_guarded_target(&self, owner: SquadLifetime)
        -> (Option<LocalCommandKind>, Option<SquadLifetime>)
    {
        let Some(command) = self.active.get(&owner) else { return (None, None) };
        let guarded = command.following.as_ref().filter(|follow| follow.guard_slot.is_some())
            .map(|follow| follow.target);
        (Some(command.selection.kind()), guarded)
    }

    /// A real source hull-contact callback may deliver a commanded bomb
    /// only for the original, still-live BombingRun owning that member.
    /// Never accept a transport-supplied command OutcomeId for damage.
    pub fn bombing_contact_outcome(
        &self, owner: SquadLifetime, ship_id: i64,
    ) -> Option<Option<i64>> {
        let active = self.active.get(&owner)?;
        if active.member_ids.contains(&ship_id) &&
            active.bombing.as_ref().is_some_and(|run|
                run.may_deliver_contact(ship_id)
            ) {
            Some(active.selection.server_outcome())
        } else {
            None
        }
    }

    /// Consume a successful game Striker drop against the original
    /// active command after the world has created the real bomb.
    pub fn record_bombing_striker_drop(
        &mut self, owner: SquadLifetime, ship_id: i64,
    ) -> bool {
        self.active.get_mut(&owner)
            .and_then(|active| active.bombing.as_mut())
            .is_some_and(|run| run.record_striker_drop(ship_id))
    }

    /// Only ClosestFriendly and Guard timer callbacks consult the Level's
    /// refreshed friendly squad geometry. Other commands use their own
    /// world-owned state and must not force a full Level roster projection.
    pub fn needs_live_friendlies(&self) -> bool {
        self.measurements.active_following != 0
    }

    /// A friendly position/Guard bounds snapshot is only read on a
    /// ClosestFriendly or Guard command callback. Both use ScaledTimer's
    /// exact due condition, so quiet fixed steps can skip full Level
    /// geometry collection without delaying source command behavior.
    pub fn needs_live_friendlies_on_update(&self, dt: f32) -> bool {
        self.needs_live_friendlies() && self.active.values().any(|command|
            command.following.is_some() &&
            command.command_poll.as_ref().is_some_and(|timer|
                timer.will_fire(dt))
        )
    }

    /// A due movement callback may plan a formation before any path job exists.
    pub(crate) fn needs_live_formation_clearance_on_update(&self, dt: f32) -> bool {
        self.active.values().any(|command|
            command.command_poll.as_ref().is_some_and(|timer| timer.will_fire(dt)) &&
            (command.patrol.is_some() || command.following.is_some() ||
                command.circle.is_some() || command.mining.is_some() ||
                command.scouting.is_some() ||
                command.swipe.as_ref().is_some_and(|run| !run.is_finishing_maneuver()) ||
                command.in_and_out.as_ref().is_some_and(|run| !run.is_finishing_maneuver()) ||
                command.aggressive.as_ref().is_some_and(AggressiveRun::may_take_position))
        )
    }

    /// Invoke before the Level's squad-death event pass. FullRetreat's
    /// source Striker/Drone TSV adjustment is earned only when the physical
    /// warp actually occurs, not when a timer queues the attempt.
    /// The Level's existing ship-to-squad index is still authoritative
    /// until death events retire its owners. Route directly to that command
    /// instead of scanning every active squad for every warped ship.
    pub fn record_warp_events(
        &mut self,
        world: &CombatWorld,
        mut owner_of_ship: impl FnMut(i64) -> Option<SquadLifetime>,
    ) {
        // Most training worlds have no FullRetreat command. Avoid
        // rescanning potentially large combat event buffers in that case.
        if self.measurements.active_full_retreat == 0 && self.deferred_warp_settlements.is_empty() {
            return;
        }
        for event in world.events() {
            let bees_sim::combat_world::CombatEvent::ShipWarped {
                ship_id, gate_id, preserved_tsv, ..
            } = event else { continue; };
            if let Some(deferred) = self.deferred_warp_settlements.iter_mut().find(|deferred|
                deferred.gate_id == *gate_id && deferred.ships.contains(ship_id)) {
                let tsv = deferred.finished.capability_command_tsv.unwrap_or_default();
                deferred.finished.capability_command_tsv = Some(
                    full_retreat::retreat_tsv_after_warp(world, *ship_id, *preserved_tsv, tsv),
                );
                self.measurements.full_retreat_warps += 1;
                continue;
            }
            let Some(owner) = owner_of_ship(*ship_id) else { continue; };
            let Some(retreat) = self.active.get_mut(&owner)
                .and_then(|active| active.full_retreat.as_mut()) else {
                    continue;
                };
            if retreat.record_warp_event(event, world) {
                self.measurements.full_retreat_warps += 1;
            }
        }
    }

    pub(crate) fn publish_deferred_warp_completions(&mut self, finished: &mut Vec<FinishedNativeCommand>) {
        let ready = self.deferred_warp_settlements.len();
        if ready == 0 { return; }
        self.measurements.full_retreat_deferred_completions += ready as u64;
        finished.extend(self.deferred_warp_settlements.drain(..).map(|entry| entry.finished));
        // Settle predecessors before commands retired by this tick's deaths.
        finished.rotate_right(ready);
    }

    /// Source GameState.RemoveShip releases an unavailable Heal member's
    /// command queue entry immediately, then offers the newly freed
    /// Beehive slot to the next damaged member. Use the existing world
    /// reservation table; no second healing-slot owner is introduced.
    /// The roster emits MemberLost only while the squad still survives.
    pub fn healing_member_lost(
        &mut self, world: &mut CombatWorld, owner: SquadLifetime,
    ) -> Result<Option<FinishedNativeCommand>, GameCommandError> {
        let Some(active) = self.active.get_mut(&owner) else {
            return Ok(None);
        };
        let Some(heal) = active.heal.as_mut() else {
            return Ok(None);
        };
        if !heal.ship_became_unavailable(world)? {
            return Ok(None);
        }
        let mut active = self.active.remove(&owner)
            .expect("existing completed Heal command");
        let earned_tsv = active.heal.as_ref()
            .expect("completed Heal command").earned_tsv;
        active.heal.as_mut().expect("completed Heal command")
            .release_all(world);
        self.measurements.completed += 1;
        Ok(Some(FinishedNativeCommand {
            targeting: active.targeting,
            targeting_targeted_enemy: active.targeting_eligible(),
            owner, selection: active.selection,
            cause: CommandFinishCause::HealingCompleted,
            shooting_targeted_enemy: active.preferred_weapon_enemy.is_some(),
            capability_command_tsv: Some(earned_tsv),
        }))
    }


    /// Unity Ship.Kill -> Squad.RemoveShip -> Squad.SetOffsets recomputes
    /// formation offsets for each surviving ship, even when the current
    /// HiveMind command remains active. Retain the strategy's timer and
    /// targeting state, but update every surviving cached movement order.
    /// Drop retired members so subsequent polls cannot order dead ships.
    pub fn refresh_survivor_formation(
        &mut self, owner: SquadLifetime,
        source_offsets: &[SquadMemberOffset],
    ) {
        let Some(active) = self.active.get_mut(&owner) else { return };
        active.member_ids.retain(|id|
            source_offsets.iter().any(|entry| entry.ship_id == *id),
        );
        if let Some(run) = active.patrol.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.following.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.circle.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.swipe.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.in_and_out.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.aggressive.as_mut() {
            self.measurements.aggressive_pursuit_cursor_adjustments +=
                u64::from(run.refresh_survivor_formation(source_offsets));
        }
        if let Some(run) = active.bombing.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.charge.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.mining.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.scouting.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        if let Some(run) = active.full_retreat.as_mut() {
            refresh_command_formation_members(&mut run.members, source_offsets);
        }
        // Heal retains per-ship reservation and clearance metadata rather
        // than issuing formation moves. Its dead healing member is already
        // removed by the authoritative squad death pass.
    }

    /// Source HivemindVision.RecordShipSighting only calls
    /// Scouting.FoundNewShips on the first side-wide enemy sighting,
    /// credited to its real squad (or a Beacon's MotherSquad).
    /// The Level adapter verifies that fact; this method does not
    /// mistake every temporary line-of-sight contact for discovery.
    pub fn record_first_ship_sighting(
        &mut self, owner: SquadLifetime, side: i32,
    ) -> bool {
        let Some(command) = self.active.get_mut(&owner) else {
            return false;
        };
        let Some(scouting) = command.scouting.as_mut() else {
            return false;
        };
        if !scouting.found_first_ships(side) { return false; }
        command.timeout = None;
        self.measurements.scouting_first_sightings += 1;
        true
    }

    /// Connect a validated HiveMindSession response directly to the
    /// game's squad executor, retaining exact outcome identities on every
    /// successful, stale and failed path. The server-selected strategy
    /// remains distinct from its Unity composition-specific command kind.
    pub fn apply_strategy_receipt(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad],
        settings: HiveMindCommandSettings,
        receipt: StrategyReceipt,
    ) -> Result<StrategyReceiptAction, StrategyReceiptFailure> {
        self.apply_strategy_receipt_with_bombing(
            world, navigation, random, squad, friendlies, settings, receipt,
            None,
        )
    }

    /// Use when the actual Level has authored Bomb weapon identities,
    /// target metadata and the exact source squad roster at receipt time.
    /// Without those inputs BombingRun stays explicitly unsupported.
    pub fn apply_strategy_receipt_with_bombing(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad],
        settings: HiveMindCommandSettings,
        receipt: StrategyReceipt,
        bombing: Option<NativeBombingActivation<'_>>,
    ) -> Result<StrategyReceiptAction, StrategyReceiptFailure> {
        let (owner, enemy_owner, selection) = match receipt {
            StrategyReceipt::Retired { reservation_ids, .. } =>
                return Ok(StrategyReceiptAction::DiscardReservations(
                    reservation_ids,
                )),
            StrategyReceipt::Accepted { owner, enemy_owner, selection } =>
                (owner, enemy_owner, selection),
        };
        if owner != squad.owner || !squad.valid() ||
            // Source Socket.CanApplySquadResponse rejects an already-dead
            // squad even when its saved identity still matches. Physical
            // retirement may precede network response delivery in the
            // same tick; it must not fail the Level or award an unexecuted
            // learned command. Partial losses remain valid squads.
            squad.members.iter().all(|member|
                world.ship(member.ship_id)
                    .is_none_or(|ship| ship.vitals.is_dead()))
        {
            return Ok(StrategyReceiptAction::DiscardReservations(vec![
                selection.command_outcome_id,
                selection.shooting_outcome_id,
            ]));
        }
        let mut ship_types = Vec::with_capacity(squad.members.len());
        for member in squad.members {
            let Some(ship) = world.ship(member.ship_id) else {
                return Err(StrategyReceiptFailure {
                    selection,
                    cause: StrategyReceiptFailureCause::InvalidSquad(
                        GameCommandError::Squad(SquadOrderError::MissingShip),
                    ),
                });
            };
            ship_types.push(i32::from(ship.ship_type));
        }
        let composition = SquadCommandComposition::from_unity_ship_types(ship_types);
        let resolved = resolve_hivemind_command(&selection, composition)
            .map_err(|cause| StrategyReceiptFailure {
                selection: selection.clone(),
                cause: StrategyReceiptFailureCause::InvalidStrategy(cause),
            })?;
        // The connection-owned request stores the ORIGINAL enemy
        // lifecycle, not just the numeric pooled Squad ID. Reject delayed
        // target-strategy replies after that lifetime disappears, even if
        // another squad has already reused the same numeric ID. Attack
        // timers independently validate the same captured lifetime.
        // A physically retired enemy can still have its original squad
        // identity in this tick's cached order. No attack or special should
        // install against that dead target or fail the entire Level while
        // waiting for an asynchronous server response.
        if matches!(resolved.local_command,
            LocalCommandKind::Retreat | LocalCommandKind::Aggressive |
            LocalCommandKind::CircleSquad | LocalCommandKind::RightSwipe |
            LocalCommandKind::LeftSwipe | LocalCommandKind::InAndOut |
            LocalCommandKind::BombingRun | LocalCommandKind::Charge
        ) && !squad.enemy.is_some_and(|enemy|
            Some(enemy.owner) == enemy_owner && enemy.is_alive)
        {
            return Ok(StrategyReceiptAction::DiscardReservations(vec![
                selection.command_outcome_id,
                selection.shooting_outcome_id,
            ]));
        }
        // Unity checks a CarrierSquad's defenseless Strikers before
        // Command.Execute. Returning the source five bans here preserves
        // unused outcome identities without starting an ineffective run.
        if resolved.local_command == LocalCommandKind::BombingRun &&
            bombing.is_some_and(|input|
                input.weapons.len() == squad.members.len() &&
                input.roster.get(squad.owner).is_some_and(|entry|
                    entry.members.len() == squad.members.len() &&
                    entry.members.iter().zip(squad.members)
                        .all(|(&id, member)| id == member.ship_id)
                ) &&
                defenseless_carrier_strikers(
                    world, squad, input.is_carrier_squad,
                )
            ) {
            return Ok(StrategyReceiptAction::BanAndDiscardReservations {
                reservation_ids: vec![
                    resolved.command_outcome_id,
                    resolved.shooting_outcome_id,
                ],
                strategies: vec![
                    LocalCommandKind::Aggressive,
                    LocalCommandKind::CircleSquad,
                    LocalCommandKind::RightSwipe,
                    LocalCommandKind::LeftSwipe,
                    LocalCommandKind::InAndOut,
                ],
            });
        }
        match self.activate_hivemind_with_bombing(
            world, navigation, random, squad, friendlies, settings, resolved,
            bombing,
        ) {
            Ok(Activation::Unavailable(unavailable)) => {
                let reservation_ids = vec![
                    selection.command_outcome_id,
                    selection.shooting_outcome_id,
                ];
                if matches!(unavailable.local_command,
                    LocalCommandKind::Guard | LocalCommandKind::Mining) {
                    Ok(StrategyReceiptAction::BanAndDiscardReservations {
                        reservation_ids,
                        strategies: vec![unavailable.local_command],
                    })
                } else {
                    Ok(StrategyReceiptAction::DiscardReservations(reservation_ids))
                }
            },
            Ok(Activation::Unsupported(_)) =>
                Ok(StrategyReceiptAction::DiscardReservations(vec![
                    selection.command_outcome_id,
                    selection.shooting_outcome_id,
                ])),
            Ok(activation) => Ok(StrategyReceiptAction::Applied(activation)),
            Err(cause) => Err(StrategyReceiptFailure {
                selection,
                cause: StrategyReceiptFailureCause::InvalidSquad(cause),
            }),
        }
    }

    pub fn activate_hivemind(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad],
        settings: HiveMindCommandSettings,
        selection: ResolvedHiveMindCommand,
    ) -> Result<Activation, GameCommandError> {
        self.activate_hivemind_with_bombing(
            world, navigation, random, squad, friendlies, settings,
            selection, None,
        )
    }

    /// One canonical activation, including BombingRun when the Level
    /// supplies the real owned Bomb weapons and original enemy metadata.
    /// Other strategies use the same path and never pay for Bomb input.
    pub fn activate_hivemind_with_bombing(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad],
        settings: HiveMindCommandSettings,
        selection: ResolvedHiveMindCommand,
        bombing_input: Option<NativeBombingActivation<'_>>,
    ) -> Result<Activation, GameCommandError> {
        self.activate_selection(world, navigation, random, squad, friendlies,
            settings, selection.into(), None, bombing_input)
    }

    /// Execute player/scripted commands through the same timers, target
    /// reservations, formations and capability controllers as HiveMind.
    pub fn activate_local_selection(
        &mut self, world: &mut CombatWorld, navigation: &NavigationRuntime,
        random: &mut RandomStream, squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad], settings: HiveMindCommandSettings,
        selection: NativeCommandSelection,
        action: NativeLocalCommandAction<'_>,
        bombing_input: Option<NativeBombingActivation<'_>>,
    ) -> Result<Activation, GameCommandError> {
        let NativeCommandOrigin::Local(identity) = selection.origin() else {
            return Err(GameCommandError::InvalidCommandOrigin);
        };
        if selection.local_command != action.kind() {
            return Err(GameCommandError::InvalidCommandOrigin);
        }
        let explicit_enemy = match action {
            NativeLocalCommandAction::TargetEnemy { target } |
            NativeLocalCommandAction::CircleAt { target } |
            NativeLocalCommandAction::RightSwipeAt { target } |
            NativeLocalCommandAction::LeftSwipeAt { target } |
            NativeLocalCommandAction::InAndOutAt { target } => Some(target),
            _ => None,
        };
        if let Some(target) = explicit_enemy {
            if squad.enemy.map(|enemy| enemy.owner) != Some(target) {
                return Err(GameCommandError::InvalidEnemy);
            }
        }
        if matches!(selection.local_command,
            LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom |
            LocalCommandKind::Hold
        ) && identity.source != NativeLocalCommandSource::Scripted {
            self.measurements.unsupported += 1;
            return Ok(Activation::Unsupported(selection));
        }
        self.activate_selection(world, navigation, random, squad, friendlies,
            settings, selection, Some(action), bombing_input)
    }

    fn activate_selection(
        &mut self, world: &mut CombatWorld, navigation: &NavigationRuntime,
        random: &mut RandomStream, squad: NativeSquadOrder<'_>,
        friendlies: &[NativeFriendlySquad], settings: HiveMindCommandSettings,
        selection: NativeCommandSelection,
        local: Option<NativeLocalCommandAction<'_>>,
        bombing_input: Option<NativeBombingActivation<'_>>,
    ) -> Result<Activation, GameCommandError> {
        if !squad.valid() {
            return Err(GameCommandError::InvalidSquad);
        }
        if !settings.valid() {
            return Err(GameCommandError::InvalidSettings);
        }

        let bombard_map_object = match local {
            Some(NativeLocalCommandAction::BombardMapObject { target_id }) => {
                let Some(point) = world.map_object_aim_point(target_id) else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                for member in squad.members {
                    world.validate_game_manual_fire(member.ship_id, Some(point))?;
                }
                Some(target_id)
            }
            _ => None,
        };
        let mut patrol = None;
        let mut following = None;
        let mut circle = None;
        let mut swipe = None;
        let mut in_and_out = None;
        let mut aggressive = None;
        let mut bombing = None;
        let mut charge = None;
        let mut mining = None;
        let mut heal = None;
        let mut scouting = None;
        let mut full_retreat = None;
        let mut retreat_already_safe = false;
        let issued_move = match selection.local_command {
            LocalCommandKind::Hold => {
                stop_squad_game_movement(world, squad.members)?;
                true
            }
            LocalCommandKind::Mining => {
                let chosen = match local {
                    Some(NativeLocalCommandAction::Mining { asteroid_id }) => Some(asteroid_id),
                    _ => None,
                };
                let Some(run) = MiningRun::start(world, random, squad, chosen)?
                else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                mining = Some(run);
                false
            }
            LocalCommandKind::Heal => {
                let chosen = match local {
                    Some(NativeLocalCommandAction::Heal { beehive_ids }) => Some(beehive_ids),
                    _ => None,
                };
                let previous = self.active.get(&squad.owner)
                    .and_then(|active| active.heal.as_ref());
                let Some(run) = HealRun::start(world, squad, chosen, previous)?
                else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                heal = Some(run);
                true
            }
            LocalCommandKind::Scouting => {
                scouting = Some(ScoutingRun::start(
                    world, navigation, random, squad, settings,
                )?);
                true
            }
            LocalCommandKind::FullRetreat => {
                let previous = self.active.get(&squad.owner)
                    .and_then(|prior| prior.full_retreat.as_ref());
                let Some(run) = FullRetreatRun::start(
                    world, random, squad, previous,
                    match local {
                        Some(NativeLocalCommandAction::FullRetreat { warp_gate_id }) => Some(warp_gate_id),
                        _ => None,
                    },
                )? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                full_retreat = Some(run);
                true
            }
            LocalCommandKind::CircleSquad => {
                let Some(run) = CircleRun::start(world, squad)? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                circle = Some(run);
                // Unity Execute schedules its first 3s timer immediately;
                // the first formation move occurs during that callback.
                false
            }
            LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe => {
                let Some(run) = SwipeRun::start(
                    world, squad, selection.local_command,
                )? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                swipe = Some(run);
                // SwipeSquad.Execute schedules a 3s immediate timer.
                false
            }
            LocalCommandKind::InAndOut => {
                let Some(run) = InAndOutRun::start(world, random, squad)? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                in_and_out = Some(run);
                // Execute picks a return point; timer owns the first move.
                false
            }
            LocalCommandKind::Aggressive => {
                let Some(run) = AggressiveRun::start(world, squad)? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                aggressive = Some(run);
                // Source begins its first coroutine on the immediate timer.
                false
            }
            LocalCommandKind::BombingRun => {
                let Some(input) = bombing_input else {
                    self.measurements.unsupported += 1;
                    return Ok(Activation::Unsupported(selection));
                };
                // All three bomber classes use one movement/command
                // owner. A Striker must already have its live Carrier
                // configuration installed in CombatWorld before issue.
                for member in squad.members {
                    let ship = world.ship(member.ship_id)
                        .ok_or(GameCommandError::InvalidSquad)?;
                    if !matches!(ship.ship_type, 10 | 19 | 22) {
                        self.measurements.unsupported += 1;
                        return Ok(Activation::Unsupported(selection));
                    }
                }
                let Some(run) = NativeBombingRun::start(
                    world, input.roster, random, squad, input.enemy_owner,
                    &selection, input.weapons, input.enemies,
                    input.is_carrier_squad,
                )? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                bombing = Some(run);
                // Unity Execute assigns Bomb targets now but schedules its
                // first tracked pursuit during the immediate command timer.
                false
            }
            LocalCommandKind::Charge => {
                let Some(input) = bombing_input else {
                    self.measurements.unsupported += 1;
                    return Ok(Activation::Unsupported(selection));
                };
                let Some(run) = NativeChargeRun::start(
                    world, input.roster, random, squad, input.enemy_owner,
                    &selection, input.weapons, input.enemies,
                )? else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                charge = Some(run);
                false
            }
            LocalCommandKind::MoveToPoint => {
                let Some(NativeLocalCommandAction::MoveToPoint { destination }) = local else {
                    self.measurements.unsupported += 1;
                    return Ok(Activation::Unsupported(selection));
                };
                if !destination.is_finite() {
                    return Err(GameCommandError::InvalidCombatSnapshot);
                }
                if squad.formation.can_override_bounds ||
                    (squad.members.len() == 1 && squad.members[0].can_override_bounds) {
                    // The authored departure is an individual Ship.MoveToPoint,
                    // not Squad.Move's playable-map formation placement.
                    let [member] = squad.members else { return Err(GameCommandError::InvalidSquad) };
                    if !member.mobile { return Err(GameCommandError::InvalidSquad); }
                    world.move_ship_to_point(member.ship_id, GamePointOrder {
                        destination, ship_clearance: member.clearance,
                        map_bounds: squad.formation.map_bounds,
                        has_obstacles: squad.formation.has_obstacles,
                        can_override_bounds: true, newly_found_obstacle: false,
                    })?;
                    true
                } else {
                    issue_squad_move(
                        world, navigation, squad.members,
                        destination, squad.formation,
                    )?.is_some()
                }
            }
            LocalCommandKind::MoveToRandom => {
                // Unity MoveToRandom.Setup uses the source maximum when
                // its optional range is zero or negative. Only nonfinite
                // runtime inputs are invalid, never an authored zero.
                let range = match local {
                    Some(NativeLocalCommandAction::MoveToRandom { range }) if
                        range.is_finite() && range > 0.0 => range,
                    Some(NativeLocalCommandAction::MoveToRandom { range }) if
                        range.is_finite() => settings.ai_random_max_distance,
                    Some(NativeLocalCommandAction::MoveToRandom { .. }) =>
                        return Err(GameCommandError::InvalidCombatSnapshot),
                    _ => settings.ai_random_max_distance,
                };
                let requested = choose_random_coordinate(
                    random, squad.squad_center, squad.formation.map_bounds,
                    range, RANDOM_MIN_DISTANCE,
                );
                issue_squad_move(
                    world, navigation, squad.members,
                    requested, squad.formation,
                )?.is_some()
            }
            LocalCommandKind::Patrol => {
                let (top_left, bottom_right) = if let Some(NativeLocalCommandAction::Patrol { top_left, bottom_right }) = local {
                    if !top_left.is_finite() || !bottom_right.is_finite() {
                        return Err(GameCommandError::InvalidCombatSnapshot);
                    }
                    (top_left, bottom_right)
                } else {
                    let top_left = choose_random_coordinate(
                        random, squad.squad_center, squad.formation.map_bounds,
                        settings.ai_patrol_max_size, 10.0,
                    );
                    let bottom_right = choose_random_coordinate(
                        random, squad.squad_center, squad.formation.map_bounds,
                        settings.ai_patrol_max_size, 10.0,
                    );
                    (top_left, bottom_right)
                };
                patrol = Some(PatrolRoute {
                    corners: [
                        top_left,
                        Vec2::new(bottom_right.x, top_left.y),
                        bottom_right,
                        Vec2::new(top_left.x, bottom_right.y),
                    ],
                    current: 0,
                    members: squad.members.to_vec(),
                    formation: squad.formation,
                });
                // Patrol.Execute installs a timer; the first movement occurs
                // on its immediate callback, not during Execute itself.
                false
            }
            LocalCommandKind::ClosestFriendly => {
                let mut side = None;
                for member in squad.members {
                    // This command does not move until its first timer tick;
                    // preflight the current squad before reserving it.
                    world.validate_ship_game_order(member.ship_id)
                        .map_err(|err| GameCommandError::Squad(
                            SquadOrderError::Ship(err),
                        ))?;
                    let ship = world.ship(member.ship_id)
                        .ok_or(GameCommandError::InvalidSquad)?;
                    if side.is_some_and(|existing| existing != ship.side) {
                        return Err(GameCommandError::InvalidSquad);
                    }
                    side = Some(ship.side);
                }
                let side = side.ok_or(GameCommandError::InvalidSquad)?;
                let mut nearest = None;
                let mut best_distance = f32::MAX;
                for &candidate in friendlies {
                    if !candidate.valid() {
                        return Err(GameCommandError::InvalidFriendlies);
                    }
                    if candidate.owner.level_id != squad.owner.level_id ||
                        candidate.owner == squad.owner || candidate.side != side ||
                        !candidate.is_alive ||
                        candidate.active_command == Some(LocalCommandKind::ClosestFriendly) {
                        continue;
                    }
                    let distance = (candidate.position - squad.squad_center)
                        .length_squared().sqrt();
                    if distance < best_distance {
                        best_distance = distance;
                        nearest = Some(candidate);
                    }
                }
                let Some(nearest) = nearest else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                following = Some(FollowingFriendly {
                    target: nearest.owner, side,
                    members: squad.members.to_vec(),
                    formation: squad.formation,
                    guard_slot: None,
                });
                // Unity ClosestFriendly.Execute schedules its first
                // MoveTracked callback after the first three-second delay.
                false
            }
            LocalCommandKind::Guard => {
                // The Level supplies all current squads in its registry
                // order. Guard excludes only squads already guarding another
                // squad, not squads running ClosestFriendly.
                let mut side = None;
                for member in squad.members {
                    world.validate_ship_game_order(member.ship_id)
                        .map_err(|err| GameCommandError::Squad(
                            SquadOrderError::Ship(err),
                        ))?;
                    let ship = world.ship(member.ship_id)
                        .ok_or(GameCommandError::InvalidSquad)?;
                    if side.is_some_and(|existing| existing != ship.side) {
                        return Err(GameCommandError::InvalidSquad);
                    }
                    side = Some(ship.side);
                }
                let side = side.ok_or(GameCommandError::InvalidSquad)?;
                let self_entry = lookup_friendly(friendlies, squad.owner)?
                    .filter(|entry| entry.is_alive && entry.side == side)
                    .ok_or(GameCommandError::InvalidFriendlies)?;
                let chosen = match local {
                    Some(NativeLocalCommandAction::Guard { target }) => Some(target),
                    _ => None,
                };
                // Guard uses the same Squad.GetPosition as ClosestFriendly.
                // A target tied on distance retains Level registry order.
                let mut nearest = None;
                let mut best_distance = f32::MAX;
                for &candidate in friendlies {
                    if !candidate.valid() {
                        return Err(GameCommandError::InvalidFriendlies);
                    }
                    if candidate.owner.level_id != squad.owner.level_id ||
                        (chosen.is_none() && candidate.owner == squad.owner) ||
                        candidate.side != side ||
                        !candidate.is_alive ||
                        (chosen.is_none() && candidate.active_command == Some(LocalCommandKind::Guard)) ||
                        chosen.is_some_and(|target| candidate.owner != target) {
                        continue;
                    }
                    let distance = (candidate.position - squad.squad_center)
                        .length_squared().sqrt();
                    if nearest.is_none() || distance < best_distance {
                        nearest = Some(candidate);
                        best_distance = distance;
                    }
                }
                let Some(nearest) = nearest else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                if !self_entry.valid() {
                    return Err(GameCommandError::InvalidFriendlies);
                }
                // Unity Guard.Execute links each existing Guard of the
                // chosen target, then assigns OtherGuardSquads.Count % 4.
                // Active Level registry entries already own those links:
                // no secondary mutable registry is necessary.
                let other_guards = friendlies.iter().filter(|candidate|
                    candidate.owner.level_id == squad.owner.level_id &&
                    candidate.owner != squad.owner &&
                    candidate.side == side && candidate.is_alive &&
                    candidate.active_command == Some(LocalCommandKind::Guard) &&
                    candidate.guarded_squad == Some(nearest.owner)
                ).count();
                following = Some(FollowingFriendly {
                    target: nearest.owner, side,
                    members: squad.members.to_vec(),
                    formation: squad.formation,
                    guard_slot: Some(other_guards % 4),
                });
                // Guard's first movement is its immediate scaled callback,
                // not Execute itself.
                false
            }
            LocalCommandKind::Retreat => {
                // Source Retreat.Execute immediately finalizes when its
                // selected enemy has already died. That is normal command
                // turnover, not a corrupt Level: an asynchronous HiveMind
                // reply may arrive on the same tick the enemy retires.
                // Never fail the shared World or credit unused reservations.
                let Some(enemy) = squad.enemy.filter(|enemy| enemy.is_alive) else {
                    self.measurements.unavailable += 1;
                    return Ok(Activation::Unavailable(selection));
                };
                let delta = squad.squad_center - enemy.position;
                let distance = delta.length_squared().sqrt();
                let ideal_distance = enemy.max_range * 2.0;
                if !distance.is_finite() || !ideal_distance.is_finite() {
                    return Err(GameCommandError::InvalidEnemy);
                }
                if distance < ideal_distance {
                    // Squad.AngleToPoint uses atan2(dx,dy), so the retreat
                    // ray is measured FROM enemy toward the squad.
                    let angle = delta.x.atan2(delta.y);
                    let retreat_point = squad.squad_center +
                        Vec2::new(angle.sin(), angle.cos()) *
                            (ideal_distance - distance);
                    issue_squad_move(
                        world, navigation, squad.members,
                        retreat_point, squad.formation,
                    )?.is_some()
                } else {
                    // Retreat already has enough separation: stop now, then
                    // finalize through its 3-second delayed timer.
                    stop_squad_game_movement(world, squad.members)?;
                    retreat_already_safe = true;
                    true
                }
            }
            _ => {
                self.measurements.unsupported += 1;
                return Ok(Activation::Unsupported(selection));
            },
        };

        // Native world action above has succeeded. Only now can this
        // command supersede an earlier one; a failed order leaves the
        // existing HiveMind command and its reserved IDs intact.
        let timeout_seconds = match selection.local_command {
            LocalCommandKind::Guard | LocalCommandKind::Patrol |
            LocalCommandKind::Mining | LocalCommandKind::Heal |
            LocalCommandKind::Aggressive if local.is_some() => None,
            LocalCommandKind::Patrol => Some(settings.ai_squad_patrol_seconds),
            LocalCommandKind::ClosestFriendly =>
                Some(settings.ai_squad_following_seconds),
            LocalCommandKind::Guard => Some(settings.ai_squad_guard_seconds),
            LocalCommandKind::Retreat if retreat_already_safe => Some(3.0),
            LocalCommandKind::Retreat => None,
            LocalCommandKind::Mining => Some(MINING_COMMAND_TIMEOUT_SECONDS),
            LocalCommandKind::Scouting => Some(300.0),
            _ => Some(settings.max_command_seconds),
        };
        let mut active = ActiveNativeCommand {
            targeting: squad.targeting.map(|choice| choice.selection),
            selected_enemy: squad.enemy.map(|enemy| enemy.owner),
            bombard_map_object,
            preferred_weapon_enemy: if matches!(selection.kind(), LocalCommandKind::Aggressive |
                LocalCommandKind::BombingRun | LocalCommandKind::Charge | LocalCommandKind::CircleSquad |
                LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe | LocalCommandKind::InAndOut) {
                squad.enemy.map(|enemy| enemy.owner)
            } else { None },
            timeout: timeout_seconds.map(|seconds|
                ScaledTimer::new(seconds, false, false)),
            command_poll: if matches!(
                selection.local_command,
                LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom | LocalCommandKind::Patrol |
                LocalCommandKind::Mining | LocalCommandKind::Heal |
                LocalCommandKind::Scouting | LocalCommandKind::FullRetreat |
                LocalCommandKind::ClosestFriendly |
                LocalCommandKind::Guard | LocalCommandKind::CircleSquad |
                LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe |
                LocalCommandKind::InAndOut | LocalCommandKind::Aggressive |
                LocalCommandKind::BombingRun | LocalCommandKind::Charge
            ) || (selection.local_command == LocalCommandKind::Retreat &&
                !retreat_already_safe) {
                Some(ScaledTimer::new(
                    if selection.local_command == LocalCommandKind::Scouting {
                        scouting::SCOUT_MOVE_SECONDS
                    } else if selection.local_command == LocalCommandKind::BombingRun {
                        2.0
                    } else { COMMAND_FREQUENCY_SECONDS },
                    true,
                    !matches!(selection.local_command,
                        LocalCommandKind::ClosestFriendly |
                        LocalCommandKind::FullRetreat | LocalCommandKind::Charge
                    ),
                ))
            } else { None },
            patrol,
            following,
            circle,
            swipe,
            in_and_out,
            aggressive,
            bombing,
            charge,
            mining,
            heal,
            scouting,
            full_retreat,
            member_ids: squad.members.iter().map(|m| m.ship_id).collect(),
            movement_route_unavailable: !issued_move && matches!(selection.local_command,
                LocalCommandKind::MoveToPoint | LocalCommandKind::MoveToRandom | LocalCommandKind::Retreat),
            selection,
        };
        // Guard's SetFinalize sets the outgoing squad's CurrentSpeed to MaxSpeed.
        // Do this after successful activation, before replacing the prior
        // owner, so a failed new order retains its previous reservations.
        if let Some(previous_guard) = self.active.get(&squad.owner)
            .and_then(|prior| prior.following.as_ref())
            .filter(|follow| follow.guard_slot.is_some()) {
            if let Some(speed) = restore_guard_speed(world, previous_guard)? {
                self.pending_squad_speeds.insert(squad.owner, speed);
                self.measurements.guard_speed_changes += 1;
            }
        }
        // Unity SetFinalize releases old Heal reservations on command
        // replacement. Preserve shared slots already claimed by a new
        // Heal command for the same ship and same Beehive.
        if let Some(previous) = self.active.get_mut(&squad.owner)
            .and_then(|old| old.heal.as_mut()) {
            previous.release_superseded(world, active.heal.as_ref());
        }
        // Both special commands select via Bomb weapons. Retain only
        // members still owning a Bomb command after atomic replacement.
        let retained_bomb_members: &[i64] =
            if active.bombing.is_some() || active.charge.is_some() {
                &active.member_ids
            } else { &[] };
        if let Some(previous) = self.active.get(&squad.owner)
            .and_then(|prior| prior.bombing.as_ref()) {
            previous.release_superseded(world, retained_bomb_members);
        }
        if let Some(previous) = self.active.get(&squad.owner)
            .and_then(|prior| prior.charge.as_ref()) {
            previous.release_superseded(world, retained_bomb_members);
        }
        // Heal arrival status becomes physical Beehive ownership only at
        // this successful command-commit boundary. An in-flight replacement
        // never makes its predecessor's waiting ship an active casualty.
        if let Some(heal) = active.heal.as_mut() {
            self.measurements.healing_reservations_reused += heal.commit_active_arrivals(world);
        }
        let new_following = usize::from(active.following.is_some());
        let new_full_retreat = usize::from(active.full_retreat.is_some());
        let replaced = self.active.insert(squad.owner, active);
        // Active gauges change at the same ownership boundary as the map.
        // A replacement exchanges its old type for the new one atomically.
        self.measurements.active_following += new_following;
        self.measurements.active_full_retreat += new_full_retreat;
        if let Some(previous) = replaced.as_ref() {
            self.measurements.active_following -=
                usize::from(previous.following.is_some());
            self.measurements.active_full_retreat -=
                usize::from(previous.full_retreat.is_some());
        }
        self.measurements.superseded += u64::from(replaced.is_some());
        let superseded = replaced.and_then(|old| finish_command(
            world, &mut self.deferred_warp_settlements, squad.owner, old,
            CommandFinishCause::Superseded, self.active[&squad.owner].full_retreat.as_ref(),
        ));
        self.measurements.activated += 1;
        self.measurements.peak_active =
            self.measurements.peak_active.max(self.active.len());
        Ok(Activation::Applied {
            command: self.active[&squad.owner].selection.local_command,
            issued_move, superseded,
        })
    }

    /// Called in the owning Level's scaled update (Unity timers do NOT run
    /// only at PPO decision times). The caller subsequently settles each
    /// FinishedNativeCommand with real TSV and explicit unused reserves.
    pub fn advance(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        friendlies: &[NativeFriendlySquad],
        random: &mut RandomStream,
        dt: f32,
    ) -> Result<Vec<FinishedNativeCommand>, GameCommandError> {
        let mut out = Vec::new();
        self.advance_into(world, navigation, friendlies, random, dt, &mut out)?;
        Ok(out)
    }

    /// Preferred high-throughput Level path. Reuses both the timer
    /// completion workspace and the caller's finished-command buffer.
    /// Every command still executes against CombatWorld's real movement.
    pub fn advance_into(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        friendlies: &[NativeFriendlySquad],
        random: &mut RandomStream,
        dt: f32,
        finished: &mut Vec<FinishedNativeCommand>,
    ) -> Result<(), GameCommandError> {
        self.advance_into_with_combat(
            world, navigation, None, friendlies, random, dt,
            |_, _, _| Err(GameCommandError::MissingCombatSnapshot),
            |_, _, _, _| Err(GameCommandError::MissingCombatSnapshot),
            |_, _, _, _| Err(GameCommandError::MissingCombatSnapshot),
            finished,
        )
    }

    /// Shared fast Level path for all movement-attack timers. The same
    /// authoritative roster and physics world drive target selection,
    /// pathfinding, and combat; no alternate training-only implementation.
    pub fn advance_into_with_combat(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        roster: Option<&NativeSquadRoster>,
        friendlies: &[NativeFriendlySquad],
        random: &mut RandomStream,
        dt: f32,
        mut circle_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld,
        ) -> Result<NativeCircleCommandSnapshot, GameCommandError>,
        mut swipe_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, bool,
        ) -> Result<NativeSwipeCommandSnapshot, GameCommandError>,
        aggressive_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, NativeAggressiveSnapshotPhase,
        ) -> Result<NativeAggressiveCommandSnapshot, GameCommandError>,
        finished: &mut Vec<FinishedNativeCommand>,
    ) -> Result<(), GameCommandError> {
        self.advance_into_with_bombing(
            world, navigation, roster, friendlies, random, dt,
            circle_snapshot, swipe_snapshot, aggressive_snapshot,
            |_, _, _, _| Err(GameCommandError::MissingCombatSnapshot),
            |_, _, _, _| Err(GameCommandError::MissingCombatSnapshot),
            finished,
        )
    }

    /// Shared Level path: all due combat timers, including Fire Barge
    /// bombing. The Level computes proximity from its real trigger cache;
    /// the command director never guesses range from ship centers.
    pub fn advance_into_with_bombing(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        roster: Option<&NativeSquadRoster>,
        friendlies: &[NativeFriendlySquad],
        random: &mut RandomStream,
        dt: f32,
        mut circle_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld,
        ) -> Result<NativeCircleCommandSnapshot, GameCommandError>,
        mut swipe_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, bool,
        ) -> Result<NativeSwipeCommandSnapshot, GameCommandError>,
        mut aggressive_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, NativeAggressiveSnapshotPhase,
        ) -> Result<NativeAggressiveCommandSnapshot, GameCommandError>,
        mut bombing_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &CombatWorld, bool,
        ) -> Result<NativeBombingTimerSnapshot, GameCommandError>,
        mut charge_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &CombatWorld, bool,
        ) -> Result<NativeChargeTimerSnapshot, GameCommandError>,
        finished: &mut Vec<FinishedNativeCommand>,
    ) -> Result<(), GameCommandError> {
        self.advance_into_with_scouting_center(
            world, navigation, roster, friendlies, random, dt,
            circle_snapshot, swipe_snapshot, aggressive_snapshot,
            bombing_snapshot, charge_snapshot,
            |_, _, _| Err(GameCommandError::MissingScoutingContext),
            false, finished,
        )
    }

    /// A Level can provide fresh source Squad.GetPosition for Scouting's
    /// destination timer without rebuilding the entire friendly roster.
    /// Existing non-Level callers remain fail-closed for this input.
    pub fn advance_into_with_scouting_center(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        roster: Option<&NativeSquadRoster>,
        friendlies: &[NativeFriendlySquad],
        random: &mut RandomStream,
        dt: f32,
        mut circle_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld,
        ) -> Result<NativeCircleCommandSnapshot, GameCommandError>,
        mut swipe_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, bool,
        ) -> Result<NativeSwipeCommandSnapshot, GameCommandError>,
        mut aggressive_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &mut CombatWorld, NativeAggressiveSnapshotPhase,
        ) -> Result<NativeAggressiveCommandSnapshot, GameCommandError>,
        mut bombing_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &CombatWorld, bool,
        ) -> Result<NativeBombingTimerSnapshot, GameCommandError>,
        mut charge_snapshot: impl FnMut(
            SquadLifetime, SquadLifetime, &CombatWorld, bool,
        ) -> Result<NativeChargeTimerSnapshot, GameCommandError>,
        mut scouting_center: impl FnMut(
            SquadLifetime, &CombatWorld, &NativeSquadEntry,
        ) -> Result<Vec2, GameCommandError>,
        allow_rendered_coroutine: bool,
        finished: &mut Vec<FinishedNativeCommand>,
    ) -> Result<(), GameCommandError> {
        if !dt.is_finite() || dt < 0.0 {
            return Err(GameCommandError::InvalidDelta);
        }
        finished.clear();
        self.completed_scratch.clear();
        self.measurements.updates += 1;
        if self.active.is_empty() {
            return Ok(());
        }
        // BTreeMap stores exact lifecycle order. Iteration is linear
        // and stable; completion storage is retained between ticks.
        self.measurements.commands_examined += self.active.len() as u64;
        let mut asteroid_depleted_by_command = false;
        for (&owner, command) in self.active.iter_mut() {
            if command.bombard_map_object.is_some_and(|id| world.map_object_aim_point(id).is_none()) {
                self.measurements.bombardment_targets_removed += 1;
                self.completed_scratch.push((owner, CommandFinishCause::BombardmentTargetGone));
                continue;
            }
            if let Some(retreat) = command.full_retreat.as_mut() {
                let (finished, callbacks, blocked) = retreat.advance(
                    world, random, &mut command.command_poll, &mut command.timeout, dt,
                )?;
                self.measurements.full_retreat_routes_unavailable += blocked;
                self.measurements.command_timer_callbacks += callbacks;
                self.measurements.timeout_callbacks += u64::from(finished == Some(CommandFinishCause::Timeout));
                if let Some(cause) = finished {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(scouting) = command.scouting.as_mut() {
                let previous_events = world.events().len();
                let mut source_center = |owner: SquadLifetime,
                    combat: &CombatWorld| {
                    let entry = roster.and_then(|registry| registry.get(owner))
                        .ok_or(GameCommandError::MissingScoutingContext)?;
                    scouting_center(owner, combat, entry)
                };
                let (mut finished, callbacks) = scouting.advance(
                    world, navigation, random, &mut command.command_poll, dt,
                    owner, &mut source_center,
                )?;
                self.measurements.command_timer_callbacks += callbacks;
                self.measurements.scouting_beacons_dropped +=
                    world.events()[previous_events..].iter()
                        .filter(|event| matches!(event,
                            bees_sim::combat_world::CombatEvent::ScoutBeaconDropped { .. }
                        )).count() as u64;
                if finished.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            finished = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = finished {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(heal) = command.heal.as_mut() {
                let before_tsv = heal.earned_tsv;
                let before_blocked_routes = heal.blocked_route_count();
                let before_events = world.events().len();
                let (mut finished, callbacks) = heal.advance(
                    world, &mut command.command_poll, dt,
                )?;
                self.measurements.command_timer_callbacks += callbacks;
                let healed = heal.earned_tsv.saturating_sub(before_tsv);
                self.measurements.healing_tsv += healed as u64;
                self.measurements.healing_blocked_routes_released +=
                    heal.blocked_route_count() - before_blocked_routes;
                self.measurements.healing_actions += world.events()[before_events..]
                    .iter().filter(|event| matches!(
                        event, bees_sim::combat_world::CombatEvent::CapabilityHealed { .. }
                    )).count() as u64;
                if finished.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            finished = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = finished {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(mining) = command.mining.as_mut() {
                let before_mined = mining.mined_tsv;
                let (mut finished, polls) = mining.advance(
                    world, navigation, &mut command.command_poll, dt,
                )?;
                self.measurements.command_timer_callbacks += polls;
                let extracted = mining.mined_tsv.saturating_sub(before_mined);
                if extracted > 0 {
                    self.measurements.mining_extractions += 1;
                    self.measurements.minerals_mined += extracted as u64;
                    asteroid_depleted_by_command |=
                        finished == Some(CommandFinishCause::MiningAsteroidDestroyed);
                }
                if finished.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            finished = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = finished {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(swipe) = command.swipe.as_mut() {
                let mut completed = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let roster = roster.ok_or(GameCommandError::MissingCombatSnapshot)?;
                        completed = if swipe.is_finishing_maneuver() {
                            self.measurements.attack_maneuver_movement_polls += 1;
                            swipe.poll_maneuver(world, roster, owner)?
                        } else {
                            let snapshot = swipe_snapshot(
                                owner, swipe.enemy_owner(), world,
                                swipe.needs_target_candidates(),
                            )?;
                            swipe.poll_approach(
                                world, navigation, roster, random, owner,
                                &command.selection, snapshot,
                            )?
                        };
                        timer.finish_update(due);
                    }
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(in_and_out) = command.in_and_out.as_mut() {
                let mut completed = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let roster = roster.ok_or(GameCommandError::MissingCombatSnapshot)?;
                        completed = if in_and_out.is_finishing_maneuver() {
                            self.measurements.attack_maneuver_movement_polls += 1;
                            in_and_out.poll_maneuver(world, roster, owner)?
                        } else {
                            let snapshot = swipe_snapshot(
                                owner, in_and_out.enemy_owner(), world,
                                true,
                            )?;
                            in_and_out.poll_approach(
                                world, navigation, roster, random, owner,
                                &command.selection, snapshot,
                            )?
                        };
                        timer.finish_update(due);
                    }
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(aggressive) = command.aggressive.as_mut() {
                let mut completed = None;
                // When StartCoroutine begins during a timer callback the
                // first ship order executes before yielding on this frame.
                let mut due_snapshot = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let need_all = aggressive.needs_all_target_range();
                        self.measurements.aggressive_snapshot_requests += 1;
                        self.measurements.aggressive_all_target_snapshot_requests +=
                            u64::from(need_all);
                        let phase = if need_all {
                            NativeAggressiveSnapshotPhase::Hold
                        } else {
                            NativeAggressiveSnapshotPhase::Approach
                        };
                        let snapshot = aggressive_snapshot(
                            owner, aggressive.enemy_owner(), world, phase,
                        )?;
                        completed = aggressive.on_poll(
                            world, navigation, timer, owner, &snapshot,
                        )?;
                        timer.finish_update(due);
                        due_snapshot = Some(snapshot);
                    }
                }
                if completed.is_none() && aggressive.has_pending_coroutine() &&
                    (!world.uses_rendered_game_clock() || allow_rendered_coroutine)
                {
                    let roster = roster.ok_or(GameCommandError::MissingCombatSnapshot)?;
                    let snapshot = if aggressive.coroutine_needs_target() {
                        Some(match due_snapshot {
                            Some(snapshot) => snapshot,
                            None => {
                                self.measurements.aggressive_snapshot_requests += 1;
                                self.measurements.aggressive_pursuit_snapshot_requests += 1;
                                aggressive_snapshot(
                                    owner, aggressive.enemy_owner(), world,
                                    NativeAggressiveSnapshotPhase::Pursuit,
                                )?
                            }
                        })
                    } else {
                        None
                    };
                    completed = aggressive.resume_coroutine_one_ship(
                        world, roster, random, owner,
                        &command.selection, snapshot.as_ref(),
                    )?;
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(charge) = command.charge.as_mut() {
                let mut completed = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let need_retarget = charge.needs_retarget(world);
                        let mut snapshot = charge_snapshot(
                            owner, charge.enemy_owner(), world,
                            need_retarget,
                        )?;
                        self.measurements.charge_snapshot_requests += 1;
                        self.measurements.charge_eligible_barges_supplied +=
                            snapshot.eligible_barges.len() as u64;
                        self.measurements.charge_retarget_snapshots +=
                            u64::from(need_retarget);
                        snapshot.eligible_barges.sort_unstable();
                        snapshot.eligible_barges.dedup();
                        completed = charge.on_poll(
                            world, owner, &snapshot, &command.selection,
                            roster.ok_or(GameCommandError::MissingCombatSnapshot)?,
                            random,
                        )?;
                        timer.finish_update(due);
                    }
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(bombing) = command.bombing.as_mut() {
                let mut completed = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let need_retarget = bombing.needs_retarget(world);
                        let mut snapshot = bombing_snapshot(
                            owner, bombing.enemy_owner(), world,
                            need_retarget,
                        )?;
                        self.measurements.bombing_snapshot_requests += 1;
                        self.measurements.bombing_proximity_pairs +=
                            snapshot.nearby_targets.len() as u64;
                        if need_retarget {
                            self.measurements.bombing_retarget_snapshots += 1;
                            self.measurements.bombing_retarget_enemies_supplied +=
                                snapshot.retarget_enemies.len() as u64;
                            self.measurements.bombing_retarget_weapons_supplied +=
                                snapshot.retarget_weapons.len() as u64;
                        }
                        // The Level's proximity input is ephemeral. Sort
                        // its one-time per-callback projection in place,
                        // then check every barge in logarithmic time rather
                        // than scanning all other barges' contacts.
                        snapshot.nearby_targets.sort_unstable();
                        snapshot.nearby_targets.dedup();
                        completed = bombing.on_poll(
                            world, timer, owner, snapshot.enemy_owner,
                            snapshot.enemy_alive, snapshot.hivemind_controlled,
                            &command.selection, roster.ok_or(
                                GameCommandError::MissingCombatSnapshot,
                            )?, random,
                            &snapshot.retarget_enemies,
                            &snapshot.retarget_weapons,
                            |ship_id, target_id| Ok(snapshot.nearby_targets
                                .binary_search(&(ship_id, target_id)).is_ok()),
                        )?;
                        timer.finish_update(due);
                    }
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            if let Some(circle) = command.circle.as_mut() {
                let mut completed = None;
                if let Some(timer) = command.command_poll.as_mut() {
                    if let Some(due) = timer.begin_update(dt) {
                        self.measurements.command_timer_callbacks += 1;
                        let snapshot = circle_snapshot(
                            owner, circle.enemy_owner(), world,
                        )?;
                        completed = circle.on_poll(
                            world, navigation, timer, owner, snapshot,
                        )?;
                        // A 3s -> 0.25s timer reuse is generation-guarded.
                        timer.finish_update(due);
                    }
                }
                if completed.is_none() {
                    if let Some(timeout) = command.timeout.as_mut() {
                        if let Some(due) = timeout.begin_update(dt) {
                            self.measurements.timeout_callbacks += 1;
                            timeout.finish_update(due);
                            completed = Some(CommandFinishCause::Timeout);
                        }
                    }
                }
                if let Some(cause) = completed {
                    self.completed_scratch.push((owner, cause));
                }
                continue;
            }
            let mut finished_by_poll = false;
            // Unity registers the recurring command timer before its
            // timeout: on a shared due frame, command completion wins.
            if let Some(timer) = command.command_poll.as_mut() {
                if let Some(due) = timer.begin_update(dt) {
                    self.measurements.command_timer_callbacks += 1;
                    if let Some(follow) = command.following.as_ref() {
                        let target = lookup_friendly(friendlies, follow.target)?;
                        if let Some(friend) = target.filter(|candidate|
                            candidate.is_alive && candidate.side == follow.side
                        ) {
                            if let Some(slot) = follow.guard_slot {
                                // Guard.Timer follows the protected squad's
                                // live bounds center plus the guarding squad's
                                // *current* width or height and 4 units.
                                let own = lookup_friendly(friendlies, owner)?
                                    .filter(|entry| entry.is_alive &&
                                        entry.side == follow.side)
                                    .ok_or(GameCommandError::InvalidFriendlies)?;
                                let mut point = friend.position;
                                match slot {
                                    0 => point.y += own.height + GUARD_PADDING,
                                    1 => point.x -= own.width + GUARD_PADDING,
                                    2 => point.x += own.width + GUARD_PADDING,
                                    3 => point.y -= own.height + GUARD_PADDING,
                                    _ => return Err(GameCommandError::InvalidFriendlies),
                                }
                                issue_squad_tracked_move(
                                    world, navigation, &follow.members,
                                    point, follow.formation,
                                )?;
                                if (point - own.position).length_squared() <
                                    GUARD_SPEED_MATCH_DISTANCE_SQUARED {
                                    // Squad.SetSquadSpeed is clamped per ship
                                    // to immutable Ship.Speed by CombatWorld.
                                    set_squad_game_speed(
                                        world, &follow.members,
                                        friend.slowest_ship_speed,
                                    )?;
                                    self.pending_squad_speeds.insert(owner, friend.slowest_ship_speed);
                                    self.measurements.guard_speed_changes += 1;
                                }
                            } else {
                                issue_squad_tracked_move(
                                    world, navigation, &follow.members,
                                    friend.position, follow.formation,
                                )?;
                            }
                        } else {
                            let cause = if follow.guard_slot.is_some() {
                                CommandFinishCause::GuardTargetGone
                            } else {
                                CommandFinishCause::FriendlyGone
                            };
                            self.completed_scratch.push((owner, cause));
                            finished_by_poll = true;
                        }
                    } else {
                        let arrived = match command.selection.local_command {
                            LocalCommandKind::Retreat => CommandFinishCause::ReachedRetreatDestination,
                            LocalCommandKind::MoveToPoint => CommandFinishCause::ReachedSpecifiedDestination,
                            _ => CommandFinishCause::ReachedRandomDestination,
                        };
                        if let Some(cause) = point_move_completion(
                            world, command.member_ids.iter().copied(),
                            command.movement_route_unavailable, arrived,
                        ) {
                            if let Some(route) = command.patrol.as_mut() {
                                // Rotate before moving, matching Unity Patrol.
                                // A blocked leg still advances the route.
                                let next = (route.current + 1) % route.corners.len();
                                issue_squad_move(
                                    world, navigation, &route.members,
                                    route.corners[next], route.formation,
                                )?;
                                route.current = next;
                            } else {
                                self.completed_scratch.push((owner, cause));
                                finished_by_poll = true;
                            }
                        }
                    }
                    timer.finish_update(due);
                }
            }
            if !finished_by_poll {
                if let Some(timeout) = command.timeout.as_mut() {
                    if let Some(due) = timeout.begin_update(dt) {
                        self.measurements.timeout_callbacks += 1;
                        timeout.finish_update(due);
                        let cause = match command.selection.local_command {
                            LocalCommandKind::Retreat => CommandFinishCause::AlreadySafe,
                            LocalCommandKind::Guard => CommandFinishCause::GuardFinished,
                            _ => CommandFinishCause::Timeout,
                        };
                        self.completed_scratch.push((owner, cause));
                    }
                }
            }
        }
        if asteroid_depleted_by_command {
            // A later callback can deplete an asteroid after an enrolled
            // squad has already been advanced. Settle that squad in this
            // tick's outbox as well, without re-running its timer.
            let already_finished = self.completed_scratch.len();
            for (&owner, command) in &self.active {
                let enrolled = command.mining.as_ref().and_then(MiningRun::enrolled_target);
                if enrolled.is_some_and(|id| world.mining_asteroid_position(id).is_none()) &&
                    self.completed_scratch[..already_finished]
                        .binary_search_by_key(&owner, |&(owner, _)| owner).is_err() {
                    self.completed_scratch.push((owner, CommandFinishCause::MiningAsteroidDestroyed));
                }
            }
            self.completed_scratch.sort_unstable_by_key(|&(owner, _)| owner);
        }
        for (owner, cause) in self.completed_scratch.drain(..) {
            self.measurements.movement_routes_unavailable +=
                u64::from(cause == CommandFinishCause::MovementRouteUnavailable);
            // Source Guard.SetFinalize must release its speed override,
            // regardless of whether it ended normally or its target died.
            if let Some(guard) = self.active.get(&owner)
                .and_then(|active| active.following.as_ref())
                .filter(|follow| follow.guard_slot.is_some()) {
                if let Some(speed) = restore_guard_speed(world, guard)? {
                    self.pending_squad_speeds.insert(owner, speed);
                    self.measurements.guard_speed_changes += 1;
                }
            }
            // A navigation cleanup failure must not orphan the original
            // command OutcomeIds. Keep it active until all fallible
            // scripted Charge cleanup has succeeded.
            if let Some(charge) = self.active.get(&owner)
                .and_then(|active| active.charge.as_ref()) {
                charge.release_all(world)?;
            }
            if let Some(mut active) = self.active.remove(&owner) {
                self.measurements.active_following -=
                    usize::from(active.following.is_some());
                self.measurements.active_full_retreat -=
                    usize::from(active.full_retreat.is_some());
                if let Some(heal) = active.heal.as_mut() {
                    heal.release_all(world);
                }
                if let Some(bombing) = active.bombing.as_ref() {
                    bombing.release_all(world);
                }
                if let Some(receipt) = finish_command(
                    world, &mut self.deferred_warp_settlements, owner, active, cause, None,
                ) {
                    finished.push(receipt);
                } else {
                    self.measurements.completed += 1;
                }
            }
        }
        self.measurements.completed += finished.len() as u64;
        Ok(())
    }

    pub(crate) fn has_pending_aggressive_coroutine(&self) -> bool {
        self.active.values().any(|command|
            command.aggressive.as_ref().is_some_and(AggressiveRun::has_pending_coroutine)
        )
    }

    pub(crate) fn unsettled_command_count(&self) -> usize {
        self.active.len() + self.deferred_warp_settlements.len()
    }

    /// A failed world cannot safely run more callbacks or claim its TSV.
    /// Drain every origin without touching partially updated physics.
    pub(crate) fn take_failed_commands(
        &mut self,
    ) -> impl Iterator<Item = (SquadLifetime, NativeCommandSelection)> {
        let active = std::mem::take(&mut self.active);
        self.pending_squad_speeds.clear();
        let deferred = std::mem::take(&mut self.deferred_warp_settlements);
        self.measurements.aborted += (active.len() + deferred.len()) as u64;
        self.measurements.active_following = 0;
        self.measurements.active_full_retreat = 0;
        active.into_iter().map(|(owner, command)| (owner, command.selection))
            .chain(deferred.into_iter().map(|entry|
                (entry.finished.owner, entry.finished.selection)))
    }

    /// Unity command finalization queues a fresh HiveMind request when the
    /// squad is still eligible; that request scheduling belongs to the
    /// caller, because it is bound to the live authenticated WebSocket.
    pub fn retire_squad(
        &mut self,
        world: &mut CombatWorld,
        owner: SquadLifetime,
    ) -> Result<Option<FinishedNativeCommand>, GameCommandError> {
        self.finish_squad(world, owner, CommandFinishCause::SquadRetired)
    }

    pub fn supersede_for_local_command(
        &mut self, world: &mut CombatWorld, owner: SquadLifetime,
    ) -> Result<Option<FinishedNativeCommand>, GameCommandError> {
        self.finish_squad(world, owner, CommandFinishCause::Superseded)
    }

    fn finish_squad(
        &mut self, world: &mut CombatWorld, owner: SquadLifetime,
        cause: CommandFinishCause,
    ) -> Result<Option<FinishedNativeCommand>, GameCommandError> {
        // On squad death, missing/dead members are skipped, exactly as
        // Unity Guard.SetFinalize does not reset a dead squad's speed.
        if let Some(guard) = self.active.get(&owner)
            .and_then(|active| active.following.as_ref())
            .filter(|follow| follow.guard_slot.is_some()) {
            if let Some(speed) = restore_guard_speed(world, guard)? {
                self.pending_squad_speeds.insert(owner, speed);
                self.measurements.guard_speed_changes += 1;
            }
        }
        if let Some(charge) = self.active.get(&owner)
            .and_then(|active| active.charge.as_ref()) {
            charge.release_all(world)?;
        }
        let removed = self.active.remove(&owner);
        let had_command = removed.is_some();
        let retired = removed.and_then(|mut active| {
            self.measurements.active_following -=
                usize::from(active.following.is_some());
            self.measurements.active_full_retreat -=
                usize::from(active.full_retreat.is_some());
            if let Some(heal) = active.heal.as_mut() {
                heal.release_all(world);
            }
            if let Some(bombing) = active.bombing.as_ref() {
                bombing.release_all(world);
            }
            finish_command(world, &mut self.deferred_warp_settlements, owner, active, cause, None)
        });
        if cause == CommandFinishCause::Superseded {
            self.measurements.superseded += u64::from(had_command);
        } else {
            self.measurements.retired += u64::from(had_command);
        }
        Ok(retired)
    }
}

fn point_move_completion(
    world: &CombatWorld, members: impl IntoIterator<Item = i64>,
    order_rejected: bool, arrived: CommandFinishCause,
) -> Option<CommandFinishCause> {
    if order_rejected { return Some(CommandFinishCause::MovementRouteUnavailable); }
    let mut unavailable = false;
    for id in members {
        if world.ship_has_pending_game_destination(id) { return None; }
        unavailable |= world.ship_game_route_unavailable(id);
    }
    Some(if unavailable { CommandFinishCause::MovementRouteUnavailable } else { arrived })
}

fn finish_command(
    world: &mut CombatWorld, deferred: &mut Vec<DeferredWarpSettlement>, owner: SquadLifetime,
    active: ActiveNativeCommand, cause: CommandFinishCause, next_retreat: Option<&FullRetreatRun>,
) -> Option<FinishedNativeCommand> {
    let finished = FinishedNativeCommand {
        targeting: active.targeting,
        targeting_targeted_enemy: active.targeting_eligible(),
        owner, selection: active.selection, cause,
        shooting_targeted_enemy: active.preferred_weapon_enemy.is_some(),
        capability_command_tsv: active.mining.as_ref().map(|run| run.mined_tsv)
            .or_else(|| active.heal.as_ref().map(|run| run.earned_tsv))
            .or_else(|| active.full_retreat.as_ref().map(|run| run.earned_tsv)),
    };
    if let Some(retreat) = active.full_retreat {
        let ships = retreat.release_travellers(world, next_retreat);
        if !ships.is_empty() {
            deferred.push(DeferredWarpSettlement { finished, gate_id: retreat.gate_id(), ships });
            return None;
        }
    }
    Some(finished)
}

/// Unity Guard.SetFinalize resets surviving members to Squad.MaxSpeed,
/// which is the highest *authored* Speed among the current live members.
fn restore_guard_speed(
    world: &mut CombatWorld,
    guard: &FollowingFriendly,
) -> Result<Option<f32>, GameCommandError> {
    let mut live = Vec::new();
    let mut fastest = 0.0_f32;
    for &member in &guard.members {
        let alive = world.ship(member.ship_id)
            .is_some_and(|ship| !ship.vitals.is_dead());
        let body = world.ship_body(member.ship_id);
        if alive {
            if let Some(body) = body.filter(|body| body.active) {
                if !body.motion.base_speed.is_finite() ||
                    body.motion.base_speed < 0.0 {
                    return Err(GameCommandError::InvalidSquad);
                }
                fastest = fastest.max(body.motion.base_speed);
                live.push(member);
            }
        }
    }
    if live.is_empty() {
        return Ok(None);
    }
    set_squad_game_speed(world, &live, fastest)?;
    Ok(Some(fastest))
}

/// A missing or duplicated current squad must not be treated as a new
/// squad with the same numeric ID. All accesses use exact lifecycle owners.
fn lookup_friendly(
    friendlies: &[NativeFriendlySquad],
    owner: SquadLifetime,
) -> Result<Option<NativeFriendlySquad>, GameCommandError> {
    let mut matches = friendlies.iter()
        .filter(|candidate| candidate.owner == owner);
    let result = matches.next().copied();
    if matches.next().is_some() ||
        result.is_some_and(|candidate| !candidate.valid()) {
        return Err(GameCommandError::InvalidFriendlies);
    }
    Ok(result)
}

/// Utilities.RandomCoordinate(Level, Squad.GetPosition(), range, minimum):
/// up to 35 attempts; a final out-of-bounds sample is returned as-is and
/// Squad.Move will apply Level.ForceBounds. Random draws deliberately use
/// the world-local RandomStream instead of an unrelated global RNG.
/// This preserves gameplay sampling distribution and sequence ownership,
/// but does not claim bit-exact System.Random state compatibility.
fn choose_random_coordinate(
    random: &mut RandomStream,
    position: Vec2,
    bounds: Aabb,
    max_distance: f32,
    min_distance: f32,
) -> Vec2 {
    let mut location = Vec2::ZERO;
    for _ in 0..RANDOM_POSITION_ATTEMPTS {
        let x = position.x +
            (random.unity_float(max_distance) + min_distance) *
                next_sign(random);
        let y = position.y +
            (random.unity_float(max_distance) + min_distance) *
                next_sign(random);
        location = Vec2::new(x, y);
        if location != Vec2::ZERO &&
            x > bounds.min.x && x < bounds.max.x &&
            y > bounds.min.y && y < bounds.max.y {
            break;
        }
    }
    location
}

fn next_sign(random: &mut RandomStream) -> f32 {
    if random.unity_next(2) > 0 { 1.0 } else { -1.0 }
}

fn next_unit(random: &mut RandomStream) -> f32 {
    random.unity_float(1.0)
}

/// Rebase one command's surviving member offsets from the same source
/// sprite-extent geometry used by the Level, preserving original member
/// iteration order, mobility and authored Pathfinder clearance. This
/// only executes when squad membership changes, not each fixed step.
fn refresh_command_formation_members(
    members: &mut Vec<SquadFormationMember>,
    source_offsets: &[SquadMemberOffset],
) {
    members.retain_mut(|member| {
        let Some(source) = source_offsets.iter().find(|entry|
            entry.ship_id == member.ship_id,
        ) else { return false };
        member.offset_from_center = source.offset;
        true
    });
}
