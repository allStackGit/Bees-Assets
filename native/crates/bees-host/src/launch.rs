//! Shared launcher for native gameplay, headless rollouts, and evaluation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicI64, Ordering}};
use std::time::{Duration, Instant};

use bees_gameplay::inference::{NativePolicyInference, NativePolicyRoute};
use bees_gameplay::group_rewards::{team_id_for_side, NativeGroupRewardDelivery};
use bees_gameplay::level_host::{NativeLevelObservationContext, NativeLevelStopKind};
use bees_gameplay::squads::SquadRosterError;
use bees_hivemind::session::SquadLifetime;
use bees_host::durable_connection::DurableHiveMindConnection;
use bees_host::socket_worker::{NativeSocketWorker, NativeSocketWorkerError};
use bees_host::socket::{HiveMindSocketError, HiveMindSocketEvent, SetupKind, SetupLevelIdentity};
use bees_host::runtime::{HostNetworkError, NativeHostRuntime, NativeHostSocketEvent};
use bees_host::checkpoint_file::{
    NativeHostCheckpointFile, persist_new_json, persist_new_private_bytes,
};
use bees_host::source_command_scheduler::{NativeSourceCommandScheduler, NativeSourceCommandSchedulerCheckpoint};
use bees_host::policy_only_metadata::NativePolicyOnlyMetadata;
use bees_host::fleet_inventory::{
    NativeFleetStandings, NativeFleetCareerHistory, NativeFleetCombatStats,
};
use bees_host::notification_file::{DurableDiagnosticNotifications, EpisodeEvaluationContext, NativeDiagnosticMeasurements, recover_command_outcomes};
use bees_host::policy_process::{PolicyProcessError, ResidentPolicyProcess};
use bees_host::policy_action_trace::{PolicyActionPlayback, PolicyActionRecorder};
use bees_host::player_trace::{
    NativePlayerInput, NativePlayerTrace, NativeTraceLevel, NativeTraceNetworkEvent,
    NativeTraceAction,
};
use bees_host::world_fingerprint::{physical_world_sha256, gameplay_world_sha256};
use bees_host::presentation::NativeSoftwareRenderer;
use bees_host::scene_assets::NativeSceneAssets;
use bees_host::scene_builder::{NativeAuthoredEntity, NativeAuthoredGroups};
use bees_host::unity_scene_snapshot::{
    NativeExportedPolicyLevelSetup, NativePhysicalScene, NativeLevelLayout,
    NativePurchasedShip, NativeCreatedSquad, NativeSavedSquadTactics, NativeSavedShipPlacement,
    NativeSquadColorSetting, NativeSavedSquadFormation, NativeSquadFormationKind,
};
use bees_sim::asteroid_fragments::FragmentSpawnSettings;
use bees_sim::collision::Aabb;
use bees_sim::control::distinct_team_frames;
use bees_sim::geometry::Vec2;
use bees_sim::policy_batch::{PolicyActionMask, PolicyAgentKey};
use bees_sim::simulation::{DotNetRandom, RandomStream, WorldId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[path = "battle_catalog.rs"]
mod battle_catalog;
#[path = "career_saves.rs"]
mod career_saves;
#[path = "native_profile_backup.rs"]
mod native_profile_backup;
#[path = "terminal_recording.rs"]
mod terminal_recording;
#[path = "unity_library_progress.rs"]
mod unity_library_progress;
#[cfg(feature = "client")]
#[path = "unity_import_menu.rs"]
mod unity_import_menu;
use unity_library_progress::UnityLibraryProgress;
#[path = "unity_fleet_progress.rs"]
mod unity_fleet_progress;
#[cfg(feature = "client")]
#[path = "trained_library.rs"]
mod trained_library;
#[cfg(feature = "client")]
#[path = "recorded_library.rs"]
mod recorded_library;
/// Portable, launcher-owned original game source assets. The headless
/// runner still uses the same session contract without linking a desktop
/// Fleet Builder or its windowing dependencies.
#[derive(Clone, Default)]
struct OriginalGameSources {
    ships: [Vec<Value>; 2],
    mining_asteroid: Option<Value>,
    map_object: Option<Value>,
    stock_physics: Option<StockFreeplayPhysics>,
    stock_carrier_squads: Option<Vec<StockCarrierSquad>>,
}

#[derive(Clone, Copy)]
struct StockFreeplayPhysics {
    collision_rows: [u32; 32],
    asteroid_max_speed_exclusive: u32,
}

#[derive(Clone)]
struct StockCarrierSquad {
    kind: u8,
    offsets: Vec<[f32; 2]>,
}

#[cfg(feature = "client")]
impl OriginalGameSources {
    fn supply_missing_from(&mut self, stock: &Self) {
        for (authored, fallback) in self.ships.iter_mut().zip(&stock.ships) {
            for hull in fallback {
                if !authored.iter().any(|source| source["ship_type"] == hull["ship_type"]) {
                    authored.push(hull.clone());
                }
            }
        }
        if self.mining_asteroid.is_none() {
            self.mining_asteroid.clone_from(&stock.mining_asteroid);
        }
        self.stock_physics = stock.stock_physics;
        self.stock_carrier_squads.clone_from(&stock.stock_carrier_squads);
    }
}

#[cfg(feature = "client")]
#[path = "fleet_builder.rs"]
mod fleet_builder;
#[cfg(feature = "client")]
#[path = "fleet_training.rs"]
mod fleet_training;

#[cfg(feature = "client")]
#[path = "unity_freeplay.rs"]
mod unity_freeplay;
#[cfg(feature = "client")]
#[path = "unity_freeplay_campaign_sources.rs"]
mod unity_freeplay_campaign_sources;
#[cfg(feature = "client")]
#[path = "steam_auth.rs"]
mod steam_auth;

type MinionAllocator = Box<
    dyn FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError> + Send,
>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BoundsConfig {
    min: [f32; 2],
    max: [f32; 2],
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FragmentConfig {
    map_bounds: BoundsConfig,
    half_map_extents: [f32; 2],
    asteroid_max_speed_exclusive: u32,
    training_health_ratio: Option<f32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupParticipantConfig {
    side: i32,
    agent_id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupConfig {
    /// The Unity self-play episode number at the exported initial scene.
    episode_number: u32,
    /// Actual source MA-POCA group identities, not inferred hull IDs.
    participants: Vec<GroupParticipantConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LevelConfig {
    scene: PathBuf,
    world_id: u64,
    level_id: i64,
    seed: Option<u64>,
    episode_seeds: Option<Vec<u64>>,
    #[serde(default)]
    model_slots: HashMap<u8, u32>,
    /// Optional source DecisionRequester periods for policy controllers,
    /// selected by the model slot recorded in the live policy binding.
    #[serde(default)]
    decision_period_by_model_slot: BTreeMap<u32, u32>,
    /// Omit only for a game Level without MA-POCA group rewards.
    groups: Option<GroupConfig>,
    extraction: Option<ExtractionConfig>,
    survival: Option<SurvivalConfig>,
    demolition: Option<DemolitionConfig>,
    escort: Option<EscortConfig>,
    /// Source LevelOptions.HasSquadActionBox; absent means standard native HUD.
    #[serde(default)]
    has_squad_action_box: Option<bool>,
    /// Physical named-hull objective in the shared CombatWorld.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_ship: Option<TargetShipConfig>,
    /// Game-only physical episode deadline. A multi-battle Fish Tank uses
    /// the canonical EpisodeTerminal timeout to turn stalemates into draws;
    /// ordinary one-battle games and MA-POCA sources remain unchanged.
    #[serde(default)]
    game_timeout_seconds: Option<f32>,
    campaign_dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    #[serde(default)]
    reinforcements: Vec<ReinforcementConfig>,
    /// Explicit source mission orders, not autogenerated HiveMind commands.
    #[serde(default)]
    scripted_queues: Vec<ScriptedQueueConfig>,
    /// Optional native-only game geometry/formation edits. Authored collider
    /// assets remain shared with normal playback and headless simulation.
    #[serde(default)]
    native_layout: Option<NativeLevelLayout>,
    /// Optional original LevelOptions.SupplyCapacity for a named player
    /// faction. No arbitrary native default: the scene author must provide
    /// the actual capacity from the original level or challenge.
    #[serde(default)]
    supply_capacity: Option<SourceSupplyCapacity>,
    #[serde(default)]
    freeplay_deployment: Option<FreeplayDeployment>,
    #[serde(default)]
    freeplay_opponent_deployment: Option<FreeplayDeployment>,
    #[serde(default)]
    freeplay_commander_side: Option<i32>,
    /// The original full collision asteroid bodies are spawned inside
    /// CombatWorld before the Level's first navigation/vision snapshot.
    /// Zero preserves prior run files; no separate visual-only asteroids.
    #[serde(default)]
    initial_full_asteroids: u16,
    /// Authoritative source Stage timer for collision asteroids. Missing
    /// means the Level has no timer, not that the game draws fake asteroids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    collision_asteroid_timer:
        Option<bees_gameplay::level_rules::NativeCollisionAsteroidTimerSpec>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScriptedQueueConfig {
    squad_item_id: i64,
    #[serde(default)]
    repeat: bool,
    #[serde(default)]
    activation: ScriptedActivationConfig,
    orders: Vec<ScriptedOrderConfig>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ScriptedActivationConfig {
    #[default]
    Immediate,
    AfterSeconds { seconds: f32 },
    OnDeployment,
    OnArrival,
    OnCampaignCue { cue: bees_host::policy_only_metadata::NativeMissionCue },
    OnShipDestroyed { ship_id: i64 },
    OnShipDamaged { ship_id: i64 },
    OnShipExtracted { ship_id: i64 },
    OnShipWarped { ship_id: i64 },
    OnMapObjectDestroyed { object_id: i64 },
    OnMiningAsteroidDepleted { asteroid_id: i64 },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ScriptedOrderConfig {
    MoveToPoint { destination: [f32; 2] },
    MoveToRandom { #[serde(default)] range: f32 },
    Aggressive { enemy_squad_item_id: i64 },
    AggressiveNearest,
    /// Live source targeting and defensive commands, with the same enemy
    /// lifetime discovery used by existing nearest-squad AI tactics.
    TargetNearestEnemy,
    RetreatNearest,
    BombingNearest,
    ChargeNearest,
    CircleNearest,
    RightSwipeNearest,
    LeftSwipeNearest,
    InAndOutNearest,
    TargetEnemy { enemy_squad_item_id: i64 },
    Retreat { enemy_squad_item_id: i64 },
    CircleSquad { enemy_squad_item_id: i64 },
    RightSwipe { enemy_squad_item_id: i64 },
    LeftSwipe { enemy_squad_item_id: i64 },
    InAndOut { enemy_squad_item_id: i64 },
    BombingRun { enemy_squad_item_id: i64 },
    Charge { enemy_squad_item_id: i64 },
    Guard { friendly_squad_item_id: i64 },
    Patrol { top_left: [f32; 2], bottom_right: [f32; 2] },
    Hold,
    BombardMapObject { target_map_object_id: i64 },
    ClosestFriendly,
    Scouting { max_sight: f32, human_side: i32 },
    Mining { asteroid_id: i64 },
    MiningNearest,
    Heal { beehive_ids: Vec<i64> },
    HealAvailable,
    FullRetreat { warp_gate_id: i64 },
    FullRetreatNearest,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReinforcementConfig {
    /// Preserve legacy timed-wave serialization for existing gameplay
    /// config fingerprints: absent cue fields must not add a null key.
    /// Exactly one activation source is validated before scene setup.
    #[serde(skip_serializing_if = "Option::is_none")]
    after_seconds: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_campaign_cue: Option<bees_host::policy_only_metadata::NativeMissionCue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_ship_destroyed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_ship_damaged: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_ship_extracted: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_ship_warped: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_map_object_destroyed: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    on_mining_asteroid_depleted: Option<i64>,
    /// Repeat an explicitly empty source campaign timer while its story
    /// continues to announce waves after the saved enemy roster is exhausted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repeat_after_seconds: Option<f32>,
    squad_item_ids: Vec<i64>,
    /// Explicit physical starting center (may be outside scene bounds).
    /// Omitted for older captured waves whose ships are already positioned.
    spawn: Option<[f32; 2]>,
    entry: Option<[f32; 2]>,
}

fn extraction_activation_disabled(value: &bool) -> bool { !value }

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExtractionConfig {
    player_side: i32,
    center: [f32; 2],
    half_extents: [f32; 2],
    activation_radius: f32,
    layer: u8,
    #[serde(default)]
    activation_from_center: bool,
    #[serde(default)]
    retreat_on_exit: bool,
    /// Explicit source retreat button activation. Absence preserves
    /// earlier authored native skirmishes and durable configuration IDs.
    #[serde(default, skip_serializing_if = "extraction_activation_disabled")]
    requires_player_activation: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SurvivalConfig {
    defending_side: i32,
    protected_ship_id: i64,
    seconds: f32,
}

/// End the mission on the canonical MapObject's physical destruction,
/// or defend it until the deadline. Never derive success from a dialogue cue.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DemolitionConfig {
    attacking_side: i32,
    target_map_object_id: i64,
    seconds: f32,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TargetShipConfig {
    attacking_side: i32,
    target_ship_id: i64,
}

/// A named mobile ship must reach the existing physical extraction zone
/// before a gameplay/learning Level deadline.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EscortConfig {
    escorting_side: i32,
    escorted_ship_id: i64,
    seconds: f32,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceSupplyCapacity {
    player_side: i32,
    /// Sum of each deployed FleetShip's immutable class MaxTSV, not its
    /// current damage-adjusted combat TSV or mined cargo.
    max_tsv: u64,
    #[serde(default)]
    basis: SupplyCapacityBasis,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SupplyCapacityBasis {
    #[default]
    SavedSquads,
    StartingFleet,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreeplayDeployment {
    side: i32,
    squads: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    donor: Option<FreeplayDonor>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FreeplayFleetSlot {
    Player,
    Opponent,
}

impl FreeplayFleetSlot {
    const ALL: [Self; 2] = [Self::Player, Self::Opponent];

    fn field(self) -> &'static str {
        match self {
            Self::Player => "freeplay_deployment",
            Self::Opponent => "freeplay_opponent_deployment",
        }
    }

    fn asset(self) -> (&'static str, &'static str) {
        match self {
            Self::Player => ("freeplay_fleet", "freeplay-fleet.json"),
            Self::Opponent => ("freeplay_opponent_fleet", "freeplay-opponent-fleet.json"),
        }
    }

    fn deployment(self, level: &LevelConfig) -> Option<&FreeplayDeployment> {
        match self {
            Self::Player => level.freeplay_deployment.as_ref(),
            Self::Opponent => level.freeplay_opponent_deployment.as_ref(),
        }
    }
}

fn freeplay_donor_assets(level: &LevelConfig)
    -> impl Iterator<Item = (FreeplayFleetSlot, &FreeplayDonor)>
{
    FreeplayFleetSlot::ALL.into_iter().filter_map(move |slot|
        slot.deployment(level)?.donor.as_ref().map(|donor| (slot, donor)))
}

fn authored_freeplay_side(source: &NativePhysicalScene) -> Option<i32> {
    source.targeting_context.filter(|context| context.has_player)
        .map(|context| context.user_side)
}

fn effective_freeplay_commander(
    level: &LevelConfig, source: &NativePhysicalScene, opposition: Option<&FreeplayDeployment>,
) -> Option<i32> {
    level.freeplay_commander_side.or_else(|| {
        // Opponent imports carry donor command permissions until the battle
        // installs AI and restores the authored player's authority.
        opposition.filter(|plan| plan.donor.is_some())
            .and_then(|_| authored_freeplay_side(source))
    })
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreeplayDonor {
    sha256: String,
    squads: Vec<i64>,
    layout: Option<NativeLevelLayout>,
}

fn parse_freeplay_donor(
    bytes: &[u8], donor: &FreeplayDonor, side: i32, assets: &NativeSceneAssets,
) -> io::Result<NativePhysicalScene> {
    if format!("{:x}", Sha256::digest(bytes)) != donor.sha256 {
        return Err(invalid("replacement fleet differs from the archived source"));
    }
    let json = std::str::from_utf8(bytes).map_err(|error| contextual("replacement fleet UTF-8", error))?;
    let mut scene = NativePhysicalScene::parse_scene_with_assets(json, assets)
        .map_err(|error| contextual("replacement fleet source", error))?;
    if let Some(layout) = &donor.layout {
        scene.apply_native_layout(layout, assets.box_catalog(), assets.polygon_catalog())
            .map_err(|error| contextual("replacement fleet layout", error))?;
    }
    // Use the requested faction from the frozen starting roster, even
    // when the archived skirmish originally assigned it to the AI.
    if scene.freeplay_deployable_squads(side).is_empty() {
        scene.set_freeplay_commander(side)
            .map_err(|error| contextual("replacement fleet faction", error))?;
    }
    Ok(scene)
}

fn starting_fleet_supply(
    source: &bees_host::unity_scene_snapshot::NativePhysicalScene, side: i32,
) -> io::Result<u64> {
    // LevelConstructor counts the main squads before their Carrier
    // decks are deployed. Each authored hull enters the total once.
    let members = source.source_squads.iter()
        .filter(|squad| squad.side == side && squad.is_carrier_squad != Some(true))
        .flat_map(|squad| squad.members.iter().copied())
        .collect::<HashSet<_>>();
    source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship)
            if members.contains(&ship.entity_id) && !ship.vitals.is_dead() =>
                Some(ship.vitals.max_tsv()),
        _ => None,
    }).try_fold(0_u64, |total, tsv| {
        let tsv = u64::try_from(tsv).map_err(|_| invalid("invalid starting fleet TSV"))?;
        total.checked_add(tsv).ok_or_else(|| invalid("starting fleet supply overflow"))
    })
}

fn allows_freeplay_deployment(level: &LevelConfig, source: &NativePhysicalScene) -> bool {
    level.groups.is_none() && level.campaign_dialogue.is_none() &&
        level.survival.is_none() && level.escort.is_none() && level.target_ship.is_none() &&
        level.reinforcements.is_empty() && source.native_mission().is_none_or(|mission|
            mission.campaign_dialogue.is_none() && mission.survival.is_none() &&
            mission.escort.is_none() && mission.target_ship.is_none() &&
            mission.reinforcements.is_empty() && mission.scripted_queues.is_empty())
}

fn allows_freeplay_faction_switch(level: &LevelConfig, source: &NativePhysicalScene) -> bool {
    allows_freeplay_deployment(level, source) && level.extraction.is_none() &&
        level.demolition.is_none() && source.native_mission().is_none_or(|mission|
            mission.extraction.is_none() && mission.demolition.is_none()) &&
        source.gameplay_sides().into_iter().all(|side|
            source.source_squads.iter().any(|squad| squad.side == side && !squad.members.is_empty()))
}

fn apply_freeplay_commander(
    level: &mut LevelConfig, source: &mut NativePhysicalScene, side: i32,
) -> io::Result<()> {
    if !allows_freeplay_faction_switch(level, source) {
        return Err(invalid("this saved objective retains its authored commander"));
    }
    let former_player = source.source_squads.iter().filter(|squad|
        squad.player_permissions.user_controlled && squad.side != side && !squad.members.is_empty()
    ).map(|squad| squad.item_id).collect::<HashSet<_>>();
    let acquired = source.source_squads.iter().filter(|squad| squad.side == side)
        .map(|squad| squad.item_id).collect::<HashSet<_>>();
    if authored_freeplay_side(source) != Some(side) {
        level.scripted_queues.retain(|queue| !acquired.contains(&queue.squad_item_id));
    }
    add_freeplay_ai_orders(&mut level.scripted_queues, source, &former_player);
    source.set_freeplay_commander(side)
        .map_err(|error| contextual("saved FreePlay commander", error))
}

fn add_freeplay_ai_orders(
    queues: &mut Vec<ScriptedQueueConfig>, source: &NativePhysicalScene, owners: &HashSet<i64>,
) {
    let scripted = queues.iter().map(|queue| queue.squad_item_id)
        .collect::<HashSet<_>>();
    let ships = source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect::<HashMap<_, _>>();
    let has_ore = source.has_initial_mining_field();
    let hive_side = source.gameplay_sides()[0];
    let human_side = source.gameplay_sides()[1];
    let has_hive = ships.values().any(|ship|
        ship.side == hive_side && !ship.vitals.is_dead() &&
        ship.ship_type == bees_sim::combat_world::BEEHIVE_TYPE);
    for squad in source.source_squads.iter().filter(|squad|
        owners.contains(&squad.item_id) && !scripted.contains(&squad.item_id))
    {
        let members = squad.members.iter().filter_map(|id| ships.get(id))
            .filter(|ship| !ship.vitals.is_dead()).collect::<Vec<_>>();
        let scout_sight = members.iter().filter(|ship|
            ship.ship_type == bees_sim::combat_world::SCOUT_TYPE)
            .filter_map(|ship| source.authored_ship_sight(ship.entity_id)).max();
        // Same specialist commands as the source Fleet Builder's AI.
        // Passive installations retain their normal physical turrets.
        let order = if members.iter().any(|ship| ship.ship_type == 0) {
            ScriptedOrderConfig::ChargeNearest
        } else if members.iter().any(|ship| matches!(ship.ship_type, 10 | 19 | 22)) {
            ScriptedOrderConfig::BombingNearest
        } else if has_ore && members.iter().any(|ship|
            bees_sim::combat_world::is_mining_ship_type(ship.ship_type))
        {
            ScriptedOrderConfig::MiningNearest
        } else if let Some(sight) = scout_sight {
            ScriptedOrderConfig::Scouting { max_sight: sight as f32, human_side }
        } else if members.iter().all(|ship| !ship.motion.mobile || ship.turrets.is_empty()) {
            ScriptedOrderConfig::Hold
        } else {
            ScriptedOrderConfig::AggressiveNearest
        };
        let repeat = !matches!(&order, ScriptedOrderConfig::Hold);
        let orders = if has_hive && squad.side == hive_side &&
            matches!(&order, ScriptedOrderConfig::AggressiveNearest)
        {
            vec![ScriptedOrderConfig::HealAvailable, order]
        } else { vec![order] };
        queues.push(ScriptedQueueConfig {
            squad_item_id: squad.item_id, repeat,
            activation: ScriptedActivationConfig::Immediate,
            orders,
        });
    }
}

fn freeplay_queue_references_omission(
    queue: &ScriptedQueueConfig, squads: &HashSet<i64>, ships: &HashSet<i64>,
) -> bool {
    use ScriptedActivationConfig as Activation;
    use ScriptedOrderConfig as Order;
    squads.contains(&queue.squad_item_id) ||
        matches!(queue.activation,
            Activation::OnShipDestroyed { ship_id } | Activation::OnShipDamaged { ship_id } |
            Activation::OnShipExtracted { ship_id } | Activation::OnShipWarped { ship_id }
            if ships.contains(&ship_id)) ||
        queue.orders.iter().any(|order| match order {
            Order::Aggressive { enemy_squad_item_id } | Order::TargetEnemy { enemy_squad_item_id } |
            Order::Retreat { enemy_squad_item_id } | Order::CircleSquad { enemy_squad_item_id } |
            Order::RightSwipe { enemy_squad_item_id } | Order::LeftSwipe { enemy_squad_item_id } |
            Order::InAndOut { enemy_squad_item_id } | Order::BombingRun { enemy_squad_item_id } |
            Order::Charge { enemy_squad_item_id } => squads.contains(enemy_squad_item_id),
            Order::Guard { friendly_squad_item_id } => squads.contains(friendly_squad_item_id),
            Order::Heal { beehive_ids } => beehive_ids.iter().any(|id| ships.contains(id)),
            Order::FullRetreat { warp_gate_id } => ships.contains(warp_gate_id),
            _ => false,
        })
}

fn apply_freeplay_deployments<'a>(
    level: &LevelConfig, source: &mut NativePhysicalScene, assets: &NativeSceneAssets,
    plans: [Option<&FreeplayDeployment>; 2],
    load_donor: impl FnMut(FreeplayFleetSlot, i32, &FreeplayDonor)
        -> io::Result<std::borrow::Cow<'a, NativePhysicalScene>>,
) -> io::Result<HashSet<i64>> {
    apply_freeplay_deployments_with_hulls(level, source, assets, plans, load_donor, |_, _, _| {})
}

fn apply_freeplay_deployments_with_hulls<'a>(
    level: &LevelConfig, source: &mut NativePhysicalScene, assets: &NativeSceneAssets,
    plans: [Option<&FreeplayDeployment>; 2],
    mut load_donor: impl FnMut(FreeplayFleetSlot, i32, &FreeplayDonor)
        -> io::Result<std::borrow::Cow<'a, NativePhysicalScene>>,
    mut record_hull: impl FnMut(FreeplayFleetSlot, i64, i64),
) -> io::Result<HashSet<i64>> {
    let [player, opponent] = plans;
    if !allows_freeplay_deployment(level, source) {
        return Err(invalid("this mission requires its original starting fleet"));
    }
    if let Some(plan) = opponent {
        if authored_freeplay_side(source).is_none_or(|side| side == plan.side) ||
            player.is_some_and(|player| player.side == plan.side) ||
            !allows_freeplay_faction_switch(level, source)
        {
            return Err(invalid("opposing deployment requires a two-faction FreePlay battle"));
        }
    }
    // Keep original identities reserved across both edits. A later donor
    // must never claim an omitted first fleet's squad or physical IDs.
    let original_ids = opponent.map(|_| {
        let squad = source.source_squads.iter().map(|squad| squad.item_id).max().unwrap_or(0);
        let entity = source.entities.iter().map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.entity_id.max(
                ship.special_weapon.map_or(0, |weapon| weapon.weapon_id)),
            _ => entity.entity_id(),
        }).max().unwrap_or(0);
        (squad, entity)
    }).unwrap_or_default();
    let mut removed = HashSet::new();
    let mut ship_ids = HashSet::new();
    let mut retired_queues = HashSet::new();
    let mut reservations = [original_ids; 2];
    for (index, plan) in plans.into_iter().enumerate() {
        let Some(plan) = plan else { continue };
        if plan.squads.is_empty() && plan.donor.is_none() {
            return Err(invalid("choose at least one deployed squad"));
        }
        let opposing = index == 1;
        let (omitted, ships) = source.select_freeplay_squads(plan.side, &plan.squads, opposing)
            .map_err(|error| contextual("FreePlay squad selection", error))?;
        if opposing { retired_queues.extend(omitted.iter().copied()); }
        reservations[index] = (
            omitted.iter().copied().max().unwrap_or(0).max(original_ids.0),
            ships.iter().copied().max().unwrap_or(0).max(original_ids.1),
        );
        removed.extend(omitted);
        ship_ids.extend(ships);
    }
    let scripted_reference = level.scripted_queues.iter().any(|queue|
        !retired_queues.contains(&queue.squad_item_id) &&
            freeplay_queue_references_omission(queue, &removed, &ship_ids));
    if scripted_reference {
        return Err(invalid("an authored order requires one of the omitted squads"));
    }
    for ((slot, plan), reserved) in FreeplayFleetSlot::ALL.into_iter().zip(plans).zip(reservations) {
        let Some(plan) = plan else { continue };
        if let Some(donor) = &plan.donor {
            let fleet = load_donor(slot, plan.side, donor)?;
            source.install_saved_freeplay_fleet(
                fleet.as_ref(), plan.side, &donor.squads, assets, reserved,
                |template, deployed| record_hull(slot, template, deployed),
            ).map_err(|error| contextual("replacement fleet placement", error))?;
        }
        if starting_fleet_supply(source, plan.side)? == 0 {
            return Err(invalid("a saved deployment needs living ships"));
        }
    }
    Ok(retired_queues)
}

fn load_saved_freeplay_donor(
    root: &Path, slot: FreeplayFleetSlot, plan: &FreeplayDonor, side: i32, assets: &NativeSceneAssets,
) -> io::Result<NativePhysicalScene> {
    let bytes = fs::read(root.join(slot.asset().1))?;
    parse_freeplay_donor(&bytes, plan, side, assets)
}

/// Source SquadMaker.ConfirmStartLevel rejects squads whose living
/// FleetShip base TSV exceeds LevelOptions.SupplyCapacity. Evaluate the
/// final selected native roster AFTER saved squad transfers, purchases and
/// combat casualties have been reconciled, before any physics starts.
fn validate_source_supply_capacity(
    source: &bees_host::unity_scene_snapshot::NativePhysicalScene,
    capacity: SourceSupplyCapacity,
) -> io::Result<u64> {
    if !(1..=2).contains(&capacity.player_side) || capacity.max_tsv == 0 {
        return Err(invalid("invalid original player side or supply capacity"));
    }
    if matches!(capacity.basis, SupplyCapacityBasis::StartingFleet) {
        let used = starting_fleet_supply(source, capacity.player_side)?;
        if used > capacity.max_tsv {
            return Err(invalid(format!(
                "starting fleet supply {used} exceeds the saved level cap {}", capacity.max_tsv,
            )));
        }
        return Ok(used);
    }
    let used = deployed_saved_squad_supply(source, capacity.player_side)?;
    if used > capacity.max_tsv {
        return Err(invalid(format!(
            "deployed player supply {used} exceeds authored cap {}; leave excess squads out of the deployment or move hulls to Reserve before launching",
            capacity.max_tsv,
        )));
    }
    Ok(used)
}

fn deployed_saved_squad_supply(source: &NativePhysicalScene, side: i32) -> io::Result<u64> {
    let ships = source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect::<HashMap<_, _>>();
    let mut selected_fleet_ids = HashSet::new();
    let mut used = 0_u64;
    for squad in source.source_squads.iter().filter(|squad|
        squad.side == side &&
        squad.player_permissions.user_controlled &&
        squad.saved_squad_id.is_some()
    ) {
        for &ship_id in &squad.members {
            let ship = ships.get(&ship_id).ok_or_else(||
                invalid("supply capacity squad contains an unknown physical ship"))?;
            if ship.vitals.is_dead() { continue; }
            // A selectable source SavedSquad is made of actual FleetShips.
            // Generated policy minion / Carrier-child groups have no saved
            // identity and are excluded above, not guessed to have zero cost.
            let fleet_id = ship.fleet_ship_id.ok_or_else(||
                invalid("player SavedSquad ship is missing its source FleetShip identity"))?;
            if selected_fleet_ids.insert(fleet_id) {
                used = used.checked_add(u64::try_from(ship.vitals.max_tsv())
                    .map_err(|_| invalid("invalid source FleetShip maximum TSV"))?)
                    .ok_or_else(|| invalid("source deployed supply overflow"))?;
            }
        }
    }
    Ok(used)
}

impl LevelConfig {
    fn validate_seeds(&self, episodes: u32) -> io::Result<()> {
        match (self.seed, &self.episode_seeds) {
            (Some(_), None) => Ok(()),
            (None, Some(seeds)) if seeds.len() == episodes as usize => Ok(()),
            _ => Err(invalid(format!(
                "world {} needs either seed or exactly {episodes} episode_seeds",
                self.world_id,
            ))),
        }
    }

    fn episode_seed(&self, offset: u32) -> u64 {
        match &self.episode_seeds {
            Some(seeds) => seeds[offset as usize],
            None => self.seed.expect("validated seed plan").wrapping_add(u64::from(offset)),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelUpdateConfig {
    /// Earliest completed rollout round at which a model can change.
    /// The runner finishes every live episode first and switches before
    /// recycling them, so benchmark outcomes never mix policy versions.
    at_round: u64,
    manifest: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HiveMindConfig {
    endpoint: String,
    user_id: u64,
    version: f32,
    /// Credentials stay in the environment; never in run files/checkpoints.
    auth_ticket_env: Option<String>,
    #[serde(default)]
    allow_insecure_loopback: bool,
    reconnect_game_id: Option<i64>,
    /// Explicit opt-in: existing network-enabled training runs continue
    /// to use this socket ONLY for StoreCommands unless requested.
    #[serde(default)]
    issue_source_commands: bool,
    #[serde(default = "default_flush_seconds")]
    shutdown_flush_seconds: u32,
}
fn default_flush_seconds() -> u32 { 5 }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PriorOutcomeJournalConfig { run_id: String, path: PathBuf }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeStageConfig {
    /// Symmetric 32-layer physics collision bits, not a guessed all-contact
    /// matrix. Used by every gameplay and RL physics world.
    collision_matrix_rows: [u32; 32],
    /// Exact ordered prefab selection, including meaningful duplicates.
    asteroid_prefab_numbers: Vec<u8>,
    /// Exact Stage.Prefabs lists used when full collision asteroids break.
    #[serde(default)]
    shard_prefab_numbers: Option<Vec<u8>>,
    #[serde(default)]
    piece_prefab_numbers: Option<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunConfig {
    run_id: String,
    stage_name: String,
    #[serde(default)]
    imported_freeplay_fleet: Option<ImportedFreeplayTracking>,
    /// Legacy Unity-exported Stage assets. Omit both when native_stage is
    /// supplied; the same validated collision/asteroid catalogs are used.
    collision_matrix: Option<PathBuf>,
    stage_palette: Option<PathBuf>,
    #[serde(default)]
    native_stage: Option<NativeStageConfig>,
    fragment_spawn: FragmentConfig,
    python: Option<PathBuf>,
    policy_worker: Option<PathBuf>,
    #[serde(default)]
    policy_runtime_sha256: BTreeMap<PathBuf, String>,
    model_manifest: Option<PathBuf>,
    connection_checkpoint: PathBuf,
    /// Exact World/Level/model/journal/launcher continuation transaction.
    /// Omitted for latency-sensitive runs which do not request recovery.
    #[serde(default)]
    host_recovery_checkpoint: Option<PathBuf>,
    notifications: PathBuf,
    policy_capture: Option<PathBuf>,
    rollout_summary: Option<PathBuf>,
    /// Stopped run journals, replayed into the ORIGINAL connection before
    /// starting a new incarnation. No previous world is resumed.
    #[serde(default)]
    recover_notifications: Vec<PathBuf>,
    #[serde(default)]
    recover_outcome_journals: Vec<PriorOutcomeJournalConfig>,
    hivemind: Option<HiveMindConfig>,
    next_squad_item_id: i64,
    broadphase_cell_size: f32,
    decision_period: u32,
    max_rounds: u64,
    #[serde(default)]
    model_updates: Vec<ModelUpdateConfig>,
    #[serde(default = "one_episode")]
    episodes_per_world: u32,
    #[serde(default)]
    fish_tank: bool,
    rounds_per_window: u32,
    /// CPU workers for authoritative physics after one shared model pass.
    /// Omitted or one retains the original serial gameplay path.
    #[serde(default)]
    physics_workers: Option<usize>,
    /// Live local or authenticated remote gameplay may use persistent
    /// path-search CPU threads per Level. Offline training and input replay
    /// retain deterministic synchronous navigation.
    #[serde(default)]
    navigation_workers: Option<usize>,
    status_every_rounds: Option<u64>,
    delivery_every: u32,
    timing_sample_period: Option<u32>,
    levels: Vec<LevelConfig>,
}

/// Launcher-owned state which cannot be reconstructed from World tick alone.
/// Stored atomically inside the same host checkpoint as physical gameplay,
/// the notification prefix and resident model sampling state.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeBattleRecoveryCursor {
    schema_version: u32,
    run_id: String,
    config_sha256: String,
    gameplay_sha256: String,
    source_sha256: Vec<String>,
    rounds: u64,
    elapsed_wall_seconds: f64,
    elapsed_startup_seconds: f64,
    elapsed_execution_seconds: f64,
    next_squad_item_id: i64,
    completed_episodes: Vec<u32>,
    counted_revisions: Vec<Option<u64>>,
    next_model_update: usize,
    network_schedule: Option<NativeSourceCommandSchedulerCheckpoint>,
    network_game_id: Option<i64>,
    #[serde(default)]
    remote_play: Option<bees_host::remote_play::NativeRemotePlayRecoveryCheckpoint>,
    // Input and policy recordings are append-only projections of this same
    // World. Their exact synced prefixes are committed with its cursor.
    #[serde(default)]
    recording: Option<NativeBattleRecordingCursor>,
    segment_start_round: u64,
    segment_baseline: NativeDiagnosticMeasurements,
    segment_generation: u64,
    segment_manifest_sha256: Option<String>,
    next_status_round: u64,
    successful_world_steps: u64,
    successful_policy_rows: u64,
    admission_snapshot_rows: u64,
    admission_snapshot_frames: u64,
    retirement_snapshot_rows: u64,
    retirement_snapshot_frames: u64,
    policy_boundary_capture_nanos: u128,
    parallel_physics_rounds: u64,
    parallel_physics_direct_rounds: u64,
    stage_id_serialized_rounds: u64,
    stage_id_serialized_arenas: u64,
    peak_parallel_physics_workers: usize,
    parallel_physics_worker_nanos: u128,
    map_border_entries: u64,
    map_border_movement_stops: u64,
    map_border_override_skips: u64,
    map_border_lethal_hits: u64,
    map_border_lethal_kills: u64,
    map_border_confinement_corrections: u64,
    map_border_velocity_clamps: u64,
    map_border_unfittable: u64,
    map_border_missing_profiles: u64,
    past_reinforcement_arrivals: bees_gameplay::level_events::NativeReinforcementArrivals,
    past_reinforcement_idle_ticks_skipped: u64,
    past_reinforcement_wakeup_scans: u64,
    past_queen_controllers: bees_host::policy_only_metadata::NativeQueenControllerMeasurements,
}

/// Each recorded file is owned by the host checkpoint through its prefix
/// length and digest, never by a separate replay recovery authority.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeRecordedPrefix {
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeBattleRecordingCursor {
    input_trace: NativeRecordedPrefix,
    policy_actions: Option<NativeRecordedPrefix>,
    last_physical_checkpoint_round: Option<u64>,
    recorded_physical_checkpoints: u64,
    recorded_player_inputs: u64,
    trace_checkpoint_syncs: u64,
    trace_checkpoint_sync_wall_seconds: f64,
    trace_input_syncs: u64,
    trace_input_sync_wall_seconds: f64,
    network_events: u64,
    network_syncs: u64,
    network_sync_wall_seconds: f64,
}

/// Hash each newly synced prefix ONCE, not the full growing trace after
/// every World checkpoint. On rare process recovery the complete committed
/// prefix is rehashed before any trailing uncommitted bytes are discarded.
struct NativeRecordedPrefixHasher {
    hashed_bytes: u64,
    hasher: Sha256,
}

impl NativeRecordedPrefixHasher {
    fn new() -> Self { Self { hashed_bytes: 0, hasher: Sha256::new() } }

    fn capture(&mut self, path: &Path, bytes: u64) -> io::Result<NativeRecordedPrefix> {
        if bytes < self.hashed_bytes {
            return Err(invalid("recording checkpoint moved backwards"));
        }
        let mut reader = fs::File::open(path)?;
        reader.seek(SeekFrom::Start(self.hashed_bytes))?;
        let mut remaining = bytes - self.hashed_bytes;
        let mut buf = [0_u8; 64 * 1024];
        while remaining > 0 {
            let chunk = remaining.min(buf.len() as u64) as usize;
            let n = reader.read(&mut buf[..chunk])?;
            if n == 0 {
                return Err(invalid("recording prefix was truncated before host checkpoint"));
            }
            self.hasher.update(&buf[..n]);
            remaining -= n as u64;
        }
        self.hashed_bytes = bytes;
        Ok(NativeRecordedPrefix {
            bytes, sha256: format!("{:x}", self.hasher.clone().finalize()),
        })
    }

    fn recover(path: &Path, saved: &NativeRecordedPrefix)
        -> io::Result<(fs::File, Self)>
    {
        if saved.bytes == 0 || saved.sha256.len() != 64 ||
            !saved.sha256.bytes().all(|ch|
                ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
        {
            return Err(invalid("invalid durable replay recording boundary"));
        }
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() || metadata.len() < saved.bytes {
            return Err(invalid("native recording is missing its committed prefix"));
        }
        let mut hasher = Self::new();
        let current = hasher.capture(path, saved.bytes)?;
        if current.sha256 != saved.sha256 {
            return Err(invalid("native recording differs from the committed World"));
        }
        // The original host checkpoint is already exclusively leased.
        // Discard only bytes that were written after that committed World.
        let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        file.set_len(saved.bytes)?;
        file.sync_data()?;
        file.seek(SeekFrom::Start(saved.bytes))?;
        Ok((file, hasher))
    }
}

/// Opt-in training recovery batches full World serialization at a coarse
/// interval; a crash replays the uncommitted tail from the last fixed tick.
const TRAINING_RECOVERY_ROUND_INTERVAL: u64 = 4096;
/// Interactive checkpointing must not serialize a large World on every
/// rendered/physics tick. Bound lost work while retaining smooth play.
const GAMEPLAY_RECOVERY_ROUND_INTERVAL: u64 = 256;

fn one_episode() -> u32 { 1 }

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

fn contextual(context: &str, error: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{context}: {error:?}"))
}

fn nonzero(value: u32, field: &str) -> io::Result<NonZeroU32> {
    NonZeroU32::new(value).ok_or_else(|| invalid(format!("{field} must be positive")))
}

fn resolve(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() { path.to_owned() } else { root.join(path) }
}

fn resolve_interpreter(root: &Path, path: &Path) -> PathBuf {
    // One portable authored run can move between Windows and Linux
    // without retaining the source machine's absolute venv executable.
    // The explicit "auto" selection always resolves through the
    // platform's conventional PATH command. Never rewrite model assets
    // or silently change the selected inference device.
    if path == Path::new("auto") {
        return PathBuf::from(if cfg!(windows) { "python" } else { "python3" });
    }
    // Other bare executables also resolve through PATH; explicit relative
    // script paths continue to use the owning run configuration directory.
    if !path.is_absolute() && path.components().count() == 1 {
        path.to_owned()
    } else {
        resolve(root, path)
    }
}

const ARCHIVED_POLICY_WORKER: &str = "native/tools/policy_worker.py";

fn policy_runtime_sources(uses_mlagents: bool) -> io::Result<Vec<PathBuf>> {
    #[derive(Deserialize)]
    struct Sources { worker: Vec<PathBuf>, mlagents: Vec<PathBuf> }
    let mut sources: Sources = serde_json::from_str(include_str!("../../../tools/policy_runtime_sources.json"))?;
    if uses_mlagents { sources.worker.append(&mut sources.mlagents); }
    Ok(sources.worker)
}

fn verify_archived_policy_runtime(root: &Path, config: &RunConfig, uses_mlagents: bool) -> io::Result<()> {
    if config.policy_runtime_sha256.is_empty() { return Ok(()); }
    let sources = policy_runtime_sources(uses_mlagents)?;
    if config.policy_worker.as_deref() != Some(Path::new(ARCHIVED_POLICY_WORKER)) ||
        sources.len() != config.policy_runtime_sha256.len()
    {
        return Err(invalid("archived policy runtime does not match its worker inventory"));
    }
    for relative in sources {
        let expected = config.policy_runtime_sha256.get(&relative)
            .ok_or_else(|| invalid("archived policy runtime lacks a required source"))?;
        let path = replay_asset_path(root, &relative, false)?
            .ok_or_else(|| invalid("archived policy runtime path is unsafe"))?;
        if !fs::symlink_metadata(&path)?.file_type().is_file() ||
            format!("{:x}", Sha256::digest(fs::read(&path)?)) != *expected
        {
            return Err(invalid(format!("archived policy runtime source changed: {}", relative.display())));
        }
    }
    Ok(())
}

fn vec2(coordinates: [f32; 2]) -> Vec2 {
    Vec2::new(coordinates[0], coordinates[1])
}

/// The Stage pool remains one monotonic identity authority when independent
/// worlds retire Beacon minions concurrently on CPU workers.
fn take_stage_item_id(next_id: &AtomicI64) -> Option<i64> {
    next_id.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
        |value| value.checked_add(1)).ok()
}

fn allocate_from_stage(next_id: Arc<AtomicI64>) -> MinionAllocator {
    Box::new(move |mother, _beacon| {
        let item_id = take_stage_item_id(&next_id)
            .ok_or(SquadRosterError::InvalidOwner)?;
        Ok(SquadLifetime {
            level_id: mother.level_id,
            squad_id: item_id,
            lifecycle_id: item_id as u64,
        })
    })
}


fn episode_number(group: &GroupConfig, offset: u32) -> io::Result<u32> {
    group.episode_number.checked_add(offset)
        .ok_or_else(|| invalid("group episode number exhausted"))
}

/// In Unity, the real side-to-MA-POCA team permutation alternates with
/// episode number. A reused physical scene retains ship geometry and source
/// controller identity; only that episode-owned policy routing changes.
/// An INITIAL import must already match the captured source route.
fn bind_group_routes(
    scene: &mut NativePhysicalScene,
    group: &GroupConfig,
    offset: u32,
    verify_source: bool,
    episode_seed: u64,
) -> io::Result<[i32; 2]> {
    let sides = scene.policy_group_sides()
        .map_err(|error| contextual("source policy group sides", error))?;
    let number = episode_number(group, offset)?;
    let movement_by_team = scene.source_policy_group.as_ref()
        .map(|source| source.movement_disabled_by_team);
    // Unity draws one of 12 ordered distinct quarter-turn frame pairs
    // at the beginning of EACH new self-play episode. Initial imports
    // retain the actual Unity frames; subsequent native episodes derive
    // a reproducible pair from this world's episode seed, never a global
    // process RNG. Both teams share one pair across every controlled ship.
    let frames = if verify_source { None } else {
        let mut random = RandomStream::new(
            episode_seed ^ 0x96C3_41A7_7F2D_5E19,
        );
        Some(distinct_team_frames(random.next_below(12) as u8))
    };
    for (&ship_id, binding) in &mut scene.source_policy_bindings {
        let side = scene.entities.iter().find_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.entity_id == ship_id =>
                Some(ship.side),
            _ => None,
        }).ok_or_else(|| invalid(format!(
            "source policy ship {ship_id} has no authored side"
        )))?;
        let team = team_id_for_side(sides[0], sides[1], number, side)
            .map_err(|error| contextual("source group team", error))?;
        if verify_source && team != binding.team_id {
            return Err(invalid(format!(
                "source ship {ship_id} belongs to team {}, not configured self-play episode {number} team {team}",
                binding.team_id,
            )));
        }
        if verify_source && movement_by_team.is_some_and(|flags|
            binding.movement_disabled != flags[usize::from(team)]
        ) {
            return Err(invalid(format!(
                "source ship {ship_id} has mismatched team movement restriction",
            )));
        }
        binding.team_id = team;
        if let Some(flags) = movement_by_team {
            binding.movement_disabled = flags[usize::from(team)];
        }
        if let Some((team0, team1)) = frames {
            binding.frame = if team == 0 { team0 } else { team1 };
        }
    }
    Ok(sides)
}

fn rl_environment_random(seed: u64, arena_index: usize) -> io::Result<DotNetRandom> {
    let arena_index = i32::try_from(arena_index)
        .map_err(|_| invalid("native training arena index exceeds Unity seed range"))?;
    // Port RlOneVsOneScenarioSeed.Derive(root, arenaIndex, EnvironmentStreamSalt)
    // with explicit wrapping so Linux and Windows use the same 32-bit result.
    let derived = ((seed as u32 as i32).wrapping_mul(397) ^ arena_index)
        .wrapping_mul(397) ^ 0x454E_5652;
    Ok(DotNetRandom::new(derived & i32::MAX))
}

fn make_setup(
    config: &RunConfig,
    level: &LevelConfig,
    assets: &NativeSceneAssets,
    period: NonZeroU32,
    next_id: Arc<AtomicI64>,
    seed: u64,
    episode_offset: u32,
    environment_seed: i32,
    sides: [i32; 2],
    remapped_squads: &HashMap<i64, i64>,
) -> io::Result<NativeExportedPolicyLevelSetup<MinionAllocator>> {
    let groups = level.groups.as_ref().map(|group| -> io::Result<NativeAuthoredGroups> {
        let number = episode_number(group, episode_offset)?;
        let delivery = NativeGroupRewardDelivery::new(
            sides[0], sides[1], number,
        ).map_err(|error| contextual("MA-POCA group", error))?;
        Ok(NativeAuthoredGroups {
            delivery,
            participants: group.participants.iter()
                .map(|participant| (participant.side, participant.agent_id))
                .collect(),
        })
    }).transpose()?;

    Ok(NativeExportedPolicyLevelSetup {
        world_id: WorldId(level.world_id),
        level_id: level.level_id,
        seed,
        environment_seed,
        entity_id_allocator: Arc::clone(&next_id),
        broadphase_cell_size: config.broadphase_cell_size,
        decision_period: period,
        decision_period_by_model_slot: level.decision_period_by_model_slot.iter()
            .filter_map(|(&slot, &period)|
                std::num::NonZeroU32::new(period).map(|period| (slot, period)))
            .collect(),
        initial_full_asteroids: usize::from(level.initial_full_asteroids),
        collision_asteroid_timer: level.collision_asteroid_timer,
        groups,
        ship_catalog: assets.shared_ship_catalog(),
        model_slots: level.model_slots.clone(),
        extraction: level.extraction.as_ref().map(|zone| bees_sim::combat_world::ExtractionZone {
            player_side: zone.player_side, center: vec2(zone.center), half_extents: vec2(zone.half_extents),
            activation_radius: zone.activation_radius, layer: zone.layer,
            activation_from_center: zone.activation_from_center,
            retreat_on_exit: zone.retreat_on_exit,
            requires_player_activation: zone.requires_player_activation,
        }),
        survival: level.survival.map(|objective| bees_sim::episode_terminal::SurvivalObjective {
            defending_side: objective.defending_side,
            protected_ship_id: objective.protected_ship_id,
            seconds: objective.seconds,
        }),
        demolition: level.demolition.map(|objective| bees_sim::episode_terminal::DemolitionObjective {
            attacking_side: objective.attacking_side,
            target_map_object_id: objective.target_map_object_id,
            seconds: objective.seconds,
        }),
        escort: level.escort.map(|objective| bees_sim::episode_terminal::EscortObjective {
            escorting_side: objective.escorting_side,
            escorted_ship_id: objective.escorted_ship_id,
            seconds: objective.seconds,
        }),
        target_ship: level.target_ship.map(|objective|
            bees_sim::episode_terminal::TargetShipObjective {
                attacking_side: objective.attacking_side,
                target_ship_id: objective.target_ship_id,
            }),
        game_timeout_seconds: level.game_timeout_seconds,
        campaign_dialogue: level.campaign_dialogue,
        campaign_codex: None,
        reinforcements: level.reinforcements.iter().map(|wave| {
            let activation = match (
                wave.after_seconds, wave.on_campaign_cue,
                wave.on_ship_destroyed, wave.on_ship_damaged,
                wave.on_ship_extracted, wave.on_ship_warped,
                wave.on_map_object_destroyed, wave.on_mining_asteroid_depleted,
            ) {
                (Some(seconds), None, None, None, None, None, None, None) =>
                    bees_host::NativeReinforcementActivation::AfterSeconds(seconds),
                (None, Some(cue), None, None, None, None, None, None) =>
                    bees_host::NativeReinforcementActivation::OnCampaignCue(cue),
                (None, None, Some(ship_id), None, None, None, None, None) =>
                    bees_host::NativeReinforcementActivation::OnShipDestroyed(ship_id),
                (None, None, None, Some(ship_id), None, None, None, None) =>
                    bees_host::NativeReinforcementActivation::OnShipDamaged(ship_id),
                (None, None, None, None, Some(ship_id), None, None, None) =>
                    bees_host::NativeReinforcementActivation::OnShipExtracted(ship_id),
                (None, None, None, None, None, Some(ship_id), None, None) =>
                    bees_host::NativeReinforcementActivation::OnShipWarped(ship_id),
                (None, None, None, None, None, None, Some(object_id), None) =>
                    bees_host::NativeReinforcementActivation::OnMapObjectDestroyed(object_id),
                (None, None, None, None, None, None, None, Some(asteroid_id)) =>
                    bees_host::NativeReinforcementActivation::OnMiningAsteroidDepleted(asteroid_id),
                _ => return Err(invalid(
                    "reinforcement needs exactly one source time, campaign cue, ship death/exit, MapObject destruction, or ore-depletion trigger",
                )),
            };
            Ok(bees_host::NativeReinforcementPlan {
                activation,
                repeat_after_seconds: wave.repeat_after_seconds,
                squad_item_ids: wave.squad_item_ids.iter()
                    .map(|id| remapped_squads.get(id).copied().unwrap_or(*id)).collect(),
                spawn: wave.spawn.map(vec2),
                entry: wave.entry.map(vec2),
            })
        }).collect::<io::Result<Vec<_>>>()?,
        scripted_queues: level.scripted_queues.iter().map(|queue|
            bees_host::policy_only_metadata::NativeScriptedQueuePlan {
                squad_item_id: remapped_squads.get(&queue.squad_item_id)
                    .copied().unwrap_or(queue.squad_item_id),
                repeat: queue.repeat,
                activation: match queue.activation {
                    ScriptedActivationConfig::Immediate =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::Immediate,
                    ScriptedActivationConfig::AfterSeconds { seconds } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::AfterSeconds(seconds),
                    ScriptedActivationConfig::OnDeployment =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnDeployment,
                    ScriptedActivationConfig::OnArrival =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnArrival,
                    ScriptedActivationConfig::OnCampaignCue { cue } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnCampaignCue(cue),
                    ScriptedActivationConfig::OnShipDestroyed { ship_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnShipDestroyed(ship_id),
                    ScriptedActivationConfig::OnShipDamaged { ship_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnShipDamaged(ship_id),
                    ScriptedActivationConfig::OnShipExtracted { ship_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnShipExtracted(ship_id),
                    ScriptedActivationConfig::OnShipWarped { ship_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnShipWarped(ship_id),
                    ScriptedActivationConfig::OnMapObjectDestroyed { object_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnMapObjectDestroyed(object_id),
                    ScriptedActivationConfig::OnMiningAsteroidDepleted { asteroid_id } =>
                        bees_host::policy_only_metadata::NativeScriptedActivation::OnMiningAsteroidDepleted(asteroid_id),
                },
                orders: queue.orders.iter().map(|order| match order.clone() {
                    ScriptedOrderConfig::MoveToPoint { destination } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::MoveToPoint {
                            destination: vec2(destination),
                        },
                    ScriptedOrderConfig::MoveToRandom { range } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::MoveToRandom { range },
                    ScriptedOrderConfig::Aggressive { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Aggressive {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::AggressiveNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::AggressiveNearest,
                    ScriptedOrderConfig::TargetNearestEnemy =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::TargetNearestEnemy,
                    ScriptedOrderConfig::RetreatNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::RetreatNearest,
                    ScriptedOrderConfig::BombingNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::BombingNearest,
                    ScriptedOrderConfig::ChargeNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::ChargeNearest,
                    ScriptedOrderConfig::CircleNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::CircleNearest,
                    ScriptedOrderConfig::RightSwipeNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::RightSwipeNearest,
                    ScriptedOrderConfig::LeftSwipeNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::LeftSwipeNearest,
                    ScriptedOrderConfig::InAndOutNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::InAndOutNearest,
                    ScriptedOrderConfig::TargetEnemy { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::TargetEnemy {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::Retreat { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Retreat {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::CircleSquad { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::CircleSquad {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::RightSwipe { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::RightSwipe {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::LeftSwipe { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::LeftSwipe {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::InAndOut { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::InAndOut {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::BombingRun { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::BombingRun {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::Charge { enemy_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Charge {
                            enemy_squad_item_id: remapped_squads.get(&enemy_squad_item_id)
                                .copied().unwrap_or(enemy_squad_item_id),
                        },
                    ScriptedOrderConfig::Guard { friendly_squad_item_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Guard {
                            friendly_squad_item_id: remapped_squads.get(&friendly_squad_item_id)
                                .copied().unwrap_or(friendly_squad_item_id),
                        },
                    ScriptedOrderConfig::Patrol { top_left, bottom_right } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Patrol {
                            top_left: vec2(top_left), bottom_right: vec2(bottom_right),
                        },
                    ScriptedOrderConfig::Hold =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Hold,
                    ScriptedOrderConfig::BombardMapObject { target_map_object_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::BombardMapObject {
                            target_map_object_id,
                        },
                    ScriptedOrderConfig::ClosestFriendly =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::ClosestFriendly,
                    ScriptedOrderConfig::Scouting { max_sight, human_side } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Scouting {
                            max_sight, human_side,
                        },
                    ScriptedOrderConfig::Mining { asteroid_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Mining { asteroid_id },
                    ScriptedOrderConfig::MiningNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::MiningNearest,
                    ScriptedOrderConfig::Heal { beehive_ids } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::Heal {
                            beehive_ids: beehive_ids.into(),
                        },
                    ScriptedOrderConfig::HealAvailable =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::HealAvailable,
                    ScriptedOrderConfig::FullRetreat { warp_gate_id } =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::FullRetreat { warp_gate_id },
                    ScriptedOrderConfig::FullRetreatNearest =>
                        bees_host::policy_only_metadata::NativeScriptedOrder::FullRetreatNearest,
                }).collect(),
            },
        ).collect(),
        allocate_minion: allocate_from_stage(next_id),
    })
}

#[derive(Default)]
struct RolloutModel {
    resident: Option<ResidentPolicyProcess>,
    recorder: Option<PolicyActionRecorder>,
    playback: Option<(PolicyActionPlayback, String)>,
}

impl RolloutModel {
    fn model_manifest_sha256(&self) -> Option<String> {
        self.resident.as_ref().map(ResidentPolicyProcess::model_manifest_sha256)
            .or_else(|| self.playback.as_ref().map(|(_, digest)| digest.clone()))
    }

    fn reload_manifest(&mut self, manifest: &Path) -> Result<u64, PolicyProcessError> {
        self.resident.as_mut().ok_or(PolicyProcessError::Unavailable)?.reload_manifest(manifest)
    }

    fn policy_reload_measurements(&self) -> Option<bees_host::policy_process::PolicyReloadMeasurements> {
        self.resident.as_ref().map(ResidentPolicyProcess::reload_measurements)
    }
}

impl NativePolicyInference for RolloutModel {
    type Error = PolicyProcessError;

    fn behavior_statistics(&self) -> &[f32] {
        self.resident.as_ref().map_or(&[], ResidentPolicyProcess::behavior_statistics)
    }

    fn model_generation(&self) -> u64 {
        self.resident.as_ref().map_or(0, ResidentPolicyProcess::model_generation)
    }

    fn checkpoint_model_digest(&self) -> Option<[u8; 32]> {
        // Playback cannot be resumed with a World checkpoint. Recording
        // can: the launcher syncs its exact byte cursors into the SAME
        // authoritative host transaction before sampling this model.
        if self.playback.is_some() {
            return None;
        }
        match &self.resident {
            Some(resident) => resident.checkpoint_model_digest(),
            None => Some([0_u8; 32]),
        }
    }

    fn checkpoint_sampling_state(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        if self.playback.is_some() {
            return Ok(None);
        }
        match &mut self.resident {
            Some(resident) => resident.checkpoint_sampling_state(),
            None => Ok(Some(Vec::new())),
        }
    }

    fn restore_sampling_state(&mut self, saved: &[u8]) -> Result<bool, Self::Error> {
        if self.playback.is_some() {
            return Ok(false);
        }
        match &mut self.resident {
            Some(resident) => resident.restore_sampling_state(saved),
            None => Ok(saved.is_empty()),
        }
    }

    fn forward(
        &mut self, keys: &[PolicyAgentKey], routes: &[NativePolicyRoute],
        observations: &[f32], masks: &[PolicyActionMask],
        continuous: &mut [f32], discrete: &mut [u8],
    ) -> Result<(), Self::Error> {
        if let Some((playback, _)) = &mut self.playback {
            return Ok(playback.apply(keys, routes, observations, masks, continuous, discrete)?);
        }
        self.resident.as_mut().ok_or(PolicyProcessError::Unavailable)?
            .forward(keys, routes, observations, masks, continuous, discrete)?;
        if let Some(recorder) = &mut self.recorder {
            recorder.record(keys, routes, observations, masks, continuous, discrete)?;
        }
        Ok(())
    }
}

type RolloutHost = NativeHostRuntime<NativePolicyOnlyMetadata, MinionAllocator,
    RolloutModel, DurableDiagnosticNotifications>;

#[cfg(feature = "client")]
fn finish_rendered_worlds(host: &mut RolloutHost, selected: Option<&[bool]>) -> Result<(), String> {
    for index in 0..host.simulation().world_count() {
        if selected.is_some_and(|selected| !selected.get(index).copied().unwrap_or(false)) {
            continue;
        }
        host.finish_rendered_frame(index)?;
    }
    Ok(())
}

/// One canonical capture path for periodic and final v4 checkpoints.
fn replay_world_checkpoint(host: &RolloutHost, index: usize, round: u64) -> Value {
    let world = host.simulation().world(index).expect("registered native replay World");
    json!({
        "kind": "physical_state_checkpoint",
        "round": round,
        "world_id": world.id.0,
        "episode_revision": world.episode_revision(),
        "tick": world.tick(),
        "sha256": physical_world_sha256(
            world.id, world.episode_revision(), world.tick(), &world.state.combat,
        ),
        "gameplay_sha256": gameplay_world_sha256(
            world.id, world.episode_revision(), world.tick(),
            &world.state.combat, world.state.events.roster(),
            world.state.events.commands(), &world.state.metadata,
        ),
    })
}

fn gameplay_config_sha256(
    config: &RunConfig, assets: &NativeSceneAssets, interactive: bool,
    campaign_deployment: Option<&[i64]>,
) -> String {
    let hivemind = config.hivemind.as_ref().map(|network| json!({
        "endpoint": network.endpoint,
        "user_id": network.user_id,
        "version": network.version,
        "reconnect_game_id": network.reconnect_game_id,
        // Source controller and opponent identities are part of the scene.
        "issue_source_commands": network.issue_source_commands,
        "command_poll_rounds": if interactive { 1 } else { config.rounds_per_window },
    }));
    let mut inputs = json!({
        "source_assets_sha256": assets.source_assets_sha256(),
        "fragment_spawn": config.fragment_spawn,
        "decision_period": config.decision_period,
        "broadphase_cell_size": config.broadphase_cell_size,
        "interactive": interactive,
        "hivemind": hivemind,
    });
    let survival = config.levels.iter().filter_map(|level|
        level.survival.map(|objective| (level.world_id, objective)))
        .collect::<std::collections::BTreeMap<_, _>>();
    if !survival.is_empty() { inputs["survival"] = json!(survival); }
    let demolition = config.levels.iter().filter_map(|level|
        level.demolition.map(|objective| (level.world_id, objective)))
        .collect::<Vec<_>>();
    if !demolition.is_empty() { inputs["demolition"] = json!(demolition); }
    let deployments = config.levels.iter().filter_map(|level|
        level.freeplay_deployment.as_ref().map(|deployment| (level.world_id, deployment)))
        .collect::<Vec<_>>();
    if !deployments.is_empty() { inputs["freeplay_deployment"] = json!(deployments); }
    if let Some(squads) = campaign_deployment {
        inputs["campaign_deployed_squads"] = json!(squads);
    }
    let opponents = config.levels.iter().filter_map(|level|
        level.freeplay_opponent_deployment.as_ref().map(|deployment| (level.world_id, deployment)))
        .collect::<Vec<_>>();
    if !opponents.is_empty() { inputs[FreeplayFleetSlot::Opponent.field()] = json!(opponents); }
    let commanders = config.levels.iter().filter_map(|level|
        level.freeplay_commander_side.map(|side| (level.world_id, side))).collect::<Vec<_>>();
    if !commanders.is_empty() { inputs["freeplay_commander_side"] = json!(commanders); }
    let target_ships = config.levels.iter().filter_map(|level|
        level.target_ship.map(|objective| (level.world_id, objective)))
        .collect::<Vec<_>>();
    if !target_ships.is_empty() { inputs["target_ships"] = json!(target_ships); }
    let escort = config.levels.iter().filter_map(|level|
        level.escort.map(|objective| (level.world_id, objective)))
        .collect::<Vec<_>>();
    if !escort.is_empty() { inputs["escort"] = json!(escort); }
    let extraction = config.levels.iter().filter_map(|level|
        level.extraction.as_ref().map(|zone| (level.world_id, zone)))
        .collect::<std::collections::BTreeMap<_, _>>();
    if !extraction.is_empty() { inputs["extraction"] = json!(extraction); }
    let reinforcements = config.levels.iter().filter(|level| !level.reinforcements.is_empty())
        .map(|level| (level.world_id, &level.reinforcements)).collect::<std::collections::BTreeMap<_, _>>();
    if !reinforcements.is_empty() { inputs["reinforcements"] = json!(reinforcements); }
    let scripted_queues = config.levels.iter().filter(|level| !level.scripted_queues.is_empty())
        .map(|level| (level.world_id, &level.scripted_queues))
        .collect::<std::collections::BTreeMap<_, _>>();
    if !scripted_queues.is_empty() { inputs["scripted_queues"] = json!(scripted_queues); }
    let native_layouts = config.levels.iter().filter_map(|level|
        level.native_layout.as_ref().map(|layout| (level.world_id, layout)))
        .collect::<std::collections::BTreeMap<_, _>>();
    if !native_layouts.is_empty() { inputs["native_layouts"] = json!(native_layouts); }
    let dialogue = config.levels.iter().filter_map(|level|
        level.campaign_dialogue.map(|cue| (level.world_id, cue)))
        .collect::<std::collections::BTreeMap<_, _>>();
    if !dialogue.is_empty() { inputs["campaign_dialogue"] = json!(dialogue); }
    format!("{:x}", Sha256::digest(inputs.to_string().as_bytes()))
}

fn bind_evaluation_episode(
    host: &mut RolloutHost, index: usize, level: &LevelConfig, seed: u64, scene_sha256: &str,
    gameplay_config_sha256: &str,
    episode_offset: u32, decision_period: u32,
) -> io::Result<()> {
    let world = host.simulation().world(index).ok_or_else(|| invalid("missing evaluation Level"))?;
    let id = world.id;
    let revision = world.episode_revision();
    let [bee_side, human_side] = world.state.events.sides();
    let authored_policy_slots_by_side = world.state.metadata.authored_policy_slots_by_side();
    let group_episode_number = level.groups.as_ref().map(|group|
        episode_number(group, episode_offset)).transpose()?;
    let mut group_team_by_side = std::collections::BTreeMap::new();
    if let Some(number) = group_episode_number {
        for side in [bee_side, human_side] {
            let team = team_id_for_side(bee_side, human_side, number, side)
                .map_err(|error| contextual("evaluation group team", error))?;
            group_team_by_side.insert(side, team);
        }
    }
    // The pinned initial cohort is the actual *physically enrolled*
    // reward group. Future reinforcement reservations are absent here;
    // dynamic admissions extend this cohort through their durable journal
    // receipts, including Queen spawns and deferred squad deployment.
    let group_agents_by_team = world.state.events.group_delivery()
        .map(|group| group.participants_by_team())
        .unwrap_or_default();
    let mut decision_period_by_agent = BTreeMap::new();
    for (ship_id, _) in world.state.combat.bound_policy_agent_bindings() {
        let Some(group_agent) = world.state.metadata.group_agent_for_ship(ship_id)
            .map_err(|error| invalid(format!("evaluation policy identity: {error:?}")))?
        else { continue };
        let period = world.state.decisions.period_for_agent(ship_id).get();
        if period != decision_period {
            if decision_period_by_agent.insert(group_agent, period)
                .is_some_and(|previous| previous != period) {
                return Err(invalid("one source group Agent has conflicting decision periods"));
            }
        }
    }
    let context = EpisodeEvaluationContext {
        level_id: level.level_id,
        seed,
        scene_sha256: scene_sha256.to_owned(),
        gameplay_config_sha256: gameplay_config_sha256.to_owned(),
        bee_side,
        human_side,
        policy_generation: host.model_mut().model_generation(),
        policy_manifest_sha256: host.model_mut().model_manifest_sha256(),
        model_slots_by_team: level.model_slots.iter().map(|(&team, &slot)| (team, slot)).collect(),
        authored_policy_slots_by_side,
        group_episode_number,
        group_team_by_side,
        group_agents_by_team,
        decision_period,
        decision_period_by_agent,
    };
    host.sink_mut().bind_evaluation_episode(id, revision, context)
}

struct RunNetwork {
    worker: NativeSocketWorker,
    endpoint: String,
    allow_insecure_loopback: bool,
    levels: Vec<i32>,
    next_level: usize,
    setup_complete_levels: HashSet<i64>,
    server_game_id: Option<i64>,
    user_id: u64,
    version: f32,
    auth_ticket: Option<String>,
    steam_ticket: bool,
    auth_retry_attempted: bool,
    flush_seconds: u32,
    issue_source_commands: bool,
    scheduler: NativeSourceCommandScheduler,
    recorded_network_events: u64,
    recorded_network_syncs: u64,
    recorded_network_sync_wall_seconds: f64,
    run_identity: String,
    setup_requested: bool,
}

fn resolve_hivemind_credentials(config: &HiveMindConfig) -> io::Result<(u64, Option<String>, bool)> {
    if let Some(name) = config.auth_ticket_env.as_ref() {
        if let Ok(ticket) = env::var(name) {
            return Ok((config.user_id, Some(ticket), false));
        }
    }
    #[cfg(feature = "client")]
    if config.endpoint.starts_with("wss://") {
        if let Some(identity) = steam_auth::identity() {
            return Ok((identity.user_id, Some(identity.ticket_hex), true));
        }
        return Err(invalid(
            "secure HiveMind requires a configured auth ticket or an available Steam Web API ticket",
        ));
    }
    if config.auth_ticket_env.is_some() {
        return Err(invalid(
            "configured HiveMind auth ticket environment variable is unavailable",
        ));
    }
    #[cfg(not(feature = "client"))]
    if config.endpoint.starts_with("wss://") {
        return Err(invalid(
            "headless secure HiveMind requires auth_ticket_env",
        ));
    }
    Ok((config.user_id, None, false))
}

impl RunNetwork {
    fn start(config: &HiveMindConfig, levels: &[LevelConfig], fixed_dt_by_level: &[f32],
        connection: &mut DurableHiveMindConnection, recovered_game_id: Option<i64>,
        run_identity: &str,
    ) -> io::Result<Self>
    {
        // The connection ledger can accept the original Game ID before
        // its first World checkpoint. Never launch another Game if a saved
        // connection or launcher identifies a different original Game.
        if connection.connection().has_ambiguous_initial_setup(run_identity) {
            // The first setup request may already have created a server
            // Game. Without its acknowledged ID no authenticated reconnect
            // can prove which Game owns this original physical World.
            // Refuse before opening any new socket or issuing another setup.
            return Err(invalid(
                "original HiveMind initial setup is unresolved; refusing to create a duplicate server Game",
            ));
        }
        let accepted_game_id = connection.connection().setup_game_id(run_identity);
        let game_id = recovered_game_id.or(config.reconnect_game_id)
            .or(accepted_game_id);
        if [recovered_game_id, config.reconnect_game_id, accepted_game_id]
            .iter().flatten().any(|&candidate| Some(candidate) != game_id)
        {
            return Err(invalid("HiveMind Game ID differs between original setup, source and recovered World"));
        }
        if let Some(game_id) = accepted_game_id {
            println!("{}", json!({
                "kind": "native_hivemind_setup_identity_recovered",
                "game_id": game_id,
                "source": "original_connection_checkpoint",
            }));
        }
        let (user_id, auth_ticket, steam_ticket) = resolve_hivemind_credentials(config)?;
        let levels = levels.iter().map(|level| i32::try_from(level.level_id)
            .map_err(|_| invalid("HiveMind server LevelId must fit int32"))).collect::<Result<Vec<_>,_>>()?;
        if fixed_dt_by_level.len() != levels.len() {
            return Err(invalid("HiveMind command clock has mismatched Level timesteps"));
        }
        let scheduler = NativeSourceCommandScheduler::new(&levels, fixed_dt_by_level)?;
        let network = Self {
            worker: NativeSocketWorker::start(config.endpoint.clone(), config.allow_insecure_loopback)
                .map_err(|error| contextual("HiveMind network startup", error))?,
            endpoint: config.endpoint.clone(),
            allow_insecure_loopback: config.allow_insecure_loopback,
            levels, next_level: 0, setup_complete_levels: HashSet::new(),
            server_game_id: game_id,
            user_id, version: config.version,
            auth_ticket, steam_ticket, auth_retry_attempted: false,
            flush_seconds: config.shutdown_flush_seconds,
            issue_source_commands: config.issue_source_commands,
            scheduler, recorded_network_events: 0,
            recorded_network_syncs: 0,
            recorded_network_sync_wall_seconds: 0.0,
            run_identity: run_identity.to_owned(),
            setup_requested: false,
        };
        // Constructing the transport does not authorize creating a server
        // Game. The battle loop first commits the original round-zero World,
        // model and launcher cursor; only then may setup be transmitted.
        Ok(network)
    }

    fn begin_setup(&mut self, connection: &mut DurableHiveMindConnection)
        -> io::Result<()> {
        if self.setup_requested { return Ok(()); }
        let (kind, game_id) = self.server_game_id
            .map_or((SetupKind::Initial, 0), |id| (SetupKind::Reconnect, id));
        self.setup_next(connection, kind, game_id)?;
        self.setup_requested = true;
        Ok(())
    }

    fn setup_next(&mut self, connection: &mut DurableHiveMindConnection, kind: SetupKind, server_game_id: i64)
        -> io::Result<()>
    {
        self.worker.send_setup(connection, SetupLevelIdentity {
            kind, level_id: self.levels[self.next_level], server_game_id,
            user_id: self.user_id, auth_ticket: self.auth_ticket.as_deref(), version: self.version,
        }, &self.run_identity).map_err(|error| contextual("HiveMind Level setup", error))
    }

    // The shared scheduler is also available to other native host adapters.
    // The launcher remains only the source of socket/setup readiness.
    fn issue_due_source_commands(&mut self, host: &mut RolloutHost) -> io::Result<()> {
        if !self.issue_source_commands { return Ok(()); }
        let ready_levels = &self.setup_complete_levels;
        self.scheduler.issue_due_with_level_readiness(
            host, self.worker.ready(), |id| ready_levels.contains(&id),
        )
    }

    fn issue_rendered_source_commands(
        &mut self, host: &mut RolloutHost, delta_seconds: f32,
        before_checkpoint: bool,
        mut recording: Option<(&mut fs::File, u64)>,
    ) -> io::Result<()> {
        if !self.issue_source_commands { return Ok(()); }
        let ready_levels = &self.setup_complete_levels;
        let timer_levels = self.scheduler.issue_rendered_frame_with_level_readiness(
            host, &self.worker, |id| ready_levels.contains(&id),
            delta_seconds,
        )?;
        if timer_levels.is_empty() { return Ok(()); }
        if let Some((trace, round)) = recording.as_mut() {
            writeln!(**trace, "{}", json!({
                "kind": "hivemind_timer",
                "round": *round,
                "level_ids": timer_levels,
                "before_checkpoint": before_checkpoint,
            }))?;
            trace.sync_data()?;
            self.recorded_network_events += 1;
        }
        Ok(())
    }

    fn rounds_until_next_source_pulse(&mut self, host: &RolloutHost) -> io::Result<u64> {
        if !self.issue_source_commands || !self.worker.ready() {
            return Ok(u64::MAX);
        }
        let ready_levels = &self.setup_complete_levels;
        self.scheduler.rounds_until_next_pulse_with_level_readiness(host, |id|
            ready_levels.contains(&id))
    }

    fn poll(&mut self, host: &mut RolloutHost,
        mut recording: Option<(&mut fs::File, u64)>,
    ) -> io::Result<()> {
        let mut recorded_this_poll = false;
        let mut poll_error = None;
        for _ in 0..16 {
            let result = if self.issue_source_commands {
                host.poll_network_and_continue_source_commands(&mut self.worker)
            } else {
                host.poll_network(&mut self.worker)
            };
            let event = match result {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(HostNetworkError::Transport {
                    error: NativeSocketWorkerError::Socket(
                        HiveMindSocketError::SetupRejected(401),
                    ), ..
                }) if self.steam_ticket && !self.auth_retry_attempted => {
                    if recorded_this_poll {
                        if let Some((trace, _)) = recording.as_mut() {
                            let started = Instant::now();
                            trace.sync_data()?;
                            self.recorded_network_sync_wall_seconds += started.elapsed().as_secs_f64();
                            self.recorded_network_syncs += 1;
                            recorded_this_poll = false;
                        }
                    }
                    // The server explicitly refused authentication, so the
                    // prior initial setup is known not to have created a
                    // Game. Retire that exact checkpointed attempt before
                    // obtaining a fresh Steam ticket and allocating a new
                    // setup hash on a replacement socket.
                    self.auth_retry_attempted = true;
                    #[cfg(feature = "client")]
                    {
                        let identity = steam_auth::identity().ok_or_else(|| invalid(
                            "Steam could not refresh the rejected HiveMind authentication ticket",
                        ))?;
                        let request_hash = host.connection_mut().connection()
                            .pending_setup_hash(&self.run_identity)
                            .ok_or_else(|| invalid(
                                "rejected HiveMind setup has no durable pending request hash",
                            ))?;
                        host.connection_mut().reject_setup_authentication(
                            &self.run_identity, request_hash, 401,
                        ).map_err(|error| contextual("retire rejected HiveMind setup", error))?;
                        self.user_id = identity.user_id;
                        self.auth_ticket = Some(identity.ticket_hex);
                        self.worker = NativeSocketWorker::start(
                            self.endpoint.clone(), self.allow_insecure_loopback,
                        ).map_err(|error| contextual("restart HiveMind network", error))?;
                        let (kind, game_id) = self.server_game_id
                            .map_or((SetupKind::Initial, 0), |id| (SetupKind::Reconnect, id));
                        self.setup_next(host.connection_mut(), kind, game_id)?;
                        println!("{}", json!({"kind": "hivemind_auth_ticket_refreshed",
                            "retry": 1, "reason": "setup_rejected_401"}));
                        continue;
                    }
                    #[cfg(not(feature = "client"))]
                    return Err(invalid("Steam ticket refresh is unavailable in this build"));
                }
                Err(error) => {
                    poll_error = Some(contextual("HiveMind network", error));
                    break;
                }
            };
            // Snapshot the authenticated ingress after the canonical host
            // accepted it but before consuming this event's setup/command
            // continuation. No second response decoder or game ledger.
            let record = (|| -> io::Result<Option<Value>> {
                Ok(if recording.is_some() {
                    Some(match &event {
                        NativeHostSocketEvent::SetupAccepted {
                            request_hash, server_game_id,
                        } => json!({
                            "kind": "hivemind_setup", "request_hash": request_hash,
                            "server_game_id": server_game_id,
                        }),
                        NativeHostSocketEvent::ServerFrame {
                            request_hash, raw_frame, ..
                        } => json!({
                            "kind": "hivemind_frame", "request_hash": request_hash,
                            "frame": std::str::from_utf8(raw_frame)
                                .map_err(|error| contextual("HiveMind frame UTF-8", error))?,
                        }),
                    })
                } else { None })
            })();
            let record = match record {
                Ok(record) => record,
                Err(error) => { poll_error = Some(error); break; }
            };
            let processed = (|| -> io::Result<()> {
                match event {
                    NativeHostSocketEvent::SetupAccepted { request_hash, server_game_id } => {
                        if self.server_game_id.is_some_and(|old| old != server_game_id) {
                            return Err(invalid("HiveMind reconnect acknowledged a different server Game"));
                        }
                        let completed_level = *self.levels.get(self.next_level)
                            .ok_or_else(|| invalid("HiveMind setup acknowledged an unknown Level"))?;
                        if self.setup_complete_levels.contains(&i64::from(completed_level)) {
                            return Err(invalid("HiveMind Level setup was acknowledged more than once"));
                        }
                        // Commit the authenticated server Game ID through the
                        // SAME durable request-hash allocator before sending
                        // another Level setup or advancing any physical World.
                        let setup_commit_start = Instant::now();
                        host.connection_mut().accept_setup(
                            &self.run_identity, request_hash, server_game_id,
                        ).map_err(|error| contextual("durable HiveMind setup acceptance", error))?;
                        self.setup_complete_levels.insert(i64::from(completed_level));
                        let durable_ack_sync_wall_seconds =
                            setup_commit_start.elapsed().as_secs_f64();
                        self.server_game_id = Some(server_game_id);
                        println!("{}", json!({"kind": "hivemind_setup", "request_hash": request_hash,
                            "game_id": server_game_id, "level_id": completed_level,
                            "durable_ack_sync_wall_seconds": durable_ack_sync_wall_seconds}));
                        self.next_level += 1;
                        if self.next_level < self.levels.len() {
                            self.setup_next(host.connection_mut(), SetupKind::Initial, 0)?;
                        }
                    }
                    NativeHostSocketEvent::ServerFrame { request_hash,
                        delivery: Some(bees_gameplay::level_host::NativeHiveMindFrameDelivery::StoreCommands(ack)), .. } => {
                        // 200 and 409 have already changed the durable retry
                        // ledger. A transient rejection leaves its ORIGINAL
                        // payload/hash owned by the connection. Give it one
                        // bounded retry, not a new StoreCommands reservation or
                        // an unbounded resend loop on each poll.
                        let transient = matches!(
                            &ack,
                            bees_hivemind::outcomes::StoreAcknowledgement::Rejected { status, .. }
                                if *status == 408 || *status == 429 || *status >= 500
                        );
                        let retry_scheduled = transient &&
                            self.worker.retry_transient_store_once(request_hash);
                        println!("{}", json!({"kind": "hivemind_store_ack", "request_hash": request_hash,
                            "acknowledgement": format!("{ack:?}"),
                            "retry_scheduled": retry_scheduled}));
                    }
                    NativeHostSocketEvent::ServerFrame {
                        delivery: Some(
                            bees_gameplay::level_host::NativeHiveMindFrameDelivery::Strategy(_) |
                            bees_gameplay::level_host::NativeHiveMindFrameDelivery::Targeting(_)
                        ), ..
                    } if self.issue_source_commands => {
                        // The SAME authoritative Level driver has already
                        // installed the selection and retained learning credit.
                    }
                    // Reject every other message rather than losing a setting,
                    // unowned response or unresolved server reservation.
                    NativeHostSocketEvent::ServerFrame { request_hash, delivery, .. } =>
                        return Err(invalid(format!("unowned HiveMind feature reply {request_hash}: {delivery:?}"))),
                }
                Ok(())
            })();
            if let Err(error) = processed {
                poll_error = Some(error);
                break;
            }
            if let (Some(record), Some((trace, round))) = (record, recording.as_mut()) {
                let mut record = record;
                record["round"] = json!(*round);
                writeln!(*trace, "{record}")?;
                self.recorded_network_events += 1;
                recorded_this_poll = true;
            }
        }
        // A single sync amortizes disk barriers across up to sixteen
        // authenticated HiveMind ingress events at this fixed boundary.
        // The actual Level and durable request ledger already own their
        // effects; the replay record must be committed before the next
        // physical tick can depend on these server decisions.
        if recorded_this_poll {
            if let Some((trace, _)) = recording {
                let started = Instant::now();
                let synced = trace.sync_data();
                self.recorded_network_sync_wall_seconds += started.elapsed().as_secs_f64();
                self.recorded_network_syncs += 1;
                synced?;
            }
        }
        if let Some(error) = poll_error { return Err(error); }
        // Preserve every accepted ingress record before reporting a socket
        // failure. The worker has no reconnect path after terminal close.
        if self.worker.closed() {
            return Err(invalid(if self.next_level < self.levels.len() {
                "HiveMind socket closed before all native Levels finished setup"
            } else {
                "HiveMind socket closed during native Level play"
            }));
        }
        if self.next_level == self.levels.len() && !self.worker.ready() {
            return Err(invalid("HiveMind transport lost readiness during native Level play"));
        }
        Ok(())
    }
}

/// Offline playback uses the SAME source timer, connection allocator and
/// Level-owned server reply dispatcher. A recorded setup event substitutes
/// only for socket readiness; no live HiveMind session or new command path
/// is instantiated. Original request hashes are reconstructed from the
/// battle-start checkpoint before applying any recorded server response.
struct RecordedNetwork {
    scheduler: NativeSourceCommandScheduler,
    levels: usize,
    level_ids: Vec<i64>,
    setup_complete_levels: HashSet<i64>,
    next_level: usize,
    pending_setup_hash: Option<i64>,
    /// The live socket pins the reconnect target and requires every
    /// subsequently added Level to share exactly that server Game.
    server_game_id: Option<i64>,
    issue_source_commands: bool,
    source_timer_rendered: bool,
}

impl RecordedNetwork {
    fn start(config: &HiveMindConfig, levels: &[LevelConfig],
        fixed_dt: &[f32], host: &mut RolloutHost, source_timer_rendered: bool,
    ) -> io::Result<Self> {
        let identities = levels.iter().map(|level| i32::try_from(level.level_id)
            .map_err(|_| invalid("recorded HiveMind LevelId is outside int32")))
            .collect::<io::Result<Vec<_>>>()?;
        let scheduler = NativeSourceCommandScheduler::new(&identities, fixed_dt)?;
        let pending_setup_hash = Some(host.connection_mut().next_hash()
            .map_err(|error| contextual("recorded HiveMind first setup", error))?);
        Ok(Self {
            scheduler, levels: identities.len(), next_level: 0,
            level_ids: levels.iter().map(|level| level.level_id).collect(),
            setup_complete_levels: HashSet::new(),
            pending_setup_hash, server_game_id: config.reconnect_game_id,
            issue_source_commands: config.issue_source_commands,
            source_timer_rendered,
        })
    }

    fn accept(&mut self, host: &mut RolloutHost,
        event: NativeTraceNetworkEvent,
    ) -> io::Result<()> {
        match event {
            NativeTraceNetworkEvent::Setup {
                request_hash, server_game_id, ..
            } => {
                if server_game_id <= 0 || self.pending_setup_hash != Some(request_hash) ||
                    self.server_game_id.is_some_and(|game| game != server_game_id)
                {
                    return Err(invalid(
                        "recorded HiveMind setup did not match the original connection or shared server Game",
                    ));
                }
                let level_id = *self.level_ids.get(self.next_level)
                    .ok_or_else(|| invalid("recorded HiveMind setup acknowledged an unknown Level"))?;
                if !self.setup_complete_levels.insert(level_id) {
                    return Err(invalid("recorded HiveMind Level setup was acknowledged more than once"));
                }
                self.server_game_id = Some(server_game_id);
                self.next_level += 1;
                self.pending_setup_hash = if self.next_level < self.levels {
                    Some(host.connection_mut().next_hash()
                        .map_err(|error| contextual("recorded HiveMind setup", error))?)
                } else { None };
            }
            NativeTraceNetworkEvent::Frame { request_hash, frame, .. } => {
                // StoreCommands acknowledgements from a previously
                // established Level may arrive while another Level is
                // still setting up. The canonical connection validates
                // their hashes; do not impose a new transport order.
                let body: Value = serde_json::from_str(&frame)?;
                if body["Hash"].as_i64() != Some(request_hash) {
                    return Err(invalid("recorded HiveMind response hash disagrees with its frame"));
                }
                let delivery = host.receive_frame(frame.as_bytes())
                    .map_err(|error| contextual("recorded HiveMind delivery", error))?;
                match delivery {
                    Some(bees_gameplay::level_host::NativeHiveMindFrameDelivery::Targeting(
                        targeting,
                    )) if self.issue_source_commands => {
                        if let bees_hivemind::session::TargetingReceipt::Accepted {
                            owner, ..
                        } = targeting.receipt {
                            host.request_live_strategy(owner, targeting.opponent_id)
                                .map_err(|error| contextual(
                                    "recorded HiveMind strategy continuation", error,
                                ))?;
                        }
                    }
                    Some(bees_gameplay::level_host::NativeHiveMindFrameDelivery::Strategy(_))
                        if self.issue_source_commands => {}
                    Some(bees_gameplay::level_host::NativeHiveMindFrameDelivery::StoreCommands(_)) => {}
                    Some(bees_gameplay::level_host::NativeHiveMindFrameDelivery::UserData(_)) => {}
                    _ => return Err(invalid("unowned recorded HiveMind response")),
                }
            }
            NativeTraceNetworkEvent::SourceTimer { level_ids, .. } => {
                if !self.issue_source_commands || !self.source_timer_rendered
                {
                    return Err(invalid("recorded rendered HiveMind timer is not owned by this session"));
                }
                let due: std::collections::HashSet<_> =
                    level_ids.into_iter().map(i64::from).collect();
                if due.iter().any(|id| !self.setup_complete_levels.contains(id)) {
                    return Err(invalid("recorded rendered HiveMind timer targeted a Level before setup"));
                }
                host.issue_due_source_targeting_when_ready(
                    true, usize::MAX, |id| due.contains(&id),
                ).map_err(|error| contextual("recorded rendered HiveMind timer", error))?;
            }
        }
        Ok(())
    }

    fn issue_due(&mut self, host: &mut RolloutHost) -> io::Result<u64> {
        if !self.issue_source_commands { return Ok(u64::MAX); }
        if self.source_timer_rendered { return Ok(u64::MAX); }
        self.scheduler.issue_due_with_level_readiness(host, true, |id|
            self.setup_complete_levels.contains(&id))?;
        self.scheduler.rounds_until_next_pulse_with_level_readiness(host, |id|
            self.setup_complete_levels.contains(&id))
    }
}

/// Human-readable acknowledgement plus whether the authoritative Level
/// actually accepted the command. A routine user rejection must not abort
/// multiplayer, but must not be reported as a successful weapon gesture.
#[derive(Clone, Copy)]
struct PlayerInputFeedback {
    message: &'static str,
    accepted: bool,
}

fn apply_player_input(host: &mut RolloutHost, action: NativePlayerInput)
    -> Result<PlayerInputFeedback, String>
{
    use bees_host::runtime::{HostPlayerInputError, NativePlayerInputOutcome as Outcome};
    use bees_gameplay::player_inputs::{NativePlayerSupportAction, NativePlayerShipSpecialKind};
    // Live window and offline playback use precisely the same host-level
    // authority dispatch. Only human-readable feedback belongs here.
    let outcome = match host.apply_player_input(&action) {
        Ok(outcome) => outcome,
        Err(HostPlayerInputError::Gameplay(error)) if error.is_rejection() =>
            return Ok(PlayerInputFeedback { accepted: false, message: match action {
                NativePlayerInput::Move(_) => "Squad cannot accept that move",
                NativePlayerInput::Support(_) => "Squad cannot accept that command",
                NativePlayerInput::Fire(_) | NativePlayerInput::HeldFire(_) =>
                    "Squad cannot accept manual fire",
                NativePlayerInput::CeaseFire(_) => "Cannot change firing mode",
                NativePlayerInput::Special(_) => "Squad cannot accept that special",
                NativePlayerInput::MatchSpeed(_) => "Squad cannot change speed",
                NativePlayerInput::Shooting(_) => "Squad cannot change shooting priority",
                NativePlayerInput::LockOn(_) => "Squad cannot change Lock On",
                NativePlayerInput::Chase(_) => "Squad cannot change Chase",
                NativePlayerInput::Select(_) => "Selection has no controllable squads",
                NativePlayerInput::PlutoFleetPractice { .. } => "Fleet practice transition was rejected",
                NativePlayerInput::PlutoPushbackCombatReady { .. } => "Campaign combat release was rejected",
                NativePlayerInput::ActivateRetreat { .. } =>
                    "Campaign retreat corridor is not available",
                NativePlayerInput::Surrender { .. } => "Surrender is not available",
            }}),
        Err(error) => return Err(format!("native player input: {error:?}")),
    };
    // All these typed outcomes are produced by the same host dispatcher.
    // Distinguish a valid-but-ineligible selection from a successfully
    // applied command without inferring success from display text alone.
    let accepted = match outcome {
        Outcome::Move(counts) => counts.accepted_squads > 0,
        Outcome::Support(counts) => counts.accepted_squads > 0 ||
            counts.stopped_chases > 0,
        Outcome::Fire(counts) | Outcome::CeaseFire(counts) |
        Outcome::Special(counts) | Outcome::MatchSpeed(counts) |
        Outcome::Shooting(counts) | Outcome::LockOn(counts) |
        Outcome::Chase(counts) => counts.accepted_squads > 0,
        Outcome::HeldFire(message) =>
            message != "No selected weapons accepted held fire",
        // Clearing a selection is also a valid non-command user input.
        Outcome::Select(_) | Outcome::PlutoFleetPractice |
        Outcome::PlutoPushbackCombatReady |
        Outcome::RetreatActivated | Outcome::Surrender => true,
    };
    let feedback = match (action, outcome) {
        (NativePlayerInput::PlutoFleetPractice { phase, .. }, Outcome::PlutoFleetPractice) => {
            if phase == bees_gameplay::campaign_dialogue::PlutoFleetPractice::Active {
                "Fleet practice started"
            } else {
                "Fleet practice complete"
            }
        }
        (NativePlayerInput::PlutoPushbackCombatReady { .. },
            Outcome::PlutoPushbackCombatReady) => "Combat released",
        (NativePlayerInput::Surrender { .. }, Outcome::Surrender) => "Surrender accepted",
        (NativePlayerInput::ActivateRetreat { .. }, Outcome::RetreatActivated) =>
            "Retreat corridor opened; withdraw surviving ships",
        (NativePlayerInput::Select(_), Outcome::Select(count)) => {
            if count == 0 { "Squad selection cleared" }
            else { "Squad selection registered" }
        }
        (NativePlayerInput::Move(_), Outcome::Move(counts)) => {
            if counts.accepted_squads == 0 { "Selected squads cannot accept that destination" }
            else if counts.rejected_squads == 0 && counts.unreachable_squads == 0 { "Moves accepted" }
            else { "Eligible squads moved; some unavailable" }
        }
        (NativePlayerInput::Support(input), Outcome::Support(counts)) => {
            if input.action == NativePlayerSupportAction::Hold {
                if counts.stopped_chases > 0 { "Chase stopped" }
                else if counts.accepted_squads > 0 { "No active chase" }
                else { "Selected squads cannot stop chase" }
            } else if counts.accepted_squads == 0 { "Selected squads cannot accept that command" }
            else if counts.rejected_squads == 0 && counts.unavailable_squads == 0 { "Commands accepted" }
            else { "Eligible squads commanded; some unavailable" }
        }
        (NativePlayerInput::Fire(input), Outcome::Fire(counts)) => {
            if counts.accepted_squads == 0 { "Selected squads have no eligible manual weapons" }
            else if input.target_map_object_id.is_some() { "Bombardment target set" }
            else if input.target.is_some() { "Point fire set" }
            else { "Point fire stopped" }
        }
        (NativePlayerInput::HeldFire(_), Outcome::HeldFire(message)) => message,
        (NativePlayerInput::Chase(input), Outcome::Chase(counts)) => {
            if counts.accepted_squads == 0 { "No selected squads can change Chase" }
            else if counts.rejected_squads > 0 { "Chase updated; some squads unavailable" }
            else if input.chasing { "Chase enabled" }
            else { "Chase disabled" }
        }
        (NativePlayerInput::LockOn(input), Outcome::LockOn(counts)) => {
            if counts.accepted_squads == 0 { "No selected enemy command can change lock" }
            else if counts.rejected_squads > 0 { "Lock On changed; some squads unavailable" }
            else if input.locked { "Locked on to current enemy" }
            else { "Lock On released" }
        }
        (NativePlayerInput::Shooting(_), Outcome::Shooting(counts)) => {
            if counts.accepted_squads == 0 { "No selected squads can change targeting" }
            else if counts.rejected_squads > 0 || counts.unavailable_squads > 0 {
                "Shooting priority changed; some squads unavailable"
            } else { "Shooting priority updated" }
        }
        (NativePlayerInput::MatchSpeed(input), Outcome::MatchSpeed(counts)) => {
            if counts.accepted_squads == 0 { "No selected squads can change speed" }
            else if counts.rejected_squads > 0 || counts.unavailable_squads > 0 {
                "Squad speeds updated; some unavailable"
            } else if input.match_speed { "Squad speeds matched" }
            else { "Original ship speeds restored" }
        }
        (NativePlayerInput::Special(input), Outcome::Special(counts)) => {
            if counts.accepted_squads == 0 { "No selected ships have a ready special" }
            else if counts.rejected_squads > 0 || counts.unavailable_squads > 0 {
                "Ready specials queued; some squads unavailable"
            } else {
                match input.kind {
                    NativePlayerShipSpecialKind::DropBeacon => "Beacon deployment queued",
                    NativePlayerShipSpecialKind::Detonate => "Detonation queued",
                    NativePlayerShipSpecialKind::Charge => "Barge charge queued",
                }
            }
        }
        (NativePlayerInput::CeaseFire(input), Outcome::CeaseFire(counts)) => {
            if counts.accepted_squads == 0 { "Selected squads cannot change firing mode" }
            else if counts.rejected_squads != 0 { "Firing mode updated; some squads unavailable" }
            else if input.cease_fire { "Cease fire enabled" }
            else { "Attack on sight enabled" }
        }
        _ => return Err("native host returned an input outcome for a different action".to_owned()),
    };
    Ok(PlayerInputFeedback { message: feedback, accepted })
}

/// Reject a remote input before touching any Level or HiveMind reservation.
 /// The source scene must explicitly mark every submitted squad on this
 /// authenticated side as player controlled. A peer cannot borrow the local
 /// UI's side or take an AI/policy squad by choosing its lifetime ID.
fn remote_side_owns_input(host: &RolloutHost, action: &NativePlayerInput, side: i32) -> bool {
    if !(1..=2).contains(&side) { return false; }
    let Some(world) = host.simulation().world(0) else { return false };
    let (id, revision) = action.episode();
    if world.id != id || world.episode_revision() != revision ||
        world.is_failed() || world.state.events.completed() ||
        world.state.events.is_failed() { return false; }
    // Transport admission owns Aim/End's peer-specific gesture lease.
    // This dispatcher remains the shared local/remote combat authority.
    // Only Begin supplies new squad lifetimes requiring individual checks.
    let owners = match action {
        NativePlayerInput::PlutoFleetPractice { side: claimed, sequence, .. } => {
            return *claimed == side && world.state.campaign_dialogue.as_ref().is_some_and(|dialogue|
                dialogue.player_side() == side && dialogue.current().0 == *sequence &&
                dialogue.pluto_fleet_practice().is_some());
        }
        NativePlayerInput::PlutoPushbackCombatReady { side: claimed, sequence, .. } => {
            return *claimed == side && world.state.campaign_dialogue.as_ref().is_some_and(|dialogue|
                dialogue.player_side() == side && dialogue.current().0 == *sequence &&
                matches!(dialogue.current().1,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoPushbackBriefing { .. }));
        }
        NativePlayerInput::ActivateRetreat { side: claimed, .. } |
        NativePlayerInput::Surrender { side: claimed, .. } => {
            return *claimed == side && world.state.events.roster().active_lifetimes().any(|owner|
                world.state.events.roster().get(owner).is_some_and(|squad| squad.side == side &&
                    bees_gameplay::player_inputs::NativePlayerAuthority::player_permissions(
                        &world.state.metadata, owner)
                        .is_some_and(|p| p.user_controlled && p.can_accept_input)));
        },
        NativePlayerInput::HeldFire(input) => {
            use bees_gameplay::player_inputs::NativeHeldFireAction;
            match &input.action {
                NativeHeldFireAction::Begin { squads, .. } => {
                    // Multiple controllers may fire independent squads.
                    // Runtime preflight rejects overlapping live weapons;
                    // a single peer cannot start a second active gesture.
                    if world.state.has_held_fire_for(input.controller_id) {
                        return false;
                    }
                    squads.as_slice()
                },
                NativeHeldFireAction::Aim { .. } | NativeHeldFireAction::End => {
                    return true;
                },
            }
        },
        _ => match action.squad_owners() {
            Some(owners) => owners, None => return false,
        },
    };
    if owners.is_empty() {
        // Clearing a selection carries no squad authority. The shared
        // Level explicitly accepts Select([]) as a real player UI event;
        // a remote commander must be allowed the same input without
        // making empty Move/Support/Special orders authoritative.
        return matches!(action, NativePlayerInput::Select(_));
    }
    owners.iter().all(|&owner| {
        world.state.events.roster().get(owner).is_some_and(|squad|
            squad.side == side &&
            bees_gameplay::player_inputs::NativePlayerAuthority::player_permissions(
                &world.state.metadata, owner
            ).is_some_and(|permission|
                permission.user_controlled && permission.can_accept_input))
    })
}

/// Temporarily bind the authenticated peer's viewer/command side only
/// around the SAME synchronous host input dispatcher as the local client.
/// Clearing the scope is mandatory on rejection as well as on success.
fn apply_remote_side_input(
    host: &mut RolloutHost, action: NativePlayerInput, side: i32,
) -> Result<PlayerInputFeedback, String> {
    if !remote_side_owns_input(host, &action, side) {
        return Err("remote player does not own every requested live squad".to_owned());
    }
    host.edit_level(0, |state, _| state.metadata.set_remote_player_side(Some(side)))
        .map_err(|error| format!("remote player authority setup: {error:?}"))?;
    let result = apply_player_input(host, action);
    host.edit_level(0, |state, _| state.metadata.set_remote_player_side(None))
        .map_err(|error| format!("remote player authority cleanup: {error:?}"))?;
    result
}

enum NativeUserDataOperation {
    Get(PathBuf),
    GetCampaignCheckpoint(PathBuf),
    ImportUnityProfile(PathBuf),
    Store(PathBuf),
    BackupNativeProfile(PathBuf),
    RestoreNativeProfile(PathBuf),
}

const UNITY_SETTINGS_VERSION: f32 = 5.0;

fn validate_native_user_data_contents(contents: &str) -> io::Result<()> {
    if contents.len() > 6 * 1024 * 1024 {
        return Err(invalid("user-data contents exceeded the 6 MiB limit"));
    }
    let json = contents.strip_prefix('\u{feff}').unwrap_or(contents);
    serde_json::from_str::<Value>(json)
        .map_err(|error| invalid(format!("user-data contents must contain valid JSON: {error}")))?;
    Ok(())
}

/// Split the exact original seven-file campaign transaction into a new
/// private directory. Validate every member before creating any local save
/// so an incomplete or foreign DataFile cannot seed a native career.
fn extract_unity_campaign_checkpoint(
    bytes: &[u8], output: &Path,
    campaign_catalog: Option<&Path>, challenge_catalog: Option<&Path>,
    settings_contents: Option<&str>,
) -> Result<usize, Box<dyn Error>> {
    const FILES: [&str; 7] = [
        "user_progress",
        "saved_squads_data",
        "fleet_data",
        "campaign_saved_squads_data",
        "campaign_fleet_data",
        "challenge_saved_squads_data",
        "challenge_fleet_data",
    ];
    let bundle: BTreeMap<String, String> = unity_library_progress::decode_json(bytes)?;
    if bundle.len() != FILES.len() || FILES.iter().any(|name| !bundle.contains_key(*name)) {
        return Err(invalid("campaign checkpoint must contain exactly the seven profile, fleet and squad files").into());
    }
    for name in FILES {
        validate_native_user_data_contents(&bundle[name])?;
    }
    if let Some(contents) = settings_contents {
        if contents.len() > 64 * 1024 {
            return Err(invalid("user-settings data exceeded the 64 KiB limit").into());
        }
        let json = contents.strip_prefix('\u{feff}').unwrap_or(contents);
        serde_json::from_str::<Value>(json)
            .map_err(|error| invalid(format!("user-settings data must contain valid JSON: {error}")))?;
    }
    let extracted_bytes = FILES.iter().map(|name| bundle[*name].len()).sum();

    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(output)?;
    let result = (|| -> Result<(), Box<dyn Error>> {
        for name in FILES {
            let contents = bundle.get(name).ok_or_else(|| invalid("campaign checkpoint member disappeared"))?;
            persist_new_private_bytes(&output.join(name), contents.as_bytes())
                .map_err(|error| contextual("publish extracted Unity campaign file", error))?;
        }
        UnityLibraryProgress::import(&output.join("user_progress"), output)
            .map_err(|error| contextual("import native library progress from campaign checkpoint", error))?;
        if let Some(contents) = settings_contents {
            let settings_path = output.join("user_settings_data");
            persist_new_private_bytes(&settings_path, contents.as_bytes())
                .map_err(|error| contextual("publish extracted Unity settings", error))?;
            #[cfg(feature = "client")]
            bees_host::presentation::import_unity_controls_for_profile(
                &settings_path, Some(output),
            ).map_err(|error| contextual("import native controls from account settings", error))?;
        }
        #[cfg(feature = "client")]
        unity_freeplay::OwnedFreeplayFleet::import(unity_freeplay::FleetFiles {
            fleet: &output.join("fleet_data"),
            squads: &output.join("saved_squads_data"),
        }, output)?;
        for (path, expected_mode) in [
            (campaign_catalog, battle_catalog::UnityCareerMode::Campaign),
            (challenge_catalog, battle_catalog::UnityCareerMode::Challenge),
        ] {
            let Some(path) = path else { continue };
            let catalog_path = path.canonicalize()?;
            let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(&fs::read(&catalog_path)?)?;
            catalog.validate()?;
            let side = [2, 1].into_iter().find(|&side|
                catalog.unity_career_mode(side) == Some(expected_mode));
            let Some(side) = side else {
                return Err(invalid("campaign checkpoint catalog does not match the requested original career mode").into());
            };
            let campaign_id = catalog.campaign_id.as_deref()
                .ok_or_else(|| invalid("original career catalog has no campaign identity"))?;
            let kind = if expected_mode == battle_catalog::UnityCareerMode::Challenge {
                "challenge"
            } else {
                "campaign"
            };
            let career_output = career_saves::library_base(output, kind, campaign_id);
            let (fleet_name, squads_name) = if expected_mode == battle_catalog::UnityCareerMode::Challenge {
                ("challenge_fleet_data", "challenge_saved_squads_data")
            } else {
                ("campaign_fleet_data", "campaign_saved_squads_data")
            };
            run_import_unity_fleet_history(
                &catalog_path, &career_output, side,
                &output.join(fleet_name), &output.join(squads_name),
                Some(&output.join("user_progress")), None, false,
            )?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(output);
    }
    result.map(|()| extracted_bytes)
}

fn run_extract_unity_campaign_checkpoint(
    source: &Path, output: &Path,
    campaign_catalog: Option<&Path>, challenge_catalog: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let bytes = unity_library_progress::read_json_bytes(source, 8 * 1024 * 1024)?;
    let extracted_bytes = extract_unity_campaign_checkpoint(
        &bytes, output, campaign_catalog, challenge_catalog, None,
    )?;
    println!("{}", json!({
        "kind": "native_unity_campaign_checkpoint_extracted",
        "output_dir": output.display().to_string(),
        "extracted_bytes": extracted_bytes,
        "library_progress_imported": true,
        "files": [
            "user_progress", "saved_squads_data", "fleet_data",
            "campaign_saved_squads_data", "campaign_fleet_data",
            "challenge_saved_squads_data", "challenge_fleet_data",
        ],
    }));
    Ok(())
}

/// Native account access uses the same durable Hash allocator and authenticated
/// socket as gameplay. Downloads are create-only private files, so an existing
/// local save can never be silently overwritten by a remote row.
fn run_hivemind_user_data(
    endpoint: String, user_id: u64, data_file: String,
    checkpoint: &Path, operation: NativeUserDataOperation,
    auth_ticket: Option<String>, allow_insecure_loopback: bool,
    replace_native_profile_backup: bool,
    campaign_catalog: Option<&Path>, challenge_catalog: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    if matches!(&operation,
        NativeUserDataOperation::GetCampaignCheckpoint(_) |
        NativeUserDataOperation::ImportUnityProfile(_)
    ) &&
        data_file != "__campaign_checkpoint__"
    {
        return Err(invalid("campaign checkpoint download requires DataFile __campaign_checkpoint__").into());
    }
    if matches!(&operation,
        NativeUserDataOperation::BackupNativeProfile(_) |
        NativeUserDataOperation::RestoreNativeProfile(_)
    ) && data_file != "__native_profile_v1__" {
        return Err(invalid("native profile backup requires DataFile __native_profile_v1__").into());
    }
    if replace_native_profile_backup &&
        !matches!(&operation, NativeUserDataOperation::BackupNativeProfile(_)) {
        return Err(invalid("--replace-native-profile-backup requires --backup-native-profile").into());
    }
    #[cfg(not(feature = "client"))]
    if matches!(&operation, NativeUserDataOperation::ImportUnityProfile(_)) {
        return Err(invalid("full Unity profile import requires a client-enabled build").into());
    }
    let store_contents = match &operation {
        NativeUserDataOperation::Store(path) => {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.file_type().is_file() || metadata.len() > 6 * 1024 * 1024 {
                return Err(invalid("user-data input must be a bounded regular file").into());
            }
            let mut bytes = Vec::new();
            fs::File::open(path)?.take(6 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 6 * 1024 * 1024 {
                return Err(invalid("user-data input exceeded the 6 MiB limit").into());
            }
            let contents = String::from_utf8(bytes)
                .map_err(|_| invalid("user-data input must be UTF-8"))?;
            validate_native_user_data_contents(&contents)?;
            Some(contents)
        }
        NativeUserDataOperation::BackupNativeProfile(path) => {
            let contents = native_profile_backup::encode_profile(path)?;
            validate_native_user_data_contents(&contents)?;
            Some(contents)
        }
        NativeUserDataOperation::Get(_) |
        NativeUserDataOperation::GetCampaignCheckpoint(_) |
        NativeUserDataOperation::ImportUnityProfile(_) |
        NativeUserDataOperation::RestoreNativeProfile(_) => None,
    };

    let mut connection = DurableHiveMindConnection::open(checkpoint)?;
    let mut worker = NativeSocketWorker::start(endpoint, allow_insecure_loopback)
        .map_err(|error| contextual("HiveMind user-data socket", format!("{error:?}")))?;
    let store_bytes = store_contents.as_ref().map_or(0, String::len);
    let request_data_files: Vec<&str> = if matches!(&operation, NativeUserDataOperation::ImportUnityProfile(_)) {
        vec!["__campaign_checkpoint__", "user_settings_data"]
    } else {
        vec![data_file.as_str()]
    };
    let mut request_hashes = match (&operation, store_contents.as_ref()) {
        (NativeUserDataOperation::Get(_) |
            NativeUserDataOperation::GetCampaignCheckpoint(_), None) => vec![worker.get_user_data(
                &mut connection, user_id, &data_file, auth_ticket.as_deref(),
            )],
        (NativeUserDataOperation::ImportUnityProfile(_), None) => {
            let checkpoint_hash = worker.get_user_data(
                &mut connection, user_id, "__campaign_checkpoint__", auth_ticket.as_deref(),
            );
            let settings_hash = worker.get_user_settings(
                &mut connection, user_id, "user_settings_data", auth_ticket.as_deref(),
                UNITY_SETTINGS_VERSION,
            );
            vec![checkpoint_hash, settings_hash]
        }
        (NativeUserDataOperation::Store(_), Some(contents)) => vec![worker.store_user_data(
            &mut connection, user_id, &data_file, contents.to_string(), auth_ticket.as_deref(),
        )],
        (NativeUserDataOperation::BackupNativeProfile(_), Some(_)) => vec![worker.get_user_data(
            &mut connection, user_id, &data_file, auth_ticket.as_deref(),
        )],
        (NativeUserDataOperation::RestoreNativeProfile(_), None) => vec![worker.get_user_data(
            &mut connection, user_id, &data_file, auth_ticket.as_deref(),
        )],
        _ => return Err(invalid("invalid native user-data operation").into()),
    }.into_iter().collect::<Result<Vec<_>, _>>()
        .map_err(|error| contextual("queue HiveMind user-data request", format!("{error:?}")))?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let expected_user_id = user_id.to_string();
    let mut responses = HashMap::with_capacity(request_hashes.len());
    let mut backup_preflight_complete = false;
    let mut backup_already_current = false;
    loop {
        while responses.len() < request_hashes.len() {
            if let Some(event) = worker.poll_event()
                .map_err(|error| contextual("HiveMind user-data response", format!("{error:?}")))?
            {
                let HiveMindSocketEvent::ServerFrame {
                    request_hash: response_hash, message_type, frame,
                } = event else {
                    return Err(invalid("unexpected HiveMind setup response to user-data request").into());
                };
                if !request_hashes.contains(&response_hash) {
                    return Err(invalid("HiveMind returned a different user-data request hash").into());
                }
                let response = bees_hivemind::wire::decode_user_data_response_frame(
                    &frame, response_hash,
                ).map_err(|error| contextual("decode HiveMind user-data response", format!("{error:?}")))?;
                if response.message_type != message_type {
                    return Err(invalid("HiveMind user-data response type changed during decoding").into());
                }
                responses.insert(response_hash, response);
            }
            if worker.closed() {
                return Err(invalid("HiveMind user-data socket closed before its response").into());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(ErrorKind::TimedOut,
                    "HiveMind user-data request timed out after 30 seconds").into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        if !backup_preflight_complete &&
            matches!(&operation, NativeUserDataOperation::BackupNativeProfile(_)) {
            backup_preflight_complete = true;
            let response = responses.get(&request_hashes[0])
                .ok_or_else(|| invalid("missing native profile backup preflight response"))?;
            if response.status.is_some_and(|status| status != 200) ||
                response.user_id.as_deref() != Some(expected_user_id.as_str()) {
                return Err(invalid("HiveMind native profile backup preflight did not match the account").into());
            }
            if response.contents.as_deref().is_some_and(|remote| {
                response.filename.as_deref() != Some("__native_profile_v1__") ||
                    response.user_id.as_deref() != Some(expected_user_id.as_str())
            }) {
                return Err(invalid("HiveMind native profile backup does not match the requested account file").into());
            }
            if let Some(remote) = response.contents.as_deref() {
                validate_native_user_data_contents(remote)?;
                let local = store_contents.as_deref()
                    .ok_or_else(|| invalid("native profile backup contents are missing"))?;
                if remote == local {
                    backup_already_current = true;
                    break;
                }
                if !replace_native_profile_backup {
                    return Err(invalid("a different native profile backup already exists; review or restore it before using --replace-native-profile-backup").into());
                }
            }
            let expected_hash = response.contents.as_deref()
                .map(|contents| format!("{:x}", Sha256::digest(contents.as_bytes())));
            let contents = store_contents.as_ref()
                .ok_or_else(|| invalid("native profile backup contents are missing"))?.to_string();
            let hash = worker.store_user_data_conditionally(
                &mut connection, user_id, &data_file, contents, expected_hash,
                auth_ticket.as_deref(),
            ).map_err(|error| contextual("queue native profile backup", format!("{error:?}")))?;
            request_hashes.push(hash);
            continue;
        }
        break;
    }

    let validate_response = |response: &bees_hivemind::protocol::UserDataResponse, expected_file: &str| {
        if let Some(status) = response.status.filter(|&status| status != 200) {
            return Err(invalid(format!("HiveMind rejected user-data read with status {status}")));
        }
        if response.contents.is_some() && (
            response.filename.as_deref() != Some(expected_file) ||
            response.user_id.as_deref() != Some(expected_user_id.as_str())
        ) {
            return Err(invalid("HiveMind user-data response does not match the requested account file"));
        }
        Ok(())
    };
    let operation_name = match &operation {
        NativeUserDataOperation::Get(_) => "get",
        NativeUserDataOperation::GetCampaignCheckpoint(_) => "get_campaign_checkpoint",
        NativeUserDataOperation::ImportUnityProfile(_) => "import_unity_profile",
        NativeUserDataOperation::Store(_) => "store",
        NativeUserDataOperation::BackupNativeProfile(_) => "backup_native_profile",
        NativeUserDataOperation::RestoreNativeProfile(_) => "restore_native_profile",
    };
    let transferred_bytes = match operation {
        NativeUserDataOperation::Get(path) => {
            let response = responses.get(&request_hashes[0]).ok_or_else(|| invalid("missing correlated user-data response"))?;
            validate_response(response, &data_file)?;
            let Some(contents) = response.contents.as_deref() else {
                return Err(io::Error::new(ErrorKind::NotFound,
                    "HiveMind has no stored contents for this DataFile").into());
            };
            validate_native_user_data_contents(contents)?;
            persist_new_private_bytes(&path, contents.as_bytes())?;
            contents.len()
        }
        NativeUserDataOperation::GetCampaignCheckpoint(output) => {
            let response = responses.get(&request_hashes[0]).ok_or_else(|| invalid("missing correlated user-data response"))?;
            validate_response(response, &data_file)?;
            let Some(contents) = response.contents.as_deref() else {
                return Err(io::Error::new(ErrorKind::NotFound,
                    "HiveMind has no stored campaign checkpoint for this account").into());
            };
            validate_native_user_data_contents(contents)?;
            extract_unity_campaign_checkpoint(
                contents.as_bytes(), &output, campaign_catalog, challenge_catalog, None,
            )?
        }
        NativeUserDataOperation::ImportUnityProfile(output) => {
            #[cfg(feature = "client")]
            {
                let checkpoint_response = responses.get(&request_hashes[0])
                    .ok_or_else(|| invalid("missing campaign checkpoint response"))?;
                validate_response(checkpoint_response, "__campaign_checkpoint__")?;
                let Some(contents) = checkpoint_response.contents.as_deref() else {
                    return Err(io::Error::new(ErrorKind::NotFound,
                        "HiveMind has no stored campaign checkpoint for this account").into());
                };
                validate_native_user_data_contents(contents)?;
                let settings_response = responses.get(&request_hashes[1])
                    .ok_or_else(|| invalid("missing user-settings response"))?;
                validate_response(settings_response, "user_settings_data")?;
                let settings = settings_response.contents.as_deref();
                let imported_bytes = extract_unity_campaign_checkpoint(
                    contents.as_bytes(), &output, campaign_catalog, challenge_catalog, settings,
                )?;
                imported_bytes + settings.map_or(0, str::len)
            }
            #[cfg(not(feature = "client"))]
            return Err(invalid("full Unity profile import requires a client-enabled build").into());
        }
        NativeUserDataOperation::Store(_) => {
            let response = responses.get(&request_hashes[0]).ok_or_else(|| invalid("missing correlated user-data response"))?;
            if response.status != Some(200) {
                return Err(invalid(format!("HiveMind rejected user-data write with status {:?}",
                    response.status)).into());
            }
            store_bytes
        }
        NativeUserDataOperation::BackupNativeProfile(_) => {
            if !backup_already_current {
                let hash = request_hashes.last()
                    .ok_or_else(|| invalid("missing native profile backup request"))?;
                let response = responses.get(hash)
                    .ok_or_else(|| invalid("missing correlated native profile backup response"))?;
                if response.status == Some(409) {
                    return Err(invalid("native profile backup changed during upload; no cloud data was overwritten").into());
                }
                if response.status != Some(200) {
                    return Err(invalid(format!("HiveMind rejected native profile backup with status {:?}",
                        response.status)).into());
                }
            }
            store_bytes
        }
        NativeUserDataOperation::RestoreNativeProfile(destination) => {
            let response = responses.get(&request_hashes[0]).ok_or_else(|| invalid("missing correlated native profile response"))?;
            validate_response(response, &data_file)?;
            let Some(contents) = response.contents.as_deref() else {
                return Err(io::Error::new(ErrorKind::NotFound,
                    "HiveMind has no native profile backup for this account").into());
            };
            validate_native_user_data_contents(contents)?;
            native_profile_backup::restore_profile(contents, &destination)?
        }
    };
    println!("{}", json!({
        "kind": "native_hivemind_user_data",
        "operation": operation_name,
        "user_id": user_id,
        "data_file": data_file,
        "request_data_files": request_data_files,
        "request_hashes": request_hashes,
        "response_statuses": request_hashes.iter().filter_map(|hash|
            responses.get(hash).map(|response| response.status)).collect::<Vec<_>>(),
        "transferred_bytes": transferred_bytes,
        "socket_measurements": worker.measurements(),
    }));
    Ok(())
}

const USAGE: &str = "Usage: bees [play|run|serve] <run.json> [--output-dir <new-dir>] [--capture <frame.ppm>]
       bees hivemind-reconcile <connection-checkpoint.json> --list
       bees hivemind-reconcile <connection-checkpoint.json> --review <review.json>
       bees hivemind-user-data <endpoint> <user-id|steam> <DataFile> (--get <new-file> | --get-campaign-checkpoint <new-private-dir> | --import-unity-profile <new-private-dir> | --store <source-file> | --backup-native-profile <save-root> [--replace-native-profile-backup] | --restore-native-profile <new-private-dir>) --checkpoint <connection.json> [--campaign-catalog <catalog.json>] [--challenge-catalog <catalog.json>] [--auth-ticket-env <name>] [--allow-insecure-loopback]
       bees extract-unity-campaign-checkpoint <__campaign_checkpoint__> --output-dir <new-private-dir> [--campaign-catalog <catalog.json>] [--challenge-catalog <catalog.json>]
       bees menu <catalog.json> --output-dir <battle-runs>
       bees library <library.json> --output-dir <player-save-root>
       bees connect <host:port> --token-file <private-file> --side <1|2> [--spectate]
       bees generate-server-credentials --output-dir <new-private-dir> [--side <1|2>] [--spectators]
       bees serve-receipts <saved-game-battle-root> [--headless] [--seconds <1-86400>]
       bees status <catalog.json> --output-dir <battle-runs>
       bees campaign <catalog.json> --output-dir <battle-runs> --mission <mission-id> [--list-deployment | --deploy <id,id,...|none>]
       bees campaign <catalog.json> --output-dir <battle-runs> --all
       bees campaign <catalog.json> --output-dir <battle-runs> --mission <mission-id> --serve [--prepare-deployment | --deploy <id,id,...|none>]
       bees replay-campaign <campaign-replay-setup.json> --output-dir <new-dir> --replay-inputs <player-inputs.jsonl>
       bees import-unity-controls <user-settings.json> [--output-dir <library-saves>]
       bees import-unity-progress <user-progress.json> --output-dir <library-saves>
       bees import-unity-freeplay <levels.json> (--level <id> | --all) --output-dir <library-saves> [--template <run.json>] [--campaign-catalog <catalog.json>] [--keep-template-obstacles] [--starting-settings <starting-settings.json>] [--enemy-squads <squads.json> --enemy-fleet <fleet.json>]
           [--unity-configuration <configuration.json>] [--collision-matrix <collision-matrix.json>]
           [--player-squads <squads.json> --player-fleet <fleet.json> --deploy <id,id,...>] [--hull-source <run.json>]...
       bees freeplay-fleet-status --output-dir <library-saves>
       bees import-unity-freeplay-fleet <fleet.json> --squads <squads.json> --output-dir <library-saves>
       bees import-unity-fleet-history <catalog.json> --output-dir <new-career-dir> --side <1|2> --fleet <fleet.json> --squads <squads.json> [--restore-owned] [--progress <user-progress.json> [--resume [--outcomes <level-outcomes.json>]]]
       bees build <catalog.json> --output-dir <battle-runs> --side <n> --ship-type <n> --squad <saved-id>
       bees build-batch <catalog.json> --output-dir <battle-runs> --side <1|2> --ship-type <n> --squad <saved-id|0> --count <1-256>
       bees build-fleet <catalog.json> --output-dir <battle-runs> --side <1|2> --items <type:squad:count,...>
       bees transfer <catalog.json> --output-dir <battle-runs> --ship <fleet-id> --squad <saved-id>
       bees transfer-batch <catalog.json> --output-dir <battle-runs> --side <1|2> --squad <saved-id|0> --ships <id,id,...>
       bees reassign <catalog.json> --output-dir <battle-runs> --side <n> --ship <fleet-id> --from <saved-id> --squad <saved-id>
       bees reassign-batch <catalog.json> --output-dir <battle-runs> --side <1|2> --from <saved-id> --squad <saved-id|0> --ships <id,id,...>
       bees move-squad-ships <catalog.json> --output-dir <battle-runs> --side <1|2> --from <saved-id|0> --squad <saved-id|0> --ships <id,id,...>
       bees squad-create <catalog.json> --output-dir <battle-runs> --side <n> --template <saved-id>
       bees squad-duplicate <catalog.json> --output-dir <battle-runs> --side <n> --template <saved-id>
       bees squad-form <catalog.json> --output-dir <battle-runs> --side <n> --template <saved-id> --ships <id,id,...>
       bees squad-delete <catalog.json> --output-dir <battle-runs> --side <n> --squad <saved-id>
       bees squad-name <catalog.json> --output-dir <battle-runs> --side <n> --squad <saved-id> --name <printable-name>
       bees tactics <catalog.json> --output-dir <battle-runs> --side <n> --squad <saved-id> --shooting <1-40> --chase <true|false|inherit> --cease-fire <true|false> [--match-speed <true|false>] [--color <inherit|clear|RRGGBB>] [--formation <kind[:width[:rotation[:mirror[:dx:dy]]]]>] [--place-ship <fleet-id:x:y>]... [--clear-placements]
       Unity resume outcome files map zero-based Unity levels to "victory" or "defeat".
  play  Open the native battle window (requires the client feature)
  serve  Host headless authenticated multiplayer with deterministic input recording
         (requires --output-dir, BEES_NATIVE_REMOTE_LISTEN and remote tokens)
         BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE: private JSON side 1/2 credentials
         BEES_NATIVE_REMOTE_TLS_CERT_DER and BEES_NATIVE_REMOTE_TLS_KEY_DER:
           optional DER certificate and owner-private PKCS#8 key; fail closed
  connect  For encrypted hosts use tls://host:port and trust the server's
           DER CA through BEES_NATIVE_REMOTE_TLS_CA_DER (hostname verified)
  serve-receipts  Host committed results only, with the same authenticated LAN protocol
  library  Open packaged native campaigns and quick battles
  connect  Join authoritative native multiplayer without Python
  generate-server-credentials  Create private server/player secrets without Unity or Python
  run   Run the battle headlessly (default)
  --replay-inputs <player-inputs.jsonl>  Play back a recorded offline battle";

struct BattleRestart {
    replay_inputs: Option<PathBuf>,
    switch_to_fish_tank: bool,
    fresh_round: Option<NativeBattleScoreMode>,
    /// The original FreePlay "Choose New Squads" returns to the actual
    /// authored fleet builder after the current World is fully retired.
    choose_new_squads: bool,
    /// None opens ordinary Squad Maker; Some selects the opposing side
    /// after Unity-style SwitchSides without transferring a running World.
    preferred_player_side:Option<i32>,
}

#[derive(Clone, Copy)]
struct FishTankLibraryTarget<'a> {
    save_root: &'a Path,
    game_id: &'a str,
    config: &'a Path,
}

#[derive(Clone, Copy)]
struct CampaignMission<'a> {
    exact_fleet_deployment: bool,
    fish_tank_target: Option<FishTankLibraryTarget<'a>>,
    fish_tank_unlock_path: Option<&'a Path>,
    campaign_id: &'a str,
    mission_id: &'a str,
    campaign_objective: Option<bees_gameplay::campaign_dialogue::CampaignObjectiveKind>,
    carrier_reward_suppression: bool,
    player_side: i32,
    deployed_squads: Option<&'a [i64]>,
    fleet_inspection: Option<&'a NativeFleetCareerHistory>,
    /// Source-authorized original Codex classes at this battle's start.
    codex_known: Option<&'a [u8]>,
    /// Frozen source character-contact state at battle start. None means
    /// a stand-alone authored scene supplies its own initial dialogue.
    met_scientists: Option<bool>,
    record_fleet_stats: bool,
    bank_player_minerals: bool,
    bank_on_finished: bool,
    score_on_victory_only: bool,
    defeat_salvage_prices: Option<[u64; 3]>,
    defeat_salvage_first_id: Option<i64>,
    lost_fleet_ids: Option<&'a HashSet<i64>>,
    enemy_lost_fleet_ids: Option<&'a HashSet<i64>>,
    purchased_ships: Option<&'a [NativePurchasedShip]>,
    /// Full owner ledger, including valid reserve hulls not installed in
    /// this battle. Source Neptune 3 defeats retire them as well.
    owned_purchases: Option<&'a [NativePurchasedShip]>,
    retire_on_defeat_types: &'a [u8],
    grants_on_finished: bool,
    evacuation_rewards: bool,
    created_squads: Option<&'a [NativeCreatedSquad]>,
    tactics: Option<&'a [NativeSavedSquadTactics]>,
    authored_roster: Option<&'a [(i64, i64, i64)]>,
    casualty_refills: &'a [battle_catalog::CampaignCasualtyRefill],
    /// Exactly the unclaimed, source-priced hulls to award on the
    /// first winning completed battle, never on recorded playback.
    victory_grants: &'a [NativePurchasedShip],
    victory_squads: &'a [NativeCreatedSquad],
}

/// The immutable battle-start career projection required to reproduce a
/// recorded campaign fight after later purchases, losses, and transfers.
/// This is saved outside the run directory before gameplay writes its
/// original replay stream. It never replaces the career's transaction log.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignReplaySetup {
    schema_version: u32,
    kind: String,
    source_config: PathBuf,
    source_config_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_physics: Option<bool>,
    /// Frozen scene, Stage and policy-loader identity for a restart before
    /// the first durable World checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets_sha256: Option<BTreeMap<String, String>>,
    // A recovered World must bind to the exact career projection that
    // purchased, lost and awarded its original physical FleetShips.
    // Historical replay-only setups intentionally have no such digest.
    #[serde(default)]
    career_sha256: Option<String>,
    // The immutable start can precede the first committed World checkpoint.
    #[serde(default)]
    host_recovery_enabled: bool,
    campaign_id: String,
    mission_id: String,
    player_side: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deployed_squads: Option<Vec<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fleet_inspection: Option<NativeFleetCareerHistory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_known: Option<Vec<u8>>,
    #[serde(default)]
    met_scientists: Option<bool>,
    record_fleet_stats: bool,
    bank_player_minerals: bool,
    #[serde(default)]
    bank_on_finished: bool,
    #[serde(default)]
    score_on_victory_only: bool,
    #[serde(default)]
    defeat_salvage_prices: Option<[u64; 3]>,
    #[serde(default)]
    defeat_salvage_first_id: Option<i64>,
    lost_fleet_ids: Option<HashSet<i64>>,
    #[serde(default)]
    enemy_lost_fleet_ids: Option<HashSet<i64>>,
    purchased_ships: Option<Vec<NativePurchasedShip>>,
    #[serde(default)]
    owned_purchases: Option<Vec<NativePurchasedShip>>,
    #[serde(default)]
    retire_on_defeat_types: Vec<u8>,
    #[serde(default)]
    grants_on_finished: bool,
    #[serde(default)]
    evacuation_rewards: bool,
    created_squads: Option<Vec<NativeCreatedSquad>>,
    tactics: Option<Vec<NativeSavedSquadTactics>>,
    authored_roster: Option<Vec<(i64, i64, i64)>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    casualty_refills: Vec<battle_catalog::CampaignCasualtyRefill>,
    // A live recovered battle must award exactly the rewards authorized
    // when its original career snapshot was frozen. Older replay-only
    // setups have no reward projection and remain valid for playback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    victory_grants: Option<Vec<NativePurchasedShip>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    victory_squads: Option<Vec<NativeCreatedSquad>>,
}

impl CampaignReplaySetup {
    fn capture(source: &Path, mission: CampaignMission<'_>)
        -> Result<Self, Box<dyn Error>>
    {
        let source = source.canonicalize()?;
        let bytes = fs::read(&source)?;
        let config: RunConfig = serde_json::from_slice(&bytes)?;
        Ok(Self {
            // Earlier setups must reconstruct their original ship positions.
            schema_version: if mission.exact_fleet_deployment { 6 } else { 5 },
            kind: "native_campaign_replay_setup".to_owned(),
            source_config_sha256: format!("{:x}", Sha256::digest(&bytes)),
            archived_physics: None,
            assets_sha256: Some(native_start_asset_digests(&source, &config)?),
            source_config: source,
            career_sha256: None,
            host_recovery_enabled: config.host_recovery_checkpoint.is_some(),
            campaign_id: mission.campaign_id.to_owned(),
            mission_id: mission.mission_id.to_owned(),
            player_side: mission.player_side,
            deployed_squads: mission.deployed_squads.map(<[i64]>::to_vec),
            fleet_inspection: mission.fleet_inspection.cloned(),
            codex_known: mission.codex_known.map(<[u8]>::to_vec),
            met_scientists: mission.met_scientists,
            record_fleet_stats: mission.record_fleet_stats,
            bank_player_minerals: mission.bank_player_minerals,
            bank_on_finished: mission.bank_on_finished,
            score_on_victory_only: mission.score_on_victory_only,
            defeat_salvage_prices: mission.defeat_salvage_prices,
            defeat_salvage_first_id: mission.defeat_salvage_first_id,
            lost_fleet_ids: mission.lost_fleet_ids.cloned(),
            enemy_lost_fleet_ids: mission.enemy_lost_fleet_ids.cloned(),
            purchased_ships: mission.purchased_ships.map(|ships| ships.to_vec()),
            owned_purchases: mission.owned_purchases.map(|ships| ships.to_vec()),
            retire_on_defeat_types: mission.retire_on_defeat_types.to_vec(),
            grants_on_finished: mission.grants_on_finished,
            evacuation_rewards: mission.evacuation_rewards,
            created_squads: mission.created_squads.map(|squads| squads.to_vec()),
            tactics: mission.tactics.map(|tactics| tactics.to_vec()),
            authored_roster: mission.authored_roster.map(|roster| roster.to_vec()),
            casualty_refills: mission.casualty_refills.to_vec(),
            victory_grants: Some(mission.victory_grants.to_vec()),
            victory_squads: Some(mission.victory_squads.to_vec()),
        })
    }

    fn load(path: &Path, replay: bool) -> Result<Self, Box<dyn Error>> {
        let mut setup: Self = serde_json::from_slice(&fs::read(path)?)?;
        if !(1..=6).contains(&setup.schema_version) ||
            (setup.schema_version >= 5 && setup.assets_sha256.as_ref()
                .is_none_or(|assets| assets.is_empty())) ||
            setup.kind != "native_campaign_replay_setup" ||
            setup.campaign_id.is_empty() || setup.mission_id.is_empty() ||
            !(1..=2).contains(&setup.player_side) ||
            !setup.source_config.is_absolute()
        {
            return Err(invalid("invalid recorded campaign battle configuration").into());
        }
        let use_archive = replay && setup.archived_physics == Some(true);
        let source = if use_archive {
            let candidate = path.with_file_name("replay-source-run.json");
            if !fs::symlink_metadata(&candidate)?.file_type().is_file() {
                return Err(invalid("recorded campaign archive is not a regular file").into());
            }
            candidate.canonicalize()?
        } else {
            setup.source_config.canonicalize()?
        };
        let bytes = fs::read(&source)?;
        if format!("{:x}", Sha256::digest(&bytes)) != setup.source_config_sha256 {
            return Err(invalid("recorded campaign source configuration changed").into());
        }
        if use_archive {
            let config: RunConfig = serde_json::from_slice(&bytes)?;
            let root = source.parent().ok_or_else(|| invalid("recorded campaign has no asset directory"))?;
            for asset in config.levels.iter().map(|level| &level.scene)
                .chain(config.collision_matrix.iter()).chain(config.stage_palette.iter())
            {
                let file = replay_asset_path(root, asset, false)?
                    .ok_or_else(|| invalid("unsafe recorded campaign asset path"))?;
                if !fs::symlink_metadata(&file)?.file_type().is_file() {
                    return Err(invalid("recorded campaign asset is not a regular file").into());
                }
            }
            if setup.assets_sha256.as_ref() != Some(&native_start_asset_digests(&source, &config)?) {
                return Err(invalid("recorded campaign physical archive changed").into());
            }
            setup.source_config = source;
        }
        Ok(setup)
    }

    // Offline replay never mutates the current career, even when its
    // saved setup contains the original run's frozen victory rewards.
    fn mission(&self) -> CampaignMission<'_> {
        CampaignMission {
            exact_fleet_deployment: self.schema_version >= 6,
            fish_tank_target: None,
            fish_tank_unlock_path: None,
            campaign_id: &self.campaign_id,
            mission_id: &self.mission_id,
            campaign_objective: None,
            carrier_reward_suppression: false,
            player_side: self.player_side,
            deployed_squads: self.deployed_squads.as_deref(),
            fleet_inspection: self.fleet_inspection.as_ref(),
            codex_known: self.codex_known.as_deref(),
            met_scientists: self.met_scientists,
            record_fleet_stats: self.record_fleet_stats,
            bank_player_minerals: self.bank_player_minerals,
            bank_on_finished: self.bank_on_finished,
            score_on_victory_only: self.score_on_victory_only,
            defeat_salvage_prices: self.defeat_salvage_prices,
            defeat_salvage_first_id: self.defeat_salvage_first_id,
            lost_fleet_ids: self.lost_fleet_ids.as_ref(),
            enemy_lost_fleet_ids: self.enemy_lost_fleet_ids.as_ref(),
            purchased_ships: self.purchased_ships.as_deref(),
            owned_purchases: self.owned_purchases.as_deref(),
            retire_on_defeat_types: &self.retire_on_defeat_types,
            grants_on_finished: self.grants_on_finished,
            evacuation_rewards: self.evacuation_rewards,
            created_squads: self.created_squads.as_deref(),
            tactics: self.tactics.as_deref(),
            authored_roster: self.authored_roster.as_deref(),
            casualty_refills: &self.casualty_refills,
            victory_grants: &[],
            victory_squads: &[],
        }
    }

    // Restore the ORIGINAL live career contract. No freshly computed
    // prizes or squad grants may enter a resumed World after a crash.
    fn recovery_mission(&self) -> Result<CampaignMission<'_>, Box<dyn Error>> {
        let grants = self.victory_grants.as_deref()
            .ok_or_else(|| invalid("recovered campaign lacks frozen victory grants"))?;
        let squads = self.victory_squads.as_deref()
            .ok_or_else(|| invalid("recovered campaign lacks frozen victory squads"))?;
        let mut mission = self.mission();
        mission.victory_grants = grants;
        mission.victory_squads = squads;
        Ok(mission)
    }
}

#[derive(Serialize, Deserialize)]
struct CampaignOutcome {
    campaign_id: String,
    mission_id: String,
    player_side: i32,
    winner_side: i32,
    /// Physical objective result, distinct from an ordinary faction win.
    /// Historical receipts did not record this and retain their original
    /// winner-based interpretation; new native mission receipts always do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mission_success: Option<bool>,
    /// Original durable result owns these one-time rewards. A replay or
    /// incomplete/defeated mission never mints a FleetShip.
    #[serde(default)]
    awarded_ships: Vec<NativePurchasedShip>,
    /// Source Neptune I defeat grants Bee reserves paid entirely by the
    /// opponent's surviving mined minerals, not by the player account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    defeat_salvage_ships: Vec<NativePurchasedShip>,
    #[serde(default)]
    awarded_squads: Vec<NativeCreatedSquad>,
    /// One permanent source campaign action, committed with this battle's
    /// successful run_final rather than written as a separate career edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_fleet_ids: Vec<i64>,
    /// Count from the same authoritative physical survival episode that
    /// supplied mission terminal state, not a separate campaign timer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evacuated_personnel: Option<u32>,
    /// Source endings can withhold a Carrier grant: Neptune III defers it,
    /// while Titania II skips a duplicate when the career already has one.
    /// Career reconstruction validates the exact source-specific adjustment.
    #[serde(default, skip_serializing_if = "is_false")]
    carrier_reward_suppressed: bool,
}

fn is_false(value: &bool) -> bool { !*value }

impl CampaignOutcome {
    fn mission_victory(&self) -> bool {
        self.mission_success.unwrap_or(self.winner_side == self.player_side)
    }

    fn ending_awards(&self, minerals_received: Option<u64>)
        -> io::Result<bees_host::presentation::NativeCampaignEndingAwards>
    {
        Ok(bees_host::presentation::NativeCampaignEndingAwards {
            ships_received: u32::try_from(self.awarded_ships.len())
                .map_err(|_| invalid("campaign source FleetShip reward count overflow"))?,
            minerals_received,
            squads_received: self.awarded_squads.len(),
            enemy_salvage_ships: self.defeat_salvage_ships.len(),
            retired_fleet_ships: self.retired_fleet_ids.len(),
            evacuated_personnel: self.evacuated_personnel,
        })
    }

    fn banks_minerals(&self, enabled: bool, on_finished: bool) -> bool {
        enabled && (on_finished || self.mission_victory())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignFleetShipOutcome {
    fleet_ship_id: i64,
    side: i32,
    /// Immutable class observed on the real completed CombatWorld hull.
    /// Earlier committed receipts omit this; do not infer their class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ship_type: Option<u8>,
    minerals_mined_this_level: i32,
    /// None only for summaries written before native loss persistence.
    /// A safe extraction or WarpGate return does not set this flag.
    #[serde(default)]
    is_dead: Option<bool>,
    #[serde(default)]
    combat: Option<NativeFleetCombatStats>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportedFreeplayTracking {
    baseline: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    battle_nonce: Option<u64>,
    side: i32,
    ships: Vec<ImportedFreeplayShip>,
    #[serde(default)]
    tracks_saved_squads: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    created_squads: Vec<OwnedFreeplaySquadDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inspection_sha256: Option<String>,
}

const FREEPLAY_CAREER_ASSET: &str = "freeplay-career.json";
const FREEPLAY_CAREER_LIMIT: u64 = 32 * 1024 * 1024;

fn read_freeplay_career(root: &Path, expected: &str) -> io::Result<NativeFleetCareerHistory> {
    let path = root.join(FREEPLAY_CAREER_ASSET);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() || metadata.len() > FREEPLAY_CAREER_LIMIT {
        return Err(invalid("invalid frozen FreePlay career asset"));
    }
    let bytes = fs::read(&path)?;
    if format!("{:x}", Sha256::digest(&bytes)) != expected {
        return Err(invalid("frozen FreePlay career asset changed"));
    }
    let history: NativeFleetCareerHistory = serde_json::from_slice(&bytes)?;
    if history.ships.iter().any(|(&id, ship)| id != ship.fleet_ship_id ||
        ship.ranks.contains(&Some(0)) ||
        ship.battles_won.zip(ship.battles_fought).is_some_and(|(wins, battles)| wins > battles))
    {
        return Err(invalid("invalid FleetShip in frozen FreePlay career asset"));
    }
    Ok(history)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedFreeplaySquadDraft {
    id: i64,
    name: String,
    slots: Vec<OwnedFreeplayReserveSlot>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnedFreeplayReserveSlot {
    source_id: i64,
    offset: [f32; 2],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportedFreeplayShip {
    source_id: i64,
    battle_id: i64,
    ship_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_squad_id: Option<i64>,
}

#[cfg(feature = "client")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportedFreeplayOutcome {
    baseline: String,
    ships: Vec<CampaignFleetShipOutcome>,
}

/// An authored saved squad is not a transient Stage squad ItemId. Ship IDs
/// are mapped to persistent FleetShip identities before world construction.
struct CampaignSquadSource {
    saved_squad_id: i64,
    side: i32,
    fleet_ship_ids: Vec<i64>,
    deferred: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignSquadOutcome {
    saved_squad_id: i64,
    side: i32,
    ships_deployed: u64,
    ships_lost: u64,
    damage_done: u64,
    damage_received: u64,
    kills: u64,
}

/// Shared desktop/CLI save root. Explicit library --output-dir still owns
/// its caller-selected path; a direct multiplayer connection uses this
/// standard per-user location without placing state alongside credentials.
#[cfg(feature = "client")]
fn default_native_user_save_root(fallback: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|profile| profile.join("AppData").join("Local")))
            .unwrap_or_else(|| fallback.to_path_buf())
            .join("BeesNative")
    }
    #[cfg(not(windows))]
    {
        let xdg = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from).filter(|path| path.is_absolute());
        xdg.or_else(|| env::var_os("HOME")
            .map(PathBuf::from).filter(|path| path.is_absolute())
            .map(|home| home.join(".local").join("share")))
            .unwrap_or_else(|| fallback.to_path_buf())
            .join("bees-native")
    }
}

/// Both the graphical native invite generator and the headless server
/// credential command issue the identical, independent CSPRNG secrets.
fn new_multiplayer_side_tokens() -> io::Result<[String; 2]> {
    let mut random = [[0_u8; 32]; 2];
    for secret in &mut random {
        getrandom::getrandom(secret).map_err(|error|
            io::Error::new(ErrorKind::Other,
                format!("native multiplayer credential entropy unavailable: {error}")))?;
    }
    Ok(random.map(|bytes| bytes.iter()
        .map(|byte| format!("{byte:02x}")).collect::<String>()))
}

/// Generate host-owned, side-specific secrets with the OS CSPRNG.
///
/// This produces ONE JSON credential file consumed by the existing
/// authoritative host and two standalone player files consumed by the
/// existing Rust/Tk remote clients. No token is printed to the console,
/// embedded in a release or stored in a game checkpoint.
fn generate_server_credentials(
    path: &Path, with_spectators: bool, commander_side: Option<usize>,
) -> io::Result<()> {
    if commander_side.is_some_and(|side| !matches!(side, 1 | 2)) {
        return Err(invalid("native multiplayer commander side must be 1 or 2"));
    }
    if path.as_os_str().is_empty() {
        return Err(invalid("server credentials require a new directory"));
    }
    let folder = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let folder = folder.as_path();
    let parent = folder.parent().ok_or_else(|| invalid(
        "server credential directory requires an existing parent"
    ))?;
    if !parent.is_dir() || parent.symlink_metadata()?.file_type().is_symlink() {
        return Err(invalid("server credential parent must be a real directory"));
    }

    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    // mkdir is exclusive on every supported OS. A previously issued
    // credential directory is never silently overwritten or rotated.
    builder.create(folder)?;
    let created = (|| -> io::Result<()> {
        bees_private_permissions::protect_private_directory(folder)?;
        let tokens = new_multiplayer_side_tokens()?;
        // The host cannot advertise a human token on a scripted/learned
        // opponent side: only the explicitly selected commander has
        // authority. No second credential file is created accidentally.
        let mut server = serde_json::Map::new();
        for side in 1..=2 {
            if commander_side.is_none_or(|selected| side == selected) {
                server.insert(side.to_string(), json!(&tokens[side - 1]));
            }
        }
        let server = serde_json::Value::Object(server).to_string();

        fn write_private(file: &Path, contents: &[u8]) -> io::Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut output = options.open(file)?;
            bees_private_permissions::protect_private_file(file)?;
            output.write_all(contents)?;
            output.sync_all()
        }
        write_private(&folder.join("host-side-tokens.json"), server.as_bytes())?;
        for side in 1..=2 {
            if commander_side.is_none_or(|selected| side == selected) {
                write_private(
                    &folder.join(format!("side-{side}.token")),
                    tokens[side - 1].as_bytes(),
                )?;
            }
        }
        if with_spectators {
            // Spectators have an entirely separate credential set. The
            // existing transport authenticates them as read-only; a
            // spectator invite never grants a commander command seat.
            let viewers = new_multiplayer_side_tokens()?;
            let mut spectator_map = serde_json::Map::new();
            for side in 1..=2 {
                if commander_side.is_none_or(|selected| side == selected) {
                    spectator_map.insert(side.to_string(), json!(&viewers[side - 1]));
                    write_private(
                        &folder.join(format!("spectator-{side}.token")),
                        viewers[side - 1].as_bytes(),
                    )?;
                }
            }
            write_private(
                &folder.join("host-spectator-tokens.json"),
                serde_json::Value::Object(spectator_map).to_string().as_bytes(),
            )?;
        }
        #[cfg(unix)]
        fs::File::open(folder)?.sync_all()?;
        Ok(())
    })();
    if created.is_err() {
        // This invocation exclusively created the directory. A partial
        // secret set must never be treated as a valid host configuration.
        let _ = fs::remove_dir_all(folder);
    }
    created?;
    println!("{}", json!({
        "kind": "native_remote_credentials_created",
        "host_credentials": folder.join("host-side-tokens.json"),
        "side_1_client_token": if commander_side.is_none_or(|side| side == 1) {
            Some(folder.join("side-1.token"))
        } else { None },
        "side_2_client_token": if commander_side.is_none_or(|side| side == 2) {
            Some(folder.join("side-2.token"))
        } else { None },
        "spectator_host_credentials": if with_spectators {
            Some(folder.join("host-spectator-tokens.json"))
        } else { None },
        "spectator_1_token": if with_spectators &&
            commander_side.is_none_or(|side| side == 1) {
            Some(folder.join("spectator-1.token"))
        } else { None },
        "spectator_2_token": if with_spectators &&
            commander_side.is_none_or(|side| side == 2) {
            Some(folder.join("spectator-2.token"))
        } else { None },
    }));
    Ok(())
}

pub fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let first = match args.next() {
        Some(value) => value,
        None => {
            #[cfg(feature = "client")]
            {
                // A packaged desktop binary launches its library directly.
                // Explicit CLI run/play commands retain their original cwd.
                let executable = env::current_exe()?.canonicalize()?;
                if let Some(folder) = executable.parent() {
                    let library = folder.join("examples").join("native-library.json");
                    if library.is_file() {
                        let saves = default_native_user_save_root(folder);
                        env::set_current_dir(folder)?;
                        return run_library(&library, &saves);
                    }
                }
            }
            return Err(invalid(USAGE).into());
        }
    };
    if first == "--help" || first == "-h" {
        println!("{USAGE}");
        return Ok(());
    }
    if first == "hivemind-user-data" {
        let endpoint = args.next().and_then(|value| value.into_string().ok())
            .ok_or_else(|| invalid(USAGE))?;
        let user_identity = args.next().and_then(|value| value.into_string().ok())
            .ok_or_else(|| invalid(USAGE))?;
        let data_file = args.next().and_then(|value| value.into_string().ok())
            .ok_or_else(|| invalid(USAGE))?;
        let mut operation = None;
        let mut checkpoint = None;
        let mut auth_ticket_env = None;
        let mut campaign_catalog = None;
        let mut challenge_catalog = None;
        let mut allow_insecure_loopback = false;
        let mut replace_native_profile_backup = false;
        while let Some(flag) = args.next() {
            match flag.to_str() {
                Some("--get") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::Get(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--get-campaign-checkpoint") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::GetCampaignCheckpoint(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--import-unity-profile") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::ImportUnityProfile(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--store") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::Store(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--backup-native-profile") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::BackupNativeProfile(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--restore-native-profile") if operation.is_none() =>
                    operation = Some(NativeUserDataOperation::RestoreNativeProfile(PathBuf::from(
                        args.next().ok_or_else(|| invalid(USAGE))?,
                    ))),
                Some("--checkpoint") if checkpoint.is_none() =>
                    checkpoint = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--campaign-catalog") if campaign_catalog.is_none() =>
                    campaign_catalog = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--challenge-catalog") if challenge_catalog.is_none() =>
                    challenge_catalog = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--auth-ticket-env") if auth_ticket_env.is_none() =>
                    auth_ticket_env = Some(args.next().and_then(|value| value.into_string().ok())
                        .ok_or_else(|| invalid(USAGE))?),
                Some("--allow-insecure-loopback") if !allow_insecure_loopback =>
                    allow_insecure_loopback = true,
                Some("--replace-native-profile-backup") if !replace_native_profile_backup =>
                    replace_native_profile_backup = true,
                _ => return Err(invalid(USAGE).into()),
            }
        }
        let operation = operation.ok_or_else(|| invalid(USAGE))?;
        let checkpoint = checkpoint.ok_or_else(|| invalid(USAGE))?;
        if (campaign_catalog.is_some() || challenge_catalog.is_some()) &&
            !matches!(&operation,
                NativeUserDataOperation::GetCampaignCheckpoint(_) |
                NativeUserDataOperation::ImportUnityProfile(_)
            )
        {
            return Err(invalid("career catalogs require --get-campaign-checkpoint").into());
        }
        let (user_id, auth_ticket) = if user_identity == "steam" {
            if auth_ticket_env.is_some() {
                return Err(invalid("Steam identity cannot be combined with --auth-ticket-env").into());
            }
            #[cfg(feature = "client")]
            {
                let identity = steam_auth::identity().ok_or_else(|| invalid(
                    "Steam identity or HiveMind Web API ticket is unavailable",
                ))?;
                (identity.user_id, Some(identity.ticket_hex))
            }
            #[cfg(not(feature = "client"))]
            return Err(invalid("Steam identity requires a client-enabled build").into());
        } else {
            let user_id = user_identity.parse::<u64>()
                .map_err(|_| invalid("user-id must be a positive integer or 'steam'"))?;
            let auth_ticket = auth_ticket_env.map(|name| env::var(&name)
                .map_err(|error| contextual("HiveMind authentication ticket environment variable", error)))
                .transpose()?;
            (user_id, auth_ticket)
        };
        return run_hivemind_user_data(
            endpoint, user_id, data_file, &checkpoint, operation,
            auth_ticket, allow_insecure_loopback,
            replace_native_profile_backup,
            campaign_catalog.as_deref(), challenge_catalog.as_deref(),
        );
    }
    if first == "extract-unity-campaign-checkpoint" {
        let source = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let mut campaign_catalog = None;
        let mut challenge_catalog = None;
        while let Some(flag) = args.next() {
            match flag.to_str() {
                Some("--campaign-catalog") if campaign_catalog.is_none() =>
                    campaign_catalog = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--challenge-catalog") if challenge_catalog.is_none() =>
                    challenge_catalog = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                _ => return Err(invalid(USAGE).into()),
            }
        }
        return run_extract_unity_campaign_checkpoint(
            &source, &output, campaign_catalog.as_deref(), challenge_catalog.as_deref(),
        );
    }
    #[cfg(feature = "client")]
    if first == "import-unity-controls" {
        let file = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let profile = match args.next() {
            None => None,
            Some(flag) if flag == "--output-dir" => Some(PathBuf::from(
                args.next().ok_or_else(|| invalid(USAGE))?,
            )),
            _ => return Err(invalid(USAGE).into()),
        };
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        bees_host::presentation::import_unity_controls_for_profile(&file, profile.as_deref())?;
        return Ok(());
    }
    if first == "import-unity-progress" {
        let source = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        UnityLibraryProgress::import(&source, &output)?;
        return Ok(());
    }
    #[cfg(feature = "client")]
    if first == "freeplay-fleet-status" {
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        unity_freeplay::OwnedFreeplayFleet::print_status(&output)?;
        return Ok(());
    }
    #[cfg(feature = "client")]
    if first == "import-unity-freeplay-fleet" {
        let fleet = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let mut field = |name: &str| {
            if args.next().is_none_or(|flag| flag != name) { return Err(invalid(USAGE)); }
            args.next().map(PathBuf::from).ok_or_else(|| invalid(USAGE))
        };
        let squads = field("--squads")?;
        let output = field("--output-dir")?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        unity_freeplay::OwnedFreeplayFleet::import(
            unity_freeplay::FleetFiles { fleet: &fleet, squads: &squads }, &output,
        )?;
        return Ok(());
    }
    #[cfg(feature = "client")]
    if first == "import-unity-freeplay" {
        let source = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let level = match args.next().as_deref().and_then(|value| value.to_str()) {
            Some("--all") => None,
            Some("--level") => Some(args.next().as_deref().and_then(|value|
                value.to_str().and_then(|value| value.parse::<i64>().ok())
            ).ok_or_else(|| invalid(USAGE))?),
            _ => return Err(invalid(USAGE).into()),
        };
        let mut template = None;
        let mut output = None;
        let mut campaign_catalogs = Vec::new();
        let mut configuration = None;
        let mut collision_matrix = None;
        let mut starting_settings = None;
        let mut keep_obstacles = false;
        let mut enemy_squads = None;
        let mut enemy_fleet = None;
        let mut player_squads = None;
        let mut player_fleet = None;
        let mut deploy = None;
        let mut hull_sources = Vec::new();
        while let Some(flag) = args.next() {
            match flag.to_str() {
                Some("--template") if template.is_none() =>
                    template = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--output-dir") if output.is_none() =>
                    output = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--campaign-catalog") if campaign_catalogs.len() < 8 =>
                    campaign_catalogs.push(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--unity-configuration") if configuration.is_none() =>
                    configuration = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--collision-matrix") if collision_matrix.is_none() =>
                    collision_matrix = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--starting-settings") if starting_settings.is_none() =>
                    starting_settings = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--keep-template-obstacles") if !keep_obstacles => keep_obstacles = true,
                Some("--enemy-squads") if enemy_squads.is_none() =>
                    enemy_squads = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--enemy-fleet") if enemy_fleet.is_none() =>
                    enemy_fleet = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--player-squads") if player_squads.is_none() =>
                    player_squads = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--player-fleet") if player_fleet.is_none() =>
                    player_fleet = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--hull-source") if hull_sources.len() < 16 =>
                    hull_sources.push(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--deploy") if deploy.is_none() => {
                    let input = args.next().ok_or_else(|| invalid(USAGE))?;
                    let input = input.to_str().ok_or_else(|| invalid("invalid Unity squad ID list"))?;
                    let mut ids = Vec::new();
                    for value in input.split(',') {
                        ids.push(value.trim().parse::<i64>()
                            .map_err(|error| contextual("invalid Unity squad ID", error))?);
                        if ids.len() > 4096 { return Err(invalid("too many selected Unity squads").into()); }
                    }
                    deploy = Some(ids);
                }
                _ => return Err(invalid(USAGE).into()),
            }
        }
        let external = match (enemy_squads.as_deref(), enemy_fleet.as_deref()) {
            (Some(squads), Some(fleet)) => Some(unity_freeplay::FleetFiles { squads, fleet }),
            (None, None) => None,
            _ => return Err(invalid("external Unity opposition needs both squad and fleet files").into()),
        };
        let player = match (player_squads.as_deref(), player_fleet.as_deref(), deploy.as_deref()) {
            (Some(squads), Some(fleet), Some(squad_ids)) => Some(unity_freeplay::PlayerDeployment {
                files: unity_freeplay::FleetFiles { squads, fleet }, squad_ids,
            }),
            (None, None, None) => None,
            _ => return Err(invalid("Unity player deployment needs --player-squads, --player-fleet and --deploy").into()),
        };
        let output = output.ok_or_else(|| invalid(USAGE))?;
        let starting_settings = starting_settings.as_deref().map(unity_freeplay::StockStartingSettings::load)
            .transpose()?;
        let report = unity_freeplay::import(&source, level, template.as_deref(), &output, keep_obstacles,
            external, player, &hull_sources, &campaign_catalogs,
            unity_freeplay::OriginalSourceFiles {
                configuration: configuration.as_deref(), collision_matrix: collision_matrix.as_deref(),
                starting_settings: starting_settings.as_ref(),
            })?;
        if report.failed != 0 {
            return Err(invalid(format!("{} Unity FreePlay levels could not be imported", report.failed)).into());
        }
        return Ok(());
    }
    if first == "import-unity-fleet-history" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let mut field = |name: &str| {
            if args.next().is_none_or(|flag| flag != name) { return Err(invalid(USAGE)); }
            args.next().ok_or_else(|| invalid(USAGE))
        };
        let output = PathBuf::from(field("--output-dir")?);
        let side = field("--side")?.to_str().and_then(|value| value.parse::<i32>().ok())
            .ok_or_else(|| invalid(USAGE))?;
        let fleet = PathBuf::from(field("--fleet")?);
        let squads = PathBuf::from(field("--squads")?);
        let mut profile = None;
        let mut resume = false;
        let mut restore_owned = false;
        let mut outcomes = None;
        while let Some(flag) = args.next() {
            match flag.to_str() {
                Some("--progress") if profile.is_none() =>
                    profile = Some(PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?)),
                Some("--resume") if !resume => resume = true,
                Some("--restore-owned") if !restore_owned => restore_owned = true,
                Some("--outcomes") if outcomes.is_none() => {
                    let file = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
                    outcomes = Some(unity_library_progress::read_json(&file, 16 * 1024)?);
                }
                _ => return Err(invalid(USAGE).into()),
            }
        }
        if (resume && profile.is_none()) || (outcomes.is_some() && !resume) {
            return Err(invalid("Unity resume requires --progress and --resume").into());
        }
        return run_import_unity_fleet_history(&catalog, &output, side, &fleet, &squads,
            profile.as_deref(), resume.then(|| outcomes.unwrap_or_default()), restore_owned);
    }
    if first == "generate-server-credentials" {
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let destination = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let mut spectators = false;
        let mut commander_side = None;
        while let Some(flag) = args.next() {
            match flag.to_str() {
                Some("--spectators") if !spectators => spectators = true,
                Some("--side") if commander_side.is_none() => {
                    let side = args.next().ok_or_else(|| invalid(USAGE))?;
                    commander_side = match side.to_str() {
                        Some("1") => Some(1),
                        Some("2") => Some(2),
                        _ => return Err(invalid(USAGE).into()),
                    };
                }
                _ => return Err(invalid(USAGE).into()),
            }
        }
        return generate_server_credentials(
            &destination, spectators, commander_side,
        ).map_err(Into::into);
    }
    if first == "hivemind-reconcile" {
        // This command is an OFFLINE checkpoint writer. The game/server
        // using the same connection must be stopped before the operator
        // resolves a 409. It never sends a StoreCommands request itself.
        let checkpoint = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        let operation = args.next().ok_or_else(|| invalid(USAGE))?;
        if operation == "--list" {
            if args.next().is_some() { return Err(invalid(USAGE).into()); }
            // Reuse the same checkpoint owner as a review. This command
            // cannot observe a moving allocator or half-written 409 ledger.
            let connection = DurableHiveMindConnection::open_existing(checkpoint)?;
            let mut unresolved = Vec::new();
            for hash in connection.reconciliation_hashes()
                .map_err(|error| invalid(format!("read HiveMind 409 ledger: {error:?}")))?
            {
                let ids = connection.stale_reconciliation_ids(hash)
                    .map_err(|error| invalid(format!("read stale outcome IDs: {error:?}")))?
                    .ok_or_else(|| invalid("409 reconciliation lost its original IDs"))?;
                unresolved.push(json!({
                    "request_hash": hash,
                    "stale_outcome_ids": ids,
                }));
            }
            println!("{}", json!({
                "kind": "hivemind_reconciliations",
                "unresolved": unresolved,
            }));
            return Ok(());
        }
        if operation != "--review" { return Err(invalid(USAGE).into()); }
        let review_path = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        let review: bees_hivemind::outcomes::ReconciliationReview =
            serde_json::from_slice(&fs::read(review_path)?)?;
        let mut connection = DurableHiveMindConnection::open_existing(checkpoint)?;
        let newly_reviewed = connection.review_reconciliation(review.clone())
            .map_err(|error| invalid(format!(
                "HiveMind 409 review does not match its durable reservation ledger: {error:?}"
            )))?;
        println!("{}", json!({
            "kind": "hivemind_reconciliation_review",
            "request_hash": review.request_hash,
            "stale_outcome_ids": review.stale_outcome_ids,
            "disposition": review.disposition,
            "review_reference": review.review_reference,
            "newly_reviewed": newly_reviewed,
        }));
        return Ok(());
    }
    if first == "status" {
        let catalog_path = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output_root = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        let catalog_path = catalog_path.canonicalize()?;
        let catalog: battle_catalog::BattleCatalog =
            serde_json::from_slice(&fs::read(&catalog_path)?)?;
        catalog.validate()?;
        let progress = catalog.load_progress(&output_root)?;
        let root = catalog_path.parent()
            .ok_or_else(|| invalid("missing campaign catalog directory"))?;
        let roster_probe_start = Instant::now();
        let AuthoredMenuFleet {
            owned: source_ships, destinations: source_squads,
            reservable, failed_scenes, ..
        } = authored_menu_fleet(&catalog, root, &progress);
        let roster_probe_elapsed_ms =
            roster_probe_start.elapsed().as_secs_f64() * 1000.0;
        let observed_source_ship_count = source_ships.len();
        let mut status = catalog.status(&progress);
        status["career_output"] = json!(output_root);
        let known = status["fleet_roster"].as_array()
            .expect("campaign roster projection must be an array")
            .iter().filter_map(|row| row["fleet_ship_id"].as_i64())
            .collect::<HashSet<_>>();
        for (side, id, source_squad, ship_type) in source_ships {
            if known.contains(&id) { continue; }
            status["fleet_roster"].as_array_mut()
                .expect("campaign roster projection must be an array")
                .push(json!({
                    "fleet_ship_id": id,
                    "side": side,
                    "name": progress.fleet_ship_name(id),
                    "acquisition": "authored",
                    "ship_type": ship_type,
                    "saved_squad_id": source_squad,
                    "in_reserve": false,
                    "has_recorded_battle": false,
                    "is_dead": false,
                }));
        }
        status["fleet_roster"].as_array_mut()
            .expect("campaign roster projection must be an array")
            .sort_unstable_by_key(|row| row["fleet_ship_id"].as_i64());
        status["source_roster_probe"] = json!({
            "elapsed_ms": roster_probe_elapsed_ms,
            "source_ships": observed_source_ship_count,
            "source_squads": source_squads.len(),
            "reservable_classes": reservable.len(),
            "failed_scene_probes": failed_scenes,
            "complete": failed_scenes == 0,
        });
        let mut reserve_classes = reservable.into_iter().collect::<Vec<_>>();
        reserve_classes.sort_unstable();
        status["available_reserve_classes"] = json!(reserve_classes.iter()
            .map(|&(side, ship_type)| json!({
                "side": side,
                "ship_type": ship_type,
            })).collect::<Vec<_>>());
        status["available_source_squads"] = json!(source_squads.iter().map(|&(side, id)| json!({
            "side": side,
            "saved_squad_id": id,
            "name": progress.squad_name(id),
            "has_recorded_battle": progress.has_recorded_squad_battle(side, id),
        })).collect::<Vec<_>>());
        println!("{status}");
        return Ok(());
    }
    if first == "squad-create" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--template") {
            return Err(invalid(USAGE).into());
        }
        let template: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_create_saved_squad(&catalog, &output, side, template);
    }
    if first == "squad-duplicate" || first == "squad-form" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--template") {
            return Err(invalid(USAGE).into());
        }
        let template: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        let requested = if first == "squad-form" {
            if args.next().is_none_or(|flag| flag != "--ships") {
                return Err(invalid(USAGE).into());
            }
            let ships = args.next().ok_or_else(|| invalid(USAGE))?;
            let ships = ships.to_string_lossy();
            if ships.is_empty() || ships.len() > 1024 * 20 { return Err(invalid(USAGE).into()); }
            Some(ships.split(',').map(str::parse::<i64>).collect::<Result<Vec<_>, _>>()?)
        } else { None };
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return create_populated_campaign_squad(&catalog, &output, side, template, requested.as_deref());
    }
    if first == "squad-delete" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_retire_saved_squad(&catalog, &output, side, saved_squad_id);
    }
    if first == "squad-name" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--name") {
            return Err(invalid(USAGE).into());
        }
        let name = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().into_owned();
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_name_saved_squad(&catalog, &output, side, id, &name);
    }
    if first == "tactics" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") { return Err(invalid(USAGE).into()); }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") { return Err(invalid(USAGE).into()); }
        let saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--shooting") { return Err(invalid(USAGE).into()); }
        let shooting_strategy_id: u8 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--chase") { return Err(invalid(USAGE).into()); }
        let chase = args.next().ok_or_else(|| invalid(USAGE))?;
        let should_chase = match chase.to_string_lossy().as_ref() {
            "inherit" => None,
            value => Some(value.parse::<bool>()?),
        };
        if args.next().is_none_or(|flag| flag != "--cease-fire") { return Err(invalid(USAGE).into()); }
        let cease_fire: bool = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        let mut match_speed = None;
        let mut color_setting = None;
        let mut formation = None;
        let mut placements: Option<Vec<NativeSavedShipPlacement>> = None;
        while let Some(flag) = args.next() {
            if flag == "--match-speed" && match_speed.is_none() {
                match_speed = Some(args.next().ok_or_else(|| invalid(USAGE))?
                    .to_string_lossy().parse::<bool>()?);
            } else if flag == "--color" && color_setting.is_none() {
                let value = args.next().ok_or_else(|| invalid(USAGE))?;
                color_setting = Some(parse_squad_color_setting(
                    &value.to_string_lossy(),
                )?);
            } else if flag == "--formation" && formation.is_none() {
                let value = args.next().ok_or_else(|| invalid(USAGE))?;
                formation = Some(parse_squad_formation_setting(
                    &value.to_string_lossy(),
                )?);
            } else if flag == "--place-ship" {
                let token = args.next().ok_or_else(|| invalid(USAGE))?;
                let token = token.to_string_lossy();
                let mut parts = token.split(':');
                let id = parts.next().unwrap_or("").parse::<i64>()?;
                let x = parts.next().ok_or_else(|| invalid("ship placement needs fleet-id:x:y"))?
                    .parse::<f32>()?;
                let y = parts.next().ok_or_else(|| invalid("ship placement needs fleet-id:x:y"))?
                    .parse::<f32>()?;
                if parts.next().is_some() {
                    return Err(invalid("ship placement needs fleet-id:x:y").into());
                }
                let list = placements.get_or_insert_with(Vec::new);
                if list.iter().any(|place| place.fleet_ship_id == id) {
                    return Err(invalid("duplicate FleetShip placement in one edit").into());
                }
                list.push(NativeSavedShipPlacement { fleet_ship_id: id, offset: [x, y], absolute_slot: false });
            } else if flag == "--clear-placements" && placements.is_none() {
                placements = Some(Vec::new());
            } else {
                return Err(invalid(USAGE).into());
            }
        }
        return run_set_saved_squad_tactics(&catalog, &output, NativeSavedSquadTactics {
            side, saved_squad_id, shooting_strategy_id, should_chase, cease_fire,
            match_speed, color_setting, formation, placements,
        }, false);
    }
    if first == "reassign-batch" || first == "move-squad-ships" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--from") {
            return Err(invalid(USAGE).into());
        }
        let from: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let destination: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--ships") {
            return Err(invalid(USAGE).into());
        }
        let ships = args.next().ok_or_else(|| invalid(USAGE))?;
        let ships = ships.to_string_lossy();
        if ships.is_empty() || ships.len() > 32768 * 20 ||
            args.next().is_some() {
            return Err(invalid(USAGE).into());
        }
        let ids = ships.split(',').map(str::parse::<i64>)
            .collect::<Result<Vec<_>, _>>()?;
        let order = if first == "move-squad-ships" { SquadMove::Mixed } else { SquadMove::OriginalBatch };
        return move_campaign_squad_ships(&catalog, &output, side, &ids, from, destination, order);
    }
    if first == "reassign" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--ship") {
            return Err(invalid(USAGE).into());
        }
        let fleet_ship_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--from") {
            return Err(invalid(USAGE).into());
        }
        let from_saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let to_saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_reassign_authored_ship(&catalog, &output, side,
            fleet_ship_id, from_saved_squad_id, to_saved_squad_id);
    }
    if first == "transfer-batch" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let destination: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--ships") {
            return Err(invalid(USAGE).into());
        }
        let ships = args.next().ok_or_else(|| invalid(USAGE))?;
        let ships = ships.to_string_lossy();
        if ships.len() > 32768 * 20 || ships.is_empty() ||
            args.next().is_some() {
            return Err(invalid(USAGE).into());
        }
        let fleet_ship_ids = ships.split(',')
            .map(str::parse::<i64>)
            .collect::<Result<Vec<_>, _>>()?;
        return run_transfer_ships(
            &catalog, &output, side, &fleet_ship_ids, destination,
        );
    }
    if first == "transfer" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--ship") {
            return Err(invalid(USAGE).into());
        }
        let fleet_ship_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let to_saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_transfer_ship(&catalog, &output, fleet_ship_id, to_saved_squad_id);
    }
    if first == "build-fleet" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--items") {
            return Err(invalid(USAGE).into());
        }
        let value = args.next().ok_or_else(|| invalid(USAGE))?;
        let value = value.to_string_lossy();
        if value.is_empty() || value.len() > 256 * 64 || args.next().is_some() {
            return Err(invalid("fleet requisition must contain 1..256 ship:destination:count entries").into());
        }
        let mut requisition = Vec::new();
        for item in value.split(',') {
            let mut fields = item.split(':');
            let kind: u8 = fields.next()
                .ok_or_else(|| invalid("fleet order is missing ship type"))?.parse()?;
            let destination: i64 = fields.next()
                .ok_or_else(|| invalid("fleet order is missing saved squad"))?.parse()?;
            let count: u32 = fields.next()
                .ok_or_else(|| invalid("fleet order is missing quantity"))?.parse()?;
            if count == 0 || fields.next().is_some() || requisition.len() >= 256 {
                return Err(invalid("fleet order entries need ship-type:squad-id:quantity").into());
            }
            requisition.push((kind, destination, count));
        }
        return run_build_fleet(&catalog, &output, side, &requisition);
    }
    if first == "build-batch" {
        let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--ship-type") {
            return Err(invalid(USAGE).into());
        }
        let ship_type: u8 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let squad: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--count") {
            return Err(invalid(USAGE).into());
        }
        let count: u32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_build_ships(&catalog, &output, side, ship_type, squad, count);
    }
    if first == "build" {
        let catalog_path = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output_root = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        if args.next().is_none_or(|flag| flag != "--side") {
            return Err(invalid(USAGE).into());
        }
        let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--ship-type") {
            return Err(invalid(USAGE).into());
        }
        let ship_type: u8 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_none_or(|flag| flag != "--squad") {
            return Err(invalid(USAGE).into());
        }
        let saved_squad_id: i64 = args.next().ok_or_else(|| invalid(USAGE))?
            .to_string_lossy().parse()?;
        if args.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_build_ship(&catalog_path, &output_root, side, ship_type, saved_squad_id);
    }
    if first == "replay-campaign" {
        let setup_path = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--replay-inputs") {
            return Err(invalid(USAGE).into());
        }
        let input_trace = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_some() || env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some() {
            return Err(invalid(
                "replay-campaign requires a saved source setup, trace, and a non-listening host",
            ).into());
        }
        // Preserve the original career fleet, but never post its recorded
        // outcome back to the active campaign ledger. The same replay
        // reader checks the original config/model identities and both
        // physical and gameplay signatures for each recorded boundary.
        let setup = CampaignReplaySetup::load(&setup_path, true)?;
        return run_session(&setup.source_config, false, false,
            Some(output), None, Some(input_trace), Some(setup.mission()));
    }
    if first == "campaign" {
        let catalog_path = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
        if args.next().is_none_or(|flag| flag != "--output-dir") {
            return Err(invalid(USAGE).into());
        }
        let output = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        let selector = args.next().ok_or_else(|| invalid(USAGE))?;
        if selector == "--all" {
            if args.next().is_some() { return Err(invalid(USAGE).into()); }
            return run_all_campaign_missions(&catalog_path, &output);
        }
        if selector != "--mission" { return Err(invalid(USAGE).into()); }
        let mission_id = args.next().ok_or_else(|| invalid(USAGE))?;
        let mut flags = args.peekable();
        let serve = flags.next_if(|flag| flag == "--serve").is_some();
        let selected;
        let mode = match flags.next() {
            None => CatalogBattleMode::Headless,
            Some(flag) if serve && flag == "--prepare-deployment" => {
                #[cfg(not(feature = "client"))]
                return Err(invalid("--prepare-deployment requires a build with the client feature").into());
                #[cfg(feature = "client")]
                { CatalogBattleMode::HostedPreparation }
            }
            Some(flag) if flag == "--deploy" => {
                let value = flags.next().ok_or_else(|| invalid(USAGE))?;
                selected = parse_campaign_deployment(value.to_str()
                    .ok_or_else(|| invalid("campaign deployment must contain SavedSquad IDs"))?)?;
                CatalogBattleMode::Selected(&selected)
            }
            Some(flag) if !serve && flag == "--list-deployment" => CatalogBattleMode::ListDeployment,
            _ => return Err(invalid(USAGE).into()),
        };
        if flags.next().is_some() { return Err(invalid(USAGE).into()); }
        return run_campaign_mission(&catalog_path, &output,
            &mission_id.to_string_lossy(), serve, mode);
    }
    if first == "serve-receipts" {
        let game_root = career_saves::resolve_requested_output(
            PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
        )?;
        let mut headless = false;
        let mut max_seconds = None;
        while let Some(option) = args.next() {
            match option.to_str() {
                Some("--headless") if !headless => headless = true,
                Some("--seconds") if max_seconds.is_none() => {
                    let raw = args.next().ok_or_else(|| invalid(USAGE))?;
                    let seconds: u64 = raw.to_str().ok_or_else(||
                        invalid("receipt duration must be a positive integer")
                    )?.parse()?;
                    if !(1..=86_400).contains(&seconds) {
                        return Err(invalid(
                            "receipt duration must be between 1 and 86400 seconds",
                        ).into());
                    }
                    max_seconds = Some(seconds);
                }
                _ => return Err(invalid(USAGE).into()),
            }
        }
        #[cfg(feature = "client")]
        if !headless && max_seconds.is_none() {
            return serve_native_archived_receipts(&game_root);
        }
        // Without the optional desktop client the same executable runs
        // this transport-only service as a normal headless process.
        let _ = headless;
        return serve_native_archived_receipts_headless(&game_root, max_seconds);
    }
    if first == "connect" {
        #[cfg(feature = "client")]
        {
            let address = args.next().ok_or_else(|| invalid(USAGE))?;
            if args.next().is_none_or(|flag| flag != "--token-file") {
                return Err(invalid(USAGE).into());
            }
            let token_file = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
            if args.next().is_none_or(|flag| flag != "--side") {
                return Err(invalid(USAGE).into());
            }
            let side: i32 = args.next().ok_or_else(|| invalid(USAGE))?
                .to_string_lossy().parse()?;
            let spectator = match args.next() {
                None => false,
                Some(value) if value == "--spectate" => true,
                _ => return Err(invalid(USAGE).into()),
            };
            if args.next().is_some() { return Err(invalid(USAGE).into()); }
            // A direct CLI client must recover the same original session
            // after its own process exits. Isolate sessions by endpoint,
            // player side and credential-file identity without copying the
            // private token into the save or introducing a new CLI option.
            let session_key = format!("{:x}", Sha256::digest(format!(
                "{}\0{}\0{}", address.to_string_lossy(), side,
                token_file.canonicalize()?.display(),
            )));
            let session_file = default_native_user_save_root(&env::current_dir()?)
                .join("multiplayer").join(format!("{session_key}.json"));
            let audio_preferences = session_file.parent()
                .and_then(Path::parent)
                .ok_or_else(|| invalid("missing native multiplayer save root"))?
                .join("audio-settings.json");
            return bees_host::presentation::connect_remote(
                &address.to_string_lossy(), &token_file, side,
                Some(&session_file), Some(&audio_preferences), spectator,
            );
        }
        #[cfg(not(feature = "client"))]
        return Err(invalid("Native multiplayer client requires --features client").into());
    }
    if first == "library" {
        #[cfg(feature = "client")]
        {
            let library = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
            if args.next().is_none_or(|flag| flag != "--output-dir") {
                return Err(invalid(USAGE).into());
            }
            let save_root = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
            if args.next().is_some() { return Err(invalid(USAGE).into()); }
            return run_library(&library, &save_root);
        }
        #[cfg(not(feature = "client"))]
        return Err(invalid("The native game library requires building with --features client").into());
    }
    if first == "menu" {
        #[cfg(feature = "client")]
        {
            let catalog = PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?);
            if args.next().is_none_or(|flag| flag != "--output-dir") {
                return Err(invalid(USAGE).into());
            }
            let output = career_saves::resolve_requested_output(
                PathBuf::from(args.next().ok_or_else(|| invalid(USAGE))?),
            )?;
            if args.next().is_some() { return Err(invalid(USAGE).into()); }
            return run_menu(&catalog, &output, false, None, None);
        }
        #[cfg(not(feature = "client"))]
        return Err(invalid("The battle menu requires building with --features client").into());
    }
    let serve = first == "serve";
    let play = first == "play" || serve;
    let mut view = first == "play";
    let config_path = PathBuf::from(if play || first == "run" {
        args.next().ok_or_else(|| invalid(USAGE))?
    } else { first });
    let mut capture = None;
    let mut output = None;
    let mut replay_inputs = None;
    while let Some(flag) = args.next() {
        if flag == "--view" && !view {
            view = true;
        } else if flag == "--capture" && capture.is_none() {
            capture = Some(PathBuf::from(args.next()
                .ok_or_else(|| invalid("--capture requires an output .ppm path"))?));
        } else if flag == "--output-dir" && output.is_none() {
            output = Some(PathBuf::from(args.next()
                .ok_or_else(|| invalid("--output-dir requires a new or recoverable directory path"))?));
        } else if flag == "--replay-inputs" && replay_inputs.is_none() {
            replay_inputs = Some(PathBuf::from(args.next()
                .ok_or_else(|| invalid("--replay-inputs requires a trace path"))?));
        } else {
            return Err(invalid(USAGE).into());
        }
    }
    #[cfg(not(feature = "client"))]
    if view { return Err(invalid("Windowed play requires building with --features client").into()); }
    if replay_inputs.is_some() && output.is_none() {
        return Err(invalid("--replay-inputs requires --output-dir").into());
    }
    if serve {
        if view || replay_inputs.is_some() || output.is_none() ||
            env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_none()
        {
            return Err(invalid(
                "serve requires --output-dir, BEES_NATIVE_REMOTE_LISTEN, and no --view or --replay-inputs",
            ).into());
        }
        // Remote co-op can use the same durable HiveMind command source
        // and network-event trace as live campaign hosting. Mid-session
        // model reloads and asynchronous navigation still lack replayable
        // scheduling, so reject those before creating durable outputs.
        let config: RunConfig = serde_json::from_slice(&fs::read(&config_path)?)?;
        require_replayable_remote_host(&config)?;
    }
    run_session(&config_path, play, view, output, capture, replay_inputs, None)
}

/// A single authoritative rule for recoverable LAN sessions, whether
/// launched directly, from the battle library, or from a campaign catalog.
/// Reject asynchronous systems whose scheduling is not in the input trace.
fn require_replayable_remote_host(config: &RunConfig) -> io::Result<()> {
    if config.levels.len() != 1 ||
        !(1..=64).contains(&config.episodes_per_world) ||
        !config.model_updates.is_empty() || config.navigation_workers.is_some()
    {
        return Err(invalid(
            "remote hosting requires one Level, 1..64 episodes, a fixed model manifest, and no background navigation",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum NativeRoundArchive<'a> {
    Nested,
    #[cfg(feature = "client")]
    QuickBattle,
    #[cfg(feature = "client")]
    GeneratedBattle,
    #[cfg(feature = "client")]
    SavedFreeplay { unlocked_factions: [bool; 2] },
    #[cfg_attr(not(feature = "client"), allow(dead_code))]
    Practice(&'a Path),
}

fn run_session(
    config_path: &Path, play: bool, view: bool, output: Option<PathBuf>,
    capture: Option<PathBuf>, replay_inputs: Option<PathBuf>,
    mission: Option<CampaignMission<'_>>,
) -> Result<(), Box<dyn Error>> {
    run_session_with_queen_access(
        config_path, play, view, output, capture, replay_inputs, mission,
        None, None, &OriginalGameSources::default(), NativeRoundArchive::Nested,
    )
}

#[cfg(feature = "client")]
struct NativeUnsavedRounds(PathBuf);

#[cfg(feature = "client")]
impl NativeUnsavedRounds {
    fn create() -> io::Result<Self> {
        let prefix = format!("bees-rounds-{}", std::process::id());
        let temp = env::temp_dir();
        let directory = {
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            builder
        };
        for suffix in 0..1024 {
            let path = temp.join(format!("{prefix}-{suffix}"));
            match directory.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(invalid("could not allocate a directory for unsaved native rounds"))
    }
}

#[cfg(feature = "client")]
impl Drop for NativeUnsavedRounds {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("Could not remove unsaved native rounds {}: {error}", self.0.display());
        }
    }
}

/// Challenge completion is a player-side FreePlay entitlement, not a
/// simulation flag or a second campaign ledger. The library reads only
/// committed original Challenge mission outcomes before entering this
/// session, including when the player reopens Squad Maker after a rematch.
fn run_session_with_queen_access(
    config_path: &Path, play: bool, view: bool, output: Option<PathBuf>,
    capture: Option<PathBuf>, replay_inputs: Option<PathBuf>,
    mission: Option<CampaignMission<'_>>, original_queen: Option<&Value>,
    original_factory: Option<&Value>, sources: &OriginalGameSources,
    round_archive: NativeRoundArchive<'_>,
) -> Result<(), Box<dyn Error>> {
    run_session_with_freeplay_access(
        config_path, play, view, output, capture, replay_inputs, mission,
        original_queen, original_factory, sources, round_archive,
        #[cfg(feature = "client")]
        None,
    )
}

fn run_session_with_freeplay_access(
    config_path: &Path, play: bool, view: bool, output: Option<PathBuf>,
    capture: Option<PathBuf>, mut replay_inputs: Option<PathBuf>,
    mission: Option<CampaignMission<'_>>, original_queen: Option<&Value>,
    original_factory: Option<&Value>, sources: &OriginalGameSources,
    round_archive: NativeRoundArchive<'_>,
    #[cfg(feature = "client")] freeplay: Option<&FreeplayRosterAccess<'_>>,
) -> Result<(), Box<dyn Error>> {
    #[cfg(feature = "client")]
    if play && view && matches!(round_archive,
        NativeRoundArchive::QuickBattle |
        NativeRoundArchive::GeneratedBattle |
        NativeRoundArchive::SavedFreeplay { .. })
    {
        let save_root = numbered_library_battle(output.as_deref())
            .and_then(|(game, _)| game.parent()?.parent());
        if let Some(save_root) = save_root {
            if let Ok(mut controls) =
                bees_host::presentation::NativeControls::load_for_profile(Some(save_root))
            {
                controls.mark_played_before();
            }
        }
    }
    let mut config_path = config_path.canonicalize()?;
    let mut replay_number = 0_u64;
    let mut source_output = output.clone();
    let mut battle_output = source_output.clone();
    let mut battle_capture = capture.clone();
    let mut grants_awarded = false;
    #[cfg(feature = "client")]
    let mut unsaved_rounds = None;
    while let Some(restart) = run_battle(&config_path, play, view, battle_output.as_deref(), battle_capture.as_deref(),
        replay_number, replay_inputs.as_deref(), round_archive, mission.map(|mut active| {
            if grants_awarded {
                active.victory_grants = &[];
                active.victory_squads = &[];
            }
            active
        }))? {
        #[cfg(feature = "client")]
        if restart.switch_to_fish_tank {
            let target = mission.and_then(|mission| mission.fish_tank_target)
                .ok_or_else(|| invalid("the current campaign library has no Fish Tank"))?;
            run_library_quick_battle(
                target.save_root, target.game_id, target.config,
                original_queen, original_factory, sources, NativeRoundArchive::QuickBattle,
            )?;
            break;
        }
        // The result screen may launch a rematch without returning to the
        // campaign menu. The initial career projection is still pinned in
        // this session, so do not issue an already-committed reward twice.
        if !grants_awarded && mission.is_some_and(|active|
            !active.victory_grants.is_empty() || !active.victory_squads.is_empty()
        ) {
            if let Some(directory) = &battle_output {
                let receipt: Value = serde_json::from_slice(
                    &fs::read(directory.join("rollout-summary.json"))?,
                )?;
                grants_awarded = ["awarded_ships", "awarded_squads"]
                    .iter().any(|field| receipt["campaign_outcome"][field]
                        .as_array().is_some_and(|rows| !rows.is_empty()));
            }
        }
        #[cfg(feature = "client")]
        if let (true, NativeRoundArchive::SavedFreeplay { unlocked_factions }) =
            (restart.choose_new_squads, round_archive)
        {
            let save_root = native_library_save_root(battle_output.as_deref())
                .ok_or_else(|| invalid("saved-level squad selection needs a game library"))?;
            let prior_output = battle_output.as_deref()
                .ok_or_else(|| invalid("saved-level squad selection needs its original run"))?;
            let level = saved_freeplay_edit_source(&config_path, prior_output)?;
            let available = recorded_library::list_fleet_builds(save_root, false)?;
            let fleets = available.iter().collect::<Vec<_>>();
            let selection = choose_saved_freeplay_deployment(
                &config_path, &level, &fleets, freeplay, unlocked_factions, restart.preferred_player_side,
            )?;
            let (source, output) = match selection {
                SavedFreeplaySelection::Cancelled => break,
                SavedFreeplaySelection::Original => {
                    let start = QuickBattleStart::capture(&config_path, false)?;
                    let next = stage_repeat_library_battle(
                        &config_path, prior_output, round_archive, start.as_ref(),
                    )?;
                    (config_path.clone(), next)
                }
                SavedFreeplaySelection::Variant(variant) =>
                    stage_saved_freeplay_deployment(save_root, variant)?,
            };
            battle_capture = capture.as_ref().map(|_| output.join("final.ppm"));
            config_path = source;
            source_output = Some(output.clone());
            battle_output = Some(output);
            replay_number = 0;
            replay_inputs = None;
            continue;
        }
        #[cfg(feature = "client")]
        if restart.choose_new_squads {
            // The current run_final, player trace and host teardown have
            // completed. The fleet-skirmish game-library caller continues
            // to hold its exclusive writer lease across this transition.
            // Re-enter the *same* native authoring/simulation pipeline.
            let save_root=native_library_save_root(battle_output.as_deref())
                .ok_or_else(||invalid("squad maker requires a native game library"))?;
            let Some(choice)=fleet_builder::choose_for_preferred_side(
                save_root, restart.preferred_player_side,
                original_queen, original_factory, sources,
            )? else {
                // Cancelling Squad Maker returns to the library rather
                // than restoring the already-retired CombatWorld.
                break;
            };
            let new_output=new_library_battle_output(
                save_root,fleet_builder::GAME_ID,
            )?;
            let parent=new_output.parent().ok_or_else(||
                invalid("new Fleet Builder battle has no source archive directory"))?;
            let source=fleet_builder::archive(parent,choice)?;
            let start=QuickBattleStart::capture(&source,false)?
                .ok_or_else(||invalid("new Fleet Builder game has no recovery contract"))?;
            save_native_quick_battle_start(&new_output,&start)?;
            config_path=source;
            source_output=Some(new_output.clone());
            battle_output=Some(new_output);
            battle_capture=None;
            replay_number=0;
            replay_inputs=None;
            continue;
        }
        #[cfg(feature = "client")]
        if restart.fresh_round.is_some_and(|mode| matches!(mode, NativeBattleScoreMode::FishTank)
            || !matches!(round_archive, NativeRoundArchive::Nested))
        {
            if let Some(prior) = source_output.as_deref()
                .filter(|path| numbered_library_battle(Some(path)).is_some())
            {
                let selection = match (round_archive, restart.fresh_round, freeplay) {
                    (NativeRoundArchive::SavedFreeplay { .. }, Some(NativeBattleScoreMode::Freeplay), Some(access)) =>
                        prepare_owned_freeplay_rematch(&config_path, prior, access)?,
                    _ => SavedFreeplaySelection::Original,
                };
                let (source, next) = match selection {
                    SavedFreeplaySelection::Cancelled => break,
                    SavedFreeplaySelection::Original => {
                        let start = QuickBattleStart::capture(&config_path, false)?;
                        let next = stage_repeat_library_battle(&config_path, prior, round_archive, start.as_ref())?;
                        (config_path.clone(), next)
                    }
                    SavedFreeplaySelection::Variant(variant) => {
                        let save_root = native_library_save_root(Some(prior))
                            .ok_or_else(|| invalid("FreePlay rematch needs a game library"))?;
                        stage_saved_freeplay_deployment(save_root, variant)?
                    }
                };
                println!("{}", json!({
                    "kind": "native_quick_battle_next_round",
                    "source": source, "run": next,
                }));
                battle_capture = capture.as_ref().map(|_| next.join("final.ppm"));
                config_path = source;
                source_output = Some(next.clone());
                battle_output = Some(next);
                replay_number = 0;
                replay_inputs = None;
                continue;
            }
        }
        replay_number = replay_number.checked_add(1).ok_or_else(|| invalid("replay count exhausted"))?;
        // Both post-match replay and an in-battle FreePlay restart use
        // the same complete World teardown and next-session construction.
        let round_name = format!("replay-{replay_number:04}");
        battle_output = source_output.as_ref().map(|root| root.join(&round_name));
        #[cfg(feature = "client")]
        if battle_output.is_none() {
            // The first direct run may write to paths authored in its config.
            // Later rounds must leave those files intact and own fresh output.
            if unsaved_rounds.is_none() {
                unsaved_rounds = Some(NativeUnsavedRounds::create()?);
            }
            battle_output = unsaved_rounds.as_ref().map(|scratch| scratch.0.join(&round_name));
        }
        battle_capture = capture.as_ref().map(|path| {
            battle_output.as_ref().filter(|_| source_output.is_some()).map_or_else(|| {
                let mut name = path.file_stem().unwrap_or_default().to_os_string();
                name.push(format!("-replay-{replay_number:04}"));
                let mut result = path.with_file_name(name);
                result.set_extension(path.extension().unwrap_or_default());
                result
            }, |next| next.join("final.ppm"))
        });
        replay_inputs = restart.replay_inputs;
    }
    Ok(())
}

/// Frozen launch input identity for the physical source Level and the
/// model loader. The manifest already pins every policy weight by SHA-256;
/// the resident worker checks those bytes when loading. Do not rehash large
/// weights here or maintain another policy-model verification pipeline.
fn native_start_asset_digests(
    source: &Path, run: &RunConfig,
) -> Result<BTreeMap<String, String>, Box<dyn Error>> {
    let root = source.parent().ok_or_else(||
        invalid("native run source has no asset directory"))?;
    let mut files = BTreeMap::new();
    for (index, level) in run.levels.iter().enumerate() {
        files.insert(format!("scene:{index}"), resolve(root, &level.scene));
        for (slot, _) in freeplay_donor_assets(level) {
            let (role, path) = slot.asset();
            files.insert(role.to_owned(), root.join(path));
        }
    }
    if let Some(path) = &run.collision_matrix {
        files.insert("collision_matrix".to_owned(), resolve(root, path));
    }
    if let Some(path) = &run.stage_palette {
        files.insert("stage_palette".to_owned(), resolve(root, path));
    }
    if run.imported_freeplay_fleet.as_ref().is_some_and(|tracking| tracking.inspection_sha256.is_some()) {
        files.insert("freeplay_career".to_owned(), root.join(FREEPLAY_CAREER_ASSET));
    }
    if let Some(path) = &run.model_manifest {
        files.insert("model_manifest".to_owned(), resolve(root, path));
    }
    // A checkpointed local battle can install an authored policy update
    // after an episode boundary. Its already-declared future artifacts
    // belong to the same immutable start even before the first World tick.
    for (index, update) in run.model_updates.iter().enumerate() {
        let path = resolve(root, &update.manifest);
        // Future learner-produced manifests need not exist at launch.
        // Preserve that behavior: absence is recorded by a missing map
        // entry, while any artifact already present is pinned by content.
        match fs::metadata(&path) {
            Ok(_) => { files.insert(format!("model_update:{index}"), path); },
            Err(error) if error.kind() == ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(path) = &run.policy_worker {
        files.insert("policy_worker".to_owned(), resolve(root, path));
    }
    let mut digests = BTreeMap::new();
    let mut cache = HashMap::<PathBuf, String>::new();
    let mut buffer = [0_u8; 64 * 1024];
    for (role, path) in files {
        let canonical = path.canonicalize()?;
        let digest = if let Some(value) = cache.get(&canonical) {
            value.clone()
        } else {
            let mut source = fs::File::open(&canonical)?;
            let mut hasher = Sha256::new();
            loop {
                let size = source.read(&mut buffer)?;
                if size == 0 { break; }
                hasher.update(&buffer[..size]);
            }
            let value = format!("{:x}", hasher.finalize());
            cache.insert(canonical, value.clone());
            value
        };
        digests.insert(role, digest);
    }
    Ok(digests)
}

/// Immutable source identity for an interrupted non-campaign World.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuickBattleStart {
    schema_version: u32,
    kind: String,
    source_config: PathBuf,
    source_sha256: String,
    /// Verified before an uncommitted opening World is reconstructed.
    /// Older saved games have no such evidence and cannot discard startup
    /// output if their first World checkpoint is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assets_sha256: Option<BTreeMap<String, String>>,
    #[serde(default)]
    remote_host: bool,
}

impl QuickBattleStart {
    fn capture(source: &Path, remote_host: bool) -> Result<Option<Self>, Box<dyn Error>> {
        let source = source.canonicalize()?;
        let bytes = fs::read(&source)?;
        let run: RunConfig = serde_json::from_slice(&bytes)?;
        // Replay-only games retain their input trace. Only sessions that
        // already opted into the host's authoritative World checkpoint
        // may resume a prior output directory.
        if run.host_recovery_checkpoint.is_none() { return Ok(None); }
        Ok(Some(Self {
            schema_version: 3,
            kind: "native_quick_battle_start".to_owned(),
            assets_sha256: Some(native_start_asset_digests(&source, &run)?),
            source_config: source,
            source_sha256: format!("{:x}", Sha256::digest(bytes)),
            remote_host,
        }))
    }

    fn load(path: &Path) -> Result<Self, Box<dyn Error>> {
        let start: Self = serde_json::from_slice(&fs::read(path)?)?;
        let portable_archive = start.schema_version == 3 && !start.remote_host &&
            portable_generated_source(&start.source_config).is_some();
        if !(1..=3).contains(&start.schema_version) ||
            (start.schema_version >= 3 && start.assets_sha256.as_ref()
                .is_none_or(|assets| assets.is_empty())) ||
            start.kind != "native_quick_battle_start" ||
            (!start.source_config.is_absolute() && !portable_archive) ||
            start.source_sha256.len() != 64 ||
            !start.source_sha256.bytes().all(|ch|
                ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch))
        {
            return Err(invalid("invalid native quick battle start identity").into());
        }
        Ok(start)
    }
}

fn trained_game_archive_id(game: &str) -> bool {
    game.strip_prefix("trained-").is_some_and(|id| (1..=40).contains(&id.len()) &&
        id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
}

fn portable_generated_source(path: &Path) -> Option<(&str, &str)> {
    let path = path.to_str()?;
    let windows = path.starts_with(r"\\") || matches!(path.as_bytes(),
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic());
    if !windows && !path.starts_with('/') { return None; }
    let mut components = path.rsplit(|ch| ch == '/' || (windows && ch == '\\'));
    if components.next()? != "replay-source-run.json" { return None; }
    let battle = components.next()?;
    let number = battle.strip_prefix("battle-")?;
    let game = components.next()?;
    if number.len() < 6 || !number.bytes().all(|byte| byte.is_ascii_digit()) ||
        number.parse::<u64>().is_err() || (game != SAVED_FREEPLAY_ROSTER_GAME_ID && !trained_game_archive_id(game)) ||
        components.next()? != "battles"
    {
        return None;
    }
    Some((game, battle))
}

/// Modern immutable battle starts guarantee that the first authoritative
/// checkpoint and its durable commitment marker precede ALL World ticks,
/// multiplayer inputs and external HiveMind setup. If a process died before
/// both files were created, only transient initialization files can exist
/// here. The owning campaign/game writer lease serializes this cleanup,
/// while the native host lease refuses a still-active startup process.
/// A checkpoint lost AFTER gameplay began leaves its marker and is fatal.
fn reset_uncommitted_native_start(run: &Path) -> Result<(), Box<dyn Error>> {
    let metadata = match fs::symlink_metadata(run) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_dir() {
        return Err(invalid("original native battle run has an unsafe directory").into());
    }
    let checkpoint = run.join("native-host-checkpoint.json");
    let marker = run.join("native-initial-world-committed.json");
    let lease = NativeHostCheckpointFile::open(checkpoint.clone())
        .map_err(|error| contextual("original native start owner", error))?;
    // symlink_metadata, not exists(): an unsafe dangling symlink must not
    // disguise a previously committed checkpoint/marker as absent.
    for path in [&checkpoint, &marker, &run.join("rollout-summary.json")] {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(invalid(
                "original native battle has durable or unsafe terminal/World state; refusing to discard it",
            ).into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    // The outer saved-game writer remains held through the next launch.
    // Release this run's OS file lock before deleting its transient lease
    // inode: Windows refuses to remove open locked files.
    drop(lease);
    fs::remove_dir_all(run)?;
    Ok(())
}

/// Only resume the original World when its exact source and committed
/// host checkpoint both survive. Never revive a battle with a changed
/// source or let a replay-only game silently inherit checkpoint semantics.
/// Callers own a writer lease across this selection and the entire battle.
fn recover_native_quick_battle(
    output_root: &Path, start: &QuickBattleStart,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let mut original: Option<PathBuf> = None;
    if !output_root.exists() { return Ok(None); }
    for entry in fs::read_dir(output_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|value|
            value.strip_prefix("battle-")).filter(|value|
                !value.is_empty() && value.bytes().all(|ch| ch.is_ascii_digit()))
        else { continue };
        if number.parse::<u64>().is_err() { continue; }
        let root = entry.path();
        let run = root.join("run");
        let checkpoint = run.join("native-host-checkpoint.json");
        let saved_path = root.join("native-quick-battle-start.json");
        if !checkpoint.exists() && !saved_path.exists() { continue; }
        if run.is_symlink() || checkpoint.is_symlink() ||
            saved_path.is_symlink() ||
            (checkpoint.exists() && !checkpoint.is_file())
        {
            return Err(invalid("native quick battle recovery path is unsafe").into());
        }
        if !saved_path.is_file() {
            return Err(invalid("interrupted quick battle lacks its immutable start").into());
        }
        let saved = QuickBattleStart::load(&saved_path)?;
        if saved.source_config != start.source_config ||
            saved.remote_host != start.remote_host { continue; }
        // Completed or failed prior games belong to their original immutable
        // receipts, not the current package configuration. A later game
        // update may legitimately change the static source file. Complete
        // any interrupted terminal replay footer without resimulating,
        // then skip that old run BEFORE comparing it to today's source.
        if terminal_recording::complete_committed_recording(&run)? { continue; }
        if !checkpoint.is_file() && saved.schema_version < 3 {
            return Err(invalid(
                "older interrupted quick battle has no pinned asset identities or first World checkpoint",
            ).into());
        }
        if saved.source_sha256 != start.source_sha256 {
            return Err(invalid(
                "interrupted native battle cannot resume after its source configuration changed",
            ).into());
        }
        if !checkpoint.is_file() && saved.assets_sha256 != start.assets_sha256 {
            return Err(invalid(
                "original quick battle scene or policy assets changed before initial World recovery",
            ).into());
        }
        if original.replace(run).is_some() {
            return Err(invalid("multiple interrupted Worlds claim one quick battle").into());
        }
    }
    // A modern start with neither checkpoint nor commit marker predates
    // every input and server setup; resume the SAME frozen battle number.
    // Older starts have no such guarantee and fail closed above.
    if let Some(run) = &original {
        if !run.join("native-host-checkpoint.json").is_file() {
            reset_uncommitted_native_start(run)?;
        }
    }
    Ok(original)
}

/// Index only immutable, committed LAN results from this saved game's
/// original numbered battle archives. This runs once at host startup, not
/// on the physics or socket tick. The peer must present its old random
/// session identity and authenticate a current player side to retrieve one.
fn archived_native_remote_receipts(
    output: &Path,
) -> Result<Vec<bees_host::remote_play::NativeArchivedBattleReceipt>, Box<dyn Error>> {
    let Some(battle_dir) = output.parent() else { return Ok(Vec::new()); };
    if output.file_name().and_then(|name| name.to_str()) != Some("run") {
        return Ok(Vec::new());
    }
    let is_battle_dir = |path: &Path| path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("battle-"))
        .is_some_and(|number| !number.is_empty() &&
            number.bytes().all(|byte| byte.is_ascii_digit()));
    if !is_battle_dir(battle_dir) { return Ok(Vec::new()); }
    let root = battle_dir.parent().ok_or_else(||
        invalid("archived native battle has no save owner"))?;
    archived_native_remote_receipts_from_root(root, Some(battle_dir))
}

/// Reads the per-game archive without allocating a new physical battle.
/// The active host excludes its own run while a receipt-only host can
/// serve every completed session under that same save owner.
fn archived_native_remote_receipts_from_root(
    root: &Path, active_battle: Option<&Path>,
) -> Result<Vec<bees_host::remote_play::NativeArchivedBattleReceipt>, Box<dyn Error>> {
    let mut receipts = Vec::new();
    let mut seen = HashSet::new();
    for (_, path) in career_saves::related_history(root)? {
        collect_native_remote_receipts(&path, active_battle, &mut receipts, &mut seen)?;
    }
    Ok(receipts)
}

fn collect_native_remote_receipts(
    root: &Path, active_battle: Option<&Path>,
    receipts: &mut Vec<bees_host::remote_play::NativeArchivedBattleReceipt>,
    seen: &mut HashSet<String>,
) -> Result<(), Box<dyn Error>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() ||
            !entry.file_name().to_str().and_then(|name|
                name.strip_prefix("battle-")).is_some_and(|number|
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())) ||
            active_battle.is_some_and(|active| active == entry.path().as_path()) { continue; }
        let run = entry.path().join("run");
        let file = run.join("rollout-summary.json");
        let metadata = match fs::symlink_metadata(&file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if run.is_symlink() || !metadata.file_type().is_file() ||
            metadata.len() > 16 * 1024 * 1024
        {
            return Err(invalid("archived native terminal receipt has an unsafe file owner").into());
        }
        let summary: Value = serde_json::from_slice(&fs::read(&file)?)?;
        if summary["kind"] != "run_final" ||
            !summary["failed_window"].is_null() ||
            summary["cleanup_errors"] != json!([]) ||
            summary["user_closed"] != false
        {
            continue;
        }
        // Older local-only receipts contain no LAN identity. They cannot
        // be offered as another player's original authenticated session.
        let Some(id) = summary["remote_session_id"].as_str() else { continue };
        // Current archives explicitly persist original authorized player
        // sides. Older ones can still be delivered when the original host
        // checkpoint proves the EXACT prior side-token mapping. Neither
        // path treats newer host credentials as retroactive participation.
        let (sides, legacy_credentials_sha256) =
            if let Some(original_sides) = summary["remote_authorized_sides"].as_array() {
                let sides = original_sides.iter().map(Value::as_i64)
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| invalid("archived LAN player side identity is malformed"))?;
                if sides.is_empty() || sides.len() > 2 ||
                    sides.iter().any(|side| !(1..=2).contains(side)) ||
                    sides.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    return Err(invalid(
                        "archived LAN player sides do not match a real native host",
                    ).into());
                }
                (sides.into_iter().map(|side| side as i32).collect(), None)
            } else {
                let checkpoint = run.join("native-host-checkpoint.json");
                let metadata = match fs::symlink_metadata(&checkpoint) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                if !metadata.file_type().is_file() || run.is_symlink() {
                    return Err(invalid("legacy LAN checkpoint is not an owned regular file").into());
                }
                let saved: bees_host::runtime::NativeHostRecoveryCheckpoint =
                    serde_json::from_reader(fs::File::open(&checkpoint)?)?;
                let cursor = saved.launcher();
                if cursor["run_id"] != summary["run_id"] ||
                    cursor["rounds"] != summary["rounds"] ||
                    cursor["remote_play"]["host_session_id"] != id
                {
                    return Err(invalid(
                        "legacy LAN session differs from its original physical World",
                    ).into());
                }
                let original_digest: [u8; 32] = serde_json::from_value(
                    cursor["remote_play"]["side_credentials_sha256"].clone(),
                )?;
                (Vec::new(), Some(original_digest))
            };
        if id.len() != 32 || !id.bytes().all(|byte|
            byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) ||
            !seen.insert(id.to_owned())
        {
            return Err(invalid("duplicate or malformed archived LAN session ID").into());
        }
        let result = &summary["remote_terminal_receipt"];
        if result["kind"] != "battle_result" ||
            result["protocol"] != 1 ||
            !result["viewer_side"].is_null() ||
            result["world_id"].as_u64().is_none() ||
            result["episode_revision"].as_u64().is_none() ||
            !result["winner_side"].is_null() &&
                result["winner_side"].as_i64().is_none() ||
            result["label"].as_str().is_none_or(str::is_empty) ||
            result["reason"].as_str().is_none_or(str::is_empty)
        {
            // A nonterminal battle cannot be replayed as a victory.
            // It has no physical terminal receipt to deliver.
            if result.is_null() { continue; }
            return Err(invalid("archived LAN result differs from native terminal protocol").into());
        }
        let campaign = summary["campaign_outcome"].as_object().map(|_|
            summary["campaign_outcome"].clone());
        if campaign.as_ref().is_some_and(|outcome|
            !matches!(outcome["player_side"].as_i64(), Some(1 | 2)))
        {
            return Err(invalid("archived campaign receipt has no authorized player side").into());
        }
        let scored_player_side = summary["scored_player_side"].as_i64()
            .or_else(|| campaign.as_ref()
                .and_then(|outcome| outcome["player_side"].as_i64()))
            .and_then(|side| i32::try_from(side).ok())
            .filter(|side| matches!(side, 1 | 2));
        let player_match_counts = summary.get("player_match_counts").and_then(|row|
            Some((
                row.get("ships_lost")?.as_u64()?,
                row.get("ships_returned")?.as_u64()?,
                row.get("ships_destroyed_by_player")?.as_u64()?,
            ))
        );
        let opposing_scored_side = summary["opposing_scored_side"].as_i64()
            .and_then(|side| i32::try_from(side).ok())
            .filter(|side| matches!(side, 1 | 2));
        let opposing_player_match_counts = summary.get("opposing_player_match_counts")
            .and_then(|row| Some((
                row.get("ships_lost")?.as_u64()?,
                row.get("ships_returned")?.as_u64()?,
                row.get("ships_destroyed_by_player")?.as_u64()?,
            )));
        let archived_loss_types = |field: &str|
            -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>
        {
            let entries = summary[field]["ships_lost_by_type"].as_array()?;
            if entries.len() != bees_sim::ship_assets::SHIP_TYPE_COUNT {
                return None;
            }
            let mut types = [0; bees_sim::ship_assets::SHIP_TYPE_COUNT];
            for (count, value) in types.iter_mut().zip(entries) {
                *count = value.as_u64()?;
            }
            Some(types)
        };
        let spectator_only = match summary["remote_spectator_only"].as_bool() {
            Some(value) => value,
            None if summary["remote_spectator_only"].is_null() => false,
            None => return Err(invalid(
                "archived remote spectator-only authority is malformed",
            ).into()),
        };
        receipts.push(bees_host::remote_play::NativeArchivedBattleReceipt {
            session_id: id.to_owned(),
            authorized_sides: sides,
            legacy_credentials_sha256,
            spectator_only,
            battle_result: result.clone(),
            campaign_outcome: campaign,
            banked_minerals: summary["campaign_banked_minerals"].as_u64(),
            campaign_score_delta: summary["campaign_score_delta"].as_i64(),
            scored_player_side,
            player_score: summary["player_score"].as_i64(),
            player_match_counts,
            player_loss_types: archived_loss_types("player_match_counts"),
            player_minerals_mined: summary["player_match_counts"]["player_minerals_mined"].as_u64(),
            opposing_scored_side,
            opposing_player_score: summary["opposing_player_score"].as_i64(),
            opposing_player_match_counts,
            opposing_loss_types: archived_loss_types("opposing_player_match_counts"),
            opposing_minerals_mined: summary["opposing_player_match_counts"]["player_minerals_mined"].as_u64(),
        });
    }
    Ok(())
}

fn save_native_quick_battle_start(
    output: &Path, start: &QuickBattleStart,
) -> Result<(), Box<dyn Error>> {
    let parent = output.parent().ok_or_else(||
        invalid("native quick battle has no archive parent"))?;
    persist_new_json(&parent.join("native-quick-battle-start.json"), start)?;
    Ok(())
}

/// Locate the one still-live authoritative campaign World while the
/// caller holds the exclusive campaign writer lease. A completed receipt
/// is independently final: reconcile its replay footer without consulting
/// today's source scene or current career. An unfinished World must retain
/// its frozen start, even when another mission is selected.
fn interrupted_campaign_world(
    output_root: &Path, campaign_id: &str,
) -> Result<Option<(PathBuf, CampaignReplaySetup)>, Box<dyn Error>> {
    let entries = match fs::read_dir(output_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut pending = None;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(number) = name.to_str()
            .and_then(|name| name.strip_prefix("battle-"))
            .filter(|value| !value.is_empty() &&
                value.bytes().all(|ch| ch.is_ascii_digit()))
        else { continue };
        if number.parse::<u64>().is_err() { continue; }
        let root = entry.path();
        let run = root.join("run");
        let saved = root.join("campaign-replay-setup.json");
        let checkpoint = run.join("native-host-checkpoint.json");
        if !saved.exists() && !checkpoint.exists() { continue; }
        if run.is_symlink() || checkpoint.is_symlink() || saved.is_symlink() ||
            (checkpoint.exists() && !checkpoint.is_file()) ||
            (saved.exists() && !saved.is_file())
        {
            return Err(invalid("interrupted campaign has an unsafe recovery owner").into());
        }
        if !saved.is_file() {
            return Err(invalid(
                "interrupted campaign World has no owned immutable start snapshot",
            ).into());
        }
        let identity: CampaignReplaySetup =
            serde_json::from_slice(&fs::read(&saved)?)?;
        if identity.campaign_id != campaign_id { continue; }
        // A committed result can outlive its old source or checkpoint.
        if terminal_recording::complete_committed_recording(&run)? { continue; }
        if !checkpoint.is_file() {
            // Earlier setup schemas lack the explicit startup intent.
            // Read their original pinned source rather than silently
            // treating an unfinished World as a completed match.
            let required = if identity.schema_version >= 3 {
                identity.host_recovery_enabled
            } else {
                let bytes = fs::read(&identity.source_config)?;
                if format!("{:x}", Sha256::digest(&bytes)) != identity.source_config_sha256 {
                    return Err(invalid(
                        "unfinished legacy campaign has changed source and no checkpoint",
                    ).into());
                }
                let config: RunConfig = serde_json::from_slice(&bytes)?;
                config.host_recovery_checkpoint.is_some()
            };
            if !required { continue; }
            if identity.schema_version < 5 {
                return Err(invalid(
                    "older interrupted campaign lacks pinned source assets or its first durable World checkpoint",
                ).into());
            }
            // Schema 5 also pins scenes, Stage assets and policy loader
            // identities. Its first World checkpoint and commitment marker
            // must precede player input, physical ticks or Game setup.
        }
        let frozen = CampaignReplaySetup::load(&saved, false)?;
        if pending.replace((run, frozen)).is_some() {
            return Err(invalid(
                "multiple interrupted Worlds claim the same native campaign",
            ).into());
        }
    }
    Ok(pending)
}

/// Fleet edits must not advance the saved career while an earlier mission
/// still owns an unfinished physical World. A file lease alone prevents
/// simultaneous writers but cannot protect the interval after a crash.
/// Menu selection is advisory, but it must never offer a new campaign
/// mission while an original HiveMind/World checkpoint still owns the
/// career. Reuse the SAME interrupted-World discovery as live recovery,
/// under the SAME career writer lease. The actual launch independently
/// rechecks everything after reacquiring exclusive ownership.
#[cfg(feature = "client")]
fn pending_saved_campaign_mission(
    catalog: &battle_catalog::BattleCatalog, output_root: &Path,
) -> Result<Option<String>, Box<dyn Error>> {
    let Some(campaign_id) = catalog.campaign_id.as_deref() else {
        return Ok(None);
    };
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    Ok(interrupted_campaign_world(output_root, campaign_id)?
        .map(|(_, prior)| prior.mission_id))
}

fn ensure_no_interrupted_campaign_edit(
    catalog: &battle_catalog::BattleCatalog, output_root: &Path,
) -> Result<(), Box<dyn Error>> {
    if let Some(campaign_id) = catalog.campaign_id.as_deref() {
        if let Some((_, prior)) = interrupted_campaign_world(output_root, campaign_id)? {
            return Err(invalid(format!(
                "finish or recover interrupted campaign mission {} before editing its persistent fleet",
                prior.mission_id,
            )).into());
        }
    }
    Ok(())
}

fn parse_campaign_deployment(value: &str) -> io::Result<Vec<i64>> {
    const MAX_SQUADS: usize = 32768;
    if value == "none" { return Ok(Vec::new()); }
    let invalid_ids = || invalid("use distinct positive SavedSquad IDs separated by commas, or 'none'");
    if value.len() > MAX_SQUADS * 20 { return Err(invalid_ids()); }
    let mut ids = value.split(',').map(|id| id.parse::<i64>().ok().filter(|&id| id > 0)
        .ok_or_else(invalid_ids)).collect::<io::Result<Vec<_>>>()?;
    ids.sort_unstable();
    if ids.len() > MAX_SQUADS || ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid_ids());
    }
    Ok(ids)
}

#[derive(Clone, Copy)]
enum CatalogBattleMode<'a> {
    Headless,
    Selected(&'a [i64]),
    ListDeployment,
    #[cfg(feature = "client")]
    Local,
    #[cfg(feature = "client")]
    HostedPreparation,
}

impl CatalogBattleMode<'_> {
    fn opens_battle_window(self) -> bool {
        match self {
            Self::Headless | Self::Selected(_) | Self::ListDeployment => false,
            #[cfg(feature = "client")]
            Self::Local => true,
            #[cfg(feature = "client")]
            Self::HostedPreparation => false,
        }
    }
}

fn launch_catalog_battle(
    catalog: &battle_catalog::BattleCatalog,
    entry: &battle_catalog::BattleEntry,
    catalog_root: &Path,
    output_root: &Path,
    next_number: &mut u64,
    mode: CatalogBattleMode<'_>,
    fish_tank_target: Option<FishTankLibraryTarget<'_>>,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let interactive = mode.opens_battle_window();
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    // Reconstruct progress after obtaining exclusive ownership so a menu
    // cannot launch a stale roster if another client edited the account.
    let mut progress = catalog.load_progress(output_root)?;
    let config = resolve(catalog_root, entry.config_for(&progress));
    let campaign_objective = if entry.mission.is_some() {
        let authored: RunConfig = serde_json::from_slice(&fs::read(&config)?)?;
        if authored.levels.len() != 1 {
            return Err(invalid("a campaign mission needs exactly one authored Level").into());
        }
        authored.levels[0].campaign_dialogue.map(|spec| spec.objective_kind())
    } else { None };
    let fish_tank_unlock_path = if entry.mission.is_some() &&
        (interactive || env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some()) &&
        !matches!(mode, CatalogBattleMode::ListDeployment)
    {
        pending_fish_tank_unlock(catalog, output_root, &progress)?
    } else { None };
    if let (Some(campaign_id), Some(chosen)) =
        (catalog.campaign_id.as_deref(), entry.mission.as_ref())
    {
        if let Some((output, prior)) =
            interrupted_campaign_world(output_root, campaign_id)?
        {
            if prior.mission_id != chosen.id {
                return Err(invalid(format!(
                    "campaign mission {} still owns an interrupted World; resume it before starting {}",
                    prior.mission_id, chosen.id,
                )).into());
            }
            if matches!(mode, CatalogBattleMode::ListDeployment) {
                println!("{}", json!({
                    "kind": "native_campaign_deployment_options",
                    "mission_id": chosen.id,
                    "interrupted": true,
                    "selected_saved_squads": prior.deployed_squads,
                }));
                return Ok(None);
            }
            if let CatalogBattleMode::Selected(requested) = mode {
                if prior.deployed_squads.as_ref().is_none_or(|saved|
                    saved.len() != requested.len() ||
                    saved.iter().any(|id| requested.binary_search(id).is_err()))
                {
                    return Err(invalid("the interrupted campaign battle already has a different deployment").into());
                }
            }
            // An interrupted World already has its immutable scene, fleet,
            // HiveMind command state and one-time reward allocation. Verify
            // the source and career identities without recomputing new
            // purchases, squads or victory rewards against a newer catalog.
            if prior.source_config != config.canonicalize()? ||
                prior.player_side != chosen.player_side ||
                prior.record_fleet_stats != chosen.record_fleet_stats ||
                prior.bank_player_minerals != chosen.bank_player_minerals
            {
                return Err(invalid(
                    "interrupted campaign source or mission contract changed",
                ).into());
            }
            // Schema 1 snapshots used the public status view. Preserve their
            // original digest contract; schema 2 pins only durable career
            // state and the separately validated source/mission identity.
            let career_state = if prior.schema_version == 1 {
                catalog.status(&progress)
            } else {
                catalog.career_identity(&progress)
            };
            let career_sha256 = format!("{:x}", Sha256::digest(
                serde_json::to_vec(&career_state)?,
            ));
            if prior.career_sha256.as_deref() != Some(career_sha256.as_str()) {
                return Err(invalid(
                    "interrupted campaign cannot resume after its saved career changed",
                ).into());
            }
            let original_config: RunConfig =
                serde_json::from_slice(&fs::read(&prior.source_config)?)?;
            if original_config.host_recovery_checkpoint.is_none() {
                return Err(invalid(
                    "interrupted campaign requires its original checkpoint-enabled source",
                ).into());
            }
            if env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some() {
                require_replayable_remote_host(&original_config)?;
            }
            if !output.join("native-host-checkpoint.json").is_file() {
                if prior.schema_version < 5 ||
                    prior.assets_sha256.as_ref() != Some(
                        &native_start_asset_digests(&prior.source_config, &original_config)?
                    )
                {
                    return Err(invalid(
                        "interrupted campaign source scene, Stage or policy assets changed before first World checkpoint",
                    ).into());
                }
                reset_uncommitted_native_start(&output)?;
            }
            println!("{}", json!({
                "kind": "native_campaign_battle_recovered",
                "campaign_id": campaign_id,
                "mission_id": chosen.id,
                "run": output,
            }));
            let mut mission = prior.recovery_mission()?;
            mission.fish_tank_target = fish_tank_target;
            mission.fish_tank_unlock_path = fish_tank_unlock_path.as_deref();
            run_session(&prior.source_config, interactive, interactive,
                Some(output.clone()), None, None, Some(mission))?;
            refill_reserve_after_battle(catalog, catalog_root, output_root, chosen, &output);
            return Ok(Some(output));
        }
    }
    // Unlocks apply to a new World only. An interrupted World was
    // authorized at its original start and has already passed the frozen
    // source and career checks above.
    if entry.mission.as_ref().is_some_and(|mission|
        !mission.unlocked(&progress))
    {
        return Err(invalid("the chosen campaign mission is no longer unlocked").into());
    }
    if env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some() {
        // Apply the same replayable remote-host contract to campaign and
        // practice battles opened from the menu as direct "serve" sessions.
        // The original career writer lock owns the selected mission route.
        // A prior read of an unlocked/alternate campaign Level could
        // preflight a different configuration than the one we actually
        // launch after another player's persistent fleet edit.
        let selected: RunConfig = serde_json::from_slice(&fs::read(&config)?)?;
        require_replayable_remote_host(&selected)?;
    }
    let quick_start = if entry.mission.is_none() {
        QuickBattleStart::capture(&config,
            env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some())?
    } else { None };
    if let Some(start) = &quick_start {
        if let Some(output) = recover_native_quick_battle(output_root, start)? {
            println!("{}", json!({
                "kind": "native_quick_battle_recovered",
                "source": start.source_config,
                "run": output,
            }));
            run_session(&start.source_config, interactive, interactive,
                Some(output.clone()), None, None, None)?;
            return Ok(Some(output));
        }
    }
    // A process can exit after the battle receipt but before replenishing
    // reserve hulls. Use the same calculation for preview and launch.
    let mut preview_refills = 0;
    if let Some(mission) = entry.mission.as_ref().filter(|mission| mission.persist_fleet_losses) {
        if matches!(mode, CatalogBattleMode::ListDeployment) {
            match plan_campaign_reserve_refills(catalog, catalog_root, &progress, mission.player_side) {
                Ok(refills) if !refills.is_empty() => {
                    preview_refills = refills.len();
                    progress.apply_reserve_refills(mission.player_side, refills)?;
                }
                Ok(_) => (),
                Err(error) => eprintln!("Could not preview campaign reserve refills: {error}"),
            }
        } else {
            match refill_campaign_from_reserve(catalog, catalog_root, output_root, &progress, mission.player_side) {
                Ok(true) => progress = catalog.load_progress(output_root)?,
                Ok(false) => (),
                Err(error) => eprintln!("Could not refill campaign vacancies from reserve: {error}"),
            }
        }
    }
    let enemy_lost = entry.mission.as_ref()
        .filter(|mission| mission.persist_enemy_fleet_losses)
        .map(|mission| progress.lost_player_fleet_ids(3 - mission.player_side))
        .transpose()?;
    let owned_purchases = entry.mission.as_ref()
        .map(|mission| progress.purchases_for_side(mission.player_side));
    let mut purchased = owned_purchases.clone();
    let created = entry.mission.as_ref()
        .map(|mission| progress.created_squads_for_side(mission.player_side));
    let tactics = entry.mission.as_ref()
        .map(|mission| progress.tactics_for_side(mission.player_side));
    let mut authored = entry.mission.as_ref()
        .map(|mission| progress.authored_roster_for_side(mission.player_side));
    let lost = entry.mission.as_ref()
        .filter(|mission| mission.persist_fleet_losses)
        .map(|mission| progress.lost_player_fleet_ids(mission.player_side))
        .transpose()?;
    if let Some(purchased) = purchased.as_mut() {
        // Reserve hulls always stay in the career ledger, never in the
        // physical Level. Permanent casualties are excluded only when
        // the authored mission enables their persistence, exactly as in
        // the native fleet preflight.
        purchased.retain(|ship| ship.saved_squad_id > 0 &&
            lost.as_ref().is_none_or(|dead| !dead.contains(&ship.fleet_ship_id)));
    }
    if let (Some(authored), Some(lost)) = (authored.as_mut(), lost.as_ref()) {
        // A historical saved-squad transfer remains in the audit ledger
        // after its FleetShip dies. Do not attempt to move that dead
        // original hull before applying the canonical casualty filter.
        authored.retain(|(fleet_id, _, _)| !lost.contains(fleet_id));
    }
    // One winning mission can create new persistent player squads and
    // award hulls directly into those squads. Both use the existing
    // scene editor at the next Level, not a parallel gameplay roster.
    let suppress_neptune_carrier = campaign_objective == Some(
        bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptunePressingForward,
    );
    let suppress_existing_titania_carrier = campaign_objective == Some(
        bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaBeenoculars,
    ) && entry.mission.as_ref().is_some_and(|mission|
        progress.has_ship_class(mission.player_side, 5));
    let suppress_carrier_grant = suppress_neptune_carrier ||
        suppress_existing_titania_carrier;
    let suppressed_carrier_squads = entry.mission.as_ref().map(|mission|
        mission.victory_grants.iter().filter(|grant|
            suppress_carrier_grant && grant.ship_type == 5
        ).map(|grant| grant.saved_squad_id).collect::<HashSet<_>>()
    ).unwrap_or_default();
    let victory_grant_specs = entry.mission.as_ref().map(|mission|
        mission.victory_grants.iter().copied().filter(|grant|
            !(suppress_carrier_grant && grant.ship_type == 5)
        ).collect::<Vec<_>>()
    ).unwrap_or_default();
    let victory_squad_specs = entry.mission.as_ref().map(|mission|
        mission.victory_squads.iter().filter(|squad|
            !suppressed_carrier_squads.contains(&squad.saved_squad_id) ||
                victory_grant_specs.iter().any(|grant|
                    grant.saved_squad_id == squad.saved_squad_id
                )
        ).collect::<Vec<_>>()
    ).unwrap_or_default();
    let grant_squads = entry.mission.as_ref()
        .filter(|mission| !progress.grants_claimed(&mission.id))
        .map(|mission| victory_squad_specs.iter().map(|award|
            NativeCreatedSquad {
                saved_squad_id: award.saved_squad_id,
                template_saved_squad_id: award.template_saved_squad_id,
                side: mission.player_side,
            }).collect::<Vec<_>>()
        ).unwrap_or_default();
    // Check one complete reward batch against every eligible native
    // mission before mutating progress or opening the physical battle.
    let grants = entry.mission.as_ref()
        .filter(|mission| !progress.grants_claimed(&mission.id) &&
            !victory_grant_specs.is_empty())
        .map(|mission| plan_native_victory_grants(
            catalog, catalog_root, &progress, mission,
            &victory_grant_specs, &grant_squads,
        )).transpose()?.unwrap_or_default();
    if !grant_squads.is_empty() && grants.is_empty() {
        preflight_native_fleet_edit_with_squads(
            catalog, catalog_root, &progress, entry.mission.as_ref()
                .expect("awarded squads require a campaign").player_side,
            &progress.purchases_for_side(entry.mission.as_ref()
                .expect("awarded squads require a campaign").player_side),
            &progress.authored_roster_for_side(entry.mission.as_ref()
                .expect("awarded squads require a campaign").player_side),
            0, &grant_squads,
        )?;
    }
    // Freeze the future Bee salvage IDs before the World starts. The same
    // identity space serves authored FleetShips, purchases and victory
    // rewards; a recovered defeat may not allocate against newer progress.
    let defeat_salvage_first_id = entry.mission.as_ref()
        .filter(|mission| mission.defeat_salvage_prices.is_some())
        .map(|mission| -> Result<i64, Box<dyn Error>> {
            let last_grant = grants.last().map(|ship| ship.fleet_ship_id);
            let same_player_side = catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .all(|entry| entry.player_side == mission.player_side);
            let authored_ceiling = match last_grant {
                // Victory-grant preflight already checked all configurations
                // for this side, including authored enemy FleetShips.
                Some(id) if same_player_side => id,
                _ => {
                    let mut ceiling = 0;
                    for entry in catalog.battles.iter().filter(|entry| entry.mission.is_some()) {
                        for config in entry.configurations() {
                            let scene = load_native_fleet_edit_scene(&resolve(catalog_root, config))?;
                            ceiling = ceiling.max(highest_authored_fleet_id(&scene));
                        }
                    }
                    ceiling
                }
            };
            let first = progress.highest_fleet_id().max(authored_ceiling)
                .max(last_grant.unwrap_or(0)).checked_add(1).ok_or_else(||
                    invalid("Neptune salvage FleetShip identities exhausted"))?;
            Ok(first)
        }).transpose()?;
    let codex_known = catalog.codex_known_types(&progress);
    let fleet_inspection = entry.mission.as_ref()
        .filter(|_| interactive || env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some())
        .map(|mission| {
            let start = Instant::now();
            let source = authored_fleet_for_battle_rankings(catalog, catalog_root, &progress, mission.player_side);
            let history = progress.fleet_inspection_history(mission.player_side, source.as_deref());
            println!("{}", json!({
                "kind": "native_campaign_fleet_inspection_prepared",
                "mission_id": mission.id,
                "career_hulls": history.ships.len(),
                "rank_source_available": source.is_some(),
                "wall_seconds": start.elapsed().as_secs_f64(),
            }));
            history
        });
    let mission = catalog.campaign_id.as_deref().zip(entry.mission.as_ref())
        .map(|(campaign_id, mission)| CampaignMission {
            exact_fleet_deployment: true,
            fish_tank_target,
            fish_tank_unlock_path: fish_tank_unlock_path.as_deref(),
            campaign_id, mission_id: &mission.id, player_side: mission.player_side,
            campaign_objective,
            carrier_reward_suppression: suppress_carrier_grant && mission.victory_grants
                .iter().any(|grant| grant.ship_type == 5),
            deployed_squads: None,
            fleet_inspection: fleet_inspection.as_ref(),
            codex_known: codex_known.as_deref(),
            met_scientists: (progress.imported_scientists_met ||
                mission.met_scientists_after.is_some() ||
                !mission.met_scientists_after_any.is_empty()).then(||
                    progress.imported_scientists_met ||
                    mission.met_scientists_after.iter()
                        .chain(&mission.met_scientists_after_any)
                        .any(|earlier| progress.completed(earlier))),
            record_fleet_stats: mission.record_fleet_stats,
            bank_player_minerals: mission.bank_player_minerals,
            bank_on_finished: mission.bank_on_finished,
            score_on_victory_only: mission.score_on_victory_only,
            defeat_salvage_prices: mission.defeat_salvage_prices,
            defeat_salvage_first_id,
            lost_fleet_ids: lost.as_ref(),
            enemy_lost_fleet_ids: enemy_lost.as_ref(),
            purchased_ships: purchased.as_deref(),
            owned_purchases: owned_purchases.as_deref(),
            retire_on_defeat_types: &mission.retire_on_defeat_types,
            grants_on_finished: mission.grants_on_finished(),
            evacuation_rewards: mission.evacuation_rewards,
            created_squads: created.as_deref(),
            tactics: tactics.as_deref(),
            authored_roster: authored.as_deref(),
            casualty_refills: &progress.casualty_refills,
            victory_grants: &grants,
            victory_squads: &grant_squads,
        });
    let deployment = match mode {
        CatalogBattleMode::Selected(selected) => {
            let owner = mission.ok_or_else(|| invalid("a deployment requires a campaign mission"))?;
            let (source, level, assets, required) = prepare_campaign_fleet(&config, owner)?;
            validate_campaign_selection(source, &level, &assets, &required, owner, selected)?;
            Some(std::borrow::Cow::Borrowed(selected))
        }
        CatalogBattleMode::ListDeployment => {
            let owner = mission.ok_or_else(|| invalid("a deployment requires a campaign mission"))?;
            let (source, level, assets, required) = prepare_campaign_fleet(&config, owner)?;
            let rows = campaign_deployment_rows(&source, &assets, &required, &progress, owner)?;
            println!("{}", json!({
                "kind": "native_campaign_deployment_options",
                "mission_id": owner.mission_id,
                "interrupted": false,
                "supply_capacity": level.supply_capacity,
                "preview_reserve_refills": preview_refills,
                "squads": rows,
            }));
            return Ok(None);
        }
        #[cfg(feature = "client")]
        CatalogBattleMode::Local | CatalogBattleMode::HostedPreparation
            if entry.mission.as_ref().is_some_and(|item| item.preparation.is_some()) =>
        {
            let owner = mission.ok_or_else(|| invalid("a deployment requires a campaign mission"))?;
            match choose_campaign_deployment(&config, entry.title.trim(), &progress, owner)? {
                CampaignDeploymentChoice::Authored => None,
                CampaignDeploymentChoice::Selected(mut squads) => {
                    squads.sort_unstable();
                    Some(std::borrow::Cow::Owned(squads))
                }
                CampaignDeploymentChoice::Cancelled => return Ok(None),
            }
        }
        _ => None,
    };
    let mission = mission.map(|mut mission| {
        mission.deployed_squads = deployment.as_deref();
        mission
    });
    // The original career snapshot is already needed for replay. Reuse
    // that SAME frozen input projection for live campaign continuation,
    // rather than rebuilding purchases/grants from a changed save ledger.
    let save_setup = if mission.is_some() {
        let run_config: RunConfig = serde_json::from_slice(&fs::read(&config)?)?;
        let replayable = run_config.navigation_workers.is_none() &&
            run_config.model_updates.is_empty();
        mission.is_some_and(|owner| owner.deployed_squads.is_some()) ||
            run_config.host_recovery_checkpoint.is_some() ||
            replayable && (interactive ||
                env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some())
    } else { false };
    let setup = if save_setup {
        let mut setup = CampaignReplaySetup::capture(
            &config, mission.expect("saved campaign setup has an authored mission"),
        )?;
        let identity = catalog.career_identity(&progress);
        setup.career_sha256 = Some(format!("{:x}", Sha256::digest(
            serde_json::to_vec(&identity)?,
        )));
        Some(setup)
    } else { None };

    // No existing original World was recoverable: allocate a fresh,
    // unique battle and persist its career inputs BEFORE gameplay begins.
    let output = loop {
        *next_number = next_number.checked_add(1)
            .ok_or_else(|| invalid("battle count exhausted"))?;
        let directory = output_root.join(format!("battle-{:04}", *next_number));
        match fs::create_dir(&directory) {
            Ok(()) => break directory.join("run"),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    };
    if let Some(start) = &quick_start {
        save_native_quick_battle_start(&output, start)?;
    }
    if let Some(mut setup) = setup {
        if archive_battle_physics(&config, &output)? {
            setup.archived_physics = Some(true);
        }
        let path = output.parent().expect("created campaign battle directory")
            .join("campaign-replay-setup.json");
        let file = fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        serde_json::to_writer(&file, &setup)?;
        file.sync_all()?;
        #[cfg(unix)]
        fs::File::open(path.parent().expect("campaign battle parent"))?.sync_all()?;
    }
    run_session(&config, interactive, interactive, Some(output.clone()), None, None, mission)?;
    if let Some(mission) = &entry.mission {
        refill_reserve_after_battle(catalog, catalog_root, output_root, mission, &output);
    }
    Ok(Some(output))
}

/// Allocate one-time victory rewards from the SAME native scene prototypes,
/// fleet-ID authority and saved-squad cap as ordinary ship purchases.
/// Probe with reserved high FleetShip IDs; the probes never persist and
/// real IDs are allocated only above all authored and career identities.
fn plan_native_victory_grants(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>,
    mission: &battle_catalog::Mission,
    grant_specs: &[battle_catalog::VictoryShipGrant],
    earned_squads: &[NativeCreatedSquad],
) -> Result<Vec<NativePurchasedShip>, Box<dyn Error>> {
    // Project the entire career roster. The preflight chooses casualties
    // per authored mission rather than inheriting this battle's loss mode.
    let mut projected = progress.purchases_for_side(mission.player_side);
    let mut grants = Vec::new();
    let reward_count: usize = grant_specs.iter()
        .map(|grant| grant.count as usize).sum();
    for grant in grant_specs {
        let shop = catalog.buildable_ships.iter().find(|shop|
            shop.player_side == mission.player_side &&
            shop.ship_type == grant.ship_type
        ).ok_or_else(|| invalid("victory grant lacks a source-priced ship type"))?;
        for _ in 0..grant.count {
            let offset = i64::try_from(grants.len() + 1)
                .map_err(|_| invalid("victory reward count overflow"))?;
            let ship = NativePurchasedShip {
                fleet_ship_id: i64::MAX - offset,
                saved_squad_id: grant.saved_squad_id,
                ship_type: grant.ship_type,
                price_tsv: shop.price_tsv,
            };
            grants.push(ship);
            projected.push(ship);
        }
    }
    if grants.len() != reward_count {
        return Err(invalid("incomplete campaign victory ship allocation").into());
    }
    let highest_authored = preflight_native_fleet_edit_with_squads(
        catalog, root, progress, mission.player_side,
        &projected, &progress.authored_roster_for_side(mission.player_side),
        0, earned_squads,
    )?;
    let first_id = highest_authored.max(progress.highest_fleet_id())
        .checked_add(1).ok_or_else(|| invalid("victory FleetShip identities exhausted"))?;
    for (index, grant) in grants.iter_mut().enumerate() {
        grant.fleet_ship_id = first_id.checked_add(index as i64)
            .ok_or_else(|| invalid("victory FleetShip identities exhausted"))?;
    }
    Ok(grants)
}

fn highest_authored_fleet_id(scene: &NativePhysicalScene) -> i64 {
    scene.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => ship.fleet_ship_id,
        _ => None,
    }).max().unwrap_or(0)
}

/// This is the same source-scene preflight for both ship construction
/// and between-mission squad reassignment. It does not create a separate
/// set of combat/formation/policy rules.
/// Read precisely the same authored Stage and native layout for
/// campaign fleet editing that run_battle loads for gameplay. Shared by
/// full fleet preflight and the read-only squad picker.
fn load_native_fleet_edit_scene(run_path: &Path) -> Result<NativePhysicalScene, Box<dyn Error>> {
    load_native_fleet_edit_source(run_path).map(|(scene, _, _)| scene)
}

fn load_native_fleet_edit_source(run_path: &Path)
    -> Result<(NativePhysicalScene, LevelConfig, NativeSceneAssets), Box<dyn Error>>
{
    let run: RunConfig = serde_json::from_slice(&fs::read(&run_path)?)?;
    if run.levels.len() != 1 || run.episodes_per_world != 1 {
        return Err(invalid("native shop requires one physical episode per campaign Level").into());
    }
    let level = &run.levels[0];
    let bounds = &run.fragment_spawn.map_bounds;
    let fragments = FragmentSpawnSettings {
        map_bounds: Aabb {
            min: vec2(bounds.min), max: vec2(bounds.max),
        },
        half_map_extents: vec2(run.fragment_spawn.half_map_extents),
        asteroid_max_speed_exclusive:
            run.fragment_spawn.asteroid_max_speed_exclusive,
        training_health_ratio: run.fragment_spawn.training_health_ratio,
    };
    if !fragments.valid() {
        return Err(invalid("invalid native purchased Level fragmentation settings").into());
    }
    let config_root = run_path.parent().ok_or_else(||
        invalid("missing native shop run directory"))?;
    let assets = match (
        run.native_stage.as_ref(),
        run.collision_matrix.as_ref(),
        run.stage_palette.as_ref(),
    ) {
        (Some(native), None, None) => NativeSceneAssets::from_native_stage_with_fragments(
            native.collision_matrix_rows,
            &native.asteroid_prefab_numbers,
            &run.stage_name, fragments,
            native.shard_prefab_numbers.as_deref(),
            native.piece_prefab_numbers.as_deref(),
        ),
        (None, Some(matrix), Some(palette)) => NativeSceneAssets::load(
            &resolve(config_root, matrix), &resolve(config_root, palette),
            &run.stage_name, fragments,
        ),
        _ => return Err(invalid(
            "shop Level needs the same source Stage assets as ordinary native gameplay",
        ).into()),
    }.map_err(|error| contextual("shop Stage assets", error))?;
    let scene_path = resolve(config_root, &level.scene).canonicalize()?;
    let scene_json = fs::read_to_string(&scene_path)?;
    let mut source = NativePhysicalScene::parse_scene_with_assets(
        &scene_json, &assets,
    ).map_err(|error| contextual("shop authored Level", error))?;
    if let Some(layout) = &level.native_layout {
        source.apply_native_layout(
            layout, assets.box_catalog(), assets.polygon_catalog(),
        ).map_err(|error| contextual("shop native Level layout", error))?;
    }

    Ok((source, run.levels.into_iter().next().expect("one authored campaign level"), assets))
}

#[derive(Default)]
struct CampaignDeploymentRequirements {
    squads: HashSet<i64>,
    ships: HashSet<i64>,
}

impl CampaignDeploymentRequirements {
    fn from_level(level: &LevelConfig, source: &NativePhysicalScene) -> Self {
        use bees_gameplay::campaign_dialogue::CampaignDialogueSpec as Dialogue;
        use bees_host::{NativeReinforcementActivation as Wave,
            policy_only_metadata::{NativeScriptedActivation as Activation, NativeScriptedOrder as Order}};
        let mut required = Self::default();
        let embedded = source.native_mission();
        required.ships.extend(level.survival.map(|o| o.protected_ship_id));
        required.ships.extend(level.escort.map(|o| o.escorted_ship_id));
        required.ships.extend(level.target_ship.map(|o| o.target_ship_id));
        for dialogue in level.campaign_dialogue.into_iter().chain(embedded.and_then(|m| m.campaign_dialogue)) {
            match dialogue {
                Dialogue::PlutoAnomaly { scout_id, honeybee_id, gunship_id, .. } =>
                    required.ships.extend([scout_id, honeybee_id, gunship_id]),
                Dialogue::PlutoReinforcements { player_side, .. } => {
                    // The original Scout tutorial has a fixed four-squad player roster.
                    required.squads.extend(source.source_squads.iter()
                        .filter(|squad| squad.side == player_side &&
                            squad.player_permissions.user_controlled)
                        .map(|squad| squad.item_id));
                }
                Dialogue::PlutoEvacuation { protected_ship_id, .. } => { required.ships.insert(protected_ship_id); }
                Dialogue::UranusOffensive { bumblebee_id, .. } => { required.ships.insert(bumblebee_id); }
                Dialogue::UranusNewThreat { barges, .. } => required.ships.extend(barges),
                _ => {},
            }
        }
        for wave in &level.reinforcements {
            required.squads.extend(wave.squad_item_ids.iter().copied());
            required.ships.extend([wave.on_ship_destroyed, wave.on_ship_damaged,
                wave.on_ship_extracted, wave.on_ship_warped].into_iter().flatten());
        }
        for queue in &level.scripted_queues {
            required.squads.insert(queue.squad_item_id);
            match queue.activation {
                ScriptedActivationConfig::OnShipDestroyed { ship_id } |
                ScriptedActivationConfig::OnShipDamaged { ship_id } |
                ScriptedActivationConfig::OnShipExtracted { ship_id } |
                ScriptedActivationConfig::OnShipWarped { ship_id } => { required.ships.insert(ship_id); }
                _ => {},
            }
            use ScriptedOrderConfig as Config;
            for order in &queue.orders {
                match order {
                    Config::Aggressive { enemy_squad_item_id } |
                    Config::TargetEnemy { enemy_squad_item_id } |
                    Config::Retreat { enemy_squad_item_id } |
                    Config::CircleSquad { enemy_squad_item_id } |
                    Config::RightSwipe { enemy_squad_item_id } |
                    Config::LeftSwipe { enemy_squad_item_id } |
                    Config::InAndOut { enemy_squad_item_id } |
                    Config::BombingRun { enemy_squad_item_id } |
                    Config::Charge { enemy_squad_item_id } |
                    Config::Guard { friendly_squad_item_id: enemy_squad_item_id } => {
                        required.squads.insert(*enemy_squad_item_id);
                    }
                    Config::Heal { beehive_ids } => required.ships.extend(beehive_ids.iter().copied()),
                    Config::FullRetreat { warp_gate_id } => { required.ships.insert(*warp_gate_id); }
                    _ => {},
                }
            }
        }
        if let Some(mission) = embedded {
            required.ships.extend(mission.survival.map(|o| o.protected_ship_id));
            required.ships.extend(mission.escort.map(|o| o.escorted_ship_id));
            required.ships.extend(mission.target_ship.map(|o| o.target_ship_id));
            for wave in &mission.reinforcements {
                required.squads.extend(wave.squad_item_ids.iter().copied());
                match wave.activation {
                    Wave::OnShipDestroyed(id) | Wave::OnShipDamaged(id) |
                    Wave::OnShipExtracted(id) | Wave::OnShipWarped(id) => { required.ships.insert(id); }
                    _ => {},
                }
            }
            for queue in &mission.scripted_queues {
                required.squads.insert(queue.squad_item_id);
                match queue.activation {
                    Activation::OnShipDestroyed(id) | Activation::OnShipDamaged(id) |
                    Activation::OnShipExtracted(id) | Activation::OnShipWarped(id) => {
                        required.ships.insert(id);
                    }
                    _ => {},
                }
                required.squads.extend(queue.orders.iter()
                    .filter_map(|order| order.target_squad().map(|(id, _)| id)));
                for order in &queue.orders {
                    match order {
                        Order::Heal { beehive_ids } => required.ships.extend(beehive_ids.iter().copied()),
                        Order::FullRetreat { warp_gate_id } => { required.ships.insert(*warp_gate_id); }
                        _ => {},
                    }
                }
            }
        }
        required
    }
}

struct CampaignFleetState<'a> {
    exact_deployment: bool,
    side: i32,
    created: &'a [NativeCreatedSquad],
    tactics: &'a [NativeSavedSquadTactics],
    roster: &'a [(i64, i64, i64)],
    purchases: &'a [NativePurchasedShip],
    casualties: Option<&'a HashSet<i64>>,
    casualty_refills: &'a [battle_catalog::CampaignCasualtyRefill],
}

impl<'a> From<CampaignMission<'a>> for CampaignFleetState<'a> {
    fn from(mission: CampaignMission<'a>) -> Self {
        Self {
            exact_deployment: mission.exact_fleet_deployment,
            side: mission.player_side,
            created: mission.created_squads.unwrap_or(&[]),
            tactics: mission.tactics.unwrap_or(&[]),
            roster: mission.authored_roster.unwrap_or(&[]),
            purchases: mission.purchased_ships.unwrap_or(&[]),
            casualties: mission.lost_fleet_ids,
            casualty_refills: mission.casualty_refills,
        }
    }
}

fn apply_casualty_refill_slots<'a>(
    source: &mut NativePhysicalScene,
    refills: impl Iterator<Item = &'a battle_catalog::CampaignCasualtyRefill>,
) {
    source.set_campaign_casualty_refill_slots(refills.map(|refill|
        (refill.fleet_ship_id, refill.destination_saved_squad_id,
            refill.casualty_fleet_ship_id, refill.formation_offset, refill.reposition_existing)));
}

fn compose_campaign_player_fleet(
    source: &mut NativePhysicalScene, template: &NativePhysicalScene,
    assets: &NativeSceneAssets, fleet: CampaignFleetState<'_>,
) -> Result<(usize, usize, usize), Box<dyn Error>> {
    let empty = HashSet::new();
    let casualties = fleet.casualties.unwrap_or(&empty);
    source.install_created_squads(fleet.side, fleet.created)
        .map_err(|error| contextual("saved native campaign squads", error))?;
    source.apply_saved_squad_tactics(fleet.side, fleet.tactics)
        .map_err(|error| contextual("restored SavedSquad tactics", error))?;
    apply_casualty_refill_slots(source, fleet.casualty_refills.iter());
    let exact_assets = fleet.exact_deployment.then_some(assets);
    let reassigned = source.apply_authored_fleet_roster(
        template, fleet.side, fleet.roster, casualties, exact_assets,
    )
        .map_err(|error| contextual("saved authored FleetShip roster", error))?;
    let purchased = source.install_purchased_ships(
        template, fleet.side, fleet.purchases, casualties, exact_assets,
    )
        .map_err(|error| contextual("purchased campaign ships", error))?;
    let lost = source.omit_killed_fleet_ships(fleet.side, casualties)
        .map_err(|error| contextual("saved campaign fleet", error))?;
    Ok((reassigned, purchased, lost))
}

fn prepare_campaign_fleet(
    config: &Path, mission: CampaignMission<'_>,
) -> Result<(NativePhysicalScene, LevelConfig, NativeSceneAssets, CampaignDeploymentRequirements), Box<dyn Error>> {
    let (template, level, assets) = load_native_fleet_edit_source(config)?;
    let mut source = template.clone();
    compose_campaign_player_fleet(&mut source, &template, &assets, mission.into())?;
    let required = CampaignDeploymentRequirements::from_level(&level, &source);
    Ok((source, level, assets, required))
}

fn validate_campaign_selection(
    mut source: NativePhysicalScene, level: &LevelConfig, assets: &NativeSceneAssets,
    required: &CampaignDeploymentRequirements, mission: CampaignMission<'_>, selected: &[i64],
) -> io::Result<()> {
    let side = mission.player_side;
    source.select_campaign_squads(side, selected, &required.squads, &required.ships)
        .map_err(|error| contextual("campaign battle deployment", error))?;
    source.validate_campaign_deployment(side)
        .map_err(|error| contextual("campaign battle deployment", error))?;
    project_campaign_enemy_losses(&mut source, mission)?;
    source.finalize_campaign_squad_tactics(side, mission.tactics.unwrap_or(&[]), assets)
        .map_err(|error| contextual("campaign battle formation", error))?;
    if let Some(capacity) = level.supply_capacity {
        validate_source_supply_capacity(&source, capacity)?;
    }
    Ok(())
}

fn project_campaign_enemy_losses(
    source: &mut NativePhysicalScene, mission: CampaignMission<'_>,
) -> io::Result<usize> {
    if let Some(lost) = mission.enemy_lost_fleet_ids {
        source.omit_killed_campaign_enemy_ships(3 - mission.player_side, lost)
            .map_err(|error| contextual("persistent enemy campaign fleet", error))
    } else {
        Ok(0)
    }
}

#[cfg(feature = "client")]
enum CampaignDeploymentChoice {
    Authored,
    Selected(Vec<i64>),
    Cancelled,
}

#[derive(Serialize)]
struct CampaignDeploymentRow {
    saved_squad_id: Option<i64>,
    name: String,
    living_ships: usize,
    supply: Option<u64>,
    required: bool,
    formation_edits_pending: bool,
    hulls: Vec<CampaignDeploymentHull>,
}

#[derive(Serialize)]
struct CampaignDeploymentHull {
    ship_type: u8,
    class: String,
    fleet_ship_id: Option<i64>,
    fleet_ship_name: Option<String>,
    offset: [f32; 2],
    footprint: [f32; 2],
    max_tsv: u64,
}

fn campaign_deployment_rows(
    source: &NativePhysicalScene, assets: &NativeSceneAssets, required: &CampaignDeploymentRequirements,
    progress: &battle_catalog::CampaignProgress<'_>, mission: CampaignMission<'_>,
) -> io::Result<Vec<CampaignDeploymentRow>> {
    let side = mission.player_side;
    let formations = mission.tactics.filter(|settings| settings.iter().any(|squad|
        squad.formation.is_some() || squad.placements.as_ref().is_some_and(|slots| !slots.is_empty())
    )).map(|settings| {
        let mut preview = source.clone();
        project_campaign_enemy_losses(&mut preview, mission)?;
        preview.apply_campaign_formations(side, settings, assets)
            .map_err(|error| contextual("campaign deployment formation", error))?;
        Ok::<_, io::Error>(preview)
    });
    // A squad left in reserve can make room for a saved formation. Preserve
    // the picker if validating all authored hulls together rejects the edit.
    let formation_edits_pending = formations.as_ref().is_some_and(Result::is_err);
    let source = formations.as_ref().and_then(|preview| preview.as_ref().ok()).unwrap_or(source);
    let classes = bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .map_err(|error| contextual("campaign deployment ship classes", error))?;
    let selectable: HashSet<_> = source.campaign_reservable_squads(side, &required.squads, &required.ships)
        .into_iter().map(|squad| squad.item_id).collect();
    let living: HashMap<_, _> = source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
            Some((ship.entity_id, ship)),
        _ => None,
    }).collect();
    let mut rows = Vec::new();
    for squad in &source.source_squads {
        if squad.side != side || !squad.player_permissions.user_controlled ||
            squad.is_carrier_squad == Some(true)
        {
            continue;
        }
        let members = squad.members.iter().filter_map(|id| living.get(id)).copied().collect::<Vec<_>>();
        let living_ships = members.len();
        if living_ships == 0 { continue; }
        let center = members.iter().map(|ship| ship.motion.position)
            .fold(Vec2::ZERO, |sum, point| sum + point) * (living_ships as f32).recip();
        let hulls = members.into_iter().map(|ship| {
            let offset = source.authored_formation_offset(ship.entity_id)
                .unwrap_or(ship.motion.position - center);
            let class = classes.by_type(ship.ship_type).ok_or_else(||
                invalid("campaign hull has no original ship class"))?;
            Ok(CampaignDeploymentHull {
                ship_type: ship.ship_type,
                class: class.name.clone(),
                fleet_ship_id: ship.fleet_ship_id,
                fleet_ship_name: ship.fleet_ship_id.and_then(|id| progress.fleet_ship_name(id))
                    .map(str::to_owned),
                offset: [offset.x, offset.y],
                footprint: [2.0 * ship.game_movement.half_width, 2.0 * ship.game_movement.half_height],
                max_tsv: u64::try_from(ship.vitals.max_tsv())
                    .map_err(|_| invalid("invalid campaign hull supply"))?,
            })
        }).collect::<io::Result<Vec<_>>>()?;
        let supply = squad.saved_squad_id.map(|_| hulls.iter().try_fold(0_u64, |sum, hull|
            sum.checked_add(hull.max_tsv).ok_or_else(|| invalid("invalid campaign squad supply"))
        )).transpose()?;
        let name = squad.saved_squad_id.map_or_else(
            || squad.hotkey_number.map_or_else(|| "Story squad".to_owned(),
                |number| format!("Story squad {number}")),
            |id| progress.squad_label(id),
        );
        rows.push(CampaignDeploymentRow {
            saved_squad_id: squad.saved_squad_id,
            name,
            living_ships,
            supply,
            required: !selectable.contains(&squad.item_id),
            formation_edits_pending,
            hulls,
        });
    }
    Ok(rows)
}

#[cfg(feature = "client")]
fn choose_campaign_deployment(
    config: &Path, title: &str, progress: &battle_catalog::CampaignProgress<'_>,
    mission: CampaignMission<'_>,
) -> Result<CampaignDeploymentChoice, Box<dyn Error>> {
    use bees_host::presentation::{choose_campaign_squads, FreeplayFormationSlot, FreeplaySquadRow};
    let (source, level, assets, required) = prepare_campaign_fleet(config, mission)?;
    if level.supply_capacity.is_some_and(|cap| cap.player_side != mission.player_side ||
        matches!(cap.basis, SupplyCapacityBasis::StartingFleet))
    {
        return Ok(CampaignDeploymentChoice::Authored);
    }
    let roster = campaign_deployment_rows(&source, &assets, &required, progress, mission)?;
    if roster.iter().all(|row| row.required) { return Ok(CampaignDeploymentChoice::Authored); }
    let deployed_supply = deployed_saved_squad_supply(&source, mission.player_side)?;
    let (mut rows, formations): (Vec<_>, Vec<Vec<_>>) = roster.into_iter().map(|row| {
        let mut label = format!("{}  |  {} ships", row.name, row.living_ships);
        if let Some(supply) = row.supply {
            label.push_str(&format!("  |  {supply} TSV"));
        }
        if row.formation_edits_pending {
            label.push_str("  |  Authored formation");
        }
        let row_data = FreeplaySquadRow {
            item_id: row.saved_squad_id.unwrap_or(0),
            label,
            supply: row.supply.unwrap_or(0),
            deployed: true,
            required: row.required,
        };
        let formation = row.hulls.into_iter().map(|ship| {
            let mut hull = ship.class;
            if let Some(name) = ship.fleet_ship_name { hull.push_str(&format!("  ({name})")); }
            if let Some(id) = ship.fleet_ship_id { hull.push_str(&format!("  #{id}")); }
            hull.push_str(&format!("  |  {} TSV", ship.max_tsv));
            FreeplayFormationSlot {
                hull, ship_type: ship.ship_type, offset: ship.offset,
                footprint: ship.footprint, vacant: false,
            }
        }).collect();
        (row_data, formation)
    }).unzip();
    let optional_supply = rows.iter().filter(|row| !row.required).map(|row| row.supply)
        .fold(0, u64::saturating_add);
    let fixed_supply = deployed_supply
        .checked_sub(optional_supply).ok_or_else(|| invalid("campaign supply counts overlap"))?;
    let selection = choose_campaign_squads(title, &mut rows, &formations, fixed_supply,
        level.supply_capacity.map(|cap| cap.max_tsv), |selected| {
            validate_campaign_selection(source.clone(), &level, &assets, &required, mission, selected)
                .map_err(|error| error.to_string())
        })?;
    Ok(selection.map_or(CampaignDeploymentChoice::Cancelled, CampaignDeploymentChoice::Selected))
}

fn authored_campaign_carrier_waves(
    reinforcements: &[ReinforcementConfig], authored: &NativePhysicalScene,
    carrier_links: &[(i64, i64)],
) -> io::Result<HashMap<i64, usize>> {
    let original_ids = authored.source_squads.iter().map(|squad| squad.item_id)
        .collect::<HashSet<_>>();
    let mut original_waves = HashMap::new();
    for (index, wave) in reinforcements.iter().enumerate() {
        if wave.squad_item_ids.is_empty() {
            return Err(invalid("authored reinforcement wave has no source squads"));
        }
        for &id in &wave.squad_item_ids {
            if !original_ids.contains(&id) || original_waves.insert(id, index).is_some() {
                return Err(invalid("authored reinforcement wave references unknown or duplicate source squads"));
            }
        }
    }
    // Refuse malformed original sources rather than silently repairing
    // an unrelated or independently deferred child in a campaign.
    for &(child, parent) in carrier_links {
        if original_waves.get(&child) != original_waves.get(&parent) {
            return Err(invalid("authored Carrier and free child must deploy together"));
        }
    }
    Ok(original_waves)
}

/// Reconcile only the player's actual free Carrier dependents with the
/// source mission's existing deployment gates. A purchased or transferred
/// Carrier arrives with the SavedSquad that currently owns it; a removed
/// one cannot leave behind a phantom child wave.
fn reconcile_campaign_carrier_deployment(
    level: &mut LevelConfig, authored: &NativePhysicalScene,
    restored: &NativePhysicalScene, player_side: i32,
) -> io::Result<()> {
    let original_links = authored.campaign_carrier_squad_links(player_side);
    let original_waves = authored_campaign_carrier_waves(&level.reinforcements, authored, &original_links)?;
    let restored_links = restored.campaign_carrier_squad_links(player_side);
    let child_ids = original_links.iter().chain(&restored_links)
        .map(|&(child, _)| child).collect::<HashSet<_>>();
    let mut current_waves = HashMap::new();
    for (index, wave) in level.reinforcements.iter_mut().enumerate() {
        wave.squad_item_ids.retain(|id| !child_ids.contains(id));
        for &id in &wave.squad_item_ids {
            current_waves.insert(id, index);
        }
    }
    for (child, parent) in restored_links {
        if let Some(&index) = current_waves.get(&parent) {
            level.reinforcements[index].squad_item_ids.push(child);
            current_waves.insert(child, index);
        }
    }
    // A source child command's deployment-relative gate follows its
    // physical admission. Explicit mission/time/death conditions retain
    // their authored meaning and are checked by the shared director.
    for queue in &mut level.scripted_queues {
        if !child_ids.contains(&queue.squad_item_id) { continue; }
        let was_deferred = original_waves.contains_key(&queue.squad_item_id);
        let deferred = current_waves.contains_key(&queue.squad_item_id);
        if was_deferred == deferred { continue; }
        queue.activation = match (deferred, queue.activation) {
            (true, ScriptedActivationConfig::Immediate) =>
                ScriptedActivationConfig::OnDeployment,
            (false, ScriptedActivationConfig::OnDeployment |
                ScriptedActivationConfig::OnArrival) => ScriptedActivationConfig::Immediate,
            (_, activation) => activation,
        };
    }
    level.reinforcements.retain(|wave| !wave.squad_item_ids.is_empty());
    Ok(())
}

struct CampaignFleetRouteSource {
    scene: NativePhysicalScene,
    assets: NativeSceneAssets,
    fleet_ids: HashSet<i64>,
    highest_fleet_id: i64,
    highest_saved_squad_id: i64,
}

impl CampaignFleetRouteSource {
    fn load(path: &Path, side: i32) -> Result<Self, Box<dyn Error>> {
        let (scene, level, assets) = load_native_fleet_edit_source(path)?;
        // Preflight only needs the fallible source checks. The live builder
        // applies the already validated Carrier wave and queue mutations.
        authored_campaign_carrier_waves(
            &level.reinforcements, &scene, &scene.campaign_carrier_squad_links(side),
        )?;
        let fleet_ids = scene.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.fleet_ship_id,
            _ => None,
        }).collect::<HashSet<_>>();
        let highest_fleet_id = fleet_ids.iter().copied().max().unwrap_or(0);
        let highest_saved_squad_id = scene.source_squads.iter()
            .filter_map(|squad| squad.saved_squad_id).max().unwrap_or(0);
        Ok(Self { scene, assets, fleet_ids, highest_fleet_id, highest_saved_squad_id })
    }
}

/// A multi-pass fleet edit can reuse immutable routes for the lifetime of
/// its career writer lease.
#[derive(Default)]
struct CampaignFleetPreflightCache {
    routes: HashMap<PathBuf, CampaignFleetRouteSource>,
    reuses: u64,
}

impl CampaignFleetPreflightCache {
    fn route(&mut self, path: PathBuf, side: i32) -> Result<&CampaignFleetRouteSource, Box<dyn Error>> {
        use std::collections::hash_map::Entry;
        let source = match self.routes.entry(path) {
            Entry::Occupied(entry) => {
                self.reuses += 1;
                entry.into_mut()
            }
            Entry::Vacant(entry) => {
                let source = CampaignFleetRouteSource::load(entry.key(), side)?;
                entry.insert(source)
            }
        };
        Ok(source)
    }
}

#[derive(Default)]
struct CampaignFleetPreflight<'a> {
    target_saved_squad_id: i64,
    new_squads: &'a [NativeCreatedSquad],
    new_tactics: &'a [NativeSavedSquadTactics],
    new_refills: &'a [battle_catalog::CampaignCasualtyRefill],
    required_roster: Option<CampaignRequiredSquadRoster<'a>>,
    cache: Option<&'a mut CampaignFleetPreflightCache>,
}

struct CampaignRequiredSquadRoster<'a> {
    active_config: &'a Path,
    fleet_ship_ids: &'a [i64],
}

fn preflight_native_fleet_edit(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
    projected: &[NativePurchasedShip],
    authored_roster: &[(i64, i64, i64)], target_saved_squad_id: i64,
) -> Result<i64, Box<dyn Error>> {
    preflight_native_fleet_edit_with_squads(
        catalog, root, progress, side, projected, authored_roster,
        target_saved_squad_id, &[],
    )
}

fn preflight_native_fleet_edit_with_squads(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
    projected: &[NativePurchasedShip],
    authored_roster: &[(i64, i64, i64)], target_saved_squad_id: i64,
    new_squads: &[NativeCreatedSquad],
) -> Result<i64, Box<dyn Error>> {
    preflight_native_fleet_edit_with_squads_and_tactics(
        catalog, root, progress, side, projected, authored_roster,
        CampaignFleetPreflight { target_saved_squad_id, new_squads, ..Default::default() },
    )
}

fn preflight_native_fleet_edit_with_squads_and_tactics(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
    projected: &[NativePurchasedShip],
    authored_roster: &[(i64, i64, i64)], options: CampaignFleetPreflight<'_>,
) -> Result<i64, Box<dyn Error>> {
    let CampaignFleetPreflight {
        target_saved_squad_id, new_squads, new_tactics, new_refills, required_roster, mut cache,
    } = options;
    let max_size = catalog.max_squad_ships.ok_or_else(||
        invalid("native shop needs the source's maximum squad size"))? as usize;
    let dead = progress.lost_player_fleet_ids(side)?;
    let no_casualties = HashSet::new();
    let mut projected_tactics = progress.tactics_for_side(side);
    projected_tactics.extend_from_slice(new_tactics);
    battle_catalog::inherit_refill_placements(side, &mut projected_tactics, new_refills);
    // A reserve hull is not deployed, but its permanent fleet identity,
    // source price and class still need the same verification as purchases.
    let mut identities = HashSet::new();
    if projected.iter().any(|ship|
        ship.fleet_ship_id <= 0 || ship.saved_squad_id < 0 ||
        ship.price_tsv == 0 || !identities.insert(ship.fleet_ship_id)
    ) {
        return Err(invalid("invalid or duplicate projected FleetShip identity").into());
    }
    let active = projected.iter().copied()
        .filter(|ship| ship.saved_squad_id > 0).collect::<Vec<_>>();
    let surviving_purchases = active.iter().copied()
        .filter(|ship| !dead.contains(&ship.fleet_ship_id))
        .collect::<Vec<_>>();
    let surviving_authored = authored_roster.iter().copied()
        .filter(|(fleet_id, _, _)| !dead.contains(fleet_id))
        .collect::<Vec<_>>();
    let mut highest_fleet_id = 0_i64;
    let mut checked = 0_u64;
    let mut projected_squads = progress.created_squads_for_side(side);
    projected_squads.extend_from_slice(new_squads);
    let refill_destinations = new_refills.iter().map(|refill| refill.destination_saved_squad_id)
        .collect::<HashSet<_>>();
    let reference = if new_refills.is_empty() { None } else {
        Some(campaign_refill_reference(catalog, progress, side)
            .ok_or_else(|| invalid("no active campaign route can place the planned replacements"))?)
    };
    // Completed missions remain replayable with the current career fleet.
    // Preflight every authored configuration, not only unfinished missions;
    // otherwise a purchase or victory reward could make an older Stage
    // unloadable despite having passed its original account transaction.
    let remaining = catalog.battles.iter().filter(|entry|
        reference.is_none_or(|active| !std::ptr::eq(active, *entry)));
    for entry in reference.into_iter().chain(remaining) {
        let Some(mission) = entry.mission.as_ref().filter(|mission|
            mission.player_side == side) else { continue };
        // Mirror launch_catalog_battle: a mission without persistent
        // fleet losses deploys the entire career roster, including hulls
        // lost in other missions. All scene variants share this contract.
        let deployed = if mission.persist_fleet_losses {
            surviving_purchases.as_slice()
        } else { active.as_slice() };
        let roster = if mission.persist_fleet_losses {
            surviving_authored.as_slice()
        } else { authored_roster };
        let casualties = if mission.persist_fleet_losses {
            &dead
        } else { &no_casualties };
        let active_config = reference.filter(|active| std::ptr::eq(*active, entry))
            .map(|active| active.config_for(progress));
        let remaining = entry.configurations().filter(|config| Some(*config) != active_config);
        for config in active_config.into_iter().chain(remaining) {
            let run_path = resolve(root, config).canonicalize()?;
            let uncached;
            let route = if let Some(cache) = cache.as_deref_mut() {
                cache.route(run_path, side)?
            } else {
                uncached = CampaignFleetRouteSource::load(&run_path, side)?;
                &uncached
            };
            let source_archetypes = &route.scene;
            let assets = &route.assets;
            // Source Neptune I awards Factory hulls directly to CurrentShips
            // without a SavedSquad. Check their true complete original
            // archetype and TSV in every playable mission configuration,
            // but do not spawn a ship in this scene before assignment.
            for reserve in projected.iter().filter(|ship| ship.saved_squad_id == 0) {
                if source_archetypes.campaign_reserve_class_tsv(side, reserve.ship_type)
                    != Some(reserve.price_tsv) ||
                    route.fleet_ids.contains(&reserve.fleet_ship_id)
                {
                    return Err(invalid(
                        "unassigned campaign FleetShip has no matching source hull, TSV or unique identity",
                    ).into());
                }
            }
            let mut source = source_archetypes.clone();
            // Purchase and victory-grant FleetShip IDs remain unique across
            // replayable completed missions and alternate victory routes.
            highest_fleet_id = highest_fleet_id.max(route.highest_fleet_id);
            // The authoritative scene installer checks both SavedSquad
            // identity collisions and actual source template availability.
            source.install_created_squads(
                side, &projected_squads,
            ).map_err(|error| contextual("shop created SavedSquads", error))?;
            source.apply_saved_squad_tactics(side, &projected_tactics)
                .map_err(|error| contextual("shop saved squad tactics", error))?;
            apply_casualty_refill_slots(&mut source, progress.casualty_refills.iter().chain(new_refills));
            source.apply_authored_fleet_roster(source_archetypes, side, roster, casualties, Some(assets))
                .map_err(|error| contextual("shop original FleetShip reassignment", error))?;
            source.install_purchased_ships(source_archetypes, side, deployed, casualties, Some(assets))
                .map_err(|error| contextual("shop purchased FleetShip placement", error))?;
            if Some(config) == active_config {
                require_campaign_refill_placements(&source, new_refills)?;
            }
            source.omit_killed_fleet_ships(side, casualties)
                .map_err(|error| contextual("shop saved-fleet casualties", error))?;
            source.validate_campaign_deployment(side)
                .map_err(|error| contextual("shop final campaign deployment", error))?;
            source.finalize_campaign_squad_tactics(
                side, &projected_tactics, assets,
            ).map_err(|error| contextual("shop saved matching speed", error))?;
            source.validate_campaign_casualty_refill_terrain(assets, new_refills.iter().map(|refill|
                (refill.fleet_ship_id, refill.destination_saved_squad_id, refill.casualty_fleet_ship_id)))
                .map_err(|error| contextual("shop casualty replacement terrain", error))?;
            let persistent_count = |squad: &bees_host::unity_scene_snapshot::NativeSourceSquad|
                squad.members.iter().filter(|id|
                    source.fleet.get(**id).is_some_and(|value| value.has_persistent_fleet_value)
                ).count();
            if target_saved_squad_id > 0 {
                let squad = source.source_squads.iter().find(|squad|
                    squad.saved_squad_id == Some(target_saved_squad_id) &&
                    squad.side == side && squad.player_permissions.user_controlled
                ).ok_or_else(|| invalid("target saved squad is missing"))?;
                if let Some(required) = required_roster.as_ref() {
                    let members = squad.members.iter().copied().collect::<HashSet<_>>();
                    let deployed_ids = source.entities.iter().filter_map(|entity| match entity {
                        NativeAuthoredEntity::Ship(ship) if members.contains(&ship.entity_id) &&
                            ship.side == side && !ship.vitals.is_dead() &&
                            source.fleet.get(ship.entity_id).is_some_and(|hull| hull.has_persistent_fleet_value) =>
                                ship.fleet_ship_id,
                        _ => None,
                    }).collect::<HashSet<_>>();
                    if let Some(&missing) = required.fleet_ship_ids.iter().find(|&&id|
                        !deployed_ids.contains(&id) && (config == required.active_config ||
                            route.fleet_ids.contains(&id) ||
                            deployed.iter().any(|ship| ship.fleet_ship_id == id)))
                    {
                        return Err(invalid(format!(
                            "FleetShip {missing} cannot deploy in SavedSquad {target_saved_squad_id} on {}",
                            config.display(),
                        )).into());
                    }
                }
                if persistent_count(squad) > max_size {
                    return Err(invalid(
                        "purchased hull exceeds the source's maximum saved-squad size",
                    ).into());
                }
            }
            if source.source_squads.iter().any(|squad|
                squad.side == side && squad.player_permissions.user_controlled &&
                squad.saved_squad_id.is_some_and(|id| target_saved_squad_id == 0 ||
                    refill_destinations.contains(&id)) && persistent_count(squad) > max_size)
            {
                return Err(invalid(
                    "projected fleet exceeds the source's maximum saved-squad size",
                ).into());
            }
            checked += 1;
        }
    }
    if checked == 0 {
        return Err(invalid("no native campaign Levels can deploy the purchased hull").into());
    }
    Ok(highest_fleet_id)
}

fn run_import_unity_fleet_history(
    catalog_path: &Path, output: &Path, side: i32, fleet: &Path, squads: &Path,
    profile: Option<&Path>,
    outcomes: Option<BTreeMap<usize, unity_fleet_progress::HistoricalOutcome>>,
    restore_owned: bool,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let root = catalog_path.parent().ok_or_else(|| invalid("missing campaign catalog directory"))?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output)?;
    let opening = profile.map(|file|
        unity_fleet_progress::CareerOpening::read_profile(file, &catalog, side, outcomes)
    ).transpose()?;
    let mut resume = battle_catalog::CampaignProgress::default();
    catalog.seed_unity_resume(&mut resume, side, opening.as_ref())?;
    let source = unity_fleet_progress::FleetImportSource::read(fleet, squads, restore_owned)?;
    let committed = unity_fleet_progress::FleetBaseline::read(output)?;
    if let Some(committed) = &committed {
        committed.validate(catalog.campaign_id.as_deref()
            .ok_or_else(|| invalid("Unity fleet history requires a campaign catalog"))?)?;
        if committed.side != side || committed.opening != opening {
            return Err(invalid("this campaign already has a different Unity fleet baseline").into());
        }
        if let Some(prior) = &committed.source {
            if prior != &source.identity {
                return Err(invalid("this campaign already has a different Unity fleet baseline").into());
            }
            println!("{}", json!({
                "kind": "native_unity_fleet_history_reused",
                "campaign_id": catalog.campaign_id,
                "side": side,
            }));
            return Ok(());
        }
    } else {
        catalog.ensure_empty_unity_fleet_destination(output)?;
    }
    let claimed_squads = catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
        .filter(|mission| resume.grants_claimed(&mission.id))
        .flat_map(|mission| &mission.victory_squads).map(|grant| grant.saved_squad_id)
        .collect::<HashSet<_>>();
    let mut baseline = unity_fleet_progress::FleetBaseline::from_unity(
        &catalog, root, source, side, &claimed_squads,
    )?;
    baseline.opening = opening;
    if let Some(committed) = committed {
        // Older baselines can still be compared using the same projected
        // career data. Leave the original immutable file in place.
        baseline.source = None;
        if committed.casualty_slots.is_empty() { baseline.casualty_slots.clear(); }
        if committed == baseline { return Ok(()); }
        return Err(invalid("this campaign already has a different Unity fleet baseline").into());
    }
    let mut projected = catalog.load_progress(output)?;
    projected.seed_unity_fleet(&baseline);
    catalog.seed_unity_resume(&mut projected, side, baseline.opening.as_ref())?;
    preflight_native_fleet_edit(&catalog, root, &projected, side,
        &projected.purchases_for_side(side), &projected.authored_roster_for_side(side), 0)?;
    baseline.write(output)?;
    println!("{}", json!({
        "kind": "native_unity_fleet_history_imported",
        "campaign_id": catalog.campaign_id, "side": side,
        "fleet_ships": baseline.fleet.len(), "saved_squads": baseline.squads.len(),
        "restored_assignments": baseline.assignments.len(),
        "opening_balance": baseline.opening.as_ref().map(|opening| opening.balance),
        "opening_score": baseline.opening.as_ref().map(|opening| opening.score),
        "resumed_unity_level": baseline.opening.as_ref().filter(|opening|
            opening.resume_outcomes.is_some()).map(|opening| opening.next_level),
        "fleet_losses": baseline.fleet.iter().filter(|ship| ship.dead == 1).count(),
    }));
    Ok(())
}

fn run_build_fleet(
    catalog_path: &Path, output_root: &Path, side: i32,
    requisition: &[(u8, i64, u32)],
) -> Result<(), Box<dyn Error>> {
    purchase_campaign_fleet(catalog_path, output_root, side, requisition, ShipyardOrder::Requisition)
        .map(|_| ())
}

fn run_build_ships(
    catalog_path: &Path, output_root: &Path, side: i32,
    ship_type: u8, saved_squad_id: i64, count: u32,
) -> Result<(), Box<dyn Error>> {
    purchase_campaign_fleet(catalog_path, output_root, side,
        &[(ship_type, saved_squad_id, count)], ShipyardOrder::Batch).map(|_| ())
}

fn run_build_ship(
    catalog_path: &Path, output_root: &Path, side: i32,
    ship_type: u8, saved_squad_id: i64,
) -> Result<(), Box<dyn Error>> {
    purchase_campaign_fleet(catalog_path, output_root, side,
        &[(ship_type, saved_squad_id, 1)], ShipyardOrder::Single).map(|_| ())
}

enum ShipyardOrder {
    Requisition,
    Batch,
    Single,
}

struct ShipyardPurchase {
    ships: u32,
    spent_tsv: u64,
    remaining_tsv: u64,
    filled_vacancies: usize,
}

/// Buy the whole order under one writer lease and one bank debit. Use the
/// same placement and receipt for the single, batch and mixed entry points.
fn purchase_campaign_fleet(
    catalog_path: &Path, output_root: &Path, side: i32,
    requisition: &[(u8, i64, u32)], order: ShipyardOrder,
) -> Result<ShipyardPurchase, Box<dyn Error>> {
    if !matches!(side, 1 | 2) || requisition.is_empty() ||
        requisition.len() > 256 {
        return Err(invalid("fleet requisition requires a valid side and 1..256 lines").into());
    }
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    catalog.require_shipyard_factory(&progress, side)?;
    if !progress.bank_history_complete() {
        return Err(invalid("fleet requisition requires complete historical mineral banking").into());
    }
    let mut projected = progress.purchases_for_side(side);
    let existing_count = projected.len();
    let mut projected_ids = HashSet::with_capacity(
        projected.len().saturating_add(256),
    );
    projected_ids.extend(projected.iter().map(|ship| ship.fleet_ship_id));
    let mut total_hulls = 0u32;
    let mut total_price = 0u64;
    for &(kind, destination, count) in requisition {
        if destination < 0 || progress.is_retired_saved_squad(destination) ||
            count == 0 {
            return Err(invalid("fleet requisition includes an invalid destination or quantity").into());
        }
        let shop = catalog.buildable_ships.iter().find(|row|
            row.player_side == side && row.ship_type == kind && row.purchasable &&
            progress.is_ship_unlocked(row))
            .ok_or_else(|| invalid("fleet requisition contains a locked or unavailable ship type"))?;
        total_hulls = total_hulls.checked_add(count)
            .filter(|value| *value <= 256)
            .ok_or_else(|| invalid("fleet requisition exceeds 256 hulls"))?;
        total_price = total_price.checked_add(
            shop.price_tsv.checked_mul(u64::from(count))
                .ok_or_else(|| invalid("fleet requisition mineral cost overflow"))?
        ).ok_or_else(|| invalid("fleet requisition price overflow"))?;
        let prior = projected.len() - existing_count;
        for index in 0..count {
            let offset = i64::try_from(prior)
                .ok().and_then(|offset| offset.checked_add(i64::from(index)))
                .ok_or_else(|| invalid("fleet requisition preview identity overflow"))?;
            let id = i64::MAX.checked_sub(offset)
                .ok_or_else(|| invalid("fleet requisition preview identity exhausted"))?;
            if !projected_ids.insert(id) {
                return Err(invalid("fleet requisition preview collides with a persistent FleetShip").into());
            }
            projected.push(NativePurchasedShip {
                fleet_ship_id: id, saved_squad_id: destination,
                ship_type: kind, price_tsv: shop.price_tsv,
            });
        }
    }
    let remaining_tsv = progress.unspent_minerals()?.checked_sub(total_price)
        .ok_or_else(|| invalid("insufficient mined TSV for entire fleet requisition"))?;
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("missing native fleet catalog parent"))?;
    let preflight_started = Instant::now();
    let dead = progress.lost_player_fleet_ids(side)?;
    let authored = progress.authored_roster_for_side(side);
    let (owned, order_hulls) = projected.split_at(existing_count);
    let mut replacements = order_hulls.iter().filter(|ship| ship.saved_squad_id > 0)
        .map(|ship| (ship.fleet_ship_id, ship.ship_type, Some(ship.saved_squad_id)))
        .collect::<Vec<_>>();
    replacements.extend(campaign_reserve_candidates(&progress, owned, &authored, &dead));
    replacements.extend(order_hulls.iter().filter(|ship| ship.saved_squad_id == 0)
        .map(|ship| (ship.fleet_ship_id, ship.ship_type, None)));
    let mut refill_plan = plan_campaign_casualty_refills(
        &catalog, root, &progress, side, None, &replacements, &dead,
    )?;
    let target = match order {
        ShipyardOrder::Single | ShipyardOrder::Batch => requisition[0].1,
        ShipyardOrder::Requisition => 0,
    };
    let mut cache = (!refill_plan.refills.is_empty()).then(CampaignFleetPreflightCache::default);
    let validate = |refills: &[battle_catalog::CampaignCasualtyRefill]| {
        if refills.is_empty() {
            return preflight_native_fleet_edit_with_squads_and_tactics(
                &catalog, root, &progress, side, &projected, &authored,
                CampaignFleetPreflight {
                    target_saved_squad_id: target, cache: cache.as_mut(), ..Default::default()
                },
            );
        }
        let mut purchases = projected.clone();
        let mut roster = authored.clone();
        project_campaign_refill_destinations(&mut purchases, &mut roster, refills);
        preflight_native_fleet_edit_with_squads_and_tactics(
            &catalog, root, &progress, side, &purchases, &roster,
            CampaignFleetPreflight {
                target_saved_squad_id: target, new_refills: refills, cache: cache.as_mut(), ..Default::default()
            },
        )
    };
    let (highest_authored, skipped_refills) = preflight_campaign_refills(
        &mut refill_plan, |id| progress.authored_current_squad(id) == Some(0), validate,
    )?;
    let mut refills = refill_plan.refills;
    let preflight_wall_seconds = preflight_started.elapsed().as_secs_f64();
    let mut highest = highest_authored.max(progress.highest_fleet_id());
    let mut ships = projected.split_off(existing_count);
    project_campaign_refill_destinations(&mut ships, &mut [], &refills);
    let mut remapped_ids = HashMap::with_capacity(ships.len());
    for ship in &mut ships {
        highest = highest.checked_add(1)
            .ok_or_else(|| invalid("fleet requisition identity space exhausted"))?;
        remapped_ids.insert(ship.fleet_ship_id, highest);
        ship.fleet_ship_id = highest;
    }
    for refill in &mut refills {
        if let Some(&new_id) = remapped_ids.get(&refill.fleet_ship_id) {
            refill.fleet_ship_id = new_id;
        }
    }
    let receipt = ShipyardPurchase {
        ships: total_hulls, spent_tsv: total_price, remaining_tsv,
        filled_vacancies: refills.len(),
    };
    let receipt_started = Instant::now();
    catalog.buy_fleet(&progress, output_root, side, &ships, refills)?;
    let receipt_wall_seconds = receipt_started.elapsed().as_secs_f64();
    let kind = match order {
        ShipyardOrder::Requisition => "native_campaign_fleet_requisition_complete",
        ShipyardOrder::Batch => "native_campaign_fleet_batch_purchased",
        ShipyardOrder::Single => "native_campaign_ship_purchased",
    };
    let mut result = json!({
        "kind": kind,
        "campaign_id": catalog.campaign_id,
        "player_side": side,
        "remaining_mined_tsv": receipt.remaining_tsv,
        "casualty_slots_claimed": receipt.filled_vacancies,
        "fleet_assignments": ships.iter().map(|ship|
            (ship.fleet_ship_id, ship.saved_squad_id)).collect::<Vec<_>>(),
        "casualty_refill_fallback": skipped_refills,
        "preflight_wall_seconds": preflight_wall_seconds,
        "preflight_route_reuses": cache.as_ref().map_or(0, |cache| cache.reuses),
        "receipt_wall_seconds": receipt_wall_seconds,
    });
    if matches!(order, ShipyardOrder::Single | ShipyardOrder::Batch) {
        result["saved_squad_id"] = json!(requisition[0].1);
        result["ship_type"] = json!(ships[0].ship_type);
    }
    if matches!(order, ShipyardOrder::Single) {
        result["fleet_ship_id"] = json!(ships[0].fleet_ship_id);
        result["cost_tsv"] = json!(total_price);
    } else {
        result["fleet_ship_ids"] = json!(ships.iter().map(|ship| ship.fleet_ship_id).collect::<Vec<_>>());
        result["ships_purchased"] = json!(receipt.ships);
        result["spent_tsv"] = json!(receipt.spent_tsv);
    }
    if matches!(order, ShipyardOrder::Requisition) {
        result["lines"] = json!(requisition.iter().map(|&(kind, squad, count)| json!({
            "ship_type": kind, "saved_squad_id": squad, "count": count,
        })).collect::<Vec<_>>());
    }
    println!("{result}");
    Ok(receipt)
}

/// A cross-squad move of several purchased hulls is one career action.
/// Validate all ownerships and the entire projected physical deployment
/// before publishing its single immutable chronological receipt.
fn run_transfer_ships(
    catalog_path: &Path, output_root: &Path, side: i32,
    fleet_ship_ids: &[i64], destination_squad_id: i64,
) -> Result<(), Box<dyn Error>> {
    transfer_campaign_ships(catalog_path, output_root, Some(side), fleet_ship_ids, destination_squad_id)
}

fn run_transfer_ship(
    catalog_path: &Path, output_root: &Path, fleet_ship_id: i64, destination_squad_id: i64,
) -> Result<(), Box<dyn Error>> {
    transfer_campaign_ships(catalog_path, output_root, None, &[fleet_ship_id], destination_squad_id)
}

fn transfer_campaign_ships(
    catalog_path: &Path, output_root: &Path, side: Option<i32>,
    fleet_ship_ids: &[i64], destination_squad_id: i64,
) -> Result<(), Box<dyn Error>> {
    if side.is_some_and(|side| !matches!(side, 1 | 2)) || fleet_ship_ids.is_empty() ||
        fleet_ship_ids.len() > 32768 || destination_squad_id < 0 {
        return Err(invalid("transfer requires valid FleetShip identities and destination").into());
    }
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    let single = side.is_none();
    let first = progress.purchased_ship(fleet_ship_ids[0])
        .ok_or_else(|| invalid("transfer includes an unowned purchased FleetShip"))?;
    let side = side.unwrap_or(first.0);
    if progress.is_retired_saved_squad(destination_squad_id) {
        return Err(invalid("cannot transfer FleetShips into a retired SavedSquad").into());
    }
    let casualties = progress.lost_player_fleet_ids(side)?;
    let mut seen = HashSet::with_capacity(fleet_ship_ids.len());
    let mut projected = progress.purchases_for_side(side);
    let mut moves = Vec::with_capacity(fleet_ship_ids.len());
    let mut replacements = Vec::new();
    for &id in fleet_ship_ids {
        if id <= 0 || !seen.insert(id) || casualties.contains(&id) {
            return Err(invalid("batch contains duplicated, invalid or lost FleetShip IDs").into());
        }
        let purchased = projected.iter_mut().find(|ship| ship.fleet_ship_id == id)
            .ok_or_else(|| invalid("batch transfer includes an unowned purchased FleetShip"))?;
        if purchased.saved_squad_id == destination_squad_id {
            return Err(invalid("batch includes a FleetShip already at its destination").into());
        }
        purchased.saved_squad_id = destination_squad_id;
        moves.push((id, destination_squad_id));
        if destination_squad_id > 0 {
            replacements.push((id, purchased.ship_type, Some(destination_squad_id)));
        }
    }
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("missing native campaign catalog root"))?;
    let preflight_started = Instant::now();
    let mut refill_plan = plan_campaign_casualty_refills(
        &catalog, root, &progress, side, None, &replacements, &casualties,
    )?;
    let authored = progress.authored_roster_for_side(side);
    let mut cache = (!refill_plan.refills.is_empty()).then(CampaignFleetPreflightCache::default);
    let (_, fallback) = preflight_campaign_refills(&mut refill_plan, |_| false, |refills| {
        preflight_native_fleet_edit_with_squads_and_tactics(
            &catalog, root, &progress, side, &projected, &authored,
            CampaignFleetPreflight {
                target_saved_squad_id: destination_squad_id, new_refills: refills,
                cache: cache.as_mut(), ..Default::default()
            },
        )
    })?;
    let refills = refill_plan.refills;
    let preflight_wall_seconds = preflight_started.elapsed().as_secs_f64();
    let claimed = refills.len();
    let commit_started = Instant::now();
    let count = catalog.transfer_purchased_ships(&progress, output_root, side, &moves, refills)?;
    let receipt_wall_seconds = commit_started.elapsed().as_secs_f64();
    let mut result = json!({
        "kind": if single { "native_campaign_fleet_transferred" }
            else { "native_campaign_fleet_batch_transferred" },
        "campaign_id": catalog.campaign_id,
        "player_side": side,
        "to_saved_squad_id": destination_squad_id,
        "preflight_wall_seconds": preflight_wall_seconds,
        "preflight_route_reuses": cache.as_ref().map_or(0, |cache| cache.reuses),
        "receipt_wall_seconds": receipt_wall_seconds,
        "casualty_slots_claimed": claimed,
        "casualty_refill_fallback": fallback,
        "cost_tsv": 0,
    });
    if single {
        result["fleet_ship_id"] = json!(first.1.fleet_ship_id);
        result["from_saved_squad_id"] = json!(first.1.saved_squad_id);
        result["ship_type"] = json!(first.1.ship_type);
    } else {
        result["fleet_ship_ids"] = json!(fleet_ship_ids);
        result["ships_transferred"] = json!(count);
    }
    println!("{result}");
    Ok(())
}

/// Prove the original owner and class for several requested hulls using
/// one pass over the same selected routes as the fleet editor.
fn original_fleet_source_squads(
    catalog: &battle_catalog::BattleCatalog,
    progress: &battle_catalog::CampaignProgress<'_>,
    root: &Path, side: i32, requested: &HashSet<i64>,
    require_reassignment: bool,
) -> Result<HashMap<i64, (i64, u8)>, Box<dyn Error>> {
    let mut source_identities = HashMap::<i64, (i64, u8)>::new();
    if requested.is_empty() { return Ok(source_identities); }
    let has_upcoming = catalog.battles.iter().filter_map(|battle| battle.mission.as_ref())
        .any(|mission| mission.player_side == side && !progress.completed(&mission.id));
    let mut routes = HashSet::new();
    for battle in &catalog.battles {
        if !battle.mission.as_ref().is_some_and(|mission| mission.player_side == side &&
            (!has_upcoming || !progress.completed(&mission.id))) { continue; }
        let path = resolve(root, battle.config_for(progress)).canonicalize()?;
        if !routes.insert(path.clone()) { continue; }
        let scene = load_native_fleet_edit_scene(&path)?;
        let mut owners = HashMap::new();
        for squad in &scene.source_squads {
            let Some(saved_squad) = squad.saved_squad_id.filter(|_|
                squad.side == side && squad.player_permissions.user_controlled)
            else { continue; };
            for &member in &squad.members {
                owners.entry(member).or_insert(saved_squad);
            }
        }
        let mut seen = HashSet::new();
        for entity in &scene.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let Some(id) = ship.fleet_ship_id.filter(|id| requested.contains(id)) else { continue };
            if ship.side != side || ship.vitals.is_dead() ||
                !scene.fleet.get(ship.entity_id).is_some_and(|value| value.has_persistent_fleet_value)
            { continue; }
            if !seen.insert(id) {
                return Err(invalid("ambiguous original FleetShip identity in an active campaign scene").into());
            }
            let kind = ship.ship_type;
            if progress.known_fleet_ship_type(id).is_some_and(|recorded| recorded != kind) {
                return Err(invalid("original FleetShip class conflicts with committed career history").into());
            }
            let Some(&squad) = owners.get(&ship.entity_id) else { continue };
            if require_reassignment && !scene.can_reassign_authored_ship(side, ship.entity_id) {
                continue;
            }
            if source_identities.get(&id).is_some_and(|&(_, recorded)| recorded != kind) {
                return Err(invalid("original FleetShip class differs across active campaign scenes").into());
            }
            source_identities.entry(id).or_insert((squad, kind));
        }
    }
    Ok(source_identities)
}

enum SquadMove {
    OriginalSingle,
    OriginalBatch,
    Mixed,
}

fn run_reassign_authored_ship(
    catalog_path: &Path, output_root: &Path, side: i32,
    fleet_ship_id: i64, from_squad: i64, to_squad: i64,
) -> Result<(), Box<dyn Error>> {
    move_campaign_squad_ships(catalog_path, output_root, side,
        &[fleet_ship_id], from_squad, to_squad, SquadMove::OriginalSingle)
}

/// Move a squad's selected hulls together, allowing acquired and original
/// ships to keep their existing identities in one validated career edit.
fn move_campaign_squad_ships(
    catalog_path: &Path, output_root: &Path, side: i32,
    fleet_ship_ids: &[i64], from_squad: i64, to_squad: i64, order: SquadMove,
) -> Result<(), Box<dyn Error>> {
    if !matches!(side, 1 | 2) || from_squad < 0 || to_squad < 0 ||
        from_squad == to_squad || fleet_ship_ids.is_empty() ||
        fleet_ship_ids.len() > 32768 {
        return Err(invalid("invalid native squad move").into());
    }
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("missing native campaign source root"))?;
    let lost = progress.lost_player_fleet_ids(side)?;
    let mut seen = HashSet::with_capacity(fleet_ship_ids.len());
    let mut first_claims = HashSet::new();
    let mut original_ids = Vec::new();
    let mut purchases = progress.purchases_for_side(side);
    let purchased_indices = purchases.iter().enumerate().map(|(index, ship)| (ship.fleet_ship_id, index))
        .collect::<HashMap<_, _>>();
    let mut transfers = Vec::new();
    for &id in fleet_ship_ids {
        if id <= 0 || !seen.insert(id) || lost.contains(&id) {
            return Err(invalid("squad move contains invalid, duplicate or lost ships").into());
        }
        if let Some(&index) = purchased_indices.get(&id) {
            let ship = &mut purchases[index];
            if !matches!(order, SquadMove::Mixed) || ship.saved_squad_id != from_squad {
                return Err(invalid("acquired ship is outside the requested move or source squad").into());
            }
            ship.saved_squad_id = to_squad;
            transfers.push((id, from_squad, to_squad));
            continue;
        }
        match progress.authored_current_squad(id) {
            Some(current) if current != from_squad =>
                return Err(invalid("original ship belongs to a different saved squad").into()),
            None => { first_claims.insert(id); }
            _ => (),
        }
        original_ids.push(id);
    }
    let proof_started = Instant::now();
    let source_identities = original_fleet_source_squads(
        &catalog, &progress, root, side, &first_claims, true,
    )?;
    let source_proof_wall_seconds = proof_started.elapsed().as_secs_f64();
    let mut projected = progress.authored_roster_for_side(side);
    let mut moves = Vec::with_capacity(original_ids.len());
    for &id in &original_ids {
        let source_type = if progress.authored_current_squad(id).is_none() {
            let &(source_squad, kind) = source_identities.get(&id)
                .ok_or_else(|| invalid("original hull missing from native source scene"))?;
            if source_squad != from_squad {
                return Err(invalid("original hull belongs to another source squad").into());
            }
            Some(kind)
        } else { None };
        if let Some(row) = projected.iter_mut().find(|row| row.0 == id) {
            row.2 = to_squad;
        } else {
            projected.push((id, from_squad, to_squad));
        }
        moves.push((id, from_squad, to_squad, source_type));
    }
    let preflight_started = Instant::now();
    let mut replacements = Vec::new();
    if to_squad > 0 {
        replacements.extend(moves.iter().filter_map(|&(id, _, _, kind)| kind
            .or_else(|| progress.known_fleet_ship_type(id)).map(|kind| (id, kind, Some(to_squad)))));
        replacements.extend(transfers.iter().map(|&(id, _, _)|
            (id, purchases[purchased_indices[&id]].ship_type, Some(to_squad))));
        replacements.sort_unstable_by_key(|&(id, _, _)| id);
    }
    let mut refill_plan = plan_campaign_casualty_refills(
        &catalog, root, &progress, side, None, &replacements, &lost,
    )?;
    let mut cache = (!refill_plan.refills.is_empty()).then(CampaignFleetPreflightCache::default);
    let validate = |refills: &[battle_catalog::CampaignCasualtyRefill]| {
        preflight_native_fleet_edit_with_squads_and_tactics(
            &catalog, root, &progress, side, &purchases, &projected,
            CampaignFleetPreflight {
                target_saved_squad_id: to_squad, new_refills: refills, cache: cache.as_mut(), ..Default::default()
            },
        )
    };
    let (_, fallback) = preflight_campaign_refills(
        &mut refill_plan, |id| !purchased_indices.contains_key(&id), validate,
    )?;
    let refills = refill_plan.refills;
    let preflight_wall_seconds = preflight_started.elapsed().as_secs_f64();
    let claimed = refills.len();
    let commit_started = Instant::now();
    let count = catalog.move_squad_ships(&progress, output_root, side, &moves, transfers, refills)?;
    let receipt_wall_seconds = commit_started.elapsed().as_secs_f64();
    let mut result = json!({
        "kind": match order {
            SquadMove::OriginalSingle => "native_campaign_original_ship_reassigned",
            SquadMove::OriginalBatch => "native_campaign_original_fleet_batch_reassigned",
            SquadMove::Mixed => "native_campaign_squad_ships_moved",
        },
        "campaign_id": catalog.campaign_id,
        "player_side": side,
        "from_saved_squad_id": from_squad,
        "to_saved_squad_id": to_squad,
        "source_proof_wall_seconds": source_proof_wall_seconds,
        "preflight_wall_seconds": preflight_wall_seconds,
        "preflight_route_reuses": cache.as_ref().map_or(0, |cache| cache.reuses),
        "receipt_wall_seconds": receipt_wall_seconds,
        "casualty_slots_claimed": claimed,
        "casualty_refill_fallback": fallback,
        "cost_tsv": 0,
    });
    if matches!(order, SquadMove::OriginalSingle) {
        result["fleet_ship_id"] = json!(fleet_ship_ids[0]);
    } else {
        result["fleet_ship_ids"] = json!(fleet_ship_ids);
        result["ships_reassigned"] = json!(count);
    }
    println!("{result}");
    Ok(())
}

/// Rename one live FleetShip using the same exclusive career writer and
/// immutable receipt mechanism as SavedSquad preferences. This changes
/// neither deployed membership nor the original combat/statistics record.
fn run_name_fleet_ship(
    catalog_path: &Path, output_root: &Path,
    side: i32, fleet_ship_id: i64, name: &str,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    if !battle_catalog::valid_saved_squad_name(name) {
        return Err(invalid("FleetShip name must be 1..32 printable letters, numbers, spaces, hyphens or underscores").into());
    }
    if !progress.nameable_fleet_ships().contains(&(side, fleet_ship_id)) {
        let root = catalog_path.parent()
            .ok_or_else(|| invalid("missing campaign catalog directory"))?;
        let (source_squad, ship_type) = original_fleet_source_squads(
            &catalog, &progress, root, side, &HashSet::from([fleet_ship_id]), false,
        )?.remove(&fleet_ship_id)
            .ok_or_else(|| invalid("FleetShip is not owned by an authored player squad"))?;
        // Do not mint an independent identity for a ship outside the
        // original playable scene. The same career ledger owns assignments
        // and names across menu, CLI and campaign restarts.
        catalog.register_authored_ship(
            &progress, output_root, side, fleet_ship_id, source_squad, ship_type,
        )?;
        let registered = catalog.load_progress(output_root)?;
        catalog.name_fleet_ship(&registered, output_root, side, fleet_ship_id, name)?;
    } else {
        catalog.name_fleet_ship(&progress, output_root, side, fleet_ship_id, name)?;
    }
    println!("{}", json!({
        "kind": "native_campaign_fleet_ship_named",
        "campaign_id": catalog.campaign_id,
        "side": side, "fleet_ship_id": fleet_ship_id, "name": name,
    }));
    Ok(())
}

/// Rename one persistent squad from its actual authored player contract.
/// This has no physical gameplay side effects; no separate scene compiler or
/// tactical roster is necessary. Validate every route, then append one
/// ordinary durable career receipt under the same exclusive writer lease.
fn run_name_saved_squad(
    catalog_path: &Path, output_root: &Path,
    side: i32, saved_id: i64, name: &str,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    if !matches!(side, 1 | 2) || saved_id <= 0 ||
        progress.is_retired_saved_squad(saved_id)
    {
        return Err(invalid("squad naming needs a current player SavedSquad").into());
    }
    let root = catalog_path.parent().ok_or_else(|| invalid("missing campaign root"))?;
    let mut checked = 0_usize;
    let created = progress.created_squads_for_side(side);
    for battle in &catalog.battles {
        if !battle.mission.as_ref().is_some_and(|mission| mission.player_side == side) {
            continue;
        }
        for configuration in battle.configurations() {
            let run_path = resolve(root, configuration).canonicalize()?;
            let mut scene = load_native_fleet_edit_scene(&run_path)?;
            scene.install_created_squads(side, &created)
                .map_err(|error| contextual("squad name source", error))?;
            if scene.source_squads.iter().filter(|squad|
                squad.side == side && squad.saved_squad_id == Some(saved_id) &&
                squad.player_permissions.user_controlled &&
                !squad.hivemind.as_ref()
                    .is_some_and(|source| source.hivemind_controlled)
            ).count() != 1 {
                return Err(invalid(
                    "named SavedSquad must have unique player ownership in every authored mission route",
                ).into());
            }
            checked += 1;
        }
    }
    if checked == 0 {
        return Err(invalid("squad naming requires a playable authored campaign Level").into());
    }
    catalog.name_saved_squad(&progress, output_root, side, saved_id, name)?;
    println!("{}", json!({
        "kind": "native_campaign_squad_named",
        "campaign_id": catalog.campaign_id,
        "side": side, "saved_squad_id": saved_id,
        "name": name, "validated_configs": checked,
    }));
    Ok(())
}

/// Create a SavedSquad from selected reserve hulls, or duplicate the
/// template's roster and layout by finding matching reserve hulls.
fn create_populated_campaign_squad(
    catalog_path: &Path, output_root: &Path, side: i32, template_id: i64,
    requested: Option<&[i64]>,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    if !matches!(side, 1 | 2) || template_id <= 0 ||
        progress.is_retired_saved_squad(template_id) {
        return Err(invalid("squad creation requires a live player SavedSquad template").into());
    }
    if requested.is_some_and(|ids| ids.is_empty() ||
        catalog.max_squad_ships.is_none_or(|cap| ids.len() > cap as usize))
    {
        return Err(invalid("select at least one ship and stay within the campaign squad capacity").into());
    }
    let started = Instant::now();
    let root = catalog_path.parent().ok_or_else(|| invalid("campaign root missing"))?;
    let mut highest = progress.highest_saved_squad_id()
        .max(catalog.reserved_saved_squad_id_ceiling());
    let mut representative = None;
    let mut fallback = None;
    let mut cache = CampaignFleetPreflightCache::default();
    for battle in &catalog.battles {
        let Some(mission) = battle.mission.as_ref().filter(|m| m.player_side == side)
            else { continue };
        let active = (battle.config_for(&progress), mission.persist_fleet_losses);
        fallback.get_or_insert(active);
        if !progress.completed(&mission.id) {
            representative.get_or_insert(active);
        }
        for config in battle.configurations() {
            let source = cache.route(resolve(root, config).canonicalize()?, side)?;
            highest = highest.max(source.highest_saved_squad_id);
        }
    }
    let (config, persist_losses) = representative.or(fallback)
        .ok_or_else(|| invalid("campaign has no player-owned source Level"))?;
    let template_route = cache.route(resolve(root, config).canonicalize()?, side)?;
    let archetypes = &template_route.scene;
    let assets = &template_route.assets;
    let new_id = highest.checked_add(1).filter(|&id| id < i64::MAX)
        .ok_or_else(|| invalid("SavedSquad IDs exhausted"))?;
    let created = NativeCreatedSquad {
        side, saved_squad_id: new_id, template_saved_squad_id: template_id,
    };
    let mut scene = archetypes.clone();
    let dead = progress.lost_player_fleet_ids(side)?;
    let original = progress.authored_roster_for_side(side);
    let purchases = progress.purchases_for_side(side);
    let empty = HashSet::new();
    let casualties = if persist_losses { &dead } else { &empty };
    let saved_tactics = progress.tactics_for_side(side);
    let original_deployed = original.iter().copied()
        .filter(|(id, _, _)| !casualties.contains(id)).collect::<Vec<_>>();
    let purchased_deployed = purchases.iter().copied()
        .filter(|ship| ship.saved_squad_id > 0 &&
            !casualties.contains(&ship.fleet_ship_id)).collect::<Vec<_>>();
    scene.install_created_squads(side, &progress.created_squads_for_side(side))
        .map_err(|e| contextual("original SavedSquad templates", e))?;
    scene.apply_saved_squad_tactics(side, &saved_tactics)
        .map_err(|e| contextual("original SavedSquad tactics", e))?;
    apply_casualty_refill_slots(&mut scene, progress.casualty_refills.iter());
    scene.apply_authored_fleet_roster(archetypes, side, &original_deployed, casualties, Some(assets))
        .map_err(|e| contextual("original FleetShip owners", e))?;
    scene.install_purchased_ships(archetypes, side, &purchased_deployed, casualties, Some(assets))
        .map_err(|e| contextual("purchased FleetShip owners", e))?;
    scene.omit_killed_fleet_ships(side, casualties)
        .map_err(|e| contextual("template fleet casualties", e))?;
    // Matching speed and formation are finalized from the physically
    // restored roster, after losses and purchased/deployed ship families.
    // Copy the same live Squad state that the next native battle will use,
    // not an unfinalized SavedSquad command-default snapshot.
    scene.finalize_campaign_squad_tactics(
        side, &saved_tactics, assets,
    ).map_err(|e| contextual("template effective command settings", e))?;
    let squad = scene.source_squads.iter().find(|squad|
        squad.saved_squad_id == Some(template_id) && squad.side == side &&
        squad.player_permissions.user_controlled
    ).ok_or_else(|| invalid("template is unavailable to the campaign player"))?;
    // One unassigned FleetShip can be claimed only once; stable original
    // FleetShip IDs select the same first-available candidate on every host.
    let mut reserve: Vec<(i64, u8, bool)> = purchases.iter()
        .filter(|ship| ship.saved_squad_id == 0 && !dead.contains(&ship.fleet_ship_id))
        .map(|ship| (ship.fleet_ship_id, ship.ship_type, true)).collect();
    let original_reserve = original.iter().filter_map(|&(id, _, current)|
        (current == 0 && !dead.contains(&id)).then_some(id)).collect::<Vec<_>>();
    let untyped = original_reserve.iter().copied()
        .filter(|&id| progress.known_fleet_ship_type(id).is_none()).collect::<HashSet<_>>();
    let source_types = original_fleet_source_squads(
        &catalog, &progress, root, side, &untyped, false,
    )?;
    for id in original_reserve {
        if let Some(kind) = progress.known_fleet_ship_type(id)
            .or_else(|| source_types.get(&id).map(|&(_, kind)| kind))
        {
            reserve.push((id, kind, false));
        }
    }
    reserve.sort_unstable_by_key(|&(id, _, _)| id);
    let (selected, placements) = if let Some(ids) = requested {
        let mut available = reserve.into_iter().map(|hull| (hull.0, hull)).collect::<HashMap<_, _>>();
        let selected = ids.iter().map(|id| available.remove(id)
            .ok_or_else(|| invalid("squad includes a duplicate, lost or unavailable reserve FleetShip")))
            .collect::<io::Result<Vec<_>>>()?;
        (selected, None)
    } else {
        let mut template_slots = Vec::new();
        for &member_id in &squad.members {
            if !scene.fleet.get(member_id)
                .is_some_and(|v| v.has_persistent_fleet_value) { continue; }
            let kind = scene.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.entity_id == member_id =>
                    Some(ship.ship_type),
                _ => None,
            }).ok_or_else(|| invalid("template has a missing physical FleetShip"))?;
            let offset = scene.authored_formation_offset(member_id)
                .ok_or_else(|| invalid("template FleetShip has no finalized formation slot"))?;
            template_slots.push((kind, offset));
        }
        let mut selected = Vec::with_capacity(template_slots.len());
        let mut placements = Vec::with_capacity(template_slots.len());
        for (kind, offset) in template_slots {
            let index = reserve.iter().position(|&(_, candidate, _)| candidate == kind)
                .ok_or_else(|| invalid(
                    "insufficient matching, live reserve FleetShips to duplicate squad",
                ))?;
            let hull = reserve.remove(index);
            placements.push(NativeSavedShipPlacement {
                fleet_ship_id: hull.0, offset: [offset.x, offset.y], absolute_slot: true,
            });
            selected.push(hull);
        }
        (selected, Some(placements))
    };
    let mut projected_purchases = purchases;
    let mut projected_authored = original;
    for &(id, _, bought) in &selected {
        if bought {
            projected_purchases.iter_mut()
                .find(|ship|ship.fleet_ship_id == id)
                .ok_or_else(||invalid("reserve purchase disappeared"))?
                .saved_squad_id = new_id;
        } else {
            projected_authored.iter_mut().find(|row|row.0 == id)
                .ok_or_else(||invalid("reserve authored FleetShip disappeared"))?
                .2 = new_id;
        }
    }
    // Unity duplicates the currently effective SavedSquad settings, not
    // just explicit user-edited tactics receipts. Source command defaults
    // matter when this template was never edited in the career menu.
    let translation = progress.tactics_for_squad(side, template_id)
        .and_then(|saved| saved.formation).map_or([0, 0], |formation| formation.translation);
    let copied_tactics = NativeSavedSquadTactics {
        side, saved_squad_id: new_id,
        shooting_strategy_id: squad.shooting.id,
        should_chase: Some(squad.should_chase),
        cease_fire: squad.cease_fire.unwrap_or(false),
        match_speed: Some(squad.matching_speed.is_some()),
        color_setting: Some(match squad.custom_color_rgb {
            Some(rgb) => NativeSquadColorSetting::Custom(rgb),
            None => NativeSquadColorSetting::Clear,
        }),
        formation: Some(NativeSavedSquadFormation {
            translation, seek_clear_deployment: true, exact_hull_clearance: true,
            ..NativeSavedSquadFormation::authored()
        }),
        placements,
    };
    let selected_ids = selected.iter().map(|hull| hull.0).collect::<Vec<_>>();
    preflight_native_fleet_edit_with_squads_and_tactics(
        &catalog, root, &progress, side, &projected_purchases, &projected_authored,
        CampaignFleetPreflight {
            target_saved_squad_id: new_id,
            new_squads: std::slice::from_ref(&created),
            new_tactics: std::slice::from_ref(&copied_tactics),
            required_roster: Some(CampaignRequiredSquadRoster {
                active_config: config, fleet_ship_ids: &selected_ids,
            }),
            cache: Some(&mut cache),
            ..Default::default()
        },
    )?;
    // Creation, matching reserve FleetShips and copied effective player
    // preferences publish together, after the complete native scene
    // preflight. A crash cannot leave a half-filled duplicate. Subsequent
    // squad edits replay in this same ordered career stream.
    let purchased_ids = selected.iter().filter_map(|&(id, _, bought)|
        bought.then_some(id)).collect::<Vec<_>>();
    let authored = selected.iter().filter_map(|&(id, kind, bought)|
        (!bought).then_some((id, kind))).collect::<Vec<_>>();
    let copied_slots = copied_tactics.placements.as_ref().map_or(0, Vec::len);
    let preflight_wall_seconds = started.elapsed().as_secs_f64();
    catalog.create_populated_saved_squad(
        &progress, output_root, created, &purchased_ids, &authored, copied_tactics,
    )?;
    println!("{}", json!({
        "kind": if requested.is_some() { "native_campaign_saved_squad_formed" }
            else { "native_campaign_saved_squad_duplicated" },
        "campaign_id": catalog.campaign_id, "side": side,
        "template_saved_squad_id": template_id, "saved_squad_id": new_id,
        "assigned_reserve_ships": selected.len(), "copied_formation_slots": copied_slots,
        "fleet_ship_ids": selected_ids,
        "preflight_wall_seconds": preflight_wall_seconds,
        "preflight_routes_loaded": cache.routes.len(),
        "preflight_route_reuses": cache.reuses,
        "cost_tsv": 0,
    }));
    Ok(())
}

fn run_create_saved_squad(
    catalog_path: &Path, output_root: &Path,
    side: i32, template_id: i64,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    if !matches!(side, 1 | 2) || template_id <= 0 {
        return Err(invalid("new squad requires a valid player side and saved template ID").into());
    }
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("missing native campaign root"))?;
    let mut highest_saved_id = progress.highest_saved_squad_id()
        .max(catalog.reserved_saved_squad_id_ceiling());
    let mut sources = Vec::new();
    // A new squad must be usable with the same authenticated player
    // settings on every authored mission variant, not just the first
    // currently unlocked battle. Stage squad ItemIds are per-Level.
    for entry in &catalog.battles {
        if !entry.mission.as_ref()
            .is_some_and(|mission| mission.player_side == side) {
            continue;
        }
        for config in entry.configurations() {
            let run_path = resolve(root, config).canonicalize()?;
            let source = load_native_fleet_edit_scene(&run_path)?;
            for squad in &source.source_squads {
                if let Some(id) = squad.saved_squad_id {
                    highest_saved_id = highest_saved_id.max(id);
                }
            }
            sources.push(source);
        }
    }
    if sources.is_empty() {
        return Err(invalid("new squad requires a native-authored player campaign").into());
    }
    let new_id = highest_saved_id.checked_add(1)
        .ok_or_else(|| invalid("persistent SavedSquad ID space exhausted"))?;
    let created = NativeCreatedSquad {
        side, saved_squad_id: new_id, template_saved_squad_id: template_id,
    };
    let mut projected = progress.created_squads_for_side(side);
    projected.push(created);
    for mut scene in sources {
        scene.install_created_squads(side, &projected)
            .map_err(|error| contextual("new native SavedSquad preflight", error))?;
    }
    let committed = catalog.create_saved_squad(
        &progress, output_root, side, template_id, new_id,
    )?;
    println!("{}", json!({
        "kind": "native_campaign_saved_squad_created",
        "campaign_id": catalog.campaign_id,
        "player_side": side,
        "saved_squad_id": committed.saved_squad_id,
        "template_saved_squad_id": committed.template_saved_squad_id,
        "ships_deployed": 0,
        "cost_tsv": 0,
    }));
    Ok(())
}

struct CampaignRefillVacancy {
    fleet_ship_id: i64,
    squad_id: i64,
    ship_type: u8,
    offset: Option<[f32; 2]>,
    inherit_placement: bool,
    position: Vec2,
}

impl CampaignRefillVacancy {
    fn replacement(&self, fleet_ship_id: i64) -> battle_catalog::CampaignCasualtyRefill {
        battle_catalog::CampaignCasualtyRefill {
            fleet_ship_id,
            casualty_fleet_ship_id: self.fleet_ship_id,
            destination_saved_squad_id: self.squad_id,
            formation_offset: self.offset,
            inherit_placement: self.inherit_placement,
            reposition_existing: false,
        }
    }

    fn shares_slot(&self, other: &Self) -> bool {
        self.fleet_ship_id == other.fleet_ship_id ||
            (self.position - other.position).length_squared() < 0.01
    }
}

#[derive(Default)]
struct CampaignRefillPlan<'a> {
    refills: Vec<battle_catalog::CampaignCasualtyRefill>,
    vacancies: Vec<CampaignRefillVacancy>,
    replacements: &'a [(i64, u8, Option<i64>)],
    automatic_destinations: HashSet<i64>,
}

impl CampaignRefillPlan<'_> {
    fn can_assign(&self, slot: &CampaignRefillVacancy, ship_type: u8, destination: Option<i64>)
        -> bool
    {
        slot.ship_type == ship_type && destination.map_or_else(
            || self.automatic_destinations.contains(&slot.squad_id),
            |id| id == slot.squad_id,
        )
    }
}

/// Automatic refills are contingent on the full fleet working on every route.
fn preflight_campaign_refills<T>(
    plan: &mut CampaignRefillPlan<'_>,
    reposition_existing: impl Fn(i64) -> bool,
    mut validate: impl FnMut(&[battle_catalog::CampaignCasualtyRefill]) -> Result<T, Box<dyn Error>>,
) -> Result<(T, Option<String>), Box<dyn Error>> {
    for refill in &mut plan.refills {
        refill.reposition_existing = reposition_existing(refill.fleet_ship_id);
    }
    let failure = match validate(&plan.refills) {
        Ok(value) => return Ok((value, None)),
        Err(error) if plan.refills.is_empty() => return Err(error),
        Err(error) => error,
    };

    // Keep the original edit viable and salvage the safe assignments.
    // Try contiguous batches before individual slots to keep the usual
    // one-invalid-slot case to a logarithmic number of route rebuilds.
    let mut validated = validate(&[]);
    let candidates = std::mem::take(&mut plan.refills);
    let mut accepted = Vec::with_capacity(candidates.len());
    let mut pending = Vec::new();
    if candidates.len() > 1 {
        let (first, rest) = candidates.split_at(candidates.len() / 2);
        pending.extend([rest, first]);
    }
    while let Some(group) = pending.pop() {
        let retained = accepted.len();
        accepted.extend_from_slice(group);
        match validate(&accepted) {
            Ok(value) => validated = Ok(value),
            Err(_) => {
                accepted.truncate(retained);
                if group.len() > 1 {
                    let (first, rest) = group.split_at(group.len() / 2);
                    pending.extend([rest, first]);
                }
            }
        }
    }
    // Reconsider every available hull in source order. A hull without
    // an initial assignment can now use a vacancy released by preflight.
    let initial_slots = candidates.iter().map(|refill|
        (refill.fleet_ship_id, refill.casualty_fleet_ship_id)).collect::<HashMap<_, _>>();
    let accepted_slots = accepted.iter().map(|refill|
        (refill.casualty_fleet_ship_id, refill.destination_saved_squad_id)).collect::<HashSet<_>>();
    let mut used_hulls = accepted.iter().map(|refill| refill.fleet_ship_id).collect::<HashSet<_>>();
    let mut occupied = plan.vacancies.iter().filter(|slot|
        accepted_slots.contains(&(slot.fleet_ship_id, slot.squad_id))).collect::<Vec<_>>();
    for &(fleet_ship_id, ship_type, destination) in plan.replacements {
        if used_hulls.contains(&fleet_ship_id) { continue; }
        let initial_slot = initial_slots.get(&fleet_ship_id).copied();
        for slot in &plan.vacancies {
            if initial_slot == Some(slot.fleet_ship_id) ||
                !plan.can_assign(slot, ship_type, destination) ||
                occupied.iter().any(|other| slot.shares_slot(other))
            {
                continue;
            }
            let mut refill = slot.replacement(fleet_ship_id);
            refill.reposition_existing = reposition_existing(fleet_ship_id);
            accepted.push(refill);
            match validate(&accepted) {
                Ok(value) => {
                    validated = Ok(value);
                    occupied.push(slot);
                    used_hulls.insert(fleet_ship_id);
                    break;
                }
                Err(_) => { accepted.pop(); }
            }
        }
    }
    plan.refills = accepted;
    validated.map(|value| (value, Some(failure.to_string())))
}

fn campaign_refill_reference<'a>(
    catalog: &'a battle_catalog::BattleCatalog, progress: &battle_catalog::CampaignProgress<'_>,
    side: i32,
) -> Option<&'a battle_catalog::BattleEntry> {
    let mut playable = catalog.battles.iter().filter(|battle|
        battle.mission.as_ref().is_some_and(|mission|
            mission.player_side == side && mission.persist_fleet_losses && mission.unlocked(progress)));
    playable.clone().find(|battle| battle.mission.as_ref()
        .is_some_and(|mission| !progress.attempted(&mission.id))).or_else(|| playable.next_back())
}

fn require_campaign_refill_placements(
    scene: &NativePhysicalScene, refills: &[battle_catalog::CampaignCasualtyRefill],
) -> io::Result<()> {
    if let Some(refill) = refills.iter().find(|refill|
        !scene.campaign_casualty_refill_placed(
            refill.fleet_ship_id, refill.destination_saved_squad_id, refill.casualty_fleet_ship_id))
    {
        return Err(invalid(format!(
            "FleetShip {} cannot occupy casualty {} in SavedSquad {} on the active campaign route",
            refill.fleet_ship_id, refill.casualty_fleet_ship_id, refill.destination_saved_squad_id,
        )));
    }
    Ok(())
}

/// Find physically vacant slots in the upcoming route. A purchase is
/// bound to its ordered squad; releasing a hull may use any common squad.
fn plan_campaign_casualty_refills<'a>(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32, retiring: Option<i64>,
    replacements: &'a [(i64, u8, Option<i64>)], dead: &HashSet<i64>,
) -> Result<CampaignRefillPlan<'a>, Box<dyn Error>> {
    if replacements.is_empty() || dead.is_empty() { return Ok(CampaignRefillPlan::default()); }
    let classes = replacements.iter().map(|&(_, kind, _)| kind).collect::<HashSet<_>>();
    if !dead.iter().any(|&id| !progress.casualty_was_refilled(id) &&
        progress.known_fleet_ship_type(id).is_some_and(|kind| classes.contains(&kind)))
    {
        return Ok(CampaignRefillPlan::default());
    }
    let Some(battle) = campaign_refill_reference(catalog, progress, side)
        else { return Ok(CampaignRefillPlan::default()); };
    let (archetypes, _, assets) =
        load_native_fleet_edit_source(&resolve(root, battle.config_for(progress)))?;
    let mut scene = archetypes.clone();
    scene.install_created_squads(side, &progress.created_squads_for_side(side))
        .map_err(|error| contextual("casualty replacement SavedSquads", error))?;
    let authored = progress.authored_roster_for_side(side).into_iter()
        .filter(|(id, _, _)| !dead.contains(id)).collect::<Vec<_>>();
    let purchases = progress.purchases_for_side(side).into_iter()
        .filter(|ship| ship.saved_squad_id > 0 && !dead.contains(&ship.fleet_ship_id))
        .collect::<Vec<_>>();
    apply_casualty_refill_slots(&mut scene, progress.casualty_refills.iter());
    scene.apply_authored_fleet_roster(&archetypes, side, &authored, dead, Some(&assets))
        .map_err(|error| contextual("casualty replacement authored fleet", error))?;
    scene.install_purchased_ships(&archetypes, side, &purchases, dead, Some(&assets))
        .map_err(|error| contextual("casualty replacement acquired fleet", error))?;
    let hulls = scene.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect::<HashMap<_, _>>();
    // A purchased replacement can already occupy an authored casualty's
    // starting position. Keep that physical slot out of the refill queue.
    let occupied = hulls.values().filter(|ship| {
        !ship.vitals.is_dead() && ship.fleet_ship_id.is_none_or(|id| !dead.contains(&id))
    }).map(|ship| ship.motion.position).collect::<Vec<_>>();
    let mut occupied = occupied;
    occupied.sort_unstable_by(|left, right| left.x.total_cmp(&right.x));
    let mut recorded = progress.recorded_casualty_slots(side).collect::<Vec<_>>();
    recorded.sort_unstable_by_key(|&(id, _, slot)| (slot.saved_squad_id, id));
    let mut slots = Vec::new();
    for (index, squad) in scene.source_squads.iter().enumerate() {
        let Some(destination) = squad.saved_squad_id.filter(|id|
            Some(*id) != retiring && !progress.is_retired_saved_squad(*id))
            else { continue };
        if squad.side != side || !squad.player_permissions.user_controlled ||
            !replacements.iter().any(|(_, _, squad)| squad.is_none_or(|id| id == destination))
        { continue; }
        let mut authored_casualties = HashSet::new();
        for member in &squad.members {
            let Some(ship) = hulls.get(member) else { continue };
            let Some(id) = ship.fleet_ship_id else { continue };
            if dead.contains(&id) && !progress.casualty_was_refilled(id) &&
                progress.casualty_current_squad(id).is_none_or(|owner| owner == destination) &&
                progress.known_fleet_ship_type(id) == Some(ship.ship_type) &&
                scene.fleet.get(*member).is_some_and(|hull| hull.has_persistent_fleet_value)
            {
                authored_casualties.insert(id);
                slots.push(CampaignRefillVacancy {
                    fleet_ship_id: id, squad_id: destination, ship_type: ship.ship_type,
                    offset: None, inherit_placement: true, position: ship.motion.position,
                });
            }
        }
        let recorded_start = recorded.partition_point(|(_, _, slot)|
            slot.saved_squad_id < destination);
        let recorded_end = recorded.partition_point(|(_, _, slot)|
            slot.saved_squad_id <= destination);
        let mut recorded_for_squad = recorded[recorded_start..recorded_end].iter()
            .filter(|(id, _, _)| !authored_casualties.contains(id))
            .peekable();
        if recorded_for_squad.peek().is_some() {
            let (anchor, anchor_offset) = scene.campaign_squad_anchor(&archetypes, index, side)
                .map_err(|error| contextual("recorded casualty SavedSquad anchor", error))?;
            for &(id, ship_type, slot) in recorded_for_squad {
                let position = anchor + (vec2(slot.offset) - anchor_offset);
                slots.push(CampaignRefillVacancy {
                    fleet_ship_id: id, squad_id: destination, ship_type,
                    offset: Some(slot.offset), position,
                    // Unity stores the absolute slot, including any saved nudge.
                    inherit_placement: !progress.casualty_slot_is_imported(id),
                });
            }
        }
    }
    slots.retain(|slot| {
        let low_x = slot.position.x - 0.101;
        let high_x = slot.position.x + 0.101;
        let start = occupied.partition_point(|position| position.x < low_x);
        !occupied[start..].iter()
            .take_while(|position| position.x <= high_x)
            .any(|position| (*position - slot.position).length_squared() < 0.01)
    });
    if slots.is_empty() { return Ok(CampaignRefillPlan::default()); }
    let automatic_destinations = if replacements.iter().any(|&(_, _, squad)| squad.is_none()) {
        authored_menu_fleet(catalog, root, progress).destinations.into_iter()
            .filter_map(|(owner, id)| (owner == side).then_some(id)).collect()
    } else { HashSet::new() };
    let mut plan = CampaignRefillPlan {
        refills: Vec::new(), vacancies: slots, replacements, automatic_destinations,
    };
    let mut available = plan.vacancies.iter().collect::<Vec<_>>();
    let mut refills = Vec::new();
    for &(fleet_ship_id, kind, destination) in replacements {
        if let Some(slot) = available.iter().copied()
            .find(|slot| plan.can_assign(slot, kind, destination))
        {
            available.retain(|other| !slot.shares_slot(other));
            refills.push(slot.replacement(fleet_ship_id));
        }
    }
    plan.refills = refills;
    Ok(plan)
}

/// Unity fulfils outstanding vacancies after settling a campaign battle.
/// The terminal outcome is already durable. A failed refill can be retried
/// at the next launch without replaying that battle or duplicating any hull.
fn refill_reserve_after_battle(
    catalog: &battle_catalog::BattleCatalog, root: &Path, output_root: &Path,
    mission: &battle_catalog::Mission, run: &Path,
) {
    if !mission.persist_fleet_losses { return; }
    let refill = || -> Result<(), Box<dyn Error>> {
        let summary: Value = serde_json::from_reader(fs::File::open(run.join("rollout-summary.json"))?)?;
        if summary["kind"] == "run_final" && summary["user_closed"] == false &&
            summary["failed_window"].is_null() && summary["cleanup_errors"] == json!([]) &&
            summary["campaign_outcome"]["mission_id"] == mission.id.as_str()
        {
            let progress = catalog.load_progress(output_root)?;
            refill_campaign_from_reserve(catalog, root, output_root, &progress, mission.player_side)?;
        }
        Ok(())
    };
    if let Err(error) = refill() {
        eprintln!("Could not refill campaign vacancies after the completed battle: {error}");
    }
}

fn campaign_reserve_candidates(
    progress: &battle_catalog::CampaignProgress<'_>, purchases: &[NativePurchasedShip],
    authored: &[(i64, i64, i64)], dead: &HashSet<i64>,
) -> Vec<(i64, u8, Option<i64>)> {
    let mut candidates = purchases.iter().filter(|ship| ship.saved_squad_id == 0)
        .map(|ship| (ship.fleet_ship_id, ship.ship_type, None))
        .chain(authored.iter().filter(|&&(_, _, squad)| squad == 0).filter_map(|&(id, _, _)|
            progress.known_fleet_ship_type(id).map(|kind| (id, kind, None))))
        .filter(|(id, _, _)| !dead.contains(id)).collect::<Vec<_>>();
    candidates.sort_unstable_by_key(|&(id, _, _)| id);
    candidates
}

fn project_campaign_refill_destinations(
    purchases: &mut [NativePurchasedShip], authored: &mut [(i64, i64, i64)],
    refills: &[battle_catalog::CampaignCasualtyRefill],
) {
    if refills.is_empty() { return; }
    let destinations = refills.iter().map(|refill|
        (refill.fleet_ship_id, refill.destination_saved_squad_id)).collect::<HashMap<_, _>>();
    for ship in purchases {
        if let Some(&destination) = destinations.get(&ship.fleet_ship_id) {
            ship.saved_squad_id = destination;
        }
    }
    for (id, _, squad) in authored {
        if let Some(&destination) = destinations.get(id) {
            *squad = destination;
        }
    }
}

fn refill_campaign_from_reserve(
    catalog: &battle_catalog::BattleCatalog, root: &Path, output: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
) -> Result<bool, Box<dyn Error>> {
    let started = Instant::now();
    let refills = plan_campaign_reserve_refills(catalog, root, progress, side)?;
    if refills.is_empty() { return Ok(false); }
    let count = refills.len();
    catalog.refill_from_reserve(progress, output, side, refills)?;
    println!("{}", json!({
        "kind": "native_campaign_reserve_refilled",
        "campaign_id": catalog.campaign_id, "player_side": side,
        "casualty_slots_refilled": count, "wall_seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(true)
}

fn plan_campaign_reserve_refills(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
) -> Result<Vec<battle_catalog::CampaignCasualtyRefill>, Box<dyn Error>> {
    let purchases = progress.purchases_for_side(side);
    let authored = progress.authored_roster_for_side(side);
    if !purchases.iter().any(|ship| ship.saved_squad_id == 0) &&
        !authored.iter().any(|&(_, _, squad)| squad == 0)
    {
        return Ok(Vec::new());
    }
    let started = Instant::now();
    let dead = progress.lost_player_fleet_ids(side)?;
    let replacements = campaign_reserve_candidates(progress, &purchases, &authored, &dead);
    let mut refill_plan = plan_campaign_casualty_refills(
        catalog, root, progress, side, None, &replacements, &dead,
    )?;
    if refill_plan.refills.is_empty() { return Ok(Vec::new()); }
    let planned = refill_plan.refills.len();
    let mut cache = (!refill_plan.refills.is_empty()).then(CampaignFleetPreflightCache::default);
    let validate = |refills: &[battle_catalog::CampaignCasualtyRefill]| {
        // No reserve assignments means no edit. The fleet may be
        // undeployable until one valid replacement is found.
        if refills.is_empty() { return Ok(0); }
        let mut purchases = purchases.clone();
        let mut authored = authored.clone();
        project_campaign_refill_destinations(&mut purchases, &mut authored, refills);
        preflight_native_fleet_edit_with_squads_and_tactics(
            catalog, root, progress, side, &purchases, &authored,
            CampaignFleetPreflight { new_refills: refills, cache: cache.as_mut(), ..Default::default() },
        )
    };
    let (_, fallback) = preflight_campaign_refills(
        &mut refill_plan, |id| progress.authored_current_squad(id) == Some(0), validate,
    )?;
    let refills = refill_plan.refills;
    println!("{}", json!({
        "kind": "native_campaign_reserve_refill_plan",
        "campaign_id": catalog.campaign_id, "player_side": side,
        "casualty_slots_validated": refills.len(), "casualty_slots_skipped": planned.saturating_sub(refills.len()),
        "preflight_route_reuses": cache.as_ref().map_or(0, |cache| cache.reuses),
        "casualty_refill_fallback": fallback, "wall_seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(refills)
}

fn run_retire_saved_squad(
    catalog_path: &Path, output_root: &Path, side: i32, saved_squad_id: i64,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    if !progress.can_retire_saved_squad(side, saved_squad_id) ||
        catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
            .any(|mission|
                mission.victory_squads.iter()
                    .any(|grant| grant.template_saved_squad_id == saved_squad_id) ||
                mission.victory_grants.iter()
                    .any(|grant| grant.saved_squad_id == saved_squad_id))
    {
        return Err(invalid("SavedSquad cannot be deleted while needed by a template or campaign reward").into());
    }
    let remaining = progress.created_squads_for_side(side).into_iter()
        .filter(|squad| squad.saved_squad_id != saved_squad_id)
        .collect::<Vec<_>>();
    let tactics = progress.tactics_for_side(side).into_iter()
        .filter(|row| row.saved_squad_id != saved_squad_id)
        .collect::<Vec<_>>();
    // Purchased and earned persistent hulls have the same transfer owner.
    // Never remove the physical hull, its lifelong FleetShip identity, or
    // its historical career record when its saved squad is deleted.
    let mut purchases = progress.purchases_for_side(side);
    let mut purchased_to_reserve = Vec::new();
    for ship in &mut purchases {
        if ship.saved_squad_id == saved_squad_id {
            purchased_to_reserve.push(ship.fleet_ship_id);
            ship.saved_squad_id = 0;
        }
    }
    let mut authored = progress.authored_roster_for_side(side);
    let mut authored_to_reserve = Vec::new();
    for (fleet_id, _, current) in &mut authored {
        if *current == saved_squad_id {
            authored_to_reserve.push(*fleet_id);
            *current = 0;
        }
    }
    let dead = progress.lost_player_fleet_ids(side)?;
    let no_casualties = HashSet::new();
    let root = catalog_path.parent().ok_or_else(||
        invalid("missing campaign catalog directory"))?;
    let preflight_started = Instant::now();
    let mut replacements = purchased_to_reserve.iter().chain(&authored_to_reserve)
        .filter(|id| !dead.contains(*id)).filter_map(|&id|
            progress.known_fleet_ship_type(id).map(|kind| (id, kind, None)))
        .collect::<Vec<_>>();
    replacements.sort_unstable_by_key(|&(id, _, _)| id);
    let mut refill_plan = plan_campaign_casualty_refills(
        &catalog, root, &progress, side, Some(saved_squad_id), &replacements, &dead,
    )?;
    let reference = campaign_refill_reference(&catalog, &progress, side);
    let mut cache = (!refill_plan.refills.is_empty()).then(CampaignFleetPreflightCache::default);
    let validate = |refills: &[battle_catalog::CampaignCasualtyRefill]| {
        let mut purchases = purchases.clone();
        let mut authored = authored.clone();
        let mut tactics = tactics.clone();
        battle_catalog::inherit_refill_placements(side, &mut tactics, refills);
        project_campaign_refill_destinations(&mut purchases, &mut authored, refills);
        let mut checked = 0_usize;
        for battle in &catalog.battles {
            let Some(mission) = battle.mission.as_ref().filter(|mission|
                mission.player_side == side) else { continue };
            let casualties = if mission.persist_fleet_losses {
                &dead
            } else { &no_casualties };
            let deployed = purchases.iter().copied().filter(|ship|
                ship.saved_squad_id > 0 &&
                    (!mission.persist_fleet_losses || !dead.contains(&ship.fleet_ship_id))
            ).collect::<Vec<_>>();
            let surviving_authored = authored.iter().copied().filter(|(id, _, _)|
                !mission.persist_fleet_losses || !dead.contains(id)
            ).collect::<Vec<_>>();
            for config in battle.configurations() {
                let path = resolve(root, config).canonicalize()?;
                let uncached;
                let route = if let Some(cache) = &mut cache {
                    cache.route(path, side)?
                } else {
                    uncached = CampaignFleetRouteSource::load(&path, side)?;
                    &uncached
                };
                let original = &route.scene;
                let assets = &route.assets;
                let mut scene = original.clone();
                // Match campaign game construction exactly, including purchased
                // Carrier dependents and durable original-squad reassignment.
                // The retiring squad is absent before any fleet installation.
                scene.install_created_squads(side, &remaining)
                    .map_err(|error| contextual("remaining SavedSquad templates", error))?;
                scene.apply_saved_squad_tactics(side, &tactics)
                    .map_err(|error| contextual("remaining SavedSquad tactics", error))?;
                apply_casualty_refill_slots(&mut scene, progress.casualty_refills.iter().chain(refills));
                scene.apply_authored_fleet_roster(
                    original, side, &surviving_authored, casualties, Some(assets),
                ).map_err(|error| contextual("retired squad original roster", error))?;
                scene.install_purchased_ships(
                    original, side, &deployed, casualties, Some(assets),
                ).map_err(|error| contextual("retired squad purchased fleet", error))?;
                if !refills.is_empty() && reference.is_some_and(|entry|
                    std::ptr::eq(entry, battle) && config == battle.config_for(&progress))
                {
                    require_campaign_refill_placements(&scene, refills)?;
                }
                scene.omit_killed_fleet_ships(side, casualties)
                    .map_err(|error| contextual("retired squad saved casualties", error))?;
                // Imported squads can also be authored in this route. Their
                // durable reserve moves must vacate every surviving FleetShip
                // before the career can retire the squad.
                if scene.source_squads.iter().any(|squad|
                    squad.side == side && squad.saved_squad_id == Some(saved_squad_id) &&
                    squad.members.iter().any(|id|
                        scene.fleet.get(*id).is_some_and(|hull| hull.has_persistent_fleet_value) &&
                        scene.entities.iter().any(|entity|
                            matches!(entity, NativeAuthoredEntity::Ship(ship)
                                if ship.entity_id == *id && !ship.vitals.is_dead())))
                ) {
                    return Err(invalid("the SavedSquad still has living authored FleetShips on a campaign route").into());
                }
                scene.validate_campaign_deployment(side)
                    .map_err(|error| contextual("retired squad final deployment", error))?;
                if let Some(cap) = catalog.max_squad_ships {
                    for squad in &scene.source_squads {
                        if squad.side == side && squad.saved_squad_id.is_some_and(|id|
                            refills.iter().any(|refill| refill.destination_saved_squad_id == id)) &&
                            squad.members.iter().filter(|id| scene.fleet.get(**id)
                                .is_some_and(|hull| hull.has_persistent_fleet_value)).count() > cap as usize
                        {
                            return Err(invalid("a casualty replacement would exceed the destination SavedSquad capacity").into());
                        }
                    }
                }
                scene.finalize_campaign_squad_tactics(side, &tactics, assets)
                    .map_err(|error| contextual("retired squad matching speed", error))?;
                scene.validate_campaign_casualty_refill_terrain(assets, refills.iter().map(|refill|
                    (refill.fleet_ship_id, refill.destination_saved_squad_id, refill.casualty_fleet_ship_id)))
                    .map_err(|error| contextual("retired squad casualty replacement terrain", error))?;
                checked += 1;
            }
        }
        if checked == 0 {
            return Err(invalid("no authored campaign Level can own the deleted SavedSquad").into());
        }

        Ok::<_, Box<dyn Error>>(checked)
    };
    // The automatic reassignment must work on older and alternate
    // routes too. If it fails, validate the reserve roster on its own.
    let (checked, skipped_refills) = preflight_campaign_refills(
        &mut refill_plan, |id| progress.authored_current_squad(id).is_some(), validate,
    )?;
    let refills = refill_plan.refills;

    let preflight_wall_seconds = preflight_started.elapsed().as_secs_f64();
    // Commit the fully preflighted reserve roster and retirement as one
    // immutable receipt. A crash before publication leaves the original
    // squad and every FleetShip untouched; no partial deletion is visible.
    catalog.retire_saved_squad_with_reserve(
        &progress, output_root, side, saved_squad_id,
        &purchased_to_reserve, &authored_to_reserve, &refills,
    )?;
    println!("{}", json!({
        "kind": "native_campaign_saved_squad_deleted",
        "campaign_id": catalog.campaign_id,
        "player_side": side,
        "saved_squad_id": saved_squad_id,
        "validated_configs": checked,
        "preflight_wall_seconds": preflight_wall_seconds,
        "preflight_route_reuses": cache.as_ref().map_or(0, |cache| cache.reuses),
        "ships_moved_to_reserve": purchased_to_reserve.len() + authored_to_reserve.len() - refills.len(),
        "casualty_slots_refilled": refills.len(),
        "casualty_refill_fallback": skipped_refills,
        "cost_tsv": 0,
    }));
    Ok(())
}

/// Accept all user RGB colors (rather than constraining persisted fleets to
/// a renderer/UI preset). `inherit` restores each mission's source color;
/// `clear` explicitly disables sprite recoloring.
fn parse_squad_color_setting(value: &str) -> io::Result<NativeSquadColorSetting> {
    match value {
        "inherit" => return Ok(NativeSquadColorSetting::Inherit),
        "clear" => return Ok(NativeSquadColorSetting::Clear),
        _ => (),
    }
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("squad color must be inherit, clear or six hexadecimal RGB digits"));
    }
    let channels = [0, 2, 4].map(|start|
        u8::from_str_radix(&hex[start..start + 2], 16)
            .expect("prevalidated hexadecimal RGB value")
    );
    Ok(NativeSquadColorSetting::Custom(channels))
}

/// The same source formation can be selected from the native UI or
/// from a headless/Windows CLI without depending on Unity settings.
fn parse_squad_formation_setting(value: &str) -> io::Result<NativeSavedSquadFormation> {
    use NativeSquadFormationKind as Kind;
    // Legacy kind[:width] remains valid; the two optional additions
    // specify clockwise rotation (degrees) and horizontal reflection.
    let mut parts = value.split(':');
    let name = parts.next().expect("split yields at least one component");
    let width = parts.next();
    let rotation = parts.next();
    let mirror = parts.next();
    let dx = parts.next();
    let dy = parts.next();
    if parts.next().is_some() || dx.is_some() != dy.is_some() {
        return Err(invalid("formation syntax is kind[:width[:0|90|180|270[:mirror|normal[:dx:dy]]]]"));
    }
    let kind = match name {
        "source" => Kind::Authored,
        "line" => Kind::Line,
        "box" => Kind::Box,
        "rectangle" => Kind::Rectangle,
        "pyramid" => Kind::Pyramid,
        "hollow-pyramid" => Kind::HollowPyramid,
        _ => return Err(invalid("unknown native saved squad formation")),
    };
    let max_width = width.map(|width| width.parse::<u8>())
        .transpose().map_err(|_| invalid("formation width must be 1..32"))?
        .unwrap_or(5);
    let clockwise_quarters = match rotation.unwrap_or("0") {
        "0" => 0, "90" => 1, "180" => 2, "270" => 3,
        _ => return Err(invalid("formation rotation must be 0, 90, 180 or 270")),
    };
    let mirrored = match mirror.unwrap_or("normal") {
        "normal" => false, "mirror" => true,
        _ => return Err(invalid("formation reflection must be mirror or normal")),
    };
    let translation = match (dx, dy) {
        (Some(dx), Some(dy)) => [
            dx.parse::<i16>().map_err(|_| invalid("formation dx must be an integer"))?,
            dy.parse::<i16>().map_err(|_| invalid("formation dy must be an integer"))?,
        ],
        _ => [0, 0],
    };
    let formation = NativeSavedSquadFormation {
        kind, max_width, clockwise_quarters, mirrored, translation,
        seek_clear_deployment: false, exact_hull_clearance: false,
    };
    if !formation.is_valid() {
        return Err(invalid("formation width must be 1..32"));
    }
    Ok(formation)
}

fn run_set_saved_squad_tactics(
    catalog_path: &Path, output_root: &Path, entry: NativeSavedSquadTactics,
    replace_placements: bool,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
    ensure_no_interrupted_campaign_edit(&catalog, output_root)?;
    let progress = catalog.load_progress(output_root)?;
    let mut entry = entry;
    // Missing fields on older callers preserve the previous saved values.
    let prior = progress.tactics_for_squad(entry.side, entry.saved_squad_id);
    if entry.match_speed.is_none() {
        entry.match_speed = prior.as_ref().and_then(|saved| saved.match_speed);
    }
    if entry.color_setting.is_none() {
        entry.color_setting = prior.as_ref().and_then(|saved| saved.color_setting);
    }
    let prior_formation = prior.as_ref().and_then(|saved| saved.formation);
    if entry.formation.is_none() { entry.formation = prior_formation; }
    if let Some(formation) = &mut entry.formation {
        formation.exact_hull_clearance = prior_formation.is_some_and(|prior| prior.exact_hull_clearance);
    }
    if entry.formation.is_some_and(|form| !form.is_valid()) || !entry.placements_valid() {
        return Err(invalid("invalid saved squad formation or FleetShip placements").into());
    }
    let prior_placements = prior.as_ref().and_then(|saved| saved.placements.as_deref()).unwrap_or(&[]);
    let merged = match entry.placements.take() {
        None => prior_placements.to_vec(),
        Some(incoming) if replace_placements || incoming.is_empty() => incoming,
        Some(incoming) => {
            let mut all = prior_placements.to_vec();
            for placement in incoming {
                if let Some(existing) = all.iter_mut()
                    .find(|old| old.fleet_ship_id == placement.fleet_ship_id) {
                    *existing = placement;
                } else {
                    all.push(placement);
                }
            }
            all.sort_unstable_by_key(|p| p.fleet_ship_id);
            all
        }
    };
    // Unchanged offsets can remain dormant after losses or transfers.
    // Both GUI and CLI must prove ownership for any newly edited position.
    let requested_ids = merged.iter().filter(|place| !prior_placements.contains(place))
        .map(|place| place.fleet_ship_id).collect::<HashSet<_>>();
    let geometry_changed = entry.formation.unwrap_or_else(NativeSavedSquadFormation::authored) !=
        prior_formation.unwrap_or_else(NativeSavedSquadFormation::authored) ||
        merged.as_slice() != prior_placements;
    if geometry_changed {
        entry.formation.get_or_insert_with(NativeSavedSquadFormation::authored).exact_hull_clearance = true;
    }
    entry.placements = Some(merged);
    if !entry.placements_valid() {
        return Err(invalid("invalid merged FleetShip placements").into());
    }
    let mut matched_requested_ids = HashSet::new();
    let root = catalog_path.parent().ok_or_else(|| invalid("missing campaign directory"))?;
    // Qualify the entire authored campaign, including its alternate
    // victory route and newly created vacant squads, before publishing.
    let previous_tactics = progress.tactics_for_side(entry.side);
    let mut effective = previous_tactics.clone();
    effective.retain(|tactic| tactic.saved_squad_id != entry.saved_squad_id);
    effective.push(entry.clone());
    let mut checked = 0usize;
    let mut terrain_checked = 0usize;
    let created = progress.created_squads_for_side(entry.side);
    let purchases = progress.purchases_for_side(entry.side);
    let authored = progress.authored_roster_for_side(entry.side);
    let needs_losses = !requested_ids.is_empty() || catalog.battles.iter().any(|battle|
        battle.mission.as_ref().is_some_and(|mission|
            mission.player_side == entry.side && mission.persist_fleet_losses));
    let dead = if needs_losses { progress.lost_player_fleet_ids(entry.side)? } else { HashSet::new() };
    if requested_ids.iter().any(|id| dead.contains(id)) {
        return Err(invalid("cannot place a permanently lost FleetShip").into());
    }
    let empty = HashSet::new();
    for battle in &catalog.battles {
        let Some(mission) = battle.mission.as_ref().filter(|mission|
            mission.player_side == entry.side) else { continue };
        let lost = if mission.persist_fleet_losses { &dead } else { &empty };
        let deployed = purchases.iter().copied()
            .filter(|ship| !lost.contains(&ship.fleet_ship_id) &&
                ship.saved_squad_id > 0).collect::<Vec<_>>();
        let surviving_authored = authored.iter().copied()
            .filter(|(id, _, _)| !lost.contains(id)).collect::<Vec<_>>();
        for config in battle.configurations() {
            let scene_path = resolve(root, config).canonicalize()?;
            let (source_archetypes, mut level, assets) = load_native_fleet_edit_source(&scene_path)?;
            let mut scene = source_archetypes.clone();
            // Use the exact order of run_battle: a changed SavedSquad
            // preference must be valid for the final route-specific fleet,
            // including transferred hulls, purchases and prior casualties.
            scene.install_created_squads(entry.side, &created)
                .map_err(|error| contextual("tactics created squad preflight", error))?;
            scene.apply_saved_squad_tactics(entry.side, &effective)
                .map_err(|error| contextual("tactics native scene preflight", error))?;
            apply_casualty_refill_slots(&mut scene, progress.casualty_refills.iter());
            scene.apply_authored_fleet_roster(
                &source_archetypes, entry.side, &surviving_authored, lost, Some(&assets),
            )
                .map_err(|error| contextual("tactics authored fleet preflight", error))?;
            scene.install_purchased_ships(&source_archetypes, entry.side, &deployed, lost, Some(&assets))
                .map_err(|error| contextual("tactics purchased fleet preflight", error))?;
            scene.omit_killed_fleet_ships(entry.side, lost)
                .map_err(|error| contextual("tactics saved casualties preflight", error))?;
            scene.validate_campaign_deployment(entry.side)
                .map_err(|error| contextual("tactics final campaign deployment", error))?;
            let previous = geometry_changed.then(|| {
                let mut previous = scene.clone();
                // A legacy formation can be invalid with a changed roster.
                // Its unsaved source poses still provide the comparison for
                // an edit that repairs it.
                let _ = previous.apply_campaign_formations(entry.side, &previous_tactics, &assets);
                previous
            });
            scene.finalize_campaign_squad_tactics(entry.side, &effective, &assets)
                .map_err(|error| contextual("tactics matching-speed preflight", error))?;
            if let Some(previous) = &previous {
                scene.validate_campaign_formation_terrain(previous, &assets)
                    .map_err(|error| match error {
                        bees_host::unity_scene_snapshot::NativeSnapshotError::CampaignTerrainOverlap { ship_id, .. } => {
                            let fleet_id = scene.entities.iter().find_map(|entity| match entity {
                                NativeAuthoredEntity::Ship(ship) if ship.entity_id == ship_id => ship.fleet_ship_id,
                                _ => None,
                            });
                            let hull = fleet_id.map_or_else(|| format!("Ship #{ship_id}"),
                                |id| format!("FleetShip #{id}"));
                            invalid(format!("{hull} overlaps terrain on {}", config.display()))
                        }
                        other => contextual(&format!("formation terrain on {}", config.display()), other),
                    })?;
                terrain_checked += 1;
            }
            if !requested_ids.is_empty() {
                if let Some(squad) = scene.source_squads.iter().find(|squad|
                    squad.side == entry.side &&
                    squad.saved_squad_id == Some(entry.saved_squad_id) &&
                    squad.player_permissions.user_controlled) {
                    let members = squad.members.iter().copied().collect::<HashSet<_>>();
                    for entity in &scene.entities {
                        if let NativeAuthoredEntity::Ship(ship) = entity {
                            if members.contains(&ship.entity_id) && !ship.vitals.is_dead() &&
                                scene.fleet.get(ship.entity_id).is_some_and(|hull| hull.has_persistent_fleet_value)
                            {
                                if let Some(id) = ship.fleet_ship_id {
                                    if requested_ids.contains(&id) {
                                        matched_requested_ids.insert(id);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            reconcile_campaign_carrier_deployment(
                &mut level, &source_archetypes, &scene, entry.side,
            )?;
            checked += 1;
        }
    }
    if checked == 0 {
        return Err(invalid("saved tactics require at least one authored player mission").into());
    }
    if matched_requested_ids.len() != requested_ids.len() {
        return Err(invalid("FleetShip placement is not owned by the selected SavedSquad in any playable mission").into());
    }
    let result = json!({
        "kind": "native_campaign_saved_squad_tactics_updated",
        "campaign_id": catalog.campaign_id,
        "side": entry.side,
        "saved_squad_id": entry.saved_squad_id,
        "shooting_strategy_id": entry.shooting_strategy_id,
        "shooting_strategy": bees_hivemind::protocol::SHOOTING_STRATEGIES[
            usize::from(entry.shooting_strategy_id - 1)
        ],
        "should_chase": entry.should_chase,
        "cease_fire": entry.cease_fire,
        "match_speed": entry.match_speed,
        "color_setting": entry.color_setting,
        "formation": entry.formation,
        "placements": entry.placements,
        "validated_configs": checked,
        "terrain_validated_configs": terrain_checked,
    });
    catalog.set_saved_squad_tactics(&progress, output_root, entry)?;
    println!("{result}");
    Ok(())
}

fn run_all_campaign_missions(
    catalog_path: &Path, output_root: &Path,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    if catalog.campaign_id.is_none() {
        return Err(invalid("campaign batch requires a campaign catalog").into());
    }
    let root = catalog_path.parent().ok_or_else(|| invalid("missing catalog directory"))?;
    fs::create_dir_all(output_root)?;
    let started = Instant::now();
    let mut number = 0_u64;
    let mut played = 0_u64;
    let mut world_steps = 0_u64;
    let mut episode_count = 0_u64;
    let mut completed = Vec::new();
    let mut skipped_outcome_branches = Vec::new();
    // The original catalog defines mission order, dependencies and route
    // selection. Keep that one source of truth; never simulate or advance
    // a campaign through an alternate training-only state machine.
    for entry in &catalog.battles {
        let Some(mission) = &entry.mission else { continue };
        let progress = catalog.load_progress(output_root)?;
        if progress.completed(&mission.id) { continue; }
        if !mission.unlocked(&progress) {
            // Mutually exclusive source campaign paths are not failed
            // missions. Skip a branch whose explicit outcome gate did not
            // occur, but retain the old error for an incomplete mandatory
            // predecessor in a linear campaign.
            if mission.has_outcome_alternatives() &&
                mission.requires.iter().all(|id| progress.completed(id)) {
                skipped_outcome_branches.push(mission.id.as_str());
                continue;
            }
            return Err(invalid(format!(
                "campaign batch cannot unlock mission {}: an earlier prerequisite is incomplete",
                mission.id,
            )).into());
        }
        let run = launch_catalog_battle(
            &catalog, entry, root, output_root, &mut number, CatalogBattleMode::Headless, None,
        )?.ok_or_else(|| invalid("headless campaign deployment was cancelled"))?;
        let summary: Value = serde_json::from_slice(
            &fs::read(run.join("rollout-summary.json"))?,
        )?;
        let steps = summary["throughput"]["successful_world_steps"].as_u64()
            .ok_or_else(|| invalid("completed campaign has no measured world steps"))?;
        let episodes = summary["completed_episodes"].as_u64()
            .ok_or_else(|| invalid("completed campaign has no episode receipt"))?;
        world_steps = world_steps.checked_add(steps)
            .ok_or_else(|| invalid("campaign total steps overflow"))?;
        episode_count = episode_count.checked_add(episodes)
            .ok_or_else(|| invalid("campaign episode count overflow"))?;
        played += 1;
        let latest = catalog.load_progress(output_root)?;
        let advanced = latest.completed(&mission.id);
        print_campaign_batch_progress(&mission.id, advanced, steps, episodes, &run);
        if !advanced {
            println!("{}", json!({
                "kind": "native_campaign_batch_stalled",
                "mission_id": mission.id,
                "played_missions": played,
                "successful_world_steps": world_steps,
                "completed_episodes": episode_count,
                "wall_seconds": started.elapsed().as_secs_f64(),
            }));
            return Err(invalid("native campaign mission did not meet its authored advancement condition").into());
        }
        completed.push(mission.id.as_str());
    }
    let seconds = started.elapsed().as_secs_f64();
    println!("{}", json!({
        "kind": "native_campaign_batch_complete",
        "campaign_id": catalog.campaign_id,
        "newly_completed_missions": completed,
        "skipped_outcome_branches": skipped_outcome_branches,
        "played_missions": played,
        "successful_world_steps": world_steps,
        "completed_episodes": episode_count,
        "wall_seconds": seconds,
        "world_steps_per_wall_second": (seconds > 0.0)
            .then_some(world_steps as f64 / seconds),
    }));
    Ok(())
}

fn print_campaign_batch_progress(
    mission_id: &str, completed: bool, world_steps: u64, episodes: u64,
    run: &Path,
) {
    println!("{}", json!({
        "kind": "native_campaign_batch_mission",
        "mission_id": mission_id,
        "advanced": completed,
        "successful_world_steps": world_steps,
        "completed_episodes": episodes,
        "run": run,
    }));
}

fn run_campaign_mission(
    catalog_path: &Path, output_root: &Path, mission_id: &str, serve: bool,
    mode: CatalogBattleMode<'_>,
) -> Result<(), Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog =
        serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    if catalog.campaign_id.is_none() {
        return Err(invalid("headless campaign launch needs a campaign catalog").into());
    }
    let root = catalog_path.parent().ok_or_else(|| invalid("missing catalog directory"))?;
    fs::create_dir_all(output_root)?;
    let entry = catalog.battles.iter().find(|entry| entry.mission.as_ref()
        .is_some_and(|mission| mission.id == mission_id))
        .ok_or_else(|| invalid("unknown campaign mission ID"))?;
    // Launch performs the only unlock check after acquiring the career
    // writer lease. No unlocked-state snapshot from before that lease may
    // reject a newly unlocked mission or select stale fleet/source routes.
    if serve && env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_none() {
        return Err(invalid(
            "campaign --serve requires BEES_NATIVE_REMOTE_LISTEN and authentication tokens",
        ).into());
    }
    // The selected Level and episode/model requirements are checked under
    // the career writer lease by launch_catalog_battle, not against this
    // unlocked preflight's possibly stale campaign progression.

    let mut number = 0_u64;
    launch_catalog_battle(&catalog, entry, root,
        output_root, &mut number, mode, None).map(|_| ())
}

/// Offer original editable FleetShips from the selected upcoming routes,
/// but collect purchase, transfer, and squad-creation destinations from
/// EVERY replayable authored route. A campaign edit is checked against all
/// configurations, so the picker must not advertise a route-only squad.
/// Invalid legacy scenes still leave the ordinary battle menu accessible;
/// they contribute no unverified fleet-edit destinations.
struct AuthoredMenuFleet {
    editable: Vec<(i32, i64, i64, u8)>,
    owned: Vec<(i32, i64, i64, u8)>,
    destinations: Vec<(i32, i64)>,
    templates: Vec<(i32, i64)>,
    tactics: Vec<(i32, i64)>,
    #[cfg(feature = "client")]
    tactic_defaults: BTreeMap<(i32, i64), NativeSavedSquadTactics>,
    reservable: HashSet<(i32, u8)>,
    failed_scenes: usize,
}

/// Ranking only needs the original ownership of the selected routes, before
/// optional squads are parked. The editor's alternate-route compatibility,
/// purchases and placement checks are independent of this read-only scan.
fn authored_fleet_for_battle_rankings(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>, side: i32,
) -> Option<Vec<(i32, i64, i64, u8)>> {
    let has_upcoming = catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
        .any(|mission| mission.player_side == side && !progress.completed(&mission.id));
    let mut paths = HashSet::new();
    let mut inventory = BTreeMap::new();
    for entry in &catalog.battles {
        let Some(mission) = &entry.mission else { continue; };
        if mission.player_side != side || (has_upcoming && progress.completed(&mission.id)) {
            continue;
        }
        let path = resolve(root, entry.config_for(progress)).canonicalize().ok()?;
        if !paths.insert(path.clone()) { continue; }
        let scene = load_native_fleet_edit_scene(&path).ok()?;
        let squads = scene.source_squads.iter().filter(|squad|
            squad.side == side && squad.player_permissions.user_controlled
        ).filter_map(|squad| Some((squad.saved_squad_id?, &squad.members)));
        let owner_by_entity: HashMap<_, _> = squads.flat_map(|(id, ships)|
            ships.iter().map(move |&ship| (ship, id))
        ).collect();
        for entity in &scene.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue; };
            let Some(&saved_squad) = owner_by_entity.get(&ship.entity_id) else { continue; };
            let Some(id) = ship.fleet_ship_id.filter(|&id| id > 0) else { continue; };
            if ship.side != side || ship.vitals.is_dead() ||
                !scene.fleet.get(ship.entity_id).is_some_and(|row| row.has_persistent_fleet_value)
            {
                continue;
            }
            if progress.known_fleet_ship_type(id).is_some_and(|kind| kind != ship.ship_type) {
                return None;
            }
            let previous = inventory.entry(id).or_insert((side, id, saved_squad, ship.ship_type));
            if previous.3 != ship.ship_type { return None; }
        }
    }
    Some(inventory.into_values().collect())
}

fn authored_menu_fleet(
    catalog: &battle_catalog::BattleCatalog, root: &Path,
    progress: &battle_catalog::CampaignProgress<'_>,
) -> AuthoredMenuFleet {
    let mut listed = Vec::new();
    let mut source_owned = Vec::new();
    let mut failed_scenes = 0_usize;
    let mut seen_fleet = HashSet::new();
    let mut seen_source = HashMap::<(i32, i64), u8>::new();
    let mut common_reserve = HashMap::<i32, HashSet<u8>>::new();
    let mut common_destinations = HashMap::<i32, HashSet<i64>>::new();
    let mut common_templates = HashMap::<i32, HashSet<i64>>::new();
    let mut common_tactics = HashMap::<i32, HashSet<i64>>::new();
    let mut scene_cache = HashMap::<PathBuf, NativePhysicalScene>::new();
    let mut failed_scene_paths = HashSet::<PathBuf>::new();
    #[cfg(feature = "client")]
    let mut tactic_defaults = BTreeMap::new();
    let upcoming_sides = catalog.battles.iter().filter_map(|entry|
        entry.mission.as_ref().filter(|mission|
            !progress.completed(&mission.id)).map(|mission| mission.player_side))
        .collect::<HashSet<_>>();
    for entry in &catalog.battles {
        let Some(mission) = entry.mission.as_ref() else { continue };
        let side = mission.player_side;
        let selected = entry.config_for(progress);
        let active = !upcoming_sides.contains(&side) || !progress.completed(&mission.id);
        let created = progress.created_squads_for_side(side);
        for config in entry.configurations() {
            let mut destinations = HashSet::new();
            let mut reserve = HashSet::new();
            let mut templates = HashSet::new();
            let mut tactics = HashSet::new();
            // Keep this read-only probe on the same source scene and
            // installer used by campaign preflight and actual gameplay.
            if let Ok(path) = resolve(root, config).canonicalize() {
                if !scene_cache.contains_key(&path) && !failed_scene_paths.contains(&path) {
                    match load_native_fleet_edit_scene(&path) {
                        Ok(scene) => { scene_cache.insert(path.clone(), scene); }
                        Err(_) => { failed_scene_paths.insert(path.clone()); }
                    }
                }
                if let Some(cached) = scene_cache.get(&path) {
                    let mut scene = cached.clone();
                    if scene.install_created_squads(side, &created).is_ok() {
                        for shop in catalog.buildable_ships.iter().filter(|shop|
                            shop.player_side == side && shop.purchasable
                        ) {
                            if scene.campaign_reserve_class_tsv(side, shop.ship_type) ==
                                Some(shop.price_tsv)
                            {
                                reserve.insert(shop.ship_type);
                            }
                        }
                        // Build one lookup for the selected physical source
                        // scene, not a full entity scan per fleet member.
                        let source_ships = if active && config == selected {
                            scene.entities.iter().filter_map(|entity| match entity {
                                NativeAuthoredEntity::Ship(ship) =>
                                    Some((ship.entity_id, ship)),
                                _ => None,
                            }).collect::<HashMap<_, _>>()
                        } else { HashMap::new() };
                        for squad in &scene.source_squads {
                            let Some(saved_id) = squad.saved_squad_id else { continue };
                            if squad.side != side ||
                                !squad.player_permissions.user_controlled
                            { continue; }
                            // Empty authored and user-created squads are
                            // physical destinations even before a battle
                            // contributes a career squad record.
                            destinations.insert(saved_id);
                            if !squad.hivemind.as_ref()
                                .is_some_and(|hivemind| hivemind.hivemind_controlled)
                            {
                                templates.insert(saved_id);
                                tactics.insert(saved_id);
                                // Use the first selected mission with tactics
                                // settings for this squad.
                                #[cfg(feature = "client")]
                                if config == selected {
                                    if let Some(cease_fire) = squad.cease_fire {
                                        tactic_defaults.entry((side, saved_id)).or_insert(
                                            NativeSavedSquadTactics {
                                                side, saved_squad_id: saved_id,
                                                shooting_strategy_id: squad.shooting.id,
                                                should_chase: None, cease_fire,
                                                match_speed: Some(squad.matching_speed.is_some()),
                                                color_setting: None, formation: None, placements: None,
                                            },
                                        );
                                    }
                                }
                            }
                            if !active || config != selected { continue; }
                            for &entity_id in &squad.members {
                                let Some(&ship) = source_ships.get(&entity_id)
                                    else { continue };
                                let Some(fleet_id) = ship.fleet_ship_id else { continue };
                                if fleet_id <= 0 || ship.vitals.is_dead() ||
                                    !scene.fleet.get(entity_id)
                                        .is_some_and(|row| row.has_persistent_fleet_value)
                                { continue; }
                                if progress.known_fleet_ship_type(fleet_id)
                                    .is_some_and(|recorded| recorded != ship.ship_type)
                                {
                                    failed_scenes += 1;
                                    continue;
                                }
                                match seen_source.insert((side, fleet_id), ship.ship_type) {
                                    None => source_owned.push((
                                        side, fleet_id, saved_id, ship.ship_type,
                                    )),
                                    Some(previous) if previous != ship.ship_type =>
                                        failed_scenes += 1,
                                    _ => (),
                                }
                                if progress.original_fleet_is_editable(side, fleet_id) &&
                                    scene.can_reassign_authored_ship(side, entity_id) &&
                                    seen_fleet.insert((side, fleet_id))
                                {
                                    listed.push((side, fleet_id, saved_id, ship.ship_type));
                                }
                            }
                        }
                    } else { failed_scenes += 1; }
                } else { failed_scenes += 1; }
            } else { failed_scenes += 1; }
            // A class belongs in reserve stock only when *every*
            // playable route contains the same genuine source hull/TSV.
            // A damaged source scene contributes no verified classes.
            common_reserve.entry(side)
                .and_modify(|types| types.retain(|kind| reserve.contains(kind)))
                .or_insert(reserve);
            // Intersection, not union: edits are durable across completed
            // missions and both possible on-victory physical layouts.
            common_destinations.entry(side)
                .and_modify(|ids| ids.retain(|id| destinations.contains(id)))
                .or_insert(destinations);
            common_templates.entry(side)
                .and_modify(|ids| ids.retain(|id| templates.contains(id)))
                .or_insert(templates);
            common_tactics.entry(side)
                .and_modify(|ids| ids.retain(|id| tactics.contains(id)))
                .or_insert(tactics);
        }
    }
    listed.sort_unstable();
    source_owned.sort_unstable();
    let mut destinations = common_destinations.into_iter()
        .flat_map(|(side, ids)| ids.into_iter().map(move |id| (side, id)))
        .collect::<Vec<_>>();
    destinations.sort_unstable();
    let mut templates = common_templates.into_iter()
        .flat_map(|(side, ids)| ids.into_iter().map(move |id| (side, id)))
        .collect::<Vec<_>>();
    templates.sort_unstable();
    let mut tactics = common_tactics.into_iter()
        .flat_map(|(side, ids)| ids.into_iter().map(move |id| (side, id)))
        .collect::<Vec<_>>();
    tactics.sort_unstable();
    AuthoredMenuFleet {
        editable: listed, owned: source_owned, destinations, templates, tactics,
        #[cfg(feature = "client")]
        tactic_defaults,
        reservable: common_reserve.into_iter()
            .flat_map(|(side, types)| types.into_iter().map(move |kind| (side, kind)))
            .collect(),
        failed_scenes,
    }
}

#[cfg(feature = "client")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLibrary {
    library_schema: u32,
    games: Vec<NativeLibraryGame>,
    #[serde(default)]
    stock_freeplay: Option<NativeLibraryStockFreeplay>,
}

#[cfg(feature = "client")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLibraryStockFreeplay {
    configuration: PathBuf,
    collision_matrix: PathBuf,
    #[serde(default)]
    starting_settings: Option<PathBuf>,
}

#[cfg(feature = "client")]
impl NativeLibraryStockFreeplay {
    fn paths(&self, root: &Path) -> io::Result<Self> {
        let resolve_source = |path: &Path| -> io::Result<PathBuf> {
            if path.as_os_str().is_empty() ||
                !path.components().all(|part| matches!(part, std::path::Component::Normal(_))) ||
                path.to_string_lossy().contains(['\\', ':'])
            {
                return Err(invalid("stock FreePlay source paths must be relative to the library"));
            }
            let source = root.join(path).canonicalize()?;
            if !source.starts_with(root) || !source.is_file() {
                return Err(invalid("stock FreePlay source escapes its library"));
            }
            Ok(source)
        };
        Ok(Self {
            configuration: resolve_source(&self.configuration)?,
            collision_matrix: resolve_source(&self.collision_matrix)?,
            starting_settings: self.starting_settings.as_deref().map(resolve_source).transpose()?,
        })
    }
}

#[cfg(feature = "client")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLibraryGame {
    id: String,
    title: String,
    kind: String,
    config: PathBuf,
    /// Complete this genuine campaign mission before showing its
    /// playable post-campaign mode (e.g. Challenge or Fish Tank).
    #[serde(default)]
    unlock_after: Option<NativeLibraryUnlock>,
    /// Source FishTankTrigger unlocks at 1800 seconds within one playable
    /// Pluto Level, with Uranus III completion as an alternate unlock.
    #[serde(default)]
    unlock_after_playtime: Option<NativeLibraryPlaytimeUnlock>,
}

#[cfg(feature = "client")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLibraryPlaytimeUnlock {
    campaign_id: String,
    seconds: u32,
}

#[cfg(feature = "client")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeLibraryUnlock {
    campaign_id: String,
    mission_id: String,
}

/// Local player settings contain only the server endpoint and a path to a
/// separately protected token file; no credentials belong to the shared
/// package or library JSON.
#[cfg(feature = "client")]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeSavedNetwork {
    address: String,
    side: i32,
    token_file: PathBuf,
    /// An optional public DER trust anchor path, never embedded certificate
    /// contents or private key material in the game preference JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trusted_ca_file: Option<PathBuf>,
    /// Explicit view-only side credentials, never commander privileges.
    #[serde(default)]
    spectator: bool,
}

#[cfg(feature = "client")]
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeSavedHost {
    game_id: String,
    listen: String,
    tokens_file: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tls_certificate_der: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tls_private_key_der: Option<PathBuf>,
}

/// Source GameMenus.SaveLevel stores a LevelOptions name and the same
/// physical setup that played the battle. Native FreePlay saves the actual
/// authored run's cryptographic identity instead of snapshotting mutable
/// combat, making its next launch another normal shared CombatWorld.
#[cfg(feature = "client")]
#[derive(Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedFreeplayLevel {
    schema_version:u32,
    name:String,
    source_config:PathBuf,
    source_sha256:String,
    assets_sha256:BTreeMap<String,String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commander_side: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unity_import_sha256: Option<String>,
}

#[cfg(feature = "client")]
fn valid_freeplay_level_name(name:&str)->bool {
    (1..=80).contains(&name.chars().count()) &&
        name.trim() == name &&
        name.chars().any(char::is_alphanumeric) &&
        name.chars().all(|character| !character.is_control() && character != '\u{2028}' && character != '\u{2029}')
}

/// Only Fleet Builder sessions in the numbered, source-pinned game
/// archive may transition straight back to Squad Maker. Their caller owns
/// the existing fleet-skirmish writer lease across both sessions; direct
/// CLI runs, campaigns, replays and LAN hosts do not.
#[cfg(feature = "client")]
fn can_choose_new_native_fleet(output:Option<&Path>)->bool {
    let Some(output)=output else {return false;};
    let Some(folder)=output.ancestors().find(|dir|
        dir.file_name().and_then(|name|name.to_str())
            .is_some_and(|name|name.starts_with("battle-") &&
                name.len()>=13 &&
                name[7..].bytes().all(|ch|ch.is_ascii_digit()))
    ) else {return false;};
    folder.parent().is_some_and(|game|game.file_name()
        .is_some_and(|name|name==fleet_builder::GAME_ID) &&
        game.parent().is_some_and(|library|library.file_name()
            .is_some_and(|name|name=="battles"))) &&
    folder.join("native-quick-battle-start.json")
        .is_file()
}

#[cfg(feature = "client")]
fn native_library_save_root(output:Option<&Path>)->Option<&Path> {
    output?.ancestors().find(|ancestor|
        ancestor.file_name().is_some_and(|name|name=="battles"))
        .and_then(Path::parent)
}

/// A standalone authored Level is portable as two files below the
/// owning saved-levels directory. Do not let a hand-edited catalog resolve
/// an absolute path, parent traversal or another game archive as a scene.
#[cfg(feature = "client")]
fn valid_portable_level_source(source:&Path)->bool {
    use std::path::Component;
    let mut parts=source.components();
    let (Some(Component::Normal(directory)),Some(Component::Normal(filename)),None)
        =(parts.next(),parts.next(),parts.next())
    else {return false;};
    filename=="run.json" &&
        directory.to_str().and_then(|name|name.strip_prefix("level-"))
            .is_some_and(|digits|digits.len()>=6 &&
                digits.bytes().all(|byte|byte.is_ascii_digit()))
}

#[cfg(feature = "client")]
const SAVED_LEVEL_MATRIX: &str = "collision-matrix.json";
#[cfg(feature = "client")]
const SAVED_LEVEL_PALETTE: &str = "stage-palette.json";

#[cfg(feature = "client")]
fn can_archive_named_freeplay_level(run: &RunConfig) -> bool {
    let supported_stage = matches!(
        (&run.native_stage, &run.collision_matrix, &run.stage_palette),
        (Some(_), None, None) | (None, Some(_), Some(_))
    );
    run.levels.len() == 1 && supported_stage && run.model_manifest.is_none() &&
        run.model_updates.is_empty() && run.hivemind.is_none() && run.python.is_none() &&
        run.policy_worker.is_none() && run.recover_notifications.is_empty() &&
        run.recover_outcome_journals.is_empty()
}

#[cfg(feature = "client")]
struct LoadedFreeplaySource<'a> {
    path: &'a Path,
    config_sha256: &'a str,
    scene_sha256: &'a [String],
    stage_sha256: &'a str,
    supply: Option<(SourceSupplyCapacity, u64)>,
}

#[cfg(feature = "client")]
fn save_freeplay_level(
    save_root: &Path, loaded: &LoadedFreeplaySource<'_>, name: &str,
    supply_capacity: Option<SourceSupplyCapacity>,
) -> Result<PathBuf, Box<dyn Error>> {
    if !valid_freeplay_level_name(name) {
        return Err(invalid("FreePlay level name must contain 1-80 safe characters").into());
    }
    let source = loaded.path.canonicalize()?;
    let bytes = fs::read(&source)?;
    if format!("{:x}", Sha256::digest(&bytes)) != loaded.config_sha256 {
        return Err(invalid("FreePlay run configuration changed after the battle loaded").into());
    }
    let run: RunConfig = serde_json::from_slice(&bytes)?;
    let directory=save_root.join("saved-levels");
    fs::create_dir_all(&directory)?;
    // Freeze the scene and its exact Stage physics inputs. Sessions
    // depending on external policy or HiveMind routes retain source pins.
    let can_archive = can_archive_named_freeplay_level(&run);
    if supply_capacity.is_some() && !can_archive {
        return Err(invalid("changing supply requires a standalone FreePlay level").into());
    }
    let source_dir=source.parent().ok_or_else(||
        invalid("native FreePlay source lacks an authored directory"))?;
    let stage = run.collision_matrix.as_ref().zip(run.stage_palette.as_ref())
        .map(|(matrix, palette)| -> io::Result<_> {
            let matrix = fs::read(resolve(source_dir, matrix))?;
            let palette = fs::read(resolve(source_dir, palette))?;
            if NativeSceneAssets::stage_source_sha256(&matrix, &palette) != loaded.stage_sha256 {
                return Err(invalid("FreePlay Stage physics changed after the battle loaded"));
            }
            Ok((matrix, palette))
        }).transpose()?;
    let (archived_assets, reference_digests) = if can_archive {
        let scene = fs::read(resolve(source_dir, &run.levels[0].scene))?;
        let scene_digest = format!("{:x}", Sha256::digest(&scene));
        if loaded.scene_sha256.first() != Some(&scene_digest) {
            return Err(invalid("FreePlay scene changed after the battle loaded").into());
        }
        let mut assets = vec![("scene.json", scene)];
        if let Some((matrix, palette)) = stage {
            assets.extend([(SAVED_LEVEL_MATRIX, matrix), (SAVED_LEVEL_PALETTE, palette)]);
        }
        for (slot, donor) in freeplay_donor_assets(&run.levels[0]) {
            let (_, path) = slot.asset();
            let bytes = fs::read(source_dir.join(path))?;
            if format!("{:x}", Sha256::digest(&bytes)) != donor.sha256 {
                return Err(invalid("replacement fleet changed after the battle loaded").into());
            }
            assets.push((path, bytes));
        }
        (Some(assets), None)
    } else {
        let digests = native_start_asset_digests(&source, &run)?;
        let scenes_match = loaded.scene_sha256.iter().enumerate().all(|(index, sha256)|
            digests.get(&format!("scene:{index}")) == Some(sha256));
        let stage_matches = stage.as_ref().is_none_or(|(matrix, palette)|
            digests.get("collision_matrix") == Some(&format!("{:x}", Sha256::digest(matrix))) &&
            digests.get("stage_palette") == Some(&format!("{:x}", Sha256::digest(palette))));
        if !scenes_match || !stage_matches {
            return Err(invalid("FreePlay physics changed after the battle loaded").into());
        }
        (None, Some(digests))
    };
    if let Some(assets) = archived_assets {
        let mut archived: Value = serde_json::from_slice(&bytes)?;
        archived["levels"][0]["scene"] = json!("scene.json");
        if run.native_stage.is_none() {
            archived["collision_matrix"] = json!(SAVED_LEVEL_MATRIX);
            archived["stage_palette"] = json!(SAVED_LEVEL_PALETTE);
        }
        if let Some(capacity) = supply_capacity {
            archived["levels"][0]["supply_capacity"] = serde_json::to_value(capacity)?;
        }
        let assets = assets.into_iter().map(|(name, bytes)| (PathBuf::from(name), bytes)).collect();
        return publish_portable_freeplay(save_root, name, SavedFreeplayVariant { run: archived, assets });
    }
    let record = SavedFreeplayLevel {
        schema_version: 1,
        name: name.to_owned(),
        source_sha256: format!("{:x}", Sha256::digest(&bytes)),
        assets_sha256: reference_digests.expect("reference save has source digests"),
        source_config: source,
        commander_side: None,
        unity_import_sha256: None,
    };
    for number in 1..=u64::MAX {
        let path = directory.join(format!("level-{number:06}.json"));
        // Portable saves also own a directory before publishing their
        // sibling manifest. Keep the number reserved during that window.
        if directory.join(format!("level-{number:06}")).exists() { continue; }
        match persist_new_json(&path, &record) {
            Ok(()) => return Ok(path),
            Err(bees_host::checkpoint_file::CheckpointFileError::Io(error))
                if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(contextual("FreePlay level save", error).into()),
        }
    }
    Err(invalid("FreePlay saved-level count exhausted").into())
}

#[cfg(feature = "client")]
fn publish_portable_freeplay(
    save_root: &Path, name: &str, variant: SavedFreeplayVariant,
) -> Result<PathBuf, Box<dyn Error>> {
    publish_portable_freeplay_level(save_root, name, variant, None)
}

#[cfg(feature = "client")]
fn publish_imported_portable_freeplay(
    save_root: &Path, name: &str, variant: SavedFreeplayVariant, fingerprint: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    publish_portable_freeplay_level(save_root, name, variant, Some(fingerprint))
}

#[cfg(feature = "client")]
fn publish_portable_freeplay_level(
    save_root: &Path, name: &str, mut variant: SavedFreeplayVariant, fingerprint: Option<&str>,
) -> Result<PathBuf, Box<dyn Error>> {
    if !valid_freeplay_level_name(name) {
        return Err(invalid("FreePlay level name must contain 1-80 safe characters").into());
    }
    variant.detach_owned_fleet();
    variant.run["connection_checkpoint"] = json!("connection.json");
    variant.run["host_recovery_checkpoint"] = json!("native-host-checkpoint.json");
    variant.run["notifications"] = json!("notifications.jsonl");
    variant.run["rollout_summary"] = json!("rollout-summary.json");
    variant.run["policy_capture"] = Value::Null;
    variant.run["recover_notifications"] = json!([]);
    variant.run["recover_outcome_journals"] = json!([]);
    let run: RunConfig = serde_json::from_value(variant.run.clone())?;
    if !can_archive_named_freeplay_level(&run) {
        return Err(invalid("portable FreePlay requires a standalone authored run").into());
    }
    let commander_side = playable_saved_freeplay_commander(&run, &variant)?;
    let directory = save_root.join("saved-levels");
    fs::create_dir_all(&directory)?;
    for number in 1..=u64::MAX {
        let folder_name = format!("level-{number:06}");
        let path = directory.join(format!("{folder_name}.json"));
        if path.exists() { continue; }
        let folder = directory.join(&folder_name);
        match fs::create_dir(&folder) {
            Ok(()) => {},
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
        // The adjacent manifest is the commit marker. An interrupted
        // directory is never exposed as a playable saved Level.
        for (relative, bytes) in &variant.assets {
            let asset = replay_asset_path(&folder, relative, true)?
                .ok_or_else(|| invalid("unsafe portable FreePlay asset path"))?;
            bees_host::checkpoint_file::persist_new_bytes(&asset, bytes)
                .map_err(|error| contextual("saved FreePlay Level asset", error))?;
        }
        let new_source = folder.join("run.json");
        persist_new_json(&new_source, &variant.run)
            .map_err(|error| contextual("saved FreePlay Level run", error))?;
        let new_bytes = fs::read(&new_source)?;
        let record = SavedFreeplayLevel {
            schema_version: 3,
            name: name.to_owned(),
            source_sha256: format!("{:x}", Sha256::digest(&new_bytes)),
            assets_sha256: native_start_asset_digests(&new_source, &run)?,
            source_config: PathBuf::from(folder_name).join("run.json"),
            commander_side,
            unity_import_sha256: fingerprint.map(str::to_owned),
        };
        match persist_new_json(&path, &record) {
            Ok(()) => return Ok(path),
            Err(bees_host::checkpoint_file::CheckpointFileError::Io(error))
                if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(contextual("portable FreePlay level save", error).into()),
        }
    }
    Err(invalid("FreePlay saved-level count exhausted").into())
}

#[cfg(feature = "client")]
fn saved_freeplay_manifest_number(name: &std::ffi::OsStr) -> Option<u64> {
    let number = name.to_str()?.strip_prefix("level-")?.strip_suffix(".json")?;
    (number.len() >= 6 && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| number.parse::<u64>().ok()).flatten()
}

#[cfg(feature = "client")]
fn freeplay_import_fingerprint(name: &str, variant: &SavedFreeplayVariant)
    -> Result<String, serde_json::Error>
{
    let assets = variant.assets.iter().map(|(path, bytes)|
        (path, format!("{:x}", Sha256::digest(bytes)))
    ).collect::<BTreeMap<_, _>>();
    let bytes = serde_json::to_vec(&(name, &variant.run, assets))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

#[cfg(feature = "client")]
fn find_imported_freeplay_levels(save_root: &Path) -> Result<HashSet<String>, Box<dyn Error>> {
    let mut fingerprints = HashSet::new();
    for entry in fs::read_dir(save_root.join("saved-levels"))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() || saved_freeplay_manifest_number(&entry.file_name()).is_none() {
            continue;
        }
        let Ok(level) = unity_library_progress::read_json::<SavedFreeplayLevel>(&entry.path(), 65536)
            else { continue; };
        if let Some(fingerprint) = level.unity_import_sha256.as_ref().filter(|fingerprint|
            fingerprint.len() == 64 && fingerprint.bytes().all(|value| value.is_ascii_hexdigit()))
        {
            if verify_saved_freeplay_level(save_root, &level).is_ok() {
                fingerprints.insert(fingerprint.clone());
            }
        }
    }
    Ok(fingerprints)
}

#[cfg(feature = "client")]
fn list_saved_freeplay_levels(save_root:&Path)
    -> Result<Vec<SavedFreeplayLevel>,Box<dyn Error>>
{
    let directory=save_root.join("saved-levels");
    let entries=match fs::read_dir(&directory) {
        Ok(entries)=>entries,
        Err(error) if error.kind()==ErrorKind::NotFound=>return Ok(Vec::new()),
        Err(error)=>return Err(error.into()),
    };
    let mut files=Vec::new();
    for entry in entries {
        let entry=entry?;
        let Some(number) = saved_freeplay_manifest_number(&entry.file_name()) else { continue; };
        let metadata=entry.metadata()?;
        if !entry.file_type()?.is_file() || metadata.len()>65536 {continue;}
        files.push((number,entry.path()));
    }
    files.sort_unstable_by(|a,b|b.0.cmp(&a.0));
    let mut levels=Vec::new();
    for (_,path) in files.into_iter().take(256) {
        let source=fs::read(&path)?;
        let Ok(level):Result<SavedFreeplayLevel,_>=serde_json::from_slice(&source)
        else {continue};
        if !(1..=3).contains(&level.schema_version) ||
            !valid_freeplay_level_name(&level.name) ||
            (level.schema_version==3 &&
                !valid_portable_level_source(&level.source_config)) ||
            (level.schema_version<3 &&
                !level.source_config.is_absolute()) ||
            level.source_sha256.len()!=64 ||
            !level.source_sha256.bytes().all(|c|
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) ||
            level.assets_sha256.is_empty() ||
            level.commander_side.is_some_and(|side| !matches!(side, 1 | 2))
        {continue;}
        levels.push(level);
    }
    Ok(levels)
}

#[cfg(feature = "client")]
fn verify_saved_freeplay_level(
    save_root:&Path,level:&SavedFreeplayLevel,
) -> Result<PathBuf,Box<dyn Error>>
{
    let source=if level.schema_version==3 {
        if !valid_portable_level_source(&level.source_config) {
            return Err(invalid("portable native Level source path is invalid").into());
        }
        let root=save_root.join("saved-levels").canonicalize()?;
        let path=root.join(&level.source_config);
        // Component validation plus an exact canonical parent excludes
        // symlink escapes and any unexpected external scene dependency.
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(invalid("portable native Level run must be a regular file").into());
        }
        let resolved=path.canonicalize()?;
        if resolved.parent()!=path.parent() || !resolved.starts_with(&root) {
            return Err(invalid("portable native Level source escaped its saved folder").into());
        }
        resolved
    } else {
        let resolved=level.source_config.canonicalize()?;
        if resolved != level.source_config {
            return Err(invalid("saved FreePlay Level source path changed").into());
        }
        resolved
    };
    let bytes=fs::read(&source)?;
    if format!("{:x}",Sha256::digest(&bytes)) != level.source_sha256 {
        return Err(invalid("saved FreePlay Level source bytes have changed").into());
    }
    let run:RunConfig=serde_json::from_slice(&bytes)?;
    if level.schema_version>=2 {
        // Version-2 and -3 saves are complete standalone scenes inside the
        // selected user library. Restrict references to their own folder,
        // not a mutable global package or an arbitrary external path.
        if source.file_name().is_none_or(|name|name!="run.json") ||
            source.parent().is_none_or(|parent|
                parent.file_name().is_none_or(|name|
                    !name.to_string_lossy().starts_with("level-"))) ||
            !can_archive_named_freeplay_level(&run) ||
            run.levels[0].scene != Path::new("scene.json") ||
            (run.native_stage.is_none() &&
                (run.collision_matrix.as_deref() != Some(Path::new(SAVED_LEVEL_MATRIX)) ||
                 run.stage_palette.as_deref() != Some(Path::new(SAVED_LEVEL_PALETTE))))
        {
            return Err(invalid("saved standalone native Level has external dependencies").into());
        }
        let folder = source.parent().expect("saved source has a folder");
        let donors = freeplay_donor_assets(&run.levels[0])
            .map(|(slot, _)| Path::new(slot.asset().1));
        for asset in std::iter::once(run.levels[0].scene.as_path())
            .chain(run.collision_matrix.as_deref()).chain(run.stage_palette.as_deref()).chain(donors)
        {
            if !fs::symlink_metadata(folder.join(asset))?.file_type().is_file() {
                return Err(invalid("saved FreePlay Level assets must be local regular files").into());
            }
        }
    }
    if native_start_asset_digests(&source,&run)? != level.assets_sha256 {
        return Err(invalid("saved FreePlay Level physical assets or models have changed").into());
    }
    Ok(source)
}

#[cfg(feature = "client")]
const SAVED_FREEPLAY_GAME_ID: &str = "saved-freeplay-level";
const SAVED_FREEPLAY_ROSTER_GAME_ID: &str = "saved-freeplay-roster";

#[cfg(feature = "client")]
struct FreeplayRosterAccess<'a> {
    save_root: &'a Path,
    stock: &'a OriginalGameSources,
    stock_hulls: &'a Value,
    starting: Option<&'a unity_freeplay::StockStartingSettings>,
    queen: Option<&'a Value>,
    unlocked: [bool; 2],
}

#[cfg(feature = "client")]
#[derive(Clone)]
struct SavedFreeplayVariant {
    run: Value,
    assets: Vec<(PathBuf, Vec<u8>)>,
}

#[cfg(feature = "client")]
enum SavedFreeplaySelection {
    Original,
    Cancelled,
    Variant(SavedFreeplayVariant),
}

#[cfg(feature = "client")]
impl SavedFreeplayVariant {
    fn detach_owned_fleet(&mut self) {
        if let Some(document) = self.run.as_object_mut() {
            document.remove("imported_freeplay_fleet");
        }
        self.assets.retain(|(path, _)| path.as_path() != Path::new(FREEPLAY_CAREER_ASSET));
    }

    fn attach_fleet_inspection(&mut self, history: &NativeFleetCareerHistory) -> io::Result<()> {
        let tracking = self.run.get_mut("imported_freeplay_fleet").and_then(Value::as_object_mut)
            .ok_or_else(|| invalid("FreePlay inspection needs an owned fleet"))?;
        let bytes = serde_json::to_vec(history)?;
        if bytes.len() as u64 > FREEPLAY_CAREER_LIMIT {
            return Err(invalid("frozen FreePlay career exceeds the archive size limit"));
        }
        tracking.insert("inspection_sha256".to_owned(),
            json!(format!("{:x}", Sha256::digest(&bytes))));
        self.assets.retain(|(path, _)| path.as_path() != Path::new(FREEPLAY_CAREER_ASSET));
        self.assets.push((FREEPLAY_CAREER_ASSET.into(), bytes));
        Ok(())
    }

    fn asset(&self, path: &Path) -> io::Result<&[u8]> {
        self.assets.iter().find(|(candidate, _)| candidate.as_path() == path)
            .map(|(_, bytes)| bytes.as_slice())
            .ok_or_else(|| invalid("missing saved FreePlay asset"))
    }

    fn replace_asset(&mut self, path: &Path, bytes: Vec<u8>) -> io::Result<()> {
        let (_, target) = self.assets.iter_mut().find(|(candidate, _)| candidate.as_path() == path)
            .ok_or_else(|| invalid("missing saved FreePlay asset to replace"))?;
        *target = bytes;
        Ok(())
    }

    fn set_donor(&mut self, slot: FreeplayFleetSlot, bytes: Option<Vec<u8>>) {
        let path = Path::new(slot.asset().1);
        self.assets.retain(|(candidate, _)| candidate.as_path() != path);
        if let Some(bytes) = bytes {
            self.assets.push((path.to_owned(), bytes));
        }
    }
}

#[cfg(feature = "client")]
fn capture_saved_freeplay_assets(
    root: &Path, run: &RunConfig, saved: &SavedFreeplayLevel,
) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let level = &run.levels[0];
    [
        ("scene:0", Some(&level.scene)),
        ("collision_matrix", run.collision_matrix.as_ref()),
        ("stage_palette", run.stage_palette.as_ref()),
    ].into_iter().filter_map(|(role, path)| path.map(|path| (role, path.as_path())))
        .chain(freeplay_donor_assets(level).map(|(slot, _)| {
            let (role, path) = slot.asset();
            (role, Path::new(path))
        }))
        .chain(run.imported_freeplay_fleet.as_ref()
            .and_then(|tracking| tracking.inspection_sha256.as_ref())
            .map(|_| ("freeplay_career", Path::new(FREEPLAY_CAREER_ASSET))))
        .map(|(role, path)| {
            let bytes = fs::read(resolve(root, path))?;
            if saved.assets_sha256.get(role) != Some(&format!("{:x}", Sha256::digest(&bytes))) {
                return Err(invalid("saved battle assets changed since the setup was recorded"));
            }
            Ok((path.to_owned(), bytes))
        }).collect()
}

#[cfg(feature = "client")]
fn load_frozen_freeplay_stage(run: &RunConfig, inputs: &[(PathBuf, Vec<u8>)])
    -> io::Result<NativeSceneAssets>
{
    let read = |path: &Path| {
        let (_, bytes) = inputs.iter().find(|(asset, _)| asset.as_path() == path)
            .ok_or_else(|| invalid("missing frozen FreePlay Stage asset"))?;
        std::str::from_utf8(bytes).map_err(|error| contextual("FreePlay Stage asset UTF-8", error))
    };
    load_run_stage_assets_with(run, |matrix, palette, stage, settings|
        NativeSceneAssets::from_asset_json(read(matrix)?, read(palette)?, stage, settings)
            .map_err(|error| contextual("stage assets", error)))
}

#[cfg(feature = "client")]
fn freeplay_faction_unlocked(unlocked: [bool; 2], side: i32) -> bool {
    matches!(side, 1 | 2) && unlocked[(side - 1) as usize]
}

#[cfg(feature = "client")]
fn choose_saved_freeplay_deployment(
    source: &Path, saved: &SavedFreeplayLevel, fleets: &[&recorded_library::RecordedBattle],
    access: Option<&FreeplayRosterAccess<'_>>, unlocked_factions: [bool; 2],
    preferred_side: Option<i32>,
) -> Result<SavedFreeplaySelection, Box<dyn Error>> {
    if preferred_side.is_some_and(|side| !freeplay_faction_unlocked(unlocked_factions, side)) {
        return Err(invalid("the requested FreePlay faction is still locked").into());
    }
    let bytes = fs::read(source)?;
    let run: RunConfig = serde_json::from_slice(&bytes)?;
    if saved.schema_version != 3 || !can_archive_named_freeplay_level(&run) ||
        uses_fish_tank_score(&run)
    {
        return Ok(SavedFreeplaySelection::Original);
    }
    if saved.source_sha256 != format!("{:x}", Sha256::digest(&bytes)) {
        return Err(invalid("saved FreePlay setup changed since it was recorded").into());
    }
    let level = &run.levels[0];
    let root = source.parent().ok_or_else(|| invalid("saved level has no asset directory"))?;
    let mut draft = SavedFreeplayVariant {
        run: serde_json::from_slice(&bytes)?,
        assets: capture_saved_freeplay_assets(root, &run, saved)?,
    };
    if preferred_side.is_none() && unlocked_factions != [true; 2] {
        let assets = load_frozen_freeplay_stage(&run, &draft.assets)?;
        let scene = parse_frozen_freeplay_scene(&draft, level, &assets)?;
        let commander = level.freeplay_commander_side.or_else(|| authored_freeplay_side(&scene));
        if commander.is_some_and(|side| !freeplay_faction_unlocked(unlocked_factions, side)) {
            return Err(invalid("the saved FreePlay level's faction is still locked").into());
        }
    }
    if let Some(access) = access {
        if let Some(owned) = unity_freeplay::choose_owned_saved_deployment(&draft, &saved.name, access, preferred_side)? {
            return Ok(owned);
        }
    }
    // A frozen or edited copy never reuses the archived owned hull IDs.
    draft.detach_owned_fleet();
    if let Some(side) = preferred_side {
        if run.episodes_per_world != 1 {
            return Err(invalid("saved faction switching requires the original standalone battle").into());
        }
        let assets = load_frozen_freeplay_stage(&run, &draft.assets)?;
        let scene = parse_frozen_freeplay_scene(&draft, level, &assets)?;
        set_saved_freeplay_commander(&mut draft, &scene, &assets, side)?;
        return Ok(SavedFreeplaySelection::Variant(draft));
    }
    match choose_freeplay_rosters(&mut draft, &saved.name, fleets,
        FreeplayRosterUse::Battle { commander_switch: unlocked_factions == [true; 2], save_draft: None })?
    {
        None => Ok(SavedFreeplaySelection::Cancelled),
        Some(true) => Ok(SavedFreeplaySelection::Variant(draft)),
        Some(false) => {
            if format!("{:x}", Sha256::digest(fs::read(source)?)) != saved.source_sha256 ||
                native_start_asset_digests(source, &run)? != saved.assets_sha256
            {
                return Err(invalid("saved FreePlay setup changed while choosing squads").into());
            }
            if run.imported_freeplay_fleet.is_some() {
                Ok(SavedFreeplaySelection::Variant(draft))
            } else {
                Ok(SavedFreeplaySelection::Original)
            }
        }
    }
}

#[cfg(feature = "client")]
#[derive(Clone, Copy)]
enum FreeplayRosterUse<'a> {
    Battle { commander_switch: bool, save_draft: Option<&'a Path> },
    Training,
}

#[cfg(feature = "client")]
fn choose_freeplay_rosters(
    draft: &mut SavedFreeplayVariant, name: &str, fleets: &[&recorded_library::RecordedBattle],
    purpose: FreeplayRosterUse<'_>,
) -> Result<Option<bool>, Box<dyn Error>> {
    use bees_host::presentation::{enter_freeplay_level_name, select_library_list, BattleMenuRow};

    let (commander_switch, save_draft) = match purpose {
        FreeplayRosterUse::Battle { commander_switch, save_draft } => (commander_switch, save_draft),
        FreeplayRosterUse::Training => (false, None),
    };

    let run: RunConfig = serde_json::from_value(draft.run.clone())?;
    let level = &run.levels[0];
    let assets = load_frozen_freeplay_stage(&run, &draft.assets)?;
    let scene = parse_frozen_freeplay_scene(draft, level, &assets)?;
    if !allows_freeplay_deployment(level, &scene) {
        return Ok(Some(false));
    }
    let authored_side = authored_freeplay_side(&scene);
    let player = authored_side.or_else(|| level.freeplay_deployment.as_ref().map(|plan| plan.side))
        .or_else(|| level.supply_capacity.map(|cap| cap.player_side))
        .unwrap_or(scene.gameplay_sides()[1]);
    let opponent = (run.episodes_per_world == 1 && authored_side.is_some() &&
        env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_none() && allows_freeplay_faction_switch(level, &scene)).then(||
        scene.gameplay_sides().into_iter().find(|&side| side != player)).flatten();
    let faction_name = |side| if side == scene.gameplay_sides()[0] { "Bees" } else { "Humans" };
    let original_commander = level.freeplay_commander_side.unwrap_or(player);
    let mut commander = original_commander;
    let mut factions = vec![(FreeplayFleetSlot::Player, player)];
    if let Some(side) = opponent {
        factions.push((FreeplayFleetSlot::Opponent, side));
    }
    factions.sort_by_key(|&(_, side)| side != commander);
    let factions = factions.into_iter().map(|(slot, side)| {
        let count = scene.freeplay_squad_pool(side, slot == FreeplayFleetSlot::Opponent).len();
        (slot, side, count)
    }).collect::<Vec<_>>();

    let mut selected = 0_usize;
    let mut roster_changed = false;
    let mut launch_failed = false;
    let mut saved_name = None::<String>;
    loop {
        let changed = roster_changed || commander != original_commander;
        let switch_to = opponent.filter(|_| commander_switch)
            .map(|side| if commander == player { side } else { player });
        let mut options = Vec::new();
        for &(slot, side, count) in &factions {
            let has_donor = draft.run["levels"][0][slot.field()]["donor"].is_object();
            if count > 1 || has_donor {
                options.push((slot, side, false, format!("Choose {} squads", faction_name(side))));
            }
            if count != 0 && !fleets.is_empty() {
                options.push((slot, side, true, format!("Import {} squads", faction_name(side))));
            }
        }
        if options.is_empty() && switch_to.is_none() && save_draft.is_none() {
            return Ok(Some(changed));
        }
        let play = match purpose {
            FreeplayRosterUse::Battle { .. } => format!("Start battle as {}", faction_name(commander)),
            FreeplayRosterUse::Training => "Use these squads for training".to_owned(),
        };
        let status = if roster_changed { "  [Using edited fleets]" } else { "" };
        let switch_label = switch_to.map(|side| format!("Command the {}", faction_name(side)));
        let mut rows = std::iter::once(BattleMenuRow { title: &play, status, unlocked: true })
            .chain(options.iter().map(|(_, side, _, title)| BattleMenuRow {
                title, status: if *side == commander { "  [Your faction]" } else { "  [Opposition]" },
                unlocked: true,
            })).collect::<Vec<_>>();
        if let Some(title) = &switch_label {
            rows.push(BattleMenuRow { title, status: "", unlocked: true });
        }
        let save_status = saved_name.as_ref().map(|name| format!("  [Saved: {name}]"));
        let save_index = save_draft.map(|_| {
            let index = rows.len();
            rows.push(BattleMenuRow {
                title: "Save as named FreePlay level",
                status: save_status.as_deref().unwrap_or(""),
                unlocked: true,
            });
            index
        });
        selected = selected.min(rows.len() - 1);
        let Some(choice) = select_library_list(name, &rows, &mut selected, launch_failed)? else {
            return Ok(None);
        };
        if choice == 0 {
            return Ok(Some(changed));
        }
        if let Some(side) = switch_to.filter(|_| choice == options.len() + 1) {
            match set_saved_freeplay_commander(draft, &scene, &assets, side) {
                Ok(()) => {
                    commander = side;
                    saved_name = None;
                    selected = 0;
                    launch_failed = false;
                }
                Err(error) => {
                    eprintln!("Could not command the {}: {error}", faction_name(side));
                    launch_failed = true;
                }
            }
            continue;
        }
        if let Some(root) = save_draft.filter(|_| save_index == Some(choice)) {
            let initial = saved_name.as_deref().unwrap_or(name);
            if let Some(level_name) = enter_freeplay_level_name(initial)? {
                match publish_portable_freeplay(root, &level_name, draft.clone()) {
                    Ok(path) => {
                        println!("{}", json!({
                            "kind": "native_authored_freeplay_level_saved",
                            "name": level_name, "manifest": path,
                        }));
                        saved_name = Some(level_name);
                        launch_failed = false;
                    }
                    Err(error) => {
                        eprintln!("Could not save FreePlay Level: {error}");
                        launch_failed = true;
                    }
                }
            }
            continue;
        }
        let (slot, side, replace, _) = options[choice - 1];
        let title = format!("{name} | {} squads", faction_name(side));
        match edit_saved_freeplay_roster(draft, &scene, &assets, slot, side, replace, &title, fleets) {
            Ok(edited) => {
                roster_changed |= edited;
                launch_failed = false;
                if edited {
                    saved_name = None;
                    selected = 0;
                }
            }
            Err(error) => {
                eprintln!("Could not edit {} squads: {error}", faction_name(side));
                launch_failed = true;
            }
        }
    }
}

#[cfg(feature = "client")]
fn edit_saved_freeplay_roster(
    draft: &mut SavedFreeplayVariant, scene: &NativePhysicalScene, assets: &NativeSceneAssets,
    slot: FreeplayFleetSlot, side: i32, replace_fleet_source: bool, title: &str,
    fleets: &[&recorded_library::RecordedBattle],
) -> Result<bool, Box<dyn Error>> {
    use bees_host::presentation::{choose_freeplay_squads, select_library, BattleMenuRow,
        FreeplayFormationSlot, FreeplaySquadRow};
    let level: LevelConfig = serde_json::from_value(draft.run["levels"][0].clone())?;
    let opposing = slot == FreeplayFleetSlot::Opponent;
    let previous = slot.deployment(&level);
    let previous_donor = previous.and_then(|deployment| deployment.donor.as_ref());
    let candidates = scene.freeplay_squad_pool(side, opposing);
    let chosen = previous.map(|deployment| deployment.squads.clone())
        .unwrap_or_else(|| candidates.iter().map(|squad| squad.item_id).collect());
    let mut retained_fleets = Vec::new();
    for (other_slot, plan) in freeplay_donor_assets(&level).filter(|(other, _)| *other != slot) {
        let bytes = draft.asset(Path::new(other_slot.asset().1))?;
        let other_side = other_slot.deployment(&level).expect("retained fleet has a deployment").side;
        let fleet = parse_freeplay_donor(bytes, plan, other_side, assets)?;
        retained_fleets.push((other_slot, fleet));
    }
    let borrowed = if replace_fleet_source {
        let mut selection = 0;
        let rows = fleets.iter().map(|fleet| BattleMenuRow {
            title: &fleet.title, status: "", unlocked: true,
        }).collect::<Vec<_>>();
        let Some(index) = select_library(&rows, &mut selection, false)? else {
            return Ok(false);
        };
        let fleet = fleets[index];
        let recorded_library::RecordedSource::QuickBattle(fleet_source) = &fleet.source else {
            return Err(invalid("selected fleet has no authored setup").into());
        };
        let current = QuickBattleStart::capture(fleet_source, false)?
            .ok_or_else(|| invalid("selected fleet has no recoverable setup"))?;
        let folder = fleet.quick_battle_folder()
            .ok_or_else(|| invalid("selected fleet has no numbered archive"))?;
        let prior = QuickBattleStart::load(&folder.join("native-quick-battle-start.json"))?;
        if current.source_sha256 != prior.source_sha256 ||
            current.assets_sha256 != prior.assets_sha256
        {
            return Err(invalid("selected fleet's source no longer matches its archive").into());
        }
        let config_bytes = fs::read(fleet_source)?;
        if format!("{:x}", Sha256::digest(&config_bytes)) != current.source_sha256 {
            return Err(invalid("selected fleet changed while opening its source").into());
        }
        let fleet_run: RunConfig = serde_json::from_slice(&config_bytes)?;
        if !can_archive_named_freeplay_level(&fleet_run) ||
            FreeplayFleetSlot::ALL.into_iter().any(|slot| slot.deployment(&fleet_run.levels[0]).is_some()) ||
            fleet_run.levels[0].freeplay_commander_side.is_some()
        {
            return Err(invalid("select a standalone authored fleet skirmish").into());
        }
        let fleet_root = fleet_source.parent().ok_or_else(|| invalid("fleet has no asset directory"))?;
        let fleet_bytes = fs::read(resolve(fleet_root, &fleet_run.levels[0].scene))?;
        let plan = FreeplayDonor {
            sha256: current.assets_sha256.as_ref().and_then(|assets| assets.get("scene:0"))
                .ok_or_else(|| invalid("selected fleet lacks its pinned scene hash"))?.clone(),
            squads: Vec::new(),
            layout: fleet_run.levels[0].native_layout.clone(),
        };
        let fleet_scene = parse_freeplay_donor(&fleet_bytes, &plan, side, assets)?;
        Some((fleet_bytes, plan, fleet_scene))
    } else if let Some(plan) = previous_donor {
        let fleet_bytes = draft.asset(Path::new(slot.asset().1))?.to_vec();
        let fleet_scene = parse_freeplay_donor(&fleet_bytes, plan, side, assets)?;
        Some((fleet_bytes, plan.clone(), fleet_scene))
    } else { None };
    let ship_catalog = assets.ship_catalog();
    let rows_for = |fleet: &NativePhysicalScene, imported: bool| {
        let ships = fleet.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        fleet.freeplay_squad_pool(side, opposing && !imported).into_iter().map(|squad| {
            let living = squad.members.iter().filter_map(|id| ships.get(id))
                .filter(|ship| !ship.vitals.is_dead()).collect::<Vec<_>>();
            let name = living.first().and_then(|ship|
                ship_catalog.by_type(ship.ship_type)).map_or("Squad", |ship| ship.name.as_str());
            let number = squad.hotkey_number.unwrap_or(0);
            let supply = living.iter().map(|ship| u64::try_from(ship.vitals.max_tsv()).unwrap_or(0))
                .fold(0_u64, u64::saturating_add);
            let origin = if imported { "Other fleet" } else { "Saved level" };
            let row = FreeplaySquadRow {
                item_id: if imported { -squad.item_id } else { squad.item_id },
                supply,
                required: false,
                deployed: if imported {
                    replace_fleet_source || previous_donor.is_some_and(|plan| plan.squads.contains(&squad.item_id))
                } else {
                    !replace_fleet_source && chosen.contains(&squad.item_id)
                },
                label: format!("{origin}  |  {name} squad {number}  |  {} ships  |  {supply} TSV", living.len()),
            };
            let formation = living.iter().map(|ship| {
                let kind = ship_catalog.by_type(ship.ship_type)?;
                let position = fleet.authored_formation_offset(ship.entity_id)?;
                let footprint = ship_catalog.sprite_size(ship.ship_type)?;
                let hull = ship.fleet_ship_id.map_or_else(|| kind.name.clone(),
                    |id| format!("{}  #{id}", kind.name));
                Some(FreeplayFormationSlot {
                    hull, ship_type: ship.ship_type, offset: [position.x, position.y],
                    footprint: [footprint.x, footprint.y], vacant: false,
                })
            }).collect::<Option<Vec<_>>>().unwrap_or_default();
            (row, formation)
        }).unzip::<_, _, Vec<_>, Vec<_>>()
    };
    let (mut squads, mut formations) = rows_for(scene, false);
    if let Some((_, _, fleet)) = &borrowed {
        let (imported, imported_formations) = rows_for(fleet, true);
        if imported.is_empty() {
            return Err(invalid("selected fleet has no player squads for the saved map's faction").into());
        }
        squads.extend(imported);
        formations.extend(imported_formations);
    }
    let base_ship_ids = candidates.iter().flat_map(|squad| squad.members.iter().copied())
        .collect::<HashSet<_>>();
    let base_supply = scene.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) if base_ship_ids.contains(&ship.entity_id) &&
            !ship.vitals.is_dead() => u64::try_from(ship.vitals.max_tsv()).ok(),
        _ => None,
    }).fold(0_u64, u64::saturating_add);
    let fixed_supply = starting_fleet_supply(scene, side)?.saturating_sub(base_supply);
    let cap_for = |deployment: &FreeplayDeployment| level.supply_capacity.map(|mut cap| {
        if !opposing && deployment.donor.is_some() && cap.player_side == side {
            cap.basis = SupplyCapacityBasis::StartingFleet;
        }
        cap
    });
    let cap = level.supply_capacity.filter(|capacity| opposing || capacity.player_side == side)
        .map(|capacity| capacity.max_tsv);
    let make_deployment = |picked: &[i64]| {
        // Opposite signed keys are a picker detail. The stored plan keeps
        // both source identity spaces separate and uses their original IDs.
        let squads = picked.iter().copied().filter(|&id| id > 0).collect();
        let imported = picked.iter().copied().filter(|&id| id < 0)
            .map(|id| -id).collect::<Vec<_>>();
        let donor = borrowed.as_ref().filter(|_| !imported.is_empty()).map(|(_, template, _)| {
            let mut plan = template.clone();
            plan.squads = imported;
            plan
        });
        FreeplayDeployment { side, squads, donor }
    };
    let mut highest_squad = 0;
    let picked = choose_freeplay_squads(title, &mut squads, &formations, fixed_supply, cap, |picked| {
        let deployment = make_deployment(picked);
        let mut selected_scene = (*scene).clone();
        let plans = FreeplayFleetSlot::ALL.map(|candidate| {
            if candidate == slot { Some(&deployment) } else { candidate.deployment(&level) }
        });
        apply_freeplay_deployments(&level, &mut selected_scene, assets, plans, |candidate, _, _| {
            if candidate == slot {
                borrowed.as_ref().map(|(_, _, fleet)| std::borrow::Cow::Borrowed(fleet))
            } else {
                retained_fleets.iter().find(|(slot, _)| *slot == candidate)
                    .map(|(_, fleet)| std::borrow::Cow::Borrowed(fleet))
            }.ok_or_else(|| invalid("missing saved fleet"))
        }).and_then(|_| {
            if let Some(capacity) = cap_for(&deployment) {
                validate_source_supply_capacity(&selected_scene, capacity)?;
                if let Some(plan) = plans[1] {
                    validate_source_supply_capacity(&selected_scene, SourceSupplyCapacity {
                        player_side: plan.side, basis: SupplyCapacityBasis::StartingFleet, ..capacity
                    })?;
                }
            }
            let commander = effective_freeplay_commander(&level, scene, plans[1]);
            if let Some(side) = commander {
                selected_scene.set_freeplay_commander(side)
                    .map_err(|error| contextual("saved FreePlay commander", error))?;
            }
            highest_squad = selected_scene.source_squads.iter()
                .map(|squad| squad.item_id).max().unwrap_or(0);
            Ok(())
        }).map_err(|error| error.to_string())
    })?;
    let Some(squads) = picked else { return Ok(false); };
    let deployed = make_deployment(&squads);
    if !replace_fleet_source && deployed.squads == chosen &&
        deployed.donor.as_ref().map(|plan| &plan.squads) == previous_donor.map(|plan| &plan.squads)
    {
        return Ok(false);
    }
    let next_squad = draft.run["next_squad_item_id"].as_i64()
        .ok_or_else(|| invalid("missing saved FreePlay squad allocator"))?;
    if highest_squad >= next_squad {
        draft.run["next_squad_item_id"] = json!(highest_squad.checked_add(1)
            .filter(|&id| id < i64::MAX).ok_or_else(|| invalid("replacement squad IDs exhausted"))?);
    }
    draft.run["levels"][0][slot.field()] = serde_json::to_value(&deployed)?;
    if let Some(capacity) = cap_for(&deployed) {
        draft.run["levels"][0]["supply_capacity"] = serde_json::to_value(capacity)?;
    }
    draft.set_donor(slot, borrowed.filter(|_| deployed.donor.is_some()).map(|(bytes, _, _)| bytes));
    Ok(true)
}

#[cfg(feature = "client")]
fn parse_frozen_freeplay_scene(
    draft: &SavedFreeplayVariant, level: &LevelConfig, assets: &NativeSceneAssets,
) -> io::Result<NativePhysicalScene> {
    let json = std::str::from_utf8(draft.asset(&level.scene)?)
        .map_err(|error| contextual("saved level UTF-8", error))?;
    let mut scene = NativePhysicalScene::parse_scene_with_assets(json, assets)
        .map_err(|error| contextual("saved level scene", error))?;
    if let Some(layout) = &level.native_layout {
        scene.apply_native_layout(layout, assets.box_catalog(), assets.polygon_catalog())
            .map_err(|error| contextual("saved level layout", error))?;
    }
    Ok(scene)
}

#[cfg(feature = "client")]
fn set_saved_freeplay_commander(
    draft: &mut SavedFreeplayVariant, original: &NativePhysicalScene, assets: &NativeSceneAssets,
    side: i32,
) -> io::Result<()> {
    let mut level: LevelConfig = serde_json::from_value(draft.run["levels"][0].clone())?;
    let mut scene = (*original).clone();
    let plans = [level.freeplay_deployment.as_ref(), level.freeplay_opponent_deployment.as_ref()];
    if plans.iter().any(|plan| plan.is_some()) {
        let retired = apply_freeplay_deployments(&level, &mut scene, assets, plans, |slot, side, plan| {
            parse_freeplay_donor(draft.asset(Path::new(slot.asset().1))?, plan, side, assets)
                .map(std::borrow::Cow::Owned)
        })?;
        level.scripted_queues.retain(|queue| !retired.contains(&queue.squad_item_id));
    }
    apply_freeplay_commander(&mut level, &mut scene, side)?;
    let output_level = draft.run["levels"][0].as_object_mut()
        .ok_or_else(|| invalid("saved FreePlay source has no level object"))?;
    if authored_freeplay_side(original) == Some(side) {
        output_level.remove("freeplay_commander_side");
    } else {
        output_level.insert("freeplay_commander_side".to_owned(), json!(side));
    }
    Ok(())
}

#[cfg(feature = "client")]
fn write_freeplay_battle_source(folder: &Path, variant: &SavedFreeplayVariant)
    -> Result<PathBuf, Box<dyn Error>>
{
    for (relative, bytes) in &variant.assets {
        let path = replay_asset_path(folder, relative, true)?
            .ok_or_else(|| invalid("unsafe saved-level asset path"))?;
        bees_host::checkpoint_file::persist_new_bytes(&path, bytes)
            .map_err(|error| contextual("saved-level battle asset", error))?;
    }
    let source = folder.join("replay-source-run.json");
    persist_new_json(&source, &variant.run)
        .map_err(|error| contextual("saved-level battle source", error))?;
    Ok(source)
}

#[cfg(feature = "client")]
fn stage_saved_freeplay_deployment(
    save_root: &Path, variant: SavedFreeplayVariant,
) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let output = new_library_battle_output(save_root, SAVED_FREEPLAY_ROSTER_GAME_ID)?;
    let folder = output.parent().expect("allocated saved FreePlay battle folder");
    let source = write_freeplay_battle_source(folder, &variant)?;
    let start = QuickBattleStart::capture(&source, false)?
        .ok_or_else(|| invalid("saved-level deployment requires host recovery"))?;
    save_native_quick_battle_start(&output, &start)?;
    println!("{}", json!({
        "kind": "native_saved_freeplay_deployment_archived",
        "source": source, "run": output,
        "deployment": variant.run["levels"][0][FreeplayFleetSlot::Player.field()],
        "opponent_deployment": variant.run["levels"][0][FreeplayFleetSlot::Opponent.field()],
    }));
    Ok((source, output))
}

#[cfg(feature = "client")]
fn run_squad_practice(save_root: &Path, variant: SavedFreeplayVariant)
    -> Result<(), Box<dyn Error>>
{
    if env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some() {
        return Err(invalid("squad practice is a local battle").into());
    }
    let scratch = NativeUnsavedRounds::create()?;
    let source = write_freeplay_battle_source(&scratch.0, &variant)?;
    run_session_with_queen_access(
        &source, true, true, Some(scratch.0.join("run")), None, None, None,
        None, None, &OriginalGameSources::default(), NativeRoundArchive::Practice(save_root),
    )
}

#[cfg(feature = "client")]
fn latest_library_battle_number(root: &Path) -> io::Result<u64> {
    let mut latest = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Some(number) = entry.file_name().to_str().and_then(|name| {
            let digits = name.strip_prefix("battle-")?;
            digits.bytes().all(|value| value.is_ascii_digit())
                .then(|| digits.parse::<u64>().ok()).flatten()
        }) {
            latest = latest.max(number);
        }
    }
    Ok(latest)
}

#[cfg(feature = "client")]
fn new_library_battle_output(save_root: &Path, game_id: &str)
    -> Result<PathBuf, Box<dyn Error>> {
    let root = save_root.join("battles").join(game_id);
    fs::create_dir_all(&root)?;
    let mut number = latest_library_battle_number(&root)?;
    loop {
        number = number.checked_add(1)
            .ok_or_else(|| invalid("quick battle count exhausted"))?;
        let dir = root.join(format!("battle-{number:06}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir.join("run")),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum NativeBattleScoreMode {
    Freeplay,
    FishTank,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NativeFreeplayTotals {
    bees: u64,
    humans: u64,
    draws: u64,
}

impl NativeFreeplayTotals {
    fn merge(&mut self, other: Self) {
        self.bees = self.bees.saturating_add(other.bees);
        self.humans = self.humans.saturating_add(other.humans);
        self.draws = self.draws.saturating_add(other.draws);
    }

    fn include_imported(&mut self, progress: &UnityLibraryProgress) {
        self.bees = self.bees.saturating_add(u64::from(progress.freeplay_bee_wins));
        self.humans = self.humans.saturating_add(u64::from(progress.freeplay_human_wins));
    }

    #[cfg(feature = "client")]
    fn since_reset(mut self, previous: Self) -> Self {
        self.bees = self.bees.saturating_sub(previous.bees);
        self.humans = self.humans.saturating_sub(previous.humans);
        self.draws = self.draws.saturating_sub(previous.draws);
        self
    }
}

/// Project match history from committed results rather than keeping a
/// second mutable record of faction wins.
#[derive(Default)]
struct NativeArchivedMatchHistory {
    played: u64,
    human_wins: u64,
    bee_wins: u64,
    draws: u64,
    player_score: i64,
    score_complete: bool,
    freeplay: NativeFreeplayTotals,
}

impl NativeArchivedMatchHistory {
    fn read_run(&mut self, run: &Path, fish_tank: bool, nested_rematch: bool)
        -> Result<(), Box<dyn Error>>
    {
        if !fs::symlink_metadata(run).is_ok_and(|meta| meta.file_type().is_dir()) {
            return Ok(());
        }
        let receipt = run.join("rollout-summary.json");
        if !fs::symlink_metadata(&receipt).is_ok_and(|meta| meta.file_type().is_file()) {
            return Ok(());
        }
        let summary: Value = match serde_json::from_slice(&fs::read(&receipt)?) {
            Ok(summary) => summary,
            Err(error) => {
                eprintln!("Skipping unreadable native battle result {}: {error}", receipt.display());
                return Ok(());
            }
        };
        let playback = summary.get("player_input_playback").and_then(Value::as_bool);
        let mode = summary.get("battle_score_mode");
        let expected_mode = if fish_tank { "fish_tank" } else { "freeplay" };
        if summary["kind"] != "run_final" || playback == Some(true) ||
            (nested_rematch && playback != Some(false)) ||
            mode.is_some_and(|mode| mode.as_str() != Some(expected_mode))
        {
            return Ok(());
        }
        if !summary["fish_tank_series"].is_null() {
            if fish_tank {
                if let Some([played, bees, humans, draws]) = archived_fish_tank_series(&summary) {
                    self.played = self.played.saturating_add(played);
                    self.bee_wins = self.bee_wins.saturating_add(bees);
                    self.human_wins = self.human_wins.saturating_add(humans);
                    self.draws = self.draws.saturating_add(draws);
                }
            }
            return Ok(());
        }
        if !summary["failed_window"].is_null() ||
            summary["cleanup_errors"] != json!([]) || summary["user_closed"] != false
        {
            return Ok(());
        }
        let result = &summary["battle_terminal_receipt"];
        if result["kind"] != "battle_result" || result["protocol"] != 1 {
            return Ok(());
        }
        let winner = result["winner_side"].as_u64();
        if !(result["winner_side"].is_null() || winner.is_some()) {
            return Ok(());
        }
        let bee = summary["battle_factions"]["bee_side"].as_u64();
        let human = summary["battle_factions"]["human_side"].as_u64();
        if !matches!((bee, human), (Some(1), Some(2)) | (Some(2), Some(1))) {
            return Ok(());
        }
        let score = summary["player_score"].as_i64();
        // Older archives omitted the mode. An owned score in an ordinary
        // local/LAN battle is positive evidence of FreePlay. A bare
        // side result could also have come from a benchmark or spectator.
        let freeplay = !fish_tank && (mode.is_some() ||
            (score.is_some() && summary["campaign_outcome"].is_null() &&
                result["campaign_mission"].is_null()));
        match winner {
            Some(side) if Some(side) == human => {
                self.human_wins = self.human_wins.saturating_add(1);
                if freeplay { self.freeplay.humans = self.freeplay.humans.saturating_add(1); }
            }
            Some(side) if Some(side) == bee => {
                self.bee_wins = self.bee_wins.saturating_add(1);
                if freeplay { self.freeplay.bees = self.freeplay.bees.saturating_add(1); }
            }
            None => {
                self.draws = self.draws.saturating_add(1);
                if freeplay { self.freeplay.draws = self.freeplay.draws.saturating_add(1); }
            }
            _ => return Ok(()),
        }
        self.played = self.played.saturating_add(1);
        if let Some(delta) = score {
            self.player_score = self.player_score.checked_add(delta)
                .ok_or_else(|| invalid("archived native match score overflow"))?;
        } else {
            self.score_complete = false;
        }
        Ok(())
    }
}

fn archived_library_battle_history(
    root: &Path, fish_tank: bool, skip_battle: Option<&std::ffi::OsStr>,
) -> Result<NativeArchivedMatchHistory, Box<dyn Error>> {
    let mut history = NativeArchivedMatchHistory {
        score_complete: true, ..NativeArchivedMatchHistory::default()
    };
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(history),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(history),
        Err(error) => return Err(error.into()),
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        if skip_battle == Some(name.as_os_str()) { continue; }
        let Some(number) = name.to_str().and_then(|value| value.strip_prefix("battle-"))
        else { continue; };
        if number.len() < 6 || !number.bytes().all(|byte| byte.is_ascii_digit()) ||
            number.parse::<u64>().is_err()
        {
            continue;
        }
        let run = entry.path().join("run");
        if !fs::symlink_metadata(&run).is_ok_and(|meta| meta.file_type().is_dir()) {
            continue;
        }
        history.read_run(&run, fish_tank, false)?;
        if fish_tank { continue; }
        // Older FreePlay launchers and the live Keep Going action write a
        // sibling output beneath the original run for each new round.
        for rematch in fs::read_dir(&run)? {
            let rematch = rematch?;
            if !rematch.file_type()?.is_dir() { continue; }
            let name = rematch.file_name();
            let Some(number) = name.to_str().and_then(|value| value.strip_prefix("replay-"))
            else { continue; };
            if number.len() >= 4 && number.bytes().all(|byte| byte.is_ascii_digit()) &&
                number.parse::<u64>().is_ok()
            {
                history.read_run(&rematch.path(), false, true)?;
            }
        }
    }
    Ok(history)
}

#[cfg(feature = "client")]
fn scan_library_match_history(
    battles: &Path, fish_tank_games: &HashSet<&str>,
) -> Result<(NativeFreeplayTotals, HashMap<std::ffi::OsString, NativeArchivedMatchHistory>),
    Box<dyn Error>>
{
    let mut total = NativeFreeplayTotals::default();
    let mut games = HashMap::new();
    let entries = match fs::symlink_metadata(battles) {
        Ok(meta) if meta.file_type().is_dir() => fs::read_dir(battles)?,
        Ok(_) => return Ok((total, games)),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((total, games)),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue; };
        if id == "fleet-benchmark" || id.starts_with("campaign-replay-") ||
            id.starts_with("challenge-replay-")
        {
            continue;
        }
        let mut history = archived_library_battle_history(
            &entry.path(), fish_tank_games.contains(id), None,
        )?;
        total.merge(std::mem::take(&mut history.freeplay));
        games.insert(name, history);
    }
    Ok((total, games))
}

/// Count only committed episodes from a series, including completed
/// episodes in a run the viewer closed before the final battle.
fn archived_fish_tank_series(summary: &Value) -> Option<[u64; 4]> {
    let series = &summary["fish_tank_series"];
    if series["scope"] != "committed_native_episode_final" { return None; }
    let requested = series["requested_battles"].as_u64()?;
    let played = series["completed_battles"].as_u64()?;
    let mut bees = series["bees_wins"].as_u64()?;
    let mut humans = series["human_wins"].as_u64()?;
    let draws = series["draws"].as_u64()?;
    if !(1..=64).contains(&requested) || played > requested ||
        bees.checked_add(humans)?.checked_add(draws)? != played
    {
        return None;
    }
    let bee_side = summary["battle_factions"]["bee_side"].as_u64()?;
    let human_side = summary["battle_factions"]["human_side"].as_u64()?;
    if !matches!((bee_side, human_side), (1, 2) | (2, 1)) { return None; }
    let counted_sides = &series["faction_sides"];
    if counted_sides.is_null() {
        // Older series summaries labeled raw sides 1 and 2 as Bees and Humans.
        if bee_side == 2 { std::mem::swap(&mut bees, &mut humans); }
    } else if counted_sides["bees"].as_u64() != Some(bee_side) ||
        counted_sides["humans"].as_u64() != Some(human_side)
    {
        return None;
    }
    Some([played, bees, humans, draws])
}

fn numbered_library_battle(output: Option<&Path>) -> Option<(&Path, &std::ffi::OsStr)> {
    let run = output.filter(|path| path.file_name().is_some_and(|name| name == "run"))?;
    let battle = run.parent()?;
    let game = battle.parent()?;
    let battle_name = battle.file_name()?;
    let number = battle_name.to_str()?.strip_prefix("battle-")?;
    (number.len() >= 6 && number.bytes().all(|byte| byte.is_ascii_digit()) &&
        game.parent().and_then(Path::file_name).is_some_and(|name| name == "battles"))
        .then_some((game, battle_name))
}

fn fish_tank_history_before_run(
    output: Option<&Path>,
) -> Result<Option<bees_host::presentation::FishTankScore>, Box<dyn Error>> {
    let Some((game, battle_name)) = numbered_library_battle(output) else { return Ok(None); };
    let score = archived_library_battle_history(game, true, Some(battle_name))?;
    let imported = match game.parent().and_then(Path::parent) {
        Some(root) => UnityLibraryProgress::load(root)?,
        None => UnityLibraryProgress::default(),
    };
    Ok(Some(bees_host::presentation::FishTankScore {
        bees: score.bee_wins.saturating_add(u64::from(imported.fish_tank_bee_wins)),
        humans: score.human_wins.saturating_add(u64::from(imported.fish_tank_human_wins)),
        draws: score.draws,
    }))
}

/// The library and LAN host both pick a checkpointed quick battle under
/// the same exclusive per-game save owner. A new output remains create-only.
#[cfg(feature = "client")]
fn select_library_quick_battle_output(
    save_root: &Path, game_id: &str, config: &Path, remote_host: bool,
) -> Result<PathBuf, Box<dyn Error>> {
    let start = QuickBattleStart::capture(config, remote_host)?;
    if let Some(start) = &start {
        let root = save_root.join("battles").join(game_id);
        if let Some(output) = recover_native_quick_battle(&root, start)? {
            archive_battle_physics(config, &output)?;
            println!("{}", json!({
                "kind": "native_quick_battle_recovered",
                "source": start.source_config,
                "run": output,
            }));
            return Ok(output);
        }
    }
    stage_library_quick_battle(save_root, game_id, config, start.as_ref())
}

#[cfg(feature = "client")]
fn stage_library_quick_battle(
    save_root: &Path, game_id: &str, config: &Path, start: Option<&QuickBattleStart>,
) -> Result<PathBuf, Box<dyn Error>> {
    let output = new_library_battle_output(save_root, game_id)?;
    archive_battle_physics(config, &output)?;
    if let Some(start) = start {
        save_native_quick_battle_start(&output, start)?;
    }
    Ok(output)
}

/// A physical archive preserves relative paths while keeping every file
/// under the battle folder and away from its own run and receipt files.
fn replay_asset_path(root: &Path, relative: &Path, create: bool) -> io::Result<Option<PathBuf>> {
    use std::path::Component;

    let mut parts = relative.components().peekable();
    let mut path = root.to_owned();
    let mut depth = 0;
    while let Some(Component::Normal(name)) = parts.next() {
        depth += 1;
        let Some(name) = name.to_str() else { return Ok(None) };
        if depth > 8 || name.contains([':', '\\']) ||
            ["results", ".results", "Demonstrations", "Logs", "TrainingHistory~"]
                .iter().any(|reserved| name.eq_ignore_ascii_case(reserved)) ||
            (depth == 1 && ["run", "replay-source-run.json", "campaign-replay-setup.json",
                "native-quick-battle-start.json"].iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved)))
        {
            return Ok(None);
        }
        path.push(name);
        if parts.peek().is_none() {
            return Ok(Some(path));
        }
        if create {
            match fs::create_dir(&path) {
                Ok(()) => {},
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {},
                Err(error) => return Err(error),
            }
        }
        if !fs::symlink_metadata(&path)?.file_type().is_dir() {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Archive the exact one-Level RunConfig and its relative physical files
/// before the first tick. Byte copies preserve the trace identities.
/// External model or HiveMind games keep their original pinned paths.
fn archive_battle_physics(
    config:&Path,output:&Path,
) -> Result<bool, Box<dyn Error>> {
    let run_meta=fs::symlink_metadata(config)?;
    if !run_meta.file_type().is_file() || run_meta.len()>1024*1024 {
        return Ok(false);
    }
    let run_bytes=fs::read(config)?;
    let run:RunConfig=serde_json::from_slice(&run_bytes)?;
    let has_legacy_stage = run.collision_matrix.is_some() && run.stage_palette.is_some();
    let has_inline_stage = run.native_stage.is_some() &&
        run.collision_matrix.is_none() && run.stage_palette.is_none();
    if run.levels.len() != 1 ||
        !(has_inline_stage || (has_legacy_stage && run.native_stage.is_none())) ||
        run.model_manifest.is_some() || !run.model_updates.is_empty() ||
        run.hivemind.is_some() || run.python.is_some() || run.policy_worker.is_some() ||
        !run.recover_notifications.is_empty() || !run.recover_outcome_journals.is_empty()
    {
        return Ok(false);
    }
    let parent = config.parent().ok_or_else(||
        invalid("recorded game source has no physical asset directory"))?;
    let mut assets = Vec::new();
    let donors = freeplay_donor_assets(&run.levels[0])
        .map(|(slot, _)| Path::new(slot.asset().1));
    let career = run.imported_freeplay_fleet.as_ref()
        .and_then(|tracking| tracking.inspection_sha256.as_ref())
        .map(|_| Path::new(FREEPLAY_CAREER_ASSET));
    for asset in std::iter::once(run.levels[0].scene.as_path())
        .chain(run.collision_matrix.as_deref()).chain(run.stage_palette.as_deref()).chain(donors).chain(career)
    {
        // Keep the relative layout so replay hashes see the unchanged run.
        let Some(source) = replay_asset_path(parent, asset, false)? else {
            return Ok(false);
        };
        let metadata = fs::symlink_metadata(&source)?;
        let limit = if Some(asset) == career { FREEPLAY_CAREER_LIMIT } else { 4 * 1024 * 1024 };
        if !metadata.file_type().is_file() || metadata.len() > limit {
            return Ok(false);
        }
        assets.push((asset, fs::read(source)?));
    }
    let saved=output.parent().ok_or_else(||
        invalid("recorded game has no numbered archive"))?;
    let persist=|target:&Path,bytes:&[u8]|->Result<(),Box<dyn Error>> {
        match bees_host::checkpoint_file::persist_new_bytes(target,bytes) {
            Ok(())=>Ok(()),
            Err(bees_host::checkpoint_file::CheckpointFileError::Io(error))
                if error.kind()==ErrorKind::AlreadyExists =>{
                let meta=fs::symlink_metadata(target)?;
                if meta.file_type().is_file() && fs::read(target)?==bytes {
                    Ok(())
                } else {
                    Err(invalid("original native replay source archive changed").into())
                }
            },
            Err(error)=>Err(invalid(format!(
                "could not freeze original native replay source: {error:?}"
            )).into()),
        }
    };
    // Physical inputs first, run last as the archive's presence marker.
    // An interrupted write can resume from identical source bytes.
    for (name, bytes) in assets {
        let target = replay_asset_path(saved, name, true)?
            .ok_or_else(|| invalid("unsafe native replay asset destination"))?;
        persist(&target, &bytes)?;
    }
    persist(&saved.join("replay-source-run.json"),&run_bytes)?;
    Ok(true)
}

#[cfg(feature = "client")]
fn stage_repeat_library_battle(
    config: &Path, prior_output: &Path, archive: NativeRoundArchive<'_>, start: Option<&QuickBattleStart>,
) -> Result<PathBuf, Box<dyn Error>> {
    let (game, _) = numbered_library_battle(Some(prior_output))
        .ok_or_else(|| invalid("expected a numbered library battle"))?;
    let root = game.parent().and_then(Path::parent)
        .ok_or_else(|| invalid("quick battle has no library save root"))?;
    let game_id = game.file_name().and_then(|name| name.to_str())
        .ok_or_else(|| invalid("quick battle has no library identity"))?;
    if matches!(archive, NativeRoundArchive::GeneratedBattle) ||
        (matches!(archive, NativeRoundArchive::SavedFreeplay { .. }) && game_id == SAVED_FREEPLAY_ROSTER_GAME_ID)
    {
        let start = start.ok_or_else(|| invalid("generated rematch requires a frozen battle source"))?;
        stage_generated_library_round(root, game_id, start)
    } else {
        stage_library_quick_battle(root, game_id, config, start)
    }
}

#[cfg(feature = "client")]
fn saved_freeplay_edit_source(config: &Path, prior_output: &Path)
    -> Result<SavedFreeplayLevel, Box<dyn Error>>
{
    let folder = prior_output.parent().ok_or_else(|| invalid("missing saved level archive"))?;
    let stored = QuickBattleStart::load(&folder.join("native-quick-battle-start.json"))?;
    let current = QuickBattleStart::capture(config, false)?
        .ok_or_else(|| invalid("saved level lacks its frozen start"))?;
    let same_source = current.source_config == stored.source_config || folder.parent().is_some_and(|game|
        game.file_name().is_some_and(|name| name == SAVED_FREEPLAY_ROSTER_GAME_ID) &&
        generated_round_source(game, &stored).is_ok_and(|source| source == current.source_config));
    if stored.remote_host || !same_source ||
        current.source_sha256 != stored.source_sha256 || current.assets_sha256 != stored.assets_sha256
    {
        return Err(invalid("saved level source changed since the completed battle").into());
    }
    Ok(SavedFreeplayLevel {
        schema_version: 3,
        name: "Saved FreePlay Level".to_owned(),
        source_config: stored.source_config,
        source_sha256: stored.source_sha256,
        assets_sha256: stored.assets_sha256.ok_or_else(|| invalid("saved level lacks asset hashes"))?,
        commander_side: None,
        unity_import_sha256: None,
    })
}

#[cfg(feature = "client")]
fn prepare_owned_freeplay_rematch(
    config: &Path, prior_output: &Path, access: &FreeplayRosterAccess<'_>,
) -> Result<SavedFreeplaySelection, Box<dyn Error>> {
    let folder = prior_output.parent().ok_or_else(|| invalid("missing FreePlay battle archive"))?;
    if config.file_name().is_none_or(|name| name != "replay-source-run.json") ||
        config.parent().map(Path::canonicalize).transpose()? != Some(folder.canonicalize()?)
    {
        return Ok(SavedFreeplaySelection::Original);
    }
    let bytes = fs::read(config)?;
    let run: RunConfig = serde_json::from_slice(&bytes)?;
    let Some(owner) = &run.imported_freeplay_fleet else { return Ok(SavedFreeplaySelection::Original); };
    let saved = saved_freeplay_edit_source(config, prior_output)?;
    if saved.source_sha256 != format!("{:x}", Sha256::digest(&bytes)) {
        return Err(invalid("FreePlay setup changed while preparing its rematch").into());
    }
    let draft = SavedFreeplayVariant {
        run: serde_json::from_slice(&bytes)?,
        assets: capture_saved_freeplay_assets(folder, &run, &saved)?,
    };
    unity_freeplay::choose_owned_freeplay_rematch(folder, draft, access, owner)
}

#[cfg(feature = "client")]
fn run_library_quick_battle(
    save_root: &Path, game_id: &str, config: &Path,
    original_queen: Option<&Value>, original_factory: Option<&Value>,
    sources: &OriginalGameSources, round_archive: NativeRoundArchive<'_>,
) -> Result<(), Box<dyn Error>> {
    run_library_quick_battle_with_freeplay(
        save_root, game_id, config, original_queen, original_factory, sources, round_archive, None,
    )
}

#[cfg(feature = "client")]
fn run_library_quick_battle_with_freeplay(
    save_root: &Path, game_id: &str, config: &Path,
    original_queen: Option<&Value>, original_factory: Option<&Value>,
    sources: &OriginalGameSources, round_archive: NativeRoundArchive<'_>,
    freeplay: Option<&FreeplayRosterAccess<'_>>,
) -> Result<(), Box<dyn Error>> {
    let root = save_root.join("battles").join(game_id);
    // Non-checkpointed quick battles remain independent: they can launch
    // in parallel and keep their original replay-recording behavior.
    let _writer = if QuickBattleStart::capture(config, false)?.is_some() {
        Some(battle_catalog::CampaignWriterLease::acquire(&root)?)
    } else { None };
    let output = select_library_quick_battle_output(save_root, game_id, config, false)?;
    run_session_with_freeplay_access(
        config, true, true, Some(output), None, None, None,
        original_queen, original_factory, sources, round_archive, freeplay,
    )
}

/// A generated rematch can share its original numbered battle's frozen
/// scene and model files. Its independent start record still pins the
/// exact source, and the source must belong to the same game directory.
#[cfg(feature = "client")]
fn generated_round_source(game: &Path, start: &QuickBattleStart) -> io::Result<PathBuf> {
    let game = game.canonicalize()?;
    let source = if start.source_config.parent().and_then(Path::parent) == Some(game.as_path()) {
        start.source_config.clone()
    } else if !start.remote_host && start.schema_version == 3 {
        // The archive can move between operating systems. Resolve the old
        // numbered battle within this library, never under its old root.
        let (_, battle) = portable_generated_source(&start.source_config)
            .filter(|(id, _)| game.file_name().and_then(|name| name.to_str()) == Some(*id))
            .ok_or_else(|| invalid("generated battle source is outside its frozen game archive"))?;
        game.join(battle).join("replay-source-run.json")
    } else {
        return Err(invalid("generated battle source is outside its frozen game archive"));
    };
    let battle = source.parent().ok_or_else(|| invalid("generated source has no archive"))?;
    if battle.parent() != Some(game.as_path()) ||
        battle.file_name().and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("battle-"))
            .is_none_or(|number| number.len() < 6 ||
                !number.bytes().all(|byte| byte.is_ascii_digit()) ||
                number.parse::<u64>().is_err()) ||
        source.file_name().is_none_or(|name| name != "replay-source-run.json") ||
        !fs::symlink_metadata(&source)?.file_type().is_file() ||
        source.canonicalize()?.as_path() != source.as_path()
    {
        return Err(invalid("generated battle source is outside its frozen game archive"));
    }
    Ok(source)
}

#[cfg(feature = "client")]
fn stage_generated_library_round(
    save_root: &Path, game_id: &str, start: &QuickBattleStart,
) -> Result<PathBuf, Box<dyn Error>> {
    generated_round_source(&save_root.join("battles").join(game_id), start)?;
    let output = new_library_battle_output(save_root, game_id)?;
    save_native_quick_battle_start(&output, start)?;
    Ok(output)
}

#[cfg(feature = "client")]
fn recorded_generated_round_source(folder: &Path, digests: &mut HashMap<PathBuf, String>)
    -> Option<PathBuf>
{
    let marker = folder.join("native-quick-battle-start.json");
    let meta = fs::symlink_metadata(&marker).ok()?;
    if !meta.file_type().is_file() || meta.len() > 65536 { return None; }
    let start = QuickBattleStart::load(&marker).ok()?;
    let source = generated_round_source(folder.parent()?, &start).ok()?;
    let digest = match digests.entry(source.clone()) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let meta = fs::symlink_metadata(&source).ok()?;
            if meta.len() > 1024 * 1024 { return None; }
            entry.insert(format!("{:x}", Sha256::digest(fs::read(&source).ok()?)))
        }
    };
    (digest.as_str() == start.source_sha256.as_str()).then_some(source)
}

/// Generated fleet/policy matches resume the pinned archived source and
/// the matching local/LAN launch mode through their own World checkpoint.
#[cfg(feature = "client")]
fn recover_generated_library_battle(
    save_root: &Path, game_id: &str, remote_host: bool,
) -> Result<Option<(PathBuf, PathBuf)>, Box<dyn Error>> {
    let directory = save_root.join("battles").join(game_id);
    let mut pending = None;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|value|
            value.strip_prefix("battle-")).filter(|value|
                !value.is_empty() && value.bytes().all(|ch| ch.is_ascii_digit()))
        else { continue };
        if number.parse::<u64>().is_err() { continue; }
        let root = entry.path();
        let run = root.join("run");
        let checkpoint = run.join("native-host-checkpoint.json");
        let saved_path = root.join("native-quick-battle-start.json");
        // A staged source alone is not a launched World, but a persisted
        // start remains authoritative even when startup died pre-checkpoint.
        if !checkpoint.exists() && !saved_path.exists() { continue; }
        if run.is_symlink() || checkpoint.is_symlink() || saved_path.is_symlink() ||
            (checkpoint.exists() && !checkpoint.is_file())
        {
            return Err(invalid("generated battle recovery path is unsafe").into());
        }
        // The saved launch mode is independent of its old scene file.
        // Do not reconcile the opposite (local/LAN) mode's recordings
        // while selecting a new battle for this mode.
        let saved = if saved_path.is_file() {
            let saved = QuickBattleStart::load(&saved_path)?;
            if saved.remote_host != remote_host { continue; }
            Some(saved)
        } else { None };
        // A committed battle no longer needs its generated source. If
        // its original file is missing or its archived contents changed,
        // the terminal receipt still owns the completed game's outcome.
        if terminal_recording::complete_committed_recording(&run)? { continue; }
        // Neither a missing source nor a missing first checkpoint can
        // authorize the replacement of an already-started physical World.
        let saved = saved.ok_or_else(|| invalid(
            "interrupted generated battle has no owned immutable start archive",
        ))?;
        if !checkpoint.is_file() && saved.schema_version < 3 {
            return Err(invalid(
                "older generated battle lacks pinned source assets or its first World checkpoint",
            ).into());
        }
        let source = generated_round_source(&directory, &saved)?;
        let relocated = source != saved.source_config;
        if relocated && format!("{:x}", Sha256::digest(fs::read(&source)?)) != saved.source_sha256 {
            return Err(invalid("relocated battle source does not match its saved identity").into());
        }
        let current = QuickBattleStart::capture(&source, remote_host)?
            .ok_or_else(|| invalid(
                "interrupted generated game no longer enables native World recovery",
            ))?;
        if current.source_config != source ||
            current.source_sha256 != saved.source_sha256
        {
            return Err(invalid(
                "interrupted generated battle cannot resume after its archived source changed",
            ).into());
        }
        if (relocated || !checkpoint.is_file()) && current.assets_sha256 != saved.assets_sha256 {
            return Err(invalid(
                "interrupted generated battle scene, Stage or policy assets do not match the saved start",
            ).into());
        }
        if pending.replace((source, run)).is_some() {
            return Err(invalid(
                "multiple interrupted generated games require explicit completion before a new match",
            ).into());
        }
    }
    // Keep the original archived scene, fleet and source identity. Only
    // its transient pre-checkpoint run output can be reconstructed.
    if let Some((_, run)) = &pending {
        if !run.join("native-host-checkpoint.json").is_file() {
            reset_uncommitted_native_start(run)?;
        }
    }
    Ok(pending)
}

/// One owned archive and the SAME authenticated socket protocol used by
/// live native matches. Both graphical and headless listeners retain the
/// writer lease until all transport polling has stopped.
fn open_native_archived_receipts(
    root: &Path,
) -> Result<(
    battle_catalog::CampaignWriterLease,
    bees_host::remote_play::NativeRemotePlay,
), Box<dyn Error>> {
    let writer = battle_catalog::CampaignWriterLease::acquire(root)?;
    let receipts = archived_native_remote_receipts_from_root(root, None)?;
    if receipts.is_empty() {
        return Err(invalid("no committed native multiplayer receipts for this game").into());
    }
    if env::var_os("BEES_NATIVE_REMOTE_SIDE_TOKENS").is_none() &&
        env::var_os("BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE").is_none() {
        return Err(invalid(
            "archived multiplayer requires authenticated player-side credentials",
        ).into());
    }
    let mut server = bees_host::remote_play::NativeRemotePlay::from_environment(0, true)?
        .ok_or_else(|| invalid("archived multiplayer requires a LAN listen endpoint"))?;
    server.install_archived_receipts(receipts)?;
    server.serve_archived_only();
    Ok((writer, server))
}

/// Serve prior committed terminal receipts as a headless, read-only LAN
/// service. It performs NO physical World steps, policy inference or replay
/// and is suitable for Linux/Windows dedicated server processes with no
/// windowing feature. The operator owns process lifetime; an optional
/// duration bounds scripted deliveries without inventing another scheduler.
fn serve_native_archived_receipts_headless(
    root: &Path, max_seconds: Option<u64>,
) -> Result<(), Box<dyn Error>> {
    let (_writer, mut server) = open_native_archived_receipts(root)?;
    let started = Instant::now();
    println!("{}", json!({
        "kind": "native_multiplayer_archived_delivery_ready",
        "headless": true,
        "max_seconds": max_seconds,
    }));
    while max_seconds.is_none_or(|seconds| started.elapsed().as_secs() < seconds) {
        let _ = server.poll(WorldId(0), 0, &[], None);
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    println!("{}", json!({
        "kind": "native_multiplayer_archived_delivery",
        "headless": true,
        "elapsed_wall_seconds": started.elapsed().as_secs_f64(),
        "measurements": server.measurements(),
    }));
    Ok(())
}

/// The interactive home screen keeps its original visible stop control,
/// but now uses the exact same read-only receipt server initialization
/// as a native headless dedicated host.
#[cfg(feature = "client")]
fn serve_native_archived_receipts(root: &Path) -> Result<(), Box<dyn Error>> {
    use bees_host::presentation::{select_library, BattleMenuRow};
    let (_writer, mut server) = open_native_archived_receipts(root)?;
    let stop = std::sync::atomic::AtomicBool::new(false);
    let (choice, measurements) = std::thread::scope(|scope| {
        let signal = &stop;
        let handler = scope.spawn(move || {
            while !signal.load(Ordering::Relaxed) {
                // Transport-only polling: without a World a remote peer
                // must name a previously committed session to authenticate.
                let _ = server.poll(WorldId(0), 0, &[], None);
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            server.measurements().clone()
        });
        let rows = [BattleMenuRow {
            title: "Stop delivering saved multiplayer results",
            status: "  [LAN listener active]", unlocked: true,
        }];
        let mut selected = 0;
        let choice = select_library(&rows, &mut selected, false);
        stop.store(true, Ordering::Relaxed);
        (choice, handler.join())
    });
    let measurements = measurements
        .map_err(|_| invalid("native archive listener terminated unexpectedly"))?;
    println!("{}", json!({
        "kind": "native_multiplayer_archived_delivery",
        "headless": false,
        "measurements": measurements,
    }));
    choice?;
    Ok(())
}

#[cfg(feature = "client")]
fn read_private_multiplayer_file(path: &Path, max_bytes: u64) -> io::Result<String> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
        return Err(invalid("multiplayer credential must be a private regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid("multiplayer credential must have owner-only permissions"));
        }
    }
    bees_private_permissions::protect_private_file(path)?;
    fs::read_to_string(path)
}

#[cfg(feature = "client")]
fn parse_host_side_tokens(token_map: &str) -> Result<HashMap<String, String>, Box<dyn Error>> {
    let tokens: HashMap<String, String> = serde_json::from_str(token_map)
        .map_err(|_| invalid("invalid multiplayer side-token map"))?;
    if tokens.is_empty() || tokens.len()>2 ||
        tokens.iter().any(|(side, token)|
            !matches!(side.as_str(),"1"|"2") ||
            !(24..=256).contains(&token.len()) ||
            token.chars().any(char::is_control)) ||
        tokens.values().collect::<HashSet<_>>().len()!=tokens.len() {
        return Err(invalid("host must provide unique side 1/2 native multiplayer tokens").into());
    }
    Ok(tokens)
}

#[cfg(feature = "client")]
const GENERATED_HOST_TOKEN_MAP: &str = "multiplayer-invites/host-side-tokens.json";

#[cfg(feature = "client")]
const GENERATED_SINGLE_SIDE_TOKEN_MAPS: [&str; 2] = [
    "multiplayer-invites/host-side-1-tokens.json",
    "multiplayer-invites/host-side-2-tokens.json",
];

#[cfg(feature = "client")]
const GENERATED_SINGLE_SIDE_SPECTATOR_MAPS: [&str; 2] = [
    "multiplayer-invites/host-spectator-side-1-tokens.json",
    "multiplayer-invites/host-spectator-side-2-tokens.json",
];

#[cfg(feature = "client")]
fn prepare_multiplayer_invites(save_root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    use bees_host::checkpoint_file::{persist_new_private_bytes, CheckpointFileError};

    let map = save_root.join(GENERATED_HOST_TOKEN_MAP);
    let directory = map.parent().expect("generated token map has a parent");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if !fs::symlink_metadata(directory)?.file_type().is_dir() ||
        directory.canonicalize()? != save_root.canonicalize()?.join("multiplayer-invites")
    {
        return Err(invalid("multiplayer invite directory must be inside the save directory").into());
    }
    bees_private_permissions::protect_private_directory(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(directory)?.permissions().mode() & 0o077 != 0 {
            return Err(invalid("multiplayer invite directory must have owner-only permissions").into());
        }
    }

    let publish = |path: &Path, bytes: &[u8]| -> Result<(), CheckpointFileError> {
        match persist_new_private_bytes(path, bytes) {
            Err(CheckpointFileError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                bees_private_permissions::protect_private_file(path)?;
                Ok(())
            }
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    };
    if !map.try_exists()? {
        let tokens = new_multiplayer_side_tokens()?;
        let value = json!({"1": tokens[0], "2": tokens[1]});
        publish(&map, &serde_json::to_vec(&value)?)?;
    }

    // The map is the durable authority. If setup was interrupted, rebuild
    // only missing invitations from that same map so existing peers can
    // still reconnect to their original battle.
    let tokens = parse_host_side_tokens(&read_private_multiplayer_file(&map, 2048)?)?;
    for side in ["1", "2"] {
        let token = tokens.get(side)
            .ok_or_else(|| invalid("generated multiplayer credentials require both sides"))?;
        let invite = directory.join(format!("side-{side}.token"));
        if !invite.try_exists()? {
            publish(&invite, token.as_bytes())?;
        }
        if read_private_multiplayer_file(&invite, 512)? != token.as_str() {
            return Err(invalid("existing multiplayer invitation does not match the host map").into());
        }
    }
    // A single-commander hosted battle must not advertise a command
    // credential for its AI faction. Publish derived one-side maps without
    // rotating either original invitation, so future session recovery
    // retains precisely the same authenticated human identity.
    for (index, side) in ["1", "2"].into_iter().enumerate() {
        let token = tokens.get(side)
            .ok_or_else(|| invalid("generated native host has no source side token"))?;
        let derived = directory.join(format!("host-side-{side}-tokens.json"));
        if !derived.try_exists()? {
            let single = std::collections::HashMap::from([
                (side.to_owned(), token.to_owned()),
            ]);
            publish(&derived, &serde_json::to_vec(&single)?)?;
        }
        let saved = parse_host_side_tokens(
            &read_private_multiplayer_file(&derived, 2048)?,
        )?;
        if saved.len() != 1 || saved.get(side) != Some(token) ||
            save_root.join(GENERATED_SINGLE_SIDE_TOKEN_MAPS[index]) != derived
        {
            return Err(invalid(
                "single-commander host mapping differs from durable multiplayer invitation",
            ).into());
        }
    }
    // Read-only viewers have distinct credentials from commanders.
    // Recover incomplete invitations from the one durable spectator map
    // without rotating identities used by already-connected viewers.
    let spectator_map = directory.join("host-spectator-tokens.json");
    if !spectator_map.try_exists()? {
        let viewers = new_multiplayer_side_tokens()?;
        let map = json!({"1": viewers[0], "2": viewers[1]});
        publish(&spectator_map, &serde_json::to_vec(&map)?)?;
    }
    let viewers = parse_host_side_tokens(
        &read_private_multiplayer_file(&spectator_map, 2048)?,
    )?;
    if viewers.len() != 2 || viewers.values().any(|view_token|
        tokens.values().any(|commander_token| commander_token == view_token))
    {
        return Err(invalid("read-only spectator identities must be complete and distinct from commanders").into());
    }
    for side in ["1", "2"] {
        let token = viewers.get(side)
            .ok_or_else(|| invalid("read-only spectator invite is missing a source side"))?;
        let invite = directory.join(format!("spectator-{side}.token"));
        if !invite.try_exists()? {
            publish(&invite, token.as_bytes())?;
        }
        if read_private_multiplayer_file(&invite, 512)? != token.as_str() {
            return Err(invalid("existing read-only invite differs from host spectator mapping").into());
        }
    }
    // Preserve the original two independent read-only credentials, but
    // scope a single-commander host's spectator admissions to the one
    // authorized physical side. An invitation never grants orders.
    for (index, side) in ["1", "2"].into_iter().enumerate() {
        let token = viewers.get(side)
            .ok_or_else(|| invalid("generated spectator side is missing"))?;
        let derived = save_root.join(GENERATED_SINGLE_SIDE_SPECTATOR_MAPS[index]);
        if !derived.try_exists()? {
            let single = std::collections::HashMap::from([
                (side.to_owned(), token.to_owned()),
            ]);
            publish(&derived, &serde_json::to_vec(&single)?)?;
        }
        let saved = parse_host_side_tokens(
            &read_private_multiplayer_file(&derived, 2048)?,
        )?;
        if saved.len() != 1 || saved.get(side) != Some(token) {
            return Err(invalid(
                "read-only single-side invitation differs from original spectator identity",
            ).into());
        }
    }
    Ok(directory.to_path_buf())
}

/// Apply optional desktop-selected server identity only to the dedicated
/// child process. The game menu never modifies its own global environment,
/// and the original native TLS loader still checks the bounded DER files,
/// PKCS#8 private key permissions, and the configured certificate chain.
#[cfg(feature = "client")]
fn configure_library_host_tls(
    command: &mut std::process::Command,
    settings: &NativeSavedHost,
    save_root: &Path,
) -> io::Result<()> {
    match (&settings.tls_certificate_der, &settings.tls_private_key_der) {
        (Some(cert), Some(key)) => {
            command.env("BEES_NATIVE_REMOTE_TLS_CERT_DER", save_root.join(cert))
                .env("BEES_NATIVE_REMOTE_TLS_KEY_DER", save_root.join(key));
        }
        (None, None) => {
            // Preserve CLI operators' existing explicit environment.
        }
        _ => return Err(invalid(
            "native multiplayer TLS requires both server certificate and private key",
        )),
    }
    Ok(())
}

#[cfg(feature = "client")]
fn run_library_host(settings: &NativeSavedHost, save_root: &Path,
    library: &NativeLibrary, games: &[PathBuf],
    trained: &[trained_library::TrainedGame],
    freeplay_unlocked: bool, original_queen: Option<&Value>,
    original_factory: Option<&Value>, sources: &OriginalGameSources)
    -> Result<(), Box<dyn Error>>
{
    if settings.game_id == fleet_builder::GAME_ID && !freeplay_unlocked {
        return Err(invalid(
            "original Bee FreePlay requires completion of the Uranus campaign finale",
        ).into());
    }
    if settings.listen.is_empty() || settings.listen.len()>255 ||
        settings.listen.chars().any(char::is_control) {
        return Err(invalid("native multiplayer host requires a private-network listen address").into());
    }
    // Validate the exact DER identity and owner-private key before starting
    // any new campaign mission or archiving a new generated battle. The
    // child subsequently loads the same files under its normal TLS rules.
    match (&settings.tls_certificate_der, &settings.tls_private_key_der) {
        (Some(cert), Some(key)) => {
            let _ = bees_host::remote_tls::server_tls_from_files(
                &save_root.join(cert), &save_root.join(key),
            )?;
        }
        (None, None) => {
            let _ = bees_host::remote_tls::server_tls_from_environment()?;
        }
        _ => return Err(invalid(
            "native multiplayer hosting requires both TLS certificate and private key",
        ).into()),
    }
    let custom_fleet = settings.game_id == fleet_builder::GAME_ID;
    // The original ten-stage Challenge is a career, not a stateless
    // quick battle or trained-policy registration. The same multiplayer
    // mission path already owns authenticated orders, rewards and recovery.
    let campaign_index = library.games.iter().position(|entry|
        entry.id == settings.game_id &&
        matches!(entry.kind.as_str(), "campaign" | "challenge"));
    let static_battle = library.games.iter().position(|entry|
        entry.id == settings.game_id && entry.kind == "battle");
    let imported = UnityLibraryProgress::load(save_root)?;
    if let Some(index) = static_battle.or(campaign_index) {
        let game = &library.games[index];
        if is_original_bee_campaign(game) && !imported_career_unlocked(game, &imported) &&
            game.unlock_after.is_none()
        {
            return Err(invalid("Bee campaign is locked by the imported Unity profile").into());
        }
    }
    if let Some(gate) = static_battle.or(campaign_index).and_then(|index| {
        let game = &library.games[index];
        (!imported_career_unlocked(game, &imported)).then_some(game.unlock_after.as_ref()).flatten()
    })
    {
        // A saved multiplayer host selection must obey the same authored
        // progression as the visible local game menu. The only authority
        // is the committed career ledger, never the saved host game ID.
        let campaign = library.games.iter().position(|entry|
            entry.kind == "campaign" && entry.id == gate.campaign_id)
            .ok_or_else(|| invalid("multiplayer game unlock campaign is unavailable"))?;
        let catalog: battle_catalog::BattleCatalog =
            serde_json::from_slice(&fs::read(&games[campaign])?)?;
        let base = career_saves::library_base(save_root, "campaign", &gate.campaign_id);
        let mut completed = false;
        for (_, path) in career_saves::history(&base)? {
            if catalog.load_progress(&path)?.completed(&gate.mission_id) {
                completed = true;
                break;
            }
        }
        let imported_milestone = catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
            .any(|mission| mission.id == gate.mission_id && imported_mode_milestone(mission, &imported));
        if !completed && !imported_milestone {
            return Err(invalid(
                "multiplayer game mode is locked until its campaign mission is completed",
            ).into());
        }
    }
    if let Some(gate) = static_battle.and_then(|index|
        library.games[index].unlock_after_playtime.as_ref())
    {
        let base = career_saves::library_base(save_root, "campaign", &gate.campaign_id);
        if !imported.fish_tank_unlocked && !fish_tank_unlocked_for_career(&base, || {
            let campaign = library.games.iter().position(|entry|
                entry.kind == "campaign" && entry.id == gate.campaign_id)
                .ok_or_else(|| invalid("Fish Tank unlock campaign is unavailable"))?;
            let catalog: battle_catalog::BattleCatalog =
                serde_json::from_slice(&fs::read(&games[campaign])?)?;
            for (_, path) in career_saves::history(&base)? {
                let progress = catalog.load_progress(&path)?;
                if completed_uranus_finale(&catalog, &progress) {
                    return Ok(true);
                }
            }
            Ok(false)
        })? {
            return Err(invalid(
                "multiplayer Fish Tank is locked until the Uranus finale or 30 minutes of Pluto gameplay",
            ).into());
        }
    }
    let trained_model = if custom_fleet || campaign_index.is_some() ||
        static_battle.is_some()
    {
        None
    } else {
        Some(trained.iter().find(|model| model.id == settings.game_id)
            .ok_or_else(|| invalid(
                "multiplayer host game ID is not a native career, challenge, battle or registered checkpoint",
            ))?)
    };
    // Static game sources can be launched directly. A trained publication
    // must FIRST be projected to the original physical single-Level human
    // challenge, exactly as the existing local trained-game picker does.
    let game_source = static_battle.map(|index| games[index].clone());
    let mut token_map = read_private_multiplayer_file(&save_root.join(&settings.tokens_file), 2048)?;
    let mut tokens = parse_host_side_tokens(&token_map)?;
    let generated_trained_side = if trained_model.is_some() && settings.tokens_file == Path::new(GENERATED_HOST_TOKEN_MAP) {
        use bees_host::presentation::{select_library, BattleMenuRow};
        let rows = [
            BattleMenuRow {
                title: "Play side 1",
                status: "  [Share multiplayer-invites/side-1.token]",
                unlocked: true,
            },
            BattleMenuRow {
                title: "Play side 2",
                status: "  [Share multiplayer-invites/side-2.token]",
                unlocked: true,
            },
        ];
        let mut selected = 0;
        let Some(side) = select_library(&rows, &mut selected, false)? else {
            return Ok(());
        };
        let player_key = (side + 1).to_string();
        tokens.retain(|key, _| key == &player_key);
        token_map = serde_json::to_string(&tokens)?;
        Some(side)
    } else {
        None
    };
    // The spectator map must authorize exactly the same faction set as
    // the actual player token map, but with entirely separate read-only
    // secrets. This applies to new matches and durable recovery alike.
    let generated_viewers = if let Some(side) = generated_trained_side.filter(|_| tokens.len() == 1) {
        // The trained lobby narrows the two-commander preset to one side.
        // Apply the same narrowing to the independent read-only invitations.
        Some(save_root.join(GENERATED_SINGLE_SIDE_SPECTATOR_MAPS[side]))
            .filter(|path| path.is_file())
    } else if settings.tokens_file ==
        Path::new(GENERATED_HOST_TOKEN_MAP) && tokens.len() == 2 {
        Some(save_root.join("multiplayer-invites/host-spectator-tokens.json"))
    } else {
        GENERATED_SINGLE_SIDE_TOKEN_MAPS.iter().position(|path|
            settings.tokens_file == Path::new(*path)
        ).filter(|&index| tokens.len() == 1 &&
            tokens.contains_key(&(index + 1).to_string())
        ).map(|index| save_root.join(GENERATED_SINGLE_SIDE_SPECTATOR_MAPS[index]))
    };
    // A spectator-only native match must have actual view-only credentials
    // before any new source archive or recovery checkpoint is created.
    let spectator_available = generated_viewers.is_some() ||
        env::var_os("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE").is_some() ||
        env::var_os("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS").is_some();
    // Recovery of a terminal result is a different lifecycle from
    // launching a new battle. Offer the same saved multiplayer host and
    // side-token configuration without allocating a new physical World.
    let hosted_career = campaign_index.map(|index| career_saves::active(
        &career_saves::library_base(save_root, &library.games[index].kind, &settings.game_id),
    )).transpose()?;
    let receipt_root = hosted_career.clone()
        .unwrap_or_else(|| save_root.join("battles").join(&settings.game_id));
    if !archived_native_remote_receipts_from_root(&receipt_root, None)?.is_empty() {
        use bees_host::presentation::{select_library, BattleMenuRow};
        let rows = [
            BattleMenuRow { title: "Host a new multiplayer battle",
                status: "  [Live game]", unlocked: true },
            BattleMenuRow { title: "Deliver completed multiplayer results",
                status: "  [No battle started]", unlocked: true },
        ];
        let mut selected = 0;
        match select_library(&rows, &mut selected, false)? {
            Some(0) => {}
            Some(1) => {
                // The child owns only the LAN socket and the per-game
                // writer lease; it opens no gameplay or policy runtime.
                // Credentials remain inherited from this protected file,
                // never written into any game archive.
                let mut archive_host = std::process::Command::new(env::current_exe()?);
                archive_host.arg("serve-receipts").arg(&receipt_root)
                    .env("BEES_NATIVE_REMOTE_LISTEN", &settings.listen)
                    .env("BEES_NATIVE_REMOTE_SIDE_TOKENS", &token_map)
                    .env_remove("BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE")
                    .env_remove("BEES_NATIVE_REMOTE_TOKEN");
                if let Some(viewers) = &generated_viewers {
                    archive_host.env("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE", viewers)
                        .env_remove("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS");
                }
                configure_library_host_tls(&mut archive_host, settings, save_root)?;
                let status = archive_host.status()?;
                if !status.success() {
                    return Err(invalid("archived native multiplayer host exited unsuccessfully").into());
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
    // A saved campaign game ID opens its original mission catalog and
    // career ledger. The same mission command used by headless multiplayer
    // applies unlocks, persistent fleet edits and durable battle receipts.
    // Do not turn a campaign into a stateless quick battle.
    let campaign = if let Some(index) = campaign_index {
        let career_root = hosted_career.ok_or_else(|| invalid("missing native hosted career"))?;
        // Hosting uses the SAME native campaign menu as local play, including
        // persistent ship purchases, transfers, saved squad editing, mission
        // unlocks and interrupted-World recovery. It returns a mission ID,
        // never starts another physics simulation in the parent window.
        let Some((mission_id, side)) =
            run_campaign_game_menu(&games[index], &career_root, true, false, None, None)?
        else { return Ok(()) };
        if !tokens.contains_key(&side.to_string()) {
            return Err(invalid("multiplayer host has no token for the campaign player side").into());
        }
        Some((games[index].clone(), career_root, mission_id))
    } else { None };
    // The authoritative host reads its existing protected environment
    // configuration. A child avoids process-global env mutations in the
    // parent UI and keeps one battle runtime / one source physics engine.
    // In custom-fleet mode both source sides retain genuine player
    // permissions; the existing per-side token map authorizes their remote
    // orders, without inventing a scripted AI or a second lobby protocol.
    let generated_game = custom_fleet || trained_model.is_some();
    let _generated_writer = if generated_game {
        Some(battle_catalog::CampaignWriterLease::acquire(
            &save_root.join("battles").join(&settings.game_id),
        )?)
    } else { None };
    let generated_recovery = if generated_game {
        recover_generated_library_battle(save_root, &settings.game_id, true)?
    } else { None };
    // A reconnect restores the same frozen fleet without asking the
    // human to recreate it or replacing the original archived scenario.
    // Completed two-commander skirmishes can also become NEW hosted
    // battles, but only when each source faction has a real authenticated
    // LAN player. Never turn an AI/policy squad into a new remote owner.
    let mut saved_host_fleet: Option<PathBuf> = None;
    let fleet = if custom_fleet && generated_recovery.is_none() {
        let single_remote_side = if tokens.len() == 1 {
            Some(tokens.keys().next()
                .expect("validated nonempty side token map").parse::<i32>()?)
        } else { None };
        if tokens.len() == 2 || single_remote_side.is_some() {
            let saved = recorded_library::list_fleet_builds(save_root, false)?
                .into_iter().filter_map(|recording| {
                    let recorded_library::RecordedSource::QuickBattle(source) =
                        recording.source else { return None };
                    // The replay library already bounded files, proved the
                    // original terminal footer and excludes symlink sources.
                    // Use the saved scene's real command permissions; an
                    // old AI or HiveMind match must never gain a second
                    // remote human seat merely because it is replayable.
                    let scene: Value = serde_json::from_slice(&fs::read(
                        source.with_file_name("replay-source-scene.json"),
                    ).ok()?).ok()?;
                    let squads = scene["squads"].as_array()?;
                    let commands_side = |side| squads.iter().any(|squad|
                        squad["side"] == side && squad["user_controlled"] == true &&
                        squad["can_accept_input"] == true);
                    let player_roster = [commands_side(1), commands_side(2)];
                    // Only an original two-commander roster gets two
                    // remote seats. For an AI-controlled roster, prove the
                    // source script queues name actual authored squads;
                    // a disabled player flag alone is not an AI director.
                    // Archived HiveMind/policy executions are not restarted
                    // as a new, unrelated network opponent.
                    let scripted = if player_roster == [true, true] {
                        [false, false]
                    } else {
                        let run: Value = serde_json::from_slice(
                            &fs::read(&source).ok()?,
                        ).ok()?;
                        if !run["hivemind"].is_null() { return None; }
                        let queues = run["levels"][0]["scripted_queues"].as_array()?;
                        std::array::from_fn(|side| queues.iter().any(|queue| {
                            let Some(id) = queue["squad_item_id"].as_i64() else {
                                return false;
                            };
                            queue["orders"].as_array()
                                .is_some_and(|orders| !orders.is_empty()) &&
                            squads.iter().any(|squad|
                                squad["item_id"] == id && squad["side"] == side + 1)
                        }))
                    };
                    let spectator_fleet = if let Some(human) = single_remote_side {
                        let human = (human - 1) as usize;
                        let opponent = 1 - human;
                        if player_roster[human] &&
                            !player_roster[opponent] && scripted[opponent] {
                            false
                        } else if player_roster == [false, false] &&
                            scripted == [true, true] {
                            true
                        } else {
                            return None;
                        }
                    } else if player_roster == [true, true] {
                        false
                    } else if player_roster == [false, false] &&
                        scripted == [true, true] {
                        // Both viewer invitations belong to this host;
                        // neither commander token becomes player authority.
                        true
                    } else {
                        return None;
                    };
                    if spectator_fleet && !spectator_available { return None; }
                    Some((recording.title, source, spectator_fleet))
                }).collect::<Vec<_>>();
            if saved.is_empty() {
                fleet_builder::choose_multiplayer(
                    single_remote_side, spectator_available, save_root, original_queen, original_factory, sources)?
            } else {
                use bees_host::presentation::{select_library, BattleMenuRow};
                // The replay catalog keeps up to 256 recent original fleets.
                // Page the *eligible* recordings instead of silently
                // discarding older ones or building an unbounded menu.
                const PAGE_SIZE: usize = 32;
                let mut page = 0_usize;
                loop {
                    let first = page * PAGE_SIZE;
                    let last = (first + PAGE_SIZE).min(saved.len());
                    let shown = &saved[first..last];
                    let mut rows = Vec::with_capacity(shown.len() + 3);
                    rows.push(BattleMenuRow {
                        title: "Build new LAN fleet",
                        status: "  [New source-authored physical match]",
                        unlocked: true,
                    });
                    rows.extend(shown.iter().map(|(title, _, spectators)| BattleMenuRow {
                        title, status: if *spectators {
                            "  [Watch both authentic scripted factions]"
                        } else if single_remote_side.is_some() {
                            "  [Reuse commander and scripted-AI squads]"
                        } else {
                            "  [Reuse two player-controlled factions]"
                        },
                        unlocked: true,
                    }));
                    let newer = first > 0;
                    let older = last < saved.len();
                    if newer {
                        rows.push(BattleMenuRow {
                            title: "Newer recorded fleets",
                            status: "  [Previous page of eligible fleets]",
                            unlocked: true,
                        });
                    }
                    if older {
                        rows.push(BattleMenuRow {
                            title: "Older recorded fleets",
                            status: "  [Next page of eligible fleets]",
                            unlocked: true,
                        });
                    }
                    let mut selected = 0;
                    match select_library(&rows, &mut selected, false)? {
                        None => break None,
                        Some(0) => break fleet_builder::choose_multiplayer(
                            single_remote_side, spectator_available, save_root, original_queen, original_factory, sources)?,
                        Some(index) if index <= shown.len() => {
                            saved_host_fleet = Some(shown[index - 1].1.clone());
                            break None;
                        }
                        Some(index) if newer && index == shown.len() + 1 => page -= 1,
                        Some(index) if older &&
                            index == shown.len() + 1 + usize::from(newer) => page += 1,
                        _ => return Err(invalid("invalid recorded fleet page selection").into()),
                    }
                }
            }
        } else {
            fleet_builder::choose_multiplayer(
                single_remote_side, spectator_available, save_root, original_queen, original_factory, sources)?
        }
    } else { None };
    if custom_fleet && generated_recovery.is_none() &&
        fleet.is_none() && saved_host_fleet.is_none()
    {
        return Ok(());
    }
    // Keep one save writer for the entire child-host lifetime. The parent
    // selects an original checkpoint before launching the only gameplay
    // runtime; no second host may race its World or replay its inputs.
    let quick_source = if campaign.is_none() && !generated_game {
        game_source.as_ref()
    } else { None };
    let _quick_writer = if quick_source.map(|source|
        QuickBattleStart::capture(source, true)
    ).transpose()?.flatten().is_some() {
        Some(battle_catalog::CampaignWriterLease::acquire(
            &save_root.join("battles").join(&settings.game_id),
        )?)
    } else { None };
    let mut launch = std::process::Command::new(env::current_exe()?);
    if let Some((catalog, career_root, mission_id)) = campaign {
        // The child prepares the deployment under the same career lease it
        // holds through the battle, then starts its headless LAN runtime.
        launch.arg("campaign").arg(catalog)
            .arg("--output-dir").arg(career_root)
            .arg("--mission").arg(mission_id).arg("--serve").arg("--prepare-deployment");
    } else {
        let (source, output) = if let Some((source, output)) = generated_recovery {
            println!("{}", json!({
                "kind": "native_generated_battle_recovered",
                "source": source, "run": output, "remote_host": true,
            }));
            (source, output)
        } else if let Some(choice) = fleet {
            let output = new_library_battle_output(save_root, &settings.game_id)?;
            let parent = output.parent().ok_or_else(||
                invalid("custom multiplayer fleet has no archive directory"))?;
            let source = fleet_builder::archive(parent, choice)?;
            let start = QuickBattleStart::capture(&source, true)?
                .ok_or_else(|| invalid("generated multiplayer fleet has no native recovery"))?;
            save_native_quick_battle_start(&output, &start)?;
            (source, output)
        } else if let Some(source) = saved_host_fleet {
            // A fresh LAN game references immutable archived source assets
            // but has its own writer lease, World checkpoint and input
            // trace. Neither a prior result nor a prior command is replayed.
            let output = new_library_battle_output(save_root, &settings.game_id)?;
            let start = QuickBattleStart::capture(&source, true)?
                .ok_or_else(|| invalid("saved fleet has no native hosted start"))?;
            save_native_quick_battle_start(&output, &start)?;
            println!("{}", json!({
                "kind": "native_saved_fleet_host_ready",
                "source": source, "run": output,
            }));
            (source, output)
        } else if let Some(model) = trained_model {
            if tokens.len() != 1 {
                return Err(invalid(
                    "trained-policy multiplayer challenge requires one authenticated player side",
                ).into());
            }
            let side: i32 = tokens.keys().next()
                .expect("verified nonempty side token map").parse()?;
            let model = model.pin()?;
            let player = match side {
                1 => 0, 2 => 1, _ => return Err(invalid("trained multiplayer player side is invalid").into()),
            };
            let compatible = model.challenge_levels()?;
            let Some(level_index) = model.choose_level(|index| compatible[index][player])?
                else { return Ok(()); };
            let output = new_library_battle_output(save_root, &settings.game_id)?;
            let parent = output.parent().ok_or_else(||
                invalid("hosted trained game has no archive directory"))?;
            let source = model.archive_challenge(parent, side, level_index)?;
            let start = QuickBattleStart::capture(&source, true)?
                .ok_or_else(|| invalid("hosted trained game has no native recovery"))?;
            save_native_quick_battle_start(&output, &start)?;
            (source, output)
        } else {
            let source = game_source.expect("validated static multiplayer source");
            let output = select_library_quick_battle_output(
                save_root, &settings.game_id, &source, true,
            )?;
            (source, output)
        };
        // The library's LAN host is a dedicated authoritative server.
        // A windowed 'play' child would bypass remote story acknowledgments
        // and require a local display for an independently hosted match.
        launch.arg("serve").arg(source).arg("--output-dir").arg(output);
    }
    launch.env("BEES_NATIVE_REMOTE_LISTEN",&settings.listen)
        .env("BEES_NATIVE_REMOTE_SIDE_TOKENS",&token_map)
        .env_remove("BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE")
        .env_remove("BEES_NATIVE_REMOTE_TOKEN");
    if let Some(viewers) = &generated_viewers {
        launch.env("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS_FILE", viewers)
            .env_remove("BEES_NATIVE_REMOTE_SPECTATOR_SIDE_TOKENS");
    }
    configure_library_host_tls(&mut launch, settings, save_root)?;
    let outcome = launch.status()?;
    if !outcome.success() {
        return Err(invalid("native multiplayer host exited without completing its battle").into());
    }
    Ok(())
}

#[cfg(feature = "client")]
fn choose_generated_freeplay(
    save_root: &Path, paths: &NativeLibraryStockFreeplay,
    stock: &OriginalGameSources, queen: Option<&Value>,
    starting: Option<&unity_freeplay::StockStartingSettings>,
    visible_ships: &[Option<Vec<u8>>; 2], unlocked: [bool; 2], custom: bool,
) -> Result<Option<SavedFreeplayVariant>, Box<dyn Error>> {
    use bees_host::presentation::{select_library, BattleMenuRow};

    let factions = ["Command the Bees", "Command the Humans"];
    let milestones = ["  [Finish Uranus III to unlock]", "  [Finish Pluto IV to unlock]"];
    let factions = std::array::from_fn::<_, 2, _>(|side| BattleMenuRow {
        title: factions[side],
        status: if unlocked[side] { "" } else { milestones[side] },
        unlocked: unlocked[side],
    });
    let mut selected = usize::from(!unlocked[0]);
    let Some(side) = select_library(&factions, &mut selected, false)? else { return Ok(None); };
    let setup = if custom {
        let Some(setup) = unity_freeplay::choose_custom_freeplay()? else { return Ok(None); };
        Some(setup)
    } else { None };
    let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .map_err(|error| contextual("FreePlay ship catalog", error))?;
    let mut owned = unity_freeplay::OwnedFreeplayFleet::open_or_seed(save_root, starting, &catalog)?
        .map(|fleet| fleet.with_battle_progress(save_root, &catalog)).transpose()?;
    let Some(opposition) = choose_freeplay_opposition(1 - side, custom, stock, queen,
        visible_ships[1 - side].as_deref(), owned.as_ref().map(|(fleet, _, _)| fleet), &catalog)?
        else { return Ok(None); };
    let requested_supply = setup.and_then(|settings| settings.supply);
    let configured_supply = requested_supply.or_else(|| starting.map(|settings| settings.supply_capacity(side)));
    let supply = configured_supply.or_else(|| owned.as_ref().and_then(|(fleet, _, _)| fleet.owned_supply(side)));
    let use_owned = if let Some((fleet, _, _)) = &owned {
        let deployable = fleet.has_deployable_fleet(side, supply, stock, queen, &catalog);
        if fleet.is_native() {
            if !deployable {
                return Err(invalid("the owned FreePlay fleet has no squads available within its supply cap").into());
            }
            true
        } else if deployable {
            let rows = ["Imported Unity FreePlay fleet", "Starting fleet"].map(|title|
                BattleMenuRow { title, status: "", unlocked: true });
            let mut selected = 0;
            let Some(source) = select_library(&rows, &mut selected, false)? else { return Ok(None); };
            source == 0
        } else { false }
    } else { false };
    let starting = if use_owned {
        let (fleet, baseline, progress) = owned.take().ok_or_else(|| invalid("owned FreePlay roster is missing"))?;
        let squad_limit = starting.map_or(unity_freeplay::LEGACY_FREEPLAY_SQUAD_SIZE,
            unity_freeplay::StockStartingSettings::squad_limit);
        let Some(fleet) = fleet.choose_fleet(Some((baseline, &progress)), side, supply, squad_limit, stock, queen, &catalog)?
            else { return Ok(None); };
        Some(fleet)
    } else if let Some(starting) = starting {
        let Some(fleet) = starting.choose_fleet(side, requested_supply, stock, queen, &catalog)?
            else { return Ok(None); };
        Some(fleet)
    } else { None };
    let mut seed = [0; 8];
    getrandom::getrandom(&mut seed).map_err(|_| invalid("FreePlay requires OS entropy"))?;
    Ok(Some(unity_freeplay::prepare_generated_freeplay(
        side as i32 + 1, u64::from_le_bytes(seed), opposition,
        unity_freeplay::OriginalSourceFiles {
            configuration: Some(&paths.configuration), collision_matrix: Some(&paths.collision_matrix),
            starting_settings: None,
        },
        starting, setup,
    )?))
}

#[cfg(feature = "client")]
fn choose_freeplay_opposition(
    side: usize, custom: bool, stock: &OriginalGameSources, queen: Option<&Value>,
    visible: Option<&[u8]>, owned: Option<&unity_freeplay::OwnedFreeplayFleet>,
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<Option<unity_freeplay::FreeplayOpposition>, Box<dyn Error>> {
    use bees_host::presentation::{select_library_list, BattleMenuRow};
    use unity_freeplay::{FreeplayOpposition, OpponentClasses};

    let mut classes = stock.ships[side].iter().filter_map(|hull| {
        let kind = u8::try_from(hull["ship_type"].as_u64()?).ok()?;
        if matches!(kind, 1 | 17 | 23) ||
            kind == 5 && stock.stock_carrier_squads.is_none() ||
            visible.is_some_and(|types| !types.contains(&kind))
        {
            return None;
        }
        Some(kind)
    }).collect::<Vec<_>>();
    if side == 0 && queen.is_some() {
        classes.push(17);
    }
    classes.sort_unstable();
    classes.dedup();

    if let Some(fleet) = owned.filter(|fleet| fleet.has_saved_opposition(side, stock, queen, catalog)) {
        let rows = [
            BattleMenuRow { title: "Generate opposing squads", status: "", unlocked: !classes.is_empty() },
            BattleMenuRow { title: "Copy saved opposing squads", status: "", unlocked: true },
        ];
        match select_library_list("Opposing Fleet", &rows, &mut usize::from(classes.is_empty()), false)? {
            Some(0) => {}
            Some(1) => return Ok(fleet.choose_saved_opposition(side, stock, queen, catalog)?
                .map(FreeplayOpposition::Saved)),
            _ => return Ok(None),
        }
    }
    if classes.is_empty() {
        return Err(invalid("this faction has no available original opponent classes").into());
    }

    let counts = if custom { (1..=12).collect::<Vec<_>>() } else { vec![1, 4, 8, 12] };
    let titles = counts.iter().map(|&count| {
        if count == 1 { "1 opponent squad".to_owned() } else { format!("{count} opponent squads") }
    }).collect::<Vec<_>>();
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "", unlocked: true,
    }).collect::<Vec<_>>();
    let Some(count) = select_library_list("Opposing Squad Count", &rows, &mut 0, false)?
        else { return Ok(None); };
    let mut modes = vec![(OpponentClasses::Mixed, "Mixed ship classes"),
        (OpponentClasses::Swarms, "Swarm ships"),
        (OpponentClasses::Powerful, "Powerful ships"),
        (OpponentClasses::OneRandomClass, "One randomly selected class")];
    modes.extend(classes.iter().filter_map(|&kind|
        Some((OpponentClasses::Fixed(kind), catalog.by_type(kind)?.name.as_str()))));
    let rows = modes.iter().map(|&(mode, title)| BattleMenuRow {
        title, status: "",
        unlocked: classes.iter().any(|&kind| mode.includes(side as i32 + 1, kind)),
    }).collect::<Vec<_>>();
    let Some(choice) = select_library_list("Opposing Ship Classes", &rows, &mut 0, false)?
        else { return Ok(None); };
    Ok(Some(FreeplayOpposition::Generated {
        count: counts[count], classes: modes[choice].0, available: classes,
    }))
}

#[cfg(feature = "client")]
fn playable_saved_freeplay_commander(
    run: &RunConfig, draft: &SavedFreeplayVariant,
) -> Result<Option<i32>, Box<dyn Error>> {
    if !can_archive_named_freeplay_level(run) || uses_fish_tank_score(run) ||
        run.episodes_per_world != 1
    {
        return Ok(None);
    }
    let level = &run.levels[0];
    let stage = load_frozen_freeplay_stage(run, &draft.assets)?;
    let scene = parse_frozen_freeplay_scene(draft, level, &stage)?;
    if !allows_freeplay_faction_switch(level, &scene) { return Ok(None); }
    Ok(level.freeplay_commander_side.or_else(|| authored_freeplay_side(&scene))
        .filter(|&side| matches!(side, 1 | 2)))
}

#[cfg(feature = "client")]
fn saved_freeplay_commander(
    source: &Path, level: &SavedFreeplayLevel,
) -> Result<Option<i32>, Box<dyn Error>> {
    if level.schema_version != 3 { return Ok(None); }
    let document: Value = unity_library_progress::read_json(source, 1024 * 1024)?;
    let run: RunConfig = serde_json::from_value(document.clone())?;
    if !can_archive_named_freeplay_level(&run) { return Ok(None); }
    let directory = source.parent().ok_or_else(|| invalid("saved Level has no physical asset folder"))?;
    let draft = SavedFreeplayVariant {
        run: document,
        assets: capture_saved_freeplay_assets(directory, &run, level)?,
    };
    playable_saved_freeplay_commander(&run, &draft)
}

#[cfg(feature = "client")]
fn choose_random_saved_freeplay<'a>(
    save_root: &Path, levels: &'a [SavedFreeplayLevel], unlocked: [bool; 2],
) -> Result<Option<(&'a SavedFreeplayLevel, PathBuf)>, Box<dyn Error>> {
    use bees_host::presentation::{select_library_list, BattleMenuRow};

    let factions = ["Command the Bees", "Command the Humans"];
    let rows = std::array::from_fn::<_, 2, _>(|index| BattleMenuRow {
        title: factions[index], status: if unlocked[index] { "" } else { "  [Locked]" },
        unlocked: unlocked[index],
    });
    let Some(side) = select_library_list("Random Saved FreePlay", &rows, &mut usize::from(!unlocked[0]), false)?
        else { return Ok(None); };
    let side = side as i32 + 1;
    let mut candidates = levels.iter()
        .filter(|level| level.schema_version == 3 && level.commander_side.is_none_or(|hint| hint == side))
        .collect::<Vec<_>>();
    let mut seed = [0; 8];
    getrandom::getrandom(&mut seed).map_err(|_| invalid("random saved FreePlay needs OS entropy"))?;
    let mut random = bees_sim::simulation::RandomStream::new(u64::from_le_bytes(seed));
    let started = Instant::now();
    let mut examined = 0;
    while !candidates.is_empty() {
        let level = candidates.swap_remove(random.next_below(candidates.len() as u64) as usize);
        examined += 1;
        let verified = (|| {
            let source = verify_saved_freeplay_level(save_root, level)?;
            let commander = saved_freeplay_commander(&source, level)?;
            Ok::<_, Box<dyn Error>>((source, commander))
        })();
        match verified {
            Ok((source, Some(commander))) if commander == side => {
                println!("{}", json!({
                    "kind": "native_random_saved_freeplay_selected", "side": side,
                    "level": level.name, "examined_saves": examined,
                    "selection_wall_seconds": started.elapsed().as_secs_f64(),
                }));
                return Ok(Some((level, source)));
            }
            Ok(_) => {}
            Err(error) => eprintln!("Could not load saved FreePlay level {:?}: {error}", level.name),
        }
    }
    let message = [BattleMenuRow {
        title: "No compatible saved FreePlay levels for this faction", status: "", unlocked: true,
    }];
    select_library_list("Random Saved FreePlay", &message, &mut 0, false)?;
    Ok(None)
}

/// Each selected campaign uses the existing verified career ledger, shop,
/// mission unlocks and battle picker; quick battles use run_session directly.
#[cfg(feature = "client")]
fn restart_library_career(save_root: &Path, games: &[&NativeLibraryGame]) -> Result<(), Box<dyn Error>> {
    use bees_host::presentation::{BattleMenuRow, select_library_list};

    let rows = games.iter().map(|game| BattleMenuRow {
        title: &game.title, status: "", unlocked: true,
    }).collect::<Vec<_>>();
    let Some(index) = select_library_list("Choose a career to restart", &rows, &mut 0, false)?
        else { return Ok(()); };
    let game = games[index];
    let confirmation = [
        BattleMenuRow { title: "Keep playing the current career", status: "", unlocked: true },
        BattleMenuRow {
            title: "Start over",
            status: "  [Start with the original fleet and archive this career]",
            unlocked: true,
        },
    ];
    if select_library_list(&game.title, &confirmation, &mut 0, false)? != Some(1) {
        return Ok(());
    }
    let base = career_saves::library_base(save_root, &game.kind, &game.id);
    let started = Instant::now();
    let generation = career_saves::restart(&base)?;
    if game.kind == "campaign" {
        match bees_host::presentation::NativeControls::load_for_profile(Some(save_root)) {
            Ok(mut controls) => {
                controls.reset_build_interface_intro();
                controls.reset_human_campaign_started();
            }
            Err(error) => eprintln!("Could not reset Shipyard introduction progress: {error}"),
        }
    }
    println!("{}", json!({
        "kind": "native_library_career_restarted", "game_id": game.id, "game_kind": game.kind,
        "generation": generation, "commit_wall_seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(())
}

#[cfg(feature = "client")]
fn run_library(library_path: &Path, save_root: &Path) -> Result<(), Box<dyn Error>> {
    use bees_host::presentation::{BattleMenuRow, select_library};
    use std::path::Component;

    let library_path = library_path.canonicalize()?;
    let base = library_path.parent().ok_or_else(|| invalid("missing native game library directory"))?;
    let library: NativeLibrary = serde_json::from_slice(&fs::read(&library_path)?)?;
    if library.library_schema != 1 || library.games.is_empty() ||
        library.games.len() > 100 {
        return Err(invalid("native game library requires 1..100 entries and schema 1").into());
    }
    let stock_paths = library.stock_freeplay.as_ref().map(|source| source.paths(base)).transpose()?;
    let stock_freeplay = stock_paths.as_ref().map(|paths| {
        let start = Instant::now();
        let loaded = fleet_builder::original_stock_sources(&paths.configuration, &paths.collision_matrix)?;
        println!("{}", json!({
            "kind": "native_stock_freeplay_sources_loaded",
            "load_wall_seconds": start.elapsed().as_secs_f64(),
            "ship_classes_by_side": loaded.0.ships.each_ref().map(Vec::len),
        }));
        Ok::<_, Box<dyn Error>>(loaded)
    }).transpose()?;
    let stock_starting = stock_paths.as_ref().and_then(|paths| paths.starting_settings.as_deref())
        .map(unity_freeplay::StockStartingSettings::load).transpose()?;
    let mut games = Vec::new();
    let mut seen = HashSet::new();
    let mut fish_tank_games = HashSet::new();
    for entry in &library.games {
        if entry.id.is_empty() || entry.id.len() > 48 ||
            !entry.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') ||
            !seen.insert(entry.id.as_str()) ||
            entry.title.trim().is_empty() || entry.title.len() > 120 ||
            !matches!(entry.kind.as_str(), "campaign" | "challenge" | "battle") ||
            entry.config.extension().and_then(|ext| ext.to_str()) != Some("json") ||
            (entry.config.to_string_lossy().contains('\\') ||
             entry.config.to_string_lossy().contains(':')) ||
            !entry.config.components().all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(invalid("invalid or duplicate native game library item").into());
        }
        let config = base.join(&entry.config).canonicalize()?;
        if !config.starts_with(base) || !config.is_file() {
            return Err(invalid("native library content must reside within the library directory").into());
        }
        // Fail before showing the window, not halfway through a menu choice.
        if matches!(entry.kind.as_str(), "campaign" | "challenge") {
            let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(&fs::read(&config)?)?;
            catalog.validate()?;
        } else {
            let run: RunConfig = serde_json::from_slice(&fs::read(&config)?)?;
            if uses_fish_tank_score(&run) || entry.unlock_after_playtime.is_some() {
                fish_tank_games.insert(entry.id.as_str());
            }
        }
        games.push(config);
    }
    // All game sources have already been canonicalized and validated.
    // Cross-entry gates must resolve to a real campaign/mission in this
    // library; a misspelled gate must not make a mode permanently locked.
    for item in &library.games {
        if let Some(gate) = &item.unlock_after_playtime {
            if item.unlock_after.is_some() || item.kind != "battle" ||
                gate.seconds != 1800 || !library.games.iter().any(|entry|
                    entry.kind == "campaign" && entry.id == gate.campaign_id)
            {
                return Err(invalid(
                    "Fish Tank playtime unlock requires an authored campaign and exactly 1800 seconds",
                ).into());
            }
        }
        let Some(gate) = &item.unlock_after else { continue };
        let campaign_index = library.games.iter().position(|entry|
            entry.kind == "campaign" && entry.id == gate.campaign_id);
        if !matches!(item.kind.as_str(), "battle" | "challenge") ||
            gate.mission_id.trim().is_empty() ||
            campaign_index.is_none()
        {
            return Err(invalid(
                "post-campaign game unlock requires a real library campaign and mission ID",
            ).into());
        }
        let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(
            &fs::read(&games[campaign_index.expect("validated campaign")])?
        )?;
        if !catalog.battles.iter().any(|entry|
            entry.mission.as_ref().is_some_and(|mission|
                mission.id == gate.mission_id))
        {
            return Err(invalid("library game unlock refers to an unknown campaign mission").into());
        }
    }
    fs::create_dir_all(save_root)?;
    let mut trained = trained_library::load(save_root)?;
    println!("{}", json!({
        "kind": "native_game_library_ready",
        "games": library.games.len(),
        "trained_models": trained.len(),
        "campaigns": library.games.iter().filter(|entry| entry.kind == "campaign").count(),
        "challenges": library.games.iter().filter(|entry| entry.kind == "challenge").count(),
        "battles": library.games.iter().filter(|entry| entry.kind == "battle").count(),
    }));
    let mut selected = 0_usize;
    let mut unity_import_folder = None;
    let mut menu_audio = bees_host::game_audio::NativeGameAudio::new();
    let audio_preferences = save_root.join("audio-settings.json");
    let mut launch_failed = false;
    let saved_network = save_root.join("multiplayer.json");
    let mut last_multiplayer_join: Option<bees_host::presentation::MultiplayerJoin> = None;
    let saved_host = save_root.join("multiplayer-host.json");
    let mut last_multiplayer_host: Option<NativeSavedHost> = None;
    // The published game library and its authored assets are immutable for
    // this menu session. Cache expensive original class/collider discovery;
    // only the durable player campaign ledger changes after a mission.
    let mut original_source_cache = HashMap::<PathBuf, OriginalGameSources>::new();
    let mut original_queen_cache = HashMap::<PathBuf, Value>::new();
    let mut archived_career_unlocks =
        HashMap::<PathBuf, (HashSet<String>, [Vec<u8>; 2])>::new();
    loop {
        // The session controller can publish a new verified checkpoint or
        // register a second independent learner while this game is open.
        // Refresh only between menu selections, never in the render loop.
        trained = trained_library::load(save_root)?;
        let battles = save_root.join("battles");
        let (mut freeplay_totals, game_histories) = scan_library_match_history(&battles, &fish_tank_games)?;
        let imported = UnityLibraryProgress::load(save_root)?;
        let commander_name = imported.commander_display_name(save_root);
        let mut freeplay_visible_ships = imported.freeplay_visible_ships.clone();
        let mut freeplay_unlocks = [Vec::new(), Vec::new()];
        if let Some(previous) = unity_freeplay::latest_faction_reset_score(save_root)? {
            freeplay_totals = freeplay_totals.since_reset(previous);
        } else {
            freeplay_totals.include_imported(&imported);
        }
        let mut completed_by_campaign = HashMap::<String, HashSet<String>>::new();
        let mut imported_mode_milestones = HashMap::<String, HashSet<String>>::new();
        // The source Uranus3Ending grants Bee FreePlay alongside Challenge
        // and Fish Tank. This authoring cue exists only in a complete
        // original campaign; standalone native sandbox libraries stay
        // playable without pretending they have that career.
        let mut original_freeplay_finales = Vec::<(String, String)>::new();
        let mut original_training_room_finales = Vec::new();
        let status = library.games.iter().zip(&games).map(|(item, config)| {
            // Challenge has the SAME durable career/mission model as
            // Campaign, under a separate account root. Only ordinary
            // quick battles use the summary-of-recordings presentation.
            if item.kind == "battle" {
                let fish_tank = fish_tank_games.contains(item.id.as_str());
                let empty = NativeArchivedMatchHistory::default();
                let history = game_histories.get(std::ffi::OsStr::new(&item.id)).unwrap_or(&empty);
                if fish_tank {
                    let bees = u64::from(imported.fish_tank_bee_wins);
                    let humans = u64::from(imported.fish_tank_human_wins);
                    return Ok(format!("  [Fish Tank | Bees {} / Humans {} / Draws {} | {} native battles]",
                        history.bee_wins.saturating_add(bees),
                        history.human_wins.saturating_add(humans), history.draws, history.played));
                }
                return Ok(if history.played == 0 {
                    "  [Battle]".to_string()
                } else {
                    format!(
                        "  [Played {} H{}/B{} | Score {:+}{}]",
                        history.played, history.human_wins, history.bee_wins,
                        history.player_score,
                        if history.score_complete { "" } else { " partial" },
                    )
                });
            }
            let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(&fs::read(config)?)?;
            if item.kind == "campaign" {
                for mission in catalog.battles.iter().filter_map(|battle|
                    battle.mission.as_ref()
                ) {
                    if original_uranus_finale(mission.preparation) {
                        original_freeplay_finales.push((
                            item.id.clone(), mission.id.clone(),
                        ));
                    } else if matches!(mission.preparation,
                        Some(bees_host::presentation::NativeCampaignPreparation::PlutoBluerPastures))
                    {
                        original_training_room_finales.push((item.id.clone(), mission.id.clone()));
                    }
                }
            }
            // A Challenge is a full ten-level source career but has its
            // OWN permanent fleet, score and progression in the original.
            // Use the existing campaign ledger under an isolated save root;
            // no second persistence system or simulation is introduced.
            let base = career_saves::library_base(save_root, &item.kind, &item.id);
            let career_root = career_saves::active(&base)?;
            let progress = catalog.load_progress(&career_root)?;
            if item.kind == "campaign" {
                if let Some(initial) = &catalog.freeplay_initial {
                    for (visible, starting) in freeplay_visible_ships.iter_mut().zip(initial) {
                        if visible.is_none() { *visible = Some(starting.clone()); }
                    }
                }
                catalog.collect_freeplay_unlocks(&progress, &mut freeplay_unlocks);
                imported_mode_milestones.insert(item.id.clone(),
                    catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
                        .filter(|mission| imported_mode_milestone(mission, &imported))
                        .map(|mission| mission.id.clone()).collect());
            }
            let mut completed = catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .filter(|mission| progress.completed(&mission.id))
                .map(|mission| mission.id.clone()).collect::<HashSet<_>>();
            if career_root != base {
                for (_, path) in career_saves::history(&base)?.into_iter().filter(|(_, path)|
                    path != &career_root)
                {
                    let unlocked = match archived_career_unlocks.entry(path) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            let previous = catalog.load_progress(entry.key())?;
                            let missions = catalog.battles.iter().filter_map(|battle| battle.mission.as_ref())
                                .filter(|mission| previous.completed(&mission.id))
                                .map(|mission| mission.id.clone()).collect();
                            let mut ships = [Vec::new(), Vec::new()];
                            if item.kind == "campaign" {
                                catalog.collect_freeplay_unlocks(&previous, &mut ships);
                            }
                            entry.insert((missions, ships))
                        }
                    };
                    completed.extend(unlocked.0.iter().cloned());
                    for (visible, ships) in freeplay_unlocks.iter_mut().zip(&unlocked.1) {
                        visible.extend(ships.iter().copied());
                    }
                }
            }
            completed_by_campaign.insert(item.id.clone(), completed);
            // Surface the original interrupted World at the game-library level.
            // The campaign menu will offer only its recovery until it finishes.
            if let Some(mission_id) = pending_saved_campaign_mission(&catalog, &career_root)? {
                let mission = catalog.battles.iter().find(|entry|
                    entry.mission.as_ref().is_some_and(|mission| mission.id == mission_id))
                    .ok_or_else(|| invalid(
                        "interrupted native campaign mission is missing from its authored catalog",
                    ))?;
                return Ok(format!("  [Resume: {}]", mission.title.trim()));
            }
            let total = catalog.battles.iter().filter_map(|b| b.mission.as_ref()).count();
            let complete = catalog.battles.iter().filter_map(|b| b.mission.as_ref())
                .filter(|mission| progress.completed(&mission.id)).count();
            if item.kind == "challenge" {
                let (score, score_complete) = progress.campaign_score_summary();
                let results = progress.career_match_results();
                Ok::<String, Box<dyn Error>>(format!(
                    "  [Challenge {complete}/{total} | H{}/B{} | Score {score:+}{}]",
                    results.side_two_wins, results.side_one_wins,
                    if score_complete { "" } else { " partial" },
                ))
            } else {
                Ok::<String, Box<dyn Error>>(format!("  [Career {complete}/{total}]"))
            }
        }).collect::<Result<Vec<_>,_>>()?;
        for (visible, unlocks) in freeplay_visible_ships.iter_mut().zip(freeplay_unlocks) {
            if let Some(types) = visible {
                types.extend(unlocks);
                types.sort_unstable();
                types.dedup();
            }
        }
        // The source's final successful Challenge level reveals the Queen
        // for Bee FreePlay. Read all ten immutable mission completions from
        // the EXISTING career ledger; no independently mutable unlock file.
        let bee_queen_unlocked = imported.queen_unlocked || completed_by_campaign
            .get("original-human-challenge")
            .is_some_and(|completed| (0..10).all(|level|
                completed.contains(&format!("challenge-{level:02}"))));
        // Unlike the native developer examples, the original Challenge
        // supplies a source-authored 7000 HP/770 TSV Queen with its complete
        // five-turret graph. Unlocking the Codex does not make the synthetic
        // 4000 HP training example a legitimate FreePlay ship.
        let original_queen = if bee_queen_unlocked {
            library.games.iter().enumerate().find(|(_, game)|
                game.id == "original-human-challenge" && game.kind == "challenge"
            ).and_then(|(index, _)| {
                let path = &games[index];
                if let Some(queen) = original_queen_cache.get(path) {
                    return Some(queen.clone());
                }
                let started = Instant::now();
                match fleet_builder::original_challenge_queen(path) {
                    Ok(queen) => {
                        println!("{}", json!({
                            "kind": "native_original_queen_source_loaded",
                            "load_wall_seconds": started.elapsed().as_secs_f64(),
                            "ship_type": 17,
                        }));
                        original_queen_cache.insert(path.clone(), queen.clone());
                        Some(queen)
                    }
                    Err(error) => {
                        eprintln!("Original Queen FreePlay hull is not ready: {error}");
                        None
                    }
                }
            })
            .or_else(|| stock_freeplay.as_ref().map(|(_, queen, _)| queen.clone()))
        } else { None };
        let completed_finale = |finales: &[(String, String)]| finales.iter().any(|(campaign, mission)|
            completed_by_campaign.get(campaign).is_some_and(|completed| completed.contains(mission)));
        let bee_career_unlocked = imported.bee_freeplay_unlocked || completed_finale(&original_freeplay_finales);
        let freeplay_unlocked = bee_career_unlocked || original_freeplay_finales.is_empty();
        let standalone = original_freeplay_finales.is_empty() && original_training_room_finales.is_empty();
        let random_freeplay_factions = [
            standalone || bee_career_unlocked,
            standalone || imported.human_freeplay_unlocked || completed_finale(&original_training_room_finales),
        ];
        let saved_freeplay_archive = NativeRoundArchive::SavedFreeplay {
            unlocked_factions: random_freeplay_factions,
        };
        let freeplay_access = stock_freeplay.as_ref()
            .map(|(stock, _, stock_hulls)| FreeplayRosterAccess {
                save_root, stock, stock_hulls, starting: stock_starting.as_ref(),
                queen: original_queen.as_ref(), unlocked: random_freeplay_factions,
            });
        // The original Factory is a real persistent Human fleet asset,
        // never the zero-movement, 100-HP policy demonstration hull.
        // Discover its canonical source only from original campaign
        // mission catalogs; leave an unmodified sandbox game alone.
        let mut original_fighters = if freeplay_unlocked {
            original_freeplay_finales.iter().find_map(|(id, _)|
                library.games.iter().enumerate().find(|(_, game)|
                    game.id == *id && game.kind == "campaign"
                ).and_then(|(index, _)| {
                    let path = &games[index];
                    if let Some(cached) = original_source_cache.get(path) {
                        return Some(cached.clone());
                    }
                    let started = Instant::now();
                    match fleet_builder::original_campaign_hulls(path) {
                        Ok(sources) => {
                            println!("{}", json!({
                                "kind": "native_original_campaign_sources_loaded",
                                "load_wall_seconds": started.elapsed().as_secs_f64(),
                                "ship_classes_by_side": sources.ships.iter()
                                    .map(Vec::len).collect::<Vec<_>>(),
                                "mining_asteroid": sources.mining_asteroid.is_some(),
                                "map_object": sources.map_object.is_some(),
                            }));
                            original_source_cache.insert(path.clone(), sources.clone());
                            Some(sources)
                        }
                        Err(error) => {
                            eprintln!("Original combat fleet class sources unavailable: {error}");
                            None
                        }
                    }
                })
            ).unwrap_or_default()
        } else { OriginalGameSources::default() };
        if freeplay_unlocked {
            if let Some((stock, _, _)) = &stock_freeplay {
                original_fighters.supply_missing_from(stock);
            }
        }
        // The same source traversal collected production hulls, fighter
        // classes, genuine specialist abilities, and Carrier children.
        // Do not reparse the entire campaign for one Factory or let a
        // synthetic example override the canonical original assets.
        let original_factory = original_fighters.ships[1].iter()
            .find(|ship| ship["ship_type"] == 9).cloned();
        let original_assets_ready = original_freeplay_finales.is_empty() ||
            (original_fighters.ships[0].iter().any(|ship| ship["ship_type"] == 21) &&
             original_fighters.ships[1].iter().any(|ship| ship["ship_type"] == 13));
        // A completed source campaign with missing canonical original Wasp
        // or Gunship cannot enter developer demo FreePlay by accident. Do
        // not affect a standalone sandbox library with no source career.
        let playable_freeplay = freeplay_unlocked && original_assets_ready;
        let unlocked_games = library.games.iter().map(|game| -> io::Result<bool> {
            if let Some(gate) = game.unlock_after_playtime.as_ref() {
                if imported.fish_tank_unlocked { return Ok(true); }
                return fish_tank_unlocked_for_career(
                    &save_root.join("campaigns").join(&gate.campaign_id),
                    || Ok(original_freeplay_finales.iter().any(|(campaign, mission)| {
                        campaign == &gate.campaign_id && completed_by_campaign.get(campaign)
                            .is_some_and(|completed| completed.contains(mission))
                    })),
                );
            }
            let imported_unlock = imported_career_unlocked(game, &imported);
            let authored_unlock = game.unlock_after.as_ref().is_some_and(|gate|
                completed_by_campaign.get(&gate.campaign_id)
                    .is_some_and(|missions| missions.contains(&gate.mission_id)) ||
                imported_mode_milestones.get(&gate.campaign_id)
                    .is_some_and(|missions| missions.contains(&gate.mission_id)));
            Ok(imported_unlock || authored_unlock ||
                (!is_original_bee_campaign(game) && game.unlock_after.is_none()))
        }).collect::<io::Result<Vec<_>>>()?;
        let status = status.into_iter().enumerate().map(|(index, text)| {
            if !unlocked_games[index] {
                if library.games[index].unlock_after_playtime.is_some() {
                    "  [Locked: Uranus finale or 30 min in Pluto]".to_owned()
                } else if is_original_bee_campaign(&library.games[index]) &&
                    library.games[index].unlock_after.is_none()
                {
                    "  [Locked: Bee Campaign is not unlocked in the imported Unity profile]".to_owned()
                } else {
                    library.games[index].unlock_after.as_ref().map_or_else(
                        || "  [Locked by imported progression]".to_owned(),
                        |gate| format!("  [Locked until {}]", gate.mission_id),
                    )
                }
            } else { text }
        }).collect::<Vec<_>>();
        let mut rows = library.games.iter().enumerate().map(|(index, item)| {
            BattleMenuRow {
                title: item.title.as_str(), status: status[index].as_str(),
                unlocked: unlocked_games[index],
            }
        }).collect::<Vec<_>>();
        for model in &trained {
            rows.push(BattleMenuRow {
                title: &model.title, status: &model.status, unlocked: true,
            });
        }
        // Multiplayer configuration belongs to the player's save directory.
        // It is discovered on each return to the library, so a user can
        // change servers without rebuilding or editing the game package.
        let mut recordings = recorded_library::list(
            save_root,
            library.games.iter().enumerate()
                .filter(|(_, item)| item.kind == "battle")
                .map(|(index, item)|
                    (item.id.clone(), item.title.clone(), games[index].clone())),
        )?;
        recordings.extend(recorded_library::list_campaigns(
            save_root,
            library.games.iter().filter(|item| item.kind == "campaign")
                .map(|item| (item.id.clone(), item.title.clone())),
        )?);
        recordings.extend(recorded_library::list_challenges(
            save_root,
            library.games.iter().filter(|item| item.kind == "challenge")
                .map(|item| (item.id.clone(), item.title.clone())),
        )?);
        recordings.extend(recorded_library::list_trained(
            save_root, trained.iter().map(|model|
                (model.id.clone(), model.title.clone())),
        )?);
        recordings.extend(recorded_library::list_fleet_builds(save_root, true)?);
        recordings.extend(recorded_library::list_frozen_battles(
            save_root, SAVED_FREEPLAY_GAME_ID, "Saved FreePlay Level", true,
        )?);
        recordings.extend(recorded_library::list_frozen_battles(
            save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, "Edited FreePlay Deployment", true,
        )?);
        recorded_library::sort_recent(&mut recordings);
        let join_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Join Multiplayer",
            status: if saved_network.is_file() { "  [Saved server]" } else { "  [LAN]" },
            unlocked: true,
        });
        let host_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Host Multiplayer", status: "  [Private lobby]",
            unlocked: true,
        });
        let recordings_index = rows.len();
        if !recordings.is_empty() {
            rows.push(BattleMenuRow {
                title: "Watch Recorded Battles",
                status: "  [Saved replays]", unlocked: true,
            });
        }
        let freeplay_status = format!(
            "  [FreePlay totals: Bees {} / Humans {} / Draws {}]",
            freeplay_totals.bees, freeplay_totals.humans, freeplay_totals.draws,
        );
        let fleet_builder_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Build Fleet Skirmish",
            status: if !freeplay_unlocked {
                "  [Locked: finish the original Uranus campaign]"
            } else if !original_assets_ready {
                "  [Original campaign combat assets incomplete]"
            } else {
                freeplay_status.as_str()
            },
            unlocked: playable_freeplay,
        });
        let random_freeplay_index = stock_paths.as_ref().map(|_| {
            let index = rows.len();
            rows.push(BattleMenuRow {
                title: "Random FreePlay",
                status: if random_freeplay_factions.contains(&true) { "" }
                    else { "  [Finish Pluto IV to unlock the Training Room]" },
                unlocked: random_freeplay_factions.contains(&true),
            });
            index
        });
        let custom_freeplay_index = stock_paths.as_ref().map(|_| {
            let index = rows.len();
            rows.push(BattleMenuRow {
                title: "Custom FreePlay",
                status: if random_freeplay_factions.contains(&true) { "" }
                    else { "  [Finish Uranus III or Pluto IV to unlock]" },
                unlocked: random_freeplay_factions.contains(&true),
            });
            index
        });
        let freeplay_fleet_index = stock_freeplay.as_ref().map(|_| {
            let index = rows.len();
            rows.push(BattleMenuRow {
                title: "Manage FreePlay Fleet",
                status: if random_freeplay_factions.contains(&true) { "" }
                    else { "  [Finish Uranus III or Pluto IV to unlock]" },
                unlocked: random_freeplay_factions.contains(&true),
            });
            index
        });
        let mut reusable_fleets = HashSet::new();
        let saved_fleet_sources = recordings.iter().filter(|recording|
            recording.game_id == fleet_builder::GAME_ID &&
            matches!(&recording.source, recorded_library::RecordedSource::QuickBattle(source)
                if reusable_fleets.insert(source.clone()))
        ).collect::<Vec<_>>();
        let saved_fleet_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Play Saved Fleet Again",
            status: if saved_fleet_sources.is_empty() {
                "  [No completed fleet setup]"
            } else {
                "  [New battle from prior physical fleet]"
            },
            unlocked: playable_freeplay && !saved_fleet_sources.is_empty(),
        });
        // Source FreePlay exposes previous authored Levels in its menu.
        // An archived quick battle is reusable only if its original start
        // identity was durably saved; old traces without source proof may
        // still be WATCHED, but cannot become a newly played game.
        let named_freeplay_levels=list_saved_freeplay_levels(save_root)?;
        let mut reusable_levels = HashSet::new();
        let saved_level_sources = recordings.iter().filter(|recording| {
            let recorded_library::RecordedSource::QuickBattle(source) = &recording.source
                else { return false; };
            recording.game_id != fleet_builder::GAME_ID &&
                recording.quick_battle_folder().is_some_and(|root|
                    root.join("native-quick-battle-start.json").is_file() &&
                    reusable_levels.insert(if recording.game_id == SAVED_FREEPLAY_ROSTER_GAME_ID {
                        source.clone()
                    } else {
                        root.to_owned()
                    }))
        }).collect::<Vec<_>>();
        let archived_levels_unlocked = playable_freeplay || standalone;
        let named_levels_unlocked = archived_levels_unlocked ||
            (stock_paths.is_some() && random_freeplay_factions.contains(&true));
        let saved_level_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Play Saved Level Again",
            status: if named_freeplay_levels.is_empty() && saved_level_sources.is_empty() {
                "  [No named or source-verified FreePlay levels]"
            } else {
                "  [New battle from original authored setup]"
            },
            unlocked: (named_levels_unlocked && !named_freeplay_levels.is_empty()) ||
                (archived_levels_unlocked && !saved_level_sources.is_empty()),
        });
        let fleet_train_index = rows.len();
        let training_available = fleet_training::training_available();
        rows.push(BattleMenuRow {
            title: "Train Saved Fleet",
            status: if training_available {
                "  [MA-POCA native training]"
            } else {
                "  [Install native training runtime]"
            },
            unlocked: training_available,
        });
        let fleet_training_jobs_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Fleet Training Progress",
            status: "  [Rounds, SPS, checkpoint]", unlocked: true,
        });
        let fleet_benchmark_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Benchmark Fleet Simulation",
            status: if original_assets_ready {
                "  [Measured headless SPS]"
            } else {
                "  [Original campaign combat assets incomplete]"
            },
            unlocked: original_assets_ready,
        });
        let commander_status = commander_name.as_ref()
            .map(|name| format!("  [{name}]")).unwrap_or_default();
        let commander_name_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Commander name", status: &commander_status, unlocked: true,
        });
        let restartable = library.games.iter().enumerate().filter(|(index, game)|
            unlocked_games[*index] && matches!(game.kind.as_str(), "campaign" | "challenge")
        ).map(|(_, game)| game).collect::<Vec<_>>();
        let restart_career_index = rows.len();
        rows.push(BattleMenuRow {
            title: "Restart Campaign or Challenge", status: "", unlocked: !restartable.is_empty(),
        });
        let unity_import_index = rows.len();
        rows.push(BattleMenuRow { title: "Import Unity Saves", status: "", unlocked: true });
        let audio_settings_index = rows.len();
        rows.push(BattleMenuRow { title: "Audio Settings", status: "", unlocked: true });
        let control_settings_index = rows.len();
        rows.push(BattleMenuRow { title: "Controls", status: "", unlocked: true });
        menu_audio.load_preferences(audio_preferences.clone());
        menu_audio.play_menu_music();
        let Some(index) = select_library(&rows, &mut selected, launch_failed)? else { break };
        if index == commander_name_index {
            if let Some(name) = bees_host::presentation::enter_commander_name(
                commander_name.as_deref().unwrap_or_default(),
            )? {
                let result = UnityLibraryProgress::save_commander_name(save_root, &name);
                launch_failed = result.is_err();
                if let Err(error) = result { eprintln!("Could not save commander name: {error}"); }
            }
            continue;
        }
        if index == restart_career_index {
            let result = restart_library_career(save_root, &restartable);
            launch_failed = result.is_err();
            if let Err(error) = result {
                eprintln!("Could not restart native career: {error}");
            }
            continue;
        }
        if index == unity_import_index {
            let result = unity_import_menu::run(
                save_root, &library.games, &games, stock_paths.as_ref(), stock_starting.as_ref(),
                &mut unity_import_folder,
            );
            launch_failed = result.is_err();
            if let Err(error) = result {
                eprintln!("Could not open Unity save import: {error}");
                bees_host::presentation::show_library_notice(
                    "Could not open Unity save import", &[error.to_string()],
                )?;
            }
            continue;
        }
        if index == audio_settings_index {
            bees_host::presentation::show_audio_settings(&mut menu_audio)?;
            continue;
        }
        if index == control_settings_index {
            let result = bees_host::presentation::show_control_settings_for_profile(Some(save_root));
            launch_failed = result.is_err();
            if let Err(error) = result {
                eprintln!("Could not open native control settings: {error}");
            }
            continue;
        }
        menu_audio.set_paused(true);
        let creating_fleet = index == fleet_builder_index;
        let random_freeplay = random_freeplay_index == Some(index);
        let custom_freeplay = custom_freeplay_index == Some(index);
        let managing_freeplay_fleet = freeplay_fleet_index == Some(index);
        let reusing_fleet = index == saved_fleet_index;
        let reusing_level = index == saved_level_index;
        let training_fleet = index == fleet_train_index;
        let inspecting_fleet_training = index == fleet_training_jobs_index;
        let benchmarking_fleet = index == fleet_benchmark_index;
        let trained_index = (index >= library.games.len() &&
            index < library.games.len() + trained.len())
            .then_some(index.saturating_sub(library.games.len()));
        let remote = index == join_index;
        let hosting = index == host_index;
        let watching = !recordings.is_empty() && index == recordings_index;
        let (game_id, game_kind, game_title) = if creating_fleet {
            (fleet_builder::GAME_ID, "custom_fleet", "Build Fleet Skirmish")
        } else if random_freeplay {
            (SAVED_FREEPLAY_ROSTER_GAME_ID, "random_freeplay", "Random FreePlay")
        } else if custom_freeplay {
            (SAVED_FREEPLAY_ROSTER_GAME_ID, "custom_freeplay", "Custom FreePlay")
        } else if managing_freeplay_fleet {
            (SAVED_FREEPLAY_ROSTER_GAME_ID, "manage_fleet", "Manage FreePlay Fleet")
        } else if reusing_fleet {
            (fleet_builder::GAME_ID, "saved_fleet", "Play Saved Fleet Again")
        } else if reusing_level {
            ("saved-freeplay-level", "saved_level", "Play Saved Level Again")
        } else if training_fleet {
            ("fleet-training", "train", "Train Saved Fleet")
        } else if inspecting_fleet_training {
            ("fleet-training-progress", "training_progress", "Fleet Training Progress")
        } else if benchmarking_fleet {
            ("fleet-benchmark", "benchmark", "Benchmark Fleet Simulation")
        } else if watching {
            ("recordings", "recording_library", "Watch Recorded Battles")
        } else if remote {
            ("multiplayer", "remote", "Join Multiplayer")
        } else if hosting {
            ("multiplayer-host", "host", "Host Multiplayer")
        } else if let Some(trained_index) = trained_index {
            let model = &trained[trained_index];
            (model.id.as_str(), "trained", model.title.as_str())
        } else {
            let item = &library.games[index];
            (item.id.as_str(), item.kind.as_str(), item.title.as_str())
        };
        let launch_started = Instant::now();
        println!("{}", json!({
            "kind": "native_game_library_launch",
            "game_id": game_id,
            "game_kind": game_kind,
        }));
        let result: Result<(), Box<dyn Error>> = if creating_fleet {
            (|| {
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(fleet_builder::GAME_ID),
                )?;
                if let Some((source, output)) = recover_generated_library_battle(
                    save_root, fleet_builder::GAME_ID, false,
                )? {
                    println!("{}", json!({
                        "kind": "native_generated_battle_recovered",
                        "source": source, "run": output, "remote_host": false,
                    }));
                    return run_session_with_queen_access(&source, true, true,
                        Some(output), None, None, None, original_queen.as_ref(),
                        original_factory.as_ref(), &original_fighters, NativeRoundArchive::GeneratedBattle);
                }
                let Some(choice) = fleet_builder::choose(
                    save_root, original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters,
                )? else {
                    return Ok::<(), Box<dyn Error>>(());
                };
                let output = new_library_battle_output(save_root, fleet_builder::GAME_ID)?;
                let parent = output.parent().ok_or_else(||
                    invalid("custom skirmish has no archive directory"))?;
                let source = fleet_builder::archive(parent, choice)?;
                let start = QuickBattleStart::capture(&source, false)?
                    .ok_or_else(|| invalid("generated playable fleet has no native recovery"))?;
                save_native_quick_battle_start(&output, &start)?;
                println!("{}", json!({
                    "kind": "native_fleet_skirmish_ready",
                    "source": source,
                    "game_id": fleet_builder::GAME_ID,
                }));
                run_session_with_queen_access(
                    &source, true, true, Some(output), None, None, None,
                    original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters, NativeRoundArchive::GeneratedBattle,
                )
            })()
        } else if managing_freeplay_fleet {
            (|| {
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(SAVED_FREEPLAY_ROSTER_GAME_ID),
                )?;
                if let Some((source, output)) = recover_generated_library_battle(
                    save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, false,
                )? {
                    let battle = output.parent().and_then(Path::file_name)
                        .unwrap_or_default().to_string_lossy();
                    let status = format!("  [{battle}]");
                    let options = [
                        BattleMenuRow { title: "Back to library", status: "", unlocked: true },
                        BattleMenuRow { title: "Resume interrupted FreePlay", status: &status, unlocked: true },
                    ];
                    if bees_host::presentation::select_library_list(
                        "A FreePlay battle is still in progress", &options, &mut 0, false,
                    )? != Some(1) {
                        return Ok(());
                    }
                    return run_session_with_freeplay_access(
                        &source, true, true, Some(output), None, None, None,
                        original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                        saved_freeplay_archive, freeplay_access.as_ref(),
                    );
                }
                if recover_generated_library_battle(save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, true)?.is_some()
                {
                    let rows = [BattleMenuRow {
                        title: "Resume the pending FreePlay battle from Multiplayer",
                        status: "", unlocked: true,
                    }];
                    select_library(&rows, &mut 0, false)?;
                    return Ok(());
                }
                let (stock, _, _) = stock_freeplay.as_ref()
                    .ok_or_else(|| invalid("fleet management needs original stock hulls"))?;
                let paths = stock_paths.as_ref()
                    .ok_or_else(|| invalid("fleet management needs original stock settings"))?;
                unity_freeplay::OwnedFreeplayFleet::manage_squads(
                    save_root, stock_starting.as_ref(), stock, original_queen.as_ref(),
                    unity_freeplay::OriginalSourceFiles {
                        configuration: Some(&paths.configuration),
                        collision_matrix: Some(&paths.collision_matrix),
                        starting_settings: None,
                    },
                    random_freeplay_factions, || {
                        let (totals, _) = scan_library_match_history(&battles, &fish_tank_games)?;
                        Ok(totals)
                    },
                )
            })()
        } else if random_freeplay || custom_freeplay {
            (|| {
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(SAVED_FREEPLAY_ROSTER_GAME_ID),
                )?;
                let (source, output) = if let Some(pending) = recover_generated_library_battle(
                    save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, false,
                )? {
                    pending
                } else {
                    let paths = stock_paths.as_ref()
                        .ok_or_else(|| invalid("FreePlay needs its original source files"))?;
                    let (stock, _, _) = stock_freeplay.as_ref()
                        .ok_or_else(|| invalid("FreePlay needs original stock hulls"))?;
                    let Some(mut draft) = choose_generated_freeplay(
                        save_root, paths, stock, original_queen.as_ref(), stock_starting.as_ref(),
                        &freeplay_visible_ships, random_freeplay_factions, custom_freeplay,
                    )? else { return Ok(()); };
                    if choose_freeplay_rosters(&mut draft, game_title, &saved_fleet_sources,
                        FreeplayRosterUse::Battle {
                            commander_switch: random_freeplay_factions == [true, true],
                            save_draft: custom_freeplay.then_some(save_root),
                        })?.is_none()
                    {
                        return Ok(());
                    }
                    let commander = draft.run["levels"][0]["freeplay_commander_side"].as_i64();
                    let owner = draft.run["imported_freeplay_fleet"]["side"].as_i64();
                    if commander.is_some() && commander != owner {
                        draft.detach_owned_fleet();
                    }
                    stage_saved_freeplay_deployment(save_root, draft)?
                };
                run_session_with_freeplay_access(
                    &source, true, true, Some(output), None, None, None,
                    original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                    saved_freeplay_archive, freeplay_access.as_ref(),
                )
            })()
        } else if reusing_fleet {
            (|| {
                // A completed custom game archives its original physical
                // run and scene, not merely a transient UI fleet layout.
                // Selecting one starts a NEW match; its old trace remains
                // immutable and is never replayed into a career save.
                let picks = saved_fleet_sources.iter().map(|recording|
                    BattleMenuRow {
                        title: &recording.title,
                        status: "  [Start a new match]", unlocked: true,
                    }
                ).collect::<Vec<_>>();
                let mut choice = 0_usize;
                let Some(index) = select_library(&picks, &mut choice, false)?
                    else { return Ok::<(), Box<dyn Error>>(()); };
                let recorded = saved_fleet_sources[index];
                let recorded_library::RecordedSource::QuickBattle(source) =
                    &recorded.source
                    else { return Err(invalid("saved fleet has no original physical run").into()); };
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(fleet_builder::GAME_ID),
                )?;
                if let Some((recovery_source, output)) = recover_generated_library_battle(
                    save_root, fleet_builder::GAME_ID, false,
                )? {
                    // Existing interrupted game owns its frozen start and
                    // must be completed before another new fleet is minted.
                    return run_session_with_queen_access(&recovery_source, true, true,
                        Some(output), None, None, None, original_queen.as_ref(),
                        original_factory.as_ref(), &original_fighters, NativeRoundArchive::GeneratedBattle);
                }
                let start = QuickBattleStart::capture(source, false)?
                    .ok_or_else(|| invalid("saved fleet source is no longer playable"))?;
                let output = stage_generated_library_round(save_root, fleet_builder::GAME_ID, &start)?;
                println!("{}", json!({
                    "kind": "native_saved_fleet_battle_ready",
                    "source": source, "run": output,
                    "source_recording": recorded.trace,
                }));
                run_session_with_queen_access(
                    source, true, true, Some(output), None, None, None,
                    original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters, NativeRoundArchive::GeneratedBattle,
                )
            })()
        } else if reusing_level {
            (|| {
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(SAVED_FREEPLAY_ROSTER_GAME_ID),
                )?;
                if let Some((source, output)) = recover_generated_library_battle(
                    save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, false,
                )? {
                    return run_session_with_freeplay_access(
                        &source, true, true, Some(output), None, None, None,
                        original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                        saved_freeplay_archive, freeplay_access.as_ref(),
                    );
                }
                let random = named_levels_unlocked &&
                    named_freeplay_levels.iter().any(|level| level.schema_version == 3);
                let compatible_saved = |level: &SavedFreeplayLevel| {
                    if level.schema_version == 3 {
                        level.commander_side.is_none_or(|side|
                            freeplay_faction_unlocked(random_freeplay_factions, side))
                    } else { archived_levels_unlocked }
                };
                let choices = random.then_some(BattleMenuRow {
                    title: "Choose a random saved level", status: "  [Choose your faction]", unlocked: true,
                }).into_iter().chain(named_freeplay_levels.iter().map(|level| BattleMenuRow {
                    title: &level.name,
                    status: if compatible_saved(level) { "  [Saved by player; physical assets pinned]" }
                        else { "  [Faction locked]" },
                    unlocked: named_levels_unlocked && compatible_saved(level),
                })).chain(saved_level_sources.iter().map(|recording| BattleMenuRow {
                    title: &recording.title,
                    status: if recording.game_id == SAVED_FREEPLAY_ROSTER_GAME_ID {
                        "  [Reopen edited squad selection]"
                    } else {
                        "  [Reopen source-verified recorded setup]"
                    },
                    unlocked: archived_levels_unlocked,
                })).collect::<Vec<_>>();
                let mut selected = 0;
                let Some(choice) = select_library(&choices, &mut selected, false)?
                    else { return Ok::<(), Box<dyn Error>>(()); };
                let named_choice = choice.checked_sub(usize::from(random));
                let named = match named_choice {
                    None => {
                        let Some(choice) = choose_random_saved_freeplay(
                            save_root, &named_freeplay_levels, random_freeplay_factions,
                        )?
                            else { return Ok(()); };
                        Some(choice)
                    }
                    Some(index) => named_freeplay_levels.get(index).map(|level| {
                        let source = verify_saved_freeplay_level(save_root, level)?;
                        if !archived_levels_unlocked && !saved_freeplay_commander(&source, level)?
                            .is_some_and(|side| freeplay_faction_unlocked(random_freeplay_factions, side))
                        {
                            return Err(invalid("saved FreePlay level needs its original faction unlock").into());
                        }
                        Ok::<_, Box<dyn Error>>((level, source))
                    }).transpose()?,
                };
                if let Some((level, source)) = named {
                    return match choose_saved_freeplay_deployment(
                        &source, level, &saved_fleet_sources, freeplay_access.as_ref(),
                        random_freeplay_factions, None,
                    )? {
                        SavedFreeplaySelection::Cancelled => Ok(()),
                        SavedFreeplaySelection::Original => run_library_quick_battle_with_freeplay(
                            save_root, SAVED_FREEPLAY_GAME_ID, &source,
                            original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                            if level.schema_version == 3 { saved_freeplay_archive }
                            else { NativeRoundArchive::QuickBattle },
                            freeplay_access.as_ref(),
                        ),
                        SavedFreeplaySelection::Variant(variant) => {
                            let (source, output) = stage_saved_freeplay_deployment(save_root, variant)?;
                            run_session_with_freeplay_access(
                                &source, true, true, Some(output), None, None, None,
                                original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                                saved_freeplay_archive, freeplay_access.as_ref(),
                            )
                        }
                    };
                }
                let index = named_choice.expect("recorded Level has a list index");
                let recording = saved_level_sources[index - named_freeplay_levels.len()];
                let recorded_library::RecordedSource::QuickBattle(source) =
                    &recording.source else {
                        return Err(invalid("saved FreePlay Level has no authored source").into());
                    };
                let original = recording.quick_battle_folder()
                    .ok_or_else(|| invalid("saved FreePlay level lacks a numbered battle root"))?;
                let prior = QuickBattleStart::load(&original.join("native-quick-battle-start.json"))?;
                let current = QuickBattleStart::capture(source, false)?
                    .ok_or_else(|| invalid("saved FreePlay Level no longer has source recovery"))?;
                let archived_source = original.join("replay-source-run.json").canonicalize();
                let source_matches = prior.source_config == current.source_config ||
                    archived_source.is_ok_and(|source| source == current.source_config) ||
                    (recording.game_id == SAVED_FREEPLAY_ROSTER_GAME_ID &&
                        original.parent().is_some_and(|game| generated_round_source(game, &prior)
                            .is_ok_and(|source| source == current.source_config)));
                if prior.remote_host || current.remote_host || !source_matches ||
                    prior.source_sha256 != current.source_sha256 ||
                    prior.assets_sha256.as_ref().is_none_or(|asset|
                        Some(asset)!=current.assets_sha256.as_ref())
                {
                    return Err(invalid(
                        "saved FreePlay setup differs from its original source or asset manifest",
                    ).into());
                }
                if recording.game_id == SAVED_FREEPLAY_ROSTER_GAME_ID {
                    let saved = SavedFreeplayLevel {
                        schema_version: 3,
                        name: recording.title.clone(),
                        source_config: current.source_config.clone(),
                        source_sha256: current.source_sha256.clone(),
                        assets_sha256: current.assets_sha256.clone()
                            .ok_or_else(|| invalid("saved FreePlay source has no asset hashes"))?,
                        commander_side: None,
                        unity_import_sha256: None,
                    };
                    let (source, output) = match choose_saved_freeplay_deployment(
                        source, &saved, &saved_fleet_sources, freeplay_access.as_ref(),
                        random_freeplay_factions, None,
                    )? {
                        SavedFreeplaySelection::Cancelled => return Ok(()),
                        SavedFreeplaySelection::Original => (source.clone(), stage_generated_library_round(
                            save_root, SAVED_FREEPLAY_ROSTER_GAME_ID, &current,
                        )?),
                        SavedFreeplaySelection::Variant(variant) =>
                            stage_saved_freeplay_deployment(save_root, variant)?,
                    };
                    return run_session_with_freeplay_access(
                        &source, true, true, Some(output), None, None, None,
                        original_queen.as_ref(), original_factory.as_ref(), &original_fighters,
                        saved_freeplay_archive, freeplay_access.as_ref(),
                    );
                }
                let archive = if recording.game_id == SAVED_FREEPLAY_GAME_ID {
                    saved_freeplay_archive
                } else {
                    NativeRoundArchive::QuickBattle
                };
                run_library_quick_battle_with_freeplay(
                    save_root, &recording.game_id, source,
                    original_queen.as_ref(), original_factory.as_ref(), &original_fighters, archive,
                    freeplay_access.as_ref(),
                )
            })()
        } else if training_fleet {
            fleet_training::choose_and_train(save_root, &saved_fleet_sources, freeplay_access.as_ref())
        } else if inspecting_fleet_training {
            fleet_training::inspect_training_jobs(save_root)
        } else if benchmarking_fleet {
            (|| {
                let Some(choice) = fleet_builder::choose_benchmark(
                    original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters)? else {
                    return Ok::<(), Box<dyn Error>>(());
                };
                let output = new_library_battle_output(save_root, "fleet-benchmark")?;
                let parent = output.parent().ok_or_else(||
                    invalid("native benchmark has no archive directory"))?;
                let source = fleet_builder::archive(parent, choice)?;
                // The same physical RunConfig enters the headless path.
                // No window, model worker, invented result or independent
                // training simulator is involved in this measurement.
                run_session(&source, false, false, Some(output.clone()),
                    None, None, None)?;
                fleet_builder::show_benchmark_result(&output)
            })()
        } else if watching {
            (|| {
                let rows = recordings.iter().map(|recording| BattleMenuRow {
                    title: &recording.title, status: &recording.status, unlocked: true,
                }).collect::<Vec<_>>();
                let mut replay_selected = 0;
                if let Some(chosen) = select_library(&rows, &mut replay_selected, false)? {
                    let recording = &recordings[chosen];
                    println!("{}", json!({
                        "kind": "native_game_recording_selected",
                        "source_game_id": recording.game_id,
                        "source_kind": match &recording.source {
                            recorded_library::RecordedSource::QuickBattle(_) => "quick_battle",
                            recorded_library::RecordedSource::TrainedBattle(_) => "trained_policy",
                            recorded_library::RecordedSource::CampaignSetup(_) => "campaign",
                        },
                        "recording": recording.trace,
                    }));
                    let output = new_library_battle_output(save_root, &recording.game_id)?;
                    match &recording.source {
                        recorded_library::RecordedSource::QuickBattle(config) |
                        recorded_library::RecordedSource::TrainedBattle(config) =>
                            run_session_with_queen_access(
                                config, true, true, Some(output),
                                None, Some(recording.trace.clone()), None,
                                original_queen.as_ref(), original_factory.as_ref(),
                                &original_fighters, NativeRoundArchive::Nested,
                            )?,
                        recorded_library::RecordedSource::CampaignSetup(path) => {
                            let setup = CampaignReplaySetup::load(path, true)?;
                            // Watching a prior campaign is not a new career
                            // outcome. run_battle filters receipts whenever
                            // replay_inputs is supplied; this saved setup
                            // restores only the original physical fleet.
                            run_session(&setup.source_config, true, true,
                                Some(output), None, Some(recording.trace.clone()),
                                Some(setup.mission()))?;
                        },
                    }
                }
                Ok::<(), Box<dyn Error>>(())
            })()
        } else if remote {
            (|| {
                use bees_host::presentation::{choose_multiplayer_join, MultiplayerJoin};
                let initial = if last_multiplayer_join.is_some() {
                    last_multiplayer_join.clone()
                } else {
                    match fs::read(&saved_network) {
                        Ok(bytes) => match serde_json::from_slice::<NativeSavedNetwork>(&bytes) {
                            Ok(saved) => Some(MultiplayerJoin {
                                address: saved.address,
                                token_file: saved.token_file,
                                trusted_ca_file: saved.trusted_ca_file,
                                side: saved.side,
                                spectator: saved.spectator,
                            }),
                            Err(_) => {
                                eprintln!("Could not read saved multiplayer settings");
                                None
                            }
                        },
                        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                        Err(error) => return Err(error.into()),
                    }
                };
                let Some((connection, remember)) = choose_multiplayer_join(initial)? else {
                    return Ok(());
                };
                if remember {
                    bees_host::checkpoint_file::persist_atomic_json(&saved_network, &NativeSavedNetwork {
                        address: connection.address.clone(),
                        token_file: connection.token_file.clone(),
                        trusted_ca_file: connection.trusted_ca_file.clone(),
                        side: connection.side,
                        spectator: connection.spectator,
                    })?;
                }
                let token_file = save_root.join(&connection.token_file);
                let trusted_ca = connection.trusted_ca_file.as_ref().map(|path|
                    save_root.join(path)
                );
                let session_name = if connection.spectator {
                    "multiplayer-spectator-session.json"
                } else {
                    "multiplayer-session.json"
                };
                let result = bees_host::presentation::connect_remote_with_trust(
                    &connection.address, &token_file, connection.side,
                    Some(&save_root.join(session_name)),
                    Some(&save_root.join("audio-settings.json")),
                    connection.spectator, trusted_ca.as_deref(),
                );
                last_multiplayer_join = Some(connection);
                result
            })()
        } else if hosting {
            (|| {
                use bees_host::presentation::choose_multiplayer_host;
                let saved = match &last_multiplayer_host {
                    Some(settings) => Some(settings.clone()),
                    None => match fs::read(&saved_host) {
                        Ok(bytes) => serde_json::from_slice::<NativeSavedHost>(&bytes)
                            .inspect_err(|_| eprintln!("Could not read saved multiplayer host settings"))
                            .ok(),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                        Err(error) => return Err(error.into()),
                    },
                };
                let mut game_ids = library.games.iter()
                    .map(|item| item.id.as_str())
                    .chain(trained.iter().map(|model| model.id.as_str()))
                    .collect::<Vec<_>>();
                let mut host_rows = rows[..join_index].iter().map(|row| BattleMenuRow {
                    title: row.title, status: row.status, unlocked: row.unlocked,
                }).collect::<Vec<_>>();
                if playable_freeplay {
                    game_ids.push(fleet_builder::GAME_ID);
                    host_rows.push(BattleMenuRow {
                        title: "Build Fleet Skirmish", status: "  [Custom native fleets]",
                        unlocked: true,
                    });
                }
                let mut selected_game = saved.as_ref().and_then(|settings|
                    game_ids.iter().position(|&id| id == settings.game_id))
                    .or_else(|| game_ids.iter().position(|&id| id == "two-player"))
                    .unwrap_or(0);
                let Some(game_index) = select_library(&host_rows, &mut selected_game, false)?
                    else { return Ok(()) };
                let listen = saved.as_ref().map_or_else(
                    || "127.0.0.1:7284".to_owned(), |settings| settings.listen.clone(),
                );
                let tokens_file = saved.as_ref().map_or_else(
                    || Path::new(""), |settings| settings.tokens_file.as_path(),
                );
                let certificate = saved.as_ref().and_then(|settings|
                    settings.tls_certificate_der.as_deref()
                );
                let private_key = saved.as_ref().and_then(|settings|
                    settings.tls_private_key_der.as_deref()
                );
                let Some((listen, tokens_file, tls_certificate_der, tls_private_key_der, remember)) =
                    choose_multiplayer_host(listen, tokens_file, certificate, private_key)?
                    else { return Ok(()) };
                let tokens_file = if tokens_file.as_os_str().is_empty() ||
                    tokens_file == Path::new(GENERATED_HOST_TOKEN_MAP)
                {
                    let directory = prepare_multiplayer_invites(save_root)?;
                    let is_trained = (library.games.len()..join_index).contains(&game_index);
                    if is_trained {
                        PathBuf::from(GENERATED_HOST_TOKEN_MAP)
                    } else {
                        let folder = directory.display().to_string();
                        let invite_rows = [
                            BattleMenuRow {
                                title: "Host two human commanders",
                                status: "  [Share side-1.token and side-2.token]",
                                unlocked: true,
                            },
                            BattleMenuRow {
                                title: "Host one commander on side 1",
                                status: "  [Share side-1.token; opposing faction is AI]",
                                unlocked: true,
                            },
                            BattleMenuRow {
                                title: "Host one commander on side 2",
                                status: "  [Share side-2.token; opposing faction is AI]",
                                unlocked: true,
                            },
                            BattleMenuRow {
                                title: "Read-only viewers use spectator token matching their permitted side",
                                status: "", unlocked: false,
                            },
                            BattleMenuRow { title: &folder, status: "", unlocked: false },
                        ];
                        let mut selected = 0;
                        let Some(index) = select_library(&invite_rows, &mut selected, false)?
                            else { return Ok(()) };
                        match index {
                            0 => PathBuf::from(GENERATED_HOST_TOKEN_MAP),
                            1 | 2 => PathBuf::from(GENERATED_SINGLE_SIDE_TOKEN_MAPS[index - 1]),
                            _ => return Err(invalid("invalid generated multiplayer invitation selection").into()),
                        }
                    }
                } else {
                    tokens_file
                };
                let settings = NativeSavedHost {
                    game_id: game_ids[game_index].to_owned(), listen, tokens_file,
                    tls_certificate_der, tls_private_key_der,
                };
                if remember {
                    bees_host::checkpoint_file::persist_atomic_json(&saved_host, &settings)?;
                }
                let result = run_library_host(&settings, save_root, &library, &games, &trained,
                    playable_freeplay, original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters);
                last_multiplayer_host = Some(settings);
                result
            })()
        } else if let Some(trained_index) = trained_index {
            // A selected trained model can still run the exact original
            // AI-vs-AI rollout, or become a human opponent on either
            // physical side without a training-only alternative game.
            (|| {
                let _writer = battle_catalog::CampaignWriterLease::acquire(
                    &save_root.join("battles").join(game_id),
                )?;
                if let Some((source, output)) = recover_generated_library_battle(
                    save_root, game_id, false,
                )? {
                    println!("{}", json!({
                        "kind": "native_generated_battle_recovered",
                        "source": source, "run": output, "remote_host": false,
                    }));
                    return run_session_with_queen_access(
                        &source, true, true, Some(output), None, None, None,
                        original_queen.as_ref(), original_factory.as_ref(),
                        &original_fighters, NativeRoundArchive::GeneratedBattle,
                    );
                }
                let model = trained[trained_index].pin()?;
                let compatible = model.challenge_levels()?;
                let can_play = [0, 1].map(|side| compatible.iter().any(|arena| arena[side]));
                let choices = [
                    BattleMenuRow {
                        title: "Fight trained policy as Bees (side 1)",
                        status: if can_play[0] { "" } else { "  [No compatible arena]" },
                        unlocked: can_play[0],
                    },
                    BattleMenuRow {
                        title: "Fight trained policy as Humans (side 2)",
                        status: if can_play[1] { "" } else { "  [No compatible arena]" },
                        unlocked: can_play[1],
                    },
                    BattleMenuRow {
                        title: "Watch original trained-policy battle",
                        status: "  [Original AI teams]",
                        unlocked: true,
                    },
                ];
                let mut choice = can_play.iter().position(|&available| available).unwrap_or(2);
                let Some(mode) = select_library(&choices, &mut choice, false)?
                    else { return Ok::<(), Box<dyn Error>>(()); };
                // One trained session can contain many independent
                // physical arenas. Let the player choose the actual
                // source Level rather than silently rejecting multi-world
                // sessions or launching every training world at once.
                let levels = model.playable_levels();
                let Some(level_index) = model.choose_level(|index| mode == 2 || compatible[index][mode])?
                    else { return Ok(()); };
                let output = new_library_battle_output(save_root, game_id)?;
                let parent = output.parent()
                    .ok_or_else(|| invalid("missing trained battle archive"))?;
                let source = if mode < 2 {
                    model.archive_challenge(
                        parent, if mode == 0 { 1 } else { 2 }, level_index,
                    )?
                } else {
                    // Freeze the selected source Level and its first
                    // original episode, not a whole trainer world pool.
                    model.archive_playable(parent, level_index)?
                };
                let start = QuickBattleStart::capture(&source, false)?
                    .ok_or_else(|| invalid("archived trained game has no native recovery"))?;
                save_native_quick_battle_start(&output, &start)?;
                println!("{}", json!({
                    "kind": "native_trained_game_mode",
                    "game_id": game_id,
                    "mode": if mode == 2 { "original_ai" } else { "human_challenge" },
                    "human_side": if mode < 2 { Some(if mode == 0 { 1 } else { 2 }) } else { None },
                    "source_level_index": level_index,
                    "source_world_id": levels[level_index].0,
                    "source_level_id": levels[level_index].1,
                    "archived_run": source,
                }));
                run_session_with_queen_access(
                    &source, true, true, Some(output), None, None, None,
                    original_queen.as_ref(), original_factory.as_ref(),
                    &original_fighters, NativeRoundArchive::GeneratedBattle,
                )
            })()
        } else if matches!(game_kind, "campaign" | "challenge") {
            let fish_tank_target = if game_kind == "campaign" {
                library.games.iter().zip(&games).find_map(|(game, config)| {
                    game.unlock_after_playtime.as_ref()
                        .filter(|gate| gate.campaign_id == game_id)
                        .map(|_| FishTankLibraryTarget { save_root, game_id: &game.id, config })
                })
            } else { None };
            let practice = stock_paths.as_ref().zip(stock_freeplay.as_ref()).map(|(paths, (stock, _, _))|
                CampaignPracticeAccess {
                    save_root,
                    stock,
                    queen: original_queen.as_ref(),
                    originals: unity_freeplay::OriginalSourceFiles {
                        configuration: Some(&paths.configuration),
                        collision_matrix: Some(&paths.collision_matrix),
                        starting_settings: None,
                    },
                });
            let base = career_saves::library_base(save_root, game_kind, game_id);
            career_saves::active(&base).map_err(Box::<dyn Error>::from).and_then(|career|
                run_menu(&games[index], &career, bee_queen_unlocked, fish_tank_target, practice))
        } else {
            run_library_quick_battle(
                save_root, game_id, &games[index],
                original_queen.as_ref(), original_factory.as_ref(),
                &original_fighters, NativeRoundArchive::QuickBattle,
            )
        };
        launch_failed = result.is_err();
        println!("{}", json!({
            "kind": "native_game_library_return",
            "game_id": game_id,
            "game_kind": game_kind,
            "success": !launch_failed,
            "session_wall_seconds": launch_started.elapsed().as_secs_f64(),
        }));
        if let Err(error) = result {
            eprintln!("Could not open {game_title}: {error}");
        }
    }
    Ok(())
}

#[cfg(feature = "client")]
fn show_new_campaign_debrief(
    title: &str, mission_id: &str, previous_matches: u64,
    progress: &battle_catalog::CampaignProgress<'_>,
) -> Result<(), Box<dyn Error>> {
    if progress.career_match_results().played <= previous_matches {
        return Ok(());
    }
    let (career_score, score_history_complete) = progress.campaign_score_summary();
    let awards = progress.latest_mission_awards(mission_id).unwrap_or_default();
    bees_host::presentation::show_campaign_debrief(
        bees_host::presentation::NativeCampaignDebrief {
            title,
            victory: progress.latest_victory(mission_id),
            battle_score: progress.latest_mission_battle_score(mission_id),
            score_change: progress.latest_mission_score_delta(mission_id),
            career_score, score_history_complete,
            match_counts: progress.latest_mission_match_counts(mission_id),
            awards,
        },
    )?;
    Ok(())
}

#[cfg(feature = "client")]
fn show_original_challenge_completion(
    catalog: &battle_catalog::BattleCatalog,
    previously_completed: bool,
    progress: &battle_catalog::CampaignProgress<'_>,
    audio_preferences: &Path,
) -> Result<bool, Box<dyn Error>> {
    if !matches!(catalog.campaign_id.as_deref(),
        Some("original-human-challenge" | "original-bee-challenge")) ||
        previously_completed || !progress.completed("challenge-09")
    {
        return Ok(false);
    }
    // The canonical career receipt already committed the final win,
    // cumulative score and Queen reveal. Reuse the normal native dialogue
    // window, not a second ending/simulation or mutable completion flag.
    bees_host::presentation::show_campaign_intermission(
        &[bees_host::presentation::NativeCampaignIntermission::ChallengeCompleted],
        audio_preferences,
    )?;
    Ok(true)
}

#[cfg(feature = "client")]
struct CampaignPracticeAccess<'a> {
    save_root: &'a Path,
    stock: &'a OriginalGameSources,
    queen: Option<&'a Value>,
    originals: unity_freeplay::OriginalSourceFiles<'a>,
}

#[cfg(feature = "client")]
fn run_campaign_practice(
    catalog: &battle_catalog::BattleCatalog, entry: &battle_catalog::BattleEntry,
    root: &Path, output_root: &Path, access: &CampaignPracticeAccess<'_>,
) -> Result<(), Box<dyn Error>> {
    let variant = {
        let _writer = battle_catalog::CampaignWriterLease::acquire(output_root)?;
        let progress = catalog.load_progress(output_root)?;
        let mission = entry.mission.as_ref().filter(|mission| mission.unlocked(&progress))
            .ok_or_else(|| invalid("practice needs an unlocked campaign mission"))?;
        let side = mission.player_side;
        let config = resolve(root, entry.config_for(&progress));
        let (template, _, assets) = load_native_fleet_edit_source(&config)?;
        let mut source = template.clone();
        let casualties = mission.persist_fleet_losses.then(|| progress.lost_player_fleet_ids(side))
            .transpose()?;
        let created = progress.created_squads_for_side(side);
        let tactics = progress.tactics_for_side(side);
        let mut roster = progress.authored_roster_for_side(side);
        roster.retain(|(id, _, _)| casualties.as_ref().is_none_or(|lost| !lost.contains(id)));
        let mut purchases = progress.purchases_for_side(side);
        purchases.retain(|ship| ship.saved_squad_id > 0 &&
            casualties.as_ref().is_none_or(|lost| !lost.contains(&ship.fleet_ship_id)));
        compose_campaign_player_fleet(&mut source, &template, &assets, CampaignFleetState {
            exact_deployment: true,
            side, created: &created, tactics: &tactics, roster: &roster,
            purchases: &purchases, casualties: casualties.as_ref(),
            casualty_refills: &progress.casualty_refills,
        })?;
        source.finalize_campaign_squad_tactics(side, &tactics, &assets)
            .map_err(|error| contextual("campaign practice formation", error))?;
        unity_freeplay::prepare_campaign_practice(
            &source, side, &progress, access.stock, access.queen, access.originals,
        )?
    };
    if let Some(variant) = variant {
        run_squad_practice(access.save_root, variant)?;
    }
    Ok(())
}

#[cfg(feature = "client")]
fn run_menu(
    catalog_path: &Path, output_root: &Path, bee_queen_unlocked: bool,
    fish_tank_target: Option<FishTankLibraryTarget<'_>>,
    practice: Option<CampaignPracticeAccess<'_>>,
) -> Result<(), Box<dyn Error>> {
    let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(
        &fs::read(catalog_path)?
    )?;
    let progress = catalog.load_progress(output_root)?;
    if let Some(side) = catalog.battles.get(campaign_menu_focus(&catalog, &progress))
        .and_then(|entry| entry.mission.as_ref())
        .map(|mission| mission.player_side)
    {
        let profile_root = career_saves::profile_root(output_root)
            .map(Path::to_owned)
            .unwrap_or_else(|| default_native_user_save_root(
                catalog_path.parent().unwrap_or(output_root),
            ));
        if show_lost_campaign_if_needed(
            &progress, side, &profile_root.join("audio-settings.json"),
        )? {
            return Ok(());
        }
    }
    run_campaign_game_menu(catalog_path, output_root, false, bee_queen_unlocked, fish_tank_target, practice)?;
    Ok(())
}

#[cfg(feature = "client")]
fn show_lost_campaign_if_needed(
    progress: &battle_catalog::CampaignProgress<'_>, side: i32, audio_settings: &Path,
) -> Result<bool, Box<dyn Error>> {
    if progress.has_living_fleet(side) != Some(false) { return Ok(false); }
    let _ = bees_host::presentation::show_campaign_intermission(
        &[bees_host::presentation::NativeCampaignIntermission::LostCampaign],
        audio_settings,
    )?;
    Ok(true)
}

#[cfg(feature = "client")]
fn campaign_menu_focus(catalog: &battle_catalog::BattleCatalog, progress: &battle_catalog::CampaignProgress<'_>) -> usize {
    let playable = |entry: &battle_catalog::BattleEntry| {
        entry.mission.as_ref().is_some_and(|mission| mission.unlocked(progress))
    };
    catalog.battles.iter().position(|entry| playable(entry) &&
        entry.mission.as_ref().is_some_and(|mission| !progress.attempted(&mission.id)))
        .or_else(|| catalog.battles.iter().rposition(playable))
        .unwrap_or(0)
}

#[cfg(feature = "client")]
fn campaign_menu_advanced(
    catalog: &battle_catalog::BattleCatalog, mission_id: &str,
    previous: &battle_catalog::CampaignProgress<'_>, current: &battle_catalog::CampaignProgress<'_>,
) -> bool {
    (!previous.completed(mission_id) && current.completed(mission_id)) ||
        catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
            .any(|mission| !mission.unlocked(previous) && mission.unlocked(current))
}

#[cfg(feature = "client")]
fn campaign_tactics_formation_previews(
    catalog: &battle_catalog::BattleCatalog, root: &Path, progress: &battle_catalog::CampaignProgress<'_>,
    side: i32, classes: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<HashMap<i64, bees_host::presentation::NativeTacticsFormationPreview>, Box<dyn Error>> {
    use bees_host::presentation::{
        FreeplayFormationSlot, NativeTacticsFormationPreview, NativeTacticsFormationShip,
    };
    let mut routes = catalog.battles.iter().filter_map(|entry|
        entry.mission.as_ref().filter(|mission|
            mission.player_side == side && mission.unlocked(progress)).map(|mission| (entry, mission)));
    let Some((entry, mission)) = routes.clone().find(|(_, mission)| !progress.completed(&mission.id))
        .or_else(|| routes.next_back()) else { return Ok(HashMap::new()) };
    let config = resolve(root, entry.config_for(progress)).canonicalize()?;
    let (template, _, assets) = load_native_fleet_edit_source(&config)?;
    let dead = mission.persist_fleet_losses.then(|| progress.lost_player_fleet_ids(side)).transpose()?;
    let created = progress.created_squads_for_side(side);
    let tactics = progress.tactics_for_side(side);
    let mut roster = progress.authored_roster_for_side(side);
    let mut purchases = progress.purchases_for_side(side);
    roster.retain(|(id, _, _)| dead.as_ref().is_none_or(|dead| !dead.contains(id)));
    purchases.retain(|ship| ship.saved_squad_id > 0 &&
        dead.as_ref().is_none_or(|dead| !dead.contains(&ship.fleet_ship_id)));
    let mut source = template.clone();
    compose_campaign_player_fleet(&mut source, &template, &assets, CampaignFleetState {
        exact_deployment: true,
        side, created: &created, tactics: &tactics, roster: &roster, purchases: &purchases,
        casualties: dead.as_ref(), casualty_refills: &progress.casualty_refills,
    })?;
    let physical = source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) if ship.side == side && !ship.vitals.is_dead() &&
            source.fleet.get(ship.entity_id).is_some_and(|fleet| fleet.has_persistent_fleet_value) =>
            Some((ship.entity_id, ship)),
        _ => None,
    }).collect::<HashMap<_, _>>();
    let mut previews = HashMap::new();
    for squad in &source.source_squads {
        let Some(saved_id) = squad.saved_squad_id.filter(|_|
            squad.side == side && squad.player_permissions.user_controlled)
        else { continue };
        let Some(ships) = squad.members.iter().enumerate()
            .filter_map(|(index, id)| physical.get(id).map(|ship| (index, ship)))
            .map(|(member_index, ship)| {
            let fleet_ship_id = ship.fleet_ship_id?;
            let offset = source.authored_formation_offset(ship.entity_id)?;
            let class = classes.by_type(ship.ship_type).map(|class| class.name.as_str()).unwrap_or("Ship");
            let hull = match progress.fleet_ship_name(fleet_ship_id) {
                Some(name) => format!("{name} ({class} #{fleet_ship_id})"),
                None => format!("{class} #{fleet_ship_id}"),
            };
            Some(NativeTacticsFormationShip {
                fleet_ship_id, member_index, slot: FreeplayFormationSlot {
                    hull, ship_type: ship.ship_type, offset: [offset.x, offset.y],
                    footprint: [ship.game_movement.half_width.max(1.0) * 2.0,
                        ship.game_movement.half_height.max(1.0) * 2.0],
                    vacant: false,
                },
            })
        }).collect::<Option<Vec<_>>>() else { continue };
        if !ships.is_empty() {
            previews.insert(saved_id, NativeTacticsFormationPreview { member_count: squad.members.len(), ships });
        }
    }
    Ok(previews)
}

/// The local and hosted campaign launchers share the entire original
/// player fleet editor. A hosted selection returns its authorized mission
/// and side without ever advancing a World; only the child --serve runtime
/// may simulate and publish that campaign battle.
#[cfg(feature = "client")]
fn run_campaign_game_menu(
    catalog_path: &Path, output_root: &Path, hosted: bool,
    bee_queen_unlocked: bool,
    fish_tank_target: Option<FishTankLibraryTarget<'_>>,
    practice: Option<CampaignPracticeAccess<'_>>,
) -> Result<Option<(String, i32)>, Box<dyn Error>> {
    use bees_host::game_audio::NativeUiFeedback;
    use bees_host::presentation::{
        BattleMenuRow, NativeBattleMenuAction, NativeShopMenuRow, NativeShipyardDraft,
        NativeTransferMenuRow, NativeCreateSquadMenuRow,
        NativeDeleteSquadMenuRow, NativeTacticsMenuRow,
        NativeNameMenuRow, NativeNameTarget, NativeCampaignMenuStats,
        select_battle, select_library, show_campaign_intermission, show_library_notice,
        confirm_disable_campaign_tips,
        NativeCampaignIntermission, NativeControls,
    };

    let catalog_path = catalog_path.canonicalize()?;
    let catalog: battle_catalog::BattleCatalog = serde_json::from_slice(&fs::read(&catalog_path)?)?;
    catalog.validate()?;
    let root = catalog_path.parent().ok_or_else(|| invalid("missing catalog directory"))?;
    fs::create_dir_all(output_root)?;
    let ship_classes = bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .map_err(|error| contextual("Shipyard ship classes", error))?;
    let mut progress = catalog.load_progress(output_root)?;
    let mut seen_intermission = HashSet::<String>::new();
    let mut selected = campaign_menu_focus(&catalog, &progress);
    let mut number = 0_u64;
    let mut launch_failed = false;
    let mut menu_audio = bees_host::game_audio::NativeGameAudio::new();
    let mut feedback = None;
    let mut rejected_tactics = None::<(NativeSavedSquadTactics, String)>;
    let mut rejected_purchase = None::<NativeShipyardDraft>;
    let profile_root = career_saves::profile_root(output_root)
        .map(Path::to_owned).unwrap_or_else(|| default_native_user_save_root(root));
    let audio_preferences = profile_root.join("audio-settings.json");
    let mut controls = NativeControls::load_for_profile(Some(&profile_root))?;
    // Unity asks this only when entering the Human campaign. Attempts in a
    // Bee campaign or a quick battle must not suppress that first-entry prompt.
    const HUMAN_CAMPAIGN_SIDE: i32 = 2;
    let is_human_campaign = catalog.unity_career_mode(HUMAN_CAMPAIGN_SIDE) ==
        Some(battle_catalog::UnityCareerMode::Campaign);
    let has_attempted_human_campaign = catalog.battles.iter()
        .filter_map(|entry| entry.mission.as_ref())
        .filter(|mission| mission.player_side == HUMAN_CAMPAIGN_SIDE)
        .any(|mission| progress.attempted(&mission.id));
    if !hosted && is_human_campaign && !has_attempted_human_campaign &&
        !controls.has_started_human_campaign() && controls.show_campaign_tooltips() &&
        !controls.has_played_before() &&
        steam_auth::has_played_before() == Some(true)
    {
        controls.mark_played_before();
    }
    if !hosted && is_human_campaign && !has_attempted_human_campaign &&
        !controls.has_started_human_campaign() &&
        controls.has_played_before() && controls.show_campaign_tooltips() &&
        confirm_disable_campaign_tips()?
    {
        if let Err(error) = controls.disable_campaign_tooltips() {
            eprintln!("Could not save campaign tip preference: {error}");
            show_library_notice("Campaign tips preference was not saved",
                &[error.to_string()])?;
        }
    }
    // Scenario cap values are immutable authored Level options. Cache the
    // parsed cap once per route/config; progress can redirect a mission to
    // a different physical Level after the preceding result.
    let mut supply_caps =
        HashMap::<(PathBuf, i32), Option<SourceSupplyCapacity>>::new();
    let mut shipyard_visible_for_preparation = false;
    loop {
        // The interrupted physical World owns the original HiveMind
        // requests, fleet inventory and frozen victory rewards. Offer one
        // resume choice without performing any new fleet-edit scene scans
        // or opening a competing campaign mission.
        if let Some(pending) = pending_saved_campaign_mission(&catalog, output_root)? {
            let entry = catalog.battles.iter().find(|entry|
                entry.mission.as_ref().is_some_and(|mission| mission.id == pending))
                .ok_or_else(|| invalid(
                    "interrupted native campaign mission is missing from its authored catalog",
                ))?;
            let rows = [BattleMenuRow {
                title: entry.title.trim(),
                status: "  [Resume original World]",
                unlocked: true,
            }];
            let mut resume_selected = 0;
            if select_library(&rows, &mut resume_selected, launch_failed)?.is_none() {
                break;
            }
            controls.mark_played_before();
            if is_human_campaign {
                controls.mark_human_campaign_started();
            }
            if hosted {
                let mission = entry.mission.as_ref().ok_or_else(||
                    invalid("interrupted multiplayer campaign lacks its original mission"))?;
                return Ok(Some((mission.id.clone(), mission.player_side)));
            }
            let prior_matches = progress.career_match_results().played;
            let prior_challenge_complete = progress.completed("challenge-09");
            let result = launch_catalog_battle(
                &catalog, entry, root, output_root, &mut number, CatalogBattleMode::Local, fish_tank_target,
            );
            let previous = std::mem::replace(&mut progress, catalog.load_progress(output_root)?);
            launch_failed = result.is_err();
            if matches!(&result, Ok(Some(_))) {
                show_new_campaign_debrief(
                    entry.title.trim(), &pending, prior_matches, &progress,
                )?;
                if campaign_menu_advanced(&catalog, &pending, &previous, &progress) {
                    selected = campaign_menu_focus(&catalog, &progress);
                }
                if show_original_challenge_completion(
                    &catalog, prior_challenge_complete, &progress, &audio_preferences,
                )? {
                    return Ok(None);
                }
            }
            if let Err(error) = result {
                eprintln!("Could not resume {}: {error}", entry.title);
            }
            continue;
        }
        // Display the original SquadMaker capacity at the selection point,
        // not only after the player discovers an over-capacity launch error.
        // The actual deployed TSV is checked against the final saved roster
        // by the common game-runner, after all purchases and transfers.
        let row_states = catalog.battles.iter().map(|entry| {
            let unlocked = (!hosted || entry.mission.is_some()) &&
                entry.mission.as_ref().is_none_or(|mission|
                    mission.unlocked(&progress));
            let mut status = if hosted && entry.mission.is_none() {
                "  [No campaign mission]".to_owned()
            } else if !unlocked { "  [Locked]".to_owned() }
            else if entry.mission.as_ref().is_some_and(|mission|
                progress.completed(&mission.id))
            {
                "  [Complete]".to_owned()
            } else { String::new() };
            if let Some(delta) = entry.mission.as_ref()
                .and_then(|mission| progress.latest_mission_score_delta(&mission.id))
            {
                status.push_str(&format!("  [Score {delta:+}]"));
            }
            if let Some(mission) = entry.mission.as_ref() {
                if let Some((ships, minerals)) = progress.latest_mission_rewards(&mission.id) {
                    if ships > 0 {
                        status.push_str(&format!("  [+{ships} ships]"));
                    }
                    if mission.bank_player_minerals {
                        match minerals {
                            Some(amount) if amount > 0 =>
                                status.push_str(&format!("  [+{amount} TSV]")),
                            None => status.push_str("  [TSV history unknown]"),
                            _ => (),
                        }
                    }
                }
            }
            if unlocked {
                if let Some(mission) = entry.mission.as_ref() {
                    let path = resolve(root, entry.config_for(&progress));
                    let key = (path, mission.player_side);
                    let cap = if let Some(cached) = supply_caps.get(&key) {
                        *cached
                    } else {
                        let run: RunConfig = serde_json::from_slice(&fs::read(&key.0)?)?;
                        let value = run.levels.iter()
                            .filter_map(|level| level.supply_capacity)
                            .find(|cap| cap.player_side == mission.player_side);
                        supply_caps.insert(key, value);
                        value
                    };
                    if let Some(cap) = cap {
                        status.push_str(&format!("  [Supply {} TSV]", cap.max_tsv));
                    }
                }
            }
            Ok::<_, Box<dyn Error>>((unlocked, status))
        }).collect::<Result<Vec<_>, _>>()?;
        let rows = catalog.battles.iter().zip(&row_states)
            .map(|(entry, (unlocked, status))| BattleMenuRow {
                title: entry.title.trim(), status, unlocked: *unlocked,
            }).collect::<Vec<_>>();
        let available = progress.unspent_minerals()?;
        let AuthoredMenuFleet {
            editable: original_choices, owned: source_owned,
            destinations: authored_squads, templates: squad_templates,
            tactics: editable_tactics, tactic_defaults, reservable, ..
        } = authored_menu_fleet(&catalog, root, &progress);
        let fleet_rows = progress.fleet_rows_with_source(&source_owned);
        let fleet_rankings = progress.fleet_ranking_rows_with_source(&source_owned);
        let squad_rows = progress.squad_rows_with_source(&authored_squads);
        let squad_rankings = progress.squad_ranking_rows_with_source(&authored_squads);
        // The same set of persistent player SavedSquads must exist in
        // every replayable physical mission configuration, not only the
        // currently selected mission or the career history.
        let mut squad_destinations = HashMap::<i32, Vec<i64>>::new();
        for side in [1, 2] {
            squad_destinations.insert(side, authored_squads.iter()
                .filter_map(|&(owner, id)| (owner == side).then_some(id))
                .collect());
        }
        let mut shop_rows = Vec::new();
        let factory_available = [1, 2].map(|side| catalog.shipyard_has_factory(&progress, side));
        for ship in catalog.buildable_ships.iter().filter(|ship| ship.purchasable) {
            let class_name = ship_classes.by_type(ship.ship_type)
                .map_or_else(|| format!("Ship {}", ship.ship_type), |class| class.name.clone());
            let unavailable_reason = if !progress.is_ship_unlocked(ship) {
                Some("Locked")
            } else if !factory_available[(ship.player_side - 1) as usize] {
                Some("Factory required")
            } else if !progress.bank_history_complete() {
                Some("Bank history missing")
            } else if !reservable.contains(&(ship.player_side, ship.ship_type)) {
                Some("No route template")
            } else { None };
            let destinations = std::iter::once(0).chain(
                squad_destinations.get(&ship.player_side).into_iter().flatten().copied(),
            );
            for squad_id in destinations {
                shop_rows.push(NativeShopMenuRow {
                    class_name: class_name.clone(),
                    destination: if squad_id == 0 { "Reserve".to_owned() } else { progress.squad_label(squad_id) },
                    unavailable_reason,
                    side: ship.player_side,
                    ship_type: ship.ship_type,
                    saved_squad_id: squad_id,
                    unit_price_tsv: ship.price_tsv,
                });
            }
        }
        let mut transfer_rows = Vec::new();
        let mut squad_batches = BTreeMap::<(i32, i64), Vec<i64>>::new();
        let mut reserve_classes = BTreeMap::<(i32, u8), Vec<i64>>::new();
        let mut reserve_for_creation = HashMap::<i32, Vec<(i64, String)>>::new();
        // The shop can contain classes from both player sides. Build the
        // transfer picker once per side rather than taking only the first
        // class's side or repeating its purchased FleetShips.
        for side in [1, 2] {
            let squads = squad_destinations.get(&side)
                .expect("populated authorized squad destinations");
            // A legacy receipt with unknown loss evidence does not qualify
            // for reassignment. The existing career screens remain readable.
            let Ok(lost) = progress.lost_player_fleet_ids(side) else { continue };
            for purchased in progress.purchases_for_side(side) {
                if lost.contains(&purchased.fleet_ship_id) { continue; }
                if purchased.saved_squad_id > 0 {
                    squad_batches.entry((side, purchased.saved_squad_id)).or_default()
                        .push(purchased.fleet_ship_id);
                } else {
                    reserve_classes.entry((side, purchased.ship_type)).or_default()
                        .push(purchased.fleet_ship_id);
                }
                let class = ship_classes.by_type(purchased.ship_type)
                    .map(|ship| ship.name.as_str()).unwrap_or("Ship");
                let label = match progress.fleet_ship_name(purchased.fleet_ship_id) {
                    Some(name) => format!("{name} ({class} #{})", purchased.fleet_ship_id),
                    None => format!("{class} #{}", purchased.fleet_ship_id),
                };
                if purchased.saved_squad_id == 0 {
                    reserve_for_creation.entry(side).or_default()
                        .push((purchased.fleet_ship_id, label.clone()));
                }
                if purchased.saved_squad_id != 0 {
                    transfer_rows.push(NativeTransferMenuRow {
                        title: format!(
                            "{}  {} -> Reserve",
                            label,
                            progress.squad_label(purchased.saved_squad_id),
                        ),
                        fleet_ship_id: purchased.fleet_ship_id,
                        to_saved_squad_id: 0,
                        authored_from: None,
                        batch: None,
                    });
                }
                for &destination in squads {
                    if purchased.saved_squad_id == destination { continue; }
                    transfer_rows.push(NativeTransferMenuRow {
                        title: format!(
                            "{}  {} -> {}",
                            label,
                            if purchased.saved_squad_id == 0 {
                                "Reserve".to_string()
                            } else {
                                progress.squad_label(purchased.saved_squad_id)
                            },
                            progress.squad_label(destination),
                        ),
                        fleet_ship_id: purchased.fleet_ship_id,
                        to_saved_squad_id: destination,
                        authored_from: None,
                        batch: None,
                    });
                }
            }
        }
        for &(side, fleet_id, original_squad, ship_type) in &original_choices {
            let current_squad = progress.authored_current_squad(fleet_id)
                .unwrap_or(original_squad);
            squad_batches.entry((side, current_squad)).or_default().push(fleet_id);
            if current_squad == 0 {
                reserve_classes.entry((side, ship_type)).or_default().push(fleet_id);
            }
            let class = ship_classes.by_type(ship_type).map(|ship| ship.name.as_str()).unwrap_or("Ship");
            let label = match progress.fleet_ship_name(fleet_id) {
                Some(name) => format!("{name} ({class} #{fleet_id})"),
                None => format!("{class} #{fleet_id}"),
            };
            if current_squad == 0 {
                reserve_for_creation.entry(side).or_default().push((fleet_id, label.clone()));
            }
            if current_squad != 0 {
                transfer_rows.push(NativeTransferMenuRow {
                    title: format!(
                        "{}  {} -> Reserve",
                        label, progress.squad_label(current_squad),
                    ),
                    fleet_ship_id: fleet_id,
                    to_saved_squad_id: 0,
                    authored_from: Some((side, current_squad)),
                    batch: None,
                });
            }
            for &destination in squad_destinations.get(&side)
                .expect("populated authorized squad destinations")
            {
                if current_squad == destination { continue; }
                transfer_rows.push(NativeTransferMenuRow {
                    title: format!(
                        "{}  {} -> {}",
                        label,
                        if current_squad == 0 {
                            "Reserve".to_string()
                        } else {
                            progress.squad_label(current_squad)
                        },
                        progress.squad_label(destination),
                    ),
                    fleet_ship_id: fleet_id,
                    to_saved_squad_id: destination,
                    authored_from: Some((side, current_squad)),
                    batch: None,
                });
            }
        }
        let mut squad_moves = Vec::new();
        for ((side, kind), mut ids) in reserve_classes {
            if ids.len() < 2 { continue; }
            ids.sort_unstable();
            ids.dedup();
            if ids.len() < 2 || squad_batches.get(&(side, 0)).is_some_and(|original|
                original.len() == ids.len() && original.iter().all(|id| ids.binary_search(id).is_ok()))
            { continue; }
            let class = ship_classes.by_type(kind).map(|ship| ship.name.as_str()).unwrap_or("ships");
            for &destination in squad_destinations.get(&side).into_iter().flatten() {
                squad_moves.push(NativeTransferMenuRow {
                    title: format!("{} reserve {} -> {}", ids.len(), class, progress.squad_label(destination)),
                    fleet_ship_id: 0,
                    to_saved_squad_id: destination,
                    authored_from: None,
                    batch: Some((side, 0, ids.clone())),
                });
            }
        }
        for ((side, source), mut ids) in squad_batches {
            ids.sort_unstable();
            ids.dedup();
            if ids.len() < 2 { continue; }
            let destinations = std::iter::once(0).chain(
                squad_destinations.get(&side).into_iter().flatten().copied(),
            );
            for destination in destinations.filter(|&id| id != source) {
                let from_label = if source == 0 { "Reserve".to_owned() }
                    else { progress.squad_label(source) };
                let to_label = if destination == 0 { "Reserve".to_owned() }
                    else { progress.squad_label(destination) };
                squad_moves.push(NativeTransferMenuRow {
                    title: format!("Move {} ships: {} -> {}", ids.len(), from_label, to_label),
                    fleet_ship_id: 0,
                    to_saved_squad_id: destination,
                    authored_from: None,
                    batch: Some((side, source, ids.clone())),
                });
            }
        }
        squad_moves.append(&mut transfer_rows);
        let transfer_rows = squad_moves;
        let mut delete_rows = Vec::new();
        for side in [1, 2] {
            for squad in progress.created_squads_for_side(side) {
                if progress.can_retire_saved_squad(side, squad.saved_squad_id) &&
                    !catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
                        .any(|mission|
                            mission.victory_squads.iter().any(|grant|
                                grant.template_saved_squad_id == squad.saved_squad_id) ||
                            mission.victory_grants.iter().any(|grant|
                                grant.saved_squad_id == squad.saved_squad_id))
                {
                    delete_rows.push(NativeDeleteSquadMenuRow {
                        title: format!("Side {}  {}  [Return fleet to reserve]",
                            side, progress.squad_label(squad.saved_squad_id)),
                        side, saved_squad_id: squad.saved_squad_id,
                    });
                }
            }
        }
        let reserve_for_creation = reserve_for_creation.into_iter().map(|(side, mut rows)| {
            rows.sort_unstable_by_key(|row| row.0);
            rows.dedup_by_key(|row| row.0);
            (side, Arc::<[(i64, String)]>::from(rows))
        }).collect::<HashMap<_, _>>();
        let create_rows = squad_templates.into_iter().map(|(side, template)| {
            NativeCreateSquadMenuRow {
                title: format!("Side {}  {}", side, progress.squad_label(template)),
                side,
                template_saved_squad_id: template,
                reserve_ships: reserve_for_creation.get(&side).cloned()
                    .unwrap_or_else(|| Arc::from(Vec::new())),
                squad_capacity: catalog.max_squad_ships.unwrap_or(0) as usize,
            }
        }).collect::<Vec<_>>();
        let mut name_rows = editable_tactics.iter().filter_map(|&(side, id)| {
            (!progress.is_retired_saved_squad(id)).then(|| NativeNameMenuRow {
                title: format!("Side {}  {}", side, progress.squad_label(id)),
                side, target: NativeNameTarget::SavedSquad(id),
                name: progress.squad_name(id).unwrap_or("").to_owned(),
            })
        }).collect::<Vec<_>>();
        // Existing numbered FleetShips have one durable name regardless
        // of their temporary squad assignment. The menu never fabricates
        // a source FleetShip identity from a Stage hull or type number.
        let mut fleet_name_targets = progress.nameable_fleet_ships();
        fleet_name_targets.extend(source_owned.iter().filter_map(|&(side, id, _, _)|
            progress.original_fleet_is_editable(side, id).then_some((side, id))));
        fleet_name_targets.sort_unstable();
        fleet_name_targets.dedup();
        for (side, fleet_ship_id) in fleet_name_targets {
            if !catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .any(|mission| mission.player_side == side)
            {
                continue;
            }
            name_rows.push(NativeNameMenuRow {
                title: format!("Side {side}  FleetShip #{fleet_ship_id}"),
                side, target: NativeNameTarget::FleetShip(fleet_ship_id),
                name: progress.fleet_ship_name(fleet_ship_id)
                    .unwrap_or("").to_owned(),
            });
        }
        // Index the current persistent FleetShips once per faction.
        // The editor uses the same loss evidence for every squad.
        let mut tactics_fleet = HashMap::<(i32, i64), Vec<i64>>::new();
        for side in [1, 2] {
            if !editable_tactics.iter().any(|&(owner, _)| owner == side) { continue; }
            let Ok(lost) = progress.lost_player_fleet_ids(side) else { continue; };
            let authored = source_owned.iter().filter(|&&(owner, ..)| owner == side)
                .map(|&(_, id, original_squad, _)|
                    (id, progress.authored_current_squad(id).unwrap_or(original_squad)));
            let purchased = progress.purchases_for_side(side).into_iter()
                .map(|ship| (ship.fleet_ship_id, ship.saved_squad_id));
            for (id, squad) in authored.chain(purchased) {
                if squad > 0 && !lost.contains(&id) {
                    tactics_fleet.entry((side, squad)).or_default().push(id);
                }
            }
        }
        let tactics_rows = tactic_defaults.into_iter()
            .filter(|(key, _)| editable_tactics.binary_search(key).is_ok())
            .map(|(key, original)| {
            let tactics = progress.tactics_for_squad(original.side, original.saved_squad_id)
                .unwrap_or_else(|| original.clone());
            let mut fleet_ships = tactics_fleet.remove(&key).unwrap_or_default();
            fleet_ships.sort_unstable();
            fleet_ships.dedup();
            NativeTacticsMenuRow {
                title: format!("Side {} {}", tactics.side,
                    progress.squad_label(tactics.saved_squad_id)),
                side: tactics.side,
                saved_squad_id: tactics.saved_squad_id,
                shooting_strategy_id: tactics.shooting_strategy_id,
                should_chase: tactics.should_chase,
                cease_fire: tactics.cease_fire,
                match_speed: tactics.match_speed
                    .unwrap_or(original.match_speed.unwrap_or(false)),
                color_setting: tactics.color_setting
                    .unwrap_or(NativeSquadColorSetting::Inherit),
                formation: tactics.formation
                    .unwrap_or(NativeSavedSquadFormation::authored()),
                fleet_ships,
                placements: tactics.placements.unwrap_or_default(),
            }
        }).collect::<Vec<_>>();
        let mut codex_known = catalog.codex_known_types(&progress);
        if bee_queen_unlocked {
            // Unity UserProgressData.VisibleCodexBeeShipTypes is shared
            // between careers. The last original Challenge victory
            // reveals Queen in the standard campaign Codex too; retain
            // that campaign's existing authored visibility contract.
            if let Some(known) = &mut codex_known {
                if !known.contains(&17) {
                    known.push(17);
                    known.sort_unstable();
                }
            }
        }
        menu_audio.load_preferences(audio_preferences.clone());
        menu_audio.play_menu_music();
        if let Some(cue) = feedback.take().or_else(|| launch_failed.then_some(NativeUiFeedback::Error)) {
            menu_audio.play_ui_feedback(cue);
        }
        let practice_missions = catalog.battles.iter().zip(&row_states)
            .map(|(entry, (unlocked, _))| practice.is_some() && *unlocked && entry.mission.is_some())
            .collect::<Vec<_>>();
        // Unity opens its builder as soon as the player has any mined TSV
        // and still owns a Factory. Affordability is enforced per order by
        // the cart, so an expensive catalog must remain inspectable first.
        let shipyard_available = shipyard_visible_for_preparation ||
            (available > 0 && shop_rows.iter().any(|row|
                factory_available[(row.side - 1) as usize]));
        shipyard_visible_for_preparation = shipyard_available;
        let action = select_battle(&rows, &mut selected, launch_failed,
            &fleet_rows, &squad_rows, Some(&fleet_rankings),
            Some(&squad_rankings), &shop_rows, available, shipyard_available, &transfer_rows,
            &create_rows, &tactics_rows, &delete_rows, &name_rows,
            codex_known.as_deref(), &practice_missions,
            {
                let (score, score_complete) = progress.campaign_score_summary();
                let (counts, match_history_complete) = progress.player_match_summary();
                NativeCampaignMenuStats {
                    score, score_complete,
                    ships_lost: counts.ships_lost,
                    ships_returned: counts.ships_returned,
                    credited_kills: counts.ships_destroyed_by_player,
                    total_mined_tsv: counts.player_minerals_mined,
                    match_history_complete,
                }
            }, controls.has_seen_build_interface(),
            || controls.complete_build_interface_intro(),
            rejected_tactics.as_ref().map(|(edit, error)| (edit, error.as_str())),
            rejected_purchase.as_ref(), |side| {
                match campaign_tactics_formation_previews(&catalog, root, &progress, side, &ship_classes) {
                    Ok(rows) => rows,
                    Err(error) => {
                        eprintln!("Could not prepare campaign formation previews for side {side}: {error}");
                        HashMap::new()
                    }
                }
            });
        rejected_tactics = None;
        rejected_purchase = None;
        menu_audio.set_paused(true);
        let Some(action) = action? else { break };
        let index = match action {
            NativeBattleMenuAction::Play(index) => index,
            NativeBattleMenuAction::Practice(index) => {
                let access = practice.as_ref().expect("practice is enabled only with stock sources");
                let entry = &catalog.battles[index];
                let result = run_campaign_practice(&catalog, entry, root, output_root, access);
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not practice with {}: {error}", entry.title);
                }
                continue;
            }
            NativeBattleMenuAction::CreateSquad { side, template_saved_squad_id } => {
                let result = run_create_saved_squad(
                    &catalog_path, output_root, side, template_saved_squad_id,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not create SavedSquad from #{template_saved_squad_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::DuplicateSquad { side, template_saved_squad_id } => {
                let result = create_populated_campaign_squad(
                    &catalog_path, output_root, side, template_saved_squad_id, None,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not duplicate SavedSquad #{template_saved_squad_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::FormSquad { side, template_saved_squad_id, fleet_ship_ids } => {
                let result = create_populated_campaign_squad(
                    &catalog_path, output_root, side, template_saved_squad_id, Some(&fleet_ship_ids),
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                feedback = result.is_ok().then_some(NativeUiFeedback::Saved);
                if let Err(error) = result {
                    eprintln!("Could not form a squad from reserve: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::NameFleetShip { side, fleet_ship_id, name } => {
                let result = run_name_fleet_ship(
                    &catalog_path, output_root, side, fleet_ship_id, &name,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not rename FleetShip #{fleet_ship_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::NameSquad { side, saved_squad_id, name } => {
                let result = run_name_saved_squad(
                    &catalog_path, output_root, side, saved_squad_id, &name,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not rename SavedSquad #{saved_squad_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::DeleteSquad { side, saved_squad_id } => {
                let result = run_retire_saved_squad(
                    &catalog_path, output_root, side, saved_squad_id,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                feedback = result.is_ok().then_some(NativeUiFeedback::SquadDeleted);
                if let Err(error) = result {
                    eprintln!("Could not delete SavedSquad #{saved_squad_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::Tactics {
                side, saved_squad_id, shooting_strategy_id, should_chase, cease_fire,
                match_speed, color_setting, formation, placements,
            } => {
                let edit = NativeSavedSquadTactics {
                    side, saved_squad_id, shooting_strategy_id, should_chase, cease_fire,
                    match_speed: Some(match_speed),
                    color_setting: Some(color_setting),
                    formation: Some(formation),
                    placements: Some(placements),
                };
                let result = run_set_saved_squad_tactics(
                    &catalog_path, output_root, edit.clone(), true,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                feedback = result.is_ok().then_some(NativeUiFeedback::Saved);
                if let Err(error) = result {
                    eprintln!("Could not save tactics for Squad #{saved_squad_id}: {error}");
                    rejected_tactics = Some((edit, error.to_string()));
                }
                continue;
            }
            NativeBattleMenuAction::BuyFleet { side, requisition } => {
                let result = purchase_campaign_fleet(
                    &catalog_path, output_root, side, &requisition, ShipyardOrder::Requisition,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                match result {
                    Ok(receipt) => {
                        feedback = Some(NativeUiFeedback::Saved);
                        let details = [
                            format!("{} ships purchased", receipt.ships),
                            format!("{} TSV spent", receipt.spent_tsv),
                            format!("{} TSV remaining", receipt.remaining_tsv),
                            format!("{} squad vacancies filled", receipt.filled_vacancies),
                        ];
                        if let Err(error) = show_library_notice("Shipyard order complete", &details) {
                            eprintln!("Could not display the recorded Shipyard receipt: {error}");
                        }
                    }
                    Err(error) => {
                        eprintln!("Could not purchase the selected fleet: {error}");
                        rejected_purchase = Some(NativeShipyardDraft {
                            side, requisition, error: error.to_string(),
                        });
                    }
                }
                continue;
            }
            NativeBattleMenuAction::MoveSquadShips {
                side, fleet_ship_ids, from_saved_squad_id, to_saved_squad_id,
            } => {
                let result = move_campaign_squad_ships(
                    &catalog_path, output_root, side, &fleet_ship_ids,
                    from_saved_squad_id, to_saved_squad_id, SquadMove::Mixed,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                feedback = result.is_ok().then_some(NativeUiFeedback::Saved);
                if let Err(error) = result {
                    eprintln!("Could not move squad ships: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::Transfer {
                fleet_ship_id, to_saved_squad_id,
            } => {
                let result = run_transfer_ship(
                    &catalog_path, output_root, fleet_ship_id, to_saved_squad_id,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not transfer FleetShip #{fleet_ship_id}: {error}");
                }
                continue;
            }
            NativeBattleMenuAction::Reassign {
                side, fleet_ship_id, from_saved_squad_id, to_saved_squad_id,
            } => {
                let result = run_reassign_authored_ship(
                    &catalog_path, output_root, side,
                    fleet_ship_id, from_saved_squad_id, to_saved_squad_id,
                );
                progress = catalog.load_progress(output_root)?;
                launch_failed = result.is_err();
                if let Err(error) = result {
                    eprintln!("Could not reassign original FleetShip #{fleet_ship_id}: {error}");
                }
                continue;
            }
        };
        let entry = &catalog.battles[index];
        controls.mark_played_before();
        if is_human_campaign {
            controls.mark_human_campaign_started();
        }
        if let Some(mission) = &entry.mission {
            if show_lost_campaign_if_needed(
                &progress, mission.player_side, &audio_preferences,
            )? {
                // Unity's LevelIntro routes a lost career back to the game
                // library before loading another Level. Use the committed
                // FleetShip ledger (including reserve hulls), never the
                // current mission's deployed squad count.
                return Ok(None);
            }
            if !progress.attempted(&mission.id) &&
                !seen_intermission.contains(&mission.id)
            {
                let mut transmission = Vec::with_capacity(2);
                if let Some(intermission) = &mission.intermission {
                    transmission.push(intermission.resolve(&progress));
                }
                if mission.has_pre_level_intro.unwrap_or(true) {
                    if let Some(preparation) = mission.preparation {
                        transmission.push(
                            NativeCampaignIntermission::Preparation(preparation),
                        );
                    }
                }
                if !transmission.is_empty() {
                    if show_campaign_intermission(
                        &transmission, &audio_preferences,
                    )? {
                        seen_intermission.insert(mission.id.clone());
                    }
                    // Both original LevelIntro screens precede fleet
                    // preparation. Never create a World on closing either.
                    continue;
                }
            }
        }
        if !hosted {
            if let Some(mission) = entry.mission.as_ref() {
                if let Some(details) = mission.level_details.as_deref() {
                    let mut details = details.to_owned();
                    if !mission.enemy_ship_counts.is_empty() {
                        let profile = catalog.campaign_id.as_deref().map_or_else(
                            || Ok(UnityLibraryProgress::default()),
                            |identity| UnityLibraryProgress::for_career(output_root, identity),
                        ).unwrap_or_else(|error| {
                            eprintln!("Could not load Challenge enemy visibility: {error}");
                            UnityLibraryProgress::default()
                        });
                        let default_visible = [14_u8];
                        let visible = profile.freeplay_visible_ships[0].as_deref()
                            .unwrap_or(&default_visible);
                        details.push_str("\n\nEnemies:");
                        for &ship_type in visible {
                            let name = ship_classes.by_type(ship_type)
                                .map_or("Unknown", |ship| ship.name.as_str());
                            let count = mission.enemy_ship_counts.iter()
                                .find(|row| row.ship_type == ship_type)
                                .map_or(0, |row| row.count);
                            details.push_str(&format!("\n\t- {name}: {count}"));
                        }
                    }
                    if !bees_host::presentation::show_campaign_level_details(
                        entry.title.trim(), &details,
                    )? {
                        continue;
                    }
                }
            }
        }
        if hosted {
            let mission = entry.mission.as_ref().ok_or_else(||
                invalid("multiplayer host selected a non-campaign battle"))?;
            return Ok(Some((mission.id.clone(), mission.player_side)));
        }
        let prior_matches = progress.career_match_results().played;
        let prior_challenge_complete = progress.completed("challenge-09");
        let result = launch_catalog_battle(
            &catalog, entry, root, output_root, &mut number, CatalogBattleMode::Local, fish_tank_target,
        );
        if entry.mission.is_some() && result.is_ok() {
            // Unity's Build button stays available while the player remains
            // in fleet preparation, even if an order spent the final TSV.
            // Returning from a mission begins a fresh preparation screen.
            shipyard_visible_for_preparation = false;
        }
        let previous = if entry.mission.is_some() {
            Some(std::mem::replace(&mut progress, catalog.load_progress(output_root)?))
        } else { None };
        launch_failed = result.is_err();
        if matches!(&result, Ok(Some(_))) {
            if let (Some(mission), Some(previous)) = (&entry.mission, &previous) {
                show_new_campaign_debrief(
                    entry.title.trim(), &mission.id, prior_matches, &progress,
                )?;
                if campaign_menu_advanced(&catalog, &mission.id, previous, &progress) {
                    selected = campaign_menu_focus(&catalog, &progress);
                }
                if show_original_challenge_completion(
                    &catalog, prior_challenge_complete, &progress, &audio_preferences,
                )? {
                    return Ok(None);
                }
            }
        }
        if let Err(error) = result {
            eprintln!("Could not play {}: {error}", entry.title);
        }
    }
    Ok(None)
}

/// Inform authenticated peers that finalization failed. No terminal
/// victory, campaign receipt or replay eligibility is implied.
fn publish_failed_multiplayer_delivery(
    remote: &mut Option<bees_host::remote_play::NativeRemotePlay>,
    run_id: &str,
) {
    if let Some(server) = remote {
        server.publish_interrupted_battle();
        server.drain_terminal_output(Duration::from_millis(350));
        println!("{}", json!({
            "kind": "native_remote_terminal_delivery",
            "run_id": run_id,
            "measurements": server.measurements(),
        }));
    }
}

const FISH_TANK_UNLOCK_MARKER: &[u8] = b"bees-native-fish-tank-unlocked-v1\n";

fn fish_tank_unlock_file(career_root: &Path) -> PathBuf {
    career_root.join("fish-tank-unlocked.flag")
}

/// Original permanent player-mode entitlement. A partial or corrupt marker
/// must not unlock a game; the native campaign writer owns its publication.
fn read_fish_tank_unlocked(path: &Path) -> io::Result<bool> {
    match fs::read(path) {
        Ok(bytes) if bytes == FISH_TANK_UNLOCK_MARKER => Ok(true),
        Ok(_) => Err(invalid("invalid Fish Tank unlock marker")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn original_uranus_finale(
    preparation: Option<bees_host::presentation::NativeCampaignPreparation>,
) -> bool {
    matches!(preparation, Some(bees_host::presentation::NativeCampaignPreparation::UranusNewThreat))
}

fn completed_uranus_finale(
    catalog: &battle_catalog::BattleCatalog, progress: &battle_catalog::CampaignProgress<'_>,
) -> bool {
    catalog.battles.iter().filter_map(|entry| entry.mission.as_ref())
        .any(|mission| original_uranus_finale(mission.preparation) && progress.completed(&mission.id))
}

#[cfg(feature = "client")]
fn imported_mode_milestone(mission: &battle_catalog::Mission, profile: &UnityLibraryProgress) -> bool {
    use bees_host::presentation::NativeCampaignPreparation::{PlutoBluerPastures, UranusNewThreat};
    match mission.preparation {
        Some(PlutoBluerPastures) => profile.human_freeplay_unlocked,
        Some(UranusNewThreat) => profile.bee_freeplay_unlocked,
        _ => false,
    }
}

#[cfg(feature = "client")]
fn imported_career_unlocked(game: &NativeLibraryGame, profile: &UnityLibraryProgress) -> bool {
    match (game.kind.as_str(), game.id.as_str()) {
        ("campaign", "original-bee-campaign") => profile.bee_campaign_unlocked,
        ("challenge", "original-human-challenge") => profile.human_challenge_unlocked,
        ("challenge", "original-bee-challenge") => profile.bee_challenge_unlocked,
        _ => false,
    }
}

#[cfg(feature = "client")]
fn is_original_bee_campaign(game: &NativeLibraryGame) -> bool {
    game.kind == "campaign" && game.id == "original-bee-campaign"
}

#[cfg(feature = "client")]
fn fish_tank_unlocked_for_career(
    career_root: &Path, completed_finale: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    for (_, path) in career_saves::history(career_root)? {
        if read_fish_tank_unlocked(&fish_tank_unlock_file(&path))? {
            return Ok(true);
        }
    }
    completed_finale()
}

fn publish_fish_tank_unlock(path: &Path) -> io::Result<()> {
    if read_fish_tank_unlocked(path)? { return Ok(()); }
    let parent = path.parent().ok_or_else(|| invalid("missing campaign save root"))?;
    let temporary = path.with_extension("pending");
    if let Ok(metadata) = fs::symlink_metadata(&temporary) {
        if !metadata.file_type().is_file() {
            return Err(invalid("Fish Tank pending unlock is not a regular file"));
        }
    }
    // The ordinary CampaignWriterLease is held throughout this battle.
    // Flush the complete setting before its atomic rename; replay and
    // model-only training never publish this user-owned entitlement.
    let mut file = fs::OpenOptions::new().create(true).truncate(true)
        .write(true).open(&temporary)?;
    file.write_all(FISH_TANK_UNLOCK_MARKER)?;
    file.sync_all()?;
    bees_host::checkpoint_file::replace_file_atomically(&temporary, path)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

fn pending_fish_tank_unlock(
    catalog: &battle_catalog::BattleCatalog, career: &Path,
    progress: &battle_catalog::CampaignProgress<'_>,
) -> io::Result<Option<PathBuf>> {
    let imported_root = career_saves::base_for_output(career).parent()
        .filter(|root| root.file_name().is_some_and(|name| name == "campaigns"))
        .and_then(Path::parent);
    let imported = match imported_root {
        Some(root) => UnityLibraryProgress::load(root)?.fish_tank_unlocked,
        None => false,
    };
    if imported || completed_uranus_finale(catalog, progress) {
        return Ok(None);
    }
    for (_, path) in career_saves::related_history(career)? {
        if read_fish_tank_unlocked(&fish_tank_unlock_file(&path))? ||
            (path.as_path() != career &&
                completed_uranus_finale(catalog, &catalog.load_progress(&path)?))
        {
            return Ok(None);
        }
    }
    Ok(Some(fish_tank_unlock_file(career)))
}

#[cfg(feature = "client")]
fn can_start_fresh_native_round(config: &RunConfig) -> bool {
    // These options resume one external game rather than start a new one.
    config.recover_notifications.is_empty() &&
        config.recover_outcome_journals.is_empty() &&
        config.hivemind.as_ref().is_none_or(|network| network.reconnect_game_id.is_none())
}

#[cfg(feature = "client")]
fn save_freeplay_from_client(
    client: &mut bees_host::client::NativeClient,
    output: Option<&Path>,
    source: &LoadedFreeplaySource<'_>,
    name: &str,
    proposed: Option<u64>,
) {
    let result = (|| -> Result<PathBuf, Box<dyn Error>> {
        let root = native_library_save_root(output)
            .ok_or_else(|| invalid("Save Level needs a user-owned library"))?;
        let capacity = match proposed {
            Some(max_tsv) => {
                let (mut baseline, used) = source.supply.ok_or_else(||
                    invalid("this FreePlay level has no editable supply capacity"))?;
                if max_tsv == 0 || max_tsv < used || max_tsv > i32::MAX as u64 {
                    return Err(invalid("saved supply cannot be smaller than either deployed fleet").into());
                }
                baseline.max_tsv = max_tsv;
                Some(baseline)
            }
            None => None,
        };
        save_freeplay_level(root, source, name, capacity)
    })();
    match result {
        Ok(path) => {
            client.report_level_save(true);
            println!("{}", json!({
                "kind": "native_freeplay_level_saved",
                "name": name, "manifest": path, "supply_capacity": proposed,
            }));
        }
        Err(error) => {
            client.report_level_save(false);
            eprintln!("FreePlay Save Level: {error}");
        }
    }
}

fn uses_fish_tank_score(config: &RunConfig) -> bool {
    config.levels.len() == 1 && (config.fish_tank ||
        (config.episodes_per_world > 1 && config.levels[0].game_timeout_seconds.is_some()))
}

fn load_run_stage_assets(config: &RunConfig, root: &Path) -> io::Result<NativeSceneAssets> {
    load_run_stage_assets_with(config, |matrix, palette, stage, settings|
        NativeSceneAssets::load(&resolve(root, matrix), &resolve(root, palette), stage, settings)
            .map_err(|error| contextual("stage assets", error)))
}

fn load_run_stage_assets_with(
    config: &RunConfig,
    legacy: impl FnOnce(&Path, &Path, &str, FragmentSpawnSettings) -> io::Result<NativeSceneAssets>,
) -> io::Result<NativeSceneAssets> {
    let bounds = &config.fragment_spawn.map_bounds;
    let fragment_settings = FragmentSpawnSettings {
        map_bounds: Aabb {
            min: vec2(bounds.min), max: vec2(bounds.max),
        },
        half_map_extents: vec2(config.fragment_spawn.half_map_extents),
        asteroid_max_speed_exclusive:
            config.fragment_spawn.asteroid_max_speed_exclusive,
        training_health_ratio: config.fragment_spawn.training_health_ratio,
    };
    if !fragment_settings.valid() {
        return Err(invalid("fragment_spawn must contain real valid Stage settings").into());
    }

    match (
        config.native_stage.as_ref(),
        config.collision_matrix.as_ref(),
        config.stage_palette.as_ref(),
    ) {
        (Some(native), None, None) => NativeSceneAssets::from_native_stage_with_fragments(
            native.collision_matrix_rows,
            &native.asteroid_prefab_numbers,
            &config.stage_name, fragment_settings,
            native.shard_prefab_numbers.as_deref(),
            native.piece_prefab_numbers.as_deref(),
        ).map_err(|error| contextual("stage assets", error)),
        (None, Some(matrix), Some(palette)) =>
            legacy(matrix, palette, &config.stage_name, fragment_settings),
        _ => Err(invalid(
            "supply either native_stage or both legacy collision_matrix and stage_palette, not both",
        )),
    }
}

fn run_battle(
    config_path: &Path, play: bool, view: bool, output: Option<&Path>,
    capture: Option<&Path>, replay_number: u64, replay_inputs: Option<&Path>,
    round_archive: NativeRoundArchive<'_>, mission: Option<CampaignMission<'_>>,
) -> Result<Option<BattleRestart>, Box<dyn Error>> {
    let practice = matches!(round_archive, NativeRoundArchive::Practice(_));
    let run_start = Instant::now();
    let root = config_path.parent().ok_or_else(|| invalid("missing config directory"))?;
    let mut fish_tank_unlock_path = mission.and_then(|mission| mission.fish_tank_unlock_path);
    let config_bytes = fs::read(config_path)?;
    let mut config: RunConfig = serde_json::from_slice(&config_bytes)?;
    if let Some(tracking) = &config.imported_freeplay_fleet {
        let mut source = HashSet::new();
        let mut battle = HashSet::new();
        if !matches!(tracking.side, 1 | 2) || tracking.baseline.len() != 64 ||
            !tracking.baseline.bytes().all(|byte| byte.is_ascii_hexdigit()) ||
            !(1..=4096).contains(&tracking.ships.len()) ||
            tracking.ships.iter().any(|ship| ship.battle_id <= 0 || ship.ship_type >= 23 ||
                !source.insert(ship.source_id) || !battle.insert(ship.battle_id))
        {
            return Err(invalid("invalid imported FreePlay tracking roster").into());
        }
    }
    let freeplay_career = config.imported_freeplay_fleet.as_ref()
        .and_then(|tracking| tracking.inspection_sha256.as_deref().map(|digest| (tracking, digest)))
        .map(|(tracking, digest)| {
            if mission.is_some() || config.levels.len() != 1 || config.episodes_per_world != 1 {
                return Err(invalid("owned FreePlay career requires one standalone battle"));
            }
            read_freeplay_career(root, digest).map(|history| (tracking, history))
        }).transpose()?;
    if config.fish_tank && (mission.is_some() || config.levels.len() != 1 ||
        !(1..=64).contains(&config.episodes_per_world) || config.model_manifest.is_some() ||
        config.policy_capture.is_some() || config.levels[0].groups.is_some() ||
        config.levels[0].campaign_dialogue.is_some())
    {
        return Err(invalid("Fish Tank requires a single spectator Level with 1..64 battles").into());
    }
    let fish_tank = uses_fish_tank_score(&config);
    let fish_tank_history = if fish_tank && replay_inputs.is_none() {
        fish_tank_history_before_run(output)?
    } else { None };
    if mission.is_some() && (config.levels.len() != 1 || config.episodes_per_world != 1) {
        return Err(invalid("A campaign mission requires one Level and one episode").into());
    }
    if replay_inputs.is_some() && !config.model_updates.is_empty() {
        return Err(invalid("player input playback requires one policy manifest for the whole battle").into());
    }
    if config.status_every_rounds == Some(0) {
        return Err(invalid("status_every_rounds must be positive").into());
    }

    let period = nonzero(config.decision_period, "decision_period")?;
    let window = nonzero(config.rounds_per_window, "rounds_per_window")?;
    let delivery = nonzero(config.delivery_every, "delivery_every")?;
    let physical_workers = NonZeroUsize::new(config.physics_workers.unwrap_or(1))
        .ok_or_else(|| invalid("physics_workers must be positive"))?;
    if physical_workers.get() > 128 {
        return Err(invalid("physics_workers must be at most 128").into());
    }
    let navigation_workers = config.navigation_workers;
    if let Some(workers) = navigation_workers {
        let live_remote = env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some();
        if !(1..=128).contains(&workers) || (!view && !live_remote) ||
            replay_inputs.is_some()
        {
            return Err(invalid(
                "navigation_workers must be 1..128 and requires live local or remote gameplay, not offline training or input playback",
            ).into());
        }
    }
    let timing = config.timing_sample_period
        .map(|value| nonzero(value, "timing_sample_period"))
        .transpose()?;
    if config.run_id.trim().is_empty() || config.stage_name.trim().is_empty() ||
        config.levels.is_empty() || config.max_rounds == 0 ||
        config.episodes_per_world == 0 ||
        !config.broadphase_cell_size.is_finite() ||
        config.broadphase_cell_size <= 0.0 ||
        config.next_squad_item_id <= 0 ||
        config.next_squad_item_id == i64::MAX
    {
        return Err(invalid("invalid run identity, bounds, allocator or round budget").into());
    }
    if replay_number > 0 {
        config.run_id.push_str(&format!("-replay-{replay_number}"));
    }
    for level in &config.levels {
        level.validate_seeds(config.episodes_per_world)?;
    }
    let mut previous_update = 0_u64;
    for update in &config.model_updates {
        if update.at_round <= previous_update ||
            update.at_round >= config.max_rounds ||
            update.manifest.as_os_str().is_empty()
        {
            return Err(invalid(
                "model_updates must be strictly increasing rounds below max_rounds with nonempty manifest paths",
            ).into());
        }
        previous_update = update.at_round;
    }
    if output.is_some() && (!config.recover_notifications.is_empty() ||
        !config.recover_outcome_journals.is_empty() ||
        config.hivemind.as_ref().is_some_and(|network| network.reconnect_game_id.is_some()))
    {
        return Err(invalid("HiveMind recovery and reconnection require the original configured checkpoint and journal paths").into());
    }
    let checkpoint = output.as_ref().map_or_else(
        || resolve(root, &config.connection_checkpoint), |dir| dir.join("connection-checkpoint.json"),
    );
    let notifications = output.as_ref().map_or_else(
        || resolve(root, &config.notifications), |dir| dir.join("events.jsonl"),
    );
    let policy_capture = config.policy_capture.as_ref().filter(|_| replay_inputs.is_none()).map(|path| output.as_ref().map_or_else(
        || resolve(root, path), |dir| dir.join("decisions.bin"),
    ));
    let summary = output.as_ref().map(|dir| dir.join("rollout-summary.json"))
        .or_else(|| config.rollout_summary.as_ref().map(|path| resolve(root, path)));
    if checkpoint == notifications {
        return Err(invalid("checkpoint and notification log must be distinct").into());
    }
    if policy_capture.as_ref().is_some_and(|path| path == &checkpoint || path == &notifications) {
        return Err(invalid("policy capture, checkpoint and notification log must be distinct").into());
    }
    let assets = load_run_stage_assets(&config, root)?;
    let asset_load = assets.load_measurements();
    // Record actual Stage setup cost separately from fixed-step throughput.
    // Cached immutable catalogs improve subsequent Level startups but do
    // not imply a change to measured simulation or learning steps/second.
    eprintln!(
        "Native Stage assets: {} us, {} embedded parses, {} cached reuses",
        asset_load.elapsed_wall_micros, asset_load.embedded_catalog_parses,
        asset_load.embedded_catalog_reuses,
    );
    let mut declared = HashSet::new();
    let model_source = match (&config.python, &config.policy_worker, &config.model_manifest) {
        (Some(python), Some(worker), Some(manifest)) => {
            let manifest_path = resolve(root, manifest);
            let bytes = fs::read(&manifest_path)?;
            let manifest: Value = serde_json::from_slice(&bytes)?;
            for item in manifest.get("models").and_then(Value::as_array)
                .ok_or_else(|| invalid("manifest has no models array"))?
            {
                let slot = item.get("slot").and_then(Value::as_u64)
                    .and_then(|slot| u32::try_from(slot).ok())
                    .ok_or_else(|| invalid("manifest model slot is not uint32"))?;
                declared.insert(slot);
            }
            let uses_mlagents = manifest["models"].as_array().is_some_and(|models|
                models.iter().any(|model| model["backend"] == "mlagents"));
            verify_archived_policy_runtime(root, &config, uses_mlagents)?;
            let mut interpreter = resolve_interpreter(root, python);
            if !config.policy_runtime_sha256.is_empty() &&
                (interpreter.is_absolute() || interpreter.to_str().is_some_and(|path| path.contains(['/', '\\']))) &&
                !interpreter.is_file()
            {
                interpreter = resolve_interpreter(root, Path::new("auto"));
            }
            Some((interpreter, resolve(root, worker), manifest_path,
                format!("{:x}", Sha256::digest(bytes))))
        }
        (None, None, None) if config.model_updates.is_empty() && config.policy_runtime_sha256.is_empty() => None,
        _ => return Err(invalid("policy runs require python, policy_worker, and model_manifest").into()),
    };

    let mut level_ids = HashSet::new();
    let mut world_ids = HashSet::new();
    let mut highest_squad_item_id = 0_i64;
    let mut highest_authored_squad_item_id = 0_i64;
    let mut source_levels = Vec::with_capacity(config.levels.len());
    let mut source_sides = Vec::with_capacity(config.levels.len());
    // Parse and validate an immutable authored scene/layout ONCE per
    // distinct source configuration. Every independent arena/episode clones
    // mutable game state from that validated template, while immutable
    // physical collider catalogs remain Arc-shared. This avoids repeating
    // JSON decoding and native layout construction at every episode reset.
    let mut source_scene_templates = Vec::with_capacity(config.levels.len());
    // Permanent campaign losses are a terminal source mission action,
    // not combat deaths. Snapshot the complete pre-battle career roster,
    // including purchased hulls held in reserve, before modifying the
    // shared playable Level for deployment.
    let mut defeat_retirement_ids = HashSet::<i64>::new();
    if let Some(mission) = mission {
        for purchase in mission.owned_purchases.unwrap_or(&[]) {
            if mission.retire_on_defeat_types.contains(&purchase.ship_type) &&
                mission.lost_fleet_ids.is_none_or(|lost|
                    !lost.contains(&purchase.fleet_ship_id)) {
                defeat_retirement_ids.insert(purchase.fleet_ship_id);
            }
        }
    }
    let mut source_documents: HashMap<PathBuf, (Arc<str>, String)> = HashMap::new();
    let mut source_templates: HashMap<(PathBuf, Option<String>), Arc<NativePhysicalScene>> =
        HashMap::new();
    let mut source_digests = Vec::with_capacity(config.levels.len());
    let mut source_template_parse_count = 0_u64;
    let mut source_template_parse_wall = std::time::Duration::ZERO;
    let mut source_template_clone_count = 0_u64;
    let mut source_template_clone_wall = std::time::Duration::ZERO;
    let mut recycled_template_clone_count = 0_u64;
    let mut recycled_template_clone_wall = std::time::Duration::ZERO;
    let mut saved_squad_sources = Vec::new();
    let mut starting_fleet_slots = HashMap::new();
    let mut source_supply_capacity_reports = Vec::new();
    let single_level = config.levels.len() == 1;
    let offline_single_battle = single_level && config.episodes_per_world == 1 &&
        config.hivemind.is_none() && config.model_manifest.is_none() &&
        env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_none();
    for level in &mut config.levels {
        if level.level_id <= 0 || level.world_id == 0 ||
            !level_ids.insert(level.level_id) ||
            !world_ids.insert(level.world_id) ||
            !level.model_slots.values().all(|slot| declared.contains(slot)) ||
            level.decision_period_by_model_slot.iter().any(|(&slot, &period)|
                !declared.contains(&slot) || period == 0
            )
        {
            return Err(invalid("duplicate/invalid Level or missing real model slot").into());
        }
        let source_path = resolve(root, &level.scene).canonicalize()?;
        let (source_json, source_digest) =
            if let Some(cached) = source_documents.get(&source_path) {
                cached.clone()
            } else {
                let text: Arc<str> = fs::read_to_string(&source_path)?.into();
                let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
                source_documents.insert(source_path.clone(), (Arc::clone(&text), digest.clone()));
                (text, digest)
            };
        source_digests.push(source_digest);
        // Layout is part of the physical source identity. Two arenas with
        // different layouts must never clone one another's colliders/squads.
        let key = (source_path, level.native_layout.as_ref().map(serde_json::to_string).transpose()?);
        let template = if let Some(cached) = source_templates.get(&key) {
            Arc::clone(cached)
        } else {
            let started = Instant::now();
            let mut parsed = NativePhysicalScene::parse_scene_with_assets(&source_json, &assets)
                .map_err(|error| contextual("exported Level", error))?;
            if let Some(layout) = &level.native_layout {
                parsed.apply_native_layout(
                    layout, assets.box_catalog(), assets.polygon_catalog(),
                ).map_err(|error| contextual("native Level layout", error))?;
            }
            source_template_parse_count += 1;
            source_template_parse_wall += started.elapsed();
            let parsed = Arc::new(parsed);
            source_templates.insert(key, Arc::clone(&parsed));
            parsed
        };
        let plans = [level.freeplay_deployment.as_ref(), level.freeplay_opponent_deployment.as_ref()];
        let commander = effective_freeplay_commander(level, template.as_ref(), plans[1]);
        let template = if plans.iter().any(|plan| plan.is_some()) {
            if mission.is_some() || (plans[1].is_some() && (fish_tank || !offline_single_battle)) {
                return Err(invalid("opposing deployments require offline FreePlay").into());
            }
            let mut edited = template.as_ref().clone();
            let retired = apply_freeplay_deployments(level, &mut edited, &assets, plans,
                |slot, side, plan| load_saved_freeplay_donor(root, slot, plan, side, &assets)
                    .map(std::borrow::Cow::Owned))?;
            level.scripted_queues.retain(|queue| !retired.contains(&queue.squad_item_id));
            Arc::new(edited)
        } else { template };
        let starting_capacity_usage = level.supply_capacity
            .filter(|capacity| commander.is_some_and(|side| side != capacity.player_side) &&
                matches!(capacity.basis, SupplyCapacityBasis::SavedSquads) &&
                level.freeplay_deployment.as_ref().is_none_or(|plan| plan.donor.is_none()))
            .map(|capacity| validate_source_supply_capacity(template.as_ref(), capacity))
            .transpose()?;
        let started = Instant::now();
        let mut source = template.as_ref().clone();
        if let Some(side) = commander {
            if mission.is_some() || fish_tank || !offline_single_battle
            {
                return Err(invalid("saved faction switching is for offline FreePlay").into());
            }
            apply_freeplay_commander(level, &mut source, side)?;
        }
        source_template_clone_count += 1;
        source_template_clone_wall += started.elapsed();
        source_scene_templates.push(Arc::clone(&template));
        if let Some(mission) = mission {
            if !mission.retire_on_defeat_types.is_empty() {
                for entity in &template.entities {
                    let NativeAuthoredEntity::Ship(ship) = entity else { continue };
                    if ship.side != mission.player_side ||
                        !mission.retire_on_defeat_types.contains(&ship.ship_type) ||
                        !template.fleet.get(ship.entity_id).is_some_and(|fleet|
                            fleet.has_persistent_fleet_value) { continue; }
                    if let Some(id) = ship.fleet_ship_id {
                        if mission.lost_fleet_ids.is_none_or(|lost| !lost.contains(&id)) {
                            defeat_retirement_ids.insert(id);
                        }
                    }
                }
            }
        }
        for squad in &template.source_squads {
            highest_authored_squad_item_id = highest_authored_squad_item_id.max(squad.item_id);
        }
        let mut restored_casualties = 0_usize;
        if let Some(mission) = mission {
            let (reassigned, installed, removed) =
                compose_campaign_player_fleet(&mut source, template.as_ref(), &assets, mission.into())?;
            restored_casualties = removed;
            if reassigned != 0 {
                println!("{}", json!({
                    "kind": "native_campaign_authored_roster_restored",
                    "level_id": level.level_id,
                    "original_hulls_reassigned_or_reserved": reassigned,
                }));
            }
            if installed != 0 {
                println!("{}", json!({
                    "kind": "native_campaign_purchased_ships_installed",
                    "level_id": level.level_id,
                    "purchased_hulls_installed": installed,
                }));
            }
            if removed != 0 {
                println!("{}", json!({
                    "kind": "native_campaign_fleet_restored",
                    "level_id": level.level_id,
                    "permanently_lost_ships_omitted": removed,
                }));
            }
            if let Some(squads) = mission.deployed_squads {
                let required = CampaignDeploymentRequirements::from_level(level, &source);
                let parked = source.select_campaign_squads(
                    mission.player_side, squads, &required.squads, &required.ships,
                ).map_err(|error| contextual("saved campaign battle deployment", error))?;
                println!("{}", json!({
                    "kind": "native_campaign_squad_deployment",
                    "level_id": level.level_id,
                    "selected_saved_squads": squads,
                    "reserve_hulls_omitted": parked,
                }));
            }
        }
        if let Some(enemy_lost) = mission.and_then(|owner| owner.enemy_lost_fleet_ids) {
            let removed = source.omit_killed_campaign_enemy_ships(
                3 - mission.expect("native campaign enemy history").player_side,
                enemy_lost,
            ).map_err(|error| contextual("persistent enemy campaign fleet", error))?;
            restored_casualties += removed;
            if removed != 0 {
                // The historical FleetShip is gone before this Level begins.
                // Do not reserve an empty enemy squad's future wave or
                // execute its obsolete source command queue. Retain all
                // surviving wave members in their original relative order
                // and let the existing reinforcement placer recompute the
                // authentic formation from those members.
                let active = source.source_squads.iter()
                    .filter(|squad| !squad.members.is_empty())
                    .map(|squad| squad.item_id).collect::<HashSet<_>>();
                let waves_before = level.reinforcements.len();
                for wave in &mut level.reinforcements {
                    wave.squad_item_ids.retain(|id| active.contains(id));
                }
                // Uranus II/III timers also own story announcements.
                // The original AddReinforcementSquads filters unavailable
                // SavedSquads, but the timer still fires even if every
                // reserved enemy ship has died in an earlier mission.
                // Keep those authored timed admissions; other gameplay
                // should not carry a meaningless empty deployment.
                let preserve_timed_story = matches!(level.campaign_dialogue,
                    Some(bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusDefensive { .. } |
                         bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusNewThreat { .. } |
                         bees_gameplay::campaign_dialogue::CampaignDialogueSpec::NeptuneProduction { .. } |
                         bees_gameplay::campaign_dialogue::CampaignDialogueSpec::TitaniaMinesweeper { .. })
                );
                level.reinforcements.retain(|wave|
                    !wave.squad_item_ids.is_empty() ||
                    (preserve_timed_story && wave.after_seconds.is_some())
                );
                let queues_before = level.scripted_queues.len();
                level.scripted_queues.retain(|queue|
                    active.contains(&queue.squad_item_id));
                println!("{}", json!({
                    "kind": "native_campaign_enemy_fleet_restored",
                    "level_id": level.level_id,
                    "permanently_lost_enemy_hulls_omitted": removed,
                    "empty_reinforcement_waves_omitted":
                        waves_before - level.reinforcements.len(),
                    "empty_scripted_queues_omitted":
                        queues_before - level.scripted_queues.len(),
                }));
            }
        }
        if restored_casualties != 0 {
            // A source event that would have destroyed an already retired
            // FleetShip cannot be raised in this World. Retire its dependent
            // wave and queue here rather than retaining a phantom reserved
            // faction or failing the canonical known-ship admission gate.
            // Apply to BOTH authored native scene missions and run-file
            // plans; their physical target identities share the same roster.
            let living = source.entities.iter().filter_map(|entity|
                match entity {
                    NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                        Some(ship.entity_id),
                    _ => None,
                }
            ).collect::<HashSet<_>>();
            let old_waves = level.reinforcements.len();
            level.reinforcements.retain(|wave|
                ![wave.on_ship_destroyed, wave.on_ship_damaged,
                    wave.on_ship_extracted, wave.on_ship_warped]
                    .into_iter().flatten().any(|id| !living.contains(&id))
            );
            let old_queues = level.scripted_queues.len();
            level.scripted_queues.retain(|queue|
                !matches!(queue.activation,
                    ScriptedActivationConfig::OnShipDestroyed { ship_id } |
                    ScriptedActivationConfig::OnShipDamaged { ship_id } |
                    ScriptedActivationConfig::OnShipExtracted { ship_id } |
                    ScriptedActivationConfig::OnShipWarped { ship_id }
                        if !living.contains(&ship_id))
            );
            let (authored_waves, authored_queues) =
                source.reconcile_native_mission_after_casualties(
                    level.campaign_dialogue,
                );
            if old_waves != level.reinforcements.len() ||
                old_queues != level.scripted_queues.len() ||
                authored_waves != 0 || authored_queues != 0
            {
                println!("{}", json!({
                    "kind": "native_campaign_missing_death_triggers_reconciled",
                    "level_id": level.level_id,
                    "removed_source_hulls": restored_casualties,
                    "run_waves_retired": old_waves - level.reinforcements.len(),
                    "run_queues_retired": old_queues - level.scripted_queues.len(),
                    "native_scene_waves_retired": authored_waves,
                    "native_scene_queues_retired": authored_queues,
                }));
            }
        }
        // Capture slots in the same coordinate frame used to restore
        // FleetShips. The final tactics pass can translate or reshape them.
        if let Some(mission) = mission.filter(|mission|
            mission.record_fleet_stats && mission.lost_fleet_ids.is_some())
        {
            let owners = source.source_squads.iter().filter(|squad|
                squad.side == mission.player_side && squad.player_permissions.user_controlled)
                .filter_map(|squad| Some((squad.saved_squad_id?, &squad.members)))
                .flat_map(|(saved, members)| members.iter().map(move |&id| (id, saved)))
                .collect::<HashMap<_, _>>();
            for entity in &source.entities {
                let NativeAuthoredEntity::Ship(ship) = entity else { continue };
                let Some(&saved_squad_id) = owners.get(&ship.entity_id) else { continue };
                if !source.fleet.get(ship.entity_id)
                    .is_some_and(|fleet| fleet.has_persistent_fleet_value)
                { continue; }
                if let (Some(fleet_ship_id), Some(offset)) = (ship.fleet_ship_id,
                    source.authored_formation_offset(ship.entity_id))
                {
                    starting_fleet_slots.insert(fleet_ship_id, battle_catalog::CampaignCasualtySlot {
                        saved_squad_id, offset: [offset.x, offset.y],
                    });
                }
            }
        }
        // Speed matching must use the FINAL surviving and purchased roster.
        // Applying it to the unmodified scene would make a slow replacement
        // ship move faster than the source's MatchSpeed permits.
        if let Some(mission) = mission {
            source.finalize_campaign_squad_tactics(
                mission.player_side, mission.tactics.unwrap_or(&[]), &assets,
            ).map_err(|error| contextual("restored SavedSquad tactics", error))?;
            reconcile_campaign_carrier_deployment(
                level, template.as_ref(), &source, mission.player_side,
            )?;
        }
        if let Some(source_dialogue) = source.native_mission()
            .and_then(|authored| authored.campaign_dialogue)
        {
            // Native-game missions are allowed to own their briefing in
            // the physical scene. Install that exact source identity into
            // the same existing career staging, conditional fleet dialogue
            // and launcher checks used by Unity-imported missions.
            match level.campaign_dialogue {
                Some(configured) if configured != source_dialogue =>
                    return Err(invalid(
                        "native scene and run config disagree on campaign dialogue",
                    ).into()),
                None => level.campaign_dialogue = Some(source_dialogue),
                _ => {}
            }
        }
        if let Some(bees_gameplay::campaign_dialogue::CampaignDialogueSpec::TitaniaBeenoculars {
            player_side, ..
        }) = level.campaign_dialogue
        {
            // StageTitania2HumanFleetAtCenter uses the surviving fleet,
            // not the publisher's immutable pre-purchase squad positions.
            let staged_started = Instant::now();
            let squad_count = source.stage_titania_ii_player_fleet(
                player_side, &assets,
            ).map_err(|error| contextual("Titania II fleet staging", error))?;
            println!("{}", json!({
                "kind": "native_titania_ii_fleet_staged",
                "player_side": player_side,
                "squads": squad_count,
                "setup_wall_micros": staged_started.elapsed().as_micros()
                    .min(u128::from(u64::MAX)) as u64,
            }));
        }
        use bees_gameplay::campaign_dialogue::CampaignDialogueSpec;
        let officer_roll_call = match level.campaign_dialogue {
            Some(CampaignDialogueSpec::PlutoPushback { player_side, .. }) |
            Some(CampaignDialogueSpec::PlutoEvacuation { player_side, .. }) =>
                Some(player_side),
            _ => None,
        };
        if let Some(player_side) = officer_roll_call
        {
            // Pluto III and IV introduce only officers whose ship classes
            // are actually deployed. Both source missions call the same
            // CurrentShips/HumanShipTypes ownership logic before gameplay.
            // Re-evaluate AFTER lost FleetShips, player purchases and
            // previous mission casualties have altered the deployed roster.
            // Do not use the publisher's frozen template or dormant reserves.
            let deployed = source.source_squads.iter()
                .filter(|squad| squad.side == player_side &&
                    squad.player_permissions.user_controlled)
                .flat_map(|squad| squad.members.iter().copied())
                .collect::<HashSet<_>>();
            let mut speaker_mask = 0_u8;
            for entity in &source.entities {
                if let NativeAuthoredEntity::Ship(ship) = entity {
                    if ship.side == player_side &&
                        !ship.vitals.is_dead() && deployed.contains(&ship.entity_id)
                    {
                        speaker_mask |= match ship.ship_type {
                            18 => 1, // Oviya: Scout
                            12 => 2, // Joey: Frigate
                            13 => 4, // Marco: Gunship
                            7 => 8,  // Yoshiko: Dreadnought
                            _ => 0,
                        };
                    }
                }
            }
            level.campaign_dialogue = match level.campaign_dialogue {
                Some(CampaignDialogueSpec::PlutoPushback { .. }) =>
                    Some(CampaignDialogueSpec::PlutoPushback {
                        player_side, speaker_mask,
                    }),
                Some(CampaignDialogueSpec::PlutoEvacuation {
                    protected_ship_id, ..
                }) => Some(CampaignDialogueSpec::PlutoEvacuation {
                    player_side, protected_ship_id, speaker_mask,
                }),
                other => other,
            };
        }
        let factory_story_side = match level.campaign_dialogue {
            Some(CampaignDialogueSpec::NeptunePressingForward { player_side, .. }) |
            Some(CampaignDialogueSpec::UranusOffensive { player_side, .. }) =>
                Some(player_side),
            _ => None,
        };
        if let Some(player_side) = factory_story_side.filter(|_| mission.is_some()) {
            // Both Neptune III and Uranus I consult persistent
            // CurrentShips.HasShipsOfType(Factory), including reserves.
            // Capture that from the same canonical fleet/casualty ledger
            // used to install purchased ships, not a stale source flag.
            let lost = mission.and_then(|owner| owner.lost_fleet_ids);
            let owned_factory = |entity: &NativeAuthoredEntity| match entity {
                NativeAuthoredEntity::Ship(ship) =>
                    ship.side == player_side &&
                    ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE &&
                    ship.fleet_ship_id.is_some_and(|id|
                        lost.is_none_or(|lost| !lost.contains(&id))) &&
                    !ship.vitals.is_dead(),
                _ => false,
            };
            let deployed_factory_ids = template.entities.iter().chain(&source.entities)
                .filter_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship)
                        if ship.side == player_side &&
                            ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE =>
                            ship.fleet_ship_id.filter(|id|
                                lost.is_none_or(|lost| !lost.contains(id))),
                    _ => None,
                }).collect::<HashSet<_>>();
            let has_factory_reserve = mission.and_then(|owner| owner.owned_purchases)
                .is_some_and(|purchases| purchases.iter().any(|ship|
                    ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE &&
                    lost.is_none_or(|lost| !lost.contains(&ship.fleet_ship_id)) &&
                    !deployed_factory_ids.contains(&ship.fleet_ship_id)
                ));
            let has_factory = template.entities.iter().any(&owned_factory) ||
                source.entities.iter().any(&owned_factory) ||
                mission.and_then(|owner| owner.owned_purchases)
                    .is_some_and(|purchases| purchases.iter().any(|ship|
                        ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE &&
                        lost.is_none_or(|lost| !lost.contains(&ship.fleet_ship_id))));
            level.campaign_dialogue = match level.campaign_dialogue {
                Some(CampaignDialogueSpec::NeptunePressingForward { .. }) =>
                    Some(CampaignDialogueSpec::NeptunePressingForward {
                        player_side, has_factory,
                        has_factory_reserve: Some(has_factory_reserve),
                    }),
                Some(CampaignDialogueSpec::UranusOffensive { bumblebee_id, .. }) =>
                    Some(CampaignDialogueSpec::UranusOffensive {
                        player_side, bumblebee_id, has_factory,
                        has_factory_reserve: Some(has_factory_reserve),
                    }),
                other => other,
            };
        }
        let uranus_cruiser_side = match level.campaign_dialogue {
            Some(CampaignDialogueSpec::UranusNewThreat { player_side, .. }) |
            Some(CampaignDialogueSpec::UranusDefensive { player_side, .. }) =>
                Some(player_side),
            _ => None,
        };
        if let Some(player_side) = uranus_cruiser_side.filter(|_| mission.is_some()) {
            // Both Uranus missions conditionally introduce Fritz only if
            // CurrentShips still owns a real Cruiser (including reserve
            // hulls). Use the recovered campaign ledger after casualties,
            // transfers and purchases, not a static run-file branch flag.
            let lost = mission.and_then(|owner| owner.lost_fleet_ids);
            let owned_cruiser = |entity: &NativeAuthoredEntity| match entity {
                NativeAuthoredEntity::Ship(ship) =>
                    ship.side == player_side && ship.ship_type == 6 &&
                    ship.fleet_ship_id.is_some_and(|id|
                        lost.is_none_or(|lost| !lost.contains(&id))) &&
                    !ship.vitals.is_dead(),
                _ => false,
            };
            let has_cruiser = template.entities.iter().any(&owned_cruiser) ||
                source.entities.iter().any(&owned_cruiser) ||
                mission.and_then(|owner| owner.owned_purchases)
                    .is_some_and(|purchases| purchases.iter().any(|ship|
                        ship.ship_type == 6 &&
                        lost.is_none_or(|lost| !lost.contains(&ship.fleet_ship_id))));
            let deployed_cruiser_ids = template.entities.iter().chain(&source.entities)
                .filter_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship)
                        if ship.side == player_side && ship.ship_type == 6 =>
                            ship.fleet_ship_id.filter(|id|
                                lost.is_none_or(|lost| !lost.contains(id))),
                    _ => None,
                }).collect::<HashSet<_>>();
            let has_cruiser_reserve = mission.and_then(|owner| owner.owned_purchases)
                .is_some_and(|purchases| purchases.iter().any(|ship|
                    ship.ship_type == 6 &&
                    lost.is_none_or(|lost| !lost.contains(&ship.fleet_ship_id)) &&
                    !deployed_cruiser_ids.contains(&ship.fleet_ship_id)
                ));
            level.campaign_dialogue = match level.campaign_dialogue {
                Some(CampaignDialogueSpec::UranusNewThreat { barges, .. }) =>
                    Some(CampaignDialogueSpec::UranusNewThreat {
                        player_side, barges, has_cruiser,
                        has_cruiser_reserve: Some(has_cruiser_reserve),
                    }),
                Some(CampaignDialogueSpec::UranusDefensive {
                    met_scientists, automatic_withdrawal, ..
                }) => Some(CampaignDialogueSpec::UranusDefensive {
                    player_side, has_cruiser, automatic_withdrawal,
                    met_scientists: mission.and_then(|owner| owner.met_scientists)
                        .unwrap_or(met_scientists),
                }),
                other => other,
            };
        }
        // Uranus I, II and III begin with Stage.ActivateHiveMind=false while
        // the opening dialogue/tooltip and optional Carrier tutorial hold gameplay.
        // Source FinishCarrierIntroduction then calls SetupHivemind and
        // enables command requests before the first physical game step.
        // Native clients and authenticated dedicated hosts hold the same
        // briefing at tick zero, so the executable Level must use the
        // *post-briefing* authority rather than the exported pre-intro flag.
        if matches!(level.campaign_dialogue,
            Some(CampaignDialogueSpec::UranusNewThreat { .. }) |
            Some(CampaignDialogueSpec::UranusOffensive { .. }) |
            Some(CampaignDialogueSpec::UranusDefensive { .. }) |
            Some(CampaignDialogueSpec::NeptuneSeizeMeans { .. }))
        {
            if source.schema_version < 27 ||
                source.activate_hivemind != Some(false) ||
                source.starting_positions.is_none() ||
                source.hivemind_initial_command_delay_seconds.is_none() ||
                source.source_squads.iter().any(|squad| squad.hivemind.is_none())
            {
                return Err(invalid(
                    "Neptune I and Uranus I-III require pre-intro HiveMind authority and complete post-intro squad commands",
                ).into());
            }
            source.activate_hivemind = Some(true);
        }
        if let Some(bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusNewThreat {
            player_side, barges, ..
        }) = level.campaign_dialogue {
            // Source Uranus3ANewThreat creates one physical three-Barge
            // SavedSquad and queues MoveToPoint(0,0). RunCommandQueue is
            // released by the same Carrier/briefing gate as HiveMind. Keep
            // this as a normal native scripted command, not a special
            // movement implementation or a separate mission simulation.
            let barge_squad_id = source.source_squads.iter()
                .find(|squad| squad.side == player_side &&
                    squad.player_permissions.user_controlled &&
                    barges.iter().all(|id| squad.members.contains(id)))
                .map(|squad| squad.item_id)
                .ok_or_else(|| invalid(
                    "Uranus III requires the original player-controlled three-Barge rescue squad",
                ))?;
            let authored_queue = level.scripted_queues.iter()
                .find(|queue| queue.squad_item_id == barge_squad_id);
            if let Some(queue) = authored_queue {
                if queue.repeat ||
                    !matches!(queue.activation, ScriptedActivationConfig::Immediate) ||
                    !matches!(queue.orders.as_slice(),
                        [ScriptedOrderConfig::MoveToPoint { destination }]
                        if *destination == [0.0, 0.0])
                {
                    return Err(invalid(
                        "Uranus III Barge command queue must match its source MoveToPoint(0,0) order",
                    ).into());
                }
            } else {
                level.scripted_queues.push(ScriptedQueueConfig {
                    squad_item_id: barge_squad_id, repeat: false,
                    activation: ScriptedActivationConfig::Immediate,
                    orders: vec![ScriptedOrderConfig::MoveToPoint {
                        destination: [0.0, 0.0],
                    }],
                });
            }
        }
        if let Some(CampaignDialogueSpec::UranusDefensive { player_side, .. }) =
            level.campaign_dialogue
        {
            // Source Uranus2Ending always calls CollectMinedMineralsForPlayer
            // and records fleet stats, even when the final surviving hull
            // withdraws as a completed defeat. A campaign that only banks
            // on victory would silently erase the mission's primary reward.
            if source.activate_mining != Some(true) ||
                mission.is_some_and(|owner|
                    owner.player_side != player_side ||
                    !owner.record_fleet_stats || !owner.bank_player_minerals ||
                    !owner.bank_on_finished)
            {
                return Err(invalid(
                    "Uranus II requires mining and finish-banked persistent FleetShip stats",
                ).into());
            }
        }
        // Fleet losses, purchases and scientist contact may change the
        // briefing's source parameters. Keep the native scene's mission
        // and run setup identical before either the common Level builder
        // or the durable game identity is constructed.
        source.set_native_campaign_dialogue(level.campaign_dialogue);
        if source.stage_name != config.stage_name {
            return Err(invalid("exported Level belongs to a different Stage").into());
        }
        let sides = source.gameplay_sides();
        if config.fish_tank && (source.source_squads.iter().any(|squad|
            squad.player_permissions.user_controlled) || !source.source_policy_bindings.is_empty())
        {
            return Err(invalid("Fish Tank requires AI-controlled factions").into());
        }
        if config.hivemind.as_ref().is_some_and(|network| network.issue_source_commands) &&
            (source.schema_version < 27 ||
                source.activate_hivemind.is_none() ||
                source.activate_mining.is_none() ||
                source.hivemind_initial_command_delay_seconds.is_none() ||
                source.starting_positions.is_none() ||
                source.source_squads.iter().any(|squad| squad.hivemind.is_none()))
        {
            return Err(invalid(format!(
                "Level {} requires schema-27 Unity HiveMind activation, timing, home positions, mining and per-squad authority for source commands",
                level.level_id,
            )).into());
        }
        // Schema 16 carries authentic Unity Agent instance identities.
        // New scenes do not need operator-supplied group IDs; any manual
        // values must agree exactly with the recorded source membership.
        if let Some(exported) = &source.source_policy_group {
            if let Some(configured) = &level.groups {
                let mut supplied: Vec<_> = configured.participants.iter()
                    .map(|member| (member.side, member.agent_id)).collect();
                let mut actual: Vec<_> = exported.participants.iter()
                    .map(|member| (member.side, member.agent_id)).collect();
                supplied.sort_unstable();
                actual.sort_unstable();
                if configured.episode_number != exported.episode_number ||
                    supplied != actual
                {
                    return Err(invalid(
                        "explicit group identity does not match exported Unity MA-POCA participants",
                    ).into());
                }
            } else {
                level.groups = Some(GroupConfig {
                    episode_number: exported.episode_number,
                    participants: exported.participants.iter().map(|member|
                        GroupParticipantConfig {
                            side: member.side, agent_id: member.agent_id,
                        }
                    ).collect(),
                });
            }
        }
        if let Some(group) = &level.groups {
            // Old source scenes lack the source's per-team movement flags.
            // They may be evaluated once, but must not silently produce
            // unfaithful alternate-team training trajectories on replay.
            if source.source_policy_group.is_none() &&
                config.episodes_per_world > 1
            {
                return Err(invalid(
                    "MA-POCA episode replay requires schema-16 source group metadata",
                ).into());
            }
            if source.source_policy_bindings.is_empty() {
                return Err(invalid("group source has no bound policy controllers").into());
            }
            if group.episode_number == 0 ||
                group.episode_number.checked_add(config.episodes_per_world - 1)
                    .is_none()
            {
                return Err(invalid("configured group episode range is invalid").into());
            }
            let mut agents = HashSet::new();
            for participant in &group.participants {
                if !sides.contains(&participant.side) {
                    return Err(invalid("MA-POCA participant side does not belong to Level").into());
                }
                if participant.agent_id == 0 ||
                    !agents.insert((participant.side, participant.agent_id))
                {
                    return Err(invalid("MA-POCA participant ID is zero or repeated").into());
                }
            }
            if group.participants.is_empty() {
                return Err(invalid("MA-POCA group has no participating source agents").into());
            }
            // Check the exported initial controller team BEFORE any
            // per-episode permutation or output file creation.
            bind_group_routes(&mut source, group, 0, true, level.episode_seed(0))?;
            // Replayed self-play episodes flip each controlled side's
            // team ID. Only require the other slot when a replay can
            // actually occur; a one-sided/scripted episode may have just
            // one participating policy team.
            if config.episodes_per_world > 1 &&
                source.source_policy_bindings.values().any(|binding|
                    !level.model_slots.contains_key(&(1 - binding.team_id))
                )
            {
                return Err(invalid(
                    "recycled group Levels require real models for both alternating policy teams",
                ).into());
            }
        }
        for squad in &source.source_squads {
            highest_squad_item_id = highest_squad_item_id.max(squad.item_id);
        }
        // Standalone native scenes may author their own mission, using the
        // identical objective and command types installed in the canonical
        // Level. The launcher must preflight that gameplay too: checking
        // only run-file objectives would skip authorization, round budgets
        // and campaign progression requirements for native scene missions.
        // All projections below are read-only and setup-only.
        let embedded = source.native_mission().cloned();
        let authored = embedded.as_ref();
        let effective_extraction = level.extraction.as_ref().map(|zone|
            bees_sim::combat_world::ExtractionZone {
                player_side: zone.player_side,
                center: vec2(zone.center),
                half_extents: vec2(zone.half_extents),
                activation_radius: zone.activation_radius, layer: zone.layer,
                activation_from_center: zone.activation_from_center,
                retreat_on_exit: zone.retreat_on_exit,
                requires_player_activation: zone.requires_player_activation,
            }
        ).or_else(|| authored.and_then(|m| m.extraction));
        let effective_survival = level.survival.map(|o|
            bees_sim::episode_terminal::SurvivalObjective {
                defending_side: o.defending_side, protected_ship_id: o.protected_ship_id,
                seconds: o.seconds,
            }
        ).or_else(|| authored.and_then(|m| m.survival));
        let effective_demolition = level.demolition.map(|o|
            bees_sim::episode_terminal::DemolitionObjective {
                attacking_side: o.attacking_side,
                target_map_object_id: o.target_map_object_id, seconds: o.seconds,
            }
        ).or_else(|| authored.and_then(|m| m.demolition));
        let effective_escort = level.escort.map(|o|
            bees_sim::episode_terminal::EscortObjective {
                escorting_side: o.escorting_side,
                escorted_ship_id: o.escorted_ship_id, seconds: o.seconds,
            }
        ).or_else(|| authored.and_then(|m| m.escort));
        let effective_target_ship = level.target_ship.map(|o|
            bees_sim::episode_terminal::TargetShipObjective {
                attacking_side: o.attacking_side, target_ship_id: o.target_ship_id,
            }
        ).or_else(|| authored.and_then(|m| m.target_ship));
        let effective_dialogue = level.campaign_dialogue
            .or_else(|| authored.and_then(|m| m.campaign_dialogue));
        if let Some(m) = authored {
            if (m.extraction.is_some() && level.extraction.is_some()) ||
                (m.survival.is_some() && level.survival.is_some()) ||
                (m.demolition.is_some() && level.demolition.is_some()) ||
                (m.escort.is_some() && level.escort.is_some()) ||
                (m.target_ship.is_some() && level.target_ship.is_some()) ||
                (m.campaign_dialogue.is_some() && level.campaign_dialogue.is_some() &&
                    m.campaign_dialogue != level.campaign_dialogue) ||
                (!m.reinforcements.is_empty() && !level.reinforcements.is_empty()) ||
                (!m.scripted_queues.is_empty() && !level.scripted_queues.is_empty())
            {
                return Err(invalid(
                    "native scene and run config cannot both own a mission field",
                ).into());
            }
        }
        if level.reinforcements.iter().flat_map(|wave| &wave.squad_item_ids)
            .chain(authored.into_iter().flat_map(|m|
                m.reinforcements.iter().flat_map(|wave| &wave.squad_item_ids)))
            .any(|id| !source.source_squads.iter().any(|squad| squad.item_id == *id))
        {
            return Err(invalid("Reinforcements reference an unknown source squad item ID").into());
        }
        if let Some(mission) = mission {
            source.validate_campaign_deployment(mission.player_side)
                .map_err(|error| contextual("final campaign deployment", error))?;
        }
        if let Some(mut capacity) = level.supply_capacity {
            if level.freeplay_deployment.as_ref().is_some_and(|deployment|
                deployment.side == capacity.player_side && deployment.donor.is_some())
            {
                capacity.basis = SupplyCapacityBasis::StartingFleet;
            }
            if mission.is_some_and(|mission| mission.player_side != capacity.player_side ||
                matches!(capacity.basis, SupplyCapacityBasis::StartingFleet))
            {
                return Err(invalid(
                    "authored campaign supply capacity must target the mission player side",
                ).into());
            }
            let used = match starting_capacity_usage {
                Some(used) => used,
                None => validate_source_supply_capacity(&source, capacity)?,
            };
            let report = json!({
                "kind": "native_player_supply_preflight",
                "world_id": level.world_id,
                "side": capacity.player_side,
                "selected_base_tsv": used,
                "authored_capacity_tsv": capacity.max_tsv,
                "freeplay_deployment": level.freeplay_deployment.as_ref(),
            });
            println!("{report}");
            source_supply_capacity_reports.push(report);
        }
        if let (Some(plan), Some(cap)) = (&level.freeplay_opponent_deployment, level.supply_capacity) {
            let capacity = SourceSupplyCapacity {
                player_side: plan.side, basis: SupplyCapacityBasis::StartingFleet, ..cap
            };
            let used = validate_source_supply_capacity(&source, capacity)?;
            let report = json!({
                "kind": "native_player_supply_preflight",
                "world_id": level.world_id,
                "side": capacity.player_side,
                "selected_base_tsv": used,
                "authored_capacity_tsv": capacity.max_tsv,
                "freeplay_deployment": plan,
            });
            println!("{report}");
            source_supply_capacity_reports.push(report);
        }
        // A mission side needs real command authority in either runtime:
        // human player squads during ordinary play and authenticated group
        // policy agents during training. Policy-owned squads deliberately
        // clear user_controlled when authored; requiring it here would
        // reject real extraction and survival episodes before simulation.
        // Persisted campaign missions still require human control and never
        // gain policy authority implicitly.
        let deferred_squads: HashSet<i64> = level.reinforcements.iter()
            .flat_map(|wave| wave.squad_item_ids.iter().copied())
            .chain(authored.into_iter().flat_map(|m|
                m.reinforcements.iter().flat_map(|wave|
                    wave.squad_item_ids.iter().copied())))
            .collect();
        let objective_has_controller = |side| source.source_squads.iter().any(|squad|
            squad.side == side && !squad.members.is_empty() &&
            (squad.player_permissions.user_controlled ||
             (mission.is_none() && (
                 (level.groups.is_some() && squad.members.iter().any(|id|
                     source.source_policy_bindings.contains_key(id))) ||
                 (!deferred_squads.contains(&squad.item_id) &&
                  source.activate_hivemind == Some(true) &&
                  config.hivemind.as_ref()
                      .is_some_and(|network| network.issue_source_commands) &&
                  squad.hivemind.is_some_and(|owner| owner.hivemind_controlled)) ||
                 (!deferred_squads.contains(&squad.item_id) &&
                  (level.scripted_queues.iter().any(|queue|
                     queue.squad_item_id == squad.item_id &&
                     !queue.orders.is_empty() &&
                     matches!(queue.activation, ScriptedActivationConfig::Immediate)) ||
                   authored.is_some_and(|mission|
                     mission.scripted_queues.iter().any(|queue|
                         queue.squad_item_id == squad.item_id &&
                         !queue.orders.is_empty() &&
                         matches!(queue.activation,
                            bees_host::policy_only_metadata::NativeScriptedActivation::Immediate)))))
             )))
        );
        if let Some(zone) = &effective_extraction {
            // The original Uranus II retreat is a completed defeat, not an
            // extraction victory. Do not enable this route in PPO episodes
            // or a campaign that advances only on military victory.
            if zone.retreat_on_exit && (level.groups.is_some() ||
                effective_survival.is_some() || effective_demolition.is_some() ||
                effective_escort.is_some() ||
                mission.is_some_and(|mission| !mission.advances_on_finished()))
            {
                return Err(invalid("Campaign withdrawal requires a finish-advancing non-policy extraction mission").into());
            }
            if !sides.contains(&zone.player_side) ||
                mission.is_some_and(|mission| mission.player_side != zone.player_side) ||
                !objective_has_controller(zone.player_side)
            {
                return Err(invalid("Extraction requires a deployed player, policy or scripted controller on its objective side").into());
            }
        }
        if mission.is_some_and(|mission| mission.evacuation_rewards) {
            let required = effective_survival.as_ref();
            if !single_level || !required.is_some_and(|objective|
                    objective.defending_side == mission.expect("evacuation mission").player_side &&
                    (objective.seconds - 300.49).abs() <= 0.01 &&
                    source.entities.iter().any(|entity| matches!(entity,
                        NativeAuthoredEntity::Ship(ship)
                            if ship.entity_id == objective.protected_ship_id &&
                            ship.ship_type == bees_sim::ship_assets::HUMAN_TARGET_TYPE &&
                            ship.side == objective.defending_side && !ship.vitals.is_dead()
                    ))) ||
                effective_demolition.is_some() || effective_extraction.is_some() ||
                effective_escort.is_some()
            {
                return Err(invalid(
                    "Pluto evacuation requires the original 300.49-second HumanTarget survival World",
                ).into());
            }
        }
        if let Some(objective) = &effective_survival {
            if mission.is_some_and(|mission| mission.player_side != objective.defending_side) ||
                !objective_has_controller(objective.defending_side)
            {
                return Err(invalid("Survival requires a deployed player, policy or scripted controller on its defending side").into());
            }
            if mission.is_some() {
                // The shared survival controller wins only after
                // ceil(seconds / fixed_dt) completed physics ticks.
                // A campaign with fewer available rounds cannot win,
                // regardless of tactical decisions or remaining health.
                let required = (objective.seconds / source.fixed_dt_seconds).ceil();
                if required.is_finite() && required >= 1.0 &&
                    required < u64::MAX as f32 &&
                    required as u64 > config.max_rounds
                {
                    return Err(invalid(format!(
                        "Campaign defense requires at least {} rounds at the authored fixed step; max_rounds is {}",
                        required as u64, config.max_rounds,
                    )).into());
                }
            }
        }
        if let Some(objective) = effective_demolition {
            if effective_survival.is_some() || effective_extraction.is_some() ||
                !sides.contains(&objective.attacking_side) ||
                mission.is_some_and(|mission| mission.player_side != objective.attacking_side) ||
                !objective_has_controller(objective.attacking_side) ||
                !source.entities.iter().any(|entity| matches!(
                    entity,
                    bees_host::scene_builder::NativeAuthoredEntity::MapObject { object, body }
                        if object.entity_id == objective.target_map_object_id &&
                        object.health > 0 && body.active
                ))
            {
                return Err(invalid("Demolition requires an existing live MapObject and an active attacking player, policy or scripted controller").into());
            }
            if mission.is_some() {
                let required = (objective.seconds / source.fixed_dt_seconds).ceil();
                if required.is_finite() && required >= 1.0 &&
                    required < u64::MAX as f32 &&
                    required as u64 > config.max_rounds
                {
                    return Err(invalid(format!(
                        "Campaign demolition needs at least {} rounds; max_rounds is {}",
                        required as u64, config.max_rounds,
                    )).into());
                }
            }
        }
        if let Some(objective) = effective_escort {
            let target_squad = source.source_squads.iter().find(|squad|
                squad.members.contains(&objective.escorted_ship_id)
            );
            if effective_survival.is_some() || effective_demolition.is_some() ||
                !effective_extraction.as_ref().is_some_and(|zone|
                    zone.player_side == objective.escorting_side) ||
                mission.is_some_and(|mission|
                    mission.player_side != objective.escorting_side) ||
                !sides.contains(&objective.escorting_side) ||
                !objective_has_controller(objective.escorting_side) ||
                !target_squad.is_some_and(|squad| squad.side == objective.escorting_side &&
                    !deferred_squads.contains(&squad.item_id)) ||
                !source.entities.iter().any(|entity| matches!(
                    entity,
                    NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == objective.escorted_ship_id &&
                            ship.side == objective.escorting_side &&
                            ship.motion.mobile && !ship.vitals.is_dead()
                ))
            {
                return Err(invalid("Escort requires an initial living mobile ship on its extraction side and an active player, policy or scripted controller").into());
            }
            if mission.is_some() {
                let required = (objective.seconds / source.fixed_dt_seconds).ceil();
                if required.is_finite() && required >= 1.0 &&
                    required < u64::MAX as f32 &&
                    required as u64 > config.max_rounds
                {
                    return Err(invalid(format!(
                        "Campaign escort needs at least {} fixed rounds; max_rounds is {}",
                        required as u64, config.max_rounds,
                    )).into());
                }
            }
        }
        if let Some(target) = effective_target_ship {
            // TargetShip is a mission win condition, not a generic
            // elimination rule. Its named enemy must already be alive
            // at episode creation, not waiting in a future wave; the
            // attacking side must have a real actionable controller.
            let target_is_initial_enemy = source.entities.iter().any(|entity|
                matches!(entity, NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == target.target_ship_id &&
                    ship.side != target.attacking_side &&
                    !ship.vitals.is_dead() &&
                    source.source_squads.iter().any(|squad|
                        squad.side == ship.side &&
                        !deferred_squads.contains(&squad.item_id) &&
                        squad.members.contains(&ship.entity_id))
                ));
            if !sides.contains(&target.attacking_side) ||
                mission.is_some_and(|m| m.player_side != target.attacking_side) ||
                !objective_has_controller(target.attacking_side) ||
                !target_is_initial_enemy ||
                effective_survival.is_some() ||
                effective_demolition.is_some() ||
                effective_escort.is_some() ||
                effective_extraction.is_some()
            {
                return Err(invalid(
                    "Named-ship mission requires an initially deployed live enemy and an authenticated attacking controller",
                ).into());
            }
        }
        if let Some(dialogue) = effective_dialogue {
            let player_side = dialogue.player_side();
            // Uranus II does not install its Bee-elimination victory
            // trigger until the 600-second sixth wave has fired. Its
            // shared terminal therefore releases that gate on the next
            // completed fixed step. Reject a playable mission whose
            // configured round budget would stop before that callback.
            let last_campaign_callback = match dialogue {
                bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusDefensive { .. } =>
                    // Its victory trigger first becomes armed after the
                    // last 600-second physical wave has been admitted.
                    Some((600.0_f64, 1_u64, "Uranus II")),
                bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusNewThreat { .. } =>
                    // Its 60-second wave and story announcement share the
                    // authoritative deployment tick.
                    Some((60.0_f64, 0_u64, "Uranus III")),
                _ => None,
            };
            if let Some((seconds, release_ticks, mission_name)) = last_campaign_callback {
                let last_admission = (seconds /
                    f64::from(source.fixed_dt_seconds)).floor() + 1.0;
                let required = last_admission + release_ticks as f64;
                if !required.is_finite() || required < 1.0 ||
                    required >= u64::MAX as f64 ||
                    required as u64 > config.max_rounds
                {
                    return Err(invalid(format!(
                        "{mission_name} needs at least {} fixed rounds to reach its final source-authored callback; max_rounds is {}",
                        required as u64, config.max_rounds,
                    )).into());
                }
            }
            if !single_level || !sides.contains(&player_side) ||
                mission.is_some_and(|mission| mission.player_side != player_side) ||
                !source.source_squads.iter().any(|squad|
                    squad.side == player_side && squad.player_permissions.user_controlled)
            {
                return Err(invalid("Campaign dialogue requires one Level and its authored player side").into());
            }
        }
        if model_source.is_none() && !source.source_policy_bindings.is_empty() {
            return Err(invalid("authored policy controllers require a model worker").into());
        }
        for binding in source.source_policy_bindings.values() {
            if !level.model_slots.contains_key(&binding.team_id) {
                return Err(invalid("Level has an unresolved source policy team").into());
            }
        }
        if mission.is_some_and(|mission| mission.record_fleet_stats) {
            let persistent_ships = source.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
                _ => None,
            }).collect::<HashMap<_, _>>();
            let mut seen_saved_squads = HashSet::new();
            let mut saved_members = HashSet::new();
            for squad in &source.source_squads {
                // An empty owned SavedSquad is available to the editor,
                // not deployed in the physical Level or its career
                // receipt. Do not fabricate a zero-ship battle result.
                if squad.members.is_empty() { continue; }
                let Some(saved_squad_id) = squad.saved_squad_id else { continue };
                if !seen_saved_squads.insert(saved_squad_id) {
                    return Err(invalid("duplicate persistent SavedSquad ID").into());
                }
                let mut fleet_ship_ids = Vec::with_capacity(squad.members.len());
                for &id in &squad.members {
                    let ship = persistent_ships.get(&id).ok_or_else(||
                        invalid("saved squad has a missing authored member"))?;
                    let fleet = source.fleet.get(id).ok_or_else(||
                        invalid("saved squad has no FleetShip metadata"))?;
                    if ship.side != squad.side {
                        return Err(invalid("saved squad contains a ship from another faction").into());
                    }
                    // Source physical squads can include free carrier
                    // complements. Their actual damage and movement still
                    // belong to CombatWorld, while career receipts count
                    // only persistent fleet members (including parent-
                    // attributed carrier damage).
                    if !fleet.has_persistent_fleet_value { continue; }
                    let fleet_id = ship.fleet_ship_id.ok_or_else(||
                        invalid("saved squad member has no persistent FleetShip identity"))?;
                    if !saved_members.insert(fleet_id) {
                        return Err(invalid("saved squad reuses a persistent FleetShip").into());
                    }
                    fleet_ship_ids.push(fleet_id);
                }
                if fleet_ship_ids.is_empty() { continue; }
                saved_squad_sources.push(CampaignSquadSource {
                    saved_squad_id, side: squad.side, fleet_ship_ids,
                    deferred: deferred_squads.contains(&squad.item_id),
                });
            }
        }
        if let Some(mission) = mission {
            source.fleet.enable_campaign_score(mission.player_side);
            if mission.record_fleet_stats {
                source.fleet.enable_career_tracking();
            }
        } else if play || view ||
            env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some()
        {
            // Native free-play can put the local player on EITHER source
            // faction. The captured targeting owner, when present, wins
            // over the older human-side default. Remote hot-seat commands
            // do not rewrite the original single-player score owner.
            let score_side = source.targeting_context
                .filter(|context| context.has_player && matches!(context.user_side, 1 | 2))
                .map(|context| context.user_side)
                .unwrap_or(source.gameplay_sides()[1]);
            if source.source_squads.iter().any(|squad|
                squad.side == score_side &&
                squad.player_permissions.user_controlled
            ) {
                source.fleet.enable_campaign_score(score_side);
            }
        }
        if freeplay_career.is_some() {
            source.fleet.enable_career_tracking();
        }
        // A dual-controller native Level can present the other real
        // commander's match score without turning the AI side of ordinary
        // single-player games into a fictitious second player.
        if (play || view || env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some()) {
            if let Some((owner, _)) = source.fleet.campaign_score_snapshot() {
                if source.source_squads.iter().any(|squad|
                    squad.side == 3 - owner &&
                    squad.player_permissions.user_controlled
                ) {
                    source.fleet.enable_opponent_match_score();
                }
            }
        }
        #[cfg(feature = "client")]
        if let NativeRoundArchive::SavedFreeplay { unlocked_factions } = round_archive {
            if authored_freeplay_side(&source)
                .is_some_and(|side| !freeplay_faction_unlocked(unlocked_factions, side))
            {
                return Err(invalid("this FreePlay battle's commander faction is still locked").into());
            }
        }
        source_levels.push(source);
        source_sides.push(sides);
    }
    let unique_source_documents = source_documents.len();
    let unique_source_templates = source_templates.len();
    // A retained reference per source Level is enough for all episode
    // resets. Release temporary JSON documents and the lookup table before
    // training so large jobs do not keep redundant source bytes alive.
    drop(source_documents);
    drop(source_templates);
    if config.next_squad_item_id <= highest_authored_squad_item_id {
        return Err(invalid(
            "next_squad_item_id must be the real next Stage pool identity, above all source squads",
        ).into());
    }
    // Career-created squads are materialized after loading the immutable
    // authored Stage. Advance past their deterministic setup identities
    // rather than rejecting a valid campaign with a newly created squad.
    let next_squad_item_id = config.next_squad_item_id.max(
        highest_squad_item_id.checked_add(1)
            .filter(|&id| id < i64::MAX)
            .ok_or_else(|| invalid("Stage squad identities exhausted during setup"))?,
    ).max(source_levels.iter().filter_map(|source|
        source.source_pool_item_count
    ).max().unwrap_or(1));

    // Every world shares the one source Stage pool identity stream, even
    // when an opted-in physics worker admits a newly spawned child squad.
    let next_id = Arc::new(AtomicI64::new(next_squad_item_id));
    // Multiple independently driven arena instances may intentionally use
    // the same exported Level template, whose original Stage pool IDs are
    // duplicates. Keep the first source lifetime and allocate fresh IDs
    // for subsequent copies so session ownership remains unambiguous.
    let mut seen_squad_ids = HashSet::new();
    let mut remapped_squads_by_level = Vec::with_capacity(source_levels.len());
    for source in &mut source_levels {
        let mut remapped = HashMap::new();
        for squad in &mut source.source_squads {
            if !seen_squad_ids.insert(squad.item_id) {
                let item_id = take_stage_item_id(&next_id)
                    .ok_or_else(|| invalid("Stage squad identities exhausted"))?;
                remapped.insert(squad.item_id, item_id);
                squad.item_id = item_id;
                seen_squad_ids.insert(item_id);
            }
        }
        // Native-authored waves and mission orders refer to the same
        // source squad identities as imported run-config commands.
        // Both must follow the newly allocated Stage lifetime before
        // the initial physical World is assembled.
        source.remap_native_mission_squad_ids(&remapped);
        remapped_squads_by_level.push(remapped);
    }
    let source_fixed_dt_by_level: Vec<f32> =
        source_levels.iter().map(|source| source.fixed_dt_seconds).collect();
    // The remote headless host advances the *same* authored fixed step at
    // game time, rather than consuming the whole training rollout instantly.
    let remote_original_game_speed = source_levels[0].time_scale;
    let authored_remote_fixed_dt = std::time::Duration::try_from_secs_f32(
        source_levels[0].fixed_dt_seconds,
    ).map_err(|_| invalid("original multiplayer fixed tick is not a valid duration"))?;
    let remote_speed_intervals = [
        authored_remote_fixed_dt,
        authored_remote_fixed_dt.mul_f64(2.0 / 3.0),
        authored_remote_fixed_dt / 2,
    ];
    let remote_step_interval = if env::var_os("BEES_NATIVE_REMOTE_LISTEN").is_some() {
        Some(std::time::Duration::try_from_secs_f32(
            source_levels[0].fixed_dt_seconds / source_levels[0].time_scale,
        ).map_err(|_| invalid("remote Level time scale is not a valid wall-clock duration"))?)
    } else { None };
    #[cfg(feature = "client")]
    // Unity's Stage.TimeScale changes how often fixed ticks execute,
    // not the physics dt passed to the common CombatWorld. Headless
    // training and replayed world state remain authored fixed-tick work.
    #[cfg(feature = "client")]
    let client_step_interval_by_level: Vec<std::time::Duration> =
        source_levels.iter().map(|source|
            std::time::Duration::try_from_secs_f32(
                source.fixed_dt_seconds / source.time_scale,
            ).map_err(|_| invalid("source Stage time scale cannot be represented by the host clock"))
        ).collect::<io::Result<_>>()?;
    let client_bounds: Vec<_> = source_levels.iter().map(|scene| scene.bounds).collect();
    let remote_music_location = source_levels[0].music_location;
    let remote_map_background = source_levels[0].map_background;
    let remote_camera_zoom = source_levels[0].camera_zoom;
    let remote_camera_motion = source_levels[0].camera_motion;
    let authored_camera_motion_levels = source_levels.iter()
        .filter(|scene| scene.camera_motion.is_some()).count();
    let remote_edge_scrolling = source_levels[0].camera_edge_scrolling;
    let fleet_careers = mission.and_then(|owner| {
        let history = owner.fleet_inspection?.clone();
        let source = &source_levels[0];
        let identities = source.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.side == owner.player_side &&
                source.fleet.get(ship.entity_id).is_some_and(|entry| entry.has_persistent_fleet_value) =>
                ship.fleet_ship_id.filter(|id| *id > 0)
                    .map(|id| (ship.entity_id, id)),
            _ => None,
        }).collect();
        Some(NativeFleetStandings::new(owner.player_side, history, identities))
    }).or_else(|| freeplay_career.map(|(tracking, history)| {
        let source = &source_levels[0];
        let physical: HashMap<_, _> = source.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.side == tracking.side &&
                source.fleet.get(ship.entity_id).is_some_and(|entry| entry.has_persistent_fleet_value) =>
                Some((ship.entity_id, ship.ship_type)),
            _ => None,
        }).collect();
        let identities = tracking.ships.iter().filter(|ship|
            physical.get(&ship.battle_id) == Some(&ship.ship_type)
        ).map(|ship| (ship.battle_id, ship.source_id)).collect();
        NativeFleetStandings::new(tracking.side, history, identities)
    }));
    #[cfg(feature = "client")]
    let client_zoom_limits: Vec<_> =
        source_levels.iter().map(|scene| scene.camera_zoom).collect();
    #[cfg(feature = "client")]
    let freeplay_save_allowed = mission.is_none() && replay_inputs.is_none() &&
        remote_step_interval.is_none() && native_library_save_root(output).is_some();
    #[cfg(feature = "client")]
    let freeplay_save_supply = if view && freeplay_save_allowed &&
        can_archive_named_freeplay_level(&config) && !fish_tank
    {
        let source = &source_levels[0];
        let player_side = source.targeting_context.as_ref()
            .filter(|context| context.has_player)
            .map_or(source.gameplay_sides()[1], |context| context.user_side);
        let player_controls_side = source.source_squads.iter().any(|squad|
            squad.side == player_side && !squad.members.is_empty() &&
                squad.player_permissions.user_controlled);
        let level = &config.levels[0];
        let authored_side = authored_freeplay_side(&source_scene_templates[0])
            .or_else(|| level.freeplay_deployment.as_ref().map(|plan| plan.side))
            .unwrap_or(player_side);
        let player_supply = starting_fleet_supply(source, player_side)?;
        let mut minimum = player_supply.max(starting_fleet_supply(source, authored_side)?);
        if let Some(plan) = &level.freeplay_opponent_deployment {
            minimum = minimum.max(starting_fleet_supply(source, plan.side)?);
        }
        if player_controls_side && player_supply > 0 && minimum <= i32::MAX as u64 {
            let max_tsv = level.supply_capacity.map_or(minimum, |capacity|
                capacity.max_tsv.max(minimum).min(i32::MAX as u64));
            Some((SourceSupplyCapacity {
                player_side: authored_side, max_tsv, basis: SupplyCapacityBasis::StartingFleet,
            }, minimum))
        } else { None }
    } else { None };
    // Open the optional window before starting the model or creating durable
    // run outputs. A window setup failure leaves no live episode to abandon.
    #[cfg(feature = "client")]
    let mut client = if view {
        let profile_root = match round_archive {
            NativeRoundArchive::Practice(profile) => profile.to_owned(),
            _ => output.and_then(career_saves::battle_profile_root)
                .map(Path::to_owned).unwrap_or_else(|| default_native_user_save_root(root)),
        };
        let mut client = bees_host::client::NativeClient::new_for_profile(
            client_bounds[0], Some(&profile_root),
        )?;
        client.set_source_game_speeds(source_levels.iter().map(|source| source.time_scale).collect());
        client.set_squad_action_box_enabled(config.levels.first()
            .and_then(|level| level.has_squad_action_box).unwrap_or(true));
        client.set_squad_practice(practice);
        client.set_fish_tank_history(fish_tank_history);
        client.set_audio_preferences(profile_root.join("audio-settings.json"));
        // Hot-seat is restricted to a single offline source Level whose
        // BOTH factions actually own selectable, input-enabled squads.
        // This is never enabled for a policy opponent, campaign replay or
        // authenticated multiplayer host. F9 changes only the player's
        // temporary viewer/command side, not CombatWorld or source AI.
        if replay_inputs.is_none() && remote_step_interval.is_none() &&
            source_levels.len() == 1 &&
            source_sides[0].iter().all(|&side| (1..=2).contains(&side)) &&
            source_sides[0].iter().all(|&side|
                source_levels[0].source_squads.iter().any(|squad|
                    squad.side == side && !squad.members.is_empty() &&
                    squad.player_permissions.user_controlled &&
                    squad.player_permissions.can_accept_input))
        {
            let sides = source_sides[0];
            let initial = source_levels[0].targeting_context.as_ref()
                .map_or(sides[1], |context| context.user_side);
            client.enable_hotseat(sides, initial);
        }
        // Unity GameMenus shows the Fog toggle only in FreePlay and
        // FishTank, not campaign or Challenge. Never let a recorded
        // battle disable the live source's authorized visibility.
        client.set_freeplay_fog_allowed(
            !practice && mission.is_none() && replay_inputs.is_none(),
        );
        // FreePlay restart must not roll back durable Campaign/Challenge
        // rewards or the other commander's shared multiplayer clock.
        client.set_freeplay_restart_allowed(
            !practice && mission.is_none() && replay_inputs.is_none() && remote_step_interval.is_none() &&
            can_start_fresh_native_round(&config),
        );
        client.set_freeplay_save_options(freeplay_save_allowed,
            &source_levels[0].level_name,
            freeplay_save_supply.map(|(cap, used)| (cap.max_tsv, used)),
        );
        let local_freeplay = mission.is_none() && replay_inputs.is_none() &&
            remote_step_interval.is_none();
        let fleet_builder = local_freeplay && can_choose_new_native_fleet(output);
        let saved_map = local_freeplay && !fish_tank &&
            matches!(round_archive, NativeRoundArchive::SavedFreeplay { .. }) &&
            config.host_recovery_checkpoint.is_some() &&
            can_archive_named_freeplay_level(&config) &&
            source_levels[0].source_squads.iter().any(|squad|
                squad.player_permissions.user_controlled && !squad.members.is_empty());
        let saved_editor = saved_map &&
            allows_freeplay_deployment(&config.levels[0], &source_levels[0]);
        let saved_switch = saved_map && config.episodes_per_world == 1 &&
            matches!(round_archive, NativeRoundArchive::SavedFreeplay { unlocked_factions: [true, true] }) &&
            allows_freeplay_faction_switch(&config.levels[0], &source_levels[0]);
        client.set_choose_new_squads_allowed(fleet_builder || saved_editor, fleet_builder || saved_switch);
        client.set_source_zoom_limits(client_zoom_limits);
        client.set_source_camera_motion(source_levels.iter().map(|scene| scene.camera_motion).collect());
        client.set_music_locations(
            source_levels.iter().map(|source| source.music_location).collect(),
        );
        client.set_game_audio_enabled(
            source_levels.iter().map(|source| source.activate_audio).collect(),
        );
        client.set_map_backgrounds(
            source_levels.iter().map(|source| source.map_background).collect(),
        );
        // Each Level can author its own default. F6 is still a user override.
        client.set_source_edge_scrolling(
            source_levels.iter().map(|source| source.camera_edge_scrolling).collect(),
        );
        // Unity StageTitania2HumanFleetAtCenter assigns this precise
        // Stage.DefaultCameraPosition before the Beenoculars briefing.
        // Keep this in the mission host; the reusable client only knows
        // about an optional authored camera focus, never campaign rules.
        if config.levels.len() == 1 &&
            source_levels[0].camera_motion.and_then(|motion| motion.initial_center).is_none() &&
            matches!(config.levels[0].campaign_dialogue,
                Some(bees_gameplay::campaign_dialogue::CampaignDialogueSpec::TitaniaBeenoculars { .. }))
        {
            client.focus_camera(bees_gameplay::campaign_dialogue::TITANIA_II_CENTER);
        }
        if replay_inputs.is_some() { client.set_playback(); }
        Some(client)
    } else { None };
    let mut environment_randoms = config.levels.iter().enumerate()
        .map(|(index, level)| rl_environment_random(level.episode_seed(0), index))
        .collect::<io::Result<Vec<_>>>()?;
    let mut launches = Vec::with_capacity(source_levels.len());
    for (index, (source, level)) in source_levels.into_iter()
        .zip(&config.levels).enumerate()
    {
        let environment_seed = environment_randoms[index].next(i32::MAX as u32) as i32;
        let mut setup = make_setup(
            &config, level, &assets, period,
            Arc::clone(&next_id), level.episode_seed(0), 0, environment_seed,
            source_sides[index], &remapped_squads_by_level[index],
        )?;
        if let Some(mission) = mission {
            if let Some(known) = mission.codex_known {
                let mut classes = [false; bees_sim::ship_assets::SHIP_TYPE_COUNT];
                for &kind in known { classes[usize::from(kind)] = true; }
                setup.campaign_codex = Some((mission.player_side, classes));
            }
        }
        launches.push((source, setup));
    }

    // Interactive play includes windowed, headless LAN, and replayed
    // player-controlled Levels. Record and verify the SAME gameplay
    // identity regardless of which presentation transport carries inputs;
    // otherwise a valid remote-player trace cannot be replayed offline.
    let gameplay_digest = gameplay_config_sha256(
        &config, &assets,
        play || view || remote_step_interval.is_some() || replay_inputs.is_some(),
        mission.and_then(|owner| owner.deployed_squads),
    );
    let config_digest = format!("{:x}", Sha256::digest(&config_bytes));
    #[cfg(feature = "client")]
    let freeplay_save_source = LoadedFreeplaySource {
        path: config_path,
        config_sha256: &config_digest,
        scene_sha256: &source_digests,
        stage_sha256: assets.source_assets_sha256(),
        supply: freeplay_save_supply,
    };
    let trace_levels = config.levels.iter().zip(source_digests.iter()).map(|(level, digest)|
        NativeTraceLevel {
            world_id: level.world_id,
            level_id: level.level_id,
            scene_sha256: digest.clone(),
            seed: level.seed,
            episode_seeds: level.episode_seeds.clone(),
        }
    ).collect::<Vec<_>>();
    let mut playback = replay_inputs.map(|path|
        NativePlayerTrace::read(path, &config_digest, &gameplay_digest, &trace_levels,
            model_source.as_ref().map(|(_, _, _, digest)| digest.as_str()),
            config.hivemind.is_some())
    ).transpose()?;
    if playback.as_ref().is_some_and(|trace| trace.end_round > config.max_rounds) {
        return Err(invalid("player trace exceeds the configured round budget").into());
    }
    // Background path completion timing depends on operating-system
    // scheduling. Never claim a deterministic replayable player-input
    // trace for a run where asynchronous navigation can change route
    // installation ticks. Recorded gameplay can now checkpoint its synced
    // transcript together with its World rather than losing recording.
    let recording_allowed = (play || remote_step_interval.is_some()) &&
        replay_inputs.is_none() && navigation_workers.is_none() &&
        config.model_updates.is_empty();
    // Offline replay reads the exact original run bytes for its identity,
    // but cannot checkpoint an action playback file as if it were a live
    // resident policy. Playback always creates a distinct output World.
    if replay_inputs.is_some() {
        config.host_recovery_checkpoint = None;
    }
    if let Some(directory) = output {
        if directory.exists() || directory.is_symlink() {
            // Only the same original World/Level/journal transaction can
            // resume a prior gameplay output directory. New unrelated
            // sessions retain the create-only saved battle contract.
            if config.host_recovery_checkpoint.is_none() ||
                directory.is_symlink() || !directory.is_dir() ||
                !directory.join("native-host-checkpoint.json").is_file()
            {
                return Err(invalid(
                    "an existing native output directory requires its original durable host recovery checkpoint",
                ).into());
            }
        } else {
            fs::create_dir(directory)?;
        }
    }
    let host_checkpoint_file = config.host_recovery_checkpoint.as_ref().map(|path| {
        let path = output.map_or_else(
            || resolve(root, path), |dir| dir.join("native-host-checkpoint.json"),
        );
        if path == checkpoint || path == notifications ||
            policy_capture.as_ref().is_some_and(|capture| capture == &path) ||
            summary.as_ref().is_some_and(|summary| summary == &path)
        {
            return Err(bees_host::checkpoint_file::CheckpointFileError::InvalidPath);
        }
        NativeHostCheckpointFile::open(path)
    }).transpose().map_err(|error| contextual("native host checkpoint lease", error))?;
    let saved_host_checkpoint = host_checkpoint_file.as_ref()
        .map(|file| file.load()).transpose()
        .map_err(|error| contextual("native host checkpoint load", error))?
        .flatten();
    let recovered_existing_host = saved_host_checkpoint.is_some();
    let resume_cursor: Option<NativeBattleRecoveryCursor> =
        saved_host_checkpoint.as_ref().map(|snapshot|
            serde_json::from_value(snapshot.launcher().clone())
        ).transpose().map_err(|error| contextual("native launcher recovery cursor", error))?;
    if let Some(cursor) = &resume_cursor {
        if cursor.schema_version != 1 || cursor.run_id != config.run_id ||
            cursor.config_sha256 != config_digest ||
            cursor.gameplay_sha256 != gameplay_digest ||
            cursor.source_sha256 != source_digests ||
            cursor.rounds > config.max_rounds ||
            !cursor.elapsed_wall_seconds.is_finite() || cursor.elapsed_wall_seconds < 0.0 ||
            !cursor.elapsed_startup_seconds.is_finite() || cursor.elapsed_startup_seconds < 0.0 ||
            !cursor.elapsed_execution_seconds.is_finite() || cursor.elapsed_execution_seconds < 0.0 ||
            cursor.elapsed_startup_seconds + cursor.elapsed_execution_seconds >
                cursor.elapsed_wall_seconds + 0.001 ||
            cursor.next_model_update > config.model_updates.len() ||
            cursor.segment_generation != cursor.next_model_update as u64 ||
            cursor.segment_start_round > cursor.rounds ||
            cursor.completed_episodes.len() != config.levels.len() ||
            cursor.counted_revisions.len() != config.levels.len() ||
            cursor.completed_episodes.iter().any(|&count| count > config.episodes_per_world) ||
            cursor.next_squad_item_id < next_id.load(Ordering::Relaxed) ||
            cursor.network_schedule.is_some() != config.hivemind.is_some() ||
            cursor.network_game_id.is_some() != config.hivemind.is_some() ||
            cursor.remote_play.is_some() != remote_step_interval.is_some() ||
            cursor.recording.as_ref().is_some_and(|recording|
                !recording_allowed ||
                recording.policy_actions.is_some() != model_source.is_some() ||
                recording.last_physical_checkpoint_round
                    .is_some_and(|round| round > cursor.rounds) ||
                [recording.trace_checkpoint_sync_wall_seconds,
                 recording.trace_input_sync_wall_seconds,
                 recording.network_sync_wall_seconds].iter().any(|seconds|
                    !seconds.is_finite() || *seconds < 0.0)) ||
            config.hivemind.as_ref().is_some_and(|net|
                net.reconnect_game_id.is_some() &&
                net.reconnect_game_id != cursor.network_game_id)
        {
            return Err(invalid("native launcher cursor does not match the authored run or recoverable network ownership").into());
        }
    }

    // Historical host checkpoints predating a durable transcript recover
    // the original World without fabricating the lost beginning of a replay.
    let trace_output = output.filter(|_|
        recording_allowed && resume_cursor.as_ref().is_none_or(|cursor|
            cursor.recording.is_some()));
    let mut policy_prefix_hasher: Option<NativeRecordedPrefixHasher> = None;
    let mut model = RolloutModel::default();
    if let (Some(path), Some(trace), Some((_, _, _, manifest_digest))) =
        (replay_inputs, playback.as_ref(), model_source.as_ref())
    {
        let actions = PolicyActionPlayback::open(&path.with_file_name("policy-actions.bin"),
            trace.policy_actions_sha256.as_deref().expect("validated policy trace digest"))?;
        model.playback = Some((actions, manifest_digest.clone()));
    }
    // An offline recording restores only the initial connection allocator
    // snapshot, never the original live account's current checkpoint.
    // Every later request hash is then reallocated by the existing owner.
    if let Some(expected) = playback.as_ref()
        .and_then(|trace| trace.hivemind_start_checkpoint_sha256.as_ref())
    {
        let source = replay_inputs.expect("recorded HiveMind playback input")
            .with_file_name("hivemind-start-checkpoint.json");
        let bytes = fs::read(&source)?;
        if format!("{:x}", Sha256::digest(&bytes)) != *expected {
            return Err(invalid("recorded HiveMind starting checkpoint changed").into());
        }
        let mut file = fs::OpenOptions::new().write(true).create_new(true)
            .open(&checkpoint)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    // Reconnecting to an existing server Game must also resume the original
    // hash allocator and pending StoreCommands ledger. A journal-free
    // reconnect is still recovery: creating a fresh checkpoint would lose
    // unresolved command credits while claiming the old Game identity.
    let restoring_connection =
        saved_host_checkpoint.is_some() ||
        !config.recover_notifications.is_empty() ||
        !config.recover_outcome_journals.is_empty() ||
        config.hivemind.as_ref().is_some_and(|network|
            network.reconnect_game_id.is_some());
    if saved_host_checkpoint.is_some() &&
        (!config.recover_notifications.is_empty() ||
         !config.recover_outcome_journals.is_empty())
    {
        return Err(invalid("native World continuation cannot also import independent outcome journals").into());
    }
    let mut connection = if restoring_connection {
        DurableHiveMindConnection::open_existing(&checkpoint)
    } else {
        DurableHiveMindConnection::open(&checkpoint)
    }.map_err(|error| contextual("HiveMind checkpoint", error))?;
    // Validate the independently durable network ledger BEFORE opening
    // either diagnostic stream. Only then may the sink discard frames
    // recorded after this committed World/Level checkpoint.
    if let Some(saved) = &saved_host_checkpoint {
        let setup_only_reconciled = saved.validate_connection_for_recovery(&connection)
            .map_err(|error| contextual("native connection checkpoint boundary", error))?;
        if setup_only_reconciled {
            let (_, _, setup_attempts, run_identity, game_id) =
                connection.connection().setup_checkpoint_position();
            println!("{}", json!({
                "kind": "native_hivemind_setup_checkpoint_reconciled",
                "run_id": config.run_id,
                "setup_attempts_total": setup_attempts,
                "original_setup_run_identity": run_identity,
                "server_game_id": game_id,
            }));
        }
    }
    for previous in &config.recover_notifications {
        let path = resolve(root, previous);
        if path == notifications || path == checkpoint {
            return Err(invalid("recovery journals must be distinct from new outputs").into());
        }
        let recovered = recover_command_outcomes(&path, &mut connection)
            .map_err(|error| contextual("outcome journal recovery", error))?;
        println!("{}", json!({ "kind": "outcome_journal_recovered", "journal": path,
            "recovery": recovered }));
    }

    for previous in &config.recover_outcome_journals {
        let path = resolve(root, &previous.path);
        if path == notifications || path == checkpoint {
            return Err(invalid("recovery journals must be distinct from new outputs").into());
        }
        let recovered = bees_host::journal_recovery::replay_command_outcomes(&path, &previous.run_id,
            |recorded| connection.queue_journal_outcomes(recorded).map(|request| request.is_some()))
            .map_err(|error| contextual("schema1 outcome journal recovery", error))?;
        println!("{}", json!({"kind":"outcome_journal_recovered","journal":path,
            "newly_checkpointed":recovered.newly_checkpointed,"already_checkpointed":recovered.already_checkpointed}));
    }

    if policy_capture.is_some() && model_source.is_none() {
        return Err(invalid("policy capture requires a resident model worker").into());
    }
    if let Some((python, worker, manifest, expected_sha)) = model_source.filter(|_| replay_inputs.is_none()) {
        let active_manifest = resume_cursor.as_ref()
            .and_then(|cursor| cursor.next_model_update.checked_sub(1))
            .map(|index| resolve(root, &config.model_updates[index].manifest))
            .unwrap_or(manifest);
        let active_sha256 = if resume_cursor.as_ref().is_some_and(|cursor|
            cursor.next_model_update > 0)
        {
            let bytes = fs::read(&active_manifest)?;
            let data: Value = serde_json::from_slice(&bytes)?;
            let mut active_slots = HashSet::new();
            for item in data.get("models").and_then(Value::as_array)
                .ok_or_else(|| invalid("restored policy manifest has no models array"))?
            {
                let slot = item.get("slot").and_then(Value::as_u64)
                    .and_then(|slot| u32::try_from(slot).ok())
                    .ok_or_else(|| invalid("restored policy model slot is not uint32"))?;
                if !active_slots.insert(slot) {
                    return Err(invalid("restored policy manifest repeats a model slot").into());
                }
            }
            if active_slots != declared {
                return Err(invalid("restored policy manifest changed the originally authorized model slots").into());
            }
            format!("{:x}", Sha256::digest(bytes))
        } else { expected_sha };
        let mut resident = ResidentPolicyProcess::python_worker(
            python, worker, &active_manifest, policy_capture.is_some(),
        ).map_err(|error| contextual("model worker startup", error))?;
        if resident.model_manifest_sha256() != active_sha256 ||
            resume_cursor.as_ref().is_some_and(|cursor|
                cursor.segment_manifest_sha256.as_ref() != Some(&active_sha256))
        {
            return Err(invalid(
                "model manifest changed between route preflight and authenticated worker startup",
            ).into());
        }
        if let Some(cursor) = &resume_cursor {
            resident.bind_recovered_generation(cursor.segment_generation)
                .map_err(|error| contextual("recovered model generation", error))?;
        }
        model.resident = Some(resident);
        if let Some(directory) = trace_output {
            let path = directory.join("policy-actions.bin");
            if let Some(saved) = resume_cursor.as_ref()
                .and_then(|cursor| cursor.recording.as_ref())
            {
                let prefix = saved.policy_actions.as_ref().ok_or_else(||
                    invalid("recovered policy game lacks its committed action stream"))?;
                let (file, hasher) = NativeRecordedPrefixHasher::recover(&path, prefix)?;
                policy_prefix_hasher = Some(hasher);
                model.recorder = Some(PolicyActionRecorder::resume(file));
            } else {
                model.recorder = Some(PolicyActionRecorder::create(&path)?);
                policy_prefix_hasher = Some(NativeRecordedPrefixHasher::new());
            }
        }
    }
    let mut sink = if let Some(snapshot) = &saved_host_checkpoint {
        DurableDiagnosticNotifications::open_existing(
            &notifications, &config.run_id, snapshot.notifications(),
            policy_capture.as_deref(),
        )?
    } else {
        DurableDiagnosticNotifications::create_new(&notifications, config.run_id.clone())?
    };
    if let Some(path) = policy_capture.as_ref().filter(|_|
        saved_host_checkpoint.is_none())
    {
        sink.capture_policy_to(path)?;
    }
    let mut host = assets.build_imported_policy_runtime(
        launches, model, connection, sink,
    ).map_err(|error| contextual("native Level construction", error))?;
    host.set_fleet_careers(fleet_careers);
    if let Some(workers) = navigation_workers {
        for index in 0..config.levels.len() {
            host.edit_level(index, |state, _| {
                state.metadata.enable_navigation_workers(workers)
            }).map_err(|error| contextual("navigation Level setup", error))?
              .map_err(|error| contextual("navigation worker startup", error))?;
        }
    }
    if let Some(snapshot) = saved_host_checkpoint {
        host.restore_recovery_checkpoint(snapshot)
            .map_err(|error| contextual("native World/Level/journal recovery", error))?;
        // The initial setup consumed layout seed zero. A restored World's
        // episode revision is the number of later layouts already installed,
        // including resets that completed after the last counted boundary.
        for (index, random) in environment_randoms.iter_mut().enumerate() {
            let revision = host.simulation().world(index)
                .ok_or_else(|| invalid("recovered Level disappeared"))?
                .episode_revision();
            for _ in 0..revision {
                random.next(i32::MAX as u32);
            }
        }
    } else {
        for (index, level) in config.levels.iter().enumerate() {
            bind_evaluation_episode(
                &mut host, index, level, level.episode_seed(0), &source_digests[index],
                &gameplay_digest, 0, config.decision_period,
            )?;
        }
    }
    host.set_timing_sample_period(timing);
    let recorded_inputs = trace_output.map(|directory| directory.join("player-inputs.jsonl"));
    let hivemind_start_checkpoint_sha256 = if recorded_inputs.is_some() &&
        config.hivemind.is_some() && resume_cursor.is_none()
    {
        let bytes = fs::read(&checkpoint)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let source = output.expect("recorded native battle output")
            .join("hivemind-start-checkpoint.json");
        let mut file = fs::OpenOptions::new().write(true).create_new(true)
            .open(source)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Some(digest)
    } else { None };
    let mut trace_prefix_hasher: Option<NativeRecordedPrefixHasher> = None;
    let mut input_trace = if let Some(path) = &recorded_inputs {
        if let Some(saved) = resume_cursor.as_ref()
            .and_then(|cursor| cursor.recording.as_ref())
        {
            let (file, hasher) =
                NativeRecordedPrefixHasher::recover(path, &saved.input_trace)?;
            trace_prefix_hasher = Some(hasher);
            Some(file)
        } else {
            let mut trace = fs::OpenOptions::new().write(true).create_new(true)
                .open(path)?;
            writeln!(trace, "{}", json!({
                "kind": "player_input_trace",
                "schema_version": 6,
                "hivemind_start_checkpoint_sha256": hivemind_start_checkpoint_sha256,
                "source_timer_rendered": view && network.as_ref()
                    .is_some_and(|network| network.issue_source_commands),
                "run_id": config.run_id,
                "run_config_sha256": config_digest,
                "gameplay_config_sha256": gameplay_digest,
                "policy_manifest_sha256": host.model_mut().model_manifest_sha256(),
                "levels": trace_levels,
            }))?;
            trace_prefix_hasher = Some(NativeRecordedPrefixHasher::new());
            Some(trace)
        }
    } else { None };
    let mut replay_network = config.hivemind.as_ref()
        .filter(|_| playback.is_some())
        .map(|settings| RecordedNetwork::start(
            settings, &config.levels, &source_fixed_dt_by_level, &mut host,
            playback.as_ref().is_some_and(|trace| trace.source_timer_rendered),
        )).transpose()?;
    let mut network = config.hivemind.as_ref()
        .filter(|_| playback.is_none())
        .map(|settings| RunNetwork::start(
            settings, &config.levels, &source_fixed_dt_by_level, host.connection_mut(),
            resume_cursor.as_ref().and_then(|cursor| cursor.network_game_id),
            &format!("{}:{}", config.run_id, config_digest),
        )).transpose()?;
    if let Some(cursor) = &resume_cursor {
        match (network.as_mut(), cursor.network_schedule.as_ref()) {
            (Some(network), Some(saved)) => network.scheduler
                .restore_recovery_checkpoint(saved.clone())?,
            (None, None) => {},
            _ => return Err(invalid("source HiveMind timer ownership differs from recovered native run").into()),
        }
        if let (Some(network), Some(saved)) = (network.as_mut(), cursor.recording.as_ref()) {
            network.recorded_network_events = saved.network_events;
            network.recorded_network_syncs = saved.network_syncs;
            network.recorded_network_sync_wall_seconds =
                saved.network_sync_wall_seconds;
        }
    }
    if remote_step_interval.is_some() && (config.levels.len() != 1 || playback.is_some()) {
        return Err(invalid("remote co-op requires one live Level, not multi-world rollout or replay").into());
    }
    let local_player_side = host.render_world(0)
        .and_then(|view| view.player_authority.player_viewer_side()).unwrap_or(0);
    // A dedicated authoritative host may have no local window/player side.
    // Explicit per-side tokens already select the authenticated remote
    // players, with each source squad verified below. Only the legacy
    // single-token cooperative mode needs an authored local player side.
    if remote_step_interval.is_some() && !(1..=2).contains(&local_player_side) &&
        env::var_os("BEES_NATIVE_REMOTE_SIDE_TOKENS").is_none() &&
        env::var_os("BEES_NATIVE_REMOTE_SIDE_TOKENS_FILE").is_none()
    {
        return Err(invalid(
            "remote play requires an authored local player side or explicit dedicated host side-token credentials",
        ).into());
    }
    let mut remote = bees_host::remote_play::NativeRemotePlay::from_environment(
        local_player_side, !view,
    )?;
    if let Some(server) = remote.as_mut() {
        server.set_source_game_speed(remote_original_game_speed)?;
    }
    // Dedicated hosted campaigns have no local window to advance the
    // opening story. Their authenticated campaign owner must be able to
    // receive the briefing before the first physical tick is released.
    if !view {
        if let (Some(server), Some(view)) = (remote.as_ref(),host.render_world(0)) {
            if let (Some(owner),Some((_,cue))) =
                (view.campaign_dialogue_side,view.campaign_dialogue)
            {
                if view.tick==0 && view.terminal_result.is_none() &&
                    cue.is_briefing() &&
                    !server.configured_sides().any(|side|side==owner) {
                    return Err(invalid(
                        "hosted campaign briefing requires an authenticated token for its authored player side",
                    ).into());
                }
            }
        }
    }
    if let Some(server) = &mut remote {
        let world = host.render_world(0)
            .ok_or_else(|| invalid("remote player Level disappeared"))?;
        // The source Level, not LAN credentials, owns command authority.
        // A real AI-vs-AI session has no player-controlled squads; it must
        // admit view-only tokens without waiting for nonexistent commanders.
        // A partially player-controlled battle still requires every
        // configured commander side to be authored in the original World.
        let playable = [1_i32, 2].map(|side|
            world.roster.active_lifetimes().any(|owner|
                world.roster.get(owner).is_some_and(|squad| squad.side == side) &&
                world.player_authority.player_permissions(owner)
                    .is_some_and(|permission|
                        permission.user_controlled && permission.can_accept_input)
            )
        );
        if !playable[0] && !playable[1] {
            server.require_spectator_only()?;
            server.configure_spectator_series(
                config.episodes_per_world, source_sides[0], fish_tank_history,
            )?;
        } else {
            // A human-commandeered LAN battle retains its original
            // one-episode authority and deterministic input trace.
            // Only an authored AI-only World may recycle the live Level
            // into a view-only Fish Tank series.
            if config.episodes_per_world != 1 {
                return Err(invalid(
                    "multiple hosted episodes require two AI-controlled factions and independent spectator credentials",
                ).into());
            }
            for side in server.configured_sides() {
                if !playable[(side - 1) as usize] {
                    return Err(invalid(format!(
                        "remote player side {side} has no authored user-controlled squad in the live Level",
                    )).into());
                }
            }
        }
    }
    if let Some(server) = &mut remote {
        // The restored sink is authoritative for cumulative Fish Tank
        // results. Reconstruct the view from committed EpisodeFinal events
        // rather than starting a second in-memory score at zero.
        server.refresh_spectator_series_results(host.sink_mut().measurements())?;
    }
    if let Some(cursor) = &resume_cursor {
        match (remote.as_mut(), cursor.remote_play.as_ref()) {
            (Some(server), Some(saved)) => {
                let world = host.simulation().world(0)
                    .ok_or_else(|| invalid("recovered native multiplayer Level disappeared"))?;
                server.restore_recovery_checkpoint(
                    saved.clone(), world.id, world.episode_revision(),
                ).map_err(|error| contextual("native multiplayer session recovery", error))?;
            }
            (None, None) => {}
            _ => return Err(invalid(
                "recovered multiplayer side transport does not match the original host",
            ).into()),
        }
    }
    if let (Some(server), Some(directory)) = (&mut remote, output) {
        // Persisted receipts are indexed once per hosted session, never
        // while applying remote player inputs or stepping the CombatWorld.
        // A resumed original World keeps its checkpointed session identity;
        // a later game may deliver the prior terminal receipt read-only.
        server.install_archived_receipts(archived_native_remote_receipts(directory)?)?;
    }
    if let Some(server) = &mut remote {
        server.set_music_location(remote_music_location);
        server.set_game_audio_enabled(source_levels[0].activate_audio);
        server.set_map_background(remote_map_background);
        server.set_camera_zoom_limits(remote_camera_zoom);
        server.set_camera_motion(remote_camera_motion);
        server.set_camera_edge_scrolling(remote_edge_scrolling);
    }
    let mut remote_deadline = Instant::now();
    println!("{}", json!({
        "kind": "run_started",
        "run_id": config.run_id,
        "stage_name": config.stage_name,
        "worlds": config.levels.len(),
        "group_worlds": config.levels.iter()
            .filter(|level| level.groups.is_some()).count(),
        "authenticated_group_agents": config.levels.iter()
            .filter_map(|level| level.groups.as_ref())
            .map(|group| group.participants.len()).sum::<usize>(),
        "episodes_per_world": config.episodes_per_world,
        "scheduled_model_updates": config.model_updates.len(),
        "policy_generation": host.model_mut().model_generation(),
        "policy_manifest_sha256": host.model_mut().model_manifest_sha256(),
        "policy_behavior_capture": policy_capture.is_some(),
        "decision_period": config.decision_period,
        "delivery_every": config.delivery_every,
        "physics_workers": physical_workers.get(),
        "navigation_workers_per_level": navigation_workers.unwrap_or(0),
        "timing_sample_period": config.timing_sample_period,
        "interactive_view": view,
        "remote_play_enabled": remote.is_some(),
        "authored_camera_motion_levels": authored_camera_motion_levels,
        "source_hivemind_commands": config.hivemind.as_ref()
            .is_some_and(|settings| settings.issue_source_commands),
        "fixed_dt_by_world": config.levels.iter()
            .zip(source_fixed_dt_by_level.iter())
            .map(|(level, &dt)| (level.world_id, dt))
            .collect::<Vec<_>>(),
    }));

    let execution_start = Instant::now();
    let prior_wall_seconds = resume_cursor.as_ref()
        .map_or(0.0, |cursor| cursor.elapsed_wall_seconds);
    let prior_startup_seconds = resume_cursor.as_ref()
        .map_or(0.0, |cursor| cursor.elapsed_startup_seconds);
    let prior_execution_seconds = resume_cursor.as_ref()
        .map_or(0.0, |cursor| cursor.elapsed_execution_seconds);
    let status_every_rounds = config.status_every_rounds.unwrap_or(u64::from(window.get()));
    let mut successful_world_steps = 0_u64;
    let mut successful_policy_rows = 0_u64;
    let mut admission_snapshot_rows = 0_u64;
    let mut admission_snapshot_frames = 0_u64;
    let mut retirement_snapshot_rows = 0_u64;
    let mut retirement_snapshot_frames = 0_u64;
    let mut policy_boundary_capture_nanos = 0_u128;
    let mut parallel_physics_rounds = 0_u64;
    let mut parallel_physics_direct_rounds = 0_u64;
    let mut stage_id_serialized_rounds = 0_u64;
    let mut stage_id_serialized_arenas = 0_u64;
    let mut peak_parallel_physics_workers = 0_usize;
    let mut parallel_physics_worker_nanos = 0_u128;
    let mut rounds = 0_u64;
    let mut failed_window = None;
    let mut segment_start_round = 0_u64;
    let mut segment_baseline = host.sink_mut().measurements().clone();
    let mut segment_generation = host.model_mut().model_generation();
    let mut segment_manifest_sha256 = host.model_mut().model_manifest_sha256();
    let mut completed_episodes = vec![0_u32; config.levels.len()];
    // Each completed episode has its own CombatWorld; accumulate source
    // MapBorder contacts at that boundary before a recycled world resets
    // its counters. Include every headless arena, not only the selected UI.
    let mut map_border_entries = 0_u64;
    let mut map_border_movement_stops = 0_u64;
    let mut map_border_override_skips = 0_u64;
    let mut map_border_lethal_hits = 0_u64;
    let mut map_border_lethal_kills = 0_u64;
    let mut map_border_confinement_corrections = 0_u64;
    let mut map_border_velocity_clamps = 0_u64;
    let mut map_border_unfittable = 0_u64;
    let mut map_border_missing_profiles = 0_u64;
    // Keep exactly one cumulative receipt over recycled training arenas.
    // The event processor owns per-episode admissions and resets with its
    // world; collect completed episode totals only at the reset boundary.
    let mut past_reinforcement_arrivals =
        bees_gameplay::level_events::NativeReinforcementArrivals::default();
    let mut past_reinforcement_idle_ticks_skipped = 0_u64;
    let mut past_reinforcement_wakeup_scans = 0_u64;
    let mut past_queen_controllers =
        bees_host::policy_only_metadata::NativeQueenControllerMeasurements::default();
    let mut next_status_round = status_every_rounds;
    #[cfg(feature = "client")]
    let mut user_closed = false;
    #[cfg(feature = "client")]
    let mut restart_requested = false;
    #[cfg(feature = "client")]
    let mut switch_to_fish_tank = false;
    #[cfg(feature = "client")]
    let mut choose_new_squads = false;
    #[cfg(feature = "client")]
    let mut preferred_player_side:Option<i32>=None;
    #[cfg(feature = "client")]
    let mut client_step_budget = 1_u32;
    #[cfg(not(feature = "client"))]
    let client_step_budget = 1_u32;
    #[cfg(not(feature = "client"))]
    let user_closed = false;
    // A world may finish before other arenas and remain paused at a
    // model boundary. Count each physical episode revision exactly once.
    let mut counted_revisions = vec![None::<u64>; config.levels.len()];
    let mut next_model_update = 0usize;
    if let Some(cursor) = &resume_cursor {
        // This allocator is shared by every physical World and all Queen /
        // Beacon minion admission callbacks; install it after host recovery,
        // before any further simulation or player command can allocate.
        next_id.store(cursor.next_squad_item_id, Ordering::Relaxed);
        rounds = cursor.rounds;
        completed_episodes = cursor.completed_episodes.clone();
        counted_revisions = cursor.counted_revisions.clone();
        next_model_update = cursor.next_model_update;
        segment_start_round = cursor.segment_start_round;
        segment_baseline = cursor.segment_baseline.clone();
        segment_generation = cursor.segment_generation;
        segment_manifest_sha256 = cursor.segment_manifest_sha256.clone();
        next_status_round = cursor.next_status_round;
        successful_world_steps = cursor.successful_world_steps;
        successful_policy_rows = cursor.successful_policy_rows;
        admission_snapshot_rows = cursor.admission_snapshot_rows;
        admission_snapshot_frames = cursor.admission_snapshot_frames;
        retirement_snapshot_rows = cursor.retirement_snapshot_rows;
        retirement_snapshot_frames = cursor.retirement_snapshot_frames;
        policy_boundary_capture_nanos = cursor.policy_boundary_capture_nanos;
        parallel_physics_rounds = cursor.parallel_physics_rounds;
        parallel_physics_direct_rounds = cursor.parallel_physics_direct_rounds;
        stage_id_serialized_rounds = cursor.stage_id_serialized_rounds;
        stage_id_serialized_arenas = cursor.stage_id_serialized_arenas;
        peak_parallel_physics_workers = cursor.peak_parallel_physics_workers;
        parallel_physics_worker_nanos = cursor.parallel_physics_worker_nanos;
        map_border_entries = cursor.map_border_entries;
        map_border_movement_stops = cursor.map_border_movement_stops;
        map_border_override_skips = cursor.map_border_override_skips;
        map_border_lethal_hits = cursor.map_border_lethal_hits;
        map_border_lethal_kills = cursor.map_border_lethal_kills;
        map_border_confinement_corrections = cursor.map_border_confinement_corrections;
        map_border_velocity_clamps = cursor.map_border_velocity_clamps;
        map_border_unfittable = cursor.map_border_unfittable;
        map_border_missing_profiles = cursor.map_border_missing_profiles;
        past_reinforcement_arrivals = cursor.past_reinforcement_arrivals;
        past_reinforcement_idle_ticks_skipped = cursor.past_reinforcement_idle_ticks_skipped;
        past_reinforcement_wakeup_scans = cursor.past_reinforcement_wakeup_scans;
        past_queen_controllers = cursor.past_queen_controllers;
        println!("{}", json!({
            "kind": "native_host_recovered",
            "run_id": config.run_id,
            "rounds": rounds,
            "next_squad_item_id": cursor.next_squad_item_id,
            "completed_episodes": completed_episodes,
            "policy_generation": segment_generation,
        }));
    }
    // Physical signatures are trace-only. Sample at 64-step intervals,
    // at the start of the next input boundary *after* any model reset,
    // never per physics step or on every idle graphical frame.
    let saved_recording = resume_cursor.as_ref()
        .and_then(|cursor| cursor.recording.as_ref());
    let mut last_physical_checkpoint_round = saved_recording
        .and_then(|recording| recording.last_physical_checkpoint_round);
    let mut recorded_physical_checkpoints = saved_recording
        .map_or(0, |recording| recording.recorded_physical_checkpoints);
    let mut recorded_player_inputs = saved_recording
        .map_or(0, |recording| recording.recorded_player_inputs);
    // Timed only for opt-in replay recording; headless training creates
    // no recorder, counters or storage barriers on its physics hot path.
    let mut trace_checkpoint_syncs = saved_recording
        .map_or(0, |recording| recording.trace_checkpoint_syncs);
    let mut trace_checkpoint_sync_wall_seconds = saved_recording
        .map_or(0.0, |recording| recording.trace_checkpoint_sync_wall_seconds);
    let mut trace_input_syncs = saved_recording
        .map_or(0, |recording| recording.trace_input_syncs);
    let mut trace_input_sync_wall_seconds = saved_recording
        .map_or(0.0, |recording| recording.trace_input_sync_wall_seconds);
    let mut verified_physical_checkpoints = 0_u64;
    let mut verified_gameplay_checkpoints = 0_u64;
    // Do not rehash or fsync a large journal while a window is paused and
    // polling UI/network with no authoritative simulation progress.
    let mut checkpointed_round = resume_cursor.as_ref().map(|cursor| cursor.rounds);
    // Native remote input replies are intentionally transient. A successful
    // command is acknowledged only AFTER the same World, authentic peer
    // leases and synced replay prefix have been durably checkpointed.
    // If the host crashes first, recovery discards both the uncommitted
    // World changes and these unsent replies. Batch one tick's commands
    // into one checkpoint instead of serializing a World per input.
    let mut pending_remote_successes = Vec::<(u64, u64, &'static str)>::new();
    // Local gameplay uses the same durable World/trace boundary. Its UI
    // feedback must not promise a recoverable command before the checkpoint.
    let mut pending_local_feedback: Option<&'static str> = None;
    #[cfg(feature = "client")]
    let mut recovered_local_fire = if recovered_existing_host && client.is_some() && replay_inputs.is_none() {
        // A new window cannot inherit a key held by the old process. The
        // ordinary input boundary records these releases before stepping.
        (0..host.simulation().world_count()).rev().filter_map(|index| {
            let world = host.simulation().world(index)?;
            if world.is_failed() || world.state.events.is_failed() || world.state.events.completed() ||
                !world.state.has_held_fire_for(0)
            {
                return None;
            }
            Some((world.tick(), NativePlayerInput::HeldFire(bees_gameplay::player_inputs::NativePlayerHeldFire {
                world_id: world.id,
                episode_revision: world.episode_revision(),
                controller_id: 0,
                action: bees_gameplay::player_inputs::NativeHeldFireAction::End,
            })))
        }).collect::<Vec<_>>()
    } else { Vec::new() };
    #[cfg(feature = "client")]
    let mut recovered_local_fire_releases = 0_u64;
    // One typed source of every launcher-owned progress field, reused for
    // regular and terminal persistence. The World and network journal
    // themselves remain owned by the native host runtime.
    macro_rules! capture_native_progress {
        () => {{
            // The immutable host checkpoint owns the exact synced prefix
            // of both recordings. A process crash can leave extra bytes,
            // but recovery validates and truncates them before appending.
            let recording = if let (Some(trace), Some(path), Some(hasher)) = (
                input_trace.as_mut(), recorded_inputs.as_ref(),
                trace_prefix_hasher.as_mut(),
            ) {
                let started = Instant::now();
                trace.sync_data()?;
                trace_checkpoint_sync_wall_seconds += started.elapsed().as_secs_f64();
                trace_checkpoint_syncs += 1;
                let input_trace_prefix = hasher.capture(path, trace.stream_position()?)?;
                let policy_actions = if let Some(recorder) = host.model_mut().recorder.as_mut() {
                    let bytes = recorder.checkpoint_position()?;
                    let tracker = policy_prefix_hasher.as_mut().ok_or_else(||
                        invalid("policy recorder lost its original recovery cursor"))?;
                    Some(tracker.capture(&path.with_file_name("policy-actions.bin"), bytes)?)
                } else { None };
                Some(NativeBattleRecordingCursor {
                    input_trace: input_trace_prefix,
                    policy_actions,
                    last_physical_checkpoint_round,
                    recorded_physical_checkpoints,
                    recorded_player_inputs,
                    trace_checkpoint_syncs,
                    trace_checkpoint_sync_wall_seconds,
                    trace_input_syncs,
                    trace_input_sync_wall_seconds,
                    network_events: network.as_ref()
                        .map_or(0, |network| network.recorded_network_events),
                    network_syncs: network.as_ref()
                        .map_or(0, |network| network.recorded_network_syncs),
                    network_sync_wall_seconds: network.as_ref()
                        .map_or(0.0, |network| network.recorded_network_sync_wall_seconds),
                })
            } else { None };
            let cursor = NativeBattleRecoveryCursor {
                schema_version: 1,
                run_id: config.run_id.clone(),
                config_sha256: config_digest.clone(),
                gameplay_sha256: gameplay_digest.clone(),
                source_sha256: source_digests.clone(),
                rounds,
                elapsed_wall_seconds: prior_wall_seconds + run_start.elapsed().as_secs_f64(),
                elapsed_startup_seconds: prior_startup_seconds +
                    execution_start.duration_since(run_start).as_secs_f64(),
                elapsed_execution_seconds: prior_execution_seconds +
                    execution_start.elapsed().as_secs_f64(),
                next_squad_item_id: next_id.load(Ordering::Relaxed),
                completed_episodes: completed_episodes.clone(),
                counted_revisions: counted_revisions.clone(),
                next_model_update,
                network_schedule: network.as_ref().map(|network|
                    network.scheduler.recovery_checkpoint()),
                network_game_id: network.as_ref().and_then(|network| network.server_game_id),
                remote_play: remote.as_ref().map(|server| {
                    let world = host.simulation().world(0)
                        .expect("native remote checkpoint always has one live Level");
                    server.recovery_checkpoint(world.id, world.episode_revision())
                }),
                recording,
                segment_start_round,
                segment_baseline: segment_baseline.clone(),
                segment_generation,
                segment_manifest_sha256: segment_manifest_sha256.clone(),
                next_status_round,
                successful_world_steps, successful_policy_rows,
                admission_snapshot_rows, admission_snapshot_frames,
                retirement_snapshot_rows, retirement_snapshot_frames,
                policy_boundary_capture_nanos, parallel_physics_rounds,
                parallel_physics_direct_rounds, stage_id_serialized_rounds,
                stage_id_serialized_arenas, peak_parallel_physics_workers,
                parallel_physics_worker_nanos, map_border_entries,
                map_border_movement_stops, map_border_override_skips,
                map_border_lethal_hits, map_border_lethal_kills,
                map_border_confinement_corrections, map_border_velocity_clamps,
                map_border_unfittable, map_border_missing_profiles,
                past_reinforcement_arrivals, past_reinforcement_idle_ticks_skipped,
                past_reinforcement_wakeup_scans, past_queen_controllers,
            };
            serde_json::to_value(cursor)
                .map_err(|error| contextual("native run cursor encoding", error))
        }};
    }
    // Derived from the same committed physical/learner cursor. This is a
    // small dashboard projection, never an alternative recovery authority.
    macro_rules! checkpoint_dashboard_progress {
        () => { json!({
            "schema_version": 1,
            "kind": "native_host_checkpoint_progress",
            "run_id": config.run_id,
            "rounds": rounds,
            "successful_world_steps": successful_world_steps,
            "successful_policy_rows": successful_policy_rows,
            "completed_episodes": completed_episodes.iter().map(|&count| u64::from(count)).sum::<u64>(),
            "model_generation": segment_generation,
            "elapsed_wall_seconds": prior_wall_seconds + run_start.elapsed().as_secs_f64(),
        }) };
    }
    'battle: loop {
        let recovery_interval = if policy_capture.is_some() ||
            (!play && remote_step_interval.is_none())
        {
            TRAINING_RECOVERY_ROUND_INTERVAL
        } else { GAMEPLAY_RECOVERY_ROUND_INTERVAL };
        let recovery_due = checkpointed_round.is_none_or(|previous|
            previous != rounds &&
                rounds.saturating_sub(previous) >= recovery_interval);
        if host_checkpoint_file.is_some() &&
            (recovery_due || !pending_remote_successes.is_empty() ||
                pending_local_feedback.is_some()) &&
            network.as_ref().is_none_or(|session|
                // A first World checkpoint precedes any setup request.
                // Later checkpoints require all authenticated Levels to
                // have joined the same original server Game.
                checkpointed_round.is_none() && !session.setup_requested ||
                session.server_game_id.is_some() &&
                    session.next_level == session.levels.len()) &&
            host.connection_mut().connection().pending_request_count() == 0
        {
            if let Some(file) = &host_checkpoint_file {
                // A stable boundary follows the previous round's episode
                // accounting, model transition and journal ACK.
                if let Some(server) = &mut remote {
                    server.record_input_checkpoint(pending_remote_successes.len());
                }
                let saved = capture_native_progress!()?;
                if let Err(error) = host.persist_recovery_checkpoint_with_launcher(file, saved) {
                    failed_window = Some(format!(
                        "native host checkpoint could not be committed: {error:?}"
                    ));
                    break 'battle;
                }
                if let Err(error) = file.persist_progress(&checkpoint_dashboard_progress!()) {
                    failed_window = Some(format!(
                        "native Hub progress could not be persisted: {error:?}"
                    ));
                    break 'battle;
                }
                if checkpointed_round.is_none() {
                    if let Some(directory) = output {
                        // This marker is committed only AFTER the first
                        // complete World/connection snapshot and BEFORE
                        // any HiveMind setup, input or physics step. An
                        // archived start lacking both checkpoint and marker
                        // is provably pre-game and can be reconstructed
                        // from its same immutable source. A later missing
                        // checkpoint must never masquerade as such a start.
                        let marker = directory.join("native-initial-world-committed.json");
                        if let Err(error) = persist_new_json(&marker, &json!({
                            "schema_version": 1,
                            "kind": "native_initial_world_committed",
                            "run_id": config.run_id,
                            "config_sha256": config_digest,
                        })) {
                            failed_window = Some(format!(
                                "native initial World commitment marker: {error:?}"
                            ));
                            break 'battle;
                        }
                    }
                }
                checkpointed_round = Some(rounds);
                // This is the first boundary at which a remote player may
                // be told its input took effect. A previously acknowledged
                // command cannot disappear when replay and the World are
                // restored from the same committed checkpoint.
                if let Some(server) = &mut remote {
                    for (peer, request, feedback) in pending_remote_successes.drain(..) {
                        server.reply(peer, request, Ok(feedback));
                    }
                }
                #[cfg(feature = "client")]
                if let Some(client) = &mut client {
                    if let Some(feedback) = pending_local_feedback.take() {
                        client.report_move(feedback);
                    }
                }
            }
        }
        if let Some(trace) = &mut input_trace {
            if (rounds == 0 || rounds % 64 == 0) &&
                last_physical_checkpoint_round != Some(rounds)
            {
                for index in 0..host.simulation().world_count() {
                    if let Err(error) = writeln!(trace, "{}",
                        replay_world_checkpoint(&host, index, rounds)) {
                        failed_window = Some(format!("recording native physical checkpoint: {error}"));
                        break 'battle;
                    }
                    recorded_physical_checkpoints += 1;
                }
                // These complete physical/gameplay signatures are the
                // durable replay recovery boundary. Commit the whole
                // sampled set before advancing another authoritative tick.
                // Only opt-in interactive recording pays for this sync.
                let started = Instant::now();
                let synced = trace.sync_data();
                trace_checkpoint_sync_wall_seconds += started.elapsed().as_secs_f64();
                trace_checkpoint_syncs += 1;
                if let Err(error) = synced {
                    failed_window = Some(format!(
                        "persisting native physical checkpoint at round {rounds}: {error}"
                    ));
                    break 'battle;
                }
                last_physical_checkpoint_round = Some(rounds);
            }
        }
        if let Some(trace) = &mut playback {
            if let Err(error) = trace.load_round(rounds) {
                failed_window = Some(format!(
                    "reading native player trace at round {rounds}: {error}"
                ));
                break 'battle;
            }
            while trace.actions.front().is_some_and(|action|
                matches!(action, NativeTraceAction::Network(
                    NativeTraceNetworkEvent::SourceTimer {
                        before_checkpoint: true, ..
                    },
                ))
            ) {
                let NativeTraceAction::Network(event) = trace.actions.pop_front()
                    .expect("checked pre-checkpoint HiveMind timer") else {
                    unreachable!("checked HiveMind timer event");
                };
                let Some(replayer) = &mut replay_network else {
                    failed_window = Some("recorded HiveMind timer has no connection".into());
                    break 'battle;
                };
                if let Err(error) = replayer.accept(&mut host, event) {
                    failed_window = Some(format!("recorded HiveMind timer: {error}"));
                    break 'battle;
                }
            }
            while trace.checkpoints.front().is_some_and(|entry| entry.round == rounds) {
                let entry = trace.checkpoints.pop_front()
                    .expect("checked next physical checkpoint");
                let Some(world) = (0..host.simulation().world_count())
                    .filter_map(|index| host.simulation().world(index))
                    .find(|world| world.id == entry.world_id) else {
                        failed_window = Some(format!(
                            "physical replay checkpoint world {} missing at round {rounds}",
                            entry.world_id.0,
                        ));
                        break 'battle;
                    };
                if world.episode_revision() != entry.episode_revision ||
                    world.tick() != entry.tick ||
                    physical_world_sha256(
                        world.id, world.episode_revision(), world.tick(),
                        &world.state.combat,
                    ) != entry.sha256
                {
                    failed_window = Some(format!(
                        "native physical state diverged at round {rounds}, world {}, episode {}, tick {}",
                        entry.world_id.0, entry.episode_revision, entry.tick,
                    ));
                    break 'battle;
                }
                verified_physical_checkpoints += 1;
                if let Some(expected) = &entry.gameplay_sha256 {
                    let actual = gameplay_world_sha256(
                        world.id, world.episode_revision(), world.tick(),
                        &world.state.combat, world.state.events.roster(),
                        world.state.events.commands(), &world.state.metadata,
                    );
                    if actual != *expected {
                        failed_window = Some(format!(
                            "native gameplay control diverged at round {rounds}, world {}, episode {}, tick {}",
                            entry.world_id.0, entry.episode_revision, entry.tick,
                        ));
                        break 'battle;
                    }
                    verified_gameplay_checkpoints += 1;
                }
            }
            if trace.checkpoints.front().is_some_and(|entry| entry.round < rounds) {
                failed_window = Some(format!(
                    "physical replay checkpoint was skipped before round {rounds}",
                ));
                break 'battle;
            }
            // Network delivery and player input may interleave several
            // times without advancing a paused/local window. Replay their
            // original file order, not two grouped per-round queues.
            while trace.actions.front().is_some_and(|entry| entry.round() == rounds) {
                match trace.actions.pop_front().expect("checked next native action") {
                    NativeTraceAction::Network(event) => {
                        let Some(replayer) = &mut replay_network else {
                            failed_window = Some("recorded HiveMind event has no connection".into());
                            break 'battle;
                        };
                        if let Err(error) = replayer.accept(&mut host, event) {
                            failed_window = Some(format!("recorded HiveMind input: {error}"));
                            break 'battle;
                        }
                    }
                    NativeTraceAction::Input(entry) => {
                        let (id, episode_revision) = entry.action.episode();
                        let matching_world = (0..host.simulation().world_count()).any(|index| {
                            host.simulation().world(index).is_some_and(|world| world.id == id &&
                                world.episode_revision() == episode_revision && world.tick() == entry.tick)
                        });
                        if !matching_world {
                            failed_window = Some(format!(
                                "player trace diverged at round {rounds}, world {}", id.0,
                            ));
                            break 'battle;
                        }
                        let applied = if let Some(side) = entry.remote_side {
                            apply_remote_side_input(&mut host, entry.action, side)
                        } else {
                            apply_player_input(&mut host, entry.action)
                        };
                        if let Err(error) = applied {
                            failed_window = Some(error);
                            break 'battle;
                        }
                    }
                }
            }
            if rounds == trace.end_round {
                if !trace.checkpoints.is_empty() {
                    failed_window = Some("unconsumed physical replay checkpoints at final round".to_owned());
                }
                break;
            }
        }
        if rounds == config.max_rounds { break; }
        // The first Game setup must follow, never precede, the committed
        // round-zero World/connection/launcher checkpoint. This eliminates
        // the creation of an uncheckpointed externally visible Game.
        // Subsequent reconnect setup uses the same original Game identity.
        if let Some(network) = &mut network {
            if !network.setup_requested {
                if let Err(error) = network.begin_setup(host.connection_mut()) {
                    failed_window = Some(format!("HiveMind Level setup: {error}"));
                    break;
                }
            }
        }
        // Poll before view pacing/input continues, so idle graphical frames
        // cannot starve acknowledgement or setup delivery.
        if let Some(network) = &mut network {
            if let Err(error) = network.poll(
                &mut host, input_trace.as_mut().map(|trace| (trace, rounds)),
            ) {
                failed_window = Some(error.to_string());
                break;
            }
        }
        // The initial World and launcher cursor must be durable before the
        // first tick. Once a Level has acknowledged setup, let that World
        // advance while later Levels finish joining the same server Game.
        if host_checkpoint_file.is_some() && checkpointed_round.is_none() {
            std::thread::sleep(Duration::from_millis(1));
            continue 'battle;
        }
        let setup_progress = network.as_ref().map(|session|
            (session.setup_complete_levels.len(), session.levels.len()))
            .or_else(|| replay_network.as_ref().map(|session|
                (session.setup_complete_levels.len(), session.level_ids.len())));
        let partially_ready = setup_progress.is_some_and(|(ready, total)| ready < total);
        if partially_ready && setup_progress.is_some_and(|(ready, _)| ready == 0) {
            std::thread::sleep(Duration::from_millis(1));
            continue 'battle;
        }
        // Network co-op enters through precisely the same authoritative
        // command dispatcher as the local window and recorded input replay.
        // Process it at this fixed-tick boundary, never during physics.
        let mut remote_lobby_waiting = false;
        let mut remote_reconnect_waiting = false;
        let mut remote_briefing_waiting = false;
        if remote.is_some() {
            let world = host.simulation().world(0).expect("remote play has one Level");
            let world_id = world.id;
            let revision = world.episode_revision();
            let live_held_controllers: Vec<_> =
                world.state.live_held_fire_controllers().collect();
            let battle_view = host.render_world(0).expect("remote presentation Level");
            let remote_briefing = battle_view.active_campaign_briefing();
            let server = remote.as_mut().expect("checked remote listener");
            #[cfg(feature = "client")]
            if let Some(client) = &client {
                server.sync_local_campaign_briefing(
                    &battle_view, client.campaign_briefing_completed(&battle_view),
                );
            }
            let orders = server.poll(
                world_id, revision, &live_held_controllers,
                if view { None } else { remote_briefing },
            );
            // A cue can remain current after its briefing has been read.
            // The same acknowledgment releases fixed steps and orders.
            remote_briefing_waiting = server.campaign_briefing_waiting(&battle_view);
            remote_lobby_waiting = !view && server.lobby_waiting(world_id, revision, world.tick());
            remote_reconnect_waiting = !view &&
                !world.is_failed() && !world.state.events.completed() &&
                !world.state.events.was_aborted() &&
                world.state.combat.surrendered_side().is_none() &&
                server.reconnect_waiting(world.tick());
            for order in orders {
                // A story briefing blocks physical orders from both player
                // sides until its authored viewer releases the real Level.
                // End still frees an existing peer-owned held-fire gesture.
                let campaign_transition = matches!(&order.action,
                    NativePlayerInput::PlutoFleetPractice { .. } |
                    NativePlayerInput::PlutoPushbackCombatReady { .. });
                let opens_briefing = matches!(&order.action,
                    NativePlayerInput::PlutoFleetPractice {
                        phase: bees_gameplay::campaign_dialogue::PlutoFleetPractice::Active, ..
                    } | NativePlayerInput::PlutoPushbackCombatReady { .. });
                if ((remote_briefing_waiting && !opens_briefing) ||
                    remote_lobby_waiting || remote_reconnect_waiting) &&
                    !matches!(&order.action, NativePlayerInput::HeldFire(input)
                        if matches!(input.action,
                            bees_gameplay::player_inputs::NativeHeldFireAction::End)) &&
                    !(remote_reconnect_waiting && !remote_lobby_waiting &&
                        !remote_briefing_waiting &&
                        matches!(&order.action, NativePlayerInput::Surrender { .. })) {
                    remote.as_mut().expect("remote listener").reply(
                        order.peer, order.request_id,
                        Err(if remote_lobby_waiting {
                            "waiting for both authenticated commanders to ready"
                        } else if remote_reconnect_waiting {
                            "waiting for the disconnected commander to rejoin"
                        } else {
                            "campaign briefing is still being presented"
                        }));
                    continue;
                }
                if !remote_side_owns_input(&host, &order.action, order.side) {
                    remote.as_mut().expect("remote listener").reply(
                        order.peer, order.request_id,
                        Err("stale world, unauthorized side, or unavailable squad"));
                    continue;
                }
                if !host.render_world(0).is_some_and(|view|
                    remote.as_mut().expect("remote listener")
                        .support_target_visible(&view, order.side, &order.action))
                {
                    remote.as_mut().expect("remote listener").reply(
                        order.peer, order.request_id, Err("unavailable support target"));
                    continue;
                }
                // HiveMind may keep a request outstanding for several
                // ticks, preventing an atomic host checkpoint. Do not
                // retain an unbounded backlog of successful yet uncommitted
                // player replies. The client may retry a busy command;
                // End must still release real weapons even when full.
                if host_checkpoint_file.is_some() &&
                    pending_remote_successes.len() >= 256 &&
                    !matches!(&order.action, NativePlayerInput::HeldFire(input)
                        if matches!(&input.action,
                            bees_gameplay::player_inputs::NativeHeldFireAction::End))
                {
                    let server = remote.as_mut().expect("remote listener");
                    server.record_checkpoint_backpressure();
                    server.reply(
                        order.peer, order.request_id,
                        Err("native host checkpoint pending; retry command"));
                    continue;
                }
                if let Some(trace) = &mut input_trace {
                    let tick = host.simulation().world(0).expect("checked remote World").tick();
                    let committed = writeln!(trace, "{}", json!({
                        "kind": "player_input", "round": rounds,
                        "tick": tick, "action": &order.action,
                        "remote_side": order.side,
                        // Explicitly distinguish the SERVER-adjudicated
                        // absence claim from a normal player's resignation.
                        // Replay still applies the same typed surrender.
                        "host_forfeit": order.host_forfeit,
                    }));
                    let committed = if committed.is_ok() {
                        let started = Instant::now();
                        let synced = trace.sync_data();
                        trace_input_sync_wall_seconds += started.elapsed().as_secs_f64();
                        trace_input_syncs += 1;
                        synced
                    } else { committed };
                    if let Err(error) = committed {
                        failed_window = Some(format!("persisting remote player input: {error}"));
                        break 'battle;
                    }
                    // Do not modify the actual Level or send success to a
                    // multiplayer peer before its authenticated command
                    // has become a durable replay event.
                    recorded_player_inputs += 1;
                }
                match apply_remote_side_input(&mut host, order.action, order.side) {
                    Ok(feedback) if feedback.accepted => {
                        if campaign_transition {
                            let battle_view = host.render_world(0).expect("remote presentation Level");
                            remote_briefing_waiting = remote.as_mut().expect("remote listener")
                                .campaign_briefing_waiting(&battle_view);
                        }
                        if host_checkpoint_file.is_some() {
                            pending_remote_successes.push((
                                order.peer, order.request_id, feedback.message,
                            ));
                        } else {
                            remote.as_mut().expect("remote listener").reply(
                                order.peer, order.request_id, Ok(feedback.message),
                            );
                        }
                    }
                    Ok(feedback) => {
                        remote.as_mut().expect("remote listener").reply(
                            order.peer, order.request_id, Err(feedback.message),
                        );
                    }
                    Err(error) => {
                        remote.as_mut().expect("remote listener").reply(
                            order.peer, order.request_id, Err("authoritative input failed"),
                        );
                        failed_window = Some(error);
                        break 'battle;
                    }
                }
            }
            // The local window may still be displaying its own briefing;
            // deliver the initial paused state to newly authenticated LAN
            // peers without advancing physics to make a snapshot.
            if let Some(view) = host.render_world(0) {
                remote.as_mut().expect("remote listener")
                    .broadcast_initial_if_pending(&view, client_bounds[0]);
            }
        }
        #[cfg(feature = "client")]
        let mut rendered_source_timer_delta_seconds = 0.0f32;
        #[cfg(feature = "client")]
        if let Some(client) = &mut client {
            let recovered_release = recovered_local_fire.pop();
            let releasing_recovered_fire = recovered_release.is_some();
            if fish_tank {
                // Local Fish Tank observes the same durable EpisodeFinal
                // counters as the hosted view. The score never influences the native World.
                let ledger = host.sink_mut().measurements();
                client.set_fish_tank_series(
                    config.episodes_per_world, ledger, source_sides[0],
                );
            }
            // Borrow the real native Level for rendering with precisely
            // this local commander's perspective. The override is cleared
            // BEFORE any world step, fingerprint or network delivery, so
            // UI-only hot-seat selection never changes game physics.
            let side = if releasing_recovered_fire { None } else { client.hotseat_side() };
            if let Some(side) = side {
                if let Err(error) = host.edit_level(client.selected_world(), |state, _|
                    state.metadata.set_remote_player_side(Some(side))
                ) {
                    failed_window = Some(format!("native local viewer setup: {error:?}"));
                    break;
                }
            }
            let observed = if let Some((tick, action)) = recovered_release {
                Some((tick, Ok(bees_host::client::NativeClientAction::input(action, false))))
            } else {
                host.render_world(client.selected_world()).map(|current| {
                    let tick = current.tick;
                    let action = client.poll(current, client_bounds[client.selected_world()],
                        host.simulation().world_count(),
                        client_step_interval_by_level[client.selected_world()]);
                    (tick, action)
                })
            };
            if side.is_some() {
                if let Err(error) = host.edit_level(client.selected_world(), |state, _|
                    state.metadata.set_remote_player_side(None)
                ) {
                    failed_window = Some(format!("native local viewer cleanup: {error:?}"));
                    break;
                }
            }
            let Some((tick, action)) = observed else {
                failed_window = Some("selected Level disappeared".to_owned());
                break;
            };
            let rendered_delta = if releasing_recovered_fire { 0.0 }
                else { client.rendered_frame_delta_seconds() };
            let realtime_scout_delta = if releasing_recovered_fire { 0.0 }
                else { client.realtime_frame_delta_seconds() };
            rendered_source_timer_delta_seconds = rendered_delta;
            let timer_callback_deferred = !matches!(&action,
                Ok(bees_host::client::NativeClientAction::Step) |
                Ok(bees_host::client::NativeClientAction::Inputs { step: true, .. })
            );
            for index in 0..host.simulation().world_count() {
                if let Err(error) = host.advance_realtime_game_scout_cooldowns(
                    index, realtime_scout_delta,
                ) {
                    failed_window = Some(format!("native Scout realtime clock: {error}"));
                    break 'battle;
                }
                if let Err(error) = host.accumulate_rendered_frame_time(
                    index, rendered_delta, timer_callback_deferred,
                ) {
                    failed_window = Some(format!("native rendered frame clock: {error}"));
                    break 'battle;
                }
            }
            match action {
                Ok(bees_host::client::NativeClientAction::Wait |
                    bees_host::client::NativeClientAction::WorldChanged |
                    bees_host::client::NativeClientAction::SideChanged |
                    bees_host::client::NativeClientAction::Result(_)) => {
                    if let Err(error) = finish_rendered_worlds(&mut host) {
                        failed_window = Some(format!("native rendered frame completion: {error}"));
                        break 'battle;
                    }
                    if let Some(network) = &mut network {
                        if let Err(error) = network.issue_rendered_source_commands(
                            &mut host, rendered_delta, false,
                            input_trace.as_mut().map(|trace| (trace, rounds)),
                        ) {
                            failed_window = Some(format!("native rendered HiveMind timer: {error}"));
                            break 'battle;
                        }
                    }
                    continue;
                },
                Ok(bees_host::client::NativeClientAction::Step) => {
                    client_step_budget = client.pending_steps();
                },
                Ok(bees_host::client::NativeClientAction::Inputs { actions, step }) => {
                    let mut frame_feedback = None;
                    for local in actions.into_iter().flatten() {
                        let input = local.action;
                        if let Some(trace) = &mut input_trace {
                            // Journal each real input before applying it.
                            // Paired selection and tactical actions use the
                            // same tick and keep their order in playback.
                            let mut entry = json!({
                                "kind": "player_input", "round": rounds,
                                "tick": tick, "action": &input,
                            });
                            if let Some(side) = side { entry["remote_side"] = json!(side); }
                            let committed = writeln!(trace, "{entry}").and_then(|()| {
                                let started = Instant::now();
                                let synced = trace.sync_data();
                                trace_input_sync_wall_seconds += started.elapsed().as_secs_f64();
                                trace_input_syncs += 1;
                                synced
                            });
                            if let Err(error) = committed {
                                failed_window = Some(format!("persisting player input: {error}"));
                                break 'battle;
                            }
                            recorded_player_inputs += 1;
                        }
                        let result = if let Some(side) = side {
                            apply_remote_side_input(&mut host, input, side)
                        } else { apply_player_input(&mut host, input) };
                        match result {
                            Ok(feedback) => {
                                if local.uses_target_picker {
                                    client.report_target_order(feedback.accepted);
                                }
                                if releasing_recovered_fire && feedback.accepted {
                                    recovered_local_fire_releases += 1;
                                }
                                frame_feedback = Some(feedback);
                            }
                            Err(error) => {
                                failed_window = Some(error);
                                break 'battle;
                            }
                        }
                    }
                    if let Some(feedback) = frame_feedback {
                        if feedback.accepted && host_checkpoint_file.is_some() {
                            pending_local_feedback = Some(feedback.message);
                        } else {
                            pending_local_feedback = None;
                            client.report_move(feedback.message);
                        }
                    }
                    if !step {
                        if let Err(error) = finish_rendered_worlds(&mut host) {
                            failed_window = Some(format!("native rendered frame completion: {error}"));
                            break 'battle;
                        }
                        if let Some(network) = &mut network {
                            if let Err(error) = network.issue_rendered_source_commands(
                                &mut host, rendered_delta, false,
                                input_trace.as_mut().map(|trace| (trace, rounds)),
                            ) {
                                failed_window = Some(format!("native rendered HiveMind timer: {error}"));
                                break 'battle;
                            }
                        }
                        continue;
                    }
                    client_step_budget = client.pending_steps();
                },
                Ok(bees_host::client::NativeClientAction::SaveLevel { name, supply_capacity }) => {
                    save_freeplay_from_client(client, output, &freeplay_save_source, &name, supply_capacity);
                    if let Err(error) = finish_rendered_worlds(&mut host) {
                        failed_window = Some(format!("native rendered frame completion: {error}"));
                        break 'battle;
                    }
                    if let Some(network) = &mut network {
                        if let Err(error) = network.issue_rendered_source_commands(
                            &mut host, rendered_delta, false,
                            input_trace.as_mut().map(|trace| (trace, rounds)),
                        ) {
                            failed_window = Some(format!("native rendered HiveMind timer: {error}"));
                            break 'battle;
                        }
                    }
                    continue;
                },
                Ok(bees_host::client::NativeClientAction::ChooseNewSquads) => {
                    user_closed=true;
                    restart_requested=true;
                    choose_new_squads=true;
                    break;
                },
                Ok(bees_host::client::NativeClientAction::SwitchSides {from_side}) => {
                    if !matches!(from_side,1|2) {
                        failed_window=Some("invalid FreePlay side switch".to_owned());
                    } else {
                        user_closed=true;
                        restart_requested=true;
                        choose_new_squads=true;
                        preferred_player_side=Some(3-from_side);
                    }
                    break;
                },
                Ok(bees_host::client::NativeClientAction::Restart) => {
                    // Abort the current play attempt through ordinary
                    // terminal cleanup, checkpoint and recorded-input
                    // finalization. No campaign awards are minted on quit.
                    // A fresh authored Level is constructed only after
                    // all of those obligations have settled.
                    user_closed = true;
                    restart_requested = true;
                    break;
                },
                Ok(bees_host::client::NativeClientAction::SwitchToFishTank) => {
                    user_closed = true;
                    restart_requested = true;
                    switch_to_fish_tank = true;
                    break;
                }
                Ok(bees_host::client::NativeClientAction::Quit) => { user_closed = true; break; },
                Err(error) => { failed_window = Some(format!("native window: {error}")); break; },
            }
        }
        // A two-sided dedicated match must have one authenticated, ready
        // commander from each side before its first physical tick. This
        // admission is transport-only; the original World, input trace,
        // source HiveMind clock and simulation checkpoint are unchanged.
        // A disconnected or recovered peer must reauthenticate and ready.
        // The remaining commander may explicitly concede while their
        // opponent is missing. It is recorded and applied through the
        // ordinary native player input path above. Allow the ONE World to
        // advance and produce its canonical terminal result and campaign
        // receipt; no synthetic network forfeit is needed.
        if remote_reconnect_waiting &&
            host.simulation().world(0).is_some_and(|world|
                world.state.combat.surrendered_side().is_some())
        {
            remote_reconnect_waiting = false;
        }
        if remote_lobby_waiting || remote_reconnect_waiting {
            // A returned commander resumes the exact checkpointed World
            // rather than racing a disconnected peer's physical decisions.
            // The incoming TCP seat is authenticated by the existing host
            // and all prior held-fire leases are retired normally.
            std::thread::sleep(Duration::from_millis(16));
            remote_deadline = Instant::now();
            continue 'battle;
        }
        // The dedicated LAN server has no local presentation tick.
        // While one or more connected story owners are reading the
        // briefing, keep polling its normal nonblocking network transport
        // but do not step a shadow World or change the fixed-step clock.
        if !view && remote_briefing_waiting {
            std::thread::sleep(Duration::from_millis(16));
            remote_deadline = Instant::now();
            continue 'battle;
        }
        // Authenticated remote commanders can pause the ONE playable
        // World. Keep polling sockets and local UI at the same boundary;
        // physics, HiveMind timers, replay rounds and the deterministic
        // simulation clock remain untouched until every vote is released.
        // Disconnect or World turnover clears that peer's vote in the
        // existing network reaper. Headless training never has a listener.
        let mut remote_single_step = false;
        if let Some(server) = remote.as_mut() {
            let world = host.simulation().world(0).expect("remote Level registered");
            if server.commander_paused(world.id, world.episode_revision()) {
                if server.take_paused_step() {
                    remote_single_step = true;
                } else {
                    if let Some(view) = host.render_world(0) {
                        server.broadcast_initial_if_pending(&view, client_bounds[0]);
                    }
                    std::thread::sleep(Duration::from_millis(16));
                    remote_deadline = Instant::now();
                    continue 'battle;
                }
            }
        }
        let until_update = config.model_updates.get(next_model_update)
            .filter(|item| item.at_round > rounds)
            .map_or(config.max_rounds, |item| item.at_round);
        // Treat at_round as the earliest eligibility point. Completing
        // the current episodes before reloading prevents mixed-model
        // evaluation outcomes, even if episodes have different lengths.
        let remaining = (config.max_rounds - rounds)
            .min(until_update - rounds);
        let source_pulse_limit = if let Some(network) = &mut network {
            if view { u64::MAX } else {
            let scheduling = network.issue_due_source_commands(&mut host)
                .and_then(|()| network.rounds_until_next_source_pulse(&host));
            match scheduling {
                Ok(limit) => limit,
                Err(error) => {
                    failed_window = Some(error.to_string());
                    break;
                }
            }
            }
        } else if let Some(replayer) = &mut replay_network {
            match replayer.issue_due(&mut host) {
                Ok(limit) => limit,
                Err(error) => {
                    failed_window = Some(format!("recorded HiveMind command timer: {error}"));
                    break;
                }
            }
        } else { u64::MAX };
        // Player traces require their bitwise checkpoints at exact 64-round
        // boundaries. A catch-up batch must not skip across one. All other
        // interactive rounds still run the ordinary fixed-step host pipeline.
        let checkpoint_limit = if input_trace.is_some() { 64 - rounds % 64 } else { u64::MAX };
        let count = nonzero(remaining.min(source_pulse_limit).min(checkpoint_limit)
            .min(u64::from(if remote_single_step || remote.is_some() { 1 }
                else if partially_ready { 1 }
                else if view || playback.is_some() { client_step_budget }
                else { window.get() })) as u32, "window")?;
        let selected_worlds = network.as_ref().filter(|_| partially_ready).map(|session|
            config.levels.iter().map(|level|
                session.setup_complete_levels.contains(&level.level_id)).collect::<Vec<_>>())
            .or_else(|| replay_network.as_ref().filter(|_| partially_ready).map(|session|
                config.levels.iter().map(|level|
                    session.setup_complete_levels.contains(&level.level_id)).collect::<Vec<_>>()));
        #[cfg(feature = "client")]
        if client.as_ref().is_some_and(|_| view) {
            for index in 0..host.simulation().world_count() {
                if selected_worlds.as_deref().is_some_and(|selected|
                    !selected.get(index).copied().unwrap_or(false)) { continue; }
                if let Err(error) = host.schedule_rendered_frame(index, count.get()) {
                    failed_window = Some(format!("native rendered frame scheduling: {error}"));
                    break 'battle;
                }
            }
        }
        let physical_result = if let Some(selected) = selected_worlds.as_deref() {
            if !view && playback.is_none() && physical_workers.get() > 1 && config.levels.len() > 1 {
                host.run_window_parallel_selected(count, delivery, physical_workers, selected)
            } else {
                #[cfg(feature = "client")]
                {
                    if let Some(client) = client.as_mut() {
                        let selected_world = client.selected_world();
                        host.run_window_selected_observing(count, delivery, selected, |simulation| {
                            if let (Some(world), Some(fixed_step_seconds)) = (
                                simulation.world(selected_world),
                                simulation.world_fixed_step_seconds(selected_world),
                            ) {
                                client.observe_playable_tick(
                                    world.id, world.episode_revision(), world.tick(), fixed_step_seconds,
                                    &world.state.combat, world.state.events.roster(),
                                    &world.state.metadata,
                                );
                            }
                        })
                    } else {
                        host.run_window_selected(count, delivery, selected)
                    }
                }
                #[cfg(not(feature = "client"))]
                { host.run_window_selected(count, delivery, selected) }
            }
        } else if !view && playback.is_none() &&
            physical_workers.get() > 1 && config.levels.len() > 1
        {
            host.run_window_parallel(count, delivery, physical_workers)
        } else {
            #[cfg(feature = "client")]
            {
                if let Some(client) = client.as_mut() {
                    let selected_world = client.selected_world();
                    host.run_window_observing(count, delivery, |simulation| {
                        if let (Some(world), Some(fixed_step_seconds)) = (
                            simulation.world(selected_world), simulation.world_fixed_step_seconds(selected_world),
                        ) {
                            client.observe_playable_tick(
                                world.id, world.episode_revision(), world.tick(), fixed_step_seconds,
                                &world.state.combat, world.state.events.roster(),
                                &world.state.metadata,
                            );
                        }
                    })
                } else {
                    host.run_window(count, delivery)
                }
            }
            #[cfg(not(feature = "client"))]
            {
                host.run_window(count, delivery)
            }
        };
        #[cfg(feature = "client")]
        if client.as_ref().is_some_and(|_| view) {
            if let Err(error) = finish_rendered_worlds(&mut host, selected_worlds.as_deref()) {
                failed_window = Some(format!("native rendered frame completion: {error}"));
                break;
            }
        }
        let counts = match physical_result {
            Ok(counts) => counts,
            Err(error) => {
                // The partial world/trajectory is never counted as a
                // successful window. Retain the cause, then use the same
                // authored cancellation path as a finite-budget stop.
                failed_window = Some(format!("{error:?}"));
                break;
            }
        };
        rounds += u64::from(counts.rounds);
        #[cfg(feature = "client")]
        if view {
            if let Some(network) = &mut network {
                if let Err(error) = network.issue_rendered_source_commands(
                    &mut host, rendered_source_timer_delta_seconds, true,
                    input_trace.as_mut().map(|trace| (trace, rounds)),
                ) {
                    failed_window = Some(format!("native rendered HiveMind timer: {error}"));
                    break 'battle;
                }
            }
        }
        if let Some(path) = fish_tank_unlock_path.filter(|_| view || remote.is_some()) {
            if let Some(live) = host.render_world(0) {
                use bees_gameplay::campaign_dialogue::CampaignObjectiveKind as Story;
                let pluto = matches!(live.campaign_objective,
                    Some(Story::PlutoAnomaly | Story::PlutoReinforcements |
                         Story::PlutoPushback | Story::PlutoEvacuation));
                // Source FishTankTrigger's 1800-second ScaledTimer runs in
                // Pluto I-IV only. Use actual fixed Level ticks, never idle
                // wall time, a paused UI, or cumulative separate battles.
                if pluto && live.terminal_result.is_none() && live.fixed_step_seconds > 0.0 &&
                    live.tick as f64 * f64::from(live.fixed_step_seconds) >=
                        1800.0 - f64::from(live.fixed_step_seconds) * 0.5
                {
                    match publish_fish_tank_unlock(path) {
                        Ok(()) => {
                            fish_tank_unlock_path = None;
                            println!("{}", json!({
                                "kind": "native_fish_tank_unlocked",
                                "campaign": mission.as_ref().map(|value| value.campaign_id),
                                "tick": live.tick,
                                "source": "pluto_campaign_playtime",
                            }));
                            #[cfg(feature = "client")]
                            if let Some(client) = client.as_mut() {
                                if remote.is_none() && mission.is_some_and(|mission|
                                    mission.fish_tank_target.is_some())
                                {
                                    client.offer_fish_tank();
                                } else {
                                    client.report_move("Fish Tank unlocked");
                                }
                            }
                        }
                        Err(error) => {
                            failed_window = Some(format!(
                                "persist original Fish Tank unlock: {error}"));
                            break;
                        }
                    }
                }
            }
        }
        if let Some(server) = &mut remote {
            // Only delivered episode terminals contribute to spectator
            // scores. The canonical sink already deduplicates revisions,
            // even after a host crash and recovery.
            if let Err(error) = server.refresh_spectator_series_results(
                host.sink_mut().measurements(),
            ) {
                failed_window = Some(format!(
                    "Fish Tank committed results: {error}"
                ));
                break;
            }
            if let Some(world) = host.render_world(0) {
                server.broadcast(&world, client_bounds[0]);
            }
        }
        // An interactive remote host is real-time. Ordinary headless PPO
        // remains unpaced and never constructs or polls this socket.
        if !view {
            if let Some(interval) = remote_step_interval {
                // Unity's GameMenus.ChangeGameSpeed updates the host's
                // wall-clock pacing, not the canonical CombatWorld dt.
                // Every remote commander sees the same physical tick,
                // independent of which authenticated seat changed speed.
                let interval = remote.as_ref()
                    .and_then(|server|server.game_speed_override())
                    .and_then(|index|remote_speed_intervals.get(usize::from(index)))
                    .copied().unwrap_or(interval);
                remote_deadline += interval;
                let now = Instant::now();
                if remote_deadline > now {
                    std::thread::sleep(remote_deadline - now);
                } else if now.duration_since(remote_deadline) > interval * 4 {
                    remote_deadline = now;
                }
            }
        }
        #[cfg(feature = "client")]
        if let Some(client) = &mut client {
            client.commit_steps(counts.rounds, client_step_interval_by_level[client.selected_world()]);
        }
        successful_world_steps += counts.world_steps as u64;
        successful_policy_rows += counts.policy_rows as u64;
        admission_snapshot_rows += counts.admission_snapshot_rows as u64;
        admission_snapshot_frames += counts.admission_snapshot_frames as u64;
        retirement_snapshot_rows += counts.retirement_snapshot_rows as u64;
        retirement_snapshot_frames += counts.retirement_snapshot_frames as u64;
        policy_boundary_capture_nanos += counts.policy_boundary_capture_nanos;
        parallel_physics_rounds += u64::from(counts.parallel_physics_rounds);
        parallel_physics_direct_rounds +=
            u64::from(counts.parallel_physics_direct_rounds);
        stage_id_serialized_rounds += u64::from(counts.parallel_stage_id_serialized_rounds);
        stage_id_serialized_arenas += counts.parallel_stage_id_serialized_arenas as u64;
        peak_parallel_physics_workers = peak_parallel_physics_workers
            .max(counts.parallel_physics_max_workers);
        parallel_physics_worker_nanos += counts.parallel_physics_worker_nanos;
        // Pause completed worlds while the slowest active arena reaches
        // the same model-change boundary. A physical episode must never
        // contribute a partially old/partially new benchmark result.
        let completion = (|| -> io::Result<bool> {
            let mut all_finished = true;
            for index in 0..config.levels.len() {
                let world = host.simulation().world(index)
                    .ok_or_else(|| invalid("registered Level disappeared"))?;
                if world.state.events.was_aborted() || world.is_failed() ||
                    world.state.events.is_failed()
                {
                    return Err(invalid("failed or aborted world cannot satisfy a model boundary"));
                }
                if !world.state.events.completed() {
                    all_finished = false;
                    continue;
                }
                let revision = world.episode_revision();
                if counted_revisions[index] != Some(revision) {
                    if completed_episodes[index] >= config.episodes_per_world {
                        return Err(invalid("world exceeded its configured episode budget"));
                    }
                    // Copy while the immutable World borrow is live.
                    // Host terminal capture below needs a mutable sink.
                    let borders = world.state.combat.map_border_measurements();
                    if policy_capture.is_some() {
                        let (id, tick) = (world.id, world.tick());
                        let observations = host.terminal_observations(index)
                            .map_err(|error| contextual("terminal policy observations", error))?;
                        host.sink_mut().capture_terminal_policy(id, revision, tick, &observations)?;
                    }
                    map_border_entries += borders.ship_entries;
                    map_border_movement_stops += borders.movement_stops;
                    map_border_override_skips += borders.override_skips;
                    map_border_lethal_hits += borders.lethal_hits;
                    map_border_lethal_kills += borders.lethal_kills;
                    map_border_confinement_corrections +=
                        borders.confinement_position_corrections;
                    map_border_velocity_clamps += borders.confinement_velocity_clamps;
                    map_border_unfittable += borders.confinement_unfittable_hulls;
                    map_border_missing_profiles += borders.confinement_missing_profiles;
                    completed_episodes[index] += 1;
                    counted_revisions[index] = Some(revision);
                }
            }
            Ok(all_finished)
        })();
        let all_finished = match completion {
            Ok(value) => value,
            Err(error) => {
                failed_window = Some(format!("episode accounting: {error}"));
                break;
            }
        };
        let update_due = config.model_updates.get(next_model_update)
            .is_some_and(|item| rounds >= item.at_round);
        if update_due && all_finished {
            if rounds == config.max_rounds {
                failed_window = Some(
                    "scheduled model change reached episode boundary only at the exhausted run budget".into(),
                );
                break;
            }
            if completed_episodes.iter().all(|&finished|
                finished >= config.episodes_per_world
            ) {
                failed_window = Some(format!(
                    "model update requested at round {rounds} but no future episodes remain",
                ));
                break;
            }
            // An overrun may have crossed another scheduled threshold
            // while slower worlds finished. Never claim an intermediate
            // checkpoint was meaningfully evaluated when it ran zero
            // simulated rounds.
            if config.model_updates.get(next_model_update + 1)
                .is_some_and(|item| rounds >= item.at_round)
            {
                failed_window = Some(format!(
                    "model schedule thresholds crossed before an episode boundary at round {rounds}",
                ));
                break;
            }
            let update = &config.model_updates[next_model_update];
            let previous_generation = host.model_mut().model_generation();
            let evaluation_before_update =
                host.sink_mut().measurements().clone();
            let completed_segment = match evaluation_before_update
                .delta_since(&segment_baseline)
            {
                Some(segment) => segment,
                None => {
                    failed_window = Some("durable evaluation counters regressed".into());
                    break;
                }
            };
            match host.model_mut().reload_manifest(
                &resolve(root, &update.manifest),
            ) {
                Ok(generation) => {
                    let manifest_sha256 =
                        host.model_mut().model_manifest_sha256();
                    let segment_mean =
                        completed_segment.mean_episode_seconds();
                    println!("{}", json!({
                        "kind": "policy_segment",
                        "run_id": config.run_id,
                        "policy_generation": segment_generation,
                        "policy_manifest_sha256": segment_manifest_sha256,
                        "from_round": segment_start_round,
                        "through_round": rounds,
                        "evaluation": completed_segment,
                        "mean_episode_seconds": segment_mean,
                    }));
                    println!("{}", json!({
                        "kind": "policy_updated",
                        "run_id": config.run_id,
                        "requested_round": update.at_round,
                        "rounds": rounds,
                        "previous_policy_generation": previous_generation,
                        "policy_generation": generation,
                        "policy_manifest_sha256": manifest_sha256,
                        "evaluation_before_update": evaluation_before_update,
                        "manifest": update.manifest,
                        "policy_reload_measurements": host.model_mut().policy_reload_measurements(),
                    }));
                    segment_baseline = evaluation_before_update;
                    segment_start_round = rounds;
                    segment_generation = generation;
                    segment_manifest_sha256 = manifest_sha256;
                    next_model_update += 1;
                }
                Err(error) => {
                    failed_window = Some(format!(
                        "scheduled policy update at episode boundary round {rounds}: {error:?}"
                    ));
                    break;
                }
            }
        }
        let holding_for_update = update_due && !all_finished;
        // The reset is independently guarded by the normal episode
        // delivery barrier. No completed world may be reset while its
        // peers are still finishing a checkpoint transition.
        let recycling = (|| -> io::Result<usize> {
            let mut recycled = 0usize;
            for (index, level) in config.levels.iter().enumerate() {
                let finished = host.simulation().world(index)
                    .ok_or_else(|| invalid("registered Level disappeared"))?
                    .state.events.completed();
                if !finished ||
                    holding_for_update ||
                    completed_episodes[index] >= config.episodes_per_world ||
                    rounds == config.max_rounds
                {
                    continue;
                }
                let started = Instant::now();
                let mut scene = source_scene_templates[index].as_ref().clone();
                recycled_template_clone_count += 1;
                recycled_template_clone_wall += started.elapsed();
                // Replaying an authored template creates new real Stage
                // squad lifetimes, not aliases of retired pooled wrappers.
                let mut remapped = HashMap::new();
                for squad in &mut scene.source_squads {
                    let item_id = take_stage_item_id(&next_id)
                        .ok_or_else(|| invalid("Stage squad identities exhausted"))?;
                    remapped.insert(squad.item_id, item_id);
                    squad.item_id = item_id;
                }
                // Every recycled episode uses fresh shared Stage IDs,
                // including native scene-embedded mission references.
                // Only the per-episode clone changes; the reusable source
                // template retains its original authored identities.
                scene.remap_native_mission_squad_ids(&remapped);
                scene.set_native_campaign_dialogue(level.campaign_dialogue);
                let seed = level.episode_seed(completed_episodes[index]);
                let environment_seed = environment_randoms[index]
                    .next(i32::MAX as u32) as i32;
                if let Some(group) = &level.groups {
                    bind_group_routes(
                        &mut scene, group, completed_episodes[index], false,
                        seed,
                    )?;
                }
                let setup = make_setup(
                    &config, level, &assets, period, Arc::clone(&next_id), seed,
                    completed_episodes[index], environment_seed,
                    source_sides[index], &remapped,
                )?;
                let authored = scene.into_exported_policy_only_level(setup)
                    .map_err(|error| contextual("replayed Level source", error))?;
                let old_world = host.simulation().world(index)
                    .ok_or_else(|| invalid("recycled world disappeared"))?;
                let prior_reinforcements = old_world.state.events.reinforcement_arrivals();
                let prior_idle_ticks = old_world.state.metadata.reinforcement_idle_ticks_skipped;
                let prior_wakeup_scans = old_world.state.metadata.reinforcement_wakeup_scans;
                let prior_queens = old_world.state.metadata.queen_controller_measurements;
                let mut replacement = assets.build_level_with_stage_pools(
                    authored, &old_world.state.combat,
                )
                    .map_err(|error| contextual("replayed Level assembly", error))?
                    .state;
                if let Some(workers) = navigation_workers {
                    replacement.metadata.enable_navigation_workers(workers)
                        .map_err(|error| contextual("episode navigation worker startup", error))?;
                }
                host.reset_world(index, seed, replacement)
                    .map_err(|error| contextual("guarded Level reset", error))?;
                // Count only a successful ownership transfer. If reset
                // fails, the original world remains the current snapshot;
                // merging it before reset would double-count at finalization.
                past_reinforcement_arrivals.merge(prior_reinforcements);
                past_reinforcement_idle_ticks_skipped += prior_idle_ticks;
                past_reinforcement_wakeup_scans += prior_wakeup_scans;
                past_queen_controllers.merge(prior_queens);
                bind_evaluation_episode(
                    &mut host, index, level, seed, &source_digests[index],
                    &gameplay_digest, completed_episodes[index], config.decision_period,
                )?;
                recycled += 1;
            }
            Ok(recycled)
        })();
        let recycled = match recycling {
            Ok(recycled) => recycled,
            Err(error) => {
                failed_window = Some(format!("episode turnover: {error}"));
                break;
            }
        };
        if rounds >= next_status_round || counts.stopped_with_no_live_worlds {
        next_status_round = rounds.saturating_add(status_every_rounds);
        let evaluation = host.sink_mut().measurements().clone();
        let mean_episode_seconds = evaluation.mean_episode_seconds();
        match host.sample_status() {
            Ok(Some(status)) => println!("{}", json!({
                "kind": "interval",
                "run_id": config.run_id,
                "rounds": rounds,
                "policy_generation": host.model_mut().model_generation(),
                "policy_manifest_sha256": host.model_mut().model_manifest_sha256(),
                "model_updates_applied": next_model_update,
                "next_model_update_at_round": config.model_updates
                    .get(next_model_update).map(|item| item.at_round),
                "awaiting_clean_episode_boundary": holding_for_update,
                "completed_episodes": completed_episodes.iter()
                    .map(|&count| u64::from(count)).sum::<u64>(),
                "evaluation": evaluation,
                "mean_episode_seconds": mean_episode_seconds,
                "metrics": status,
            })),
            Ok(None) => {},
            Err(error) => {
                failed_window = Some(format!(
                    "native host status after window: {error:?}"
                ));
                break;
            }
        }
        }
        if counts.stopped_with_no_live_worlds && holding_for_update {
            failed_window = Some(
                "model boundary has no active worlds but still lacks a completed episode".into(),
            );
            break;
        }
        if counts.stopped_with_no_live_worlds && recycled == 0 {
            // The final completed episode has no next loop iteration.
            // Commit that same terminal Level/journal/cursor boundary before
            // the immutable run receipt is assembled.
            if let Some(file) = &host_checkpoint_file {
                if host.connection_mut().connection().pending_request_count() == 0 {
                    if let Some(server) = &mut remote {
                        server.record_input_checkpoint(pending_remote_successes.len());
                    }
                    let saved = capture_native_progress!()?;
                    if let Err(error) = host.persist_recovery_checkpoint_with_launcher(file, saved) {
                        failed_window = Some(format!(
                            "native terminal host checkpoint could not be committed: {error:?}"
                        ));
                    } else if let Err(error) = file.persist_progress(&checkpoint_dashboard_progress!()) {
                        failed_window = Some(format!(
                            "native terminal Hub progress could not be persisted: {error:?}"
                        ));
                    } else {
                        checkpointed_round = Some(rounds);
                        // A completed Level has no next loop iteration.
                        // Its final, accepted remote player commands still
                        // need the same checkpoint-before-ACK guarantee.
                        if let Some(server) = &mut remote {
                            for (peer, request, feedback) in pending_remote_successes.drain(..) {
                                server.reply(peer, request, Ok(feedback));
                            }
                        }
                        #[cfg(feature = "client")]
                        if let Some(client) = &mut client {
                            if let Some(feedback) = pending_local_feedback.take() {
                                client.report_move(feedback);
                            }
                        }
                    }
                }
            }
            break;
        }
    }

    // The last physical world_state includes the source winner, objective
    // result and timeout. A headless multiplayer host stops ticking as soon
    // as that episode finishes, so explicitly drain the existing socket
    // queue before finalizing the immutable campaign/battle receipt.
    if failed_window.is_none() && !user_closed {
        if let Some(server) = &mut remote {
            if host.simulation().world(0)
                .is_some_and(|world| world.state.events.completed())
            {
                server.drain_terminal_output(std::time::Duration::from_millis(350));
            }
        }
    }

    if failed_window.is_none() && !user_closed && playback.as_ref().is_some_and(|trace|
        rounds != trace.end_round || !trace.actions.is_empty() ||
        !trace.checkpoints.is_empty()
    ) {
        failed_window = Some(format!("player trace ended at a different round than the battle ({rounds})"));
    }

    if failed_window.is_none() && next_model_update < config.model_updates.len() {
        failed_window = Some(format!(
            "{} scheduled policy updates were not reached before the run ended",
            config.model_updates.len() - next_model_update,
        ));
    }

    // A finite run budget is an intentional stop, NEVER a fake terminal
    // win or a completed PPO episode. Durable EpisodeAborted notifications
    // explicitly mark partial trajectories as unusable for learning.
    let count = host.simulation().world_count();
    // Fingerprint each Level once at the original execution boundary,
    // BEFORE finite-budget cancellation/abort notifications can alter
    // runtime state. This is opt-in summary output, not simulation work.
    // The exact same bitwise physical-world signature is used by replay.
    let final_gameplay_worlds = summary.as_ref().map(|_| {
        (0..count).filter_map(|index| {
            let world = host.simulation().world(index)?;
            Some(json!({
                "world_id": world.id.0,
                "episode_revision": world.episode_revision(),
                "tick": world.tick(),
                "sha256": gameplay_world_sha256(
                    world.id, world.episode_revision(), world.tick(),
                    &world.state.combat, world.state.events.roster(),
                    world.state.events.commands(), &world.state.metadata,
                ),
            }))
        }).collect::<Vec<_>>()
    });
    let final_physical_worlds = summary.as_ref().map(|_| {
        (0..count).filter_map(|index| {
            let world = host.simulation().world(index)?;
            Some(json!({
                "world_id": world.id.0,
                "episode_revision": world.episode_revision(),
                "tick": world.tick(),
                "sha256": physical_world_sha256(
                    world.id, world.episode_revision(), world.tick(),
                    &world.state.combat,
                ),
            }))
        }).collect::<Vec<_>>()
    });
    let movement_cast_workloads = summary.as_ref().map(|_| {
        (0..count).filter_map(|index| {
            let world = host.simulation().world(index)?;
            Some(json!({
                "world_id": world.id.0,
                "episode_revision": world.episode_revision(),
                "tick": world.tick(),
                "measurements": world.state.combat.movement_cast_measurements(),
            }))
        }).collect::<Vec<_>>()
    });
    // A trace must cover the physical state of EVERY Level at its final
    // execution boundary, even when the game quits between the sampled
    // 64-round checkpoints. No gameplay owner is modified here.
    // Match the v4 reader contract before finite-budget cancellation.
    if let Some(trace) = &mut input_trace {
        if last_physical_checkpoint_round != Some(rounds) {
            for index in 0..count {
                if let Err(error) = writeln!(trace, "{}",
                    replay_world_checkpoint(&host, index, rounds)) {
                    failed_window.get_or_insert_with(||
                        format!("recording final native physical checkpoint: {error}")
                    );
                    break;
                }
                recorded_physical_checkpoints += 1;
            }
            // The final sample is useful even if later campaign, policy
            // recorder or notification finalization fails. Commit its
            // complete write before changing the Level's stop/abort state.
            let started = Instant::now();
            let synced = trace.sync_data();
            trace_checkpoint_sync_wall_seconds += started.elapsed().as_secs_f64();
            trace_checkpoint_syncs += 1;
            if let Err(error) = synced {
                failed_window.get_or_insert_with(||
                    format!("persisting final native physical checkpoint: {error}")
                );
            } else {
                last_physical_checkpoint_round = Some(rounds);
            }
        }
    }
    let finalization_start = Instant::now();
    let mut cleanup_errors = Vec::new();
    if failed_window.is_none() && !user_closed {
        if let Some((actions, _)) = &mut host.model_mut().playback {
            if let Err(error) = actions.finish() {
                failed_window = Some(format!("policy action playback: {error}"));
            }
        }
    }
    // Finish resident model actions before durable run finalization, but
    // do not certify the player trace yet. The replay library accepts a
    // final trace footer as proof of a complete battle: writing it before
    // notification/network cleanup or the campaign summary could publish
    // a replay for an unsuccessful or uncommitted session.
    let policy_actions_sha256 = if input_trace.is_some() {
        host.model_mut().recorder.take().and_then(|recorder| {
            match recorder.finish() {
                Ok(digest) => Some(digest),
                Err(error) => {
                    let message = format!("policy action trace: {error}");
                    failed_window.get_or_insert_with(|| message.clone());
                    cleanup_errors.push(message);
                    None
                }
            }
        })
    } else { None };
    if let Some(path) = &capture {
        // Captures are diagnostic output, never a replacement world or model
        // input. Failure joins cleanup reporting so live Levels still retire.
        let captured = (|| -> io::Result<()> {
            #[cfg(feature = "client")]
            let index = client.as_ref().map_or(0, |client| client.selected_world());
            #[cfg(not(feature = "client"))]
            let index = 0;
            let current = host.render_world(index)
                .ok_or_else(|| invalid("capture Level disappeared"))?;
            let mut renderer = NativeSoftwareRenderer::new(1100, 760, client_bounds[index])?;
            let counts = renderer.render(&current, client_bounds[index]);
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
            renderer.write_ppm(&mut file)?;
            file.sync_all()?;
            println!("{}", json!({ "kind": "frame_capture", "run_id": config.run_id,
                "world_id": current.world_id.0, "episode_revision": current.episode_revision,
                "tick": current.tick, "path": path, "entities": counts }));
            Ok(())
        })();
        if let Err(error) = captured { cleanup_errors.push(format!("frame capture: {error}")); }
    }
    for index in 0..count {
        let Some(world) = host.simulation().world(index) else {
            cleanup_errors.push(format!("world {index}: disappeared"));
            continue;
        };
        if world.state.events.was_aborted() ||
            world.state.events.completed() {
            continue;
        }
        let kind = if world.is_failed() || world.state.events.is_failed() {
            NativeLevelStopKind::AbortFailed
        } else {
            NativeLevelStopKind::CancelLive
        };
        if let Err(error) = host.stop_world(index, kind) {
            cleanup_errors.push(format!(
                "world {index} final stop/delivery: {error:?}"
            ));
        }
    }
    if let Err(error) = host.sink_mut().sync() {
        cleanup_errors.push(format!("final notification sync: {error}"));
    }
    let mut socket_flush_timed_out = false;
    let mut socket_close_confirmed = false;
    if let Some(network) = &mut network {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(u64::from(network.flush_seconds));
        while failed_window.is_none() && cleanup_errors.is_empty() {
            let connection = host.connection_mut();
            if network.next_level == network.levels.len() &&
                connection.pending_store_hashes()
                    .map_err(|error| contextual("final pending outcomes", error))?.is_empty() &&
                connection.connection().pending_request_count() == 0
            {
                break;
            }
            if std::time::Instant::now() >= deadline { socket_flush_timed_out = true; break; }
            if let Err(error) = network.poll(&mut host, None) {
                cleanup_errors.push(error.to_string());
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // A bounded wait ending is not an acknowledgement. All remaining
        // original hashes stay in the checkpoint for a later connection.
        if failed_window.is_none() && cleanup_errors.is_empty() && !socket_flush_timed_out {
            match network.worker.request_close() {
                Ok(()) => {
                    while !network.worker.closed() && std::time::Instant::now() < deadline {
                        if let Err(error) = network.poll(&mut host, None) {
                            cleanup_errors.push(format!("HiveMind socket close: {error}"));
                            break;
                        }
                        if !network.worker.closed() {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                    socket_close_confirmed = network.worker.closed();
                }
                Err(error) => cleanup_errors.push(format!("HiveMind socket close request: {error:?}")),
            }
        }
    }
    let status = host.runtime_status()
        .map_err(|error| contextual("final native host status", error))?;
    // A StoreCommands 409 commits its valid rows but retains the exact
    // stale reservations in the checkpoint for explicit reconciliation.
    // Surface that existing ledger in the durable run receipt so an
    // operator can identify the original Hash/OutcomeIds without replaying
    // the already-committed batch or guessing from a backlog count.
    let (pending_store_hashes, pending_store_reconciliation) = {
        let connection = host.connection_mut();
        // Retryable submissions and terminal 409 records are distinct.
        // Both sets of original request Hashes are machine-owned recovery
        // data; neither may be silently counted as successful settlement.
        let pending = connection.pending_store_hashes()
            .map_err(|error| contextual("final pending StoreCommands", error))?;
        let hashes = connection.reconciliation_hashes()
            .map_err(|error| contextual("final StoreCommands reconciliation", error))?;
        let mut records = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let stale_ids = connection.stale_reconciliation_ids(hash)
                .map_err(|error| contextual("final stale reservations", error))?
                .ok_or_else(|| invalid("StoreCommands reconciliation lost its reservation IDs"))?;
            records.push(json!({
                "request_hash": hash,
                "stale_outcome_ids": stale_ids,
            }));
        }
        (pending, records)
    };
    if pending_store_hashes.len() != status.pending_store_commands ||
        pending_store_reconciliation.len() != status.pending_store_reconciliations
    {
        return Err(invalid("final StoreCommands gauges disagree with the durable connection ledger").into());
    }
    let evaluation = host.sink_mut().measurements().clone();
    let mean_episode_seconds = evaluation.mean_episode_seconds();
    let final_segment = evaluation.delta_since(&segment_baseline);
    let final_segment_mean = final_segment.as_ref()
        .and_then(|segment| segment.mean_episode_seconds());
    if final_segment.is_none() && failed_window.is_none() {
        failed_window = Some("durable evaluation counters regressed".into());
    }
    let mut captured_policy_rows = None;
    if failed_window.is_none() && cleanup_errors.is_empty()
        && completed_episodes.iter().all(|&finished| finished == config.episodes_per_world)
    {
        match host.sink_mut().finish_policy_capture(successful_policy_rows) {
            Ok(rows) => captured_policy_rows = rows,
            Err(error) => cleanup_errors.push(format!("policy capture finalization: {error}")),
        }
    }
    let policy_generation = host.model_mut().model_generation();
    let policy_manifest_sha256 = host.model_mut().model_manifest_sha256();
    let captured_checkpoints = recorded_physical_checkpoints;
    let resident_policy_exit_clean = host.model_mut().resident.take().map(|resident| {
        if failed_window.is_none() && cleanup_errors.is_empty() {
            resident.finish(std::time::Duration::from_secs(2))
        } else {
            drop(resident);
            false
        }
    });
    let run_end = Instant::now();
    let wall_seconds = prior_wall_seconds + run_end.duration_since(run_start).as_secs_f64();
    let execution_wall_seconds = prior_execution_seconds +
        finalization_start.duration_since(execution_start).as_secs_f64();
    let rate = |count: u64, seconds: f64| {
        (seconds > 0.0).then(|| count as f64 / seconds)
    };
    let mut campaign_outcome = mission.filter(|_| replay_inputs.is_none() && !user_closed &&
        failed_window.is_none() && cleanup_errors.is_empty() && completed_episodes == [1])
        .and_then(|mission| {
            let finalized = host.simulation().world(0)?
                .state.events.latest_finalized_episode()?;
            let result = finalized.result;
            // The exact gameplay episode already identified the physical
            // mission outcome. Campaign progression must not reinterpret
            // a mere opponent elimination as a successful extraction.
            // Ordinary elimination battles retain their historical meaning.
            let mission_success = result.winner_side == mission.player_side &&
                finalized.mission.is_none_or(|objective|
                    objective.completed ==
                        (objective.objective_side == mission.player_side));
            // The authored Pluto IV evacuation awards hulls according to
            // how many five-second evacuations completed before the real
            // HumanTarget defense ended. Its single shared survival clock
            // also drives playable combat, terminal outcome and RL rewards.
            let evacuated_personnel = mission.evacuation_rewards.then(|| {
                let status = host.simulation().world(0)
                    .expect("finalized campaign World")
                    .state.events.survival_status()
                    .expect("evacuation campaign requires armed physical survival");
                (status.elapsed_seconds / 5.0).floor().clamp(0.0, 60.0) as u32
            });
            let awarded_ships = if let Some(evacuated) = evacuated_personnel {
                let mut awarded = HashMap::<u8, u32>::new();
                mission.victory_grants.iter().copied().filter(|ship| {
                    let count = awarded.entry(ship.ship_type).or_default();
                    if *count >= battle_catalog::pluto_evacuation_reward_count(
                        ship.ship_type, evacuated,
                    ) { return false; }
                    *count += 1;
                    true
                }).collect()
            } else if mission_success || mission.grants_on_finished {
                mission.victory_grants.to_vec()
            } else { Vec::new() };
            Some(CampaignOutcome {
                campaign_id: mission.campaign_id.to_owned(), mission_id: mission.mission_id.to_owned(),
                player_side: mission.player_side, winner_side: result.winner_side,
                mission_success: Some(mission_success),
                evacuated_personnel,
                carrier_reward_suppressed: mission_success && mission.carrier_reward_suppression,
                awarded_ships,
                defeat_salvage_ships: Vec::new(),
                awarded_squads: if mission_success || mission.grants_on_finished {
                    mission.victory_squads.to_vec()
                } else { Vec::new() },
                // The original Neptune3Ending destroys Factories only
                // when the opposing faction wins, not for an incomplete
                // objective, timeout or a neutral no-winner result.
                retired_fleet_ids: if result.winner_side != 3 - mission.player_side {
                    Vec::new()
                } else {
                    let mut ids = defeat_retirement_ids.iter().copied().collect::<Vec<_>>();
                    ids.sort_unstable();
                    ids
                },
            })
        });
    // RecordStats and CollectMinedMineralsForPlayer are independent source
    // mission actions. Read both from the SAME Level-owned FleetShip mining
    // ledger, but never invent career combat statistics when RecordStats
    // is disabled. No training tick pays for this terminal-only projection.
    // Transient minions and unrelated factions never contribute account TSV.
    let record_fleet_stats = mission.is_some_and(|value| value.record_fleet_stats);
    let banking_side = mission.zip(campaign_outcome.as_ref())
        .filter(|(mission, outcome)|
            outcome.banks_minerals(mission.bank_player_minerals, mission.bank_on_finished))
        .map(|(mission, _)| mission.player_side);
    let mut banked_minerals = 0_u64;
    let mut campaign_casualty_slots = BTreeMap::new();
    let campaign_fleet = if campaign_outcome.is_some() &&
        mission.is_some_and(|value| value.record_fleet_stats || value.bank_player_minerals)
    {
        let state = &host.simulation().world(0)
            .ok_or_else(|| invalid("completed campaign World is unavailable"))?.state;
        let mut seen = HashSet::new();
        let mut fleet = Vec::new();
        for ship in state.combat.ships() {
            let Some(value) = state.metadata.fleet.get(ship.entity_id) else { continue };
            if !value.has_persistent_fleet_value { continue; }
            // A persistent FleetShip ID is not its transient combat entity ID.
            let fleet_ship_id = state.combat.ship_fleet_identity(ship.entity_id)
                .ok_or_else(|| invalid("persistent ship lacks its authored FleetShip identity"))?;
            if fleet_ship_id <= 0 || !seen.insert(fleet_ship_id) {
                return Err(invalid("duplicate or invalid persistent FleetShip in completed campaign").into());
            }
            let killed = state.metadata.fleet.was_killed(ship.entity_id);
            if banking_side == Some(ship.side) && !killed {
                banked_minerals = banked_minerals.checked_add(
                    u64::try_from(value.minerals_mined_this_level)
                        .map_err(|_| invalid("negative mined mineral balance"))?
                ).ok_or_else(|| invalid("banked campaign mineral overflow"))?;
            }
            if record_fleet_stats {
                if killed {
                    if let Some(slot) = starting_fleet_slots.get(&fleet_ship_id) {
                        campaign_casualty_slots.insert(fleet_ship_id, *slot);
                    }
                }
                fleet.push(CampaignFleetShipOutcome {
                    fleet_ship_id, side: ship.side,
                    ship_type: Some(ship.ship_type),
                    minerals_mined_this_level: value.minerals_mined_this_level,
                    is_dead: Some(killed),
                    combat: state.metadata.fleet.combat_stats(ship.entity_id),
                });
            }
        }
        if record_fleet_stats {
            fleet.sort_unstable_by_key(|ship| ship.fleet_ship_id);
        }
        Some(fleet)
    } else if campaign_outcome.is_some() {
        // Explicitly empty: the authored campaign Stage did not record
        // persistent fleet statistics or bank minerals.
        Some(Vec::new())
    } else { None };
    // Source Neptune1Ending: on any non-player victory, each surviving Bee
    // FleetShip contributes its actual MineralsMinedThisLevel (the death
    // path already retired destroyed ships' credit). Spend that TSV in
    // source order: Bumblebee, Leafcutter, then Hornet. The hulls enter
    // the existing career reserve and are never spawned in this battle.
    if let (Some(mission), Some(outcome)) = (mission, campaign_outcome.as_mut()) {
        if let Some(prices) = mission.defeat_salvage_prices {
            if outcome.winner_side != mission.player_side {
                let fleet = campaign_fleet.as_deref()
                    .ok_or_else(|| invalid("Neptune salvage needs the terminal FleetShip ledger"))?;
                let mut mined = battle_catalog::surviving_fleet_minerals(fleet, 3 - mission.player_side)?;
                let first_id = mission.defeat_salvage_first_id.filter(|id| *id > 0)
                    .ok_or_else(|| invalid("Neptune salvage has no valid frozen FleetShip ID"))?;
                // Older interrupted battles reserved against career history
                // alone. Their terminal fleet still gives an exact lower
                // bound that avoids reviving a deployed ship under its ID.
                let last_deployed_id = fleet.last()
                    .map_or(0, |ship| ship.fleet_ship_id);
                let mut last_id = (first_id - 1).max(last_deployed_id);
                for (ship_type, price) in [(3_u8, prices[0]), (16, prices[1]), (15, prices[2])] {
                    if price == 0 { return Err(invalid("Neptune salvage TSV must be positive").into()); }
                    let count = mined / price;
                    mined %= price;
                    if count > 32768 ||
                        outcome.defeat_salvage_ships.len()
                            .checked_add(count as usize).is_none_or(|total| total > 32768)
                    {
                        return Err(invalid("Neptune salvage exceeds bounded reserve size").into());
                    }
                    for _ in 0..count {
                        last_id = last_id.checked_add(1).ok_or_else(||
                            invalid("Neptune salvage FleetShip IDs exhausted"))?;
                        outcome.defeat_salvage_ships.push(NativePurchasedShip {
                            fleet_ship_id: last_id, saved_squad_id: 0,
                            ship_type, price_tsv: price,
                        });
                    }
                }
            }
        }
    }
    // Saved-squad career stats are derived from exactly the same verified
    // FleetShip outcomes. This does not create a second damage, death or
    // mining ledger in the host, and never mistakes Stage ItemIds for
    // identities that survive the next mission.
    let campaign_squads = if let Some(fleet) = &campaign_fleet {
        let by_id = fleet.iter().map(|ship| (ship.fleet_ship_id, ship))
            .collect::<HashMap<_, _>>();
        let mut squads = Vec::with_capacity(saved_squad_sources.len());
        for source in &saved_squad_sources {
            // A timed/cue wave can remain reserved when a mission ends.
            // Such a squad never entered Level.State and has no battle
            // receipt or losses. Require atomic admission: missing initial
            // members and partial deferred squads remain hard errors.
            let admitted = source.fleet_ship_ids.iter()
                .filter(|id| by_id.contains_key(*id)).count();
            if source.deferred && admitted == 0 { continue; }
            if admitted != source.fleet_ship_ids.len() {
                return Err(invalid("incomplete physical admission for recorded SavedSquad").into());
            }
            let mut outcome = CampaignSquadOutcome {
                saved_squad_id: source.saved_squad_id,
                side: source.side,
                ships_deployed: source.fleet_ship_ids.len() as u64,
                ships_lost: 0, damage_done: 0, damage_received: 0, kills: 0,
            };
            for fleet_id in &source.fleet_ship_ids {
                let ship = by_id.get(fleet_id).ok_or_else(||
                    invalid("a recorded saved squad member lacks a finalized FleetShip outcome"))?;
                if ship.side != source.side {
                    return Err(invalid("saved squad side changed during battle").into());
                }
                if ship.is_dead == Some(true) {
                    outcome.ships_lost += 1;
                }
                if let Some(combat) = ship.combat {
                    outcome.damage_done = outcome.damage_done
                        .checked_add(combat.enemy_tsv_damage_done)
                        .ok_or_else(|| invalid("saved squad damage overflow"))?;
                    outcome.damage_received = outcome.damage_received
                        .checked_add(combat.tsv_damage_received)
                        .ok_or_else(|| invalid("saved squad damage overflow"))?;
                    outcome.kills = outcome.kills
                        .checked_add(combat.source_kills
                            .unwrap_or(combat.attributed_enemy_kills))
                        .ok_or_else(|| invalid("saved squad kill count overflow"))?;
                }
            }
            squads.push(outcome);
        }
        squads.sort_unstable_by_key(|row| row.saved_squad_id);
        Some(squads)
    } else { None };
    // Source mining credit is the sum of surviving FleetShip cargo from
    // the real Level, regardless of whether the authored mission credits
    // it on a completed defeat or only on a victory. No duplicate economy.
    let campaign_banked_minerals = if campaign_outcome.is_some() &&
        mission.is_some_and(|value| value.bank_player_minerals) {
        Some(banked_minerals)
    } else { None };
    // Source CampaignScore gains the real Level's signed combat score;
    // only the mining stages also credit their surviving ships' banked TSV.
    // Read the SAME checkpointed Level ledger as the career/TSV outcome,
    // never infer a score from career ship histories or training rewards.
    let campaign_score_delta = if let Some(mission) = mission.filter(|_|
        campaign_outcome.is_some()
    ) {
        let state = &host.simulation().world(0)
            .ok_or_else(|| invalid("completed campaign score World is unavailable"))?.state;
        if mission.score_on_victory_only &&
            campaign_outcome.as_ref().is_some_and(|outcome| !outcome.mission_victory())
        {
            // Keep the real match score, but award no career score.
            Some(0)
        } else if let Some(combat_score) = state.metadata.fleet.campaign_player_score() {
            let minerals = if mission.bank_player_minerals {
                i64::try_from(banked_minerals)
                    .map_err(|_| invalid("campaign mineral score exceeds supported signed range"))?
            } else { 0 };
            Some(combat_score.checked_add(minerals)
                .ok_or_else(|| invalid("campaign score overflow"))?)
        } else {
            // A World recovered from an older scoring-free checkpoint
            // retains its real outcome, fleet and currency, but has no
            // defensible score for the missing pre-upgrade ticks.
            None
        }
    } else { None };
    // Ordinary playable skirmishes also use the source GameState score.
    // One physical match / one authoritative World is required; an
    // interrupted game, a multi-world learner or an input replay cannot
    // publish a fictional completed match result.
    let player_score = if !user_closed && failed_window.is_none() &&
        cleanup_errors.is_empty() && completed_episodes == [1] &&
        config.levels.len() == 1 && replay_inputs.is_none()
    {
        host.simulation().world(0)
            .and_then(|world| world.state.metadata.fleet.campaign_player_score())
    } else { None };
    let player_match_counts = player_score.and_then(|_|
        host.simulation().world(0)
            .and_then(|world| world.state.metadata.fleet.player_match_counts())
    );
    let scored_player_side = player_score.and_then(|_|
        host.simulation().world(0)
            .and_then(|world| world.state.metadata.fleet.campaign_score_snapshot())
            .map(|(side, _)| side)
    );
    let opponent_match = if !user_closed && failed_window.is_none() &&
        cleanup_errors.is_empty() && completed_episodes == [1] &&
        config.levels.len() == 1 && replay_inputs.is_none()
    {
        host.simulation().world(0)
            .and_then(|world| world.state.metadata.fleet.opponent_score_snapshot())
    } else { None };
    let opponent_match_counts = opponent_match.and_then(|_|
        host.simulation().world(0)
            .and_then(|world| world.state.metadata.fleet.opponent_match_counts())
    );
    // Include all current episode admissions as well as those from
    // previously recycled worlds. This covers independent multi-episode
    // training and fixed-seed evaluation without requiring hot-path logs.
    let mut reinforcement_arrivals = past_reinforcement_arrivals;
    let mut reinforcement_idle_ticks_skipped = past_reinforcement_idle_ticks_skipped;
    let mut reinforcement_wakeup_scans = past_reinforcement_wakeup_scans;
    let mut queen_controllers = past_queen_controllers;
    for index in 0..host.simulation().world_count() {
        if let Some(world) = host.simulation().world(index) {
            reinforcement_arrivals.merge(world.state.events.reinforcement_arrivals());
            reinforcement_idle_ticks_skipped +=
                world.state.metadata.reinforcement_idle_ticks_skipped;
            reinforcement_wakeup_scans += world.state.metadata.reinforcement_wakeup_scans;
            queen_controllers.merge(world.state.metadata.queen_controller_measurements);
        }
    }
    // Preserve the same physical terminal result as the authenticated
    // multiplayer wire. A process can die after this immutable commit but
    // before the peer receives its transient terminal notification.
    let battle_terminal_receipt = host.render_world(0).and_then(|view|
        bees_host::remote_play::NativeRemotePlay::authoritative_battle_receipt(&view));
    let remote_terminal_receipt = remote.as_ref().and_then(|server|
        host.render_world(0).and_then(|view| server.session_battle_receipt(&view)));
    let remote_session_id = remote.as_ref().map(|server| server.session_id().to_owned());
    let remote_authorized_sides = remote.as_ref().map(|server| server.authorized_sides());
    let remote_spectator_only = remote.as_ref().map(|server| server.spectator_only());
    let fish_tank_series = if fish_tank {
        // Use the native terminal sink's already committed outcomes. A
        // partial or failed session is not promoted to a full tournament.
        let ledger = host.sink_mut().measurements();
        let score = bees_host::presentation::FishTankScore::from_ledger(ledger, source_sides[0]);
        Some(json!({
            "scope": "committed_native_episode_final",
            "faction_sides": { "bees": source_sides[0][0], "humans": source_sides[0][1] },
            "requested_battles": config.episodes_per_world,
            "completed_battles": ledger.episodes_finished,
            "bees_wins": score.bees,
            "human_wins": score.humans,
            "draws": score.draws,
            "timed_out_battles": ledger.episodes_timed_out,
            "single_battle_timeout_seconds": config.levels[0].game_timeout_seconds,
            "series_fully_completed": failed_window.is_none() &&
                cleanup_errors.is_empty() &&
                ledger.episodes_finished == u64::from(config.episodes_per_world),
        }))
    } else { None };
    let battle_score_mode = if practice || playback.is_some() || mission.is_some() ||
        !(play || remote_step_interval.is_some())
    {
        None
    } else if fish_tank {
        Some(NativeBattleScoreMode::FishTank)
    } else if config.levels.len() == 1 && config.episodes_per_world == 1 {
        Some(NativeBattleScoreMode::Freeplay)
    } else {
        None
    };
    #[cfg(feature = "client")]
    let imported_freeplay_outcome = if matches!(battle_score_mode, Some(NativeBattleScoreMode::Freeplay)) &&
        matches!(round_archive, NativeRoundArchive::SavedFreeplay { .. }) &&
        replay_number == 0 && battle_terminal_receipt.is_some() &&
        !user_closed && failed_window.is_none() && cleanup_errors.is_empty() &&
        config_path.file_name().is_some_and(|name| name == "replay-source-run.json") &&
        output.and_then(Path::file_name).is_some_and(|name| name == "run") &&
        output.and_then(Path::parent).is_some_and(|parent|
            parent.canonicalize().ok().zip(root.canonicalize().ok())
                .is_some_and(|(actual, source)| actual == source))
    {
        if let Some(tracking) = config.imported_freeplay_fleet.as_ref().filter(|tracking|
            config.levels[0].freeplay_commander_side.is_none_or(|side| side == tracking.side))
        {
            let world = host.simulation().world(0)
                .ok_or_else(|| invalid("completed FreePlay World is unavailable"))?;
            let state = &world.state;
            let mut ships = Vec::new();
            for tracked in &tracking.ships {
                let Some(ship) = state.combat.ship(tracked.battle_id).filter(|ship|
                    ship.side == tracking.side && ship.ship_type == tracked.ship_type)
                else { continue; };
                let Some(value) = state.metadata.fleet.get(ship.entity_id)
                    .filter(|value| value.has_persistent_fleet_value)
                else { continue; };
                ships.push(CampaignFleetShipOutcome {
                    fleet_ship_id: tracked.source_id, side: ship.side, ship_type: Some(ship.ship_type),
                    minerals_mined_this_level: value.minerals_mined_this_level,
                    is_dead: Some(state.metadata.fleet.was_killed(ship.entity_id)),
                    combat: state.metadata.fleet.combat_stats(ship.entity_id),
                });
            }
            (!ships.is_empty()).then(|| ImportedFreeplayOutcome {
                baseline: tracking.baseline.clone(), ships,
            })
        } else { None }
    } else { None };
    let mut final_summary = json!({
        "kind": "run_final",
        "battle_score_mode": battle_score_mode,
        "resident_policy_exit_clean": resident_policy_exit_clean,
        "remote_session_id": remote_session_id,
        "remote_authorized_sides": remote_authorized_sides,
        "remote_spectator_only": remote_spectator_only,
        "fish_tank_series": fish_tank_series,
        "remote_terminal_receipt": remote_terminal_receipt,
        // Exactly one committed native World result, shared by LAN and
        // local score projections. Match history is derived from these
        // immutable numbered battle archives, never a separate counter.
        "battle_terminal_receipt": battle_terminal_receipt,
        "battle_factions": (source_sides.len() == 1).then(|| json!({
            "bee_side": source_sides[0][0],
            "human_side": source_sides[0][1],
        })),
        // Real startup work, measured independently of simulation steps
        // and captured in the durable run summary for Experiment Hub.
        "native_stage_asset_setup": asset_load,
        "authored_supply_capacity": source_supply_capacity_reports,
        "source_scene_template_cache": {
            "distinct_source_documents": unique_source_documents,
            "distinct_parsed_layouts": unique_source_templates,
            "worlds_initialized": source_template_clone_count,
            "episodes_recycled": recycled_template_clone_count,
            "source_parse_count": source_template_parse_count,
            "source_parse_wall_seconds": source_template_parse_wall.as_secs_f64(),
            "initial_template_clone_wall_seconds": source_template_clone_wall.as_secs_f64(),
            "recycled_template_clone_wall_seconds": recycled_template_clone_wall.as_secs_f64(),
            // A historical reset reparsed the scene and reapplied its full
            // physical layout. This measures removed work, not claimed SPS.
            "recycle_source_parses_avoided": recycled_template_clone_count,
        },
        "reinforcement_arrivals": reinforcement_arrivals,
        "reinforcement_wakeup_work": {
            "idle_ticks_skipped": reinforcement_idle_ticks_skipped,
            "wakeup_scans": reinforcement_wakeup_scans,
        },
        "queen_minion_controllers": queen_controllers,
        "map_border_ships": {
            "entries": map_border_entries,
            "movement_stops": map_border_movement_stops,
            "override_skips": map_border_override_skips,
            "lethal_hits": map_border_lethal_hits,
            "lethal_kills": map_border_lethal_kills,
            "confinement_position_corrections": map_border_confinement_corrections,
            "confinement_velocity_clamps": map_border_velocity_clamps,
            "confinement_unfittable_hulls": map_border_unfittable,
            "confinement_missing_profiles": map_border_missing_profiles,
            "completed_episodes": completed_episodes.iter()
                .map(|&count| u64::from(count)).sum::<u64>(),
        },
        "policy_boundary_capture": {
            "admission_rows": admission_snapshot_rows,
            "admission_frames": admission_snapshot_frames,
            "retirement_rows": retirement_snapshot_rows,
            "retirement_frames": retirement_snapshot_frames,
            "observation_build_wall_seconds": policy_boundary_capture_nanos as f64 / 1e9,
        },
        "remote_play": remote.as_ref().map(|server| server.measurements()),
        "native_recording_durability": recorded_inputs.as_ref().map(|_| json!({
            "checkpoint_syncs": trace_checkpoint_syncs,
            "checkpoint_sync_wall_seconds": trace_checkpoint_sync_wall_seconds,
            "player_input_syncs": trace_input_syncs,
            "player_input_sync_wall_seconds": trace_input_sync_wall_seconds,
            "hivemind_ingress_syncs": network.as_ref()
                .map_or(0, |network| network.recorded_network_syncs),
            "hivemind_ingress_sync_wall_seconds": network.as_ref()
                .map_or(0.0, |network| network.recorded_network_sync_wall_seconds),
        })),
        "run_id": config.run_id,
        "rounds": rounds,
        "throughput": {
            "wall_seconds": wall_seconds,
            "startup_wall_seconds": prior_startup_seconds +
                execution_start.duration_since(run_start).as_secs_f64(),
            "execution_wall_seconds": execution_wall_seconds,
            "finalization_wall_seconds": run_end.duration_since(finalization_start).as_secs_f64(),
            "successful_world_steps": successful_world_steps,
            "successful_policy_rows": successful_policy_rows,
            "world_steps_per_wall_second": rate(successful_world_steps, wall_seconds),
            "policy_rows_per_wall_second": rate(successful_policy_rows, wall_seconds),
            "world_steps_per_execution_second": rate(successful_world_steps, execution_wall_seconds),
            "policy_rows_per_execution_second": rate(successful_policy_rows, execution_wall_seconds),
            "requested_physics_workers": physical_workers.get(),
            "requested_navigation_workers_per_level": navigation_workers.unwrap_or(0),
            "parallel_physics_rounds": parallel_physics_rounds,
            "parallel_physics_direct_rounds": parallel_physics_direct_rounds,
            "parallel_physics_queued_rounds":
                parallel_physics_rounds - parallel_physics_direct_rounds,
            "parallel_stage_id_serialized_rounds": stage_id_serialized_rounds,
            "parallel_stage_id_serialized_arenas": stage_id_serialized_arenas,
            "peak_parallel_physics_workers": peak_parallel_physics_workers,
            "parallel_worker_cpu_wall_seconds_sum": parallel_physics_worker_nanos as f64 / 1e9,
        },
        "policy_observations": {
            "rows_encoded": status.perception_work.observations,
            "native_mission_rows": status.perception_work.native_mission_rows,
            "native_mission_rows_by_kind": {
                "survival": status.perception_work.native_mission_rows_by_kind[0],
                "demolition": status.perception_work.native_mission_rows_by_kind[1],
                "escort": status.perception_work.native_mission_rows_by_kind[2],
                "extraction": status.perception_work.native_mission_rows_by_kind[3],
            },
            "native_mission_visible_target_rows":
                status.perception_work.native_mission_visible_target_rows,
            "native_mission_destination_rows":
                status.perception_work.native_mission_destination_rows,
            "native_mission_encoding_version": bees_sim::perception::NATIVE_MISSION_OBSERVATION_VERSION,
            "native_mission_objective_start": bees_sim::perception::OBJECTIVE_START,
            "native_mission_objective_width": bees_sim::perception::OBJECTIVE_LEN,
            "allies_encoded": status.perception_work.allies_encoded,
            "enemies_encoded": status.perception_work.enemies_encoded,
            "map_objects_encoded": status.perception_work.map_objects_encoded,
        },
        "sampled_model_timing": (status.inference.model_forward_timed_calls != 0).then(|| json!({
            "calls": status.inference.model_forward_timed_calls,
            "rows": status.inference.model_forward_timed_rows,
            "wall_seconds": status.inference.model_forward_nanos as f64 / 1e9,
        })),
        "policy_generation": policy_generation,
        "captured_policy_rows": captured_policy_rows,
        "policy_manifest_sha256": policy_manifest_sha256,
        "completed_episodes": completed_episodes.iter()
            .map(|&count| u64::from(count)).sum::<u64>(),
        "completed_worlds": status.completed_worlds,
        // The world-owned counters reset on episode turnover; the simulation
        // records completed fixed-step work separately across all episodes.
        "vision_current_episodes": status.vision,
        "vision_completed_step_totals": status.simulation.vision,
        "physics_collision_work": {
            "broadphase_candidates": status.simulation.broadphase_candidates,
            "narrowphase_tests": status.simulation.narrowphase_tests,
            "ship_grid_rebuilds": status.simulation.ship_grid_rebuilds,
            "obstacle_grid_rebuilds": status.simulation.obstacle_grid_rebuilds,
            "ship_grid_cells_indexed": status.simulation.ship_grid_cells_indexed,
            "obstacle_grid_cells_indexed": status.simulation.obstacle_grid_cells_indexed,
            // Number of separate broadphase queries avoided when both the
            // true asteroid hull and its proximity zone needed contacts.
            "obstacle_contact_queries_merged":
                status.simulation.obstacle_contact_queries_merged,
        },
        "ship_slot_work": {
            "integrated_bodies": status.simulation.integrated_bodies,
            // Actual per-tick hash probes avoided when authoritative
            // gameplay navigation maps are empty during policy simulation.
            "navigation_lookups_skipped": status.simulation.navigation_lookups_skipped,
            "steering_lookups_skipped": status.simulation.steering_lookups_skipped,
            "game_velocity_preserved_steps": status.simulation.game_velocity_preserved_steps,
            "game_point_speed_restores": status.simulation.game_point_speed_restores,
            "game_pursuits_in_range": status.simulation.game_pursuits_in_range,
            "asteroid_avoidance_orders": status.simulation.asteroid_avoidance_orders,
            "asteroid_avoidance_refreshes": status.simulation.asteroid_avoidance_refreshes,
            "superseded_game_path_retries": status.simulation.superseded_game_path_retries,
            "unarmed_weapon_holders_skipped": status.simulation.unarmed_weapon_holders_skipped,
            "capability_cooldown_owners_advanced":
                status.simulation.capability_cooldown_owners_advanced,
            "capability_cooldown_owners_skipped":
                status.simulation.capability_cooldown_owners_skipped,
            "inactive_ship_slots_skipped": status.simulation.inactive_ship_slots_skipped,
            "retired_collider_cache_vertices_released":
                status.simulation.retired_collider_cache_vertices_released,
            "inactive_projectile_slots_skipped":
                status.simulation.inactive_projectile_slots_skipped,
            "inactive_ship_grid_slots_skipped":
                status.simulation.inactive_ship_grid_slots_skipped,
            "inactive_obstacle_slots_skipped":
                status.simulation.inactive_obstacle_slots_skipped,
            "inactive_obstacle_grid_slots_skipped":
                status.simulation.inactive_obstacle_grid_slots_skipped,
        },
        "navigation_current_episodes": status.navigation_workers,
        "navigation_raster_work_current_episodes": status.navigation_rasters,
        "scripted_command_work_current_episodes": status.scripted_queues,
        "player_chase_work_current_episodes": {
            "timer_callbacks": status.player_chase.timer_callbacks,
            "eligible_squads": status.player_chase.eligible_squads,
            "visible_targets": status.player_chase.visible_targets,
            "sight_pairs_checked": status.player_chase.sight_pairs_checked,
            "commands_started": status.player_chase.commands_started,
        },
        "guard_speed_changes_current_episodes": status.guard_speed_changes,
        "held_fire_claims_retired_current_episodes": (0..host.simulation().world_count())
            .filter_map(|index| host.simulation().world(index))
            .map(|world| world.state.command_input_measurements().held_fire_claims_retired)
            .sum::<u64>(),
        "point_fire_orders_retired_current_episodes": (0..host.simulation().world_count())
            .filter_map(|index| host.simulation().world(index))
            .map(|world| world.state.command_input_measurements().point_fire_orders_retired)
            .sum::<u64>(),
        "level_timer_callbacks_current_episodes": (0..host.simulation().world_count())
            .filter_map(|index| host.simulation().world(index))
            .map(|world| world.state.command_input_measurements().level_timer_callbacks)
            .sum::<u64>(),
        "level_timer_elapsed_microseconds_current_episodes":
            (0..host.simulation().world_count())
                .filter_map(|index| host.simulation().world(index))
                .map(|world| world.state.command_input_measurements()
                    .level_timer_elapsed_microseconds)
                .sum::<u64>(),
        "level_timer_deferred_frames_current_episodes": (0..host.simulation().world_count())
            .filter_map(|index| host.simulation().world(index))
            .map(|world| world.state.command_input_measurements().level_timer_deferred_frames)
            .sum::<u64>(),
        "level_timer_deferred_microseconds_current_episodes":
            (0..host.simulation().world_count())
                .filter_map(|index| host.simulation().world(index))
                .map(|world| world.state.command_input_measurements()
                    .level_timer_deferred_microseconds)
                .sum::<u64>(),
        "collision_asteroid_timer_callbacks_current_episodes":
            (0..host.simulation().world_count())
                .filter_map(|index| host.simulation().world(index))
                .map(|world| world.state.command_input_measurements()
                    .collision_asteroid_timer_callbacks)
                .sum::<u64>(),
        "collision_asteroid_timer_elapsed_microseconds_current_episodes":
            (0..host.simulation().world_count())
                .filter_map(|index| host.simulation().world(index))
                .map(|world| world.state.command_input_measurements()
                    .collision_asteroid_timer_elapsed_microseconds)
                .sum::<u64>(),
        "scripted_command_plan": {
            "worlds_with_orders": config.levels.iter()
                .filter(|level| !level.scripted_queues.is_empty()).count(),
            "configured_queues": config.levels.iter()
                .map(|level| level.scripted_queues.len()).sum::<usize>(),
            "configured_orders": config.levels.iter()
                .flat_map(|level| level.scripted_queues.iter())
                .map(|queue| queue.orders.len()).sum::<usize>(),
            "configured_demolition_bombard_orders": config.levels.iter()
                .flat_map(|level| level.scripted_queues.iter())
                .flat_map(|queue| queue.orders.iter())
                .filter(|order| matches!(order,
                    ScriptedOrderConfig::BombardMapObject { .. }))
                .count(),
            "configured_tactical_maneuvers": config.levels.iter()
                .flat_map(|level| level.scripted_queues.iter())
                .flat_map(|queue| queue.orders.iter())
                .filter(|order| matches!(order,
                    ScriptedOrderConfig::CircleNearest |
                    ScriptedOrderConfig::RightSwipeNearest |
                    ScriptedOrderConfig::LeftSwipeNearest |
                    ScriptedOrderConfig::InAndOutNearest))
                .count(),
            "min_queues_per_world": config.levels.iter()
                .map(|level| level.scripted_queues.len()).min().unwrap_or(0),
        },
        "beehive_healing_cascade_kills_current_episodes":
            status.game_healing_cascade_kills,
        "beehive_healing_reserved_ships": status.game_healing_reserved_ships,
        "beehive_healing_active_ships": status.game_healing_active_ships,
        "campaign_outcome": campaign_outcome,
        "campaign_fleet": campaign_fleet,
        "campaign_squads": campaign_squads,
        "campaign_banked_minerals": campaign_banked_minerals,
        "campaign_score_delta": campaign_score_delta,
        "player_score": player_score,
        "scored_player_side": scored_player_side,
        "player_match_counts": player_match_counts,
        "opposing_scored_side": opponent_match.map(|(side, _)| side),
        "opposing_player_score": opponent_match.map(|(_, score)| score),
        "opposing_player_match_counts": opponent_match_counts,
        "aborted_worlds": status.aborted_worlds,
        "failed_worlds": status.failed_worlds,
        "running_worlds": status.running_worlds,
        "pending_notifications": status.queued_notifications,
        "pending_store_commands": status.pending_store_commands,
        "pending_store_hashes": pending_store_hashes,
        "pending_store_reconciliations": status.pending_store_reconciliations,
        // These IDs remain owned by the checkpoint until an explicit
        // settlement or review decision; a 409 is never a successful
        // complete-batch acknowledgement.
        "store_reconciliation": pending_store_reconciliation,
        "socket_flush_timed_out": socket_flush_timed_out,
        "pending_hivemind_requests": status.pending_hivemind_requests,
        "socket_close_confirmed": socket_close_confirmed,
        "network": network.as_ref().map(|network| json!({
            "measurements": network.worker.measurements(),
            "queue_backpressure": network.worker.queue_backpressure(),
            "transient_store_retries": network.worker.transient_store_retries(),
            "recorded_hivemind_events": network.recorded_network_events,
            "setups_remaining": network.levels.len() - network.next_level,
            "source_commands": {
                "eligible": network.scheduler.measurements().eligible,
                "issued": network.scheduler.measurements().issued,
                "out_of_bounds": network.scheduler.measurements().out_of_bounds,
                "home_moves": network.scheduler.measurements().home_moves,
                "home_unreachable": network.scheduler.measurements().home_unreachable,
                "unauthored_minions": network.scheduler.measurements().unauthored_minions,
                "enemy_type_scans": network.scheduler.measurements().enemy_type_scans,
                "enemy_type_scan_reuses": network.scheduler.measurements().enemy_type_scan_reuses,
            },
            "source_command_timer": network.scheduler.schedule_measurements(),
        })),
        "model_updates_applied": next_model_update,
        "model_updates_remaining": config.model_updates.len() - next_model_update,
        "evaluation": evaluation,
        "mean_episode_seconds": mean_episode_seconds,
        "active_policy_segment": {
            "policy_generation": segment_generation,
            "policy_manifest_sha256": segment_manifest_sha256,
            "from_round": segment_start_round,
            "through_round": rounds,
            "evaluation": final_segment,
            "mean_episode_seconds": final_segment_mean,
        },
        "failed_window": failed_window,
        "cleanup_errors": cleanup_errors,
        "user_closed": user_closed,
        "player_input_playback": playback.is_some(),
        "player_input_playback_complete": playback.as_ref().map(|trace|
            rounds == trace.end_round && trace.actions.is_empty() &&
            trace.checkpoints.is_empty() && failed_window.is_none()),
        "recorded_physical_checkpoints": captured_checkpoints,
        "recorded_player_inputs": recorded_player_inputs,
        "verified_physical_checkpoints": verified_physical_checkpoints,
        "verified_gameplay_checkpoints": verified_gameplay_checkpoints,
        "player_trace_stream": playback.as_ref().map(|trace| trace.measurements()),
        "final_physical_worlds": final_physical_worlds,
        "final_gameplay_worlds": final_gameplay_worlds,
        "movement_cast_workloads": movement_cast_workloads,
    });
    if config.levels.iter().any(|level| level.native_layout.is_some()) {
        final_summary["native_layouts"] = json!(config.levels.iter().filter_map(|level|
            level.native_layout.as_ref().map(|layout| json!({
                "world_id": level.world_id,
                "removed_static": layout.remove_static_ids.len(),
                "removed_map_objects": layout.remove_map_object_ids.len(),
                "placed_fire_tanks": layout.add_fire_tanks.len(),
                "placed_boxes": layout.add_static_boxes.len(),
                "placed_polygons": layout.add_static_polygons.len(),
                "translated_squads": layout.translate_squads.len(),
                "cloned_squads": layout.clone_squads.len(),
                "cloned_ships": layout.clone_squads.iter()
                    .map(|entry| entry.ship_ids.len()).sum::<usize>(),
                "merged_squad_groups": layout.merge_squads.len(),
                "absorbed_squad_owners": layout.merge_squads.iter()
                    .map(|entry| entry.merged_squad_item_ids.len()).sum::<usize>(),
                "numbered_player_squads": layout.number_squads.len(),
                "removed_squads": layout.remove_squads.len(),
            }))
        ).collect::<Vec<_>>());
    }

    if !campaign_casualty_slots.is_empty() {
        final_summary["campaign_casualty_slots"] = serde_json::to_value(campaign_casualty_slots)?;
    }

    println!("{final_summary}");
    #[cfg(feature = "client")]
    if let Some(client) = &client {
        println!("{}", json!({ "kind": "presentation_final", "run_id": config.run_id,
            "rendered_frames": client.rendered_frames,
            "ship_inspection_frames": client.ship_inspection_frames,
            "ship_inspection_queries": client.ship_inspection_queries,
            "fleet_career_inspection_samples": client.fleet_career_inspection_samples,
            "hotseat_switches": client.hotseat_switches,
            "hotseat_final_side": client.hotseat_side(),
            "audio": client.audio_measurements(),
            "fixed_steps_executed": client.fixed_steps_executed,
            "frames_with_multiple_inputs": client.frames_with_multiple_inputs,
            "input_frames_with_steps_due": client.input_frames_with_steps_due,
            "multi_step_frames": client.multi_step_frames,
            "max_steps_per_frame": client.max_steps_per_frame,
            "pacing_lag_clamps": client.pacing_lag_clamps,
            "rendered_pixels": client.rendered_pixels,
            "render_wall_seconds": client.render_wall_seconds,
            "ui_wall_seconds": client.ui_wall_seconds,
            "window_update_wall_seconds": client.window_update_wall_seconds,
            "viewport_resizes": client.viewport_resizes,
            "orthographic_view_resizes": client.orthographic_view_resizes,
            "minimap_markers_drawn": client.minimap_markers_drawn,
            "minimap_terrain_markers": client.minimap_terrain_markers,
            "destination_marker_draws": client.destination_marker_draws,
            "point_fire_marker_draws": client.point_fire_marker_draws,
            "minimap_briefing_mining_markers": client.minimap_briefing_mining_markers,
            "numbered_squad_rows_drawn": client.numbered_squad_rows_drawn,
            "striker_bomb_indicators_drawn": client.striker_bomb_indicators_drawn,
            "striker_carried_bomb_draws": client.striker_carried_bomb_draws,
            "scout_beacon_charge_bar_draws": client.scout_beacon_charge_bar_draws,
            "campaign_mining_progress_draws": client.campaign_mining_progress_draws,
            "ambient_dialogue_presentations": client.ambient_dialogue_presentations,
            "minimap_camera_moves": client.minimap_camera_moves,
            "minimap_toggle_clicks": client.minimap_toggle_clicks,
            "retreat_button_clicks": client.retreat_button_clicks,
            "speed_button_clicks": client.speed_button_clicks,
            "held_fire_interruption_releases": client.held_fire_interruption_releases,
            "recovered_held_fire_releases": recovered_local_fire_releases,
            "camera_pan_frames": client.camera_pan_frames,
            "keyboard_camera_zoom_frames": client.keyboard_camera_zoom_frames,
            "spectator_follow_frames": client.spectator_follow_frames,
            "campaign_camera_follow_frames": client.campaign_camera_follow_frames,
            "pluto_finale_camera_frames": client.pluto_finale_camera_frames,
            "scout_alarm_frames": client.scout_alarm_frames,
            "pluto_scout_hint_frames": client.pluto_scout_hint_frames,
            "pluto_scout_selection_marker_frames": client.pluto_scout_selection_marker_frames,
            "pluto_tutorial_control_highlights": client.pluto_tutorial_control_highlights,
            "camera_wheel_pans": client.camera_wheel_pans,
            "camera_boundary_clamps": client.camera_boundary_clamps,
            "camera_zoom_clamps": client.camera_zoom_clamps,
            "minimap_move_orders_submitted": client.minimap_move_orders_submitted,
            "right_drag_move_orders_submitted": client.right_drag_move_orders_submitted,
            "tactical_button_clicks": client.tactical_button_clicks,
            "squad_tab_clicks": client.squad_tab_clicks,
            "shooting_priority_requests_submitted": client.shooting_priority_requests_submitted,
            "selected_command_rows_drawn": client.selected_command_rows_drawn,
            "command_target_markers_drawn": client.command_target_markers_drawn,
            "numbered_shortcut_selections": client.numbered_shortcut_selections,
            "cycled_shortcut_selections": client.cycled_shortcut_selections,
            "final_viewport_pixels": client.viewport_size().0 * client.viewport_size().1,
            "culled_ship_draws": client.culled_ship_draws,
            "ship_sprite_draws": client.ship_sprite_draws,
            "ship_animated_sprite_draws": client.ship_animated_sprite_draws,
            "fog_visibility": client.fog_query_measurements(),
            "map_background_pixels": client.map_background_pixels,
            "map_background_cached_pixels": client.map_background_cached_pixels,
            "map_ring_layer_draws": client.map_ring_layer_draws,
            "map_fog_texture_pixels": client.map_fog_texture_pixels,
            "carrier_deck_overlay_draws": client.carrier_deck_overlay_draws,
            "barge_charge_effect_draws": client.barge_charge_effect_draws,
            "rocket_flare_draws": client.rocket_flare_draws,
            "weapon_charge_sprite_draws": client.weapon_charge_sprite_draws,
            "weapon_mount_sprite_draws": client.weapon_mount_sprite_draws,
            "weapon_targeting_marker_draws": client.weapon_targeting_marker_draws,
            "ship_health_bar_draws": client.ship_health_bar_draws,
            "manual_fire_cursor_frames": client.manual_fire_cursor_frames,
            "queen_part_sprite_draws": client.queen_part_sprite_draws,
            "queen_explosion_layer_draws": client.queen_explosion_layer_draws,
            "combat_impacts_observed": client.combat_impacts_observed,
            "combat_impact_visual_draws": client.combat_impact_visual_draws,
            "combat_impact_visuals_dropped": client.combat_impact_visuals_dropped,
            "asteroid_plumes_observed": client.asteroid_plumes_observed,
            "asteroid_plume_draws": client.asteroid_plume_draws,
            "asteroid_plumes_dropped": client.asteroid_plumes_dropped,
            "custom_ship_color_draws": client.custom_ship_color_draws,
            "ship_color_cache_misses": client.ship_color_cache_misses,
            "ship_color_cache_variants": client.ship_color_cache_variants,
            "sprite_raster_candidate_pixels": client.sprite_raster_candidate_pixels,
            "sprite_axis_aligned_fast_draws": client.sprite_axis_aligned_fast_draws,
            "ship_fallback_hulls": client.ship_fallback_hulls,
            "ship_art_types_loaded": client.ship_art_types_loaded,
            "asteroid_sprite_draws": client.asteroid_sprite_draws,
            "cracked_asteroid_sprite_draws": client.cracked_asteroid_sprite_draws,
            "mining_asteroid_sprite_draws": client.mining_asteroid_sprite_draws,
            "mining_asteroid_art_types_loaded": client.mining_asteroid_art_types_loaded,
            "asteroid_piece_sprite_draws": client.asteroid_piece_sprite_draws,
            "asteroid_fallback_hulls": client.asteroid_fallback_hulls,
            "asteroid_art_types_loaded": client.asteroid_art_types_loaded,
            "cracked_asteroid_art_types_loaded": client.cracked_asteroid_art_types_loaded,
            "projectile_sprite_draws": client.projectile_sprite_draws,
            "tinted_beam_draws": client.tinted_beam_draws,
            "projectile_explosion_sprite_draws": client.projectile_explosion_sprite_draws,
            "projectile_fallback_hulls": client.projectile_fallback_hulls,
            "projectile_art_types_loaded": client.projectile_art_types_loaded,
            "culled_obstacle_draws": client.culled_obstacle_draws,
            "culled_projectile_draws": client.culled_projectile_draws,
            "culled_piece_draws": client.culled_piece_draws,
            "weapon_geometry_queries": client.weapon_geometry_queries,
            "weapon_range_candidates_culled": client.weapon_range_candidates_culled }));
    }
    #[cfg(feature = "client")]
    if let Some(outcome) = imported_freeplay_outcome {
        final_summary["imported_freeplay_fleet"] = serde_json::to_value(outcome)?;
    }
    if failed_window.is_some() || !cleanup_errors.is_empty() {
        // A failed session has no committed success summary or completed
        // replay footer. Its authenticated peers must not infer victory
        // from a last, possibly stale world snapshot.
        publish_failed_multiplayer_delivery(&mut remote, &config.run_id);
        return Err(invalid(
            "headless rollout failed; run_final identifies the original failure and unresolved obligations",
        ).into());
    }
    if let Some(summary_path) = summary {
        // Crash-safe for ordinary native rollouts and campaigns alike.
        // A terminal checkpoint may already be durable, but no unfinished
        // run_final is allowed to block its authenticated continuation.
        let commit: Result<(), Box<dyn Error>> =
            if summary_path.exists() || summary_path.is_symlink() {
                (|| -> Result<(), Box<dyn Error>> {
                    // A process can terminate after committing the exact
                    // battle/career receipt but before returning to its
                    // caller. Never duplicate campaign grants, and never
                    // overwrite a different battle's immutable receipt.
                    if !recovered_existing_host ||
                        !fs::symlink_metadata(&summary_path)?.file_type().is_file() ||
                        fs::metadata(&summary_path)?.len() > 16 * 1024 * 1024
                    {
                        return Err(invalid("native terminal receipt already belongs to another session").into());
                    }
                    let committed: Value = serde_json::from_slice(&fs::read(&summary_path)?)?;
                    const FIELDS: &[&str] = &[
                        "kind", "run_id", "rounds", "completed_episodes",
                        "policy_generation", "policy_manifest_sha256",
                        "final_physical_worlds", "final_gameplay_worlds",
                        "campaign_outcome", "campaign_fleet", "campaign_squads",
                        "campaign_banked_minerals",
                        "remote_session_id", "remote_terminal_receipt",
                    ];
                    // Pre-side-identity archives remain immutable. The
                    // original host checkpoint independently pins the
                    // complete side-token digest for their read-only
                    // delivery; do not rewrite an already committed career
                    // result merely to add this newer archive projection.
                    let side_identity_matches =
                        committed.get("remote_authorized_sides").is_none_or(|sides|
                            Some(sides) == final_summary.get("remote_authorized_sides"));
                    let casualty_slots_match = committed.get("campaign_casualty_slots")
                        .is_none_or(|slots| Some(slots) == final_summary.get("campaign_casualty_slots"));
                    if FIELDS.iter().any(|&field|
                        committed.get(field) != final_summary.get(field)) ||
                        !side_identity_matches || !casualty_slots_match ||
                        committed["kind"] != "run_final" ||
                        !committed["failed_window"].is_null() ||
                        committed["cleanup_errors"] != json!([]) ||
                        committed["user_closed"] != false
                    {
                        return Err(invalid("native terminal receipt differs from the recovered authoritative battle").into());
                    }
                    println!("{}", json!({
                        "kind": "native_terminal_receipt_reused",
                        "run_id": config.run_id,
                        "rounds": rounds,
                        "campaign": campaign_outcome.is_some(),
                    }));
                    Ok(())
                })()
            } else {
                persist_new_json(&summary_path, &final_summary)
                    .map_err(Into::into)
            };
        if let Err(error) = commit {
            // The original session cannot claim completed progress if its
            // final summary was not durably committed. The same terminal
            // channel informs remote players without awarding anything.
            publish_failed_multiplayer_delivery(&mut remote, &config.run_id);
            return Err(error);
        }
        // The campaign ledger consumes ONLY this finalized immutable
        // summary. Tell authenticated multiplayer campaign owners about
        // their saved progress after the same durable commit, never when
        // physics merely reports an episode victory.
        if let (Some(server), Some(outcome)) = (&mut remote, campaign_outcome.as_ref()) {
            server.publish_campaign_receipt(
                outcome.player_side, &final_summary["campaign_outcome"],
                campaign_banked_minerals,
                campaign_score_delta,
            );
        }
    }
    // A completed game result must not depend on the replaceable state
    // snapshot surviving the network drain. Send a small, reliable terminal
    // receipt from the same authoritative Level only after the durable
    // finalization/summary boundary, including non-campaign battles.
    if let Some(server) = &mut remote {
        if let Some(world) = host.render_world(0) {
            if world.terminal_result.is_some() {
                server.publish_battle_result(&world);
            } else {
                server.publish_interrupted_battle();
            }
        } else {
            server.publish_interrupted_battle();
        }
        server.drain_terminal_output(Duration::from_millis(350));
        // Final delivery occurs after the immutable run summary was
        // committed. Report the actual post-drain counters separately:
        // the earlier run_final snapshot cannot truthfully include bytes,
        // client receipts or stalls that happened after its commit.
        println!("{}", json!({
            "kind": "native_remote_terminal_delivery",
            "run_id": config.run_id,
            "measurements": server.measurements(),
        }));
    }
    // Publish replay eligibility last. Every prior error, including
    // final sink/capture cleanup and the atomic campaign summary commit,
    // must prevent the recording from appearing as a finished game.
    if let Some(mut trace) = input_trace {
        writeln!(trace, "{}", json!({
            "kind": "player_input_trace_end",
            "rounds": rounds,
            "recorded_inputs": recorded_player_inputs,
            "user_closed": user_closed,
            "failed_window": failed_window,
            "policy_actions_sha256": policy_actions_sha256,
        }))?;
        trace.sync_all()?;
    }
    if play && !user_closed && (playback.is_some() ||
        completed_episodes.iter().all(|&count| count == config.episodes_per_world)) {
        #[cfg(feature = "client")]
        if let Some(client) = &mut client {
            use bees_host::client::{NativeResultAction, NativeResultControls};
            // A fresh campaign battle must reload its newly committed
            // fleet and mission progress. Never restart a rematch using
            // the pre-battle casualty snapshot still held by this session.
            let start_next_round = mission.is_none() && replay_inputs.is_none() &&
                remote_step_interval.is_none() && can_start_fresh_native_round(&config);
            let has_recording = replay_inputs.is_some() || recorded_inputs.is_some();
            let controls = match (!practice && start_next_round, !practice && has_recording) {
                (true, true) => NativeResultControls::PlayAgainOrWatch,
                (true, false) => NativeResultControls::PlayAgain,
                (false, true) => NativeResultControls::WatchAgain,
                (false, false) => NativeResultControls::Close,
            };
            if let Some(outcome) = &campaign_outcome {
                client.set_campaign_ending_awards(
                    outcome.ending_awards(Some(campaign_banked_minerals.unwrap_or(0)))?,
                );
            }
            if fish_tank {
                client.set_fish_tank_series(
                    config.episodes_per_world, host.sink_mut().measurements(), source_sides[0],
                );
            }
            if mission.is_none() && !fish_tank && playback.is_none() &&
                config.levels.len() == 1 && completed_episodes == [1]
            {
                let archive = numbered_library_battle(output)
                    .or_else(|| output.and_then(Path::parent)
                        .and_then(|run| numbered_library_battle(Some(run))));
                if let Some((game, _)) = archive {
                    let started = Instant::now();
                    let battles = game.parent().expect("numbered game has a battle root");
                    match scan_library_match_history(battles, &HashSet::new()) {
                        Ok((total, games)) => {
                            let empty = NativeArchivedMatchHistory::default();
                            let history = game.file_name().and_then(|name| games.get(name))
                                .unwrap_or(&empty);
                            client.set_freeplay_results(
                                [history.bee_wins, history.human_wins, history.draws],
                                [total.bees, total.humans, total.draws],
                            );
                            println!("{}", json!({
                                "kind": "native_freeplay_history",
                                "completed_game_matches": history.played,
                                "mode_total": { "bees": total.bees, "humans": total.humans,
                                    "draws": total.draws },
                                "read_wall_seconds": started.elapsed().as_secs_f64(),
                            }));
                        }
                        Err(error) => eprintln!("FreePlay result history: {error}"),
                    }
                }
            }
            client.show_result(controls);
            loop {
                let index = client.selected_world();
                let current = host.render_world(index)
                    .ok_or_else(|| invalid("completed Level disappeared"))?;
                use bees_host::client::NativeClientAction;
                let action = client.poll(current, client_bounds[index],
                    host.simulation().world_count(), client_step_interval_by_level[index])?;
                match action {
                    NativeClientAction::Quit => break,
                    NativeClientAction::SaveLevel { name, supply_capacity } => {
                        save_freeplay_from_client(client, output, &freeplay_save_source, &name, supply_capacity);
                        continue;
                    }
                    NativeClientAction::ChooseNewSquads | NativeClientAction::SwitchSides { .. } => {
                        let preferred_player_side = match action {
                            NativeClientAction::SwitchSides { from_side } => Some(3 - from_side),
                            _ => None,
                        };
                        return Ok(Some(BattleRestart {
                            replay_inputs: None,
                            choose_new_squads: true,
                            switch_to_fish_tank: false,
                            fresh_round: None,
                            preferred_player_side,
                        }));
                    }
                    NativeClientAction::Result(action) => {
                        let fresh_round = (action == NativeResultAction::PlayAgain).then_some(
                            if fish_tank { NativeBattleScoreMode::FishTank }
                            else { NativeBattleScoreMode::Freeplay },
                        );
                        let replay_inputs = match action {
                            NativeResultAction::PlayAgain => None,
                            NativeResultAction::WatchRecording =>
                                replay_inputs.map(Path::to_path_buf).or(recorded_inputs),
                        };
                        return Ok(Some(BattleRestart {
                            replay_inputs,
                            choose_new_squads: false,
                            switch_to_fish_tank: false,
                            fresh_round,
                            preferred_player_side: None,
                        }));
                    }
                    _ => {}
                }
            }
        }
    }
    #[cfg(feature = "client")]
    if restart_requested {
        return Ok(Some(BattleRestart {
            replay_inputs:None,choose_new_squads,
            switch_to_fish_tank, preferred_player_side,
            fresh_round: (!switch_to_fish_tank && !choose_new_squads).then_some(
                if fish_tank { NativeBattleScoreMode::FishTank }
                else { NativeBattleScoreMode::Freeplay },
            ),
        }));
    }
    Ok(None)
}
