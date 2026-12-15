//! Authored scene-to-world construction shared by native game and RL.
//! Source FleetShip vitals, original health, scene motion, squad lifetimes,
//! policy bindings, episode rewards and metadata MUST be supplied by the
//! owning Level. No training-only combat state or guesswork is introduced.

use std::num::NonZeroU32;
use std::sync::Arc;
use bees_gameplay::episode::{NativeEpisodeRewardCoordinator, NativeEpisodeRewardError};
use bees_gameplay::level_events::{NativeLevelEventProcessor, NativeLevelEventError};
use bees_gameplay::group_rewards::{NativeGroupRewardDelivery, GroupRewardError};
use bees_gameplay::level_rules::{
    NativeLevelState, NativeLevelRewardMetadata, NativeLevelCommandContext,
    NativeLevelVisionError,
};
use bees_gameplay::level_host::{NativeLevelActivationContext, NativeLevelObservationContext, NativeLevelNotificationSink};
use bees_gameplay::inference::NativePolicyInference;
use bees_gameplay::squads::SquadRosterError;
use bees_hivemind::session::SquadLifetime;
use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat::ShipVitals;
use bees_sim::combat_world::{CombatWorld, CombatWorldError, CombatProjectile, ShotOwner, NativeTurretSpec, NativeTurretRangeSpec, NativeShipTargetGeometry, NativeLevelGeometry, NativeWeaponRankSource, ShipCollisionProfile};
use bees_sim::asteroid_spawn::FullAsteroidPrototype;
use bees_sim::asteroid_fragments::AsteroidPieceState;
use bees_sim::geometry::Vec2;
use bees_sim::navigation::NavigationError;
use bees_sim::combat_perception_bridge::CombatPerceptionError;
use bees_sim::control::PolicyFrame;
use bees_sim::movement::ShipMotion;
use bees_sim::navigation_movement::GameMovementProfile;
use bees_sim::map_object::CombatMapObject;
use bees_sim::projectile::ProjectileMotion;
use bees_sim::physics::{NativeObstacleVisual, ObstacleBody, ShipShape};
use bees_sim::obstacle::{CombatObstacle, ObstacleKind};
use bees_sim::simulation::{DotNetRandom, RandomStream, Simulation, World, WorldId};
use crate::runtime::{NativeHostRuntime, HostInitError};
use crate::durable_connection::DurableHiveMindConnection;
use crate::ship_specials::NativeAuthoredShipSpecial;
use crate::scene_assets::NativeSceneAssets;

mod freeplay_terrain;
mod mining_field;
pub(crate) use mining_field::source_prefab_for_polygon as source_mining_prefab_for_polygon;

/// Exactly the values obtained from a live authored ship. The original
/// health can differ from a training-adjusted MaxHealth. A controller
/// and its frame are registered ONLY if the source supplies the binding.
#[derive(Clone)]
pub struct NativeAuthoredShip {
    pub combat_activity: Option<bees_sim::combat_world::NativeCombatActivity>,
    pub special_weapon: Option<bees_sim::combat_world::NativeSpecialWeaponSpec>,
    pub weapon_rank_source: Option<NativeWeaponRankSource>,
    pub target_geometry: Option<NativeShipTargetGeometry>,
    pub entity_id: i64,
    pub ship_type: u8,
    pub side: i32,
    pub vitals: ShipVitals,
    pub motion: ShipMotion,
    /// Actual source turning radius and sprite half-extents. Stationary
    /// members also need this for shared squad speed/finalization preflight.
    pub game_movement: GameMovementProfile,
    pub path_clearance: i32,
    /// Source Ship.CanOverrideBounds is a ship property, not inferred from
    /// a particular weapon or a currently active Barge special.
    pub can_override_bounds: bool,
    /// Reissue the source movement order after all authored obstacles load.
    pub initial_move_order: Option<NativeAuthoredGameMovementOrder>,
    pub original_health: i32,
    pub size_class: f32,
    /// Actual child trigger geometry, in the same body-local frame as the hull.
    pub healing_zone: Option<ShipShape>,
    pub warp_zone: Option<ShipShape>,
    pub policy_capabilities: NativeAuthoredPolicyCapabilities,
    pub fleet_ship_id: Option<i64>,
    pub policy: Option<NativeAuthoredPolicy>,
    /// Imported CarrierShip.Carrier for an initially parented ordinary or
    /// policy Drone; installed after all ships exist, including forward links.
    pub drone_carrier_id: Option<i64>,
    pub cease_fire: bool,
    pub turrets: Vec<NativeAuthoredTurret>,
    pub special: Option<NativeAuthoredShipSpecial>,
}

#[derive(Clone, Copy)]
pub enum NativeAuthoredGameMovementOrder {
    Point(bees_sim::combat_world::GamePointOrder),
    Direction(f32),
    LockedDirection(f32),
}

#[derive(Clone, Copy, Debug)]
pub struct NativeHealingEligibility {
    pub bee_side: i32,
    pub ship_size_pixels: [u32; 2],
    pub beehive_size_pixels: [u32; 2],
}

/// Capability eligibility is authored at setup; readiness is always queried
/// from the live CombatWorld, never copied from a captured observation mask.
#[derive(Clone, Copy, Debug, Default)]
pub struct NativeAuthoredPolicyCapabilities {
    pub mining: bool,
    pub healing: Option<NativeHealingEligibility>,
    pub warp_human_side: Option<i32>,
}

/// Exact source SquadLifetime. A pooled Squad ID alone is not sufficient.
/// Complete, real native rotating-turret configuration supplied by the
/// original Unity weapon instances, never guessed from ship class.
#[derive(Clone)]
pub struct NativeAuthoredTurret {
    pub aim_at_front_of_ship: Option<bool>,
    pub range_collider: Option<NativeTurretRangeSpec>,
    pub slot: usize,
    pub spec: NativeTurretSpec,
    pub targeting_passes: u8,
    pub ready_to_fire: bool,
    pub is_aligned_with_target: bool,
    pub is_rl_controlled: bool,
    pub rl_fire_requested: bool,
    pub manual_target: Option<Vec2>,
    pub target_ship_id: Option<i64>,
    pub target_asteroid_id: Option<i64>,
    pub target_point: Vec2,
    pub targeting_timer_elapsed: f32,
    pub charge_elapsed_seconds: Option<f32>,
    pub charge_paused: bool,
}

/// Genuine Level/agent binding. Physical mounts and cease-fire remain on
/// NativeAuthoredShip, so ordinary ships need no fabricated policy controller.
#[derive(Clone, Copy)]
pub struct NativeAuthoredPolicy {
    pub frame: PolicyFrame,
    pub movement_disabled: bool,
}

