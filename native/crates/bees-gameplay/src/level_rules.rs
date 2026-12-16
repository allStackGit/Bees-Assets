//! One fixed-step implementation for both native graphical and headless
//! Levels: policy decisions -> canonical CombatWorld -> squad/HiveMind
//! lifecycle -> episode reward/terminal processing. No other combat rules
//! or training-only physics are reimplemented here.
//!
//! Simulation<NativeLevelState<...>, NativeLevelRules> owns the world's
//! episode revision, seeded RNG, aggregate measurements and failure state.
//! The caller must reset completed episodes before asking for a new step.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;

use bees_hivemind::session::SquadLifetime;
use bees_sim::combat_world::{
    CombatEvent, CombatWorld, CombatWorldError, CombatWorldRecoveryOwnersCheckpoint,
    CombatRecoveryView, CombatWorldRecoveryPrepared,
    NativeAutomaticWeaponContext, NativeAutomaticWeaponInputs,
};
use bees_sim::combat_perception_bridge::CombatPerceptionError;
use bees_sim::vision::{HiveMindObserver, VisionFirstSighting, VisionError};
use bees_sim::rl_discovery::DiscoveryKind as RewardDiscoveryKind;
use bees_sim::geometry::Vec2;
use bees_sim::ship_assets::ShipAssetCatalog;
use bees_sim::navigation_runtime::NavigationRuntime;
use bees_sim::navigation::NavigationError;
use bees_sim::physics::CollisionMatrix;
use bees_sim::policy::Decision;
use bees_sim::rl_shaping::DamageRewardMetadata;
use bees_sim::simulation::{GameRules, World, WorldCheckpoint, WorldOwnersRestoreError, RandomStream};
use bees_sim::telemetry::StepCounts;

use crate::campaign_dialogue::{CampaignDialogueCheckpoint, CampaignDialogueRestoreError};
use crate::commands::{
    GameCommandError, NativeAggressiveCommandSnapshot, NativeAggressiveSnapshotPhase,
    NativeCircleCommandSnapshot, NativeBombingTimerSnapshot,
    NativeChargeTimerSnapshot,
    NativeFriendlySquad, NativeSwipeCommandSnapshot,
};
use crate::level_events::{
    NativeLevelEventError, NativeLevelEventProcessor,
    NativeLevelEventRecoveryOwnersCheckpoint, NativeLevelEventRecoveryError,
    NativeLevelEventRecoveryPrepared,
};
use crate::player_inputs::NativePlayerAuthority;
use crate::squads::{
    NativeSquadEntry, NativeSquadRoster, SquadRosterChange, SquadRosterError,
};
use crate::squad_geometry::{
    live_squad_bounds_from_catalog, live_squad_geometry_from_catalog,
    SquadMemberOffset,
};
use crate::level_inputs::collect_live_friendlies_from_catalog;

/// The native game Level's authoritative FleetShip metadata. This is NOT
/// computed from collider size or estimated from training observations.
pub trait NativeLevelRewardMetadata {
    fn damage_metadata(&self, ship_id: i64) -> Option<DamageRewardMetadata>;
    fn current_mined_tsv(&self, ship_id: i64) -> Option<i32>;

    /// Optional authored override selected by the policy's model slot.
    /// Levels without mixed clocks keep the configured Level period.
    fn decision_period_for_agent(&self, _ship_id: i64) -> Option<NonZeroU32> {
        None
    }

    /// Install source values for the actual fixed obstacles generated at setup.
    fn register_generated_static_discovery(&mut self, _values: &[(i64, i32)]) {}

    /// Add the exact native mining yield to the saved
    /// FleetShip.MineralsMinedThisLevel and return its new absolute value.
    /// This must equal CombatWorld's already-applied provisional total:
    /// divergent external mining changes require explicit pre-step sync,
    /// not an invisible post-damage adjustment to Ship.Tsv.
    /// No default implementation: a Level without persisted fleet state
    /// must not silently acknowledge an action and lose mined resources.
    fn credit_mined_minerals(&mut self, ship_id: i64, amount: i32) -> Option<i32>;

    /// Only post-reward death finalization clears the saved FleetShip's
    /// per-Level mining credit. The event consumer must first observe the
    /// pre-death value for economic rewards and WarpGate attribution.
    /// Existing nonpersistent training metadata can safely ignore this.
    fn retire_mined_credit_on_death(&mut self, _ship_id: i64) {}

    /// Observe the physical event buffer once after the authoritative
    /// episode/reward consumer, without imposing per-frame ship scans on
    /// training workloads. Implementations without persistent careers
    /// can omit this optional observer.
    fn observe_fleet_combat_tick(&mut self, _world: &CombatWorld) {}

    /// Native campaign source controls and reinforcement ownership react
    /// to the same committed cue, not a second scripted tutorial clock.
    fn observe_campaign_cue(
        &mut self, _cue: crate::campaign_dialogue::CampaignCue,
    ) {}

    /// Apply durable story-owned permission changes from the same live roster.
    fn sync_campaign_player_permissions(
        &mut self, _dialogue: &crate::campaign_dialogue::CampaignDialogue,
        _roster: &crate::squads::NativeSquadRoster,
    ) {}

    fn stage_pluto_finale(
        &mut self, _world: &CombatWorld, _roster: &crate::squads::NativeSquadRoster, _bee_side: i32,
    ) {}

    /// Read-only scoreboard supplied by the source Level, with its
    /// authorized player side. Non-campaign training need not store one.
    fn campaign_score_snapshot(&self) -> Option<(i32, i64)> { None }

    /// Original campaign Codex rights. Presentation-only; never a model
    /// observation or a second physical discovery system.
    fn campaign_codex_classes(
        &self,
    ) -> Option<(i32, &[bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])> { None }

    /// Original GameState match counters: ships lost, returned, and
    /// kills credited to the player. A None value is not a zero count.
    fn player_match_counts(&self) -> Option<(u64, u64, u64)> { None }

    /// Second real player faction, only for dual-controller matches.
    fn opponent_score_snapshot(&self) -> Option<(i32, i64)> { None }
    fn opponent_match_counts(&self) -> Option<(u64, u64, u64)> { None }
    fn player_loss_types(&self) -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]> { None }
    fn opponent_loss_types(&self) -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]> { None }
    fn player_minerals_mined(&self) -> Option<u64> { None }
    fn campaign_mining_capacity(&self) -> Option<u64> { None }
    fn opponent_minerals_mined(&self) -> Option<u64> { None }

    /// A death-triggered Fire Barge explosion can credit the original
    /// external killer for damage to its allies. Persistent FleetShip
    /// accounting uses the event processor's existing death-time owner.
    fn observe_fire_barge_chain_damage(&mut self, _killer_ship_id: i64, _tsv_loss: i32) {}

    /// Install source-owned fleet/perception/vision for real physical
    /// Scout Beacons and Queen YellowJackets before vision and rewards.
    /// A Level without a spawn adapter must not acknowledge missing data.
    fn register_scout_beacons(
        &mut self, _world: &CombatWorld, events: &[CombatEvent],
    ) -> Result<(), CombatPerceptionError> {
        if events.iter().any(|event| matches!(event,
            CombatEvent::ScoutBeaconDropped { .. } |
            CombatEvent::QueenMinionSpawned { .. })) {
            return Err(CombatPerceptionError::InvalidAuthoredMetadata);
        }
        Ok(())
    }

    /// Bind newly spawned Queen YellowJackets into the SAME native policy
    /// roster, model route and MA-POCA group as other ships. Native game
    /// Levels have no group and therefore require no policy enrollment.
    /// This runs after physical/perception spawn and before inference can
    /// observe another episode tick.
    fn register_spawned_policy_ships(
        &mut self, _world: &mut CombatWorld,
        _events: &mut NativeLevelEventProcessor, _tick: u64,
    ) -> Result<(), CombatPerceptionError> { Ok(()) }

    /// Collect real registered/enabled HiveMindVision observers. A full
    /// rendered Level may instead forward source OnTriggerEnter callbacks;
    /// only Levels with an authoritative observer adapter enable the
    /// native collider sweep. Reuse caller-owned output across steps.
    fn collect_hivemind_observers(
        &self, _world: &CombatWorld, output: &mut Vec<HiveMindObserver>,
    ) -> Result<(), CombatPerceptionError> {
        output.clear();
        Ok(())
    }

    /// Use the real *source* discovery denominator/category for a verified
    /// first-sighting identity. Physics never guesses health-based reward
    /// TSV from geometry or from the current model's visible slots.
    fn verified_discovery_reward(
        &self, _world: &CombatWorld, _sighting: VisionFirstSighting,
    ) -> Result<(RewardDiscoveryKind, i32), CombatPerceptionError> {
        Err(CombatPerceptionError::InvalidAuthoredMetadata)
    }

    /// After every successful canonical physics/reward tick, advance any
    /// world-owned observation memory (e.g. actual allied sight history).
    /// No inference-only clock may drift independently of world progress.
    fn update_observation_memory(
        &mut self, _world: &CombatWorld, _episode_progress: f32,
    ) -> Result<(), CombatPerceptionError> {
        Ok(())
    }
}

/// One authentic Unity OnTriggerEnter2D ship contact with the currently
/// selected enemy. Ordered contact callbacks, not a radius approximation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeBomberContact {
    pub bomber_id: i64,
    pub contacted_target_id: i64,
}

/// Instantaneous active source squad stances. These are sampled only
/// when the host reports status, never in the hot physics loop. Older
/// snapshots can have CeaseFire unknown at squad level even if per-ship
/// IsCeaseFire was imported; the known count makes that explicit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct NativePlayerControlGauges {
    pub active_player_squads: usize,
    pub matched_speed_squads: usize,
    pub chase_enabled_squads: usize,
    pub locked_on_squads: usize,
    pub cease_fire_known_squads: usize,
    pub cease_fire_enabled_squads: usize,
}

impl NativePlayerControlGauges {
    pub fn merge(&mut self, other: Self) {
        self.active_player_squads += other.active_player_squads;
        self.matched_speed_squads += other.matched_speed_squads;
        self.chase_enabled_squads += other.chase_enabled_squads;
        self.locked_on_squads += other.locked_on_squads;
        self.cease_fire_known_squads += other.cease_fire_known_squads;
        self.cease_fire_enabled_squads += other.cease_fire_enabled_squads;
    }
}

/// Deferred authored squads not yet admitted to the canonical CombatWorld.
/// Queue sizes are derived at status sampling; aggregate fast-path counters
/// measure avoided scans without per-tick logs, a duplicate roster or a
/// second reinforcement scheduler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeReinforcementRouteMeasurements {
    pub examined: u64,
    pub rerouted: u64,
    pub inside_fallbacks: u64,
    #[serde(default)]
    pub source_lane_fallbacks: u64,
}

impl NativeReinforcementRouteMeasurements {
    fn merge(&mut self, other: Self) {
        self.examined += other.examined;
        self.rerouted += other.rerouted;
        self.inside_fallbacks += other.inside_fallbacks;
        self.source_lane_fallbacks += other.source_lane_fallbacks;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct NativeReinforcementGauges {
    pub pending_waves: usize,
    pub pending_squads: usize,
    pub pending_ships: usize,
    /// These are subsets of pending_waves, not additional waves.
    pub timed_waves: usize,
    pub waiting_for_campaign_cue: usize,
    pub waiting_for_ship_death: usize,
    pub waiting_for_ship_damage: usize,
    /// Source map exit or real WarpGate delivery on a named ship.
    pub waiting_for_ship_exit: usize,
    /// Authored physical objective deaths (not ship elimination).
    pub waiting_for_map_object_destruction: usize,
    pub waiting_for_mining_asteroid_depletion: usize,
    /// Fixed ticks where cached source wakeups avoided inspecting any wave.
    pub idle_ticks_skipped: u64,
    /// Fixed ticks where a scheduled time or real source event merited a scan.
    pub wakeup_scans: u64,
    /// Obstacle-bearing Titania II deployment route checks this episode.
    pub routes: NativeReinforcementRouteMeasurements,
}

impl NativeReinforcementGauges {
    pub fn merge(&mut self, other: Self) {
        self.pending_waves += other.pending_waves;
        self.pending_squads += other.pending_squads;
        self.pending_ships += other.pending_ships;
        self.timed_waves += other.timed_waves;
        self.waiting_for_campaign_cue += other.waiting_for_campaign_cue;
        self.waiting_for_ship_death += other.waiting_for_ship_death;
        self.waiting_for_ship_damage += other.waiting_for_ship_damage;
        self.waiting_for_ship_exit += other.waiting_for_ship_exit;
        self.waiting_for_map_object_destruction += other.waiting_for_map_object_destruction;
        self.waiting_for_mining_asteroid_depletion += other.waiting_for_mining_asteroid_depletion;
        self.idle_ticks_skipped += other.idle_ticks_skipped;
        self.wakeup_scans += other.wakeup_scans;
        self.routes.merge(other.routes);
    }
}

/// Current episode's actual source Squad.CheckChase work. These counters
/// are incremented only at the one-second source timer boundary, not on
/// every fixed physics or inference step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativePlayerChaseMeasurements {
    pub timer_callbacks: u64,
    pub eligible_squads: u64,
    pub visible_targets: u64,
    pub sight_pairs_checked: u64,
    pub commands_started: u64,
}

impl NativePlayerChaseMeasurements {
    pub fn merge(&mut self, other: Self) {
        self.timer_callbacks += other.timer_callbacks;
        self.eligible_squads += other.eligible_squads;
        self.visible_targets += other.visible_targets;
        self.sight_pairs_checked += other.sight_pairs_checked;
        self.commands_started += other.commands_started;
    }
}

/// Current episode's authored mission-queue work, never host-lifetime
/// cumulative rates. Gauges and counters share one Level-owned lifetime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeScriptedQueueMeasurements {
    pub active_queues: usize,
    pub pending_orders: usize,
    /// Exclusive queue categories sampled from real roster and World time.
    pub waiting_for_campaign_cue: usize,
    pub waiting_for_ship_death: usize,
    #[serde(default)]
    pub waiting_for_ship_damage: usize,
    #[serde(default)]
    pub waiting_for_ship_exit: usize,
    #[serde(default)]
    pub waiting_for_map_object_destruction: usize,
    #[serde(default)]
    pub waiting_for_mining_asteroid_depletion: usize,
    pub waiting_for_deployment: usize,
    #[serde(default)]
    pub waiting_for_target_deployment: usize,
    pub waiting_for_start_time: usize,
    pub waiting_for_arrival: usize,
    /// Already running a native command from this authored queue.
    pub executing_queues: usize,
    /// Owned by a source trigger but with no running scripted command.
    pub ready_queues: usize,
    pub commands_started: u64,
    pub orders_skipped_target_gone: u64,
    /// Exact number of source-roster scans used by native nearest-enemy AI.
    pub nearest_enemy_resolutions: u64,
    /// Live opposing squads actually considered during those scans.
    pub nearest_enemy_candidates_scanned: u64,
    /// Squad-center geometry calculations reused across same-tick nearest orders.
    pub nearest_enemy_centers_sampled: u64,
    /// Real source targeting, defense and extraction decisions issued
    /// against live combat identities (rather than planned attempts).
    #[serde(default)]
    pub target_nearest_commands_started: u64,
    #[serde(default)]
    pub retreat_nearest_commands_started: u64,
    #[serde(default)]
    pub full_retreat_nearest_commands_started: u64,
    /// Real mining command placements that selected a live asteroid.
    pub mining_nearest_commands_started: u64,
    /// Real healing commands that reserved a same-side Beehive.
    pub healing_available_commands_started: u64,
    /// Live special-weapon commands issued to a real enemy lifetime.
    pub bombing_nearest_commands_started: u64,
    /// New source Queen squads enrolled in ordinary scripted combat.
    /// Human, HiveMind and policy-controlled minions are excluded.
    pub queen_minion_scripted_queues_created: u64,
    pub charge_nearest_commands_started: u64,
    /// Source Circle/Swipe/InAndOut maneuvers against a real living squad.
    pub circle_nearest_commands_started: u64,
    pub swipe_nearest_commands_started: u64,
    pub in_and_out_nearest_commands_started: u64,
    /// Real source scouting commands, including Beacon-capable scouts.
    pub scouting_commands_started: u64,
    /// Exact physical turret point-fire commands aimed at a real objective.
    pub bombard_map_object_commands_started: u64,
    /// Resource-starved dynamic orders deferred for one source second.
    pub dynamic_order_retries: u64,
    /// Authenticated source command had no current actionable target.
    pub orders_skipped_unavailable: u64,
    #[serde(default)]
    pub entry_arrivals: u64,
    #[serde(default)]
    pub entry_routes_unavailable: u64,
    pub queues_completed: u64,
    pub queues_cancelled: u64,
    pub queues_repeated: u64,
}

