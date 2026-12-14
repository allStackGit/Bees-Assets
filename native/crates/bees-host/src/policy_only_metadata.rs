//! Source-authored metadata for real v26 policies and ordinary game weapons.
//! The SAME native CombatWorld performs physical gameplay; this only
//! supplies absent Unity ship/episode/observation values. No fake agent,
//! placeholder observations or inferred weapon statistics are allowed.
//!
//! Commands borrow the real roster and mounted weapons. Commands whose
//! physical weapon subclass is not implemented still fail explicitly.

mod commands;
mod scripted;
mod mission_cues;
pub use scripted::{NativeScriptedOrder, NativeScriptedQueuePlan, NativeScriptedActivation};
pub use mission_cues::NativeMissionCue;
pub(crate) use mission_cues::NativeMissionEvent;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;
use bees_gameplay::commands::{
    GameCommandError, NativeBombWeapon, NativeEnemyTargetStats,
};
use bees_gameplay::level_host::{
    NativeLevelObservationContext, NativeLevelActivationContext,
    NativeLevelStrategyInputs,
};
use bees_gameplay::level_rules::{
    NativeLevelRewardMetadata, NativeLevelCommandContext,
    NativePlayerChaseMeasurements, NativePlayerControlGauges,
    NativeScriptedQueueMeasurements, NativeNavigationWorkerMeasurements,
};
use bees_gameplay::perception_world::NativeLevelPerceptionInputs;
use bees_gameplay::squads::NativeSquadRoster;
use bees_hivemind::session::SquadLifetime;
use bees_sim::collision::Aabb;
use bees_sim::combat_perception_bridge::{
    AuthoredShipPerception, ControlledShipPerception,
};
use bees_sim::combat_world::{CombatWorld, CombatWorldError, CombatEvent};
use bees_sim::navigation_runtime::NavigationRuntime;
use bees_sim::navigation_scheduler::{NavigationScheduler, NavigationSchedulerError};
use bees_sim::perception::CapabilitySource;
use bees_sim::combat_perception_bridge::{
    update_exploration_from_world, CombatPerceptionError,
};
use bees_sim::team_exploration::{TeamExplorationGrid, Explorer};
use bees_sim::vision::{HiveMindObserver, VisionFirstSighting};
use bees_sim::level_discovery::DiscoveryKind as WorldDiscoveryKind;
use bees_sim::rl_discovery::DiscoveryKind as RewardDiscoveryKind;
use bees_sim::obstacle::ObstacleKind;
use bees_sim::perception_weapons::SelfWeapon;
use bees_sim::ship_assets::ShipAssetCatalog;
use bees_gameplay::inference::NativePolicyRoute;
use crate::fleet_inventory::{NativeFleetInventory, NativeFleetShipValue};
use crate::ship_specials::{NativeBeaconTemplate, NativeQueenTemplate};
use bees_gameplay::player_inputs::{NativeLevelPlayerContext, NativePlayerPermissions, NativePlayerAuthority};
use bees_gameplay::squad_geometry::SquadMemberOffset;
use bees_sim::{geometry::Vec2, squad_movement::SquadFormationOptions};

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeSourceFormation {
    pub offset: Vec2,
    pub clearance: i32,
}

pub struct NativeSourcePlayerInputs {
    pub human_side: i32,
    pub has_obstacles: bool,
    pub commands: HashMap<SquadLifetime, bees_gameplay::player_inputs::NativePlayerCommandInputs>,
    pub squads: HashMap<SquadLifetime, NativePlayerPermissions>,
    /// Mutable source Squad.ShouldChase state; command director continues
    /// to own actual Aggressive command lifetimes.
    pub chasing: HashSet<SquadLifetime>,
    /// Source Squad.IsMatchingSpeed / CurrentSpeed: shared command and UI
    /// ownership; the physics ShipMotion owns the current per-ship speed.
    pub matching_speeds: HashMap<SquadLifetime, f32>,
    /// The real source Squad.CeaseFire, separate from individual authored
    /// Ship.IsCeaseFire. Older exports intentionally leave this unknown.
    pub cease_fire: HashMap<SquadLifetime, bool>,
    /// Authored SavedSquad appearance, never duplicated into combat or
    /// the headless policy observation. Dynamic children inherit colors.
    pub squad_colors: HashMap<SquadLifetime, [u8; 3]>,
    pub ships: HashMap<i64, NativeSourceFormation>,
}

struct AuthoredRecoveryRoster {
    ships: HashSet<i64>,
    formations: HashSet<i64>,
    agents: HashSet<i64>,
    fleet: HashSet<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyOnlyMetadataError {
    MissingAgent(i64),
    MissingSide(i32),
    InvalidSource,
    DuplicateAgent(i64),
    DuplicateShip(i64),
    DuplicateSide(i32),
}

/// One current source-owning policy controller. Its weapon slots are
/// only non-turret values; registered CombatWorld native turrets replace
/// those during observation assembly.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredPolicyAgent {
    pub ship_id: i64,
    pub side: i32,
    /// The actual Unity MA-POCA Agent instance controlling this ship.
    /// It is distinct from the physical ship ID; None for non-group
    /// gameplay and legacy scenes with no authenticated group record.
    pub source_group_agent_id: Option<u64>,
    pub route: NativePolicyRoute,
    /// Authenticated source controller's episode frame, retained even
    /// if its ship dies on the same tick a Queen births YellowJackets.
    pub frame: bees_sim::control::PolicyFrame,
    pub controller: ControlledShipPerception,
    pub capability: CapabilitySource,
    pub parent_carrier_id: Option<i64>,
    pub own_weapons: [Option<SelfWeapon>; 5],
}

/// Source-controlled Queen minion binding outcomes, sampled once per real
/// spawn. No gameplay, model, or group work is repeated for measurements.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct NativeQueenControllerMeasurements {
    pub policy_minions_bound: u64,
    pub ungrouped_policy_minions_bound: u64,
    pub ordinary_minions_preserved: u64,
    pub retired_policy_routes_reclaimed: u64,
    /// An existing group Agent acquired a new physical ship binding.
    #[serde(default)]
    pub recycled_group_agent_bindings: u64,
}

impl NativeQueenControllerMeasurements {
    pub fn merge(&mut self, other: Self) {
        self.policy_minions_bound += other.policy_minions_bound;
        self.ungrouped_policy_minions_bound += other.ungrouped_policy_minions_bound;
        self.ordinary_minions_preserved += other.ordinary_minions_preserved;
        self.retired_policy_routes_reclaimed += other.retired_policy_routes_reclaimed;
        self.recycled_group_agent_bindings += other.recycled_group_agent_bindings;
    }
}

/// The authentic 16x16 team sight memory starts fresh for each native
/// episode, then advances on the same canonical fixed-step clock as combat.
/// Observer-local 21x21 navigation remains in the perception assembler.
pub struct AuthoredPolicySide {
    pub side: i32,
    pub exploration: TeamExplorationGrid,
}

/// Captured separately from an agent's effective v26 self sight range:
/// HiveMindVision's CircleCollider2D holds its original Create-time Range.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct NativeSourceVision {
    /// Actual Ship.Sight, distinct from HiveMind's zero-sight range fallback.
    pub source_sight: Option<i32>,
    pub effective_range: i32,
    pub trigger_range: i32,
    /// Fixed source FogOfWarVision.Range / 2. None is a legacy scene.
    pub fog_radius: Option<f32>,
    pub registered: bool,
    pub enabled: bool,
}

/// Source-authored native matches. The owner provides the real
/// NavigationRuntime (the same object used by gameplay pathfinding),
/// complete ship source observations, team environments and FleetShip
/// inventory; commands query those same owners rather than a copied roster.
pub struct NativePolicyOnlyMetadata {
    pub targeting_context: Option<bees_gameplay::squad_targeting::NativeTargetingContext>,
    /// Transient caller identity for a verified remote player input. This is
    /// never persisted, copied into a model observation, or used for physics.
    /// It is set only around the synchronous host input dispatcher.
    remote_player_side: Option<i32>,
    /// Exact Level.ActivateMining from the source scene; unavailable for
    /// older physical exports, never inferred from present asteroids.
    pub activate_mining: Option<bool>,
    /// Exact source Level.ActivateFogOfWar for the displayed player.
    /// None means an older export that did not capture the option.
    pub activate_fog_of_war: Option<bool>,
    /// Source Stage command-authority gate, distinct from game physics
    /// and not inferred from whether a model controller is present.
    pub hivemind_active: Option<bool>,
    pub hivemind_initial_delay_seconds: Option<i32>,
    pub hivemind_starting_positions: Option<[Vec2; 2]>,
    /// Immutable per-squad source eligibility/opponent. The live roster
    /// and command director still own membership and active requests.
    pub hivemind_squads: HashMap<SquadLifetime, bees_gameplay::level_host::NativeHiveMindSquadSource>,
    pub bounds: Aabb,
    pub navigation: NavigationRuntime,
    /// Persistent background pathfinding for explicitly opted-in graphical
    /// games. Training and replay retain deterministic synchronous routes.
    navigation_scheduler: Option<NavigationScheduler>,
    navigation_worker_counts: NativeNavigationWorkerMeasurements,
    pub activate_collision_asteroids: bool,
    pub fleet: NativeFleetInventory,
    decision_period_by_model_slot: BTreeMap<u32, NonZeroU32>,
    /// Authored Codex progression is a UI-only immutable snapshot from
    /// the campaign start. Checkpoint recovery rebuilds it from the frozen
    /// setup; no second mutable gameplay or learning owner is added.
    campaign_codex: Option<(i32, [bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])>,
    /// Original ore capacity from the frozen starting scene. A depleted
    /// asteroid slot can be reused without changing the mission meter.
    pub(crate) campaign_mining_capacity: Option<u64>,
    pluto_finale_positions: Option<HashMap<i64, Vec2>>,
    /// Original Pluto II tutorial temporarily locks squad inputs, not
    /// squad ownership or physical movement. These source lifetimes are
    /// rebuilt from the authored scene and never replace the player ledger.
    pluto_tutorial_locked: Vec<SquadLifetime>,
    pub ship_catalog: Arc<ShipAssetCatalog>,
    authored_ships: HashMap<i64, AuthoredShipPerception>,
    /// Exact sight ranges for ALL original allied ships, including
    /// non-policy escorts that contribute to team coverage.
    effective_vision: HashMap<i64, NativeSourceVision>,
    /// Exact source OriginalHealth-based values of static obstacles.
    /// The dynamic collider and side knowledge stay in CombatWorld.
    source_static_discovery_values: HashMap<i64, i32>,
    explorers: Vec<Explorer>,
    agents: HashMap<i64, AuthoredPolicyAgent>,
    /// Fast candidate for source-faction ownership. A deferred ship can
    /// appear in the authored metadata before its physical spawn: the
    /// lookup must still validate the actual CombatWorld binding and fall
    /// back to another live same-side controller when needed.
    policy_side_representative: HashMap<i32, i64>,
    /// Original physical agents retain their authenticated source routes.
    /// Only transient Queen children have a separately reclaimable owner.
    dynamic_policy_ships: HashSet<i64>,
    /// Reclaim one fixed step after retirement, after the mandatory
    /// boundary observation has been journaled by the training sink.
    retired_policy_pending: Vec<i64>,
    /// Source Agent slots that ended a physical trajectory and may now
    /// bind another ship on the same side. Entries are recycled only
    /// after their final physical observation has reached the sink.
    recycled_group_agent_ids: BTreeMap<i32, BTreeSet<u64>>,
    /// Separate from physical ship IDs. The source ML-Agents runtime
    /// allocates fresh participant identities for newborn ship agents.
    next_dynamic_group_agent_id: u64,
    sides: HashMap<i32, AuthoredPolicySide>,
    beacon_templates: HashMap<i64, Arc<NativeBeaconTemplate>>,
    queen_templates: HashMap<i64, Arc<NativeQueenTemplate>>,
    pub queen_controller_measurements: NativeQueenControllerMeasurements,
    player: NativeSourcePlayerInputs,
    authored_recovery_roster: AuthoredRecoveryRoster,
    /// Original wave data remains available after deployment for save recovery.
    pub(crate) authored_reinforcements: Vec<Arc<crate::reinforcements::ReinforcementWave>>,
    pub(crate) reinforcements: std::collections::VecDeque<Arc<crate::reinforcements::ReinforcementWave>>,
    /// Cached wakeup predicate for the same queue; no second mission clock.
    pub(crate) reinforcement_wakeup: crate::reinforcements::ReinforcementWakeup,
    pub(crate) reinforcement_idle_ticks_skipped: u64,
    pub(crate) reinforcement_wakeup_scans: u64,
    pub(crate) reinforcement_routes: bees_gameplay::level_rules::NativeReinforcementRouteMeasurements,
    authored_scripted_queues: HashMap<SquadLifetime, scripted::NativeScriptedQueueState>,
    scripted_queues: Vec<scripted::NativeScriptedQueueState>,
    scripted_members: Vec<bees_sim::squad_movement::SquadFormationMember>,
    scripted_friendlies: Vec<bees_gameplay::commands::NativeFriendlySquad>,
    /// Reused only when an authored AI script actually requests a nearest
    /// enemy; no extra presentation or policy simulation cache.
    scripted_centers: Vec<(SquadLifetime, i32, Vec2)>,
    /// This is a lookup index for the exact same tick-local centers, not a
    /// second movement or targeting owner. It avoids rescanning all
    /// squad centers once for each simultaneous scripted AI command.
    scripted_center_by_owner: HashMap<SquadLifetime, Vec2>,
    scripted_counts: NativeScriptedQueueMeasurements,
    /// Fixed-step interval for retrying an unavailable auto-mining target.
    /// Set by the actual native Level on script installation.
    scripted_retry_ticks: u64,
    /// One source-second chase clock shared by the player's starting
    /// squads, whose Unity timers are all armed at Squad.Setup.
    chase_elapsed_seconds: f32,
    pub chase_measurements: NativePlayerChaseMeasurements,
}

/// Composite SquadLifetime cannot be a JSON object key; use ordered
/// lifecycle-keyed records rather than assigning ambiguous squad IDs.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePlayerCommandCheckpoint {
    owner: SquadLifetime,
    is_carrier_squad: Option<bool>,
    shooting_id: u8,
    settings: bees_gameplay::commands::HiveMindCommandSettings,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NativePlayerSourceCheckpoint {
    human_side: i32,
    has_obstacles: bool,
    commands: Vec<NativePlayerCommandCheckpoint>,
    squads: Vec<(SquadLifetime, NativePlayerPermissions)>,
    chasing: Vec<SquadLifetime>,
    matching_speeds: Vec<(SquadLifetime, f32)>,
    cease_fire: Vec<(SquadLifetime, bool)>,
    squad_colors: Vec<(SquadLifetime, [u8; 3])>,
    ships: HashMap<i64, NativeSourceFormation>,
    hivemind_squads: Vec<(SquadLifetime, bees_gameplay::level_host::NativeHiveMindSquadSource)>,
}