/// Real authored world entities with original source IDs. Unity allocates
/// these monotonically across ships and obstacles, even though its GameState
/// stores them in separate lists. Sort once by that ID at setup to recover
/// original creation order; never reorder the live physics hot path.
#[derive(Clone)]
pub enum NativeAuthoredEntity {
    Ship(NativeAuthoredShip),
    BoxObstacle {
        entity_id: i64,
        prefab_name: String,
        obstacle_kind: ObstacleKind,
        collision_layer: u8,
        pose: Option<Pose>,
        /// Exact Unity primary BoxCollider2D, for a live transformed scene.
        /// None is valid when explicitly spawning an unmodified prefab.
        live_corners: Option<[Vec2; 4]>,
        /// Source SpriteRenderer quad and tint, independent of the collider.
        source_visual: Option<NativeObstacleVisual>,
        /// Source StaticObstacle.KillsShipsOnContact, used by gameplay
        /// and policy scenes through one CombatWorld damage implementation.
        kills_ships_on_contact: bool,
    },
    StaticGeometryObstacle {
        entity_id: i64,
        obstacle_kind: ObstacleKind,
        collision_layer: u8,
        pose: Option<Pose>,
        /// Exact source collider in owning-obstacle local coordinates.
        /// Compound polygons retain separate islands; circles remain exact.
        live_shape: Option<ShipShape>,
        /// Source SpriteRenderer quad and tint, independent of the collider.
        source_visual: Option<NativeObstacleVisual>,
        kills_ships_on_contact: bool,
        source_terrain_visual: Option<u8>,
    },
    /// Real source MapObject with its current primary collider and
    /// optional authored Fire Tank explosion/obstacle relationship.
    /// Gameplay damage and discovery are handled by CombatWorld itself.
    MapObject {
        object: CombatMapObject,
        body: ObstacleBody,
    },
    /// Actual remaining MiningAsteroid resource health and primary collider,
    /// not a decorative radius. Command/policy mining uses this same
    /// physical obstacle and the canonical fleet-credit event path.
    MiningAsteroid {
        obstacle: CombatObstacle,
        body: ObstacleBody,
    },
    /// Physically existing source asteroid or live breakaway shard. Its
    /// family and map-boundary state affect future collision behavior.
    FullCollisionAsteroid {
        entity_id: i64,
        profile: FullAsteroidPrototype,
        pose: Pose,
        velocity: Vec2,
        angular_velocity_degrees: f32,
        health: i32,
        effective_max_health: i32,
        is_shard: bool,
        is_delay_killed: bool,
        delay_kill_timer_elapsed: f32,
        collision_plume: Option<(f32, f32, Option<i64>, Option<Vec2>)>,
        has_entered_map: bool,
        has_touched_map_border: bool,
        shard_family_id: Option<i64>,
    },
    /// Live non-colliding asteroid fragment with its source-owned fade phase.
    AsteroidPiece(AsteroidPieceState),
}

impl NativeAuthoredEntity {
    pub fn entity_id(&self) -> i64 {
        match self {
            Self::Ship(ship) => ship.entity_id,
            Self::AsteroidPiece(piece) => piece.entity_id,
            Self::MapObject { object, .. } => object.entity_id,
            Self::MiningAsteroid { obstacle, .. } => obstacle.entity_id,
            Self::BoxObstacle { entity_id, .. } |
            Self::StaticGeometryObstacle { entity_id, .. } |
            Self::FullCollisionAsteroid { entity_id, .. } => *entity_id,
        }
    }
}

#[derive(Clone)]
pub struct NativeAuthoredSquad {
    pub command_bans: Option<Vec<bees_hivemind::dispatch::LocalCommandKind>>,
    pub name: Option<String>,
    pub hotkey_number: Option<u32>,
    pub original_squad_count: Option<u32>,
    pub owner: SquadLifetime,
    pub side: i32,
    pub members: Vec<i64>,
    /// Source Squad.ItemId of the mother for an already-live Beacon minion.
    pub mother_squad_item_id: Option<i64>,
    pub queen_id: Option<i64>,
    pub queen_wave_sequence: Option<u64>,
    pub initial_move_command: Option<NativeAuthoredMoveCommand>,
    pub initial_aggressive_command: Option<NativeAuthoredAggressiveCommand>,
    pub initial_circle_command: Option<NativeAuthoredCircleCommand>,
    pub initial_friendly_command: Option<NativeAuthoredFriendlyCommand>,
    pub initial_charge_command: Option<NativeAuthoredChargeCommand>,
    pub initial_bombing_command: Option<NativeAuthoredBombingCommand>,
    pub initial_mining_command: Option<NativeAuthoredMiningCommand>,
    pub initial_patrol_command: Option<NativeAuthoredPatrolCommand>,
    pub initial_hold_command: Option<NativeAuthoredHoldCommand>,
    pub initial_scouting_command: Option<NativeAuthoredScoutingCommand>,
    pub initial_heal_command: Option<NativeAuthoredHealCommand>,
    pub initial_full_retreat_command: Option<NativeAuthoredFullRetreatCommand>,
    pub initial_swipe_command: Option<NativeAuthoredSwipeCommand>,
    pub initial_in_and_out_command: Option<NativeAuthoredInAndOutCommand>,
    pub initial_retreat_command: Option<NativeAuthoredRetreatCommand>,
}

#[derive(Clone, Copy)]
pub struct NativeAuthoredMoveCommand {
    pub sequence: u64,
    pub command_kind: bees_hivemind::dispatch::LocalCommandKind,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub scripted: bool,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Clone)]
pub struct NativeAuthoredAggressiveCommand {
    pub sequence: u64,
    pub enemy: SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::ImportedAggressiveState,
}

#[derive(Clone)]
pub struct NativeAuthoredCircleCommand {
    pub sequence: u64,
    pub enemy: SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeCircleInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredFriendlyCommand {
    pub sequence: u64,
    pub target: SquadLifetime,
    pub guard_position: Option<usize>,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: Option<bees_sim::timer::ScaledTimer>,
}

#[derive(Clone)]
pub struct NativeAuthoredChargeCommand {
    pub sequence: u64,
    pub enemy: SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Clone)]
pub struct NativeAuthoredBombingCommand {
    pub sequence: u64,
    pub enemy: SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub fast_poll: bool,
    pub timer_loops: u64,
    pub strikers: Vec<(i64, bool, bool)>,
}

#[derive(Clone)]
pub struct NativeAuthoredMiningCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeMiningInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredPatrolCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub corners: [bees_sim::geometry::Vec2; 4],
}

#[derive(Clone, Copy)]
pub struct NativeAuthoredHoldCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Clone)]
pub struct NativeAuthoredScoutingCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: Option<bees_sim::timer::ScaledTimer>,
    pub state: bees_gameplay::commands::NativeScoutingInitialState,
    pub max_random_distance: f32,
}