impl NativeScriptedQueueMeasurements {
    pub fn merge(&mut self, other: Self) {
        self.active_queues += other.active_queues;
        self.pending_orders += other.pending_orders;
        self.waiting_for_campaign_cue += other.waiting_for_campaign_cue;
        self.waiting_for_ship_death += other.waiting_for_ship_death;
        self.waiting_for_ship_damage += other.waiting_for_ship_damage;
        self.waiting_for_ship_exit += other.waiting_for_ship_exit;
        self.waiting_for_map_object_destruction += other.waiting_for_map_object_destruction;
        self.waiting_for_mining_asteroid_depletion += other.waiting_for_mining_asteroid_depletion;
        self.waiting_for_deployment += other.waiting_for_deployment;
        self.waiting_for_target_deployment += other.waiting_for_target_deployment;
        self.waiting_for_start_time += other.waiting_for_start_time;
        self.waiting_for_arrival += other.waiting_for_arrival;
        self.executing_queues += other.executing_queues;
        self.ready_queues += other.ready_queues;
        self.commands_started += other.commands_started;
        self.orders_skipped_target_gone += other.orders_skipped_target_gone;
        self.nearest_enemy_resolutions += other.nearest_enemy_resolutions;
        self.nearest_enemy_candidates_scanned += other.nearest_enemy_candidates_scanned;
        self.nearest_enemy_centers_sampled += other.nearest_enemy_centers_sampled;
        self.target_nearest_commands_started += other.target_nearest_commands_started;
        self.retreat_nearest_commands_started += other.retreat_nearest_commands_started;
        self.full_retreat_nearest_commands_started += other.full_retreat_nearest_commands_started;
        self.mining_nearest_commands_started += other.mining_nearest_commands_started;
        self.healing_available_commands_started += other.healing_available_commands_started;
        self.bombing_nearest_commands_started += other.bombing_nearest_commands_started;
        self.queen_minion_scripted_queues_created += other.queen_minion_scripted_queues_created;
        self.charge_nearest_commands_started += other.charge_nearest_commands_started;
        self.circle_nearest_commands_started += other.circle_nearest_commands_started;
        self.swipe_nearest_commands_started += other.swipe_nearest_commands_started;
        self.in_and_out_nearest_commands_started += other.in_and_out_nearest_commands_started;
        self.scouting_commands_started += other.scouting_commands_started;
        self.bombard_map_object_commands_started += other.bombard_map_object_commands_started;
        self.dynamic_order_retries += other.dynamic_order_retries;
        self.orders_skipped_unavailable += other.orders_skipped_unavailable;
        self.entry_arrivals += other.entry_arrivals;
        self.entry_routes_unavailable += other.entry_routes_unavailable;
        self.queues_completed += other.queues_completed;
        self.queues_cancelled += other.queues_cancelled;
        self.queues_repeated += other.queues_repeated;
    }
}

/// Episode-local interactive navigation worker measurements. An unused
/// synchronous navigation path reports zero workers; the separate canonical
/// path completion count remains NativeLevelState.navigation_jobs_completed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeNavigationWorkerMeasurements {
    pub launched: u64,
    pub completed: u64,
    pub requeued: u64,
    #[serde(default)]
    pub stale_static_results_requeued: u64,
    #[serde(default)]
    pub pre_restore_results_discarded: u64,
    #[serde(default)]
    pub animated_static_overlap_launches: u64,
    #[serde(default)]
    pub redirected: u64,
    pub discarded: u64,
    pub clearance_refreshes: u64,
    pub waiting_for_static_rebuild_frames: u64,
    #[serde(default)]
    pub search_work: bees_sim::navigation_search::NavigationSearchWork,
    #[serde(default)]
    pub search_worker_nanos: u128,
    #[serde(default)]
    pub longest_search_nanos: u128,
    /// Current concurrent background searches across live Levels.
    pub busy_workers: usize,
}

impl NativeNavigationWorkerMeasurements {
    pub fn merge(&mut self, other: Self) {
        self.launched += other.launched;
        self.completed += other.completed;
        self.requeued += other.requeued;
        self.stale_static_results_requeued += other.stale_static_results_requeued;
        self.pre_restore_results_discarded += other.pre_restore_results_discarded;
        self.animated_static_overlap_launches += other.animated_static_overlap_launches;
        self.redirected += other.redirected;
        self.discarded += other.discarded;
        self.clearance_refreshes += other.clearance_refreshes;
        self.waiting_for_static_rebuild_frames += other.waiting_for_static_rebuild_frames;
        self.search_work.merge(other.search_work);
        self.search_worker_nanos = self.search_worker_nanos.saturating_add(other.search_worker_nanos);
        self.longest_search_nanos = self.longest_search_nanos.max(other.longest_search_nanos);
        self.busy_workers += other.busy_workers;
    }
}

/// Source-facing gameplay inputs for timed Hive Mind commands.
    /// Must be refreshed after the combat/roster step from live Level
    /// geometry, preserving Level.State.Squads order. Command activation
    /// and timer callbacks use this same authoritative view.
pub trait NativeLevelCommandContext: NativePlayerAuthority {
    /// Build the exact owned formation and live enemy view needed to
    /// continue a source Aggressive command during scene import. Generic
    /// training contexts reject this because they have no source setup
    /// metadata to supply these values.
    fn imported_aggressive_order(
        &self, _world: &CombatWorld, _roster: &NativeSquadRoster,
        _owner: SquadLifetime, _enemy: SquadLifetime,
    ) -> Result<crate::commands::NativeAggressiveImportOrder, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    fn imported_squad_order(
        &self, _world: &CombatWorld, _roster: &NativeSquadRoster,
        _owner: SquadLifetime,
    ) -> Result<crate::commands::NativeSquadImportOrder, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Stage the live squad settings for Ship.MoveToTargetCoordinates,
    /// which applies them after writing this tick's physical velocity.
    fn prepare_player_match_speeds(
        &self, _world: &mut CombatWorld, _roster: &NativeSquadRoster,
    ) {}

    /// SetSquadSpeed also updates the speed used while MatchSpeed is enabled.
    fn set_command_squad_speed(&mut self, _owner: SquadLifetime, _speed: f32) {}

    /// Authored Ship.MaxRange before the source's integer division by two.
    fn pursuit_weapon_range(&self, _ship_id: i64) -> Option<f32> { None }

    /// While a mission queue owns a SquadLifetime, its saved scripted
    /// commands have priority over requests made before it was armed.
    /// Returning false is the generic Level default; only an authored
    /// mission adapter can assert ownership.
    fn scripted_queue_owns(&self, _owner: SquadLifetime) -> bool { false }

    /// Unity Command.SetFinalize releases user squads' IsLockedOn state.
    /// Level command completion is the one authoritative event source.
    fn player_command_finished(&mut self, _owner: SquadLifetime) {}

    /// Retire per-squad source controls at the authoritative Squad.Kill
    /// event, not by polling the roster each fixed step. Other metadata
    /// (damage/fleet history) survives as required for reward settlement.
    fn player_squad_retired(&mut self, _owner: SquadLifetime) {}

    /// Scout.CreateMinionSquad inherits its parent's chosen shooting and
    /// stance state but explicitly disables direct input after AddShip.
    /// The physical Beacon and exact minion lifetime are already created
    /// by CombatWorld + NativeSquadRoster; only source metadata is added.
    fn player_scout_minion_created(
        &mut self, _world: &mut CombatWorld,
        _mother: SquadLifetime, _child: SquadLifetime, _beacon_id: i64,
    ) -> Result<(), GameCommandError> { Ok(()) }

    /// Queen.CreateMinionSquad copies the source shooting/stance choices,
    /// then each YellowJacket joins that live wave's formation. New squads
    /// follow ordinary player authority; unlike Scout Beacons they can
    /// accept user commands on their side.
    fn player_queen_minion_created(
        &mut self, _world: &mut CombatWorld,
        _mother: SquadLifetime, _child: SquadLifetime, _queen_id: i64,
        _minion_id: i64, _minion_index: u8,
    ) -> Result<(), GameCommandError> { Ok(()) }

    fn player_queen_minion_added(
        &mut self, _world: &mut CombatWorld,
        _child: SquadLifetime, _queen_id: i64,
        _minion_id: i64, _minion_index: u8,
    ) -> Result<(), GameCommandError> { Ok(()) }

    /// The original Squad.CheckChase runs a 1-second source timer.
    /// Only a Level with actual source sight, movement and weapon inputs
    /// may trigger it. The game and headless learner use this same phase
    /// and the canonical command director; other adapters do no work.
    /// Returns how many live command replacements were attempted, including
    /// replacements that finalized an old order but could not install a new one.
    fn advance_player_chase(
        &mut self, _world: &mut CombatWorld,
        _events: &mut NativeLevelEventProcessor,
        _random: &mut bees_sim::simulation::RandomStream,
        _completed_tick: u64, _dt_seconds: f32,
    ) -> Result<u64, NativeLevelEventError> { Ok(0) }

    /// The source Squad.RunCommandQueue lifecycle is advanced after
    /// canonical command finalization and before the next fixed step.
    /// Gameplay, headless rollout and presentation use the same commands.
    fn advance_scripted_commands(
        &mut self, _world: &mut CombatWorld,
        _events: &mut NativeLevelEventProcessor,
        _random: &mut bees_sim::simulation::RandomStream,
        _completed_tick: u64,
        _withdrawing_pluto_scout: Option<(i64, bool)>,
    ) -> Result<u64, NativeLevelEventError> { Ok(0) }

    fn scripted_queue_measurements(
        &self, _tick: u64, _events: &NativeLevelEventProcessor,
    ) -> NativeScriptedQueueMeasurements {
        NativeScriptedQueueMeasurements::default()
    }

    fn player_chase_measurements(&self) -> NativePlayerChaseMeasurements {
        NativePlayerChaseMeasurements::default()
    }
    fn player_control_gauges(&self, _roster: &NativeSquadRoster) -> NativePlayerControlGauges {
        NativePlayerControlGauges::default()
    }

    fn reinforcement_gauges(&self) -> NativeReinforcementGauges {
        NativeReinforcementGauges::default()
    }

    /// Next authored admission boundary on this Level's single fixed-step
    /// clock. The frontend may show it, but must never execute the wave.
    fn next_reinforcement_tick(&self) -> Option<u64> { None }
    fn pending_reinforcement_waves(&self) -> usize { 0 }

    /// Admit scheduled source squads at the completed fixed-tick boundary.
    fn deploy_reinforcements(
        &mut self, _world: &mut CombatWorld, _events: &mut NativeLevelEventProcessor, _tick: u64,
    ) -> Result<(), NativeLevelStepError> { Ok(()) }

    /// Legacy saves represented this script action as a Hold plus latched
    /// manual turret aim. Supply its authored target during host recovery.
    fn restored_scripted_bombardments(&self, _visit: &mut dyn FnMut(SquadLifetime, i64)) {}

    /// Current source squad strategy and native command identity. A Level with
    /// authored automatic weapons must provide these genuine values.
    fn automatic_weapon_inputs(&self, _ship_id: i64, _roster: &NativeSquadRoster,
        _commands: &crate::commands::NativeSquadCommandDirector,
    ) -> Result<Option<NativeAutomaticWeaponInputs>, CombatWorldError> { Ok(None) }

    /// Deliver source-order, real OnTriggerEnter2D contacts for active
    /// Striker and Yellow Jacket BombingRuns. Called only when a live,
    /// ready contact bomber has an active target, after the physics fixed
    /// step and before combat-event reconciliation. Do not scan every ship
    /// if no new contacts occurred. Without the authentic trigger adapter
    /// contact-bomber commands fail instead of silently never delivering.
    fn collect_bomber_contacts(
        &mut self, _combat: &CombatWorld, _roster: &NativeSquadRoster,
        _output: &mut Vec<NativeBomberContact>,
    ) -> Result<(), GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Build one current source-order friendly snapshot from the SAME
    /// native roster, physical world and immutable sprite catalog. The
    /// Level caller clears this reused output buffer before every due
    /// timer; this default also clears it for direct external callers.
    /// A rendered Level may override when its actual scene values differ.
    fn collect_live_friendlies(
        &mut self,
        combat: &CombatWorld,
        roster: &NativeSquadRoster,
        commands: &crate::commands::NativeSquadCommandDirector,
        output: &mut Vec<NativeFriendlySquad>,
    ) -> Result<(), GameCommandError> {
        let catalog = self.ship_asset_catalog()
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        collect_live_friendlies_from_catalog(
            combat, roster, catalog, roster.source_order(),
            |owner| Ok(commands.current_kind_and_guarded_target(owner)), output,
        )
    }