fn sorted_lifetime_entries<T: Copy>(
    map: &HashMap<SquadLifetime, T>,
) -> Vec<(SquadLifetime, T)> {
    let mut entries = map.iter().map(|(&owner, &value)| (owner, value))
        .collect::<Vec<_>>();
    entries.sort_unstable_by_key(|(owner, _)| *owner);
    entries
}

fn restored_lifetime_map<T>(
    entries: Vec<(SquadLifetime, T)>,
) -> Option<HashMap<SquadLifetime, T>> {
    let length = entries.len();
    if entries.iter().any(|(owner, _)| !owner.valid()) {
        return None;
    }
    let map = entries.into_iter().collect::<HashMap<_, _>>();
    (map.len() == length).then_some(map)
}

impl NativePlayerSourceCheckpoint {
    fn capture(
        player: &NativeSourcePlayerInputs,
        hivemind: &HashMap<SquadLifetime, bees_gameplay::level_host::NativeHiveMindSquadSource>,
    ) -> Self {
        let mut commands = player.commands.iter().map(|(&owner, value)|
            NativePlayerCommandCheckpoint {
                owner, is_carrier_squad: value.is_carrier_squad,
                shooting_id: value.shooting.id, settings: value.settings,
            }
        ).collect::<Vec<_>>();
        commands.sort_unstable_by_key(|saved| saved.owner);
        let mut chasing = player.chasing.iter().copied().collect::<Vec<_>>();
        chasing.sort_unstable();
        Self {
            human_side: player.human_side,
            has_obstacles: player.has_obstacles,
            commands,
            squads: sorted_lifetime_entries(&player.squads),
            chasing,
            matching_speeds: sorted_lifetime_entries(&player.matching_speeds),
            cease_fire: sorted_lifetime_entries(&player.cease_fire),
            squad_colors: sorted_lifetime_entries(&player.squad_colors),
            ships: player.ships.clone(),
            hivemind_squads: sorted_lifetime_entries(hivemind),
        }
    }

    fn prepare_restore(
        self,
        source: &NativeSourcePlayerInputs,
        source_formations: &HashSet<i64>,
    ) -> Result<(
        NativeSourcePlayerInputs,
        HashMap<SquadLifetime, bees_gameplay::level_host::NativeHiveMindSquadSource>,
    ), NativePolicySourceLedgerRestoreError> {
        use NativePolicySourceLedgerRestoreError as Error;
        if self.human_side != source.human_side ||
            self.has_obstacles != source.has_obstacles ||
            source_formations.iter().any(|id| !self.ships.contains_key(id)) ||
            self.ships.iter().any(|(&id, formation)|
                id <= 0 || !formation.offset.is_finite() || formation.clearance < 0
            ) {
            return Err(Error::InvalidPlayerOwnership);
        }
        let squads = restored_lifetime_map(self.squads)
            .ok_or(Error::InvalidPlayerOwnership)?;
        let hivemind = restored_lifetime_map(self.hivemind_squads)
            .ok_or(Error::InvalidPlayerOwnership)?;
        if hivemind.keys().any(|owner| !squads.contains_key(owner)) {
            return Err(Error::InvalidPlayerOwnership);
        }
        let mut commands = HashMap::with_capacity(self.commands.len());
        for saved in self.commands {
            let name = usize::from(saved.shooting_id).checked_sub(1)
                .and_then(|index|
                    bees_hivemind::protocol::SHOOTING_STRATEGIES.get(index).copied()
                ).ok_or(Error::InvalidPlayerOwnership)?;
            if !saved.owner.valid() || !squads.contains_key(&saved.owner) ||
                !saved.settings.valid() ||
                commands.insert(saved.owner,
                    bees_gameplay::player_inputs::NativePlayerCommandInputs {
                        is_carrier_squad: saved.is_carrier_squad,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: saved.shooting_id, name,
                        },
                        settings: saved.settings,
                    }
                ).is_some() {
                return Err(Error::InvalidPlayerOwnership);
            }
        }
        if squads.keys().any(|owner| !commands.contains_key(owner)) ||
            self.chasing.iter().any(|owner| !owner.valid() || !squads.contains_key(owner)) {
            return Err(Error::InvalidPlayerOwnership);
        }
        let chase_count = self.chasing.len();
        let chasing = self.chasing.into_iter().collect::<HashSet<_>>();
        if chasing.len() != chase_count {
            return Err(Error::InvalidPlayerOwnership);
        }
        if self.matching_speeds.iter().any(|(_, speed)|
            !speed.is_finite() || *speed < 0.0
        ) {
            return Err(Error::InvalidPlayerOwnership);
        }
        let matching_speeds = restored_lifetime_map(self.matching_speeds)
            .ok_or(Error::InvalidPlayerOwnership)?;
        let cease_fire = restored_lifetime_map(self.cease_fire)
            .ok_or(Error::InvalidPlayerOwnership)?;
        let squad_colors = restored_lifetime_map(self.squad_colors)
            .ok_or(Error::InvalidPlayerOwnership)?;
        if matching_speeds.keys().chain(cease_fire.keys())
            .chain(squad_colors.keys()).any(|owner| !squads.contains_key(owner)) {
            return Err(Error::InvalidPlayerOwnership);
        }
        Ok((
            NativeSourcePlayerInputs {
                human_side: self.human_side,
                has_obstacles: self.has_obstacles,
                commands, squads, chasing, matching_speeds, cease_fire,
                squad_colors, ships: self.ships,
            },
            hivemind,
        ))
    }
}

/// Mutable mission and career ledgers resident in the authored source
/// metadata. Geometry, model observations, FleetShip assets and pathfinding
/// stay in the same native Level and are not copied into this checkpoint.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePolicySourceLedgerCheckpoint {
    schema_version: u32,
    fleet: crate::fleet_inventory::NativeFleetInventoryCheckpoint,
    authored_ships: HashMap<i64, AuthoredShipPerception>,
    effective_vision: HashMap<i64, NativeSourceVision>,
    agents: HashMap<i64, AuthoredPolicyAgent>,
    policy_side_representative: HashMap<i32, i64>,
    dynamic_policy_ships: HashSet<i64>,
    /// Source Agents are released only after the previous completed
    /// tick's physical retirement observation has been captured.
    #[serde(alias = "retired_dynamic_pending")]
    retired_policy_pending: Vec<i64>,
    #[serde(default)]
    recycled_group_agent_ids: BTreeMap<i32, BTreeSet<u64>>,
    next_dynamic_group_agent_id: u64,
    #[serde(default)]
    decision_period_by_model_slot: Option<BTreeMap<u32, NonZeroU32>>,
    player: NativePlayerSourceCheckpoint,
    /// Source Stage.ActivateHiveMind can change on an authored mission
    /// cue. Restore the live authority, not only the initial scene flag.
    #[serde(default)]
    hivemind_active: Option<bool>,
    /// Older checkpoints reconstruct the presentation once from the saved scene.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pluto_finale_positions: Option<HashMap<i64, Vec2>>,
    #[serde(default)]
    queen_controller_measurements: NativeQueenControllerMeasurements,
    exploration: BTreeMap<i32, TeamExplorationGrid>,
    scripted_queues: Vec<scripted::NativeScriptedQueueState>,
    scripted_counts: NativeScriptedQueueMeasurements,
    scripted_retry_ticks: u64,
    chase_elapsed_seconds: f32,
    chase_measurements: NativePlayerChaseMeasurements,
    navigation_worker_counts: NativeNavigationWorkerMeasurements,
    navigation_raster_measurements: bees_sim::navigation_runtime::NavigationRasterMeasurements,
    #[serde(default)]
    navigation_search_measurements: bees_sim::navigation_search::NavigationSearchWork,
    reinforcement_idle_ticks_skipped: u64,
    reinforcement_wakeup_scans: u64,
    #[serde(default)]
    reinforcement_routes: bees_gameplay::level_rules::NativeReinforcementRouteMeasurements,
    remaining_reinforcements: Vec<crate::reinforcements::ReinforcementWaveIdentity>,
}

#[derive(Debug)]
pub enum NativePolicySourceLedgerRestoreError {
    InvalidVersion,
    InvalidSide,
    InvalidPolicyAgents,
    InvalidPlayerOwnership,
    InvalidScriptedState,
    InvalidReinforcementQueue,
    InvalidTimer,
    Fleet(crate::fleet_inventory::NativeFleetRestoreError),
}

pub struct NativePolicySourceLedgerPrepared {
    fleet: NativeFleetInventory,
    authored_ships: HashMap<i64, AuthoredShipPerception>,
    effective_vision: HashMap<i64, NativeSourceVision>,
    agents: HashMap<i64, AuthoredPolicyAgent>,
    policy_side_representative: HashMap<i32, i64>,
    dynamic_policy_ships: HashSet<i64>,
    retired_policy_pending: Vec<i64>,
    recycled_group_agent_ids: BTreeMap<i32, BTreeSet<u64>>,
    next_dynamic_group_agent_id: u64,
    player: NativeSourcePlayerInputs,
    hivemind_active: Option<bool>,
    hivemind_squads: HashMap<SquadLifetime, bees_gameplay::level_host::NativeHiveMindSquadSource>,
    pluto_finale_positions: Option<HashMap<i64, Vec2>>,
    queen_controller_measurements: NativeQueenControllerMeasurements,
    exploration: BTreeMap<i32, TeamExplorationGrid>,
    scripted_queues: Vec<scripted::NativeScriptedQueueState>,
    scripted_counts: NativeScriptedQueueMeasurements,
    scripted_retry_ticks: u64,
    chase_elapsed_seconds: f32,
    chase_measurements: NativePlayerChaseMeasurements,
    navigation_worker_counts: NativeNavigationWorkerMeasurements,
    navigation_raster_measurements: bees_sim::navigation_runtime::NavigationRasterMeasurements,
    navigation_search_measurements: bees_sim::navigation_search::NavigationSearchWork,
    reinforcement_idle_ticks_skipped: u64,
    reinforcement_wakeup_scans: u64,
    reinforcement_routes: bees_gameplay::level_rules::NativeReinforcementRouteMeasurements,
    remaining_reinforcements: std::collections::VecDeque<Arc<crate::reinforcements::ReinforcementWave>>,
}

impl NativePolicyOnlyMetadata {
    pub fn reinforcement_wakeup_measurements(&self) -> (u64, u64) {
        (self.reinforcement_idle_ticks_skipped, self.reinforcement_wakeup_scans)
    }

    pub(crate) fn stored_formation_offset(&self, ship_id: i64) -> Option<Vec2> {
        self.player.ships.get(&ship_id).map(|data| data.offset)
    }

