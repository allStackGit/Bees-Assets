//! World-local impact resolution atop the single native physics core.
//!
//! This is the shared game implementation, not a separate training simulator.
//! This world owns authoritative contacts, health, ship specials, projectile
//! weapons, and the fixed-step events consumed by gameplay and training.
//! Level command/squad state and episode reward policy remain in the gameplay
//! layer, which applies their effects through this same world.
//!
//! Unity's OnTriggerEnter2D enqueues contact; Projectile.FixedUpdate consumes
//! one ship contact per ordinary projectile per tick, while RocketExplosion
//! drains all. We keep those queues at the world boundary. Within a tick we
//! use stable entity IDs for ordering; Unity callback ordering is not
//! guaranteed to match until checked with a live reference build.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use crate::collision::{Aabb, Pose};
use crate::asteroid_assets::CollisionAsteroidCatalog;
use crate::asteroid_spawn::{
    FullAsteroidSpawnError, FullAsteroidMotion, FullAsteroidPrototype,
    FullAsteroidStage, create_full_asteroid_prototype,
    sample_full_asteroid_motion,
};
use crate::asteroid_fragments::{
    AsteroidFragmentPalette, AsteroidPieceState, FragmentPrototype,
    FragmentSpawnSettings, new_piece_prototype, new_shard_prototype,
    spawn_fragment_motion,
};
use crate::box_obstacle_assets::BoxObstacleCatalog;
use crate::polygon_obstacle_assets::PolygonObstacleCatalog;
use crate::explosion_lifecycle::{ExplosionAction, ExplosionEvent, ExplosionTimeline};
use crate::bomb::{BombAction, BombStage, StrikerBombFuse};
use crate::combat::{CombatError, DamageSource, HitEvent, ShipVitals};
use crate::damage::can_basic_projectile_damage;
use crate::damage_reservations::{
    DamageReservations, DamageReservationsCheckpoint, DamageStatus, ReservationError,
};
use crate::physics::{
    CollisionMatrix, KinematicPhysics, KinematicPhysicsCheckpoint, MovementObstacleHit, ObstacleBody,
    ObstaclePairContact, ObstacleRecoveryGeometry, ObstacleTriggerEnter, PhysicsError, ProjectileBody,
    ShipBody, ShipHullOverlap, ShipShape, TriggerEnter,
};
use crate::policy::{ActionError, Decision};
use crate::control::{PolicyControl, PolicyFrame};
use crate::geometry::Vec2;
use crate::level_discovery::{DiscoveryKind, LevelDiscovery};
use crate::map_object::{CombatMapObject, MapObjectDamage, MapObjectError};
use crate::movement::ShipMotion;
use crate::navigation_clearance::NavigationClearance;
use crate::navigation_runtime::NavigationRuntime;
use crate::navigation::NavigationRasterCounts;
use crate::navigation_movement::{rocket_flare_bank_for_turn, GameMovementProfile, GamePursuit, GameShipSteering};
use crate::movement::MotionUpdate;
use crate::navigation_search::NavigationSearch;
use crate::navigation_requests::{
    NavigationCompletion, NavigationRequest, NavigationRequestDisposition,
    NavigationRequestError, NavigationRequests, NavigationRequestsCheckpoint,
};
use crate::obstacle::{
    resolve_asteroid_pair_damage, resolve_asteroid_ship_damage,
    AsteroidBreakup, AsteroidDamage,
    CombatObstacle, ObstacleKind,
};
use crate::projectile::ProjectileMotion;
use crate::ship_assets::ShipAsset;
use crate::projectile_assets::ProjectileAsset;
use crate::projectile_rules::{rocket_accelerated_velocity, split_fragments, ExplosionContacts, PiercingShot, PiercingType};
use crate::projectile_assets::ProjectileAssetCatalog;
use crate::timer::ScaledTimer;
use crate::simulation::{GameRules, RandomStream, World};
use crate::telemetry::StepCounts;
use crate::vision::{HiveMindObserver, VisionError, VisionSweepCounts, VisionFirstSighting};

/// A projectile can retain trigger entries across fixed steps, but malformed
/// or pathological worlds must not let that backlog grow without bound.
const MAX_PENDING_CONTACTS: usize = 1_048_576;

// Child module owns the complete live collider-vision refresh and keeps
// the 140K+ combat gameplay implementation focused on authoritative state.
mod vision;
mod map_object;
mod extraction;
pub use extraction::ExtractionZone;
mod policy;
mod weapons;
mod weapon_ranges;
mod special_weapon_contacts;
pub use special_weapon_contacts::{NativeSpecialWeaponSpec, SpecialWeaponMeasurements};
mod weapon_target_geometry;
mod weapon_rank_history;
mod combat_activity;
pub use self::combat_activity::NativeCombatActivity;
mod automatic_weapons;
pub use self::automatic_weapons::{NativeAutomaticWeaponInputs, NativeAutomaticWeaponContext, NativeAutomaticTurretStatus, AutomaticWeaponMeasurements};
pub use self::weapon_rank_history::NativeWeaponRankSource;
pub use self::weapon_target_geometry::{NativeLevelGeometry, NativeShipTargetGeometry};
pub use self::weapon_ranges::NativeWeaponRangeContacts;
mod striker;
mod carrier;
mod fire_barge;
mod yellow_jacket;
mod barge;
mod scout;
mod queen;
pub use self::queen::{QueenSpawnSpec, QueenMinionSpec, QueenSpawnMeasurements,
    QueenSpawnInitialState, QueenWaveProgress};
use self::queen::QueenRuntime;
mod healing;
mod mining;
mod warp;
mod shot_outcomes;
use self::warp::GameWarpGateSession;
use self::barge::GameBargeCharge;
pub use self::barge::GameBargeChargeInitialState;
use self::striker::GameStrikerRuntime;
pub use self::striker::GameStrikerCarrier;
pub use self::striker::StrikerInitialState;
pub use self::warp::WARP_GATE_OPENING_SECONDS;
pub use self::mining::{is_mining_ship_type, MINING_FACTORY_TYPE, MINING_CARPENTER_BEE_TYPE};
pub use self::shot_outcomes::{ProjectileRootOutcome, ProjectileOutcomeMeasurements};
use self::shot_outcomes::{
    ProjectileOutcomeCheckpoint, ProjectileOutcomeTracker, NEAR_MISS_DISTANCE,
};
pub use self::scout::{
    NativeBeaconTargetSource, ScoutBeaconSpec, ScoutBeaconStatus,
    SCOUT_BEACON_COOLDOWN_SECONDS, SCOUT_TYPE,
};
use self::scout::PolicyScoutRuntime;
use self::policy::{PolicyShipRuntime, PolicyShipSpecial};
pub use self::policy::{
    PolicyActionCapabilities, PolicyObservationState, PolicySpecialObservations,
};
pub use self::policy::WARP_GATE_TYPE;
pub use self::healing::BEEHIVE_TYPE;
use self::weapons::{PendingTurretShot, ShipWeapons};
pub use self::weapons::{NativeFirePattern, NativeTurretSpec, NativeWeaponCharge};
pub use self::weapons::{NativeTurretRangeSpec, NativeWeaponRange, NativeWeaponTargetGeometry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CombatWorldError {
    InvalidCommandAttribution,
    Physics(PhysicsError),
    Combat(CombatError),
    Reservation(ReservationError),
    Navigation(NavigationRequestError),
    NavigationMap(crate::navigation::NavigationError),
    /// A background navigation worker failed, not a valid path-not-found.
    NavigationWorkerUnavailable,
    NavigationWorkerPanicked,
    NavigationWorkerProtocol,
    MissingGameMovementProfile,
    InvalidGameMovementProfile,
    InvalidGameMovementOrder,
    InvalidGameSpeed,
    UnknownProjectile,
    UnknownShip,
    UnknownObstacle,
    InvalidObstacle,
    InvalidExtractionZone,
    MissingShipCollisionProfile,
    InvalidShipCollisionProfile,
    InvalidFragmentationConfiguration,
    FragmentRandomRequired,
    EntityIdExhausted,
    MissingRocketStats,
    InvalidFleetIdentity,
    InvalidBombTarget,
    DuplicateEntity,
    InvalidSide,
    InvalidLiveShipSpawn,
    InvalidQueenConfiguration,
    InvalidLiveProjectileSpawn,
    InvalidRecoveryCheckpoint,
    ContactQueueBackpressure,
    InvalidProjectilePower,
    InvalidProjectileType(u8),
    /// Never fabricate simplified behavior for unported weapons.
    UnportedProjectileType(u8),
    UnsupportedPolicyActions,
    InvalidPolicyAction(ActionError),
    UnknownPolicyAgent(u64),
    DuplicatePolicyAgent(u64),
    InvalidPolicyTurret,
    InvalidWeaponRangeGeometry,
    MissingWeaponRangeGeometry,
    MissingLevelGeometry,
    InvalidLevelGeometry,
    MissingWeaponTargetingGeometry,
    InvalidWeaponTargetingGeometry,
    InvalidAutomaticTargeting,
    MissingAutomaticTargetingInputs,
    MissingShipTargetGeometry,
    InvalidPolicyStriker,
    InvalidDroneCarrier,
    InvalidGameStriker,
    InvalidPolicyFireBarge,
    InvalidPolicyYellowJacket,
    InvalidPolicyBarge,
    InvalidPolicyScout,
    InvalidPolicyHealing,
    InvalidPolicyMining,
    InvalidPolicyWarp,
    UnsupportedPolicyTurret { weapon_type: u8, projectile_type: u8 },
    DuplicatePolicyTurret { ship_id: i64, slot: usize },
    MapObject(MapObjectError),
}

impl From<MapObjectError> for CombatWorldError {
    fn from(value: MapObjectError) -> Self { Self::MapObject(value) }
}
impl From<PhysicsError> for CombatWorldError {
    fn from(value: PhysicsError) -> Self { Self::Physics(value) }
}
impl From<CombatError> for CombatWorldError {
    fn from(value: CombatError) -> Self { Self::Combat(value) }
}
impl From<ReservationError> for CombatWorldError {
    fn from(value: ReservationError) -> Self { Self::Reservation(value) }
}
impl From<NavigationRequestError> for CombatWorldError {
    fn from(value: NavigationRequestError) -> Self { Self::Navigation(value) }
}
impl From<crate::navigation::NavigationError> for CombatWorldError {
    fn from(value: crate::navigation::NavigationError) -> Self { Self::NavigationMap(value) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CombatShip {
    pub entity_id: i64,
    pub side: i32,
    pub ship_type: u8,
    pub vitals: ShipVitals,
}

/// The original Unity ship SizeClass is a float (unlike asteroid SizeClass).
/// OriginalHealth comes from ConfigData.GetShipInfo and survives reductions
/// of MaxHealth in training; it cannot be inferred from current ShipVitals.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ShipCollisionProfile {
    pub size_class: f32,
    pub original_health: i32,
}

impl ShipCollisionProfile {
    pub fn valid(self) -> bool {
        self.size_class.is_finite() && self.size_class >= 0.0 &&
            self.original_health > 0
    }
}

/// The Level issues one gameplay point order. Bounds and obstacle activation
/// are supplied explicitly from the Level, rather than inferred from the
/// broadphase grid or the RL curriculum. Coordinates must already share
/// the native physics world's map frame.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GamePointOrder {
    pub destination: Vec2,
    pub ship_clearance: i32,
    pub map_bounds: Aabb,
    pub has_obstacles: bool,
    pub can_override_bounds: bool,
    /// CollisionAsteroid proximity enter forces a fresh route even when
    /// the endpoint is unchanged.
    pub newly_found_obstacle: bool,
}

/// Canonical movement controller state exposed only for trace hashing.
/// It records both the installed route and any newer/deferred point order,
/// since a path search can outlive the command that requested it.
#[derive(Clone, Debug, PartialEq)]
pub struct GameMovementTraceState {
    pub final_destination: Option<Vec2>,
    pub requested_order: Option<GamePointOrder>,
    pub deferred_order: Option<GamePointOrder>,
    pub deferred_direct_destination: Option<Vec2>,
    pub target_direction: Option<f32>,
    pub following_path: bool,
    pub remaining_egress_waypoints: usize,
    pub next_waypoints: Vec<Vec2>,
    pub pathfinding: bool,
    pub route_unavailable: bool,
    pub path_failures: u8,
    pub failed_path_retry_timer: Option<crate::timer::ScaledTimer>,
    pub tracked_replan_wait_seconds: f32,
}

impl GamePointOrder {
    pub fn valid(self) -> bool {
        self.destination.is_finite() && self.ship_clearance >= 0 &&
        self.map_bounds.min.is_finite() && self.map_bounds.max.is_finite() &&
        self.map_bounds.min.x <= self.map_bounds.max.x &&
        self.map_bounds.min.y <= self.map_bounds.max.y
    }

    pub fn bounded_destination(self) -> Vec2 {
        if self.can_override_bounds { return self.destination; }
        Vec2::new(
            self.destination.x.clamp(self.map_bounds.min.x, self.map_bounds.max.x),
            self.destination.y.clamp(self.map_bounds.min.y, self.map_bounds.max.y),
        )
    }

    fn position_in_bounds(self, position: Vec2) -> bool {
        position.x >= self.map_bounds.min.x &&
        position.x <= self.map_bounds.max.x &&
        position.y >= self.map_bounds.min.y &&
        position.y <= self.map_bounds.max.y
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GamePointOrderResult {
    Unchanged,
    DeferredByMovementLock,
    Direct,
    Searching(NavigationRequestDisposition),
}

/// Per-projectile immutable owner information follows the shot after its
/// shooter's death, even if a pooled ship wrapper is reused for another unit.
/// Attribution IDs are carried from Projectile.Setup/Inheritance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShotOwner {
    pub shooter_id: i64,
    pub shooter_side: i32,
    pub shooter_is_fire_barge: bool,
    pub self_detonation: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CombatEvent {
    Hit(HitEvent),
    UnattributedDamage { target_id: i64, delta: crate::combat::DamageDelta },
    BombDetonated {
        projectile_id: i64, target_id: i64,
        /// Actual attached-fuse position when the source detonation occurs.
        /// Absent from older serialized checkpoint events.
        #[serde(default)]
        origin: Option<Vec2>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_local_offset: Option<Vec2>,
    },
    /// Striker.TryToDropBombs created the real delayed StrikerBomb fuse.
    StrikerBombDropped {
        ship_id: i64, target_id: i64, projectile_id: i64,
    },
    StrikerBombReloaded { ship_id: i64, carrier_id: i64 },
    /// FireBarge.Kill creates type-14 explosion on self or combat death.
    /// ShotOwner.self_detonation differentiates the two reward sources.
    FireBargeDetonated { ship_id: i64, projectile_id: i64 },
    /// Yellow Jacket's direct reciprocal Bomb hits have no projectile.
    YellowJacketDetonated { ship_id: i64, target_id: i64 },
    /// Wind-up was reserved by a policy or source command.
    BargeChargeStarted { ship_id: i64 },
    /// Wind-up finished and the physical Barge began its charge.
    /// This is when source Barge.HasStartedCharging first becomes true.
    BargeChargeActivated { ship_id: i64 },
    BargeChargeHit { ship_id: i64, target_id: i64 },
    BargeChargeStopped { ship_id: i64 },
    /// An authored Beacon ship joined the active roster and inherits
    /// the parent's persistent FleetShip identity (not its runtime ID).
    ScoutBeaconDropped {
        scout_id: i64, beacon_id: i64, parent_fleet_id: i64,
    },
    /// One authored YellowJacket born from the Queen's timed wave. The
    /// Level owns one minion squad per wave and its source formation.
    QueenMinionSpawned {
        queen_id: i64, minion_id: i64, wave_sequence: u64,
        minion_index: u8, parent_fleet_id: i64,
    },
    /// A real health restoration at an authored Beehive.HealCollider.
    /// This is NOT a damage hit and never changes kill attribution.
    CapabilityHealed {
        ship_id: i64, beehive_id: i64, side: i32,
        healed_health: i32, tsv_gain: i32,
    },
    /// Source Heal.HealShips spawns one cosmetic cross per active Beehive
    /// on each one-second command timer, even when health is already full.
    /// No damage, RNG, or independent simulation state is attached.
    CommandHealingCross { beehive_id: i64, source_ship_id: i64 },
    /// A real Factory/CarpenterBee mined this amount from a physical
    /// MiningAsteroid. The owning Level commits the delta to its persistent
    /// FleetShip before reconciling economic rewards or observations.
    CapabilityMined {
        ship_id: i64, obstacle_id: i64, side: i32, amount_mined: i32,
    },
    /// MiningAsteroid.Kill(false) retires this obstacle and releases its
    /// command/renderer ownership. No collision-asteroid fragmentation.
    MiningAsteroidDepleted { obstacle_id: i64 },
    /// A safe EndKill via actual WarpGate child collider. Must precede
    /// ShipDied to preserve mined TSV at the economic event consumer.
    ShipWarped {
        ship_id: i64, gate_id: i64, side: i32,
        preserved_tsv: i32,
    },
    /// Emitted for projectile impacts against static geometry; the
    /// dedicated RL coordinator determines the corresponding reward.
    StaticObstacleImpact { projectile_id: i64, obstacle_id: i64 },
    ShipExtracted { ship_id: i64, side: i32, preserved_tsv: i32 },
    MapObjectDamaged {
        projectile_id: i64,
        object_id: i64,
        damage: MapObjectDamage,
    },
    MapObjectDestroyed { object_id: i64, projectile_id: i64 },
    /// CanisterBomb.Kill spawns a separate type-15 RocketExplosion,
    /// attributed to the incoming projectile's original shooter/shot.
    FireTankExploded {
        object_id: i64,
        triggering_projectile_id: i64,
        explosion_projectile_id: i64,
        /// Position of the source-spawned blast, including if the new
        /// projectile dies before the next presentation snapshot. Older
        /// checkpoints had only projectile identity; do not fabricate a
        /// position when replaying those events.
        #[serde(default)]
        origin: Option<Vec2>,
    },
    /// The linked obstacle is removed from gameplay; the render client
    /// may spawn the authored cosmetic debris without affecting RL RNG.
    FireTankObstacleBrokenApart {
        object_id: i64,
        obstacle_id: i64,
        origin: Vec2,
        bounds: Aabb,
        #[serde(default)]
        debris: Option<crate::map_object::FireTankDebrisConfig>,
    },
    AsteroidDamaged {
        projectile_id: i64,
        obstacle_id: i64,
        damage: AsteroidDamage,
    },
    /// CollisionAsteroid.Kill(false) must also remove pathfinder/registry
    /// ownership and generate shards according to its original SizeClass.
    AsteroidDestroyed {
        obstacle_id: i64,
        size_class: u8,
        breakup: AsteroidBreakup,
    },
    /// MapBorder.OnTriggerExit2D calls Kill(true) on a previously entered
    /// asteroid, without generating shards.
    AsteroidExitedMap { obstacle_id: i64 },
    /// An asteroid/asteroid hull collision applies damage immediately but
    /// leaves any newly zero-health bodies active for their delayed kill.
    AsteroidsCollided {
        first_obstacle_id: i64,
        second_obstacle_id: i64,
        first_damage: AsteroidDamage,
        second_damage: AsteroidDamage,
        /// Older checkpoints predate callback orientation metadata.
        #[serde(default)]
        first_initiated: bool,
    },
    AsteroidHitShip {
        obstacle_id: i64,
        ship_id: i64,
        asteroid_damage: AsteroidDamage,
    },
    AsteroidPlume { obstacle_id: i64, prefab_number: u8, position: Vec2 },
    AsteroidShardSpawned {
        parent_id: i64,
        shard_id: i64,
        prefab_number: u8,
    },
    AsteroidPieceSpawned {
        parent_id: i64,
        piece_id: i64,
        prefab_number: u8,
    },
    AsteroidPieceEnded { piece_id: i64 },
    ShipDied {
        victim_id: i64,
        killer_id: i64,
        command_outcome_id: i64,
        policy_binding_revision: Option<u64>,
        /// Source EndKill for physical WarpGate/exit delivery: retire all
        /// gameplay ownership without depicting a combat explosion.
        #[serde(default)]
        end_kill: bool,
    },
    ProjectileEnded {
        projectile_id: i64,
    },
    /// One final root outcome, after the last live split/explosion child
    /// ends. Only policy-controlled turret shots enter this episode tracker.
    ProjectileRootCompleted(ProjectileRootOutcome),
    ProjectileContinued {
        parent_id: i64,
        continuation_id: i64,
    },
    /// An authored rotating turret launched a real physical shot through
    /// the same projectile spawn/impact path as rendered gameplay.
    PolicyWeaponFired {
        ship_id: i64, slot: u8, projectile_id: i64,
    },
    /// Ordinary manually controlled turret; no policy trajectory attribution.
    GameWeaponFired { ship_id: i64, slot: u8, projectile_id: i64 },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum ImpactBehavior {
    Direct,
    Splitter { split_count: u8 },
    StrikerBomb(StrikerBombFuse),
    Rocket {
        acceleration_timer: ScaledTimer,
        max_speed: f32,
        #[serde(default)]
        pending_rendered_accelerations: u32,
    },
    Penetrating(PiercingShot),
    /// LaserBeam is a persistent, growing collider driven by its real
    /// BeamCannon mount. Its piercing ledger survives every fixed step.
    Beam { piercing: PiercingShot, length_scale: f32, just_spawned: bool },
    Explosion { contacts: ExplosionContacts, timeline: ExplosionTimeline },
}

impl ImpactBehavior {
    fn for_type(
        projectile_type: u8,
        power: i32,
        rocket_max_speed: Option<f32>,
        explosion_events: Arc<[ExplosionEvent]>,
        split_count: Option<u8>,
    ) -> Result<Self, CombatWorldError> {
        match projectile_type {
            1 | 2 | 3 | 6 | 7 | 10 | 11 => Ok(Self::Direct),
            4 => Ok(Self::Penetrating(PiercingShot::new(PiercingType::PowerShot, power))),
            8 => Ok(Self::Beam {
                piercing: PiercingShot::new(PiercingType::LaserBeam, power),
                length_scale: 1.0,
                just_spawned: true,
            }),
            13..=15 => Ok(Self::Explosion {
                contacts: ExplosionContacts::new(),
                timeline: ExplosionTimeline::new(explosion_events),
            }),
            5 => Ok(Self::Rocket {
                // Rocket.Setup calls Reuse(0.1f, IncreaseSpeed, true),
                // whose startImmediate argument defaults to false.
                acceleration_timer: ScaledTimer::new(0.1, true, false),
                max_speed: rocket_max_speed.ok_or(CombatWorldError::MissingRocketStats)?,
                pending_rendered_accelerations: 0,
            }),
            12 => Err(CombatWorldError::InvalidBombTarget),
            9 => Ok(Self::Splitter {
                split_count: split_count.ok_or(CombatWorldError::InvalidProjectileType(9))?,
            }),
            _ => Err(CombatWorldError::InvalidProjectileType(projectile_type)),
        }
    }

    fn drains_all_contacts(&self) -> bool {
        matches!(self, Self::Explosion { .. })
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CombatProjectile {
    pub entity_id: i64,
    pub projectile_type: u8,
    pub owner: ShotOwner,
    pub power: i32,
    /// Exact shooter's shot-root and Hive Mind command identity live in the
    /// paired ProjectileBody.motion.attribution.
    pub ignored_ships: HashSet<i64>,
    /// Source Weapon reference, scoped by ShotOwner.shooter_id and mount slot.
    /// Inherited by continuations; never inferred from projectile type or roots.
    source_turret_slot: Option<u8>,
    within_source_range: bool,
    behavior: ImpactBehavior,
}

impl CombatProjectile {
    /// Restore a live Unity Rocket, Fire Barge, or Fire Tank explosion at
    /// the same authored clip phase and contact ledger before simulation.
    pub fn restore_explosion_state(
        &mut self,
        elapsed_seconds: f32,
        harmless: bool,
        hit_ship_ids: &[i64],
        hit_obstacle_ids: &[i64],
    ) -> Result<(), CombatWorldError> {
        let ImpactBehavior::Explosion { contacts, timeline } = &mut self.behavior else {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        };
        if !(13..=15).contains(&self.projectile_type) ||
            !timeline.restore_active_state(elapsed_seconds) ||
            !contacts.restore_state(harmless, hit_ship_ids, hit_obstacle_ids)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        Ok(())
    }

    /// Restore an attached StrikerBomb's target-local pose and exact timer
    /// stage before it enters the scene's live projectile collection.
    pub fn restore_striker_bomb_state(
        &mut self,
        pending_damage: bool,
        timer_elapsed_seconds: f32,
        local_offset: Vec2,
        local_rotation: f32,
    ) -> Result<(), CombatWorldError> {
        let ImpactBehavior::StrikerBomb(fuse) = &mut self.behavior else {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        };
        if self.projectile_type != 12 || !fuse.restore_active_state(
            pending_damage, timer_elapsed_seconds, local_offset, local_rotation,
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        Ok(())
    }

    /// Restore the source Rocket's repeating acceleration timer at the same
    /// point in its 0.1 second cycle before the shot enters the world.
    pub fn restore_rocket_timer(
        &mut self,
        elapsed_seconds: f32,
        start_immediate: bool,
    ) -> Result<(), CombatWorldError> {
        let ImpactBehavior::Rocket { acceleration_timer, .. } = &mut self.behavior else {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        };
        if self.projectile_type != 5 || !elapsed_seconds.is_finite() ||
            elapsed_seconds < 0.0
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        acceleration_timer.elapsed_seconds = elapsed_seconds;
        acceleration_timer.start_immediate = start_immediate;
        if let ImpactBehavior::Rocket { pending_rendered_accelerations, .. } =
            &mut self.behavior {
            *pending_rendered_accelerations = 0;
        }
        Ok(())
    }

    /// Restore an authored PowerShot's contact set before it enters the
    /// world. Reusing the source hits prevents a penetrating shot from
    /// damaging the same ship twice after scene import.
    pub fn restore_power_shot_contacts(
        &mut self,
        ship_ids: &[i64],
    ) -> Result<(), CombatWorldError> {
        let ImpactBehavior::Penetrating(piercing) = &mut self.behavior else {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        };
        if self.projectile_type != 4 || !piercing.restore_contacts(ship_ids) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        Ok(())
    }

    /// Only a visible fuse inherits a live target's presentation pose.
    pub fn display_bomb_attachment(&self) -> Option<(i64, Vec2, Option<f32>)> {
        let ImpactBehavior::StrikerBomb(fuse) = &self.behavior else { return None };
        (fuse.stage() == BombStage::Fuse).then(|| (
            fuse.contacted_ship_id(), fuse.local_attachment_offset(), fuse.local_attachment_rotation(),
        ))
    }

    pub fn new(
        entity_id: i64,
        projectile_type: u8,
        owner: ShotOwner,
        power: i32,
        rocket_max_speed: Option<f32>,
        explosion_events: Arc<[ExplosionEvent]>,
        split_count: Option<u8>,
    ) -> Result<Self, CombatWorldError> {
        if power < 0 { return Err(CombatWorldError::InvalidProjectilePower); }
        let behavior = ImpactBehavior::for_type(
            projectile_type, power, rocket_max_speed, explosion_events, split_count,
        )?;
        Ok(Self {
            entity_id, projectile_type, owner, power,
            ignored_ships: HashSet::new(), source_turret_slot: None, within_source_range: false, behavior,
        })
    }

    pub fn new_striker_bomb(
        entity_id: i64,
        owner: ShotOwner,
        power: i32,
        contacted_ship_id: i64,
        shooter_fleet_id: i64,
    ) -> Result<Self, CombatWorldError> {
        if power < 0 {
            return Err(CombatWorldError::InvalidProjectilePower);
        }
        if shooter_fleet_id == 0 {
            return Err(CombatWorldError::InvalidFleetIdentity);
        }
        Ok(Self {
            entity_id,
            projectile_type: 12,
            owner,
            power,
            ignored_ships: HashSet::new(),
            source_turret_slot: None, within_source_range: false,
            behavior: ImpactBehavior::StrikerBomb(
                StrikerBombFuse::new(contacted_ship_id, shooter_fleet_id),
            ),
        })
    }

    /// Read-only presentation age. Explosions already own a recovered
    /// timeline, beams extend once per tick, and medium shots travel at
    /// constant speed. The simulation needs no separate render clock.
    pub fn artwork_elapsed_seconds(&self, body: &ProjectileBody, fixed_dt: f32) -> Option<f32> {
        if let ImpactBehavior::Beam { length_scale, .. } = &self.behavior {
            return Some(((*length_scale - 1.0) * 0.5).max(0.0) * fixed_dt);
        }
        if let ImpactBehavior::Explosion { timeline, .. } = &self.behavior {
            return Some(timeline.elapsed_seconds());
        }
        if !matches!(self.projectile_type, 2 | 7) {
            return None;
        }
        let speed_squared = body.motion.velocity.length_squared();
        if speed_squared <= 0.0 || !speed_squared.is_finite() {
            return None;
        }
        let distance_squared = (body.motion.position - body.motion.starting_position)
            .length_squared();
        let seconds = (distance_squared / speed_squared).sqrt();
        seconds.is_finite().then_some(seconds)
    }

    pub fn set_explosion_harmless(&mut self, harmless: bool) {
        if let ImpactBehavior::Explosion { contacts: explosion, .. } = &mut self.behavior {
            explosion.harmless = harmless;
        }
    }

    fn is_explosion(&self) -> bool {
        self.behavior.drains_all_contacts()
    }

    fn advance_explosion_timeline(&mut self, dt: f32) {
        if let ImpactBehavior::Explosion { timeline, .. } = &mut self.behavior {
            timeline.advance(dt);
        }
    }

    fn next_rendered_explosion_action(&mut self) -> Option<ExplosionAction> {
        if let ImpactBehavior::Explosion { timeline, .. } = &mut self.behavior {
            timeline.take_rendered_action()
        } else {
            None
        }
    }

    fn next_explosion_action(&mut self) -> Option<ExplosionAction> {
        if let ImpactBehavior::Explosion { timeline, .. } = &mut self.behavior {
            timeline.take_due()
        } else {
            None
        }
    }
}

/// Cumulative, allocation-free tracked-order workload counters. A renderer
/// or training dashboard can compare successive snapshots to measure actual
/// A* suppression rather than infer it from total simulation throughput.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackedOrderMeasurements {
    pub requests: u64,
    pub movement_lock_deferrals: u64,
    pub active_path_suppressed: u64,
    pub failed_path_retry_suppressed: u64,
    pub small_target_change_suppressed: u64,
    pub one_second_gate_suppressed: u64,
    /// Reached the canonical MoveToPoint branch (not necessarily pathfound).
    pub forwarded_orders: u64,
}

/// Per-world, allocation-free special-action workload counters. Snapshot
/// and subtract values to measure experiment windows without per-step logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PolicySpecialMeasurements {
    pub requests: u64,
    pub striker_hull_checks: u64,
    pub striker_distance_rejections: u64,
    pub striker_exact_overlap_tests: u64,
    pub striker_contact_misses: u64,
    pub striker_bombs_dropped: u64,
    pub striker_reloads: u64,
    /// Shared exact-contact acceleration for large Striker/Yellow Jacket
    /// battles. Small worlds use the direct scan and incur no grid rebuild.
    pub special_contact_grid_queries: u64,
    pub special_contact_grid_rebuilds: u64,
    pub special_contact_grid_candidates: u64,
    pub fire_barge_detonations: u64,
    pub fire_barge_death_explosions: u64,
    pub yellow_jacket_contact_misses: u64,
    pub yellow_jacket_hull_checks: u64,
    pub yellow_jacket_distance_rejections: u64,
    pub yellow_jacket_exact_overlap_tests: u64,
    pub yellow_jacket_detonations: u64,
    pub barge_charges_started: u64,
    pub barge_broadphase_candidates: u64,
    pub barge_ship_grid_rebuilds: u64,
    pub barge_contact_checks: u64,
    pub barge_contact_hits: u64,
    pub barge_charges_stopped: u64,
    pub scout_beacons_spawned: u64,
    pub scout_spawns_blocked_by_cap: u64,
    pub mining_requests: u64,
    pub mining_actions_completed: u64,
    pub mining_obstacles_depleted: u64,
    pub healing_requests: u64,
    pub healing_touch_checks: u64,
    pub healing_actions_completed: u64,
    pub warp_requests: u64,
    pub warp_actions_completed: u64,
}

/// Cumulative work and delivered bomb count for authored game commands.
/// This is separate from policy special-action request measurements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GameBombMeasurements {
    pub striker_contact_checks: u64,
    pub striker_contact_misses: u64,
    pub striker_bombs_dropped: u64,
    #[serde(default)]
    pub striker_off_center_attachments: u64,
    pub striker_reloads: u64,
    pub yellow_jacket_contact_checks: u64,
    pub yellow_jacket_contact_misses: u64,
    pub yellow_jacket_detonations: u64,
    /// Fixed steps where a true BombingRun contact overrides the normal
    /// turning-radius arrival stop. No guessed collision or separate sim.
    #[serde(default)]
    pub bomber_contact_approach_steps: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GameMapBorderMeasurements {
    /// Authoritative physics ship/MapBorder ENTER contacts, never frame scans.
    pub ship_entries: u64,
    /// Source HasTargetDirection orders stopped by ordinary MapBorder.
    pub movement_stops: u64,
    /// Deliberate authored override for active Barge movement/charges.
    pub override_skips: u64,
    /// Exact MapBorder contact damage in explicitly lethal native arenas.
    pub lethal_hits: u64,
    pub lethal_kills: u64,
    pub confinement_position_corrections: u64,
    pub confinement_velocity_clamps: u64,
    pub confinement_unfittable_hulls: u64,
    pub confinement_missing_profiles: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GameBargeMeasurements {
    pub starts: u64,
    pub stops: u64,
    /// Source MapBorder.OnTriggerEnter2D stopped an active game Charge.
    pub border_stops: u64,
    pub completions: u64,
    pub grid_rebuilds: u64,
    pub candidates: u64,
    pub contact_checks: u64,
    pub hits: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectileStorageMetrics {
    pub allocated_slots: usize,
    pub active_projectiles: usize,
    pub slots_reused: u64,
}

/// Monitors whether asteroid churn grows memory or reuses inactive bodies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObstacleStorageMetrics {
    pub allocated_slots: usize,
    pub active_obstacles: usize,
    pub slots_reused: u64,
}

/// Stage-owned ordinary asteroid prefab pool and setup workload. The
/// canonical CombatWorld owns active instances and source-derived events;
/// these are compact counters, never per-asteroid telemetry records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FullAsteroidPoolMeasurements {
    pub active: usize,
    pub inactive: usize,
    pub created_profiles: u64,
    pub reused_profiles: u64,
    pub total_destination_draws: u64,
    pub exhausted_destination_searches: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AsteroidFragmentPoolMeasurements {
    pub active_shards: usize,
    pub inactive_shards: usize,
    pub active_pieces: usize,
    pub inactive_pieces: usize,
    pub created_shard_profiles: u64,
    pub reused_shard_profiles: u64,
    pub created_piece_profiles: u64,
    pub reused_piece_profiles: u64,
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AsteroidFragmentPoolWork {
    created_shard_profiles: u64,
    reused_shard_profiles: u64,
    created_piece_profiles: u64,
    reused_piece_profiles: u64,
}

/// Source GameState registries preserve append order, which determines the
/// order Stage.Pool receives objects during reset. Runtime IDs are not that
/// order: authored IDs are arbitrary and recycled physics slots can move.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveProfileOrder {
    next_order: u64,
    order_by_id: HashMap<i64, u64>,
}

impl ActiveProfileOrder {
    fn insert(&mut self, id: i64) {
        if self.order_by_id.contains_key(&id) { return; }
        let order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        self.order_by_id.insert(id, order);
    }

    fn remove(&mut self, id: i64) {
        self.order_by_id.remove(&id);
    }

    fn ordered_ids(&self) -> Vec<i64> {
        let mut ordered: Vec<_> = self.order_by_id.iter()
            .map(|(&id, &order)| (order, id)).collect();
        ordered.sort_unstable_by_key(|&(order, _)| order);
        ordered.into_iter().map(|(_, id)| id).collect()
    }

    fn matches_ids(&self, ids: impl IntoIterator<Item = i64>) -> bool {
        let ids: HashSet<_> = ids.into_iter().collect();
        ids.len() == self.order_by_id.len() &&
            ids.iter().all(|id| self.order_by_id.contains_key(id)) &&
            self.order_by_id.values().copied().collect::<HashSet<_>>().len() == ids.len() &&
            self.order_by_id.values().all(|&order| order < self.next_order)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageAsteroidPoolCarryover {
    pub full_asteroid_profiles: usize,
    pub shard_profiles: usize,
    pub piece_profiles: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AsteroidBorderState {
    pub has_touched_map_border: bool,
    pub has_entered_map: bool,
}

/// Fragment settings are explicitly owned by the game Level/Stage, while
/// the prefab/geometry catalog is immutable and shared across worlds.
#[derive(Clone, Debug)]
pub struct AsteroidFragmentationConfig {
    pub catalog: Arc<CollisionAsteroidCatalog>,
    pub palette: AsteroidFragmentPalette,
    pub settings: FragmentSpawnSettings,
}

impl AsteroidFragmentationConfig {
    fn effective_shard_health(
        &self,
        prefab_number: u8,
    ) -> Result<Option<i32>, CombatWorldError> {
        let Some(ratio) = self.settings.training_health_ratio else {
            return Ok(None);
        };
        let asset = self.catalog.by_number(prefab_number)
            .ok_or(CombatWorldError::InvalidFragmentationConfiguration)?;
        let original_health = i32::from(asset.size_class)
            .checked_mul(self.catalog.health_increment())
            .ok_or(CombatWorldError::InvalidFragmentationConfiguration)?;
        let result = (original_health as f32 * ratio).ceil();
        if !result.is_finite() || result > i32::MAX as f32 {
            return Err(CombatWorldError::InvalidFragmentationConfiguration);
        }
        Ok(Some(result.max(1.0) as i32))
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingAsteroidBreakup {
    parent_id: i64,
    size_class: u8,
    position: Vec2,
    angular_velocity_degrees: f32,
}

/// State and scratch are owned per arena. No process globals, no cross-world
/// static dictionaries. Dense arrays use identical indices to physics bodies;
/// ID maps are only used when routing collision results.
#[derive(Clone, Copy, Debug, Default)]
struct EnemyShipContact {
    target_id: Option<i64>,
    candidates: u64,
    distance_rejections: u64,
    exact_tests: u64,
}

/// Authored, immutable source inputs for future asteroid creation.
/// These are small contracts against the already-loaded catalogs,
/// not duplicate prefab assets or a second random/spawn pipeline.
#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CombatWorldSpawnConfigurationCheckpoint {
    full_asteroid_stage: Option<FullAsteroidStageSource>,
    fragments: Option<FragmentSource>,
    // Source prefab shapes and movement/health settings for future Beacons.
    // Stored only at the recovery boundary, never copied per physics step.
    scout_beacon_specs: HashMap<i64, ScoutBeaconSpec>,
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FullAsteroidStageSource {
    ordered_prefabs: Vec<u8>,
    settings: FragmentSpawnSettings,
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FragmentSource {
    shard_prefabs: Vec<u8>,
    piece_prefabs: Vec<u8>,
    settings: FragmentSpawnSettings,
}

/// One policy-controller registry shared by rendering, gameplay and
/// headless RL. Agent clocks use these same binding revisions, never
/// an independently reconstructed policy roster.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CombatWorldPolicyCheckpoint {
    roster_revision: u64,
    controllers: BTreeMap<i64, PolicyShipRuntime>,
    decision_seen: HashSet<u64>,
    pending_specials: Vec<i64>,
    pending_mining: Vec<i64>,
    pending_healing: Vec<i64>,
    pending_warp: Vec<i64>,
    special_measurements: PolicySpecialMeasurements,
}

/// The Stage's mutable prefab pools, delayed asteroid kills and separate
/// cosmetic-but-timed piece lifecycles. Immutable authored catalogs stay
/// in the owning Level configuration; no new prefab RNG is consumed.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CombatWorldAsteroidPoolCheckpoint {
    active_full: HashMap<i64, FullAsteroidPrototype>,
    #[serde(default)]
    full_order: ActiveProfileOrder,
    pooled_full: Vec<FullAsteroidPrototype>,
    full_work: FullAsteroidPoolMeasurements,
    active_shards: HashMap<i64, FragmentPrototype>,
    #[serde(default)]
    shard_order: ActiveProfileOrder,
    pooled_shards: Vec<FragmentPrototype>,
    shard_families: HashMap<i64, i64>,
    pieces: Vec<AsteroidPieceState>,
    #[serde(default)]
    piece_order: ActiveProfileOrder,
    free_piece_slots: Vec<usize>,
    pooled_pieces: Vec<FragmentPrototype>,
    #[serde(default)]
    fragment_work: AsteroidFragmentPoolWork,
    delayed_kills: HashMap<i64, ScaledTimer>,
    #[serde(default)]
    pending_plumes: HashMap<i64, PendingAsteroidPlume>,
    pending_breakups: Vec<PendingAsteroidBreakup>,
    expired_asteroid_ids: Vec<i64>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct PendingAsteroidPlume {
    timer: ScaledTimer,
    partner: Option<i64>,
    #[serde(default)]
    retired_partner_position: Option<Vec2>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SupportZoneCheckpoint {
    ship_type: u8,
    side: i32,
    ship_ids: Vec<i64>,
}

/// Durable source movement orders and collision callback state.
/// Derived broadphase scratch remains outside the checkpoint: the
/// physics owner rebuilds it after the next authoritative fixed step.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CombatWorldMovementCheckpoint {
    steering: HashMap<i64, GameShipSteering>,
    #[serde(default)]
    movement_refresh_phase: u8,
    point_orders_pending: HashMap<i64, GamePointOrder>,
    point_orders_latest: HashMap<i64, GamePointOrder>,
    ship_bounds_overrides: HashSet<i64>,
    /// Source StaticObstacle.KillsShipsOnContact on physically live obstacles.
    /// Historic checkpoints predate authored lethal statics and default empty.
    #[serde(default)]
    lethal_static_obstacle_ids: HashSet<i64>,
    #[serde(default)]
    static_stay_counts: HashMap<i64, u8>,
    collision_profiles: HashMap<i64, ShipCollisionProfile>,
    original_ship_health: HashMap<i64, i32>,
    fleet_ids: HashMap<i64, i64>,
    beacon_parent_by_id: HashMap<i64, i64>,
    target_front_offsets: HashMap<i64, f32>,
    // JSON object keys cannot be tuple-valued: preserve the same
    // exact authoritative index as sorted source entries on disk.
    support_zones: Vec<SupportZoneCheckpoint>,
    mining_obstacle_ids: Vec<i64>,
    nearby_asteroids_by_ship: HashMap<i64, Vec<i64>>,
    #[serde(default)]
    asteroid_ship_contacts_consumed: HashSet<(i64, i64)>,
    asteroid_navigation_refresh: HashMap<i64, ScaledTimer>,
    #[serde(default)]
    pending_asteroid_navigation_refresh: HashSet<i64>,
    asteroid_border_states: HashMap<i64, AsteroidBorderState>,
    nearby_asteroid_pairs: HashSet<(i64, i64)>,
    static_navigation_revision: u64,
    moving_static_navigation_obstacles: bool,
    pending_contacts: Vec<TriggerEnter>,
    processing_contacts: Vec<TriggerEnter>,
    pending_obstacle_contacts: Vec<ObstacleTriggerEnter>,
    processing_obstacle_contacts: Vec<ObstacleTriggerEnter>,
    processed_this_tick: HashSet<i64>,
    processed_obstacles_this_tick: HashSet<i64>,
    events: Vec<CombatEvent>,
}

/// World-owned source game command specials, shared by local play,
/// HiveMind and native headless use. All physical hulls, damage and
/// movement remain owned by the same CombatWorld.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CombatWorldGameSpecialsCheckpoint {
    strikers: BTreeMap<i64, GameStrikerRuntime>,
    scouts: HashMap<i64, PolicyScoutRuntime>,
    pending_player_scout_beacons: Vec<i64>,
    drone_carriers: HashMap<i64, Option<i64>>,
    barges: BTreeMap<i64, GameBargeCharge>,
    barge_config: HashMap<i64, (i32, bool)>,
    pending_player_barge_charges: Vec<i64>,
    barge_charge_hits: HashSet<(i64, i64)>,
    healers: HashMap<i64, (i64, bool)>,
    healing_slots: HashMap<i64, u8>,
    healing_cascade_kills: u64,
    warp_sessions: HashMap<i64, GameWarpGateSession>,
    warp_by_ship: HashMap<i64, i64>,
    pending_warps: Vec<(i64, i64)>,
    bomb_weapon_by_ship: HashMap<i64, i64>,
    fire_barge_powers: HashMap<i64, i32>,
    pending_fire_barges: Vec<(i64, Option<i64>)>,
    bomb_measurements: GameBombMeasurements,
    barge_measurements: GameBargeMeasurements,
    tracked_order_measurements: TrackedOrderMeasurements,
    map_border_measurements: GameMapBorderMeasurements,
}

/// Fixed-boundary bundle of authoritative physics, ship/projectile
/// and obstacle lifecycles, MapObject health, reserved reinforcement IDs and five
/// simulation ledgers. Other game specials, weapon controllers and
/// authored asset identities still require their own recovery support.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CombatWorldRecoveryOwnersCheckpoint {
    schema_version: u32,
    // The preparation step takes these sub-checkpoints by value while
    // retaining the remaining state for atomic installation.
    physics: Option<KinematicPhysicsCheckpoint>,
    next_entity_id: i64,
    ships: Vec<CombatShip>,
    projectiles: Vec<CombatProjectile>,
    free_projectile_slots: Vec<usize>,
    projectile_slot_reuses: u64,
    obstacles: Vec<CombatObstacle>,
    free_obstacle_slots: Vec<usize>,
    obstacle_slot_reuses: u64,
    map_objects: HashMap<i64, CombatMapObject>,
    range_visible_map_objects: HashSet<i64>,
    /// Per-faction weapon trigger visibility for authenticated opponents.
    /// Older checkpoints predate multiplayer's per-side presentation.
    #[serde(default)]
    range_visible_map_objects_by_side: HashMap<i32, HashSet<i64>>,
    reserved_ship_ids: HashMap<i32, HashSet<i64>>,
    queens: BTreeMap<i64, queen::QueenRuntimeCheckpoint>,
    queen_measurements: QueenSpawnMeasurements,
    policy: CombatWorldPolicyCheckpoint,
    weapons: BTreeMap<i64, ShipWeapons>,
    source_spawn_configuration: CombatWorldSpawnConfigurationCheckpoint,
    level_geometry: Option<NativeLevelGeometry>,
    extraction: Option<extraction::ExtractionState>,
    shots_harmless: bool,
    frozen_after_elimination: bool,
    #[serde(default)]
    surrendered_side: Option<i32>,
    lethal_map_borders: bool,
    constrain_map_borders: bool,
    vision_live_enemy_sides: HashSet<i32>,
    vision_measurements: VisionSweepCounts,
    special_weapons: BTreeMap<i64, special_weapon_contacts::SpecialWeaponContacts>,
    special_body_entries: Vec<(i64, i64)>,
    special_weapon_measurements: SpecialWeaponMeasurements,
    pending_turret_shots: Vec<PendingTurretShot>,
    pending_weapon_range_exits: u64,
    asteroid_pools: CombatWorldAsteroidPoolCheckpoint,
    weapon_rank_history: weapon_rank_history::WeaponRankHistory,
    combat_activity: HashMap<i64, NativeCombatActivity>,
    automatic_weapon_measurements: AutomaticWeaponMeasurements,
    movement: CombatWorldMovementCheckpoint,
    game_specials: CombatWorldGameSpecialsCheckpoint,
    discovery: Option<LevelDiscovery>,
    navigation: Option<NavigationRequestsCheckpoint>,
    damage: Option<DamageReservationsCheckpoint>,
    shot_outcomes: Option<ProjectileOutcomeCheckpoint>,
}

/// Fully staged CombatWorld recovery; all source gameplay owners have
/// passed identity checks, but no world has been modified. The outer Level
/// may validate and commit its remaining owners before the next fixed step.
pub struct CombatWorldRecoveryPrepared {
    snapshot: CombatWorldRecoveryOwnersCheckpoint,
    physics: KinematicPhysics,
    discovery: LevelDiscovery,
    navigation: NavigationRequests,
    reservations: DamageReservations,
    outcomes: ProjectileOutcomeTracker,
    game_queens: BTreeMap<i64, QueenRuntime>,
    live_ships_by_side: HashMap<i32, usize>,
    live_mobile_ships_by_side: HashMap<i32, usize>,
    live_ship_total: usize,
    projectile_by_id: HashMap<i64, usize>,
    obstacle_by_id: HashMap<i64, usize>,
    ship_by_id: HashMap<i64, usize>,
}

impl CombatWorldRecoveryPrepared {
    pub fn has_saved_point_fire(&self, ship_id: i64) -> bool {
        !self.snapshot.policy.controllers.contains_key(&ship_id) &&
            self.snapshot.weapons.get(&ship_id).is_some_and(|weapons|
                weapons.turrets.iter().flatten().any(|mount| mount.manual_target.is_some()) ||
                weapons.manual_map_object.is_some_and(|target|
                    self.snapshot.map_objects.get(&target).is_some_and(|object| object.health > 0)))
    }

    /// Bindings from the exact saved policy controllers, not the current
    /// scene's pre-recovery roster. The Level's decision-cadence owner
    /// validates against these same generation tokens before commit.
    pub fn policy_roster_revision(&self) -> u64 {
        self.snapshot.policy.roster_revision
    }

    pub fn policy_bindings(&self) -> impl Iterator<Item = (i64, u64)> + '_ {
        self.snapshot.policy.controllers.iter()
            .map(|(&id, controller)| (id, controller.bind_revision))
    }
}

struct AuthoredObstacleRecovery {
    kind: ObstacleKind,
    size_class: u8,
    geometry: ObstacleRecoveryGeometry,
    map_object: Option<CombatMapObject>,
    lethal: bool,
}

struct AuthoredShipRecovery {
    count: usize,
    scout_beacons: HashMap<i64, ScoutBeaconSpec>,
    queens: BTreeMap<i64, QueenRuntime>,
    special_weapons: BTreeMap<i64, NativeSpecialWeaponSpec>,
}

pub struct CombatWorld {
    physics: KinematicPhysics,
    projectile_assets: Arc<ProjectileAssetCatalog>,
    next_entity_id: i64,
    reserved_entity_id_frontier: i64,
    shared_entity_ids: Option<Arc<AtomicI64>>,
    reserved_entity_ids: HashSet<i64>,
    // Key by authentic side; an unspawned enemy reinforcement must not
    // suppress elimination when the *other* faction lost its last squad.
    // Side-indexed sets keep terminal checks O(1) even for large waves.
    reserved_ship_ids: HashMap<i32, HashSet<i64>>,
    ships: Vec<CombatShip>,
    authored_ship_recovery: Option<AuthoredShipRecovery>,
    /// Actual live MapObjects: paired with ObstacleBody collider slots in
    /// the same KinematicPhysics world, not perception-only replicas.
    map_objects: HashMap<i64, CombatMapObject>,
    /// Original non-pooled identities survive physical retirement and reuse.
    authored_obstacle_recovery: HashMap<i64, AuthoredObstacleRecovery>,
    range_visible_map_objects: HashSet<i64>,
    range_visible_map_objects_by_side: HashMap<i32, HashSet<i64>>,
    extraction: Option<extraction::ExtractionState>,
    /// Reused exact-hit slots for an active extraction trigger.
    extraction_hit_indices: Vec<usize>,
    /// Same Level-owned learned visibility in gameplay, evaluation and
    /// training. Replaced with the world on episode reset.
    discovery: LevelDiscovery,
    /// Reused across each native vision refresh so validating the live
    /// observer roster does not allocate for every training decision.
    vision_observer_ids: HashSet<i64>,
    /// Reused broadphase ship indices for faction vision. The physics grid
    /// remains the sole spatial index; sorting preserves Unity ship order.
    vision_ship_candidates: Vec<usize>,
    /// One reused broadphase buffer, not a per-observer candidate list.
    /// Obstacle vision runs for all observers before ship-grid queries.
    vision_obstacle_candidates: Vec<usize>,
    /// Only real first sightings need buffering to restore the exact Unity
    /// observer-major ship-before-obstacle event order after grid batching.
    vision_obstacle_sightings: Vec<VisionFirstSighting>,
    vision_obstacle_offsets: Vec<usize>,
    /// MapObjects follow the ordinary obstacle query in Unity's vision pass.
    vision_map_object_sightings: Vec<VisionFirstSighting>,
    vision_map_object_offsets: Vec<usize>,
    /// Transient remaining-unlearned count per side during one refresh.
    vision_unlearned_obstacles: HashMap<i32, u64>,
    /// Source GameState.HiveMindLiveEnemyVisible: recalculated on every
    /// vision refresh, never retained like the faction discovery cache.
    vision_live_enemy_sides: HashSet<i32>,
    vision_measurements: VisionSweepCounts,
    projectiles: Vec<CombatProjectile>,
    obstacles: Vec<CombatObstacle>,
    free_projectile_slots: Vec<usize>,
    projectile_slot_reuses: u64,
    free_obstacle_slots: Vec<usize>,
    obstacle_slot_reuses: u64,
    ship_by_id: HashMap<i64, usize>,
    /// Updated only at canonical spawn/death boundaries. Scout RL action
    /// masks can enforce a team cap in O(1), even in large battles.
    live_ships_by_side: HashMap<i32, usize>,
    /// Updated at the exact same registration/retirement boundary.
    /// Eliminates another full roster scan per agent self-observation.
    live_ship_total: usize,
    /// Unity GameState.IsSideKilled checks any living IsMobile ship.
    /// Barge charging/cooldown changes CurrentSpeed, NOT IsMobile;
    /// this count tracks the immutable authored base mobility flag.
    live_mobile_ships_by_side: HashMap<i32, usize>,
    /// Each temporary Beacon has its own runtime ID and records the source
    /// Scout. The physical squad formation remains a Level adapter concern.
    beacon_parent_by_id: HashMap<i64, i64>,
    /// Prefab-derived Beacon health, motion and collider, supplied at setup.
    /// An RL Scout never invents missing authored prefab data at runtime.
    scout_beacon_specs: HashMap<i64, ScoutBeaconSpec>,
    /// Timed Queen waves share the same physical spawn and event pipeline
    /// as gameplay Scouts; BTreeMap preserves stable cross-Queen ID order.
    game_queens: BTreeMap<i64, QueenRuntime>,
    queen_spawn_ids: Vec<i64>,
    queen_spawn_measurements: QueenSpawnMeasurements,
    /// Non-policy gameplay Scouts retain charges/cooldown across HiveMind
    /// command replacement, rather than each Scouting command resetting it.
    game_scout_runtime: HashMap<i64, PolicyScoutRuntime>,
    /// Ordinary gameplay Scouts use Unity's realtimeSinceStartup cooldown.
    /// Interactive rendered Levels opt in; headless/training Worlds retain
    /// the fixed-step clock.
    realtime_game_scout_clock: bool,
    /// Interactive ordinary-game turret timers advance once per rendered
    /// scaled frame; policy and headless mounts remain fixed-step driven.
    rendered_game_clock: bool,
    /// Player-initiated specials execute after the next fixed-step event
    /// buffer reset. Do not spawn physical ships from an idle UI frame.
    pending_player_scout_beacons: Vec<i64>,
    navigation_requests: NavigationRequests,
    game_ship_steering: HashMap<i64, GameShipSteering>,
    movement_refresh_phase: u8,
    /// Rebuilt by the owning Level from the live command and weapon contacts.
    game_pursuits: HashMap<i64, GamePursuit>,
    game_match_speeds: HashMap<i64, f32>,
    ship_bounds_overrides: HashSet<i64>,
    lethal_static_obstacle_ids: HashSet<i64>,
    static_stay_counts: HashMap<i64, u8>,
    map_border_measurements: GameMapBorderMeasurements,
    /// The Level-owned policy controller stores actual ongoing action
    /// state for each bound ship; no secondary training-only movement world.
    // Stable ship-ID iteration is necessary for reproducible shot IDs.
    policy_ship_runtime: BTreeMap<i64, PolicyShipRuntime>,
    // Only miners and healers need cooldown work; source ship-ID order
    // remains deterministic, and recovery derives this sparse index from
    // the canonical controller bindings rather than persisting it twice.
    policy_capability_owners: BTreeSet<i64>,
    ship_weapons: BTreeMap<i64, ShipWeapons>,
    // Only ships with at least one real mount require weapon advancement
    // or RangeCollider sweeps. Ordered exactly like ship_weapons; rebuilt
    // from canonical mounts after checkpoint restore, never serialized.
    armed_weapon_ships: BTreeSet<i64>,
    /// Snapshot scratch for mutating weapon owners while preserving the
    /// stable armed-ship order without a per-step collection allocation.
    armed_weapon_ship_ids: Vec<i64>,
    automatic_weapon_measurements: AutomaticWeaponMeasurements,
    automatic_rank_candidates: Vec<crate::targeting::NativeEnemyTargetStats>,
    automatic_distance_keys: HashMap<i64, f32>,
    weapon_rank_history: weapon_rank_history::WeaponRankHistory,
    combat_activity: HashMap<i64, NativeCombatActivity>,
    // Only active source combat timers need per-step advancement. Rebuilt
    // from combat_activity on restore so checkpoints retain one authority.
    combat_activity_active: BTreeSet<i64>,
    level_geometry: Option<NativeLevelGeometry>,
    /// Explicit authored rule: lethal MapBorder contact is a real combat
    /// consequence for game and training, not a renderer or agent clamp.
    lethal_map_borders: bool,
    constrain_map_borders: bool,
    ship_target_front_offsets: HashMap<i64, f32>,
    pending_weapon_range_exits: u64,
    weapon_range_candidates: Vec<usize>,
    weapon_range_entering_ids: Vec<i64>,
    special_weapons: BTreeMap<i64, special_weapon_contacts::SpecialWeaponContacts>,
    special_body_entries: Vec<(i64, i64)>,
    special_weapon_measurements: SpecialWeaponMeasurements,
    /// Updated only when a policy controller is bound or retired.
    /// Decision cadence checks this revision instead of rescanning the
    /// entire controller roster on every fixed physics step.
    policy_roster_revision: u64,
    policy_decision_seen: HashSet<u64>,
    pending_turret_shots: Vec<PendingTurretShot>,
    /// Validated ship specials use one queue across different authored ships.
    /// Commit after event clearing and before physics, in stable ship-ID order.
    policy_pending_ship_specials: Vec<i64>,
    /// v26 SpecialAction.Healing (branch choice 3) is distinct from
    /// ship-class specials (choice 1); both remain in the one world.
    policy_pending_mining: Vec<i64>,
    policy_pending_healing: Vec<i64>,
    policy_pending_warp: Vec<i64>,
    /// Sorted IDs of living ships with imported child support colliders.
    /// Indexed by (authored ship type, side); the ship and physics arrays
    /// remain authoritative. Used by WarpGate and Beehive action masks.
    support_zone_ids: HashMap<(u8, i32), Vec<i64>>,
    /// Unity Beehive.ShipsHealingHere is a shared four-ship resource across
    /// every squad's Heal command, not one reservation set per command.
    /// Reservation and its actual arrival state. Waiting ships own a
    /// capacity slot but do not die with the Beehive. Only Heal commands
    /// that reached the authored child collider are active casualties.
    healing_hive_by_ship: HashMap<i64, (i64, bool)>,
    healing_slots_used_by_hive: HashMap<i64, u8>,
    /// Episode-local exact Ship.Kill cascades caused by Beehive death.
    /// Incremented only at the rare physical retirement boundary.
    game_healing_cascade_kills: u64,
    /// Shared FullRetreat/live-game WarpGate opening sessions. Inactive
    /// gates have no timer or per-step cost.
    game_warp_gate_sessions: HashMap<i64, GameWarpGateSession>,
    game_warp_gate_by_ship: HashMap<i64, i64>,
    /// WarpGate callback completions execute at the next normal fixed
    /// combat event boundary, never after that tick's reward pass.
    pending_game_warps: Vec<(i64, i64)>,
    /// Unity Ship.OriginalHealth remains fixed when training overrides
    /// MaxHealth; the gameplay Heal priority must use the original value.
    authored_original_ship_health: HashMap<i64, i32>,
    /// Monotonic IDs of living authored mining obstacles; no full scan
    /// of static geometry for each eligible policy agent.
    mining_obstacle_ids: Vec<i64>,
    /// Reused extraction validation set: large mining squads must not
    /// pay a quadratic cost to detect repeated ship references.
    mining_seen_ship_ids: HashSet<i64>,
    policy_special_measurements: PolicySpecialMeasurements,
    game_bomb_measurements: GameBombMeasurements,
    /// Persistent game Striker readiness is ship-owned, not reset when
    /// a HiveMind BombingRun command is superseded or timed out.
    game_strikers: BTreeMap<i64, GameStrikerRuntime>,
    /// Authored Drone.Carrier for game and neural-controlled children.
    /// Strikers retain their separate live relation in ship-special state.
    drone_carriers: HashMap<i64, Option<i64>>,
    /// Scripted Barge coroutine phase lives in the shared combat world;
    /// the HiveMind command owns only its target choice and finalization.
    game_barge_charges: BTreeMap<i64, GameBargeCharge>,
    /// Authored Charge.Power plus per-Barge bounds capability. Both are
    /// copied from the same source special used by policy and AI.
    game_barge_player_config: HashMap<i64, (i32, bool)>,
    /// Manual ChargeForward starts inside fixed_step, never in the UI
    /// between event-reset and roster/reward reconciliation.
    pending_player_barge_charges: Vec<i64>,
    /// Retained output buffer for player charges deferred by an active
    /// movement lock; swapped with the input queue each fixed step.
    deferred_player_barge_charges: Vec<i64>,
    game_barge_measurements: GameBargeMeasurements,
    tracked_order_measurements: TrackedOrderMeasurements,
    /// One hit per victim for each active charge; cleared when the
    /// owning Barge starts another charge or is removed from the world.
    barge_charge_hits: HashSet<(i64, i64)>,
    /// Derived cleanup index; contact checks continue to use the flat set.
    barge_charge_hit_victims_by_ship: HashMap<i64, Vec<i64>>,
    /// Reused current-grid candidate buffer. No per-charge per-tick Vec
    /// allocation even in battles with many active Barges.
    barge_contact_candidates: Vec<usize>,
    /// Reused transition queues keep simultaneous Barge phase changes linear
    /// in the number of live Barges without allocating each simulation step.
    game_barge_transitions: Vec<(i64, u8)>,
    policy_barge_transitions: Vec<(i64, u8)>,
    /// Reused broadphase scratch for scripted and policy bomb contacts.
    special_contact_candidates: Vec<usize>,
    pending_game_point_orders: HashMap<i64, GamePointOrder>,
    latest_game_point_orders: HashMap<i64, GamePointOrder>,
    // Movement maintenance can release many commands on the same tick.
    // Keep these deterministic ready queues with the world instead of
    // allocating fresh vectors whenever retries or route refreshes are due.
    ready_failed_game_path_orders: Vec<(i64, GamePointOrder)>,
    ready_asteroid_navigation_ships: Vec<i64>,
    ready_unlocked_game_point_orders: Vec<(i64, GamePointOrder)>,
    ship_collision_profiles: HashMap<i64, ShipCollisionProfile>,
    /// Collision-asteroid proximity contacts in entry order for each ship.
    nearby_asteroids_by_ship: HashMap<i64, Vec<i64>>,
    /// Pairs removed from the asteroid's NearbyShips after a hull hit,
    /// while the ship still retains its own navigation reference.
    asteroid_ship_contacts_consumed: HashSet<(i64, i64)>,
    /// Reuse the per-tick impacted-ship list across asteroid-heavy frames.
    /// Deduplication still happens in canonical ID order before path replans.
    newly_nearby_asteroid_ships: Vec<i64>,
    /// Unity NearbyAsteroidDoubleCheck runs at one-second intervals while
    /// the ship has nearby collision asteroids. One timer per ship avoids
    /// repeated route invalidation for multiple overlapping sensors.
    asteroid_navigation_refresh: HashMap<i64, ScaledTimer>,
    pending_asteroid_navigation_refresh: HashSet<i64>,
    obstacle_by_id: HashMap<i64, usize>,
    /// Source of truth for static pathfinding geometry invalidation. Only
    /// actual StaticObstacle admission increments this revision. Animation
    /// is separately recorded because its pose advances in physics.step.
    static_navigation_revision: u64,
    /// Changes after a simulation step or a between-step terrain mutation.
    navigation_geometry_epoch: u64,
    /// Process-local identity for navigation results and caches after restore.
    navigation_recovery_generation: u64,
    moving_static_navigation_obstacles: bool,
    asteroid_border_states: HashMap<i64, AsteroidBorderState>,
    /// Directional child-proximity contacts; a primary collider entry only
    /// becomes a collision after the owning asteroid detects its neighbor.
    nearby_asteroid_pairs: HashSet<(i64, i64)>,
    /// Every shard spawned by one asteroid destruction shares the parent's
    /// immutable entity ID as its family key. Non-shard asteroids are absent.
    asteroid_shard_family: HashMap<i64, i64>,
    fragmentation: Option<AsteroidFragmentationConfig>,
    full_asteroid_stage: Option<FullAsteroidStage>,
    active_full_asteroid_profiles: HashMap<i64, FullAsteroidPrototype>,
    full_asteroid_profile_order: ActiveProfileOrder,
    pooled_full_asteroid_profiles: Vec<FullAsteroidPrototype>,
    full_asteroid_pool_work: FullAsteroidPoolMeasurements,
    pending_asteroid_breakups: Vec<PendingAsteroidBreakup>,
    active_shard_prototypes: HashMap<i64, FragmentPrototype>,
    shard_profile_order: ActiveProfileOrder,
    pooled_shard_prototypes: Vec<FragmentPrototype>,
    pieces: Vec<AsteroidPieceState>,
    /// Active visual pieces in physical-slot order. Reused slots are
    /// reinserted by index so fade callbacks keep the same order as the
    /// historical dense-slot scan without visiting inactive pool entries.
    active_piece_slots: Vec<usize>,
    piece_profile_order: ActiveProfileOrder,
    free_piece_slots: Vec<usize>,
    pooled_piece_prototypes: Vec<FragmentPrototype>,
    fragment_pool_work: AsteroidFragmentPoolWork,
    asteroid_delayed_kills: HashMap<i64, ScaledTimer>,
    asteroid_pending_plumes: HashMap<i64, PendingAsteroidPlume>,
    expired_asteroid_ids: Vec<i64>,
    fleet_id_by_ship: HashMap<i64, i64>,
    /// Authoritative per-ship Bomb.Power, also for non-policy Fire Barges.
    /// Consumed once at Kill; no second explosion can be spawned.
    fire_barge_bomb_powers: HashMap<i64, i32>,
    /// Current Level command attribution for game Fire Barges, refreshed at
    /// the fixed-step boundary so synchronous death explosions snapshot the
    /// same active HiveMind outcome as Unity Projectile.Setup.
    game_fire_barge_command_outcomes: HashMap<i64, i64>,
    /// Actual authored Bomb.Weapon.Id per game-controlled bomber. Power
    /// and target damage remain live authoritative data, not cached copies.
    /// This identity is retained solely for death-time lease release.
    game_bomb_weapon_by_ship: HashMap<i64, i64>,
    /// Command-timer self-detonations are settled inside the NEXT normal
    /// physics step so roster, rewards, deaths and outbox see them once.
    pending_game_fire_barges: Vec<(i64, Option<i64>)>,
    projectile_by_id: HashMap<i64, usize>,
    /// Per-world RL root-shot lifetime, not per-projectile hit telemetry.
    shot_outcomes: ProjectileOutcomeTracker,
    /// Reused near-pass candidates from the shared ship spatial grid.
    projectile_near_candidates: Vec<usize>,
    reservations: DamageReservations,
    pending_contacts: Vec<TriggerEnter>,
    processing_contacts: Vec<TriggerEnter>,
    pending_obstacle_contacts: Vec<ObstacleTriggerEnter>,
    processing_obstacle_contacts: Vec<ObstacleTriggerEnter>,
    processed_this_tick: HashSet<i64>,
    processed_obstacles_this_tick: HashSet<i64>,
    events: Vec<CombatEvent>,
    pub shots_harmless: bool,
    /// Dedicated RL episodes cannot apply further hits after game over.
    pub frozen_after_elimination: bool,
    surrendered_side: Option<i32>,
}

/// Read-only source identity needed by squad, command and event recovery.
/// Both the live gameplay world and a fully staged world implement it.
/// No second simulation, physics engine or training-only roster exists.
pub trait CombatRecoveryView {
    fn ship(&self, id: i64) -> Option<&CombatShip>;
    fn ship_body(&self, id: i64) -> Option<&ShipBody>;
    fn total_living_ships(&self) -> usize;
    fn has_committed_game_warp(&self, ship_id: i64, gate_id: i64) -> bool;
    fn has_reserved_ship(&self, id: i64, side: i32) -> bool;

}

impl CombatRecoveryView for CombatWorldRecoveryPrepared {
    fn ship(&self, id: i64) -> Option<&CombatShip> {
        self.ship_by_id.get(&id).and_then(|&i| self.snapshot.ships.get(i))
    }

    fn ship_body(&self, id: i64) -> Option<&ShipBody> {
        self.ship_by_id.get(&id).and_then(|&i| self.physics.ships().get(i))
    }

    fn total_living_ships(&self) -> usize { self.live_ship_total }

    fn has_reserved_ship(&self, id: i64, side: i32) -> bool {
        self.snapshot.reserved_ship_ids.get(&side).is_some_and(|ids| ids.contains(&id))
    }

    fn has_committed_game_warp(&self, ship_id: i64, gate_id: i64) -> bool {
        self.snapshot.game_specials.pending_warps.contains(&(ship_id, gate_id))
    }
}

impl CombatRecoveryView for CombatWorld {
    fn has_reserved_ship(&self, id: i64, side: i32) -> bool {
        self.reserved_ship_ids.get(&side).is_some_and(|ids| ids.contains(&id))
    }

    fn ship(&self, id: i64) -> Option<&CombatShip> {
        CombatWorld::ship(self, id)
    }

    fn ship_body(&self, id: i64) -> Option<&ShipBody> {
        CombatWorld::ship_body(self, id)
    }

    fn total_living_ships(&self) -> usize {
        CombatWorld::total_living_ships(self)
    }

    fn has_committed_game_warp(&self, ship_id: i64, gate_id: i64) -> bool {
        self.game_warp_participant_committed(ship_id, gate_id)
    }
}

impl CombatWorld {
    pub fn new(
        area: Aabb,
        cell_size: f32,
        projectile_assets: Arc<ProjectileAssetCatalog>,
    ) -> Result<Self, CombatWorldError> {
        Ok(Self {
            physics: KinematicPhysics::new(area, cell_size)?,
            projectile_assets,
            next_entity_id: 1,
            reserved_entity_id_frontier: 1,
            shared_entity_ids: None,
            reserved_entity_ids: HashSet::new(),
            reserved_ship_ids: HashMap::new(),
            ships: Vec::new(),
            authored_ship_recovery: None,
            map_objects: HashMap::new(),
            authored_obstacle_recovery: HashMap::new(),
            range_visible_map_objects: HashSet::new(),
            range_visible_map_objects_by_side: HashMap::new(),
            extraction: None,
            extraction_hit_indices: Vec::new(),
            discovery: LevelDiscovery::new(),
            vision_observer_ids: HashSet::new(),
            vision_ship_candidates: Vec::new(),
            vision_obstacle_candidates: Vec::new(),
            vision_obstacle_sightings: Vec::new(),
            vision_obstacle_offsets: Vec::new(),
            vision_map_object_sightings: Vec::new(),
            vision_map_object_offsets: Vec::new(),
            vision_unlearned_obstacles: HashMap::new(),
            vision_live_enemy_sides: HashSet::new(),
            vision_measurements: VisionSweepCounts::default(),
            projectiles: Vec::new(),
            obstacles: Vec::new(),
            free_projectile_slots: Vec::new(),
            projectile_slot_reuses: 0,
            free_obstacle_slots: Vec::new(),
            obstacle_slot_reuses: 0,
            ship_by_id: HashMap::new(),
            live_ships_by_side: HashMap::new(),
            live_ship_total: 0,
            live_mobile_ships_by_side: HashMap::new(),
            beacon_parent_by_id: HashMap::new(),
            scout_beacon_specs: HashMap::new(),
            game_queens: BTreeMap::new(),
            queen_spawn_ids: Vec::new(),
            queen_spawn_measurements: QueenSpawnMeasurements::default(),
            game_scout_runtime: HashMap::new(),
            realtime_game_scout_clock: false,
            rendered_game_clock: false,
            pending_player_scout_beacons: Vec::new(),
            navigation_requests: NavigationRequests::new(),
            game_ship_steering: HashMap::new(),
            movement_refresh_phase: 0,
            game_pursuits: HashMap::new(),
            game_match_speeds: HashMap::new(),
            ship_bounds_overrides: HashSet::new(),
            lethal_static_obstacle_ids: HashSet::new(),
            static_stay_counts: HashMap::new(),
            map_border_measurements: GameMapBorderMeasurements::default(),
            policy_ship_runtime: BTreeMap::new(),
            policy_capability_owners: BTreeSet::new(),
            ship_weapons: BTreeMap::new(),
            armed_weapon_ships: BTreeSet::new(),
            armed_weapon_ship_ids: Vec::new(),
            automatic_weapon_measurements: AutomaticWeaponMeasurements::default(),
            automatic_rank_candidates: Vec::new(), automatic_distance_keys: HashMap::new(),
            weapon_rank_history: weapon_rank_history::WeaponRankHistory::default(),
            combat_activity: HashMap::new(),
            combat_activity_active: BTreeSet::new(),
            level_geometry: None, lethal_map_borders: false,
            constrain_map_borders: false,
            ship_target_front_offsets: HashMap::new(),
            pending_weapon_range_exits: 0,
            weapon_range_candidates: Vec::new(), weapon_range_entering_ids: Vec::new(),
            special_weapons: BTreeMap::new(), special_body_entries: Vec::new(),
            special_weapon_measurements: SpecialWeaponMeasurements::default(),
            policy_roster_revision: 0,
            policy_decision_seen: HashSet::new(),
            pending_turret_shots: Vec::new(),
            policy_pending_ship_specials: Vec::new(),
            policy_pending_mining: Vec::new(),
            policy_pending_healing: Vec::new(),
            policy_pending_warp: Vec::new(),
            support_zone_ids: HashMap::new(),
            healing_hive_by_ship: HashMap::new(),
            healing_slots_used_by_hive: HashMap::new(),
            game_healing_cascade_kills: 0,
            game_warp_gate_sessions: HashMap::new(),
            game_warp_gate_by_ship: HashMap::new(),
            pending_game_warps: Vec::new(),
            authored_original_ship_health: HashMap::new(),
            mining_obstacle_ids: Vec::new(),
            mining_seen_ship_ids: HashSet::new(),
            policy_special_measurements: PolicySpecialMeasurements::default(),
            game_bomb_measurements: GameBombMeasurements::default(),
            game_strikers: BTreeMap::new(),
            drone_carriers: HashMap::new(),
            game_barge_charges: BTreeMap::new(),
            game_barge_player_config: HashMap::new(),
            pending_player_barge_charges: Vec::new(),
            deferred_player_barge_charges: Vec::new(),
            game_barge_measurements: GameBargeMeasurements::default(),
            tracked_order_measurements: TrackedOrderMeasurements::default(),
            barge_charge_hits: HashSet::new(),
            barge_charge_hit_victims_by_ship: HashMap::new(),
            barge_contact_candidates: Vec::new(),
            game_barge_transitions: Vec::new(),
            policy_barge_transitions: Vec::new(),
            special_contact_candidates: Vec::new(),
            pending_game_point_orders: HashMap::new(),
            latest_game_point_orders: HashMap::new(),
            ready_failed_game_path_orders: Vec::new(),
            ready_asteroid_navigation_ships: Vec::new(),
            ready_unlocked_game_point_orders: Vec::new(),
            ship_collision_profiles: HashMap::new(),
            nearby_asteroids_by_ship: HashMap::new(),
            asteroid_ship_contacts_consumed: HashSet::new(),
            newly_nearby_asteroid_ships: Vec::new(),
            asteroid_navigation_refresh: HashMap::new(),
            pending_asteroid_navigation_refresh: HashSet::new(),
            obstacle_by_id: HashMap::new(),
            static_navigation_revision: 0,
            navigation_geometry_epoch: 0,
            navigation_recovery_generation: 0,
            moving_static_navigation_obstacles: false,
            asteroid_border_states: HashMap::new(),
            nearby_asteroid_pairs: HashSet::new(),
            asteroid_shard_family: HashMap::new(),
            fragmentation: None,
            full_asteroid_stage: None,
            active_full_asteroid_profiles: HashMap::new(),
            full_asteroid_profile_order: ActiveProfileOrder::default(),
            pooled_full_asteroid_profiles: Vec::new(),
            full_asteroid_pool_work: FullAsteroidPoolMeasurements::default(),
            pending_asteroid_breakups: Vec::new(),
            active_shard_prototypes: HashMap::new(),
            shard_profile_order: ActiveProfileOrder::default(),
            pooled_shard_prototypes: Vec::new(),
            pieces: Vec::new(),
            active_piece_slots: Vec::new(),
            piece_profile_order: ActiveProfileOrder::default(),
            free_piece_slots: Vec::new(),
            pooled_piece_prototypes: Vec::new(),
            fragment_pool_work: AsteroidFragmentPoolWork::default(),
            asteroid_delayed_kills: HashMap::new(),
            asteroid_pending_plumes: HashMap::new(),
            expired_asteroid_ids: Vec::new(),
            fleet_id_by_ship: HashMap::new(),
            fire_barge_bomb_powers: HashMap::new(),
            game_fire_barge_command_outcomes: HashMap::new(),
            game_bomb_weapon_by_ship: HashMap::new(),
            pending_game_fire_barges: Vec::new(),
            projectile_by_id: HashMap::new(),
            shot_outcomes: ProjectileOutcomeTracker::default(),
            projectile_near_candidates: Vec::new(),
            reservations: DamageReservations::new(),
            pending_contacts: Vec::new(),
            processing_contacts: Vec::new(),
            pending_obstacle_contacts: Vec::new(),
            processing_obstacle_contacts: Vec::new(),
            processed_this_tick: HashSet::new(),
            processed_obstacles_this_tick: HashSet::new(),
            events: Vec::new(),
            shots_harmless: false,
            frozen_after_elimination: false,
            surrendered_side: None,
        })
    }

    /// Share Unity's monotonic Stage item-ID stream with native squad
    /// creation. Bind only after all authored source objects are installed;
    /// the supplied frontier is the first ID not present in the source pool.
    pub fn share_entity_id_allocator(
        &mut self, allocator: Arc<AtomicI64>,
    ) -> Result<(), CombatWorldError> {
        let frontier = allocator.load(Ordering::Relaxed);
        if frontier <= 0 || frontier < self.next_entity_id {
            return Err(CombatWorldError::EntityIdExhausted);
        }
        self.next_entity_id = frontier;
        self.reserved_entity_id_frontier = frontier;
        self.shared_entity_ids = Some(allocator);
        Ok(())
    }

    /// Reserve a contiguous range from the Stage stream. Most gameplay
    /// objects need one identity; volleys reserve their complete range once
    /// so parallel Levels cannot interleave IDs inside an authored volley.
    pub(crate) fn reserve_entity_ids(
        &mut self, count: i64,
    ) -> Result<i64, CombatWorldError> {
        if count <= 0 { return Err(CombatWorldError::EntityIdExhausted); }
        let start = if let Some(allocator) = &self.shared_entity_ids {
            let start = allocator.fetch_update(
                Ordering::Relaxed, Ordering::Relaxed,
                |current| current.checked_add(count),
            ).map_err(|_| CombatWorldError::EntityIdExhausted)?;
            let end = start.checked_add(count)
                .ok_or(CombatWorldError::EntityIdExhausted)?;
            self.reserved_entity_id_frontier = self.reserved_entity_id_frontier.max(end);
            start
        } else {
            let start = self.next_entity_id.max(self.reserved_entity_id_frontier);
            self.reserved_entity_id_frontier = start.checked_add(count)
                .ok_or(CombatWorldError::EntityIdExhausted)?;
            start
        };
        let amount = usize::try_from(count).map_err(|_| CombatWorldError::EntityIdExhausted)?;
        self.reserved_entity_ids.try_reserve(amount)
            .map_err(|_| CombatWorldError::EntityIdExhausted)?;
        for offset in 0..count {
            self.reserved_entity_ids.insert(start + offset);
        }
        Ok(start)
    }

    fn reconcile_shared_entity_frontier(&mut self, frontier: i64) {
        if let Some(allocator) = &self.shared_entity_ids {
            allocator.fetch_max(frontier, Ordering::Relaxed);
            self.reserved_entity_id_frontier = self.reserved_entity_id_frontier.max(frontier);
        }
    }

    fn observe_entity_frontier(&mut self, frontier: i64) {
        self.next_entity_id = self.next_entity_id.max(frontier);
        self.reserved_entity_id_frontier = self.reserved_entity_id_frontier.max(frontier);
        if let Some(allocator) = &self.shared_entity_ids {
            allocator.fetch_max(frontier, Ordering::Relaxed);
        }
    }

    /// One source-defined contact query for both Striker and Yellow Jacket.
    /// Small battles keep the direct scan; large battles reuse the same
    /// physical ship grid as projectiles and Barge charges. The actual
    /// contact predicate always uses authored hulls and collision layers.
    /// Lowest living enemy ID breaks otherwise unspecified contact ties.
    fn find_touching_enemy_ship(
        &mut self, ship_index: usize, collisions: &CollisionMatrix,
    ) -> EnemyShipContact {
        let side = self.ships[ship_index].side;
        let mut result = EnemyShipContact::default();
        // The direct loop avoids rebuilding an entire grid for 1v1 and
        // small-squad encounters. Dead slots are still cheap to skip.
        if self.ships.len() <= 32 {
            for index in 0..self.ships.len() {
                self.check_touching_enemy_candidate(
                    ship_index, index, side, collisions, &mut result,
                );
            }
        } else {
            let rebuilt = self.physics.current_ship_contact_candidates(
                ship_index, &mut self.special_contact_candidates,
            );
            self.policy_special_measurements.special_contact_grid_queries += 1;
            self.policy_special_measurements.special_contact_grid_rebuilds +=
                u64::from(rebuilt);
            self.policy_special_measurements.special_contact_grid_candidates +=
                self.special_contact_candidates.len() as u64;
            for i in 0..self.special_contact_candidates.len() {
                let index = self.special_contact_candidates[i];
                self.check_touching_enemy_candidate(
                    ship_index, index, side, collisions, &mut result,
                );
            }
        }
        result
    }

    #[inline]
    fn check_touching_enemy_candidate(
        &mut self, source: usize, index: usize, side: i32,
        collisions: &CollisionMatrix, result: &mut EnemyShipContact,
    ) {
        if index == source || self.ships[index].side == side ||
            self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            return;
        }
        result.candidates += 1;
        match self.physics.ship_hulls_overlap_detailed(
            source, index, collisions,
        ) {
            ShipHullOverlap::Ineligible => {}
            ShipHullOverlap::RejectedByDistance =>
                result.distance_rejections += 1,
            ShipHullOverlap::ExactMiss => result.exact_tests += 1,
            ShipHullOverlap::Contact => {
                result.exact_tests += 1;
                let id = self.ships[index].entity_id;
                if result.target_id.map_or(true, |previous| id < previous) {
                    result.target_id = Some(id);
                }
            }
        }
    }

    /// Add one successful authored child-collider registration to the
    /// derived support index. Duplicate registrations update the same
    /// collider but do not add duplicate IDs to the index.
    fn register_support_zone(&mut self, ship_type: u8, side: i32, id: i64) {
        let registered = self.support_zone_ids.entry((ship_type, side))
            .or_default();
        if let Err(at) = registered.binary_search(&id) {
            registered.insert(at, id);
        }
    }

    /// The same canonical ship-retirement path removes all authored zone
    /// memberships. Empty keys are released, so no-zone action-mask checks
    /// do not scan the complete combat roster.
    fn retire_support_zone(&mut self, ship_type: u8, side: i32, id: i64) {
        let key = (ship_type, side);
        let empty = if let Some(registered) = self.support_zone_ids.get_mut(&key) {
            if let Ok(at) = registered.binary_search(&id) {
                registered.remove(at);
            }
            registered.is_empty()
        } else {
            false
        };
        if empty {
            self.support_zone_ids.remove(&key);
        }
    }

    /// All direct and projectile deaths share one world-owned retirement
    /// boundary: physics, sight, policy, path and collision-sensor membership
    /// cannot retain a dead ship. This does not impersonate Level's squad,
    /// economy or presentation cleanup, which belongs to the game adapter.
    fn retire_dead_ship(
        &mut self, index: usize, killer_id: i64, command_outcome_id: i64,
    ) -> Result<(), CombatWorldError> {
        self.retire_dead_ship_with_mode(index, killer_id, command_outcome_id, false)
    }

    /// EndKill skips combat death/explosion accounting but still removes
    /// the same physical ship, controller, vision and squad memberships.
    fn retire_dead_ship_with_mode(
        &mut self, index: usize, killer_id: i64, command_outcome_id: i64,
        end_kill: bool,
    ) -> Result<(), CombatWorldError> {
        debug_assert!(self.ships[index].vitals.is_dead());
        if !self.physics.ships()[index].active {
            return Ok(());
        }
        // Unity Beehive.Kill synchronously kills the ships already in its
        // HealShips callback queue before the hive's own base.Kill. Ships
        // still travelling to the HealCollider only reserved a capacity
        // slot and survive. Capture the committed arrivals before clearing
        // the hive's physical reservation table below.
        let active_healers = if self.ships[index].ship_type == BEEHIVE_TYPE {
            self.active_command_healers_at_beehive(self.ships[index].entity_id)
        } else {
            Vec::new()
        };
        // Unity FireBarge.Kill creates the same explosion whether the
        // death came from its special, projectile fire or a collision.
        // Explicit self-detonations consume their bomb first, so this is
        // strictly once even when both paths reach this retirement.
        if !end_kill && self.ships[index].ship_type == 10 {
            let command_outcome_id = self.game_fire_barge_command_outcomes
                .remove(&self.ships[index].entity_id).unwrap_or(0);
            self.spawn_fire_barge_explosion(index, false, command_outcome_id)?;
        }
        let victim_id = self.ships[index].entity_id;
        self.game_pursuits.retain(|&ship_id, pursuit|
            ship_id != victim_id && pursuit.target_id != victim_id);
        // Unity Carrier.Kill reassigns all surviving CarrierShip children
        // BEFORE the dying Carrier is retired from Level.State.Ships.
        // Striker and policy Drone parent links share this death boundary.
        self.reassign_carrier_children_after_death(index);
        self.game_strikers.remove(&victim_id);
        self.drone_carriers.remove(&victim_id);
        // Queen.Kill cancels both the repeating timer and every active
        // coroutine synchronously. Do not carry a dead Queen's pending
        // waves through the next tick, an episode stop or a checkpoint.
        self.game_queens.remove(&victim_id);
        // FireBarge.Kill already emitted its explosion above, including
        // the complete authored power. The ship's now-dead configuration
        // must not accumulate through successive reinforcement waves.
        self.fire_barge_bomb_powers.remove(&victim_id);
        self.game_fire_barge_command_outcomes.remove(&victim_id);
        self.game_barge_charges.remove(&victim_id);
        self.game_barge_player_config.remove(&victim_id);
        // Bomb.ReleaseTargetReservation is part of every authored bomber
        // Kill, not only successful BombingRun command finalization.
        if let Some(weapon_id) =
            self.game_bomb_weapon_by_ship.remove(&victim_id)
        {
            self.reservations.release(weapon_id);
        }
        let side = self.ships[index].side;
        let was_mobile = self.physics.ships()[index].motion.mobile;
        self.physics.retire_ship(index);
        if was_mobile {
            if let Some(live) = self.live_mobile_ships_by_side.get_mut(&side) {
                debug_assert!(*live > 0, "mobile roster decrement underflow");
                *live = live.saturating_sub(1);
            }
        }
        if let Some(live) = self.live_ships_by_side.get_mut(&side) {
            debug_assert!(*live > 0, "side roster decrement underflow");
            *live = live.saturating_sub(1);
        }
        debug_assert!(self.live_ship_total > 0);
        self.live_ship_total = self.live_ship_total.saturating_sub(1);
        self.beacon_parent_by_id.remove(&victim_id);
        // Source Ship.Kill deactivates its Bomb/Charge RangeCollider and
        // ProximityCollider. Retain no dead trigger registries in the
        // shared world: Queen minion deaths otherwise leave an ever-growing
        // BTreeMap scanned at every subsequent physics step, including
        // in headless training. The original source weapon ID and accrued
        // measurements are already accounted for before this boundary.
        if let Some(contacts) = self.special_weapons.remove(&victim_id) {
            self.special_weapon_measurements.trigger_exits +=
                contacts.active_trigger_count() as u64;
        }
        // Pending physical ENTER notifications for a now-dead body cannot
        // be replayed as fresh contacts or serialized with a missing owner.
        self.special_body_entries.retain(|&(owner, target)|
            owner != victim_id && target != victim_id);
        self.scout_beacon_specs.remove(&victim_id);
        self.game_scout_runtime.remove(&victim_id);
        self.discovery.retire(DiscoveryKind::Ship, victim_id);
        self.ship_weapons.remove(&victim_id);
        self.armed_weapon_ships.remove(&victim_id);
        // Only physical mounts can own enemy trigger contacts. Walk live
        // armed ships, not thousands of policy-bound empty weapon holders.
        // Preserve the original sorted ship-ID contact exit order.
        for &owner in &self.armed_weapon_ships {
            let weapons = self.ship_weapons.get_mut(&owner)
                .expect("mounted ship index has a physical weapons owner");
            for contacts in &mut weapons.range_contacts {
                self.pending_weapon_range_exits += u64::from(contacts.remove(victim_id));
            }
            for mount in weapons.turrets.iter_mut().flatten() {
                if let Some(automatic) = mount.automatic.as_deref_mut() {
                    if automatic.target == Some(victim_id) {
                        automatic.target = None;
                    }
                }
            }
        }
        self.ship_target_front_offsets.remove(&victim_id);
        self.ship_collision_profiles.remove(&victim_id);
        self.retire_combat_activity(victim_id);
        let departed_policy = self.policy_ship_runtime.remove(&victim_id);
        if departed_policy.is_some() {
            self.policy_capability_owners.remove(&victim_id);
        }
        let policy_binding_revision = departed_policy
            .map(|binding| binding.bind_revision);
        if policy_binding_revision.is_some() {
            self.bump_policy_roster_revision();
        }
        self.retire_support_zone(self.ships[index].ship_type, side, victim_id);
        self.release_beehive_healing_slot(victim_id);
        self.release_game_warp_participant(victim_id);
        self.authored_original_ship_health.remove(&victim_id);
        if self.ships[index].ship_type == policy::WARP_GATE_TYPE {
            self.retire_game_warp_gate(victim_id);
        }
        if self.ships[index].ship_type == 2 {
            self.release_beehive_healing_slots_for_hive(victim_id);
        }
        self.retire_barge_charge_contacts(victim_id);
        self.navigation_requests.retire_ship(victim_id);
        self.game_ship_steering.remove(&victim_id);
        self.ship_bounds_overrides.remove(&victim_id);
        self.pending_game_point_orders.remove(&victim_id);
        self.latest_game_point_orders.remove(&victim_id);
        self.asteroid_navigation_refresh.remove(&victim_id);
        self.pending_asteroid_navigation_refresh.remove(&victim_id);
        self.nearby_asteroids_by_ship.remove(&victim_id);
        self.asteroid_ship_contacts_consumed.retain(|&(ship, _)| ship != victim_id);
        // Keep all cascading deaths inside the same real fixed tick and
        // source kill attribution, with no fabricated projectile/HitEvent.
        // The original hive is already retired from physics, so cyclic
        // Beehive Heal commands cannot recursively kill it twice.
        for healer_id in active_healers {
            let Some(&healer_index) = self.ship_by_id.get(&healer_id) else {
                continue;
            };
            if self.ships[healer_index].vitals.is_dead() ||
                !self.physics.ships()[healer_index].active {
                continue;
            }
            self.ships[healer_index].vitals.kill_without_hit();
            self.reservations.target_health_changed(healer_id, 0);
            self.retire_dead_ship_with_mode(
                healer_index, killer_id, command_outcome_id, end_kill,
            )?;
            self.game_healing_cascade_kills += 1;
        }
        self.events.push(CombatEvent::ShipDied {
            victim_id, killer_id, command_outcome_id, policy_binding_revision,
            end_kill,
        });
        Ok(())
    }

    pub fn game_healing_cascade_kills(&self) -> u64 {
        self.game_healing_cascade_kills
    }

    pub fn policy_special_measurements(&self) -> PolicySpecialMeasurements {
        self.policy_special_measurements
    }

    pub fn game_bomb_measurements(&self) -> GameBombMeasurements {
        self.game_bomb_measurements
    }

    pub fn game_barge_measurements(&self) -> GameBargeMeasurements {
        self.game_barge_measurements
    }

    pub fn map_border_measurements(&self) -> GameMapBorderMeasurements {
        self.map_border_measurements
    }

    pub fn movement_cast_measurements(&self) -> crate::physics::MovementCastMeasurements {
        self.physics.movement_cast_measurements()
    }

    /// A Level selects exactly one border consequence at authoring time.
    /// Collision stop, lethal hit, and nonlethal arena confinement all act
    /// on the same CombatWorld, whether controlled by user, script or PPO.
    pub fn configure_map_border_behavior(
        &mut self, lethal: bool, confine: bool,
    ) -> Result<(), CombatWorldError> {
        if lethal && confine {
            return Err(CombatWorldError::InvalidLevelGeometry);
        }
        self.lethal_map_borders = lethal;
        self.constrain_map_borders = confine;
        Ok(())
    }

    /// Original StaticObstacle.KillsShipsOnContact is an immutable
    /// source-authored collider property. Keep only the IDs that need
    /// unconditional death handling; all other static obstacles still
    /// destroy Barges on a real active charge contact.
    pub fn configure_lethal_static_obstacle(
        &mut self, obstacle_id: i64,
    ) -> Result<(), CombatWorldError> {
        let &index = self.obstacle_by_id.get(&obstacle_id)
            .ok_or(CombatWorldError::InvalidObstacle)?;
        if self.obstacles[index].kind != ObstacleKind::StaticObstacle ||
            !self.physics.obstacles()[index].active {
            return Err(CombatWorldError::InvalidObstacle);
        }
        self.authored_obstacle_recovery.get_mut(&obstacle_id)
            .expect("static obstacle has an authored identity").lethal = true;
        self.lethal_static_obstacle_ids.insert(obstacle_id);
        Ok(())
    }

    pub fn tracked_order_measurements(&self) -> TrackedOrderMeasurements {
        self.tracked_order_measurements
    }

    /// Capture the authored roster after scene assembly, before runtime ships can join.
    pub fn seal_authored_ship_recovery(&mut self) {
        self.authored_ship_recovery.get_or_insert_with(|| AuthoredShipRecovery {
            count: self.ships.len(),
            scout_beacons: self.scout_beacon_specs.clone(),
            queens: self.game_queens.clone(),
            special_weapons: self.special_weapons.iter()
                .map(|(&id, contacts)| (id, contacts.source_spec())).collect(),
        });
    }

    /// Capture these actual CombatWorld owners at a fixed-tick boundary.
    /// Callers must also checkpoint the other CombatWorld/Level ownership
    /// before claiming that the battle is recoverable.
    fn source_spawn_configuration_checkpoint(&self)
        -> CombatWorldSpawnConfigurationCheckpoint
    {
        CombatWorldSpawnConfigurationCheckpoint {
            full_asteroid_stage: self.full_asteroid_stage.as_ref().map(|stage|
                FullAsteroidStageSource {
                    ordered_prefabs: stage.prefabs.clone(),
                    settings: stage.settings,
                },
            ),
            fragments: self.fragmentation.as_ref().map(|source| FragmentSource {
                shard_prefabs: source.palette.shard_prefabs().to_vec(),
                piece_prefabs: source.palette.piece_prefabs().to_vec(),
                settings: source.settings,
            }),
            scout_beacon_specs: self.scout_beacon_specs.clone(),
        }
    }

    pub fn recovery_owners_checkpoint(&self) -> CombatWorldRecoveryOwnersCheckpoint {
        CombatWorldRecoveryOwnersCheckpoint {
            schema_version: 19,
            physics: Some(self.physics.checkpoint()),
            next_entity_id: self.next_entity_id,
            ships: self.ships.clone(),
            projectiles: self.projectiles.clone(),
            free_projectile_slots: self.free_projectile_slots.clone(),
            projectile_slot_reuses: self.projectile_slot_reuses,
            obstacles: self.obstacles.clone(),
            free_obstacle_slots: self.free_obstacle_slots.clone(),
            obstacle_slot_reuses: self.obstacle_slot_reuses,
            map_objects: self.map_objects.clone(),
            range_visible_map_objects: self.range_visible_map_objects.clone(),
            range_visible_map_objects_by_side: self.range_visible_map_objects_by_side.clone(),
            reserved_ship_ids: self.reserved_ship_ids.clone(),
            queens: self.game_queens.iter().map(|(&id, state)| (id, state.checkpoint()))
                .collect(),
            queen_measurements: self.queen_spawn_measurements,
            weapons: self.ship_weapons.clone(),
            source_spawn_configuration: self.source_spawn_configuration_checkpoint(),
            level_geometry: self.level_geometry,
            extraction: self.extraction,
            shots_harmless: self.shots_harmless,
            frozen_after_elimination: self.frozen_after_elimination,
            surrendered_side: self.surrendered_side,
            lethal_map_borders: self.lethal_map_borders,
            constrain_map_borders: self.constrain_map_borders,
            vision_live_enemy_sides: self.vision_live_enemy_sides.clone(),
            vision_measurements: self.vision_measurements,
            special_weapons: self.special_weapons.clone(),
            special_body_entries: self.special_body_entries.clone(),
            special_weapon_measurements: self.special_weapon_measurements,
            pending_turret_shots: self.pending_turret_shots.clone(),
            pending_weapon_range_exits: self.pending_weapon_range_exits,
            policy: CombatWorldPolicyCheckpoint {
                roster_revision: self.policy_roster_revision,
                controllers: self.policy_ship_runtime.clone(),
                decision_seen: self.policy_decision_seen.clone(),
                pending_specials: self.policy_pending_ship_specials.clone(),
                pending_mining: self.policy_pending_mining.clone(),
                pending_healing: self.policy_pending_healing.clone(),
                pending_warp: self.policy_pending_warp.clone(),
                special_measurements: self.policy_special_measurements,
            },
            asteroid_pools: CombatWorldAsteroidPoolCheckpoint {
                active_full: self.active_full_asteroid_profiles.clone(),
                full_order: self.full_asteroid_profile_order.clone(),
                pooled_full: self.pooled_full_asteroid_profiles.clone(),
                full_work: self.full_asteroid_pool_work,
                active_shards: self.active_shard_prototypes.clone(),
                shard_order: self.shard_profile_order.clone(),
                pooled_shards: self.pooled_shard_prototypes.clone(),
                shard_families: self.asteroid_shard_family.clone(),
                pieces: self.pieces.clone(),
                piece_order: self.piece_profile_order.clone(),
                free_piece_slots: self.free_piece_slots.clone(),
                pooled_pieces: self.pooled_piece_prototypes.clone(),
                fragment_work: self.fragment_pool_work,
                delayed_kills: self.asteroid_delayed_kills.clone(),
                pending_plumes: self.asteroid_pending_plumes.clone(),
                pending_breakups: self.pending_asteroid_breakups.clone(),
                expired_asteroid_ids: self.expired_asteroid_ids.clone(),
            },
            weapon_rank_history: self.weapon_rank_history.clone(),
            combat_activity: self.combat_activity.clone(),
            automatic_weapon_measurements: self.automatic_weapon_measurements,
            movement: CombatWorldMovementCheckpoint {
                steering: self.game_ship_steering.clone(),
                movement_refresh_phase: self.movement_refresh_phase,
                point_orders_pending: self.pending_game_point_orders.clone(),
                point_orders_latest: self.latest_game_point_orders.clone(),
                ship_bounds_overrides: self.ship_bounds_overrides.clone(),
                lethal_static_obstacle_ids: self.lethal_static_obstacle_ids.clone(),
                static_stay_counts: self.static_stay_counts.clone(),
                collision_profiles: self.ship_collision_profiles.clone(),
                original_ship_health: self.authored_original_ship_health.clone(),
                fleet_ids: self.fleet_id_by_ship.clone(),
                beacon_parent_by_id: self.beacon_parent_by_id.clone(),
                target_front_offsets: self.ship_target_front_offsets.clone(),
                support_zones: {
                    let mut entries = self.support_zone_ids.iter().map(|(&(ship_type, side), ids)|
                        SupportZoneCheckpoint { ship_type, side, ship_ids: ids.clone() }
                    ).collect::<Vec<_>>();
                    entries.sort_unstable_by_key(|entry| (entry.ship_type, entry.side));
                    entries
                },
                mining_obstacle_ids: self.mining_obstacle_ids.clone(),
                nearby_asteroids_by_ship: self.nearby_asteroids_by_ship.clone(),
                asteroid_ship_contacts_consumed: self.asteroid_ship_contacts_consumed.clone(),
                asteroid_navigation_refresh: self.asteroid_navigation_refresh.clone(),
                pending_asteroid_navigation_refresh:
                    self.pending_asteroid_navigation_refresh.clone(),
                asteroid_border_states: self.asteroid_border_states.clone(),
                nearby_asteroid_pairs: self.nearby_asteroid_pairs.clone(),
                static_navigation_revision: self.static_navigation_revision,
                moving_static_navigation_obstacles: self.moving_static_navigation_obstacles,
                pending_contacts: self.pending_contacts.clone(),
                processing_contacts: self.processing_contacts.clone(),
                pending_obstacle_contacts: self.pending_obstacle_contacts.clone(),
                processing_obstacle_contacts: self.processing_obstacle_contacts.clone(),
                processed_this_tick: self.processed_this_tick.clone(),
                processed_obstacles_this_tick: self.processed_obstacles_this_tick.clone(),
                events: self.events.clone(),
            },
            game_specials: CombatWorldGameSpecialsCheckpoint {
                strikers: self.game_strikers.clone(),
                scouts: self.game_scout_runtime.clone(),
                pending_player_scout_beacons: self.pending_player_scout_beacons.clone(),
                drone_carriers: self.drone_carriers.clone(),
                barges: self.game_barge_charges.clone(),
                barge_config: self.game_barge_player_config.clone(),
                pending_player_barge_charges: self.pending_player_barge_charges.clone(),
                barge_charge_hits: self.barge_charge_hits.clone(),
                healers: self.healing_hive_by_ship.clone(),
                healing_slots: self.healing_slots_used_by_hive.clone(),
                healing_cascade_kills: self.game_healing_cascade_kills,
                warp_sessions: self.game_warp_gate_sessions.clone(),
                warp_by_ship: self.game_warp_gate_by_ship.clone(),
                pending_warps: self.pending_game_warps.clone(),
                bomb_weapon_by_ship: self.game_bomb_weapon_by_ship.clone(),
                fire_barge_powers: self.fire_barge_bomb_powers.clone(),
                pending_fire_barges: self.pending_game_fire_barges.clone(),
                bomb_measurements: self.game_bomb_measurements,
                barge_measurements: self.game_barge_measurements,
                tracked_order_measurements: self.tracked_order_measurements,
                map_border_measurements: self.map_border_measurements,
            },
            discovery: Some(self.discovery.clone()),
            navigation: Some(self.navigation_requests.checkpoint()),
            damage: Some(self.reservations.checkpoint()),
            shot_outcomes: Some(self.shot_outcomes.checkpoint()),
        }
    }

    /// Stage actual physics and source-owned ship/MapObject/reinforcement
    /// state together. No fresh spawns, damage or gameplay events occur;
    /// mismatched immutable scene slots reject the entire recovery.
    /// No live field changes until every component has been prepared.
    pub fn prepare_recovery_owners(
        &self, mut snapshot: CombatWorldRecoveryOwnersCheckpoint,
    ) -> Result<CombatWorldRecoveryPrepared, CombatWorldError> {
        if snapshot.schema_version != 19 {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        if snapshot.surrendered_side.is_some_and(|side| !(1..=2).contains(&side)) ||
            snapshot.level_geometry != self.level_geometry ||
            snapshot.lethal_map_borders && snapshot.constrain_map_borders ||
            snapshot.extraction.as_ref().zip(self.extraction.as_ref())
                .is_some_and(|(saved, authored)| !saved.valid_recovery(authored)) ||
            snapshot.extraction.is_some() != self.extraction.is_some() ||
            snapshot.vision_live_enemy_sides.iter().any(|&side| side <= 0)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let authored_spawn = self.source_spawn_configuration_checkpoint();
        let recovered_spawn = &snapshot.source_spawn_configuration;
        if recovered_spawn.full_asteroid_stage != authored_spawn.full_asteroid_stage ||
            recovered_spawn.fragments != authored_spawn.fragments {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut physics = self.physics.restored_for_same_geometry(snapshot.physics.take()
            .ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?)?;
        let authored_count = self.authored_ship_recovery.as_ref()
            .map_or(self.ships.len(), |source| source.count);
        // Scene construction installs the immutable authored starting
        // roster. Reinforcements, Queen/Scout children and projectile or
        // asteroid pools append new slots during play. Their exact saved
        // shapes and lifecycle order are already owned by physics.
        if physics.ships().len() != snapshot.ships.len() ||
            snapshot.ships.len() < authored_count ||
            physics.projectiles().len() != snapshot.projectiles.len() ||
            physics.obstacles().len() != snapshot.obstacles.len() ||
            physics.ships().iter().zip(&snapshot.ships)
                .any(|(body, ship)| body.id != ship.entity_id) ||
            // Only the originally constructed source hulls have a
            // reference geometry here. Runtime offspring are validated
            // from the same saved physical slots and spawn metadata.
            physics.ships().iter().zip(&self.physics.ships()[..authored_count])
                .any(|(restored, source)|
                    !restored.matches_source_geometry(source)
                ) ||
            physics.projectiles().iter().zip(&snapshot.projectiles)
                .any(|(body, shot)| body.id != shot.entity_id) ||
            physics.obstacles().iter().zip(&snapshot.obstacles)
                .any(|(body, obstacle)| body.id != obstacle.entity_id)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Ship slots are append-only. Terrain slots can be recycled, so
        // validate their authored shapes and prop configuration by entity ID.
        if snapshot.next_entity_id <= 0 ||
            snapshot.ships.iter().zip(&self.ships[..authored_count]).any(|(saved, current)|
                saved.entity_id != current.entity_id ||
                saved.side != current.side ||
                saved.ship_type != current.ship_type
            ) ||
            snapshot.obstacles.iter().enumerate().any(|(index, saved)|
                saved.entity_id <= 0 ||
                self.authored_obstacle_recovery.get(&saved.entity_id).map_or(
                    !matches!(saved.kind, ObstacleKind::CollisionAsteroid | ObstacleKind::AsteroidPiece),
                    |source| saved.kind != source.kind || saved.size_class != source.size_class ||
                        !physics.obstacles()[index].matches_recovery_geometry(&source.geometry),
                ) ||
                saved.vitals.is_some_and(|vitals|
                    vitals.effective_max_health <= 0 ||
                    vitals.original_health <= 0
                )
            ) ||
            snapshot.map_objects.iter().any(|(&id, saved)|
                id <= 0 || id != saved.entity_id ||
                saved.health <= 0 || saved.max_health <= 0 ||
                saved.health > saved.max_health ||
                self.authored_obstacle_recovery.get(&id)
                    .and_then(|source| source.map_object).is_none_or(|current|
                    current.kind != saved.kind ||
                    current.max_health != saved.max_health ||
                    current.fire_tank != saved.fire_tank
                )
            ) ||
            snapshot.range_visible_map_objects.iter().any(|id|
                !snapshot.map_objects.contains_key(id)
            ) ||
            snapshot.range_visible_map_objects_by_side.values().any(|ids|
                ids.iter().any(|id| !snapshot.range_visible_map_objects.contains(id))
            )
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Rebuild the single authoritative all-lifetime ship index. Source
        // ship slots never recycle; dead initial ships and spawned children
        // retain their original slot for commands and damage attribution.
        let mut ship_by_id = HashMap::with_capacity(snapshot.ships.len());
        if snapshot.ships.iter().enumerate().any(|(index, ship)|
            ship.entity_id <= 0 || ship.entity_id >= snapshot.next_entity_id ||
            ship.side <= 0 || !ship.vitals.valid_recovery() ||
            (physics.ships()[index].active && ship.vitals.is_dead()) ||
            ship_by_id.insert(ship.entity_id, index).is_some()
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        if snapshot.extraction.as_ref().and_then(extraction::ExtractionState::delivered_escort)
            .is_some_and(|id| ship_by_id.get(&id).is_none_or(|&index|
                physics.ships()[index].active || !snapshot.ships[index].vitals.is_dead()))
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let live = |id| ship_by_id.get(&id).is_some_and(|&index|
            physics.ships()[index].active && !snapshot.ships[index].vitals.is_dead());
        // Collision profiles are consumed only while the ship has an active
        // asteroid-contact body. Repair older checkpoints that retained them
        // after death, matching the normal retirement boundary below.
        snapshot.movement.collision_profiles.retain(|&id, _| live(id));
        let source_scouts = self.authored_ship_recovery.as_ref()
            .map_or(&self.scout_beacon_specs, |source| &source.scout_beacons);
        if source_scouts.iter().any(|(&id, spec)|
            match recovered_spawn.scout_beacon_specs.get(&id) {
                Some(saved) => saved != spec,
                None => live(id),
            }
        ) || recovered_spawn.scout_beacon_specs.iter().any(
            |(&id, spec)| !spec.valid() ||
                ship_by_id.get(&id).is_none_or(|&index|
                    snapshot.ships[index].ship_type != scout::SCOUT_TYPE
                )
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Active projectile and obstacle lookup keys are derived from the
        // recovered physical slots, not a partially rebuilt live scene.
        let mut projectile_by_id = HashMap::new();
        for (index, body) in physics.projectiles().iter().enumerate() {
            if body.active && projectile_by_id.insert(body.id, index).is_some() {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            }
        }
        let mut obstacle_by_id = HashMap::new();
        for (index, body) in physics.obstacles().iter().enumerate() {
            if body.active && obstacle_by_id.insert(body.id, index).is_some() {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            }
        }
        let removable_walls: HashSet<_> = self.authored_obstacle_recovery.iter()
            .filter(|(id, _)| !snapshot.map_objects.contains_key(*id))
            .filter_map(|(_, source)| source.map_object?.fire_tank?.target_obstacle_id)
            .collect();
        if snapshot.map_objects.keys().any(|id| !obstacle_by_id.contains_key(id)) ||
            obstacle_by_id.iter().any(|(id, &index)|
                snapshot.obstacles[index].kind == ObstacleKind::MapObject &&
                    !snapshot.map_objects.contains_key(id)) ||
            self.authored_obstacle_recovery.iter().any(|(id, source)|
                !obstacle_by_id.contains_key(id) &&
                    (source.kind == ObstacleKind::MapBorder ||
                        source.kind == ObstacleKind::StaticObstacle && !removable_walls.contains(id)))
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Projectile slots are reused at their original dense position.
        // Recover the *behavior*, not only a collider: piercing hit sets,
        // split/fuse timers and authored explosion clips affect future
        // damage. A dangling or invented clip never enters gameplay.
        for shot in &snapshot.projectiles {
            if shot.entity_id <= 0 || shot.power < 0 ||
                shot.source_turret_slot.is_some_and(|slot| slot >= 5) ||
                shot.ignored_ships.iter().any(|&id| id <= 0)
            {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            }
            let behavior_matches = match (&shot.behavior, shot.projectile_type) {
                (ImpactBehavior::Direct, 1 | 2 | 3 | 6 | 7 | 10 | 11) => true,
                (ImpactBehavior::Splitter { .. }, 9) => true,
                (ImpactBehavior::StrikerBomb(fuse), 12) =>
                    fuse.valid_recovery(),
                (ImpactBehavior::Rocket { acceleration_timer, max_speed, .. }, 5) =>
                    acceleration_timer.valid_recovery() &&
                    max_speed.is_finite() && *max_speed >= 0.0,
                (ImpactBehavior::Penetrating(piercing), 4) =>
                    piercing.valid_recovery(PiercingType::PowerShot, shot.power),
                (ImpactBehavior::Beam { piercing, length_scale, .. }, 8) =>
                    piercing.valid_recovery(PiercingType::LaserBeam, shot.power) &&
                    length_scale.is_finite() && *length_scale >= 0.0,
                (ImpactBehavior::Explosion { contacts, timeline }, 13..=15) =>
                    contacts.valid_recovery() &&
                    self.projectile_assets.by_type(shot.projectile_type)
                        .is_some_and(|asset|
                            timeline.valid_recovery(&asset.explosion_events)
                        ),
                _ => false,
            };
            if !behavior_matches {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            }
        }
        let mut free_projectiles = HashSet::new();
        if snapshot.free_projectile_slots.iter().any(|&index|
            index >= physics.projectiles().len() ||
            physics.projectiles()[index].active ||
            !free_projectiles.insert(index)
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut free_obstacles = HashSet::new();
        if snapshot.free_obstacle_slots.iter().any(|&index|
            index >= physics.obstacles().len() ||
            physics.obstacles()[index].active ||
            !free_obstacles.insert(index)
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut reserved = HashSet::new();
        if snapshot.reserved_ship_ids.iter().any(|(&side, ids)|
            side <= 0 || ids.iter().any(|&id|
                id <= 0 || id >= snapshot.next_entity_id ||
                ship_by_id.contains_key(&id) ||
                projectile_by_id.contains_key(&id) ||
                obstacle_by_id.contains_key(&id) ||
                !reserved.insert(id)
            )
        ) ||
            snapshot.ships.iter().any(|ship|
                ship.entity_id >= snapshot.next_entity_id
            ) ||
            physics.projectiles().iter().any(|shot|
                shot.id >= snapshot.next_entity_id
            ) ||
            physics.obstacles().iter().any(|obstacle|
                obstacle.id >= snapshot.next_entity_id
            ) ||
            snapshot.map_objects.keys().any(|&id|
                id >= snapshot.next_entity_id
            )
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Fast side gauges are derived from restored physics plus vitals;
        // do not persist competing counts that could disagree on death.
        let mut live_ships_by_side = HashMap::new();
        let mut live_mobile_ships_by_side = HashMap::new();
        let mut live_ship_total = 0usize;
        for (ship, body) in snapshot.ships.iter().zip(physics.ships()) {
            if body.active && !ship.vitals.is_dead() {
                *live_ships_by_side.entry(ship.side).or_insert(0) += 1;
                live_ship_total += 1;
                if body.motion.mobile {
                    *live_mobile_ships_by_side.entry(ship.side).or_insert(0) += 1;
                }
            }
        }
        // Imported steering and registration indexes must reference
        // authentic dense slots, and every deferred order stays on its
        // original ship. Do not substitute a fresh A* plan at restore.
        if !snapshot.weapon_rank_history.valid_recovery(
            &ship_by_id, snapshot.movement.events.len(),
        ) || snapshot.combat_activity.iter().any(|(&id, timer)|
            !ship_by_id.contains_key(&id) || !timer.valid()
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Older checkpoints may retain combat timers for already retired
        // Queen/Beacon children. They are not live Level entities and must
        // not add work to every later fixed or rendered update.
        snapshot.combat_activity.retain(|&id, _| live(id));
        // Beam ownership, charged clip progress and exact range-contact
        // registration are the mounted weapon's durable game state.
        // These are not reconstructed by making a new policy decision.
        let live_beam_ids: HashSet<i64> = snapshot.projectiles.iter()
            .zip(physics.projectiles())
            .filter_map(|(shot, body)|
                (body.active && shot.projectile_type == 8)
                    .then_some(shot.entity_id)
            ).collect();
        if snapshot.weapons.iter().any(|(&ship_id, weapons)|
            !ship_by_id.contains_key(&ship_id) ||
            !weapons.valid_recovery(&self.projectile_assets) ||
            weapons.turrets.iter().flatten().any(|mount|
                mount.active_beam_projectile_id.is_some_and(|id|
                    !live_beam_ids.contains(&id)
                )
            )
        ) || snapshot.pending_turret_shots.iter().any(|pending|
            !ship_by_id.contains_key(&pending.ship_id) ||
            !pending.valid_recovery(&self.projectile_assets)
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Older checkpoints can retain positive target IDs after the
        // referenced entity was retired. Normalize only those dead target
        // handles; all live aim, cooldown, range and projectile state stays
        // exactly as saved.
        let live_asteroid = |id| obstacle_by_id.get(&id).is_some_and(|&index|
            snapshot.obstacles[index].kind == ObstacleKind::CollisionAsteroid &&
            physics.obstacles()[index].active &&
            snapshot.obstacles[index].vitals
                .is_some_and(|vitals| !vitals.is_dead && vitals.health > 0)
        );
        for weapons in snapshot.weapons.values_mut() {
            if weapons.manual_map_object
                .is_some_and(|id| !snapshot.map_objects.contains_key(&id)) {
                weapons.manual_map_object = None;
            }
            for contacts in &mut weapons.range_contacts {
                contacts.remove_retired(|id| live(id));
            }
            for mount in weapons.turrets.iter_mut().flatten() {
                let Some(automatic) = mount.automatic.as_deref_mut() else { continue };
                if automatic.target.is_some_and(|id| !live(id)) {
                    automatic.target = None;
                }
                if automatic.target_asteroid.is_some_and(|id| !live_asteroid(id)) {
                    automatic.target_asteroid = None;
                }
            }
        }
        // Bomb, Charge and proximity contact memory must continue from
        // the original authored weapon, not a newly generated range.
        let source_special = |id| match &self.authored_ship_recovery {
            Some(source) => source.special_weapons.get(&id).copied(),
            None => self.special_weapons.get(&id).map(|contacts| contacts.source_spec()),
        };
        if snapshot.ships[..authored_count].iter().any(|ship| {
            let id = ship.entity_id;
            live(id) && source_special(id).is_some_and(|source|
                snapshot.special_weapons.get(&id)
                    .is_none_or(|restored| restored.source_spec() != source))
        }) || snapshot.special_weapons.iter().any(|(&ship_id, contacts)| {
                let Some(&index) = ship_by_id.get(&ship_id) else {
                    return true;
                };
                !contacts.valid_recovery(snapshot.ships[index].ship_type) ||
                source_special(ship_id).is_some_and(|source| contacts.source_spec() != source)
            }) ||
            snapshot.special_body_entries.iter().any(|&(owner, target)|
                target <= 0 || !snapshot.special_weapons.contains_key(&owner) ||
                !ship_by_id.contains_key(&target)
            ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let policy = &snapshot.policy;
        if policy.controllers.iter().any(|(&id, controller)|
            !ship_by_id.get(&id).is_some_and(|&index|
                physics.ships()[index].active &&
                !snapshot.ships[index].vitals.is_dead() &&
                controller.valid_recovery(
                    snapshot.ships[index].ship_type, policy.roster_revision,
                )
            ) ||
            matches!(controller.special, Some(
                policy::PolicyShipSpecial::Scout(_),
            )) && !snapshot.source_spawn_configuration.scout_beacon_specs.contains_key(&id)
        ) ||
            policy.decision_seen.iter().any(|&id|
                id == 0 || i64::try_from(id).is_err()
            ) ||
            policy.pending_specials.iter().chain(&policy.pending_mining)
                .chain(&policy.pending_healing).chain(&policy.pending_warp)
                .any(|id| !policy.controllers.contains_key(id))
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Pooled asteroid prototypes are sampled once at Create, not
        // redrawn when an old ID/slot returns to the active Stage pool.
        // Preserve ordered reuse and any delayed collision-retirement
        // timer. The matching immutable catalog must already be loaded.
        let pools = &snapshot.asteroid_pools;
        let active_obstacle_ids: HashSet<i64> = physics.obstacles().iter()
            .filter(|body| body.active).map(|body| body.id).collect();
        let full_valid = |profile: FullAsteroidPrototype| {
            profile.prefab_number > 0 && profile.prefab_number <= 28 &&
            profile.speed >= 2
        };
        let shard_valid = |profile: FragmentPrototype| {
            profile.prefab_number > 0 && profile.prefab_number <= 28 &&
            profile.speed >= 2
        };
        if (!pools.active_full.is_empty() || !pools.pooled_full.is_empty()) &&
            self.full_asteroid_stage.is_none() ||
            (!pools.active_shards.is_empty() || !pools.pooled_shards.is_empty() ||
                !pools.pieces.is_empty() || !pools.pooled_pieces.is_empty() ||
                !pools.pending_breakups.is_empty()) && self.fragmentation.is_none() ||
            pools.active_full.iter().any(|(&id, &profile)|
                !active_obstacle_ids.contains(&id) || !full_valid(profile)
            ) ||
            !pools.full_order.matches_ids(pools.active_full.keys().copied()) ||
            pools.pooled_full.iter().any(|&profile| !full_valid(profile)) ||
            pools.active_shards.iter().any(|(&id, &profile)|
                !active_obstacle_ids.contains(&id) || !shard_valid(profile)
            ) ||
            !pools.shard_order.matches_ids(pools.active_shards.keys().copied()) ||
            pools.pooled_shards.iter().any(|&profile| !shard_valid(profile)) ||
            pools.pooled_pieces.iter().any(|&profile|
                profile.prefab_number == 0 || profile.prefab_number > 18 ||
                profile.speed < 2
            ) ||
            pools.pieces.iter().any(|piece| !piece.valid_recovery()) ||
            !pools.piece_order.matches_ids(pools.pieces.iter()
                .filter(|piece| piece.active).map(|piece| piece.entity_id)) ||
            pools.delayed_kills.iter().any(|(&id, timer)|
                id <= 0 || !active_obstacle_ids.contains(&id) ||
                !timer.valid_recovery()
            ) ||
            pools.pending_plumes.iter().any(|(&id, plume)|
                id <= 0 || !pools.delayed_kills.contains_key(&id) ||
                !plume.timer.valid_recovery() || plume.partner.is_some_and(|partner| partner <= 0) ||
                plume.retired_partner_position.is_some_and(|point| !point.is_finite())
            ) ||
            pools.shard_families.iter().any(|(&id, &parent)|
                id <= 0 || parent <= 0 || !pools.active_shards.contains_key(&id)
            ) ||
            pools.pending_breakups.iter().any(|entry|
                entry.parent_id <= 0 || !entry.position.is_finite() ||
                !entry.angular_velocity_degrees.is_finite()
            ) ||
            pools.expired_asteroid_ids.iter().any(|&id| id <= 0)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut free_pieces = HashSet::new();
        if pools.free_piece_slots.iter().any(|&index|
            index >= pools.pieces.len() || pools.pieces[index].active ||
            !free_pieces.insert(index)
        ) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Queen waves use authored immutable templates, never serialized
        // new copies of assets. Both delayed waves and their source
        // registration order survive a native game/headless restart.
        let source_queens = self.authored_ship_recovery.as_ref()
            .map_or(&self.game_queens, |source| &source.queens);
        if source_queens.keys().any(|&id| live(id) && !snapshot.queens.contains_key(&id)) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut game_queens = BTreeMap::new();
        for (&queen_id, saved) in &snapshot.queens {
            if !ship_by_id.contains_key(&queen_id) ||
                snapshot.ships[ship_by_id[&queen_id]].ship_type != queen::QUEEN_TYPE {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            }
            // Initial Queens must match their loaded authored source.
            // Deferred Queens have no startup runtime: their saved
            // immutable minion template is validated and reused.
            let recovered = if let Some(authored) = source_queens.get(&queen_id) {
                authored.prepare_restore(saved)
            } else {
                QueenRuntime::restore_deferred_source(saved)
            }.ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?;
            game_queens.insert(queen_id, recovered);
        }
        // Checkpoints written before immediate Queen retirement could
        // still contain orphaned timer/coroutine state. Those old waves
        // must not resume after an already-dead physical Queen is restored.
        game_queens.retain(|&id, _| {
            let index = ship_by_id[&id];
            physics.ships()[index].active &&
                !snapshot.ships[index].vitals.is_dead()
        });
        if snapshot.queen_measurements.max_concurrent_waves <
            game_queens.values().map(|queen|
                queen.active_wave_count()
            ).max().unwrap_or(0)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let movement = &snapshot.movement;
        let registered_ship = |id: i64| {
            id > 0 && ship_by_id.contains_key(&id)
        };
        if movement.movement_refresh_phase >= 10 || movement.steering.iter().any(|(&id, steer)|
            !registered_ship(id) || !steer.valid_recovery()
        ) ||
            movement.point_orders_pending.iter().any(|(&id, order)|
                !registered_ship(id) || !order.valid()
            ) ||
            movement.point_orders_latest.iter().any(|(&id, order)|
                !registered_ship(id) || !order.valid()
            ) ||
            movement.ship_bounds_overrides.iter().any(|&id| !registered_ship(id)) ||
            // A checkpoint cannot enable or silently disable a source
            // lethal wall. Compare its live physical identity to the
            // original scene, accounting for destroyed Fire Tank barriers.
            movement.lethal_static_obstacle_ids != self.authored_obstacle_recovery
                .iter().filter_map(|(&id, source)|
                    (source.lethal && obstacle_by_id.contains_key(&id)).then_some(id))
                .collect::<HashSet<_>>() ||
            movement.static_stay_counts.iter().any(|(&id, &count)|
                count >= 25 ||
                !obstacle_by_id.get(&id).is_some_and(|&index|
                    snapshot.obstacles[index].kind == ObstacleKind::StaticObstacle)
            ) ||
            movement.collision_profiles.iter().any(|(&id, profile)|
                !registered_ship(id) || !profile.valid()
            ) ||
            movement.original_ship_health.iter().any(|(&id, &value)|
                !registered_ship(id) || value <= 0
            ) ||
            movement.fleet_ids.iter().any(|(&id, &fleet)| !registered_ship(id) || fleet == 0) ||
            movement.beacon_parent_by_id.iter().any(|(&beacon, &parent)|
                !registered_ship(beacon) || !registered_ship(parent) ||
                snapshot.ships[ship_by_id[&beacon]].ship_type != 1 ||
                snapshot.ships[ship_by_id[&beacon]].side !=
                    snapshot.ships[ship_by_id[&parent]].side
            ) ||
            movement.target_front_offsets.iter().any(|(&id, &offset)|
                !registered_ship(id) || !offset.is_finite()
            ) ||
            movement.support_zones.windows(2).any(|pair|
                (pair[0].ship_type, pair[0].side) >=
                    (pair[1].ship_type, pair[1].side)
            ) ||
            movement.support_zones.iter().any(|entry|
                entry.side <= 0 ||
                entry.ship_ids.windows(2).any(|pair| pair[0] >= pair[1]) ||
                entry.ship_ids.iter().any(|id|
                    !registered_ship(*id) ||
                    snapshot.ships[ship_by_id[id]].ship_type != entry.ship_type ||
                    snapshot.ships[ship_by_id[id]].side != entry.side
                )
            ) ||
            movement.asteroid_navigation_refresh.iter().any(|(&id, timer)|
                !registered_ship(id) || !timer.valid_recovery()
            ) ||
            movement.pending_asteroid_navigation_refresh.iter().any(|id|
                !movement.asteroid_navigation_refresh.contains_key(id)
            ) ||
            movement.nearby_asteroids_by_ship.keys().any(|id| !registered_ship(*id)) ||
            movement.asteroid_ship_contacts_consumed.iter().any(|&(ship, asteroid)|
                !registered_ship(ship) || !movement.nearby_asteroids_by_ship.get(&ship)
                    .is_some_and(|nearby| nearby.contains(&asteroid))
            ) ||
            movement.pending_contacts.iter().chain(&movement.processing_contacts).any(|pair|
                pair.ship_id <= 0 || pair.projectile_id <= 0
            ) ||
            movement.pending_contacts.len() > MAX_PENDING_CONTACTS ||
            movement.processing_contacts.len() > MAX_PENDING_CONTACTS ||
            movement.pending_obstacle_contacts.iter().chain(
                &movement.processing_obstacle_contacts,
            ).any(|pair| pair.projectile_id <= 0 || pair.obstacle_id <= 0) ||
            movement.pending_obstacle_contacts.len() > MAX_PENDING_CONTACTS ||
            movement.processing_obstacle_contacts.len() > MAX_PENDING_CONTACTS
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        // Command-owned timers and capability reservations belong to the
        // exact recovered source ship identities; they must not migrate
        // to a reused slot or independently inferred nearby hull.
        let specials = &snapshot.game_specials;
        let mut pending_warp_ships = HashSet::with_capacity(specials.pending_warps.len());
        let has_ship_type = |id: i64, kind: u8| {
            ship_by_id.get(&id).is_some_and(|&index|
                snapshot.ships[index].ship_type == kind &&
                !snapshot.ships[index].vitals.is_dead() &&
                physics.ships()[index].active
            )
        };
        if specials.strikers.iter().any(|(&id, state)|
            !has_ship_type(id, 19) || !state.carrier.valid() ||
            !state.reload_timer.valid_recovery() ||
            state.carrier.carrier_id.is_some_and(|carrier|
                carrier == id || !ship_by_id.contains_key(&carrier)
            )
        ) ||
            specials.scouts.iter().any(|(&id, state)|
                !has_ship_type(id, 18) ||
                !state.remaining_cooldown.is_finite() ||
                state.remaining_cooldown < 0.0
            ) ||
            specials.barges.iter().any(|(&id, state)|
                !has_ship_type(id, 0) ||
                !(1..=4).contains(&state.phase) ||
                !state.elapsed.is_finite() || state.elapsed < 0.0 ||
                !state.map_bounds.min.is_finite() ||
                !state.map_bounds.max.is_finite() ||
                state.map_bounds.min.x > state.map_bounds.max.x ||
                state.map_bounds.min.y > state.map_bounds.max.y ||
                state.power < 0 ||
                (state.waiting_for_new_charge &&
                    !specials.barge_config.contains_key(&id)) ||
                state.command_outcome_id.is_some_and(|outcome| outcome <= 0)
            ) ||
            specials.barge_config.iter().any(|(&id, &(power, _))|
                !has_ship_type(id, 0) || power < 0
            ) ||
            specials.healers.iter().any(|(&ship, &(hive, _))|
                !ship_by_id.contains_key(&ship) ||
                !has_ship_type(hive, BEEHIVE_TYPE) ||
                snapshot.ships[ship_by_id[&ship]].side !=
                    snapshot.ships[ship_by_id[&hive]].side
            ) ||
            specials.healing_slots.iter().any(|(&hive, &used)|
                !has_ship_type(hive, BEEHIVE_TYPE) || used == 0 || used > 4 ||
                specials.healers.values().filter(|&&(owner, _)| owner == hive).count()
                    != usize::from(used)
            ) ||
            specials.healers.values().any(|&(hive, _)|
                !specials.healing_slots.contains_key(&hive)
            ) ||
            specials.warp_sessions.iter().any(|(&gate, session)|
                !has_ship_type(gate, WARP_GATE_TYPE) ||
                !session.valid_recovery(gate, &specials.warp_by_ship)
            ) ||
            specials.warp_by_ship.iter().any(|(&ship, &gate)|
                !ship_by_id.contains_key(&ship) ||
                !specials.warp_sessions.get(&gate)
                    .is_some_and(|session| session.contains_participant(ship))
            ) ||
            specials.pending_warps.iter().any(|&(ship, gate)|
                !pending_warp_ships.insert(ship) || specials.warp_by_ship.get(&ship) != Some(&gate) ||
                !specials.warp_sessions.get(&gate)
                    .is_some_and(|session| session.contains_committed(ship))
            ) || specials.warp_sessions.values().map(|session| session.committed_count()).sum::<usize>()
                != specials.pending_warps.len() ||
            specials.pending_player_scout_beacons.iter().any(|&id|
                !has_ship_type(id, 18) || !specials.scouts.contains_key(&id)
            ) ||
            specials.pending_player_barge_charges.iter().any(|&id|
                !has_ship_type(id, 0) || !specials.barge_config.contains_key(&id)
            ) ||
            specials.bomb_weapon_by_ship.iter().any(|(&ship, &weapon)|
                !ship_by_id.contains_key(&ship) || weapon <= 0
            ) ||
            specials.fire_barge_powers.iter().any(|(&ship, &power)|
                !ship_by_id.contains_key(&ship) || power < 0
            ) ||
            specials.pending_fire_barges.iter().any(|&(id, outcome)|
                !ship_by_id.contains_key(&id) ||
                outcome.is_some_and(|value| value <= 0)
            )
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let mut discovery = LevelDiscovery::new();
        discovery.restore_checkpoint(snapshot.discovery.take()
            .ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?)
            .map_err(|_| CombatWorldError::InvalidRecoveryCheckpoint)?;
        let mut reservations = DamageReservations::new();
        reservations.restore_checkpoint(snapshot.damage.take()
            .ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?)
            .map_err(|_| CombatWorldError::InvalidRecoveryCheckpoint)?;
        let mut outcomes = ProjectileOutcomeTracker::default();
        outcomes.restore_checkpoint(snapshot.shot_outcomes.take()
            .ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?)
            .map_err(|_| CombatWorldError::InvalidRecoveryCheckpoint)?;
        outcomes.validate_active_projectiles(physics.projectiles())
            .map_err(|_| CombatWorldError::InvalidRecoveryCheckpoint)?;
        // These lookup maps are part of the other authored CombatWorld
        // gameplay state. Never apply the physical owner bundle to a world
        // whose ship/shot slot identities have not first been recovered.
        if ship_by_id.len() != physics.ships().len() ||
            projectile_by_id.len() != physics.active_projectile_indices().len() ||
            obstacle_by_id.len() != physics.active_obstacle_indices().len() ||
            physics.ships().iter().any(|body|
                body.id <= 0 || body.id >= snapshot.next_entity_id) ||
            physics.projectiles().iter().any(|body|
                body.id <= 0 || body.id >= snapshot.next_entity_id) ||
            physics.obstacles().iter().any(|body|
                body.id <= 0 || body.id >= snapshot.next_entity_id) ||
            physics.ships().iter().enumerate().any(|(index, body)|
                ship_by_id.get(&body.id) != Some(&index)) ||
            physics.projectiles().iter().enumerate().any(|(index, body)|
                (projectile_by_id.get(&body.id) == Some(&index)) != body.active) ||
            physics.obstacles().iter().enumerate().any(|(index, body)|
                (obstacle_by_id.get(&body.id) == Some(&index)) != body.active)
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let level_geometry = snapshot.level_geometry;
        let recovered_body = |ship_id| {
            let &index = ship_by_id.get(&ship_id)?;
            let body = &physics.ships()[index];
            body.active.then_some(body)
        };
        let mut navigation = NavigationRequests::new();
        let movement = &mut snapshot.movement;
        navigation.restore_checkpoint_with_point_orders(
            snapshot.navigation.take().ok_or(CombatWorldError::InvalidRecoveryCheckpoint)?,
            |ship_id| recovered_body(ship_id).map(|body| Self::navigation_start_position(body, level_geometry)),
            |request| {
                let Some(mut order) = movement.point_orders_latest.get(&request.ship_id).copied()
                    else { return false; };
                let destination = if movement.ship_bounds_overrides.contains(&request.ship_id) {
                    order.destination
                } else {
                    order.bounded_destination()
                };
                if recovered_body(request.ship_id).is_none() ||
                    !request.matches_destination(destination, order.ship_clearance)
                {
                    return false;
                }
                // A newer order deferred by a charge still takes priority.
                order.newly_found_obstacle = false;
                movement.point_orders_pending.entry(request.ship_id).or_insert(order);
                true
            },
        )?;

        // Older checkpoints have no mining sprite identity. Reuse the
        // source scene's identity only when the same entity and authored
        // geometry are present; saved gameplay and collider state remain
        // authoritative for runtime-created or recycled obstacles.
        for (body, obstacle) in physics.obstacles_mut().iter_mut().zip(&snapshot.obstacles) {
            if obstacle.kind != ObstacleKind::MiningAsteroid ||
                body.source_mining_prefab_number.is_some() { continue; }
            let Some(&source_index) = self.obstacle_by_id.get(&body.id) else { continue };
            let source = &self.physics.obstacles()[source_index];
            if self.obstacles[source_index].kind == ObstacleKind::MiningAsteroid &&
                body.matches_recovery_geometry(&source.recovery_geometry()) {
                body.source_mining_prefab_number = source.source_mining_prefab_number;
            }
        }
        Ok(CombatWorldRecoveryPrepared {
            snapshot, physics, discovery, navigation, reservations, outcomes,
            game_queens, live_ships_by_side, live_mobile_ships_by_side,
            live_ship_total, projectile_by_id, obstacle_by_id,
            ship_by_id,
        })
    }

    /// Infallible owner installation after all enclosing Level checkpoints
    /// have successfully completed their independent preflight.
    pub fn commit_recovery_owners(
        &mut self, prepared: CombatWorldRecoveryPrepared,
    ) {
        let CombatWorldRecoveryPrepared {
            snapshot, physics, discovery, navigation, reservations, outcomes,
            game_queens, live_ships_by_side, live_mobile_ships_by_side,
            live_ship_total, projectile_by_id, obstacle_by_id,
            ship_by_id,
        } = prepared;
        self.reserved_entity_ids.clear();
        self.physics = physics;
        self.next_entity_id = snapshot.next_entity_id;
        self.reconcile_shared_entity_frontier(snapshot.next_entity_id);
        self.ships = snapshot.ships;
        self.ship_by_id = ship_by_id;
        self.scout_beacon_specs = snapshot.source_spawn_configuration.scout_beacon_specs;
        self.projectiles = snapshot.projectiles;
        self.projectile_by_id = projectile_by_id;
        self.free_projectile_slots = snapshot.free_projectile_slots;
        self.projectile_slot_reuses = snapshot.projectile_slot_reuses;
        self.obstacles = snapshot.obstacles;
        self.free_obstacle_slots = snapshot.free_obstacle_slots;
        self.obstacle_slot_reuses = snapshot.obstacle_slot_reuses;
        self.obstacle_by_id = obstacle_by_id;
        self.map_objects = snapshot.map_objects;
        self.range_visible_map_objects = snapshot.range_visible_map_objects;
        self.range_visible_map_objects_by_side = snapshot.range_visible_map_objects_by_side;
        self.reserved_ship_ids = snapshot.reserved_ship_ids;
        self.game_queens = game_queens;
        self.queen_spawn_measurements = snapshot.queen_measurements;
        self.queen_spawn_ids.clear();
        self.ship_weapons = snapshot.weapons;
        self.armed_weapon_ships = self.ship_weapons.iter()
            .filter_map(|(&id, runtime)|
                runtime.turrets.iter().any(Option::is_some).then_some(id))
            .collect();
        self.special_weapons = snapshot.special_weapons;
        // Older compatible checkpoints may include historical dead
        // special contacts. Prune them once during recovery instead of
        // carrying them into every future simulation step.
        let slots = &self.ship_by_id;
        let bodies = self.physics.ships();
        let ships = &self.ships;
        self.special_weapons.retain(|&id, _| slots.get(&id).is_some_and(|&index|
            bodies[index].active && !ships[index].vitals.is_dead()));
        self.level_geometry = snapshot.level_geometry;
        self.extraction = snapshot.extraction;
        self.shots_harmless = snapshot.shots_harmless;
        self.frozen_after_elimination = snapshot.frozen_after_elimination;
        self.surrendered_side = snapshot.surrendered_side;
        self.lethal_map_borders = snapshot.lethal_map_borders;
        self.constrain_map_borders = snapshot.constrain_map_borders;
        self.vision_live_enemy_sides = snapshot.vision_live_enemy_sides;
        self.vision_measurements = snapshot.vision_measurements;
        self.special_body_entries = snapshot.special_body_entries;
        self.special_body_entries.retain(|&(owner, target)|
            self.special_weapons.contains_key(&owner) &&
            self.ship_by_id.get(&target).is_some_and(|&index|
                self.physics.ships()[index].active && !self.ships[index].vitals.is_dead()));
        self.special_weapon_measurements = snapshot.special_weapon_measurements;
        self.pending_turret_shots = snapshot.pending_turret_shots;
        self.pending_weapon_range_exits = snapshot.pending_weapon_range_exits;
        let policy = snapshot.policy;
        self.policy_roster_revision = policy.roster_revision;
        self.policy_ship_runtime = policy.controllers;
        self.policy_capability_owners = self.policy_ship_runtime.iter()
            .filter_map(|(&id, owner)|
                (owner.mining.is_some() || owner.healing.is_some()).then_some(id))
            .collect();
        self.policy_decision_seen = policy.decision_seen;
        self.policy_pending_ship_specials = policy.pending_specials;
        self.policy_pending_mining = policy.pending_mining;
        self.policy_pending_healing = policy.pending_healing;
        self.policy_pending_warp = policy.pending_warp;
        self.policy_special_measurements = policy.special_measurements;
        self.weapon_rank_history = snapshot.weapon_rank_history;
        self.combat_activity = snapshot.combat_activity;
        self.restore_combat_activity_index();
        self.automatic_weapon_measurements = snapshot.automatic_weapon_measurements;
        let pools = snapshot.asteroid_pools;
        self.active_full_asteroid_profiles = pools.active_full;
        self.full_asteroid_profile_order = pools.full_order;
        self.pooled_full_asteroid_profiles = pools.pooled_full;
        self.full_asteroid_pool_work = pools.full_work;
        self.active_shard_prototypes = pools.active_shards;
        self.shard_profile_order = pools.shard_order;
        self.pooled_shard_prototypes = pools.pooled_shards;
        self.asteroid_shard_family = pools.shard_families;
        self.pieces = pools.pieces;
        self.active_piece_slots = self.pieces.iter().enumerate()
            .filter_map(|(index, piece)| piece.active.then_some(index))
            .collect();
        self.piece_profile_order = pools.piece_order;
        self.free_piece_slots = pools.free_piece_slots;
        self.pooled_piece_prototypes = pools.pooled_pieces;
        self.fragment_pool_work = pools.fragment_work;
        self.asteroid_delayed_kills = pools.delayed_kills;
        self.asteroid_pending_plumes = pools.pending_plumes;
        self.pending_asteroid_breakups = pools.pending_breakups;
        self.expired_asteroid_ids = pools.expired_asteroid_ids;
        let movement = snapshot.movement;
        let mut steering = movement.steering;
        // Older saves omit clearance. Fresh scene setup supplies it for
        // ships already constructed at the start of this Level.
        for (&id, controller) in &mut steering {
            if controller.path_clearance.is_none() {
                controller.path_clearance = self.game_ship_steering.get(&id)
                    .and_then(|authored| authored.path_clearance);
            }
        }
        self.game_ship_steering = steering;
        self.movement_refresh_phase = movement.movement_refresh_phase;
        self.game_pursuits.clear();
        self.game_match_speeds.clear();
        self.pending_game_point_orders = movement.point_orders_pending;
        self.latest_game_point_orders = movement.point_orders_latest;
        self.ship_bounds_overrides = movement.ship_bounds_overrides;
        self.lethal_static_obstacle_ids = movement.lethal_static_obstacle_ids;
        self.static_stay_counts = movement.static_stay_counts;
        self.ship_collision_profiles = movement.collision_profiles;
        self.authored_original_ship_health = movement.original_ship_health;
        self.fleet_id_by_ship = movement.fleet_ids;
        self.beacon_parent_by_id = movement.beacon_parent_by_id;
        self.ship_target_front_offsets = movement.target_front_offsets;
        self.support_zone_ids = movement.support_zones.into_iter().map(|entry|
            ((entry.ship_type, entry.side), entry.ship_ids)
        ).collect();
        self.mining_obstacle_ids = movement.mining_obstacle_ids;
        self.nearby_asteroids_by_ship = movement.nearby_asteroids_by_ship;
        self.asteroid_ship_contacts_consumed = movement.asteroid_ship_contacts_consumed;
        self.asteroid_navigation_refresh = movement.asteroid_navigation_refresh;
        self.pending_asteroid_navigation_refresh =
            movement.pending_asteroid_navigation_refresh;
        self.asteroid_border_states = movement.asteroid_border_states;
        self.nearby_asteroid_pairs = movement.nearby_asteroid_pairs;
        self.static_navigation_revision = movement.static_navigation_revision;
        self.navigation_recovery_generation = self.navigation_recovery_generation.wrapping_add(1);
        self.navigation_geometry_epoch = self.navigation_geometry_epoch.wrapping_add(1);
        self.moving_static_navigation_obstacles = movement.moving_static_navigation_obstacles;
        self.pending_contacts = movement.pending_contacts;
        self.processing_contacts = movement.processing_contacts;
        self.pending_obstacle_contacts = movement.pending_obstacle_contacts;
        self.processing_obstacle_contacts = movement.processing_obstacle_contacts;
        self.processed_this_tick = movement.processed_this_tick;
        self.processed_obstacles_this_tick = movement.processed_obstacles_this_tick;
        self.events = movement.events;
        let special = snapshot.game_specials;
        self.game_strikers = special.strikers;
        self.game_scout_runtime = special.scouts;
        self.pending_player_scout_beacons = special.pending_player_scout_beacons;
        self.drone_carriers = special.drone_carriers;
        self.game_barge_charges = special.barges;
        self.game_barge_player_config = special.barge_config;
        self.pending_player_barge_charges = special.pending_player_barge_charges;
        self.barge_charge_hits = special.barge_charge_hits;
        self.barge_charge_hit_victims_by_ship.clear();
        for &(attacker, victim) in &self.barge_charge_hits {
            self.barge_charge_hit_victims_by_ship.entry(attacker)
                .or_default().push(victim);
        }
        self.healing_hive_by_ship = special.healers;
        self.healing_slots_used_by_hive = special.healing_slots;
        self.game_healing_cascade_kills = special.healing_cascade_kills;
        self.game_warp_gate_sessions = special.warp_sessions;
        self.game_warp_gate_by_ship = special.warp_by_ship;
        self.pending_game_warps = special.pending_warps;
        self.game_bomb_weapon_by_ship = special.bomb_weapon_by_ship;
        self.fire_barge_bomb_powers = special.fire_barge_powers;
        // This is a transient fixed-step snapshot, not durable combat state.
        self.game_fire_barge_command_outcomes.clear();
        // Old valid checkpoints may include a Fire Barge's historical
        // damage configuration. Its explosion was already instantiated
        // at the original death boundary; only live ship power is needed.
        let slots = &self.ship_by_id;
        let ships = &self.ships;
        let bodies = self.physics.ships();
        self.fire_barge_bomb_powers.retain(|&id, _|
            slots.get(&id).is_some_and(|&index|
                bodies[index].active && !ships[index].vitals.is_dead()));
        self.pending_game_fire_barges = special.pending_fire_barges;
        self.game_bomb_measurements = special.bomb_measurements;
        self.game_barge_measurements = special.barge_measurements;
        self.tracked_order_measurements = special.tracked_order_measurements;
        self.map_border_measurements = special.map_border_measurements;
        self.live_ships_by_side = live_ships_by_side;
        self.live_mobile_ships_by_side = live_mobile_ships_by_side;
        self.live_ship_total = live_ship_total;
        self.discovery = discovery;
        self.navigation_requests = navigation;
        self.reservations = reservations;
        self.shot_outcomes = outcomes;
    }

    /// Standalone combat resume uses the same staged transaction as
    /// game, evaluation and training Level recovery.
    pub fn restore_recovery_owners(
        &mut self, snapshot: CombatWorldRecoveryOwnersCheckpoint,
    ) -> Result<(), CombatWorldError> {
        let prepared = self.prepare_recovery_owners(snapshot)?;
        self.commit_recovery_owners(prepared);
        Ok(())
    }

    pub fn physics(&self) -> &KinematicPhysics { &self.physics }
    pub fn events(&self) -> &[CombatEvent] { &self.events }
    pub fn ships(&self) -> &[CombatShip] { &self.ships }

    /// Queue an authenticated surrender for the next fixed boundary.
    /// Never kill hulls in the input dispatcher: the following tick would
    /// erase their events before the roster, rewards and career consumers.
    pub fn request_player_surrender(&mut self, side: i32) -> bool {
        if !(1..=2).contains(&side) || self.frozen_after_elimination ||
            self.surrendered_side.is_some() {
            return false;
        }
        self.surrendered_side = Some(side);
        true
    }

    pub fn surrendered_side(&self) -> Option<i32> { self.surrendered_side }

    pub fn map_object(&self, entity_id: i64) -> Option<&CombatMapObject> {
        self.map_objects.get(&entity_id)
    }
    pub fn map_object_count(&self) -> usize { self.map_objects.len() }

    /// Live MapObjects in at least one active authored weapon trigger.
    pub fn range_visible_map_object_ids(&self) -> &HashSet<i64> {
        &self.range_visible_map_objects
    }

    /// A remote commander sees only the MapObject range-trigger status
    /// generated by their faction's physical weapons. The ordinary local
    /// client retains its authored global union above.
    pub fn range_visible_map_objects_for_side(&self, side: i32) -> Option<&HashSet<i64>> {
        self.range_visible_map_objects_by_side.get(&side)
    }
    /// Learned faction vision belongs to this Level's game state. Sight
    /// events must be validated by the authoritative vision detector before
    /// insertion, and removed entities retired via Level teardown.
    pub fn discovery(&self) -> &LevelDiscovery { &self.discovery }
    pub fn discovery_mut(&mut self) -> &mut LevelDiscovery { &mut self.discovery }

    /// Cumulative world-local vision cost since spawn/reset. Read it at the
    /// existing dashboard reporting cadence; the hot sweep only increments
    /// integer counters and retains observer-validation scratch memory.
    pub fn vision_measurements(&self) -> VisionSweepCounts {
        self.vision_measurements
    }

    /// Source GameState.HasLiveEnemyVisibleToHiveMind. Unlike learned enemy
    /// sightings, this transient flag is reset on each successful refresh.
    pub fn has_live_enemy_visible_to_hivemind(&self, side: i32) -> bool {
        self.vision_live_enemy_sides.contains(&side)
    }

    /// Unity's GameState.RecordHiveMindSighting is the sole transition from
    /// a verified observer->target contact into faction-wide learned ship
    /// memory. Call ONLY after the authoritative vision collider/geometric
    /// detector establishes that sighting. The caller supplies whether the
    /// observer is currently registered as a Hive Mind ship and whether
    /// RL ship setup suppresses learning.
    ///
    /// Returns true only for the first side-wide discovery; repeated
    /// observations from this or any other observer are not new rewards.
    /// Exiting range or an observer dying MUST NOT clear this memory.
    pub fn record_hivemind_ship_sighting(
        &mut self,
        observer_id: i64,
        spotted_id: i64,
        observer_registered: bool,
        setup_suppressed: bool,
    ) -> bool {
        if !observer_registered || setup_suppressed || observer_id == spotted_id {
            return false;
        }
        let Some(observer) = self.ship(observer_id) else { return false; };
        let Some(spotted) = self.ship(spotted_id) else { return false; };
        let side = observer.side;
        if side <= 0 || side == spotted.side ||
            observer.vitals.is_dead() || spotted.vitals.is_dead() {
            return false;
        }
        if !self.ship_body(observer_id).is_some_and(|body| body.active) ||
            !self.ship_body(spotted_id).is_some_and(|body| body.active) {
            return false;
        }
        self.discovery.record(side, DiscoveryKind::Ship, spotted_id)
            .unwrap_or(false)
    }

    /// O(1) live ship lookup through the world's canonical entity index.
    /// Squad commands must not scan all world ships for every formation
    /// member on each scaled tick.
    pub fn ship(&self, entity_id: i64) -> Option<&CombatShip> {
        let &index = self.ship_by_id.get(&entity_id)?;
        self.ships.get(index)
    }

    /// The Level supplies source Ship.OriginalHealth at setup. This is
    /// deliberately not inferred from training-adjusted Ship.MaxHealth.
    pub fn configure_game_ship_original_health(
        &mut self, ship_id: i64, original_health: i32,
    ) -> Result<(), CombatWorldError> {
        if original_health <= 0 || !self.ship(ship_id)
            .is_some_and(|ship| !ship.vitals.is_dead()) ||
            self.authored_original_ship_health.get(&ship_id)
                .is_some_and(|&existing| existing != original_health) {
            return Err(CombatWorldError::InvalidPolicyHealing);
        }
        self.authored_original_ship_health.insert(ship_id, original_health);
        Ok(())
    }

    pub fn game_ship_original_health(&self, ship_id: i64) -> Option<i32> {
        self.authored_original_ship_health.get(&ship_id).copied()
    }

    /// Physics bodies and gameplay ships share the identical dense slot.
    pub fn ship_body(&self, entity_id: i64) -> Option<&ShipBody> {
        let &index = self.ship_by_id.get(&entity_id)?;
        self.physics.ships().get(index)
    }

    /// Read the canonical collider pose by stable obstacle identity. The
    /// presentation layer need not scan the entire battlefield for every
    /// projectile impact, and the lookup does not clone physics state.
    pub fn obstacle_body(&self, entity_id: i64) -> Option<&ObstacleBody> {
        let &index = self.obstacle_by_id.get(&entity_id)?;
        self.physics.obstacles().get(index)
    }

    /// Attach a verified source artwork identity to an existing static hull.
    pub fn set_static_terrain_visual(&mut self, entity_id: i64, visual: u8)
        -> Result<(), CombatWorldError> {
        let &index = self.obstacle_by_id.get(&entity_id).ok_or(CombatWorldError::UnknownObstacle)?;
        if self.obstacles[index].kind != ObstacleKind::StaticObstacle || visual != 1 {
            return Err(CombatWorldError::InvalidObstacle);
        }
        self.physics.obstacles_mut()[index].source_terrain_visual = Some(visual);
        Ok(())
    }

    /// Keep the live source renderer independent from collision geometry.
    /// Imported visuals are immutable once attached and are copied with the
    /// obstacle owner's recovery checkpoint.
    pub fn set_static_obstacle_visual(
        &mut self, entity_id: i64, visual: crate::physics::NativeObstacleVisual,
    ) -> Result<(), CombatWorldError> {
        let &index = self.obstacle_by_id.get(&entity_id)
            .ok_or(CombatWorldError::UnknownObstacle)?;
        if !matches!(self.obstacles[index].kind,
            ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) || !visual.valid()
        {
            return Err(CombatWorldError::InvalidObstacle);
        }
        self.physics.obstacles_mut()[index].source_visual = Some(visual);
        Ok(())
    }

    pub fn obstacle(&self, entity_id: i64) -> Option<&CombatObstacle> {
        let &index = self.obstacle_by_id.get(&entity_id)?;
        self.obstacles.get(index)
    }

    /// Living members include temporary/minion ships, as Unity's RL
    /// training-team cap requires; dead wrappers never occupy a slot.
    pub fn living_ships_on_side(&self, side: i32) -> usize {
        self.live_ships_by_side.get(&side).copied().unwrap_or(0)
    }

    pub fn total_living_ships(&self) -> usize {
        self.live_ship_total
    }

    /// One free slot is recorded when a projectile ends, exactly once, and
    /// consumed when that slot is reused. All other slots are live, so this
    /// avoids scanning the historical projectile pool on every fixed tick.
    /// This is derived from the existing canonical slot lifecycle: no extra
    /// counter or projectile registry is maintained.
    pub fn total_active_projectiles(&self) -> usize {
        self.projectiles.len() - self.free_projectile_slots.len()
    }

    /// Source GameState.IsSideKilled: immobile living targets/minions do
    /// not preserve a side's ability to continue fighting.
    pub fn living_mobile_ships_on_side(&self, side: i32) -> usize {
        self.live_mobile_ships_by_side.get(&side).copied().unwrap_or(0)
    }

    pub fn scout_beacon_parent(&self, beacon_id: i64) -> Option<i64> {
        self.beacon_parent_by_id.get(&beacon_id).copied()
    }

    /// Canonical gameplay fleet identity, if this runtime ship belongs to
    /// an authored fleet ship. Used for source-matched RL entity ordering;
    /// never infer it from the runtime ID or dense storage index.
    pub fn ship_fleet_identity(&self, entity_id: i64) -> Option<i64> {
        self.fleet_id_by_ship.get(&entity_id).copied()
    }

    /// Live rendered ships borrow the EXACT same dense physical bodies and
    /// canonical combat state used by headless simulation. No scene copy,
    /// temporary entity list or display-side collision engine is created.
    pub fn render_ships(&self)
        -> impl Iterator<Item = (&CombatShip, &ShipBody)> + '_
    {
        self.physics.active_ship_indices().iter().filter_map(|&index| {
            let ship = &self.ships[index];
            let body = &self.physics.ships()[index];
            (body.active && !ship.vitals.is_dead()).then_some((ship, body))
        })
    }

    /// Look up one currently active physical projectile without rebuilding
    /// an all-shot presentation index. The same world-owned identity table
    /// backs gameplay hit attribution and client event projection.
    pub fn render_projectile(&self, id: i64)
        -> Option<(&CombatProjectile, &ProjectileBody)>
    {
        let &index = self.projectile_by_id.get(&id)?;
        let shot = self.projectiles.get(index)?;
        let body = self.physics.projectiles().get(index)?;
        (body.active && shot.entity_id == id && body.id == id)
            .then_some((shot, body))
    }

    /// A visual hit can reference a shot already retired this tick.
    /// Return only the exact identity, never a replacement in the same slot.
    pub fn recent_projectile_impact(&self, id: i64) -> Option<(u8, Vec2)> {
        let &index = self.projectile_by_id.get(&id)?;
        let shot = self.projectiles.get(index)?;
        let body = self.physics.projectiles().get(index)?;
        (shot.entity_id == id && body.id == id)
            .then_some((shot.projectile_type, body.motion.position))
    }

    pub fn render_projectiles(&self)
        -> impl Iterator<Item = (&CombatProjectile, &ProjectileBody)> + '_
    {
        self.physics.active_projectile_indices().iter().map(|&index| {
            (&self.projectiles[index], &self.physics.projectiles()[index])
        })
    }

    /// Read a live bomb's transform from the completed target pose.
    /// Detonation hides its sprite while the delayed damage still owns the slot.
    pub fn projectile_display_position(
        &self, shot: &CombatProjectile, body: &ProjectileBody,
    ) -> Option<Vec2> {
        self.projectile_display_pose(shot, body).map(|pose| pose.position)
    }

    pub fn projectile_display_pose(
        &self, shot: &CombatProjectile, body: &ProjectileBody,
    ) -> Option<Pose> {
        match &shot.behavior {
            ImpactBehavior::StrikerBomb(fuse) if fuse.stage() == BombStage::Fuse => {
                let target = self.live_bomb_target_pose(fuse)?;
                Some(Pose {
                    position: target.transform_point(fuse.local_attachment_offset()),
                    rotation_degrees: fuse.local_attachment_rotation().map_or(body.rotation_degrees,
                        |rotation| target.rotation_degrees + rotation),
                })
            }
            ImpactBehavior::StrikerBomb(_) => None,
            _ => Some(Pose { position: body.motion.position, rotation_degrees: body.rotation_degrees }),
        }
    }

    pub fn render_obstacles(&self)
        -> impl Iterator<Item = (&CombatObstacle, &ObstacleBody)> + '_
    {
        self.physics.active_obstacle_indices().iter().filter_map(|&index| {
            let obstacle = &self.obstacles[index];
            let body = &self.physics.obstacles()[index];
            body.active.then_some((obstacle, body))
        })
    }

    pub fn render_asteroid_pieces(&self)
        -> impl Iterator<Item = &AsteroidPieceState> + '_
    {
        self.active_piece_slots.iter().map(|&index| &self.pieces[index])
    }

    pub fn projectiles(&self) -> &[CombatProjectile] { &self.projectiles }
    pub fn reservations(&self) -> &DamageReservations { &self.reservations }
    pub fn obstacles(&self) -> &[CombatObstacle] { &self.obstacles }
    pub fn asteroid_pieces(&self) -> &[AsteroidPieceState] { &self.pieces }

    /// Unity Pathfinder.UpdateDynamicObstacleLayer enumerates live
    /// CollisionAsteroids from Level.State.Obstacles every fixed update.
    /// Deriving this view directly from world ownership avoids retaining
    /// dead asteroid coordinates in a second pathfinder registry. It keeps
    /// zero-health collision asteroids until Kill(false) actually removes
    /// them after the authored 0.35-second delay.
    pub fn dynamic_navigation_asteroids(
        &self,
    ) -> impl Iterator<Item = (i64, &ObstacleBody)> + '_ {
        self.physics.active_obstacle_indices().iter().filter_map(|&index| {
            let obstacle = &self.obstacles[index];
            let body = &self.physics.obstacles()[index];
            (body.active && obstacle.kind == ObstacleKind::CollisionAsteroid &&
                obstacle.live()).then_some((obstacle.entity_id, body))
        })
    }

    /// Revisions track actual admission and retirement of static colliders
    /// in the world-owned registry (including Fire Tank wall destruction).
    /// The physics core has no external mutable obstacle access; animated
    /// static obstacles must still refresh each completed tick.
    pub fn static_navigation_revision(&self) -> u64 {
        self.static_navigation_revision
    }

    pub fn navigation_geometry_epoch(&self) -> u64 { self.navigation_geometry_epoch }

    pub(crate) fn navigation_recovery_generation(&self) -> u64 {
        self.navigation_recovery_generation
    }

    pub fn has_moving_static_navigation_obstacles(&self) -> bool {
        self.moving_static_navigation_obstacles
    }

    /// One shared cache-validity contract for game orders, automatic chase,
    /// scripted queues and synchronous training route searches.
    pub fn static_navigation_needs_refresh(&self, runtime: &NavigationRuntime) -> bool {
        runtime.world_recovery_generation() != self.navigation_recovery_generation ||
        runtime.world_static_revision() != Some(self.static_navigation_revision) ||
            self.moving_static_navigation_obstacles &&
                runtime.world_static_epoch() != Some(self.navigation_geometry_epoch)
    }

    /// Only StaticObstacle participates in Unity's baked static clearance.
    /// MapBorder is excluded: pathfinder grid edges supply the border
    /// clearance cap. Geometry uses the same live ObstacleBody storage as
    /// physics, never a second persistent navigation obstacle list.
    pub fn static_navigation_obstacles(
        &self,
    ) -> impl Iterator<Item = (i64, &ObstacleBody)> + '_ {
        self.physics.active_obstacle_indices().iter().filter_map(|&index| {
            let obstacle = &self.obstacles[index];
            let body = &self.physics.obstacles()[index];
            (body.active && obstacle.kind == ObstacleKind::StaticObstacle)
                .then_some((obstacle.entity_id, body))
        })
    }

    /// A game stage enables authored breakup behavior once, before its
    /// simulation starts. Explicit configuration avoids accidentally using
    /// the RL scene's shard selection for unrelated game modes.
    pub fn configure_asteroid_fragments(
        &mut self,
        config: AsteroidFragmentationConfig,
    ) -> Result<(), CombatWorldError> {
        if !config.settings.valid() ||
            self.fragmentation.is_some() ||
            config.palette.shard_prefabs().iter().any(|&n|
                config.effective_shard_health(n).is_err()) {
            return Err(CombatWorldError::InvalidFragmentationConfiguration);
        }
        self.fragmentation = Some(config);
        Ok(())
    }
    /// Configure the source Stage's actual serialized CollisionAsteroid
    /// prefab palette once. Both the game and training use these same
    /// authentic body shapes; the pool retains each Created speed/profile
    /// until its object is acquired again.
    pub fn configure_full_asteroid_stage(
        &mut self, stage: FullAsteroidStage,
    ) -> Result<(), CombatWorldError> {
        if self.full_asteroid_stage.is_some() || !stage.valid() ||
            stage.prefabs.iter().any(|&id| stage.effective_health(id).is_err()) {
            return Err(CombatWorldError::InvalidFragmentationConfiguration);
        }
        self.full_asteroid_stage = Some(stage);
        Ok(())
    }

    /// Carry the real Stage's pooled asteroid instances into a newly
    /// assembled episode before its initial asteroids are spawned. Profiles
    /// retain their Create-time prefab and speed; the new Level still owns
    /// map-local movement and health settings. Active objects are returned in
    /// their original Stage registry order before the pool's LIFO reuse.
    pub fn inherit_stage_asteroid_pools(
        &mut self, previous: &Self,
    ) -> StageAsteroidPoolCarryover {
        let mut carried = StageAsteroidPoolCarryover::default();
        let full_compatible = self.full_asteroid_stage.as_ref().zip(
            previous.full_asteroid_stage.as_ref(),
        ).is_some_and(|(next, prior)|
            Arc::ptr_eq(&next.catalog, &prior.catalog) &&
            next.prefabs == prior.prefabs &&
            next.settings.asteroid_max_speed_exclusive ==
                prior.settings.asteroid_max_speed_exclusive
        );
        if full_compatible {
            self.full_asteroid_pool_work = previous.full_asteroid_pool_work;
            self.pooled_full_asteroid_profiles
                .extend(previous.pooled_full_asteroid_profiles.iter().copied());
            self.pooled_full_asteroid_profiles
                .extend(previous.full_asteroid_profile_order.ordered_ids()
                    .into_iter().filter_map(|id|
                        previous.active_full_asteroid_profiles.get(&id).copied()));
            carried.full_asteroid_profiles = self.pooled_full_asteroid_profiles.len();
        }

        let fragment_compatible = self.fragmentation.as_ref().zip(
            previous.fragmentation.as_ref(),
        ).is_some_and(|(next, prior)|
            Arc::ptr_eq(&next.catalog, &prior.catalog) &&
            next.palette.shard_prefabs() == prior.palette.shard_prefabs() &&
            next.palette.piece_prefabs() == prior.palette.piece_prefabs() &&
            next.settings.asteroid_max_speed_exclusive ==
                prior.settings.asteroid_max_speed_exclusive
        );
        if fragment_compatible {
            self.fragment_pool_work = previous.fragment_pool_work;
            self.pooled_shard_prototypes
                .extend(previous.pooled_shard_prototypes.iter().copied());
            self.pooled_shard_prototypes
                .extend(previous.shard_profile_order.ordered_ids()
                    .into_iter().filter_map(|id|
                        previous.active_shard_prototypes.get(&id).copied()));

            self.pooled_piece_prototypes
                .extend(previous.pooled_piece_prototypes.iter().copied());
            let active_pieces: HashMap<_, _> = previous.active_piece_slots.iter()
                .map(|&index| {
                    let piece = &previous.pieces[index];
                    (piece.entity_id, piece.prototype)
                }).collect();
            self.pooled_piece_prototypes
                .extend(previous.piece_profile_order.ordered_ids()
                    .into_iter().filter_map(|id| active_pieces.get(&id).copied()));
            carried.shard_profiles = self.pooled_shard_prototypes.len();
            carried.piece_profiles = self.pooled_piece_prototypes.len();
        }
        carried
    }

    pub fn asteroid_fragment_pool_measurements(&self)
        -> AsteroidFragmentPoolMeasurements
    {
        AsteroidFragmentPoolMeasurements {
            active_shards: self.active_shard_prototypes.len(),
            inactive_shards: self.pooled_shard_prototypes.len(),
            active_pieces: self.active_piece_slots.len(),
            inactive_pieces: self.pooled_piece_prototypes.len(),
            created_shard_profiles: self.fragment_pool_work.created_shard_profiles,
            reused_shard_profiles: self.fragment_pool_work.reused_shard_profiles,
            created_piece_profiles: self.fragment_pool_work.created_piece_profiles,
            reused_piece_profiles: self.fragment_pool_work.reused_piece_profiles,
        }
    }

    /// Source Stage.Pool.GetCollisionAsteroidFromPool() followed by Setup.
    /// Recycled profiles keep their original prefab and Create-time speed;
    /// newly created profiles sample from the source Stage's OWN palette.
    /// The physical entity ID is always fresh, independent of reused slots.
    pub fn spawn_next_full_collision_asteroid(
        &mut self, random: &mut RandomStream,
    ) -> Result<(i64, FullAsteroidMotion), CombatWorldError> {
        if self.full_asteroid_stage.is_none() {
            return Err(CombatWorldError::InvalidFragmentationConfiguration);
        }
        // Preflight ID exhaustion before RNG, pool ownership or collider
        // mutation. A failure during setup is returned, not recorded as
        // a fabricated successful asteroid in episode measurements.
        let id = self.reserve_entity_ids(1)?;
        let stage = self.full_asteroid_stage.as_ref()
            .expect("full asteroid stage was checked before reserving");
        let reused = self.pooled_full_asteroid_profiles.last().copied();
        let profile = if let Some(profile) = reused {
            profile
        } else {
            let selected = stage.prefabs[
                random.unity_next(stage.prefabs.len() as u32) as usize
            ];
            create_full_asteroid_prototype(
                &stage.catalog, selected, stage.settings, random,
            ).map_err(|_| CombatWorldError::InvalidObstacle)?
        };
        let effective = stage.effective_health(profile.prefab_number)
            .map_err(|_| CombatWorldError::InvalidObstacle)?;
        let motion = sample_full_asteroid_motion(
            stage.settings, profile, random,
        ).map_err(|_| CombatWorldError::InvalidObstacle)?;
        let catalog = Arc::clone(&stage.catalog);
        self.spawn_collision_asteroid(
            &catalog, profile.prefab_number, id, motion.pose,
            motion.velocity, motion.angular_velocity_degrees, effective,
        )?;
        if reused.is_some() {
            self.pooled_full_asteroid_profiles.pop();
            self.full_asteroid_pool_work.reused_profiles += 1;
        } else {
            self.full_asteroid_pool_work.created_profiles += 1;
        }
        self.active_full_asteroid_profiles.insert(id, profile);
        self.full_asteroid_profile_order.insert(id);
        self.full_asteroid_pool_work.total_destination_draws +=
            u64::from(motion.destination_attempts);
        if !motion.destination_accepted {
            self.full_asteroid_pool_work.exhausted_destination_searches += 1;
        }
        Ok((id, motion))
    }

    pub fn full_asteroid_pool_measurements(&self) -> FullAsteroidPoolMeasurements {
        FullAsteroidPoolMeasurements {
            active: self.active_full_asteroid_profiles.len(),
            inactive: self.pooled_full_asteroid_profiles.len(),
            ..self.full_asteroid_pool_work
        }
    }

    pub fn asteroid_border_state(&self, entity_id: i64) -> Option<AsteroidBorderState> {
        self.asteroid_border_states.get(&entity_id).copied()
    }

    /// Restore the source entry/exit flags before the next physics step.
    pub fn restore_asteroid_border_state(
        &mut self, entity_id: i64, state: AsteroidBorderState,
    ) -> Result<(), CombatWorldError> {
        if !self.obstacle_by_id.get(&entity_id).is_some_and(|&index|
            self.obstacles[index].kind == ObstacleKind::CollisionAsteroid)
        {
            return Err(CombatWorldError::UnknownObstacle);
        }
        let entry = self.asteroid_border_states.get_mut(&entity_id)
            .ok_or(CombatWorldError::UnknownObstacle)?;
        *entry = state;
        Ok(())
    }

    /// Restore a collision plume whose source timer is still active at the
    /// scene boundary. Its timer is independent from the asteroid death timer.
    pub fn restore_asteroid_collision_plume(
        &mut self,
        entity_id: i64,
        length_seconds: f32,
        elapsed_seconds: f32,
        partner: Option<i64>,
        retired_partner_position: Option<Vec2>,
    ) -> Result<(), CombatWorldError> {
        if !self.asteroid_delayed_kills.contains_key(&entity_id) ||
            (length_seconds != 0.15 && length_seconds != 0.25) ||
            !elapsed_seconds.is_finite() || elapsed_seconds < 0.0 ||
            partner.is_some_and(|id| id <= 0) ||
            retired_partner_position.is_some_and(|position| !position.is_finite()) {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let timer = ScaledTimer::from_source_phase(
            length_seconds, elapsed_seconds, false, false,
        ).ok_or(CombatWorldError::InvalidObstacle)?;
        self.asteroid_pending_plumes.insert(entity_id, PendingAsteroidPlume {
            timer, partner, retired_partner_position,
        });
        Ok(())
    }

    /// Includes both dormant slots and live shots. This is measured per
    /// world, so stress runs can distinguish peak concurrency from lifetime
    /// shot count without allocating additional instrumentation buffers.
    pub fn projectile_storage_metrics(&self) -> ProjectileStorageMetrics {
        ProjectileStorageMetrics {
            allocated_slots: self.projectiles.len(),
            active_projectiles: self.total_active_projectiles(),
            slots_reused: self.projectile_slot_reuses,
        }
    }

    pub fn obstacle_storage_metrics(&self) -> ObstacleStorageMetrics {
        ObstacleStorageMetrics {
            allocated_slots: self.obstacles.len(),
            active_obstacles: self.physics.obstacles().iter()
                .filter(|body| body.active).count(),
            slots_reused: self.obstacle_slot_reuses,
        }
    }

    /// The canonical spawn path for game and training. Asset collider
    /// geometry is shared, not reconstructed per world or per spawn.
    pub fn spawn_ship(
        &mut self,
        asset: &ShipAsset,
        entity_id: i64,
        side: i32,
        vitals: ShipVitals,
        motion: ShipMotion,
    ) -> Result<(), CombatWorldError> {
        let body = asset.spawn_physics_body(entity_id, motion)?;
        self.add_ship(CombatShip {
            entity_id, side, ship_type: asset.ship_type, vitals,
        }, body)
    }

    /// Reserve an authored future hull in the same source-ordered stream
    /// that assigns initial entities. Dynamic shots and minions skip it.
    pub fn reserve_future_ship_id(
        &mut self, id: i64, side: i32,
    ) -> Result<(), CombatWorldError> {
        if id < self.next_entity_id || side <= 0 {
            return Err(CombatWorldError::DuplicateEntity);
        }
        self.observe_entity_frontier(
            id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?,
        );
        self.reserved_ship_ids.entry(side).or_default().insert(id);
        Ok(())
    }

    /// True only while this physical faction has real, authored unspawned
    /// reinforcement hulls. Queried by the SAME terminal used by gameplay,
    /// training, headless evaluation and network-hosted battles.
    pub fn has_reserved_future_ships_on_side(&self, side: i32) -> bool {
        self.reserved_ship_ids.get(&side).is_some_and(|ships| !ships.is_empty())
    }

    pub fn spawn_reserved_ship(
        &mut self, asset: &ShipAsset, entity_id: i64, side: i32, vitals: ShipVitals, motion: ShipMotion,
    ) -> Result<(), CombatWorldError> {
        if !self.reserved_ship_ids.get(&side)
            .is_some_and(|ships| ships.contains(&entity_id))
        {
            return Err(CombatWorldError::UnknownShip);
        }
        let body = asset.spawn_physics_body(entity_id, motion)?;
        self.add_ship_inner(CombatShip { entity_id, side, ship_type: asset.ship_type, vitals }, body, true)?;
        self.reserved_ship_ids.get_mut(&side)
            .expect("validated reserved ship ownership").remove(&entity_id);
        Ok(())
    }

    /// Projectile kind and shape are supplied by the SAME authored prefab
    /// catalog that the rendered client uses for spawning.
    pub fn spawn_projectile(
        &mut self,
        asset: &ProjectileAsset,
        entity_id: i64,
        owner: ShotOwner,
        power: i32,
        motion: ProjectileMotion,
        rotation_degrees: f32,
    ) -> Result<(), CombatWorldError> {
        let metadata = CombatProjectile::new(
            entity_id, asset.projectile_type, owner, power, asset.rocket_max_speed,
            asset.explosion_events.clone(), asset.split_count,
        )?;
        let body = asset.spawn_physics_body(entity_id, motion, rotation_degrees)?;
        self.add_projectile(metadata, body)
    }

    /// Attach an imported live LaserBeam to the real authored BeamCannon
    /// mount that owns its rotation, growth and single-beam firing lock.
    pub fn restore_authored_beam(
        &mut self,
        projectile_id: i64,
        turret_slot: u8,
        length_scale: f32,
        hit_ship_ids: &[i64],
    ) -> Result<(), CombatWorldError> {
        let &projectile_index = self.projectile_by_id.get(&projectile_id)
            .ok_or(CombatWorldError::UnknownProjectile)?;
        let shot = &self.projectiles[projectile_index];
        if !self.physics.projectiles()[projectile_index].active ||
            shot.projectile_type != 8 || !length_scale.is_finite() ||
            length_scale < 1.0 || turret_slot >= 5
        {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let owner = shot.owner;
        let &ship_index = self.ship_by_id.get(&owner.shooter_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[ship_index].active || self.ships[ship_index].vitals.is_dead() {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        let runtime = self.ship_weapons.get(&owner.shooter_id)
            .ok_or(CombatWorldError::InvalidPolicyTurret)?;
        let mount = runtime.turrets[usize::from(turret_slot)].as_ref()
            .ok_or(CombatWorldError::InvalidPolicyTurret)?;
        if !matches!(mount.spec.fire_pattern, NativeFirePattern::BeamCannon) ||
            mount.active_beam_projectile_id.is_some() ||
            (mount.spec.range - self.physics.projectiles()[projectile_index].motion.range).abs() > 0.001
        {
            return Err(CombatWorldError::InvalidPolicyTurret);
        }
        let ImpactBehavior::Beam { piercing, length_scale: current_scale, just_spawned } =
            &mut self.projectiles[projectile_index].behavior else {
                return Err(CombatWorldError::InvalidRecoveryCheckpoint);
            };
        if !piercing.restore_contacts(hit_ship_ids) {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        *current_scale = length_scale;
        // The captured scale already reflects every source FixedUpdate up
        // to the snapshot. The next native step must continue its growth.
        *just_spawned = false;
        self.projectiles[projectile_index].source_turret_slot = Some(turret_slot);
        self.physics.projectiles_mut()[projectile_index].replace_shape(Some(ShipShape::Box {
            offset: Vec2::ZERO,
            half_extents: Vec2::new(length_scale, 0.5),
        }))?;
        self.ship_weapons.get_mut(&owner.shooter_id)
            .and_then(|runtime| runtime.turrets[usize::from(turret_slot)].as_mut())
            .expect("validated authored beam mount")
            .active_beam_projectile_id = Some(projectile_id);
        Ok(())
    }

    /// Read the installed final route/direct-order endpoint for UI and
    /// diagnostics; a pending search has not installed its new endpoint yet.
    pub fn ship_game_destination(&self, ship_id: i64) -> Option<Vec2> {
        self.game_ship_steering.get(&ship_id)?.final_destination
    }

    /// Snapshot the nonphysical game-order state that determines future
    /// movement. This is called by trace checkpoints, never by fixed ticks.
    pub fn ship_game_movement_trace_state(
        &self, ship_id: i64,
    ) -> Option<GameMovementTraceState> {
        let steering = self.game_ship_steering.get(&ship_id)?;
        Some(GameMovementTraceState {
            final_destination: steering.final_destination,
            requested_order: self.latest_game_point_orders.get(&ship_id).copied(),
            deferred_order: self.pending_game_point_orders.get(&ship_id).copied(),
            deferred_direct_destination: steering.trace_deferred_direct_destination(),
            target_direction: steering.target_direction(),
            following_path: steering.is_following_path,
            remaining_egress_waypoints: steering.remaining_egress_waypoints,
            next_waypoints: steering.trace_next_waypoints(),
            pathfinding: self.navigation_requests.is_pathfinding(ship_id),
            route_unavailable: steering.route_unavailable(),
            path_failures: steering.trace_path_failures(),
            failed_path_retry_timer: steering.trace_failed_path_retry_timer(),
            tracked_replan_wait_seconds: steering.trace_tracked_replan_wait_seconds(),
        })
    }

    /// Normal gameplay ship movement needs the live configuration's
    /// ShipTurningRadius and the ship sprite's half-extents. They are
    /// deliberately not guessed from the collision hull or RL observation.
    pub fn configure_ship_game_movement(
        &mut self,
        ship_id: i64,
        profile: GameMovementProfile,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let controller = GameShipSteering::new(profile)
            .ok_or(CombatWorldError::InvalidGameMovementProfile)?;
        self.game_ship_steering.insert(ship_id, controller);
        Ok(())
    }

    pub fn configure_ship_path_clearance(
        &mut self, ship_id: i64, clearance: i32,
    ) -> Result<(), CombatWorldError> {
        if clearance < 0 { return Err(CombatWorldError::InvalidGameMovementProfile); }
        let steering = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        steering.path_clearance = Some(clearance);
        Ok(())
    }

    /// Persistent source Ship.CanOverrideBounds must be supplied by the
    /// Level, independently of active specials or transient point orders.
    pub fn configure_ship_bounds_override(
        &mut self, ship_id: i64, enabled: bool,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        if enabled { self.ship_bounds_overrides.insert(ship_id); }
        else { self.ship_bounds_overrides.remove(&ship_id); }
        Ok(())
    }

    pub fn ship_can_override_bounds(&self, ship_id: i64) -> bool {
        self.ship_bounds_overrides.contains(&ship_id)
    }

    /// Source Scout exit: leave south from the current X coordinate, with
    /// twice the full largest sprite dimension beyond the map edge.
    pub fn scripted_south_exit_destination(&self, ship_id: i64) -> Option<Vec2> {
        let bounds = self.level_geometry?.map_bounds;
        let body = self.ship_body(ship_id).filter(|body| body.active && body.motion.mobile)?;
        let profile = self.game_ship_steering.get(&ship_id)?.profile;
        let destination = Vec2::new(body.motion.position.x,
            bounds.min.y - 4.0 * profile.half_width.max(profile.half_height));
        destination.is_finite().then_some(destination)
    }

    pub fn ship_cleared_south_edge(&self, ship_id: i64) -> bool {
        let Some(geometry) = self.level_geometry else { return false };
        let Some(body) = self.ship_body(ship_id).filter(|body| body.active) else { return false };
        let Some(steering) = self.game_ship_steering.get(&ship_id) else { return false };
        let extent = steering.profile.half_width.max(steering.profile.half_height);
        body.motion.position.y + extent <= geometry.map_bounds.min.y
    }

    /// Preflight a game/squad point order without mutating any controller.
    /// A whole squad must be checked before issuing its first ship command,
    /// otherwise a missing asset profile or policy-owned ship could leave
    /// a half-issued formation.
    pub fn validate_ship_game_order(&self, ship_id: i64) -> Result<(), CombatWorldError> {
        self.validate_ship_game_speed(ship_id)?;
        if !self.game_ship_steering.contains_key(&ship_id) {
            return Err(CombatWorldError::MissingGameMovementProfile);
        }
        Ok(())
    }

    /// Unity Ship.SetCurrentSpeed is not a pathfinding command. It is legal
    /// for stationary user-controlled ships without GameShipSteering, even
    /// though issuing a destination to those ships is unavailable.
    pub fn validate_ship_game_speed(&self, ship_id: i64) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let motion = &self.physics.ships()[index].motion;
        if motion.is_policy_controlled && !motion.user_controlled {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        if !motion.base_speed.is_finite() || motion.base_speed < 0.0 {
            return Err(CombatWorldError::InvalidGameSpeed);
        }
        Ok(())
    }

    /// Resolve the Level's retained pursuit targets against live source
    /// weapon contacts. This is built once before steering and match-speed
    /// reconciliation, with no extra work on worlds without pursuit orders.
    pub fn prepare_game_pursuits(
        &mut self, targets: &[(i64, i64, f32)],
    ) -> Result<(), CombatWorldError> {
        self.game_pursuits.clear();
        let range_stop_tick = self.movement_refresh_phase == 9;
        for &(ship_id, target_id, max_range) in targets {
            if !max_range.is_finite() || max_range < 0.0 { continue; }
            let (Some(ship), Some(target), Some(ship_body), Some(target_body)) = (
                self.ship(ship_id), self.ship(target_id),
                self.ship_body(ship_id), self.ship_body(target_id),
            ) else { continue; };
            let motion = &ship_body.motion;
            if ship.vitals.is_dead() || target.vitals.is_dead() || ship.side == target.side ||
                !ship_body.active || !target_body.active || !motion.mobile ||
                !motion.has_target_coordinates || motion.cannot_change_movement_orders ||
                (motion.is_policy_controlled && !motion.user_controlled)
            {
                continue;
            }
            let speed = target_body.motion.current_speed;
            if !speed.is_finite() || speed < 0.0 { continue; }
            let advance_destination = range_stop_tick &&
                (target_body.motion.position - motion.position).length_squared() <
                    ((max_range as i32 / 2) as f32).powi(2);
            let mut in_range = false;
            let contact_slots = self.ship_weapons.get(&ship_id).map_or(
                [false; 5], |weapons| std::array::from_fn(|slot|
                    weapons.range_contacts[slot].contains(target_id)));
            for (slot, has_contact) in contact_slots.into_iter().enumerate() {
                if has_contact && self.is_weapon_ship_target_valid(ship_id, slot, target_id)? {
                    in_range = true;
                    break;
                }
            }
            if in_range || (self.special_weapons.contains_key(&ship_id) &&
                self.special_weapon_target_valid(ship_id, target_id, false)?)
            {
                self.game_pursuits.insert(ship_id, GamePursuit { target_id, speed, advance_destination });
            }
        }
        Ok(())
    }

    /// Live squad speeds are staged for the next tick. Zero represents a
    /// squad that inherited MatchSpeed but has no positive CurrentSpeed yet.
    pub fn prepare_game_match_speeds(&mut self, settings: impl IntoIterator<Item = (i64, f32)>) {
        self.game_match_speeds.clear();
        self.game_match_speeds.extend(settings.into_iter()
            .filter(|&(_, speed)| speed.is_finite() && speed >= 0.0));
    }

    /// Unity Ship.SetCurrentSpeed(speed) applies the squad's requested speed
    /// but caps it at the ship's immutable authored Speed. Only the live
    /// game-controlled world may change ship movement speed; the RL policy
    /// and ordinary pathfinding continue to use the same ShipMotion.
    pub fn set_ship_game_speed(
        &mut self,
        ship_id: i64,
        requested_speed: f32,
    ) -> Result<(), CombatWorldError> {
        if !requested_speed.is_finite() || requested_speed < 0.0 {
            return Err(CombatWorldError::InvalidGameSpeed);
        }
        self.validate_ship_game_speed(ship_id)?;
        let index = self.ship_by_id[&ship_id];
        let motion = &mut self.physics.ships_mut()[index].motion;
        motion.current_speed = requested_speed.min(motion.base_speed);
        Ok(())
    }

    /// Unity Ship.Geometry.GetObstacleInPath:
    /// BoxCastNonAlloc(origin, GetSize(), GetDegreesTowardsPoint(destination),
    /// -DirectionToPoint(destination), DistanceToPoint(destination), layer 19).
    /// Excludes dead obstacles and map borders using ShouldAvoidObstacle.
    /// Geometry is queried from the real current physics bodies (never
    /// approximated using pathfinder clearance or an obstacle radius).
    ///
    /// Source Unity converts level-local ship position to world by adding
    /// Level.GetPosition(). The native caller must provide positions and
    /// destination in the world/physics frame used by this CombatWorld.
    pub fn ship_movement_obstacle(
        &mut self,
        ship_id: i64,
        destination: Vec2,
    ) -> Result<Option<MovementObstacleHit>, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            return Err(CombatWorldError::UnknownShip);
        }
        let profile = self.game_ship_steering.get(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?.profile;
        let origin = self.physics.ships()[index].motion.position;
        let angle = crate::geometry::heading_towards(destination - origin);
        let size = Vec2::new(profile.half_width * 2.0, profile.half_height * 2.0);
        let obstacle_by_id = &self.obstacle_by_id;
        let obstacles = &self.obstacles;
        let physics = &mut self.physics;
        Ok(physics.cast_ship_movement_box(
            origin, size, angle, destination,
            |body| obstacle_by_id.get(&body.id).is_some_and(|&obstacle_index| {
                let obstacle = &obstacles[obstacle_index];
                obstacle.live() && matches!(obstacle.kind,
                    ObstacleKind::StaticObstacle | ObstacleKind::CollisionAsteroid |
                    ObstacleKind::AsteroidPiece)
            }),
        )?)
    }

    /// One point-order bounds rule for direct movement, tracked movement
    /// and A* worker completion. The source's immutable ship property must
    /// not be lost when the current order came from a different adapter.
    fn ship_bounded_destination(&self, ship_id: i64, order: GamePointOrder) -> Vec2 {
        if self.ship_bounds_overrides.contains(&ship_id) {
            order.destination
        } else {
            order.bounded_destination()
        }
    }

    /// Unity Ship.MoveToPoint's order-selection boundary. The authored
    /// BoxCast selects the current closest live obstacle; an obstructed
    /// destination uses the shared A* queue, otherwise it moves directly.
    /// Recurring same-destination commands do not restart an active search.
    /// Movement locks retain only the latest complete order, so an unlocked
    /// ship rechecks obstacles rather than blindly using a deferred straight
    /// line (which could cross an asteroid that moved in the meantime).
    pub fn move_ship_to_point(
        &mut self,
        ship_id: i64,
        order: GamePointOrder,
    ) -> Result<GamePointOrderResult, CombatWorldError> {
        if !order.valid() || self.level_geometry.is_some_and(|geometry|
            geometry.map_bounds != order.map_bounds || geometry.has_obstacles != order.has_obstacles) {
            return Err(CombatWorldError::InvalidGameMovementOrder);
        }
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            return Err(CombatWorldError::UnknownShip);
        }
        if !self.game_ship_steering.contains_key(&ship_id) {
            return Err(CombatWorldError::MissingGameMovementProfile);
        }
        let motion = &self.physics.ships()[index].motion;
        if motion.is_policy_controlled && !motion.user_controlled {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        let locked = motion.cannot_change_movement_orders;
        let steering = self.game_ship_steering.get_mut(&ship_id).expect("validated steering");
        // A full point order replaces a previous low-level direct order,
        // even when a movement lock still owns the physical controller.
        steering.clear_deferred_direct_destination();
        if locked {
            self.pending_game_point_orders.insert(ship_id, order);
            return Ok(GamePointOrderResult::DeferredByMovementLock);
        }
        // A tracked caller arms its own interval after dispatch.
        steering.clear_tracked_replan();
        self.pending_game_point_orders.remove(&ship_id);
        let destination = self.ship_bounded_destination(ship_id, order);
        if !self.physics.ships()[index].motion.mobile {
            return Ok(GamePointOrderResult::Unchanged);
        }
        if let Some((active_path, worker_running)) = self.navigation_requests.active_request(ship_id) {
            if !order.newly_found_obstacle &&
                active_path.matches_destination(destination, order.ship_clearance)
            {
                // A matching search may have been queued by a lower-level
                // caller. Stash the complete game order for retry handling.
                self.latest_game_point_orders.insert(ship_id, order);
                return Ok(GamePointOrderResult::Searching(NavigationRequestDisposition::Unchanged));
            }
            if worker_running {
                // The obsolete worker must finish before a new route can
                // start. A queued job can be replaced immediately below.
                let disposition = self.request_ship_path(
                    ship_id, destination, order.ship_clearance,
                    order.newly_found_obstacle,
                )?;
                self.latest_game_point_orders.insert(ship_id, order);
                return Ok(GamePointOrderResult::Searching(disposition));
            }
        }

        let origin = self.physics.ships()[index].motion.position;
        let in_bounds = if order.has_obstacles {
            if self.level_geometry.is_some() {
                self.ship_is_in_bounds(ship_id)?
            } else { order.position_in_bounds(origin) }
        } else { false };
        if in_bounds {
            let motion = &self.physics.ships()[index].motion;
            if !order.newly_found_obstacle && motion.has_target_coordinates &&
                (destination - motion.target_coordinates).length_squared() < 1.5 * 1.5
            {
                let steering = &self.game_ship_steering[&ship_id];
                // An intermediate waypoint can be close to the new order
                // even when the installed route ends much farther away.
                if !steering.is_following_path ||
                    self.latest_game_point_orders.get(&ship_id).is_some_and(|&prior|
                        prior.ship_clearance == order.ship_clearance &&
                        self.ship_bounded_destination(ship_id, prior) == destination)
                {
                    return Ok(GamePointOrderResult::Unchanged);
                }
            }
            if order.newly_found_obstacle ||
                self.ship_movement_obstacle(ship_id, destination)?.is_some() {
                let disposition = self.request_ship_path(
                    ship_id, destination, order.ship_clearance,
                    order.newly_found_obstacle,
                )?;
                self.latest_game_point_orders.insert(ship_id, order);
                return Ok(GamePointOrderResult::Searching(disposition));
            }
        }

        if self.move_ship_direct(ship_id, destination)? {
            self.latest_game_point_orders.insert(ship_id, order);
            Ok(GamePointOrderResult::Direct)
        } else {
            Ok(GamePointOrderResult::Unchanged)
        }
    }

    /// Unity Ship.MoveToTrackedPoint for following another moving entity.
    /// A moving target does not invalidate an active A* worker or a failed
    /// path's two-second retry lease. CircleSquad can poll every 0.25s:
    /// Unity additionally rate-limits significant changes to an active
    /// A* path to one replan per second. Direct movement remains ungated.
    /// Ordinary MoveToPoint can still replace a superseded search.
    pub fn move_ship_to_tracked_point(
        &mut self,
        ship_id: i64,
        order: GamePointOrder,
    ) -> Result<GamePointOrderResult, CombatWorldError> {
        if !order.valid() || self.level_geometry.is_some_and(|geometry|
            geometry.map_bounds != order.map_bounds || geometry.has_obstacles != order.has_obstacles) {
            return Err(CombatWorldError::InvalidGameMovementOrder);
        }
        self.validate_ship_game_order(ship_id)?;
        self.tracked_order_measurements.requests += 1;
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let motion = &self.physics.ships()[index].motion;
        if motion.cannot_change_movement_orders {
            self.tracked_order_measurements.movement_lock_deferrals += 1;
            // Match Unity: movement locks preserve the latest requested point.
            return self.move_ship_to_point(ship_id, order);
        }
        if self.navigation_requests.is_pathfinding(ship_id) {
            self.tracked_order_measurements.active_path_suppressed += 1;
            return Ok(GamePointOrderResult::Unchanged);
        }
        let steering = self.game_ship_steering.get(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        if steering.has_pending_path_retry() {
            self.tracked_order_measurements.failed_path_retry_suppressed += 1;
            return Ok(GamePointOrderResult::Unchanged);
        }
        let destination = self.ship_bounded_destination(ship_id, order);
        // Pathfinder.Scale * 2 = 8 world units in Unity. A recurring
        // tracked order ignores lesser endpoint drift, preserving the current
        // useful path or direct target instead of restarting navigation.
        const TRACKED_REPLAN_DISTANCE_SQUARED: f32 = 8.0 * 8.0;
        let endpoint = steering.final_destination
            .unwrap_or(motion.target_coordinates);
        if (steering.is_following_path || motion.has_target_coordinates) &&
            (destination - endpoint).length_squared() <
                TRACKED_REPLAN_DISTANCE_SQUARED {
            self.tracked_order_measurements.small_target_change_suppressed += 1;
            return Ok(GamePointOrderResult::Unchanged);
        }
        if steering.is_following_path && !steering.tracked_replan_ready() {
            self.tracked_order_measurements.one_second_gate_suppressed += 1;
            return Ok(GamePointOrderResult::Unchanged);
        }
        let was_following_path = steering.is_following_path;
        let result = self.move_ship_to_point(ship_id, order)?;
        self.tracked_order_measurements.forwarded_orders += 1;
        if was_following_path {
            self.game_ship_steering.get_mut(&ship_id)
                .expect("validated steering").arm_tracked_replan();
        }
        Ok(result)
    }

    /// Tick source ScaledTimer path retries before the ship's ordinary
    /// fixed-step steering. A scheduled failure retry is never allowed to
    /// restart a still-running or superseded request.
    fn advance_failed_game_paths(&mut self, dt: f32) -> Result<u64, CombatWorldError> {
        let mut ready = std::mem::take(&mut self.ready_failed_game_path_orders);
        ready.clear();
        let mut superseded = 0;
        for (&ship_id, steering) in &mut self.game_ship_steering {
            if !steering.advance_failed_path_retry(dt) { continue; }
            if self.pending_game_point_orders.contains_key(&ship_id) ||
                steering.has_deferred_direct_destination() {
                superseded += 1;
            } else if let Some(&order) = self.latest_game_point_orders.get(&ship_id) {
                ready.push((ship_id, order));
            }
        }
        ready.sort_unstable_by_key(|(ship_id, _)| *ship_id);
        let result = (|| {
            for (ship_id, mut order) in ready.iter().copied() {
                let Some(&index) = self.ship_by_id.get(&ship_id) else { continue };
                if self.ships[index].vitals.is_dead() ||
                    !self.physics.ships()[index].active ||
                    self.navigation_requests.is_pathfinding(ship_id) {
                    continue;
                }
                let policy_owned = {
                    let motion = &self.physics.ships()[index].motion;
                    motion.is_policy_controlled && !motion.user_controlled
                };
                if policy_owned {
                    if let Some(steering) = self.game_ship_steering.get_mut(&ship_id) {
                        steering.await_path(&mut self.physics.ships_mut()[index].motion);
                    }
                    self.latest_game_point_orders.remove(&ship_id);
                    self.pending_game_point_orders.remove(&ship_id);
                    continue;
                }
                // Retry from the current position, checking current obstacles.
                // Unity's TryToFindPathAgain invokes MoveToPoint without the
                // FoundNearbyAsteroid override.
                order.newly_found_obstacle = false;
                self.move_ship_to_point(ship_id, order)?;
            }
            Ok(superseded)
        })();
        self.ready_failed_game_path_orders = ready;
        result
    }

    /// Unity's failed-path and nearby-asteroid retries run from Level
    /// ScaledTimers. Advance them on rendered scaled time, then issue live
    /// path requests at the next boundary shared with navigation and physics.
    pub fn advance_rendered_game_movement_timers(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 { return; }
        for steering in self.game_ship_steering.values_mut() {
            steering.advance_rendered_movement_timers(dt);
        }
        for (&ship_id, timer) in &mut self.asteroid_navigation_refresh {
            if let Some(due) = timer.begin_update(dt) {
                timer.finish_update(due);
                self.pending_asteroid_navigation_refresh.insert(ship_id);
            }
        }
    }

    fn remove_nearby_asteroid(&mut self, ship_id: i64, asteroid_id: i64) {
        if let std::collections::hash_map::Entry::Occupied(mut nearby) =
            self.nearby_asteroids_by_ship.entry(ship_id)
        {
            nearby.get_mut().retain(|&id| id != asteroid_id);
            if nearby.get().is_empty() {
                nearby.remove();
                self.asteroid_navigation_refresh.remove(&ship_id);
                self.pending_asteroid_navigation_refresh.remove(&ship_id);
            }
        }
    }

    fn asteroid_avoidance_order(
        &self, ship_id: i64, motion: &ShipMotion, newly_found_obstacle: bool,
    ) -> Option<GamePointOrder> {
        let steering = self.game_ship_steering.get(&ship_id)?;
        // Deferred commands and failed-path retry timers already own the
        // next move. A route that exhausted its retries stays failed until a
        // new command, so sensor maintenance cannot turn it into an arrival.
        if self.pending_game_point_orders.contains_key(&ship_id) ||
            steering.has_deferred_direct_destination() ||
            steering.has_pending_path_retry() ||
            steering.route_unavailable() {
            return None;
        }
        let active = self.navigation_requests.active_request(ship_id)
            .map(|(request, _)| request);
        let target = active.map(|request| request.destination)
            .or(steering.final_destination)
            .or_else(|| motion.has_target_coordinates.then_some(motion.target_coordinates));
        let destination = match target {
            Some(destination) => destination,
            // An idle ship can make room for a newly arrived asteroid.
            None if newly_found_obstacle => motion.position,
            // A recurring sensor check has no destination to refresh.
            None => return None,
        };
        let latest = self.latest_game_point_orders.get(&ship_id);
        if let Some(geometry) = self.level_geometry {
            let ship_clearance = active.map(|request| request.ship_clearance)
                .or(steering.path_clearance)
                .or_else(|| latest.map(|order| order.ship_clearance))?;
            return Some(GamePointOrder {
                destination, ship_clearance,
                map_bounds: geometry.map_bounds, has_obstacles: geometry.has_obstacles,
                can_override_bounds: self.ship_bounds_overrides.contains(&ship_id) ||
                    latest.is_some_and(|order| order.can_override_bounds),
                newly_found_obstacle,
            });
        }
        latest.map(|&order| GamePointOrder { destination, newly_found_obstacle, ..order })
    }

    /// Ship.NearbyAsteroidDoubleCheck, one shared recurring timer per ship.
    /// An active A* worker must not be invalidated by each one-second sensor
    /// tick. When it completes, the next refresh can reassess the route from
    /// live asteroid positions and the installed movement destination.
    fn advance_asteroid_navigation_refresh(
        &mut self, dt: f32,
    ) -> Result<u64, CombatWorldError> {
        let mut ready = std::mem::take(&mut self.ready_asteroid_navigation_ships);
        ready.clear();
        if self.rendered_game_clock {
            ready.extend(self.pending_asteroid_navigation_refresh.drain());
        } else {
            for (&ship_id, timer) in &mut self.asteroid_navigation_refresh {
                if let Some(due) = timer.begin_update(dt) {
                    timer.finish_update(due);
                    ready.push(ship_id);
                }
            }
        }
        ready.sort_unstable();
        let mut orders = 0;
        let result = (|| {
            for ship_id in ready.iter().copied() {
                let Some(&index) = self.ship_by_id.get(&ship_id) else { continue };
                let body = &self.physics.ships()[index];
                if !body.active || !body.motion.mobile ||
                    self.ships[index].ship_type == 17 ||
                    (body.motion.is_policy_controlled && !body.motion.user_controlled) ||
                    self.navigation_requests.is_pathfinding(ship_id) {
                    continue;
                }
                let Some(order) = self.asteroid_avoidance_order(ship_id, &body.motion, false)
                    else { continue };
                self.move_ship_to_point(ship_id, order)?;
                orders += 1;
            }
            Ok(orders)
        })();
        self.ready_asteroid_navigation_ships = ready;
        result
    }

    /// The equivalent of Unity's WaitingTargetCoordinates release after a
    /// movement lock. Resolve at most one (latest) command per unlocked ship.
    /// Sorting by immutable ship ID keeps re-issued orders deterministic.
    fn apply_unlocked_game_point_orders(&mut self) -> Result<(), CombatWorldError> {
        let mut ready = std::mem::take(&mut self.ready_unlocked_game_point_orders);
        ready.clear();
        for (&ship_id, &order) in &self.pending_game_point_orders {
            let Some(&index) = self.ship_by_id.get(&ship_id) else { continue };
            let body = &self.physics.ships()[index];
            if body.active && !body.motion.cannot_change_movement_orders {
                ready.push((ship_id, order));
            }
        }
        ready.sort_unstable_by_key(|(ship_id, _)| *ship_id);
        let result = (|| {
            for (ship_id, order) in ready.iter().copied() {
                let &index = self.ship_by_id.get(&ship_id)
                    .ok_or(CombatWorldError::UnknownShip)?;
                let motion = &self.physics.ships()[index].motion;
                if motion.is_policy_controlled && !motion.user_controlled {
                    self.pending_game_point_orders.remove(&ship_id);
                    self.latest_game_point_orders.remove(&ship_id);
                    continue;
                }
                self.move_ship_to_point(ship_id, order)?;
            }
            Ok(())
        })();
        self.ready_unlocked_game_point_orders = ready;
        result
    }

    pub fn move_ship_direct(
        &mut self,
        ship_id: i64,
        destination: Vec2,
    ) -> Result<bool, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let controller = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        let motion = &mut self.physics.ships_mut()[index].motion;
        let deferred = motion.mobile && motion.cannot_change_movement_orders &&
            !(motion.is_policy_controlled && !motion.user_controlled) &&
            destination.is_finite();
        let accepted = controller.set_direct_destination(motion, destination);
        // A movement lock stores the latest order until it can be applied.
        // The old A* result must not overwrite that deferred order.
        if accepted || deferred {
            self.pending_game_point_orders.remove(&ship_id);
            self.latest_game_point_orders.remove(&ship_id);
            self.navigation_requests.invalidate(ship_id)?;
        }
        Ok(accepted)
    }

    pub fn move_ship_in_direction(
        &mut self,
        ship_id: i64,
        heading_degrees: f32,
    ) -> Result<bool, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let controller = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        let accepted = controller.set_direction(
            &mut self.physics.ships_mut()[index].motion, heading_degrees,
        );
        if accepted {
            self.pending_game_point_orders.remove(&ship_id);
            self.latest_game_point_orders.remove(&ship_id);
            self.navigation_requests.invalidate(ship_id)?;
        }
        Ok(accepted)
    }

    /// Restore a captured directional order whose owning source lifecycle
    /// deliberately holds Ship.CannotChangeMovementOrders (Barge Charge).
    /// Install the direction through the ordinary steering controller, then
    /// reinstate the source lock before the next simulation step.
    pub fn restore_locked_ship_direction(
        &mut self, ship_id: i64, heading_degrees: f32,
    ) -> Result<bool, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let controller = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        let motion = &mut self.physics.ships_mut()[index].motion;
        let source_lock = motion.cannot_change_movement_orders;
        motion.cannot_change_movement_orders = false;
        let accepted = controller.set_direction(motion, heading_degrees);
        motion.cannot_change_movement_orders = source_lock;
        if accepted {
            self.pending_game_point_orders.remove(&ship_id);
            self.latest_game_point_orders.remove(&ship_id);
            self.navigation_requests.invalidate(ship_id)?;
        }
        Ok(accepted)
    }

    pub fn stop_ship_game_movement(
        &mut self, ship_id: i64,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if !self.physics.ships()[index].active || self.ships[index].vitals.is_dead() {
            return Err(CombatWorldError::UnknownShip);
        }
        let motion = &self.physics.ships()[index].motion;
        if motion.is_policy_controlled && !motion.user_controlled {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        let controller = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        self.navigation_requests.invalidate(ship_id)?;
        self.pending_game_point_orders.remove(&ship_id);
        self.latest_game_point_orders.remove(&ship_id);
        controller.stop(&mut self.physics.ships_mut()[index].motion);
        Ok(())
    }

    fn navigation_start_position(body: &ShipBody, geometry: Option<NativeLevelGeometry>) -> Vec2 {
        let position = body.motion.position;
        if body.has_latched_target_bounds {
            if let Some(geometry) = geometry.filter(|geometry| geometry.has_obstacles) {
                // Source MoveToPoint clamps the start even if a ship that
                // previously entered the map has since drifted out.
                return geometry.force_bounds(position);
            }
        }
        position
    }

    /// World-owned source of truth for an active ship's pathfinding job.
    /// The caller decides whether direct movement is obstructed; this does
    /// not infer a substitute Unity GetObstacleInPath raycast.
    pub fn request_ship_path(
        &mut self,
        ship_id: i64,
        destination: Vec2,
        ship_clearance: i32,
        newly_found_obstacle: bool,
    ) -> Result<NavigationRequestDisposition, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            return Err(CombatWorldError::UnknownShip);
        }
        let body = &self.physics.ships()[index].motion;
        if body.is_policy_controlled && !body.user_controlled {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        let position = Self::navigation_start_position(&self.physics.ships()[index], self.level_geometry);
        let continues_retry = self.latest_game_point_orders.get(&ship_id)
            .is_some_and(|&order| order.ship_clearance == ship_clearance &&
                self.ship_bounded_destination(ship_id, order) == destination);
        let disposition = self.navigation_requests.request(
            ship_id, position, destination, ship_clearance,
            newly_found_obstacle,
        )?;
        if disposition != NavigationRequestDisposition::Unchanged {
            if let Some(steering) = self.game_ship_steering.get_mut(&ship_id) {
                if !continues_retry || steering.route_unavailable() {
                    steering.clear_path_failure_history();
                }
                if matches!(disposition, NavigationRequestDisposition::Queued |
                    NavigationRequestDisposition::UpdatedQueued) {
                    steering.await_path(&mut self.physics.ships_mut()[index].motion);
                }
            }
        }
        Ok(disposition)
    }

    /// Explicit StopMoving or command replacement invalidates any queued
    /// or running job. It does not cancel the worker's CPU work: its later
    /// completion will simply be discarded.
    pub fn invalidate_ship_path(
        &mut self, ship_id: i64,
    ) -> Result<(), CombatWorldError> {
        if !self.ship_by_id.contains_key(&ship_id) {
            return Err(CombatWorldError::UnknownShip);
        }
        Ok(self.navigation_requests.invalidate(ship_id)?)
    }

    /// Cosmetic state of the already moving ship: straight, left, or right.
    /// Only the selected banks should be visible instead of a target heading.
    pub fn ship_rocket_flare_bank(&self, ship_id: i64, motion: &ShipMotion) -> Option<u8> {
        if !motion.is_moving { return None; }
        if motion.is_policy_controlled && !motion.user_controlled {
            let angle = if motion.movement_direction < 360 {
                crate::geometry::delta_angle(motion.rotation_degrees, f32::from(motion.movement_direction))
            } else { 0.0 };
            return Some(rocket_flare_bank_for_turn(angle));
        }
        Some(self.game_ship_steering.get(&ship_id).map_or(0, |steering| steering.rocket_flare_bank(motion)))
    }

    pub fn ship_is_pathfinding(&self, ship_id: i64) -> bool {
        self.navigation_requests.is_pathfinding(ship_id)
    }

    /// One authoritative arrival predicate for ordinary game orders.
    /// A ship awaiting an A* job has no target coordinates yet, and a
    /// failed request may be in its source-style retry window. Treat
    /// either state as pending movement so mission scripts cannot
    /// prematurely overwrite a reinforcement's real entry order.
    pub fn ship_has_pending_game_movement(&self, ship_id: i64) -> bool {
        self.ship_has_pending_game_destination(ship_id) || self.game_ship_steering.get(&ship_id)
            .is_some_and(|steering| steering.has_direction_order())
    }

    pub fn ship_has_pending_game_destination(&self, ship_id: i64) -> bool {
        self.pending_game_point_orders.contains_key(&ship_id) ||
            self.navigation_requests.is_pathfinding(ship_id) ||
            self.game_ship_steering.get(&ship_id)
                .is_some_and(|steering| steering.has_point_order()) ||
            self.ship_body(ship_id).is_some_and(|body| body.motion.has_target_coordinates)
    }

    pub fn ship_game_route_unavailable(&self, ship_id: i64) -> bool {
        self.game_ship_steering.get(&ship_id).is_some_and(|steering| steering.route_unavailable())
    }

    /// A moving target can leave the destination of an exhausted route.
    pub fn ship_game_route_unavailable_at(&self, ship_id: i64, destination: Vec2) -> bool {
        self.ship_game_route_unavailable(ship_id) &&
            !self.ship_has_pending_game_destination(ship_id) &&
            self.latest_game_point_orders.get(&ship_id).is_some_and(|&order|
                self.ship_bounded_destination(ship_id, order) ==
                self.ship_bounded_destination(ship_id, GamePointOrder { destination, ..order }))
    }

    pub fn claim_next_path_job(&mut self) -> Option<NavigationRequest> {
        self.navigation_requests.next()
    }

    pub fn has_waiting_path_jobs(&self) -> bool {
        self.navigation_requests.has_waiting_jobs()
    }

    /// A constant-time sampler for the exact source-owned navigation queue.
    pub fn navigation_queue_gauges(&self) -> (usize, usize) {
        self.navigation_requests.queue_gauges()
    }

    /// A failed native worker is not a gameplay path-not-found result.
    pub(crate) fn abandon_path_job(&mut self, job: NavigationRequest) {
        self.navigation_requests.discard_completed_job(job);
    }

    /// A path job's result is delivered only to the same live ship and
    /// newest request owner. A superseding order is requeued from the
    /// ship's current physics position, rather than a stale snapshot.
    pub fn complete_path_job(
        &mut self,
        job: NavigationRequest,
        path: Option<crate::navigation_search::NavigationPath>,
    ) -> Result<NavigationCompletion, CombatWorldError> {
        self.complete_path_job_with_static_validity(job, path, true)
    }

    pub(crate) fn complete_path_job_with_static_validity(
        &mut self,
        job: NavigationRequest,
        path: Option<crate::navigation_search::NavigationPath>,
        static_geometry_current: bool,
    ) -> Result<NavigationCompletion, CombatWorldError> {
        let Some(&index) = self.ship_by_id.get(&job.ship_id) else {
            self.navigation_requests.retire_ship(job.ship_id);
            return Ok(NavigationCompletion::Discarded);
        };
        if self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            self.navigation_requests.retire_ship(job.ship_id);
            return Ok(NavigationCompletion::Discarded);
        }
        let motion = &self.physics.ships()[index].motion;
        let policy_owned = motion.is_policy_controlled && !motion.user_controlled;
        let position = Self::navigation_start_position(&self.physics.ships()[index], self.level_geometry);
        if policy_owned {
            // The worker has already returned. Release its slot and any
            // deferred gameplay path so a later ownership switch can
            // request navigation again without waiting for a finished job.
            self.navigation_requests.discard_completed_job(job);
            if let Some(steering) = self.game_ship_steering.get_mut(&job.ship_id) {
                if steering.has_game_order() {
                    steering.await_path(&mut self.physics.ships_mut()[index].motion);
                }
            }
            return Ok(NavigationCompletion::Discarded);
        }
        if let Some(mut order) = self.latest_game_point_orders.get(&job.ship_id).copied() {
            let destination = self.ship_bounded_destination(job.ship_id, order);
            if self.navigation_requests.release_for_superseding_point_order(
                job, destination, order.ship_clearance,
            ) {
                // Unity HandleSupersededPathfindingRequest calls MoveToPoint
                // again, so the old obstacle flag cannot force another A*.
                order.newly_found_obstacle = false;
                let order = self.pending_game_point_orders.get(&job.ship_id)
                    .copied().unwrap_or(order);
                return Ok(match self.move_ship_to_point(job.ship_id, order)? {
                    GamePointOrderResult::Searching(_) => NavigationCompletion::Requeued {
                        ship_id: job.ship_id, lifecycle_id: job.lifecycle_id,
                    },
                    _ => NavigationCompletion::Redirected,
                });
            }
        }
        if !static_geometry_current && self.navigation_requests.running_request_is_current(job) {
            // Use the ordinary deferred continuation. This retains queue
            // and lifecycle accounting and does not spend a failure retry.
            self.navigation_requests.request(
                job.ship_id, position, job.destination, job.ship_clearance, true,
            )?;
        }
        let completion = self.navigation_requests.complete(job, path, position)?;
        if let NavigationCompletion::Accepted { path, .. } = &completion {
            // Query immutable source bounds before borrowing movement and
            // physics mutably for completion installation.
            let override_bounds = self.ship_bounds_overrides.contains(&job.ship_id);
            if let Some(steering) = self.game_ship_steering.get_mut(&job.ship_id) {
                let motion = &mut self.physics.ships_mut()[index].motion;
                if !(motion.is_policy_controlled && !motion.user_controlled) &&
                    !path.as_ref().is_some_and(|route| steering.install_path(motion, route)) {
                    // Unity MergePathfindingPaths: empty/failed route stops
                    // motion and schedules a two-second retry. Only a
                    // remembered Level order has enough bounds/clearance
                    // context to safely re-enter MoveToPoint.
                    let may_retry = self.latest_game_point_orders.get(&job.ship_id)
                        .is_some_and(|&order|
                            job.matches_destination(
                                if override_bounds { order.destination }
                                else { order.bounded_destination() },
                                order.ship_clearance,
                            ));
                    if may_retry {
                        steering.failed_path(motion);
                    } else {
                        self.latest_game_point_orders.remove(&job.ship_id);
                        steering.mark_route_unavailable(motion);
                    }
                }
            }
        }
        Ok(completion)
    }

    /// Synchronous world-local worker entrypoint. A future native scheduler
    /// can dispatch claim_next_path_job on worker threads and deliver the
    /// same tokens via complete_path_job, without copying gameplay rules.
    /// Processing a job here does not by itself issue a new movement order.
    pub fn solve_next_path_job(
        &mut self,
        layers: &NavigationClearance,
        search: &mut NavigationSearch,
    ) -> Result<Option<NavigationCompletion>, CombatWorldError> {
        let Some(job) = self.claim_next_path_job() else { return Ok(None); };
        let path = search.find_level_path(
            layers, job.start, job.destination, job.ship_clearance,
        )?;
        Ok(Some(self.complete_path_job(job, path)?))
    }

    /// Without configured Level geometry, formation orders supply their own
    /// obstacle setting. Allow clearance refresh in those worlds as well.
    pub fn uses_obstacle_navigation(&self) -> bool {
        self.level_geometry.is_none_or(|geometry| geometry.has_obstacles)
    }

    /// The reusable, Level-owned navigation workspace reads actual live
    /// obstacles rather than keeping an independent entity list. Call with
    /// static_changed=true after static obstacles are added, moved or
    /// removed. The Level decides whether collision asteroids are active.
    /// Unity updates dynamic clearance once per fixed frame when requested;
    /// the caller makes this call once at the appropriate frame boundary.
    pub fn refresh_world_navigation(
        &self,
        runtime: &mut NavigationRuntime,
        static_changed: bool,
        collision_asteroids_enabled: bool,
    ) -> Result<(Option<NavigationRasterCounts>, NavigationRasterCounts), CombatWorldError> {
        let restored = runtime.synchronize_world_recovery_generation(self.navigation_recovery_generation);
        let static_counts = if static_changed || restored {
            Some(runtime.refresh_world_static(
                self.static_navigation_revision, self.navigation_geometry_epoch,
                self.static_navigation_obstacles(),
            )?)
        } else {
            None
        };
        let dynamic_counts = runtime.refresh_world_dynamic(
            self.navigation_geometry_epoch,
            collision_asteroids_enabled,
            self.dynamic_navigation_asteroids(),
        )?;
        Ok((static_counts, dynamic_counts))
    }

    /// Consumes one queued request using the Level's persistent immutable
    /// clearance snapshot and reusable search arrays. The runtime converts
    /// world coordinates to the Map transform's local grid and converts
    /// waypoints back to world before updating shared ship movement.
    /// Caller controls worker count and update timing; no path search
    /// is launched implicitly by PPO decision boundaries.
    pub fn solve_next_world_navigation_job(
        &mut self,
        runtime: &mut NavigationRuntime,
    ) -> Result<Option<NavigationCompletion>, CombatWorldError> {
        let Some(job) = self.claim_next_path_job() else { return Ok(None) };
        let path = match runtime.search(job) {
            Ok(path) => path,
            Err(error) => {
                self.navigation_requests.discard_completed_job(job);
                return Err(error.into());
            }
        };
        Ok(Some(self.complete_path_job(job, path)?))
    }

    /// Set the two authored Ship.Create values needed by
    /// CollisionAsteroid.ShipCollision. The normal user and training spawn
    /// paths must both provide these; training-adjusted MaxHealth is not a
    /// substitute for OriginalHealth.
    pub fn set_ship_collision_profile(
        &mut self,
        ship_id: i64,
        profile: ShipCollisionProfile,
    ) -> Result<(), CombatWorldError> {
        if !profile.valid() {
            return Err(CombatWorldError::InvalidShipCollisionProfile);
        }
        if !self.ship_by_id.contains_key(&ship_id) {
            return Err(CombatWorldError::UnknownShip);
        }
        self.ship_collision_profiles.insert(ship_id, profile);
        Ok(())
    }

    /// Preserve the signed FleetShip identity independently of pooled
    /// combat wrappers. Required before bomb launch to permit future damage
    /// attribution even if the shooter has since been killed.
    pub fn set_ship_fleet_identity(
        &mut self, ship_id: i64, fleet_ship_id: i64,
    ) -> Result<(), CombatWorldError> {
        // Unity assigns negative IDs to training, campaign and carrier
        // temporaries. Sign expresses persistence, not identity validity.
        if fleet_ship_id == 0 {
            return Err(CombatWorldError::InvalidFleetIdentity);
        }
        if !self.ship_by_id.contains_key(&ship_id) {
            return Err(CombatWorldError::UnknownShip);
        }
        self.fleet_id_by_ship.insert(ship_id, fleet_ship_id);
        Ok(())
    }

    /// A Striker bomb is attached to a particular runtime ship, never to a
    /// reusable Unity-style pooled wrapper. The world owns both fuse stages
    /// and retains the bomb's slot until delayed damage has resolved.
    pub fn spawn_striker_bomb(
        &mut self,
        entity_id: i64,
        owner: ShotOwner,
        target_id: i64,
        shooter_fleet_id: i64,
        power: i32,
        motion: ProjectileMotion,
    ) -> Result<(), CombatWorldError> {
        if shooter_fleet_id == 0 {
            return Err(CombatWorldError::InvalidFleetIdentity);
        }
        let target_index = *self.ship_by_id.get(&target_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[target_index].vitals.is_dead() ||
            !self.physics.ships()[target_index].active ||
            self.ships[target_index].side == owner.shooter_side {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        // A Striker must have a live fleet identity when the bomb is
        // released. Only a later identity mismatch makes damage unattributed.
        if self.fleet_id_by_ship.get(&owner.shooter_id) != Some(&shooter_fleet_id) {
            return Err(CombatWorldError::InvalidFleetIdentity);
        }
        let asset = self.projectile_assets.by_type(12)
            .ok_or(CombatWorldError::InvalidProjectileType(12))?;
        let body = asset.spawn_physics_body(entity_id, motion, 0.0)?;
        let mut shot = CombatProjectile::new_striker_bomb(
            entity_id, owner, power, target_id, shooter_fleet_id,
        )?;
        let target_pose = &self.physics.ships()[target_index].motion;
        let displacement = body.motion.position - target_pose.position;
        let (sin, cos) = target_pose.rotation_degrees.to_radians().sin_cos();
        let local_offset = crate::geometry::Vec2::new(
            displacement.x * cos + displacement.y * sin,
            -displacement.x * sin + displacement.y * cos,
        );
        if let ImpactBehavior::StrikerBomb(fuse) = &mut shot.behavior {
            fuse.set_attachment_offset(local_offset);
            fuse.set_attachment_rotation(body.rotation_degrees - target_pose.rotation_degrees);
        }
        self.add_projectile(shot, body)?;
        // Projectile.Setup captures the targeted StrikerBomb's ordinary
        // outgoing-damage lease, retained through its delayed damage timer.
        self.reserve_projectile_damage(entity_id, target_id)?;
        Ok(())
    }

    pub fn add_ship(
        &mut self,
        ship: CombatShip,
        body: ShipBody,
    ) -> Result<(), CombatWorldError> {
        self.add_ship_inner(ship, body, false)
    }

    fn add_ship_inner(&mut self, ship: CombatShip, body: ShipBody, reserved: bool)
        -> Result<(), CombatWorldError>
    {
        if ship.side <= 0 { return Err(CombatWorldError::InvalidSide); }
        // Ship.Setup spawns living active hulls. Dead/despawned wrappers
        // may be represented by ShipVitals but cannot join the live world:
        // otherwise cached live counts, RL caps and side elimination are
        // incorrect from their first frame.
        if ship.vitals.is_dead() || !body.active {
            return Err(CombatWorldError::InvalidLiveShipSpawn);
        }
        let preallocated = self.reserved_entity_ids.contains(&ship.entity_id);
        if body.id != ship.entity_id ||
            (!reserved && !preallocated && body.id < self.next_entity_id) ||
            self.ship_by_id.contains_key(&ship.entity_id) ||
            self.projectile_by_id.contains_key(&ship.entity_id) ||
            self.obstacle_by_id.contains_key(&ship.entity_id)
        {
            return Err(CombatWorldError::DuplicateEntity);
        }
        let next_id = body.id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?;
        // IDs are validated against every canonical entity registry above.
        // Physics only appends a dense body; scanning historical ship IDs a
        // second time would make initial fleet setup quadratic.
        // Each new entity gets its own lifecycle token, so results from a
        // dead or pooled ship cannot write into a new movement order.
        self.navigation_requests.register_ship(ship.entity_id)?;
        let index = self.physics.insert_prevalidated_ship(body);
        self.reserved_entity_ids.remove(&ship.entity_id);
        self.observe_entity_frontier(next_id);
        debug_assert_eq!(index, self.ships.len());
        self.ship_by_id.insert(ship.entity_id, index);
        *self.live_ships_by_side.entry(ship.side).or_insert(0) += 1;
        if self.physics.ships()[index].motion.mobile {
            *self.live_mobile_ships_by_side.entry(ship.side).or_insert(0) += 1;
        }
        self.live_ship_total += 1;
        self.ships.push(ship);
        Ok(())
    }

    /// An existing source asteroid or breakaway shard arrives with exact
    /// live motion and its pool-owned Create-time speed. Import consumes no
    /// world RNG and retains the corresponding Stage pool profile.
    pub fn spawn_authored_full_collision_asteroid(
        &mut self,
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
    ) -> Result<(), CombatWorldError> {
        let stage = self.full_asteroid_stage.as_ref()
            .ok_or(CombatWorldError::InvalidFragmentationConfiguration)?;
        let allowed_prefab = if is_shard {
            self.fragmentation.as_ref().is_some_and(|fragmentation|
                fragmentation.palette.shard_prefabs().contains(&profile.prefab_number))
        } else {
            stage.prefabs.contains(&profile.prefab_number)
        };
        if !allowed_prefab ||
            profile.speed < 2 ||
            profile.speed as u32 > 2 + stage.settings.asteroid_max_speed_exclusive
                .saturating_sub(1)
        {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let asset = stage.catalog.by_number(profile.prefab_number)
            .ok_or(CombatWorldError::InvalidObstacle)?;
        let original = i32::from(asset.size_class)
            .checked_mul(stage.catalog.health_increment())
            .ok_or(CombatWorldError::InvalidObstacle)?;
        let expected = if is_shard {
            self.fragmentation.as_ref()
                .ok_or(CombatWorldError::InvalidFragmentationConfiguration)?
                .effective_shard_health(profile.prefab_number)?
                .unwrap_or(original)
        } else {
            stage.effective_health(profile.prefab_number)
                .map_err(|_| CombatWorldError::InvalidObstacle)?
                .unwrap_or(original)
        };
        if effective_max_health != expected || health < 0 || health > effective_max_health ||
            (is_delay_killed && (health != 0 || !delay_kill_timer_elapsed.is_finite() ||
                delay_kill_timer_elapsed < 0.0)) ||
            (!is_delay_killed && (health == 0 || delay_kill_timer_elapsed != 0.0)) {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let (mut obstacle, body) = stage.catalog.prepare_spawn(
            profile.prefab_number, entity_id, pose, velocity,
            angular_velocity_degrees, Some(effective_max_health),
        ).map_err(|_| CombatWorldError::InvalidObstacle)?;
        obstacle.vitals.as_mut()
            .ok_or(CombatWorldError::InvalidObstacle)?.health = health;
        if is_delay_killed {
            let timer = ScaledTimer::from_source_phase(
                0.35, delay_kill_timer_elapsed, false, false,
            ).ok_or(CombatWorldError::InvalidObstacle)?;
            self.asteroid_delayed_kills.insert(entity_id, timer);
        }
        if let Err(error) = self.add_obstacle(obstacle, body) {
            self.asteroid_delayed_kills.remove(&entity_id);
            return Err(error);
        }
        if is_shard {
            self.active_shard_prototypes.insert(entity_id, FragmentPrototype {
                prefab_number: profile.prefab_number, speed: profile.speed,
            });
            self.shard_profile_order.insert(entity_id);
        } else {
            self.active_full_asteroid_profiles.insert(entity_id, profile);
            self.full_asteroid_profile_order.insert(entity_id);
        }
        Ok(())
    }

    /// Install a non-colliding asteroid fragment captured from a live source
    /// Level. It participates in the existing render, fade and identity-pool
    /// paths but never enters physical obstacle or navigation indexes.
    pub fn add_authored_asteroid_piece(
        &mut self,
        piece: AsteroidPieceState,
    ) -> Result<(), CombatWorldError> {
        let Some(fragmentation) = self.fragmentation.as_ref() else {
            return Err(CombatWorldError::InvalidFragmentationConfiguration);
        };
        let max_speed = fragmentation.settings.asteroid_max_speed_exclusive;
        if !piece.active || !piece.valid_recovery() ||
            !fragmentation.palette.piece_prefabs().contains(&piece.prototype.prefab_number) ||
            (if max_speed == 0 { piece.prototype.speed != 2 }
                else { piece.prototype.speed < 2 || piece.prototype.speed as u32 >= 2 + max_speed }) ||
            self.pieces.iter().any(|existing| existing.entity_id == piece.entity_id) ||
            self.obstacle_by_id.contains_key(&piece.entity_id) ||
            self.ship_by_id.contains_key(&piece.entity_id) ||
            self.projectile_by_id.contains_key(&piece.entity_id)
        {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let frontier = piece.entity_id.checked_add(1)
            .ok_or(CombatWorldError::EntityIdExhausted)?;
        self.observe_entity_frontier(frontier);
        self.piece_profile_order.insert(piece.entity_id);
        let slot = self.pieces.len();
        self.pieces.push(piece);
        self.activate_asteroid_piece_slot(slot);
        Ok(())
    }

    /// Spawns a concrete authored CollisionAsteroid prefab into the same
    /// physics/combat world as ships and projectiles. Never approximates an
    /// asteroid's hull using a sprite bounding rectangle.
    ///
    /// Training durability follows the caller's established guard; None
    /// restores the normal ConfigData.SizeClass * health increment.
    pub fn spawn_collision_asteroid(
        &mut self,
        catalog: &CollisionAsteroidCatalog,
        prefab_number: u8,
        entity_id: i64,
        pose: Pose,
        linear_velocity: Vec2,
        angular_velocity_degrees: f32,
        effective_max_health: Option<i32>,
    ) -> Result<(), CombatWorldError> {
        let (obstacle, body) = catalog.prepare_spawn(
            prefab_number, entity_id, pose, linear_velocity,
            angular_velocity_degrees, effective_max_health,
        ).map_err(|_| CombatWorldError::InvalidObstacle)?;
        self.add_obstacle(obstacle, body)
    }

    /// Spawn a normal pooled CollisionAsteroid with authentic Stage/Level
    /// edge placement and velocity, rather than requiring callers to pass
    /// arbitrary training-only motion. A Level creates the prototype only
    /// once with create_full_asteroid_prototype and retains it across
    /// pooled acquisition; a shard uses the separate fragment pipeline.
    ///
    /// Scene construction calls this through its World.RandomStream so
    /// independent arenas do not affect each other's placement or training
    /// reproducibility. Destination draw count is returned for inexpensive
    /// per-episode setup diagnostics.
    pub fn spawn_full_collision_asteroid(
        &mut self,
        catalog: &CollisionAsteroidCatalog,
        prototype: FullAsteroidPrototype,
        entity_id: i64,
        settings: FragmentSpawnSettings,
        effective_max_health: Option<i32>,
        random: &mut RandomStream,
    ) -> Result<FullAsteroidMotion, CombatWorldError> {
        if catalog.by_number(prototype.prefab_number).is_none() {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let motion = sample_full_asteroid_motion(settings, prototype, random)
            .map_err(|_error: FullAsteroidSpawnError| CombatWorldError::InvalidObstacle)?;
        self.spawn_collision_asteroid(
            catalog, prototype.prefab_number, entity_id, motion.pose,
            motion.velocity, motion.angular_velocity_degrees,
            effective_max_health,
        )?;
        Ok(motion)
    }

    /// Assign a shared family ID to a shard. Both siblings must have the
    /// same family ID to ignore their collisions.
    /// Other asteroids, ships, and shots still collide with shards normally.
    pub fn register_asteroid_shard(
        &mut self,
        shard_id: i64,
        family_id: i64,
    ) -> Result<(), CombatWorldError> {
        let &index = self.obstacle_by_id.get(&shard_id)
            .ok_or(CombatWorldError::UnknownObstacle)?;
        if family_id <= 0 ||
            self.obstacles[index].kind != ObstacleKind::CollisionAsteroid {
            return Err(CombatWorldError::InvalidObstacle);
        }
        self.asteroid_shard_family.insert(shard_id, family_id);
        Ok(())
    }

    /// Add a static obstacle or map border from its verified prefab shape.
    /// Placement may be supplied by the owning map; None uses the actual
    /// authored prefab transform. The shape is shared, never reconstructed
    /// from a visual bounding rectangle.
    pub fn spawn_box_obstacle(
        &mut self,
        catalog: &BoxObstacleCatalog,
        name: &str,
        entity_id: i64,
        override_pose: Option<Pose>,
    ) -> Result<(), CombatWorldError> {
        let asset = catalog.by_name(name)
            .ok_or(CombatWorldError::InvalidObstacle)?;
        let (obstacle, body) = asset.prepare_spawn(entity_id, override_pose)?;
        self.add_obstacle(obstacle, body)
    }

    /// Live authored instance of a verified primary BoxCollider2D. Unity
    /// may resize/rotate a nested collider after prefab load; copy its real
    /// four corners once, with no alternate collision or pathfinding core.
    pub fn spawn_authored_box_obstacle(
        &mut self, catalog: &BoxObstacleCatalog, prefab_name: &str,
        entity_id: i64, pose: Pose, corners: [Vec2; 4],
    ) -> Result<(), CombatWorldError> {
        let asset = catalog.by_name(prefab_name)
            .ok_or(CombatWorldError::InvalidObstacle)?;
        let (obstacle, body) = asset.prepare_spawn_live_box(
            entity_id, pose, corners,
        )?;
        self.add_obstacle(obstacle, body)
    }

    /// Spawn live Unity-authored box geometry without requiring a matching
    /// prefab entry. The source snapshot supplies the actual obstacle kind,
    /// layer, pose and transformed primary-collider corners.
    pub fn spawn_live_box_obstacle(
        &mut self, entity_id: i64, pose: Pose, layer: u8,
        kind: ObstacleKind, corners: [Vec2; 4],
    ) -> Result<(), CombatWorldError> {
        if !matches!(kind, ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let shape = crate::box_obstacle_assets::live_box_shape(corners)
            .map_err(|_| CombatWorldError::InvalidObstacle)?;
        let body = ObstacleBody::new(entity_id, pose, layer, shape, Vec2::ZERO, 0.0)?;
        let obstacle = CombatObstacle {
            entity_id, kind, vitals: None, size_class: 0,
        };
        self.add_obstacle(obstacle, body)
    }

    /// A generated box keeps the same collider path as an authored placement.
    pub fn spawn_next_authored_box_obstacle(
        &mut self, catalog: &BoxObstacleCatalog, prefab_name: &str,
        pose: Pose, corners: [Vec2; 4],
    ) -> Result<i64, CombatWorldError> {
        let id = self.reserve_entity_ids(1)?;
        self.spawn_authored_box_obstacle(catalog, prefab_name, id, pose, corners)?;
        Ok(id)
    }

    /// Spawn the standalone authored concave Polygon Obstacle without
    /// treating its proximity sensor as a second damage collider.
    pub fn spawn_polygon_obstacle(
        &mut self,
        catalog: &PolygonObstacleCatalog,
        entity_id: i64,
        override_pose: Option<Pose>,
    ) -> Result<(), CombatWorldError> {
        let (obstacle, body) = catalog.prepare_spawn(entity_id, override_pose)
            .map_err(|_| CombatWorldError::InvalidObstacle)?;
        self.add_obstacle(obstacle, body)
    }

    /// Authored runtime polygon outline from the live primary collider.
    /// Both the renderer and headless simulator reference the same
    /// collision vertices and original prefab type, with no other
    /// obstacle implementation or gameplay-dependent conversion.
    pub fn spawn_authored_polygon_obstacle(
        &mut self, catalog: &PolygonObstacleCatalog,
        entity_id: i64, pose: Pose, vertices: Vec<Vec2>,
    ) -> Result<(), CombatWorldError> {
        self.spawn_authored_polygon_obstacle_paths(catalog, entity_id, pose, vec![vertices])
    }

    pub fn spawn_authored_polygon_obstacle_paths(
        &mut self, catalog: &PolygonObstacleCatalog,
        entity_id: i64, pose: Pose, paths: Vec<Vec<Vec2>>,
    ) -> Result<(), CombatWorldError> {
        let (obstacle, body) = catalog.prepare_spawn_live_paths(
            entity_id, pose, paths,
        ).map_err(|_| CombatWorldError::InvalidObstacle)?;
        self.add_obstacle(obstacle, body)
    }

    /// Spawn any live Unity-authored static collider through the shared
    /// physics body and obstacle registries. Geometry is validated once at
    /// import and shared as an immutable ShipShape across native worlds.
    pub fn spawn_live_static_geometry_obstacle(
        &mut self, entity_id: i64, pose: Pose, layer: u8,
        kind: ObstacleKind, shape: ShipShape,
    ) -> Result<(), CombatWorldError> {
        if !matches!(kind, ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let body = ObstacleBody::new(entity_id, pose, layer, shape, Vec2::ZERO, 0.0)?;
        let obstacle = CombatObstacle { entity_id, kind, vitals: None, size_class: 0 };
        self.add_obstacle(obstacle, body)
    }

    /// Existing native-authored path adapter; all collider types converge on
    /// the same validated live-shape registration path.
    pub fn spawn_live_polygon_obstacle(
        &mut self, entity_id: i64, pose: Pose, layer: u8,
        kind: ObstacleKind, paths: Vec<Vec<Vec2>>,
    ) -> Result<(), CombatWorldError> {
        let shape = crate::polygon_obstacle_assets::live_polygon_shape(paths)
            .map_err(|_| CombatWorldError::InvalidObstacle)?;
        self.spawn_live_static_geometry_obstacle(entity_id, pose, layer, kind, shape)
    }

    pub fn spawn_live_circle_obstacle(
        &mut self, entity_id: i64, pose: Pose, layer: u8,
        kind: ObstacleKind, offset: Vec2, radius: f32,
    ) -> Result<(), CombatWorldError> {
        if !offset.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return Err(CombatWorldError::InvalidObstacle);
        }
        self.spawn_live_static_geometry_obstacle(
            entity_id, pose, layer, kind, ShipShape::Circle { offset, radius },
        )
    }

    /// Obstacles use the same world-local geometry and collision matrix
    /// as ships and projectiles. Callers MUST supply the actual obstacle
    /// collider: this path never substitutes a bounding-circle heuristic.
    pub fn add_obstacle(
        &mut self,
        obstacle: CombatObstacle,
        mut body: ObstacleBody,
    ) -> Result<(), CombatWorldError> {
        let preallocated = self.reserved_entity_ids.contains(&obstacle.entity_id);
        if body.id != obstacle.entity_id ||
            (body.id < self.next_entity_id && !preallocated) ||
            self.ship_by_id.contains_key(&body.id) ||
            self.projectile_by_id.contains_key(&body.id) ||
            self.obstacle_by_id.contains_key(&body.id)
        {
            return Err(CombatWorldError::DuplicateEntity);
        }
        // The canonical obstacle registry represents physical participants
        // that are active at spawn. Accepting a disabled collider here would
        // leave a live gameplay obstacle that targeting and mining can see
        // while physics excludes it from all collisions.
        if !body.active || (matches!(obstacle.kind,
            ObstacleKind::CollisionAsteroid | ObstacleKind::MiningAsteroid) &&
            !obstacle.vitals.is_some_and(|v| !v.is_dead &&
                (v.health > 0 || (obstacle.kind == ObstacleKind::CollisionAsteroid &&
                    v.health == 0 && self.asteroid_delayed_kills.contains_key(&obstacle.entity_id)))))
        {
            return Err(CombatWorldError::InvalidObstacle);
        }
        let next_id = body.id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?;
        let is_asteroid = obstacle.kind == ObstacleKind::CollisionAsteroid;
        let obstacle_kind = obstacle.kind;
        let moving_static = obstacle_kind == ObstacleKind::StaticObstacle &&
            (body.linear_velocity.length_squared() > 0.0 ||
             body.angular_velocity_degrees != 0.0);
        let entity_id = obstacle.entity_id;
        body.tracks_body_contacts = is_asteroid;
        // MapBorder.OnTriggerEnter2D needs only ship entries. Keep the
        // old asteroid-only obstacle-pair and proximity search cost.
        // A charging Barge is destroyed by StaticObstacle.ShipCollision,
        // while noncharging ships pass through its ordinary source trigger.
        // Use the same physical entry stream as MapBorder/CollisionAsteroid,
        // not a new per-ship collision approximation.
        body.tracks_ship_contacts =
            is_asteroid || matches!(obstacle_kind,
                ObstacleKind::MapBorder | ObstacleKind::StaticObstacle);
        let authored = (!matches!(obstacle_kind,
            ObstacleKind::CollisionAsteroid | ObstacleKind::AsteroidPiece)).then(||
                AuthoredObstacleRecovery {
                    kind: obstacle_kind, size_class: obstacle.size_class,
                    geometry: body.recovery_geometry(), map_object: None, lethal: false,
                });
        if let Some(&index) = self.free_obstacle_slots.last() {
            self.physics.replace_ended_obstacle(index, body)?;
            self.free_obstacle_slots.pop();
            self.obstacle_slot_reuses += 1;
            debug_assert!(!self.obstacle_by_id.contains_key(&self.obstacles[index].entity_id));
            self.obstacle_by_id.insert(obstacle.entity_id, index);
            self.obstacles[index] = obstacle;
        } else {
            let index = self.physics.insert_prevalidated_obstacle(body);
            debug_assert_eq!(index, self.obstacles.len());
            self.obstacle_by_id.insert(obstacle.entity_id, index);
            self.obstacles.push(obstacle);
        }
        if let Some(authored) = authored {
            self.authored_obstacle_recovery.insert(entity_id, authored);
        }
        self.reserved_entity_ids.remove(&entity_id);
        self.observe_entity_frontier(next_id);
        if is_asteroid || obstacle_kind == ObstacleKind::StaticObstacle {
            self.navigation_geometry_epoch = self.navigation_geometry_epoch.wrapping_add(1);
        }
        if obstacle_kind == ObstacleKind::StaticObstacle {
            self.static_navigation_revision =
                self.static_navigation_revision.wrapping_add(1);
            self.moving_static_navigation_obstacles |= moving_static;
        }
        if is_asteroid {
            self.asteroid_border_states.insert(entity_id, AsteroidBorderState::default());
        }
        if obstacle_kind == ObstacleKind::MiningAsteroid {
            // Entity IDs are monotonic in the shared world, even with
            // recycled dense obstacle slots.
            self.mining_obstacle_ids.push(entity_id);
        }
        Ok(())
    }

    pub fn add_projectile(
        &mut self,
        projectile: CombatProjectile,
        body: ProjectileBody,
    ) -> Result<(), CombatWorldError> {
        // This world only creates active shots. Every ended shot is recorded
        // once in free_projectile_slots and every reused slot is removed
        // there; accepting an initially inactive shot would break that
        // invariant and the O(1) live-projectile count.
        if !body.active {
            return Err(CombatWorldError::InvalidLiveProjectileSpawn);
        }
        let preallocated = self.reserved_entity_ids.contains(&projectile.entity_id);
        if body.id != projectile.entity_id ||
            (body.id < self.next_entity_id && !preallocated) ||
            self.ship_by_id.contains_key(&projectile.entity_id) ||
            self.projectile_by_id.contains_key(&projectile.entity_id) ||
            self.obstacle_by_id.contains_key(&projectile.entity_id)
        {
            return Err(CombatWorldError::DuplicateEntity);
        }
        let next_id = body.id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?;
        let body_root = body.motion.attribution.root_shot_id;
        let projectile_id = projectile.entity_id;
        // The longest combat run must use memory proportional to maximum
        // concurrent shots, not to every shot ever fired. World IDs remain
        // monotonic even when a dormant physical/metadata slot is recycled.
        if let Some(&index) = self.free_projectile_slots.last() {
            self.physics.replace_ended_projectile_prevalidated(index, body)?;
            self.free_projectile_slots.pop();
            self.projectile_slot_reuses += 1;
            self.projectile_by_id.remove(&self.projectiles[index].entity_id);
            self.projectile_by_id.insert(projectile.entity_id, index);
            self.projectiles[index] = projectile;
        } else {
            let index = self.physics.insert_prevalidated_projectile(body);
            debug_assert_eq!(index, self.projectiles.len());
            self.projectile_by_id.insert(projectile.entity_id, index);
            self.projectiles.push(projectile);
        }
        self.reserved_entity_ids.remove(&projectile_id);
        self.observe_entity_frontier(next_id);
        // Continuations join an existing tracked policy turret root before
        // the parent ends. An ordinary game shot creates no RL root.
        if body_root != projectile_id {
            self.shot_outcomes.continued(body_root);
        }
        Ok(())
    }

    /// Only an actual policy-controlled turret launch enables an RL
    /// projectile root; explosions and other ordinary game shots are not
    /// implicitly rewarded as misses. The projectile is already created.
    fn track_policy_projectile_root(&mut self, projectile_id: i64)
        -> Result<(), CombatWorldError>
    {
        let index = *self.projectile_by_id.get(&projectile_id)
            .ok_or(CombatWorldError::UnknownProjectile)?;
        let body = &self.physics.projectiles()[index];
        if !body.active ||
            body.motion.attribution.root_shot_id != projectile_id {
            return Err(CombatWorldError::UnknownProjectile);
        }
        let owner = self.projectiles[index].owner;
        self.shot_outcomes.launched(
            projectile_id, owner.shooter_id, owner.shooter_side,
        );
        Ok(())
    }

    /// Restore one source-tracked projectile root after all authored shots
    /// have been installed. Its continuation count must match live bodies.
    pub fn restore_tracked_projectile_root(
        &mut self, root_id: i64, shooter_id: i64, shooter_side: i32,
        live: usize, contact: bool, near: bool,
    ) -> Result<(), CombatWorldError> {
        let observed = self.physics.projectiles().iter().filter(|body|
            body.active && body.motion.attribution.root_shot_id == root_id
        ).count();
        if observed != live {
            return Err(CombatWorldError::InvalidRecoveryCheckpoint);
        }
        self.shot_outcomes.restore_live_root(
            root_id, shooter_id, shooter_side, live, contact, near,
        ).map_err(|_| CombatWorldError::InvalidRecoveryCheckpoint)
    }

    /// Root metrics are updated at actual launch/continuation/end.
    pub fn projectile_outcome_measurements(&self) -> ProjectileOutcomeMeasurements {
        self.shot_outcomes.measurements()
    }

    /// Source RlProjectileNearMissTelemetry.Travel, called only for real
    /// active policy projectile roots that have neither contacted an enemy
    /// nor already marked a near miss. It shares the physical ship grid
    /// with Barge contact work; there is no per-shot full-ship scan.
    fn update_policy_projectile_near_passes(&mut self, dt: f32, integrated_id_limit: i64) {
        if self.shot_outcomes.measurements().in_flight_roots == 0 {
            return;
        }
        for slot in 0..self.physics.active_projectile_indices().len() {
            // Release the immutable registry borrow before the exact
            // proximity query mutates the shared physics spatial grid.
            let index = self.physics.active_projectile_indices()[slot];
            if self.projectiles[index].entity_id < integrated_id_limit {
                self.update_policy_projectile_near_pass(index, dt);
            }
        }
    }

    fn update_policy_projectile_near_pass(&mut self, index: usize, dt: f32) {
        let root = self.physics.projectiles()[index]
            .motion.attribution.root_shot_id;
        if !self.shot_outcomes.needs_nearness(root) { return; }
        let shooter_side = self.projectiles[index].owner.shooter_side;
        if self.physics.projectile_near_candidates(
            index, dt, NEAR_MISS_DISTANCE, &mut self.projectile_near_candidates,
        ) {
            self.shot_outcomes.record_ship_grid_rebuild();
        }
        self.shot_outcomes.record_near_candidates(
            self.projectile_near_candidates.len(),
        );
        for &candidate in &self.projectile_near_candidates {
            let target = &self.ships[candidate];
            if target.side == shooter_side || target.vitals.is_dead() {
                continue;
            }
            self.shot_outcomes.record_near_hull_check();
            if self.physics.projectile_passed_near_ship(
                index, candidate, dt, NEAR_MISS_DISTANCE,
            ) {
                self.shot_outcomes.near_enemy(root);
                break;
            }
        }
    }

    /// Bind the existing weapon's outgoing-damage reservation exactly once.
    /// Projectile.Setup only captures this handle; it never creates a second
    /// reservation. The final weapon port will call this when firing.
    pub fn reserve_projectile_damage(
        &mut self,
        projectile_id: i64,
        target_id: i64,
    ) -> Result<DamageStatus, CombatWorldError> {
        let shot_index = *self.projectile_by_id.get(&projectile_id)
            .ok_or(CombatWorldError::UnknownProjectile)?;
        let target_index = *self.ship_by_id.get(&target_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        // These contacts were captured while both colliders were active.
        // A prior projectile in this same ordered batch may since have
        // killed the target; Unity's basic Projectile.ShipCollision still
        // consumes that queued entry, so do not discard it on retirement.
        if !self.physics.projectiles()[shot_index].active ||
            !self.physics.ships()[target_index].active {
            return Err(CombatWorldError::Reservation(ReservationError::TargetUnavailable));
        }
        let shot = &self.projectiles[shot_index];
        let health = self.ships[target_index].vitals.health();
        Ok(self.reservations.reserve(
            projectile_id, shot.owner.shooter_side, target_id, health, shot.power,
        )?)
    }

    /// The target-selection command can consult the same reserved-damage
    /// counter as GameState.GetShipDamageStatus without copying the ledger.
    pub fn target_damage_status(&mut self, side: i32, target_id: i64)
        -> Result<DamageStatus, CombatWorldError>
    {
        let ship_index = *self.ship_by_id.get(&target_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        Ok(self.reservations.status(
            side, target_id, self.ships[ship_index].vitals.health(),
        ))
    }

    /// Source BombingRun.Execute and Charge.Execute both select targets
    /// through their real Bomb weapons. A squad assigns every target before
    /// activation succeeds. If a later target fails, the old HiveMind
    /// command is still active and MUST retain its original reservations.
    /// Snapshot only at this rare command-activation boundary, not on
    /// per-frame physics/weapon updates. Both the shared damage totals and
    /// weapon-owner bindings commit or roll back together.
    pub fn with_atomic_game_bomb_assignments<T, E>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let original_reservations = self.reservations.clone();
        let original_bindings = self.game_bomb_weapon_by_ship.clone();
        let result = operation(self);
        if !matches!(result.as_ref(), Ok(Some(_))) {
            self.reservations = original_reservations;
            self.game_bomb_weapon_by_ship = original_bindings;
        }
        result
    }

    /// Unity Bomb.SetTargetShip reserves its actual weapon's Bomb.Power
    /// immediately. The Level picks the target using the already-exposed
    /// target_damage_status; even the source's over-reserved random
    /// fallback is legal here. The weapon ID is the stable, unique authored
    /// Level weapon identity, not a substitute ship or projectile ID.
    /// A retarget releases the previous weapon lease exactly once.
    pub fn assign_game_bomb_target(
        &mut self, bomber_id: i64, bomb_weapon_id: i64,
        target_id: i64, power: i32,
    ) -> Result<DamageStatus, CombatWorldError> {
        let &bomber_index = self.ship_by_id.get(&bomber_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let &target_index = self.ship_by_id.get(&target_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let bomber = &self.ships[bomber_index];
        let target = &self.ships[target_index];
        if bomb_weapon_id <= 0 || power < 0 ||
            !matches!(bomber.ship_type, 0 | 10 | 19 | 22) ||
            bomber.vitals.is_dead() || target.vitals.is_dead() ||
            bomber.side == target.side ||
            !self.physics.ships()[bomber_index].active ||
            !self.physics.ships()[target_index].active {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        // The authored Weapon.Id identifies the owner of its lease.
        // The live weapon Power can change independently and must not
        // be frozen by this bookkeeping. Distinct bombers never reuse
        // one authored Level weapon identity.
        match self.game_bomb_weapon_by_ship.get(&bomber_id) {
            Some(&id) if id != bomb_weapon_id =>
                return Err(CombatWorldError::InvalidBombTarget),
            None if self.game_bomb_weapon_by_ship.values()
                .any(|&id| id == bomb_weapon_id) =>
                return Err(CombatWorldError::InvalidBombTarget),
            _ => {}
        }
        let side = bomber.side;
        let health = target.vitals.health();
        // Bomb.SetTargetShip is a single world-owned reservation update.
        // Validate the new total before retiring the existing weapon lease,
        // so a refused retarget cannot leave the old command unreserved.
        let status = self.reservations.retarget(
            bomb_weapon_id, side, target_id, health, power,
        )?;
        self.game_bomb_weapon_by_ship
            .entry(bomber_id).or_insert(bomb_weapon_id);
        Ok(status)
    }

    /// Unity Bomb.ReleaseTargetReservation. Command cancellation,
    /// retargeting and a consumed self-detonation all release this
    /// weapon-owned lease. An already transferred/released lease is inert.
    pub fn release_game_bomb_target(&mut self, bomb_weapon_id: i64) -> bool {
        self.reservations.release(bomb_weapon_id).is_some()
    }

    /// Unity BombingRun.SetFinalize releases each current squad member's
    /// Bomb weapon reservation. The weapon's stable identity is already
    /// owned by this world, so the Level does not need to copy or retain
    /// weapon IDs merely to finalize or supersede a command.
    pub fn release_game_bomb_target_for_ship(&mut self, bomber_id: i64) -> bool {
        let Some(&weapon_id) = self.game_bomb_weapon_by_ship.get(&bomber_id) else {
            return false;
        };
        self.reservations.release(weapon_id).is_some()
    }

    /// Read the canonical Bomb.TargetShip while the weapon itself owns
    /// its reservation. No second target cache is maintained in gameplay.
    /// A transferred Striker bomb's independent projectile reservation is
    /// intentionally NOT a live Bomb.TargetShip; the source weapon clears
    /// its target at transfer. The ship's separate TargetEnemyShipToFollow
    /// lifecycle belongs to the forthcoming BombingRun command adapter.
    pub fn game_bomb_current_target(&self, bomber_id: i64) -> Option<i64> {
        let weapon_id = *self.game_bomb_weapon_by_ship.get(&bomber_id)?;
        self.reservations.held_by(weapon_id).map(|held| held.target_id)
    }

    /// Unity Weapon.DistanceTo uses Collider2D.ClosestPoint, not distance
    /// to the target ship center. The existing read-only exact-hull query
    /// uses the current pose without evicting the shared spatial grid.
    /// BombingRun target ranking must not force a global grid rebuild for
    /// each candidate it inspects.
    pub fn ship_hull_closest_point(
        &self, target_id: i64, origin: Vec2,
    ) -> Option<Vec2> {
        if !origin.is_finite() { return None; }
        let &index = self.ship_by_id.get(&target_id)?;
        if self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active {
            return None;
        }
        Some(self.physics.ships()[index].primary_closest_point_readonly(origin))
    }

    /// Bomb.SetTargetShip reserves at weapon selection time. When its
    /// delivery object is created, transfer that existing lease, not a new
    /// reservation. Cancellation of an unused weapon target calls release
    /// on the original weapon owner instead.
    pub fn transfer_damage_reservation(
        &mut self,
        from_owner_id: i64,
        projectile_id: i64,
    ) -> Result<bool, CombatWorldError> {
        let index = *self.projectile_by_id.get(&projectile_id)
            .ok_or(CombatWorldError::UnknownProjectile)?;
        if !self.physics.projectiles()[index].active {
            return Err(CombatWorldError::UnknownProjectile);
        }
        Ok(self.reservations.transfer(from_owner_id, projectile_id)?)
    }

    /// Return a shot to the dormant state once, release only its OWN
    /// reservation, and notify other gameplay systems in Unity's order.
    /// Rockets transfer their lease to the explosion before calling this.
    fn end_projectile(&mut self, index: usize) {
        // LaserBeam.Kill clears BeamCannon.IsFiringLaserBeam. Centralizing
        // this in the ordinary projectile end path also covers range expiry,
        // shooter death, collider contact, and pooled-slot replacement.
        if matches!(&self.projectiles[index].behavior, ImpactBehavior::Beam { .. }) {
            let shooter_id = self.projectiles[index].owner.shooter_id;
            let id = self.projectiles[index].entity_id;
            if let Some(runtime) = self.ship_weapons.get_mut(&shooter_id) {
                for mount in runtime.turrets.iter_mut().flatten() {
                    if mount.active_beam_projectile_id == Some(id) {
                        mount.active_beam_projectile_id = None;
                    }
                }
            }
        }
        let projectile = &self.physics.projectiles()[index];
        if !projectile.active {
            return;
        }
        let id = projectile.id;
        let root = projectile.motion.attribution.root_shot_id;
        self.physics.retire_projectile(index);
        self.reservations.release(id);
        self.free_projectile_slots.push(index);
        self.events.push(CombatEvent::ProjectileEnded { projectile_id: id });
        if let Some(result) = self.shot_outcomes.ended(root) {
            self.events.push(CombatEvent::ProjectileRootCompleted(result));
        }
    }

    /// A rocket's explosion has a distinct native entity identity but the
    /// original root-shot ID, command outcome and shooter/fleet ownership.
    /// Its damage reservation transfers without ever being counted twice.
    fn spawn_rocket_explosion(&mut self, rocket_index: usize)
        -> Result<(), CombatWorldError>
    {
        let rocket = &self.projectiles[rocket_index];
        let parent_id = rocket.entity_id;
        let parent_body = &self.physics.projectiles()[rocket_index];
        let origin = parent_body.motion.position;
        let attribution = parent_body.motion.attribution;
        let owner = rocket.owner;
        let source_turret_slot = rocket.source_turret_slot;
        let power = rocket.power;
        let asset = self.projectile_assets.by_type(13)
            .ok_or(CombatWorldError::InvalidProjectileType(13))?.clone();
        let continuation_id = self.reserve_entity_ids(1)?;
        // RocketExplosion.Setup is untargeted and stationary: its 0 range
        // is valid because RocketExplosion.FixedUpdate skips range expiry.
        let motion = ProjectileMotion::new(
            origin, 0.0, 0.0, 0.0,
            attribution.root_shot_id, attribution.command_outcome_id,
        );
        self.spawn_projectile(&asset, continuation_id, owner, power, motion, 0.0)?;
        self.projectiles[self.projectile_by_id[&continuation_id]].source_turret_slot = source_turret_slot;
        self.reservations.transfer(parent_id, continuation_id)?;
        self.events.push(CombatEvent::ProjectileContinued {
            parent_id, continuation_id,
        });
        Ok(())
    }

    /// SplitterShot.KillSequence spawns BeeSmall ballistic children before
    /// ending the parent. Each new child keeps the parent root-shot/command
    /// attribution and shooter, but has NO target damage reservation.
    /// The hit ship is ignored by children spawned from a ship impact.
    fn spawn_split_children(
        &mut self,
        parent_index: usize,
        contacted_ship_id: Option<i64>,
    ) -> Result<(), CombatWorldError> {
        let count = match &self.projectiles[parent_index].behavior {
            ImpactBehavior::Splitter { split_count } => usize::from(*split_count),
            _ => return Err(CombatWorldError::InvalidProjectileType(
                self.projectiles[parent_index].projectile_type,
            )),
        };
        let parent = &self.physics.projectiles()[parent_index].motion;
        let origin = parent.position;
        let distance = (origin - parent.starting_position).length_squared().sqrt();
        let angle = parent.angle_radians;
        let range = parent.range;
        let attribution = parent.attribution;
        let owner = self.projectiles[parent_index].owner;
        let power = self.projectiles[parent_index].power;
        let parent_id = self.projectiles[parent_index].entity_id;
        let source_turret_slot = self.projectiles[parent_index].source_turret_slot;
        let child_asset = self.projectile_assets.by_type(1)
            .ok_or(CombatWorldError::InvalidProjectileType(1))?.clone();
        let speed = child_asset.shot_speed
            .ok_or(CombatWorldError::InvalidProjectileType(1))?;
        let first_child_id = self.reserve_entity_ids(
            i64::try_from(count).map_err(|_| CombatWorldError::EntityIdExhausted)?,
        )?;
        for (index, fragment) in split_fragments(
            count, angle, distance, range, power, contacted_ship_id,
        ).into_iter().enumerate() {
            let child_id = first_child_id + index as i64;
            let motion = ProjectileMotion::new(
                origin, speed, fragment.angle_radians, range,
                attribution.root_shot_id, attribution.command_outcome_id,
            );
            self.spawn_projectile(
                &child_asset, child_id, owner, fragment.power, motion,
                -fragment.angle_radians.to_degrees(),
            )?;
            self.projectiles[self.projectile_by_id[&child_id]].source_turret_slot = source_turret_slot;
            if let Some(ignored_ship) = fragment.ignore_ship_id {
                if let Some(&index) = self.projectile_by_id.get(&child_id) {
                    self.projectiles[index].ignored_ships.insert(ignored_ship);
                }
            }
            self.events.push(CombatEvent::ProjectileContinued {
                parent_id, continuation_id: child_id,
            });
        }
        Ok(())
    }

    /// Animation/fuse completion and game cleanup use this same end path.
    /// In particular, a rocket explosion releases the reservation it
    /// inherited, even though its projectile Target reference is null.
    pub fn end_projectile_by_id(&mut self, id: i64)
        -> Result<(), CombatWorldError>
    {
        let index = *self.projectile_by_id.get(&id)
            .ok_or(CombatWorldError::UnknownProjectile)?;
        self.end_projectile(index);
        Ok(())
    }

    /// Rocket.Setup registers a repeating 0.1-second ScaledTimer with an
    /// ordinary delayed first callback. Gameplay callbacks use the rendered clock;
    /// headless Worlds retain fixed time. Due velocity changes are applied
    /// before physics and only touch active rocket bodies.
    fn update_rocket_timers(&mut self, dt: f32) {
        let rendered_clock = self.rendered_game_clock;
        for slot in 0..self.physics.active_projectile_indices().len() {
            let index = self.physics.active_projectile_indices()[slot];
            let shot = &mut self.projectiles[index];
            let ImpactBehavior::Rocket {
                acceleration_timer, max_speed, pending_rendered_accelerations,
            } =
                &mut shot.behavior else { continue };
            let accelerations = if rendered_clock {
                std::mem::take(pending_rendered_accelerations)
            } else if let Some(due) = acceleration_timer.begin_update(dt) {
                acceleration_timer.finish_update(due);
                1
            } else { 0 };
            for _ in 0..accelerations {
                let body = &mut self.physics.projectiles_mut()[index];
                body.motion.velocity =
                    rocket_accelerated_velocity(body.motion.velocity, *max_speed);
            }
        }
    }

    /// Gameplay AnimationClip events operate on the same world-owned
    /// collision shapes used by graphical gameplay and headless training.
    /// All due events are consumed in clip order; callbacks can affect
    /// broadphase contacts during the physics step immediately below.
    fn update_explosion_timelines(&mut self, dt: f32) -> Result<(), CombatWorldError> {
        let rendered_clock = self.rendered_game_clock;
        let mut slot = 0;
        while slot < self.physics.active_projectile_indices().len() {
            let index = self.physics.active_projectile_indices()[slot];
            if !self.projectiles[index].is_explosion() {
                slot += 1;
                continue;
            }
            if !rendered_clock {
                self.projectiles[index].advance_explosion_timeline(dt);
            }
            let alive = self.apply_due_explosion_actions(index, rendered_clock)?;
            // Kill removes this sorted slot; visit the next element which
            // shifted into its place without skipping a live explosion.
            if alive && self.physics.projectiles()[index].active {
                slot += 1;
            }
        }
        Ok(())
    }

    fn apply_due_explosion_actions(&mut self, index: usize, rendered_clock: bool)
        -> Result<bool, CombatWorldError>
    {
        loop {
            let action = if rendered_clock {
                self.projectiles[index].next_rendered_explosion_action()
            } else {
                self.projectiles[index].next_explosion_action()
            };
            let Some(action) = action else { break };
            match action {
                ExplosionAction::SetRadius(radius) => {
                    let offset = match self.physics.projectiles()[index].shape() {
                        Some(ShipShape::Circle { offset, .. }) => *offset,
                        _ => return Err(CombatWorldError::Physics(
                            PhysicsError::InvalidCollider,
                        )),
                    };
                    self.physics.projectiles_mut()[index].replace_shape(
                        Some(ShipShape::Circle { offset, radius }),
                    )?;
                }
                ExplosionAction::SetHarmless => {
                    self.projectiles[index].set_explosion_harmless(true);
                }
                ExplosionAction::Kill => {
                    // This is the same idempotent cleanup used for an
                    // explicit end, including transferred reservations
                    // and pooled physical/metadata storage.
                    self.end_projectile(index);
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn live_bomb_target_pose(&self, fuse: &StrikerBombFuse) -> Option<Pose> {
        let index = *self.ship_by_id.get(&fuse.contacted_ship_id())?;
        let target = &self.physics.ships()[index];
        if !target.active || self.ships[index].vitals.is_dead() { return None; }
        Some(Pose {
            position: target.motion.position,
            rotation_degrees: target.motion.rotation_degrees,
        })
    }

    fn live_bomb_attachment(&self, fuse: &StrikerBombFuse) -> Option<Vec2> {
        self.live_bomb_target_pose(fuse).map(|pose| pose.transform_point(fuse.local_attachment_offset()))
    }

    /// Advance script-driven bombs. Their physics bodies have no collider
    /// or velocity; the bomb remains allocated through both callback stages.
    fn update_striker_bombs(&mut self, dt: f32) -> Result<(), CombatWorldError> {
        let rendered_clock = self.rendered_game_clock;
        let mut slot = 0;
        while slot < self.physics.active_projectile_indices().len() {
            let index = self.physics.active_projectile_indices()[slot];
            let (target_id, shooter_fleet_id, local_offset, attachment) = {
                let ImpactBehavior::StrikerBomb(fuse) =
                    &self.projectiles[index].behavior else {
                        slot += 1;
                        continue;
                    };
                (fuse.contacted_ship_id(), fuse.shooter_fleet_ship_id(),
                    fuse.local_attachment_offset(),
                    self.live_bomb_attachment(fuse))
            };
            let target_alive = attachment.is_some();
            if let Some(point) = attachment {
                self.physics.projectiles_mut()[index].motion.position = point;
            }
            let (first_action, second_action) = {
                let ImpactBehavior::StrikerBomb(fuse) =
                    &mut self.projectiles[index].behavior else {
                        slot += 1;
                        continue;
                    };
                if rendered_clock {
                    fuse.advance_rendered(target_alive)
                } else {
                    (Some(fuse.advance(dt, target_alive)), None)
                }
            };
            for action in [first_action, second_action].into_iter().flatten() {
                match action {
                BombAction::None => {}
                BombAction::Detonated => {
                    self.events.push(CombatEvent::BombDetonated {
                        projectile_id: self.projectiles[index].entity_id,
                        target_id,
                        origin: Some(self.physics.projectiles()[index].motion.position),
                        target_local_offset: Some(local_offset),
                    });
                }
                BombAction::EndWithoutDamage => self.end_projectile(index),
                BombAction::ApplyDamageAndEnd => {
                    // The fuse is still the original owner until DamageAndKill.
                    // Invalid shooter identity turns this into unattributed
                    // physical damage, not credit to a recycled ship wrapper.
                    let owner = self.projectiles[index].owner;
                    let identity_valid = self.fleet_id_by_ship
                        .get(&owner.shooter_id)
                        .is_some_and(|value| *value == shooter_fleet_id);
                    let power = self.projectiles[index].power;
                    let projectile_id = self.projectiles[index].entity_id;
                    let attribution = self.physics.projectiles()[index].motion.attribution;
                    if target_alive {
                        let target_index = *self.ship_by_id.get(&target_id)
                            .ok_or(CombatWorldError::UnknownShip)?;
                        let target = &mut self.ships[target_index];
                        if let Some(delta) = target.vitals.apply_damage(power, self.shots_harmless)? {
                            self.reservations.target_health_changed(target_id, target.vitals.health());
                            if identity_valid {
                                self.events.push(CombatEvent::Hit(HitEvent::new(
                                    projectile_id, attribution.root_shot_id,
                                    owner.shooter_id, target_id,
                                    owner.shooter_side, target.side,
                                    attribution.command_outcome_id,
                                    crate::combat::DamageSource::Bomb, delta, false,
                                )));
                            } else {
                                self.events.push(CombatEvent::UnattributedDamage { target_id, delta });
                            }
                            if delta.killed {
                                self.retire_dead_ship(
                                    target_index,
                                    if identity_valid { owner.shooter_id } else { 0 },
                                    if identity_valid { attribution.command_outcome_id } else { 0 },
                                )?;
                            }
                        }
                    }
                    self.end_projectile(index);
                }
                }
            }
            // Removing a bomb shifts the next live slot into this position.
            // Do not skip that shot, or process a retired pool entry.
            if self.physics.projectiles()[index].active {
                slot += 1;
            }
        }
        Ok(())
    }

    /// Gameplay rocket, StrikerBomb, and explosion animation timers use rendered scaled
    /// time. Their state is advanced now and applied before the next physics
    /// integration, so collision and target mutations remain centralized.
    pub fn advance_rendered_game_projectile_timers(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 { return; }
        for &index in self.physics.active_projectile_indices() {
            match &mut self.projectiles[index].behavior {
                ImpactBehavior::StrikerBomb(fuse) => fuse.queue_rendered_delta(dt),
                ImpactBehavior::Rocket {
                    acceleration_timer, pending_rendered_accelerations, ..
                } => {
                    if let Some(due) = acceleration_timer.begin_update(dt) {
                        acceleration_timer.finish_update(due);
                        *pending_rendered_accelerations =
                            (*pending_rendered_accelerations).saturating_add(1);
                    }
                }
                ImpactBehavior::Explosion { timeline, .. } => {
                    timeline.advance_rendered(dt);
                }
                _ => {}
            }
        }
    }

    fn resolve_contact(&mut self, contact: TriggerEnter) -> Result<(), CombatWorldError> {
        let Some(&shot_index) = self.projectile_by_id.get(&contact.projectile_id) else {
            return Ok(());
        };
        let Some(&ship_index) = self.ship_by_id.get(&contact.ship_id) else {
            return Ok(());
        };
        if !self.physics.projectiles()[shot_index].active ||
            (!self.physics.ships()[ship_index].active &&
                !self.ships[ship_index].vitals.is_dead()) {
            return Ok(());
        }

        // Scope mutable shot-state borrow before changing the world or
        // returning the projectile to its pool. This is also the source's
        // ContactTarget-before-LogAttackingDamage event ordering.
        let target = &self.ships[ship_index];
        let shot = &mut self.projectiles[shot_index];
        let owner = shot.owner;
        let shot_type = shot.projectile_type;
        let mut ends_projectile = false;
        let mut accepted_power = None;
        let mut rocket_explodes = false;
        let mut split_on_contact = false;

        match &mut shot.behavior {
            ImpactBehavior::StrikerBomb(_) => {},
            ImpactBehavior::Explosion { contacts: explosion, .. } => {
                if explosion.accept_ship(
                    target.entity_id, owner.shooter_side,
                    owner.shooter_is_fire_barge, target.side,
                    shot_type == 15, target.vitals.is_dead(),
                ) {
                    accepted_power = Some(shot.power);
                }
            }
            ImpactBehavior::Rocket { .. } => {
                if can_basic_projectile_damage(
                    owner.shooter_side, owner.shooter_is_fire_barge,
                    target.side, shot.ignored_ships.contains(&target.entity_id),
                ) {
                    // Rocket.ShipCollision calls ContactTarget -> AddExplosion
                    // -> Kill, but never deals direct rocket damage.
                    rocket_explodes = true;
                }
            }
            ImpactBehavior::Splitter { .. } => {
                if can_basic_projectile_damage(
                    owner.shooter_side, owner.shooter_is_fire_barge,
                    target.side, shot.ignored_ships.contains(&target.entity_id),
                ) {
                    // SplitterShot.ContactTarget calls KillSequence(target)
                    // before the original shot's damage is recorded.
                    accepted_power = Some(shot.power);
                    ends_projectile = true;
                    split_on_contact = true;
                }
            }
            ImpactBehavior::Direct => {
                if can_basic_projectile_damage(
                    owner.shooter_side, owner.shooter_is_fire_barge,
                    target.side, shot.ignored_ships.contains(&target.entity_id),
                ) {
                    accepted_power = Some(shot.power);
                    ends_projectile = true;
                }
            }
            ImpactBehavior::Penetrating(piercing) |
            ImpactBehavior::Beam { piercing, .. } => {
                if can_basic_projectile_damage(
                    owner.shooter_side, owner.shooter_is_fire_barge,
                    target.side, shot.ignored_ships.contains(&target.entity_id),
                ) {
                    if let Some(outcome) = piercing.contact_ship(
                        target.entity_id, target.vitals.health(),
                    ) {
                        accepted_power = Some(outcome.damage_requested);
                        ends_projectile = outcome.ends_projectile;
                        shot.power = outcome.remaining_power;
                    }
                }
            }
        }

        // Source EnemyContact marks the root before a rocket's early
        // Kill or a direct/split shot's Ended callback can finalize it.
        if (rocket_explodes || accepted_power.is_some()) &&
            owner.shooter_side != self.ships[ship_index].side {
            let root = self.physics.projectiles()[shot_index]
                .motion.attribution.root_shot_id;
            self.shot_outcomes.enemy_contact(root);
        }
        if rocket_explodes {
            self.spawn_rocket_explosion(shot_index)?;
            self.end_projectile(shot_index);
            return Ok(());
        }
        if split_on_contact {
            self.spawn_split_children(shot_index, Some(contact.ship_id))?;
        }
        if ends_projectile {
            self.end_projectile(shot_index);
        }
        if let Some(power) = accepted_power {
            let attribution = self.physics.projectiles()[shot_index].motion.attribution;
            let target = &mut self.ships[ship_index];
            if let Some(delta) = target.vitals.apply_damage(power, self.shots_harmless)? {
                self.reservations.target_health_changed(target.entity_id, target.vitals.health());
                let source = match shot_type {
                    14 if owner.self_detonation => DamageSource::Explosion,
                    14 => DamageSource::DeathExplosion,
                    _ => DamageSource::Gun,
                };
                self.events.push(CombatEvent::Hit(HitEvent::new(
                    contact.projectile_id, attribution.root_shot_id,
                    owner.shooter_id, target.entity_id,
                    owner.shooter_side, target.side,
                    attribution.command_outcome_id,
                    source, delta, false,
                )));
                if delta.killed {
                    self.retire_dead_ship(
                        ship_index, owner.shooter_id, attribution.command_outcome_id,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Projectile.ContactObstacle is distinct from ship contact. Ordinary
    /// projectiles process at most one obstacle per fixed step; explosions
    /// drain the full queue and damage each asteroid only once.
    fn resolve_obstacle_contact(
        &mut self,
        contact: ObstacleTriggerEnter,
    ) -> Result<(), CombatWorldError> {
        let Some(&shot_index) = self.projectile_by_id.get(&contact.projectile_id) else {
            return Ok(());
        };
        let Some(&obstacle_index) = self.obstacle_by_id.get(&contact.obstacle_id) else {
            return Ok(());
        };
        if !self.physics.projectiles()[shot_index].active ||
            !self.physics.obstacles()[obstacle_index].active {
            return Ok(());
        }
        let kind = self.obstacles[obstacle_index].kind;
        if kind == ObstacleKind::MapObject {
            return self.resolve_map_object_contact(contact, shot_index, obstacle_index);
        }
        let power = self.projectiles[shot_index].power;
        if self.projectiles[shot_index].is_explosion() {
            // RocketExplosion.ContactObstacle tracks each obstacle at most
            // once, ignores map borders, and damages only collision asteroids.
            let accepted = {
                let ImpactBehavior::Explosion { contacts, .. } =
                    &mut self.projectiles[shot_index].behavior else {
                        unreachable!("checked explosion behavior")
                    };
                contacts.accept_obstacle(
                    contact.obstacle_id,
                    !self.obstacles[obstacle_index].live(),
                    kind == ObstacleKind::MapBorder,
                )
            };
            if accepted && kind == ObstacleKind::CollisionAsteroid {
                self.damage_collision_asteroid(contact, obstacle_index, power);
            }
        } else if matches!(
            &self.projectiles[shot_index].behavior,
            ImpactBehavior::Rocket { .. }
        ) {
            // Rocket.ContactObstacle ends the rocket, but only non-border
            // contacts continue into a new damage-dealing explosion.
            if kind != ObstacleKind::MapBorder {
                self.spawn_rocket_explosion(shot_index)?;
            }
            self.end_projectile(shot_index);
        } else {
            // Projectile.ContactObstacle skips already dead obstacles.
            if !self.obstacles[obstacle_index].live() {
                return Ok(());
            }
            match kind {
                ObstacleKind::MapBorder => {}
                ObstacleKind::CollisionAsteroid => {
                    self.damage_collision_asteroid(contact, obstacle_index, power);
                }
                ObstacleKind::StaticObstacle => {
                    self.events.push(CombatEvent::StaticObstacleImpact {
                        projectile_id: contact.projectile_id,
                        obstacle_id: contact.obstacle_id,
                    });
                }
                ObstacleKind::MiningAsteroid | ObstacleKind::AsteroidPiece => {}
                // Routed to the authoritative MapObject handler above.
                ObstacleKind::MapObject => unreachable!("handled MapObject contact"),
            }
            if kind != ObstacleKind::MapBorder &&
                matches!(&self.projectiles[shot_index].behavior, ImpactBehavior::Splitter { .. })
            {
                self.spawn_split_children(shot_index, None)?;
            }
            self.end_projectile(shot_index);
        }
        Ok(())
    }

    /// MapBorder reports entry when an asteroid first touches the border,
    /// but only its subsequent EXIT changes HasEnteredMap or removes it.
    /// These events are processed after the shared physics step and use the
    /// same authored hulls in rendered and headless worlds.
    fn asteroid_at_border(&self, pair: ObstaclePairContact) -> Option<i64> {
        let first = &self.obstacles[*self.obstacle_by_id.get(&pair.first_obstacle_id)?];
        let second = &self.obstacles[*self.obstacle_by_id.get(&pair.second_obstacle_id)?];
        match (first.kind, second.kind) {
            (ObstacleKind::CollisionAsteroid, ObstacleKind::MapBorder) => Some(first.entity_id),
            (ObstacleKind::MapBorder, ObstacleKind::CollisionAsteroid) => Some(second.entity_id),
            _ => None,
        }
    }

    /// Source StaticObstacle.OnTriggerEnter2D -> ShipCollision kills a Barge
    /// during its real ChargeForward, regardless of the other ship's side.
    /// KillsShipsOnContact instead kills any touching ship. The same shared
    /// damage/death pipeline serves entry and every 25th OnTriggerStay2D.
    fn apply_static_obstacle_ship_contact(
        &mut self, obstacle_id: i64, ship_id: i64,
    ) -> Result<(), CombatWorldError> {
            let entry = crate::physics::ShipObstacleContact { ship_id, obstacle_id };
            let Some(&obstacle_index) = self.obstacle_by_id.get(&entry.obstacle_id)
                else { return Ok(()); };
            if self.obstacles[obstacle_index].kind != ObstacleKind::StaticObstacle {
                return Ok(());
            }
            let Some(&ship_index) = self.ship_by_id.get(&entry.ship_id)
                else { return Ok(()); };
            let ship = &self.ships[ship_index];
            if ship.vitals.is_dead() ||
                !self.physics.ships()[ship_index].active {
                return Ok(());
            }
            let source_lethal = self.lethal_static_obstacle_ids.contains(&entry.obstacle_id);
            if !source_lethal && ship.ship_type != 0 { return Ok(()); }
            let is_charging = ship.ship_type == 0 &&
                (self.game_barge_charges.get(&entry.ship_id)
                .is_some_and(|charge| charge.phase == 2) ||
                self.policy_ship_runtime.get(&entry.ship_id)
                    .and_then(|runtime| runtime.special)
                    .is_some_and(|special| matches!(special,
                        PolicyShipSpecial::Barge(barge) if barge.phase == 2)));
            if !source_lethal && !is_charging { return Ok(()); }
            let health = self.ships[ship_index].vitals.health();
            if let Some(delta) = self.ships[ship_index].vitals
                .apply_damage(health, false)? {
                self.reservations.target_health_changed(
                    entry.ship_id, self.ships[ship_index].vitals.health(),
                );
                self.events.push(CombatEvent::UnattributedDamage {
                    target_id: entry.ship_id, delta,
                });
                if delta.killed {
                    self.retire_dead_ship(ship_index, 0, 0)?;
                }
            }
        Ok(())
    }

    /// Source StaticObstacle.OnTriggerStay2D increments one obstacle-owned
    /// counter for each physical ship overlap. Every 25 callbacks, invoke
    /// the same death rules as OnTriggerEnter2D. No collider-center
    /// approximation or per-frame allocation is introduced.
    fn process_static_obstacle_ship_entries(&mut self) -> Result<(), CombatWorldError> {
        for index in 0..self.physics.ship_obstacle_entries().len() {
            let contact = self.physics.ship_obstacle_entries()[index];
            self.apply_static_obstacle_ship_contact(
                contact.obstacle_id, contact.ship_id,
            )?;
        }
        for index in 0..self.physics.ship_obstacle_overlaps().len() {
            let contact = self.physics.ship_obstacle_overlaps()[index];
            if !self.obstacle_by_id.get(&contact.obstacle_id)
                .is_some_and(|&index|
                    self.obstacles[index].kind == ObstacleKind::StaticObstacle)
            {
                continue;
            }
            let count = self.static_stay_counts.entry(contact.obstacle_id)
                .or_insert(0);
            *count += 1;
            if *count == 25 {
                *count = 0;
                self.apply_static_obstacle_ship_contact(
                    contact.obstacle_id, contact.ship_id,
                )?;
            }
        }
        Ok(())
    }

    /// Source MapBorder.OnTriggerEnter2D checks HasTargetDirection after
    /// the Barge Charge special has had first refusal. Do not stop point,
    /// path or neural-policy movement, and never stop an authored scripted
    /// Barge exit with CanOverrideBounds. A real ship entry is the trigger:
    /// contact persistence does not repeatedly reset the controller.
    fn process_map_border_ship_entries(&mut self) -> Result<(), CombatWorldError> {
        for index in 0..self.physics.ship_obstacle_entries().len() {
            let contact = self.physics.ship_obstacle_entries()[index];
            let Some(&obstacle_index) = self.obstacle_by_id.get(&contact.obstacle_id)
            else { continue };
            if self.obstacles[obstacle_index].kind != ObstacleKind::MapBorder {
                continue;
            }
            let Some(&ship_index) = self.ship_by_id.get(&contact.ship_id)
            else { continue };
            if !self.physics.ships()[ship_index].active ||
                self.ships[ship_index].vitals.is_dead() {
                continue;
            }
            self.map_border_measurements.ship_entries += 1;
            if self.lethal_map_borders {
                // Unity RL MapBorder.LogDamage(Health, "map_border") occurs
                // before scripted override/charge handling. Preserve the
                // ordinary death/event pipeline, including dynamic policy
                // retirement and authored fleet attribution.
                let ship_id = contact.ship_id;
                let health = self.ships[ship_index].vitals.health();
                if let Some(delta) = self.ships[ship_index].vitals
                    .apply_damage(health, false)? {
                    self.reservations.target_health_changed(
                        ship_id, self.ships[ship_index].vitals.health(),
                    );
                    self.events.push(CombatEvent::UnattributedDamage {
                        target_id: ship_id, delta,
                    });
                    self.map_border_measurements.lethal_hits += 1;
                    if delta.killed {
                        self.retire_dead_ship(ship_index, 0, 0)?;
                        self.map_border_measurements.lethal_kills += 1;
                    }
                }
                continue;
            }
            // The source's movement boundary applies to game direction
            // commands; policies have their own episode-confinement rules.
            if self.physics.ships()[ship_index].motion.is_policy_controlled &&
                !self.physics.ships()[ship_index].motion.user_controlled {
                continue;
            }
            if !self.game_ship_steering.get(&contact.ship_id)
                .is_some_and(|steering| steering.has_direction_order()) {
                continue;
            }
            if self.ship_bounds_overrides.contains(&contact.ship_id) ||
                self.game_barge_charges.get(&contact.ship_id)
                    .is_some_and(|charge| charge.can_override_bounds) ||
                self.game_barge_player_config.get(&contact.ship_id)
                    .is_some_and(|&(_, can_override)| can_override) {
                self.map_border_measurements.override_skips += 1;
                continue;
            }
            self.stop_ship_game_movement(contact.ship_id)?;
            self.map_border_measurements.movement_stops += 1;
        }
        Ok(())
    }

    /// Unity's RL arena guard confines the complete rotated hull using
    /// max(sprite half-width, half-height), then limits OUTWARD velocity
    /// for the next fixed step. This runs only for explicitly authored
    /// nonlethal arenas. Source sprite dimensions are the same gameplay
    /// movement profiles used by scripted/AI ships; no extra PPO geometry.
    fn constrain_arena_ships(&mut self, dt: f32) -> Result<(), CombatWorldError> {
        if !self.constrain_map_borders { return Ok(()); }
        let bounds = self.level_geometry
            .ok_or(CombatWorldError::MissingLevelGeometry)?.map_bounds;
        // Steering entries are retired with their ship. Iterate live
        // authored geometry instead of all historical ship slots: Queen
        // waves can generate thousands of dead minions in a long arena,
        // but never require repeated bounds checks on those old bodies.
        self.map_border_measurements.confinement_missing_profiles +=
            self.live_ship_total.saturating_sub(self.game_ship_steering.len()) as u64;
        for (&id, steering) in &self.game_ship_steering {
            let Some(&index) = self.ship_by_id.get(&id) else { continue };
            if self.ships[index].vitals.is_dead() ||
                !self.physics.ships()[index].active {
                continue;
            }
            if self.ship_bounds_overrides.contains(&id) ||
                self.game_barge_charges.get(&id)
                    .is_some_and(|charge| charge.can_override_bounds) ||
                self.game_barge_player_config.get(&id)
                    .is_some_and(|&(_, can_override)| can_override) ||
                self.latest_game_point_orders.get(&id)
                    .is_some_and(|order| order.can_override_bounds) {
                continue;
            }
            let profile = steering.profile;
            let extent = profile.half_width.max(profile.half_height);
            let min_x = bounds.min.x + extent;
            let max_x = bounds.max.x - extent;
            let min_y = bounds.min.y + extent;
            let max_y = bounds.max.y - extent;
            let motion = &self.physics.ships()[index].motion;
            let original = motion.position;
            let original_velocity = motion.body_velocity;
            if min_x > max_x || min_y > max_y {
                self.map_border_measurements.confinement_unfittable_hulls += 1;
                if original_velocity != Vec2::ZERO {
                    self.physics.ships_mut()[index].motion.body_velocity = Vec2::ZERO;
                }
                continue;
            }
            let position = Vec2::new(
                original.x.clamp(min_x, max_x),
                original.y.clamp(min_y, max_y),
            );
            let projected = position + original_velocity * dt;
            let mut velocity = original_velocity;
            if projected.x < min_x && velocity.x < 0.0 {
                velocity.x = (min_x - position.x) / dt;
            } else if projected.x > max_x && velocity.x > 0.0 {
                velocity.x = (max_x - position.x) / dt;
            }
            if projected.y < min_y && velocity.y < 0.0 {
                velocity.y = (min_y - position.y) / dt;
            } else if projected.y > max_y && velocity.y > 0.0 {
                velocity.y = (max_y - position.y) / dt;
            }
            if position != original {
                self.map_border_measurements.confinement_position_corrections += 1;
            }
            if velocity != original_velocity {
                self.map_border_measurements.confinement_velocity_clamps += 1;
            }
            // Physics.ship_mut invalidates its spatial hull cache. Avoid
            // that mutable borrow for in-bounds ships: ordinary GPU/CPU
            // training should not rebuild the ship broadphase every tick
            // merely because this cheap guard was enabled.
            if position != original || velocity != original_velocity {
                let motion = &mut self.physics.ships_mut()[index].motion;
                motion.position = position;
                motion.body_velocity = velocity;
            }
        }
        Ok(())
    }

    fn process_map_border_contacts(&mut self) {
        for index in 0..self.physics.obstacle_pair_entries().len() {
            let pair = self.physics.obstacle_pair_entries()[index];
            if let Some(asteroid_id) = self.asteroid_at_border(pair) {
                if let Some(state) = self.asteroid_border_states.get_mut(&asteroid_id) {
                    state.has_touched_map_border = true;
                }
            }
        }
        for index in 0..self.physics.obstacle_pair_exits().len() {
            let pair = self.physics.obstacle_pair_exits()[index];
            let Some(asteroid_id) = self.asteroid_at_border(pair) else { continue };
            let Some(state) = self.asteroid_border_states.get_mut(&asteroid_id) else {
                continue;
            };
            if state.has_entered_map {
                let &obstacle_index = self.obstacle_by_id.get(&asteroid_id)
                    .expect("active asteroid has a world registry entry");
                self.retire_collision_asteroid(obstacle_index, false);
                self.events.push(CombatEvent::AsteroidExitedMap {
                    obstacle_id: asteroid_id,
                });
            } else {
                state.has_entered_map = true;
            }
        }
    }

    /// The child ProximityCollider (layer 20 in the authored prefabs)
    /// establishes nearby membership before the primary hull (layer 19)
    /// makes contact. The old Unity callbacks can arrive in either order;
    /// this uses a stable, deterministic order pending live parity checking.
    fn process_asteroid_hull_contacts(&mut self) {
        for index in 0..self.physics.proximity_obstacle_exits().len() {
            let contact = self.physics.proximity_obstacle_exits()[index];
            self.nearby_asteroid_pairs.remove(&(
                contact.source_obstacle_id, contact.other_obstacle_id,
            ));
        }
        for index in 0..self.physics.proximity_obstacle_entries().len() {
            let contact = self.physics.proximity_obstacle_entries()[index];
            let Some(&first) = self.obstacle_by_id.get(&contact.source_obstacle_id) else {
                continue;
            };
            let Some(&second) = self.obstacle_by_id.get(&contact.other_obstacle_id) else {
                continue;
            };
            if self.obstacles[first].kind == ObstacleKind::CollisionAsteroid &&
                self.obstacles[second].kind == ObstacleKind::CollisionAsteroid {
                self.nearby_asteroid_pairs.insert((
                    contact.source_obstacle_id, contact.other_obstacle_id,
                ));
            }
        }

        // Each collision destroys at least one asteroid's health. Later
        // contacts cannot damage that zero-health body a second time.
        for index in 0..self.physics.obstacle_pair_entries().len() {
            let contact = self.physics.obstacle_pair_entries()[index];
            self.resolve_asteroid_hull_contact(contact);
        }
    }

    fn resolve_asteroid_hull_contact(&mut self, contact: ObstaclePairContact) {
        let first_id = contact.first_obstacle_id;
        let second_id = contact.second_obstacle_id;
        let (Some(&first_index), Some(&second_index)) = (
            self.obstacle_by_id.get(&first_id),
            self.obstacle_by_id.get(&second_id),
        ) else { return };
        if first_index == second_index ||
            !self.physics.obstacles()[first_index].active ||
            !self.physics.obstacles()[second_index].active ||
            self.obstacles[first_index].kind != ObstacleKind::CollisionAsteroid ||
            self.obstacles[second_index].kind != ObstacleKind::CollisionAsteroid {
            return;
        }
        // Unity only resolves an asteroid's ObstacleCollision after that
        // asteroid has entered the map, and only against a partner which
        // has already touched a map border. Both orientations are eligible.
        let first_eligible = self.nearby_asteroid_pairs.contains(&(first_id, second_id)) &&
            self.asteroid_border_states.get(&first_id)
                .is_some_and(|state| state.has_entered_map) &&
            self.asteroid_border_states.get(&second_id)
                .is_some_and(|state| state.has_touched_map_border);
        let second_eligible = self.nearby_asteroid_pairs.contains(&(second_id, first_id)) &&
            self.asteroid_border_states.get(&second_id)
                .is_some_and(|state| state.has_entered_map) &&
            self.asteroid_border_states.get(&first_id)
                .is_some_and(|state| state.has_touched_map_border);
        if !first_eligible && !second_eligible {
            return;
        }
        // CollisionAsteroid.ObstacleCollision excludes every member of
        // ShardFamily; the same group ID captures that exclusion without
        // quadratic per-shard HashSets.
        if self.asteroid_shard_family.get(&first_id).is_some() &&
            self.asteroid_shard_family.get(&first_id) ==
                self.asteroid_shard_family.get(&second_id) {
            return;
        }

        let (first, second) = if first_index < second_index {
            let (left, right) = self.obstacles.split_at_mut(second_index);
            (&mut left[first_index], &mut right[0])
        } else {
            let (left, right) = self.obstacles.split_at_mut(first_index);
            (&mut right[0], &mut left[second_index])
        };
        let (Some(first_vitals), Some(second_vitals)) =
            (first.vitals.as_mut(), second.vitals.as_mut()) else { return };
        let Some((first_damage, second_damage)) = resolve_asteroid_pair_damage(
            first_vitals, first.size_class, second_vitals, second.size_class,
        ) else { return };
        let second_claims = second_damage.killed && (!first_damage.killed ||
            second.size_class > first.size_class ||
            (second.size_class == first.size_class && first_eligible));
        let owner = if second_claims { second_id } else { first_id };
        let partner = (second_claims == first_eligible).then_some(
            if second_claims { first_id } else { second_id });
        self.asteroid_pending_plumes.insert(owner, PendingAsteroidPlume {
            timer: ScaledTimer::new(0.25, false, false), partner, retired_partner_position: None,
        });
        self.events.push(CombatEvent::AsteroidsCollided {
            first_obstacle_id: first_id,
            second_obstacle_id: second_id,
            first_damage, second_damage,
            first_initiated: first_eligible,
        });
        if first_damage.killed {
            self.asteroid_delayed_kills.entry(first_id)
                .or_insert_with(|| ScaledTimer::new(0.35, false, false));
        }
        if second_damage.killed {
            self.asteroid_delayed_kills.entry(second_id)
                .or_insert_with(|| ScaledTimer::new(0.35, false, false));
        }
    }

    /// The root asteroid script receives proximity and primary collider
    /// trigger callbacks separately. Proximity establishes NearbyShips,
    /// then a primary overlap applies CollisionAsteroid.ShipCollision's
    /// shared asteroid and ship damage rules.
    fn process_asteroid_ship_contacts(&mut self) -> Result<u64, CombatWorldError> {
        self.newly_nearby_asteroid_ships.clear();
        let exiting = self.physics.proximity_ship_exits().len();
        for index in 0..exiting {
            let contact = self.physics.proximity_ship_exits()[index];
            // A collision removes the asteroid's NearbyShips entry, but
            // Ship.NearbyAsteroids survives until the asteroid dies.
            if !self.asteroid_ship_contacts_consumed.remove(&(contact.ship_id, contact.obstacle_id)) {
                self.remove_nearby_asteroid(contact.ship_id, contact.obstacle_id);
            }
            if !self.nearby_asteroids_by_ship.contains_key(&contact.ship_id) {
                self.asteroid_navigation_refresh.remove(&contact.ship_id);
                self.pending_asteroid_navigation_refresh.remove(&contact.ship_id);
            }
        }
        for index in 0..self.physics.proximity_ship_entries().len() {
            let contact = self.physics.proximity_ship_entries()[index];
            let (Some(&asteroid_index), Some(&ship_index)) = (
                self.obstacle_by_id.get(&contact.obstacle_id),
                self.ship_by_id.get(&contact.ship_id),
            ) else { continue };
            if self.obstacles[asteroid_index].kind == ObstacleKind::CollisionAsteroid &&
                self.physics.obstacles()[asteroid_index].active &&
                self.physics.ships()[ship_index].active {
                let nearby = self.nearby_asteroids_by_ship.entry(contact.ship_id).or_default();
                if !nearby.contains(&contact.obstacle_id) {
                    nearby.push(contact.obstacle_id);
                }
                self.asteroid_ship_contacts_consumed.remove(&(contact.ship_id, contact.obstacle_id));
                let motion = &self.physics.ships()[ship_index].motion;
                if motion.mobile && self.ships[ship_index].ship_type != 17 &&
                    (!motion.is_policy_controlled || motion.user_controlled) {
                    self.newly_nearby_asteroid_ships.push(contact.ship_id);
                    self.asteroid_navigation_refresh.entry(contact.ship_id)
                        .or_insert_with(|| ScaledTimer::new(1.0, true, false));
                }
            }
        }
        for index in 0..self.physics.ship_obstacle_entries().len() {
            let contact = self.physics.ship_obstacle_entries()[index];
            let asteroid_id = contact.obstacle_id;
            let ship_id = contact.ship_id;
            if self.asteroid_ship_contacts_consumed.remove(&(ship_id, asteroid_id)) {
                // The source's next hull entry finds the pair absent from
                // NearbyShips and registers it again instead of hitting.
                if let Some(&ship_index) = self.ship_by_id.get(&ship_id) {
                    let motion = &self.physics.ships()[ship_index].motion;
                    if motion.mobile && self.ships[ship_index].ship_type != 17 &&
                        (!motion.is_policy_controlled || motion.user_controlled) {
                        self.newly_nearby_asteroid_ships.push(ship_id);
                        self.asteroid_navigation_refresh.entry(ship_id)
                            .or_insert_with(|| ScaledTimer::new(1.0, true, false));
                    }
                }
                continue;
            }
            if !self.nearby_asteroids_by_ship.get(&ship_id)
                .is_some_and(|nearby| nearby.contains(&asteroid_id))
            {
                continue;
            }
            let (Some(&asteroid_index), Some(&ship_index)) = (
                self.obstacle_by_id.get(&asteroid_id),
                self.ship_by_id.get(&ship_id),
            ) else { continue };
            if self.obstacles[asteroid_index].kind != ObstacleKind::CollisionAsteroid ||
                !self.physics.obstacles()[asteroid_index].active ||
                !self.physics.ships()[ship_index].active ||
                self.ships[ship_index].vitals.is_dead() ||
                self.obstacles[asteroid_index].vitals
                    .map_or(true, |vitals| vitals.is_dead || vitals.health <= 0) {
                continue;
            }
            let profile = *self.ship_collision_profiles.get(&ship_id)
                .ok_or(CombatWorldError::MissingShipCollisionProfile)?;
            let asteroid_size_class = self.obstacles[asteroid_index].size_class;
            let ship_health = self.ships[ship_index].vitals.health();
            let Some(asteroid_vitals) = self.obstacles[asteroid_index].vitals.as_mut() else {
                continue;
            };
            let Some((asteroid_damage, requested_ship_damage)) =
                resolve_asteroid_ship_damage(
                    asteroid_vitals, asteroid_size_class, profile.size_class,
                    profile.original_health, ship_health,
                ) else { continue };
            self.asteroid_ship_contacts_consumed.insert((ship_id, asteroid_id));
            self.events.push(CombatEvent::AsteroidHitShip {
                obstacle_id: asteroid_id, ship_id, asteroid_damage,
            });
            // Ship.LogDamage is unattributed and never respects the
            // projectile-only shots_harmless flag.
            if let Some(delta) = self.ships[ship_index].vitals
                .apply_damage(requested_ship_damage, false)? {
                self.reservations.target_health_changed(
                    ship_id, self.ships[ship_index].vitals.health(),
                );
                self.events.push(CombatEvent::UnattributedDamage { target_id: ship_id, delta });
                if delta.killed {
                    self.retire_dead_ship(ship_index, 0, 0)?;
                }
            }
            if asteroid_damage.killed {
                self.asteroid_pending_plumes.insert(asteroid_id, PendingAsteroidPlume {
                    timer: ScaledTimer::new(0.15, false, false), partner: None,
                    retired_partner_position: None,
                });
                // GotKilledInShipCollision uses the same 0.35s death timer.
                self.asteroid_delayed_kills.entry(asteroid_id)
                    .or_insert_with(|| ScaledTimer::new(0.35, false, false));
            }
        }

        // Unity CollisionAsteroid.ShipCollision invokes
        // Ship.FoundNearbyAsteroid on a new nearby-ship contact.
        // A Queen, immobile ship or policy-controlled ship never reissues
        // path commands. Replan at most once per fixed tick, even when
        // multiple asteroid proximity colliders enter simultaneously.
        self.newly_nearby_asteroid_ships.sort_unstable();
        self.newly_nearby_asteroid_ships.dedup();
        let mut orders = 0;
        for index in 0..self.newly_nearby_asteroid_ships.len() {
            let ship_id = self.newly_nearby_asteroid_ships[index];
            let Some(&ship_index) = self.ship_by_id.get(&ship_id) else { continue };
            let body = &self.physics.ships()[ship_index];
            if !body.active || !body.motion.mobile ||
                self.ships[ship_index].ship_type == 17 ||
                (body.motion.is_policy_controlled && !body.motion.user_controlled) {
                continue;
            }
            let Some(order) = self.asteroid_avoidance_order(ship_id, &body.motion, true)
                else { continue };
            self.move_ship_to_point(ship_id, order)?;
            orders += 1;
        }
        Ok(orders)
    }

    /// CollisionAsteroid.GotKilledInCollision schedules DelayKill after 0.35s,
    /// unlike projectile damage which removes the asteroid immediately.
    /// Sort due IDs because HashMap iteration order must never change the
    /// simulation's observable destruction/fragment event order.
    fn advance_asteroid_deaths(&mut self, dt: f32) {
        self.expired_asteroid_ids.clear();
        for (&id, plume) in &mut self.asteroid_pending_plumes {
            if let Some(due) = plume.timer.begin_update(dt) {
                plume.timer.finish_update(due);
                self.expired_asteroid_ids.push(id);
            }
        }
        self.expired_asteroid_ids.sort_unstable();
        for index in 0..self.expired_asteroid_ids.len() {
            let id = self.expired_asteroid_ids[index];
            let Some(plume) = self.asteroid_pending_plumes.remove(&id) else { continue };
            let Some(body) = self.obstacle_body(id) else { continue };
            let Some(prefab_number) = body.source_asteroid_prefab_number else { continue };
            let mut position = body.pose.position;
            let partner_position = plume.partner.and_then(|id| self.obstacle_body(id))
                .map(|body| body.pose.position).or(plume.retired_partner_position);
            if let Some(partner_position) = partner_position {
                position = (position + partner_position) * 0.5;
            }
            self.events.push(CombatEvent::AsteroidPlume { obstacle_id: id, prefab_number, position });
        }
        self.expired_asteroid_ids.clear();
        for (&entity_id, timer) in &mut self.asteroid_delayed_kills {
            if let Some(due) = timer.begin_update(dt) {
                timer.finish_update(due);
                self.expired_asteroid_ids.push(entity_id);
            }
        }
        self.expired_asteroid_ids.sort_unstable();
        for index in 0..self.expired_asteroid_ids.len() {
            let entity_id = self.expired_asteroid_ids[index];
            if let Some(&slot) = self.obstacle_by_id.get(&entity_id) {
                self.retire_collision_asteroid(slot, true);
            }
        }
    }

    /// Unity's CollisionAsteroid.Kill(true) (teardown/map border) removes
    /// the body without spawning children. A normal kill emits the authored
    /// breakup request. Callers must not reuse a retired entity ID.
    pub fn kill_collision_asteroid(
        &mut self,
        entity_id: i64,
        end_kill: bool,
    ) -> Result<bool, CombatWorldError> {
        let &index = self.obstacle_by_id.get(&entity_id)
            .ok_or(CombatWorldError::UnknownObstacle)?;
        if self.obstacles[index].kind != ObstacleKind::CollisionAsteroid {
            return Err(CombatWorldError::InvalidObstacle);
        }
        Ok(self.retire_collision_asteroid(index, !end_kill))
    }

    fn retire_collision_asteroid(&mut self, index: usize, with_breakup: bool) -> bool {
        if self.obstacles[index].kind != ObstacleKind::CollisionAsteroid ||
            !self.physics.obstacles()[index].active {
            return false;
        }
        let obstacle = &mut self.obstacles[index];
        let entity_id = obstacle.entity_id;
        let size_class = obstacle.size_class;
        let position = self.physics.obstacles()[index].pose.position;
        for plume in self.asteroid_pending_plumes.values_mut() {
            if plume.partner == Some(entity_id) {
                plume.retired_partner_position = Some(position);
            }
        }
        if let Some(vitals) = &mut obstacle.vitals {
            vitals.is_dead = true;
        }
        self.physics.retire_obstacle(index);
        // Unity destroys the referenced asteroid object as part of this
        // lifecycle, so turrets can no longer retain it as their live aim.
        // Clear the equivalent cached native identity immediately rather
        // than waiting for each weapon's next targeting timer pass.
        for weapons in self.ship_weapons.values_mut() {
            for mount in weapons.turrets.iter_mut().flatten() {
                if let Some(automatic) = mount.automatic.as_deref_mut() {
                    if automatic.target_asteroid == Some(entity_id) {
                        automatic.target_asteroid = None;
                    }
                }
            }
        }
        self.navigation_geometry_epoch = self.navigation_geometry_epoch.wrapping_add(1);
        self.discovery.retire(DiscoveryKind::Obstacle, entity_id);
        self.obstacle_by_id.remove(&entity_id);
        self.asteroid_border_states.remove(&entity_id);
        self.asteroid_shard_family.remove(&entity_id);
        // Ordinary pooled full asteroids are separate from the shard pool.
        // Retire exactly once, after the active collision body is disabled;
        // reactivation gives the profile a new world-local runtime ID.
        if let Some(prototype) = self.active_full_asteroid_profiles.remove(&entity_id) {
            self.pooled_full_asteroid_profiles.push(prototype);
            self.full_asteroid_profile_order.remove(entity_id);
        }
        if let Some(prototype) = self.active_shard_prototypes.remove(&entity_id) {
            self.pooled_shard_prototypes.push(prototype);
            self.shard_profile_order.remove(entity_id);
        }
        self.asteroid_delayed_kills.remove(&entity_id);
        self.asteroid_pending_plumes.remove(&entity_id);
        self.nearby_asteroid_pairs.retain(|&(source, target)| {
            source != entity_id && target != entity_id
        });
        self.asteroid_ship_contacts_consumed.retain(|&(_, asteroid)| asteroid != entity_id);
        let refresh = &mut self.asteroid_navigation_refresh;
        let pending_refresh = &mut self.pending_asteroid_navigation_refresh;
        self.nearby_asteroids_by_ship.retain(|ship_id, nearby| {
            nearby.retain(|&id| id != entity_id);
            let keep = !nearby.is_empty();
            if !keep {
                refresh.remove(ship_id);
                pending_refresh.remove(ship_id);
            }
            keep
        });
        self.free_obstacle_slots.push(index);
        if with_breakup {
            if self.fragmentation.is_some() {
                let body = &self.physics.obstacles()[index];
                self.pending_asteroid_breakups.push(PendingAsteroidBreakup {
                    parent_id: entity_id, size_class,
                    position: body.pose.position,
                    angular_velocity_degrees: body.angular_velocity_degrees,
                });
            }
            self.events.push(CombatEvent::AsteroidDestroyed {
                obstacle_id: entity_id,
                size_class,
                breakup: AsteroidBreakup::for_size_class(size_class),
            });
        }
        true
    }

    fn damage_collision_asteroid(
        &mut self,
        contact: ObstacleTriggerEnter,
        obstacle_index: usize,
        power: i32,
    ) {
        let obstacle = &mut self.obstacles[obstacle_index];
        let Some(vitals) = &mut obstacle.vitals else { return; };
        let Some(damage) = vitals.apply_asteroid_projectile_damage(power) else {
            return;
        };
        self.events.push(CombatEvent::AsteroidDamaged {
            projectile_id: contact.projectile_id,
            obstacle_id: contact.obstacle_id,
            damage,
        });
        if damage.killed {
            // Normal destruction drops the registry entry and frees the
            // physical slot; future fragments need distinct entity IDs.
            self.retire_collision_asteroid(obstacle_index, true);
        }
    }

    /// Pieces are visual/non-colliding ObstacleType.AsteroidPiece entities.
    /// They still have world-local IDs, motion, fade state and pooling.
    fn advance_asteroid_pieces(&mut self, dt: f32) {
        let mut cursor = 0;
        while cursor < self.active_piece_slots.len() {
            let index = self.active_piece_slots[cursor];
            self.pieces[index].advance(dt);
            if !self.pieces[index].active {
                self.reclaim_asteroid_piece(index);
            } else {
                cursor += 1;
            }
        }
    }

    fn activate_asteroid_piece_slot(&mut self, index: usize) {
        if let Err(position) = self.active_piece_slots.binary_search(&index) {
            self.active_piece_slots.insert(position, index);
        }
    }

    /// Finish pool and profile bookkeeping after either the source fade timer
    /// or base Obstacle.Kill retires an asteroid fragment.
    fn reclaim_asteroid_piece(&mut self, index: usize) {
        if let Ok(position) = self.active_piece_slots.binary_search(&index) {
            self.active_piece_slots.remove(position);
        }
        let piece = &self.pieces[index];
        self.piece_profile_order.remove(piece.entity_id);
        self.pooled_piece_prototypes.push(piece.prototype);
        self.free_piece_slots.push(index);
        self.events.push(CombatEvent::AsteroidPieceEnded {
            piece_id: piece.entity_id,
        });
    }

    pub(super) fn retire_asteroid_piece(&mut self, index: usize) -> bool {
        if !self.pieces[index].kill() { return false; }
        self.reclaim_asteroid_piece(index);
        true
    }

    /// Real child asteroids join this CombatWorld, using the SAME exact
    /// polygon/health/physics path as ordinary collision asteroids. The
    /// original prefab and speed are selected only on first pool creation;
    /// reactivated shard and debris objects retain that immutable profile.
    /// This runs after physics contacts so newly spawned objects take their
    /// first movement step on the following fixed tick.
    fn spawn_pending_asteroid_fragments(
        &mut self,
        rng: &mut RandomStream,
    ) -> Result<(), CombatWorldError> {
        if self.pending_asteroid_breakups.is_empty() {
            return Ok(());
        }
        let config = self.fragmentation.as_ref()
            .ok_or(CombatWorldError::InvalidFragmentationConfiguration)?;
        let catalog = Arc::clone(&config.catalog);
        let settings = config.settings;

        // Avoid exhausting world IDs partway through a breakup. The same
        // monotonically increasing ID sequence also includes visual pieces.
        let needed = self.pending_asteroid_breakups.iter().try_fold(
            0usize,
            |used, breakup| {
                let counts = AsteroidBreakup::for_size_class(breakup.size_class);
                used.checked_add(usize::from(counts.collision_asteroid_shards) +
                    usize::from(counts.asteroid_pieces))
            },
        ).ok_or(CombatWorldError::EntityIdExhausted)?;
        let id_count = i64::try_from(needed)
            .map_err(|_| CombatWorldError::EntityIdExhausted)?;
        let first_fragment_id = if id_count == 0 { self.next_entity_id }
            else { self.reserve_entity_ids(id_count)? };
        let mut next_fragment_id = first_fragment_id;

        let pending_count = self.pending_asteroid_breakups.len();
        for parent_index in 0..pending_count {
            let parent = self.pending_asteroid_breakups[parent_index];
            let breakup = AsteroidBreakup::for_size_class(parent.size_class);
            for _ in 0..breakup.collision_asteroid_shards {
                let profile = if let Some(old) = self.pooled_shard_prototypes.pop() {
                    self.fragment_pool_work.reused_shard_profiles += 1;
                    old
                } else {
                    let palette = &self.fragmentation.as_ref()
                        .expect("validated fragmentation config").palette;
                    self.fragment_pool_work.created_shard_profiles += 1;
                    new_shard_prototype(palette, settings, rng)
                };
                let (pose, velocity, angular_velocity) = spawn_fragment_motion(
                    rng, settings, parent.position,
                    parent.angular_velocity_degrees, profile.speed,
                );
                let shard_id = next_fragment_id;
                next_fragment_id += 1;
                let effective_health = self.fragmentation.as_ref()
                    .expect("validated fragmentation config")
                    .effective_shard_health(profile.prefab_number)?;
                self.spawn_collision_asteroid(
                    &catalog, profile.prefab_number, shard_id,
                    pose, velocity, angular_velocity, effective_health,
                )?;
                self.register_asteroid_shard(shard_id, parent.parent_id)?;
                // Unity's Split BreakAwayAsteroids marks both flags true even
                // when the parent has not yet crossed a map border.
                if let Some(border) = self.asteroid_border_states.get_mut(&shard_id) {
                    border.has_entered_map = true;
                    border.has_touched_map_border = true;
                }
                self.active_shard_prototypes.insert(shard_id, profile);
                self.shard_profile_order.insert(shard_id);
                self.events.push(CombatEvent::AsteroidShardSpawned {
                    parent_id: parent.parent_id,
                    shard_id,
                    prefab_number: profile.prefab_number,
                });
            }

            for _ in 0..breakup.asteroid_pieces {
                let profile = if let Some(old) = self.pooled_piece_prototypes.pop() {
                    self.fragment_pool_work.reused_piece_profiles += 1;
                    old
                } else {
                    let palette = &self.fragmentation.as_ref()
                        .expect("validated fragmentation config").palette;
                    self.fragment_pool_work.created_piece_profiles += 1;
                    new_piece_prototype(palette, settings, rng)
                };
                let (pose, velocity, angular_velocity) = spawn_fragment_motion(
                    rng, settings, parent.position,
                    parent.angular_velocity_degrees, profile.speed,
                );
                let piece_id = next_fragment_id;
                next_fragment_id += 1;
                let piece = AsteroidPieceState::new(
                    piece_id, profile, pose, velocity, angular_velocity,
                );
                self.reserved_entity_ids.remove(&piece_id);
                self.observe_entity_frontier(
                    piece_id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?,
                );
                if let Some(slot) = self.free_piece_slots.pop() {
                    self.pieces[slot] = piece;
                    self.activate_asteroid_piece_slot(slot);
                } else {
                    let slot = self.pieces.len();
                    self.pieces.push(piece);
                    self.activate_asteroid_piece_slot(slot);
                }
                self.piece_profile_order.insert(piece_id);
                self.events.push(CombatEvent::AsteroidPieceSpawned {
                    parent_id: parent.parent_id,
                    piece_id,
                    prefab_number: profile.prefab_number,
                });
            }
        }
        self.pending_asteroid_breakups.drain(..pending_count).for_each(drop);
        Ok(())
    }

    /// This is a real collision -> health -> event path for direct, piercing
    /// and explosion projectiles. It is NOT a complete game/episode step.
    /// Contacts generated during physics are queued for the following step.
    pub fn step_fixed(
        &mut self,
        dt: f32,
        collision_matrix: &CollisionMatrix,
    ) -> Result<StepCounts, CombatWorldError> {
        self.step_fixed_inner(dt, collision_matrix, None, None, None)
    }

    /// The shared multi-world scheduler owns the deterministic RNG. Fragment
    /// selection and movement consume that world stream, not a process-global
    /// or separate simulation-only random source.
    pub fn step_fixed_with_random(
        &mut self,
        dt: f32,
        collision_matrix: &CollisionMatrix,
        random: &mut RandomStream,
    ) -> Result<StepCounts, CombatWorldError> {
        self.step_fixed_inner(dt, collision_matrix, Some(random), None, None)
    }

    /// One source of truth for policy decisions and the shared fixed-step
    /// combat transaction. Rendered gameplay and headless Level rules
    /// both call this, so late post-terminal inference cannot reactivate
    /// movement, turret fire or specials. The actual decisions processed
    /// are counted for the multi-world telemetry sink.
    pub fn step_policy_combat_with_random(
        &mut self,
        decisions: &[Decision],
        dt: f32,
        collision_matrix: &CollisionMatrix,
        random: &mut RandomStream,
    ) -> Result<StepCounts, CombatWorldError> {
        self.step_combat_with_command_attribution(decisions, dt, collision_matrix, random, &|_| None)
    }

    /// The owning Level resolves an ordinary shot's current command at launch
    /// time. No command copy is stored in weapon state or refreshed per frame.
    pub fn step_combat_with_command_attribution(
        &mut self, decisions: &[Decision], dt: f32, collision_matrix: &CollisionMatrix,
        random: &mut RandomStream, command: &dyn Fn(i64) -> Option<i64>,
    ) -> Result<StepCounts, CombatWorldError> {
        self.step_combat_with_targeting_inner(decisions, dt, collision_matrix, random, command, None)
    }

    pub fn step_combat_with_weapon_targeting(&mut self, decisions: &[Decision], dt: f32,
        collision_matrix: &CollisionMatrix, random: &mut RandomStream,
        command: &dyn Fn(i64) -> Option<i64>, context: &dyn NativeAutomaticWeaponContext,
    ) -> Result<StepCounts, CombatWorldError> {
        self.step_combat_with_targeting_inner(decisions, dt, collision_matrix, random, command, Some(context))
    }

    fn step_combat_with_targeting_inner(&mut self, decisions: &[Decision], dt: f32,
        collision_matrix: &CollisionMatrix, random: &mut RandomStream,
        command: &dyn Fn(i64) -> Option<i64>, context: Option<&dyn NativeAutomaticWeaponContext>,
    ) -> Result<StepCounts, CombatWorldError> {
        if !self.frozen_after_elimination && self.surrendered_side.is_none() {
            self.apply_policy_decisions(decisions)?;
        }
        let mut counts = self.step_fixed_inner(dt, collision_matrix, Some(random), Some(command), context)?;
        counts.decisions = if self.frozen_after_elimination || self.surrendered_side.is_some() {
            0
        } else {
            decisions.len() as u64
        };
        Ok(counts)
    }

    fn step_fixed_inner(
        &mut self,
        dt: f32,
        collision_matrix: &CollisionMatrix,
        mut random: Option<&mut RandomStream>,
        command: Option<&dyn Fn(i64) -> Option<i64>>,
        context: Option<&dyn NativeAutomaticWeaponContext>,
    ) -> Result<StepCounts, CombatWorldError> {
        // Reject bad deltas before advancing delayed timers or modifying
        // health. Physics validates dt too, but that is too late here.
        if !dt.is_finite() || dt <= 0.0 {
            return Err(CombatWorldError::Physics(PhysicsError::InvalidStep));
        }
        if self.fragmentation.is_some() && random.is_none() {
            return Err(CombatWorldError::FragmentRandomRequired);
        }
        self.events.clear();
        if self.frozen_after_elimination {
            return Ok(StepCounts {
                active_ships: self.live_ship_total as u32,
                active_projectiles: self.total_active_projectiles() as u32,
                ..StepCounts::default()
            });
        }
        if let Some(side) = self.surrendered_side {
            self.begin_weapon_rank_tick();
            self.apply_pending_game_warps()?;
            // Unity Surrender calls Ship.Kill, not EndKill. Preserve all
            // physical death effects and permanent casualty attribution,
            // including stationary hulls, carriers and healing cascades.
            // Walk only live physics slots. Retirement removes the current
            // slot and shifts the next live ship into its place.
            let mut active_slot = 0;
            while active_slot < self.physics.active_ship_indices().len() {
                let index = self.physics.active_ship_indices()[active_slot];
                if self.ships[index].side != side ||
                    self.ships[index].vitals.is_dead() {
                    active_slot += 1;
                    continue;
                }
                let id = self.ships[index].entity_id;
                self.ships[index].vitals.kill_without_hit();
                self.reservations.target_health_changed(id, 0);
                self.retire_dead_ship(index, 0, 0)?;
            }
            return Ok(StepCounts {
                active_ships: self.live_ship_total as u32,
                active_projectiles: self.total_active_projectiles() as u32,
                ..StepCounts::default()
            });
        }
        if !self.map_objects.is_empty() {
            for object in self.map_objects.values_mut() {
                object.advance_presentation_time(dt);
            }
        }
        self.navigation_geometry_epoch = self.navigation_geometry_epoch.wrapping_add(1);
        self.advance_combat_activity(dt);
        self.begin_weapon_rank_tick();
        self.apply_pending_game_warps()?;
        self.apply_pending_game_fire_barges()?;
        self.apply_pending_player_scout_beacons()?;
        self.apply_pending_player_barge_charges()?;
        // Sample at the exact cooldown boundary, before real combat can
        // retire or add capability-owning ships later in this fixed tick.
        let capability_cooldown_owners_advanced = self.policy_capability_owners.len() as u64;
        let capability_cooldown_owners_skipped = (self.policy_ship_runtime.len() -
            self.policy_capability_owners.len()) as u64;
        self.advance_policy_capability_cooldowns(dt);
        self.apply_pending_policy_mining()?;
        self.apply_pending_policy_ship_specials(collision_matrix)?;
        self.apply_pending_policy_healing()?;
        self.apply_pending_policy_warp()?;
        self.advance_scout_beacon_cooldowns(dt);
        self.advance_queen_waves(dt)?;
        self.advance_game_warp_gate_animations(dt);
        self.advance_policy_barge_phases(dt)?;
        self.advance_game_barge_phases(dt)?;
        self.advance_asteroid_deaths(dt);
        self.advance_asteroid_pieces(dt);
        // Swap buffers instead of allocating a queue for every frame.
        std::mem::swap(&mut self.processing_contacts, &mut self.pending_contacts);
        self.pending_contacts.clear();
        self.pending_contacts.try_reserve(self.processing_contacts.len())
            .map_err(|_| CombatWorldError::ContactQueueBackpressure)?;
        self.processed_this_tick.clear();
        std::mem::swap(
            &mut self.processing_obstacle_contacts,
            &mut self.pending_obstacle_contacts,
        );
        self.pending_obstacle_contacts.clear();
        self.pending_obstacle_contacts.try_reserve(
            self.processing_obstacle_contacts.len(),
        ).map_err(|_| CombatWorldError::ContactQueueBackpressure)?;
        self.processed_obstacles_this_tick.clear();

        // Unity's Projectile.FixedUpdate drains one projectile's ship queue,
        // then its obstacle queue, then checks range before another
        // projectile's callback runs. Merging the two sorted contact streams
        // by shot identity preserves that ownership boundary: a direct hit
        // can retire its shot before its obstacle contact, while explosions
        // still drain every ship first and every obstacle second.
        let (mut ship_cursor, mut obstacle_cursor) = (0, 0);
        while ship_cursor < self.processing_contacts.len() ||
            obstacle_cursor < self.processing_obstacle_contacts.len()
        {
            let ship_id = self.processing_contacts.get(ship_cursor)
                .map(|contact| contact.projectile_id);
            let obstacle_id = self.processing_obstacle_contacts.get(obstacle_cursor)
                .map(|contact| contact.projectile_id);
            let projectile_id = match (ship_id, obstacle_id) {
                (Some(ship), Some(obstacle)) => ship.min(obstacle),
                (Some(ship), None) => ship,
                (None, Some(obstacle)) => obstacle,
                (None, None) => break,
            };
            let Some(&shot_index) = self.projectile_by_id.get(&projectile_id) else {
                while self.processing_contacts.get(ship_cursor)
                    .is_some_and(|contact| contact.projectile_id == projectile_id) {
                    ship_cursor += 1;
                }
                while self.processing_obstacle_contacts.get(obstacle_cursor)
                    .is_some_and(|contact| contact.projectile_id == projectile_id) {
                    obstacle_cursor += 1;
                }
                continue;
            };
            let drains_contacts = self.projectiles[shot_index].is_explosion();
            while self.processing_contacts.get(ship_cursor)
                .is_some_and(|contact| contact.projectile_id == projectile_id) {
                let contact = self.processing_contacts[ship_cursor];
                ship_cursor += 1;
                if !drains_contacts && !self.processed_this_tick.insert(projectile_id) {
                    self.pending_contacts.push(contact);
                    continue;
                }
                self.resolve_contact(contact)?;
            }
            while self.processing_obstacle_contacts.get(obstacle_cursor)
                .is_some_and(|contact| contact.projectile_id == projectile_id) {
                let contact = self.processing_obstacle_contacts[obstacle_cursor];
                obstacle_cursor += 1;
                if !drains_contacts &&
                    !self.processed_obstacles_this_tick.insert(projectile_id) {
                    self.pending_obstacle_contacts.push(contact);
                    continue;
                }
                self.resolve_obstacle_contact(contact)?;
            }

            // Base Projectile.FixedUpdate checks strict distance > Range
            // after its contact queues, not as a swept ray. Rocket
            // explosions and StrikerBomb own separate lifetime callbacks.
            if let Some(&shot_index) = self.projectile_by_id.get(&projectile_id) {
                if !self.projectiles[shot_index].is_explosion() &&
                    !matches!(&self.projectiles[shot_index].behavior,
                        ImpactBehavior::StrikerBomb(_)) &&
                    self.physics.projectiles()[shot_index].motion.has_exceeded_range() {
                    self.end_projectile(shot_index);
                }
            }
        }

        // Unity invokes Projectile.FixedUpdate even when neither contact
        // queue received an entry. Those shots still expire after crossing
        // their authored range, so collision-group dispatch cannot own the
        // complete lifetime pass. Shots handled above have already had this
        // check at their callback boundary; repeating the strict predicate
        // here is inert for them and covers every contact-free live shot.
        let mut slot = 0;
        while slot < self.physics.active_projectile_indices().len() {
            let index = self.physics.active_projectile_indices()[slot];
            if !self.projectiles[index].is_explosion() &&
                !matches!(&self.projectiles[index].behavior, ImpactBehavior::StrikerBomb(_)) &&
                self.physics.projectiles()[index].motion.has_exceeded_range() {
                self.end_projectile(index);
            } else {
                slot += 1;
            }
        }
        self.processing_contacts.clear();
        self.processing_obstacle_contacts.clear();

        self.apply_unlocked_game_point_orders()?;
        let superseded_game_path_retries = self.advance_failed_game_paths(dt)?;
        let asteroid_avoidance_refreshes = self.advance_asteroid_navigation_refresh(dt)?;
        // Reuse the canonical physics live-slot registry. Retired ship
        // arrays remain append-only for attribution, but never impose
        // per-tick steering cost on long Queen/reinforcement battles.
        // Policy-only training often has thousands of live ships but no
        // gameplay movement orders. Probe each source map once per tick
        // instead of hashing every policy ship ID against three empty maps.
        // This loop only removes entries; none can be added until the next
        // authoritative command phase, so the hoisted emptiness is stable.
        let has_pending_game_points = !self.pending_game_point_orders.is_empty();
        let has_latest_game_points = !self.latest_game_point_orders.is_empty();
        let has_asteroid_path_refresh = !self.asteroid_navigation_refresh.is_empty();
        // A policy-only arena has no gameplay steering and no live A*
        // requests. These world-local ownership gates are stable while
        // the active-ship pass runs: it can retire a request, but never
        // create a new steering controller or enqueue a path.
        let has_game_steering = !self.game_ship_steering.is_empty();
        let next_movement_phase = (self.movement_refresh_phase + 1) % 10;
        let refresh_game_velocity = next_movement_phase == 0;
        let mut game_velocity_preserved_steps = 0;
        let mut game_point_speed_restores = 0;
        let has_match_speeds = !self.game_match_speeds.is_empty();
        let has_navigation_paths = self.navigation_requests.has_active_paths();
        let mut navigation_lookups_skipped = 0_u64;
        let mut steering_lookups_skipped = 0_u64;
        let (active_slots, bodies) = self.physics.active_ships_mut();
        for &index in active_slots {
            let ship = &mut bodies[index];
            if !ship.active { continue; }
            // A switch to neural-policy ownership must drop stale gameplay
            // waypoints before the RL turn-suppression check reads
            // HasTargetCoordinates. Do not stop the ship or clear its
            // policy direction: game and training share this same motion.
            if ship.motion.is_policy_controlled && !ship.motion.user_controlled {
                if has_pending_game_points {
                    self.pending_game_point_orders.remove(&ship.id);
                }
                if has_latest_game_points {
                    self.latest_game_point_orders.remove(&ship.id);
                }
                if has_asteroid_path_refresh {
                    self.asteroid_navigation_refresh.remove(&ship.id);
                    self.pending_asteroid_navigation_refresh.remove(&ship.id);
                }
                if has_navigation_paths {
                    if self.navigation_requests.is_pathfinding(ship.id) {
                        self.navigation_requests.invalidate(ship.id)?;
                    }
                } else {
                    navigation_lookups_skipped += 1;
                }
                if has_game_steering {
                    if let Some(steering) = self.game_ship_steering.get_mut(&ship.id) {
                        if steering.has_game_order() {
                            steering.await_path(&mut ship.motion);
                        }
                    }
                } else {
                    steering_lookups_skipped += 1;
                }
            }
            let policy_step = ship.motion.fixed_step_rl(dt);
            if matches!(policy_step, MotionUpdate::NotPolicyControlled) {
                if has_game_steering {
                    if let Some(steering) = self.game_ship_steering.get_mut(&ship.id) {
                        // Only Striker and YellowJacket override the
                        // ordinary arrival threshold, and only during
                        // a live BombingRun's selected Bomb.TargetShip
                        // physical ProximityCollider contact. The lease
                        // and trigger are already held by CombatWorld.
                        // A policy step never executes this game steering.
                        let bomber_contact = matches!(self.ships[index].ship_type, 19 | 22) &&
                            self.game_bomb_weapon_by_ship.get(&ship.id)
                                .and_then(|&weapon| self.reservations.held_by(weapon))
                                .is_some_and(|held|
                                    self.special_weapons.get(&ship.id)
                                        .is_some_and(|contacts|
                                            contacts.selected_bomber_target_nearby(held.target_id)));
                        if bomber_contact && !steering.is_following_path &&
                            ship.motion.has_target_coordinates &&
                            (ship.motion.target_coordinates - ship.motion.position)
                                .length_squared() < steering.profile.turning_radius.powi(2) {
                            self.game_bomb_measurements.bomber_contact_approach_steps += 1;
                        }
                        let squad_speed = if has_match_speeds {
                            self.game_match_speeds.get(&ship.id).copied()
                        } else {
                            None
                        };
                        let point_speed = match squad_speed {
                            Some(speed) if speed > 0.0 => Some(speed),
                            Some(_) => None,
                            None => Some(ship.motion.base_speed),
                        };
                        let (_, preserved, restored_speed) = steering.fixed_step_at(
                            &mut ship.motion, dt, bomber_contact, refresh_game_velocity,
                            self.game_pursuits.get(&ship.id).copied(), point_speed,
                            !self.rendered_game_clock,
                        );
                        game_velocity_preserved_steps += u64::from(preserved);
                        game_point_speed_restores += u64::from(restored_speed);
                    }
                } else {
                    steering_lookups_skipped += 1;
                }
            }
        }
        let game_pursuits_in_range = self.game_pursuits.len() as u64;
        self.game_pursuits.clear();
        self.game_match_speeds.clear();
        // The source RL arena guard runs on the movement velocity BEFORE
        // Physics2D integrates it. Running after physics discarded the
        // projected-velocity clamp when the next fixed_step overwrote it,
        // and exposed out-of-map contact positions for a full physics tick.
        self.constrain_arena_ships(dt)?;
        // Turrets use the same ship pose updated above, and create real
        // projectile bodies before the subsequent shared physics step.
        self.consume_weapon_rank_events()?;
        let automatic_before = self.automatic_weapon_measurements;
        let special_before = self.special_weapon_measurements;
        self.advance_mounted_turrets(dt, command, random.as_deref_mut(), context)?;
        // LaserBeam.ExtendBeam follows the same real shooter/turret and
        // resizes the physical beam collider before the native broadphase.
        self.advance_beam_projectiles()?;
        self.update_rocket_timers(dt);
        self.update_striker_bombs(dt)?;
        self.update_explosion_timelines(dt)?;
        let new_contacts = self.physics.step(dt, collision_matrix)?;
        if self.pending_contacts.len().checked_add(new_contacts.len())
            .is_none_or(|count| count > MAX_PENDING_CONTACTS) ||
            self.pending_obstacle_contacts.len() > MAX_PENDING_CONTACTS {
            return Err(CombatWorldError::ContactQueueBackpressure);
        }
        self.pending_contacts.try_reserve(new_contacts.len())
            .map_err(|_| CombatWorldError::ContactQueueBackpressure)?;
        self.pending_contacts.extend_from_slice(new_contacts);
        let integrated_id_limit = self.next_entity_id;
        let map_object_impacts = self.dispatch_projectile_obstacle_entries(dt)?;
        let mut weapon_range_counts = self.refresh_weapon_range_contacts(collision_matrix);
        self.refresh_special_weapon_contacts(collision_matrix, &mut weapon_range_counts);
        self.update_policy_projectile_near_passes(dt, integrated_id_limit);
        // Source MapBorder.OnTriggerEnter2D can end Barge.ChargeForward
        // immediately. Reuse the physics ship/obstacle entry stream before
        // accepting any later enemy-hull contacts in this fixed step.
        // Lethal RL border damage precedes Barge.StopCharge, as in Unity;
        // ordinary borders preserve the existing first-chance Charge stop.
        if self.lethal_map_borders {
            self.process_map_border_ship_entries()?;
            self.resolve_game_barge_border_contacts()?;
        } else {
            self.resolve_game_barge_border_contacts()?;
            self.process_map_border_ship_entries()?;
        }
        // StaticObstacle.OnTriggerEnter2D may destroy a charging Barge
        // before it can damage another ship in the same contact frame.
        // The physics broadphase/narrowphase is shared with all gameplay,
        // headless and PPO consumers and retains its ordinary counters.
        self.process_static_obstacle_ship_entries()?;
        self.resolve_policy_barge_contacts(collision_matrix)?;
        self.resolve_game_barge_contacts(collision_matrix)?;
        // Striker.CheckCarrierReload runs on the same Level timer clock.
        // A policy can request another bomb only after a real carrier
        // proximity check has rearmed its authored bomb state.
        self.advance_policy_striker_reloads(dt);
        self.advance_game_striker_reloads(dt);
        self.process_map_border_contacts();
        let asteroid_avoidance_orders = self.process_asteroid_ship_contacts()?;
        self.process_asteroid_hull_contacts();
        if let Some(random) = random {
            self.spawn_pending_asteroid_fragments(random)?;
        }

        self.consume_weapon_rank_events()?;
        let physics_counts = self.physics.counts();
        // Ship insertion and retirement already maintain this exact active
        // population. Avoid an additional O(historical hulls) scan on every
        // fixed tick, including long battles with many retired ships.
        self.movement_refresh_phase = next_movement_phase;
        Ok(StepCounts {
            active_ships: self.live_ship_total as u32,
            active_projectiles: self.total_active_projectiles() as u32,
            events: self.events.len() as u64,
            automatic_weapon_target_queries: self.automatic_weapon_measurements.target_queries - automatic_before.target_queries,
            automatic_weapon_queue_builds: self.automatic_weapon_measurements.queue_builds - automatic_before.queue_builds,
            automatic_weapon_distance_queries: self.automatic_weapon_measurements.distance_queries - automatic_before.distance_queries,
            special_weapon_grid_rebuilds: self.special_weapon_measurements.grid_rebuilds - special_before.grid_rebuilds,
            special_weapon_candidates: self.special_weapon_measurements.candidates - special_before.candidates,
            special_weapon_trigger_hull_tests: self.special_weapon_measurements.trigger_hull_tests - special_before.trigger_hull_tests,
            special_weapon_trigger_entries: self.special_weapon_measurements.trigger_entries - special_before.trigger_entries,
            special_weapon_trigger_exits: self.special_weapon_measurements.trigger_exits - special_before.trigger_exits,
            special_weapon_body_hull_tests: self.special_weapon_measurements.body_hull_tests - special_before.body_hull_tests,
            special_weapon_body_entries: self.special_weapon_measurements.body_entries - special_before.body_entries,
            automatic_weapon_shots: self.automatic_weapon_measurements.shots - automatic_before.shots,
            beam_target_restores: self.automatic_weapon_measurements.beam_target_restores - automatic_before.beam_target_restores,
            automatic_asteroid_target_refreshes:
                self.automatic_weapon_measurements.asteroid_target_refreshes -
                    automatic_before.asteroid_target_refreshes,
            automatic_asteroid_candidates_examined:
                self.automatic_weapon_measurements.asteroid_candidates_examined -
                    automatic_before.asteroid_candidates_examined,
            automatic_asteroid_targets_selected:
                self.automatic_weapon_measurements.asteroid_targets_selected -
                    automatic_before.asteroid_targets_selected,
            integrated_bodies: physics_counts.integrated_bodies,
            retired_collider_cache_vertices_released:
                physics_counts.retired_collider_cache_vertices_released,
            navigation_lookups_skipped,
            steering_lookups_skipped,
            game_velocity_preserved_steps,
            game_point_speed_restores,
            game_pursuits_in_range,
            asteroid_avoidance_orders,
            asteroid_avoidance_refreshes,
            map_object_impacts,
            superseded_game_path_retries,
            // Exact current empty holders, not a guessed CPU or GPU gain.
            // Both weapon advancement and range refresh bypass these IDs.
            unarmed_weapon_holders_skipped: (self.ship_weapons.len() -
                self.armed_weapon_ships.len()) as u64,
            capability_cooldown_owners_advanced,
            capability_cooldown_owners_skipped,
            inactive_ship_slots_skipped: physics_counts.inactive_ship_slots_skipped,
            inactive_projectile_slots_skipped: physics_counts.inactive_projectile_slots_skipped,
            inactive_ship_grid_slots_skipped: physics_counts.inactive_ship_grid_slots_skipped,
            inactive_obstacle_slots_skipped: physics_counts.inactive_obstacle_slots_skipped,
            inactive_obstacle_grid_slots_skipped: physics_counts.inactive_obstacle_grid_slots_skipped,
            broadphase_candidates: physics_counts.broadphase_candidates,
            ship_grid_overflow_bodies: physics_counts.ship_grid_overflow_bodies,
            obstacle_grid_overflow_bodies: physics_counts.obstacle_grid_overflow_bodies,
            ship_grid_rebuilds: physics_counts.ship_grid_rebuilds,
            obstacle_grid_rebuilds: physics_counts.obstacle_grid_rebuilds,
            ship_grid_cells_indexed: physics_counts.ship_grid_cells_indexed,
            obstacle_grid_cells_indexed: physics_counts.obstacle_grid_cells_indexed,
            obstacle_contact_queries_merged: physics_counts.obstacle_contact_queries_merged,
            narrowphase_tests: physics_counts.narrowphase_tests,
            trigger_enters: physics_counts.trigger_enters +
                physics_counts.obstacle_trigger_enters +
                physics_counts.ship_obstacle_enters +
                physics_counts.obstacle_pair_enters +
                physics_counts.proximity_ship_enters +
                physics_counts.proximity_obstacle_enters,
            weapon_range_exits: weapon_range_counts.weapon_range_exits + std::mem::take(&mut self.pending_weapon_range_exits),
            ..weapon_range_counts
        })
    }
}

impl CombatWorld {
    /// Record the actual outcome events in a successfully completed fixed
    /// step. Both the physics-only and full Level drivers use this one
    /// definition; only the latter can append late command callbacks.
    /// No independent damage ledger or per-projectile history is created.
    pub fn count_step_outcomes(events: &[CombatEvent], counts: &mut StepCounts) {
        for event in events {
            match event {
                CombatEvent::Hit(hit) => {
                    let tsv = u64::try_from(hit.delta.tsv_loss)
                        .expect("physical hit TSV loss cannot be negative");
                    if hit.attacker_side == hit.target_side {
                        counts.friendly_hits += 1;
                        counts.friendly_hit_tsv_loss += tsv;
                    } else {
                        counts.enemy_hits += 1;
                        counts.enemy_hit_tsv_loss += tsv;
                    }
                }
                CombatEvent::UnattributedDamage { delta, .. } => {
                    counts.unattributed_damage_events += 1;
                    counts.unattributed_damage_tsv_loss +=
                        u64::try_from(delta.tsv_loss)
                            .expect("physical damage TSV loss cannot be negative");
                }
                CombatEvent::ProjectileRootCompleted(outcome) => {
                    counts.policy_roots_completed += 1;
                    if outcome.enemy_contact {
                        counts.policy_roots_contacted += 1;
                    } else if outcome.near_enemy {
                        counts.policy_roots_near_missed += 1;
                    }
                }
                _ => {}
            }
        }
    }
}

/// Shared native gameplay adapter. Valid policy actions drive real
/// movement and supported authored rotating turrets in this same world;
/// unported weapon subclasses and special abilities remain masked.

pub struct CombatWorldRules {
    pub collision_matrix: CollisionMatrix,
}

impl GameRules<CombatWorld> for CombatWorldRules {
    type Error = CombatWorldError;

    fn step(
        &self,
        world: &mut World<CombatWorld>,
        decisions: &[Decision],
        dt_seconds: f32,
    ) -> Result<StepCounts, Self::Error> {
        let mut counts = world.state.step_policy_combat_with_random(
            decisions, dt_seconds, &self.collision_matrix,
            &mut world.random,
        )?;
        CombatWorld::count_step_outcomes(world.state.events(), &mut counts);
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Vec2;
    use crate::movement::ShipMotion;
    use crate::projectile::ProjectileMotion;
    use crate::ship_assets::ShipAssetCatalog;
    use crate::projectile_assets::ProjectileAssetCatalog;

    #[test]
    fn live_hivemind_geometry_records_only_first_sightings_and_keeps_memory() {
        let projectile_assets = Arc::new(
            ProjectileAssetCatalog::embedded().unwrap(),
        );
        let ship_assets = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(
            Aabb {
                min: Vec2::new(-250.0, -100.0),
                max: Vec2::new(250.0, 100.0),
            }, 8.0, projectile_assets,
        ).unwrap();
        for (id, side, x) in [(1, 1, -100.0), (2, 2, 0.0), (3, 1, -10.0)] {
            world.spawn_ship(
                ship_assets.by_type(21).unwrap(), id, side,
                ShipVitals::new(100, 100, 1000, 0).unwrap(),
                ShipMotion::new(Vec2::new(x, 0.0), 0.0, 100.0, 0.0, 4.0),
            ).unwrap();
        }
        // Collider closest-point visibility: this distant center belongs
        // to a wide static obstacle whose left edge is within sight.
        world.add_obstacle(
            CombatObstacle {
                entity_id: 4,
                kind: ObstacleKind::StaticObstacle,
                vitals: None,
                size_class: 0,
            },
            ObstacleBody::new(
                4,
                Pose {
                    position: Vec2::new(40.0, 0.0),
                    rotation_degrees: 0.0,
                },
                0,
                ShipShape::Box {
                    offset: Vec2::ZERO,
                    half_extents: Vec2::new(45.0, 2.0),
                },
                Vec2::ZERO,
                0.0,
            ).unwrap(),
        ).unwrap();

        let seen = [
            HiveMindObserver {
                ship_id: 1, effective_range: 1,
                registered: true, enabled: true,
            },
            HiveMindObserver {
                ship_id: 3, effective_range: 30,
                registered: true, enabled: true,
            },
        ];
        let skipped = world.refresh_hivemind_vision(&seen, true).unwrap();
        assert_eq!(skipped.first_ship_discoveries, 0);
        assert!(!world.has_live_enemy_visible_to_hivemind(1));
        assert!(world.discovery().ship_ids(1).is_none());

        let first = world.refresh_hivemind_vision(&seen, false).unwrap();
        assert_eq!(first.active_observers, 2);
        assert_eq!(first.first_ship_discoveries, 1);
        assert_eq!(first.first_obstacle_discoveries, 1);
        assert!(world.has_live_enemy_visible_to_hivemind(1));
        assert!(first.visible_enemy_pairs >= 1);
        assert!(first.aabb_rejections >= 1);
        assert!(world.discovery().has(1, DiscoveryKind::Obstacle, 4));
        assert!(world.discovery().has(1, DiscoveryKind::Ship, 2));

        // Leaving range, disabling or retiring the observer never removes
        // the faction's already learned enemy memory.
        let disabled = [HiveMindObserver {
            ship_id: 3, effective_range: 0,
            registered: false, enabled: false,
        }];
        let second = world.refresh_hivemind_vision(&disabled, false).unwrap();
        assert_eq!(second.first_ship_discoveries, 0);
        assert!(!world.has_live_enemy_visible_to_hivemind(1));
        assert!(world.discovery().has(1, DiscoveryKind::Ship, 2));

        let duplicates = [seen[0], seen[0]];
        assert_eq!(
            world.refresh_hivemind_vision(&duplicates, false),
            Err(VisionError::DuplicatedObserver(1)),
        );
    }

    #[test]
    fn striker_bomb_resolves_delayed_damage_and_releases_weapon_lease() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let ships = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            4.0, assets,
        ).unwrap();
        world.spawn_ship(
            ships.by_type(13).unwrap(), 1, 1,
            ShipVitals::new(100, 100, 1000, 0).unwrap(),
            ShipMotion::new(Vec2::new(-8.0, 0.0), 0.0, 0.0, 0.0, 3.0),
        ).unwrap();
        world.spawn_ship(
            ships.by_type(13).unwrap(), 2, 2,
            ShipVitals::new(100, 100, 1000, 0).unwrap(),
            ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3.0),
        ).unwrap();
        world.set_ship_fleet_identity(1, 501).unwrap();
        // Target selection already reserved 20 damage under weapon ID 100.
        world.reservations.reserve(100, 1, 2, 100, 20).unwrap();
        world.spawn_striker_bomb(
            10,
            ShotOwner {
                shooter_id: 1, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            },
            2, 501, 20,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 10, 77),
        ).unwrap();
        assert_eq!(world.transfer_damage_reservation(100, 10), Ok(true));
        assert!(world.reservations.held_by(100).is_none());

        let mask = CollisionMatrix::from_rows([0; 32]);
        world.physics.ships_mut()[1].motion.position =
            Vec2::new(2.0, 3.0);
        world.step_fixed(1.51, &mask).unwrap();
        assert_eq!(
            world.physics.projectiles()[0].motion.position,
            Vec2::new(2.0, 3.0),
        );
        assert!(matches!(
            world.events()[0],
            CombatEvent::BombDetonated { projectile_id: 10, target_id: 2, .. }
        ));
        assert_eq!(world.ships()[1].vitals.health(), 100);
        world.step_fixed(0.51, &mask).unwrap();
        let CombatEvent::Hit(hit) = &world.events()[0] else {
            panic!("expected bomb hit");
        };
        assert_eq!(hit.delta.applied_damage, 20);
        assert_eq!(hit.root_shot_id, 10);
        assert_eq!(hit.command_outcome_id, 77);
        assert_eq!(hit.source, DamageSource::Bomb);
        assert!(matches!(
            world.events()[1],
            CombatEvent::ProjectileEnded { projectile_id: 10 }
        ));
        assert!(world.reservations.held_by(10).is_none());
    }

    #[test]
    fn striker_bomb_shooter_reuse_does_not_reassign_damage_credit() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let ships = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            4.0, assets,
        ).unwrap();
        for (id, side) in [(1, 1), (2, 2)] {
            world.spawn_ship(
                ships.by_type(13).unwrap(), id, side,
                ShipVitals::new(100, 100, 1000, 0).unwrap(),
                ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3.0),
            ).unwrap();
        }
        world.set_ship_fleet_identity(1, 501).unwrap();
        world.spawn_striker_bomb(
            3,
            ShotOwner {
                shooter_id: 1, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            },
            2, 501, 15,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3, 88),
        ).unwrap();

        // A pooled source wrapper now represents another persistent ship.
        world.set_ship_fleet_identity(1, 999).unwrap();
        let mask = CollisionMatrix::from_rows([0; 32]);
        world.step_fixed(1.51, &mask).unwrap();
        world.step_fixed(0.51, &mask).unwrap();
        assert!(matches!(
            world.events()[0],
            CombatEvent::UnattributedDamage { target_id: 2, .. }
        ));
        assert_eq!(world.ships()[1].vitals.health(), 85);
    }

    #[test]
    fn frigate_animation_disables_damage_then_returns_explosion_to_pool() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            4.0, assets.clone(),
        ).unwrap();
        world.spawn_projectile(
            assets.by_type(13).unwrap(), 5,
            ShotOwner {
                shooter_id: 2, shooter_side: 2,
                shooter_is_fire_barge: false, self_detonation: false,
            },
            20, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 5, 77),
            0.0,
        ).unwrap();
        let layers = CollisionMatrix::from_rows([0; 32]);
        world.step_fixed(0.51, &layers).unwrap();
        assert!(world.physics.projectiles()[0].active);
        let ImpactBehavior::Explosion { contacts, .. } = &world.projectiles[0].behavior else {
            panic!("expected explosion");
        };
        assert!(contacts.harmless);

        world.step_fixed(0.3, &layers).unwrap();
        assert!(!world.physics.projectiles()[0].active);
        assert!(matches!(
            world.events()[0], CombatEvent::ProjectileEnded { projectile_id: 5 }
        ));
        assert_eq!(world.free_projectile_slots, [0]);
    }

    #[test]
    fn fire_barge_animation_grows_live_physics_collider_then_ends() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let ships = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-80.0, -80.0), max: Vec2::new(80.0, 80.0) },
            8.0, assets.clone(),
        ).unwrap();
        world.spawn_ship(
            ships.by_type(13).unwrap(), 5, 2,
            ShipVitals::new(100, 100, 1000, 0).unwrap(),
            ShipMotion::new(Vec2::new(30.0, 0.0), 0.0, 0.0, 0.0, 3.0),
        ).unwrap();
        world.spawn_projectile(
            assets.by_type(14).unwrap(), 10,
            ShotOwner {
                shooter_id: 1, shooter_side: 1,
                shooter_is_fire_barge: true, self_detonation: false,
            },
            20, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 10, 99),
            0.0,
        ).unwrap();
        world.reserve_projectile_damage(10, 5).unwrap();
        let mut rows = [0u32; 32];
        rows[20] = 1u32 << 12;
        let layers = CollisionMatrix::from_rows(rows);
        world.step_fixed(1.42, &layers).unwrap();
        assert!(matches!(
            world.physics.projectiles()[0].shape(),
            Some(ShipShape::Circle { radius: 34.0, .. })
        ));
        // Contacts generated during physics are consumed on the following
        // game tick; the projectile is still within its damaging interval.
        world.step_fixed(0.02, &layers).unwrap();
        assert_eq!(world.ships()[0].vitals.health(), 80);

        world.step_fixed(0.7, &layers).unwrap();
        let ImpactBehavior::Explosion { contacts, .. } = &world.projectiles[0].behavior else {
            panic!("expected explosion");
        };
        assert!(contacts.harmless);
        assert!(matches!(
            world.physics.projectiles()[0].shape(),
            Some(ShipShape::Circle { radius: 56.0, .. })
        ));
        world.step_fixed(0.8, &layers).unwrap();
        assert!(!world.physics.projectiles()[0].active);
        assert!(world.reservations.held_by(10).is_none());
        assert_eq!(world.target_damage_status(1, 5).unwrap().total_reserved, 0);
    }

    /// Synthetic collision shapes isolate event dispatch; the real obstacle
    /// prefabs must be imported before claiming Unity geometry parity.
    fn obstacle_for_test(id: i64, radius: f32) -> ObstacleBody {
        ObstacleBody::new(
            id,
            Pose { position: Vec2::ZERO, rotation_degrees: 0.0 },
            13,
            ShipShape::Circle { offset: Vec2::ZERO, radius },
            Vec2::ZERO, 0.0,
        ).unwrap()
    }

    #[test]
    fn authored_map_border_and_static_wall_spawn_using_shared_asset_geometry() {
        let boxes = BoxObstacleCatalog::embedded().unwrap();
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb {
                min: Vec2::new(-320.0, -320.0),
                max: Vec2::new(320.0, 320.0),
            }, 8.0, assets,
        ).unwrap();
        world.spawn_box_obstacle(&boxes, "Top Border", 1, None).unwrap();
        world.spawn_box_obstacle(
            &boxes, "1x1", 2,
            Some(Pose { position: Vec2::new(0.0, 0.0),
                rotation_degrees: 0.0 }),
        ).unwrap();
        assert_eq!(world.obstacles()[0].kind, ObstacleKind::MapBorder);
        assert_eq!(world.obstacles()[1].kind, ObstacleKind::StaticObstacle);
        assert_eq!(world.physics.obstacles()[0].pose.position,
            Vec2::new(0.0, 268.0));
        assert_eq!(world.physics.obstacles()[1].pose.position, Vec2::ZERO);
        assert!(matches!(world.physics.obstacles()[0].shape(),
            ShipShape::Box { .. }));
        assert!(matches!(world.physics.obstacles()[1].shape(),
            ShipShape::Box { .. }));
    }

    #[test]
    fn authored_asteroid_spawn_keeps_exact_collider_and_training_durability() {
        let catalog = CollisionAsteroidCatalog::embedded().unwrap();
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb {
                min: Vec2::new(-32.0, -32.0),
                max: Vec2::new(32.0, 32.0),
            }, 4.0, assets,
        ).unwrap();
        world.spawn_collision_asteroid(
            &catalog, 11, 1,
            Pose { position: Vec2::new(3.0, 4.0), rotation_degrees: 45.0 },
            Vec2::ZERO, 0.0, Some(5),
        ).unwrap();
        assert_eq!(world.obstacles()[0].kind, ObstacleKind::CollisionAsteroid);
        assert_eq!(world.obstacles()[0].size_class, 6);
        assert_eq!(world.obstacles()[0].vitals.unwrap().health, 5);
        assert_eq!(world.physics.obstacles()[0].pose.position, Vec2::new(3.0, 4.0));
        assert_eq!(world.physics.obstacles()[0].layer, 19);
        assert!(matches!(
            world.physics.obstacles()[0].shape(),
            ShipShape::Polygon(_)
        ));
    }

    #[test]
    fn direct_projectile_destroys_collision_asteroid_and_emits_lifecycle_events() {
        use crate::obstacle::ObstacleVitals;
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-16.0, -16.0), max: Vec2::new(16.0, 16.0) },
            4.0, assets.clone(),
        ).unwrap();
        world.add_obstacle(CombatObstacle {
            entity_id: 1, kind: ObstacleKind::CollisionAsteroid,
            vitals: Some(ObstacleVitals::new(15, 15).unwrap()),
            size_class: 6,
        }, obstacle_for_test(1, 2.0)).unwrap();
        world.spawn_projectile(
            assets.by_type(1).unwrap(), 2,
            ShotOwner {
                shooter_id: 3, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            },
            20,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 20.0, 2, 44),
            0.0,
        ).unwrap();
        let mut rows = [0u32; 32];
        rows[10] = 1u32 << 13;
        let matrix = CollisionMatrix::from_rows(rows);
        world.step_fixed(0.02, &matrix).unwrap();
        assert!(world.events().is_empty());
        world.step_fixed(0.02, &matrix).unwrap();
        assert_eq!(world.events().len(), 3);
        assert!(matches!(world.events()[0], CombatEvent::AsteroidDamaged {
            projectile_id: 2,
            obstacle_id: 1,
            damage: AsteroidDamage { killed: true, health_after: -5, .. },
        }));
        assert!(matches!(world.events()[1], CombatEvent::AsteroidDestroyed {
            obstacle_id: 1, size_class: 6,
            breakup: AsteroidBreakup {
                collision_asteroid_shards: 2, asteroid_pieces: 9,
            },
        }));
        assert!(matches!(world.events()[2], CombatEvent::ProjectileEnded {
            projectile_id: 2,
        }));
        assert!(!world.physics.obstacles()[0].active);
    }

    #[test]
    fn rocket_ignores_border_but_continues_into_explosion_on_static_obstacle() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        for (kind, should_explode) in [
            (ObstacleKind::MapBorder, false),
            (ObstacleKind::StaticObstacle, true),
        ] {
            let mut world = CombatWorld::new(
                Aabb { min: Vec2::new(-16.0, -16.0), max: Vec2::new(16.0, 16.0) },
                4.0, assets.clone(),
            ).unwrap();
            world.add_obstacle(CombatObstacle {
                entity_id: 1, kind, vitals: None, size_class: 0,
            }, obstacle_for_test(1, 2.0)).unwrap();
            world.spawn_projectile(
                assets.by_type(5).unwrap(), 2,
                ShotOwner {
                    shooter_id: 4, shooter_side: 1,
                    shooter_is_fire_barge: false, self_detonation: false,
                }, 20,
                ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 20.0, 2, 77),
                0.0,
            ).unwrap();
            let mut rows = [0u32; 32];
            rows[18] = 1u32 << 13;
            let matrix = CollisionMatrix::from_rows(rows);
            world.step_fixed(0.02, &matrix).unwrap();
            world.step_fixed(0.02, &matrix).unwrap();
            assert!(matches!(
                world.events().last(),
                Some(CombatEvent::ProjectileEnded { projectile_id: 2 })
            ));
            assert_eq!(
                world.events().iter().any(|event| matches!(
                    event, CombatEvent::ProjectileContinued { parent_id: 2, .. }
                )),
                should_explode
            );
        }
    }

    #[test]
    fn explosion_obstacle_contacts_do_not_double_damage_asteroids() {
        use crate::obstacle::ObstacleVitals;
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-16.0, -16.0), max: Vec2::new(16.0, 16.0) },
            4.0, assets.clone(),
        ).unwrap();
        world.add_obstacle(CombatObstacle {
            entity_id: 1, kind: ObstacleKind::CollisionAsteroid,
            vitals: Some(ObstacleVitals::new(50, 50).unwrap()), size_class: 4,
        }, obstacle_for_test(1, 2.0)).unwrap();
        world.spawn_projectile(
            assets.by_type(13).unwrap(), 2,
            ShotOwner {
                shooter_id: 3, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            }, 10,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 2, 77),
            0.0,
        ).unwrap();
        let mut rows = [0u32; 32];
        rows[18] = 1u32 << 13;
        let matrix = CollisionMatrix::from_rows(rows);
        world.step_fixed(0.02, &matrix).unwrap();
        world.step_fixed(0.02, &matrix).unwrap();
        assert_eq!(world.obstacles()[0].vitals.unwrap().health, 40);
        world.physics.projectiles_mut()[0].motion.position = Vec2::new(12.0, 12.0);
        world.step_fixed(0.02, &matrix).unwrap();
        world.physics.projectiles_mut()[0].motion.position = Vec2::ZERO;
        world.step_fixed(0.02, &matrix).unwrap();
        world.step_fixed(0.02, &matrix).unwrap();
        assert_eq!(world.obstacles()[0].vitals.unwrap().health, 40);
    }

    #[test]
    fn rocket_impact_transfers_one_damage_reservation_to_its_explosion() {
        let assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let ships = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            4.0, assets.clone(),
        ).unwrap();
        world.spawn_ship(
            ships.by_type(13).unwrap(), 5, 2,
            ShipVitals::new(100, 100, 1000, 0).unwrap(),
            ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3.0),
        ).unwrap();

        let mut rows = [0u32; 32];
        rows[18] = 1u32 << 12;
        let layers = CollisionMatrix::from_rows(rows);
        world.spawn_projectile(
            assets.by_type(5).unwrap(), 10,
            ShotOwner {
                shooter_id: 3, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            }, 20,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 40.0, 10, 77),
            0.0,
        ).unwrap();
        assert_eq!(world.reserve_projectile_damage(10, 5).unwrap().total_reserved, 20);

        world.step_fixed(0.02, &layers).unwrap();
        world.step_fixed(0.02, &layers).unwrap();
        assert_eq!(world.ships()[0].vitals.health(), 100);
        assert!(matches!(
            world.events()[0],
            CombatEvent::ProjectileContinued { parent_id: 10, continuation_id: 11 }
        ));
        assert!(matches!(
            world.events()[1], CombatEvent::ProjectileEnded { projectile_id: 10 }
        ));
        assert_eq!(world.reservations().held_by(10), None);
        assert_eq!(world.reservations().held_by(11).unwrap().amount, 20);

        world.step_fixed(0.02, &layers).unwrap();
        let CombatEvent::Hit(hit) = &world.events()[0] else { panic!("expected explosion hit") };
        assert_eq!(hit.projectile_id, 11);
        assert_eq!(hit.root_shot_id, 10);
        assert_eq!(hit.command_outcome_id, 77);
        assert_eq!(world.ships()[0].vitals.health(), 80);
        assert_eq!(world.target_damage_status(1, 5).unwrap().total_reserved, 20);

        // The explosion's visual/animation completion is a separate event.
        world.end_projectile_by_id(11).unwrap();
        assert!(world.reservations().held_by(11).is_none());
        assert_eq!(world.target_damage_status(1, 5).unwrap().total_reserved, 0);
        // Two ended physical slots may be reused for subsequently fired shots.
        let total_slots = world.physics().projectiles().len();
        world.spawn_projectile(
            assets.by_type(1).unwrap(), 12,
            ShotOwner {
                shooter_id: 3, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            }, 5,
            ProjectileMotion::new(Vec2::new(10.0, 10.0), 0.0, 0.0, 10.0, 12, 88),
            0.0,
        ).unwrap();
        assert_eq!(world.physics().projectiles().len(), total_slots);
        assert_eq!(world.projectile_storage_metrics().slots_reused, 1);
    }

    #[test]
    fn live_collision_debits_tsv_and_keeps_original_command_owner() {
        let ships = ShipAssetCatalog::embedded().unwrap();
        let projectile_assets = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let mut world = CombatWorld::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            4.0, projectile_assets.clone(),
        ).unwrap();
        world.spawn_ship(
            ships.by_type(13).unwrap(), 5, 2,
            ShipVitals::new(100, 100, 1000, 0).unwrap(),
            ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3.0),
        ).unwrap();

        let mut rows = [0u32; 32];
        rows[10] |= 1u32 << 12;
        let matrix = CollisionMatrix::from_rows(rows);
        let motion = ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 40.0, 9, 77);
        world.spawn_projectile(
            projectile_assets.by_type(1).unwrap(),
            9,
            ShotOwner {
                shooter_id: 3, shooter_side: 1,
                shooter_is_fire_barge: false, self_detonation: false,
            },
            20, motion, 0.0,
        ).unwrap();

        // Physics dispatch first, then Unity-style queued impact resolution.
        assert!(world.step_fixed(0.02, &matrix).unwrap().events == 0);
        world.step_fixed(0.02, &matrix).unwrap();
        let events = world.events();
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], CombatEvent::ProjectileEnded { projectile_id: 9 }));
        let CombatEvent::Hit(hit) = &events[1] else { panic!("expected hit") };
        assert_eq!(hit.delta.applied_damage, 20);
        assert_eq!(hit.delta.tsv_loss, 100);
        assert_eq!(hit.command_outcome_id, 77);
        assert_eq!(hit.root_shot_id, 9);
        assert_eq!(world.ships()[0].vitals.health(), 80);
    }
}