    /// Exact Unity CircleSquad.Timer values from the current Level and
    /// Ship.IsShipWithinRange weapon-validity checks. Called only when a
    /// CircleSquad poll fires. Implementers must inspect true live weapons
    /// and squad membership; no geometric or fabricated fallback exists.
    /// The default fails closed for Levels without this command adapter.
    fn circle_command_snapshot(
        &self, _world: &mut CombatWorld, _roster: &NativeSquadRoster, _owner: SquadLifetime,
        _enemy_owner: SquadLifetime,
    ) -> Result<NativeCircleCommandSnapshot, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Unity SwipeSquad.Timer and InAndOutTimer both require the original
    /// enemy lifetime, live squad bounds and weapon validity, and the same
    /// GetShips-ordered target metadata during approach. Called only at
    /// due Right/Left Swipe or InAndOut command callbacks. When
    /// need_target_candidates is false, the Level need not allocate or
    /// gather the candidate list; current enemy lifetime/range remains
    /// authoritative regardless.
    fn swipe_command_snapshot(
        &self, _world: &mut CombatWorld, _roster: &NativeSquadRoster, _owner: SquadLifetime,
        _enemy_owner: SquadLifetime, _need_target_candidates: bool,
    ) -> Result<NativeSwipeCommandSnapshot, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Unity Aggressive.Timer checks a stronger all-targets-in-range
    /// predicate and enemy defenselessness after three in-range polls.
    /// The same adapter supplies fresh GetShips-ordered targeting metadata
    /// while the one-ship-per-frame coroutine is in flight, even when the
    /// 3s/0.25s command timer itself is not due. Missing authored weapon
    /// and ship composition data fails closed.
    fn aggressive_command_snapshot(
        &self, _world: &mut CombatWorld, _roster: &NativeSquadRoster, _owner: SquadLifetime,
        _enemy_owner: SquadLifetime, _phase: NativeAggressiveSnapshotPhase,
    ) -> Result<NativeAggressiveCommandSnapshot, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// The owning Level's original ProximityCollider.NearbyEnemyShips
    /// membership for current BombingRun target pairs. Called ONLY on
    /// a BombingRun timer callback. When need_retarget is true, also
    /// supply real current GetShips-ordered enemy metadata and live Bomb
    /// weapons for replacement target selection. There is no fabricated
    /// collider-center proximity or stale activation-time weapon power.
    fn bombing_command_snapshot(
        &self, _world: &CombatWorld, _roster: &NativeSquadRoster, _owner: SquadLifetime,
        _enemy_owner: SquadLifetime, _need_retarget: bool,
    ) -> Result<NativeBombingTimerSnapshot, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Unity Charge.HasTargetsWithinChargingRange requires the selected
    /// Bomb target, actual rotation, unobstructed sight, and Charge
    /// weapon ShipsWithinRange membership. The Level supplies this exact
    /// predicate and optionally the live lost-target data.
    fn charge_command_snapshot(
        &self, _world: &CombatWorld, _roster: &NativeSquadRoster, _owner: SquadLifetime,
        _enemy_owner: SquadLifetime, _need_retarget: bool,
    ) -> Result<NativeChargeTimerSnapshot, GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Original Uranus I Bumblebee discovery checks real player weapon
    /// RangeCollider membership and source-authored Scout proximity.
    /// No generic range estimate is substituted for missing source sight.
    fn uranus_offensive_bumblebee_discovered(
        &self, _world: &CombatWorld, _player_side: i32, _bumblebee_id: i64,
    ) -> bool { false }

    fn pluto_scout_moved_from_start(
        &self, _world: &CombatWorld, _scout_id: i64, _side: i32,
    ) -> bool { false }

    /// Source Pluto I temporarily expands the first Scout's proximity
    /// collider to 60 units. Only the genuine source Honeybee crossing
    /// that physical collider may trigger its first story encounter.
    fn pluto_anomaly_honeybee_spotted(
        &self, _world: &CombatWorld, _scout_id: i64, _honeybee_id: i64,
    ) -> bool { false }

    /// Share the same immutable ship catalog used to spawn native
    /// collision bodies; it also contains Unity's complete sprite-size
    /// table. The Level never needs a duplicate ship-ID -> size registry.
    /// A Level without authentic assets must fail closed for Scouting.
    fn ship_asset_catalog(&self) -> Option<&ShipAssetCatalog> {
        None
    }

    /// Unity Ship.Kill removes a member and immediately calls
    /// Squad.SetOffsets for the surviving squad, before its next movement
    /// command. Update the Level's single stored Ship.OffsetFromCenter
    /// values and refresh composition-dependent command bans. The source
    /// offsets have already been calculated from the one physical world
    /// and its authored sprite catalog; there is no second game roster.
    /// Without this Level-owned update, a later command would silently
    /// apply formation offsets from before the casualty.
    fn update_survivor_formation(
        &mut self, _owner: SquadLifetime,
        _offsets: &[SquadMemberOffset],
    ) -> Result<(), GameCommandError> {
        Err(GameCommandError::MissingCombatSnapshot)
    }

    /// Unity Squad.GetPosition on demand for Scouting's movement timer.
    /// The native roster supplies current member IDs, CombatWorld supplies
    /// positions and the real Unity ship catalog supplies sprite extents.
    fn scouting_command_center(
        &self, world: &CombatWorld, owner: SquadLifetime,
        squad: &NativeSquadEntry,
    ) -> Result<Vec2, GameCommandError> {
        if squad.owner != owner {
            return Err(GameCommandError::InvalidSquad);
        }
        let catalog = self.ship_asset_catalog()
            .ok_or(GameCommandError::MissingScoutingContext)?;
        live_squad_bounds_from_catalog(world, squad, catalog)
            .map(|geometry| geometry.center)
            .map_err(GameCommandError::SquadGeometry)
    }

    fn navigation(&self) -> &NavigationRuntime;
    fn navigation_mut(&mut self) -> &mut NavigationRuntime;

    /// Optional Level-owned interactive path workers; regular synchronous
    /// game/training adapters do not manufacture background worker gauges.
    fn navigation_worker_measurements(&self) -> NativeNavigationWorkerMeasurements {
        NativeNavigationWorkerMeasurements::default()
    }

    /// Exact Level.ActivateCollisionAsteroids, independent of asteroid count.
    fn collision_asteroids_enabled(&self) -> bool;

    /// Shared fixed-step navigation pump. Refresh actual geometry only when
    /// work is queued, then consume lifecycle-checked results before movement.
    /// Rebuilding static clearance here also covers destroyed/edited obstacles
    /// without maintaining another mutable entity registry or a stale cache.
    fn advance_navigation(&mut self, combat: &mut CombatWorld)
        -> Result<u64, CombatWorldError>
    {
        if !combat.has_waiting_path_jobs() { return Ok(0); }
        let asteroids = self.collision_asteroids_enabled();
        // Most empty training arenas have no StaticObstacle at all.
        // Keep re-rasterizing when any static geometry is present because
        // it may move or be destroyed, but do not rebuild the full grid on
        // every queued path request while the world stays static-empty.
        let navigation = self.navigation_mut();
        let refresh_static = combat.static_navigation_needs_refresh(navigation);
        combat.refresh_world_navigation(navigation, refresh_static, asteroids)?;
        let mut jobs = 0;
        while combat.solve_next_world_navigation_job(navigation)?.is_some() {
            jobs += 1;
        }
        Ok(jobs)
    }

    /// Source fixed-tick navigation boundary. Deterministic training uses
    /// the synchronous default above; an interactive Level may instead
    /// service its persistent pathfinding workers and apply only completed,
    /// lifecycle-checked paths on the owning simulation thread.
    fn advance_navigation_for_tick(
        &mut self, combat: &mut CombatWorld, _completed_tick: u64,
    ) -> Result<u64, CombatWorldError> {
        self.advance_navigation(combat)
    }

    /// Once the single CombatWorld exists, initialize this Level's real
    /// static navigation clearance from its actual active colliders.
    /// Rich game adapters may have their own fully authored navigation
    /// lifecycle; policy-only scenes use the same canonical rasterizer.
    fn initialize_navigation_from_world(
        &mut self, _combat: &CombatWorld,
    ) -> Result<(), NavigationError> {
        Ok(())
    }
}

/// Unity Agent.FixedUpdate requests a decision after each controller's
/// own DecisionPeriod successful fixed steps, not every simulation tick.
/// One clock is enough: the owning World tick plus each ship's bind tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeDecisionCadenceMeasurements {
    /// Fixed-step synchronization requests, including unchanged rosters.
    pub sync_calls: u64,
    /// Requests that needed to reconcile controller membership.
    pub roster_reconciliations: u64,
    /// Actual physical controller admissions, not one per observation.
    #[serde(default)]
    pub controller_bindings: u64,
    /// A new controller instance replacing one on the same living ship.
    #[serde(default)]
    pub controller_rebindings: u64,
    /// Controllers removed from the due-action roster on death/unbind.
    #[serde(default)]
    pub controller_retirements: u64,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyBindingClock {
    tick: u64,
    revision: u64,
}

/// Fixed-tick decision continuity independent of sampled policy actions.
 /// The due-phase map is a derived index and is rebuilt, not persisted.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeDecisionCadenceCheckpoint {
    schema_version: u32,
    period: NonZeroU32,
    /// Optional per-controller DecisionRequester periods. Older checkpoints
    /// omit this field and continue using the level-wide default.
    #[serde(default)]
    agent_periods: BTreeMap<i64, NonZeroU32>,
    bound_at_tick: BTreeMap<i64, PolicyBindingClock>,
    observed_roster_revision: Option<u64>,
    measurements: NativeDecisionCadenceMeasurements,
}

pub struct NativeDecisionCadence {
    period: NonZeroU32,
    agent_periods: BTreeMap<i64, NonZeroU32>,
    bound_at_tick: BTreeMap<i64, PolicyBindingClock>,
    /// Live controller IDs and their original binding ticks grouped by
    /// decision phase, in stable ship-ID order. Rebuilt only on roster
    /// changes; observation iteration visits only the due phase.
    due_by_phase: BTreeMap<(NonZeroU32, u64), Vec<(i64, u64)>>,
    active_periods: BTreeSet<NonZeroU32>,
    latest_binding_tick: u64,
    /// Reused exact-set validation for externally supplied policy decisions.
    /// A duplicate due agent must not conceal a missing different agent.
    validated_decision_ids: HashSet<i64>,
    observed_roster_revision: Option<u64>,
    measurements: NativeDecisionCadenceMeasurements,
}

impl NativeDecisionCadence {
    pub fn new(period: NonZeroU32) -> Self {
        Self {
            period,
            agent_periods: BTreeMap::new(),
            bound_at_tick: BTreeMap::new(),
            due_by_phase: BTreeMap::new(),
            active_periods: BTreeSet::new(),
            latest_binding_tick: 0,
            validated_decision_ids: HashSet::new(),
            observed_roster_revision: None,
            measurements: NativeDecisionCadenceMeasurements::default(),
        }
    }

    pub fn measurements(&self) -> NativeDecisionCadenceMeasurements {
        self.measurements
    }

    pub fn period_for_agent(&self, ship_id: i64) -> NonZeroU32 {
        self.agent_periods.get(&ship_id).copied().unwrap_or(self.period)
    }

    /// Persist exactly the live controller's original binding clocks.
    /// Recomputable due-phase groups never become a second source of truth.
    pub fn checkpoint(&self) -> NativeDecisionCadenceCheckpoint {
        NativeDecisionCadenceCheckpoint {
            schema_version: 1,
            period: self.period,
            agent_periods: self.agent_periods.clone(),
            bound_at_tick: self.bound_at_tick.clone(),
            observed_roster_revision: self.observed_roster_revision,
            measurements: self.measurements,
        }
    }