    pub fn configure_decision_periods_by_model_slot(
        &mut self, periods: BTreeMap<u32, NonZeroU32>,
    ) -> Result<(), PolicyOnlyMetadataError> {
        let available = self.agents.values()
            .map(|agent| agent.route.model_slot)
            .collect::<BTreeSet<_>>();
        if periods.keys().any(|slot| !available.contains(slot)) {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        self.decision_period_by_model_slot = periods;
        Ok(())
    }

    fn decision_period_for_policy_ship(&self, ship_id: i64) -> Option<NonZeroU32> {
        let slot = self.agents.get(&ship_id)?.route.model_slot;
        self.decision_period_by_model_slot.get(&slot).copied()
    }

    pub fn configured_decision_period_for_agent(&self, ship_id: i64) -> Option<NonZeroU32> {
        self.decision_period_for_policy_ship(ship_id)
    }

    /// Original Pluto II gives the first Scout input authority while
    /// withholding the three other source squads. Physical combat,
    /// HiveMind ownership and FleetShip identities remain unchanged.
    pub fn configure_pluto_tutorial_controls(
        &mut self, scout: SquadLifetime, others: Vec<SquadLifetime>,
    ) {
        self.pluto_tutorial_locked = others;
        for owner in &self.pluto_tutorial_locked {
            if *owner != scout {
                if let Some(permission) = self.player.squads.get_mut(owner) {
                    permission.can_accept_input = false;
                }
            }
        }
        if let Some(permission) = self.player.squads.get_mut(&scout) {
            permission.can_accept_input = true;
        }
    }

    pub fn set_campaign_codex(
        &mut self,
        source: Option<(i32, [bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])>,
    ) {
        self.campaign_codex = source;
    }

    /// One real Level's long-lived FleetShip and mission progress, with no
    /// duplicate physical health or inferred command result.
    pub fn source_ledger_checkpoint(&self) -> NativePolicySourceLedgerCheckpoint {
        NativePolicySourceLedgerCheckpoint {
            schema_version: 4,
            fleet: self.fleet.checkpoint(),
            authored_ships: self.authored_ships.clone(),
            effective_vision: self.effective_vision.clone(),
            agents: self.agents.clone(),
            policy_side_representative: self.policy_side_representative.clone(),
            dynamic_policy_ships: self.dynamic_policy_ships.clone(),
            retired_policy_pending: self.retired_policy_pending.clone(),
            recycled_group_agent_ids: self.recycled_group_agent_ids.clone(),
            next_dynamic_group_agent_id: self.next_dynamic_group_agent_id,
            decision_period_by_model_slot: Some(self.decision_period_by_model_slot.clone()),
            player: NativePlayerSourceCheckpoint::capture(&self.player, &self.hivemind_squads),
            hivemind_active: self.hivemind_active,
            pluto_finale_positions: self.pluto_finale_positions.clone(),
            queen_controller_measurements: self.queen_controller_measurements,
            exploration: self.sides.iter().map(|(&side, value)|
                (side, value.exploration.clone())
            ).collect(),
            scripted_queues: self.scripted_queues.clone(),
            scripted_counts: self.scripted_counts,
            scripted_retry_ticks: self.scripted_retry_ticks,
            chase_elapsed_seconds: self.chase_elapsed_seconds,
            chase_measurements: self.chase_measurements,
            navigation_worker_counts: self.navigation_worker_counts,
            navigation_raster_measurements: self.navigation.raster_measurements(),
            navigation_search_measurements: self.navigation.search_measurements(),
            reinforcement_idle_ticks_skipped: self.reinforcement_idle_ticks_skipped,
            reinforcement_wakeup_scans: self.reinforcement_wakeup_scans,
            reinforcement_routes: self.reinforcement_routes,
            remaining_reinforcements: self.reinforcements.iter()
                .map(|wave| wave.identity()).collect(),
        }
    }

    /// Stage before any World, FleetShip or Level owner is changed.
    pub fn prepare_source_ledger_recovery(
        &self, mut saved: NativePolicySourceLedgerCheckpoint,
    ) -> Result<NativePolicySourceLedgerPrepared, NativePolicySourceLedgerRestoreError> {
        use NativePolicySourceLedgerRestoreError as Error;
        if saved.schema_version != 4 {
            return Err(Error::InvalidVersion);
        }
        // The run setup is authoritative for this immutable routing policy.
        // Older schema-4 checkpoints omit the field and keep using the
        // current setup; checkpoints that do contain it must match exactly.
        if saved.decision_period_by_model_slot.as_ref()
            .is_some_and(|periods| periods != &self.decision_period_by_model_slot) {
            return Err(Error::InvalidPolicyAgents);
        }
        if saved.exploration.len() != self.sides.len() ||
            saved.exploration.iter().any(|(&side, grid)|
                !self.sides.contains_key(&side) || !grid.valid_recovery()
            ) {
            return Err(Error::InvalidSide);
        }
        let source = &self.authored_recovery_roster;
        if source.ships.iter().any(|id|
            !saved.authored_ships.contains_key(id)
        ) || source.agents.iter().any(|id|
            !saved.agents.contains_key(id)
        ) || saved.authored_ships.iter().any(|(&id, source)|
            id <= 0 || !source.valid()
        ) || saved.effective_vision.len() != saved.authored_ships.len() ||
            saved.effective_vision.iter().any(|(&id, vision)|
                !saved.authored_ships.contains_key(&id) ||
                vision.source_sight.is_some_and(|sight| sight < 0) ||
                vision.effective_range < 0 || vision.trigger_range < 0 ||
                vision.fog_radius.is_some_and(|radius|
                    !radius.is_finite() || radius < 0.0
                ) || vision.enabled && (!vision.registered || vision.trigger_range == 0)
            ) {
            return Err(Error::InvalidPolicyAgents);
        }
        let mut group_ids = HashSet::new();
        if saved.next_dynamic_group_agent_id == 0 ||
            saved.agents.iter().any(|(&id, agent)|
                id != agent.ship_id || id <= 0 || agent.side <= 0 ||
                !saved.authored_ships.contains_key(&id) ||
                !self.sides.contains_key(&agent.side) ||
                agent.route.team_id > 1 ||
                [
                    agent.capability.special_resource_fraction,
                    agent.capability.special_cooldown_fraction,
                    agent.capability.special_phase,
                ].iter().any(|v| !v.is_finite()) ||
                agent.capability.ship_mined_tsv < 0 ||
                agent.capability.team_retainable_mined_tsv < 0 ||
                agent.capability.side_starting_tsv < 0 ||
                agent.source_group_agent_id.is_some_and(|value|
                    value == 0 || value >= saved.next_dynamic_group_agent_id ||
                    !group_ids.insert(value)
                ) ||
                agent.parent_carrier_id.is_some_and(|value|
                    !saved.authored_ships.contains_key(&value)
                )
            ) || saved.dynamic_policy_ships.iter().any(|id|
                source.ships.contains(id) || !saved.agents.contains_key(id)
            ) || saved.retired_policy_pending.iter().any(|id|
                !saved.agents.get(id).is_some_and(|agent|
                    saved.dynamic_policy_ships.contains(id) ||
                    agent.source_group_agent_id.is_some()
                )
            ) || saved.recycled_group_agent_ids.iter().any(|(&side, ids)|
                !self.sides.contains_key(&side) ||
                ids.iter().any(|&id|
                    id == 0 || id >= saved.next_dynamic_group_agent_id ||
                    group_ids.contains(&id)
                )
            ) || {
                let mut seen_recycled = HashSet::new();
                saved.recycled_group_agent_ids.values()
                    .flat_map(|ids| ids.iter())
                    .any(|&id| !seen_recycled.insert(id))
            } || saved.policy_side_representative.iter().any(|(&side, &id)|
                !saved.agents.get(&id).is_some_and(|agent| agent.side == side)
            )
        {
            return Err(Error::InvalidPolicyAgents);
        }
        let (player, hivemind_squads) = saved.player.prepare_restore(
            &self.player, &source.formations,
        )?;
        let known_queues: HashMap<_, _> = self.scripted_queues.iter()
            .map(|queue| (queue.owner, queue)).collect();
        let mut unique = HashSet::new();
        for queue in &mut saved.scripted_queues {
            let valid_binding = match (
                self.authored_scripted_queues.get(&queue.owner),
                known_queues.get(&queue.owner),
            ) {
                (None, None) => player.squads.contains_key(&queue.owner) &&
                    queue.valid_queen_minion_recovery(),
                (authored, live) => authored.is_some_and(|plan| queue.restore_target_owners(plan)) ||
                    live.is_some_and(|plan| queue.restore_target_owners(plan)),
            };
            if !valid_binding || !queue.valid_recovery() || !unique.insert(queue.owner) {
                return Err(Error::InvalidScriptedState);
            }
        }
        if !saved.chase_elapsed_seconds.is_finite() ||
            saved.chase_elapsed_seconds < 0.0 ||
            (!saved.scripted_queues.is_empty() && saved.scripted_retry_ticks == 0) {
            return Err(Error::InvalidTimer);
        }
        // A timed wave can deploy before an earlier event-gated wave.
        // The saved pending definitions must be an ordered subsequence of
        // the original mission, independent of this host's current queue.
        let mut expected = saved.remaining_reinforcements.iter().peekable();
        let mut remaining_reinforcements = std::collections::VecDeque::new();
        let mut pluto_combat_released = false;
        for wave in &self.authored_reinforcements {
            if expected.peek().is_some_and(|&identity| wave.identity() == *identity) {
                remaining_reinforcements.push_back(Arc::clone(wave));
                expected.next();
            } else {
                pluto_combat_released |= wave.is_pluto_combat_wave();
            }
        }
        if expected.next().is_some() {
            return Err(Error::InvalidReinforcementQueue);
        }
        // The source queue is authoritative evidence for the original
        // Pluto II combat-release cue. The wave and Stage.ActivateHiveMind
        // change at the same fixed-step boundary. This also recovers older
        // ledgers that did not serialize the mutable Stage flag.
        let hivemind_active = if self.pluto_tutorial_locked.is_empty() {
            if saved.hivemind_active.is_some() &&
                saved.hivemind_active != self.hivemind_active
            {
                return Err(Error::InvalidPlayerOwnership);
            }
            self.hivemind_active
        } else {
            if saved.hivemind_active.is_some_and(|active| active != pluto_combat_released) {
                return Err(Error::InvalidReinforcementQueue);
            }
            Some(pluto_combat_released)
        };
        let fleet = self.fleet.prepare_restore_for_source(
            saved.fleet, |id| source.fleet.contains(&id),
        ).map_err(Error::Fleet)?;
        if saved.authored_ships.keys().any(|id| fleet.get(*id).is_none()) {
            return Err(Error::InvalidPolicyAgents);
        }
        Ok(NativePolicySourceLedgerPrepared {
            fleet,
            authored_ships: saved.authored_ships,
            effective_vision: saved.effective_vision,
            agents: saved.agents,
            policy_side_representative: saved.policy_side_representative,
            dynamic_policy_ships: saved.dynamic_policy_ships,
            retired_policy_pending: saved.retired_policy_pending,
            recycled_group_agent_ids: saved.recycled_group_agent_ids,
            next_dynamic_group_agent_id: saved.next_dynamic_group_agent_id,
            player,
            hivemind_active,
            hivemind_squads,
            pluto_finale_positions: saved.pluto_finale_positions,
            queen_controller_measurements: saved.queen_controller_measurements,
            exploration: saved.exploration,
            scripted_queues: saved.scripted_queues,
            scripted_counts: saved.scripted_counts,
            scripted_retry_ticks: saved.scripted_retry_ticks,
            chase_elapsed_seconds: saved.chase_elapsed_seconds,
            chase_measurements: saved.chase_measurements,
            navigation_worker_counts: saved.navigation_worker_counts,
            navigation_raster_measurements: saved.navigation_raster_measurements,
            navigation_search_measurements: saved.navigation_search_measurements,
            reinforcement_idle_ticks_skipped: saved.reinforcement_idle_ticks_skipped,
            reinforcement_wakeup_scans: saved.reinforcement_wakeup_scans,
            reinforcement_routes: saved.reinforcement_routes,
            remaining_reinforcements,
        })
    }

    pub fn commit_source_ledger_recovery(
        &mut self, staged: NativePolicySourceLedgerPrepared,
    ) {
        self.fleet = staged.fleet;
        self.authored_ships = staged.authored_ships;
        self.effective_vision = staged.effective_vision;
        self.agents = staged.agents;
        self.policy_side_representative = staged.policy_side_representative;
        self.dynamic_policy_ships = staged.dynamic_policy_ships;
        self.retired_policy_pending = staged.retired_policy_pending;
        self.recycled_group_agent_ids = staged.recycled_group_agent_ids;
        self.next_dynamic_group_agent_id = staged.next_dynamic_group_agent_id;
        self.player = staged.player;
        self.hivemind_active = staged.hivemind_active;
        self.hivemind_squads = staged.hivemind_squads;
        self.pluto_finale_positions = staged.pluto_finale_positions;
        self.queen_controller_measurements = staged.queen_controller_measurements;
        for (side, saved) in staged.exploration {
            self.sides.get_mut(&side)
                .expect("validated authored side").exploration = saved;
        }
        self.scripted_queues = staged.scripted_queues;
        self.scripted_counts = staged.scripted_counts;
        self.scripted_retry_ticks = staged.scripted_retry_ticks;
        self.chase_elapsed_seconds = staged.chase_elapsed_seconds;
        self.chase_measurements = staged.chase_measurements;
        self.navigation_worker_counts = staged.navigation_worker_counts;
        // No work remains in flight across the recovered fixed-step
        // boundary; cumulative counters still retain their source values.
        self.navigation_worker_counts.busy_workers = 0;
        self.navigation.restore_measurements_and_invalidate(
            staged.navigation_raster_measurements,
        );
        self.navigation.restore_search_measurements(
            staged.navigation_search_measurements,
        );
        self.reinforcement_idle_ticks_skipped = staged.reinforcement_idle_ticks_skipped;
        self.reinforcement_wakeup_scans = staged.reinforcement_wakeup_scans;
        self.reinforcement_routes = staged.reinforcement_routes;
        self.reinforcements = staged.remaining_reinforcements;
        self.reinforcement_wakeup =
            crate::reinforcements::ReinforcementWakeup::from_waves(&self.reinforcements);
    }

    /// Temporarily select an authenticated peer's authored player side.
    /// The host always clears this after the synchronous command completes.
    /// Source squad permission and live movement ownership still gate input.
    pub fn set_remote_player_side(&mut self, side: Option<i32>) {
        self.remote_player_side = side;
    }

    /// Interactive presentation may dedicate long-lived CPU path workers to
    /// this actual Level. The same CombatWorld still owns each job, route
    /// installation and physics; model-driven headless runs leave this off.
    pub fn enable_navigation_workers(
        &mut self, count: usize,
    ) -> Result<(), NavigationSchedulerError> {
        let workers = NavigationScheduler::new(self.navigation.clearance().grid(), count)?;
        self.navigation_scheduler = Some(workers);
        self.navigation_worker_counts = NativeNavigationWorkerMeasurements::default();
        Ok(())
    }

    /// Admit an authored reinforcement policy binding only at its physical
    /// deployment boundary. The metadata for future ships already exists to
    /// preserve source controller and model identities, but no model actions
    /// or MA-POCA group membership may be activated before a live hull exists.
    pub(crate) fn deferred_policy_participant(
        &self, ship: &crate::scene_builder::NativeAuthoredShip,
        receiving_team: Option<u8>,
    ) -> Result<Option<(i32, Option<u64>)>, &'static str> {
        let Some(policy) = ship.policy else {
            if ship.motion.is_policy_controlled || self.agents.contains_key(&ship.entity_id) {
                return Err("Deferred ordinary ship has an inconsistent policy binding");
            }
            return Ok(None);
        };
        let agent = self.agents.get(&ship.entity_id)
            .ok_or("Deferred policy ship has no authored controller metadata")?;
        if agent.ship_id != ship.entity_id || agent.side != ship.side ||
            agent.frame != policy.frame ||
            agent.controller.movement_disabled_for_team != policy.movement_disabled ||
            receiving_team.is_some_and(|team| agent.route.team_id != team)
        {
            return Err("Deferred policy controller does not match its physical ship");
        }
        // A game can load the same real model without an active reward
        // group. Its ship still binds at deployment; only a training group
        // needs the separately authenticated source participant identity.
        if receiving_team.is_some() && agent.source_group_agent_id.is_none() {
            return Err("Deferred MA-POCA policy lacks a source participant identity");
        }
        Ok(Some((agent.side, agent.source_group_agent_id)))
    }