#[derive(Clone)]
pub struct NativeAuthoredHealCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeHealInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredFullRetreatCommand {
    pub sequence: u64,
    pub gate_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeFullRetreatInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredSwipeCommand {
    pub sequence: u64,
    pub enemy: bees_hivemind::session::SquadLifetime,
    pub kind: bees_hivemind::dispatch::LocalCommandKind,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeSwipeInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredInAndOutCommand {
    pub sequence: u64,
    pub enemy: bees_hivemind::session::SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeInAndOutInitialState,
}

#[derive(Clone)]
pub struct NativeAuthoredRetreatCommand {
    pub sequence: u64,
    pub enemy: bees_hivemind::session::SquadLifetime,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub state: bees_gameplay::commands::NativeRetreatInitialState,
}

impl NativeAuthoredSquad {
    pub(crate) fn register(self, combat: &CombatWorld, roster: &mut bees_gameplay::squads::NativeSquadRoster)
        -> Result<(), SquadRosterError>
    {
        if let Some(queen_id) = self.queen_id {
            let sequence = self.queen_wave_sequence
                .ok_or(SquadRosterError::InvalidQueenEvent)?;
            if queen_id <= 0 || sequence == 0 || self.members.is_empty() {
                return Err(SquadRosterError::InvalidQueenEvent);
            }
            roster.register_authored_queen_minion(
                combat, self.owner, self.side, &self.members, queen_id, sequence,
            )?;
        } else if self.queen_wave_sequence.is_some() {
            return Err(SquadRosterError::InvalidQueenEvent);
        } else if let Some(mother_id) = self.mother_squad_item_id {
            if mother_id <= 0 || self.members.len() != 1 {
                return Err(SquadRosterError::InvalidBeaconEvent);
            }
            roster.register_authored_beacon(
                combat,
                self.owner,
                self.side,
                self.members[0],
                SquadLifetime {
                    level_id: self.owner.level_id,
                    squad_id: mother_id,
                    lifecycle_id: mother_id as u64,
                },
            )?;
        } else {
            roster.register_squad(combat, self.owner, self.side, &self.members)?;
        }
        roster.set_source_name(self.owner, self.name.clone())?;
        if let Some(count) = self.original_squad_count {
            roster.set_source_hotkey(self.owner, self.hotkey_number, count)?;
        }
        if let Some(bans) = self.command_bans { roster.set_command_bans(self.owner, bans)?; }
        Ok(())
    }
}

/// The original MA-POCA group agent IDs are NOT necessarily runtime ship
/// IDs. Retain their exact source identity and true side; never infer a
/// synthetic group participant from a physical hull.
pub struct NativeAuthoredGroups {
    pub delivery: NativeGroupRewardDelivery,
    pub participants: Vec<(i32, u64)>,
}

/// Faction-wide source knowledge that survives leaving vision range and
/// observer death. Ship order preserves Unity's current HashSet traversal.
#[derive(Clone)]
pub struct NativeAuthoredDiscovery {
    pub side: i32,
    pub ship_ids: Vec<i64>,
    pub obstacle_ids: Vec<i64>,
    pub mining_asteroid_ids: Vec<i64>,
    pub map_object_ids: Vec<i64>,
}

pub struct NativeAuthoredLevel<M, A> {
    /// Present for imported Unity runs, where combat objects and generated
    /// squads consume the same authoritative Stage identity stream.
    pub entity_id_allocator: Option<Arc<std::sync::atomic::AtomicI64>>,
    /// Unity Configuration used by LevelConstructor for automatic Carrier
    /// deck creation. None is a historical scene without this source data.
    pub carrier_deck_configuration: Option<NativeCarrierDeckConfiguration>,
    /// Preserve both unique Stage entity ID and true owning faction for
    /// every future-authored reinforcement hull.
    pub reserved_ship_ids: Vec<(i64, i32)>,
    pub extraction: Option<bees_sim::combat_world::ExtractionZone>,
    pub campaign_dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    pub weapon_rank_frame: Option<i32>,
    pub level_geometry: Option<NativeLevelGeometry>,
    pub world_id: WorldId,
    pub seed: u64,
    pub broadphase_bounds: Aabb,
    pub broadphase_cell_size: f32,
    pub decision_period: NonZeroU32,
    /// Source Stage.MakeShotsHarmless is part of the actual combat rules,
    /// not a training-only damage model; do not assume false.
    pub shots_harmless: bool,
    /// Real source-style lethal MapBorder hazard, when expressly authored.
    /// It is shared by gameplay and policy rather than patched into RL.
    pub lethal_map_borders: bool,
    /// Explicit nonlethal whole-hull arena guard, shared by player, AI and
    /// neural controllers. Mutually exclusive with lethal contact.
    pub constrain_map_borders: bool,
    pub entities: Vec<NativeAuthoredEntity>,
    /// Initial Hive Mind learned visibility, restored before the first
    /// native vision refresh so it cannot synthesize fresh source sightings.
    pub discovery: Vec<NativeAuthoredDiscovery>,
    /// Active direct shots, PowerShots, Rockets, SplitterShots, LaserBeams,
    /// StrikerBombs and explosions captured from an initial Unity scene.
    /// Other lifecycles need more state.
    pub initial_projectiles: Vec<NativeAuthoredProjectile>,
    pub initial_projectile_roots: Vec<NativeAuthoredProjectileRoot>,
    pub squads: Vec<NativeAuthoredSquad>,
    /// Exact scenario count, not a population estimate.
    pub initial_full_asteroids: usize,
    pub randomize_mining_asteroids: bool,
    /// Source Level.SpawnMiningAsteroids inclusive count range. Omission
    /// keeps the ordinary 1..=5 FreePlay setup; authored campaign levels
    /// can specify fixed fields such as Neptune's five or Uranus II's six.
    pub mining_asteroid_spawn_count_range: Option<[u8; 2]>,
    /// Optional Level-script overrides applied after each source MiningAsteroid
    /// has been initialized from its Stage prefab.
    pub mining_asteroid_positions: Option<Vec<[f32; 2]>>,
    pub randomize_static_obstacles: bool,
    /// Source dedicated-RL corner-cell layout. None keeps the ordinary
    /// FreePlay random obstacle generator and its original RNG stream.
    pub rl_training_obstacle_corridor_half_width: Option<f32>,
    pub rl_training_obstacle_seed: Option<i32>,
    pub collision_asteroid_timer:
        Option<bees_gameplay::level_rules::NativeCollisionAsteroidTimerSpec>,
    /// Map-local asteroid spawn bounds; imported Unity Levels must supply
    /// their own. The immutable prefab palette remains shared by the Stage.
    pub spawn_map_geometry: Option<(Aabb, Vec2)>,
    /// Already configured with true starting TSV, sides, timeout and
    /// discovery baselines. It is NOT reconstructed from combat geometry.
    pub episode: NativeEpisodeRewardCoordinator,
    /// None for rendered game without group rewards; Some for source MA-POCA
    /// with original group identities. The same single event processor
    /// publishes group rewards and terminal/ELO markers.
    pub groups: Option<NativeAuthoredGroups>,
    pub metadata: M,
    pub allocate_minion: A,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeCarrierDeckConfiguration {
    pub squad_count: i32,
    pub drones_per_squad: i32,
    pub strikers_per_squad: i32,
}

#[derive(Clone)]
pub struct NativeAuthoredProjectile {
    pub entity_id: i64,
    pub projectile_type: u8,
    pub owner: ShotOwner,
    pub power: i32,
    pub motion: ProjectileMotion,
    pub rotation_degrees: f32,
    pub rocket_timer_elapsed_seconds: Option<f32>,
    pub rocket_timer_start_immediate: bool,
    pub beam_length_scale: Option<f32>,
    pub beam_weapon_slot: Option<u8>,
    pub target_id: Option<i64>,
    pub ignored_ship_ids: Vec<i64>,
    pub piercing_hit_ship_ids: Vec<i64>,
    pub striker_bomb: Option<NativeAuthoredStrikerBomb>,
    pub explosion: Option<NativeAuthoredExplosion>,
}

#[derive(Clone)]
pub struct NativeAuthoredStrikerBomb {
    pub contacted_ship_id: i64,
    pub shooter_fleet_ship_id: i64,
    pub pending_damage: bool,
    pub timer_elapsed_seconds: f32,
    pub local_offset: Vec2,
    pub local_rotation: f32,
}

#[derive(Clone)]
pub struct NativeAuthoredExplosion {
    pub elapsed_seconds: f32,
    pub radius: f32,
    pub harmless: bool,
    pub hit_ship_ids: Vec<i64>,
    pub hit_obstacle_ids: Vec<i64>,
}

#[derive(Clone)]
pub struct NativeAuthoredProjectileRoot {
    pub root_id: i64,
    pub shooter_id: i64,
    pub shooter_side: i32,
    pub live_projectiles: usize,
    pub enemy_contact: bool,
    pub near_enemy: bool,
}

#[derive(Debug)]
pub enum NativeSceneBuildError {
    EmptyScene,
    MissingShipAsset(u8),
    Combat(CombatWorldError),
    Squad(SquadRosterError),
    Command(bees_gameplay::commands::GameCommandError),
    IncompleteSquadRoster,
    MissingLiveBoxPose(i64),
    MissingLiveStaticGeometryPose(i64),
    Navigation(NavigationError),
    Perception(CombatPerceptionError),
    Vision(NativeLevelVisionError),
    Group(GroupRewardError),
    GroupConfiguration(NativeLevelEventError),
    InitialMining(NativeLevelEventError),
    InitialDiscovery(NativeEpisodeRewardError),
    CampaignDialogue(NativeLevelEventError),
    CollisionAsteroidTimer(&'static str),
}

#[derive(Debug)]
pub enum NativeRuntimeBuildError {
    EmptyLevels,
    /// An imported policy-only Level failed source validation or could
    /// not map its actual policy teams to loaded model slots.
    Imported(crate::unity_scene_snapshot::NativePolicyOnlyLevelError),
    /// A single batched native runtime has ONE physics fixed dt. Mixed
    /// source stage clocks must not silently run at the first one's rate.
    MixedSourceStage { expected: String, actual: String },
    Scene(NativeSceneBuildError),
    Simulation(&'static str),
    Host(HostInitError),
}

impl NativeSceneAssets {
    /// Assemble multiple fully authored worlds and the ONE batched gameplay/
    /// inference/notification host. No cloned physics worlds or alternate
    /// rendering/worker simulation are constructed. The caller provides the
    /// complete Level metadata and real policy backend.
    pub fn build_runtime<M, A, B, S>(
        &self,
        fixed_dt_seconds: f32,
        levels: impl IntoIterator<Item = NativeAuthoredLevel<M, A>>,
        model: B,
        connection: DurableHiveMindConnection,
        sink: S,
    ) -> Result<NativeHostRuntime<M, A, B, S>, NativeRuntimeBuildError>
    where
        M: NativeLevelRewardMetadata + NativeLevelCommandContext +
            NativeLevelActivationContext + NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.build_runtime_with_steps(fixed_dt_seconds, levels.into_iter()
            .map(|level| (fixed_dt_seconds, level)), model, connection, sink)
    }

    pub(crate) fn build_runtime_with_steps<M, A, B, S>(
        &self,
        default_fixed_step: f32,
        levels: impl IntoIterator<Item = (f32, NativeAuthoredLevel<M, A>)>,
        model: B,
        connection: DurableHiveMindConnection,
        sink: S,
    ) -> Result<NativeHostRuntime<M, A, B, S>, NativeRuntimeBuildError>
    where
        M: NativeLevelRewardMetadata + NativeLevelCommandContext +
            NativeLevelActivationContext + NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        let mut simulation = Simulation::new(
            self.level_rules(), default_fixed_step,
        ).map_err(NativeRuntimeBuildError::Simulation)?;
        let mut worlds = Vec::new();
        for (fixed_step, authored) in levels {
            let world = self.build_level(authored)
                .map_err(NativeRuntimeBuildError::Scene)?;
            worlds.push((world, fixed_step));
        }
        if worlds.is_empty() {
            return Err(NativeRuntimeBuildError::EmptyLevels);
        }
        simulation.add_worlds_with_fixed_steps(worlds)
            .map_err(NativeRuntimeBuildError::Simulation)?;
        NativeHostRuntime::new(simulation, model, connection, sink)
            .map_err(NativeRuntimeBuildError::Host)
    }

    /// A failed setup leaves no partially registered Simulation world.
    /// Ship/asteroid collider geometry comes from the same imported assets
    /// used by the game renderer, with one CombatWorld and one squad roster.
    pub fn build_level<M, A>(
        &self,
        authored: NativeAuthoredLevel<M, A>,
    ) -> Result<World<NativeLevelState<M, A>>, NativeSceneBuildError>
    where
        M: NativeLevelCommandContext + NativeLevelRewardMetadata,
    {
        self.build_level_inner(authored, None)
    }

    /// Rebuild a completed Level while retaining its Stage-owned asteroid
    /// pools. Carryover happens after the new map's settings are installed
    /// but before its initial asteroids consume prefab or speed randomness.
    pub fn build_level_with_stage_pools<M, A>(
        &self,
        authored: NativeAuthoredLevel<M, A>,
        previous: &CombatWorld,
    ) -> Result<World<NativeLevelState<M, A>>, NativeSceneBuildError>
    where
        M: NativeLevelCommandContext + NativeLevelRewardMetadata,
    {
        self.build_level_inner(authored, Some(previous))
    }

    fn build_level_inner<M, A>(
        &self,
        authored: NativeAuthoredLevel<M, A>,
        previous: Option<&CombatWorld>,
    ) -> Result<World<NativeLevelState<M, A>>, NativeSceneBuildError>
    where
        M: NativeLevelCommandContext + NativeLevelRewardMetadata,
    {
        if authored.entities.is_empty() {
            return Err(NativeSceneBuildError::EmptyScene);
        }
        let entity_id_allocator = authored.entity_id_allocator;
        let authored_discovery = authored.discovery;
        let mut combat = CombatWorld::new(
            authored.broadphase_bounds,
            authored.broadphase_cell_size,
            self.projectile_catalog(),
        ).map_err(NativeSceneBuildError::Combat)?;
        self.configure_combat_world_for_map(
            &mut combat, authored.spawn_map_geometry,
        )
            .map_err(NativeSceneBuildError::Combat)?;
        if let Some(previous) = previous {
            combat.inherit_stage_asteroid_pools(previous);
        }
        combat.shots_harmless = authored.shots_harmless;
        combat.configure_map_border_behavior(
            authored.lethal_map_borders, authored.constrain_map_borders,
        ).map_err(NativeSceneBuildError::Combat)?;
        if let Some(zone) = authored.extraction {
            combat.configure_extraction(zone).map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(frame) = authored.weapon_rank_frame {
            combat.enable_automatic_weapon_targeting(frame).map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(geometry) = authored.level_geometry {
            combat.configure_level_geometry(geometry).map_err(NativeSceneBuildError::Combat)?;
        }

        // Unity assigns GameState entity IDs from a monotonic Stage pool.
        // Imported ships, obstacles and active shots arrive separately;
        // sort their original IDs once at setup, never in the hot path.
        let mut entities = authored.entities;
        enum InitialSpawn {
            Entity(NativeAuthoredEntity),
            Projectile(NativeAuthoredProjectile),
        }
        impl InitialSpawn {
            fn entity_id(&self) -> i64 {
                match self {
                    Self::Entity(entity) => entity.entity_id(),
                    Self::Projectile(projectile) => projectile.entity_id,
                }
            }
        }
        let mut initial_spawns = entities.drain(..).map(InitialSpawn::Entity)
            .chain(authored.initial_projectiles.into_iter().map(InitialSpawn::Projectile))
            .collect::<Vec<_>>();
        let tracked_roots = authored.initial_projectile_roots;
        let mut reserved = authored.reserved_ship_ids;
        reserved.sort_unstable_by_key(|&(id, _)| id);
        let mut reserved = reserved.into_iter().peekable();
        let mut attachments = Vec::new();
        let mut initial_move_orders = Vec::new();
        initial_spawns.sort_unstable_by_key(InitialSpawn::entity_id);
        for spawn in initial_spawns {
            while reserved.peek().is_some_and(|&(id, _)| id < spawn.entity_id()) {
                let (id, side) = reserved.next().expect("next reserved ship");
                combat.reserve_future_ship_id(id, side)
                    .map_err(NativeSceneBuildError::Combat)?;
            }
            let entity = match spawn {
                InitialSpawn::Entity(entity) => entity,
                InitialSpawn::Projectile(projectile) => {
                    let projectile_catalog = self.projectile_catalog();
                    let asset = projectile_catalog.by_type(projectile.projectile_type)
                        .ok_or(NativeSceneBuildError::Combat(
                            CombatWorldError::InvalidProjectileType(projectile.projectile_type),
                        ))?;
                    let mut metadata = if let Some(bomb) = projectile.striker_bomb.as_ref() {
                        let target_id = projectile.target_id.ok_or(
                            NativeSceneBuildError::Combat(
                                CombatWorldError::InvalidRecoveryCheckpoint,
                            ),
                        )?;
                        let mut metadata = CombatProjectile::new_striker_bomb(
                            projectile.entity_id, projectile.owner, projectile.power,
                            target_id, bomb.shooter_fleet_ship_id,
                        ).map_err(NativeSceneBuildError::Combat)?;
                        metadata.restore_striker_bomb_state(
                            bomb.pending_damage, bomb.timer_elapsed_seconds,
                            bomb.local_offset, bomb.local_rotation,
                        ).map_err(NativeSceneBuildError::Combat)?;
                        metadata
                    } else {
                        CombatProjectile::new(
                            projectile.entity_id, projectile.projectile_type,
                            projectile.owner, projectile.power, asset.rocket_max_speed,
                            asset.explosion_events.clone(), asset.split_count,
                        ).map_err(NativeSceneBuildError::Combat)?
                    };
                    if let Some(explosion) = projectile.explosion.as_ref() {
                        metadata.restore_explosion_state(
                            explosion.elapsed_seconds, explosion.harmless,
                            &explosion.hit_ship_ids, &explosion.hit_obstacle_ids,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some(elapsed) = projectile.rocket_timer_elapsed_seconds {
                        metadata.restore_rocket_timer(
                            elapsed, projectile.rocket_timer_start_immediate,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    metadata.ignored_ships.extend(projectile.ignored_ship_ids);
                    if projectile.projectile_type == 4 {
                        metadata.restore_power_shot_contacts(
                            &projectile.piercing_hit_ship_ids,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    let mut body = asset.spawn_physics_body(
                        projectile.entity_id, projectile.motion,
                        projectile.rotation_degrees,
                    ).map_err(|error| NativeSceneBuildError::Combat(
                        CombatWorldError::Physics(error),
                    ))?;
                    if let Some(explosion) = projectile.explosion.as_ref() {
                        body.replace_circle_radius(explosion.radius)
                            .map_err(|error| NativeSceneBuildError::Combat(
                                CombatWorldError::Physics(error),
                            ))?;
                    }
                    combat.add_projectile(metadata, body)
                        .map_err(NativeSceneBuildError::Combat)?;
                    if projectile.projectile_type == 8 {
                        let slot = projectile.beam_weapon_slot.ok_or(
                            NativeSceneBuildError::Combat(
                                CombatWorldError::InvalidRecoveryCheckpoint,
                            ),
                        )?;
                        let length_scale = projectile.beam_length_scale.ok_or(
                            NativeSceneBuildError::Combat(
                                CombatWorldError::InvalidRecoveryCheckpoint,
                            ),
                        )?;
                        combat.restore_authored_beam(
                            projectile.entity_id, slot, length_scale,
                            &projectile.piercing_hit_ship_ids,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some(target_id) = projectile.target_id {
                        combat.reserve_projectile_damage(projectile.entity_id, target_id)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                    continue;
                }
            };
            match entity {
                NativeAuthoredEntity::Ship(ship) => {
                    let entity_id = ship.entity_id;
                    let initial_move_order = ship.initial_move_order;
                    attachments.extend(spawn_authored_ship(self.ship_catalog(), &mut combat, ship, false)?);
                    if let Some(order) = initial_move_order {
                        initial_move_orders.push((entity_id, order));
                    }
                }
                NativeAuthoredEntity::AsteroidPiece(piece) => {
                    combat.add_authored_asteroid_piece(piece)
                        .map_err(NativeSceneBuildError::Combat)?;
                }
                NativeAuthoredEntity::BoxObstacle {
                    entity_id, prefab_name, obstacle_kind, collision_layer,
                    pose, live_corners, source_visual,
                    kills_ships_on_contact,
                } => {
                    if let Some(corners) = live_corners {
                        let pose = pose.ok_or(
                            NativeSceneBuildError::MissingLiveBoxPose(entity_id)
                        )?;
                        combat.spawn_live_box_obstacle(
                            entity_id, pose, collision_layer, obstacle_kind, corners,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    } else {
                        combat.spawn_box_obstacle(
                            self.box_catalog(), &prefab_name, entity_id, pose,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some(visual) = source_visual {
                        combat.set_static_obstacle_visual(entity_id, visual)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                    if kills_ships_on_contact {
                        combat.configure_lethal_static_obstacle(entity_id)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                }
                NativeAuthoredEntity::FullCollisionAsteroid {
                    entity_id, profile, pose, velocity,
                    angular_velocity_degrees, health, effective_max_health,
                    is_shard, is_delay_killed, delay_kill_timer_elapsed,
                    collision_plume,
                    has_entered_map, has_touched_map_border,
                    shard_family_id,
                } => {
                    combat.spawn_authored_full_collision_asteroid(
                        entity_id, profile, pose, velocity,
                        angular_velocity_degrees, health, effective_max_health,
                        is_shard, is_delay_killed, delay_kill_timer_elapsed,
                    ).map_err(NativeSceneBuildError::Combat)?;
                    combat.restore_asteroid_border_state(entity_id,
                        bees_sim::combat_world::AsteroidBorderState {
                            has_entered_map, has_touched_map_border,
                        }).map_err(NativeSceneBuildError::Combat)?;
                    if let Some(family_id) = shard_family_id {
                        combat.register_asteroid_shard(entity_id, family_id)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some((length, elapsed, partner, retired_position)) = collision_plume {
                        combat.restore_asteroid_collision_plume(
                            entity_id, length, elapsed, partner, retired_position,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                }
                NativeAuthoredEntity::MapObject { object, body } => {
                    combat.add_map_object(object, body)
                        .map_err(NativeSceneBuildError::Combat)?;
                }
                NativeAuthoredEntity::MiningAsteroid { obstacle, body } => {
                    combat.add_obstacle(obstacle, body)
                        .map_err(NativeSceneBuildError::Combat)?;
                }
                NativeAuthoredEntity::StaticGeometryObstacle {
                    entity_id, obstacle_kind, collision_layer, pose, live_shape,
                    source_visual, kills_ships_on_contact, source_terrain_visual,
                } => {
                    if let Some(shape) = live_shape {
                        let pose = pose.ok_or(
                            NativeSceneBuildError::MissingLiveStaticGeometryPose(entity_id)
                        )?;
                        combat.spawn_live_static_geometry_obstacle(
                            entity_id, pose, collision_layer, obstacle_kind, shape,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    } else {
                        combat.spawn_polygon_obstacle(
                            self.polygon_catalog(), entity_id, pose,
                        ).map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some(visual) = source_visual {
                        combat.set_static_obstacle_visual(entity_id, visual)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                    if kills_ships_on_contact {
                        combat.configure_lethal_static_obstacle(entity_id)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                    if let Some(visual) = source_terrain_visual {
                        combat.set_static_terrain_visual(entity_id, visual)
                            .map_err(NativeSceneBuildError::Combat)?;
                    }
                }
            }
        }
        for root in tracked_roots {
            combat.restore_tracked_projectile_root(
                root.root_id, root.shooter_id, root.shooter_side,
                root.live_projectiles, root.enemy_contact, root.near_enemy,
            ).map_err(NativeSceneBuildError::Combat)?;
        }
        for (id, side) in reserved {
            combat.reserve_future_ship_id(id, side).map_err(NativeSceneBuildError::Combat)?;
        }
        let initial_barge_charges = attachments.iter().filter_map(|ship|
            ship.special.as_ref().and_then(|special|
                special.initial_barge_charge().map(|initial|
                    (ship.id, initial)))
        ).collect::<Vec<_>>();
        install_ship_attachments(&mut combat, attachments)?;
        for (ship_id, order) in initial_move_orders {
            match order {
                NativeAuthoredGameMovementOrder::Point(order) => {
                    combat.move_ship_to_point(ship_id, order)
                        .map_err(NativeSceneBuildError::Combat)?;
                }
                NativeAuthoredGameMovementOrder::Direction(direction) => {
                    if !combat.move_ship_in_direction(ship_id, direction)
                        .map_err(NativeSceneBuildError::Combat)? {
                        return Err(NativeSceneBuildError::Combat(
                            CombatWorldError::InvalidGameMovementOrder,
                        ));
                    }
                }
                NativeAuthoredGameMovementOrder::LockedDirection(direction) => {
                    if !combat.restore_locked_ship_direction(ship_id, direction)
                        .map_err(NativeSceneBuildError::Combat)? {
                        return Err(NativeSceneBuildError::Combat(
                            CombatWorldError::InvalidGameMovementOrder,
                        ));
                    }
                }
            }
        }
        // Source charges retain their one physical timer owner after the
        // imported heading and Bomb lease have both been installed.
        for (ship_id, initial) in initial_barge_charges {
            if initial.command_owned {
                combat.restore_command_game_barge_charge(ship_id, initial)
            } else {
                combat.restore_manual_game_barge_charge(ship_id, initial)
            }.map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(allocator) = entity_id_allocator {
            combat.share_entity_id_allocator(allocator)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        combat.seal_authored_ship_recovery();
        if let Some(escort) = authored.episode.escort_status() {
            // The physics trigger and episode terminal share one target.
            combat.configure_escort_target(escort.escorted_ship_id)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if combat.total_living_ships() == 0 {
            return Err(NativeSceneBuildError::EmptyScene);
        }
        let mut events = NativeLevelEventProcessor::new(authored.episode);
        // Seed the same live economic ledger that future mining updates and
        // deaths will mutate. This preserves an imported Level's authentic
        // starting FleetShip cargo without a shadow observation accumulator.
        // Native-authored training scenes normally begin with zero cargo.
        for ship in combat.ships() {
            if ship.vitals.is_dead() { continue; }
            let Some(mined) = authored.metadata.current_mined_tsv(ship.entity_id)
                else { continue; };
            if mined != 0 {
                events.record_mined_value(&combat, ship.entity_id, mined)
                    .map_err(NativeSceneBuildError::InitialMining)?;
            }
        }
        if let Some(mut groups) = authored.groups {
            for (side, agent_id) in groups.participants {
                groups.delivery.register_agent(side, agent_id)
                    .map_err(NativeSceneBuildError::Group)?;
            }
            events.configure_group_delivery(groups.delivery)
                .map_err(NativeSceneBuildError::GroupConfiguration)?;
        }
        // Stage allocates ItemIds at Squad.Setup. Register in that order so
        // a Beacon's already-live mother always exists before its minion,
        // while retaining the source Level's squad creation order.
        let mut squads = authored.squads;
        squads.sort_unstable_by_key(|squad| squad.owner.squad_id);
        let mut imported_move_commands = Vec::new();
        let mut imported_aggressive_commands = Vec::new();
        let mut imported_circle_commands = Vec::new();
        let mut imported_friendly_commands = Vec::new();
        let mut imported_charge_commands = Vec::new();
        let mut imported_bombing_commands = Vec::new();
        let mut imported_mining_commands = Vec::new();
        let mut imported_patrol_commands = Vec::new();
        let mut imported_hold_commands = Vec::new();
        let mut imported_scouting_commands = Vec::new();
        let mut imported_heal_commands = Vec::new();
        let mut imported_full_retreat_commands = Vec::new();
        let mut imported_swipe_commands = Vec::new();
        let mut imported_in_and_out_commands = Vec::new();
        let mut imported_retreat_commands = Vec::new();
        for squad in squads {
            let owner = squad.owner;
            let initial_command = squad.initial_move_command;
            let initial_aggressive = squad.initial_aggressive_command.clone();
            let initial_circle = squad.initial_circle_command.clone();
            let initial_friendly = squad.initial_friendly_command.clone();
            let initial_charge = squad.initial_charge_command.clone();
            let initial_bombing = squad.initial_bombing_command.clone();
            let initial_mining = squad.initial_mining_command.clone();
            let initial_patrol = squad.initial_patrol_command.clone();
            let initial_hold = squad.initial_hold_command;
            let initial_scouting = squad.initial_scouting_command.clone();
            let initial_heal = squad.initial_heal_command.clone();
            let initial_full_retreat = squad.initial_full_retreat_command.clone();
            let initial_swipe = squad.initial_swipe_command.clone();
            let initial_in_and_out = squad.initial_in_and_out_command.clone();
            let initial_retreat = squad.initial_retreat_command.clone();
            squad.register(&combat, events.roster_mut()).map_err(NativeSceneBuildError::Squad)?;
            if let Some(command) = initial_command {
                imported_move_commands.push((owner, command));
            }
            if let Some(command) = initial_aggressive {
                imported_aggressive_commands.push((owner, command));
            }
            if let Some(command) = initial_circle {
                imported_circle_commands.push((owner, command));
            }
            if let Some(command) = initial_friendly {
                imported_friendly_commands.push((owner, command));
            }
            if let Some(command) = initial_charge {
                imported_charge_commands.push((owner, command));
            }
            if let Some(command) = initial_bombing {
                imported_bombing_commands.push((owner, command));
            }
            if let Some(command) = initial_mining {
                imported_mining_commands.push((owner, command));
            }
            if let Some(command) = initial_patrol {
                imported_patrol_commands.push((owner, command));
            }
            if let Some(command) = initial_hold {
                imported_hold_commands.push((owner, command));
            }
            if let Some(command) = initial_scouting {
                imported_scouting_commands.push((owner, command));
            }
            if let Some(command) = initial_heal {
                imported_heal_commands.push((owner, command));
            }
            if let Some(command) = initial_full_retreat {
                imported_full_retreat_commands.push((owner, command));
            }
            if let Some(command) = initial_swipe {
                imported_swipe_commands.push((owner, command));
            }
            if let Some(command) = initial_in_and_out {
                imported_in_and_out_commands.push((owner, command));
            }
            if let Some(command) = initial_retreat {
                imported_retreat_commands.push((owner, command));
            }
        }
        if !events.roster().covers_live_roster(&combat) {
            return Err(NativeSceneBuildError::IncompleteSquadRoster);
        }
        for (owner, command) in imported_move_commands {
            events.restore_imported_move_command(
                &combat, owner, command.sequence, command.command_kind,
                command.shooting, command.scripted,
                command.command_poll, command.timeout,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_aggressive_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_aggressive_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_circle_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_circle_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_friendly_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_friendly_command(
                &combat, order, command.target, command.sequence, command.shooting,
                command.command_poll, command.timeout, command.guard_position,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_charge_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_charge_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.timeout,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_bombing_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_bombing_run_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.fast_poll, command.timer_loops,
                &command.strikers,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_mining_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_mining_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_patrol_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_patrol_command(
                order, command.sequence, command.shooting,
                command.command_poll, command.corners,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_hold_commands {
            events.restore_imported_hold_command(
                owner, command.sequence, command.shooting, command.timeout,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_scouting_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_scouting_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.timeout, command.state,
                command.max_random_distance,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_heal_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_heal_command(
                &mut combat, order, command.sequence, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_full_retreat_commands {
            let setup = authored.metadata.imported_squad_order(
                &combat, events.roster(), owner,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: None,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: None,
                scouting: None,
            };
            events.restore_imported_full_retreat_command(
                &mut combat, order, command.sequence, command.shooting,
                command.command_poll, command.timeout, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_swipe_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_swipe_command(
                &combat, order, command.sequence, command.kind, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_in_and_out_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_in_and_out_command(
                &combat, order, command.sequence, command.shooting,
                command.command_poll, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        for (owner, command) in imported_retreat_commands {
            let setup = authored.metadata.imported_aggressive_order(
                &combat, events.roster(), owner, command.enemy,
            ).map_err(NativeSceneBuildError::Command)?;
            if setup.owner != owner || setup.enemy.owner != command.enemy {
                return Err(NativeSceneBuildError::Command(
                    bees_gameplay::commands::GameCommandError::InvalidCombatSnapshot,
                ));
            }
            let order = bees_gameplay::commands::NativeSquadOrder {
                targeting: setup.targeting,
                owner: setup.owner,
                members: &setup.members,
                squad_center: setup.squad_center,
                formation: setup.formation,
                enemy: Some(setup.enemy),
                scouting: None,
            };
            events.restore_imported_retreat_command(
                &combat, order, command.sequence, command.shooting, command.state,
            ).map_err(NativeSceneBuildError::Command)?;
        }
        let mut state = NativeLevelState::with_decision_period(
            combat, events, authored.metadata, authored.allocate_minion,
            authored.decision_period,
        );
        state.decisions.synchronize(&state.combat, 0);
        state.decisions.set_agent_periods(
            state.combat.bound_policy_agent_bindings().filter_map(
                |(ship_id, _)| state.metadata
                    .decision_period_for_agent(ship_id)
                    .map(|period| (ship_id, period)),
            ),
        );
        if let Some(dialogue) = authored.campaign_dialogue {
            state.configure_campaign_dialogue(dialogue).map_err(NativeSceneBuildError::CampaignDialogue)?;
        }
        let mut world = World::new(authored.world_id, authored.seed, state);
        let mut static_discovery = 0_i32;
        if authored.randomize_static_obstacles {
            let values = if let Some(minimum_corridor_half_width) =
                authored.rl_training_obstacle_corridor_half_width
            {
                // Unity gives the training environment its own seeded
                // EnvironmentStreamSalt. Keep terrain draws out of the
                // CombatWorld stream so obstacle generation cannot shift
                // asteroid or gameplay randomness.
                let terrain_seed = authored.rl_training_obstacle_seed
                    .ok_or(NativeSceneBuildError::Combat(CombatWorldError::InvalidObstacle))?;
                let mut terrain_random = DotNetRandom::new(terrain_seed);
                freeplay_terrain::spawn_rl_training(
                    &mut world.state.combat, &mut terrain_random,
                    authored.broadphase_bounds, minimum_corridor_half_width,
                    self.box_catalog(),
                )
            } else {
                freeplay_terrain::spawn(&mut world.state.combat, &mut world.random,
                    authored.broadphase_bounds, self.box_catalog())
            }.map_err(NativeSceneBuildError::Combat)?;
            static_discovery = values.iter().try_fold(0_i32, |total, (_, value)|
                total.checked_add(*value)).ok_or(
                    NativeSceneBuildError::Combat(CombatWorldError::InvalidObstacle),
                )?;
            world.state.metadata.register_generated_static_discovery(&values);
        }
        if let Some(timer) = authored.collision_asteroid_timer {
            world.state.configure_collision_asteroid_timer(timer, &mut world.random)
                .map_err(NativeSceneBuildError::CollisionAsteroidTimer)?;
        }
        for _ in 0..authored.initial_full_asteroids {
            world.state.combat.spawn_next_full_collision_asteroid(
                &mut world.random,
            ).map_err(NativeSceneBuildError::Combat)?;
        }
        let mining_discovery = if authored.randomize_mining_asteroids {
            let (bounds, half) = authored.spawn_map_geometry.unwrap_or_else(|| (
                authored.broadphase_bounds,
                (authored.broadphase_bounds.max - authored.broadphase_bounds.min) * 0.5,
            ));
            mining_field::spawn(&mut world.state.combat, &mut world.random, bounds, half,
                authored.mining_asteroid_spawn_count_range,
                authored.mining_asteroid_positions.as_deref())
                .map_err(NativeSceneBuildError::Combat)?
        } else { 0 };
        if static_discovery != 0 || mining_discovery != 0 {
            world.state.events.episode_mut().add_initial_terrain_discovery(
                mining_discovery, static_discovery,
            ).map_err(NativeSceneBuildError::InitialDiscovery)?;
        }
        // Build the Level's pathfinding clearance from the same authored
        // physical objects that gameplay and rendering use. Once at world
        // construction, never as a fabricated empty grid per policy tick.
        world.state.metadata.initialize_navigation_from_world(
            &world.state.combat,
        ).map_err(NativeSceneBuildError::Navigation)?;
        for discovery in authored_discovery {
            let learned = world.state.combat.discovery_mut();
            for (kind, ids) in [
                (bees_sim::level_discovery::DiscoveryKind::Ship, discovery.ship_ids),
                (bees_sim::level_discovery::DiscoveryKind::Obstacle, discovery.obstacle_ids),
                (bees_sim::level_discovery::DiscoveryKind::MiningAsteroid, discovery.mining_asteroid_ids),
                (bees_sim::level_discovery::DiscoveryKind::MapObject, discovery.map_object_ids),
            ] {
                for id in ids {
                    learned.record(discovery.side, kind, id).map_err(|_|
                        NativeSceneBuildError::Combat(CombatWorldError::InvalidObstacle),
                    )?;
                }
            }
        }
        // First native decision at tick zero observes initial physical
        // visibility, not an empty fabricated exploration grid.
        world.state.refresh_vision_and_rewards(0)
            .map_err(NativeSceneBuildError::Vision)?;
        world.state.metadata.update_observation_memory(
            &world.state.combat,
            world.state.events.normalized_episode_progress(),
        ).map_err(NativeSceneBuildError::Perception)?;
        Ok(world)
    }
}

pub(crate) struct SpawnedShipAttachments {
    id: i64,
    policy: bool,
    weapon: Option<bees_sim::combat_world::NativeSpecialWeaponSpec>,
    special: Option<NativeAuthoredShipSpecial>,
    carrier: Option<i64>,
    rank_alias: Option<NativeWeaponRankSource>,
}

pub(crate) fn spawn_authored_ship(
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    combat: &mut CombatWorld,
    ship: NativeAuthoredShip,
    reserved: bool,
) -> Result<Option<SpawnedShipAttachments>, NativeSceneBuildError> {
    let asset = catalog.by_type(ship.ship_type)
        .ok_or(NativeSceneBuildError::MissingShipAsset(ship.ship_type))?;
    if reserved {
        combat.spawn_reserved_ship(asset, ship.entity_id, ship.side, ship.vitals, ship.motion)
    } else {
        combat.spawn_ship(asset, ship.entity_id, ship.side, ship.vitals, ship.motion)
    }.map_err(NativeSceneBuildError::Combat)?;
    if let Some(source) = ship.combat_activity {
        combat.configure_combat_activity(ship.entity_id, source)
            .map_err(NativeSceneBuildError::Combat)?;
    }
    combat.configure_ship_game_movement(ship.entity_id, ship.game_movement)
        .map_err(NativeSceneBuildError::Combat)?;
    combat.configure_ship_path_clearance(ship.entity_id, ship.path_clearance)
        .map_err(NativeSceneBuildError::Combat)?;
    combat.configure_ship_bounds_override(ship.entity_id, ship.can_override_bounds)
        .map_err(NativeSceneBuildError::Combat)?;
    combat.configure_game_ship_original_health(
        ship.entity_id, ship.original_health,
    ).map_err(NativeSceneBuildError::Combat)?;
    combat.set_ship_collision_profile(ship.entity_id, ShipCollisionProfile {
        size_class: ship.size_class, original_health: ship.original_health,
    }).map_err(NativeSceneBuildError::Combat)?;
    if let Some(shape) = ship.healing_zone {
        combat.configure_beehive_healing_zone(ship.entity_id, shape)
            .map_err(NativeSceneBuildError::Combat)?;
    }
    if let Some(shape) = ship.warp_zone {
        combat.configure_warp_gate_zone(ship.entity_id, shape)
            .map_err(NativeSceneBuildError::Combat)?;
    }
    if let Some(fleet_id) = ship.fleet_ship_id {
        combat.set_ship_fleet_identity(ship.entity_id, fleet_id)
            .map_err(NativeSceneBuildError::Combat)?;
    }
    let is_policy = ship.policy.is_some();
    if let Some(policy) = ship.policy {
        combat.bind_policy_ship(
            ship.entity_id, policy.frame, policy.movement_disabled,
        ).map_err(NativeSceneBuildError::Combat)?;
        if ship.policy_capabilities.mining {
            combat.configure_policy_mining(ship.entity_id)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(heal) = ship.policy_capabilities.healing {
            combat.configure_policy_healing(ship.entity_id, heal.bee_side,
                heal.ship_size_pixels, heal.beehive_size_pixels)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(side) = ship.policy_capabilities.warp_human_side {
            combat.configure_policy_warp(ship.entity_id, side)
                .map_err(NativeSceneBuildError::Combat)?;
        }
    }
    // Physical IDs are sorted for deterministic creation, not for the
    // FleetShip object's ownership graph. Register independent rank roots
    // now and resolve aliases after the whole deployment exists.
    let rank_alias = ship.weapon_rank_source.filter(|source|
        source.fleet_owner_ship_id != ship.entity_id);
    if let Some(source) = ship.weapon_rank_source.filter(|source|
        source.fleet_owner_ship_id == ship.entity_id)
    {
        combat.configure_weapon_rank_source(source).map_err(NativeSceneBuildError::Combat)?;
    }
    if let Some(geometry) = ship.target_geometry {
        combat.configure_ship_target_geometry(ship.entity_id, geometry)
            .map_err(NativeSceneBuildError::Combat)?;
    }
    combat.set_ship_cease_fire(ship.entity_id, ship.cease_fire)
        .map_err(NativeSceneBuildError::Combat)?;
    for turret in ship.turrets {
        if is_policy {
            combat.configure_policy_turret(ship.entity_id, turret.slot, turret.spec)
        } else {
            combat.configure_game_turret(ship.entity_id, turret.slot, turret.spec)
        }.map_err(NativeSceneBuildError::Combat)?;
        if let Some(front) = turret.aim_at_front_of_ship {
            combat.configure_turret_target_geometry(ship.entity_id, turret.slot, front)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(range) = turret.range_collider {
            combat.configure_turret_range(ship.entity_id, turret.slot, range)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        combat.restore_turret_targeting_state(
            ship.entity_id, turret.slot, turret.targeting_passes,
            turret.ready_to_fire, turret.is_aligned_with_target,
            turret.is_rl_controlled, turret.rl_fire_requested,
            turret.target_point, turret.targeting_timer_elapsed,
        ).map_err(NativeSceneBuildError::Combat)?;
        if let Some(target) = turret.manual_target {
            combat.restore_turret_manual_target(ship.entity_id, turret.slot, target)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(target_id) = turret.target_ship_id {
            combat.restore_turret_target_ship(ship.entity_id, turret.slot, target_id)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(target_id) = turret.target_asteroid_id {
            combat.restore_turret_target_asteroid(ship.entity_id, turret.slot, target_id)
                .map_err(NativeSceneBuildError::Combat)?;
        }
        if let Some(elapsed) = turret.charge_elapsed_seconds {
            combat.restore_turret_charge_state(
                ship.entity_id, turret.slot, elapsed, turret.charge_paused,
            ).map_err(NativeSceneBuildError::Combat)?;
        }
    }
    Ok((ship.special_weapon.is_some() || ship.special.is_some() ||
        ship.drone_carrier_id.is_some() || rank_alias.is_some())
        .then_some(SpawnedShipAttachments {
        id: ship.entity_id, policy: is_policy, weapon: ship.special_weapon,
        special: ship.special, carrier: ship.drone_carrier_id, rank_alias,
    }))
}

pub(crate) fn install_ship_attachments(
    combat: &mut CombatWorld, mut attachments: Vec<SpawnedShipAttachments>,
) -> Result<(), NativeSceneBuildError> {
    // Source carrier links and their FleetShip aliases can point forward
    // within the same deployment (including a deferred reinforcement wave).
    for ship in &attachments {
        if let Some(source) = ship.rank_alias {
            combat.configure_weapon_rank_source(source)
                .map_err(NativeSceneBuildError::Combat)?;
        }
    }
    for ship in &attachments {
        if let Some(spec) = ship.weapon {
            combat.configure_special_weapon(ship.id, spec).map_err(NativeSceneBuildError::Combat)?;
        }
    }
    for ship in &mut attachments {
        if let Some(special) = ship.special.take() {
            special.configure(combat, ship.id, ship.policy).map_err(NativeSceneBuildError::Combat)?;
        }
    }
    for ship in attachments {
        if let Some(carrier) = ship.carrier {
            combat.configure_drone_carrier(ship.id, carrier).map_err(NativeSceneBuildError::Combat)?;
        }
    }
    Ok(())
}