    /// Restore without moving the decision clock to the restart time.
    /// An unsynchronized roster revision remains unsynchronized; the first
    /// normal fixed-tick synchronization performs the ordinary reconciliation.
    pub fn restore_checkpoint(
        &mut self,
        checkpoint: NativeDecisionCadenceCheckpoint,
        combat: &CombatWorld,
        completed_ticks: u64,
    ) -> Result<(), &'static str> {
        self.restore_checkpoint_for_roster(
            checkpoint, combat.policy_roster_revision(),
            combat.bound_policy_agent_bindings(), completed_ticks,
        )
    }

    /// Preflight against the staged combat policy roster. The source
    /// controller generation is an authoritative identity, not a new
    /// restart-time binding or a reconstructed training-only clock.
    pub fn restore_checkpoint_for_roster(
        &mut self,
        checkpoint: NativeDecisionCadenceCheckpoint,
        policy_roster_revision: u64,
        live_bindings: impl IntoIterator<Item = (i64, u64)>,
        completed_ticks: u64,
    ) -> Result<(), &'static str> {
        if checkpoint.schema_version != 1 || checkpoint.period != self.period ||
            checkpoint.bound_at_tick.iter().any(|(&id, clock)|
                id <= 0 || clock.tick > completed_ticks) ||
            checkpoint.agent_periods.iter().any(|(&id, _)|
                id <= 0 || !checkpoint.bound_at_tick.contains_key(&id)) ||
            checkpoint.observed_roster_revision.is_some_and(|revision|
                revision > policy_roster_revision) {
            return Err("native policy decision cadence checkpoint disagrees with the Level clock");
        }
        if checkpoint.observed_roster_revision == Some(policy_roster_revision) {
            // When synchronization was already complete, the checkpoint
            // must identify precisely the bound controllers and revisions
            // of the recovered CombatWorld, not a different policy roster.
            let live = live_bindings.into_iter()
                .collect::<BTreeMap<_, _>>();
            if live.len() != checkpoint.bound_at_tick.len() ||
                live.iter().any(|(&id, &revision)|
                    checkpoint.bound_at_tick.get(&id)
                        .is_none_or(|clock| clock.revision != revision)) {
                return Err("native policy decision cadence owner mismatch");
            }
        }
        let mut due = BTreeMap::<(NonZeroU32, u64), Vec<(i64, u64)>>::new();
        let mut active_periods = BTreeSet::new();
        let mut latest = 0u64;
        for (&ship_id, clock) in &checkpoint.bound_at_tick {
            let period = checkpoint.agent_periods.get(&ship_id)
                .copied().unwrap_or(self.period);
            active_periods.insert(period);
            due.entry((period, clock.tick % u64::from(period.get())))
                .or_default().push((ship_id, clock.tick));
            latest = latest.max(clock.tick);
        }
        self.agent_periods = checkpoint.agent_periods;
        self.bound_at_tick = checkpoint.bound_at_tick;
        self.due_by_phase = due;
        self.active_periods = active_periods;
        self.latest_binding_tick = latest;
        self.validated_decision_ids.clear();
        self.observed_roster_revision = checkpoint.observed_roster_revision;
        self.measurements = checkpoint.measurements;
        Ok(())
    }

    /// Reconcile the single authoritative policy roster at a decision
    /// boundary. New controllers start at 0; retiring a ship removes its
    /// counter. No independent timer advances on failed simulation steps.
    pub fn synchronize(
        &mut self, combat: &CombatWorld, completed_ticks: u64,
    ) -> bool {
        self.measurements.sync_calls += 1;
        let revision = combat.policy_roster_revision();
        if self.observed_roster_revision == Some(revision) {
            return false;
        }
        // A stable controller roster changes no decision clock. Reconcile
        // only after authoritative bind/death transitions.
        let before = self.bound_at_tick.len();
        self.bound_at_tick.retain(|&id, _|
            combat.policy_frame(id).is_some(),
        );
        self.agent_periods.retain(|id, _| self.bound_at_tick.contains_key(id));
        self.measurements.controller_retirements +=
            (before - self.bound_at_tick.len()) as u64;
        for (ship_id, bind_revision) in combat.bound_policy_agent_bindings() {
            if let Some(clock) = self.bound_at_tick.get_mut(&ship_id) {
                // A policy controller replaced on a living hull starts its
                // own source DecisionRequester period at the bind tick.
                if clock.revision != bind_revision {
                    clock.tick = completed_ticks;
                    clock.revision = bind_revision;
                    self.measurements.controller_rebindings += 1;
                }
            } else {
                self.bound_at_tick.insert(ship_id, PolicyBindingClock {
                    tick: completed_ticks,
                    revision: bind_revision,
                });
                self.measurements.controller_bindings += 1;
            }
        }
        // For any future tick beyond the newest binding, the strict
        // next_tick > bound_at condition is automatically satisfied.
        // Equal modulo-period phases are therefore exactly the due group.
        self.due_by_phase.clear();
        self.active_periods.clear();
        self.latest_binding_tick = 0;
        for (&ship_id, &clock) in &self.bound_at_tick {
            let period = self.agent_periods.get(&ship_id)
                .copied().unwrap_or(self.period);
            self.active_periods.insert(period);
            self.due_by_phase.entry((period, clock.tick % u64::from(period.get())))
                .or_default().push((ship_id, clock.tick));
            self.latest_binding_tick = self.latest_binding_tick.max(clock.tick);
        }
        self.observed_roster_revision = Some(revision);
        self.measurements.roster_reconciliations += 1;
        true
    }

    fn due_from_binding(&self, bound_at: u64, next_tick: u64) -> bool {
        next_tick > bound_at
    }

    pub fn is_due(&self, ship_id: i64, next_tick: u64) -> bool {
        self.bound_at_tick.get(&ship_id).is_some_and(|clock| {
            let period = self.agent_periods.get(&ship_id)
                .copied().unwrap_or(self.period);
            self.due_from_binding(clock.tick, next_tick) &&
                (next_tick - clock.tick) % u64::from(period.get()) == 0
        })
    }

    /// Deterministic per-agent selection for the Level's v26 observation
    /// builder. Controllers are grouped by configured period, then ship ID;
    /// historical queries retain strict bind gating.
    pub fn due_agent_ids(&self, next_tick: u64) -> impl Iterator<Item=i64> + '_ {
        let fully_bound = next_tick > self.latest_binding_tick;
        self.active_periods.iter()
            .flat_map(move |period| self.due_by_phase.get(&(
                *period, next_tick % u64::from(period.get()),
            )).into_iter().flat_map(|members| members.iter()))
            .filter_map(move |&(id, bound_at)| {
                (fully_bound || self.due_from_binding(bound_at, next_tick))
                    .then_some(id)
            })
    }

    pub fn due_count(&self, next_tick: u64) -> usize {
        if next_tick > self.latest_binding_tick {
            return self.active_periods.iter().map(|period|
                self.due_by_phase.get(&(
                    *period, next_tick % u64::from(period.get()),
                )).map_or(0, Vec::len)
            ).sum();
        }
        self.due_agent_ids(next_tick).count()
    }

    /// Set the source DecisionRequester period for a live controller.
    /// The controller's binding tick is preserved; its first decision is
    /// due after exactly this many successful fixed steps.
    pub fn set_agent_period(&mut self, ship_id: i64, period: NonZeroU32) -> bool {
        if ship_id <= 0 || !self.bound_at_tick.contains_key(&ship_id) {
            return false;
        }
        self.set_agent_period_value(ship_id, period);
        self.rebuild_due_phases();
        true
    }

    /// Apply a roster-sized period change and rebuild the due-phase index
    /// once, rather than once per controller during mass binding.
    pub fn set_agent_periods(
        &mut self, periods: impl IntoIterator<Item = (i64, NonZeroU32)>,
    ) -> usize {
        let mut changed = 0;
        for (ship_id, period) in periods {
            if ship_id <= 0 || !self.bound_at_tick.contains_key(&ship_id) {
                continue;
            }
            changed += usize::from(self.set_agent_period_value(ship_id, period));
        }
        if changed > 0 {
            self.rebuild_due_phases();
        }
        changed
    }

    fn set_agent_period_value(&mut self, ship_id: i64, period: NonZeroU32) -> bool {
        if period == self.period {
            self.agent_periods.remove(&ship_id).is_some()
        } else if self.agent_periods.get(&ship_id) == Some(&period) {
            false
        } else {
            self.agent_periods.insert(ship_id, period);
            true
        }
    }

    fn rebuild_due_phases(&mut self) {
        self.due_by_phase.clear();
        self.active_periods.clear();
        self.latest_binding_tick = 0;
        for (&ship_id, &clock) in &self.bound_at_tick {
            let period = self.agent_periods.get(&ship_id)
                .copied().unwrap_or(self.period);
            self.active_periods.insert(period);
            self.due_by_phase.entry((period, clock.tick % u64::from(period.get())))
                .or_default().push((ship_id, clock.tick));
            self.latest_binding_tick = self.latest_binding_tick.max(clock.tick);
        }
    }

    /// Validate the exact due-controller set, not just the number of
    /// decisions and membership of each ID. Direct game clients and
    /// inference adapters both enter through LevelRules::step; accepting
    /// [A, A] instead of [A, B] silently skips B's source action. Reuse
    /// the membership table across physics ticks without requiring the
    /// supplied decisions to be ordered or allocating per frame.
    pub fn accepts_decisions(
        &mut self, next_tick: u64, decisions: &[Decision],
    ) -> bool {
        self.validated_decision_ids.clear();
        if decisions.len() != self.due_count(next_tick) {
            return false;
        }
        for decision in decisions {
            let Ok(id) = i64::try_from(decision.agent_id) else {
                return false;
            };
            if !self.is_due(id, next_tick) ||
                !self.validated_decision_ids.insert(id) {
                return false;
            }
        }
        true
    }
}

/// Actual Level-provided command input work. Counts remain cheap
/// even when timing samples are disabled for maximum training throughput.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandInputMeasurements {
    /// Successful, timer-gated live friendly squad snapshots.
    pub friendly_snapshots: u64,
    /// Number of friendly squad entries returned in those snapshots.
    pub friendly_entries_supplied: u64,
    /// Fixed steps that requested clearance for a due formation command.
    #[serde(default)]
    pub formation_clearance_refreshes: u64,
    /// Level-owned timer update callbacks and their consumed scaled time.
    #[serde(default)]
    pub level_timer_callbacks: u64,
    #[serde(default)]
    pub level_timer_elapsed_microseconds: u64,
    /// Rendered frames that had no due fixed step, so their Level timer
    /// delta waits for the next safe post-physics callback boundary.
    #[serde(default)]
    pub level_timer_deferred_frames: u64,
    /// Scaled timer time accumulated by those no-step rendered frames.
    #[serde(default)]
    pub level_timer_deferred_microseconds: u64,
    /// Autonomous collision-asteroid timer callbacks, including no-step frames.
    #[serde(default)]
    pub collision_asteroid_timer_callbacks: u64,
    #[serde(default)]
    pub collision_asteroid_timer_elapsed_microseconds: u64,
    /// Authored contact projections are requested only when an active
    /// BombingRun has a live, ready Striker or Yellow Jacket with a target.
    pub bomber_contact_snapshots: u64,
    pub bomber_contacts_supplied: u64,
    /// Held ship claims retired after death or a command authority change.
    #[serde(default)]
    pub held_fire_claims_retired: u64,
    #[serde(default)]
    pub point_fire_orders_retired: u64,
}

#[derive(Debug)]
pub enum NativeLevelVisionError {
    Source(CombatPerceptionError),
    Geometry(VisionError),
    Reward(NativeLevelEventError),
}

impl From<CombatPerceptionError> for NativeLevelVisionError {
    fn from(error: CombatPerceptionError) -> Self { Self::Source(error) }
}
impl From<VisionError> for NativeLevelVisionError {
    fn from(error: VisionError) -> Self { Self::Geometry(error) }
}
impl From<NativeLevelEventError> for NativeLevelVisionError {
    fn from(error: NativeLevelEventError) -> Self { Self::Reward(error) }
}

/// One shared fixed-step ownership bundle for authoritative combat,
/// source command/event/reward state, decision clocks, input gestures
/// and campaign dialogue. World RNG, authored metadata and model state
/// remain external to this Level's owned recovery bundle.
/// Source Stage.AsteroidMinimumSpawnRate / MaxSpawnRate after applying the
/// original LevelOptions.AsteroidOption modifier. The interval is sampled
/// once from the owning World RNG, just like Unity ScaledTimer.Reuse(...,
/// true), then repeats at the same rate until the Level ends.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCollisionAsteroidTimerSpec {
    pub minimum_seconds: f32,
    pub maximum_seconds: f32,
}

impl NativeCollisionAsteroidTimerSpec {
    pub fn valid(self) -> bool {
        self.minimum_seconds.is_finite() && self.minimum_seconds > 0.0 &&
        self.maximum_seconds.is_finite() &&
        self.maximum_seconds >= self.minimum_seconds &&
        self.maximum_seconds <= 3600.0
    }
}

/// One scalar Level timer, never another asteroid/physics registry.
/// Full asteroid lifetime, collider, pool and visual effects remain in the
/// canonical CombatWorld shared by game and neural training.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCollisionAsteroidTimer {
    spec: NativeCollisionAsteroidTimerSpec,
    interval_seconds: f32,
    elapsed_seconds: f32,
    pub spawned: u64,
}