    /// The staged wave names an authentic future Agent, but that is only
    /// a reservation. At physical deployment prove its current CombatWorld
    /// binding and source route still agree before publishing a group
    /// admission receipt. Nothing is inferred from ship IDs or model slots.
    pub(crate) fn live_deferred_policy_binding(
        &self, world: &CombatWorld, ship_id: i64, side: i32,
        group_agent: u64, team: u8,
    ) -> Result<u64, &'static str> {
        let agent = self.agents.get(&ship_id)
            .ok_or("Deployed policy ship has no authored Agent")?;
        let ship = world.ship(ship_id)
            .ok_or("Deployed policy ship is missing from CombatWorld")?;
        if ship.vitals.is_dead() || ship.side != side ||
            agent.ship_id != ship_id || agent.side != side ||
            agent.route.team_id != team ||
            agent.source_group_agent_id != Some(group_agent) ||
            world.policy_frame(ship_id) != Some(agent.frame) ||
            world.policy_binding_revision(ship_id).is_none()
        {
            return Err("Deployed policy Agent differs from its live physical binding");
        }
        Ok(world.policy_binding_revision(ship_id)
            .expect("validated live policy binding"))
    }

    /// Initial controller routes for the current episode, independent of reward groups.
    pub fn authored_policy_slots_by_side(&self) -> BTreeMap<i32, BTreeSet<u32>> {
        let mut slots = BTreeMap::<i32, BTreeSet<u32>>::new();
        for agent in self.agents.values() {
            slots.entry(agent.side).or_default().insert(agent.route.model_slot);
        }
        slots
    }

    pub fn new(
        bounds: Aabb,
        navigation: NavigationRuntime,
        activate_collision_asteroids: bool,
        fleet: NativeFleetInventory,
        ship_catalog: Arc<ShipAssetCatalog>,
        ships: impl IntoIterator<Item=(i64, AuthoredShipPerception)>,
        vision: impl IntoIterator<Item=(i64, NativeSourceVision)>,
        source_static_discovery_values: HashMap<i64, i32>,
        agents: impl IntoIterator<Item=AuthoredPolicyAgent>,
        sides: impl IntoIterator<Item=AuthoredPolicySide>,
        beacon_templates: HashMap<i64, Arc<NativeBeaconTemplate>>,
        player: NativeSourcePlayerInputs,
    ) -> Result<Self, PolicyOnlyMetadataError> {
        if player.human_side <= 0 || !bounds.min.is_finite() || !bounds.max.is_finite() ||
            bounds.min.x >= bounds.max.x || bounds.min.y >= bounds.max.y {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        let mut authored_ships = HashMap::new();
        for (id, data) in ships {
            if id <= 0 || !data.valid() || fleet.get(id).is_none() {
                return Err(PolicyOnlyMetadataError::InvalidSource);
            }
            if authored_ships.insert(id, data).is_some() {
                return Err(PolicyOnlyMetadataError::DuplicateShip(id));
            }
        }
        let mut effective_vision = HashMap::new();
        for (id, source) in vision {
            if id <= 0 || source.source_sight.is_some_and(|sight| sight < 0) || source.effective_range < 0 ||
                source.trigger_range < 0 ||
                source.fog_radius.is_some_and(|radius| !radius.is_finite() || radius < 0.0) ||
                (source.enabled &&
                    (!source.registered || source.trigger_range == 0)) ||
                !authored_ships.contains_key(&id) ||
                effective_vision.insert(id, source).is_some() {
                return Err(PolicyOnlyMetadataError::InvalidSource);
            }
        }
        if effective_vision.len() != authored_ships.len() ||
            source_static_discovery_values.iter().any(|(&id, &value)|
                id <= 0 || value <= 0
            ) {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        let mut side_map = HashMap::new();
        for side in sides {
            if side.side <= 0 {
                return Err(PolicyOnlyMetadataError::InvalidSource);
            }
            let id = side.side;
            if side_map.insert(id, side).is_some() {
                return Err(PolicyOnlyMetadataError::DuplicateSide(id));
            }
        }
        let mut agent_map = HashMap::new();
        let mut seen_group_agents = std::collections::HashSet::new();
        for agent in agents {
            if agent.ship_id <= 0 || agent.side <= 0 ||
                !agent.capability.special_resource_fraction.is_finite() ||
                !agent.capability.special_cooldown_fraction.is_finite() ||
                !agent.capability.special_phase.is_finite() ||
                agent.capability.ship_mined_tsv < 0 ||
                agent.capability.team_retainable_mined_tsv < 0 ||
                agent.capability.side_starting_tsv < 0 ||
                !authored_ships.contains_key(&agent.ship_id) ||
                !side_map.contains_key(&agent.side) || agent.route.team_id > 1 ||
                agent.parent_carrier_id.is_some_and(|id|
                    !authored_ships.contains_key(&id)
                ) ||
                agent.source_group_agent_id.is_some_and(|id|
                    id == 0 || !seen_group_agents.insert(id)
                ) {
                return Err(PolicyOnlyMetadataError::InvalidSource);
            }
            let id = agent.ship_id;
            if agent_map.insert(id, agent).is_some() {
                return Err(PolicyOnlyMetadataError::DuplicateAgent(id));
            }
        }
        let mut policy_side_representative = HashMap::new();
        for (&id, agent) in &agent_map {
            policy_side_representative.entry(agent.side)
                .and_modify(|old: &mut i64| *old = (*old).min(id))
                .or_insert(id);
        }
        let next_dynamic_group_agent_id = seen_group_agents.iter()
            .copied().max().unwrap_or(0)
            .checked_add(1).ok_or(PolicyOnlyMetadataError::InvalidSource)?;
        if beacon_templates.iter().any(|(id, template)|
            !authored_ships.contains_key(id) || !template.perception.valid()
        ) { return Err(PolicyOnlyMetadataError::InvalidSource); }
        if authored_ships.keys().any(|id| !player.ships.get(id)
            .is_some_and(|data| data.offset.is_finite() && data.clearance >= 0)) ||
            // AI squads can carry the saved ShouldChase value even
            // though Unity arms CheckChase timers only on user squads.
            // Preserve their authored state; the timer checks authority.
            player.chasing.iter().any(|owner|
                !player.squads.contains_key(owner)) ||
            player.matching_speeds.iter().any(|(owner, &speed)|
                !speed.is_finite() || speed < 0.0 ||
                !player.squads.contains_key(owner)) ||
            player.cease_fire.keys().any(|owner|
                !player.squads.contains_key(owner)) ||
            player.squad_colors.keys().any(|owner|
                !player.squads.contains_key(owner)) {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        let authored_recovery_roster = AuthoredRecoveryRoster {
            ships: authored_ships.keys().copied().collect(),
            formations: player.ships.keys().copied().collect(),
            agents: agent_map.keys().copied().collect(),
            fleet: fleet.source_ship_ids().collect(),
        };
        Ok(Self {
            targeting_context: None, remote_player_side: None, activate_mining: None,
            activate_fog_of_war: None, hivemind_active: None, hivemind_initial_delay_seconds: None,
            hivemind_starting_positions: None,
            hivemind_squads: HashMap::new(),
            bounds, navigation, navigation_scheduler: None,
            navigation_worker_counts: NativeNavigationWorkerMeasurements::default(),
            activate_collision_asteroids, fleet,
            decision_period_by_model_slot: BTreeMap::new(),
            campaign_codex: None, campaign_mining_capacity: None,
            pluto_finale_positions: None,
            pluto_tutorial_locked: Vec::new(), ship_catalog,
            authored_ships, effective_vision,
            source_static_discovery_values,
            explorers: Vec::new(),
            agents: agent_map, policy_side_representative,
            dynamic_policy_ships: HashSet::new(),
            retired_policy_pending: Vec::new(),
            recycled_group_agent_ids: BTreeMap::new(),
            next_dynamic_group_agent_id,
            sides: side_map, beacon_templates,
            queen_templates: HashMap::new(),
            queen_controller_measurements: NativeQueenControllerMeasurements::default(),
            player,
            authored_recovery_roster,
            authored_reinforcements: Vec::new(),
            reinforcements: std::collections::VecDeque::new(),
            reinforcement_wakeup: crate::reinforcements::ReinforcementWakeup::default(),
            reinforcement_idle_ticks_skipped: 0,
            reinforcement_wakeup_scans: 0,
            reinforcement_routes: Default::default(),
            authored_scripted_queues: HashMap::new(),
            scripted_queues: Vec::new(),
            scripted_members: Vec::new(),
            scripted_friendlies: Vec::new(),
            scripted_centers: Vec::new(),
            scripted_center_by_owner: HashMap::new(),
            scripted_counts: NativeScriptedQueueMeasurements::default(),
            scripted_retry_ticks: 1,
            chase_elapsed_seconds: 0.0,
            chase_measurements: NativePlayerChaseMeasurements::default(),
        })
    }

    /// Queen YellowJacket templates are installed once from the same
    /// authoritative scene that supplies initial fleet and sight records.
    /// No inferred combat metadata enters the headless training world.
    pub fn install_queen_templates(
        &mut self, templates: HashMap<i64, Arc<NativeQueenTemplate>>,
    ) -> Result<(), PolicyOnlyMetadataError> {
        if templates.iter().any(|(&id, template)|
            !self.authored_ships.contains_key(&id) ||
            !self.effective_vision.contains_key(&id) ||
            !template.physical.valid() || !template.perception.valid() ||
            (self.agents.contains_key(&id) && template.policy_weapon.is_none()) ||
            template.vision.effective_range < 0 ||
            template.vision.trigger_range < 0 ||
            template.vision.enabled &&
                (!template.vision.registered || template.vision.trigger_range == 0)
        ) {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        self.queen_templates = templates;
        Ok(())
    }

    /// A native neural controller owns an actual *side*, not whichever
    /// World happened to contain a model. Preserve the Queen's source
    /// controller first, then select a deterministic same-side route if the
    /// Queen itself is an ordinary ship in a side-wide neural battle.
    /// The metadata retains original routes after ship death, just as the
    /// Unity policy group retains its episode team while reusing agents.
    fn queen_policy_controller(
        &self, world: &CombatWorld, queen_id: i64, side: i32,
        grouped: bool,
    ) -> Option<&AuthoredPolicyAgent> {
        // Source-authored game Queen minions are autonomous unless the
        // Queen's physical minion template also authenticates its neural
        // Bomb observation. The existence of other side/model agents is
        // never permission to invent a YellowJacket policy controller.
        if !self.queen_templates.get(&queen_id)
            .is_some_and(|template| template.policy_weapon.is_some())
        { return None; }
        self.agents.get(&queen_id)
            // In a group-owned episode, a Queen that died this tick
            // retains its old Agent until retirement capture. After
            // that Agent is recycled, do not claim its archived route
            // over a live same-side binding. In ordinary gameplay,
            // keep the original dead-Queen model route behavior.
            .filter(|agent| agent.side == side &&
                (!grouped || world.policy_frame(queen_id).is_some() ||
                    agent.source_group_agent_id.is_some()))
            .or_else(|| self.policy_side_representative.get(&side)
                .filter(|&&id| world.policy_frame(id).is_some())
                .and_then(|id| self.agents.get(id))
                .filter(|agent| agent.side == side))
            .or_else(|| self.agents.values()
                .filter(|agent| agent.side == side &&
                    world.policy_frame(agent.ship_id).is_some())
                .min_by_key(|agent| agent.ship_id))
    }

    /// A rendered Level may change externally authored ship/controller
    /// fields between synchronous inference windows. Exploration itself
    /// is fixed-step owned and must not be independently resampled here.
    pub fn side_mut(&mut self, side: i32) -> Option<&mut AuthoredPolicySide> {
        self.sides.get_mut(&side)
    }

    pub fn agent_mut(&mut self, ship_id: i64) -> Option<&mut AuthoredPolicyAgent> {
        self.agents.get_mut(&ship_id)
    }

    pub fn authored_ship_mut(&mut self, ship_id: i64)
        -> Option<&mut AuthoredShipPerception>
    {
        self.authored_ships.get_mut(&ship_id)
    }
}

impl NativeLevelRewardMetadata for NativePolicyOnlyMetadata {
    fn decision_period_for_agent(&self, ship_id: i64) -> Option<NonZeroU32> {
        self.decision_period_for_policy_ship(ship_id)
    }

    fn register_generated_static_discovery(&mut self, values: &[(i64, i32)]) {
        self.source_static_discovery_values.extend(values.iter().copied());
    }

    fn register_scout_beacons(
        &mut self, world: &CombatWorld, events: &[CombatEvent],
    ) -> Result<(), CombatPerceptionError> {
        for event in events {
            if let CombatEvent::QueenMinionSpawned {
                queen_id, minion_id, parent_fleet_id, ..
            } = event {
                let invalid = || CombatPerceptionError::InvalidAuthoredMetadata;
                let template = self.queen_templates.get(queen_id).ok_or_else(invalid)?;
                let ship = world.ship(*minion_id).ok_or_else(invalid)?;
                if ship.ship_type != 22 ||
                    world.ship_fleet_identity(*queen_id) != Some(*parent_fleet_id) ||
                    world.ship_fleet_identity(*minion_id) != Some(*parent_fleet_id) ||
                    self.authored_ships.contains_key(minion_id) ||
                    self.effective_vision.contains_key(minion_id)
                { return Err(invalid()); }
                let cargo = ship.vitals.mined_cargo();
                self.fleet.register_spawned_ship(NativeFleetShipValue {
                    ship_id: *minion_id, has_persistent_fleet_value: false,
                    minerals_mined_this_level: cargo,
                }).map_err(|_| invalid())?;
                let mut perception = template.perception;
                perception.minerals_mined_this_level = cargo;
                self.authored_ships.insert(*minion_id, perception);
                self.effective_vision.insert(*minion_id, template.vision);
                continue;
            }
            let CombatEvent::ScoutBeaconDropped { scout_id, beacon_id, parent_fleet_id } = event
                else { continue; };
            let invalid = || CombatPerceptionError::InvalidAuthoredMetadata;
            let template = self.beacon_templates.get(scout_id).ok_or_else(invalid)?;
            let ship = world.ship(*beacon_id).ok_or_else(invalid)?;
            if ship.ship_type != template.physical.beacon_asset.ship_type ||
                world.ship_fleet_identity(*scout_id) != Some(*parent_fleet_id) ||
                world.ship_fleet_identity(*beacon_id) != Some(*parent_fleet_id) ||
                self.authored_ships.contains_key(beacon_id) || self.effective_vision.contains_key(beacon_id)
            { return Err(invalid()); }
            let cargo = ship.vitals.mined_cargo();
            self.fleet.register_spawned_ship(NativeFleetShipValue {
                ship_id: *beacon_id, has_persistent_fleet_value: false,
                minerals_mined_this_level: cargo,
            }).map_err(|_| invalid())?;
            let mut perception = template.perception;
            perception.minerals_mined_this_level = cargo;
            self.authored_ships.insert(*beacon_id, perception);
            self.effective_vision.insert(*beacon_id, template.vision);
        }
        Ok(())
    }

    fn register_spawned_policy_ships(
        &mut self, world: &mut CombatWorld,
        events: &mut bees_gameplay::level_events::NativeLevelEventProcessor,
        completed_tick: u64,
    ) -> Result<(), CombatPerceptionError> {
        // Source Agents remain addressable through the previous tick's
        // terminal/retirement capture. The sink has now accepted that
        // physical boundary, so original and dynamic controller slots can
        // both be recycled. Historical FleetShip/command ownership remains.
        for old_id in self.retired_policy_pending.drain(..) {
            let old_agent = self.agents.get_mut(&old_id)
                .ok_or(CombatPerceptionError::InvalidAuthoredMetadata)?;
            let recycled = old_agent.source_group_agent_id.take()
                .map(|group_id| (old_agent.side, group_id));
            if self.dynamic_policy_ships.remove(&old_id) {
                if self.agents.remove(&old_id).is_none() ||
                    self.authored_ships.remove(&old_id).is_none() ||
                    self.effective_vision.remove(&old_id).is_none()
                {
                    return Err(CombatPerceptionError::InvalidAuthoredMetadata);
                }
                // Reclaim the dynamic-only observation and formation
                // records, not the physical fleet/reward history.
                self.player.ships.remove(&old_id);
                self.queen_controller_measurements.retired_policy_routes_reclaimed += 1;
            }
            if let Some((side, group_id)) = recycled {
                self.recycled_group_agent_ids.entry(side)
                    .or_default().insert(group_id);
            }
        }
        // A policy on the OTHER faction must never claim this Queen's
        // children. Game-only Levels remain valid, and mixed scripted vs
        // policy matches need an independent command owner per side.
        if self.queen_templates.is_empty() { return Ok(()); }
        let born: Vec<_> = world.events().iter().filter_map(|event| {
            match event {
                CombatEvent::QueenMinionSpawned { queen_id, minion_id, .. } =>
                    Some((*queen_id, *minion_id)),
                _ => None,
            }
        }).collect();
        let invalid = || CombatPerceptionError::InvalidAuthoredMetadata;
        for (queen_id, minion_id) in born {
            let child = world.ship(minion_id).ok_or_else(invalid)?;
            // Source RequiresPolicyControl skips a ship that died before
            // the next agent-provision pass. Its fleet/reward/roster
            // metadata is still retained for death attribution.
            if child.vitals.is_dead() { continue; }
            let side = child.side;
            // A non-policy faction retains its ordinary physical minions
            // and script/HiveMind/player command ownership. No model route
            // or policy-only Bomb observation is required for that faction.
            let Some(parent_agent) = self.queen_policy_controller(
                world, queen_id, side, events.group_delivery().is_some(),
            ) else {
                self.queen_controller_measurements.ordinary_minions_preserved += 1;
                continue;
            };
            let template = self.queen_templates.get(&queen_id).ok_or_else(invalid)?;
            let bomb = template.policy_weapon.ok_or_else(invalid)?;
            // Unity's group keeps the controller's episode frame after
            // the Queen dies. The live world may already have retired its
            // runtime by the time this newborn is enrolled.
            let frame = parent_agent.frame;
            if world.policy_frame(parent_agent.ship_id)
                .is_some_and(|current| current != frame) {
                return Err(invalid());
            }
            let route = parent_agent.route;
            let mut controller = parent_agent.controller;
            let mut capability = parent_agent.capability;
            capability.special_resource_fraction = 0.0;
            capability.special_cooldown_fraction = 0.0;
            capability.special_phase = 0.0;
            capability.mining_possible = false;
            capability.is_carrier_child = false;
            capability.has_living_parent_carrier = false;
            capability.ship_mined_tsv = 0;
            let bee = side != self.player.human_side;
            let yellow = self.ship_catalog.sprite_size(22).ok_or_else(invalid)?;
            let hive = self.ship_catalog.sprite_size(2).ok_or_else(invalid)?;
            capability.healing_possible =
                bee && yellow.x < hive.x && yellow.y < hive.y;
            capability.warp_possible = !bee;
            // Training has an authenticated MA-POCA group; an ordinary
            // native game can play a trained checkpoint without one. Only
            // group-owned episodes allocate/register an agent identity.
            let recycled = self.recycled_group_agent_ids.get(&side)
                .and_then(|available| available.iter().next().copied());
            let group_id = if let Some(group) = events.group_delivery_mut() {
                if group.team_id(side) != Some(route.team_id) ||
                    (parent_agent.source_group_agent_id.is_none() &&
                        recycled.is_none())
                { return Err(invalid()); }
                Some(recycled.unwrap_or(self.next_dynamic_group_agent_id))
            } else { None };
            if self.agents.contains_key(&minion_id) { return Err(invalid()); }
            let next_group_id = (group_id.is_some() && recycled.is_none())
                .then(|| self.next_dynamic_group_agent_id.checked_add(1)
                    .ok_or_else(invalid)).transpose()?;
            let mut own_weapons = [None; 5];
            let slot = template.physical.minion.special_weapon.slot;
            let mut weapon = bomb;
            weapon.position = world.special_weapon_origin(minion_id)
                .ok_or_else(invalid)?;
            own_weapons[slot] = Some(weapon);
            // The same CombatWorld binds both the policy controller and
            // the real Bomb special. Its roster revision automatically
            // enrolls the ship in the next batched inference cadence.
            world.bind_policy_ship(minion_id, frame,
                controller.movement_disabled_for_team).map_err(|_| invalid())?;
            world.configure_policy_yellow_jacket(minion_id,
                template.physical.minion.special_weapon.power).map_err(|_| invalid())?;
            if capability.healing_possible {
                let px = |value: f32| (value * 8.0).round() as u32;
                world.configure_policy_healing(minion_id, side,
                    [px(yellow.x), px(yellow.y)],
                    [px(hive.x), px(hive.y)]).map_err(|_| invalid())?;
            }
            if capability.warp_possible {
                world.configure_policy_warp(minion_id,
                    self.player.human_side).map_err(|_| invalid())?;
            }
            if let Some(group_id) = group_id {
                let group = events.group_delivery_mut().ok_or_else(invalid)?;
                if recycled.is_some() {
                    if !group.is_registered(side, group_id) {
                        return Err(invalid());
                    }
                } else {
                    group.register_agent(side, group_id).map_err(|_| invalid())?;
                }
                let binding_revision = world.policy_binding_revision(minion_id)
                    .ok_or_else(invalid)?;
                events.record_policy_controller_admitted(
                    completed_tick, minion_id, binding_revision, side, group_id,
                ).map_err(|_| invalid())?;
                if recycled.is_some() {
                    self.recycled_group_agent_ids.get_mut(&side)
                        .ok_or_else(invalid)?.remove(&group_id);
                    self.queen_controller_measurements.recycled_group_agent_bindings += 1;
                } else {
                    self.next_dynamic_group_agent_id =
                        next_group_id.ok_or_else(invalid)?;
                }
            } else {
                self.queen_controller_measurements.ungrouped_policy_minions_bound += 1;
            }
            self.queen_controller_measurements.policy_minions_bound += 1;
            self.agents.insert(minion_id, AuthoredPolicyAgent {
                ship_id: minion_id, side, route, frame, controller, capability,
                source_group_agent_id: group_id,
                parent_carrier_id: None, own_weapons,
            });
            self.dynamic_policy_ships.insert(minion_id);
        }
        // A policy death is journaled with its original binding revision
        // later in this completed step. The controller metadata is needed
        // until the host has delivered that boundary to MA-POCA.
        for event in world.events() {
            if let CombatEvent::ShipDied {
                victim_id, policy_binding_revision: Some(_), ..
            } = event {
                if self.agents.get(victim_id).is_some_and(|agent|
                    self.dynamic_policy_ships.contains(victim_id) ||
                    agent.source_group_agent_id.is_some()
                ) {
                    self.retired_policy_pending.push(*victim_id);
                }
            }
        }
        Ok(())
    }

    fn damage_metadata(&self, ship_id: i64)
        -> Option<bees_sim::rl_shaping::DamageRewardMetadata>
    {
        self.fleet.damage_metadata(ship_id)
    }

    fn current_mined_tsv(&self, ship_id: i64) -> Option<i32> {
        self.fleet.current_mined_tsv(ship_id)
    }

    fn credit_mined_minerals(&mut self, ship_id: i64, amount: i32) -> Option<i32> {
        self.fleet.credit_mined_minerals(ship_id, amount)
    }

    fn retire_mined_credit_on_death(&mut self, ship_id: i64) {
        self.fleet.retire_mined_credit(ship_id);
    }

    fn observe_campaign_cue(
        &mut self, cue: bees_gameplay::campaign_dialogue::CampaignCue,
    ) {
        if cue == bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsScoutSelected {
            for owner in &self.pluto_tutorial_locked {
                if let Some(permission) = self.player.squads.get_mut(owner) {
                    permission.can_accept_input = true;
                }
            }
        } else if cue == bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsCombatReady &&
            !self.pluto_tutorial_locked.is_empty()
        {
            // Original Stage.ActivateHiveMind becomes true only as the
            // real deferred Honeybee/Hornet squads enter combat.
            self.hivemind_active = Some(true);
        } else if cue == bees_gameplay::campaign_dialogue::CampaignCue::PlutoPushbackCombatReady {
            // Pluto III enables the HiveMind only after its introductory
            // dialogue and the source Bee reinforcement wave has arrived.
            self.hivemind_active = Some(true);
        }
    }

    fn sync_campaign_player_permissions(
        &mut self, dialogue: &bees_gameplay::campaign_dialogue::CampaignDialogue,
        roster: &bees_gameplay::squads::NativeSquadRoster,
    ) {
        let briefing_gunship = dialogue.pluto_gunship_under_briefing();
        let command_gunship = dialogue.pluto_gunship_command_handoff();
        for (ship_id, enabled) in dialogue.pluto_anomaly_input_permissions().into_iter().flatten() {
            let Some(owner) = roster.owning_squad(ship_id) else { continue };
            if !roster.get(owner).is_some_and(|squad| squad.side == dialogue.player_side()) {
                continue;
            }
            if let Some(permission) = self.player.squads.get_mut(&owner)
                .filter(|permission| permission.user_controlled)
            {
                let releasing_gunship = !permission.can_accept_input && enabled &&
                    command_gunship == Some(ship_id);
                permission.can_accept_input = enabled;
                if releasing_gunship {
                    self.player.chasing.insert(owner);
                }
                if briefing_gunship == Some(ship_id) {
                    self.player.cease_fire.insert(owner, true);
                }
            }
        }
    }

    fn stage_pluto_finale(
        &mut self, world: &CombatWorld, roster: &NativeSquadRoster, bee_side: i32,
    ) {
        if self.pluto_finale_positions.is_none() {
            self.pluto_finale_positions = Some(
                crate::reinforcements::plan_pluto_finale_positions(self, world, roster, bee_side),
            );
        }
    }

    fn observe_fleet_combat_tick(&mut self, world: &CombatWorld) {
        self.fleet.record_combat_events(world);
    }

    fn campaign_codex_classes(&self) -> Option<(i32, &[bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])> {
        self.campaign_codex.as_ref().map(|(side, classes)| (*side, classes))
    }

    fn campaign_score_snapshot(&self) -> Option<(i32, i64)> {
        self.fleet.campaign_score_snapshot()
    }

    fn player_match_counts(&self) -> Option<(u64, u64, u64)> {
        self.fleet.player_match_counts().map(|row|
            (row.ships_lost, row.ships_returned, row.ships_destroyed_by_player))
    }

    fn opponent_score_snapshot(&self) -> Option<(i32, i64)> {
        self.fleet.opponent_score_snapshot()
    }

    fn opponent_match_counts(&self) -> Option<(u64, u64, u64)> {
        self.fleet.opponent_match_counts().map(|row|
            (row.ships_lost, row.ships_returned, row.ships_destroyed_by_player))
    }

    fn player_loss_types(&self) -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]> {
        self.fleet.player_match_counts().map(|row| row.ships_lost_by_type)
    }

    fn opponent_loss_types(&self) -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]> {
        self.fleet.opponent_match_counts().map(|row| row.ships_lost_by_type)
    }

    fn campaign_mining_capacity(&self) -> Option<u64> {
        self.campaign_mining_capacity
    }

    fn player_minerals_mined(&self) -> Option<u64> {
        self.fleet.player_match_counts().and_then(|row| row.player_minerals_mined)
    }

    fn opponent_minerals_mined(&self) -> Option<u64> {
        self.fleet.opponent_match_counts().and_then(|row| row.player_minerals_mined)
    }

    fn observe_fire_barge_chain_damage(&mut self, killer_ship_id: i64, tsv_loss: i32) {
        self.fleet.record_fire_barge_chain_damage(killer_ship_id, tsv_loss);
    }

    fn collect_hivemind_observers(
        &self, world: &CombatWorld, output: &mut Vec<HiveMindObserver>,
    ) -> Result<(), CombatPerceptionError> {
        if world.ships().len() != world.physics().ships().len() {
            return Err(CombatPerceptionError::MismatchedWorldStorage);
        }
        output.clear();
        for (ship, body) in world.ships().iter()
            .zip(world.physics().ships())
        {
            if ship.entity_id != body.id {
                return Err(CombatPerceptionError::MismatchedWorldStorage);
            }
            if !body.active || ship.vitals.is_dead() ||
                !self.sides.contains_key(&ship.side) {
                continue;
            }
            let source = self.effective_vision.get(&ship.entity_id)
                .ok_or(CombatPerceptionError::MissingEffectiveVision(
                    ship.entity_id
                ))?;
            if source.registered && source.enabled {
                output.push(HiveMindObserver {
                    ship_id: ship.entity_id,
                    effective_range: source.trigger_range,
                    registered: true, enabled: true,
                });
            }
        }
        Ok(())
    }

    fn verified_discovery_reward(
        &self, world: &CombatWorld, sighting: VisionFirstSighting,
    ) -> Result<(RewardDiscoveryKind, i32), CombatPerceptionError> {
        match sighting.kind {
            WorldDiscoveryKind::Ship => {
                let ship = world.ship(sighting.target_id).ok_or(
                    CombatPerceptionError::MissingShip(sighting.target_id)
                )?;
                Ok((RewardDiscoveryKind::EnemyShip, ship.vitals.tsv().max(1)))
            }
            WorldDiscoveryKind::MapObject => {
                let object = world.map_object(sighting.target_id).ok_or(
                    CombatPerceptionError::InvalidAuthoredMetadata
                )?;
                Ok((RewardDiscoveryKind::MapObject, object.max_health.max(1)))
            }
            kind => {
                // A discovered obstacle is rare; linear inspection here
                // avoids retaining a duplicate mutable obstacle ledger
                // or doing hash work per observer candidate.
                let obstacle = world.obstacles().iter()
                    .find(|item| item.entity_id == sighting.target_id)
                    .ok_or(CombatPerceptionError::InvalidAuthoredMetadata)?;
                match (kind, obstacle.kind) {
                    (WorldDiscoveryKind::MiningAsteroid,
                     ObstacleKind::MiningAsteroid) => {
                        let vitals = obstacle.vitals.ok_or(
                            CombatPerceptionError::MissingAsteroidVitals(
                                sighting.target_id,
                            )
                        )?;
                        Ok((RewardDiscoveryKind::MiningAsteroid,
                            vitals.original_health.max(1)))
                    }
                    (WorldDiscoveryKind::Obstacle,
                     ObstacleKind::CollisionAsteroid) =>
                        Ok((RewardDiscoveryKind::CollisionAsteroid,
                            i32::from(obstacle.size_class))),
                    (WorldDiscoveryKind::Obstacle,
                     ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) => {
                        let value = *self.source_static_discovery_values
                            .get(&sighting.target_id)
                            .ok_or(CombatPerceptionError::InvalidAuthoredMetadata)?;
                        Ok((RewardDiscoveryKind::StaticObstacle, value))
                    }
                    _ => Err(CombatPerceptionError::InvalidAuthoredMetadata),
                }
            }
        }
    }

    fn update_observation_memory(
        &mut self, world: &CombatWorld, progress: f32,
    ) -> Result<(), CombatPerceptionError> {
        // No per-tick allocation: reuse one scratch explorer array for the
        // two sides. Every current living ship contributes its real source
        // HiveMindVision range, regardless of policy ownership.
        for side in self.sides.values_mut() {
            update_exploration_from_world(
                world, side.side, self.bounds, progress,
                &mut side.exploration, &mut self.explorers,
                |ship_id| self.effective_vision.get(&ship_id)
                    .map(|vision| vision.effective_range),
            )?;
        }
        Ok(())
    }
}

impl NativeLevelCommandContext for NativePolicyOnlyMetadata {
    fn imported_squad_order(
        &self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime,
    ) -> Result<bees_gameplay::commands::NativeSquadImportOrder, GameCommandError> {
        let own = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        let mut members = Vec::with_capacity(own.members.len());
        let (order_owner, squad_center, formation) = {
            let order = bees_gameplay::level_inputs::native_squad_order_from_catalog(
                world, own, &self.ship_catalog, self.player_formation_options(),
                None, None,
                |ship_id| self.player.ships.get(&ship_id).map(|source| source.offset),
                |ship_id| self.player.ships.get(&ship_id).map(|source| source.clearance),
                &mut members,
            )?;
            (order.owner, order.squad_center, order.formation)
        };
        Ok(bees_gameplay::commands::NativeSquadImportOrder {
            owner: order_owner,
            squad_center,
            formation,
            members,
        })
    }

    fn imported_aggressive_order(
        &self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy_owner: SquadLifetime,
    ) -> Result<bees_gameplay::commands::NativeAggressiveImportOrder, GameCommandError> {
        let own = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        let enemy = self.live_enemy(world, roster, owner, enemy_owner)?;
        let formation = self.player_formation_options();
        let mut members = Vec::with_capacity(own.members.len());
        let (order_owner, targeting, order_enemy, squad_center, formation) = {
            let order = bees_gameplay::level_inputs::native_squad_order_from_catalog(
                world, own, &self.ship_catalog, formation, Some(enemy), None,
                |ship_id| self.player.ships.get(&ship_id).map(|source| source.offset),
                |ship_id| self.player.ships.get(&ship_id).map(|source| source.clearance),
                &mut members,
            )?;
            (order.owner, order.targeting, order.enemy, order.squad_center,
                order.formation)
        };
        Ok(bees_gameplay::commands::NativeAggressiveImportOrder {
            owner: order_owner,
            targeting,
            enemy: order_enemy.ok_or(GameCommandError::InvalidEnemy)?,
            squad_center,
            formation,
            members,
        })
    }

    fn pursuit_weapon_range(&self, ship_id: i64) -> Option<f32> {
        self.authored_ships.get(&ship_id).map(|ship|
            ship.observed_weapons.iter().flatten()
                .map(|weapon| weapon.range).fold(0.0_f32, f32::max)
        )
    }

    fn prepare_player_match_speeds(
        &self, world: &mut CombatWorld, roster: &NativeSquadRoster,
    ) {
        // A child squad can inherit IsMatchingSpeed with CurrentSpeed=0.
        // Keep that setting so point movement leaves its speed alone.
        let settings = self.player.matching_speeds.iter().flat_map(|(&owner, &speed)| {
            roster.get(owner).into_iter().flat_map(move |squad|
                squad.members.iter().map(move |&ship_id| (ship_id, speed)))
        });
        world.prepare_game_match_speeds(settings);
    }

    fn set_command_squad_speed(&mut self, owner: SquadLifetime, speed: f32) {
        if let Some(current) = self.player.matching_speeds.get_mut(&owner) {
            *current = speed;
        }
    }

    fn pluto_scout_moved_from_start(&self, world: &CombatWorld, scout_id: i64, side: i32) -> bool {
        let Some(start) = self.source_faction_start(side) else { return false };
        world.ship_body(scout_id).is_some_and(|body| body.active &&
            (body.motion.position - start).length_squared() > 9.0)
    }

    fn pluto_anomaly_honeybee_spotted(
        &self, world: &CombatWorld, scout_id: i64, honeybee_id: i64,
    ) -> bool {
        // Source Pluto I explicitly raises the first Scout's temporary
        // ProximityCollider sight to 60, then restores its normal sight.
        // CombatWorld uses the original enemy primary hull and a physical
        // collider overlap, shared by playable and headless simulation.
        world.source_scout_or_beacon_contact(scout_id, honeybee_id, 60.0)
    }

    fn uranus_offensive_bumblebee_discovered(
        &self, world: &CombatWorld, player_side: i32, bumblebee_id: i64,
    ) -> bool {
        if world.player_combat_contacts_enemy(player_side, bumblebee_id) {
            return true;
        }
        // The source adds a HumanProximityCollider to every living human
        // Scout in Uranus I, and Beacons already carry their own. Reuse
        // the source sight and actual physical target collider.
        self.effective_vision.iter().any(|(&ship_id, vision)| {
            let Some(observer) = world.ship(ship_id) else { return false };
            if observer.side != player_side ||
                !matches!(observer.ship_type, 18 | bees_sim::ship_assets::BEACON_TYPE) ||
                observer.vitals.is_dead()
            { return false; }
            let Some(sight) = vision.source_sight else { return false };
            let radius = if sight > 0 { sight as f32 } else {
                self.authored_ships.get(&ship_id).map_or(0.0, |source|
                    source.observed_weapons.iter().flatten()
                        .map(|weapon| weapon.range).fold(0.0_f32, f32::max)
                )
            };
            world.source_scout_or_beacon_contact(ship_id, bumblebee_id, radius)
        })
    }

    fn scripted_queue_owns(&self, owner: SquadLifetime) -> bool {
        self.scripted_queues.iter().any(|queue|
            queue.owner == owner && queue.claimed
        )
    }

    fn player_chase_measurements(&self) -> NativePlayerChaseMeasurements {
        self.chase_measurements
    }

    fn advance_scripted_commands(
        &mut self, world: &mut CombatWorld,
        events: &mut bees_gameplay::level_events::NativeLevelEventProcessor,
        random: &mut bees_sim::simulation::RandomStream,
        completed_tick: u64,
        withdrawing_pluto_scout: Option<(i64, bool)>,
    ) -> Result<u64, bees_gameplay::level_events::NativeLevelEventError> {
        self.advance_source_scripted(world, events, random, completed_tick, withdrawing_pluto_scout)
    }

    fn scripted_queue_measurements(
        &self, tick: u64, events: &bees_gameplay::level_events::NativeLevelEventProcessor,
    ) -> NativeScriptedQueueMeasurements {
        self.current_scripted_queue_measurements(tick, events)
    }

    fn next_reinforcement_tick(&self) -> Option<u64> {
        self.reinforcement_wakeup.next_tick
    }

    fn pending_reinforcement_waves(&self) -> usize {
        self.reinforcements.len()
    }

    fn reinforcement_gauges(&self) -> bees_gameplay::level_rules::NativeReinforcementGauges {
        // Source owns the queue. Sample it on status requests only;
        // never walk deferred squads during an ordinary physics tick.
        bees_gameplay::level_rules::NativeReinforcementGauges {
            pending_waves: self.reinforcements.len(),
            pending_squads: self.reinforcements.iter()
                .map(|wave| wave.squad_count()).sum(),
            pending_ships: self.reinforcements.iter()
                .map(|wave| wave.ship_count()).sum(),
            waiting_for_campaign_cue: self.reinforcements.iter()
                .filter(|wave| wave.is_campaign_triggered()).count(),
            waiting_for_ship_death: self.reinforcements.iter()
                .filter(|wave| wave.is_ship_death_triggered()).count(),
            waiting_for_ship_damage: self.reinforcements.iter()
                .filter(|wave| wave.is_ship_damage_triggered()).count(),
            waiting_for_ship_exit: self.reinforcements.iter()
                .filter(|wave| wave.is_ship_exit_triggered()).count(),
            waiting_for_map_object_destruction: self.reinforcements.iter()
                .filter(|wave| wave.is_map_object_death_triggered()).count(),
            waiting_for_mining_asteroid_depletion: self.reinforcements.iter()
                .filter(|wave| wave.is_mining_depletion_triggered()).count(),
            timed_waves: self.reinforcements.iter()
                .filter(|wave| wave.scheduled_tick().is_some()).count(),
            idle_ticks_skipped: self.reinforcement_idle_ticks_skipped,
            wakeup_scans: self.reinforcement_wakeup_scans,
            routes: self.reinforcement_routes,
        }
    }

    fn player_control_gauges(&self, roster: &NativeSquadRoster) -> NativePlayerControlGauges {
        // The source metadata includes authored squads reserved for later
        // reinforcement waves. Only the canonical live roster determines
        // whether a player squad has actually entered the battlefield.
        let player = &self.player;
        let eligible = |owner: &SquadLifetime| roster.get(*owner).is_some() &&
            player.squads.get(owner).is_some_and(|p| p.user_controlled);
        NativePlayerControlGauges {
            active_player_squads: roster.source_order().iter()
                .filter(|&&owner| eligible(&owner)).count(),
            matched_speed_squads: player.matching_speeds.keys()
                .filter(|owner| eligible(owner)).count(),
            chase_enabled_squads: player.chasing.iter()
                .filter(|owner| eligible(owner)).count(),
            locked_on_squads: roster.source_order().iter()
                .filter(|&&owner| player.squads.get(&owner)
                    .is_some_and(|p| p.user_controlled && p.locked_on)).count(),
            cease_fire_known_squads: player.cease_fire.keys()
                .filter(|owner| eligible(owner)).count(),
            cease_fire_enabled_squads: player.cease_fire.iter()
                .filter(|entry| *entry.1 && eligible(entry.0)).count(),
        }
    }

    fn advance_player_chase(
        &mut self, world: &mut CombatWorld,
        events: &mut bees_gameplay::level_events::NativeLevelEventProcessor,
        random: &mut bees_sim::simulation::RandomStream,
        completed_tick: u64, dt_seconds: f32,
    ) -> Result<u64, bees_gameplay::level_events::NativeLevelEventError> {
        self.advance_source_chase(world, events, random, completed_tick, dt_seconds)
    }

    fn player_scout_minion_created(
        &mut self, world: &mut CombatWorld,
        mother: SquadLifetime, child: SquadLifetime, beacon_id: i64,
    ) -> Result<(), GameCommandError> {
        let parent = self.player.squads.get(&mother).copied()
            .ok_or(GameCommandError::InvalidSquad)?;
        let source = *self.player.commands.get(&mother)
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        if self.player.squads.contains_key(&child) ||
            self.player.commands.contains_key(&child) ||
            self.player.ships.contains_key(&beacon_id) ||
            world.ship(beacon_id).is_none() {
            return Err(GameCommandError::InvalidSquad);
        }

        // Scout.CreateMinionSquad copies these exact source fields.
        // Scout.DropBeacon then sets CanAcceptUserInput=false. Inherit
        // read-only state but never grant direct command authority.
        let mut inherited = source;
        inherited.is_carrier_squad = Some(false);
        self.player.squads.insert(child, NativePlayerPermissions {
            user_controlled: parent.user_controlled,
            can_accept_input: false, locked_on: false,
        });
        self.player.commands.insert(child, inherited);
        if let Some(&rgb) = self.player.squad_colors.get(&mother) {
            self.player.squad_colors.insert(child, rgb);
        }
        self.player.ships.insert(beacon_id, NativeSourceFormation {
            offset: Vec2::ZERO, clearance: 0,
        });
        if self.player.chasing.contains(&mother) {
            self.player.chasing.insert(child);
        }
        if self.player.matching_speeds.contains_key(&mother) {
            // Beacon is immobile. Unity's new minion Squad.CurrentSpeed
            // begins at zero even if its inherited IsMatchingSpeed is true.
            self.player.matching_speeds.insert(child, 0.0);
        }
        if let Some(&enabled) = self.player.cease_fire.get(&mother) {
            self.player.cease_fire.insert(child, enabled);
            if world.ship(beacon_id).is_some_and(|ship| !ship.vitals.is_dead()) {
                world.set_ship_cease_fire(beacon_id, enabled)
                    .map_err(GameCommandError::World)?;
            }
        }
        Ok(())
    }

    fn player_queen_minion_created(
        &mut self, world: &mut CombatWorld,
        mother: SquadLifetime, child: SquadLifetime, queen_id: i64,
        minion_id: i64, minion_index: u8,
    ) -> Result<(), GameCommandError> {
        let parent = *self.player.squads.get(&mother)
            .ok_or(GameCommandError::InvalidSquad)?;
        let mut source = *self.player.commands.get(&mother)
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        if self.player.squads.contains_key(&child) ||
            self.player.commands.contains_key(&child) {
            return Err(GameCommandError::InvalidSquad);
        }
        // Queen.CreateMinionSquad copies its source shooting strategy,
        // cease-fire, matching-speed and chase choices. Unlike the Scout
        // Beacon, a Queen's child squad retains ordinary player authority.
        source.is_carrier_squad = Some(false);
        self.player.squads.insert(child, NativePlayerPermissions {
            user_controlled: parent.user_controlled,
            can_accept_input: parent.user_controlled,
            locked_on: false,
        });
        self.player.commands.insert(child, source);
        if let Some(&rgb) = self.player.squad_colors.get(&mother) {
            self.player.squad_colors.insert(child, rgb);
        }
        // Source Squad.Setup creates an ordinary AI-controlled minion
        // Squad, not a passive Scout Beacon. Retain its mother's verified
        // opponent and HiveMind authority, but this wave is mobile even
        // when the mother Queen itself cannot move.
        if let Some(&authority) = self.hivemind_squads.get(&mother) {
            self.hivemind_squads.insert(child,
                bees_gameplay::level_host::NativeHiveMindSquadSource {
                    immobile: false, ..authority
                });
        }
        if self.player.chasing.contains(&mother) {
            self.player.chasing.insert(child);
        }
        if self.player.matching_speeds.contains_key(&mother) {
            self.player.matching_speeds.insert(child, 0.0);
        }
        if let Some(&enabled) = self.player.cease_fire.get(&mother) {
            self.player.cease_fire.insert(child, enabled);
        }
        self.player_queen_minion_added(world, child, queen_id, minion_id, minion_index)?;
        self.enqueue_game_queen_minion(world, child, queen_id, minion_id)
    }

    fn player_queen_minion_added(
        &mut self, world: &mut CombatWorld,
        child: SquadLifetime, queen_id: i64, minion_id: i64, minion_index: u8,
    ) -> Result<(), GameCommandError> {
        let template = self.queen_templates.get(&queen_id)
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        let offset = CombatWorld::queen_minion_formation_offset(minion_index)
            .ok_or(GameCommandError::InvalidSquad)?;
        if !self.player.squads.contains_key(&child) {
            return Err(GameCommandError::InvalidSquad);
        }
        let queen = world.ship(queen_id)
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        if !world.ship(minion_id).is_some_and(|ship|
            ship.ship_type == 22 && ship.side == queen.side) ||
            self.player.ships.contains_key(&minion_id)
        {
            return Err(GameCommandError::InvalidSquad);
        }
        self.player.ships.insert(minion_id, NativeSourceFormation {
            offset, clearance: template.physical.minion.path_clearance,
        });
        if let Some(&enabled) = self.player.cease_fire.get(&child) {
            if world.ship(minion_id).is_some_and(|ship| !ship.vitals.is_dead()) {
                world.set_ship_cease_fire(minion_id, enabled)
                    .map_err(GameCommandError::World)?;
            }
        }
        Ok(())
    }

    fn player_squad_retired(&mut self, owner: SquadLifetime) {
        let before = self.scripted_queues.len();
        self.scripted_queues.retain(|queue| queue.owner != owner);
        self.scripted_counts.queues_cancelled +=
            (before - self.scripted_queues.len()) as u64;
        // A dead source squad cannot reappear under the same lifetime.
        // Drop mutable UI/command preferences without touching original
        // fleet, reward, sight or discovery history.
        self.player.chasing.remove(&owner);
        self.player.matching_speeds.remove(&owner);
        self.player.cease_fire.remove(&owner);
        self.player.squad_colors.remove(&owner);
        self.player.squads.remove(&owner);
        self.player.commands.remove(&owner);
        self.hivemind_squads.remove(&owner);
    }

    fn player_command_finished(&mut self, owner: SquadLifetime) {
        if let Some(permission) = self.player.squads.get_mut(&owner) {
            permission.locked_on = false;
        }
    }

    fn deploy_reinforcements(
        &mut self, world: &mut CombatWorld, events: &mut bees_gameplay::level_events::NativeLevelEventProcessor, tick: u64,
    ) -> Result<(), bees_gameplay::level_rules::NativeLevelStepError> {
        self.activate_reinforcements(world, events, tick)
    }

    fn collect_bomber_contacts(&mut self, world: &CombatWorld, roster: &NativeSquadRoster,
        output: &mut Vec<bees_gameplay::level_rules::NativeBomberContact>,
    ) -> Result<(), GameCommandError> {
        output.clear();
        for &(bomber_id, contacted_target_id) in world.bomber_body_entries() {
            if roster.owning_squad(bomber_id).is_some() && roster.owning_squad(contacted_target_id).is_some() {
                output.push(bees_gameplay::level_rules::NativeBomberContact { bomber_id, contacted_target_id });
            }
        }
        Ok(())
    }

    fn bombing_command_snapshot(&self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime, need_retarget: bool,
    ) -> Result<bees_gameplay::commands::NativeBombingTimerSnapshot, GameCommandError> {
        self.live_bombing_snapshot(world, roster, owner, enemy, need_retarget)
    }

    fn charge_command_snapshot(&self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime, need_retarget: bool,
    ) -> Result<bees_gameplay::commands::NativeChargeTimerSnapshot, GameCommandError> {
        self.live_charge_snapshot(world, roster, owner, enemy, need_retarget)
    }

    fn circle_command_snapshot(&self, world: &mut CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime,
    ) -> Result<bees_gameplay::commands::NativeCircleCommandSnapshot, GameCommandError> {
        self.live_circle_snapshot(world, roster, owner, enemy)
    }

    fn swipe_command_snapshot(&self, world: &mut CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime, need_candidates: bool,
    ) -> Result<bees_gameplay::commands::NativeSwipeCommandSnapshot, GameCommandError> {
        self.live_swipe_snapshot(world, roster, owner, enemy, need_candidates)
    }

    fn aggressive_command_snapshot(&self, world: &mut CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime,
        phase: bees_gameplay::commands::NativeAggressiveSnapshotPhase,
    ) -> Result<bees_gameplay::commands::NativeAggressiveCommandSnapshot, GameCommandError> {
        self.live_aggressive_snapshot(world, roster, owner, enemy, phase)
    }

    fn restored_scripted_bombardments(&self, visit: &mut dyn FnMut(SquadLifetime, i64)) {
        for queue in &self.scripted_queues {
            if let Some(target) = queue.previous_bombardment_target() {
                visit(queue.owner, target);
            }
        }
    }

    fn automatic_weapon_inputs(&self, ship_id: i64,
        roster: &bees_gameplay::squads::NativeSquadRoster,
        commands: &bees_gameplay::commands::NativeSquadCommandDirector,
    ) -> Result<Option<bees_sim::combat_world::NativeAutomaticWeaponInputs>, CombatWorldError> {
        let owner = roster.owning_squad(ship_id).ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
        if let Some(input) = commands.automatic_weapon_input(owner) { return Ok(Some(input)); }
        let source = self.player.commands.get(&owner).ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
        Ok(Some(bees_sim::combat_world::NativeAutomaticWeaponInputs {
            strategy_id: source.shooting.id, has_command: false, command_key: None,
            bombard_map_object: None,
        }))
    }

    fn update_survivor_formation(
        &mut self, _owner: SquadLifetime, offsets: &[SquadMemberOffset],
    ) -> Result<(), GameCommandError> {
        if offsets.iter().any(|entry| !entry.offset.is_finite() ||
            !self.player.ships.contains_key(&entry.ship_id)) {
            return Err(GameCommandError::MissingCombatSnapshot);
        }
        for entry in offsets {
            self.player.ships.get_mut(&entry.ship_id).expect("validated").offset = entry.offset;
        }
        Ok(())
    }
    fn ship_asset_catalog(&self) -> Option<&ShipAssetCatalog> {
        Some(&self.ship_catalog)
    }

    fn navigation_worker_measurements(&self) -> NativeNavigationWorkerMeasurements {
        self.navigation_worker_counts
    }

    fn advance_navigation_for_tick(
        &mut self, world: &mut CombatWorld, completed_tick: u64,
    ) -> Result<u64, CombatWorldError> {
        let Some(scheduler) = self.navigation_scheduler.as_mut() else {
            // Deterministic headless simulation executes the same canonical
            // path requests synchronously with its Level-owned workspace.
            return self.advance_navigation(world);
        };
        // Physics owns all StaticObstacle admissions and integrates any
        // animated static poses. A source geometry revision (or real motion)
        // invalidates its snapshot, not merely the presence of static walls.
        let revision = world.static_navigation_revision();
        // A game/editor adapter can invalidate NavigationRuntime's map
        // workspace without adding an obstacle. The same canonical cache
        // contract handles both this and genuinely animated static bodies.
        let static_dirty = world.static_navigation_needs_refresh(&self.navigation);
        let step = scheduler.pump(
            world, &mut self.navigation, completed_tick, revision, static_dirty,
            self.activate_collision_asteroids,
        ).map_err(|error| match error {
            NavigationSchedulerError::InvalidMap(source) =>
                CombatWorldError::NavigationMap(source),
            NavigationSchedulerError::World(source) => source,
            NavigationSchedulerError::WorkerPanicked =>
                CombatWorldError::NavigationWorkerPanicked,
            NavigationSchedulerError::WorkerProtocol =>
                CombatWorldError::NavigationWorkerProtocol,
            NavigationSchedulerError::WorkerUnavailable |
            NavigationSchedulerError::InvalidWorkerCount |
            NavigationSchedulerError::Spawn(_) =>
                CombatWorldError::NavigationWorkerUnavailable,
        })?;
        let counts = &mut self.navigation_worker_counts;
        counts.launched += step.launched as u64;
        counts.completed += step.completed as u64;
        counts.requeued += step.requeued as u64;
        counts.stale_static_results_requeued += step.stale_static_results_requeued as u64;
        counts.pre_restore_results_discarded += step.pre_restore_results_discarded as u64;
        counts.animated_static_overlap_launches += step.animated_static_overlap_launches as u64;
        counts.redirected += step.redirected as u64;
        counts.discarded += step.discarded as u64;
        counts.clearance_refreshes += u64::from(step.clearance_refreshed);
        counts.waiting_for_static_rebuild_frames +=
            u64::from(step.waiting_for_static_rebuild);
        counts.search_work.merge(step.search_work);
        counts.search_worker_nanos = counts.search_worker_nanos
            .saturating_add(step.search_elapsed.as_nanos());
        counts.longest_search_nanos = counts.longest_search_nanos
            .max(step.longest_search.as_nanos());
        counts.busy_workers = step.busy_workers;
        // Match the synchronous Level counter: every completed path job
        // counts, including results redirected through the live point
        // controller, lifecycle-safe requeues, and discarded results.
        Ok(step.completed as u64)
    }

    fn navigation(&self) -> &NavigationRuntime {
        &self.navigation
    }

    fn navigation_mut(&mut self) -> &mut NavigationRuntime {
        &mut self.navigation
    }

    fn collision_asteroids_enabled(&self) -> bool {
        self.activate_collision_asteroids
    }

    fn initialize_navigation_from_world(
        &mut self, combat: &CombatWorld,
    ) -> Result<(), bees_sim::navigation::NavigationError> {
        self.navigation.refresh_world_static(
            combat.static_navigation_revision(), combat.navigation_geometry_epoch(),
            combat.static_navigation_obstacles(),
        )?;
        Ok(())
    }
}

impl NativeLevelActivationContext for NativePolicyOnlyMetadata {
    fn targeting_context(&self) -> Option<bees_gameplay::squad_targeting::NativeTargetingContext> { self.targeting_context }
    fn targeting_ship_catalog(&self) -> &bees_sim::ship_assets::ShipAssetCatalog { &self.ship_catalog }

    fn source_mining_enabled(&self) -> Option<bool> { self.activate_mining }

    fn source_hivemind_active(&self) -> Option<bool> {
        self.hivemind_active
    }

    fn source_hivemind_initial_delay_seconds(&self) -> Option<i32> {
        self.hivemind_initial_delay_seconds
    }

    fn source_hivemind_starting_position(&self, side: i32) -> Option<Vec2> {
        self.source_faction_start(side)
    }

    fn source_hivemind_squad(
        &self, owner: SquadLifetime, world: &CombatWorld,
        roster: &NativeSquadRoster,
    ) -> Option<bees_gameplay::level_host::NativeHiveMindSquadSource> {
        let source = self.hivemind_squads.get(&owner).copied().or_else(|| {
            // Unity gives each dropped Beacon a real child Squad whose
            // MotherSquad is the Scout's Squad. That child has no independent
            // server OpponentId; it inherits the source identity, while its
            // own live hull decides whether HiveMind may issue commands.
            let squad = roster.get(owner)?;
            let mother = squad.mother_squad?;
            let mut source = self.hivemind_squads.get(&mother).copied()?;
            source.immobile = !squad.members.iter().any(|&ship_id|
                world.ship_body(ship_id).is_some_and(|body| body.motion.mobile)
            );
            Some(source)
        })?;
        let mut source = source;
        if self.scripted_queues.iter().any(|queue|
            queue.owner == owner && queue.claimed
        ) {
            source.hivemind_controlled = false;
        }
        Some(source)
    }

    fn source_strategy_matchup(
        &self, world: &mut CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: Option<SquadLifetime>,
    ) -> Result<Option<bees_gameplay::strategy_matchup::NativeSourceStrategyMatchup>, GameCommandError> {
        bees_gameplay::strategy_matchup::build_source_strategy_matchup(
            world, roster, &self.ship_catalog, owner, enemy,
            |world, own, target| self.source_ship_valid_target(world, own, target),
        )
    }

    fn strategy_inputs(
        &self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: Option<SquadLifetime>,
    ) -> Result<NativeLevelStrategyInputs, GameCommandError> {
        let source = self.player.commands.get(&owner).ok_or(GameCommandError::MissingCombatSnapshot)?;
        let own = roster.get(owner).ok_or(GameCommandError::InvalidSquad)?;
        let max_sight = own.members.iter().try_fold(0, |value, id|
            self.effective_vision.get(id)?.source_sight.map(|sight| value.max(sight)));
        Ok(NativeLevelStrategyInputs {
            formation: self.player_formation_options(), settings: source.settings,
            enemy: enemy.map(|target| self.live_enemy(world, roster, owner, target)).transpose()?,
            scouting: max_sight.map(|sight| bees_gameplay::commands::NativeScoutingContext {
                max_sight: sight as f32, human_side: self.player.human_side,
            }),
        })
    }

    fn stored_formation_offset(
        &self, ship_id: i64,
    ) -> Option<bees_sim::geometry::Vec2> {
        self.player.ships.get(&ship_id).map(|data| data.offset)
    }

    fn current_path_clearance(&self, ship_id: i64) -> Option<i32> {
        self.player.ships.get(&ship_id).map(|data| data.clearance)
    }

    fn collect_bomb_activation(
        &self, world: &CombatWorld, roster: &NativeSquadRoster,
        owner: SquadLifetime, enemy: SquadLifetime,
        weapons: &mut Vec<NativeBombWeapon>,
        enemies: &mut Vec<NativeEnemyTargetStats>,
    ) -> Result<bool, GameCommandError> {
        weapons.clear(); enemies.clear();
        self.live_enemy(world, roster, owner, enemy)?;
        let carrier = self.player.commands.get(&owner).and_then(|source| source.is_carrier_squad)
            .ok_or(GameCommandError::MissingCombatSnapshot)?;
        for &id in &roster.get(owner).ok_or(GameCommandError::InvalidSquad)?.members {
            let spec = world.special_weapon_spec(id).ok_or(GameCommandError::MissingCombatSnapshot)?;
            weapons.push(NativeBombWeapon { ship_id: id, weapon_id: spec.weapon_id, power: spec.power });
        }
        for &id in &roster.get(enemy).ok_or(GameCommandError::InvalidEnemy)?.members {
            enemies.push(world.weapon_target_rank_stats(id)?);
        }
        Ok(carrier)
    }
}

impl NativePlayerAuthority for NativePolicyOnlyMetadata {
    fn player_fleet_ship_was_killed(&self, ship_id: i64) -> bool {
        self.fleet.was_killed(ship_id)
    }

    fn player_ship_battle_statistics(&self, ship_id: i64)
        -> Option<bees_gameplay::player_inputs::NativeShipBattleStatistics>
    {
        let stats = self.fleet.combat_stats(ship_id)?;
        let minerals = self.fleet.get(ship_id)
            .map(|ship| ship.minerals_mined_this_level);
        Some(bees_gameplay::player_inputs::NativeShipBattleStatistics {
            observed_turret_shots: stats.observed_turret_shots,
            source_kills: stats.source_kills,
            enemy_tsv_damage_done: stats.enemy_tsv_damage_done,
            tsv_damage_received: stats.tsv_damage_received,
            minerals_mined_this_level: minerals,
            special_actions_recorded: stats.special_actions_recorded,
            striker_bombs_dropped: stats.striker_bombs_dropped,
            fire_barge_explosions: stats.fire_barge_explosions,
            yellow_jacket_detonations: stats.yellow_jacket_detonations,
            barge_charges_started: stats.barge_charges_started,
            scout_beacons_deployed: stats.scout_beacons_deployed,
            queen_minions_spawned: stats.queen_minions_spawned,
        })
    }

    fn player_fog_of_war_enabled(&self) -> bool {
        self.activate_fog_of_war == Some(true)
    }

    fn player_viewer_side(&self) -> Option<i32> {
        self.remote_player_side.or_else(|| self.targeting_context
            .filter(|source| source.has_player && source.user_side > 0)
            .map(|source| source.user_side))
    }

    fn player_human_side(&self) -> Option<i32> {
        matches!(self.player.human_side, 1 | 2).then_some(self.player.human_side)
    }

    fn source_faction_start(&self, side: i32) -> Option<Vec2> {
        let index = usize::try_from(side.checked_sub(1)?).ok()?;
        self.hivemind_starting_positions?.get(index).copied()
    }

    fn pluto_finale_ship_position(&self, ship_id: i64) -> Option<Vec2> {
        self.pluto_finale_positions.as_ref()?.get(&ship_id).copied()
    }

    fn player_fog_vision_radius(&self, ship_id: i64) -> Option<f32> {
        // New source snapshots capture the Create-time mask radius
        // directly. Older snapshots have only the static effective sight,
        // which is the best available approximation. Beacons acquire
        // source vision through the same authoritative registration.
        self.effective_vision.get(&ship_id)
            .map(|vision| vision.fog_radius.unwrap_or(vision.effective_range as f32))
    }

    fn weapon_obstacles_enabled(&self) -> Option<bool> { Some(self.player.has_obstacles) }
    fn player_permissions(&self, owner: SquadLifetime) -> Option<NativePlayerPermissions> {
        self.player.squads.get(&owner).copied()
    }
    fn player_carrier_squad(&self, owner: SquadLifetime) -> Option<bool> {
        self.player.commands.get(&owner).and_then(|source| source.is_carrier_squad)
    }
    fn player_shooting_strategy(&self, owner: SquadLifetime)
        -> Option<bees_hivemind::protocol::StrategyIdentity>
    {
        self.player.commands.get(&owner).map(|command| command.shooting)
    }
    fn player_should_chase(&self, owner: SquadLifetime) -> bool {
        self.player.chasing.contains(&owner)
    }
    fn player_matched_speed(&self, owner: SquadLifetime) -> Option<f32> {
        self.player.matching_speeds.get(&owner).copied()
    }
    fn player_cease_fire(&self, owner: SquadLifetime) -> Option<bool> {
        self.player.cease_fire.get(&owner).copied()
    }
    fn player_squad_color_rgb(&self, owner: SquadLifetime) -> Option<[u8; 3]> {
        self.player.squad_colors.get(&owner).copied()
    }
}

impl NativeLevelPlayerContext for NativePolicyOnlyMetadata {
    fn set_player_cease_fire(&mut self, owner: SquadLifetime,
        enabled: bool,
    ) -> Result<(), GameCommandError> {
        if !self.player.squads.get(&owner)
            .is_some_and(|permission|
                permission.user_controlled && permission.can_accept_input) {
            return Err(GameCommandError::InvalidSquad);
        }
        self.player.cease_fire.insert(owner, enabled);
        Ok(())
    }

    fn set_player_matched_speed(&mut self, owner: SquadLifetime,
        speed: Option<f32>,
    ) -> Result<(), GameCommandError> {
        if !self.player.squads.get(&owner)
            .is_some_and(|permission|
                permission.user_controlled && permission.can_accept_input)
            || speed.is_some_and(|s| !s.is_finite() || s < 0.0) {
            return Err(GameCommandError::InvalidSquad);
        }
        match speed {
            Some(speed) => { self.player.matching_speeds.insert(owner, speed); }
            None => { self.player.matching_speeds.remove(&owner); }
        }
        Ok(())
    }

    fn set_player_chasing(&mut self, owner: SquadLifetime, chasing: bool)
        -> Result<(), GameCommandError> {
        if !self.player.squads.get(&owner)
            .is_some_and(|permission| permission.user_controlled &&
                permission.can_accept_input) {
            return Err(GameCommandError::InvalidSquad);
        }
        if chasing { self.player.chasing.insert(owner); }
        else { self.player.chasing.remove(&owner); }
        Ok(())
    }

    fn set_player_locked_on(&mut self, owner: SquadLifetime, locked: bool)
        -> Result<(), GameCommandError> {
        let permission = self.player.squads.get_mut(&owner)
            .ok_or(GameCommandError::InvalidSquad)?;
        if !permission.user_controlled || !permission.can_accept_input {
            return Err(GameCommandError::InvalidSquad);
        }
        permission.locked_on = locked;
        Ok(())
    }

    fn set_player_shooting_strategy(&mut self, owner: SquadLifetime,
        shooting: bees_hivemind::protocol::StrategyIdentity,
    ) -> Result<(), GameCommandError> {
        bees_gameplay::commands::NativeCommandSelection::validate_shooting(shooting)?;
        self.player.commands.get_mut(&owner)
            .ok_or(GameCommandError::MissingCombatSnapshot)?.shooting = shooting;
        Ok(())
    }

    fn player_command_inputs(&self, owner: SquadLifetime)
        -> Result<bees_gameplay::player_inputs::NativePlayerCommandInputs, GameCommandError>
    {
        self.player.commands.get(&owner).copied()
            .ok_or(GameCommandError::MissingCombatSnapshot)
    }

    fn player_formation_options(&self) -> SquadFormationOptions {
        SquadFormationOptions { map_bounds: self.bounds,
            has_obstacles: self.player.has_obstacles, can_override_bounds: false }
    }

    fn cancel_player_scripted_queue(&mut self, owner: SquadLifetime)
        -> Result<(), GameCommandError>
    {
        // Unity FinalizeUserCommand clears all pending scripted commands
        // before replacing the current command. The shared event director
        // handles finalizing the current scripted command exactly once.
        let before = self.scripted_queues.len();
        self.scripted_queues.retain(|queue| queue.owner != owner);
        self.scripted_counts.queues_cancelled +=
            (before - self.scripted_queues.len()) as u64;
        Ok(())
    }
}

/// Host recovery stages the authored source ledger alongside the real
/// World and Level owners. Every native policy scene uses this same source
/// owner: there is no substitute registry in gameplay, training or replay.
impl crate::runtime::NativeHostRecoverableMetadata for NativePolicyOnlyMetadata {
    type Prepared = NativePolicySourceLedgerPrepared;

    fn recovery_metadata_checkpoint(&self) -> Result<serde_json::Value, &'static str> {
        serde_json::to_value(self.source_ledger_checkpoint())
            .map_err(|_| "native authored source ledger cannot be serialized")
    }

    fn prepare_metadata_recovery(
        &self, saved: serde_json::Value,
    ) -> Result<Self::Prepared, &'static str> {
        let snapshot: NativePolicySourceLedgerCheckpoint = serde_json::from_value(saved)
            .map_err(|_| "invalid native authored source ledger format")?;
        self.prepare_source_ledger_recovery(snapshot)
            .map_err(|_| "native authored source ledger failed recovery preflight")
    }

    fn validate_staged_level(
        &self,
        prepared: &Self::Prepared,
        level: &bees_gameplay::level_rules::NativeLevelRecoveryPrepared,
    ) -> Result<(), &'static str> {
        use bees_sim::combat_world::CombatRecoveryView;
        let combat = level.staged_combat();
        let roster = level.staged_roster();
        if let Some(positions) = &prepared.pluto_finale_positions {
            let Some(dialogue) = level.staged_dialogue().filter(|dialogue|
                dialogue.current().1 == bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyVictory
            ) else {
                return Err("native finale placement has no recovered Pluto victory");
            };
            let bee_side = 3 - dialogue.player_side();
            if positions.iter().any(|(&id, point)|
                !point.is_finite() || !combat.ship(id).is_some_and(|ship| ship.side == bee_side)
            ) {
                return Err("native finale placement does not match recovered ships");
            }
        }
        let mut deferred_squads = HashSet::new();
        let mut pending = prepared.remaining_reinforcements.iter().peekable();
        for wave in &self.authored_reinforcements {
            let awaits_deployment = pending.peek().is_some_and(|next| Arc::ptr_eq(wave, next));
            if !wave.matches_recovered_ships(combat, awaits_deployment) {
                return Err("native reinforcement queue disagrees with recovered ship ownership");
            }
            if awaits_deployment {
                deferred_squads.extend(wave.squad_owners());
                pending.next();
            }
        }
        if roster.source_order().iter().chain(&deferred_squads).any(|owner|
            !prepared.player.squads.contains_key(owner)
        ) || prepared.player.squads.keys().any(|owner|
            roster.get(*owner).is_none() && !deferred_squads.contains(owner)
        ) {
            return Err("native player commands do not match recovered squad ownership");
        }
        // Originally imported policy participants may be deferred. Only
        // source-created children, not-yet-retired dynamic controllers,
        // and dynamically added physical metadata must be in this saved
        // World. Historical dead children still have original ship slots.
        let dynamic_agent = |id: i64| {
            combat.ship(id).is_some_and(|ship|
                prepared.agents.get(&id).is_some_and(|agent|
                    agent.side == ship.side
                )
            )
        };
        let source = &self.authored_recovery_roster;
        if prepared.dynamic_policy_ships.iter().any(|&id| !dynamic_agent(id)) ||
            prepared.agents.keys().filter(|id| !source.agents.contains(id))
                .any(|&id| !dynamic_agent(id)) ||
            prepared.authored_ships.keys().filter(|id|
                !source.ships.contains(id)
            ).any(|&id| combat.ship(id).is_none()) ||
            prepared.player.ships.keys().filter(|id|
                !source.formations.contains(id)
            ).any(|&id| combat.ship(id).is_none()) ||
            prepared.fleet.source_ship_ids().any(|id|
                !source.fleet.contains(&id) && combat.ship(id).is_none())
        {
            return Err("native source ship records do not match recovered physical ships");
        }
        Ok(())
    }

    fn commit_metadata_recovery(&mut self, prepared: Self::Prepared) {
        self.commit_source_ledger_recovery(prepared);
    }
}

impl NativeLevelObservationContext for NativePolicyOnlyMetadata {
    type Error = PolicyOnlyMetadataError;

    fn group_agent_for_ship(&self, ship_id: i64)
        -> Result<Option<u64>, Self::Error>
    {
        Ok(self.agents.get(&ship_id)
            .ok_or(PolicyOnlyMetadataError::MissingAgent(ship_id))?
            .source_group_agent_id)
    }

    fn route_for_agent(&self, ship_id: i64)
        -> Result<NativePolicyRoute, Self::Error>
    {
        Ok(self.agents.get(&ship_id)
            .ok_or(PolicyOnlyMetadataError::MissingAgent(ship_id))?.route)
    }

    fn inputs_for_agent<'a>(
        &'a self, _world: &'a CombatWorld, ship_id: i64,
    ) -> Result<NativeLevelPerceptionInputs<'a>, Self::Error> {
        let agent = self.agents.get(&ship_id)
            .ok_or(PolicyOnlyMetadataError::MissingAgent(ship_id))?;
        // The live physical owner, not a stale metadata slot, determines
        // the current policy roster and side. A removed/rebound agent must
        // never receive a trajectory under its previous imported identity.
        let real_ship = _world.ship(ship_id)
            .ok_or(PolicyOnlyMetadataError::InvalidSource)?;
        if real_ship.side != agent.side ||
            real_ship.vitals.is_dead() ||
            // A new physical policy binding may keep the same ship ID
            // but change the authoritative controller frame. Do not
            // encode an observation using the previous Agent's authored
            // movement/vision metadata and silently credit its group.
            _world.policy_frame(ship_id) != Some(agent.frame)
        {
            return Err(PolicyOnlyMetadataError::InvalidSource);
        }
        let side = self.sides.get(&agent.side)
            .ok_or(PolicyOnlyMetadataError::MissingSide(agent.side))?;
        let mut capability = agent.capability;
        let source_parent_carrier_id = _world.policy_striker_carrier(ship_id)
            .or_else(|| _world.drone_carrier(ship_id))
            .unwrap_or(agent.parent_carrier_id);
        // CombatWorld mirrors Carrier.Kill reassignment/clearing, while
        // Unity's policy observation includes only a living Carrier.
        // Project only that live parent into this observation.
        let parent_carrier_id = source_parent_carrier_id.filter(|id| {
            let Some(ship) = _world.ship(*id) else { return false; };
            !ship.vitals.is_dead() &&
                _world.ship_body(*id).is_some_and(|body| body.active)
        });
        capability.has_living_parent_carrier = parent_carrier_id.is_some();
        capability.ship_mined_tsv = self.fleet.get(ship_id)
            .ok_or(PolicyOnlyMetadataError::InvalidSource)?
            .minerals_mined_this_level;
        Ok(NativeLevelPerceptionInputs {
            level_bounds: self.bounds,
            effective_vision_range: self.effective_vision.get(&ship_id)
                .ok_or(PolicyOnlyMetadataError::InvalidSource)?
                .effective_range as f32,
            controller: agent.controller,
            capability,
            parent_carrier_id,
            own_weapons: &agent.own_weapons,
            exploration_last_seen: Some(side.exploration.last_seen()),
        })
    }

    fn authored_ship_perception(
        &self, ship_id: i64,
    ) -> Option<AuthoredShipPerception> {
        let mut ship = *self.authored_ships.get(&ship_id)?;
        ship.minerals_mined_this_level =
            self.fleet.get(ship_id)?.minerals_mined_this_level;
        Some(ship)
    }
}