impl NativeCollisionAsteroidTimer {
    fn new(spec: NativeCollisionAsteroidTimerSpec, random: &mut RandomStream)
        -> Option<Self>
    {
        if !spec.valid() { return None; }
        let width = spec.maximum_seconds - spec.minimum_seconds;
        let delay = if spec.minimum_seconds.fract() == 0.0 &&
            spec.maximum_seconds.fract() == 0.0
        {
            // Preserve the source System.Random integer draw, including its
            // zero-width draw, for ordinary Unity Stage cadence.
            let minimum = spec.minimum_seconds as u32;
            let width = width as u32;
            (minimum + random.unity_next(width.max(1))) as f32
        } else if width == 0.0 {
            // The RL bootstrap supplies an already selected fixed cadence;
            // it does not draw a second random interval.
            spec.minimum_seconds
        } else {
            spec.minimum_seconds + random.unity_float(width)
        };
        Some(Self {
            spec, interval_seconds: delay as f32,
            elapsed_seconds: 0.0, spawned: 0,
        })
    }
    fn checkpoint_valid(self, expected: Self) -> bool {
        self.spec == expected.spec &&
        self.interval_seconds == expected.interval_seconds &&
        self.interval_seconds.is_finite() && self.interval_seconds >= self.spec.minimum_seconds &&
        (self.interval_seconds < self.spec.maximum_seconds ||
            (self.spec.minimum_seconds == self.spec.maximum_seconds &&
             self.interval_seconds == self.spec.minimum_seconds)) &&
        // Unity's ScaledTimer.Update runs one callback per frame, not
        // a catch-up loop. A late tick may legitimately leave elapsed
        // above Length after subtracting only one interval.
        self.elapsed_seconds.is_finite() && self.elapsed_seconds >= 0.0
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLevelRecoveryOwnersCheckpoint {
    schema_version: u32,
    combat: CombatWorldRecoveryOwnersCheckpoint,
    decisions: NativeDecisionCadenceCheckpoint,
    events: NativeLevelEventRecoveryOwnersCheckpoint,
    campaign_dialogue: Option<CampaignDialogueCheckpoint>,
    held_fire_ships: HashMap<u64, Vec<i64>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    point_fire_ships: BTreeSet<i64>,
    command_input_measurements: NativeCommandInputMeasurements,
    navigation_jobs_completed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collision_asteroid_timer: Option<NativeCollisionAsteroidTimer>,
}

#[derive(Debug)]
pub enum NativeLevelRecoveryError {
    InvalidVersion,
    DecisionClock(&'static str),
    CampaignDialogue(CampaignDialogueRestoreError),
    Events(NativeLevelEventRecoveryError),
    HeldFire,
    PointFire,
    CollisionAsteroidTimer,
    Combat(CombatWorldError),
}

/// A single authoritative Level ownership projection with its owning
/// simulation clock and RNG position. Authored metadata callbacks and the
/// resident policy/network connection remain separate host-owned contracts.
pub type NativeLevelWorldRecoveryCheckpoint =
    WorldCheckpoint<NativeLevelRecoveryOwnersCheckpoint>;

pub fn checkpoint_native_level_world<M, A>(
    world: &World<NativeLevelState<M, A>>,
) -> NativeLevelWorldRecoveryCheckpoint {
    world.checkpoint_owner_state(world.state.recovery_owners_checkpoint())
}

/// Restore both fixed-step World ownership and all staged combat, command,
/// campaign and reward Level owners. Failed preparation changes neither
/// the authoritative game state nor its random/tick sequence.
pub fn restore_native_level_world<M, A>(
    world: &mut World<NativeLevelState<M, A>>,
    checkpoint: NativeLevelWorldRecoveryCheckpoint,
) -> Result<(), WorldOwnersRestoreError<NativeLevelRecoveryError>> {
    world.restore_owner_state(checkpoint, |state, owners, completed_ticks|
        state.restore_recovery_owners(owners, completed_ticks)
    )
}

/// Infallible staged Level transaction. Physical hulls, command
/// ownership, notification delivery, policy clocks and authored mission
/// dialogue have already passed preflight together.
pub struct NativeLevelRecoveryPrepared {
    combat: CombatWorldRecoveryPrepared,
    events: NativeLevelEventRecoveryPrepared,
    decisions: NativeDecisionCadence,
    dialogue: Option<crate::campaign_dialogue::CampaignDialogue>,
    held_fire_ships: HashMap<u64, Vec<i64>>,
    point_fire_ships: BTreeSet<i64>,
    command_input_measurements: NativeCommandInputMeasurements,
    navigation_jobs_completed: u64,
    collision_asteroid_timer: Option<NativeCollisionAsteroidTimer>,
}

impl NativeLevelRecoveryPrepared {
    /// The authentic staged physical owner is available to the source
    /// metadata preflight, before any state is committed.
    pub fn staged_combat(&self) -> &CombatWorldRecoveryPrepared {
        &self.combat
    }

    pub fn staged_roster(&self) -> &crate::squads::NativeSquadRoster {
        &self.events.roster
    }

    pub fn staged_dialogue(&self) -> Option<&crate::campaign_dialogue::CampaignDialogue> {
        self.dialogue.as_ref()
    }
}

pub struct NativeLevelState<M, A> {
    pub combat: CombatWorld,
    pub events: NativeLevelEventProcessor,
    pub metadata: M,
    /// Level-owned transient minion SquadLifetime allocation.
    /// Keeping it separate from immutable reward metadata permits safe
    /// borrowing of both providers during the one event-processing pass.
    pub allocate_minion: A,
    /// Individual agent clocks follow the active native policy registry.
    /// The source's default decision period is 5 physics steps.
    pub decisions: NativeDecisionCadence,
    /// Reused roster-change batch for per-controller cadence updates.
    decision_period_updates: Vec<(i64, NonZeroU32)>,
    pub campaign_dialogue: Option<crate::campaign_dialogue::CampaignDialogue>,
    /// Gesture-selected weapon groups belong to the authoritative Level.
    /// Controller 0 is local play; authenticated network controllers use
    /// their nonzero connection IDs. No remote peer owns separate physics.
    pub(crate) held_fire_ships: HashMap<u64, Vec<i64>>,
    /// Explicit point orders survive the window that issued them. Their
    /// current target is owned by the physical turret mounts.
    pub(crate) point_fire_ships: BTreeSet<i64>,
    /// Reused source Level.State.Squads snapshot; no per-frame allocation.
    command_friendlies: Vec<NativeFriendlySquad>,
    command_bomber_contacts: Vec<NativeBomberContact>,
    pursuit_targets: Vec<(i64, i64, f32)>,
    /// One source-validated observer roster and its exact new sightings
    /// per tick. Neither is a second learned cache or a model-side view.
    hivemind_observers: Vec<HiveMindObserver>,
    first_sightings: Vec<VisionFirstSighting>,
    /// Rare source-order survivor-formation updates after ship deaths.
    /// Both buffers are reused; quiet frames do no formation work.
    formation_changed_squads: Vec<SquadLifetime>,
    /// Scratch membership only; source-order changes stay in the Vec.
    /// Retain capacity when mass casualties occur across multiple ticks.
    formation_changed_seen: HashSet<SquadLifetime>,
    survivor_offsets: Vec<SquadMemberOffset>,
    pub(crate) command_input_measurements: NativeCommandInputMeasurements,
    navigation_jobs_completed: u64,
    collision_asteroid_timer: Option<NativeCollisionAsteroidTimer>,
    /// Transient client frame clock; never part of recovery state.
    rendered_frame_clock_active: bool,
    scheduled_frame_steps_remaining: u32,
    scheduled_frame_has_physics_steps: bool,
    scheduled_frame_current_delta_seconds: f32,
    scheduled_frame_elapsed_seconds: f32,
    scheduled_frame_fixed_elapsed_seconds: f32,
    /// Scaled no-step frame time already delivered to autonomous Level
    /// timers while remaining queued for command timers at the next tick.
    scheduled_frame_deferred_asteroid_seconds: f32,
    scheduled_frame_deferred_chase_seconds: f32,
    scheduled_frame_deferred_level_timer_seconds: f32,
    /// Reused sparse per-ship mining credit transaction. Events may contain
    /// multiple extractions for the same ship during one combat phase.
    mining_credit_totals: HashMap<i64, i32>,
    mining_credit_order: Vec<i64>,
    /// Reused IDs whose same-tick extraction/warp is followed by a death
    /// callback. Capacity follows the largest departure batch in this Level.
    safe_departure_ships: HashSet<i64>,
}

impl<M, A> NativeLevelState<M, A> {
    /// One fixed-tick snapshot of combat and source Level owners. The
    /// outer host must also commit World RNG, source metadata and model
    /// state at the same episode clock before execution can resume.
    fn apply_command_squad_speeds(&mut self)
    where M: NativeLevelCommandContext
    {
        for (owner, speed) in self.events.commands_mut().take_squad_speed_changes() {
            if self.events.roster().get(owner).is_some() {
                self.metadata.set_command_squad_speed(owner, speed);
            }
        }
    }

    pub fn recovery_owners_checkpoint(&self) -> NativeLevelRecoveryOwnersCheckpoint {
        NativeLevelRecoveryOwnersCheckpoint {
            schema_version: 4,
            combat: self.combat.recovery_owners_checkpoint(),
            decisions: self.decisions.checkpoint(),
            events: self.events.recovery_owners_checkpoint(),
            campaign_dialogue: self.campaign_dialogue.as_ref().map(|story| story.checkpoint()),
            held_fire_ships: self.held_fire_ships.clone(),
            point_fire_ships: self.point_fire_ships.clone(),
            command_input_measurements: self.command_input_measurements,
            navigation_jobs_completed: self.navigation_jobs_completed,
            collision_asteroid_timer: self.collision_asteroid_timer,
        }
    }

    /// Stage the combat world, policy clocks, campaign story and event
    /// ownership before changing the live Level. Commits are infallible
    /// and never replay commands, physical hits or delivered rewards.
    pub fn prepare_recovery_owners(
        &self,
        checkpoint: NativeLevelRecoveryOwnersCheckpoint,
        completed_ticks: u64,
    ) -> Result<NativeLevelRecoveryPrepared, NativeLevelRecoveryError> {
        if checkpoint.schema_version != 4 {
            return Err(NativeLevelRecoveryError::InvalidVersion);
        }
        if !match (checkpoint.collision_asteroid_timer, self.collision_asteroid_timer) {
            (None, None) => true,
            (Some(saved), Some(expected)) => saved.checkpoint_valid(expected) &&
                (saved.spawned == 0 || completed_ticks > 0),
            _ => false,
        } {
            return Err(NativeLevelRecoveryError::CollisionAsteroidTimer);
        }
        let dialogue = match (
            self.campaign_dialogue.as_ref(), checkpoint.campaign_dialogue,
        ) {
            (Some(source), Some(saved)) =>
                Some(source.prepare_restore(saved)
                    .map_err(NativeLevelRecoveryError::CampaignDialogue)?),
            (None, None) => None,
            _ => return Err(NativeLevelRecoveryError::CampaignDialogue(
                CampaignDialogueRestoreError::WrongStory,
            )),
        };
        // Stage physical, entity and gameplay owners before the Level
        // commits any of its independent event or decision owners.
        let staged_combat = self.combat.prepare_recovery_owners(checkpoint.combat)
            .map_err(NativeLevelRecoveryError::Combat)?;
        if checkpoint.held_fire_ships.values().flatten().any(|&id|
            id <= 0 || staged_combat.ship(id).is_none()
        ) {
            return Err(NativeLevelRecoveryError::HeldFire);
        }
        if checkpoint.point_fire_ships.iter().any(|&id|
            id <= 0 || staged_combat.ship(id).is_none() || !staged_combat.has_saved_point_fire(id)) ||
            checkpoint.held_fire_ships.values().flatten().any(|id| checkpoint.point_fire_ships.contains(id))
        {
            return Err(NativeLevelRecoveryError::PointFire);
        }
        let staged_events = self.events.prepare_recovery_owners(
            checkpoint.events, &staged_combat, completed_ticks,
        ).map_err(NativeLevelRecoveryError::Events)?;
        let mut decisions = NativeDecisionCadence::new(self.decisions.period);
        decisions.restore_checkpoint_for_roster(
            checkpoint.decisions,
            staged_combat.policy_roster_revision(),
            staged_combat.policy_bindings(),
            completed_ticks,
        ).map_err(NativeLevelRecoveryError::DecisionClock)?;
        Ok(NativeLevelRecoveryPrepared {
            combat: staged_combat,
            events: staged_events,
            decisions,
            dialogue,
            held_fire_ships: checkpoint.held_fire_ships,
            point_fire_ships: checkpoint.point_fire_ships,
            command_input_measurements: checkpoint.command_input_measurements,
            navigation_jobs_completed: checkpoint.navigation_jobs_completed,
            collision_asteroid_timer: checkpoint.collision_asteroid_timer,
        })
    }

    /// Install all fully checked owners at a single authoritative boundary.
    /// No callback, damage evaluation or network notification is replayed.
    pub fn commit_recovery_owners(
        &mut self, staged: NativeLevelRecoveryPrepared,
    ) {
        let NativeLevelRecoveryPrepared {
            combat: staged_combat, events: staged_events, decisions, dialogue,
            held_fire_ships, point_fire_ships, command_input_measurements,
            navigation_jobs_completed, collision_asteroid_timer,
        } = staged;
        self.combat.commit_recovery_owners(staged_combat);
        self.events.commit_recovery_owners(staged_events);
        self.decisions = decisions;
        self.held_fire_ships = held_fire_ships;
        self.point_fire_ships = point_fire_ships;
        self.campaign_dialogue = dialogue;
        self.command_input_measurements = command_input_measurements;
        self.navigation_jobs_completed = navigation_jobs_completed;
        self.collision_asteroid_timer = collision_asteroid_timer;
        self.rendered_frame_clock_active = false;
        self.scheduled_frame_steps_remaining = 0;
        self.scheduled_frame_elapsed_seconds = 0.0;
        self.scheduled_frame_fixed_elapsed_seconds = 0.0;
        // These are reused per-tick projections, never durable gameplay
        // owners. Rebuild them from the recovered authoritative world on
        // the next step rather than retaining stale pre-restore entries.
        self.command_friendlies.clear();
        self.command_bomber_contacts.clear();
        self.decision_period_updates.clear();
        self.hivemind_observers.clear();
        self.first_sightings.clear();
        self.formation_changed_squads.clear();
        self.formation_changed_seen.clear();
        self.survivor_offsets.clear();
        self.mining_credit_totals.clear();
        self.mining_credit_order.clear();
        self.safe_departure_ships.clear();
    }

    pub fn restore_recovery_owners(
        &mut self,
        checkpoint: NativeLevelRecoveryOwnersCheckpoint,
        completed_ticks: u64,
    ) -> Result<(), NativeLevelRecoveryError> {
        let staged = self.prepare_recovery_owners(checkpoint, completed_ticks)?;
        self.commit_recovery_owners(staged);
        Ok(())
    }

    pub fn restore_scripted_weapon_authority(&mut self)
    where M: NativeLevelCommandContext,
    {
        let commands = self.events.commands_mut();
        self.metadata.restored_scripted_bombardments(&mut |owner, target_id| {
            commands.restore_legacy_bombardment(owner, target_id);
        });
        // Legacy scripted aim shares the mount fields with manual fire.
        // Preserve only targets with a verified player gesture or order.
        let owned = self.held_fire_ships.values().flatten().copied()
            .chain(self.point_fire_ships.iter().copied()).collect::<HashSet<_>>();
        self.combat.clear_unowned_game_manual_fire(&owned);
    }

    /// Cumulative path jobs delivered in this episode, including genuine
    /// path-not-found completions. No histories or per-ship timers are stored.
    pub fn navigation_jobs_completed(&self) -> u64 {
        self.navigation_jobs_completed
    }

    /// Only callbacks actually completed in the shared physical World.
    /// The ordinary source full-asteroid pool separately measures reuse,
    /// profiles created, destination search draws, and active obstacles.
    pub fn collision_asteroid_timer_spawns(&self) -> u64 {
        self.collision_asteroid_timer.map_or(0, |timer| timer.spawned)
    }

    pub fn command_input_measurements(&self) -> NativeCommandInputMeasurements {
        self.command_input_measurements
    }

    pub fn point_fire_ships(&self) -> &BTreeSet<i64> { &self.point_fire_ships }

    pub fn new(
        combat: CombatWorld,
        events: NativeLevelEventProcessor,
        metadata: M,
        allocate_minion: A,
    ) -> Self {
        // Source RlOneVsOneTrainingOptions.DefaultDecisionPeriod = 5.
        Self::with_decision_period(
            combat, events, metadata, allocate_minion,
            NonZeroU32::new(5).expect("source decision period"),
        )
    }

    pub fn with_decision_period(
        combat: CombatWorld,
        events: NativeLevelEventProcessor,
        metadata: M,
        allocate_minion: A,
        period: NonZeroU32,
    ) -> Self {
        Self {
            combat, events, metadata, allocate_minion,
            decisions: NativeDecisionCadence::new(period),
            decision_period_updates: Vec::new(),
            campaign_dialogue: None,
            held_fire_ships: HashMap::new(),
            point_fire_ships: BTreeSet::new(),
            command_friendlies: Vec::new(),
            command_bomber_contacts: Vec::new(),
            pursuit_targets: Vec::new(),
            hivemind_observers: Vec::new(),
            first_sightings: Vec::new(),
            formation_changed_squads: Vec::new(),
            formation_changed_seen: HashSet::new(),
            survivor_offsets: Vec::new(),
            command_input_measurements: NativeCommandInputMeasurements::default(),
            navigation_jobs_completed: 0,
            collision_asteroid_timer: None,
            rendered_frame_clock_active: false,
            scheduled_frame_steps_remaining: 0,
            scheduled_frame_has_physics_steps: false,
            scheduled_frame_current_delta_seconds: 0.0,
            scheduled_frame_elapsed_seconds: 0.0,
            scheduled_frame_fixed_elapsed_seconds: 0.0,
            scheduled_frame_deferred_asteroid_seconds: 0.0,
            scheduled_frame_deferred_chase_seconds: 0.0,
            scheduled_frame_deferred_level_timer_seconds: 0.0,
            mining_credit_totals: HashMap::new(),
            mining_credit_order: Vec::new(),
            safe_departure_ships: HashSet::new(),
        }
    }

    /// Install an authored source Stage timer once, before its World starts.
    /// Sampling consumes the same per-world RNG stream as asteroid creation,
    /// weapons and neural policy gameplay, with no renderer-owned randomness.
    pub fn configure_collision_asteroid_timer(
        &mut self, spec: NativeCollisionAsteroidTimerSpec,
        random: &mut RandomStream,
    ) -> Result<(), &'static str> {
        if self.collision_asteroid_timer.is_some() {
            return Err("source asteroid timer has already been installed");
        }
        self.collision_asteroid_timer = Some(NativeCollisionAsteroidTimer::new(spec, random)
            .ok_or("invalid source Stage collision asteroid spawn interval")?);
        Ok(())
    }

    /// Group the next `fixed_steps` into one rendered Level.Update. Timed
    /// gameplay callbacks consume accumulated scaled frame time after the
    /// final physics tick; fixed-step time is the paused-step fallback.
    pub fn schedule_rendered_frame(&mut self, fixed_steps: u32) -> Result<(), &'static str> {
        if fixed_steps == 0 || self.scheduled_frame_steps_remaining != 0 {
            return Err("rendered frame requires a positive, non-overlapping fixed-step batch");
        }
        self.rendered_frame_clock_active = true;
        self.scheduled_frame_steps_remaining = fixed_steps;
        self.scheduled_frame_has_physics_steps = true;
        self.scheduled_frame_fixed_elapsed_seconds = 0.0;
        Ok(())
    }

    /// Keep scaled time for command callbacks that require a physics-owned
    /// boundary. Autonomous collision-asteroid timers still receive every
    /// no-step frame immediately, on the same shared World and RNG.
    pub fn accumulate_rendered_frame_time(
        &mut self, delta_seconds: f32, timer_callback_deferred: bool,
        random: &mut RandomStream,
    ) -> Result<bool, String> {
        if !delta_seconds.is_finite() || delta_seconds < 0.0 {
            return Err("rendered frame delta must be finite and nonnegative".to_owned());
        }
        if !self.events.completed() && !self.events.is_failed() &&
            self.combat.surrendered_side().is_none()
        {
            // Unity Turret.TargetingSequence is a recurring Level Update
            // timer, not a FixedUpdate timer. Queue its callback at this
            // rendered boundary; the physical fire transaction waits for
            // the next canonical CombatWorld step.
            self.combat.advance_rendered_game_weapon_timers(delta_seconds);
            self.combat.advance_rendered_combat_activity(delta_seconds);
            self.combat.advance_rendered_game_striker_reloads(delta_seconds);
            self.combat.advance_rendered_game_projectile_timers(delta_seconds);
            self.combat.advance_rendered_game_barge_timers(delta_seconds);
            self.combat.advance_rendered_game_movement_timers(delta_seconds);
            self.combat.advance_rendered_game_queen_timers(delta_seconds);
            self.combat.advance_rendered_game_warp_gate_animations(delta_seconds);
        }
        let accumulated = self.scheduled_frame_elapsed_seconds + delta_seconds;
        if !accumulated.is_finite() {
            return Err("rendered frame timer accumulation overflowed".to_owned());
        }
        self.rendered_frame_clock_active = true;
        self.scheduled_frame_current_delta_seconds = delta_seconds;
        self.scheduled_frame_elapsed_seconds = accumulated;
        let mut environment_changed = false;
        if timer_callback_deferred {
            if !self.events.completed() && !self.events.is_failed() {
                let collision_timer_active = self.collision_asteroid_timer.is_some();
                environment_changed |= self.advance_collision_asteroid_timer(delta_seconds, random)
                    .map_err(|error| format!("native no-step collision asteroid timer: {error:?}"))?;
                if collision_timer_active {
                    self.scheduled_frame_deferred_asteroid_seconds += delta_seconds;
                }
            }
            self.command_input_measurements.level_timer_deferred_frames =
                self.command_input_measurements.level_timer_deferred_frames.saturating_add(1);
            self.command_input_measurements.level_timer_deferred_microseconds =
                self.command_input_measurements.level_timer_deferred_microseconds
                    .saturating_add((f64::from(delta_seconds) * 1_000_000.0).round() as u64);
        }
        Ok(environment_changed)
    }

    pub fn finish_rendered_frame(
        &mut self, terminal: bool, completed_tick: u64,
        random: &mut RandomStream,
    ) -> Result<bool, String>
    where
        M: NativeLevelCommandContext + NativeLevelRewardMetadata,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    {
        let mut environment_changed = false;
        let resume_rendered_coroutine = self.scheduled_frame_has_physics_steps &&
            self.events.commands().has_pending_aggressive_coroutine();
        if !terminal && (!self.scheduled_frame_has_physics_steps || resume_rendered_coroutine) &&
            !self.events.is_failed()
        {
            let timer_dt = if self.scheduled_frame_has_physics_steps {
                0.0
            } else {
                self.scheduled_frame_current_delta_seconds
            };
            self.command_input_measurements.level_timer_callbacks =
                self.command_input_measurements.level_timer_callbacks.saturating_add(1);
            self.command_input_measurements.level_timer_elapsed_microseconds =
                self.command_input_measurements.level_timer_elapsed_microseconds
                    .saturating_add((f64::from(timer_dt) * 1_000_000.0).round() as u64);
            self.scheduled_frame_deferred_level_timer_seconds += timer_dt;

            if self.events.has_active_commands() && !self.events.completed() {
                if self.combat.uses_obstacle_navigation() &&
                    self.events.commands().needs_live_formation_clearance_on_update(timer_dt)
                {
                    let asteroids = self.metadata.collision_asteroids_enabled();
                    let navigation = self.metadata.navigation_mut();
                    let static_changed = self.combat.static_navigation_needs_refresh(navigation);
                    self.combat.refresh_world_navigation(navigation, static_changed, asteroids)
                        .map_err(|error| format!("native no-step command navigation: {error:?}"))?;
                    self.command_input_measurements.formation_clearance_refreshes += 1;
                }
                self.command_friendlies.clear();
                if self.events.needs_live_command_friendlies_on_update(timer_dt) {
                    self.metadata.collect_live_friendlies(
                        &self.combat, self.events.roster(), self.events.commands(),
                        &mut self.command_friendlies,
                    ).map_err(|error| format!("native no-step command friendlies: {error:?}"))?;
                    self.command_input_measurements.friendly_snapshots += 1;
                    self.command_input_measurements.friendly_entries_supplied +=
                        self.command_friendlies.len() as u64;
                }
                let previous_event_count = self.combat.events().len();
                let previous_finished_count = self.events.latest_finished_commands().len();
                let metadata = &self.metadata;
                self.events.advance_timed_commands_for_rendered_frame(
                    completed_tick, &mut self.combat, metadata.navigation(),
                    &self.command_friendlies, random, timer_dt,
                    |owner, enemy, combat, roster| metadata.circle_command_snapshot(combat, roster, owner, enemy),
                    |owner, enemy, combat, roster, need| metadata.swipe_command_snapshot(combat, roster, owner, enemy, need),
                    |owner, enemy, combat, roster, phase| metadata.aggressive_command_snapshot(combat, roster, owner, enemy, phase),
                    |owner, enemy, combat, roster, need| metadata.bombing_command_snapshot(combat, roster, owner, enemy, need),
                    |owner, enemy, combat, roster, need| metadata.charge_command_snapshot(combat, roster, owner, enemy, need),
                    |owner, combat, squad| metadata.scouting_command_center(combat, owner, squad),
                ).map_err(|error| format!("native no-step timed commands: {error:?}"))?;
                if self.combat.events().len() > previous_event_count {
                    self.metadata.register_scout_beacons(
                        &self.combat, &self.combat.events()[previous_event_count..],
                    ).map_err(|error| format!("native no-step scout beacon registration: {error:?}"))?;
                    self.credit_mining_since(previous_event_count)
                        .map_err(|error| format!("native no-step mining credit: {error:?}"))?;
                }
                let allocate_late_minion = &mut self.allocate_minion;
                self.events.publish_timed_command_events_for_rendered_frame(
                    completed_tick, &self.combat,
                    &self.combat.events()[previous_event_count..],
                    |mother, beacon| (*allocate_late_minion)(mother, beacon),
                ).map_err(|error| format!("native no-step timed command publication: {error:?}"))?;
                for finished in &self.events.latest_finished_commands()[previous_finished_count..] {
                    if !self.events.commands().has_active(finished.owner) {
                        self.metadata.player_command_finished(finished.owner);
                    }
                }
                if !self.events.completed() {
                    use crate::commands::{CommandFinishCause, NativeCommandOrigin, NativeLocalCommandSource};
                    use bees_hivemind::dispatch::LocalCommandKind;
                    let withdrawal_finished = self.campaign_dialogue.as_ref().and_then(|dialogue|
                        dialogue.withdrawing_pluto_scout().and_then(|scout| {
                            let owner = self.events.roster().owning_squad(scout)?;
                            self.events.latest_finished_commands()[previous_finished_count..]
                                .iter().find(|order| order.owner == owner &&
                                    order.selection.kind() == LocalCommandKind::MoveToPoint &&
                                    matches!(order.selection.origin(), NativeCommandOrigin::Local(identity)
                                        if identity.source == NativeLocalCommandSource::Scripted) &&
                                    matches!(order.cause,
                                        CommandFinishCause::ReachedSpecifiedDestination |
                                        CommandFinishCause::MovementRouteUnavailable |
                                        CommandFinishCause::Timeout))
                                .map(|order| (scout, order.cause))
                        }));
                    if let Some((scout, cause)) = withdrawal_finished {
                        let reached_exit = cause == CommandFinishCause::ReachedSpecifiedDestination &&
                            self.combat.ship_cleared_south_edge(scout);
                        if reached_exit {
                            if let Some(dialogue) = &mut self.campaign_dialogue {
                                dialogue.record_pluto_scout_arrival();
                            }
                        } else {
                            self.combat.stop_ship_game_movement(scout)
                                .map_err(|error| format!("native no-step Pluto scout stop: {error:?}"))?;
                            if let Some(dialogue) = &mut self.campaign_dialogue {
                                let cue = dialogue.begin_pluto_scout_report();
                                dialogue.set_cue(cue);
                                self.events.queue_campaign_dialogue(completed_tick, cue)
                                    .map_err(|error| format!("native no-step Pluto dialogue: {error:?}"))?;
                            }
                        }
                    }
                }
                if !self.events.completed() {
                    let withdrawing = self.campaign_dialogue.as_ref().and_then(|dialogue|
                        dialogue.withdrawing_pluto_scout().map(|scout|
                            (scout, dialogue.pluto_scout_alarm_active(completed_tick))));
                    self.metadata.advance_scripted_commands(
                        &mut self.combat, &mut self.events, random,
                        completed_tick, withdrawing,
                    ).map_err(|error| format!("native no-step scripted commands: {error:?}"))?;
                }
                environment_changed = true;
            }
            let chase_commands_attempted = self.metadata.advance_player_chase(
                &mut self.combat, &mut self.events, random,
                completed_tick, self.scheduled_frame_current_delta_seconds,
            ).map_err(|error| format!("native no-step player chase timer: {error:?}"))?;
            environment_changed |= chase_commands_attempted > 0;
            if environment_changed {
                self.apply_command_squad_speeds();
            }
            self.scheduled_frame_deferred_chase_seconds +=
                self.scheduled_frame_current_delta_seconds;
        }
        self.scheduled_frame_steps_remaining = 0;
        self.scheduled_frame_fixed_elapsed_seconds = 0.0;
        self.scheduled_frame_has_physics_steps = false;
        self.scheduled_frame_current_delta_seconds = 0.0;
        if terminal {
            self.rendered_frame_clock_active = false;
            self.scheduled_frame_elapsed_seconds = 0.0;
            self.scheduled_frame_deferred_asteroid_seconds = 0.0;
            self.scheduled_frame_deferred_chase_seconds = 0.0;
            self.scheduled_frame_deferred_level_timer_seconds = 0.0;
        }
        Ok(environment_changed)
    }

    fn advance_collision_asteroid_timer(
        &mut self, delta_seconds: f32, random: &mut RandomStream,
    ) -> Result<bool, CombatWorldError> {
        if self.collision_asteroid_timer.is_none() {
            return Ok(false);
        }
        self.command_input_measurements.collision_asteroid_timer_callbacks =
            self.command_input_measurements.collision_asteroid_timer_callbacks
                .saturating_add(1);
        self.command_input_measurements.collision_asteroid_timer_elapsed_microseconds =
            self.command_input_measurements.collision_asteroid_timer_elapsed_microseconds
                .saturating_add((f64::from(delta_seconds) * 1_000_000.0).round() as u64);
        let timer = self.collision_asteroid_timer.as_mut()
            .expect("timer presence checked above");
        timer.elapsed_seconds += delta_seconds;
        // Source ScaledTimer.Update uses a strict threshold and invokes a
        // recurring action at most once per rendered frame.
        if timer.elapsed_seconds > timer.interval_seconds {
            self.combat.spawn_next_full_collision_asteroid(random)?;
            timer.elapsed_seconds -= timer.interval_seconds;
            timer.spawned = timer.spawned.saturating_add(1);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn configure_campaign_dialogue(
        &mut self, spec: crate::campaign_dialogue::CampaignDialogueSpec,
    ) -> Result<(), NativeLevelEventError> {
        let dialogue = crate::campaign_dialogue::CampaignDialogue::new(spec);
        self.events.queue_campaign_dialogue(0, dialogue.current().1)?;
        self.campaign_dialogue = Some(dialogue);
        Ok(())
    }
}

impl<M: NativeLevelRewardMetadata, A> NativeLevelState<M, A> {
    /// The sole physical sighting -> faction discovery -> reward path for
    /// worlds whose Level metadata provides real HiveMind observers.
    /// At startup tick=0; during a fixed step this is its completed tick
    /// BEFORE episode termination. Both cases preserve source ordering,
    /// and duplicate observers never award second discovery reward.
    pub fn refresh_vision_and_rewards(
        &mut self, tick: u64,
    ) -> Result<bees_sim::vision::VisionSweepCounts, NativeLevelVisionError> {
        self.hivemind_observers.clear();
        self.first_sightings.clear();
        self.metadata.collect_hivemind_observers(
            &self.combat, &mut self.hivemind_observers,
        )?;
        let vision = self.combat.refresh_hivemind_vision_with_sightings(
            &self.hivemind_observers, false, &mut self.first_sightings,
        )?;
        for &sighting in &self.first_sightings {
            let (kind, value) = self.metadata.verified_discovery_reward(
                &self.combat, sighting,
            )?;
            let roster = self.events.roster();
            let reward_squad = roster.owning_squad(sighting.observer_id).and_then(|owner| {
                // Source Beacon.MotherSquad survives its parent Scout's death
                // when the original squad still has other living members.
                if self.combat.ship(sighting.observer_id).is_some_and(|ship|
                    ship.ship_type == bees_sim::ship_assets::BEACON_TYPE) {
                    roster.get(owner).and_then(|squad| squad.mother_squad).or(Some(owner))
                } else { Some(owner) }
            }).filter(|owner| roster.get(*owner).is_some_and(|squad|
                // Vision runs before this tick's casualty/roster pass.
                // A still-registered MotherSquad may already be physically dead.
                squad.members.iter().any(|&id| self.combat.ship(id).is_some_and(|ship| !ship.vitals.is_dead()) &&
                    self.combat.ship_body(id).is_some_and(|body| body.active))));
            let target_ship_tsv = if sighting.kind == bees_sim::level_discovery::DiscoveryKind::Ship {
                Some(self.combat.ship(sighting.target_id)
                    .ok_or(CombatPerceptionError::MissingShip(sighting.target_id))?.vitals.tsv())
            } else { None };
            self.events.record_verified_vision_sighting(
                tick, sighting, kind, value, reward_squad, target_ship_tsv,
            )?;
        }
        Ok(vision)
    }


    /// Reconcile one combat-event phase to authoritative FleetShip state.
    /// Multiple legitimate mining actions can credit the same ship before
    /// the Level callback, so compare against its final physical cargo
    /// once per ship—not against each intermediate event. Preserve first
    /// event order and reuse both buffers across quiet and busy ticks.
    fn credit_mining_since(&mut self, start: usize)
        -> Result<(), NativeLevelStepError>
    {
        self.mining_credit_totals.clear();
        self.mining_credit_order.clear();
        for event in &self.combat.events()[start..] {
            let CombatEvent::CapabilityMined {
                ship_id, amount_mined, ..
            } = event else { continue; };
            if *amount_mined <= 0 {
                return Err(NativeLevelStepError::InvalidMiningFleetValue(*ship_id));
            }
            if let Some(total) = self.mining_credit_totals.get_mut(ship_id) {
                *total = total.checked_add(*amount_mined).ok_or(
                    NativeLevelStepError::InvalidMiningFleetValue(*ship_id)
                )?;
            } else {
                self.mining_credit_order.push(*ship_id);
                self.mining_credit_totals.insert(*ship_id, *amount_mined);
            }
        }
        for &ship_id in &self.mining_credit_order {
            let amount = self.mining_credit_totals[&ship_id];
            let expected = self.combat.ship(ship_id)
                .ok_or(NativeLevelStepError::InvalidMiningFleetValue(ship_id))?
                .vitals.mined_cargo();
            let actual = self.metadata.credit_mined_minerals(ship_id, amount)
                .ok_or(NativeLevelStepError::MissingMiningFleetValue(ship_id))?;
            if expected != actual {
                return Err(NativeLevelStepError::InvalidMiningFleetValue(ship_id));
            }
            if self.combat.ship(ship_id)
                .is_some_and(|ship| !ship.vitals.is_dead()) {
                self.events.record_mined_value(&self.combat, ship_id, actual)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum NativeLevelStepError {
    Reinforcements(String),
    Combat(CombatWorldError),
    Events(NativeLevelEventError),
    EpisodeComplete,
    TickExhausted,
    InvalidDecisionCadence,
    MissingMiningFleetValue(i64),
    InvalidMiningFleetValue(i64),
    Perception(CombatPerceptionError),
    Vision(NativeLevelVisionError),
}

impl From<CombatPerceptionError> for NativeLevelStepError {
    fn from(error: CombatPerceptionError) -> Self {
        Self::Perception(error)
    }
}
impl From<GameCommandError> for NativeLevelStepError {
    fn from(error: GameCommandError) -> Self {
        Self::Events(NativeLevelEventError::Commands(error))
    }
}
impl From<CombatWorldError> for NativeLevelStepError {
    fn from(error: CombatWorldError) -> Self {
        Self::Combat(error)
    }
}
impl From<NativeLevelEventError> for NativeLevelStepError {
    fn from(error: NativeLevelEventError) -> Self {
        Self::Events(error)
    }
}

/// Borrow the canonical Level owners for physical automatic weapons.
struct LevelAutomaticWeapons<'a, M> {
    metadata: &'a M,
    roster: &'a NativeSquadRoster,
    commands: &'a crate::commands::NativeSquadCommandDirector,
}

impl<M: NativeLevelCommandContext> NativeAutomaticWeaponContext for LevelAutomaticWeapons<'_, M> {
    fn inputs(&self, ship_id: i64) -> Result<NativeAutomaticWeaponInputs, CombatWorldError> {
        self.metadata.automatic_weapon_inputs(ship_id, self.roster, self.commands)?
            .ok_or(CombatWorldError::MissingAutomaticTargetingInputs)
    }
    fn prefers(&self, ship_id: i64, target_id: i64) -> bool {
        self.roster.owning_squad(ship_id).and_then(|owner| self.commands.preferred_weapon_enemy(owner))
            .is_some_and(|enemy| self.roster.owning_squad(target_id) == Some(enemy))
    }
}

/// Stateless collision settings; mutable state remains isolated per world.
pub struct NativeLevelRules {
    pub collision_matrix: CollisionMatrix,
}

impl<M, A> GameRules<NativeLevelState<M, A>> for NativeLevelRules
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    type Error = NativeLevelStepError;

    fn is_complete(
        &self, world: &World<NativeLevelState<M, A>>,
    ) -> bool {
        world.state.events.completed()
    }

    fn step(
        &self,
        world: &mut World<NativeLevelState<M, A>>,
        decisions: &[Decision],
        dt_seconds: f32,
    ) -> Result<StepCounts, Self::Error> {
        let prior_tick = world.tick();
        let completed_tick = prior_tick.checked_add(1)
            .ok_or(NativeLevelStepError::TickExhausted)?;
        let state = &mut world.state;
        if state.events.completed() {
            return Err(NativeLevelStepError::EpisodeComplete);
        }
        if state.events.is_failed() {
            return Err(NativeLevelStepError::Events(
                NativeLevelEventError::FailedLevel,
            ));
        }
        state.decisions.synchronize(&state.combat, prior_tick);
        if !state.decisions.accepts_decisions(completed_tick, decisions) {
            return Err(NativeLevelStepError::InvalidDecisionCadence);
        }
        state.navigation_jobs_completed +=
            state.metadata.advance_navigation_for_tick(
                &mut state.combat, completed_tick,
            )?;
        state.pursuit_targets.clear();
        let targets = &mut state.pursuit_targets;
        let metadata = &state.metadata;
        state.events.commands().collect_pursuit_targets(
            &state.combat, state.events.roster(), |ship, target| {
                if let Some(range) = metadata.pursuit_weapon_range(ship) {
                    targets.push((ship, target, range));
                }
            },
        );
        targets.sort_unstable_by_key(|&(ship, _, _)| ship);
        state.combat.prepare_game_pursuits(targets)?;
        state.apply_command_squad_speeds();
        state.metadata.prepare_player_match_speeds(
            &mut state.combat, state.events.roster(),
        );
        let events = &state.events;
        state.combat.refresh_game_fire_barge_command_attribution(
            &|ship_id| events.roster().owning_squad(ship_id)
                .and_then(|owner| events.commands().current_server_outcome(owner)),
        );
        // No independent policy/physics rules in gameplay or training:
        // both adapters invoke CombatWorld's one canonical transaction.
        let mut counts = state.combat.step_combat_with_weapon_targeting(
            decisions, dt_seconds, &self.collision_matrix,
            &mut world.random, &|ship_id| events.roster().owning_squad(ship_id)
                .and_then(|owner| events.commands().current_server_outcome(owner)),
            &LevelAutomaticWeapons { metadata: &state.metadata, roster: events.roster(), commands: events.commands() },
        )?;
        // Headless simulation retains one timer callback per fixed tick.
        // A live client groups catch-up ticks into one rendered frame;
        // command timers consume queued frame time after the final physics
        // transaction. Autonomous asteroid timers already consumed no-step
        // frames and subtract that time from this catch-up callback.
        let timer_update_delta = if !state.rendered_frame_clock_active {
            Some(dt_seconds)
        } else {
            if state.scheduled_frame_steps_remaining == 0 {
                None
            } else {
                state.scheduled_frame_fixed_elapsed_seconds += dt_seconds;
                state.scheduled_frame_steps_remaining -= 1;
                if state.scheduled_frame_steps_remaining == 0 {
                    let fixed_elapsed = std::mem::take(
                        &mut state.scheduled_frame_fixed_elapsed_seconds,
                    );
                    let elapsed = std::mem::take(
                        &mut state.scheduled_frame_elapsed_seconds,
                    );
                    let elapsed = if elapsed > 0.0 { elapsed } else { fixed_elapsed };
                    Some(elapsed)
                } else {
                    None
                }
            }
        };
        let collision_asteroid_delta = timer_update_delta.map(|delta| {
            if state.rendered_frame_clock_active {
                (delta - std::mem::take(
                    &mut state.scheduled_frame_deferred_asteroid_seconds,
                )).max(0.0)
            } else {
                delta
            }
        });
        let level_timer_delta = timer_update_delta.map(|delta| {
            if state.rendered_frame_clock_active {
                (delta - std::mem::take(
                    &mut state.scheduled_frame_deferred_level_timer_seconds,
                )).max(0.0)
            } else {
                delta
            }
        });
        let player_chase_delta = timer_update_delta.map(|delta| {
            if state.rendered_frame_clock_active {
                (delta - std::mem::take(
                    &mut state.scheduled_frame_deferred_chase_seconds,
                )).max(0.0)
            } else {
                delta
            }
        });
        if let Some(delta) = level_timer_delta {
            state.command_input_measurements.level_timer_callbacks =
                state.command_input_measurements.level_timer_callbacks.saturating_add(1);
            state.command_input_measurements.level_timer_elapsed_microseconds =
                state.command_input_measurements.level_timer_elapsed_microseconds
                    .saturating_add((f64::from(delta) * 1_000_000.0).round() as u64);
        }
        // Unity's Level timer spawns pooled CollisionAsteroids in the real
        // physical World at a fixed interval sampled when the Stage opens.
        // This callback is independent of all policy/human actions, but
        // uses exactly CombatWorld's established source asteroid pool.
        // Run it after the physics contacts for this tick and before vision
        // so every side sees the new obstacle at the next shared boundary.
        if let Some(delta) = collision_asteroid_delta {
            state.advance_collision_asteroid_timer(delta, &mut world.random)?;
        }
        // CombatWorld returns its counts before Level-owned vision,
        // reinforcement orders and timed command callbacks run. Those
        // phases also use the same shared spatial grid; retain a baseline
        // so their actual rebuilds enter this tick's telemetry exactly once.
        let grid_at_combat_end = state.combat.physics().counts();
        // Unity's YellowJacket.OnTriggerEnter2D is independent of the
        // command timer. Consume these source-ordered contacts INSIDE the
        // owning completed tick, before the sole reward/roster event pass.
        if state.combat.surrendered_side().is_none() &&
            state.events.needs_bomber_contacts(&state.combat) {
            state.command_bomber_contacts.clear();
            state.metadata.collect_bomber_contacts(
                &state.combat, state.events.roster(),
                &mut state.command_bomber_contacts,
            ).map_err(|err| NativeLevelStepError::Events(
                NativeLevelEventError::Commands(err),
            ))?;
            state.command_input_measurements.bomber_contact_snapshots += 1;
            state.command_input_measurements.bomber_contacts_supplied +=
                state.command_bomber_contacts.len() as u64;
            for &contact in &state.command_bomber_contacts {
                state.events.deliver_commanded_bomber_contact(
                    completed_tick, &mut state.combat, &mut world.random,
                    contact.bomber_id, contact.contacted_target_id,
                    &self.collision_matrix,
                )?;
            }
        }
        if state.combat.surrendered_side().is_none() {
            counts.extraction_hull_tests = state.combat.step_extraction(&self.collision_matrix)?;
            if let Some(scout) = state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.pluto_scout_ready_to_depart())
            {
                state.combat.withdraw_scripted_ship(scout)?;
            }
        }
        state.combat.consume_weapon_rank_events()?;
        state.metadata.register_scout_beacons(&state.combat, state.combat.events())?;
        state.metadata.register_spawned_policy_ships(
            &mut state.combat, &mut state.events, completed_tick,
        )?;
        if state.decisions.synchronize(&state.combat, completed_tick) {
            state.decision_period_updates.clear();
            for (ship_id, binding_revision) in
                state.combat.bound_policy_agent_bindings()
            {
                let period = if let Some(period) =
                    state.metadata.decision_period_for_agent(ship_id)
                {
                    state.decision_period_updates.push((ship_id, period));
                    period
                } else {
                    state.decisions.period_for_agent(ship_id)
                };
                state.events.set_policy_controller_decision_period(
                    completed_tick, ship_id, binding_revision, period.get(),
                );
            }
            state.decisions.set_agent_periods(
                state.decision_period_updates.iter().copied(),
            );
        }
        counts.vision = state.refresh_vision_and_rewards(completed_tick)
            .map_err(NativeLevelStepError::Vision)?;
        state.credit_mining_since(0)?;
        let metadata = &state.metadata;
        let allocate = &mut state.allocate_minion;
        state.events.process_completed_tick(
            &mut state.combat, completed_tick, dt_seconds,
            |mother, beacon| allocate(mother, beacon),
            |id| metadata.damage_metadata(id),
            |id| metadata.current_mined_tsv(id),
        )?;
        // The same canonical hit, fire and death events drive persistent
        // career statistics without an alternate combat rules implementation.
        state.metadata.observe_fleet_combat_tick(&state.combat);
        // Source Ship.LogHitStats gives the original killer of a dead
        // Fire Barge extra FleetShip credit when its blast hurts allies.
        // Keep the original Hit attacker unchanged for command penalties,
        // physical attribution and PPO reward parity.
        for event in state.combat.events() {
            if let CombatEvent::Hit(hit) = event {
                if hit.attacker_side == hit.target_side && hit.delta.tsv_loss > 0 {
                    if let Some(killer_id) =
                        state.events.fire_barge_external_killer(hit.attacker_id)
                    {
                        // The killer may itself be a free Carrier/Queen
                        // child whose durable FleetShip owner is retained
                        // in the same canonical rank attribution history.
                        let fleet_owner = state.combat.ship_fleet_rank_owner(killer_id)
                            .unwrap_or(killer_id);
                        state.metadata.observe_fire_barge_chain_damage(
                            fleet_owner, hit.delta.tsv_loss,
                        );
                    }
                }
            }
        }
        // Source Ship.LogKilledStats zeroes MineralsMinedThisLevel when
        // that ship dies. Do this only AFTER the shared episode reward
        // consumer has received pre-death mining values. No allocation,
        // scan of the full fleet, or duplicate gameplay implementation.
        // ShipWarped/ShipExtracted always precedes their matching ShipDied
        // in the canonical source-order event buffer. Build this sparse
        // receipt set only when real departures occur (no allocation in
        // ordinary combat), so a large simultaneous fleet withdrawal does
        // not scan all events once per departing ship. A nested Beehive
        // casualty with EndKill still loses its mined TSV unless that
        // specific hull has its own authenticated departure receipt.
        state.safe_departure_ships.clear();
        for event in state.combat.events() {
            match event {
                CombatEvent::ShipExtracted { ship_id, .. } |
                CombatEvent::ShipWarped { ship_id, .. } => {
                    state.safe_departure_ships.insert(*ship_id);
                }
                CombatEvent::ShipDied { victim_id, end_kill, .. } => {
                    if !*end_kill || !state.safe_departure_ships.contains(victim_id) {
                        state.metadata.retire_mined_credit_on_death(*victim_id);
                    }
                }
                _ => {}
            }
        }
        if let Some(dialogue) = &mut state.campaign_dialogue {
            let bumblebee_spotted = dialogue.uranus_offensive_target()
                .is_some_and(|target| state.metadata.uranus_offensive_bumblebee_discovered(
                    &state.combat, dialogue.player_side(), target,
                ));
            if let Some((scout, false)) = dialogue.pluto_scout_tutorial() {
                if state.metadata.pluto_scout_moved_from_start(
                    &state.combat, scout, dialogue.player_side(),
                ) {
                    dialogue.record_pluto_scout_movement();
                }
            }
            let pluto_spotted = dialogue.pluto_anomaly_target()
                .is_some_and(|(scout, honeybee)|
                    state.metadata.pluto_anomaly_honeybee_spotted(
                        &state.combat, scout, honeybee,
                    ));
            if let Some(cue) = dialogue.observe_combat(
                &state.combat, bumblebee_spotted, pluto_spotted,
            ) {
                dialogue.set_cue(cue);
                if let Some(scout) = dialogue.withdrawing_pluto_scout()
                    .filter(|_| !state.events.completed())
                {
                    if let Some(owner) = state.events.roster().owning_squad(scout) {
                        state.events.finalize_local_command(completed_tick, &mut state.combat, owner)?;
                        state.metadata.player_command_finished(owner);
                    }
                    state.combat.stop_ship_game_movement(scout)?;
                    dialogue.start_pluto_scout_alarm(completed_tick, dt_seconds);
                }
                state.metadata.observe_campaign_cue(cue);
                state.metadata.sync_campaign_player_permissions(dialogue, state.events.roster());
                state.events.queue_campaign_dialogue(completed_tick, cue)?;
            }
            if let Some(finalized) = state.events.latest_finalized_episode() {
                let cue = dialogue.outcome(finalized.result.winner_side,
                    &state.combat, state.events.survival_status());
                dialogue.set_cue(cue);
                state.events.queue_campaign_dialogue(completed_tick, cue)?;
            } else if let Some(survival) = state.events.survival_status() {
                while let Some(cue) = dialogue.take_upload_cue(survival) {
                    dialogue.set_cue(cue);
                    state.events.queue_campaign_dialogue(completed_tick, cue)?;
                }
            }
        }
        // Deferred reinforcements are added after the core combat step.
        // Their arrival is a Level notification, not a CombatEvent, so the
        // ordinary event-count refresh below would otherwise leave the
        // reported active-ship total at its pre-arrival value on quiet ticks.
        // An O(1) storage-length comparison avoids rescanning large battles
        // unless a real deployment changed the physical ship population.
        let ships_before_deployment = state.combat.physics().ships().len();
        if !state.events.completed() {
            state.metadata.deploy_reinforcements(&mut state.combat, &mut state.events, completed_tick)?;
            if state.events.last_reinforcement_tick() == Some(completed_tick) {
                if let Some(dialogue) = &mut state.campaign_dialogue {
                    // The deferred Gunship has just registered its real
                    // hull and squad. Apply the source cease-fire before the
                    // next physical tick can fire an automatic weapon.
                    if let Some(gunship) = dialogue.pluto_gunship_under_briefing()
                        .filter(|&id| state.combat.ship_body(id).is_some_and(|body| body.active))
                    {
                        state.combat.set_ship_cease_fire(gunship, true)?;
                        state.metadata.sync_campaign_player_permissions(dialogue, state.events.roster());
                    }
                    let seconds = f64::from(dt_seconds) * completed_tick as f64;
                    let choice = dialogue.reinforcement_choice_count(seconds)
                        .map(|total| world.random.unity_next(total as u32) as u64);
                    if let Some(cue) = dialogue.reinforcement_arrived(
                        seconds, choice,
                    ) {
                        dialogue.set_cue(cue);
                        state.events.queue_campaign_dialogue(completed_tick, cue)?;
                        // A source-authored wave can release another
                        // deployment on its exact arrival announcement.
                        // The first admission pass preceded this cue, so
                        // deliver that dependent wave now, on the SAME
                        // physical tick. Reuse the ordinary deferred-wave
                        // scheduler, roster and policy admission paths;
                        // never create another spawn or event processor.
                        // One bounded follow-up preserves one original
                        // narrative announcement per arrival interval.
                        state.metadata.deploy_reinforcements(
                            &mut state.combat, &mut state.events, completed_tick,
                        )?;
                    }
                }
            }
        }
        let ships_deployed = state.combat.physics().ships().len() != ships_before_deployment;
        // Unity Ship.Kill removes the casualty, then calls Squad.SetOffsets
        // on its survivors in the SAME kill transaction. The roster's
        // MemberLost changes are the authoritative signal. Other commands
        // retain their running strategies, but must use fresh live offsets
        // on subsequent movement polls. When all members died this tick,
        // the roster retired their squad instead; no rebasing is needed.
        state.formation_changed_squads.clear();
        state.formation_changed_seen.clear();
        for &change in state.events.latest_squad_changes() {
            match change {
                SquadRosterChange::MemberLost { squad, .. } => {
                    if state.events.roster().get(squad).is_some() &&
                        state.formation_changed_seen.insert(squad)
                    {
                        state.formation_changed_squads.push(squad);
                    }
                }
                SquadRosterChange::SquadRetired { squad } =>
                    state.metadata.player_squad_retired(squad),
                SquadRosterChange::MinionCreated {
                    squad, mother_squad, beacon_id, ..
                } => state.metadata.player_scout_minion_created(
                    &mut state.combat, mother_squad, squad, beacon_id,
                )?,
                SquadRosterChange::QueenMinionCreated {
                    squad, mother_squad, queen_id, minion_id, minion_index,
                } => {
                    state.metadata.player_queen_minion_created(
                        &mut state.combat, mother_squad, squad, queen_id,
                        minion_id, minion_index,
                    )?;
                    // Squad.Setup + AddShip immediately recomputes its
                    // composition bans and actual formation. Reuse the
                    // existing survivor recalculation rather than adding
                    // another commands/geometry update path.
                    if state.events.roster().get(squad).is_some() &&
                        state.formation_changed_seen.insert(squad) {
                        state.formation_changed_squads.push(squad);
                    }
                },
                SquadRosterChange::QueenMinionAdded {
                    squad, queen_id, minion_id, minion_index,
                } => {
                    state.metadata.player_queen_minion_added(
                        &mut state.combat, squad, queen_id, minion_id, minion_index,
                    )?;
                    if state.events.roster().get(squad).is_some() &&
                        state.formation_changed_seen.insert(squad) {
                        state.formation_changed_squads.push(squad);
                    }
                }
                _ => {}
            }
        }
        for &owner in &state.formation_changed_squads {
            let squad = state.events.roster().get(owner)
                .ok_or(GameCommandError::InvalidSquad)?;
            let catalog = state.metadata.ship_asset_catalog()
                .ok_or(GameCommandError::MissingCombatSnapshot)?;
            live_squad_geometry_from_catalog(
                &state.combat, squad, catalog, &mut state.survivor_offsets,
            ).map_err(GameCommandError::SquadGeometry)?;
            if squad.command_bans.is_some() {
                let bans = crate::squad_composition::composition_command_bans(
                    &state.combat, squad, |id| state.combat.weapon_target_rank_stats(id).ok().map(|rank| rank.firepower),
                ).map_err(|_| GameCommandError::MissingCombatSnapshot)?;
                crate::squad_composition::refresh_composition_bans(
                    state.events.roster_mut().command_bans_mut(owner).expect("captured bans"), bans);
            }
            // Store the same authored formation and composition bans that
            // Unity's actual Level uses for later strategy activations.
            state.metadata.update_survivor_formation(
                owner, &state.survivor_offsets,
            )?;
            // Also synchronize in-flight command copies without resetting
            // their timers, strategy reservations or selection identities.
            state.events.commands_mut().refresh_survivor_formation(
                owner, &state.survivor_offsets,
            );
        }
        if level_timer_delta.is_some() && state.events.has_active_commands() &&
            !state.events.completed()
        {
            let timer_dt = level_timer_delta.expect("checked frame timer update");
            // Formation clearance is needed before destination planning,
            // even when no ship has submitted a pathfinding job yet.
            if state.combat.uses_obstacle_navigation() &&
                state.events.commands().needs_live_formation_clearance_on_update(timer_dt)
            {
                let asteroids = state.metadata.collision_asteroids_enabled();
                let navigation = state.metadata.navigation_mut();
                let static_changed = state.combat.static_navigation_needs_refresh(navigation);
                state.combat.refresh_world_navigation(navigation, static_changed, asteroids)?;
                state.command_input_measurements.formation_clearance_refreshes += 1;
            }

            // Only tracked-friendly commands read this geometry; collecting
            // every squad on each fixed step for Mining, Heal, Scouting,
            // FullRetreat or idle Hold would waste large-battle work.
            // The Level owns buffer lifetime: a projecting adapter
            // receives an empty Vec every time, even if it only appends.
            // clear() retains capacity across large-battle callbacks.
            state.command_friendlies.clear();
            if state.events.needs_live_command_friendlies_on_update(timer_dt) {
                state.metadata.collect_live_friendlies(
                    &state.combat, state.events.roster(),
                    state.events.commands(),
                    &mut state.command_friendlies,
                ).map_err(|err|
                    NativeLevelStepError::Events(
                        NativeLevelEventError::Commands(err)
                    )
                )?;
                state.command_input_measurements.friendly_snapshots += 1;
                state.command_input_measurements.friendly_entries_supplied +=
                    state.command_friendlies.len() as u64;
            }
            let previous_event_count = state.combat.events().len();
            let metadata = &state.metadata;
            state.events.advance_timed_commands_with_scouting_center(
                completed_tick, &mut state.combat,
                metadata.navigation(),
                &state.command_friendlies, &mut world.random, timer_dt,
                |owner, enemy_id, combat, roster| {
                    metadata.circle_command_snapshot(combat, roster, owner, enemy_id)
                },
                |owner, enemy_id, combat, roster, need_candidates| {
                    metadata.swipe_command_snapshot(
                        combat, roster, owner, enemy_id, need_candidates,
                    )
                },
                |owner, enemy_id, combat, roster, phase| {
                    metadata.aggressive_command_snapshot(
                        combat, roster, owner, enemy_id, phase,
                    )
                },
                |owner, enemy_id, combat, roster, need_retarget| {
                    metadata.bombing_command_snapshot(
                        combat, roster, owner, enemy_id, need_retarget,
                    )
                },
                |owner, enemy_id, combat, roster, need_retarget| {
                    metadata.charge_command_snapshot(
                        combat, roster, owner, enemy_id, need_retarget,
                    )
                },
                |owner, combat, squad| {
                    metadata.scouting_command_center(combat, owner, squad)
                },
            )?;
            if state.combat.events().len() > previous_event_count {
                state.metadata.register_scout_beacons(
                    &state.combat, &state.combat.events()[previous_event_count..],
                )?;
                // Timed Mining callbacks occur after the normal reward
                // pass. Persist before publishing any command completion.
                state.credit_mining_since(previous_event_count)?;
            }
            let allocate_late_minion = &mut state.allocate_minion;
            state.events.publish_timed_command_events(
                completed_tick, &state.combat,
                &state.combat.events()[previous_event_count..],
                |mother, beacon| allocate_late_minion(mother, beacon),
            )?;
        }
        // Use the Level's finished-command list, not a second per-frame
        // scan of all player squads, to release source Lock On state.
        for finished in state.events.latest_finished_commands() {
            if !state.events.commands().has_active(finished.owner) {
                state.metadata.player_command_finished(finished.owner);
            }
        }
        if !state.events.completed() {
            if let Some(dialogue) = &mut state.campaign_dialogue {
                use crate::commands::{CommandFinishCause, NativeCommandOrigin, NativeLocalCommandSource};
                use bees_hivemind::dispatch::LocalCommandKind;

                let withdrawal_finished = dialogue.withdrawing_pluto_scout()
                    .and_then(|scout| {
                        let owner = state.events.roster().owning_squad(scout)?;
                        state.events.latest_finished_commands().iter()
                            .find(|order| order.owner == owner &&
                                order.selection.kind() == LocalCommandKind::MoveToPoint &&
                                matches!(order.selection.origin(), NativeCommandOrigin::Local(identity)
                                    if identity.source == NativeLocalCommandSource::Scripted) &&
                                matches!(order.cause, CommandFinishCause::ReachedSpecifiedDestination |
                                    CommandFinishCause::MovementRouteUnavailable | CommandFinishCause::Timeout))
                            .map(|order| (scout, order.cause))
                    });
                match withdrawal_finished {
                    // Retire on the next physical event pass so roster,
                    // fleet score and rewards all see the safe departure.
                    Some((scout, CommandFinishCause::ReachedSpecifiedDestination))
                        if state.combat.ship_cleared_south_edge(scout) =>
                        dialogue.record_pluto_scout_arrival(),
                    Some((scout, _)) => {
                        state.combat.stop_ship_game_movement(scout)?;
                        let cue = dialogue.begin_pluto_scout_report();
                        dialogue.set_cue(cue);
                        state.events.queue_campaign_dialogue(completed_tick, cue)?;
                    }
                    _ => {}
                }
            }
        }
        // Scripted Level queues are source-owned, but each action uses the
        // canonical local command director, movement, timers and outbox.
        // Run after command completion so no additional command can
        // replace the one which just finished in the same fixed tick.
        if !state.events.completed() {
            let withdrawing_pluto_scout = state.campaign_dialogue.as_ref()
                .and_then(|dialogue| dialogue.withdrawing_pluto_scout()
                    .map(|scout| (scout, dialogue.pluto_scout_alarm_active(completed_tick))));
            state.metadata.advance_scripted_commands(
                &mut state.combat, &mut state.events, &mut world.random,
                completed_tick, withdrawing_pluto_scout,
            )?;
        }
        // Source Squad.CheckChase fires independently of the current
        // command's timer. Install only authenticated player commands,
        // after the prior event/timer finalizations and before the next
        // physics tick consumes their movement instructions. It is itself
        // a Level.Update timer, so catch-up frames call it only once.
        if let Some(timer_dt) = player_chase_delta.filter(|_| !state.events.completed()) {
            state.metadata.advance_player_chase(
                &mut state.combat, &mut state.events, &mut world.random,
                completed_tick, timer_dt,
            )?;
        }
        state.apply_command_squad_speeds();
        // The observation history is part of the same World lifetime:
        // sample after physical movement and combat events, never via
        // an unrelated UI or inference tick. Fixed-step failures are
        // reported to the caller and the world is not reused as valid PPO.
        state.combat.consume_weapon_rank_events()?;
        state.metadata.update_observation_memory(
            &state.combat, state.events.normalized_episode_progress(),
        )?;
        if state.events.latest_finalized_episode().is_some() {
            if let Some(dialogue) = state.campaign_dialogue.as_ref().filter(|story|
                story.current().1 == crate::campaign_dialogue::CampaignCue::PlutoAnomalyVictory)
            {
                state.metadata.stage_pluto_finale(
                    &state.combat, state.events.roster(), 3 - dialogue.player_side(),
                );
            }
        }
        state.prune_player_fire();
        // Count final physical outcomes once after scripted contact/timer
        // callbacks, using the same combat-world definition as the standalone
        // game/physics driver. No separate Level hit ledger is kept here.
        CombatWorld::count_step_outcomes(state.combat.events(), &mut counts);
        // Contact/timer callbacks can detonate a ship or spawn a Beacon after
        // the core physical transaction; reinforcement deployment can add
        // hulls without producing any CombatEvent. Report the final same-tick
        // state in both cases. Quiet ticks reuse the core counts.
        if ships_deployed || counts.events != state.combat.events().len() as u64 {
            counts.events = state.combat.events().len() as u64;
            counts.active_ships = state.combat.total_living_ships() as u32;
            counts.active_projectiles = state.combat.total_active_projectiles() as u32;
        }
        // No second physics.step runs during the Level's late phases.
        // Include only the additional rebuilds since CombatWorld's
        // snapshot: the core collision/weapon rebuilds are already counted.
        let grid_at_level_end = state.combat.physics().counts();
        counts.ship_grid_rebuilds +=
            grid_at_level_end.ship_grid_rebuilds - grid_at_combat_end.ship_grid_rebuilds;
        counts.obstacle_grid_rebuilds +=
            grid_at_level_end.obstacle_grid_rebuilds - grid_at_combat_end.obstacle_grid_rebuilds;
        counts.ship_grid_cells_indexed +=
            grid_at_level_end.ship_grid_cells_indexed - grid_at_combat_end.ship_grid_cells_indexed;
        counts.obstacle_grid_cells_indexed +=
            grid_at_level_end.obstacle_grid_cells_indexed - grid_at_combat_end.obstacle_grid_cells_indexed;
        Ok(counts)
    }
}
