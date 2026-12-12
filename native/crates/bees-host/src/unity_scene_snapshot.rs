//! Strict source-owned Unity physical scene snapshot importer.
//!
//! The Unity Editor captures active ships, physical obstacles and supported
//! active projectile state. This importer converts them to authored native
//! scene data and NativeFleetInventory without guessing the remaining SquadLifetime,
//! episode policy frame, model weights, weapon mounts or command metadata.
//! Those must be supplied independently to NativeAuthoredLevel.
//!
//! This is INITIAL WORLD CONSTRUCTION, not a mid-episode recovery mechanism:
//! learned vision, special projectile lifecycles, command timers, pending outcomes, PPO
//! trajectories and random stream position are not reconstructed here.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bees_sim::asteroid_spawn::FullAsteroidPrototype;
use bees_sim::combat_world::{NativeFirePattern, NativeTurretSpec, NativeTurretRangeSpec, NativeShipTargetGeometry, NativeLevelGeometry, NativeWeaponRankSource, GameStrikerCarrier, ScoutBeaconSpec, ShotOwner};
use bees_sim::perception_entities::ObservedWeapon;
use bees_sim::control::PolicyFrame;
use bees_hivemind::session::SquadLifetime;
use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat::{CombatError, ShipVitals};
use bees_sim::geometry::Vec2;
use bees_sim::box_obstacle_assets::{live_box_shape, BoxObstacleAsset, BoxObstacleCatalog};
use bees_sim::polygon_obstacle_assets::PolygonObstacleCatalog;
use bees_sim::physics::{ObstacleBody, ShipShape};
use bees_sim::map_object::CombatMapObject;
use bees_sim::obstacle::{CombatObstacle, ObstacleKind, ObstacleVitals};
use bees_sim::movement::ShipMotion;
use bees_sim::navigation_movement::GameMovementProfile;
use bees_sim::simulation::WorldId;
use bees_sim::projectile::{ProjectileMotion, ShotAttribution};
use bees_sim::ship_assets::{ShipAssetCatalog, AssetError, BEACON_TYPE};
use bees_sim::combat_perception_bridge::{
    AuthoredShipPerception, ControlledShipPerception,
};
use bees_sim::perception::CapabilitySource;
use bees_sim::perception_weapons::SelfWeapon;
use bees_gameplay::inference::NativePolicyRoute;
use bees_gameplay::group_rewards::team_id_for_side;
use bees_sim::navigation_runtime::{NavigationMapFrame, NavigationRuntime};
use bees_sim::navigation::{NavigationGrid, NavigationError};
use bees_sim::team_exploration::TeamExplorationGrid;
use bees_gameplay::episode::{
    NativeEpisodeRewardCoordinator, NativeEpisodeRewardError,
};
use bees_gameplay::inference::NativePolicyInference;
use bees_gameplay::level_host::NativeLevelNotificationSink;
use serde::{Deserialize, Serialize};

use crate::fleet_inventory::{
    NativeFleetInventory, NativeFleetInventoryError, NativeFleetShipValue,
};
use crate::scene_builder::{
    NativeAuthoredEntity, NativeAuthoredShip, NativeAuthoredPolicy, NativeAuthoredProjectile,
    NativeAuthoredStrikerBomb, NativeAuthoredProjectileRoot,
    NativeAuthoredTurret, NativeAuthoredSquad, NativeAuthoredLevel,
    NativeAuthoredGroups, NativeRuntimeBuildError,
    NativeAuthoredPolicyCapabilities, NativeHealingEligibility,
};
use crate::policy_only_metadata::{
    NativeSourceVision,
    AuthoredPolicyAgent, AuthoredPolicySide, NativePolicyOnlyMetadata,
    PolicyOnlyMetadataError,
    NativeSourcePlayerInputs, NativeSourceFormation,
};
use crate::scene_assets::NativeSceneAssets;
use crate::runtime::NativeHostRuntime;
use crate::ship_specials::{NativeAuthoredShipSpecial, NativeBeaconTemplate, NativeQueenTemplate};
use crate::durable_connection::DurableHiveMindConnection;

mod native_game_scene;
mod saved_squad_formation;
mod native_squad_merge;
pub use saved_squad_formation::{NativeSavedSquadFormation, NativeSquadFormationKind};

const SNAPSHOT_VERSION: u32 = 73;

/// Uranus II scripts six physical MiningAsteroids and moves each to a source
/// coordinate before play. Imported legacy bodies and native Stage-prefab
/// spawns are both valid when the complete source field contract matches.
fn uranus_defensive_mining_matches_source(
    entities: &[NativeAuthoredEntity], randomize: bool,
    count_range: Option<[u8; 2]>, authored_positions: Option<&[[f32; 2]]>,
) -> bool {
    const POSITIONS: [(f32, f32); 6] = [
        (235.0, -105.0), (0.0, -300.0), (20.0, -400.0),
        (-80.0, -370.0), (-350.0, 80.0), (-200.0, 200.0),
    ];
    if randomize {
        return count_range == Some([6, 6]) &&
            authored_positions.is_some_and(|positions|
                positions.len() == POSITIONS.len() && positions.iter().zip(POSITIONS)
                    .all(|(point, (expected_x, expected_y))|
                        point[0] == expected_x && point[1] == expected_y)) &&
            entities.iter().all(|entity|
                !matches!(entity, NativeAuthoredEntity::MiningAsteroid { .. }));
    }
    let mut seen = [false; 6];
    let mut physical_count = 0;
    for entity in entities {
        let NativeAuthoredEntity::MiningAsteroid { body, .. } = entity else {
            continue;
        };
        physical_count += 1;
        let position = body.pose.position;
        let Some(index) = POSITIONS.iter().position(|&(x, y)|
            (position - Vec2::new(x, y)).length_squared() <= 0.000001)
        else { return false };
        if seen[index] { return false }
        seen[index] = true;
    }
    physical_count == 6 && seen.into_iter().all(|found| found)
}

/// Physical source wave membership at the native scene boundary.
/// The same source SavedSquad selection rules apply to Uranus II and III:
/// GetSquadByComposition can omit unavailable types or use differently
/// sized homogeneous squads, but may not substitute a different ship type.
fn authored_reinforcement_types(
    wave: &crate::reinforcements::NativeReinforcementPlan,
    bee_side: i32,
    squads: &HashMap<i64, &NativeSourceSquad>,
    ships: &HashMap<i64, &NativeAuthoredShip>,
) -> Option<Vec<Option<u8>>> {
    let mut actual = Vec::with_capacity(wave.squad_item_ids.len());
    let mut seen = HashSet::new();
    for squad_id in &wave.squad_item_ids {
        let squad = squads.get(squad_id)?;
        if squad.side != bee_side || squad.members.is_empty() {
            return None;
        }
        let mut uniform = None;
        let mut mixed = false;
        for id in &squad.members {
            if !seen.insert(*id) { return None; }
            let ship = ships.get(id)?;
            if ship.side != bee_side { return None; }
            if uniform.is_some_and(|kind| kind != ship.ship_type) {
                mixed = true;
            }
            uniform = Some(ship.ship_type);
        }
        actual.push(if mixed { None } else { uniform });
    }
    Some(actual)
}

fn authored_reinforcement_matches(
    wave: &crate::reinforcements::NativeReinforcementPlan,
    bee_side: i32,
    squads: &HashMap<i64, &NativeSourceSquad>,
    ships: &HashMap<i64, &NativeAuthoredShip>,
    required: &[u8],
    veterans: bool,
) -> bool {
    let Some(actual) = authored_reinforcement_types(
        wave, bee_side, squads, ships,
    ) else { return false };
    authored_type_sequence_matches(&actual, required, veterans)
}

/// Source GetSquadByComposition may skip depleted selections or select a
/// differently sized homogeneous SavedSquad; only ship class order is
/// fixed. A veteran prelude is allowed for explicitly authored old squads.
fn authored_type_sequence_matches(
    actual: &[Option<u8>], required: &[u8], veterans: bool,
) -> bool {
    let in_source_order = |actual: &[Option<u8>]| {
        let mut next = 0;
        for kind in actual {
            let Some(kind) = kind else { return false };
            let Some(offset) = required[next..].iter()
                .position(|expected| expected == kind) else {
                return false;
            };
            next += offset + 1;
        }
        true
    };
    if veterans {
        actual.is_empty() ||
            (0..actual.len()).any(|start| in_source_order(&actual[start..]))
    } else {
        in_source_order(actual)
    }
}

/// Titania I's source-composed 90s Bee arrival.
fn titania_minesweeper_wave_matches_source(
    waves: &[crate::reinforcements::NativeReinforcementPlan],
    bee_side: i32,
    squads: &[NativeSourceSquad],
    entities: &[NativeAuthoredEntity],
) -> bool {
    use crate::reinforcements::NativeReinforcementActivation::AfterSeconds;
    let [wave] = waves else { return false };
    if !matches!(wave.activation, AfterSeconds(seconds)
        if (seconds - 90.0).abs() <= 0.001) ||
        !wave.spawn.is_some_and(|at| at.unity_equal(Vec2::new(325.0, -225.0))) ||
        !wave.entry.is_some_and(|at| at.unity_equal(Vec2::new(200.0, -225.0)))
    {
        return false;
    }
    let by_squad: HashMap<_, _> = squads.iter()
        .map(|squad| (squad.item_id, squad)).collect();
    let by_ship: HashMap<_, _> = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect();
    authored_reinforcement_types(wave, bee_side, &by_squad, &by_ship)
        .is_some_and(|types| authored_type_sequence_matches(&types, &[15, 21, 16], false))
}

/// Off-map Titania II squad placement may scan around obstacles for a
/// clear tangent. The source approach still uses exactly the three
/// physical edges (left, right, bottom) and its fixed outside/inside
/// offsets. No top-of-map arrival can masquerade as original gameplay.
fn titania_beenoculars_lane_matches_source(
    wave: &crate::reinforcements::NativeReinforcementPlan,
    bounds: Aabb,
) -> bool {
    let (Some(spawn), Some(entry)) = (wave.spawn, wave.entry) else {
        return false;
    };
    if !spawn.is_finite() || !entry.is_finite() {
        return false;
    }
    let close = |a: f32, b: f32| (a - b).abs() <= 0.001;
    (close(spawn.x, bounds.min.x - 80.0) &&
     close(entry.x, bounds.min.x + 28.0) &&
     close(spawn.y, entry.y) &&
     (bounds.min.y + 24.0..=bounds.max.y - 24.0).contains(&entry.y)) ||
    (close(spawn.x, bounds.max.x + 80.0) &&
     close(entry.x, bounds.max.x - 28.0) &&
     close(spawn.y, entry.y) &&
     (bounds.min.y + 24.0..=bounds.max.y - 24.0).contains(&entry.y)) ||
    (close(spawn.y, bounds.min.y - 80.0) &&
     close(entry.y, bounds.min.y + 28.0) &&
     close(spawn.x, entry.x) &&
     (bounds.min.x + 24.0..=bounds.max.x - 24.0).contains(&entry.x))
}

/// Titania II stages 15 original timed Bee counterattack callbacks after
/// the opening deployment. Each independently routed arrival keeps its
/// real SavedSquad and original ship class. Validate only on import; the
/// fixed-step simulation consumes the ordinary reinforcement queue.
fn titania_beenoculars_waves_match_source(
    waves: &[crate::reinforcements::NativeReinforcementPlan],
    bounds: Aabb,
    bee_side: i32,
    squads: &[NativeSourceSquad],
    entities: &[NativeAuthoredEntity],
) -> bool {
    use crate::reinforcements::NativeReinforcementActivation::AfterSeconds;
    const EXPECTED: [(i32, &[u8]); 15] = [
        (15, &[15]), (20, &[21]), (25, &[14]), (30, &[16]),
        (60, &[15, 21]), (75, &[15, 21]),
        (120, &[14, 22]), (135, &[14, 22]),
        (210, &[16, 15]), (225, &[16, 15]),
        (300, &[21, 22]), (315, &[21, 22]),
        (375, &[16, 15, 14, 22]),
        (390, &[16, 15]), (405, &[14, 22]),
    ];
    let by_squad: HashMap<_, _> = squads.iter().map(|squad|
        (squad.item_id, squad)
    ).collect();
    let by_ship: HashMap<_, _> = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect();
    let mut by_time = std::collections::BTreeMap::<i32, Vec<Option<u8>>>::new();
    let mut claimed = HashSet::new();
    for wave in waves {
        let AfterSeconds(seconds) = wave.activation else { return false };
        if !seconds.is_finite() { return false; }
        let due = seconds.round() as i32;
        if (seconds - due as f32).abs() > 0.0001 ||
            !EXPECTED.iter().any(|(expected, _)| *expected == due) ||
            wave.spawn.is_none_or(|at| !at.is_finite()) ||
            wave.entry.is_none_or(|at| !at.is_finite()) ||
            !titania_beenoculars_lane_matches_source(wave, bounds) ||
            wave.squad_item_ids.iter().any(|id| !claimed.insert(*id))
        {
            return false;
        }
        let Some(types) = authored_reinforcement_types(
            wave, bee_side, &by_squad, &by_ship,
        ) else { return false };
        by_time.entry(due).or_default().extend(types);
    }
    // Source GetSquadByComposition may be empty after prior casualties.
    // Every surviving selected squad must still follow the original
    // per-callback type order; missing waves need no dummy simulation.
    if !EXPECTED.iter().all(|(due, types)|
        by_time.get(due).is_none_or(|actual|
            authored_type_sequence_matches(actual, types, false)))
    {
        return false;
    }
    // Four independent Bee squads (Hornet, Wasp, Honeybee, Leafcutter)
    // enter when the original intro ends; they must be physically present
    // rather than hidden behind the later timer queue.
    let mut opening = Vec::new();
    for squad in squads.iter().filter(|squad|
        squad.side == bee_side && !squad.members.is_empty() &&
        !claimed.contains(&squad.item_id)
    ) {
        let mut kind = None;
        for member in &squad.members {
            let Some(ship) = by_ship.get(member) else { return false };
            if ship.side != bee_side || kind.is_some_and(|known|
                known != ship.ship_type
            ) {
                return false;
            }
            kind = Some(ship.ship_type);
        }
        opening.push(kind.expect("nonempty source squad"));
    }
    opening.sort_unstable();
    opening.iter().all(|kind| matches!(kind, 14 | 15 | 16 | 21)) &&
        opening.windows(2).all(|pair| pair[0] != pair[1])
}

/// Neptune II's original 120/240/360/480-second waves and growing
/// 60-second reinforcements. Every arrival uses the SAME physical source
/// squads and AI home entry point as ordinary playable combat.
fn neptune_production_waves_match_source(
    waves: &[crate::reinforcements::NativeReinforcementPlan],
    ai_home: Vec2,
    bee_side: i32,
    squads: &[NativeSourceSquad],
    entities: &[NativeAuthoredEntity],
) -> bool {
    use crate::reinforcements::NativeReinforcementActivation::AfterSeconds;
    if waves.len() < 4 { return false; }
    let by_squad: HashMap<_, _> = squads.iter()
        .map(|squad| (squad.item_id, squad)).collect();
    let by_ship: HashMap<_, _> = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect();
    let mut arrivals: Vec<(u32, Vec<Option<u8>>)> = Vec::new();
    for wave in waves {
        let AfterSeconds(seconds) = wave.activation else { return false };
        if !seconds.is_finite() || seconds <= 0.0 ||
            seconds > u32::MAX as f32 ||
            (seconds - seconds.round()).abs() > 0.0001 ||
            !wave.spawn.is_some_and(|p|
                p.unity_equal(ai_home + Vec2::new(100.0, 0.0))) ||
            !wave.entry.is_some_and(|p| p.unity_equal(ai_home))
        {
            return false;
        }
        let second = seconds as u32;
        let Some(types) = authored_reinforcement_types(
            wave, bee_side, &by_squad, &by_ship,
        ) else { return false };
        if let Some((prior, actual)) = arrivals.last_mut() {
            if second == *prior {
                actual.extend(types);
                continue;
            }
            if second < *prior { return false; }
        }
        arrivals.push((second, types));
    }
    if arrivals.len() < 4 { return false; }
    const INITIAL: [&[u8]; 4] = [
        &[14, 14, 15, 15],
        &[14, 21, 15, 15],
        &[14, 21, 21, 15, 15, 22, 22, 22],
        &[14, 21, 21, 15, 15, 22, 22, 22, 16, 16],
    ];
    const LATE: &[u8] = &[14, 21, 21, 15, 15, 22, 22, 22, 16, 16];
    const EXTRA: &[u8] = &[21, 21, 15, 22, 22, 16, 16];
    for (index, (second, actual)) in arrivals.iter().enumerate() {
        let due = if index < 4 {
            120_u64 * (index as u64 + 1)
        } else {
            480_u64 + 60 * (index as u64 - 3)
        };
        if u64::from(*second) != due { return false; }
        // The source repeating ScaledTimer continues after the finite
        // SavedSquad fleet is exhausted. Empty waves have no composition
        // to verify; avoid allocating an O(wave_number) template for
        // every subsequent story-only tick.
        if actual.is_empty() { continue; }
        let required = if index < 4 {
            INITIAL[index].to_vec()
        } else {
            let mut types = LATE.to_vec();
            for _ in 4..index { types.extend_from_slice(EXTRA); }
            types
        };
        // Only wave four prefixes previously fought saved squads.
        if !authored_type_sequence_matches(actual, &required, index == 3) {
            return false;
        }
    }
    true
}

/// The Uranus III 60-second follow-up timer introduces the exact original
/// Bee classes from AIStartingPosition + (100,0), with an approach to the
/// original AI home. The real source can omit depleted squad types.
fn uranus_new_threat_wave_matches_source(
    waves: &[crate::reinforcements::NativeReinforcementPlan],
    ai_home: Vec2,
    bee_side: i32,
    squads: &[NativeSourceSquad],
    entities: &[NativeAuthoredEntity],
) -> bool {
    use crate::reinforcements::NativeReinforcementActivation::AfterSeconds;
    let [wave] = waves else { return false };
    if !matches!(wave.activation, AfterSeconds(seconds)
        if (seconds - 60.0).abs() <= 0.0001) ||
        !wave.spawn.is_some_and(|start|
            start.unity_equal(ai_home + Vec2::new(100.0, 0.0))) ||
        !wave.entry.is_some_and(|entry| entry.unity_equal(ai_home))
    {
        return false;
    }
    let by_squad = squads.iter().map(|squad|
        (squad.item_id, squad)).collect::<HashMap<_, _>>();
    let by_ship = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect::<HashMap<_, _>>();
    authored_reinforcement_matches(
        wave, bee_side, &by_squad, &by_ship,
        &[14, 21, 15, 22, 22], false,
    )
}

/// Validate Uranus II's six timers against all nine *physical* source
/// AddReinforcementSquads calls. Three later timers each launch one
/// upper-lane and one lower-lane formation. Reusing a timer with all
/// squads on one lane changes gameplay, pathfinding and HiveMind tactics.
fn uranus_defensive_waves_match_source(
    waves: &[crate::reinforcements::NativeReinforcementPlan],
    ai_home: Vec2,
    bee_side: i32,
    squads: &[NativeSourceSquad],
    entities: &[NativeAuthoredEntity],
) -> bool {
    use crate::reinforcements::NativeReinforcementActivation::AfterSeconds;
    if waves.len() != 9 { return false; }
    let timed = |wave: &crate::reinforcements::NativeReinforcementPlan, at: f32|
        matches!(wave.activation, AfterSeconds(seconds)
            if (seconds - at).abs() <= 0.0001);
    // GetSquadByComposition accepts fewer or more ships when the source
    // roster cannot supply the ideal count. Validate the exact ordered
    // ship types and real nonempty squads, not unattainable ideal sizes.
    // The fifth upper wave may prefix surviving mixed veteran squads.
    const ORDINARY: &[u8] = &[16, 14, 21, 15, 15];
    const LATE_UPPER: &[u8] = &[14, 21, 15, 3, 16];
    const LOWER: &[u8] = &[14, 21, 15, 22, 22, 16];
    let by_squad: HashMap<_, _> = squads.iter()
        .map(|squad| (squad.item_id, squad)).collect();
    let by_ship: HashMap<_, _> = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
        _ => None,
    }).collect();
    let Some(initial) = waves.iter().find(|wave| timed(wave, 120.0)) else {
        return false;
    };
    let (Some(upper_start), Some(upper_entry)) = (initial.spawn, initial.entry)
        else { return false };
    // CurrentLevelOptions.AIStartingPosition is the source upper entry.
    // Every upper reinforcement starts 100 source units to its right.
    if !upper_entry.unity_equal(ai_home) ||
        !upper_start.unity_equal(ai_home + Vec2::new(100.0, 0.0))
    {
        return false;
    }
    let lower_start = Vec2::new(600.0, -512.0);
    let lower_entry = Vec2::new(450.0, -450.0);
    for (at, upper_count, lower_count) in [
        (120.0, 1, 0), (240.0, 1, 0), (360.0, 1, 0),
        (480.0, 1, 1), (540.0, 1, 1), (600.0, 1, 1),
    ] {
        let (mut upper, mut lower) = (0_usize, 0_usize);
        for wave in waves.iter().filter(|wave| timed(wave, at)) {
            let (Some(start), Some(entry)) = (wave.spawn, wave.entry)
                else { return false };
            let route_upper = start.unity_equal(upper_start) &&
                entry.unity_equal(upper_entry);
            let route_lower = start.unity_equal(lower_start) &&
                entry.unity_equal(lower_entry);
            let (required, veterans) = match (at as u32, route_upper, route_lower) {
                (120 | 240, true, false) => (ORDINARY, false),
                (360, true, false) => (&[22, 22, 14, 21, 15][..], false),
                (480, true, false) => (&[22, 22, 14, 16][..], false),
                (480, false, true) => (&[21, 14, 21][..], false),
                (540, true, false) => (LATE_UPPER, true),
                (540, false, true) => (LOWER, false),
                (600, true, false) => (LATE_UPPER, false),
                (600, false, true) => (&[14, 21, 15, 22, 22, 3, 16][..], false),
                _ => return false,
            };
            if !authored_reinforcement_matches(
                wave, bee_side, &by_squad, &by_ship, required, veterans,
            ) { return false; }
            if route_upper { upper += 1; } else { lower += 1; }
        }
        if (upper, lower) != (upper_count, lower_count) { return false; }
    }
    true
}

#[derive(Deserialize, Clone, Copy, Default)]
struct UnityVec2 { x: f32, y: f32 }

#[derive(Deserialize, Clone, Copy)]
struct UnityVec4 { x: f32, y: f32, z: f32, w: f32 }

#[derive(Deserialize, Clone, Copy)]
struct UnitySize { x: u32, y: u32 }

#[derive(Deserialize)]
struct UnitySupportCollider {
    kind: String,
    vertices: Vec<UnityVec2>,
    #[serde(default)]
    paths: Vec<UnityColliderPath>,
    offset: UnityVec2,
    radius: f32,
}

impl UnitySupportCollider {
    fn into_shape(self, id: i64) -> Result<ShipShape, NativeSnapshotError> {
        let invalid = || NativeSnapshotError::InvalidShip(id);
        match self.kind.as_str() {
            "box" if self.vertices.len() == 4 => {
                let corners = [self.vertices[0].into_vec(), self.vertices[1].into_vec(),
                    self.vertices[2].into_vec(), self.vertices[3].into_vec()];
                live_box_shape(corners).map_err(|_| invalid())
            }
            "polygon" => {
                let paths = if self.paths.is_empty() {
                    vec![self.vertices]
                } else {
                    self.paths.into_iter().map(|path| path.vertices).collect()
                };
                if paths.is_empty() || paths.iter().map(Vec::len).sum::<usize>() > 8192 ||
                    paths.iter().any(|path| path.len() < 3 ||
                        path.iter().any(|point| !point.into_vec().is_finite())) {
                    return Err(invalid());
                }
                let mut paths = paths.into_iter().map(|path| path.into_iter()
                    .map(UnityVec2::into_vec).collect::<Vec<_>>()).collect::<Vec<_>>();
                if paths.len() == 1 {
                    Ok(ShipShape::Polygon(Arc::from(paths.pop().unwrap().into_boxed_slice())))
                } else {
                    Ok(ShipShape::CompoundPolygon(Arc::from(paths.into_iter().map(|path|
                        Arc::from(path.into_boxed_slice())).collect::<Vec<_>>().into_boxed_slice())))
                }
            }
            "circle" if self.vertices.is_empty() && self.offset.into_vec().is_finite() &&
                self.radius.is_finite() && self.radius > 0.0 =>
                Ok(ShipShape::Circle { offset: self.offset.into_vec(), radius: self.radius }),
            _ => Err(invalid()),
        }
    }
}

impl UnityVec2 {
    fn into_vec(self) -> Vec2 { Vec2::new(self.x, self.y) }
}

#[derive(Deserialize)]
struct UnitySnapshot {
    targeting_context: Option<UnityTargetingContext>,
    #[serde(default)]
    source_pool_item_count: Option<i64>,
    #[serde(default)]
    carrier_squad_count: Option<i32>,
    #[serde(default)]
    carrier_carry_drone_max: Option<i32>,
    #[serde(default)]
    carrier_carry_striker_max: Option<i32>,
    source_frame_count: Option<i32>,
    schema_version: u32,
    #[serde(default)]
    source_level_options_id: Option<i32>,
    level_name: String,
    stage_name: String,
    #[serde(default)]
    activate_audio: Option<bool>,
    music_location: Option<NativeMusicLocation>,
    map_background: Option<NativeMapBackdrop>,
    fixed_dt_seconds: f32,
    time_scale: Option<f32>,
    shots_harmless: bool,
    activate_collision_asteroids: bool,
    activate_mining: Option<bool>,
    activate_fog_of_war: Option<bool>,
    camera_min_zoom: Option<i32>,
    camera_max_zoom: Option<i32>,
    camera_motion: Option<NativeCameraMotion>,
    camera_edge_scrolling: Option<bool>,
    activate_hivemind: Option<bool>,
    hivemind_initial_command_delay_seconds: Option<i32>,
    has_obstacles: bool,
    command_settings: UnityCommandSettings,
    bee_side: i32,
    human_side: i32,
    beehive_size_pixels: UnitySize,
    has_policy_episode: bool,
    /// Original exporter captures physical v26 action inputs for every
    /// ordinary ship, not only a Unity-bound RL Agent.
    #[serde(default)]
    native_policy_capabilities_captured: bool,
    /// True ONLY on an explicitly authored native experiment overlay.
    /// It is not evidence that Unity spawned policy Agents in this game:
    /// the native author records that distinct control-provenance receipt.
    #[serde(default)]
    native_policy_authored_episode: bool,
    policy_episode: Option<UnityPolicyEpisode>,
    min: UnityVec2,
    max: UnityVec2,
    starting_positions: Option<Vec<UnityVec2>>,
    original_squad_counts: Option<Vec<i32>>,
    navigation_map_width: i32,
    navigation_map_height: i32,
    navigation_origin_world: UnityVec2,
    navigation_x_axis_world: UnityVec2,
    navigation_y_axis_world: UnityVec2,
    ships: Vec<UnityShip>,
    obstacles: Vec<UnityObstacle>,
    #[serde(default)]
    asteroid_pieces: Vec<UnityAsteroidPiece>,
    map_objects: Vec<UnityMapObject>,
    #[serde(default)]
    projectiles: Vec<UnityProjectile>,
    squads: Vec<UnitySquad>,
    #[serde(default)]
    saved_squad_roster: Option<Vec<UnitySavedSquadRoster>>,
    #[serde(default)]
    hivemind_discovery: Vec<UnityHiveMindDiscovery>,
}

#[derive(Deserialize)]
struct UnitySavedSquadRoster {
    saved_squad_id: i64,
    side: i32,
    saved_squad_order: i32,
    battles_fought: i32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    shooting_strategy: Option<String>,
    #[serde(default)]
    cease_fire: Option<bool>,
    #[serde(default)]
    should_chase: Option<bool>,
    #[serde(default)]
    is_matching_speed: Option<bool>,
    #[serde(default)]
    has_custom_color: Option<bool>,
    #[serde(default)]
    custom_color: Option<UnityColor>,
    is_loaded_into_level: bool,
    ships: Vec<UnitySavedSquadShip>,
}

#[derive(Deserialize)]
struct UnitySavedSquadShip {
    fleet_ship_id: i64,
    ship_type: u8,
    is_dead: bool,
    health: i32,
    max_health: i32,
    offset: UnityVec2,
}

#[derive(Deserialize)]
struct UnityHiveMindDiscovery {
    side: i32,
    #[serde(default)]
    ship_ids: Vec<i64>,
    #[serde(default)]
    obstacle_ids: Vec<i64>,
    #[serde(default)]
    mining_asteroid_ids: Vec<i64>,
    #[serde(default)]
    map_object_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct UnityPolicyEpisode {
    bee_side: i32,
    human_side: i32,
    bee_starting_tsv: i32,
    human_starting_tsv: i32,
    timeout_seconds: f32,
    discovery_baselines: Option<Vec<i32>>,
    #[serde(default)]
    episode_number: u32,
    #[serde(default)]
    team0_movement_disabled: Option<bool>,
    #[serde(default)]
    team1_movement_disabled: Option<bool>,
    #[serde(default)]
    group_participants: Vec<UnityGroupParticipant>,
}

#[derive(Deserialize)]
struct UnityGroupParticipant {
    agent_id: u64,
    ship_id: i64,
    side: i32,
    team_id: u8,
}

#[derive(Deserialize)]
struct UnityTargetingContext { has_player: bool, user_side: i32 }

#[derive(Deserialize)]
struct UnityCombatActivity {
    enabled: bool,
    window_seconds: f32,
    active: bool,
    elapsed_seconds: f32,
}
impl UnityCombatActivity {
    fn convert(self) -> Result<bees_sim::combat_world::NativeCombatActivity, NativeSnapshotError> {
        let source = bees_sim::combat_world::NativeCombatActivity {
            enabled: self.enabled, window_seconds: self.window_seconds,
            elapsed_seconds: self.active.then_some(self.elapsed_seconds),
        };
        if !source.valid() || !self.elapsed_seconds.is_finite() || self.elapsed_seconds < 0.0 {
            return Err(NativeSnapshotError::InvalidLevelBounds);
        }
        Ok(source)
    }
}

#[derive(Deserialize)]
struct UnityShip {
    combat_activity: Option<UnityCombatActivity>,
    special_weapon: Option<UnitySpecialWeapon>,
    weapon_rank_source: Option<UnityWeaponRankSource>,
    target_geometry: Option<UnityShipTargetGeometry>,
    entity_id: i64,
    ship_type: u8,
    side: i32,
    health: i32,
    max_health: i32,
    max_tsv: i32,
    current_tsv: i32,
    mined_cargo: i32,
    original_health: i32,
    size_class: f32,
    special: UnityShipSpecial,
    size_pixels: UnitySize,
    has_healing_zone: bool,
    healing_zone: Option<UnitySupportCollider>,
    has_warp_zone: bool,
    warp_zone: Option<UnitySupportCollider>,
    fleet_ship_id: i64,
    persistent_fleet: bool,
    position: UnityVec2,
    rotation_degrees: f32,
    rotation_speed: f32,
    base_speed: f32,
    current_speed: f32,
    body_velocity: UnityVec2,
    height: f32,
    turning_radius: f32,
    half_width: f32,
    half_height: f32,
    offset_from_center: UnityVec2,
    path_clearance: i32,
    mobile: bool,
    cannot_change_orders: bool,
    /// Source Ship.CanOverrideBounds may be omitted by legacy snapshots.
    #[serde(default)]
    can_override_bounds: bool,
    user_controlled: bool,
    has_target_coordinates: bool,
    target_coordinates: UnityVec2,
    #[serde(default)]
    has_initial_move_destination: bool,
    #[serde(default)]
    initial_move_destination: UnityVec2,
    #[serde(default)]
    has_initial_move_direction: bool,
    #[serde(default)]
    initial_move_direction_degrees: f32,
    is_rl_policy_controlled: bool,
    is_moving: bool,
    movement_direction: u16,
    longest_side: f32,
    max_weapon_range: f32,
    firepower: f32,
    is_bomber: bool,
    is_carrier_ship: bool,
    has_communication: bool,
    communication: UnityVec4,
    has_bound_policy: bool,
    policy_team_id: i32,
    policy_quarter_turns: i32,
    policy_movement_disabled: bool,
    policy_cease_fire: bool,
    observed_weapons: Vec<UnityObservedWeapon>,
    source_sight: Option<i32>,
    effective_vision_range: i32,
    /// Legacy scene exports omit the initially created SpriteMask radius.
    fog_vision_radius: Option<f32>,
    hivemind_registered: bool,
    hivemind_vision_enabled: bool,
    hivemind_sight_range: i32,
    has_weapons: bool,
    has_turrets: bool,
    has_special_action: bool,
    special_ready: bool,
    special_resource_fraction: f32,
    special_cooldown_fraction: f32,
    special_phase: f32,
    mining_possible: bool,
    healing_possible: bool,
    warp_possible: bool,
    is_carrier_child: bool,
    has_living_parent_carrier: bool,
    parent_carrier_id: i64,
    team_retainable_mined_tsv: i32,
    side_starting_tsv: i32,
    self_weapons: Vec<UnitySelfWeapon>,
    // Required in v2, exported from the actual Unity Weapon/Piece instances.
    turrets: Vec<UnityTurret>,
}

#[derive(Deserialize)]
struct UnityProjectile {
    entity_id: i64,
    projectile_type: u8,
    power: i32,
    range: i32,
    position: UnityVec2,
    starting_position: UnityVec2,
    velocity: UnityVec2,
    angle_radians: f32,
    rotation_degrees: f32,
    rocket_timer_elapsed_seconds: f32,
    beam_length_scale: f32,
    #[serde(default)]
    explosion_elapsed_seconds: f32,
    #[serde(default)]
    explosion_radius: f32,
    #[serde(default)]
    rl_root_active_count: i32,
    bomb_timer_elapsed_seconds: f32,
    bomb_local_rotation: f32,
    bomb_local_offset: UnityVec2,
    shooter_id: i64,
    shooter_side: i32,
    shooter_is_fire_barge: bool,
    #[serde(default)]
    self_detonation: bool,
    #[serde(default)]
    rl_track_shot: bool,
    #[serde(default)]
    rl_root_shooter_id: i64,
    #[serde(default)]
    rl_root_shooter_side: i32,
    #[serde(default)]
    has_tracked_root: bool,
    #[serde(default)]
    rl_root_contact: bool,
    #[serde(default)]
    rl_root_near: bool,
    weapon_slot: i32,
    target_id: i64,
    root_shot_id: i64,
    command_outcome_id: i64,
    has_rocket_timer: bool,
    rocket_timer_start_immediate: bool,
    has_beam_state: bool,
    #[serde(default)]
    has_explosion_state: bool,
    #[serde(default)]
    explosion_harmless: bool,
    has_bomb_state: bool,
    bomb_pending_damage: bool,
    contacted_ship_id: i64,
    shooter_fleet_ship_id: i64,
    ignored_ship_ids: Vec<i64>,
    hit_ship_ids: Vec<i64>,
    #[serde(default)]
    hit_obstacle_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct UnityShipSpecial {
    kind: String,
    power: i32,
    can_override_bounds: Option<bool>,
    initial_charge_phase: Option<u8>,
    initial_charge_elapsed_seconds: Option<f32>,
    #[serde(default)]
    initial_charge_command_owned: Option<bool>,
    #[serde(default)]
    initial_charge_completed: Option<bool>,
    #[serde(default)]
    initial_charge_hit_ship_ids: Vec<i64>,
    initial_charge_queued: Option<bool>,
    carrier_id: i64,
    #[serde(default)]
    last_carrier_position: Option<UnityVec2>,
    offset_from_center: UnityVec2,
    refill_distance: f32,
    scout_enabled: bool,
    scout_beacons_dropped: Option<u8>,
    scout_remaining_cooldown_seconds: Option<f32>,
    scout_cooldown_ready: Option<bool>,
    #[serde(default)]
    striker_bomb_ready: Option<bool>,
    #[serde(default)]
    striker_reload_elapsed_seconds: Option<f32>,
    beacon: Option<UnityBeaconTemplate>,
    queen_spawn: Option<native_game_scene::GameQueenSpawn>,
}

#[derive(Deserialize)]
struct UnityBeaconTemplate {
    combat_activity: Option<UnityCombatActivity>,
    targeting: Option<UnityBeaconTargetSource>,
    original_health: i32,
    health: i32,
    max_tsv: i32,
    size_class: f32,
    base_speed: f32,
    rotation_speed: f32,
    height: f32,
    longest_side: f32,
    effective_vision_range: i32,
    hivemind_registered: bool,
    hivemind_vision_enabled: bool,
    max_living_ships_per_side: i32,
}

#[derive(Deserialize)]
struct UnityBeaconTargetSource {
    front_offset: f32,
    ship_type_letter: u8,
    firepower: f32,
}

impl UnityShipSpecial {
    fn into_native(self, id: i64, ship_type: u8, schema: u32, catalog: &ShipAssetCatalog)
        -> Result<Option<NativeAuthoredShipSpecial>, NativeSnapshotError>
    {
        let invalid = || NativeSnapshotError::InvalidShip(id);
        if self.power < 0 { return Err(invalid()); }
        let initial_manual_charge = if schema >= 49 {
            let captured_phase = self.initial_charge_phase.ok_or_else(invalid)?;
            let elapsed_seconds = self.initial_charge_elapsed_seconds.ok_or_else(invalid)?;
            let command_owned = if schema >= 52 {
                self.initial_charge_command_owned.ok_or_else(invalid)?
            } else { false };
            let completed = if schema >= 52 {
                self.initial_charge_completed.ok_or_else(invalid)?
            } else { false };
            if completed != (captured_phase == 4) { return Err(invalid()); }
            let phase = captured_phase;
            if !elapsed_seconds.is_finite() || elapsed_seconds < 0.0 || phase > 4 ||
                (phase == 4 && !command_owned) ||
                (phase == 0 && elapsed_seconds != 0.0) {
                return Err(invalid());
            }
            let hit_ship_ids = if schema >= 50 {
                self.initial_charge_hit_ship_ids.clone()
            } else { Vec::new() };
            let queued_charge = if schema >= 51 {
                self.initial_charge_queued.ok_or_else(invalid)?
            } else { false };
            if (phase != 2 && !hit_ship_ids.is_empty()) ||
                (phase == 0 && queued_charge) ||
                (phase == 4 && (queued_charge || !hit_ship_ids.is_empty())) ||
                hit_ship_ids.iter().any(|&id| id <= 0) ||
                hit_ship_ids.windows(2).any(|pair| pair[0] >= pair[1]) {
                return Err(invalid());
            }
            (phase != 0).then_some(bees_sim::combat_world::GameBargeChargeInitialState {
                phase, elapsed_seconds, command_owned, queued_charge, hit_ship_ids,
            })
        } else { None };
        let special = match (self.kind.as_str(), ship_type) {
            // A captured Queen uses exactly the same spawn template and
            // CombatWorld implementation as a standalone native Queen.
            ("queen", 17) if schema >= 35 => self.queen_spawn
                .ok_or_else(invalid)?.into_native(catalog, true)?,
            ("none", 17) => return Err(invalid()),
            ("none", kind) if !matches!(kind, 0 | 10 | 18 | 19 | 22) => return Ok(None),
            // Ship.ClearData resets CanOverrideBounds to false. The only
            // source assignment to true is the Pluto campaign Scout, so an
            // older Barge snapshot has an exact false value.
            ("barge", 0) if schema < 30 => NativeAuthoredShipSpecial::Barge {
                power: self.power, can_override_bounds: Some(false),
                initial_manual_charge: None,
            },
            ("barge", 0) if schema >= 30 && self.can_override_bounds.is_none() =>
                return Err(invalid()),
            ("barge", 0) => NativeAuthoredShipSpecial::Barge {
                power: self.power,
                can_override_bounds: self.can_override_bounds,
                initial_manual_charge,
            },
            ("fire-barge", 10) => NativeAuthoredShipSpecial::FireBarge { power: self.power },
            ("yellow-jacket", 22) => NativeAuthoredShipSpecial::YellowJacket { power: self.power },
            ("striker", 19) if self.carrier_id >= 0 &&
                (schema < 44 || self.last_carrier_position
                    .is_some_and(|point| point.into_vec().is_finite())) &&
                self.offset_from_center.into_vec().is_finite() &&
                self.refill_distance.is_finite() && self.refill_distance > 0.0 =>
                NativeAuthoredShipSpecial::Striker { power: self.power,
                    initial: if schema >= 53 {
                        let bomb_ready = self.striker_bomb_ready.ok_or_else(invalid)?;
                        let elapsed = self.striker_reload_elapsed_seconds.ok_or_else(invalid)?;
                        let reload_timer = bees_sim::timer::ScaledTimer::from_source_phase(
                            1.0, elapsed, true, false,
                        ).ok_or_else(invalid)?;
                        Some(bees_sim::combat_world::StrikerInitialState {
                            bomb_ready, reload_timer,
                        })
                    } else { None },
                    carrier: GameStrikerCarrier {
                    carrier_id: (self.carrier_id != 0).then_some(self.carrier_id),
                    last_carrier_position: if schema < 44 { Vec2::ZERO } else {
                        self.last_carrier_position.expect("schema 44 requires Striker position")
                            .into_vec()
                    },
                    offset_from_center: self.offset_from_center.into_vec(),
                    refill_distance: self.refill_distance,
                } },
            ("scout", 18) => {
                let source = self.beacon.ok_or_else(invalid)?;
                let dropped = match self.scout_beacons_dropped {
                    Some(value) => value,
                    None if schema < 37 => 0,
                    _ => return Err(invalid()),
                };
                let remaining_cooldown_seconds = match self.scout_remaining_cooldown_seconds {
                    Some(value) if value.is_finite() &&
                        (0.0..=bees_sim::combat_world::SCOUT_BEACON_COOLDOWN_SECONDS)
                            .contains(&value) => value,
                    None if schema < 37 => 0.0,
                    _ => return Err(invalid()),
                };
                let cooldown_ready = match self.scout_cooldown_ready {
                    Some(value) if schema >= 66 => value,
                    None if schema < 66 => true,
                    _ => return Err(invalid()),
                };
                if dropped > 5 || (dropped == 5 && self.scout_enabled) {
                    return Err(invalid());
                }
                let targeting = match source.targeting {
                    Some(value) if value.front_offset.is_finite() && value.ship_type_letter < 24 &&
                        value.firepower.is_finite() && value.firepower >= 0.0 =>
                        Some(bees_sim::combat_world::NativeBeaconTargetSource {
                            front_offset: value.front_offset, ship_type_letter: value.ship_type_letter,
                            firepower: value.firepower,
                        }),
                    None if schema < 23 => None,
                    _ => return Err(invalid()),
                };
                if source.original_health <= 0 || source.health <= 0 ||
                    source.health > source.original_health || source.max_tsv < 0 ||
                    !source.size_class.is_finite() || source.size_class < 0.0 ||
                    ![source.base_speed, source.rotation_speed, source.height, source.longest_side]
                        .iter().all(|v| v.is_finite() && *v >= 0.0) || source.height <= 0.0 ||
                    source.effective_vision_range < 0 || source.max_living_ships_per_side < 0 ||
                    (source.hivemind_vision_enabled && (!source.hivemind_registered || source.effective_vision_range == 0))
                { return Err(invalid()); }
                NativeAuthoredShipSpecial::Scout {
                    enabled: self.scout_enabled, dropped, remaining_cooldown_seconds,
                    cooldown_at_exact_boundary: remaining_cooldown_seconds == 0.0 &&
                        !cooldown_ready,
                    beacon: Arc::new(NativeBeaconTemplate {
                    physical: ScoutBeaconSpec {
                        combat_activity: source.combat_activity.map(UnityCombatActivity::convert).transpose()?,
                        beacon_asset: catalog.by_type(BEACON_TYPE).ok_or_else(invalid)?.clone(),
                        beacon_vitals: ShipVitals::new(source.health, source.health, source.max_tsv, 0)
                            .map_err(NativeSnapshotError::Combat)?,
                        beacon_base_speed: source.base_speed, beacon_rotation_speed: source.rotation_speed,
                        beacon_height: source.height, beacon_original_health: source.original_health,
                        beacon_size_class: source.size_class,
                        targeting,
                        max_living_ships_per_side: (source.max_living_ships_per_side > 0)
                            .then_some(source.max_living_ships_per_side as usize),
                    },
                    perception: AuthoredShipPerception {
                        longest_side: Some(source.longest_side),
                        firepower: targeting.map_or(0.0, |value| value.firepower),
                        is_carrier_ship: false, minerals_mined_this_level: 0,
                        observed_weapons: [None; 5], allied_communication: None,
                    },
                    vision: NativeSourceVision {
                        source_sight: Some(source.effective_vision_range),
                        effective_range: source.effective_vision_range, trigger_range: source.effective_vision_range,
                        fog_radius: None,
                        registered: source.hivemind_registered, enabled: source.hivemind_vision_enabled,
                    },
                }) }
            }
            _ => return Err(invalid()),
        };
        Ok(Some(special))
    }
}

#[derive(Deserialize)]
struct UnitySelfWeapon {
    slot: usize,
    weapon_type: u8,
    position: UnityVec2,
    range: f32,
    power: f32,
    rate_of_fire: f32,
    rotation_rate: f32,
    projectile_value: f32,
    projectile_speed: f64,
    has_projectile_speed: bool,
    has_target_ship: bool,
}

#[derive(Deserialize)]
struct UnityObservedWeapon {
    slot: usize,
    weapon_type: u8,
    range: f32,
    power: f32,
    rate_of_fire: f32,
    #[serde(default)]
    firepower: Option<f32>,
}

#[derive(Deserialize)]
struct UnityWeaponRankSource {
    fleet_owner_ship_id: i64,
    ship_type_letter: u8,
    last_killed: i32,
    fleet_damage_done: i32,
    firepower: f32,
    max_range: i32,
    speed: f32,
}

#[derive(Deserialize)]
struct UnitySpecialTrigger {
    collider: UnitySupportCollider,
    layer: u8,
    enabled: bool,
}

impl UnitySpecialTrigger {
    fn into_native(self, id: i64) -> Result<NativeTurretRangeSpec, NativeSnapshotError> {
        let ShipShape::Circle { offset, radius } = self.collider.into_shape(id)? else {
            return Err(NativeSnapshotError::InvalidShip(id));
        };
        let spec = NativeTurretRangeSpec { offset, radius, layer: self.layer, enabled: self.enabled };
        if !spec.valid() { return Err(NativeSnapshotError::InvalidShip(id)); }
        Ok(spec)
    }
}

#[derive(Deserialize)]
struct UnitySpecialWeapon {
    weapon_id: i64,
    slot: usize,
    power: i32,
    #[serde(default)]
    initial_target_ship_id: i64,
    mount_offset: UnityVec2,
    /// Source Weapon.HasClearLineOfFire uses PieceTransform, not
    /// Weapon.GetPosition. Existing recordings may omit this.
    #[serde(default)]
    linecast_offset: Option<UnityVec2>,
    charge_range: Option<UnitySpecialTrigger>,
    proximity: Option<UnitySpecialTrigger>,
}

#[derive(Deserialize)]
struct UnityShipTargetGeometry {
    front_offset: f32,
    bounds_latched: bool,
}

#[derive(Deserialize)]
struct UnityTurret {
    aim_at_front_of_ship: Option<bool>,
    range_collider: Option<UnitySupportCollider>,
    range_layer: Option<u8>,
    range_enabled: Option<bool>,
    slot: usize,
    weapon_type: u8,
    projectile_type: u8,
    weapon_sound_type: Option<u8>,
    power: i32,
    mount_offset: UnityVec2,
    left_offset: UnityVec2,
    right_offset: UnityVec2,
    initial_rotation_degrees: f32,
    rotation_rate: f32,
    range: f32,
    rate_of_fire: f32,
    projectile_value: f32,
    projectile_speed: f64,
    fire_pattern: String,
    #[serde(default)]
    targeting_passes: u8,
    #[serde(default)]
    ready_to_fire: bool,
    #[serde(default)]
    is_aligned_with_target: bool,
    #[serde(default)]
    is_firing_manually: bool,
    #[serde(default)]
    is_rl_controlled: bool,
    #[serde(default)]
    rl_fire_requested: bool,
    #[serde(default)]
    target_ship_id: i64,
    #[serde(default)]
    target_asteroid_id: i64,
    #[serde(default)]
    target_point: UnityVec2,
    #[serde(default)]
    targeting_timer_elapsed: f32,
    #[serde(default)]
    has_charge_state: bool,
    #[serde(default)]
    charge_elapsed_seconds: f32,
    #[serde(default)]
    charge_paused: bool,
}

#[derive(Deserialize)]
struct UnityCommandSettings {
    max_command_seconds: f32,
    ai_random_max_distance: f32,
    ai_patrol_max_size: f32,
    ai_squad_patrol_seconds: f32,
    ai_squad_following_seconds: f32,
    ai_squad_guard_seconds: f32,
}

impl From<UnityCommandSettings> for bees_gameplay::commands::HiveMindCommandSettings {
    fn from(value: UnityCommandSettings) -> Self {
        Self {
            max_command_seconds: value.max_command_seconds,
            ai_random_max_distance: value.ai_random_max_distance,
            ai_patrol_max_size: value.ai_patrol_max_size,
            ai_squad_patrol_seconds: value.ai_squad_patrol_seconds,
            ai_squad_following_seconds: value.ai_squad_following_seconds,
            ai_squad_guard_seconds: value.ai_squad_guard_seconds,
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
struct UnityColor {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

impl UnityColor {
    fn valid(self) -> bool {
        [self.r, self.g, self.b, self.a].iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
    }

    fn rgb8(self) -> [u8; 3] {
        [self.r, self.g, self.b].map(|v| (v * 255.0).round() as u8)
    }
}

#[derive(Deserialize)]
struct UnitySquad {
    #[serde(default)]
    name: Option<String>,
    saved_squad_id: Option<i64>,
    #[serde(default)]
    saved_squad_is_loaded_into_level: Option<bool>,
    banned_strategies: Option<Vec<String>>,
    is_carrier_squad: Option<bool>,
    squad_number: Option<i32>,
    is_minion_squad: Option<bool>,
    mother_squad_item_id: Option<i64>,
    queen_id: Option<i64>,
    queen_wave_sequence: Option<u64>,
    is_hivemind_controlled: Option<bool>,
    is_immobile: Option<bool>,
    opponent_id_decimal: Option<String>,
    item_id: i64,
    side: i32,
    member_ids: Vec<i64>,
    user_controlled: bool,
    can_accept_input: bool,
    locked_on: bool,
    should_chase: Option<bool>,
    is_matching_speed: Option<bool>,
    current_speed: Option<f32>,
    cease_fire: Option<bool>,
    has_custom_color: Option<bool>,
    custom_color: Option<UnityColor>,
    shooting_strategy: String,
    #[serde(default, alias = "initial_player_move_to_point")]
    initial_move_command: Option<UnityInitialMoveCommand>,
    #[serde(default)]
    initial_aggressive_command: Option<UnityInitialAggressiveCommand>,
    #[serde(default)]
    initial_circle_command: Option<UnityInitialCircleCommand>,
    #[serde(default)]
    initial_friendly_command: Option<UnityInitialFriendlyCommand>,
    #[serde(default)]
    initial_charge_command: Option<UnityInitialChargeCommand>,
    #[serde(default)]
    initial_bombing_command: Option<UnityInitialBombingCommand>,
    #[serde(default)]
    initial_mining_command: Option<UnityInitialMiningCommand>,
    #[serde(default)]
    initial_patrol_command: Option<UnityInitialPatrolCommand>,
    #[serde(default)]
    initial_hold_command: Option<UnityInitialHoldCommand>,
    #[serde(default)]
    initial_scouting_command: Option<UnityInitialScoutingCommand>,
    #[serde(default)]
    initial_heal_command: Option<UnityInitialHealCommand>,
    #[serde(default)]
    initial_full_retreat_command: Option<UnityInitialFullRetreatCommand>,
    #[serde(default)]
    initial_swipe_command: Option<UnityInitialSwipeCommand>,
    #[serde(default)]
    initial_in_and_out_command: Option<UnityInitialInAndOutCommand>,
    #[serde(default)]
    initial_retreat_command: Option<UnityInitialRetreatCommand>,
    #[serde(default)]
    initial_scripted_queue_repeat: bool,
    #[serde(default)]
    initial_scripted_queue: Vec<UnityScriptedCommand>,
}

#[derive(Deserialize)]
struct UnityInitialMoveCommand {
    command_id: i64,
    #[serde(default)]
    kind: Option<String>,
    command_poll: bees_sim::timer::ScaledTimer,
    timeout: bees_sim::timer::ScaledTimer,
    #[serde(default)]
    scripted: bool,
}

#[derive(Deserialize)]
struct UnityInitialAggressiveCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    comfortably_in_range: bool,
    consecutive_range_polls: u8,
    has_taken_position: bool,
    close_to_target: bool,
    coroutine_member_ids: Vec<i64>,
    coroutine_next_member: i64,
    target_original_queue: Vec<i64>,
    target_pending_queue: Vec<i64>,
    retained_targets: Vec<UnityRetainedCommandTarget>,
}

#[derive(Deserialize)]
struct UnityInitialCircleCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    reached_enemy: bool,
    has_set_ideal_distance: bool,
    ideal_distance: f32,
    last_destination: UnityVec2,
}

#[derive(Deserialize)]
struct UnityInitialFriendlyCommand {
    command_id: i64,
    target_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    timeout: bees_sim::timer::ScaledTimer,
    guard: bool,
    has_timeout: bool,
    guard_position: i32,
}

#[derive(Deserialize)]
struct UnityInitialChargeCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Deserialize)]
struct UnityInitialBombingCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    fast_poll: bool,
    timer_loops: i32,
    strikers: Vec<UnityBombingStrikerState>,
}

#[derive(Deserialize)]
struct UnityInitialMiningCommand {
    command_id: i64,
    target_asteroid_id: i64,
    mined_tsv: i64,
    destination_offset: UnityVec2,
    command_poll: bees_sim::timer::ScaledTimer,
    mining_poll: Option<bees_sim::timer::ScaledTimer>,
    stop_moving_poll: Option<bees_sim::timer::ScaledTimer>,
    has_found_all: bool,
    mining_ship_ids: Vec<i64>,
    currently_mining_ship_ids: Vec<i64>,
    #[serde(default)]
    mining_animation_states: Vec<UnityMiningAnimationState>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnityMiningAnimationState {
    ship_id: i64,
    elapsed_seconds: f32,
}

#[derive(Deserialize)]
struct UnityInitialPatrolCommand {
    command_id: i64,
    corners: [UnityVec2; 4],
    command_poll: bees_sim::timer::ScaledTimer,
}

#[derive(Deserialize)]
struct UnityInitialHoldCommand {
    command_id: i64,
    timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Deserialize)]
struct UnityInitialScoutingCommand {
    command_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    timeout: Option<bees_sim::timer::ScaledTimer>,
    has_timeout: bool,
    found_ships: bool,
    beacon_poll: Option<bees_sim::timer::ScaledTimer>,
    after_sighting: Option<bees_sim::timer::ScaledTimer>,
    scout_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct UnityInitialHealCommand {
    command_id: i64,
    earned_tsv: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    healing_poll: Option<bees_sim::timer::ScaledTimer>,
    beehive_ids: Vec<i64>,
    pending_ship_ids: Vec<i64>,
    waiting_ship_ids: Vec<i64>,
    healing_ship_ids: Vec<i64>,
    assignments: Vec<UnityHealAssignment>,
}

#[derive(Deserialize)]
struct UnityHealAssignment {
    ship_id: i64,
    beehive_id: i64,
}

#[derive(Deserialize)]
struct UnityInitialFullRetreatCommand {
    command_id: i64,
    gate_id: i64,
    earned_tsv: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    timeout: bees_sim::timer::ScaledTimer,
    warp_poll: Option<bees_sim::timer::ScaledTimer>,
    participant_ids: Vec<i64>,
    waiting_ids: Vec<i64>,
    gate_ready: bool,
    gate_opening_elapsed: f32,
    gate_ready_loop_elapsed: f32,
    wait_precedes_timeout: bool,
}

#[derive(Deserialize)]
struct UnityInitialSwipeCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    kind: String,
    command_poll: bees_sim::timer::ScaledTimer,
    target_original_queue: Vec<i64>,
    target_pending_queue: Vec<i64>,
    retained_targets: Vec<UnityRetainedCommandTarget>,
    destination_x: f32,
    destination_y: f32,
    reached_enemy: bool,
}

#[derive(Deserialize)]
struct UnityInitialInAndOutCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: bees_sim::timer::ScaledTimer,
    target_original_queue: Vec<i64>,
    target_pending_queue: Vec<i64>,
    retained_targets: Vec<UnityRetainedCommandTarget>,
    return_x: f32,
    return_y: f32,
    reached_enemy: bool,
}

#[derive(Deserialize)]
struct UnityInitialRetreatCommand {
    command_id: i64,
    enemy_squad_item_id: i64,
    command_poll: Option<bees_sim::timer::ScaledTimer>,
    delay_finalize: Option<bees_sim::timer::ScaledTimer>,
    already_safe: bool,
}

#[derive(Deserialize)]
struct UnityBombingStrikerState {
    ship_id: i64,
    completed: bool,
    returned: bool,
}

#[derive(Deserialize)]
struct UnityRetainedCommandTarget {
    ship_id: i64,
    target_ship_id: i64,
}

#[derive(Deserialize)]
struct UnityScriptedCommand {
    kind: String,
    #[serde(default)]
    destination: UnityVec2,
    #[serde(default)]
    range: f32,
    #[serde(default)]
    target_squad_item_id: i64,
    #[serde(default)]
    target_entity_id: i64,
    #[serde(default)]
    target_entity_ids: Vec<i64>,
}

#[derive(Deserialize)]
struct UnityObstacle {
    kind: String,
    entity_id: i64,
    prefab_name: String,
    #[serde(default)]
    visual_prefab_guid: Option<String>,
    prefab_number: u8,
    speed: i32,
    health: i32,
    effective_max_health: i32,
    is_shard: bool,
    position: UnityVec2,
    rotation_degrees: f32,
    velocity: UnityVec2,
    angular_velocity_degrees: f32,
    collider_vertices: Vec<UnityVec2>,
    #[serde(default)]
    collider_paths: Vec<UnityColliderPath>,
    #[serde(default)]
    collider_kind: Option<String>,
    #[serde(default)]
    circle_offset: UnityVec2,
    #[serde(default)]
    circle_radius: f32,
    #[serde(default)]
    visual_vertices: Vec<UnityVec2>,
    #[serde(default)]
    visual_color: Option<UnityVec4>,
    layer: u8,
    #[serde(default)]
    kills_ships_on_contact: bool,
    #[serde(default)]
    is_map_border: Option<bool>,
    #[serde(default)]
    has_entered_map: bool,
    #[serde(default)]
    has_touched_map_border: bool,
    #[serde(default)]
    shard_family_id: i64,
    #[serde(default)]
    is_delay_killed: bool,
    #[serde(default)]
    delay_kill_timer_elapsed: f32,
    #[serde(default)]
    has_pending_collision_plume: bool,
    #[serde(default)]
    collision_plume_timer_length: f32,
    #[serde(default)]
    collision_plume_timer_elapsed: f32,
    #[serde(default)]
    collision_plume_partner_id: i64,
    #[serde(default)]
    collision_plume_retired_partner_position: UnityVec2,
}

fn source_obstacle_visual(
    obstacle: &UnityObstacle,
) -> Result<Option<bees_sim::physics::NativeObstacleVisual>, NativeSnapshotError> {
    source_quad_visual(obstacle.entity_id, &obstacle.visual_vertices, obstacle.visual_color)
}

fn source_quad_visual(
    entity_id: i64,
    vertices: &[UnityVec2],
    color: Option<UnityVec4>,
) -> Result<Option<bees_sim::physics::NativeObstacleVisual>, NativeSnapshotError> {
    if vertices.is_empty() {
        return Ok(None);
    }
    if vertices.len() != 4 {
        return Err(NativeSnapshotError::InvalidObstacle(entity_id));
    }
    let color = color.ok_or(NativeSnapshotError::InvalidObstacle(entity_id))?;
    let visual = bees_sim::physics::NativeObstacleVisual::new(
        vertices.iter().map(|point| point.into_vec()).collect(),
        [color.x, color.y, color.z, color.w],
    ).ok_or(NativeSnapshotError::InvalidObstacle(entity_id))?;
    Ok(Some(visual))
}

#[derive(Deserialize)]
struct UnityAsteroidPiece {
    entity_id: i64,
    prefab_number: u8,
    speed: i32,
    half_seconds: u8,
    timer_elapsed: f32,
    timer_start_immediate: bool,
    position: UnityVec2,
    rotation_degrees: f32,
    velocity: UnityVec2,
    angular_velocity_degrees: f32,
}

#[derive(Deserialize)]
struct UnityColliderPath { vertices: Vec<UnityVec2> }

/// A physically present MapObject with authentic Unity collider geometry.
#[derive(Deserialize)]
struct UnityMapObject {
    entity_id: i64,
    kind: String,
    layer: u8,
    health: i32,
    max_health: i32,
    position: UnityVec2,
    rotation_degrees: f32,
    linear_velocity: UnityVec2,
    angular_velocity_degrees: f32,
    collider_kind: String,
    collider_vertices: Vec<UnityVec2>,
    #[serde(default)]
    visual_vertices: Vec<UnityVec2>,
    #[serde(default)]
    visual_color: Option<UnityVec4>,
    #[serde(default)]
    collider_paths: Vec<UnityColliderPath>,
    circle_offset: UnityVec2,
    circle_radius: f32,
    explosion_power: i32,
    linked_obstacle_id: i64,
    #[serde(default = "no_fire_tank_sprite_variant")]
    fire_tank_sprite_variant: i16,
    #[serde(default)]
    fire_tank_smoke_captured: bool,
    #[serde(default)]
    fire_tank_has_smoke: bool,
    #[serde(default)]
    fire_tank_smoke_frames_per_second: f32,
    #[serde(default)]
    fire_tank_smoke_positions: Vec<UnityVec2>,
    #[serde(default)]
    fire_tank_debris_captured: bool,
    #[serde(default)]
    fire_tank_debris_count: i32,
    #[serde(default)]
    fire_tank_debris_min_speed: f32,
    #[serde(default)]
    fire_tank_debris_max_speed: f32,
    #[serde(default)]
    fire_tank_debris_max_spin: f32,
    #[serde(default)]
    fire_tank_debris_lifetime: f32,
    #[serde(default)]
    fire_tank_debris_damping: f32,
    #[serde(default)]
    fire_tank_debris_min_scale: f32,
    #[serde(default)]
    fire_tank_debris_max_scale: f32,
}

fn no_fire_tank_sprite_variant() -> i16 { -1 }

#[derive(Debug)]
pub enum NativeSnapshotError {
    ShipCatalog(AssetError),
    Read { path: PathBuf, error: io::Error },
    Malformed(serde_json::Error),
    UnsupportedSchema(u32),
    InvalidSourcePoolFrontier,
    InvalidCarrierDeckConfiguration,
    InvalidLevelBounds,
    InvalidCameraZoom,
    MissingWeaponRankingClock,
    MissingTargetingSource,
    MissingHiveMindSource,
    InvalidCommandSettings,
    InvalidShip(i64),
    MismatchedShipTsv(i64),
    Combat(CombatError),
    UnsupportedObstacle(i64),
    InvalidObstacle(i64),
    /// Invalid native-authored map modification, rejected before scene mutation.
    InvalidNativeLayout(&'static str),
    CampaignTerrainOverlap { ship_id: i64, obstacle_id: i64 },
    InvalidMapObject(i64),
    InvalidProjectile(i64),
    DuplicateEntity(i64),
    InvalidSquad(i64),
    DuplicateSquad(i64),
    DuplicateSquadShip(i64),
    InvalidSavedSquadRoster,
    DuplicateTurretSlot { ship_id: i64, slot: usize },
    InvalidTurret { ship_id: i64, slot: usize },
    UnknownPolicyShip(i64),
    AlreadyBound(i64),
    InvalidPolicySource(i64),
    InvalidEpisodeSource,
    InvalidGroupSource,
    InvalidHiveMindDiscovery,
    InvalidScriptedQueue,
    InvalidNavigationSource,
    Navigation(NavigationError),
    Episode(NativeEpisodeRewardError),
    MissingModelSlot(u8),
    Fleet(NativeFleetInventoryError),
}

/// Native-authored game Level geometry. Source snapshots supply verified
/// prefabs and gameplay capabilities, while operators can change static
/// obstacle layouts and translate complete source squads without re-exporting
/// from Unity. Policy/group reward scenes are excluded until their immutable
/// discovery denominators can be authored independently.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLevelLayout {
    /// Replacement playable bounds, in the captured Level's local map frame.
    /// Existing map-border colliders must be removed in the same edit so
    /// they cannot remain at the old edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map_bounds: Option<Aabb>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_static_ids: Vec<i64>,
    /// Replace captured mining bodies with Stage-prefab spawns using source
    /// Level setup counts and script-authored final coordinates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_mining_asteroid_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mining_asteroid_spawn_count_range: Option<[u8; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mining_asteroid_positions: Option<Vec<[f32; 2]>>,
    /// Retire source MapBorder colliders when a layout installs a resized
    /// border set. These are not discoverable static obstacles and must be
    /// selected by their verified prefab kind, never by ID alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_map_border_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_static_boxes: Vec<NativePlacedStaticBox>,
    /// Live source MapBorder colliders. These confine/kill or stop ships and
    /// asteroids, but are NOT discoverable static obstacles or mining TSV.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_map_borders: Vec<NativePlacedStaticBox>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_static_polygons: Vec<NativePlacedStaticPolygon>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_static_circles: Vec<NativePlacedStaticCircle>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_map_object_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_fire_tanks: Vec<NativePlacedFireTank>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub translate_squads: Vec<NativeSquadTranslation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clone_squads: Vec<NativeSquadClone>,
    /// Setup-time source squad composition. Merged physical ships share
    /// one real command owner for game input, scripted AI and simulation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merge_squads: Vec<NativeSquadMerge>,
    /// Source keyboard shortcuts for authoritative user-owned squads
    /// after the full native physical roster has been grouped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub number_squads: Vec<NativeSquadShortcut>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_squads: Vec<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePlacedStaticBox {
    pub entity_id: i64,
    pub prefab_name: String,
    pub position: [f32; 2],
    pub rotation_degrees: f32,
    /// Optional exact root-local primary collider corners. A map creator
    /// may resize/reshape the source prefab; physics and rendering use the
    /// same validated geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_corners: Option<[[f32; 2]; 4]>,
    /// Additional collider-local scaling of the verified source prefab.
    /// Unity's StaticObstacle pool changes transform.localScale for
    /// random and authored obstacle sizes. Scale is applied once at
    /// scene construction, not in a duplicate physics path. Use
    /// local_corners instead for a rotated or edited child collider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_scale: Option<[f32; 2]>,
    #[serde(default)]
    pub kills_ships_on_contact: bool,
    /// Serialized source health for discovery, independent of static physics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored_health: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePlacedStaticCircle {
    pub entity_id: i64,
    pub position: [f32; 2],
    pub rotation_degrees: f32,
    pub layer: u8,
    #[serde(default)]
    pub local_offset: [f32; 2],
    pub radius: f32,
    #[serde(default)]
    pub kills_ships_on_contact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored_health: Option<i32>,
}

impl NativePlacedStaticCircle {
    fn pose(&self) -> Pose {
        Pose { position: Vec2::new(self.position[0], self.position[1]),
            rotation_degrees: self.rotation_degrees }
    }
    fn shape(&self) -> ShipShape {
        ShipShape::Circle { offset: Vec2::new(self.local_offset[0], self.local_offset[1]),
            radius: self.radius }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePlacedFireTank {
    pub entity_id: i64,
    pub position: [f32; 2],
    pub rotation_degrees: f32,
    pub layer: u8,
    pub local_vertices: Vec<[f32; 2]>,
    pub max_health: i32,
    pub explosion_power: i32,
    pub linked_obstacle_id: i64,
}

impl NativePlacedFireTank {
    fn prepare(&self) -> Result<NativeAuthoredEntity, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        let pose = Pose {
            position: Vec2::new(self.position[0], self.position[1]),
            rotation_degrees: self.rotation_degrees,
        };
        if !pose.position.is_finite() || !pose.rotation_degrees.is_finite() ||
            self.layer >= 32 || !(3..=8192).contains(&self.local_vertices.len())
        {
            return Err(invalid("invalid authored Fire Tank geometry"));
        }
        let vertices = self.local_vertices.iter().map(|&[x, y]| Vec2::new(x, y))
            .collect::<Vec<_>>();
        if vertices.iter().any(|point| !point.is_finite()) {
            return Err(invalid("invalid authored Fire Tank outline"));
        }
        let body = ObstacleBody::new(self.entity_id, pose, self.layer,
            ShipShape::Polygon(vertices.into()), Vec2::ZERO, 0.0)
            .map_err(|_| invalid("invalid authored Fire Tank collider"))?;
        let object = CombatMapObject::new_fire_tank(self.entity_id, self.max_health,
            self.explosion_power, Some(self.linked_obstacle_id))
            .map_err(|_| invalid("invalid authored Fire Tank health, power or target"))?;
        Ok(NativeAuthoredEntity::MapObject { object, body })
    }
}

impl NativePlacedStaticBox {
    /// Resolve source prefab scaling to one authoritative live collider.
    /// Both layout validation and installation use this exact method,
    /// including the same original prefab BoxCollider2D offset.
    fn resolved_corners(
        &self, asset: &BoxObstacleAsset,
    ) -> Result<Option<[Vec2; 4]>, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        match (self.local_corners, self.local_scale) {
            (Some(_), Some(_)) =>
                Err(invalid("box placement cannot specify both local corners and scale")),
            (Some(corners), None) => {
                let points = corners.map(|p| Vec2::new(p[0], p[1]));
                live_box_shape(points)
                    .map_err(|_| invalid("authored box corners are invalid"))?;
                Ok(Some(points))
            }
            (None, Some([sx, sy])) => {
                if !sx.is_finite() || !sy.is_finite() ||
                    sx.abs() < 1.0e-4 || sy.abs() < 1.0e-4 ||
                    sx.abs() > 4096.0 || sy.abs() > 4096.0 {
                    return Err(invalid("authored box scale must be finite and nonzero"));
                }
                let ShipShape::Box { offset, half_extents } = &asset.shape
                    else { return Err(invalid("authored static prefab is not a box")) };
                let low = Vec2::new(
                    (offset.x - half_extents.x) * sx,
                    (offset.y - half_extents.y) * sy,
                );
                let high = Vec2::new(
                    (offset.x + half_extents.x) * sx,
                    (offset.y + half_extents.y) * sy,
                );
                let points = [
                    Vec2::new(low.x, low.y), Vec2::new(high.x, low.y),
                    Vec2::new(high.x, high.y), Vec2::new(low.x, high.y),
                ];
                live_box_shape(points)
                    .map_err(|_| invalid("scaled prefab box has invalid physical corners"))?;
                Ok(Some(points))
            }
            (None, None) => Ok(None),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePlacedStaticPolygon {
    pub entity_id: i64,
    /// Optional exact prefab identity from the embedded source polygon catalog.
    /// Omission preserves the original standalone Polygon Obstacle default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefab_name: Option<String>,
    pub position: [f32; 2],
    pub rotation_degrees: f32,
    /// Omit to use the verified immutable source Polygon Obstacle outline;
    /// set explicitly for a resized/edited exact collider-local path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_vertices: Option<Vec<[f32; 2]>>,
    /// Source prefab-scale multiplier for the existing concave collider
    /// vertices. An explicitly edited local_vertices path takes precedence
    /// only when scaling is absent; specifying both is invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_scale: Option<[f32; 2]>,
    /// The original StaticObstacle flag is inherited by the same concave
    /// polygon physics implementation used by playable and policy Levels.
    #[serde(default)]
    pub kills_ships_on_contact: bool,
    /// Serialized source health for discovery, independent of static physics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored_health: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_terrain_visual: Option<u8>,
}

impl NativePlacedStaticPolygon {
    fn resolved_paths(
        &self, catalog: &bees_sim::polygon_obstacle_assets::PolygonObstacleCatalog,
    ) -> Result<Option<Vec<Vec<Vec2>>>, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        match (&self.local_vertices, self.local_scale) {
            (Some(_), Some(_)) =>
                Err(invalid("polygon placement cannot supply both edited vertices and scale")),
            (Some(vertices), None) => {
                if !(3..=8192).contains(&vertices.len()) {
                    return Err(invalid("authored polygon requires 3..8192 vertices"));
                }
                let path = vertices.iter().map(|v| Vec2::new(v[0], v[1]))
                    .collect::<Vec<_>>();
                if path.iter().any(|v| !v.is_finite()) {
                    return Err(invalid("authored polygon vertices must be finite"));
                }
                Ok(Some(vec![path]))
            }
            (None, Some(scale)) => catalog.scaled_local_paths_for(self.prefab_name.as_deref(), scale)
                .map(Some)
                .map_err(|_| invalid("scaled source polygon collider is invalid")),
            (None, None) => match self.prefab_name.as_deref() {
                Some(_) => catalog.scaled_local_paths_for(
                    self.prefab_name.as_deref(), [1.0, 1.0],
                ).map(Some).map_err(|_| invalid("source polygon prefab is invalid")),
                None => Ok(None),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSquadTranslation {
    pub squad_item_id: i64,
    pub by: [f32; 2],
}

/// Add a genuinely new native game squad from a verified source squad's
/// exact hulls, weapons, sight, fleet metadata and formation. The Level
/// allocates independent gameplay identities and may move the new squad
/// without altering the original template.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSquadClone {
    pub source_squad_item_id: i64,
    pub new_squad_item_id: i64,
    /// One new world entity ID for each source member, in original order.
    pub ship_ids: Vec<i64>,
    pub by: [f32; 2],
    /// A real, newly authored combat fleet unit (as opposed to a temporary
    /// clone/minion) contributes its own FleetShip value for damage, career
    /// and MA-POCA reward attribution. Never inherit a source SavedSquad.
    /// Legacy layout clones retain their original zero-fleet-value behavior.
    #[serde(default)]
    pub count_as_fleet_value: bool,
    /// Explicitly select the original or cloned Carrier for a cloned
    /// Drone/Striker when automatic source-parent remapping is ambiguous.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carrier_links: Vec<NativeCloneCarrierLink>,
}

/// A cloned child ship ID and its selected original or cloned Carrier ID.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCloneCarrierLink {
    pub child_ship_id: i64,
    pub carrier_ship_id: i64,
}

/// Merge genuine non-special, non-policy game squad members into one
/// existing command owner after source squad cloning. Physical ships,
/// FleetShip identities and weapon configurations remain unchanged.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSquadMerge {
    pub primary_squad_item_id: i64,
    pub merged_squad_item_ids: Vec<i64>,
}

/// Initial squad keyboard ownership, matching Unity's Side-specific
/// original squad count and 1..9,0 hotkeys. This is UI input metadata:
/// only a real player-owned native game squad may claim a shortcut.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSquadShortcut {
    pub squad_item_id: i64,
    pub side: i32,
    pub number: u32,
    pub original_squad_count: u32,
}

/// Source MapData.Location is cosmetic soundtrack metadata. It never
/// affects simulation time, physics, replay identity or learning policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeMusicLocation {
    Pluto, Neptune, Uranus, Titania,
}

/// Authored Stage camera settings in the Level coordinate frame.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCameraMotion {
    pub scroll_step: i32,
    pub zoom_step: i32,
    pub initial_half_height: Option<i32>,
    pub initial_center: Option<[f32; 2]>,
    pub mouse_edge_distance: Option<[f32; 2]>,
    #[serde(default)]
    pub unlocked: bool,
}

/// Authored Unity Map.SpriteRenderer identity, independent of soundtrack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NativeMapBackdrop {
    Pluto, Neptune, Titania, Uranus,
}

impl NativeMapBackdrop {
    /// The matching MapData.Location used by original FreePlay.
    pub fn freeplay_music(self) -> NativeMusicLocation {
        match self {
            Self::Pluto => NativeMusicLocation::Pluto,
            Self::Neptune => NativeMusicLocation::Neptune,
            Self::Titania => NativeMusicLocation::Titania,
            Self::Uranus => NativeMusicLocation::Uranus,
        }
    }
}

/// Validated source ship that can be installed later into a persistent
/// FleetShip but is not a physical body, squad member or training agent.
#[derive(Clone)]
struct NativeFleetTemplate {
    ship: NativeAuthoredShip,
    perception: AuthoredShipPerception,
    vision: NativeSourceVision,
    formation: NativeSourceFormation,
}

/// An authored native mission's gameplay contracts, not another Level
/// implementation. Every objective is armed in the canonical terminal,
/// every squad order uses the canonical command director, and all arrivals
/// pass through the existing reinforcement scheduler. Legacy Unity source
/// snapshots do not carry this section and remain externally configured.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSceneMission {
    #[serde(default)]
    pub extraction: Option<bees_sim::combat_world::ExtractionZone>,
    #[serde(default)]
    pub survival: Option<bees_sim::episode_terminal::SurvivalObjective>,
    #[serde(default)]
    pub demolition: Option<bees_sim::episode_terminal::DemolitionObjective>,
    #[serde(default)]
    pub escort: Option<bees_sim::episode_terminal::EscortObjective>,
    #[serde(default)]
    pub target_ship: Option<bees_sim::episode_terminal::TargetShipObjective>,
    #[serde(default)]
    pub campaign_dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    #[serde(default)]
    pub reinforcements: Vec<crate::reinforcements::NativeReinforcementPlan>,
    #[serde(default)]
    pub scripted_queues: Vec<crate::policy_only_metadata::NativeScriptedQueuePlan>,
}

/// A source-authored INITIAL physical scene, ready to compose with actual
/// squad identities, full RL metadata, episode configuration and model slots.
/// Records are owned, but shared immutable prefab geometry stays in the
/// existing NativeSceneAssets Arc catalogs. Parsed sources are cloneable:
/// cloned episode state is independently owned, while immutable collider
/// catalogs stay Arc-shared by the existing physics/gameplay implementation.
#[derive(Clone)]
pub struct NativePhysicalScene {
    pub targeting_context: Option<bees_gameplay::squad_targeting::NativeTargetingContext>,
    source_level_options_id: Option<i32>,
    /// Unity's next unused Stage identity, including retired pooled objects.
    pub source_pool_item_count: Option<i64>,
    /// Exact source Configuration values used by LevelConstructor when it
    /// creates Carrier deck squads. Older captures omit this contract.
    pub carrier_deck_configuration: Option<crate::scene_builder::NativeCarrierDeckConfiguration>,
    bee_side: i32,
    pub human_side: i32,
    pub source_frame_count: Option<i32>,
    pub schema_version: u32,
    pub level_name: String,
    /// Source Stage identity for validating the loaded prefab palette.
    pub stage_name: String,
    /// Source Stage.ActivateAudio; missing on historical snapshots means enabled.
    pub activate_audio: bool,
    pub music_location: Option<NativeMusicLocation>,
    pub map_background: Option<NativeMapBackdrop>,
    pub bounds: Aabb,
    /// Exact Stage-owned home coordinates indexed by source Side-1.
    pub starting_positions: Option<[Vec2; 2]>,
    pub fixed_dt_seconds: f32,
    /// Authored Stage presentation speed: fixed simulation time per tick
    /// stays unchanged, but the window can schedule more ticks per second.
    pub time_scale: f32,
    pub shots_harmless: bool,
    /// Explicit physical border hazard, not inferred from map geometry.
    /// Historical Unity exports lack this option and retain nonlethal walls.
    pub lethal_map_borders: bool,
    pub constrain_map_borders: bool,
    pub activate_collision_asteroids: bool,
    /// Optional only for legacy schema26 exports predating request bans.
    pub activate_mining: Option<bool>,
    /// Source Level.ActivateFogOfWar. Optional for historical exports.
    pub activate_fog_of_war: Option<bool>,
    /// Optional authored Map.MinZoom/MaxZoom orthographic half-heights.
    /// This is a graphical camera setting only and does not change the
    /// authoritative simulation broadphase or training observations.
    pub camera_zoom: Option<(f32, f32)>,
    pub camera_motion: Option<NativeCameraMotion>,
    /// Source Stage.UseMouseScrolling || UserProgressData.UseMouseScrolling.
    /// None is a legacy snapshot lacking the source user preference.
    pub camera_edge_scrolling: Option<bool>,
    /// Source Stage.ActivateHiveMind, required for autonomous native
    /// command requests. Legacy imports remain runnable but cannot
    /// silently assume gameplay AI eligibility.
    pub activate_hivemind: Option<bool>,
    pub hivemind_initial_command_delay_seconds: Option<i32>,
    pub has_obstacles: bool,
    pub command_settings: bees_gameplay::commands::HiveMindCommandSettings,
    pub entities: Vec<NativeAuthoredEntity>,
    /// Persistent source SavedSquads, including squads that have not been
    /// materialized into this Level's live Stage yet.
    pub saved_squad_roster: Vec<NativeSavedSquadRoster>,
    initial_discovery: Vec<crate::scene_builder::NativeAuthoredDiscovery>,
    pub initial_projectiles: Vec<NativeAuthoredProjectile>,
    pub initial_projectile_roots: Vec<NativeAuthoredProjectileRoot>,
    // Present only when a native-game scene explicitly owns its mission
    // behavior. Legacy snapshots have no implicit/guessed mission scripts.
    native_mission: Option<NativeSceneMission>,
    /// None means an imported Unity snapshot already contains its real
    /// initial asteroids. A standalone native scene may instead request
    /// source-palette randomized physical asteroids at World creation.
    native_initial_full_asteroids: Option<usize>,
    randomize_mining_asteroids: bool,
    #[serde(default)]
    mining_asteroid_spawn_count_range: Option<[u8; 2]>,
    #[serde(default)]
    mining_asteroid_positions: Option<Vec<[f32; 2]>>,
    randomize_static_obstacles: bool,
    // Native authored reserve classes: complete physical source prototypes,
    // deliberately excluded from the gameplay and training World.
    fleet_templates: Vec<NativeFleetTemplate>,
    // Inert source Carrier child formations, never live Stage squads.
    fleet_template_squads: Vec<NativeSourceSquad>,
    source_episode: Option<NativeSourceEpisode>,
    /// Explicit native gameplay with an authenticated model-controlled
    /// opponent and a mutable player career, not an RL training episode.
    campaign_policy_opponent_side: Option<i32>,
    policy_game_timeout_seconds: Option<f32>,
    /// Real participating Unity Agent instances and the active episode
    /// number. Schema 15 may legitimately have no group identities.
    pub source_policy_group: Option<NativeSourcePolicyGroup>,
    source_navigation: NativeSourceNavigation,
    pub fleet: NativeFleetInventory,
    /// Exact source ship, weapon and private communication metadata.
    pub authored_ship_perceptions: HashMap<i64, AuthoredShipPerception>,
    /// A physical Unity controller was active when captured. The caller
    /// must supply corresponding real NativeAuthoredPolicy for these IDs;
    /// this snapshot never fabricates a policy frame or decision period.
    pub active_policy_ship_ids: Vec<i64>,
    /// Source GameState.Squads order and exact members; no duplicate
    /// persistent fleet or second mutable native squad registry.
    pub source_squads: Vec<NativeSourceSquad>,
    /// Real active Unity agent/frame bindings only, never a random
    /// fabricated policy identity. Loaded model slots remain selected by
    /// the host's checkpoint schedule.
    pub source_policy_bindings: HashMap<i64, NativeSourcePolicyBinding>,
    source_policy_inputs: HashMap<i64, NativeSourcePolicyInputs>,
    source_vision: HashMap<i64, NativeSourceVision>,
    /// Original static collider health for source discovery TSV. Geometry
    /// and projectile collision remain owned by the canonical combat body.
    source_static_discovery_values: HashMap<i64, i32>,
    source_formation: HashMap<i64, NativeSourceFormation>,
    campaign_casualty_refill_slots: HashMap<(i64, i64), NativeCampaignCasualtyRefill>,
}

#[derive(Clone, Copy)]
struct NativeCampaignCasualtyRefill {
    casualty: i64,
    offset: Option<[f32; 2]>,
    reposition_existing: bool,
    replacement_entity: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
struct NativeSourceEpisode {
    bee_side: i32,
    human_side: i32,
    bee_starting_tsv: i32,
    human_starting_tsv: i32,
    timeout_seconds: f32,
    discovery_baselines: [[i32; 4]; 2],
}

#[derive(Clone, Copy, Debug)]
struct NativeSourceNavigation {
    map_width: f32,
    map_height: f32,
    frame: NavigationMapFrame,
}

/// All values not represented in Unity's physical snapshot remain required
/// authenticated/authoritative inputs. The caller binds real controller
/// frames to imported ships before composing the policy Level, and provides
/// the complete v26 observation/NavigationRuntime environment here.
pub struct NativePolicyOnlyLevelSetup<A> {
    pub world_id: WorldId,
    pub level_id: i64,
    pub seed: u64,
    pub environment_seed: i32,
    pub broadphase_cell_size: f32,
    pub decision_period: NonZeroU32,
    pub decision_period_by_model_slot: BTreeMap<u32, NonZeroU32>,
    pub initial_full_asteroids: usize,
    pub episode: NativeEpisodeRewardCoordinator,
    pub groups: Option<NativeAuthoredGroups>,
    pub navigation: NavigationRuntime,
    pub ship_catalog: Arc<ShipAssetCatalog>,
    pub policy_agents: Vec<AuthoredPolicyAgent>,
    pub sides: Vec<AuthoredPolicySide>,
    pub allocate_minion: A,
}

/// Source-import launch settings: only genuine host-owned decisions stay
/// external. Policy frames/capabilities, navigation, and episode starting
/// reward baselines are taken from the verified Unity snapshot itself.
pub struct NativeExportedPolicyLevelSetup<A> {
    pub world_id: WorldId,
    pub level_id: i64,
    pub seed: u64,
    /// Unity-compatible per-Level environment stream seed, derived from the
    /// run seed, arena index and EnvironmentStreamSalt.
    pub environment_seed: i32,
    /// The run-owned Stage allocator also assigns transient native combat
    /// entities, preventing overlap with source and newly created squads.
    pub entity_id_allocator: Arc<std::sync::atomic::AtomicI64>,
    pub broadphase_cell_size: f32,
    pub decision_period: NonZeroU32,
    pub decision_period_by_model_slot: BTreeMap<u32, NonZeroU32>,
    pub initial_full_asteroids: usize,
    pub collision_asteroid_timer:
        Option<bees_gameplay::level_rules::NativeCollisionAsteroidTimerSpec>,
    pub groups: Option<NativeAuthoredGroups>,
    pub ship_catalog: Arc<ShipAssetCatalog>,
    /// Existing model slots selected by the learner/opponent scheduler,
    /// keyed by the Unity policy team (0 or 1), never inferred from side.
    pub model_slots: HashMap<u8, u32>,
    pub extraction: Option<bees_sim::combat_world::ExtractionZone>,
    pub survival: Option<bees_sim::episode_terminal::SurvivalObjective>,
    pub demolition: Option<bees_sim::episode_terminal::DemolitionObjective>,
    pub escort: Option<bees_sim::episode_terminal::EscortObjective>,
    pub target_ship: Option<bees_sim::episode_terminal::TargetShipObjective>,
    /// Optional game-only timeout supplied by the same native Level author.
    /// Never changes an imported Unity MA-POCA episode's learned horizon.
    pub game_timeout_seconds: Option<f32>,
    pub campaign_dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    /// Immutable source campaign Codex class knowledge from the frozen
    /// career receipt; never a policy/training reward or client guess.
    pub campaign_codex: Option<(i32, [bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])>,
    pub reinforcements: Vec<crate::reinforcements::NativeReinforcementPlan>,
    pub scripted_queues: Vec<crate::policy_only_metadata::NativeScriptedQueuePlan>,
    // Team-owned exploration starts fresh for the newly constructed
    // episode, and then follows the actual fixed-step ship movement.
    pub allocate_minion: A,
}

#[derive(Debug)]
pub enum NativePolicyOnlyLevelError {
    InvalidReinforcements(&'static str),
    InvalidScriptedCommands(&'static str),
    InvalidCampaignPlacement(&'static str),
    Snapshot(NativeSnapshotError),
    Metadata(PolicyOnlyMetadataError),
    InvalidControllerBinding(i64),
    InvalidSurvivalObjective,
    InvalidDemolitionObjective,
    InvalidEscortObjective,
    InvalidCampaignDialogue,
}

#[derive(Clone, Copy, Debug)]
pub struct NativeSourcePolicyBinding {
    pub team_id: u8,
    pub frame: PolicyFrame,
    pub movement_disabled: bool,
    pub cease_fire: bool,
}

/// The real Unity policy controller's static source fields. Dynamic
/// cooldowns, observed turret aiming and ship motion are instead read from
/// the same canonical CombatWorld during gameplay steps.
#[derive(Clone, Copy, Debug)]
struct NativeSourcePolicyInputs {
    controller: ControlledShipPerception,
    capability: CapabilitySource,
    parent_carrier_id: Option<i64>,
    own_weapons: [Option<SelfWeapon>; 5],
}

/// A purchased or earned native hull is a persistent FleetShip, not an
/// imported prefab instance. The scene adapter resolves its authored
/// ship type through the same physical CombatWorld and source metadata
/// as every other ship. Ownership comes only from a verified immutable
/// purchase receipt or a completed, one-time campaign victory result.
/// The stored price is the canonical hull MaxTSV, not necessarily money
/// spent: mission victory grants issue the same hull without a debit.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCreatedSquad {
    pub saved_squad_id: i64,
    /// A migrated Unity squad uses zero. Keep its authored instance when
    /// present, and use the current mission's input template when absent.
    pub template_saved_squad_id: i64,
    pub side: i32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePurchasedShip {
    pub fleet_ship_id: i64,
    pub saved_squad_id: i64,
    pub ship_type: u8,
    pub price_tsv: u64,
}

/// Source authored coloring, no custom coloring, or a particular player
/// chosen RGB. None on older receipts means no change; Some(Inherit) is
/// an explicit return to the mission source's original SavedSquad color.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "mode", content = "rgb", rename_all = "snake_case")]
pub enum NativeSquadColorSetting {
    Inherit,
    Clear,
    Custom([u8; 3]),
}

/// Stable FleetShip placement in a saved squad, not the transient source
/// Stage/CombatWorld ship entity ID. Values are signed displacements from
/// that ship's real source or player-selected preset formation slot.

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSavedShipPlacement {
    pub fleet_ship_id: i64,
    /// Original SquadShip workspace units, including fractional positions.
    /// Historical integer JSON coordinates deserialize as floats.
    pub offset: [f32; 2],
    /// Unity's SavedSquad slot is relative to the squad center. Older
    /// native edits store a displacement from the selected source slot.
    #[serde(default, skip_serializing_if = "is_false")]
    pub absolute_slot: bool,
}

fn is_false(value: &bool) -> bool { !*value }

/// Saved player squad preferences between native campaign missions.
/// The server shooting ID is distinct from HiveMind command IDs.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSavedSquadTactics {
    pub side: i32,
    pub saved_squad_id: i64,
    pub shooting_strategy_id: u8,
    /// A Unity SavedSquad does not persist its current Chase setting.
    /// None keeps the current mission's authored command behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub should_chase: Option<bool>,
    pub cease_fire: bool,
    /// None in older campaign receipts preserves the authored starting
    /// speed state. Explicit true/false adopts the saved player preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_speed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_setting: Option<NativeSquadColorSetting>,
    /// Original SquadMaker formation applied only after the saved physical
    /// fleet's purchases, reassignments and losses are resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formation: Option<NativeSavedSquadFormation>,
    /// One optional per-FleetShip layout, applied after source formation
    /// and fleet transfers. None keeps the saved edits; Some([]) clears
    /// them. A physical ship's source FleetShip identity is authoritative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placements: Option<Vec<NativeSavedShipPlacement>>,
}

impl NativeSavedSquadTactics {
    pub fn placements_valid(&self) -> bool {
        let Some(placements) = &self.placements else { return true };
        if placements.len() > 1024 { return false; }
        let mut seen = HashSet::with_capacity(placements.len());
        placements.iter().all(|place| place.fleet_ship_id > 0 &&
            place.offset.iter().all(|&coord|
                coord.is_finite() && (-4096.0..=4096.0).contains(&coord)) &&
            seen.insert(place.fleet_ship_id))
    }
}

/// Runtime source Squad.ItemId is allocated once per Squad.Setup by the
/// Stage-wide monotonic Pool.ItemCount, even for reused pooled wrappers.
#[derive(Clone)]
pub struct NativeSourceSquad {
    /// Stable native SavedSquad.Id, distinct from the transient Stage
    /// squad ItemId. Older Unity exports have no durable saved identity.
    pub saved_squad_id: Option<i64>,
    /// Source SavedSquad load state used to validate authored future waves.
    /// Historical Unity snapshots did not export this value.
    pub saved_squad_is_loaded_into_level: Option<bool>,
    /// User-authored source squad label for native HUD and persistence.
    pub name: Option<String>,
    /// Optional authored SavedSquad.Color. None preserves original art;
    /// neither simulator physics nor policy observation depends on color.
    pub custom_color_rgb: Option<[u8; 3]>,
    pub command_bans: Option<Vec<bees_hivemind::dispatch::LocalCommandKind>>,
    pub is_carrier_squad: Option<bool>,
    /// Exact source shortcut index; generated minion squads are unnumbered.
    pub hotkey_number: Option<u32>,
    /// Unity GameState.OriginalSquadCounts[Side-1], never live count.
    pub original_squad_count: Option<u32>,
    pub is_minion_squad: bool,
    pub hivemind: Option<bees_gameplay::level_host::NativeHiveMindSquadSource>,
    pub item_id: i64,
    /// Source mother Squad.ItemId for a live Beacon minion.
    pub mother_squad_item_id: Option<i64>,
    /// Source Queen and coroutine wave owning an already-live minion squad.
    pub queen_id: Option<i64>,
    pub queen_wave_sequence: Option<u64>,
    pub side: i32,
    pub members: Vec<i64>,
    pub player_permissions: bees_gameplay::player_inputs::NativePlayerPermissions,
    /// Explicit source Squad.ShouldChase. Old schemas did not export it,
    /// so their behavior stays disabled rather than being fabricated.
    pub should_chase: bool,
    pub is_matching_speed: bool,
    /// Unity Squad.CurrentSpeed is meaningful only while IsMatchingSpeed.
    /// Preserve the exact active setting rather than deriving it from
    /// the fastest surviving ship or the collision asset.
    pub matching_speed: Option<f32>,
    /// Source Squad.CeaseFire. None on older exports, which recorded
    /// per-ship cease-fire but not the squad action-box state.
    pub cease_fire: Option<bool>,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub initial_move_command: Option<crate::scene_builder::NativeAuthoredMoveCommand>,
    pub initial_aggressive_command: Option<NativeSourceAggressiveCommand>,
    pub initial_circle_command: Option<NativeSourceCircleCommand>,
    pub initial_friendly_command: Option<NativeSourceFriendlyCommand>,
    pub initial_charge_command: Option<NativeSourceChargeCommand>,
    pub initial_bombing_command: Option<NativeSourceBombingCommand>,
    pub initial_mining_command: Option<NativeSourceMiningCommand>,
    pub initial_patrol_command: Option<NativeSourcePatrolCommand>,
    pub initial_hold_command: Option<NativeSourceHoldCommand>,
    pub initial_scouting_command: Option<NativeSourceScoutingCommand>,
    pub initial_heal_command: Option<NativeSourceHealCommand>,
    pub initial_full_retreat_command: Option<NativeSourceFullRetreatCommand>,
    pub initial_swipe_command: Option<NativeSourceSwipeCommand>,
    pub initial_in_and_out_command: Option<NativeSourceInAndOutCommand>,
    pub initial_retreat_command: Option<NativeSourceRetreatCommand>,
}

#[derive(Clone, Debug)]
pub struct NativeSavedSquadRoster {
    pub saved_squad_id: i64,
    pub side: i32,
    pub order: usize,
    pub battles_fought: u32,
    pub name: Option<String>,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub cease_fire: bool,
    pub should_chase: bool,
    pub custom_color_rgb: Option<[u8; 3]>,
    pub is_loaded_into_level: bool,
    pub ships: Vec<NativeSavedSquadRosterShip>,
}

#[derive(Clone, Copy, Debug)]
pub struct NativeSavedSquadRosterShip {
    pub fleet_ship_id: i64,
    pub ship_type: u8,
    pub is_dead: bool,
    pub health: i32,
    pub max_health: i32,
    pub offset: Vec2,
}

#[derive(Clone)]
pub struct NativeSourceAggressiveCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::ImportedAggressiveState,
}

#[derive(Clone)]
pub struct NativeSourceCircleCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeCircleInitialState,
}

#[derive(Clone)]
pub struct NativeSourceFriendlyCommand {
    pub sequence: u64,
    pub target_squad_item_id: i64,
    pub guard_position: Option<usize>,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: Option<bees_sim::timer::ScaledTimer>,
}

#[derive(Clone)]
pub struct NativeSourceChargeCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Clone)]
pub struct NativeSourceBombingCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub fast_poll: bool,
    pub timer_loops: u64,
    pub strikers: Vec<(i64, bool, bool)>,
}

#[derive(Clone)]
pub struct NativeSourceMiningCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeMiningInitialState,
}

#[derive(Clone)]
pub struct NativeSourcePatrolCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub corners: [Vec2; 4],
}

#[derive(Clone)]
pub struct NativeSourceHoldCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub timeout: bees_sim::timer::ScaledTimer,
}

#[derive(Clone)]
pub struct NativeSourceScoutingCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: Option<bees_sim::timer::ScaledTimer>,
    pub scout_ids: Vec<i64>,
    pub beacon_timer: Option<bees_sim::timer::ScaledTimer>,
    pub after_sighting: Option<bees_sim::timer::ScaledTimer>,
}

#[derive(Clone)]
pub struct NativeSourceHealCommand {
    pub sequence: u64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeHealInitialState,
}

#[derive(Clone)]
pub struct NativeSourceFullRetreatCommand {
    pub sequence: u64,
    pub gate_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub timeout: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeFullRetreatInitialState,
}

#[derive(Clone)]
pub struct NativeSourceSwipeCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub kind: bees_hivemind::dispatch::LocalCommandKind,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeSwipeInitialState,
}

#[derive(Clone)]
pub struct NativeSourceInAndOutCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub command_poll: bees_sim::timer::ScaledTimer,
    pub state: bees_gameplay::commands::NativeInAndOutInitialState,
}

#[derive(Clone)]
pub struct NativeSourceRetreatCommand {
    pub sequence: u64,
    pub enemy_squad_item_id: i64,
    pub shooting: bees_hivemind::protocol::StrategyIdentity,
    pub state: bees_gameplay::commands::NativeRetreatInitialState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NativeSourceGroupParticipant {
    pub agent_id: u64,
    pub ship_id: i64,
    pub side: i32,
    pub team_id: u8,
}

#[derive(Clone, Debug)]
pub struct NativeSourcePolicyGroup {
    pub episode_number: u32,
    pub movement_disabled_by_team: [bool; 2],
    pub participants: Vec<NativeSourceGroupParticipant>,
}

impl NativePhysicalScene {
    /// Read-only source mission for the launch owner's existing game
    /// eligibility, controller and campaign preflight. Runtime ownership
    /// stays inside the physical scene and is consumed only when building
    /// the same authoritative Level.
    pub fn native_mission(&self) -> Option<&NativeSceneMission> {
        self.native_mission.as_ref()
    }

    /// Author the next offline FreePlay commander's roster and perspective.
    /// Hot-seat and LAN authorization are managed by their own callers.
    pub fn set_freeplay_commander(&mut self, side: i32) -> Result<(), NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) || !self.allows_campaign_fleet_edit(side) ||
            !self.source_policy_bindings.is_empty() ||
            !self.gameplay_sides().into_iter().all(|faction|
                self.source_squads.iter().any(|squad| squad.side == faction && !squad.members.is_empty()))
        {
            return Err(invalid("saved faction switching requires two authored fleets and no policy controllers"));
        }
        let controllable = self.freeplay_commandable_hulls();
        if !self.source_squads.iter().any(|squad|
            squad.side == side && squad.members.iter().any(|id| controllable.contains(id)))
        {
            return Err(invalid("the selected faction has no commandable hulls"));
        }
        let original_player = self.targeting_context.is_some_and(|context|
            context.has_player && context.user_side == side);
        let mut owned_ids = HashSet::new();
        let mut numbered = Vec::new();
        for (index, squad) in self.source_squads.iter_mut().enumerate() {
            if squad.members.is_empty() || !matches!(squad.side, 1 | 2) { continue; }
            if original_player && squad.side == side { continue; }
            let owns = squad.side == side && squad.members.iter().any(|id| controllable.contains(id));
            squad.player_permissions.user_controlled = owns;
            squad.player_permissions.can_accept_input = owns;
            squad.hotkey_number = None;
            squad.original_squad_count = None;
            if owns {
                owned_ids.extend(squad.members.iter().copied().filter(|id| controllable.contains(id)));
                if squad.is_carrier_squad != Some(true) { numbered.push(index); }
            }
        }
        let total = u32::try_from(numbered.len())
            .map_err(|_| invalid("saved squad numbering exceeds source range"))?;
        for (number, index) in numbered.into_iter().enumerate() {
            self.source_squads[index].hotkey_number = Some(number as u32 + 1);
            self.source_squads[index].original_squad_count = Some(total);
        }
        for entity in &mut self.entities {
            if let NativeAuthoredEntity::Ship(ship) = entity {
                if !original_player || ship.side != side {
                    ship.motion.user_controlled = owned_ids.contains(&ship.entity_id);
                }
            }
        }
        self.targeting_context = Some(bees_gameplay::squad_targeting::NativeTargetingContext {
            has_player: true, user_side: side,
        });
        Ok(())
    }

    pub fn authored_formation_offset(&self, entity_id: i64) -> Option<Vec2> {
        self.source_formation.get(&entity_id).map(|formation| formation.offset)
    }

    pub fn authored_ship_sight(&self, ship: i64) -> Option<i32> {
        self.source_vision.get(&ship)?.source_sight.filter(|&sight| sight > 0)
    }

    fn freeplay_commandable_hulls(&self) -> HashSet<i64> {
        self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() &&
                !matches!(ship.ship_type,
                    bees_sim::ship_assets::BEACON_TYPE | bees_sim::ship_assets::HUMAN_TARGET_TYPE) =>
                Some(ship.entity_id),
            _ => None,
        }).collect()
    }

    pub fn has_initial_mining_field(&self) -> bool {
        self.randomize_mining_asteroids || self.entities.iter().any(|entity|
            matches!(entity, NativeAuthoredEntity::MiningAsteroid { .. }))
    }

    pub fn freeplay_deployable_squads(&self, side: i32) -> Vec<&NativeSourceSquad> {
        self.freeplay_squad_pool(side, false)
    }

    pub fn freeplay_squad_pool(&self, side: i32, opposing: bool) -> Vec<&NativeSourceSquad> {
        let controllable = opposing.then(|| self.freeplay_commandable_hulls());
        self.source_squads.iter().filter(|squad|
            squad.side == side && squad.is_carrier_squad != Some(true) && !squad.members.is_empty() &&
            match &controllable {
                Some(hulls) => squad.members.iter().any(|id| hulls.contains(id)),
                None => squad.player_permissions.user_controlled,
            }
        ).collect()
    }

    /// Complete a saved level's starting roster before constructing the
    /// World. A Carrier's original free deck follows its physical parent.
    pub fn select_freeplay_squads(&mut self, side: i32, selected: &[i64], opposing: bool)
        -> Result<(HashSet<i64>, HashSet<i64>), NativeSnapshotError>
    {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) || self.source_episode.is_some() ||
            self.source_policy_group.is_some() || !self.source_policy_bindings.is_empty() ||
            self.native_mission.as_ref().is_some_and(|mission|
                mission.campaign_dialogue.is_some() || mission.survival.is_some() ||
                mission.escort.is_some() || mission.target_ship.is_some() ||
                !mission.reinforcements.is_empty() || !mission.scripted_queues.is_empty())
        {
            return Err(invalid("FreePlay deployment requires an editable non-policy fleet"));
        }
        let candidates = self.freeplay_squad_pool(side, opposing);
        let eligible = candidates.iter().map(|squad| squad.item_id).collect::<HashSet<_>>();
        let keep = selected.iter().copied().collect::<HashSet<_>>();
        if keep.len() != selected.len() || !keep.is_subset(&eligible) {
            return Err(invalid("select distinct squads from the original faction fleet"));
        }
        let mut omitted_squads = eligible.difference(&keep).copied().collect::<HashSet<_>>();
        let mut omitted_ships = candidates.iter()
            .filter(|squad| omitted_squads.contains(&squad.item_id))
            .flat_map(|squad| squad.members.iter().copied()).collect::<HashSet<_>>();
        let mut deck = Vec::new();
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue; };
            if Self::authored_carrier_parent(ship).is_some_and(|parent|
                omitted_ships.contains(&parent))
            {
                if ship.side != side {
                    return Err(invalid("a removed Carrier owns a different faction's deck"));
                }
                deck.push(ship.entity_id);
            }
        }
        omitted_ships.extend(deck);
        if self.source_squads.iter().any(|squad|
            keep.contains(&squad.item_id) &&
                squad.members.iter().any(|id| omitted_ships.contains(id)))
        {
            return Err(invalid("a selected squad depends on an omitted Carrier"));
        }
        self.source_squads.retain_mut(|squad| {
            if omitted_squads.contains(&squad.item_id) { return false; }
            let count = squad.members.len();
            squad.members.retain(|id| !omitted_ships.contains(id));
            if count > 0 && squad.members.is_empty() {
                omitted_squads.insert(squad.item_id);
                return false;
            }
            true
        });
        self.entities.retain(|entity| !omitted_ships.contains(&entity.entity_id()));
        for id in &omitted_ships {
            self.authored_ship_perceptions.remove(id);
            self.source_vision.remove(id);
            self.source_formation.remove(id);
            self.source_policy_inputs.remove(id);
            self.fleet.omit_initial_ship(*id);
        }
        Ok((omitted_squads, omitted_ships))
    }

    /// The career owner may replace source briefing parameters only with
    /// its derived fleet/casualty progression before constructing a World.
    /// No live dialogue is mutated, and the following Level builder still
    /// verifies the same source cue and mission constraints.
    pub fn set_native_campaign_dialogue(
        &mut self, dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    ) {
        if let Some(mission) = self.native_mission.as_mut() {
            if mission.campaign_dialogue.is_some() {
                mission.campaign_dialogue = dialogue;
            }
        }
    }

    /// Apply the persisted campaign LevelOptions over values captured from a
    /// particular Unity run. Source setup data is authoritative for these
    /// switches; the captured scene supplies only the actors it instantiated.
    pub fn apply_campaign_setup_options(
        &mut self, fog_of_war: Option<bool>, mining: Option<bool>,
        collision_asteroids: Option<bool>,
    ) -> Result<(), NativeSnapshotError> {
        match (fog_of_war, mining, collision_asteroids) {
            (None, None, None) => Ok(()),
            (Some(fog), Some(mining), Some(asteroids))
                if self.source_level_options_id.is_some_and(|id| (0..12).contains(&id)) =>
            {
                self.activate_fog_of_war = Some(fog);
                self.activate_mining = Some(mining);
                self.activate_collision_asteroids = asteroids;
                Ok(())
            }
            _ => Err(NativeSnapshotError::InvalidNativeLayout),
        }
    }

    /// Independent native arenas share immutable physical templates, but
    /// their live SquadLifetime IDs are allocated from one Stage stream.
    /// A native scene's mission is part of that same source roster: rewrite
    /// only squad references after the launcher allocates replacement
    /// identities, never physical ship IDs, destination positions or cues.
    /// All arrays retain author order and this runs only at episode setup.
    pub fn remap_native_mission_squad_ids(&mut self, changed: &HashMap<i64, i64>) {
        if changed.is_empty() { return; }
        let Some(mission) = self.native_mission.as_mut() else { return; };
        for wave in &mut mission.reinforcements {
            for id in &mut wave.squad_item_ids {
                if let Some(&replacement) = changed.get(id) { *id = replacement; }
            }
        }
        use crate::policy_only_metadata::NativeScriptedOrder;
        for queue in &mut mission.scripted_queues {
            if let Some(&replacement) = changed.get(&queue.squad_item_id) {
                queue.squad_item_id = replacement;
            }
            for order in &mut queue.orders {
                let reference = match order {
                    NativeScriptedOrder::Aggressive { enemy_squad_item_id: id } |
                    NativeScriptedOrder::TargetEnemy { enemy_squad_item_id: id } |
                    NativeScriptedOrder::Retreat { enemy_squad_item_id: id } |
                    NativeScriptedOrder::CircleSquad { enemy_squad_item_id: id } |
                    NativeScriptedOrder::RightSwipe { enemy_squad_item_id: id } |
                    NativeScriptedOrder::LeftSwipe { enemy_squad_item_id: id } |
                    NativeScriptedOrder::InAndOut { enemy_squad_item_id: id } |
                    NativeScriptedOrder::BombingRun { enemy_squad_item_id: id } |
                    NativeScriptedOrder::Charge { enemy_squad_item_id: id } |
                    NativeScriptedOrder::Guard { friendly_squad_item_id: id } =>
                        Some(id),
                    _ => None,
                };
                if let Some(id) = reference {
                    if let Some(&replacement) = changed.get(id) {
                        *id = replacement;
                    }
                }
            }
        }
    }

    /// Source Pluto III/IV officer dialogue includes one line per surviving
    /// human FleetShip class. Derive the speaker mask from the live roster.
    fn pluto_officer_speaker_mask(&self, player_side: i32) -> u8 {
        const OFFICERS: [(u8, u8); 4] = [
            (18, 0), // Scout / Oviya
            (12, 1), // Frigate / Joey
            (13, 2), // Gunship / Marco
            (7, 3),  // Dreadnought / Yoshiko
        ];
        let mut mask = 0_u8;
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            if ship.side != player_side || ship.vitals.is_dead() { continue; }
            for (kind, bit) in OFFICERS {
                if ship.ship_type == kind { mask |= 1_u8 << bit; }
            }
        }
        mask
    }

    /// Pluto III stages its real Bee SavedSquads after the introduction,
    /// entering from AIStartingPosition + (100,0). Empty fleets remain a
    /// valid story outcome, but cannot conceal a living opening Bee hull.
    fn pluto_pushback_wave_is_authored(
        &self, player_side: i32,
        waves: &[crate::reinforcements::NativeReinforcementPlan],
    ) -> bool {
        use crate::reinforcements::NativeReinforcementActivation::OnCampaignCue;
        use crate::policy_only_metadata::NativeMissionCue;
        if waves.len() != 1 { return false; }
        let wave = &waves[0];
        if wave.activation != OnCampaignCue(NativeMissionCue::PlutoPushbackCombatReady) ||
            wave.squad_item_ids.len() > 5
        {
            return false;
        }
        let enemy_side = 3 - player_side;
        let Some(home) = self.starting_positions
            .as_ref().map(|homes| homes[(enemy_side - 1) as usize])
        else { return false };
        if !wave.spawn.is_some_and(|spawn|
            spawn.unity_equal(home + Vec2::new(100.0, 0.0))) ||
            !wave.entry.is_some_and(|entry| entry.unity_equal(home))
        {
            return false;
        }
        if wave.squad_item_ids.is_empty() {
            return !self.entities.iter().any(|entity| matches!(entity,
                NativeAuthoredEntity::Ship(ship)
                    if ship.side == enemy_side && !ship.vitals.is_dead()
            ));
        }
        let by_squad = self.source_squads.iter()
            .map(|squad| (squad.item_id, squad)).collect::<HashMap<_, _>>();
        let by_ship = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let Some(actual) = authored_reinforcement_types(
            wave, enemy_side, &by_squad, &by_ship,
        ) else { return false };
        if !authored_type_sequence_matches(&actual, &[14, 15, 15, 21, 21], false) {
            return false;
        }
        let mut deferred_ships = HashSet::new();
        for id in &wave.squad_item_ids {
            let Some(squad) = by_squad.get(id) else { return false };
            deferred_ships.extend(squad.members.iter().copied());
        }
        let living_bees = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship)
                if ship.side == enemy_side && !ship.vitals.is_dead() =>
                    Some(ship.entity_id),
            _ => None,
        }).collect::<HashSet<_>>();
        deferred_ships == living_bees
    }

    /// Pluto II starts with four real player squads (two single Scouts,
    /// two pairs of Gunships) but only the first Scout accepts orders.
    /// The first authentic player selection releases the original squad
    /// tutorial and the ensuing Bee wave contains one Honeybee and two
    /// three-Hornet squads. All remain real scene hulls and Squads.
    fn pluto_reinforcements_authored(
        &self, player_side: i32, first_scout: i64,
        waves: &[crate::reinforcements::NativeReinforcementPlan],
    ) -> bool {
        use crate::reinforcements::NativeReinforcementActivation;
        use crate::policy_only_metadata::NativeMissionCue;
        let hulls = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) =>
                (!ship.vitals.is_dead()).then_some((
                    ship.entity_id, (ship.side, ship.ship_type),
                )),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let player = self.source_squads.iter().filter(|squad|
            squad.side == player_side && !squad.members.is_empty() &&
            squad.player_permissions.user_controlled
        ).collect::<Vec<_>>();
        if player.len() != 4 { return false; }
        let mut player_kinds = Vec::with_capacity(4);
        let mut first_owner = false;
        for squad in player {
            let mut types = squad.members.iter().map(|member|
                hulls.get(member).copied()
            ).collect::<Vec<_>>();
            if types.iter().any(|value|
                value.is_none_or(|(side, _)| side != player_side))
            { return false; }
            let types = types.drain(..).map(|value| value.expect("source validated").1)
                .collect::<Vec<_>>();
            if squad.members.contains(&first_scout) &&
                types.as_slice() == [18] {
                first_owner = true;
            }
            player_kinds.push(types);
        }
        player_kinds.sort();
        if !first_owner || player_kinds != [
            vec![13, 13], vec![13, 13], vec![18], vec![18],
        ] { return false; }

        let mut combat_waves = waves.iter().filter(|wave| matches!(
            wave.activation,
            NativeReinforcementActivation::OnCampaignCue(
                NativeMissionCue::PlutoReinforcementsCombatReady)
        ));
        let Some(wave) = combat_waves.next() else { return false };
        if combat_waves.next().is_some() || wave.squad_item_ids.len() > 3 {
            return false;
        }
        // The authored Pluto II enemy wave begins at the exact source
        // upper approach (0,316), then travels into the Bee home. Do
        // not accept a convenient nearby spawn which changes combat.
        let Some(bee_home) = self.starting_positions
            .as_ref().map(|homes| homes[(2 - player_side) as usize])
        else { return false };
        if !wave.spawn.is_some_and(|position|
            (position.x - 0.0).abs() < 0.001 &&
            (position.y - 316.0).abs() < 0.001
        ) || !wave.entry.is_some_and(|position|
            (position.x - bee_home.x).abs() < 0.001 &&
            (position.y - bee_home.y).abs() < 0.001
        ) {
            return false;
        }
        let enemy_side = 3 - player_side;
        if wave.squad_item_ids.is_empty() &&
            hulls.values().any(|(side, _)| *side == enemy_side)
        {
            return false;
        }
        let by_squad = self.source_squads.iter()
            .map(|squad| (squad.item_id, squad)).collect::<HashMap<_, _>>();
        let by_ship = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let Some(actual) = authored_reinforcement_types(
            wave, enemy_side, &by_squad, &by_ship,
        ) else { return false };
        authored_type_sequence_matches(&actual, &[14, 15, 15], false)
    }

    /// The original Pluto I story physically withdraws its first Scout
    /// upon Honeybee contact, then admits one actual Gunship after the
    /// player's report finishes. These plans must refer to the existing
    /// authoritative squads and hulls. Never accept a dialogue-only
    /// replacement with no playable reinforcement.
    fn pluto_anomaly_handoff_is_authored(
        &self, player_side: i32, scout_id: i64,
        honeybee_id: i64, gunship_id: i64, gunship_briefing_after_entry: bool,
        gunship_contact_briefing: bool, withdrawal_before_report: bool,
        waves: &[crate::reinforcements::NativeReinforcementPlan],
        queues: &[crate::policy_only_metadata::NativeScriptedQueuePlan],
    ) -> bool {
        use crate::policy_only_metadata::{NativeMissionCue,
            NativeScriptedActivation, NativeScriptedOrder};
        use crate::reinforcements::NativeReinforcementActivation;
        let mut gunship_waves = waves.iter().filter(|wave| matches!(
            wave.activation,
            NativeReinforcementActivation::OnCampaignCue(
                NativeMissionCue::PlutoScoutReportComplete)
        ));
        let Some(wave) = gunship_waves.next() else { return false };
        if gunship_waves.next().is_some() || wave.squad_item_ids.len() != 1 {
            return false;
        }
        if gunship_briefing_after_entry && !self.starting_positions.is_some_and(|homes| {
            let home = homes[(player_side - 1) as usize];
            wave.spawn.is_some_and(|spawn| spawn.unity_equal(home - Vec2::new(0.0, 100.0))) &&
                wave.entry.is_some_and(|entry| entry.unity_equal(home + Vec2::new(0.0, 40.0)))
        }) {
            return false;
        }
        let gunship_squad = self.source_squads.iter().find(|squad|
            squad.item_id == wave.squad_item_ids[0] &&
            squad.side == player_side && squad.player_permissions.user_controlled &&
            squad.members.as_slice() == [gunship_id]
        );
        let gunship = gunship_squad.is_some() && self.entities.iter()
            .any(|entity| matches!(entity,
                NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == gunship_id &&
                    ship.side == player_side && ship.ship_type == 13 &&
                    !ship.vitals.is_dead() && (!gunship_contact_briefing ||
                        ship.turrets.iter().any(|turret| turret.slot == 0 &&
                            turret.range_collider.is_some_and(|range| range.enabled)))
            ));
        let scout_squad = self.source_squads.iter().find(|squad|
            squad.side == player_side &&
            squad.members.contains(&scout_id)
        );
        let departure = scout_squad.is_some_and(|scout_squad| {
            let authored = queues.iter().filter(|queue|
                queue.squad_item_id == scout_squad.item_id
            ).collect::<Vec<_>>();
            if withdrawal_before_report && authored.is_empty() {
                // NativePolicyOnlyMetadata installs the source south-edge
                // exit sequence from the exact campaign identities.
                true
            } else {
                authored.len() == 1 &&
                    matches!(authored[0].activation,
                        NativeScriptedActivation::OnCampaignCue(
                            NativeMissionCue::PlutoHoneybeeSpotted)) &&
                    authored[0].orders.iter().any(|order|
                        matches!(order, NativeScriptedOrder::MoveToPoint { .. }))
            }
        });
        let honeybee_squad = self.source_squads.iter().find(|squad|
            squad.side == 3 - player_side &&
            squad.members.contains(&honeybee_id)
        );
        let approach_cue = if gunship_contact_briefing {
            NativeMissionCue::PlutoGunshipArrived
        } else {
            NativeMissionCue::PlutoGunshipBriefingComplete
        };
        let gunship_attack = gunship_squad.zip(honeybee_squad)
            .is_some_and(|(gunship, enemy)| {
                let authored = queues.iter().filter(|queue|
                    queue.squad_item_id == gunship.item_id
                ).collect::<Vec<_>>();
                authored.is_empty() || (authored.len() == 1 &&
                    authored[0].activation ==
                        NativeScriptedActivation::OnCampaignCue(approach_cue) &&
                    authored[0].orders.iter().any(|order|
                        matches!(order, NativeScriptedOrder::Aggressive {
                            enemy_squad_item_id,
                        } if *enemy_squad_item_id == enemy.item_id)))
            });
        // Original Pluto I's approaching counterattack consists of
        // genuinely owned Bee squads: one Honeybee, Hornet contingents,
        // and two Wasp groups. Depleted veteran squad choices may be
        // missing, but a later type cannot be substituted by an earlier
        // one. Their source entry is at the Bee home, from y+50.
        let mut counterattacks = waves.iter().filter(|wave| matches!(
            wave.activation, NativeReinforcementActivation::OnCampaignCue(
                NativeMissionCue::PlutoGunshipBriefingComplete)
        ));
        let Some(counterattack) = counterattacks.next() else { return false };
        if counterattacks.next().is_some() ||
            counterattack.squad_item_ids.len() > 9
        {
            return false;
        }
        let enemy_side = 3 - player_side;
        let positions = self.starting_positions.as_ref()
            .is_some_and(|homes| {
                let home = homes[(enemy_side - 1) as usize];
                counterattack.spawn.is_some_and(|point|
                    (point.x - home.x).abs() < 0.001 &&
                    (point.y - home.y - 50.0).abs() < 0.001
                ) && counterattack.entry.is_some_and(|point|
                    (point.x - home.x).abs() < 0.001 &&
                    (point.y - home.y).abs() < 0.001
                )
            });
        let source_hulls = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) =>
                Some((ship.entity_id, (ship.side, ship.ship_type))),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let living_bee_hulls = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship)
                if ship.side == enemy_side && !ship.vitals.is_dead() =>
                    Some(ship.entity_id),
            _ => None,
        }).collect::<HashSet<_>>();
        let no_additional_bee_squads = self.source_squads.iter().all(|squad|
            squad.side != enemy_side || squad.members.iter().all(|member|
                *member == honeybee_id || !living_bee_hulls.contains(member)
            )
        );
        if counterattack.squad_item_ids.is_empty() && !no_additional_bee_squads {
            return false;
        }
        let mut order = [14_u8, 15, 15, 15, 14, 15, 15, 21, 21].into_iter();
        let mut seen_ids = HashSet::new();
        let source_wave = counterattack.squad_item_ids.iter().all(|squad_id| {
            let Some(squad) = self.source_squads.iter().find(|squad|
                squad.item_id == *squad_id && squad.side == enemy_side &&
                !squad.members.is_empty()
            ) else { return false };
            let mut kind = None;
            for ship_id in &squad.members {
                let Some(&(side, member_type)) = source_hulls.get(ship_id)
                    else { return false };
                if side != enemy_side || !seen_ids.insert(*ship_id) ||
                    kind.is_some_and(|existing| existing != member_type)
                {
                    return false;
                }
                kind = Some(member_type);
            }
            order.any(|expected| Some(expected) == kind)
        });
        gunship && departure && gunship_attack && positions && source_wave
    }

    /// Training sources remain frozen. A gameplay encounter may edit only
    /// the real, non-policy human side while keeping opponent model bindings.
    fn allows_campaign_fleet_edit(&self, side: i32) -> bool {
        self.campaign_policy_opponent_side == Some(side) ||
            (self.source_episode.is_none() &&
             self.source_policy_group.is_none() &&
             self.source_policy_bindings.is_empty() &&
             self.active_policy_ship_ids.is_empty())
    }

    /// Offer only real SavedSquads that may be left out of this battle.
    /// A source-owned Carrier squad cannot be separated from its deck.
    pub fn campaign_reservable_squads(
        &self, side: i32, required_squads: &HashSet<i64>, required_ships: &HashSet<i64>,
    ) -> Vec<&NativeSourceSquad> {
        if !self.allows_campaign_fleet_edit(side) { return Vec::new(); }
        let mut required = required_ships.clone();
        for squad in &self.source_squads {
            if required_squads.contains(&squad.item_id) {
                required.extend(squad.members.iter().copied());
            }
        }
        let required_carriers: HashSet<_> = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if required.contains(&ship.entity_id) =>
                Self::authored_carrier_parent(ship),
            _ => None,
        }).collect();
        let living: HashSet<_> = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.side == side && !ship.vitals.is_dead() =>
                Some(ship.entity_id),
            _ => None,
        }).collect();
        self.source_squads.iter().filter(|squad|
            squad.side == side && squad.player_permissions.user_controlled &&
            squad.is_carrier_squad != Some(true) &&
            squad.saved_squad_id.is_some_and(|id| id > 0) &&
            squad.members.iter().any(|id| living.contains(id)) &&
            squad.members.iter().all(|id|
                !required.contains(id) && !required_carriers.contains(id) &&
                self.fleet.get(*id).is_some_and(|ship| ship.has_persistent_fleet_value))
        ).collect()
    }

    /// Omit unselected squads from this World only. The account's saved
    /// squads, hull assignments and purchased reserve stay outside the scene.
    pub fn select_campaign_squads(
        &mut self, side: i32, selected: &[i64],
        required_squads: &HashSet<i64>, required_ships: &HashSet<i64>,
    ) -> Result<usize, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) || !self.allows_campaign_fleet_edit(side) {
            return Err(invalid("campaign deployment requires a source-owned player fleet"));
        }
        let candidates = self.campaign_reservable_squads(side, required_squads, required_ships);
        let eligible: HashSet<_> = candidates.iter().filter_map(|squad| squad.saved_squad_id).collect();
        let chosen: HashSet<_> = selected.iter().copied().collect();
        if eligible.len() != candidates.len() ||
            chosen.len() != selected.len() || !chosen.is_subset(&eligible)
        {
            return Err(invalid("invalid SavedSquad selection for this campaign battle"));
        }
        let parked_hulls: HashSet<_> = candidates.iter().filter(|squad|
            squad.saved_squad_id.is_some_and(|id| !chosen.contains(&id)))
            .flat_map(|squad| squad.members.iter().copied()).collect();
        let parked_fleet = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if parked_hulls.contains(&ship.entity_id) =>
                ship.fleet_ship_id,
            _ => None,
        }).collect::<HashSet<_>>();
        if parked_hulls.len() != parked_fleet.len() {
            return Err(invalid("reserved campaign hulls must have distinct FleetShip identities"));
        }
        self.omit_campaign_fleet_ships(side, &parked_fleet, true)
    }

    /// Materialize newly owned, initially empty SavedSquads before applying
    /// roster edits and purchases. Their runtime Stage ItemIds are
    /// reallocated separately in every Level; SavedSquad IDs remain stable.
    /// No empty physical squad is registered with CombatWorld.
    pub fn install_created_squads(
        &mut self, side: i32, created: &[NativeCreatedSquad],
    ) -> Result<usize, NativeSnapshotError> {
        if created.is_empty() { return Ok(0); }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) ||
            self.starting_positions.is_none() ||
            !self.allows_campaign_fleet_edit(side)
        {
            return Err(invalid("new SavedSquads need an ordinary native game Stage with faction starting positions"));
        }
        let mut ids = self.source_squads.iter()
            .filter_map(|squad| squad.saved_squad_id).collect::<HashSet<_>>();
        let mut next_item_id = self.source_squads.iter()
            .map(|squad| squad.item_id).max().unwrap_or(0);
        let owned_template = |squad: &&NativeSourceSquad| {
            squad.side == side && squad.player_permissions.user_controlled &&
                !squad.hivemind.as_ref().is_some_and(|source| source.hivemind_controlled)
        };
        let route_template = if created.iter().any(|squad| squad.template_saved_squad_id == 0) {
            self.source_squads.iter().filter(owned_template)
                .filter(|squad| squad.is_carrier_squad != Some(true))
                .filter_map(|squad| squad.saved_squad_id.map(|id| (id, squad)))
                .filter(|(id, _)| *id > 0).min_by_key(|(id, _)| *id)
                .map(|(_, squad)| (*squad).clone())
        } else { None };
        let mut requested = HashSet::with_capacity(created.len());
        let mut installed = 0;
        for new in created {
            if new.side != side || new.saved_squad_id <= 0 ||
                new.template_saved_squad_id < 0 ||
                !requested.insert(new.saved_squad_id)
            {
                return Err(invalid("invalid or duplicate persistent SavedSquad identity"));
            }
            if !ids.insert(new.saved_squad_id) {
                if new.template_saved_squad_id == 0 {
                    let mut existing = self.source_squads.iter().filter(|squad|
                        squad.saved_squad_id == Some(new.saved_squad_id));
                    if existing.next().is_some_and(|squad| owned_template(&squad)) &&
                        existing.next().is_none()
                    {
                        continue;
                    }
                }
                return Err(invalid("SavedSquad conflicts with a physical mission squad"));
            }
            let template = if new.template_saved_squad_id == 0 {
                route_template.as_ref()
            } else {
                self.source_squads.iter().filter(owned_template)
                    .find(|squad| squad.saved_squad_id == Some(new.template_saved_squad_id))
            }.ok_or(invalid("new SavedSquad requires an authored player command template"))?;
            let mut squad = template.clone();
            next_item_id = next_item_id.checked_add(1)
                .ok_or(invalid("native Stage squad identities exhausted"))?;
            squad.item_id = next_item_id;
            squad.saved_squad_id = Some(new.saved_squad_id);
            squad.members.clear();
            squad.hotkey_number = None;
            squad.original_squad_count = None;
            // Source SavedSquad.ToSquad constructs ordinary player squads
            // with isImobile=false; preserve explicit command authority.
            if let Some(source) = &mut squad.hivemind {
                source.immobile = false;
            }
            squad.is_carrier_squad = Some(false);
            squad.matching_speed = None;
            squad.should_chase = false;
            squad.cease_fire = Some(false);
            self.source_squads.push(squad);
            installed += 1;
        }
        Ok(installed)
    }

    /// Apply verified persistent tactics to the SAME source Squad used by
    /// the playable client, the headless game and any model-controlled
    /// enemy. No independent mutable tactical roster is introduced.
    /// Validate the entire batch before changing a single squad.
    pub fn apply_saved_squad_tactics(
        &mut self, player_side: i32, settings: &[NativeSavedSquadTactics],
    ) -> Result<usize, NativeSnapshotError> {
        if settings.is_empty() { return Ok(0); }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(player_side, 1 | 2) ||
            !self.allows_campaign_fleet_edit(player_side)
        {
            return Err(invalid("saved tactics require an ordinary native player Level"));
        }
        let mut used = HashSet::new();
        for entry in settings {
            if entry.side != player_side || entry.saved_squad_id <= 0 ||
                !(1..=40).contains(&entry.shooting_strategy_id) ||
                !entry.placements_valid() ||
                !used.insert(entry.saved_squad_id) ||
                self.source_squads.iter().filter(|squad|
                    squad.saved_squad_id == Some(entry.saved_squad_id) &&
                    squad.side == player_side &&
                    squad.player_permissions.user_controlled &&
                    !squad.hivemind.as_ref()
                        .is_some_and(|hivemind| hivemind.hivemind_controlled)
                ).count() != 1
            {
                return Err(invalid("saved tactics require a unique authorized player SavedSquad"));
            }
        }
        for entry in settings {
            let squad = self.source_squads.iter_mut().find(|squad|
                squad.saved_squad_id == Some(entry.saved_squad_id) &&
                squad.side == player_side,
            ).expect("prevalidated SavedSquad");
            let index = usize::from(entry.shooting_strategy_id - 1);
            squad.shooting = bees_hivemind::protocol::StrategyIdentity {
                id: entry.shooting_strategy_id,
                name: bees_hivemind::protocol::SHOOTING_STRATEGIES[index],
            };
            if let Some(should_chase) = entry.should_chase {
                squad.should_chase = should_chase;
            }
            squad.cease_fire = Some(entry.cease_fire);
            match entry.color_setting {
                Some(NativeSquadColorSetting::Clear) =>
                    squad.custom_color_rgb = None,
                Some(NativeSquadColorSetting::Custom(rgb)) =>
                    squad.custom_color_rgb = Some(rgb),
                Some(NativeSquadColorSetting::Inherit) | None => (),
            }
        }
        Ok(settings.len())
    }

    /// Finish campaign squad settings against the deployed roster. Source
    /// LevelConstructor gives free Carrier squads the parent's initial
    /// tactics, and MatchSpeed uses each squad's own slowest live member.
    /// Apply cease-fire to the actual ship state as well as squad metadata.
    pub fn finalize_campaign_squad_tactics(
        &mut self, player_side: i32, settings: &[NativeSavedSquadTactics],
        assets: &NativeSceneAssets,
    ) -> Result<usize, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(player_side, 1 | 2) ||
            !self.allows_campaign_fleet_edit(player_side)
        {
            return Err(invalid("saved squad tactics require an ordinary player faction"));
        }
        let mut overrides = HashMap::new();
        for entry in settings {
            let Some(enabled) = entry.match_speed else { continue };
            if entry.side != player_side {
                return Err(invalid("saved matching-speed owner changed"));
            }
            let index = self.source_squads.iter().position(|squad|
                squad.saved_squad_id == Some(entry.saved_squad_id) &&
                squad.side == player_side && squad.player_permissions.user_controlled
            ).ok_or(invalid("saved matching-speed squad is unavailable"))?;
            if overrides.insert(index, enabled).is_some() {
                return Err(invalid("duplicate saved matching-speed squad"));
            }
        }
        let ships = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let owners = self.source_squads.iter().enumerate().flat_map(|(index, squad)|
            squad.members.iter().map(move |&id| (id, index))
        ).collect::<HashMap<_, _>>();
        let carrier_parent = |id: &i64| -> Option<i64> {
            let ship = ships.get(id)?;
            if ship.side != player_side ||
                self.fleet.get(*id)?.has_persistent_fleet_value
            {
                return None;
            }
            match ship.ship_type {
                8 => ship.drone_carrier_id,
                19 => match &ship.special {
                    Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) =>
                        carrier.carrier_id,
                    _ => None,
                },
                _ => None,
            }
        };
        // Inherit from actual source links, never from a guessed name,
        // ordinal or ship class alone. A custom mixed-parent squad does
        // not have the single Carrier owner of a source CarrierSquad.
        let mut inherited = Vec::new();
        for (index, squad) in self.source_squads.iter().enumerate() {
            if squad.side != player_side || !squad.player_permissions.user_controlled ||
                squad.saved_squad_id.is_some()
            {
                continue;
            }
            let Some(parent_id) = squad.members.first().and_then(|id| carrier_parent(id))
                else { continue };
            if !squad.members.iter().all(|id| carrier_parent(id) == Some(parent_id)) ||
                !ships.get(&parent_id).is_some_and(|ship|
                    ship.ship_type == 5 && ship.side == player_side) ||
                !self.fleet.get(parent_id)
                    .is_some_and(|value| value.has_persistent_fleet_value)
            {
                continue;
            }
            let Some(&parent_index) = owners.get(&parent_id) else { continue };
            let parent = &self.source_squads[parent_index];
            if parent_index == index || parent.side != player_side ||
                parent.saved_squad_id.is_none() || !parent.player_permissions.user_controlled
            {
                continue;
            }
            let enabled = overrides.get(&parent_index).copied()
                .unwrap_or(parent.matching_speed.is_some());
            overrides.insert(index, enabled);
            inherited.push((index, parent_index));
        }
        // Preflight the final speed reductions before modifying any ship
        // or squad. The explicit disable case restores true BaseSpeed.
        let mut updates = HashMap::new();
        for (index, squad) in self.source_squads.iter().enumerate() {
            if squad.side != player_side || !squad.player_permissions.user_controlled {
                continue;
            }
            let enabled = match overrides.get(&index) {
                Some(&enabled) => enabled,
                None if squad.matching_speed.is_some() => true,
                None => continue,
            };
            let mut slowest = None::<f32>;
            for &ship_id in &squad.members {
                let ship = ships.get(&ship_id)
                    .ok_or(invalid("matching-speed squad contains a missing ship"))?;
                if !ship.motion.base_speed.is_finite() || ship.motion.base_speed < 0.0 {
                    return Err(invalid("matching-speed ship lacks a valid authored base speed"));
                }
                slowest = Some(slowest.map_or(ship.motion.base_speed,
                    |existing| existing.min(ship.motion.base_speed)));
            }
            updates.insert(index, enabled.then_some(slowest.unwrap_or(0.0)));
        }
        for (index, parent_index) in inherited {
            let parent = &self.source_squads[parent_index];
            let (shooting, should_chase, cease_fire, color) =
                (parent.shooting, parent.should_chase, parent.cease_fire, parent.custom_color_rgb);
            let child = &mut self.source_squads[index];
            child.shooting = shooting;
            child.should_chase = should_chase;
            child.cease_fire = cease_fire;
            child.custom_color_rgb = color;
        }
        for (&index, &speed) in &updates {
            self.source_squads[index].matching_speed = speed;
        }
        for entity in &mut self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let Some(&index) = owners.get(&ship.entity_id) else { continue };
            let squad = &self.source_squads[index];
            if squad.side != player_side || !squad.player_permissions.user_controlled {
                continue;
            }
            if let Some(&speed) = updates.get(&index) {
                ship.motion.current_speed = speed.unwrap_or(ship.motion.base_speed);
            }
            if let Some(enabled) = squad.cease_fire {
                ship.cease_fire = enabled;
            }
        }
        // Source formations change physical placement and command offsets,
        // so the rendered and headless game receive precisely the same fleet.
        let formed = self.apply_campaign_formations(player_side, settings, assets)?;
        Ok(updates.len() + formed)
    }

    fn deployment_obstacles(&self, assets: &NativeSceneAssets)
        -> Result<Vec<bees_sim::physics::ObstacleBody>, NativeSnapshotError>
    {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        let mut obstacles = Vec::<bees_sim::physics::ObstacleBody>::new();
        for entity in &self.entities {
            let body = match entity {
                NativeAuthoredEntity::BoxObstacle {
                    entity_id, prefab_name, collision_layer, pose, live_corners, ..
                } => {
                    if let Some(corners) = live_corners {
                        let position = pose.ok_or(invalid("Stage box lacks its world transform"))?;
                        let shape = bees_sim::box_obstacle_assets::live_box_shape(*corners)
                            .map_err(|_| invalid("Stage box collider is invalid"))?;
                        bees_sim::physics::ObstacleBody::new(
                            *entity_id, position, *collision_layer, shape,
                            Vec2::ZERO, 0.0,
                        ).map_err(|_| invalid("Stage box collider is invalid"))?
                    } else {
                        let asset = assets.box_catalog().by_name(prefab_name)
                            .ok_or(invalid("Stage box obstacle prefab is absent"))?;
                        asset.prepare_spawn(*entity_id, *pose)
                            .map_err(|_| invalid("Stage box collider is invalid"))?.1
                    }
                }
                NativeAuthoredEntity::StaticGeometryObstacle {
                    entity_id, collision_layer, pose, live_shape, ..
                } => {
                    let catalog = assets.polygon_catalog();
                    if let Some(shape) = live_shape {
                        let position = pose.ok_or(invalid(
                            "Stage static collider lacks its world transform",
                        ))?;
                        bees_sim::physics::ObstacleBody::new(
                            *entity_id, position, *collision_layer, shape.clone(),
                            Vec2::ZERO, 0.0,
                        ).map_err(|_| invalid("Stage static collider is invalid"))?
                    } else {
                        catalog.prepare_spawn(*entity_id, *pose)
                            .map_err(|_| invalid("Stage polygon collider is invalid"))?.1
                    }
                }
                NativeAuthoredEntity::MiningAsteroid { body, .. } |
                NativeAuthoredEntity::MapObject { body, .. } => body.clone(),
                NativeAuthoredEntity::FullCollisionAsteroid {
                    entity_id, profile, pose, velocity,
                    angular_velocity_degrees, effective_max_health, ..
                } => assets.collision_asteroid_catalog().prepare_spawn(
                    profile.prefab_number, *entity_id, *pose, *velocity,
                    *angular_velocity_degrees, Some(*effective_max_health),
                ).map_err(|_| invalid("Stage asteroid collider is invalid"))?.1,
                NativeAuthoredEntity::Ship(_) |
                NativeAuthoredEntity::AsteroidPiece(_) => continue,
            };
            // Source ConfigData.ObstaclesLayerMask is exactly 1 << 19.
            // A ship, trigger, or nonblocking border on another layer
            // must not disqualify the original squad-placement lane.
            if body.active && body.layer == 19 { obstacles.push(body); }
        }

        Ok(obstacles)
    }

    /// Relocate newly reconstructed formations as units before archiving
    /// the Stage. Existing hulls and the complete Carrier deck keep their
    /// original relationships while changed squads clear authored terrain.
    pub fn fit_freeplay_formations(
        &self, groups: &[Vec<i64>], assets: &NativeSceneAssets,
    ) -> Result<HashMap<i64, Vec2>, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        let obstacles = self.deployment_obstacles(assets)?;
        let ships = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let mut owners = HashMap::new();
        let mut formations = Vec::with_capacity(groups.len());
        for (index, group) in groups.iter().enumerate() {
            let mut members = Vec::with_capacity(group.len());
            for &id in group {
                let ship = ships.get(&id).copied().filter(|ship|
                    Self::authored_carrier_parent(ship).is_none() && owners.insert(id, index).is_none())
                    .ok_or(invalid("FreePlay formation must own distinct living root hulls"))?;
                members.push(ship);
            }
            if members.is_empty() { return Err(invalid("FreePlay formation has no root hulls")); }
            formations.push(members);
        }
        let mut occupied = Vec::new();
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue; };
            if ship.vitals.is_dead() || owners.contains_key(&ship.entity_id) { continue; }
            if let Some(index) = Self::authored_carrier_parent(ship).and_then(|id| owners.get(&id)) {
                formations[*index].push(ship);
            } else {
                occupied.push((ship.motion.position, Self::freeplay_hull_radius(ship)));
            }
        }
        let mut shifts = HashMap::new();
        for formation in formations {
            let anchor = formation[0].motion.position;
            let footprint = formation.iter().map(|ship|
                (ship.motion.position - anchor, Self::freeplay_hull_radius(ship))
            ).collect::<Vec<_>>();
            let center = self.clear_freeplay_formation_center(anchor, &footprint, &obstacles, &occupied)
                .ok_or(invalid("saved map has no clear space for the owned squad formation"))?;
            let shift = center - anchor;
            if shift.length_squared() != 0.0 {
                shifts.extend(formation.iter().map(|ship| (ship.entity_id, shift)));
            }
            occupied.extend(footprint.into_iter().map(|(offset, radius)| (center + offset, radius)));
        }
        Ok(shifts)
    }

    fn freeplay_hull_radius(ship: &NativeAuthoredShip) -> f32 {
        ship.game_movement.half_width.max(ship.game_movement.half_height).max(1.0)
    }

    fn clear_freeplay_formation_center(
        &self, preferred: Vec2, footprint: &[(Vec2, f32)], obstacles: &[ObstacleBody],
        occupied: &[(Vec2, f32)],
    ) -> Option<Vec2> {
        let clear = |center: Vec2| footprint.iter().all(|&(offset, half)| {
            let pos = center + offset;
            pos.is_finite() && pos.x - half >= self.bounds.min.x &&
            pos.x + half <= self.bounds.max.x && pos.y - half >= self.bounds.min.y &&
            pos.y + half <= self.bounds.max.y &&
            !obstacles.iter().any(|body| body.primary_overlaps_circle(pos, half)) &&
            !occupied.iter().any(|&(other, extent)|
                (pos - other).length_squared() < (half + extent).powi(2))
        });
        saved_squad_formation::find_clear_formation_position(preferred, 12.0, 48, clear)
    }

    /// Materialize complete source squads on the destination Stage. The
    /// same hull constructor as campaign FleetShips enrolls their weapons,
    /// private vision, formation and Carrier dependencies.
    pub fn install_saved_freeplay_fleet(
        &mut self, donor: &Self, side: i32, squad_ids: &[i64], assets: &NativeSceneAssets,
        (reserved_squad, reserved_hull): (i64, i64),
        mut record_hull: impl FnMut(i64, i64),
    ) -> Result<(), NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if self.gameplay_sides() != donor.gameplay_sides() || !donor.allows_campaign_fleet_edit(side) ||
            squad_ids.is_empty()
        {
            return Err(invalid("replacement fleet must use this game's authored factions"));
        }
        let home = self.starting_positions
            .ok_or(invalid("replacement fleet needs the saved map's Stage home"))?
            [usize::try_from(side - 1).ok().filter(|&side| side < 2)
                .ok_or(invalid("invalid FreePlay fleet faction"))?];
        let obstacles = self.deployment_obstacles(assets)?;
        let donor_ships = donor.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let radius = Self::freeplay_hull_radius;
        let mut occupied = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                Some((ship.motion.position, radius(ship))),
            _ => None,
        }).collect::<Vec<_>>();
        let mut next_entity = self.entities.iter().map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.entity_id.max(
                ship.special_weapon.map_or(0, |weapon| weapon.weapon_id)),
            _ => entity.entity_id(),
        }).max().unwrap_or(0).max(reserved_hull);
        let mut next_fleet = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.fleet_ship_id,
            _ => None,
        }).max().unwrap_or(0).max(next_entity);
        let mut next_squad = self.source_squads.iter().map(|squad| squad.item_id)
            .max().unwrap_or(0).max(reserved_squad);
        let candidate = donor.freeplay_deployable_squads(side).into_iter()
            .map(|squad| (squad.item_id, squad)).collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        for &squad_id in squad_ids {
            let template = candidate.get(&squad_id).filter(|_| seen.insert(squad_id))
                .ok_or(invalid("replacement squad must be a distinct saved player squad"))?;
            let members = template.members.iter().map(|id|
                donor_ships.get(id).copied().filter(|ship|
                    ship.side == side && !ship.vitals.is_dead() && ship.policy.is_none() &&
                    !ship.motion.is_policy_controlled && !ship.motion.is_moving &&
                    !ship.motion.has_target_coordinates &&
                    ship.motion.body_velocity.length_squared() == 0.0 &&
                    ship.vitals.health() == ship.vitals.max_health() &&
                    ship.vitals.mined_cargo() == 0 && ship.fleet_ship_id.is_some() &&
                    Self::authored_carrier_parent(ship).is_none()
                ).ok_or(invalid("replacement squad must have its complete starting hulls"))
            ).collect::<Result<Vec<_>, _>>()?;
            let mut families = Vec::with_capacity(members.len());
            for &ship in &members {
                let deck = if ship.ship_type == 5 {
                    donor.campaign_carrier_groups(ship.entity_id, side)
                        .ok_or(invalid("replacement Carrier is missing its original deck squads"))?
                } else { Vec::new() };
                families.push((ship, deck));
            }
            let anchor = members[0].motion.position;
            let footprint = families.iter().flat_map(|(ship, deck)|
                std::iter::once(*ship).chain(deck.iter().flat_map(|(_, children)| children.iter()))
            ).map(|ship| (ship.motion.position - anchor, radius(ship))).collect::<Vec<_>>();
            let position = self.clear_freeplay_formation_center(home, &footprint, &obstacles, &occupied)
                .ok_or(invalid("saved map has no clear space for the squad formation"))?;
            let delta = position - anchor;
            let owner = self.add_freeplay_squad(template, &mut next_squad, false)?;
            for (ship, deck) in families {
                next_fleet = next_fleet.checked_add(1).filter(|&id| id < i64::MAX)
                    .ok_or(invalid("replacement FleetShip identities exhausted"))?;
                let offset = donor.source_formation.get(&ship.entity_id)
                    .ok_or(invalid("replacement hull lacks its original formation"))?.offset;
                let parent = self.install_campaign_hull(donor, ship, &mut next_entity, owner,
                    ship.motion.position + delta, offset, next_fleet, None)?;
                record_hull(ship.entity_id, parent);
                for (template, children) in deck {
                    let child_owner = self.add_freeplay_squad(&template, &mut next_squad, true)?;
                    for child in children {
                        let offset = donor.source_formation.get(&child.entity_id)
                            .ok_or(invalid("replacement deck lacks its original formation"))?.offset;
                        let deployed = self.install_campaign_hull(donor, &child, &mut next_entity,
                            child_owner, child.motion.position + delta, offset, next_fleet, Some(parent))?;
                        record_hull(child.entity_id, deployed);
                    }
                }
            }
            occupied.extend(footprint.into_iter().map(|(offset, half)| (position + offset, half)));
        }
        let deployed = |squad: &&mut NativeSourceSquad| squad.side == side &&
            squad.player_permissions.user_controlled && squad.is_carrier_squad != Some(true) &&
            !squad.members.is_empty();
        let mut squads = self.source_squads.iter_mut().filter(deployed).collect::<Vec<_>>();
        let count = u32::try_from(squads.len())
            .map_err(|_| invalid("replacement squad count overflow"))?;
        for (index, squad) in squads.iter_mut().enumerate() {
            squad.hotkey_number = Some((index + 1) as u32);
            squad.original_squad_count = Some(count);
        }
        Ok(())
    }

    fn add_freeplay_squad(
        &mut self, template: &NativeSourceSquad, next: &mut i64, carrier_deck: bool,
    ) -> Result<usize, NativeSnapshotError> {
        *next = next.checked_add(1).filter(|&id| id < i64::MAX)
            .ok_or(NativeSnapshotError::InvalidNativeLayout("replacement squad identities exhausted"))?;
        let mut squad = template.clone();
        squad.item_id = *next;
        squad.saved_squad_id = None;
        squad.members.clear();
        squad.hivemind = None;
        squad.is_carrier_squad = Some(carrier_deck);
        squad.hotkey_number = None;
        squad.original_squad_count = None;
        let owner = self.source_squads.len();
        self.source_squads.push(squad);
        Ok(owner)
    }

    /// Source StageTitania2HumanFleetAtCenter: stage the FINAL living
    /// player SavedSquads around Titania after purchases, losses, saved
    /// formation changes and Carrier reconciliation. This only transforms
    /// the ONE authored physical roster before the shared game/training
    /// CombatWorld is constructed. Collision checks reuse the exact
    /// immutable source obstacle bodies and the existing circle/polygon
    /// physics test; no simplified level geometry is introduced.
    pub fn stage_titania_ii_player_fleet(
        &mut self, side: i32,
        assets: &crate::scene_assets::NativeSceneAssets,
    ) -> Result<usize, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) ||
            !self.starting_positions.is_some() ||
            self.source_policy_group.is_some() ||
            self.source_episode.is_some()
        {
            return Err(invalid("Titania II needs a live player fleet and authored Stage home"));
        }
        // An imported Level may already contain the source-staged fleet.
        // StartingPositions is the authoritative Stage signal and also
        // prevents a career reload from repositioning the same hulls twice.
        let center = bees_gameplay::campaign_dialogue::TITANIA_II_CENTER;
        if self.starting_positions.expect("preflighted Stage home")[(side - 1) as usize]
            .unity_equal(center)
        {
            return Ok(0);
        }
        let obstacles = self.deployment_obstacles(assets)?;

        let ship_index = self.entities.iter().enumerate().filter_map(|(index, entity)|
            match entity {
                NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                    Some((ship.entity_id, index)),
                _ => None,
            }
        ).collect::<HashMap<_, _>>();
        let user_squads = self.source_squads.iter()
            .filter(|squad| squad.side == side && !squad.members.is_empty())
            .map(|squad| squad.members.clone()).collect::<Vec<_>>();
        let mut occupied = Vec::<(Vec2, f32)>::new();
        // Opposing deployed fleets are already physical obstacles to
        // central staging. Do not place a purchased human squad directly
        // over an enemy launch formation or an authored neutral hull.
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            if ship.side == side || ship.vitals.is_dead() { continue; }
            let position = ship.motion.position;
            let radius = ship.game_movement.half_width
                .max(ship.game_movement.half_height) + 8.0;
            if !position.is_finite() || !radius.is_finite() || radius <= 0.0 {
                return Err(invalid("Titania II opposing fleet has invalid staging geometry"));
            }
            occupied.push((position, radius));
        }
        // Resolve every squad against the unmodified physical scene.
        // A later blocked fleet must not leave earlier hulls relocated
        // when this one-time source Stage operation fails.
        let mut staged_positions = Vec::<(usize, Vec2)>::new();
        let mut translated = 0;
        for members in user_squads {
            let mut group = Vec::new();
            let (mut min_x, mut min_y) = (f32::INFINITY, f32::INFINITY);
            let (mut max_x, mut max_y) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            for id in members {
                let Some(&index) = ship_index.get(&id) else { continue };
                let NativeAuthoredEntity::Ship(ship) = &self.entities[index] else {
                    return Err(invalid("Titania II Squad member lost physical ship identity"));
                };
                if ship.side != side {
                    return Err(invalid("Titania II Squad member changed faction"));
                }
                let half_w = ship.game_movement.half_width.max(0.0);
                let half_h = ship.game_movement.half_height.max(0.0);
                let point = ship.motion.position;
                min_x = min_x.min(point.x - half_w);
                max_x = max_x.max(point.x + half_w);
                min_y = min_y.min(point.y - half_h);
                max_y = max_y.max(point.y + half_h);
                group.push(index);
            }
            if group.is_empty() { continue; }
            // Titania's HumanTarget is created only after the original
            // fleet is staged. Imported live scenes may already contain
            // this base; never move it with a player mobile squad.
            if group.iter().any(|&index| matches!(&self.entities[index],
                NativeAuthoredEntity::Ship(ship)
                    if ship.ship_type == bees_sim::ship_assets::HUMAN_TARGET_TYPE
            )) { continue; }
            let old_center = Vec2::new((min_x + max_x) * 0.5, (min_y + max_y) * 0.5);
            let radius = (max_x - min_x).max(max_y - min_y) * 0.5 + 8.0;
            if !old_center.is_finite() || !radius.is_finite() {
                return Err(invalid("Titania II has nonfinite squad extents"));
            }
            let clear = |candidate: Vec2| {
                candidate.x - radius >= self.bounds.min.x &&
                candidate.x + radius <= self.bounds.max.x &&
                candidate.y - radius >= self.bounds.min.y &&
                candidate.y + radius <= self.bounds.max.y &&
                (candidate - center).length_squared() >= (22.0 + radius).powi(2) &&
                !obstacles.iter().any(|body| body.primary_overlaps_circle(candidate, radius)) &&
                !occupied.iter().any(|&(earlier, prior_radius)|
                    (earlier - candidate).length_squared() < (prior_radius + radius).powi(2))
            };
            let mut placement = None;
            'ring: for ring in 1_i32..=12 {
                for x in -ring..=ring {
                    for y in -ring..=ring {
                        if x.abs().max(y.abs()) != ring { continue; }
                        let candidate = center + Vec2::new(
                            x as f32 * 24.0, y as f32 * 24.0,
                        );
                        if clear(candidate) {
                            placement = Some(candidate);
                            break 'ring;
                        }
                    }
                }
            }
            // Source fallback prefers the lower center lane and then
            // lets SetStartingPosition find nearby valid formation slots.
            // Do the same against the authoritative physical obstacles
            // rather than failing a dense but otherwise playable map.
            if placement.is_none() {
                let lower = center + Vec2::new(0.0, -(22.0 + radius));
                if clear(lower) {
                    placement = Some(lower);
                } else {
                    'fallback: for ring in 1_i32..=32 {
                        for x in -ring..=ring {
                            for y in -ring..=ring {
                                if x.abs().max(y.abs()) != ring { continue; }
                                let candidate = lower + Vec2::new(
                                    x as f32 * 8.0, y as f32 * 8.0,
                                );
                                if clear(candidate) {
                                    placement = Some(candidate);
                                    break 'fallback;
                                }
                            }
                        }
                    }
                }
            }
            let destination = placement.ok_or(invalid(
                "Titania II has no physically clear central formation placement",
            ))?;
            let delta = destination - old_center;
            for index in group {
                let NativeAuthoredEntity::Ship(ship) = &self.entities[index] else {
                    unreachable!("ship index derived from the source roster")
                };
                let position = ship.motion.position + delta;
                if !position.is_finite() {
                    return Err(invalid("Titania II placement overflowed physical coordinates"));
                }
                staged_positions.push((index, position));
            }
            occupied.push((destination, radius));
            translated += 1;
        }
        for (index, position) in staged_positions {
            let NativeAuthoredEntity::Ship(ship) = &mut self.entities[index] else {
                unreachable!("staged positions came from original source ships")
            };
            ship.motion.position = position;
            if let Some(bounds) = &mut ship.target_geometry {
                bounds.bounds_latched = false;
            }
        }
        // Source Stage sets the playable human home after staging every
        // real squad; HiveMind and camera read the same actual destination.
        let home = self.starting_positions.as_mut()
            .ok_or(invalid("Titania II Stage home disappeared"))?;
        home[(side - 1) as usize] = center;
        Ok(translated)
    }

    /// Resolve a destination's current physical anchor, or its immutable
    /// route-specific source anchor if the SavedSquad has become vacant.
    /// Only a genuinely new squad falls back to the faction's Stage home.
    pub fn campaign_squad_anchor(&self, source: &Self, index: usize, side: i32)
        -> Result<(Vec2, Vec2), NativeSnapshotError>
    {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        let anchor = |scene: &Self, squad: &NativeSourceSquad|
            -> Result<Option<(Vec2, Vec2)>, NativeSnapshotError>
        {
            let Some(&id) = squad.members.first() else { return Ok(None) };
            let ship = scene.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.entity_id == id => Some(ship),
                _ => None,
            }).ok_or(invalid("campaign destination anchor ship is missing"))?;
            let offset = scene.source_formation.get(&id)
                .ok_or(invalid("campaign destination anchor lacks formation"))?.offset;
            Ok(Some((ship.motion.position, offset)))
        };
        let squad = &self.source_squads[index];
        if let Some(anchor) = anchor(self, squad)? { return Ok(anchor); }
        if let Some(saved) = squad.saved_squad_id {
            if let Some(original) = source.source_squads.iter().find(|squad|
                squad.side == side && squad.saved_squad_id == Some(saved))
            {
                if let Some(anchor) = anchor(source, original)? { return Ok(anchor); }
            }
        }
        let home = self.starting_positions
            .ok_or(invalid("vacant new SavedSquad lacks authored Stage home"))?;
        Ok((home[(side - 1) as usize], Vec2::ZERO))
    }

    pub fn set_campaign_casualty_refill_slots(
        &mut self, refills: impl Iterator<Item = (i64, i64, i64, Option<[f32; 2]>, bool)>,
    ) {
        self.campaign_casualty_refill_slots = refills.map(|(ship, squad, casualty, offset, reposition_existing)|
            ((ship, squad), NativeCampaignCasualtyRefill {
                casualty, offset, reposition_existing, replacement_entity: None,
            }))
            .collect();
    }

    pub fn campaign_casualty_refill_placed(&self, ship: i64, squad: i64, casualty: i64) -> bool {
        self.campaign_casualty_refill_slots.get(&(ship, squad)).is_some_and(|slot|
            slot.casualty == casualty && slot.replacement_entity.is_some())
    }

    /// Check changed hulls and their free complements at the final pose,
    /// after saved formation offsets and translations have been applied.
    pub fn validate_campaign_casualty_refill_terrain(
        &self, assets: &NativeSceneAssets,
        refills: impl Iterator<Item = (i64, i64, i64)>,
    ) -> Result<(), NativeSnapshotError> {
        let replacements = refills.filter_map(|(ship, squad, casualty)|
            self.campaign_casualty_refill_slots.get(&(ship, squad))
                .filter(|slot| slot.casualty == casualty)?.replacement_entity)
            .collect::<HashSet<_>>();
        if replacements.is_empty() { return Ok(()); }
        self.validate_campaign_ship_terrain(assets, self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if replacements.contains(&ship.entity_id) ||
                Self::authored_carrier_parent(ship).is_some_and(|id| replacements.contains(&id)) =>
                    Some(ship),
            _ => None,
        }))
    }

    /// Validate a proposed edit against the previous effective layout.
    /// An unchanged legacy position does not become an obstacle error
    /// simply because the player opens or edits another part of a squad.
    pub fn validate_campaign_formation_terrain(
        &self, previous: &Self, assets: &NativeSceneAssets,
    ) -> Result<(), NativeSnapshotError> {
        let previous_positions = previous.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship.motion.position)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        self.validate_campaign_ship_terrain(assets, self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if
                previous_positions.get(&ship.entity_id) != Some(&ship.motion.position) => Some(ship),
            _ => None,
        }))
    }

    fn validate_campaign_ship_terrain<'a>(
        &self, assets: &NativeSceneAssets, ships: impl Iterator<Item = &'a NativeAuthoredShip>,
    ) -> Result<(), NativeSnapshotError> {
        let mut ships = ships.filter(|ship| !ship.vitals.is_dead()).peekable();
        if ships.peek().is_none() { return Ok(()); }
        let obstacles = self.deployment_obstacles(assets)?;
        if obstacles.is_empty() { return Ok(()); }
        for ship in ships {
            let asset = assets.ship_catalog().by_type(ship.ship_type)
                .ok_or(NativeSnapshotError::InvalidShip(ship.entity_id))?;
            let hull = asset.spawn_physics_body(ship.entity_id, ship.motion.clone())
                .map_err(|_| NativeSnapshotError::InvalidShip(ship.entity_id))?;
            if let Some(obstacle) = obstacles.iter().find(|obstacle| obstacle.primary_overlaps_ship(&hull)) {
                return Err(NativeSnapshotError::CampaignTerrainOverlap {
                    ship_id: ship.entity_id, obstacle_id: obstacle.id,
                });
            }
        }
        Ok(())
    }

    fn mark_campaign_casualty_refill(&mut self, ship: i64, owner: usize, casualty: i64, entity: i64) {
        if let Some(slot) = self.source_squads[owner].saved_squad_id
            .and_then(|squad| self.campaign_casualty_refill_slots.get_mut(&(ship, squad)))
            .filter(|slot| slot.casualty == casualty)
        {
            slot.replacement_entity = Some(entity);
        }
    }

    fn campaign_casualty_refill_slot(
        &self, fleet_ship_id: i64, owner: usize, ship_type: u8, permanently_lost: &HashSet<i64>,
        (anchor_position, anchor_offset): (Vec2, Vec2),
    ) -> Option<(i64, Vec2, Vec2)> {
        let squad = &self.source_squads[owner];
        let &NativeCampaignCasualtyRefill { casualty, offset, .. } =
            self.campaign_casualty_refill_slots.get(&(fleet_ship_id, squad.saved_squad_id?))?;
        if !permanently_lost.contains(&casualty) { return None; }
        self.entities.iter().find_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.ship_type == ship_type &&
                ship.fleet_ship_id == Some(casualty) && squad.members.contains(&ship.entity_id) &&
                self.fleet.get(ship.entity_id).is_some_and(|hull| hull.has_persistent_fleet_value) =>
            {
                Some((casualty, ship.motion.position, self.authored_formation_offset(ship.entity_id)?))
            }
            _ => None,
        }).or_else(|| {
            let [x, y] = offset?;
            let slot = Vec2::new(x, y);
            Some((casualty, anchor_position + (slot - anchor_offset), slot))
        })
    }

    fn campaign_position_allowed(&self, anchor: Vec2, position: Vec2, radius: f32) -> bool {
        // Captured reinforcement waves may deliberately begin outside the
        // playable bounds, with their actual entry route owned by Level.
        // Do not silently move such a squad back to the faction home.
        let off_map = anchor.x < self.bounds.min.x || anchor.x > self.bounds.max.x ||
            anchor.y < self.bounds.min.y || anchor.y > self.bounds.max.y;
        position.is_finite() && radius.is_finite() &&
            (off_map || (position.x - radius >= self.bounds.min.x &&
                position.x + radius <= self.bounds.max.x &&
                position.y - radius >= self.bounds.min.y &&
                position.y + radius <= self.bounds.max.y))
    }

    /// Instantiate purchased persistent hulls from a genuine native game
    /// scene template before constructing the common physics/game Level.
    /// A source type provides its collider, turret mounts, sight, movement
    /// and perception; no alternate training or gameplay constructor is
    /// needed. This is setup-only, never in the simulation hot path.
    /// Shared authoritative source-hull prototype for a purchased or
    /// reserved FleetShip. This is not an extra gameplay implementation:
    /// it uses the original collision, weapon, movement and Carrier data.
    fn campaign_source_ship_template(
        &self, player_side: i32, ship_type: u8,
    ) -> Option<NativeAuthoredShip> {
        self.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship)
                    if ship.side == player_side &&
                        ship.ship_type == ship_type &&
                        ship.fleet_ship_id.is_some() &&
                        ship.policy.is_none() && !ship.motion.is_policy_controlled &&
                        ship.drone_carrier_id.is_none() &&
                        !matches!(&ship.special,
                            Some(NativeAuthoredShipSpecial::Striker { carrier, .. })
                            if carrier.carrier_id.is_some()) &&
                        self.fleet.get(ship.entity_id)
                            .is_some_and(|value| value.has_persistent_fleet_value) &&
                        (ship.ship_type != 5 || self
                            .campaign_carrier_groups(ship.entity_id, player_side).is_some()) &&
                        !ship.motion.is_moving && !ship.motion.has_target_coordinates &&
                        ship.motion.body_velocity.length_squared() == 0.0 &&
                        ship.vitals.health() == ship.vitals.max_health() &&
                        ship.vitals.mined_cargo() == 0 =>
                    Some(ship.clone()),
                _ => None,
            }).or_else(|| self.fleet_templates.iter().find(|entry|
                entry.ship.side == player_side &&
                entry.ship.ship_type == ship_type &&
                // A reserved Carrier hull must include its complete
                // source-authored free child formations.
                (entry.ship.ship_type != 5 || self
                    .campaign_carrier_groups(entry.ship.entity_id, player_side).is_some()) &&
                entry.ship.policy.is_none() &&
                Self::authored_carrier_parent(&entry.ship).is_none() &&
                !entry.ship.motion.is_policy_controlled &&
                !entry.ship.motion.is_moving &&
                !entry.ship.motion.has_target_coordinates &&
                entry.ship.motion.body_velocity.length_squared() == 0.0 &&
                entry.ship.vitals.health() == entry.ship.vitals.max_health() &&
                entry.ship.vitals.mined_cargo() == 0
            ).map(|entry| entry.ship.clone()))
    }

    /// Materialize only persistent reserves explicitly selected by source
    /// campaign plans. The canonical live hull supplies its complete native
    /// physics/weapon contract; the saved roster supplies FleetShip identity,
    /// health and formation. Reinforcement staging removes these hulls from
    /// the initial World and admits them through the normal wave scheduler.
    fn materialize_saved_squad_reinforcements(
        &mut self,
        plans: &mut [crate::reinforcements::NativeReinforcementPlan],
    ) -> Result<(), NativeSnapshotError> {
        if plans.iter().all(|plan| plan.saved_squad_ids.is_empty()) {
            return Ok(());
        }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if self.schema_version < 70 {
            for plan in plans {
                for saved_id in std::mem::take(&mut plan.saved_squad_ids) {
                    let squad = self.source_squads.iter().find(|squad|
                        squad.saved_squad_id == Some(saved_id) &&
                            squad.saved_squad_is_loaded_into_level != Some(true) &&
                            !squad.members.is_empty()
                    ).ok_or(invalid("legacy reinforcement SavedSquad is absent from the live source scene"))?;
                    plan.squad_item_ids.push(squad.item_id);
                }
            }
            return Ok(());
        }
        let mut next_id = self.source_pool_item_count
            .ok_or(NativeSnapshotError::InvalidSourcePoolFrontier)?;
        let source_high_water = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some(ship.entity_id.max(
                ship.special_weapon.map_or(0, |weapon| weapon.weapon_id),
            )),
            _ => None,
        }).chain(self.fleet_templates.iter().map(|entry|
            entry.ship.entity_id.max(entry.ship.special_weapon
                .map_or(0, |weapon| weapon.weapon_id)),
        )).max().unwrap_or(0);
        next_id = next_id.max(source_high_water.checked_add(1)
            .ok_or(NativeSnapshotError::InvalidSourcePoolFrontier)?);
        let mut selected = HashSet::new();
        for plan in plans {
            for saved_id in std::mem::take(&mut plan.saved_squad_ids) {
                if saved_id <= 0 || !selected.insert(saved_id) {
                    return Err(invalid("reinforcement SavedSquad IDs must be positive and unique"));
                }
                let roster = self.saved_squad_roster.iter()
                    .find(|squad| squad.saved_squad_id == saved_id)
                    .cloned()
                    .ok_or(invalid("reinforcement SavedSquad is absent from the source roster"))?;
                if roster.is_loaded_into_level {
                    return Err(invalid("reinforcement SavedSquad is already loaded into the Level"));
                }
                if let Some(existing) = self.source_squads.iter().find(|squad|
                    squad.saved_squad_id == Some(saved_id)
                ) {
                    if existing.saved_squad_is_loaded_into_level == Some(false) &&
                        !existing.members.is_empty()
                    {
                        plan.squad_item_ids.push(existing.item_id);
                        continue;
                    }
                    return Err(invalid("unloaded reinforcement SavedSquad has an invalid live source record"));
                }
                let live_members = roster.ships.iter()
                    .filter(|ship| !ship.is_dead)
                    .copied()
                    .collect::<Vec<_>>();
                if live_members.is_empty() { continue; }
                let carrier_members = live_members.iter()
                    .filter(|ship| ship.ship_type == 5).collect::<Vec<_>>();
                if carrier_members.len() > 1 || live_members.iter()
                    .any(|ship| matches!(ship.ship_type, 8 | 19))
                {
                    return Err(invalid("Saved reinforcement has an ambiguous Carrier family"));
                }
                let owner_template = self.source_squads.iter()
                    .find(|squad| squad.side == roster.side && !squad.is_minion_squad &&
                        squad.mother_squad_item_id.is_none() && squad.is_carrier_squad != Some(true))
                    .cloned()
                    .ok_or(invalid("reserve reinforcement needs a source squad authority template"))?;
                let mut ships = Vec::with_capacity(live_members.len());
                let mut carrier_groups = Vec::new();
                let mut carrier_source_position = None;
                let mut carrier_saved_offset = None;
                let mut carrier_source_offset = None;
                for member in live_members {
                    let template = self.campaign_source_ship_template(
                        roster.side, member.ship_type,
                    ).ok_or(invalid("reserve reinforcement lacks its source hull type"))?;
                    if member.ship_type == 5 {
                        carrier_source_position = Some(template.motion.position);
                        carrier_saved_offset = Some(member.offset);
                        carrier_source_offset = self.source_formation.get(&template.entity_id)
                            .map(|formation| formation.offset)
                            .or_else(|| self.fleet_templates.iter()
                                .find(|entry| entry.ship.entity_id == template.entity_id)
                                .map(|entry| entry.formation.offset));
                        carrier_groups = self.campaign_carrier_groups(
                            template.entity_id, roster.side,
                        ).ok_or(invalid("Carrier reserve lacks its source child squads"))?;
                    }
                    let perception = self.authored_ship_perceptions
                        .get(&template.entity_id).copied()
                        .or_else(|| self.fleet_templates.iter()
                            .find(|entry| entry.ship.entity_id == template.entity_id)
                            .map(|entry| entry.perception))
                        .ok_or(invalid("reserve hull lacks source perception"))?;
                    let vision = self.source_vision.get(&template.entity_id).copied()
                        .or_else(|| self.fleet_templates.iter()
                            .find(|entry| entry.ship.entity_id == template.entity_id)
                            .map(|entry| entry.vision))
                        .ok_or(invalid("reserve hull lacks source vision"))?;
                    let mut formation = self.source_formation.get(&template.entity_id).copied()
                        .or_else(|| self.fleet_templates.iter()
                            .find(|entry| entry.ship.entity_id == template.entity_id)
                            .map(|entry| entry.formation))
                        .ok_or(invalid("reserve hull lacks source formation"))?;
                    formation.offset = member.offset;
                    let entity_id = next_id;
                    next_id = next_id.checked_add(1)
                        .filter(|&id| id < i64::MAX)
                        .ok_or(invalid("reserve reinforcement source identities exhausted"))?;
                    let mut ship = template;
                    ship.entity_id = entity_id;
                    ship.side = roster.side;
                    // Unity keeps zero/negative FleetShip IDs in SavedSquad
                    // data, but its physical exporter marks only IDs > 0 as
                    // persistent FleetShips. Preserve those hulls in the
                    // reinforcement while omitting their nonpersistent ID.
                    let persistent_fleet = member.fleet_ship_id > 0;
                    ship.fleet_ship_id = persistent_fleet.then_some(member.fleet_ship_id);
                    ship.motion.position = Vec2::ZERO;
                    ship.motion.current_speed = ship.motion.base_speed;
                    ship.motion.user_controlled = owner_template.player_permissions.user_controlled;
                    ship.vitals = ShipVitals::new(
                        member.health, member.max_health, ship.vitals.max_tsv(), 0,
                    ).map_err(NativeSnapshotError::Combat)?;
                    ship.initial_move_order = None;
                    ship.policy = None;
                    ship.drone_carrier_id = None;
                    ship.cease_fire = owner_template.cease_fire.unwrap_or(false);
                    if let Some(weapon) = &mut ship.special_weapon {
                        weapon.weapon_id = next_id;
                        next_id = next_id.checked_add(1)
                            .filter(|&id| id < i64::MAX)
                            .ok_or(invalid("reserve weapon identities exhausted"))?;
                    }
                    if let Some(rank) = &mut ship.weapon_rank_source {
                        rank.stats.ship_id = entity_id;
                        rank.stats.last_killed = 0;
                        rank.stats.fleet_damage_done = 0;
                        rank.fleet_owner_ship_id = entity_id;
                    }
                    self.fleet.register_spawned_ship(NativeFleetShipValue {
                        ship_id: entity_id,
                        has_persistent_fleet_value: persistent_fleet,
                        minerals_mined_this_level: 0,
                    }).map_err(NativeSnapshotError::Fleet)?;
                    self.authored_ship_perceptions.insert(entity_id, perception);
                    self.source_vision.insert(entity_id, vision);
                    self.source_formation.insert(entity_id, formation);
                    self.entities.push(NativeAuthoredEntity::Ship(ship.clone()));
                    ships.push(ship);
                }
                let item_id = next_id;
                next_id = next_id.checked_add(1)
                    .filter(|&id| id < i64::MAX)
                    .ok_or(invalid("reinforcement squad identities exhausted"))?;
                let mut owner = owner_template;
                owner.saved_squad_id = Some(saved_id);
                owner.saved_squad_is_loaded_into_level = Some(false);
                owner.name = roster.name.clone();
                owner.item_id = item_id;
                owner.side = roster.side;
                owner.members = ships.iter().map(|ship| ship.entity_id).collect();
                owner.shooting = roster.shooting;
                owner.should_chase = roster.should_chase;
                owner.cease_fire = Some(roster.cease_fire);
                owner.custom_color_rgb = roster.custom_color_rgb;
                owner.matching_speed = if roster.is_matching_speed {
                    ships.iter().map(|ship| ship.motion.base_speed)
                        .reduce(f32::min)
                } else { None };
                owner.is_minion_squad = false;
                owner.is_carrier_squad = Some(false);
                owner.mother_squad_item_id = None;
                owner.queen_id = None;
                owner.queen_wave_sequence = None;
                owner.hotkey_number = None;
                owner.initial_move_command = None;
                owner.initial_aggressive_command = None;
                owner.initial_circle_command = None;
                owner.initial_friendly_command = None;
                owner.initial_charge_command = None;
                owner.initial_bombing_command = None;
                owner.initial_mining_command = None;
                owner.initial_patrol_command = None;
                owner.initial_hold_command = None;
                owner.initial_scouting_command = None;
                owner.initial_heal_command = None;
                owner.initial_full_retreat_command = None;
                owner.initial_swipe_command = None;
                owner.initial_in_and_out_command = None;
                owner.initial_retreat_command = None;
                plan.squad_item_ids.push(item_id);
                let owner_index = self.source_squads.len();
                self.source_squads.push(owner);
                for (source_child_squad, children) in carrier_groups {
                    let child_item_id = next_id;
                    next_id = next_id.checked_add(1)
                        .filter(|&id| id < i64::MAX)
                        .ok_or(invalid("Carrier reinforcement squad identities exhausted"))?;
                    let parent_ship = ships.first().filter(|ship| ship.ship_type == 5)
                        .ok_or(invalid("Carrier reinforcement parent is absent"))?;
                    let mut child_owner = source_child_squad;
                    child_owner.saved_squad_id = None;
                    child_owner.saved_squad_is_loaded_into_level = None;
                    child_owner.item_id = child_item_id;
                    child_owner.side = roster.side;
                    child_owner.members.clear();
                    child_owner.is_minion_squad = false;
                    child_owner.is_carrier_squad = Some(true);
                    child_owner.mother_squad_item_id = None;
                    child_owner.queen_id = None;
                    child_owner.queen_wave_sequence = None;
                    let parent_permissions = self.source_squads[owner_index].player_permissions;
                    let parent_hivemind = self.source_squads[owner_index].hivemind.clone()
                        .map(|mut source| { source.immobile = false; source });
                    child_owner.player_permissions = parent_permissions;
                    child_owner.hivemind = parent_hivemind;
                    child_owner.shooting = self.source_squads[owner_index].shooting;
                    child_owner.should_chase = self.source_squads[owner_index].should_chase;
                    child_owner.cease_fire = self.source_squads[owner_index].cease_fire;
                    child_owner.custom_color_rgb = self.source_squads[owner_index].custom_color_rgb;
                    child_owner.matching_speed = if roster.is_matching_speed {
                        children.iter().map(|ship| ship.motion.base_speed)
                            .reduce(f32::min)
                    } else { None };
                    let child_owner_index = self.source_squads.len();
                    self.source_squads.push(child_owner);
                    for child_template in children {
                        let source_id = child_template.entity_id;
                        let mut child = child_template;
                        child.entity_id = next_id;
                        next_id = next_id.checked_add(1)
                            .filter(|&id| id < i64::MAX)
                            .ok_or(invalid("Carrier reinforcement ship identities exhausted"))?;
                        child.side = roster.side;
                        child.fleet_ship_id = Some(parent_ship.fleet_ship_id
                            .ok_or(invalid("Carrier reinforcement lacks FleetShip identity"))?);
                        child.motion.position = parent_ship.motion.position +
                            (child.motion.position - carrier_source_position
                                .ok_or(invalid("Carrier source position is absent"))?);
                        child.motion.user_controlled = parent_permissions.user_controlled;
                        match child.ship_type {
                            8 => child.drone_carrier_id = Some(parent_ship.entity_id),
                            19 => match &mut child.special {
                                Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) =>
                                    carrier.carrier_id = Some(parent_ship.entity_id),
                                _ => return Err(invalid("Carrier Striker lacks its source contract")),
                            },
                            _ => return Err(invalid("Carrier child has an invalid source type")),
                        }
                        if let Some(weapon) = &mut child.special_weapon {
                            weapon.weapon_id = next_id;
                            next_id = next_id.checked_add(1)
                                .filter(|&id| id < i64::MAX)
                                .ok_or(invalid("Carrier reinforcement weapon identities exhausted"))?;
                        }
                        if let Some(rank) = &mut child.weapon_rank_source {
                            rank.stats.ship_id = child.entity_id;
                            rank.stats.last_killed = 0;
                            rank.stats.fleet_damage_done = 0;
                            rank.fleet_owner_ship_id = parent_ship.entity_id;
                        }
                        let perception = self.authored_ship_perceptions.get(&source_id).copied()
                            .or_else(|| self.fleet_templates.iter()
                                .find(|entry| entry.ship.entity_id == source_id)
                                .map(|entry| entry.perception))
                            .ok_or(invalid("Carrier reinforcement child lacks source perception"))?;
                        let vision = self.source_vision.get(&source_id).copied()
                            .or_else(|| self.fleet_templates.iter()
                                .find(|entry| entry.ship.entity_id == source_id)
                                .map(|entry| entry.vision))
                            .ok_or(invalid("Carrier reinforcement child lacks source vision"))?;
                        let mut formation = self.source_formation.get(&source_id).copied()
                            .or_else(|| self.fleet_templates.iter()
                                .find(|entry| entry.ship.entity_id == source_id)
                                .map(|entry| entry.formation))
                            .ok_or(invalid("Carrier reinforcement child lacks source formation"))?;
                        formation.offset += carrier_saved_offset
                            .ok_or(invalid("Carrier saved formation is absent"))? -
                            carrier_source_offset
                                .ok_or(invalid("Carrier source formation is absent"))?;
                        self.fleet.register_spawned_ship(NativeFleetShipValue {
                            ship_id: child.entity_id,
                            has_persistent_fleet_value: false,
                            minerals_mined_this_level: 0,
                        }).map_err(NativeSnapshotError::Fleet)?;
                        self.authored_ship_perceptions.insert(child.entity_id, perception);
                        self.source_vision.insert(child.entity_id, vision);
                        self.source_formation.insert(child.entity_id, formation);
                        self.source_squads[child_owner_index].members.push(child.entity_id);
                        self.entities.push(NativeAuthoredEntity::Ship(child));
                    }
                    plan.squad_item_ids.push(child_item_id);
                }
            }
        }
        self.source_pool_item_count = Some(next_id);
        Ok(())
    }

    /// An unassigned campaign reward is only a persistent fleet identity.
    /// Validate its cost against the original complete hull before recording
    /// it; no phantom actor is constructed in the active CombatWorld.
    pub fn campaign_reserve_class_tsv(
        &self, player_side: i32, ship_type: u8,
    ) -> Option<u64> {
        let ship = self.campaign_source_ship_template(player_side, ship_type)?;
        u64::try_from(ship.vitals.tsv()).ok().filter(|value| *value > 0)
    }

    pub fn install_purchased_ships(
        &mut self, source_archetypes: &Self, player_side: i32,
        purchases: &[NativePurchasedShip], permanently_lost: &HashSet<i64>,
        exact_assets: Option<&NativeSceneAssets>,
    ) -> Result<usize, NativeSnapshotError> {
        if purchases.is_empty() { return Ok(0); }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(player_side, 1 | 2) ||
            !self.allows_campaign_fleet_edit(player_side)
        {
            return Err(invalid("purchased ships require an ordinary native game Level"));
        }
        let obstacles = exact_assets.map(|assets| self.deployment_obstacles(assets)).transpose()?;
        // Reserve original identities even when the corresponding hull
        // has been moved into the career reserve before this installation.
        let mut used_fleet = self.entities.iter()
            .chain(source_archetypes.entities.iter())
            .filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.fleet_ship_id,
            _ => None,
        }).collect::<HashSet<_>>();
        // Special Bomb/Charge weapons own distinct physical contact IDs.
        // Reserve above both entity IDs and authored weapon IDs so the
        // normal CombatWorld identity authority cannot collide with a
        // copied specialist when setting up future projectiles/minions.
        let ship_high_water = |ship: &NativeAuthoredShip| ship.entity_id.max(
            ship.special_weapon.map_or(0, |weapon| weapon.weapon_id));
        let mut next_entity = self.entities.iter()
            .chain(source_archetypes.entities.iter())
            .map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) => ship_high_water(ship),
                _ => entity.entity_id(),
            })
            .chain(source_archetypes.fleet_templates.iter().map(|entry|
                ship_high_water(&entry.ship)))
            .max().unwrap_or(0);
        let mut filled_casualty_slots = HashSet::new();
        let mut prioritized = Vec::new();
        let purchases = if self.campaign_casualty_refill_slots.is_empty() {
            purchases
        } else {
            prioritized.extend_from_slice(purchases);
            prioritized.sort_by_key(|purchase| !self.campaign_casualty_refill_slots
                .contains_key(&(purchase.fleet_ship_id, purchase.saved_squad_id)));
            prioritized.as_slice()
        };
        for purchase in purchases {
            if purchase.fleet_ship_id <= 0 || purchase.saved_squad_id <= 0 ||
                purchase.price_tsv == 0 ||
                !used_fleet.insert(purchase.fleet_ship_id)
            {
                return Err(invalid("invalid or duplicate purchased FleetShip identity"));
            }
            let owner = self.source_squads.iter().position(|squad|
                squad.saved_squad_id == Some(purchase.saved_squad_id) &&
                squad.side == player_side && squad.player_permissions.user_controlled
            ).ok_or(invalid("purchased FleetShip requires its authored player SavedSquad"))?;
            let (anchor_position, anchor_offset) =
                self.campaign_squad_anchor(source_archetypes, owner, player_side)?;
            // Purchase definitions belong to the immutable authored
            // scene. A valid previously purchased class remains available
            // when its entire original fleet is now in reserve.
            let template = source_archetypes
                .campaign_source_ship_template(player_side, purchase.ship_type)
                .ok_or(invalid("purchased type has no safe ordinary source ship prefab"))?;
            if template.vitals.tsv() <= 0 ||
                u64::try_from(template.vitals.tsv()).ok() != Some(purchase.price_tsv)
            {
                return Err(invalid("purchase price must equal the authored full-health ship TSV"));
            }
            let carrier_groups = if template.ship_type == 5 {
                source_archetypes.campaign_carrier_groups(template.entity_id, player_side)
                    .ok_or(invalid("Carrier purchase requires its authored free child squads"))?
            } else { Vec::new() };
            // Unity ReplaceDeadShipsInSquad preserves the dead
            // SquadShip.Offset when installing a matching-class
            // replacement. Prefer the exact authored casualty slot
            // rather than assigning an unrelated new formation position.
            let refill_slot = self.campaign_casualty_refill_slot(
                purchase.fleet_ship_id, owner, purchase.ship_type, permanently_lost,
                (anchor_position, anchor_offset),
            ).filter(|(id, _, _)| !filled_casualty_slots.contains(id));
            let mut casualty_slots = self.source_squads[owner].members.iter()
                .filter_map(|&id| {
                    let ship = self.entities.iter().find_map(|entity| match entity {
                        NativeAuthoredEntity::Ship(ship) if ship.entity_id == id =>
                            Some(ship),
                        _ => None,
                    })?;
                    let fleet_id = ship.fleet_ship_id?;
                    if ship.ship_type != purchase.ship_type ||
                        !permanently_lost.contains(&fleet_id) ||
                        filled_casualty_slots.contains(&fleet_id)
                    { return None; }
                    let offset = self.source_formation.get(&id)?.offset;
                    Some((fleet_id, ship.motion.position, offset))
                });
            let radius = |ship: &NativeAuthoredShip|
                ship.game_movement.half_width.max(ship.game_movement.half_height).max(1.0);
            let half_size = radius(&template);
            let spacing = half_size * 3.0;
            let family = std::iter::once(&template)
                .chain(carrier_groups.iter().flat_map(|(_, children)| children.iter()))
                .map(|ship| (ship.motion.position - template.motion.position, radius(ship)))
                .collect::<Vec<_>>();
            // Old casualties and their free children will not be deployed.
            // Ignore those physical records when choosing a replacement pose.
            let lost_parents = self.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship)
                    if self.fleet.get(ship.entity_id)
                        .is_some_and(|value| value.has_persistent_fleet_value) &&
                        ship.fleet_ship_id.is_some_and(|id| permanently_lost.contains(&id)) =>
                    Some(ship.entity_id),
                _ => None,
            }).collect::<HashSet<_>>();
            let exact = exact_assets.zip(obstacles.as_deref()).map(|(assets, obstacles)| {
                let moving = std::iter::once(&template)
                    .chain(carrier_groups.iter().flat_map(|(_, children)| children.iter()));
                let occupied = self.entities.iter().filter_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship)
                        if !lost_parents.contains(&ship.entity_id) &&
                            !Self::authored_carrier_parent(ship)
                                .is_some_and(|id| lost_parents.contains(&id)) => Some(ship),
                    _ => None,
                });
                Self::prepare_exact_fleet_placement(
                    moving, occupied, anchor_position, obstacles, assets)
            }).transpose()?;
            let clear = |candidate: Vec2| {
                if let Some(exact) = &exact {
                    return exact.fits(self, candidate - template.motion.position);
                }
                family.iter().all(|&(relative, half)| {
                    let position = candidate + relative;
                    self.campaign_position_allowed(anchor_position, position, half) &&
                        !self.entities.iter().any(|entity| match entity {
                            NativeAuthoredEntity::Ship(other)
                                if !lost_parents.contains(&other.entity_id) &&
                                    !Self::authored_carrier_parent(other)
                                        .is_some_and(|id| lost_parents.contains(&id)) =>
                            {
                                let combined = half + radius(other);
                                (other.motion.position - position).length_squared() <
                                    combined * combined
                            }
                            _ => false,
                        })
                })
            };
            let casualty_slot = refill_slot.filter(|&(_, position, _)| clear(position))
                .or_else(|| {
                    if exact.is_some() {
                        casualty_slots.find(|&(_, position, _)| clear(position))
                    } else {
                        casualty_slots.next()
                    }
                });
            let mut placement = casualty_slot.map(|(_, position, _)| position)
                .filter(|&position| clear(position));
            // Local squad-relative grid search, performed once at game
            // setup. Compare actual authored hull extents against every
            // live ship; never teleport active gameplay or simulate fake
            // ship movement in the inventory layer.
            if placement.is_none() {
                'location: for ring in 1_i32..=32 {
                for x in -ring..=ring {
                    for y in -ring..=ring {
                        if x.abs().max(y.abs()) != ring { continue; }
                        let candidate = anchor_position + Vec2::new(
                            x as f32 * spacing, y as f32 * spacing,
                        );
                        if !clear(candidate) { continue; }
                        placement = Some(candidate);
                        break 'location;
                    }
                }
                }
            }
            let position = placement.ok_or(invalid(
                "no clear authored map placement near the purchased ship's saved squad",
            ))?;
            // Keep the exact source formation slot only when the
            // replacement actually fits there.
            let casualty_slot = casualty_slot.filter(|&(_, old_position, _)|
                old_position == position);
            if let Some((id, ..)) = casualty_slot {
                filled_casualty_slots.insert(id);
            }
            let offset = casualty_slot.map_or(
                anchor_offset + (position - anchor_position),
                |(_, _, dead_offset)| dead_offset,
            );
            let parent_id = self.install_campaign_hull(
                source_archetypes, &template, &mut next_entity, owner,
                position, offset, purchase.fleet_ship_id, None,
            )?;
            if let Some((casualty, ..)) = casualty_slot {
                self.mark_campaign_casualty_refill(purchase.fleet_ship_id, owner, casualty, parent_id);
            }
            // The free complements are physical ships, but not new owned
            // FleetShips. Preserve the source type-specific squad grouping
            // and translate its authored formation with the parent.
            for (source_squad, children) in carrier_groups {
                let mut squad = source_squad;
                let next_item = self.source_squads.iter()
                    .map(|squad| squad.item_id).max().unwrap_or(0)
                    .checked_add(1).filter(|&id| id < i64::MAX)
                    .ok_or(invalid("Carrier complement squad IDs exhausted"))?;
                squad.item_id = next_item;
                squad.saved_squad_id = None;
                squad.members.clear();
                squad.hotkey_number = None;
                squad.original_squad_count = None;
                squad.is_carrier_squad = Some(true);
                // LevelConstructor creates children for the same faction
                // and command authority, with isImobile=false. An inactive
                // archetype must not erase the imported Stage's authority.
                squad.hivemind = self.source_squads[owner].hivemind.map(|mut source| {
                    source.immobile = false;
                    source
                });
                // Inactive templates carry no live input authority.
                // Admit each free child with its persistent parent's
                // actual campaign player permission.
                squad.player_permissions = self.source_squads[owner].player_permissions;
                let child_owner = self.source_squads.len();
                self.source_squads.push(squad);
                for child in children {
                    let child_offset = source_archetypes.source_formation
                        .get(&child.entity_id).copied().or_else(||
                            source_archetypes.fleet_templates.iter().find(|entry|
                                entry.ship.entity_id == child.entity_id
                            ).map(|entry| entry.formation))
                        .ok_or(invalid("Carrier complement lacks source formation"))?.offset;
                    let child_position = position +
                        (child.motion.position - template.motion.position);
                    self.install_campaign_hull(
                        source_archetypes, &child, &mut next_entity, child_owner,
                        child_position, child_offset, purchase.fleet_ship_id,
                        Some(parent_id),
                    )?;
                }
            }
        }
        Ok(purchases.len())
    }

    fn authored_carrier_parent(ship: &NativeAuthoredShip) -> Option<i64> {
        match ship.ship_type {
            8 => ship.drone_carrier_id,
            19 => match &ship.special {
                Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) => carrier.carrier_id,
                _ => None,
            },
            _ => None,
        }
    }

    /// Independent free Carrier squad -> current persistent parent squad.
    /// The source order is retained for the original LevelConstructor
    /// deployment order. No account ID or hotkey is used as a live link.
    pub fn campaign_carrier_squad_links(&self, side: i32) -> Vec<(i64, i64)> {
        let ships = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let owners = self.source_squads.iter().flat_map(|squad|
            squad.members.iter().map(move |&id| (id, squad))
        ).collect::<HashMap<_, _>>();
        self.source_squads.iter().filter_map(|squad| {
            if squad.side != side || squad.saved_squad_id.is_some() ||
                !squad.player_permissions.user_controlled
            {
                return None;
            }
            let parent = Self::authored_carrier_parent(ships.get(squad.members.first()?)?)?;
            if !squad.members.iter().all(|id|
                self.fleet.get(*id).is_some_and(|value| !value.has_persistent_fleet_value) &&
                ships.get(id).is_some_and(|ship|
                    ship.side == side && Self::authored_carrier_parent(ship) == Some(parent)))
            {
                return None;
            }
            let parent_ship = ships.get(&parent)?;
            let owner = owners.get(&parent)?;
            if parent_ship.side != side || parent_ship.ship_type != 5 ||
                !self.fleet.get(parent).is_some_and(|value| value.has_persistent_fleet_value) ||
                owner.side != side || owner.saved_squad_id.is_none() ||
                !owner.player_permissions.user_controlled
            {
                return None;
            }
            Some((squad.item_id, owner.item_id))
        }).collect()
    }

    /// An ordinary source Carrier's free complement is a set of real,
    /// independently registered single-type squads. The immutable template
    /// supplies their own physics, weapons, formation and command metadata.
    /// No training cap or guessed deck count is used for a campaign purchase.
    fn campaign_carrier_groups(&self, parent: i64, side: i32)
        -> Option<Vec<(NativeSourceSquad, Vec<NativeAuthoredShip>)>>
    {
        let reserved = self.fleet_templates.iter()
            .any(|entry| entry.ship.entity_id == parent);
        let live = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some(ship),
            _ => None,
        });
        let mut children = live.chain(self.fleet_templates.iter().map(|entry| &entry.ship))
            .filter(|ship| Self::authored_carrier_parent(ship) == Some(parent))
            .map(|ship| (ship.entity_id, ship)).collect::<HashMap<_, _>>();
        if children.is_empty() { return None; }
        // Preserve the complete child identity set while consuming members.
        // Otherwise a second source squad referencing an already consumed
        // child is silently skipped, making one physical hull own two decks.
        let original_child_ids = children.keys().copied().collect::<HashSet<_>>();
        let mut groups = Vec::new();
        let source_squads = if reserved { &self.fleet_template_squads } else { &self.source_squads };
        for squad in source_squads {
            if !squad.members.iter().any(|id| original_child_ids.contains(id)) { continue; }
            if squad.side != side || squad.saved_squad_id.is_some() ||
                squad.player_permissions.user_controlled == reserved ||
                squad.is_carrier_squad != Some(true)
            {
                return None;
            }
            let mut ships = Vec::with_capacity(squad.members.len());
            for id in &squad.members {
                let ship = children.remove(id)?;
                if ship.side != side ||
                    (!reserved && !self.fleet.get(*id)
                        .is_some_and(|value| !value.has_persistent_fleet_value)) ||
                    (reserved && !self.fleet_templates.iter()
                        .any(|entry| entry.ship.entity_id == *id)) ||
                    ship.policy.is_some() || ship.motion.is_policy_controlled ||
                    ship.motion.is_moving || ship.motion.has_target_coordinates ||
                    ship.motion.body_velocity.length_squared() != 0.0 ||
                    ship.vitals.health() != ship.vitals.max_health() ||
                    ship.vitals.mined_cargo() != 0 ||
                    ships.first().is_some_and(|first: &NativeAuthoredShip|
                        first.ship_type != ship.ship_type)
                {
                    return None;
                }
                ships.push(ship.clone());
            }
            groups.push((squad.clone(), ships));
        }
        children.is_empty().then_some(groups)
    }

    /// Clone a persistent hull or its free CarrierShip from an immutable
    /// physical source and enroll it in the normal native scene registries.
    /// Both use this same creation path; only a Carrier child shares the
    /// parent's FleetShip and weapon-ranking owner.
    fn install_campaign_hull(
        &mut self, source: &Self, template: &NativeAuthoredShip,
        next_entity: &mut i64, owner: usize, position: Vec2, offset: Vec2,
        fleet_id: i64, parent: Option<i64>,
    ) -> Result<i64, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        *next_entity = next_entity.checked_add(1)
            .filter(|&id| id < i64::MAX)
            .ok_or(invalid("purchased ship entity identities exhausted"))?;
        let id = *next_entity;
        let mut ship = template.clone();
        ship.entity_id = id;
        ship.fleet_ship_id = Some(fleet_id);
        if let Some(parent_id) = parent {
            match ship.ship_type {
                8 => ship.drone_carrier_id = Some(parent_id),
                19 => match &mut ship.special {
                    Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) =>
                        carrier.carrier_id = Some(parent_id),
                    _ => return Err(invalid("purchased Striker lacks its source carrier contract")),
                },
                _ => return Err(invalid("invalid purchased Carrier complement")),
            }
        }
        if let Some(weapon) = &mut ship.special_weapon {
            *next_entity = next_entity.checked_add(1)
                .filter(|&id| id < i64::MAX)
                .ok_or(invalid("native special weapon identities exhausted"))?;
            weapon.weapon_id = *next_entity;
        }
        ship.motion.position = position;
        ship.motion.current_speed = ship.motion.base_speed;
        ship.motion.user_controlled = self.source_squads[owner]
            .player_permissions.user_controlled;
        ship.cease_fire = self.source_squads[owner].cease_fire.unwrap_or(template.cease_fire);
        if let Some(bounds) = &mut ship.target_geometry { bounds.bounds_latched = false; }
        if let Some(activity) = &mut ship.combat_activity { activity.elapsed_seconds = None; }
        if let Some(rank) = &mut ship.weapon_rank_source {
            rank.stats.ship_id = id;
            rank.stats.last_killed = 0;
            rank.stats.fleet_damage_done = 0;
            rank.fleet_owner_ship_id = parent.unwrap_or(id);
        }
        let source_id = template.entity_id;
        let reserved = source.fleet_templates.iter()
            .find(|entry| entry.ship.entity_id == source_id);
        let mut perception = source.authored_ship_perceptions.get(&source_id)
            .copied().or_else(|| reserved.map(|entry| entry.perception))
            .ok_or(invalid("purchased hull lacks authored perception"))?;
        perception.minerals_mined_this_level = 0;
        if let Some(message) = &mut perception.allied_communication { *message = [0.0; 4]; }
        let vision = source.source_vision.get(&source_id)
            .copied().or_else(|| reserved.map(|entry| entry.vision))
            .ok_or(invalid("purchased hull lacks authored vision"))?;
        let mut formation = source.source_formation.get(&source_id)
            .copied().or_else(|| reserved.map(|entry| entry.formation))
            .ok_or(invalid("purchased hull lacks authored formation"))?;
        formation.offset = offset;
        self.fleet.register_spawned_ship(NativeFleetShipValue {
            ship_id: id, has_persistent_fleet_value: parent.is_none(),
            minerals_mined_this_level: 0,
        }).map_err(NativeSnapshotError::Fleet)?;
        self.authored_ship_perceptions.insert(id, perception);
        self.source_vision.insert(id, vision);
        self.source_formation.insert(id, formation);
        self.entities.push(NativeAuthoredEntity::Ship(ship));
        self.source_squads[owner].members.push(id);
        Ok(id)
    }

    /// Resolve a complete, source-authenticated carrier family. A dependent
    /// Striker or Drone does not own an independent saved-squad assignment:
    /// the original parent FleetShip owns its deployment. Keep source entity
    /// IDs and explicit carrier references unchanged across the move.
    ///
    /// Independent child squads remain independent on reassignment. Only
    /// the owning persistent hull changes SavedSquad; the free complements
    /// follow its placement and are removed together when it enters reserve.
    /// Reject ambiguous or active-policy ownership at scene construction.
    fn movable_authored_family(&self, side: i32, parent_id: i64) -> Option<Vec<i64>> {
        let parent = self.entities.iter().find_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.entity_id == parent_id =>
                Some(ship),
            _ => None,
        })?;
        let stationary = |ship: &crate::scene_builder::NativeAuthoredShip| {
            ship.side == side && ship.policy.is_none() &&
            !ship.motion.is_policy_controlled &&
            !ship.motion.is_moving && !ship.motion.has_target_coordinates &&
            ship.motion.body_velocity.length_squared() == 0.0
        };
        if !stationary(parent) || parent.fleet_ship_id.is_none() ||
            !self.fleet.get(parent_id)
                .is_some_and(|record| record.has_persistent_fleet_value) ||
            parent.drone_carrier_id.is_some() ||
            matches!(&parent.special,
                Some(NativeAuthoredShipSpecial::Striker { carrier, .. })
                if carrier.carrier_id.is_some())
        {
            return None;
        }
        let owner = self.source_squads.iter().find(|squad|
            squad.side == side && squad.player_permissions.user_controlled &&
            squad.saved_squad_id.is_some() && squad.members.contains(&parent_id)
        )?;
        let attached_to = |ship: &crate::scene_builder::NativeAuthoredShip, id: i64| {
            ship.drone_carrier_id == Some(id) ||
            matches!(&ship.special,
                Some(NativeAuthoredShipSpecial::Striker { carrier, .. })
                if carrier.carrier_id == Some(id))
        };
        let mut family = vec![parent_id];
        for entity in &self.entities {
            if let NativeAuthoredEntity::Ship(ship) = entity {
                if ship.entity_id != parent_id && attached_to(ship, parent_id) {
                    if !stationary(ship) || !matches!(ship.ship_type, 8 | 19) ||
                        !self.fleet.get(ship.entity_id)
                            .is_some_and(|value| !value.has_persistent_fleet_value)
                    {
                        return None;
                    }
                    let mut child_owners = self.source_squads.iter().filter(|squad|
                        squad.members.contains(&ship.entity_id));
                    let child_owner = child_owners.next()?;
                    if child_owners.next().is_some() || child_owner.side != side ||
                        !child_owner.player_permissions.user_controlled ||
                        (child_owner.item_id != owner.item_id &&
                            child_owner.saved_squad_id.is_some())
                    {
                        return None;
                    }
                    family.push(ship.entity_id);
                }
            }
        }
        // Independent complements must actually belong to this carrier,
        // not share one command owner with another Carrier's family.
        for squad in &self.source_squads {
            if squad.item_id != owner.item_id &&
                squad.members.iter().any(|id| family.contains(id)) &&
                !squad.members.iter().all(|id| family.contains(id))
            {
                return None;
            }
        }
        // A nested carrier graph cannot be moved as a partial family. The
        // authoritative parenting/command contracts must remain complete.
        for &child_id in family.iter().skip(1) {
            if self.entities.iter().any(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.entity_id != child_id =>
                    attached_to(ship, child_id),
                _ => false,
            }) {
                return None;
            }
        }
        Some(family)
    }

    /// Eligibility used by both the actual fleet-edit operation and the
    /// native game menu; never advertise a carrier that cannot be moved.
    pub fn can_reassign_authored_ship(&self, side: i32, entity_id: i64) -> bool {
        self.movable_authored_family(side, entity_id).is_some()
    }

    /// Restore saved original FleetShip assignments before building the
    /// shared CombatWorld. Parent-child families move atomically: physics
    /// placement, formation and squad command ownership change together;
    /// original carrier IDs and special-weapon source inputs do not.
    pub fn apply_authored_fleet_roster(
        &mut self, source_archetypes: &Self, side: i32,
        assignments: &[(i64, i64, i64)], permanently_lost: &HashSet<i64>,
        exact_assets: Option<&NativeSceneAssets>,
    ) -> Result<usize, NativeSnapshotError> {
        if assignments.is_empty() { return Ok(0); }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) ||
            !self.allows_campaign_fleet_edit(side)
        {
            return Err(invalid("saved roster reassignment requires a native gameplay Level"));
        }
        let lost_parents = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship)
                if self.fleet.get(ship.entity_id)
                    .is_some_and(|value| value.has_persistent_fleet_value) &&
                    ship.fleet_ship_id.is_some_and(|id| permanently_lost.contains(&id)) =>
                Some(ship.entity_id),
            _ => None,
        }).collect::<HashSet<_>>();
        let mut obstacles = None;
        let mut seen_fleet = HashSet::new();
        let mut touched_entities = HashSet::new();
        let mut changes = 0_usize;
        for &(fleet_id, original_id, current_id) in assignments {
            if fleet_id <= 0 || original_id <= 0 || current_id < 0 ||
                !seen_fleet.insert(fleet_id)
            {
                return Err(invalid("invalid original FleetShip reassignment"));
            }
            let parent = self.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship)
                    if ship.fleet_ship_id == Some(fleet_id) &&
                        self.fleet.get(ship.entity_id)
                            .is_some_and(|value| value.has_persistent_fleet_value) =>
                    Some((ship.side, ship.entity_id, ship.ship_type)),
                _ => None,
            });
            let Some((source_side, parent_id, ship_type)) = parent else {
                // A FleetShip introduced in a later authored mission has no
                // physical body in an earlier, replayable Stage. Retain the
                // durable account assignment, but do not manufacture its
                // ship or squad in that earlier game's original roster.
                continue;
            };
            if source_side != side {
                return Err(invalid("saved FleetShip belongs to a different campaign faction"));
            }
            // The saved initial squad is the provenance of the player's
            // first edit, not an immutable squad binding in every authored
            // mission variant. A later victory route can give the SAME
            // persistent FleetShip a different starting source squad.
            // Always resolve its physical owner from this route's scene.
            let mut owners = self.source_squads.iter().enumerate()
                .filter(|(_, squad)| squad.side == side &&
                    squad.members.contains(&parent_id));
            let (old_index, initial_owner) = owners.next().ok_or(
                invalid("original FleetShip has no squad on this campaign route"))?;
            if owners.next().is_some() ||
                initial_owner.saved_squad_id.is_none() ||
                !initial_owner.player_permissions.user_controlled
            {
                return Err(invalid("original FleetShip has ambiguous or unauthorized player ownership"));
            }
            let source_squad_id = initial_owner.saved_squad_id
                .expect("validated original player SavedSquad");
            let already_in_destination = source_squad_id == current_id;
            if already_in_destination && !self.campaign_casualty_refill_slots
                .get(&(fleet_id, current_id)).is_some_and(|refill|
                    refill.reposition_existing && permanently_lost.contains(&refill.casualty))
            {
                continue;
            }
            let family = match self.movable_authored_family(side, parent_id) {
                Some(family) => family,
                None if already_in_destination => continue,
                None => return Err(invalid(
                    "FleetShip family has active policy, movement, or cross-squad carrier dependencies",
                )),
            };
            if family.iter().any(|id| !touched_entities.insert(*id)) {
                return Err(invalid("overlapping saved FleetShip family assignments"));
            }
            // Only members of the old persistent squad enter the new
            // persistent squad. Independent complements retain their
            // original source ItemIds and squad-relative formation offsets.
            let transferred_members = self.source_squads[old_index].members.iter()
                .copied().filter(|id| family.contains(id)).collect::<Vec<_>>();
            let family_positions = family.iter().map(|&id| {
                self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == id =>
                        Some((id, ship.motion.position,
                            ship.game_movement.half_width.max(
                                ship.game_movement.half_height).max(1.0))),
                    _ => None,
                })
            }).collect::<Option<Vec<_>>>()
                .ok_or(invalid("original family contains an unknown ship"))?;
            let parent_position = family_positions[0].1;
            let destination = if current_id == 0 { None } else {
                Some(self.source_squads.iter().position(|squad|
                    squad.saved_squad_id == Some(current_id) &&
                    squad.side == side && squad.player_permissions.user_controlled
                ).ok_or(invalid("destination SavedSquad has no available anchor"))?)
            };
            if let Some(index) = destination {
                let (anchor_position, anchor_offset) =
                    self.campaign_squad_anchor(source_archetypes, index, side)?;
                let cease_fire = self.source_squads[index].cease_fire;
                let spacing = family_positions.iter().map(|(_, _, radius)| *radius)
                    .fold(1.0_f32, f32::max) * 3.0;
                let exact = if let Some(assets) = exact_assets {
                    if obstacles.is_none() {
                        obstacles = Some(self.deployment_obstacles(assets)?);
                    }
                    let ships = self.entities.iter().filter_map(|entity| match entity {
                        NativeAuthoredEntity::Ship(ship) => Some(ship),
                        _ => None,
                    });
                    let moving = ships.clone().filter(|ship| family.contains(&ship.entity_id));
                    let occupied = ships.filter(|ship|
                        !family.contains(&ship.entity_id) &&
                            !lost_parents.contains(&ship.entity_id) &&
                            !Self::authored_carrier_parent(ship)
                                .is_some_and(|id| lost_parents.contains(&id)));
                    Some(Self::prepare_exact_fleet_placement(
                        moving, occupied, anchor_position,
                        obstacles.as_deref().unwrap_or_default(), assets,
                    )?)
                } else { None };
                let clear = |delta: Vec2| {
                    if let Some(exact) = &exact {
                        return exact.fits(self, delta);
                    }
                    family_positions.iter().all(|&(_, old_pos, radius)| {
                        let pos = old_pos + delta;
                        self.campaign_position_allowed(anchor_position, pos, radius) &&
                            !self.entities.iter().any(|entity| match entity {
                                NativeAuthoredEntity::Ship(ship)
                                    if !family.contains(&ship.entity_id) &&
                                        !lost_parents.contains(&ship.entity_id) &&
                                        !Self::authored_carrier_parent(ship)
                                            .is_some_and(|id| lost_parents.contains(&id)) =>
                                {
                                    let other_radius = ship.game_movement.half_width.max(
                                        ship.game_movement.half_height);
                                    (ship.motion.position - pos).length_squared() <
                                        (radius + other_radius) * (radius + other_radius)
                                }
                                _ => false,
                            })
                    })
                };
                let refill = self.campaign_casualty_refill_slot(
                    fleet_id, index, ship_type, permanently_lost, (anchor_position, anchor_offset),
                ).filter(|&(_, position, _)| clear(position - parent_position));
                // On this route the source hull may already be in the correct
                // squad. Keep its valid original pose if the vacancy is blocked.
                if already_in_destination && refill.is_none() { continue; }
                let mut translation = refill.map(|(_, position, _)| position - parent_position);
                if translation.is_none() {
                    'candidate: for ring in 1_i32..=32 {
                        for x in -ring..=ring {
                            for y in -ring..=ring {
                                if x.abs().max(y.abs()) != ring { continue; }
                                let delta = anchor_position +
                                    Vec2::new(x as f32 * spacing, y as f32 * spacing) -
                                    parent_position;
                                if clear(delta) {
                                    translation = Some(delta);
                                    break 'candidate;
                                }
                            }
                        }
                    }
                }
                let delta = translation.ok_or(invalid(
                    "no clear authored map placement for the complete FleetShip family",
                ))?;
                for &id in &family {
                    let entity = self.entities.iter_mut().find(|entity|
                        entity.entity_id() == id)
                        .ok_or(invalid("family entity vanished while applying roster"))?;
                    let NativeAuthoredEntity::Ship(ship) = entity else {
                        return Err(invalid("a FleetShip family member was not a ship"));
                    };
                    ship.motion.position += delta;
                    // Do not carry the previous squad's matched speed
                    // into the destination or its final MatchSpeed pass.
                    if !already_in_destination {
                        ship.motion.current_speed = ship.motion.base_speed;
                        ship.motion.user_controlled = true;
                        ship.cease_fire = cease_fire.unwrap_or(ship.cease_fire);
                    }
                    if let Some(bounds) = &mut ship.target_geometry {
                        bounds.bounds_latched = false;
                    }
                    if let Some(activity) = &mut ship.combat_activity {
                        activity.elapsed_seconds = None;
                    }
                    let formation = self.source_formation.get_mut(&id)
                        .ok_or(invalid("FleetShip family member lacks formation data"))?;
                    if transferred_members.contains(&id) {
                        let (position, slot) = refill.map_or((anchor_position, anchor_offset),
                            |(_, position, offset)| (position, offset));
                        formation.offset = slot + (ship.motion.position - position);
                    }
                }
                if let Some((casualty, ..)) = refill {
                    self.mark_campaign_casualty_refill(fleet_id, index, casualty, parent_id);
                }
                if !already_in_destination {
                    self.source_squads[index].members.extend(transferred_members.iter().copied());
                }
            }
            if !already_in_destination {
                self.source_squads[old_index].members.retain(|id| !family.contains(id));
            }
            if destination.is_none() {
                // The source constructor does not instantiate child squads
                // for a Carrier held in reserve. Retain their vacant source
                // identities so authored deployment references remain valid.
                for squad in &mut self.source_squads {
                    squad.members.retain(|id| !family.contains(id));
                }
                self.entities.retain(|entity| !family.contains(&entity.entity_id()));
                for &id in &family {
                    self.authored_ship_perceptions.remove(&id);
                    self.source_vision.remove(&id);
                    self.source_formation.remove(&id);
                    self.source_policy_inputs.remove(&id);
                    self.fleet.omit_initial_ship(id);
                }
            }
            // Count actual physical ships reassigned, including dependent
            // Drones and Strikers, rather than pretending a carrier is
            // a single-world-body operation.
            changes += family.len();
        }
        // Preserve emptied SavedSquad identities for subsequent purchases.
        // The original roster is only one part of career restoration; it
        // can be entirely reserved while purchased/earned ships deploy.
        Ok(changes)
    }

    /// Validate the final deployed campaign fleet, not an intermediate
    /// original-roster edit before purchases and casualties are applied.
    pub fn validate_campaign_deployment(&self, player_side: i32)
        -> Result<(), NativeSnapshotError>
    {
        let controlled: HashSet<_> = self.source_squads.iter()
            .filter(|squad| squad.side == player_side && squad.player_permissions.user_controlled)
            .flat_map(|squad| squad.members.iter().copied()).collect();
        let survives = self.entities.iter().any(|entity| matches!(entity,
            NativeAuthoredEntity::Ship(ship) if controlled.contains(&ship.entity_id) &&
                !ship.vitals.is_dead()));
        if !matches!(player_side, 1 | 2) || !survives {
            return Err(NativeSnapshotError::InvalidNativeLayout(
                "the saved campaign fleet has no surviving player-controlled squad",
            ));
        }
        Ok(())
    }

    /// Apply previously saved campaign casualties to the actual authored
    /// game Level before constructing CombatWorld or allocating squads.
    /// FleetShip identities (not dense physics/entity IDs) survive across
    /// different missions. Free carrier complements are generated only
    /// for surviving parent hulls; unrelated ships remain unchanged.
    pub fn omit_killed_fleet_ships(
        &mut self, player_side: i32, lost_fleet_ids: &HashSet<i64>,
    ) -> Result<usize, NativeSnapshotError> {
        self.omit_campaign_fleet_ships(player_side, lost_fleet_ids, true)
    }

    /// Restore historical enemy FleetShip casualties before building the
    /// exact same native gameplay/learning World. This is opt-in for
    /// source campaigns with durable enemy FleetShip identities, never
    /// applied to policy episodes or temporary generated reinforcements.
    /// Unlike the player fleet, a faction may legitimately have no
    /// surviving historical squads while new reinforcements still exist.
    pub fn omit_killed_campaign_enemy_ships(
        &mut self, enemy_side: i32, lost_fleet_ids: &HashSet<i64>,
    ) -> Result<usize, NativeSnapshotError> {
        if self.source_episode.is_some() || self.source_policy_group.is_some() ||
            !self.source_policy_bindings.is_empty() || !self.active_policy_ship_ids.is_empty()
        {
            return Err(NativeSnapshotError::InvalidNativeLayout(
                "native campaign enemy attrition requires a source-owned non-policy game",
            ));
        }
        self.omit_campaign_fleet_ships(enemy_side, lost_fleet_ids, false)
    }

    fn omit_campaign_fleet_ships(
        &mut self, player_side: i32, omitted_fleet_ids: &HashSet<i64>,
        requires_player_survivors: bool,
    ) -> Result<usize, NativeSnapshotError> {
        if omitted_fleet_ids.is_empty() {
            return Ok(0);
        }
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(player_side, 1 | 2) {
            return Err(invalid("campaign casualties require a valid player side"));
        }
        let mut removed: HashSet<i64> = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.side == player_side &&
                ship.fleet_ship_id.is_some_and(|id| omitted_fleet_ids.contains(&id)) &&
                self.fleet.get(ship.entity_id)
                    .is_some_and(|value| value.has_persistent_fleet_value) =>
                Some(ship.entity_id),
            _ => None,
        }).collect();
        if removed.is_empty() { return Ok(0); }
        // Imported training denominators are immutable. Explicit native
        // gameplay can retire only the authenticated human-owned fleet.
        if requires_player_survivors && !self.allows_campaign_fleet_edit(player_side) {
            return Err(invalid("saved campaign casualties cannot alter an authored policy episode"));
        }
        for &ship_id in &removed {
            if !self.fleet.get(ship_id)
                .is_some_and(|record| record.has_persistent_fleet_value)
            {
                return Err(invalid("a casualty is not a persistent FleetShip"));
            }
        }
        // LevelConstructor creates the free CarrierSquads only after it
        // has instantiated surviving persistent FleetShips. This is a
        // fresh campaign deployment, not Carrier.Kill during combat:
        // children of a previously lost carrier must never spawn.
        let mut children = Vec::new();
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            if removed.contains(&ship.entity_id) { continue; }
            let attached_to_lost_carrier =
                ship.drone_carrier_id.is_some_and(|id| removed.contains(&id)) ||
                matches!(&ship.special,
                    Some(NativeAuthoredShipSpecial::Striker { carrier, .. })
                        if carrier.carrier_id.is_some_and(|id| removed.contains(&id)));
            if !attached_to_lost_carrier { continue; }
            if ship.side != player_side ||
                !matches!(ship.ship_type, 8 | 19) ||
                !self.fleet.get(ship.entity_id)
                    .is_some_and(|value| !value.has_persistent_fleet_value)
            {
                return Err(invalid("invalid free carrier complement in saved campaign deployment"));
            }
            children.push(ship.entity_id);
        }
        removed.extend(children);
        if requires_player_survivors && !self.source_squads.iter().any(|squad| {
            squad.side == player_side && squad.player_permissions.user_controlled &&
            squad.members.iter().any(|id| !removed.contains(id))
        }) {
            return Err(invalid(
                "the saved campaign fleet has no surviving player-controlled squad",
            ));
        }
        self.entities.retain(|entity| !removed.contains(&entity.entity_id()));
        for squad in &mut self.source_squads {
            squad.members.retain(|id| !removed.contains(id));
        }
        // Preserve emptied SavedSquad identities for future deployment or
        // purchases. Only the live roster excludes vacant squads.
        for ship_id in &removed {
            self.authored_ship_perceptions.remove(ship_id);
            self.source_vision.remove(ship_id);
            self.source_formation.remove(ship_id);
            self.source_policy_inputs.remove(ship_id);
            self.fleet.omit_initial_ship(*ship_id);
        }
        Ok(removed.len())
    }

    /// Reconcile a native scene's mission after permanent FleetShip losses.
    /// Level construction already ignores empty source squads, but an
    /// author-specified ShipDestroyed gate cannot fire if its named hull
    /// was permanently removed before this mission. Retaining that gate
    /// would strand a real reinforcement or scripted order indefinitely.
    /// Preserve empty *timed* source story waves: their exact arrival cue
    /// still occurs even when an earlier campaign retired every hull.
    pub fn reconcile_native_mission_after_casualties(
        &mut self,
        dialogue: Option<bees_gameplay::campaign_dialogue::CampaignDialogueSpec>,
    ) -> (usize, usize) {
        use crate::reinforcements::NativeReinforcementActivation;
        use crate::policy_only_metadata::NativeScriptedActivation;
        let Some(mission) = self.native_mission.as_mut() else { return (0, 0); };
        let live_ships: HashSet<i64> = self.entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                    Some(ship.entity_id),
                _ => None,
            }
        ).collect();
        let active_squads: HashSet<i64> = self.source_squads.iter()
            .filter(|squad| !squad.members.is_empty())
            .map(|squad| squad.item_id).collect();
        let timed_story = matches!(dialogue.or(mission.campaign_dialogue),
            Some(bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusDefensive { .. } |
                 bees_gameplay::campaign_dialogue::CampaignDialogueSpec::UranusNewThreat { .. } |
                 bees_gameplay::campaign_dialogue::CampaignDialogueSpec::NeptuneProduction { .. } |
                 bees_gameplay::campaign_dialogue::CampaignDialogueSpec::TitaniaMinesweeper { .. })
        );
        let prior_waves = mission.reinforcements.len();
        for wave in &mut mission.reinforcements {
            wave.squad_item_ids.retain(|id| active_squads.contains(id));
        }
        mission.reinforcements.retain(|wave|
            (!wave.squad_item_ids.is_empty() ||
                (timed_story && matches!(wave.activation,
                    NativeReinforcementActivation::AfterSeconds(_)))) &&
            !matches!(wave.activation,
                NativeReinforcementActivation::OnShipDestroyed(id) |
                NativeReinforcementActivation::OnShipDamaged(id) |
                NativeReinforcementActivation::OnShipExtracted(id) |
                NativeReinforcementActivation::OnShipWarped(id)
                    if !live_ships.contains(&id))
        );
        let prior_commands = mission.scripted_queues.len();
        mission.scripted_queues.retain(|queue|
            active_squads.contains(&queue.squad_item_id) &&
            !matches!(queue.activation,
                NativeScriptedActivation::OnShipDestroyed(id) |
                NativeScriptedActivation::OnShipDamaged(id) |
                NativeScriptedActivation::OnShipExtracted(id) |
                NativeScriptedActivation::OnShipWarped(id)
                    if !live_ships.contains(&id))
        );
        (prior_waves - mission.reinforcements.len(),
            prior_commands - mission.scripted_queues.len())
    }

    /// Apply an explicitly native game layout before any world is created.
    /// Retain the original source asset types, ship identities, formation
    /// offsets and Stage home positions. Each translated squad moves as one
    /// formation; gameplay still owns all subsequent motion and collisions.
    /// Validate the complete patch before mutating the imported template.
    pub fn apply_native_layout(
        &mut self, layout: &NativeLevelLayout,
        boxes: &BoxObstacleCatalog, polygons: &PolygonObstacleCatalog,
    ) -> Result<(), NativeSnapshotError> {
        use bees_sim::obstacle::ObstacleKind;
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if layout.map_bounds.is_none() && layout.remove_static_ids.is_empty() &&
            layout.remove_mining_asteroid_ids.is_empty() &&
            layout.mining_asteroid_spawn_count_range.is_none() &&
            layout.mining_asteroid_positions.is_none() &&
            layout.remove_map_border_ids.is_empty() &&
            layout.add_static_boxes.is_empty() &&
            layout.add_map_borders.is_empty() &&
            layout.add_static_polygons.is_empty() && layout.add_static_circles.is_empty() &&
            layout.translate_squads.is_empty() &&
            layout.remove_map_object_ids.is_empty() && layout.add_fire_tanks.is_empty() &&
            layout.clone_squads.is_empty() && layout.merge_squads.is_empty() &&
            layout.number_squads.is_empty() && layout.remove_squads.is_empty()
        {
            return Ok(());
        }
        // Imported training exports have already captured immutable source
        // reward denominators. Never apply any layout mutation to those.
        // A newly native-authored policy scene differs: static collider
        // placements must be installed BEFORE its explicitly authored
        // discovery baselines are checked and the group episode is frozen.
        // Its agent roster, positions and squad membership still cannot be
        // changed by the layout editor.
        if self.source_episode.is_some() || self.source_policy_group.is_some() {
            return Err(invalid(
                "native layout edits require a Level without frozen policy reward baselines",
            ));
        }
        if !self.source_policy_bindings.is_empty() && (
            !layout.remove_map_object_ids.is_empty() || !layout.add_fire_tanks.is_empty() ||
            layout.map_bounds.is_some() ||
            !layout.translate_squads.is_empty() ||
            !layout.clone_squads.is_empty() ||
            !layout.merge_squads.is_empty() ||
            !layout.number_squads.is_empty() ||
            !layout.remove_squads.is_empty()
        ) {
            return Err(invalid(
                "native policy layouts may only author initial static collider geometry",
            ));
        }
        let target_bounds = layout.map_bounds.unwrap_or(self.bounds);
        let span = target_bounds.max - target_bounds.min;
        let resized_grid = if layout.map_bounds.is_some() &&
            target_bounds.min.is_finite() && target_bounds.max.is_finite() &&
            span.x > 0.0 && span.y > 0.0
        {
            NavigationGrid::new(span.x, span.y).ok()
        } else { None };
        if layout.map_bounds.is_some() && resized_grid.is_none()
        {
            return Err(invalid("replacement Level map bounds are invalid or exceed navigation limits"));
        }
        if resized_grid.is_some_and(|grid| grid.cell_count() > 1_000_000) {
            return Err(invalid("replacement Level exceeds one million navigation cells"));
        }
        let resized_navigation = if layout.map_bounds.is_some() {
            let mut navigation = self.source_navigation;
            navigation.map_width = span.x;
            navigation.map_height = span.y;
            let old_center = self.bounds.min + (self.bounds.max - self.bounds.min) * 0.5;
            let new_center = target_bounds.min + span * 0.5;
            let center_delta = new_center - old_center;
            navigation.frame.origin_world +=
                navigation.frame.x_axis_world * center_delta.x +
                navigation.frame.y_axis_world * center_delta.y;
            if !navigation.frame.valid() {
                return Err(NativeSnapshotError::InvalidNavigationSource);
            }
            Some(navigation)
        } else { None };
        if layout.map_bounds.is_some() {
            if let Some(positions) = self.starting_positions {
                if positions.iter().any(|point|
                    point.x < target_bounds.min.x || point.x > target_bounds.max.x ||
                    point.y < target_bounds.min.y || point.y > target_bounds.max.y
                ) {
                    return Err(invalid("replacement map bounds exclude an authored starting position"));
                }
            }
        }
        if layout.map_bounds.is_some() {
            let source_borders = self.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::BoxObstacle { entity_id, obstacle_kind, .. }
                    if *obstacle_kind == ObstacleKind::MapBorder => Some(*entity_id),
                NativeAuthoredEntity::StaticGeometryObstacle { entity_id, obstacle_kind, .. }
                    if *obstacle_kind == ObstacleKind::MapBorder => Some(*entity_id),
                _ => None,
            }).collect::<HashSet<_>>();
            if source_borders.iter().any(|id| !layout.remove_map_border_ids.contains(id)) {
                return Err(invalid("resizing map bounds requires removing every captured map-border collider"));
            }
        }
        let mut removed = HashSet::new();
        for &id in &layout.remove_static_ids {
            if id <= 0 || !removed.insert(id) {
                return Err(invalid("duplicate or invalid removed obstacle identity"));
            }
            let found = self.entities.iter().find(|entity| entity.entity_id() == id);
            let is_static = match found {
                Some(NativeAuthoredEntity::BoxObstacle { obstacle_kind, .. }) =>
                    *obstacle_kind == ObstacleKind::StaticObstacle,
                Some(NativeAuthoredEntity::StaticGeometryObstacle { obstacle_kind, .. }) =>
                    *obstacle_kind == ObstacleKind::StaticObstacle,
                _ => false,
            };
            if !is_static {
                return Err(invalid("only present static obstacles may be removed"));
            }
        }

        for &id in &layout.remove_map_border_ids {
            if id <= 0 || !removed.insert(id) {
                return Err(invalid("duplicate or invalid removed map-border identity"));
            }
            let found = self.entities.iter().find(|entity| entity.entity_id() == id);
            let is_border = match found {
                Some(NativeAuthoredEntity::BoxObstacle { obstacle_kind, .. }) =>
                    *obstacle_kind == ObstacleKind::MapBorder,
                Some(NativeAuthoredEntity::StaticGeometryObstacle { obstacle_kind, .. }) =>
                    *obstacle_kind == ObstacleKind::MapBorder,
                _ => false,
            };
            if !is_border {
                return Err(invalid("only present source map borders may be resized"));
            }
        }

        for &id in &layout.remove_map_object_ids {
            if !removed.insert(id) || !self.entities.iter().any(|entity|
                matches!(entity, NativeAuthoredEntity::MapObject { object, .. }
                    if object.entity_id == id))
            {
                return Err(invalid("only distinct present map objects may be removed"));
            }
        }
        for &id in &layout.remove_mining_asteroid_ids {
            if id <= 0 || !removed.insert(id) || !self.entities.iter().any(|entity|
                matches!(entity, NativeAuthoredEntity::MiningAsteroid { obstacle, .. }
                    if obstacle.entity_id == id))
            {
                return Err(invalid("only distinct present mining asteroids may be replaced"));
            }
        }
        let authored_mining = layout.mining_asteroid_spawn_count_range.is_some() ||
            layout.mining_asteroid_positions.is_some();
        if authored_mining {
            let Some([minimum, maximum]) = layout.mining_asteroid_spawn_count_range else {
                return Err(invalid("authored mining fields require an explicit source spawn count"));
            };
            if minimum > maximum || maximum > 64 ||
                self.activate_mining != Some(true) || self.randomize_mining_asteroids ||
                self.entities.iter().any(|entity|
                    matches!(entity, NativeAuthoredEntity::MiningAsteroid { obstacle, .. }
                        if !removed.contains(&obstacle.entity_id)))
            {
                return Err(invalid("authored mining fields must replace the complete enabled source field"));
            }
            if let Some(positions) = &layout.mining_asteroid_positions {
                if minimum != maximum || usize::from(minimum) != positions.len() ||
                    positions.is_empty() || positions.len() > 64 ||
                    positions.iter().any(|[x, y]|
                        !x.is_finite() || !y.is_finite() ||
                        *x < target_bounds.min.x || *x > target_bounds.max.x ||
                        *y < target_bounds.min.y || *y > target_bounds.max.y)
                {
                    return Err(invalid("source mining coordinates must match the fixed count and map bounds"));
                }
            }
        } else if !layout.remove_mining_asteroid_ids.is_empty() {
            return Err(invalid("removing source mining bodies requires a replacement field"));
        }
        if self.entities.iter().any(|entity|
            matches!(entity, NativeAuthoredEntity::MapObject { object, .. }
                if !removed.contains(&object.entity_id) &&
                    object.fire_tank.and_then(|tank| tank.target_obstacle_id)
                        .is_some_and(|id| removed.contains(&id))))
        {
            return Err(invalid("a retained Fire Tank links to a removed static obstacle"));
        }

        let highest_original_id = self.entities.iter()
            .map(NativeAuthoredEntity::entity_id).max().unwrap_or(0);
        let mut new_ids = self.entities.iter().map(NativeAuthoredEntity::entity_id)
            .collect::<HashSet<_>>();
        new_ids.extend(self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => ship.special_weapon.map(|weapon| weapon.weapon_id),
            _ => None,
        }));
        for template in &self.fleet_templates {
            new_ids.insert(template.ship.entity_id);
            if let Some(weapon) = template.ship.special_weapon {
                new_ids.insert(weapon.weapon_id);
            }
        }
        // The native builder sorts static and roster entities together.
        // Keep existing native terrain IDs when a later import adds new hulls.
        let captured = self.native_initial_full_asteroids.is_none();
        let valid_placement_id = |id: i64| id > 0 && id < i64::MAX &&
            (!captured || id > highest_original_id);
        for (placement, kind) in layout.add_static_boxes.iter()
            .map(|p| (p, ObstacleKind::StaticObstacle))
            .chain(layout.add_map_borders.iter()
                .map(|p| (p, ObstacleKind::MapBorder)))
        {
            if !valid_placement_id(placement.entity_id) || !new_ids.insert(placement.entity_id) {
                return Err(invalid("new obstacle needs a unique native or post-capture identity"));
            }
            let Some(asset) = boxes.by_name(&placement.prefab_name) else {
                return Err(invalid("new obstacle requires a verified source box prefab"));
            };
            if asset.kind != kind ||
                (kind == ObstacleKind::StaticObstacle &&
                    placement.authored_health.unwrap_or(asset.authored_health) < 0) ||
                (kind != ObstacleKind::StaticObstacle &&
                    (placement.kills_ships_on_contact || placement.authored_health.is_some())) {
                return Err(invalid("native box placement must match the source static/border kind"));
            }
            // A source MapBorder can supply its exact four live corners or
            // the explicit transform scale of the verified source prefab.
            // Both resolve to identical canonical live-box physics; an
            // unscaled default must not be guessed for a resized map.
            if kind == ObstacleKind::MapBorder &&
                placement.local_corners.is_none() &&
                placement.local_scale.is_none()
            {
                return Err(invalid("authored map borders require exact live corners or an explicit prefab scale"));
            }
            let position = Vec2::new(placement.position[0], placement.position[1]);
            let pose = Pose {
                position, rotation_degrees: placement.rotation_degrees,
            };
            // Like Unity-authored obstacles, a box may overhang the map
            // boundary. Only finite geometry is mandatory; collision and
            // navigation use the source Level's actual world bounds.
            if !position.is_finite() || !pose.rotation_degrees.is_finite() {
                return Err(invalid("new obstacle has nonfinite authored placement"));
            }
            let prepared = if let Some(corners) = placement.resolved_corners(asset)? {
                asset.prepare_spawn_live_box(placement.entity_id, pose, corners)
            } else {
                asset.prepare_spawn(placement.entity_id, Some(pose))
            };
            if prepared.is_err() {
                return Err(invalid("native box collider corners are invalid"));
            }
        }
        for placement in &layout.add_static_polygons {
            if !valid_placement_id(placement.entity_id) || !new_ids.insert(placement.entity_id) {
                return Err(invalid("new polygon needs a unique native or post-capture identity"));
            }
            if polygons.authored_health_for(placement.prefab_name.as_deref()).is_none() {
                return Err(invalid("new polygon requires a verified source prefab"));
            }
            let position = Vec2::new(placement.position[0], placement.position[1]);
            let pose = Pose { position, rotation_degrees: placement.rotation_degrees };
            if !position.is_finite() || !pose.rotation_degrees.is_finite() {
                return Err(invalid("new polygon has nonfinite authored placement"));
            }
            if placement.authored_health.is_some_and(|health| health < 0) {
                return Err(invalid("native polygon discovery health cannot be negative"));
            }
            if placement.source_terrain_visual.is_some_and(|visual| visual != 1) {
                return Err(invalid("unknown authored terrain artwork"));
            }
            let prepared = match placement.resolved_paths(polygons)? {
                Some(paths) => polygons.prepare_spawn_live_paths(
                    placement.entity_id, pose, paths,
                ),
                None => polygons.prepare_spawn(placement.entity_id, Some(pose)),
            };
            if prepared.is_err() {
                return Err(invalid("native polygon collider vertices are invalid"));
            }
        }

        for placement in &layout.add_static_circles {
            if !valid_placement_id(placement.entity_id) || !new_ids.insert(placement.entity_id) ||
                placement.layer >= 32 || !placement.radius.is_finite() || placement.radius <= 0.0 ||
                placement.authored_health.is_some_and(|health| health < 0) ||
                !placement.pose().position.is_finite() || !placement.pose().rotation_degrees.is_finite() ||
                !Vec2::new(placement.local_offset[0], placement.local_offset[1]).is_finite()
            {
                return Err(invalid("native circle obstacle has invalid identity, layer, geometry or health"));
            }
            let body = ObstacleBody::new(placement.entity_id, placement.pose(), placement.layer,
                placement.shape(), Vec2::ZERO, 0.0);
            if body.is_err() {
                return Err(invalid("native circle obstacle has invalid physical geometry"));
            }
        }

        let mut fire_tanks = Vec::with_capacity(layout.add_fire_tanks.len());
        if !layout.add_fire_tanks.is_empty() {
            let static_ids = self.source_static_discovery_values.keys()
                .filter(|id| !removed.contains(*id)).copied()
                .chain(layout.add_static_boxes.iter().map(|item| item.entity_id))
                .chain(layout.add_static_polygons.iter().map(|item| item.entity_id))
                .chain(layout.add_static_circles.iter().map(|item| item.entity_id))
                .collect::<HashSet<_>>();
            for placement in &layout.add_fire_tanks {
                if !valid_placement_id(placement.entity_id) || !new_ids.insert(placement.entity_id) ||
                    !static_ids.contains(&placement.linked_obstacle_id)
                {
                    return Err(invalid("new Fire Tank needs a fresh ID and a present static target"));
                }
                fire_tanks.push(placement.prepare()?);
            }
        }

        let mut translated = HashSet::new();
        let mut placements = HashMap::new();
        for edit in &layout.translate_squads {
            let delta = Vec2::new(edit.by[0], edit.by[1]);
            if edit.squad_item_id <= 0 || !translated.insert(edit.squad_item_id) ||
                !delta.is_finite()
            {
                return Err(invalid("invalid or repeated native squad translation"));
            }
            let squad = self.source_squads.iter().find(|squad|
                squad.item_id == edit.squad_item_id
            ).ok_or(invalid("native squad translation references an unknown source squad"))?;
            for &id in &squad.members {
                let ship = self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == id => Some(ship),
                    _ => None,
                }).ok_or(invalid("native squad translation requires a live authored ship"))?;
                // Move only the initial placement; never turn a captured
                // in-flight ship into a half-teleported physics/controller.
                if ship.motion.is_moving || ship.motion.has_target_coordinates ||
                    ship.motion.body_velocity.length_squared() != 0.0
                {
                    return Err(invalid("native placement requires stationary source ships"));
                }
                let destination = ship.motion.position + delta;
                if !destination.is_finite() ||
                    destination.x < target_bounds.min.x ||
                    destination.x > target_bounds.max.x ||
                    destination.y < target_bounds.min.y ||
                    destination.y > target_bounds.max.y ||
                    placements.insert(id, destination).is_some()
                {
                    return Err(invalid("native squad placement duplicates a ship or leaves the Level bounds"));
                }
            }
        }
        if layout.map_bounds.is_some() {
            let removed_squad_ids = layout.remove_squads.iter().copied()
                .collect::<HashSet<_>>();
            let removed_ship_ids = self.source_squads.iter()
                .filter(|squad| removed_squad_ids.contains(&squad.item_id))
                .flat_map(|squad| squad.members.iter().copied())
                .collect::<HashSet<_>>();
            for entity in &self.entities {
                let NativeAuthoredEntity::Ship(ship) = entity else { continue };
                if removed_ship_ids.contains(&ship.entity_id) { continue; }
                let position = placements.get(&ship.entity_id)
                    .copied().unwrap_or(ship.motion.position);
                if position.x < target_bounds.min.x || position.x > target_bounds.max.x ||
                    position.y < target_bounds.min.y || position.y > target_bounds.max.y
                {
                    return Err(invalid("replacement map bounds exclude a live ship; move or remove its squad first"));
                }
            }
        }

        // Stage complete copies before changing the original Level. Unlike
        // a position-only duplicate, each native ship needs its own physical
        // ID, fleet value, current sight, command formation, and targeting
        // history. Pull the exact weapon mounts/capabilities from one verified
        // source template; never substitute hull-class guesses.
        let highest_original_squad_id = self.source_squads.iter()
            .map(|squad| squad.item_id).max().unwrap_or(0);
        // Special weapon IDs share the authored entity namespace. Reserve
        // above every source entity/weapon and every requested clone hull so
        // adding a copied Bomb cannot collide with a later clone's ship ID.
        let mut next_clone_weapon_id = new_ids.iter().copied()
            .chain(layout.clone_squads.iter()
                .flat_map(|clone| clone.ship_ids.iter().copied()))
            .max().unwrap_or(0).checked_add(1).unwrap_or(i64::MAX);
        let mut clone_ids_by_source = HashMap::<i64, Vec<i64>>::new();
        let mut clone_source_by_id = HashMap::<i64, i64>::new();
        for clone in &layout.clone_squads {
            let Some(template) = self.source_squads.iter().find(|squad|
                squad.item_id == clone.source_squad_item_id
            ) else { continue };
            if template.members.len() == clone.ship_ids.len() {
                for (&source_id, &clone_id) in template.members.iter().zip(&clone.ship_ids) {
                    clone_ids_by_source.entry(source_id).or_default().push(clone_id);
                    clone_source_by_id.entry(clone_id).or_insert(source_id);
                }
            }
        }
        let source_carrier_id = |ship: &NativeAuthoredShip| {
            ship.drone_carrier_id.or_else(|| match &ship.special {
                Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) => carrier.carrier_id,
                _ => None,
            })
        };
        let source_ship = |id| self.entities.iter().find_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if ship.entity_id == id => Some(ship),
            _ => None,
        });
        let mut carrier_overrides = HashMap::<i64, i64>::new();
        for clone in &layout.clone_squads {
            for link in &clone.carrier_links {
                if link.child_ship_id <= 0 || link.carrier_ship_id <= 0 ||
                    !clone.ship_ids.contains(&link.child_ship_id) ||
                    carrier_overrides.contains_key(&link.child_ship_id)
                {
                    return Err(invalid(
                        "native clone Carrier link must name one child in its squad and a positive Carrier ID",
                    ));
                }
                let child_source_id = clone_source_by_id.get(&link.child_ship_id)
                    .copied().ok_or(invalid(
                        "native clone Carrier link references an invalid cloned child",
                    ))?;
                let child_source = source_ship(child_source_id)
                    .ok_or(invalid("native clone Carrier link child template is missing"))?;
                let parent_source_id = source_carrier_id(child_source)
                    .ok_or(invalid("native clone Carrier link child has no source parent"))?;
                let selected_parent_source_id = clone_source_by_id
                    .get(&link.carrier_ship_id).copied().or_else(||
                        source_ship(link.carrier_ship_id).map(|ship| ship.entity_id)
                    );
                if selected_parent_source_id != Some(parent_source_id) {
                    return Err(invalid(
                        "native clone Carrier link must preserve the child's exact source parent",
                    ));
                }
                carrier_overrides.insert(link.child_ship_id, link.carrier_ship_id);
            }
        }
        let remap_clone_parent = |source_id| -> Result<i64, NativeSnapshotError> {
            match clone_ids_by_source.get(&source_id) {
                None => Ok(source_id),
                Some(ids) if ids.len() == 1 => Ok(ids[0]),
                Some(_) => Err(invalid(
                    "native clone carrier relationship is ambiguous across duplicate parent clones",
                )),
            }
        };
        let mut new_squad_ids = HashSet::new();
        let mut cloned_squads = Vec::new();
        for clone in &layout.clone_squads {
            let delta = Vec2::new(clone.by[0], clone.by[1]);
            if !delta.is_finite() || clone.source_squad_item_id <= 0 ||
                clone.new_squad_item_id <= highest_original_squad_id ||
                clone.new_squad_item_id == i64::MAX ||
                !new_squad_ids.insert(clone.new_squad_item_id)
            {
                return Err(invalid("native clone needs a unique new Stage squad identity and a finite offset"));
            }
            let template = self.source_squads.iter().find(|squad|
                squad.item_id == clone.source_squad_item_id
            ).ok_or(invalid("native clone references an unknown source squad"))?;
            if template.members.is_empty() || template.members.len() > 1024 ||
                template.members.len() != clone.ship_ids.len()
            {
                return Err(invalid("native clone must specify one new ship ID per original squad member"));
            }
            let mut ships = Vec::with_capacity(template.members.len());
            for (&source_id, &new_id) in template.members.iter().zip(&clone.ship_ids) {
                if new_id <= highest_original_id || new_id <= 0 ||
                    new_id == i64::MAX || !new_ids.insert(new_id) ||
                    self.fleet.get(new_id).is_some()
                {
                    return Err(invalid("native clone ship IDs must be unique and above all captured entities"));
                }
                let source = self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == source_id => Some(ship),
                    _ => None,
                }).ok_or(invalid("native clone template ship is missing"))?;
                // These gameplay specialists have canonical native
                // lifecycles. Bomb specialists get fresh weapon identities;
                // Scout/Queen runtime resources reset below. Carrier children
                // preserve their live parent or remap to its unique clone.
                let standalone_special = matches!(
                    (source.ship_type, source.special.as_ref()),
                    (0, Some(NativeAuthoredShipSpecial::Barge { .. })) |
                    (10, Some(NativeAuthoredShipSpecial::FireBarge { .. })) |
                    (17, Some(NativeAuthoredShipSpecial::Queen { .. })) |
                    (18, Some(NativeAuthoredShipSpecial::Scout { .. })) |
                    (19, Some(NativeAuthoredShipSpecial::Striker { .. })) |
                    (22, Some(NativeAuthoredShipSpecial::YellowJacket { .. }))
                );
                let ordinary_ship = source.special.is_none() &&
                    source.special_weapon.is_none();
                if source.policy.is_some() || source.motion.is_policy_controlled ||
                    !(ordinary_ship || standalone_special) ||
                    source.vitals.is_dead() ||
                    source.motion.is_moving || source.motion.has_target_coordinates ||
                    source.motion.body_velocity.length_squared() != 0.0
                {
                    return Err(invalid("native squad clones require stationary gameplay ships with supported special abilities; policy ships cannot be cloned"));
                }
                if clone.count_as_fleet_value && !self.fleet.get(source_id)
                    .is_some_and(|value| value.has_persistent_fleet_value)
                {
                    return Err(invalid("valued native fleet clone requires an authentic original FleetShip"));
                }
                let position = source.motion.position + delta;
                if !position.is_finite() ||
                    position.x < target_bounds.min.x || position.x > target_bounds.max.x ||
                    position.y < target_bounds.min.y || position.y > target_bounds.max.y
                {
                    return Err(invalid("native cloned ship placement is outside the authored map"));
                }
                let mut new_ship = source.clone();
                new_ship.entity_id = new_id;
                new_ship.motion.position = position;
                new_ship.fleet_ship_id =
                    clone.count_as_fleet_value.then_some(new_id);
                if let Some(parent_id) = new_ship.drone_carrier_id {
                    let parent_id = match carrier_overrides.get(&new_id) {
                        Some(&parent) => parent,
                        None => remap_clone_parent(parent_id)?,
                    };
                    new_ship.drone_carrier_id = Some(parent_id);
                }
                if let Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) =
                    &mut new_ship.special
                {
                    if let Some(parent_id) = carrier.carrier_id {
                        carrier.carrier_id = Some(match carrier_overrides.get(&new_id) {
                            Some(&parent) => parent,
                            None => remap_clone_parent(parent_id)?,
                        });
                    }
                }
                match &mut new_ship.special {
                    Some(NativeAuthoredShipSpecial::Scout {
                        enabled, dropped, remaining_cooldown_seconds,
                        cooldown_at_exact_boundary, ..
                    }) => {
                        *enabled = true;
                        *dropped = 0;
                        *remaining_cooldown_seconds = 0.0;
                        *cooldown_at_exact_boundary = false;
                    }
                    Some(NativeAuthoredShipSpecial::Queen { minions, initial }) => {
                        *initial = bees_sim::combat_world::QueenSpawnInitialState::fresh(
                            &minions.physical,
                        );
                    }
                    _ => {}
                }
                if let Some(weapon) = &mut new_ship.special_weapon {
                    let weapon_id = next_clone_weapon_id;
                    if weapon_id <= 0 || weapon_id == i64::MAX ||
                        !new_ids.insert(weapon_id)
                    {
                        return Err(invalid("native cloned Bomb weapon identities are exhausted or duplicated"));
                    }
                    weapon.weapon_id = weapon_id;
                    next_clone_weapon_id = weapon_id + 1;
                }
                // Fresh Ship.Setup clears the source combat/kill history.
                // The clone has never latched a valid target-bounds entry at
                // its new map location or recorded a target victim.
                if let Some(geometry) = &mut new_ship.target_geometry {
                    geometry.bounds_latched = false;
                }
                if let Some(activity) = &mut new_ship.combat_activity {
                    activity.elapsed_seconds = None;
                }
                if let Some(rank) = &mut new_ship.weapon_rank_source {
                    rank.stats.ship_id = new_id;
                    rank.stats.last_killed = 0;
                    rank.stats.fleet_damage_done = 0;
                    rank.fleet_owner_ship_id = new_id;
                }
                let mut perception = *self.authored_ship_perceptions.get(&source_id)
                    .ok_or(invalid("native clone is missing source weapon/perception metadata"))?;
                perception.minerals_mined_this_level = 0;
                if let Some(message) = &mut perception.allied_communication {
                    *message = [0.0; 4];
                }
                let vision = *self.source_vision.get(&source_id)
                    .ok_or(invalid("native clone is missing source vision registration"))?;
                let formation = *self.source_formation.get(&source_id)
                    .ok_or(invalid("native clone is missing source formation offsets"))?;
                ships.push((new_ship, perception, vision, formation));
            }
            let mut squad = template.clone();
            squad.item_id = clone.new_squad_item_id;
            // A scenario clone is not the player's stored SavedSquad.
            squad.saved_squad_id = None;
            squad.members = clone.ship_ids.clone();
            // The source's hotkey belongs to the original fleet. New native
            // squads remain selectable by actual roster identity instead
            // of masquerading as an old numbered player squad.
            squad.hotkey_number = None;
            squad.original_squad_count = None;
            cloned_squads.push((squad, ships, clone.count_as_fleet_value));
        }

        // Whole-squad removal is a setup-time operation. Never leave a
        // source ship's independent perception/fleet/formation history
        // resident after its squad has disappeared. Reject missing source
        // ownership and any surviving carrier-child references up front.
        let mut omitted_squads = HashSet::new();
        let mut omitted_ship_ids = HashSet::new();
        for &id in &layout.remove_squads {
            if id <= 0 || !omitted_squads.insert(id) {
                return Err(invalid("duplicate or invalid native squad removal identity"));
            }
            let source = self.source_squads.iter().find(|squad|
                squad.item_id == id
            ).ok_or(invalid("native squad removal references an unknown source squad"))?;
            for &ship_id in &source.members {
                let ship = self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == ship_id => Some(ship),
                    _ => None,
                }).ok_or(invalid("removed native squad has an unknown ship"))?;
                // A source-only capability may own a live child, emitter or
                // other relationship outside the actual squad. Keep the
                // initial editor contract small and safe, not an orphaned
                // half-deleted special ship.
                if ship.policy.is_some() || ship.special.is_some() ||
                    ship.special_weapon.is_some() || ship.drone_carrier_id.is_some()
                {
                    return Err(invalid("native squad removal supports ordinary game ships only"));
                }
                if !omitted_ship_ids.insert(ship_id) {
                    return Err(invalid("native squad removal shares a source ship"));
                }
            }
        }
        if layout.translate_squads.iter().any(|edit|
            omitted_squads.contains(&edit.squad_item_id)
        ) {
            return Err(invalid("cannot translate and remove the same native source squad"));
        }
        if omitted_squads.len() == self.source_squads.len() && cloned_squads.is_empty() {
            return Err(invalid("native layout would remove every playable squad"));
        }
        let references_removed_carrier = |ship: &NativeAuthoredShip| {
            ship.drone_carrier_id.is_some_and(|id| omitted_ship_ids.contains(&id)) ||
                matches!(&ship.special,
                    Some(NativeAuthoredShipSpecial::Striker { carrier, .. })
                        if carrier.carrier_id.is_some_and(|id| omitted_ship_ids.contains(&id)))
        };
        let cloned_child_references_removed_carrier = cloned_squads.iter()
            .any(|(_, ships, _)| ships.iter()
                .any(|(ship, _, _, _)| references_removed_carrier(ship)));
        if self.entities.iter().any(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !omitted_ship_ids.contains(&ship.entity_id) =>
                references_removed_carrier(ship),
            _ => false,
        }) || cloned_child_references_removed_carrier {
            return Err(invalid("native squad removal would orphan a surviving carrier child"));
        }

        if !removed.is_empty() {
            self.entities.retain(|entity| !removed.contains(&entity.entity_id()));
            self.source_static_discovery_values.retain(|id, _| !removed.contains(id));
            for discovery in &mut self.initial_discovery {
                discovery.obstacle_ids.retain(|id| !removed.contains(id));
                discovery.mining_asteroid_ids.retain(|id| !removed.contains(id));
                discovery.map_object_ids.retain(|id| !removed.contains(id));
            }
        }
        for entity in &mut self.entities {
            if let NativeAuthoredEntity::Ship(ship) = entity {
                if let Some(&position) = placements.get(&ship.entity_id) {
                    ship.motion.position = position;
                }
            }
        }
        for (placement, is_static) in layout.add_static_boxes.iter().map(|p| (p, true))
            .chain(layout.add_map_borders.iter().map(|p| (p, false)))
        {
            let asset = boxes.by_name(&placement.prefab_name)
                .expect("validated immutable source box asset");
            if is_static {
                self.source_static_discovery_values
                    .insert(placement.entity_id, placement.authored_health.unwrap_or(asset.authored_health).max(1));
            }
            self.entities.push(NativeAuthoredEntity::BoxObstacle {
                entity_id: placement.entity_id,
                prefab_name: placement.prefab_name.clone(),
                obstacle_kind: asset.kind,
                collision_layer: asset.collision_layer,
                kills_ships_on_contact: placement.kills_ships_on_contact,
                pose: Some(Pose {
                    position: Vec2::new(placement.position[0], placement.position[1]),
                    rotation_degrees: placement.rotation_degrees,
                }),
                live_corners: placement.resolved_corners(asset)?,
                source_visual: None,
            });
        }
        for placement in &layout.add_static_polygons {
            let authored_health = polygons.authored_health_for(placement.prefab_name.as_deref())
                .ok_or(invalid("native polygon prefab is absent from the source catalog"))?;
            self.source_static_discovery_values
                .insert(placement.entity_id,
                    placement.authored_health.unwrap_or(authored_health).max(1));
            let live_shape = placement.resolved_paths(polygons)?
                .map(|paths| bees_sim::polygon_obstacle_assets::live_polygon_shape(paths)
                    .map_err(|_| invalid("native polygon collider vertices are invalid")))
                .transpose()?;
            self.entities.push(NativeAuthoredEntity::StaticGeometryObstacle {
                entity_id: placement.entity_id,
                obstacle_kind: ObstacleKind::StaticObstacle,
                collision_layer: polygons.collision_layer(),
                kills_ships_on_contact: placement.kills_ships_on_contact,
                pose: Some(Pose {
                    position: Vec2::new(placement.position[0], placement.position[1]),
                    rotation_degrees: placement.rotation_degrees,
                }),
                live_shape,
                source_visual: None,
                source_terrain_visual: placement.source_terrain_visual,
            });
        }
        for placement in &layout.add_static_circles {
            let pose = placement.pose();
            self.source_static_discovery_values.insert(
                placement.entity_id, placement.authored_health.unwrap_or(1).max(1),
            );
            self.entities.push(NativeAuthoredEntity::StaticGeometryObstacle {
                entity_id: placement.entity_id,
                obstacle_kind: ObstacleKind::StaticObstacle,
                collision_layer: placement.layer,
                pose: Some(pose),
                live_shape: Some(placement.shape()),
                kills_ships_on_contact: placement.kills_ships_on_contact,
                source_visual: None,
                source_terrain_visual: None,
            });
        }
        self.entities.extend(fire_tanks);
        if !layout.remove_static_ids.is_empty() || !layout.add_static_boxes.is_empty() ||
            !layout.add_static_polygons.is_empty() || !layout.add_static_circles.is_empty()
        {
            self.has_obstacles = !self.source_static_discovery_values.is_empty() ||
                self.randomize_static_obstacles || self.activate_collision_asteroids;
        }
        if authored_mining {
            self.randomize_mining_asteroids = true;
            self.mining_asteroid_spawn_count_range = layout.mining_asteroid_spawn_count_range;
            self.mining_asteroid_positions = layout.mining_asteroid_positions.clone();
        }
        if !omitted_ship_ids.is_empty() {
            self.entities.retain(|entity|
                !omitted_ship_ids.contains(&entity.entity_id()));
            for discovery in &mut self.initial_discovery {
                discovery.ship_ids.retain(|id| !omitted_ship_ids.contains(id));
            }
            self.source_squads.retain(|squad|
                !omitted_squads.contains(&squad.item_id));
            for id in omitted_ship_ids {
                self.authored_ship_perceptions.remove(&id);
                self.source_vision.remove(&id);
                self.source_formation.remove(&id);
                self.fleet.omit_initial_ship(id);
            }
        }
        for (squad, ships, count_as_fleet_value) in cloned_squads {
            for (ship, perception, vision, formation) in ships {
                let id = ship.entity_id;
                self.fleet.register_spawned_ship(NativeFleetShipValue {
                    ship_id: id,
                    has_persistent_fleet_value: count_as_fleet_value,
                    minerals_mined_this_level: 0,
                }).expect("native clone IDs and fresh fleet values prevalidated");
                self.authored_ship_perceptions.insert(id, perception);
                self.source_vision.insert(id, vision);
                self.source_formation.insert(id, formation);
                self.entities.push(NativeAuthoredEntity::Ship(ship));
            }
            self.source_squads.push(squad);
        }
        self.merge_native_layout_squads(&layout.merge_squads)?;
        self.install_native_squad_shortcuts(&layout.number_squads)?;
        if layout.map_bounds.is_some() {
            self.bounds = target_bounds;
            self.source_navigation = resized_navigation
                .expect("validated native map bounds have matching navigation dimensions");
        }
        Ok(())
    }

    /// Construct the same Pathfinder.Scale=4 navigation grid and complete
    /// map affine basis used by this Unity Level. The canonical game world
    /// owns the live obstacle colliders; refresh static/dynamic clearance
    /// against that world before command-driven path requests.
    pub fn exported_navigation_runtime(
        &self,
    ) -> Result<NavigationRuntime, NativeSnapshotError> {
        let nav = self.source_navigation;
        let grid = NavigationGrid::new(nav.map_width, nav.map_height)
            .map_err(NativeSnapshotError::Navigation)?;
        NavigationRuntime::new(grid, nav.frame)
            .map_err(NativeSnapshotError::Navigation)
    }

    pub fn gameplay_sides(&self) -> [i32; 2] {
        [self.bee_side, self.human_side]
    }

    /// Route a model using the verified source sides in either the frozen
    /// MA-POCA episode or an explicitly authored playable model encounter.
    /// The latter deliberately has no training reward denominators, so
    /// exported_episode() is invalid there. Never permit an unverified
    /// policy group to masquerade as a playable game or a training source.
    pub fn policy_group_sides(&self) -> Result<[i32; 2], NativeSnapshotError> {
        if self.campaign_policy_opponent_side.is_some() {
            if self.source_episode.is_some() ||
                self.source_policy_group.is_none() ||
                self.policy_game_timeout_seconds.is_none()
            {
                return Err(NativeSnapshotError::InvalidEpisodeSource);
            }
            Ok(self.gameplay_sides())
        } else {
            self.exported_episode().map(|episode| episode.sides())
        }
    }

    /// Fresh native coordinator with the exact source *starting* TSV and
    /// all four source-defined discovery denominators per faction. This
    /// starts a NEW native episode; it does not replay Unity's consumed
    /// rewards, action trajectories or elapsed time.
    pub fn exported_episode(
        &self,
    ) -> Result<NativeEpisodeRewardCoordinator, NativeSnapshotError> {
        let source = self.source_episode
            .ok_or(NativeSnapshotError::InvalidEpisodeSource)?;
        let mut episode = NativeEpisodeRewardCoordinator::new(
            source.bee_side, source.human_side,
            source.bee_starting_tsv, source.human_starting_tsv,
            source.timeout_seconds,
        ).map_err(NativeSnapshotError::Episode)?;
        episode.configure_discovery(source.discovery_baselines)
            .map_err(NativeSnapshotError::Episode)?;
        Ok(episode)
    }

    /// The single supported source-scene launch path for a policy-only
    /// native Level. All fallible source/model/side validation is performed
    /// before binding any physical controller. Scripted/unbound RL action
    /// producers must use a full gameplay adapter, not silently stop moving.
    pub fn into_exported_policy_only_level<A>(
        mut self,
        mut setup: NativeExportedPolicyLevelSetup<A>,
    ) -> Result<NativeAuthoredLevel<NativePolicyOnlyMetadata, A>,
        NativePolicyOnlyLevelError>
    {
        if self.source_pool_item_count.is_some_and(|frontier|
            setup.entity_id_allocator.load(
                std::sync::atomic::Ordering::Relaxed,
            ) < frontier
        ) {
            return Err(NativePolicyOnlyLevelError::Snapshot(
                NativeSnapshotError::InvalidSourcePoolFrontier,
            ));
        }
        // Native scene files can own the complete campaign/wave/script
        // contract instead of needing a Unity-export launch wrapper.
        // An external setup remains valid for legacy scenes, but a
        // duplicated definition cannot silently replace source gameplay.
        if let Some(mission) = self.native_mission.take() {
            if (mission.extraction.is_some() && setup.extraction.is_some()) ||
                (mission.survival.is_some() && setup.survival.is_some()) ||
                (mission.demolition.is_some() && setup.demolition.is_some()) ||
                (mission.escort.is_some() && setup.escort.is_some()) ||
                (mission.target_ship.is_some() && setup.target_ship.is_some()) ||
                (mission.campaign_dialogue.is_some() && setup.campaign_dialogue.is_some() &&
                    mission.campaign_dialogue != setup.campaign_dialogue)
            {
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue);
            }
            if !mission.reinforcements.is_empty() {
                if !setup.reinforcements.is_empty() {
                    return Err(NativePolicyOnlyLevelError::InvalidReinforcements(
                        "native scene and launch setup both define reinforcement waves",
                    ));
                }
                setup.reinforcements = mission.reinforcements;
            }
            if !mission.scripted_queues.is_empty() {
                if !setup.scripted_queues.is_empty() {
                    return Err(NativePolicyOnlyLevelError::InvalidScriptedCommands(
                        "native scene and launch setup both define scripted commands",
                    ));
                }
                setup.scripted_queues = mission.scripted_queues;
            }
            setup.extraction = setup.extraction.or(mission.extraction);
            setup.survival = setup.survival.or(mission.survival);
            setup.demolition = setup.demolition.or(mission.demolition);
            setup.escort = setup.escort.or(mission.escort);
            setup.target_ship = setup.target_ship.or(mission.target_ship);
            setup.campaign_dialogue = setup.campaign_dialogue.or(mission.campaign_dialogue);
        }
        if let Some((zone, requires_activation)) = setup.extraction.as_mut().zip(
            setup.campaign_dialogue.and_then(|story|
                story.withdrawal_requires_player_activation()),
        ) {
            if zone.retreat_on_exit { zone.requires_player_activation = requires_activation; }
        }
        for &ship_id in &self.active_policy_ship_ids {
            if !self.source_policy_bindings.contains_key(&ship_id) {
                return Err(NativePolicyOnlyLevelError::InvalidControllerBinding(
                    ship_id,
                ));
            }
        }
        let [bee_side, human_side] = self.gameplay_sides();
        // Unity snapshots describe an ALREADY spawned Stage. Randomizing
        // more asteroids would duplicate its captured physical contents.
        // Standalone native scenes are initial World definitions and can
        // request extra source-palette asteroids using the same spawn RNG,
        // fragments and collision rules as every other gameplay Level.
        let initial_full_asteroids = match self.native_initial_full_asteroids {
            Some(authored) if authored > 0 => {
                if setup.initial_full_asteroids != 0 {
                    return Err(NativePolicyOnlyLevelError::Snapshot(
                        NativeSnapshotError::InvalidNativeLayout(
                            "native scene and host both prescribe initial randomized asteroids",
                        )
                    ));
                }
                authored
            }
            Some(_) => setup.initial_full_asteroids,
            None => 0,
        };
        if setup.game_timeout_seconds.is_some() &&
            (self.source_episode.is_some() || setup.groups.is_some() ||
             self.policy_game_timeout_seconds.is_some())
        {
            // No gameplay author can silently replace an imported source
            // learner deadline, or the fixed playable-policy opponent
            // contract. One physical coordinator owns terminal outcomes.
            return Err(NativePolicyOnlyLevelError::Snapshot(
                NativeSnapshotError::InvalidEpisodeSource,
            ));
        }
        let mut episode = if self.source_episode.is_some() {
            self.exported_episode()
        } else if setup.groups.is_some() &&
            self.campaign_policy_opponent_side.is_none()
        {
            // Models in training still require frozen reward normalization;
            // only an explicitly playable opponent uses normal game rules.
            Err(NativeSnapshotError::InvalidEpisodeSource)
        } else if let Some(timeout) =
            setup.game_timeout_seconds.or(self.policy_game_timeout_seconds)
        {
            NativeEpisodeRewardCoordinator::new_game_with_timeout(
                bee_side, human_side, timeout,
            ).map_err(NativeSnapshotError::Episode)
        } else {
            NativeEpisodeRewardCoordinator::new_game(bee_side, human_side)
                .map_err(NativeSnapshotError::Episode)
        }.map_err(NativePolicyOnlyLevelError::Snapshot)?;
        use bees_gameplay::campaign_dialogue::CampaignDialogueSpec;
        if matches!(setup.campaign_dialogue, Some(CampaignDialogueSpec::TitaniaMinesweeper { .. })) {
            crate::campaign_staging::repair_titania1_fire_tank_links(&mut self.entities)
                .map_err(|_| NativePolicyOnlyLevelError::InvalidCampaignDialogue)?;
        }
        match setup.campaign_dialogue {
            Some(CampaignDialogueSpec::PlutoReinforcements { player_side, scout_id })
                if player_side != human_side || scout_id <= 0 ||
                    !self.pluto_reinforcements_authored(
                        player_side, scout_id, &setup.reinforcements,
                    ) || self.activate_hivemind != Some(false) ||
                    setup.groups.is_some() || setup.survival.is_some() ||
                    setup.demolition.is_some() || setup.escort.is_some() ||
                    setup.extraction.is_some() || setup.target_ship.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::PlutoAnomaly {
                player_side, scout_id, honeybee_id, gunship_id, withdrawal_before_report,
                gunship_briefing_after_entry, gunship_contact_briefing,
            }) if player_side != human_side || scout_id <= 0 ||
                (gunship_contact_briefing && !gunship_briefing_after_entry) ||
                (withdrawal_before_report && !self.source_squads.iter().any(|squad|
                    squad.side == player_side && squad.members.as_slice() == [scout_id])) ||
                honeybee_id <= 0 || gunship_id <= 0 ||
                scout_id == honeybee_id || scout_id == gunship_id ||
                honeybee_id == gunship_id ||
                !self.entities.iter().any(|entity| matches!(
                    entity, NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == scout_id &&
                        ship.side == player_side && ship.ship_type == 18 &&
                        !ship.vitals.is_dead()
                )) ||
                !self.entities.iter().any(|entity| matches!(
                    entity, NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == honeybee_id &&
                        ship.side == bee_side && ship.ship_type == 14 &&
                        !ship.vitals.is_dead()
                )) ||
                !self.pluto_anomaly_handoff_is_authored(
                    player_side, scout_id, honeybee_id, gunship_id, gunship_briefing_after_entry,
                    gunship_contact_briefing, withdrawal_before_report,
                    &setup.reinforcements, &setup.scripted_queues,
                ) ||
                // This encounter is an ordinary source combat Level, not
                // a fabricated reward or independently simulated mission.
                setup.groups.is_some() || setup.survival.is_some() ||
                setup.demolition.is_some() || setup.escort.is_some() ||
                setup.extraction.is_some() ||
                !setup.target_ship.is_some_and(|target|
                    target.attacking_side == player_side &&
                    target.target_ship_id == honeybee_id) =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::TitaniaBeenoculars {
                player_side, under_heavy_fire,
            }) if player_side != human_side ||
                self.activate_hivemind != Some(true) ||
                !setup.survival.is_some_and(|objective|
                    objective.defending_side == player_side &&
                    (objective.seconds - if under_heavy_fire { 480.0 } else { 330.0 })
                        .abs() <= 0.001 &&
                    self.entities.iter().any(|entity| matches!(entity,
                        NativeAuthoredEntity::Ship(ship)
                            if ship.entity_id == objective.protected_ship_id &&
                            ship.side == player_side &&
                            ship.ship_type == bees_sim::ship_assets::HUMAN_TARGET_TYPE &&
                            !ship.vitals.is_dead()))) ||
                !titania_beenoculars_waves_match_source(
                    &setup.reinforcements, self.bounds, bee_side,
                    &self.source_squads, &self.entities,
                ) ||
                setup.groups.is_some() || setup.demolition.is_some() ||
                setup.escort.is_some() || setup.extraction.is_some() ||
                setup.target_ship.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::TitaniaMinesweeper { player_side })
                if player_side != human_side ||
                    !setup.extraction.is_some_and(|zone|
                        zone.player_side == player_side && !zone.retreat_on_exit &&
                        zone.center.unity_equal(Vec2::new(-32.0, 55.0)) &&
                        zone.half_extents.unity_equal(Vec2::new(20.0, 20.0)) &&
                        (zone.activation_radius - 50.0).abs() <= 0.001 &&
                        zone.activation_from_center &&
                        zone.layer == 20) ||
                    !titania_minesweeper_wave_matches_source(
                        &setup.reinforcements, bee_side,
                        &self.source_squads, &self.entities,
                    ) ||
                    setup.groups.is_some() || setup.survival.is_some() ||
                    setup.demolition.is_some() || setup.escort.is_some() ||
                    setup.target_ship.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::NeptuneSeizeMeans { player_side })
                if player_side != human_side ||
                    self.activate_mining != Some(true) ||
                    // The source rescue protects five actual mining
                    // asteroid fields. They belong to the common physics
                    // and economic system used by training and live play.
                    !{
                        let expected = [
                            Vec2::new(80.0, 300.0),
                            Vec2::new(-320.0, -245.0),
                            Vec2::new(-270.0, 390.0),
                            Vec2::new(-20.0, -175.0),
                            Vec2::new(155.0, -120.0),
                        ];
                        let actual = self.entities.iter().filter_map(|entity| match entity {
                            NativeAuthoredEntity::MiningAsteroid { body, .. } =>
                                Some(body.pose.position),
                            _ => None,
                        }).collect::<Vec<_>>();
                        actual.len() == expected.len() && expected.iter().all(|point|
                            actual.iter().filter(|candidate|
                                candidate.unity_equal(*point)).count() == 1)
                    } ||
                    setup.groups.is_some() || setup.survival.is_some() ||
                    setup.demolition.is_some() || setup.escort.is_some() ||
                    setup.extraction.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::PlutoPushback { player_side, speaker_mask })
                if player_side != human_side ||
                    speaker_mask != self.pluto_officer_speaker_mask(player_side) ||
                    self.activate_hivemind != Some(false) ||
                    !self.pluto_pushback_wave_is_authored(player_side,
                        &setup.reinforcements) ||
                    self.source_squads.iter().any(|squad|
                        squad.side == bee_side && !squad.members.is_empty() &&
                        !squad.hivemind.is_some_and(|source|
                            source.hivemind_controlled)) ||
                    setup.groups.is_some() || setup.survival.is_some() ||
                    setup.demolition.is_some() || setup.escort.is_some() ||
                    setup.extraction.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::NeptuneProduction { player_side, .. })
                if player_side != human_side ||
                    self.activate_mining != Some(true) ||
                    self.activate_hivemind != Some(true) ||
                    // Every source Bee squad has exclusive server
                    // command authority, even while its hulls remain
                    // deferred in an as-yet-unfired physical wave.
                    self.source_squads.iter().any(|squad|
                        squad.side == bee_side && !squad.members.is_empty() &&
                        !squad.hivemind.is_some_and(|owner|
                            owner.hivemind_controlled)) ||
                    !setup.extraction.is_some_and(|zone|
                        zone.player_side == player_side && zone.retreat_on_exit &&
                        zone.layer == 20 &&
                        zone.center.unity_equal(Vec2::new(-512.0, 0.0)) &&
                        zone.half_extents.unity_equal(Vec2::new(25.0, 128.0))) ||
                    self.entities.iter().filter(|entity| matches!(
                        entity, NativeAuthoredEntity::MiningAsteroid { .. }
                    )).count() != 5 ||
                    ![
                        Vec2::new(80.0, 300.0),
                        Vec2::new(-320.0, -245.0),
                        Vec2::new(-270.0, 390.0),
                        Vec2::new(-20.0, -175.0),
                        Vec2::new(155.0, -120.0),
                    ].into_iter().all(|expected| self.entities.iter().any(
                        |entity| matches!(entity,
                            NativeAuthoredEntity::MiningAsteroid { body, .. }
                                if body.pose.position.unity_equal(expected)
                        )
                    )) ||
                    !self.starting_positions.is_some_and(|home|
                        usize::try_from(bee_side - 1).ok()
                            .and_then(|index| home.get(index))
                            .is_some_and(|ai|
                                neptune_production_waves_match_source(
                                    &setup.reinforcements, *ai, bee_side,
                                    &self.source_squads, &self.entities))) ||
                    setup.groups.is_some() || setup.survival.is_some() ||
                    setup.demolition.is_some() || setup.escort.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::NeptunePressingForward { player_side, .. })
                if ![bee_side, human_side].contains(&player_side) ||
                    setup.survival.is_some() || setup.demolition.is_some() ||
                    setup.escort.is_some() || setup.extraction.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::UranusOffensive {
                player_side, bumblebee_id, ..
            }) if player_side != human_side ||
                bumblebee_id <= 0 ||
                !self.entities.iter().any(|entity| matches!(entity,
                    NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == bumblebee_id &&
                        ship.side == bee_side && ship.ship_type == 3 &&
                        !ship.vitals.is_dead()
                )) ||
                // Source Scouts gain a real ProximityCollider at Ship.Sight,
                // falling back to MaxRange only for an explicit zero sight.
                // Without that source metadata the discovery trigger would
                // guess a radius, so reject the mission rather than drift.
                self.entities.iter().any(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship)
                        if ship.side == player_side && ship.ship_type == 18 =>
                        self.source_vision.get(&ship.entity_id)
                            .is_none_or(|source| source.source_sight.is_none()),
                    _ => false,
                }) ||
                setup.groups.is_some() || setup.survival.is_some() ||
                setup.demolition.is_some() || setup.escort.is_some() ||
                setup.extraction.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::UranusDefensive { player_side, .. })
                if player_side != human_side ||
                !setup.extraction.is_some_and(|zone|
                    zone.player_side == player_side && zone.retreat_on_exit) ||
                setup.groups.is_some() || setup.survival.is_some() ||
                setup.demolition.is_some() || setup.escort.is_some() ||
                !setup.extraction.is_some_and(|zone|
                    (zone.center - Vec2::new(-512.0, 0.0)).length_squared()
                        <= 0.000001 &&
                    // Source Exit Zone prefab has a 1x1 trigger on layer
                    // 20; CreateCampaignRetreatZone sets scale 50x256.
                    // Wrong bounds would extract a larger/smaller fleet
                    // area and change the actual mission's risk.
                    (zone.half_extents - Vec2::new(25.0, 128.0))
                        .length_squared() <= 0.000001 &&
                    zone.layer == 20) ||
                !uranus_defensive_mining_matches_source(
                    &self.entities, self.randomize_mining_asteroids,
                    self.mining_asteroid_spawn_count_range,
                    self.mining_asteroid_positions.as_deref(),
                ) ||
                !self.starting_positions.is_some_and(|home|
                    usize::try_from(bee_side - 1).ok()
                        .and_then(|index| home.get(index))
                        .is_some_and(|ai|
                            uranus_defensive_waves_match_source(
                                &setup.reinforcements, *ai, bee_side,
                                &self.source_squads, &self.entities))) =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::UranusNewThreat {
                player_side, barges, ..
            }) if ![bee_side, human_side].contains(&player_side) ||
                // The warning is authored for the 60-second wave only.
                // A scene without that genuine wave cannot advertise the
                // full rescue story.
                !self.starting_positions.is_some_and(|home|
                    usize::try_from(bee_side - 1).ok()
                        .and_then(|index| home.get(index))
                        .is_some_and(|ai|
                            uranus_new_threat_wave_matches_source(
                                &setup.reinforcements, *ai, bee_side,
                                &self.source_squads, &self.entities))) ||
                setup.survival.is_some() || setup.demolition.is_some() ||
                setup.escort.is_some() || setup.extraction.is_some() ||
                barges.iter().any(|id| *id <= 0) ||
                barges[0] == barges[1] || barges[0] == barges[2] ||
                barges[1] == barges[2] ||
                !barges.iter().all(|id| self.entities.iter().any(|entity| matches!(
                    entity, NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == *id && ship.side == player_side &&
                        ship.ship_type == 0 && !ship.vitals.is_dead()
                ))) ||
                !self.source_squads.iter().any(|squad| squad.side == player_side &&
                    squad.members.len() == 3 &&
                    barges.iter().all(|id| squad.members.contains(id)) &&
                    setup.scripted_queues.iter().any(|plan|
                        plan.squad_item_id == squad.item_id && !plan.repeat &&
                        matches!(plan.activation,
                            crate::policy_only_metadata::NativeScriptedActivation::Immediate) &&
                        matches!(plan.orders.as_slice(),
                            [crate::policy_only_metadata::NativeScriptedOrder::MoveToPoint {
                                destination
                            }] if destination.unity_equal(Vec2::ZERO)))) =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            Some(CampaignDialogueSpec::PlutoEvacuation {
                player_side, protected_ship_id, speaker_mask,
            }) if player_side != human_side ||
                    speaker_mask != self.pluto_officer_speaker_mask(player_side) ||
                    !setup.survival.is_some_and(|objective|
                    objective.defending_side == player_side &&
                    objective.protected_ship_id == protected_ship_id &&
                    (objective.seconds - 300.49).abs() <= 0.01) ||
                    !self.entities.iter().any(|entity| matches!(entity,
                        NativeAuthoredEntity::Ship(ship)
                            if ship.entity_id == protected_ship_id &&
                            ship.side == player_side &&
                            ship.ship_type == bees_sim::ship_assets::HUMAN_TARGET_TYPE &&
                            !ship.vitals.is_dead() &&
                            ship.vitals.health() == ship.vitals.max_health())) ||
                    setup.extraction.is_some() || setup.demolition.is_some() ||
                    setup.escort.is_some() =>
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue),
            _ => {}
        }
        // Titania I observes the current deployed fleets continuously.
        // Killing the last patrol before the 90s callback is a real
        // victory; the original campaign cancels that pending timer.
        if let Some(CampaignDialogueSpec::TitaniaMinesweeper { player_side }) =
            setup.campaign_dialogue
        {
            episode.resolve_deployed_fleet_elimination(player_side)
                .map_err(NativeSnapshotError::Episode)
                .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        }
        // Uranus II installs its Bee-defeat victory trigger only after
        // the sixth 600-second wave. If the Bee fleet is exhausted sooner,
        // the player can still mine or withdraw, and the native episode
        // must not end before that final physical callback. The shared
        // terminal checks the real roster one tick after wave admission.
        if matches!(setup.campaign_dialogue,
            Some(CampaignDialogueSpec::UranusDefensive { .. } |
                 CampaignDialogueSpec::NeptuneProduction { .. }))
        {
            // Neptune II similarly installs its Bee-elimination victory
            // trigger only when the 480-second wave starts. Until then,
            // temporary gaps between genuine arrivals are not victories.
            let final_gate_seconds = if matches!(setup.campaign_dialogue,
                Some(CampaignDialogueSpec::NeptuneProduction { .. }))
            { 480.0 } else { 600.0 };
            episode.defer_side_elimination_until_after(
                bee_side, final_gate_seconds, self.fixed_dt_seconds,
            ).map_err(NativeSnapshotError::Episode)
             .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        }
        if let Some(objective) = setup.survival {
            let target_is_live_ally = self.entities.iter().any(|entity| matches!(
                entity,
                NativeAuthoredEntity::Ship(ship) if ship.entity_id == objective.protected_ship_id &&
                    ship.side == objective.defending_side && !ship.vitals.is_dead()
            ));
            if setup.extraction.is_some() || !target_is_live_ally {
                return Err(NativePolicyOnlyLevelError::InvalidSurvivalObjective);
            }
            episode.arm_survival(objective, self.fixed_dt_seconds)
                .map_err(NativeSnapshotError::Episode)
                .map_err(NativePolicyOnlyLevelError::Snapshot)?;
            if matches!(setup.campaign_dialogue,
                Some(CampaignDialogueSpec::TitaniaBeenoculars { .. }))
            {
                // Titania2EnhancementGuard / StartTitania2Enhancements:
                // the target is a real HumanTarget, made fully healthy at
                // 10,000 HP when the briefing ends. Native play holds
                // physics during the briefing, so applying that authored
                // change once during construction is equivalent. Generic
                // survival objectives keep their imported ship health.
                let target = self.entities.iter_mut().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship)
                        if ship.entity_id == objective.protected_ship_id => Some(ship),
                    _ => None,
                }).ok_or(NativePolicyOnlyLevelError::InvalidCampaignDialogue)?;
                if target.ship_type != bees_sim::ship_assets::HUMAN_TARGET_TYPE {
                    return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue);
                }
                target.vitals.set_full_health_capacity(10_000)
                    .map_err(|_| NativePolicyOnlyLevelError::InvalidCampaignDialogue)?;
                target.original_health = 10_000;
                // Unity CreateHumanTarget(Titania2Center) runs when the
                // briefing ends. The native briefing holds physics, so
                // placing this same real hull during Level construction
                // preserves the gameplay start without a second spawn.
                target.motion.position = bees_gameplay::campaign_dialogue::TITANIA_II_CENTER;
            }
        }
        if let Some(objective) = setup.demolition {
            let target_is_live_object = self.entities.iter().any(|entity| matches!(
                entity,
                NativeAuthoredEntity::MapObject { object, body }
                    if object.entity_id == objective.target_map_object_id &&
                    object.health > 0 && body.active
            ));
            if setup.survival.is_some() || setup.extraction.is_some() ||
                !target_is_live_object
            {
                return Err(NativePolicyOnlyLevelError::InvalidDemolitionObjective);
            }
            episode.arm_demolition(objective, self.fixed_dt_seconds)
                .map_err(NativeSnapshotError::Episode)
                .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        }
        if let Some(objective) = setup.target_ship {
            let target_is_real_opponent = self.entities.iter().any(|entity| matches!(
                entity, NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == objective.target_ship_id &&
                    ship.side != objective.attacking_side &&
                    !ship.vitals.is_dead()
            ));
            // A named target must be physically present from tick zero.
            // Otherwise an intentionally deferred future hull would be
            // indistinguishable from a destroyed one before admission.
            let deferred_target = setup.reinforcements.iter().any(|wave|
                wave.squad_item_ids.iter().any(|squad_id|
                    self.source_squads.iter().any(|squad|
                        squad.item_id == *squad_id &&
                        squad.members.contains(&objective.target_ship_id)
                    )
                )
            );
            if !target_is_real_opponent || deferred_target ||
                setup.extraction.is_some() || setup.groups.is_some() ||
                setup.survival.is_some() || setup.demolition.is_some() ||
                setup.escort.is_some()
            {
                return Err(NativePolicyOnlyLevelError::InvalidCampaignDialogue);
            }
            episode.arm_target_ship(objective)
                .map_err(NativeSnapshotError::Episode)
                .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        }
        if let Some(objective) = setup.escort {
            let valid_target = self.entities.iter().any(|entity| matches!(
                entity,
                NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == objective.escorted_ship_id &&
                    ship.side == objective.escorting_side &&
                    ship.motion.mobile && !ship.vitals.is_dead()
            ));
            let target_squad = self.source_squads.iter().find(|squad|
                squad.members.contains(&objective.escorted_ship_id)
            ).map(|squad| squad.item_id);
            let is_deferred = setup.reinforcements.iter().any(|wave|
                wave.squad_item_ids.iter().any(|&item| Some(item) == target_squad));
            if setup.survival.is_some() || setup.demolition.is_some() ||
                !setup.extraction.is_some_and(|zone|
                    zone.player_side == objective.escorting_side) ||
                !valid_target || target_squad.is_none() || is_deferred
            {
                return Err(NativePolicyOnlyLevelError::InvalidEscortObjective);
            }
            episode.arm_escort(objective, self.fixed_dt_seconds)
                .map_err(NativeSnapshotError::Episode)
                .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        }
        let agents = self.exported_policy_agents(&setup.model_slots)
            .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        if agents.iter().any(|agent|
            agent.side != bee_side && agent.side != human_side
        ) {
            return Err(NativePolicyOnlyLevelError::Snapshot(
                NativeSnapshotError::InvalidEpisodeSource,
            ));
        }
        let sides = vec![
            AuthoredPolicySide {
                side: bee_side,
                exploration: TeamExplorationGrid::new(),
            },
            AuthoredPolicySide {
                side: human_side,
                exploration: TeamExplorationGrid::new(),
            },
        ];
        let navigation = self.exported_navigation_runtime()
            .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        self.bind_exported_policy_ships()
            .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        let dt = self.fixed_dt_seconds;
        let mut reinforcements = setup.reinforcements;
        self.materialize_saved_squad_reinforcements(&mut reinforcements)
            .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        if let Some(frontier) = self.source_pool_item_count {
            setup.entity_id_allocator.fetch_max(
                frontier, std::sync::atomic::Ordering::Relaxed,
            );
        }
        // Campaign roster restoration retains vacant SavedSquad identities
        // but excludes them from the physical Level. Keep the source-side
        // identity just for validating authored mission references.
        let vacant_squads = self.source_squads.iter()
            .filter(|squad| squad.members.is_empty())
            .map(|squad| (squad.item_id, squad.side))
            .collect::<HashMap<_, _>>();
        let loaded_squads = self.source_squads.iter()
            .filter(|squad| squad.saved_squad_is_loaded_into_level == Some(true))
            .map(|squad| squad.item_id)
            .collect::<HashSet<_>>();
        let mut authored = self.into_policy_only_level(NativePolicyOnlyLevelSetup {
            world_id: setup.world_id,
            level_id: setup.level_id,
            seed: setup.seed,
            environment_seed: setup.environment_seed,
            broadphase_cell_size: setup.broadphase_cell_size,
            decision_period: setup.decision_period,
            decision_period_by_model_slot: setup.decision_period_by_model_slot,
            // Native initial worlds can author fresh random asteroids;
            // imported Unity snapshots preserve their captured population.
            initial_full_asteroids,
            episode,
            groups: setup.groups,
            navigation,
            ship_catalog: setup.ship_catalog,
            policy_agents: agents,
            sides,
            allocate_minion: setup.allocate_minion,
        })?;
        authored.entity_id_allocator = Some(Arc::clone(&setup.entity_id_allocator));
        authored.extraction = setup.extraction;
        authored.campaign_dialogue = setup.campaign_dialogue;
        authored.collision_asteroid_timer = setup.collision_asteroid_timer;
        // Validate scripted ownership against the complete source roster
        // before wave extraction removes deferred squads from the initial
        // scene. Deferred orders activate only after real deployment.
        let deferred_squads = setup.reinforcements.iter()
            .flat_map(|wave| wave.squad_item_ids.iter().copied())
            .collect::<std::collections::HashSet<_>>();
        let entry_squads = setup.reinforcements.iter()
            .filter(|wave| wave.entry.is_some_and(|position|
                !position.unity_equal(Vec2::ZERO)))
            .flat_map(|wave| wave.squad_item_ids.iter().copied())
            .collect::<std::collections::HashSet<_>>();
        // A ship already dead in the imported initial scene cannot emit
        // a future damage, combat-death, extraction or warp event. Reject
        // those authored gates before a mission is launched rather than
        // letting a dependent squad wait forever.
        let known_ships = authored.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                Some(ship.entity_id),
            _ => None,
        }).collect::<std::collections::HashSet<_>>();
        // Exact Pluto evacuation cues must name the physical source that
        // can emit them: a live Yellow Jacket contact, or a live authored
        // Split Shot mount at its real weapon slot.
        let campaign_player_side = authored.campaign_dialogue
            .map(|story| story.player_side());
        let known_yellow_jackets = authored.entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() &&
                    campaign_player_side.is_some_and(|side|
                        ship.side > 0 && ship.side != side) &&
                    matches!(&ship.special,
                        Some(crate::ship_specials::NativeAuthoredShipSpecial::YellowJacket { .. })) =>
                    Some(ship.entity_id),
                _ => None,
            }
        ).collect::<std::collections::HashSet<_>>();
        let known_player_ships = authored.entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() &&
                    campaign_player_side == Some(ship.side) => Some(ship.entity_id),
                _ => None,
            }
        ).collect::<std::collections::HashSet<_>>();
        let known_splitter_weapons = authored.entities.iter().flat_map(|entity|
            match entity {
                NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                    ship.turrets.iter().filter_map(|turret| {
                        let slot = u8::try_from(turret.slot).ok()?;
                        (turret.spec.weapon_type == 9 &&
                            turret.spec.projectile_type == 9 && slot < 5)
                            .then_some((ship.entity_id, slot))
                    }).collect::<Vec<_>>(),
                _ => Vec::new(),
            }
        ).collect::<std::collections::HashSet<_>>();
        let known_map_objects = authored.entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::MapObject { object, body }
                    if object.health > 0 && body.active => Some(object.entity_id),
                _ => None,
            }
        ).collect::<std::collections::HashSet<_>>();
        let known_mining_asteroids = authored.entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::MiningAsteroid { obstacle, body }
                    if body.active => Some(obstacle.entity_id),
                _ => None,
            }
        ).collect::<std::collections::HashSet<_>>();
        // Fire Tank scripting must bind to a real live source CanisterBomb,
        // not just an arbitrary hidden MapObject ID in a script. Gameplay
        // discovery and collider health remain in the shared CombatWorld.
        let authored_fire_tanks = if matches!(authored.campaign_dialogue,
            Some(CampaignDialogueSpec::TitaniaMinesweeper { .. }))
        {
            authored.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::MapObject { object, body }
                    if object.kind == bees_sim::map_object::MapObjectKind::FireTank &&
                        object.health > 0 && body.active => Some(object.entity_id),
                _ => None,
            }).collect::<std::collections::HashSet<_>>()
        } else { std::collections::HashSet::new() };
        authored.metadata.stage_scripted_queues(
            &authored.squads, setup.scripted_queues, &deferred_squads,
            &entry_squads, &known_ships, &known_yellow_jackets,
            &known_player_ships, &known_splitter_weapons, &known_map_objects,
            &known_mining_asteroids, &vacant_squads,
            setup.demolition.map(|objective|
                (objective.attacking_side, objective.target_map_object_id)),
            &authored_fire_tanks, dt, authored.campaign_dialogue,
        ).map_err(NativePolicyOnlyLevelError::InvalidScriptedCommands)?;
        authored.stage_reinforcements(
            reinforcements, dt, &vacant_squads, &loaded_squads,
        )
            .map_err(NativePolicyOnlyLevelError::InvalidReinforcements)?;
        if let Some(story) = authored.campaign_dialogue {
            let player_side = story.player_side();
            let factory_present = authored.entities.iter().any(|entity| matches!(entity,
                NativeAuthoredEntity::Ship(ship) if ship.side == player_side &&
                    ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE &&
                    !ship.vitals.is_dead()));
            if factory_present {
                let mut ore = authored.entities.iter().filter_map(|entity| match entity {
                    NativeAuthoredEntity::MiningAsteroid { obstacle, body } if body.active =>
                        obstacle.vitals.and_then(|vitals| u64::try_from(vitals.original_health).ok()),
                    _ => None,
                }).peekable();
                if ore.peek().is_some() || authored.metadata.activate_mining == Some(true) {
                    authored.metadata.campaign_mining_capacity =
                        Some(ore.fold(0_u64, u64::saturating_add));
                }
            }
        }
        if let Some(CampaignDialogueSpec::TitaniaBeenoculars { player_side, .. }) =
            authored.campaign_dialogue
        {
            // Source moves the original player fleet before briefing and
            // before new enemy squads are added. Deferred wave ships were
            // removed above, so only the actual starting roster is staged.
            authored.stage_titania2_player_fleet(player_side)
                .map_err(NativePolicyOnlyLevelError::InvalidCampaignPlacement)?;
        }
        Ok(authored)
    }

    /// Compose observation-capable policy agents exclusively from verified
    /// source-bound Unity controllers. Only *model slots* remain external:
    /// the host must resolve the requested checkpoint/learner matchup
    /// before invoking this function. An unknown team is an error, not
    /// a default policy or substituted model.
    pub fn exported_policy_agents(
        &self, model_slots: &HashMap<u8, u32>,
    ) -> Result<Vec<AuthoredPolicyAgent>, NativeSnapshotError> {
        let mut ids: Vec<_> = self.source_policy_bindings.keys()
            .copied().collect();
        ids.sort_unstable();
        let mut agents = Vec::with_capacity(ids.len());
        for ship_id in ids {
            let binding = self.source_policy_bindings.get(&ship_id)
                .expect("enumerated source-bound ship");
            let input = self.source_policy_inputs.get(&ship_id)
                .ok_or(NativeSnapshotError::InvalidPolicySource(ship_id))?;
            let model_slot = *model_slots.get(&binding.team_id)
                .ok_or(NativeSnapshotError::MissingModelSlot(binding.team_id))?;
            let side = self.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == ship_id => Some(ship.side),
                _ => None,
            }).ok_or(NativeSnapshotError::UnknownPolicyShip(ship_id))?;
            let source_group_agent_id = self.source_policy_group.as_ref()
                .and_then(|group| group.participants.iter().find(|member|
                    member.ship_id == ship_id
                )).map(|member| member.agent_id);
            agents.push(AuthoredPolicyAgent {
                ship_id,
                side,
                source_group_agent_id,
                route: NativePolicyRoute {
                    team_id: binding.team_id, model_slot,
                },
                frame: binding.frame,
                // Team policies change across self-play episodes. Read the
                // current binding, not the immutable first-episode source
                // controller's movement flag, so observations and physical
                // policy commands agree after every team permutation.
                controller: ControlledShipPerception {
                    movement_disabled_for_team: binding.movement_disabled,
                    ..input.controller
                },
                capability: input.capability,
                parent_carrier_id: input.parent_carrier_id,
                own_weapons: input.own_weapons,
            });
        }
        Ok(agents)
    }

    /// Finish ONE actual imported Level without creating a separate combat
    /// backend or estimated ship/weapon/squad values. Every supplied policy
    /// agent must match one previously bound native ship on the same side;
    /// likewise no bound policy ship may lack its source observation route.
    pub fn into_policy_only_level<A>(
        self,
        setup: NativePolicyOnlyLevelSetup<A>,
    ) -> Result<NativeAuthoredLevel<NativePolicyOnlyMetadata, A>,
        NativePolicyOnlyLevelError>
    {
        let mut bound_sides = HashMap::new();
        for entity in &self.entities {
            if let NativeAuthoredEntity::Ship(ship) = entity {
                if ship.policy.is_some() {
                    bound_sides.insert(ship.entity_id, ship.side);
                }
            }
        }
        for agent in &setup.policy_agents {
            if self.source_policy_bindings.get(&agent.ship_id)
                .is_some_and(|source| source.team_id != agent.route.team_id) ||
                bound_sides.remove(&agent.ship_id) != Some(agent.side) {
                return Err(NativePolicyOnlyLevelError::InvalidControllerBinding(
                    agent.ship_id,
                ));
            }
        }
        if let Some((&ship_id, _)) = bound_sides.iter().next() {
            return Err(NativePolicyOnlyLevelError::InvalidControllerBinding(
                ship_id,
            ));
        }
        for &ship_id in self.source_policy_bindings.keys() {
            if !self.entities.iter().any(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) =>
                    ship.entity_id == ship_id && ship.policy.is_some(),
                _ => false,
            }) {
                return Err(NativePolicyOnlyLevelError::InvalidControllerBinding(
                    ship_id,
                ));
            }
        }

        let squads = self.squads_for_level(setup.level_id)
            .map_err(NativePolicyOnlyLevelError::Snapshot)?;
        let pluto_tutorial_controls = if let Some(
            CampaignDialogueSpec::PlutoReinforcements { player_side, scout_id },
        ) = setup.campaign_dialogue {
            let owners = self.source_squads.iter()
                .filter(|source| !source.members.is_empty())
                .zip(&squads)
                .filter(|(source, _)| source.side == player_side &&
                    source.player_permissions.user_controlled)
                .map(|(source, squad)| (source, squad.owner))
                .collect::<Vec<_>>();
            let scout = owners.iter().find_map(|(source, owner)|
                source.members.contains(&scout_id).then_some(*owner)
            ).ok_or(NativePolicyOnlyLevelError::InvalidCampaignDialogue)?;
            let others = owners.iter().filter_map(|(_, owner)|
                (*owner != scout).then_some(*owner)
            ).collect::<Vec<_>>();
            Some((scout, others))
        } else { None };
        let queen_templates = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => match &ship.special {
                Some(NativeAuthoredShipSpecial::Queen { minions, .. }) =>
                    Some((ship.entity_id, Arc::clone(minions))),
                _ => None,
            },
            _ => None,
        }).collect();
        let beacon_templates = self.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => match &ship.special {
                Some(NativeAuthoredShipSpecial::Scout { beacon, .. }) =>
                    Some((ship.entity_id, Arc::clone(beacon))),
                _ => None,
            },
            _ => None,
        }).collect();
        let mut metadata = NativePolicyOnlyMetadata::new(
            self.bounds,
            setup.navigation,
            self.activate_collision_asteroids,
            self.fleet,
            setup.ship_catalog,
            self.authored_ship_perceptions,
            self.source_vision,
            self.source_static_discovery_values,
            setup.policy_agents,
            setup.sides,
            beacon_templates,
            NativeSourcePlayerInputs {
                human_side: self.human_side,
                has_obstacles: self.has_obstacles,
                ships: self.source_formation,
                commands: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads).map(|(source, squad)|
                    (squad.owner, bees_gameplay::player_inputs::NativePlayerCommandInputs {
                        is_carrier_squad: source.is_carrier_squad,
                        shooting: source.shooting, settings: self.command_settings,
                    })).collect(),
                squads: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
                    .map(|(source, squad)| (squad.owner, source.player_permissions)).collect(),
                chasing: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
                    .filter_map(|(source, squad)| source.should_chase.then_some(squad.owner))
                    .collect(),
                matching_speeds: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
                    .filter_map(|(source, squad)| source.matching_speed
                        .map(|speed| (squad.owner, speed)))
                    .collect(),
                cease_fire: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
                    .filter_map(|(source, squad)| source.cease_fire
                        .map(|enabled| (squad.owner, enabled)))
                    .collect(),
                squad_colors: self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
                    .filter_map(|(source, squad)| source.custom_color_rgb
                        .map(|rgb| (squad.owner, rgb)))
                    .collect(),
            },
        ).map_err(NativePolicyOnlyLevelError::Metadata)?;
        metadata.configure_decision_periods_by_model_slot(
            setup.decision_period_by_model_slot,
        ).map_err(NativePolicyOnlyLevelError::Metadata)?;
        metadata.install_queen_templates(queen_templates)
            .map_err(NativePolicyOnlyLevelError::Metadata)?;
        metadata.set_campaign_codex(setup.campaign_codex);
        if let Some((scout, others)) = pluto_tutorial_controls {
            metadata.configure_pluto_tutorial_controls(scout, others);
        }
        metadata.targeting_context = self.targeting_context;
        metadata.activate_mining = self.activate_mining;
        metadata.activate_fog_of_war = self.activate_fog_of_war;
        metadata.hivemind_active = self.activate_hivemind;
        metadata.hivemind_initial_delay_seconds = self.hivemind_initial_command_delay_seconds;
        metadata.hivemind_starting_positions = self.starting_positions;
        metadata.hivemind_squads = self.source_squads.iter()
                    .filter(|source| !source.members.is_empty()).zip(&squads)
            .filter_map(|(source, squad)| source.hivemind.map(|inputs| (squad.owner, inputs)))
            .collect();
        let rl_training_obstacle_corridor_half_width =
            if self.source_episode.is_some() && self.randomize_static_obstacles {
                self.entities.iter().filter_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.policy.is_some() => Some(
                        (ship.game_movement.half_width.powi(2) +
                            ship.game_movement.half_height.powi(2)).sqrt() + 1.0,
                    ),
                    _ => None,
                }).reduce(f32::max)
            } else { None };
        Ok(NativeAuthoredLevel {
            entity_id_allocator: None,
            carrier_deck_configuration: self.carrier_deck_configuration,
            reserved_ship_ids: Vec::new(),
            extraction: None,
            campaign_dialogue: None,
            weapon_rank_frame: if self.schema_version >= 23 { self.source_frame_count } else { None },
            level_geometry: (self.schema_version >= 22).then_some(NativeLevelGeometry {
                map_bounds: self.bounds, has_obstacles: self.has_obstacles,
            }),
            world_id: setup.world_id,
            seed: setup.seed,
            broadphase_bounds: self.bounds,
            broadphase_cell_size: setup.broadphase_cell_size,
            decision_period: setup.decision_period,
            shots_harmless: self.shots_harmless,
            lethal_map_borders: self.lethal_map_borders,
            constrain_map_borders: self.constrain_map_borders,
            entities: self.entities,
            initial_projectiles: self.initial_projectiles,
            initial_projectile_roots: self.initial_projectile_roots,
            squads,
            initial_full_asteroids: setup.initial_full_asteroids,
            randomize_mining_asteroids: self.randomize_mining_asteroids,
            mining_asteroid_spawn_count_range: self.mining_asteroid_spawn_count_range,
            mining_asteroid_positions: self.mining_asteroid_positions,
            randomize_static_obstacles: self.randomize_static_obstacles,
            rl_training_obstacle_corridor_half_width,
            rl_training_obstacle_seed: (self.source_episode.is_some() &&
                self.randomize_static_obstacles).then_some(setup.environment_seed),
            collision_asteroid_timer: None,
            spawn_map_geometry: Some((
                self.bounds,
                Vec2::new(
                    (self.source_navigation.map_width / 2.0).floor(),
                    (self.source_navigation.map_height / 2.0).floor(),
                ),
            )),
            episode: setup.episode,
            groups: setup.groups,
            metadata,
            allocate_minion: setup.allocate_minion,
        })
    }

    /// Derive the *current* lifetime token from the source's unique ItemId,
    /// not from a pooled GameObject pointer, reusable squad number or SavedSquad.
    /// The caller supplies the actual distinct Level identity used by HiveMind.
    pub fn squads_for_level(
        &self, level_id: i64,
    ) -> Result<Vec<NativeAuthoredSquad>, NativeSnapshotError> {
        if level_id <= 0 {
            return Err(NativeSnapshotError::InvalidSquad(level_id));
        }
        // Empty saved squads remain in the campaign fleet editor but do
        // not create empty live SquadLifetime entries: CombatWorld and its
        // shared gameplay roster require at least one physical member.
        Ok(self.source_squads.iter().filter(|source|
            !source.members.is_empty()).map(|source|
            NativeAuthoredSquad {
                command_bans: source.command_bans.clone(),
                name: source.name.clone(),
                hotkey_number: source.hotkey_number,
                original_squad_count: source.original_squad_count,
                owner: SquadLifetime {
                    level_id, squad_id: source.item_id,
                    lifecycle_id: source.item_id as u64,
                },
                side: source.side,
                members: source.members.clone(),
                mother_squad_item_id: source.mother_squad_item_id,
                queen_id: source.queen_id,
                queen_wave_sequence: source.queen_wave_sequence,
                initial_move_command: source.initial_move_command,
                initial_aggressive_command: source.initial_aggressive_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredAggressiveCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                        state: command.state.clone(),
                    }
                ),
                initial_circle_command: source.initial_circle_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredCircleCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        state: command.state,
                    }
                ),
                initial_friendly_command: source.initial_friendly_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredFriendlyCommand {
                        sequence: command.sequence,
                        target: SquadLifetime {
                            level_id, squad_id: command.target_squad_item_id,
                            lifecycle_id: command.target_squad_item_id as u64,
                        },
                        guard_position: command.guard_position,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                    }
                ),
                initial_charge_command: source.initial_charge_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredChargeCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                    }
                ),
                initial_bombing_command: source.initial_bombing_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredBombingCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        fast_poll: command.fast_poll,
                        timer_loops: command.timer_loops,
                        strikers: command.strikers.clone(),
                    }
                ),
                initial_mining_command: source.initial_mining_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredMiningCommand {
                        sequence: command.sequence,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        state: command.state.clone(),
                    }
                ),
                initial_patrol_command: source.initial_patrol_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredPatrolCommand {
                        sequence: command.sequence,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        corners: command.corners,
                    }
                ),
                initial_hold_command: source.initial_hold_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredHoldCommand {
                        sequence: command.sequence,
                        shooting: command.shooting,
                        timeout: command.timeout,
                    }
                ),
                initial_scouting_command: source.initial_scouting_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredScoutingCommand {
                        sequence: command.sequence,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                        state: bees_gameplay::commands::NativeScoutingInitialState {
                            scout_ids: command.scout_ids.clone(),
                            beacon_timer: command.beacon_timer,
                            after_sighting: command.after_sighting,
                        },
                        max_random_distance: self.command_settings.ai_random_max_distance,
                    }
                ),
                initial_heal_command: source.initial_heal_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredHealCommand {
                        sequence: command.sequence,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        state: command.state.clone(),
                    }
                ),
                initial_full_retreat_command: source.initial_full_retreat_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredFullRetreatCommand {
                        sequence: command.sequence,
                        gate_id: command.gate_id,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                        state: command.state.clone(),
                    }
                ),
                initial_swipe_command: source.initial_swipe_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredSwipeCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        kind: command.kind,
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        state: command.state.clone(),
                    }
                ),
                initial_in_and_out_command: source.initial_in_and_out_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredInAndOutCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        command_poll: command.command_poll,
                        state: command.state.clone(),
                    }
                ),
                initial_retreat_command: source.initial_retreat_command.as_ref().map(|command|
                    crate::scene_builder::NativeAuthoredRetreatCommand {
                        sequence: command.sequence,
                        enemy: SquadLifetime {
                            level_id, squad_id: command.enemy_squad_item_id,
                            lifecycle_id: command.enemy_squad_item_id as u64,
                        },
                        shooting: command.shooting,
                        state: command.state.clone(),
                    }
                ),
            }
        ).collect())
    }


    /// Bind an actual source policy controller to one imported physical ship.
    /// The caller supplies its episode frame, cease-fire and mobility flags;
    /// imported native turrets retain exactly their authored mount and shot
    /// specifications. Never attach to a nonexistent/previously bound ship.
    /// Attach every *exported* real Unity controller and its actual
    /// randomized episode frame. Return the ship IDs and source team IDs
    /// needed to select genuine loaded model slots, never placeholder
    /// policy outputs. Preflight avoids partial mutation on ordinary
    /// duplicate-bind failures; a failed snapshot must be discarded.
    pub fn bind_exported_policy_ships(
        &mut self,
    ) -> Result<Vec<(i64, u8)>, NativeSnapshotError> {
        let mut source: Vec<_> = self.source_policy_bindings.iter()
            .map(|(&id, &binding)| (id, binding))
            .collect();
        source.sort_unstable_by_key(|entry| entry.0);
        for &(ship_id, _) in &source {
            let ship = self.entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship)
                    if ship.entity_id == ship_id => Some(ship),
                _ => None,
            }).ok_or(NativeSnapshotError::UnknownPolicyShip(ship_id))?;
            if ship.policy.is_some() {
                return Err(NativeSnapshotError::AlreadyBound(ship_id));
            }
        }
        for &(ship_id, binding) in &source {
            self.bind_policy_ship(
                ship_id, binding.frame, binding.movement_disabled,
                binding.cease_fire,
            )?;
        }
        Ok(source.into_iter()
            .map(|(ship_id, binding)| (ship_id, binding.team_id))
            .collect())
    }

    pub fn bind_policy_ship(
        &mut self,
        ship_id: i64,
        frame: PolicyFrame,
        movement_disabled: bool,
        cease_fire: bool,
    ) -> Result<(), NativeSnapshotError> {
        let ship = self.entities.iter_mut().find_map(|entry| match entry {
            NativeAuthoredEntity::Ship(ship) if ship.entity_id == ship_id =>
                Some(ship),
            _ => None,
        }).ok_or(NativeSnapshotError::UnknownPolicyShip(ship_id))?;
        if ship.policy.is_some() {
            return Err(NativeSnapshotError::AlreadyBound(ship_id));
        }
        ship.cease_fire = cease_fire;
        ship.policy = Some(NativeAuthoredPolicy {
            frame, movement_disabled,
        });
        Ok(())
    }

    pub fn read(path: &Path) -> Result<Self, NativeSnapshotError> {
        let source = fs::read_to_string(path).map_err(|error| NativeSnapshotError::Read {
            path: path.to_path_buf(), error,
        })?;
        Self::parse(&source)
    }

    pub fn parse(json: &str) -> Result<Self, NativeSnapshotError> {
        let catalog = ShipAssetCatalog::embedded().map_err(NativeSnapshotError::ShipCatalog)?;
        Self::parse_with_ship_catalog(json, &catalog)
    }

    /// One native scene authoring boundary for the game and headless runner.
    /// Legacy Unity snapshots retain their original strict importer while
    /// explicit native_game_schema files construct the same owned world
    /// without a Unity scene, editor, GameObject or source-only defaults.
    pub fn parse_scene_with_assets(
        json: &str, assets: &NativeSceneAssets,
    ) -> Result<Self, NativeSnapshotError> {
        #[derive(Deserialize)]
        struct Format { #[serde(default)] native_game_schema: Option<u32> }
        let format: Format = serde_json::from_str(json)
            .map_err(NativeSnapshotError::Malformed)?;
        if format.native_game_schema.is_some() {
            let scene = Self::parse_native_game_scene(
                json, assets.ship_catalog(), assets.box_catalog(),
                assets.polygon_catalog(), assets.collision_asteroid_catalog(),
            )?;
            // The loaded Stage supplies the real collision matrix,
            // asteroid pool and fragment palette. A different native
            // scene's Stage cannot silently inherit those physical rules.
            if scene.stage_name != assets.stage_name() {
                return Err(NativeSnapshotError::InvalidNativeLayout(
                    "native game scene Stage does not match loaded physical assets",
                ));
            }
            if scene.entities.iter().any(|entity|
                matches!(entity, NativeAuthoredEntity::FullCollisionAsteroid {
                    profile, is_shard, ..
                } if !(if *is_shard {
                    assets.has_stage_shard_prefab(profile.prefab_number)
                } else {
                    assets.has_stage_asteroid_prefab(profile.prefab_number)
                }) || !assets.has_stage_asteroid_speed(profile.speed))
                || matches!(entity, NativeAuthoredEntity::AsteroidPiece(piece)
                    if !assets.has_stage_piece_prefab(piece.prototype.prefab_number) ||
                        !assets.has_stage_fragment_speed(piece.prototype.speed))
            ) {
                return Err(NativeSnapshotError::InvalidNativeLayout(
                    "native asteroid or fragment prefab and Create-time speed must be in the authored Stage pool",
                ));
            }
            Ok(scene)
        } else {
            Self::parse_with_ship_catalog(json, assets.ship_catalog())
        }
    }

    /// Reuse the Stage's immutable hull catalog when many arenas share a source.
    pub fn parse_with_ship_catalog(json: &str, catalog: &ShipAssetCatalog) -> Result<Self, NativeSnapshotError> {
        let raw: UnitySnapshot = serde_json::from_str(json)
            .map_err(NativeSnapshotError::Malformed)?;
        if !(20..=SNAPSHOT_VERSION).contains(&raw.schema_version) {
            return Err(NativeSnapshotError::UnsupportedSchema(raw.schema_version));
        }
        let raw_saved_roster = match (raw.schema_version >= 70,
            raw.saved_squad_roster)
        {
            (true, Some(roster)) if roster.len() <= 32768 => roster,
            (false, Some(roster)) if roster.len() <= 32768 => roster,
            (false, None) => Vec::new(),
            _ => return Err(NativeSnapshotError::InvalidSavedSquadRoster),
        };
        let mut saved_squad_ids = HashSet::with_capacity(raw_saved_roster.len());
        let mut saved_squad_orders = HashSet::with_capacity(raw_saved_roster.len());
        let mut fleet_ship_ids = HashSet::new();
        let mut saved_squad_roster = Vec::with_capacity(raw_saved_roster.len());
        for squad in raw_saved_roster {
            if squad.saved_squad_id <= 0 || !matches!(squad.side, 1 | 2) ||
                squad.saved_squad_order < 0 || squad.battles_fought < 0 ||
                squad.ships.len() > 64 ||
                !saved_squad_ids.insert(squad.saved_squad_id) ||
                !saved_squad_orders.insert(squad.saved_squad_order)
            {
                return Err(NativeSnapshotError::InvalidSavedSquadRoster);
            }
            let shooting_index = squad.shooting_strategy.as_deref()
                .and_then(|name| bees_hivemind::protocol::SHOOTING_STRATEGIES
                    .iter().position(|&candidate| candidate == name));
            let (shooting, cease_fire, should_chase, is_matching_speed, custom_color_rgb) =
                if raw.schema_version >= 71 {
                    let index = shooting_index
                        .ok_or(NativeSnapshotError::InvalidSavedSquadRoster)?;
                    let cease_fire = squad.cease_fire
                        .ok_or(NativeSnapshotError::InvalidSavedSquadRoster)?;
                    let should_chase = squad.should_chase
                        .ok_or(NativeSnapshotError::InvalidSavedSquadRoster)?;
                    let is_matching_speed = squad.is_matching_speed
                        .ok_or(NativeSnapshotError::InvalidSavedSquadRoster)?;
                    let has_color = squad.has_custom_color
                        .ok_or(NativeSnapshotError::InvalidSavedSquadRoster)?;
                    let color = match (has_color, squad.custom_color) {
                        (true, Some(color)) if color.valid() => Some(color.rgb8()),
                        (false, _) => None,
                        _ => return Err(NativeSnapshotError::InvalidSavedSquadRoster),
                    };
                    (bees_hivemind::protocol::StrategyIdentity {
                        id: (index + 1) as u8,
                        name: bees_hivemind::protocol::SHOOTING_STRATEGIES[index],
                    }, cease_fire, should_chase, is_matching_speed, color)
                } else {
                    let index = shooting_index.unwrap_or(0);
                    (bees_hivemind::protocol::StrategyIdentity {
                        id: (index + 1) as u8,
                        name: bees_hivemind::protocol::SHOOTING_STRATEGIES[index],
                    }, squad.cease_fire.unwrap_or(false),
                    squad.should_chase.unwrap_or(false),
                    squad.is_matching_speed.unwrap_or(false), None)
                };
            let mut ships = Vec::with_capacity(squad.ships.len());
            for ship in squad.ships {
                let offset = ship.offset.into_vec();
                if ship.max_health <= 0 ||
                    ship.health < 0 || ship.health > ship.max_health ||
                    !offset.is_finite() ||
                    offset.x.abs() > 4096.0 || offset.y.abs() > 4096.0 ||
                    !fleet_ship_ids.insert(ship.fleet_ship_id)
                {
                    return Err(NativeSnapshotError::InvalidSavedSquadRoster);
                }
                ships.push(NativeSavedSquadRosterShip {
                    fleet_ship_id: ship.fleet_ship_id,
                    ship_type: ship.ship_type,
                    is_dead: ship.is_dead,
                    health: ship.health,
                    max_health: ship.max_health,
                    offset,
                });
            }
            saved_squad_roster.push(NativeSavedSquadRoster {
                saved_squad_id: squad.saved_squad_id,
                side: squad.side,
                order: squad.saved_squad_order as usize,
                battles_fought: squad.battles_fought as u32,
                name: squad.name,
                shooting,
                cease_fire,
                should_chase,
                is_matching_speed,
                custom_color_rgb,
                is_loaded_into_level: squad.is_loaded_into_level,
                ships,
            });
        }
        saved_squad_roster.sort_unstable_by_key(|squad| squad.order);
        let source_pool_item_count = if raw.schema_version >= 35 {
            let frontier = raw.source_pool_item_count
                .filter(|frontier| *frontier > 0 && *frontier < i64::MAX)
                .ok_or(NativeSnapshotError::InvalidSourcePoolFrontier)?;
            let mut source_ids = HashSet::new();
            for id in raw.ships.iter().map(|ship| ship.entity_id)
                .chain(raw.obstacles.iter().map(|obstacle| obstacle.entity_id))
                .chain(raw.asteroid_pieces.iter().map(|piece| piece.entity_id))
                .chain(raw.map_objects.iter().map(|object| object.entity_id))
                .chain(raw.projectiles.iter().map(|projectile| projectile.entity_id))
                .chain(raw.squads.iter().map(|squad| squad.item_id))
            {
                if id <= 0 || id >= frontier || !source_ids.insert(id) {
                    return Err(NativeSnapshotError::InvalidSourcePoolFrontier);
                }
            }
            Some(frontier)
        } else {
            raw.source_pool_item_count
        };
        let carrier_deck_configuration = if raw.schema_version >= 46 {
            match (raw.carrier_squad_count,
                raw.carrier_carry_drone_max, raw.carrier_carry_striker_max) {
                (Some(count), Some(drones), Some(strikers))
                    if [count, drones, strikers].iter().all(|value| *value <= 4096) &&
                        (count.max(0) as usize).checked_mul(
                            (drones.max(0) as usize).saturating_add(
                                strikers.max(0) as usize,
                            ),
                        ).is_some_and(|ships| ships <= 4096) =>
                    Some(crate::scene_builder::NativeCarrierDeckConfiguration {
                        squad_count: count,
                        drones_per_squad: drones,
                        strikers_per_squad: strikers,
                    }),
                _ => return Err(NativeSnapshotError::InvalidCarrierDeckConfiguration),
            }
        } else {
            None
        };
        if raw.native_policy_authored_episode &&
            (raw.schema_version < 35 ||
             !raw.native_policy_capabilities_captured ||
             !raw.has_policy_episode ||
             raw.activate_hivemind != Some(false) ||
             raw.targeting_context.as_ref().is_none_or(|ctx| ctx.has_player) ||
             raw.ships.iter().any(|ship|
                 ship.has_bound_policy && !ship.is_rl_policy_controlled))
        {
            // Native authoring legitimately adds policy command owners to
            // immutable original Unity physical hulls. Never mistake this
            // for a live Unity Agent, old partial export, or a replay of
            // the source network's already consumed strategy decisions.
            return Err(NativeSnapshotError::InvalidEpisodeSource);
        }
        if raw.schema_version >= 25 && (raw.targeting_context.is_none() || raw.ships.iter().any(|ship|
            ship.combat_activity.is_none() || ship.special.beacon.as_ref().is_some_and(|beacon| beacon.combat_activity.is_none()))) {
            return Err(NativeSnapshotError::MissingTargetingSource);
        }
        let targeting_context = raw.targeting_context.map(|context|
            bees_gameplay::squad_targeting::NativeTargetingContext { has_player: context.has_player, user_side: context.user_side });
        if targeting_context.is_some_and(|context| context.has_player && context.user_side <= 0) {
            return Err(NativeSnapshotError::MissingTargetingSource);
        }
        if raw.schema_version >= 27 &&
            (raw.activate_hivemind.is_none() || raw.activate_mining.is_none() ||
             raw.hivemind_initial_command_delay_seconds.is_none() ||
             raw.starting_positions.is_none()) {
            return Err(NativeSnapshotError::MissingHiveMindSource);
        }
        let original_squad_counts = if raw.schema_version >= 29 {
            match raw.original_squad_counts.as_deref() {
                Some([first, second]) if *first >= 0 && *second >= 0 =>
                    Some([*first as u32, *second as u32]),
                _ => return Err(NativeSnapshotError::InvalidSquad(0)),
            }
        } else { None };
        let starting_positions = match raw.starting_positions.as_deref() {
            Some([first, second]) => {
                let pair = [first.into_vec(), second.into_vec()];
                if pair.iter().any(|position| !position.is_finite()) {
                    return Err(NativeSnapshotError::MissingHiveMindSource);
                }
                Some(pair)
            },
            None if raw.schema_version < 27 => None,
            _ => return Err(NativeSnapshotError::MissingHiveMindSource),
        };
        if raw.schema_version >= 23 && raw.source_frame_count.is_none() {
            return Err(NativeSnapshotError::MissingWeaponRankingClock);
        }
        let command_settings: bees_gameplay::commands::HiveMindCommandSettings = raw.command_settings.into();
        if !command_settings.valid() { return Err(NativeSnapshotError::InvalidCommandSettings); }
        if raw.bee_side <= 0 || raw.human_side <= 0 || raw.bee_side == raw.human_side ||
            raw.beehive_size_pixels.x == 0 || raw.beehive_size_pixels.y == 0 {
            return Err(NativeSnapshotError::InvalidLevelBounds);
        }
        let (source_episode, source_policy_group) = if raw.has_policy_episode {
            let raw_episode = raw.policy_episode
                .ok_or(NativeSnapshotError::InvalidEpisodeSource)?;
            let baselines = raw_episode.discovery_baselines
                .ok_or(NativeSnapshotError::InvalidEpisodeSource)?;
            if baselines.len() != 8 ||
                raw_episode.bee_side != raw.bee_side ||
                raw_episode.human_side != raw.human_side ||
                raw_episode.bee_side == raw_episode.human_side ||
                raw_episode.bee_starting_tsv <= 0 ||
                raw_episode.human_starting_tsv <= 0 ||
                !raw_episode.timeout_seconds.is_finite() ||
                raw_episode.timeout_seconds <= 0.0 ||
                baselines.iter().any(|value| *value < 0)
            {
                return Err(NativeSnapshotError::InvalidEpisodeSource);
            }
            let source_group = if raw.schema_version >= 16 {
                if raw_episode.episode_number == 0 {
                    return Err(NativeSnapshotError::InvalidGroupSource);
                }
                let movement_disabled_by_team = match (
                    raw_episode.team0_movement_disabled,
                    raw_episode.team1_movement_disabled,
                ) {
                    (Some(team0), Some(team1)) => [team0, team1],
                    _ => return Err(NativeSnapshotError::InvalidGroupSource),
                };
                let mut ids = HashSet::new();
                let mut participants = Vec::with_capacity(
                    raw_episode.group_participants.len()
                );
                for member in raw_episode.group_participants {
                    let expected_team = team_id_for_side(
                        raw_episode.bee_side, raw_episode.human_side,
                        raw_episode.episode_number, member.side,
                    ).map_err(|_| NativeSnapshotError::InvalidGroupSource)?;
                    if member.agent_id == 0 || member.ship_id < 0 ||
                        member.team_id != expected_team ||
                        !ids.insert(member.agent_id)
                    {
                        return Err(NativeSnapshotError::InvalidGroupSource);
                    }
                    participants.push(NativeSourceGroupParticipant {
                        agent_id: member.agent_id,
                        ship_id: member.ship_id,
                        side: member.side,
                        team_id: member.team_id,
                    });
                }
                if participants.is_empty() { None } else {
                    Some(NativeSourcePolicyGroup {
                        episode_number: raw_episode.episode_number,
                        movement_disabled_by_team,
                        participants,
                    })
                }
            } else {
                None
            };
            (Some(NativeSourceEpisode {
                bee_side: raw_episode.bee_side,
                human_side: raw_episode.human_side,
                bee_starting_tsv: raw_episode.bee_starting_tsv,
                human_starting_tsv: raw_episode.human_starting_tsv,
                timeout_seconds: raw_episode.timeout_seconds,
                discovery_baselines: [
                    [baselines[0], baselines[1], baselines[2], baselines[3]],
                    [baselines[4], baselines[5], baselines[6], baselines[7]],
                ],
            }), source_group)
        } else {
            (None, None)
        };
        let frame = NavigationMapFrame {
            origin_world: raw.navigation_origin_world.into_vec(),
            x_axis_world: raw.navigation_x_axis_world.into_vec(),
            y_axis_world: raw.navigation_y_axis_world.into_vec(),
        };
        if raw.navigation_map_width <= 0 ||
            raw.navigation_map_height <= 0 || !frame.valid()
        {
            return Err(NativeSnapshotError::InvalidNavigationSource);
        }
        let source_navigation = NativeSourceNavigation {
            map_width: raw.navigation_map_width as f32,
            map_height: raw.navigation_map_height as f32,
            frame,
        };
        let min = raw.min.into_vec();
        let max = raw.max.into_vec();
        if raw.level_name.trim().is_empty() ||
            raw.stage_name.trim().is_empty() ||
            !raw.fixed_dt_seconds.is_finite() || raw.fixed_dt_seconds <= 0.0 ||
            !min.is_finite() || !max.is_finite() ||
            min.x >= max.x || min.y >= max.y
        {
            return Err(NativeSnapshotError::InvalidLevelBounds);
        }

        // Older source scene exports did not carry Stage.TimeScale. They
        // retain 1x presentation pacing; new exports must be explicit.
        let time_scale = match raw.time_scale {
            Some(value) if value.is_finite() && value > 0.0 => value,
            None if raw.schema_version < 34 => 1.0,
            _ => return Err(NativeSnapshotError::InvalidLevelBounds),
        };
        let camera_zoom = match (raw.camera_min_zoom, raw.camera_max_zoom) {
            (None, None) | (Some(0), Some(0)) => None,
            (Some(min), Some(max)) if min > 0 && max >= min =>
                Some((min as f32, max as f32)),
            _ => return Err(NativeSnapshotError::InvalidCameraZoom),
        };
        let source_shard_ids = raw.obstacles.iter()
            .filter(|obstacle| obstacle.is_shard)
            .map(|obstacle| obstacle.entity_id)
            .collect::<HashSet<_>>();
        let source_asteroid_ids = raw.obstacles.iter()
            .filter(|obstacle| obstacle.kind == "full-asteroid")
            .map(|obstacle| obstacle.entity_id)
            .collect::<HashSet<_>>();
        let source_ship_sides = raw.ships.iter()
            .map(|ship| (ship.entity_id, ship.side))
            .collect::<HashMap<_, _>>();
        let mut entities = Vec::with_capacity(
            raw.ships.len().saturating_add(raw.obstacles.len())
                .saturating_add(raw.map_objects.len())
                .saturating_add(raw.projectiles.len())
        );
        let mut fleet_values = Vec::with_capacity(raw.ships.len());
        let mut authored_ship_perceptions = HashMap::with_capacity(raw.ships.len());
        let mut active_policy_ship_ids = Vec::new();
        let mut source_policy_bindings = HashMap::new();
        let mut source_policy_inputs = HashMap::new();
        let mut source_vision = HashMap::new();
        let mut source_static_discovery_values = HashMap::new();
        let mut source_formation = HashMap::new();
        let mut seen = HashSet::with_capacity(entities.capacity());
        for ship in raw.ships {
            if ship.entity_id <= 0 || ship.side <= 0 ||
                ship.original_health <= 0 ||
                !ship.size_class.is_finite() || ship.size_class < 0.0 ||
                ship.size_pixels.x == 0 || ship.size_pixels.y == 0 ||
                ship.base_speed < 0.0 || ship.current_speed < 0.0 ||
                !ship.base_speed.is_finite() || !ship.current_speed.is_finite() ||
                !ship.rotation_speed.is_finite() || ship.rotation_speed < 0.0 ||
                !ship.height.is_finite() || ship.height <= 0.0 ||
                ship.movement_direction > 360 ||
                ship.mobile != (ship.base_speed > 0.0) ||
                (ship.fleet_ship_id <= 0 && ship.persistent_fleet)
            {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            if !seen.insert(ship.entity_id) {
                return Err(NativeSnapshotError::DuplicateEntity(ship.entity_id));
            }
            if ship.source_sight.is_some_and(|sight| sight < 0) || ship.effective_vision_range < 0 ||
                ship.fog_vision_radius.is_some_and(|radius| !radius.is_finite() || radius < 0.0) ||
                ship.hivemind_sight_range < 0 ||
                (ship.hivemind_vision_enabled &&
                    (!ship.hivemind_registered ||
                     ship.hivemind_sight_range <= 0))
            {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            source_vision.insert(ship.entity_id, NativeSourceVision {
                source_sight: ship.source_sight,
                effective_range: ship.effective_vision_range,
                trigger_range: ship.hivemind_sight_range,
                fog_radius: ship.fog_vision_radius,
                registered: ship.hivemind_registered,
                enabled: ship.hivemind_vision_enabled,
            });
            let vitals = ShipVitals::new(
                ship.health, ship.max_health, ship.max_tsv, ship.mined_cargo,
            ).map_err(NativeSnapshotError::Combat)?;
            if vitals.is_dead() || vitals.tsv() != ship.current_tsv {
                return Err(NativeSnapshotError::MismatchedShipTsv(ship.entity_id));
            }
            let pos = ship.position.into_vec();
            let vel = ship.body_velocity.into_vec();
            let target = ship.target_coordinates.into_vec();
            if !pos.is_finite() || !vel.is_finite() || !target.is_finite() ||
                !ship.rotation_degrees.is_finite()
            {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            let restoring_manual_barge_charge = ship.ship_type == 0 &&
                ship.special.initial_charge_phase == Some(2) &&
                ship.special.initial_charge_elapsed_seconds
                    .is_some_and(|elapsed| elapsed.is_finite() && elapsed >= 0.0) &&
                ship.cannot_change_orders && ship.has_initial_move_direction &&
                !ship.is_rl_policy_controlled;
            if ship.ship_type == 0 && ship.special.initial_charge_phase == Some(2) &&
                !restoring_manual_barge_charge {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            let mut motion = ShipMotion::new(
                pos, ship.rotation_degrees, ship.rotation_speed,
                ship.base_speed, ship.height,
            );
            motion.current_speed = ship.current_speed;
            motion.body_velocity = vel;
            motion.cannot_change_movement_orders = ship.cannot_change_orders;
            motion.user_controlled = ship.user_controlled;
            motion.has_target_coordinates = ship.has_target_coordinates;
            motion.target_coordinates = target;
            motion.is_policy_controlled = ship.is_rl_policy_controlled;
            motion.is_moving = ship.is_moving;
            motion.movement_direction = ship.movement_direction;
            let game_movement = GameMovementProfile {
                turning_radius: ship.turning_radius,
                half_width: ship.half_width,
                half_height: ship.half_height,
            };
            if !game_movement.valid() {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            let offset = ship.offset_from_center.into_vec();
            if !offset.is_finite() || ship.path_clearance < 0 {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            source_formation.insert(ship.entity_id, NativeSourceFormation {
                offset, clearance: ship.path_clearance,
            });
            // Point orders carry their final endpoint separately and native
            // pathfinding rebuilds them after scene installation. Direction
            // orders carry the source heading; neither path cache is copied.
            if (!ship.is_rl_policy_controlled || ship.user_controlled) &&
                (ship.has_target_coordinates && !ship.has_initial_move_destination ||
                    ship.is_moving && !ship.has_target_coordinates &&
                    !ship.has_initial_move_direction) {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            if ship.has_initial_move_destination && ship.has_initial_move_direction {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            let initial_move_order = if ship.has_initial_move_destination {
                let destination = ship.initial_move_destination.into_vec();
                if !destination.is_finite() || ship.is_rl_policy_controlled ||
                    !ship.mobile {
                    return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                }
                Some(crate::scene_builder::NativeAuthoredGameMovementOrder::Point(
                    bees_sim::combat_world::GamePointOrder {
                        destination,
                        ship_clearance: ship.path_clearance,
                        map_bounds: bounds,
                        has_obstacles: raw.has_obstacles,
                        can_override_bounds: ship.can_override_bounds,
                        newly_found_obstacle: false,
                    },
                ))
            } else if ship.has_initial_move_direction {
                if !ship.initial_move_direction_degrees.is_finite() ||
                    ship.is_rl_policy_controlled || !ship.mobile ||
                    (ship.cannot_change_orders && !restoring_manual_barge_charge) {
                    return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                }
                Some(if restoring_manual_barge_charge {
                    crate::scene_builder::NativeAuthoredGameMovementOrder::LockedDirection(
                        ship.initial_move_direction_degrees,
                    )
                } else {
                    crate::scene_builder::NativeAuthoredGameMovementOrder::Direction(
                        ship.initial_move_direction_degrees,
                    )
                })
            } else { None };

            let healing_zone = if ship.has_healing_zone {
                if ship.ship_type != 2 { return Err(NativeSnapshotError::InvalidShip(ship.entity_id)); }
                Some(ship.healing_zone.ok_or(NativeSnapshotError::InvalidShip(ship.entity_id))?
                    .into_shape(ship.entity_id)?)
            } else { None };
            let warp_zone = if ship.has_warp_zone {
                if ship.ship_type != 20 { return Err(NativeSnapshotError::InvalidShip(ship.entity_id)); }
                Some(ship.warp_zone.ok_or(NativeSnapshotError::InvalidShip(ship.entity_id))?
                    .into_shape(ship.entity_id)?)
            } else { None };
            let can_mine = matches!(ship.ship_type, 4 | 9);
            let can_heal = ship.side == raw.bee_side &&
                ship.size_pixels.x < raw.beehive_size_pixels.x &&
                ship.size_pixels.y < raw.beehive_size_pixels.y;
            let can_warp = ship.side == raw.human_side && ship.ship_type != 20;
            if ship.has_bound_policy && (ship.mining_possible != can_mine ||
                ship.healing_possible != can_heal || ship.warp_possible != can_warp) {
                return Err(NativeSnapshotError::InvalidPolicySource(ship.entity_id));
            }
            let policy_capabilities = NativeAuthoredPolicyCapabilities {
                mining: can_mine,
                healing: can_heal.then_some(NativeHealingEligibility {
                    bee_side: raw.bee_side,
                    ship_size_pixels: [ship.size_pixels.x, ship.size_pixels.y],
                    beehive_size_pixels: [raw.beehive_size_pixels.x, raw.beehive_size_pixels.y],
                }),
                warp_human_side: can_warp.then_some(raw.human_side),
            };
            let source_special_power = ship.special.power;
            let special = ship.special.into_native(ship.entity_id, ship.ship_type, raw.schema_version, catalog)?;
            let can_special_action = special.as_ref().is_some_and(|ability|
                !matches!(ability, NativeAuthoredShipSpecial::Queen { .. }));
            if ship.has_bound_policy && ship.has_special_action != can_special_action {
                return Err(NativeSnapshotError::InvalidPolicySource(ship.entity_id));
            }
            // Schema28 captures ordinary Striker CarrierShip.Carrier as
            // well as the Bomb special's Carrier reference. Both fields
            // originate from the same Unity object and must agree; a
            // mismatch cannot safely enter game or policy simulation.
            if ship.has_bound_policy || raw.schema_version >= 28 {
                if let Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) = &special {
                    if carrier.carrier_id != (ship.parent_carrier_id > 0).then_some(ship.parent_carrier_id) {
                        return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                    }
                }
            }

            let mut observed_weapons = [None; 5];
            for weapon in ship.observed_weapons {
                if weapon.slot >= observed_weapons.len() ||
                    observed_weapons[weapon.slot].is_some() {
                    return Err(NativeSnapshotError::InvalidTurret {
                        ship_id: ship.entity_id, slot: weapon.slot,
                    });
                }
                observed_weapons[weapon.slot] = Some(ObservedWeapon {
                    weapon_type: weapon.weapon_type,
                    range: weapon.range,
                    power: weapon.power,
                    rate_of_fire: weapon.rate_of_fire,
                    firepower: weapon.firepower,
                });
            }
            let comm = ship.communication;
            let metadata = AuthoredShipPerception {
                longest_side: Some(ship.longest_side),
                firepower: ship.firepower,
                is_carrier_ship: ship.is_carrier_ship,
                minerals_mined_this_level: ship.mined_cargo,
                observed_weapons,
                allied_communication: ship.has_communication.then_some([
                    comm.x, comm.y, comm.z, comm.w,
                ]),
            };
            if !metadata.valid() {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            authored_ship_perceptions.insert(ship.entity_id, metadata);

            let mut authored_turrets = Vec::with_capacity(ship.turrets.len());
            let mut occupied = [false; 5];
            for weapon in ship.turrets {
                let invalid = |slot| NativeSnapshotError::InvalidTurret {
                    ship_id: ship.entity_id, slot,
                };
                if weapon.slot >= occupied.len() {
                    return Err(invalid(weapon.slot));
                }
                if occupied[weapon.slot] {
                    return Err(NativeSnapshotError::DuplicateTurretSlot {
                        ship_id: ship.entity_id, slot: weapon.slot,
                    });
                }
                occupied[weapon.slot] = true;
                let mount = weapon.mount_offset.into_vec();
                let left = weapon.left_offset.into_vec();
                let right = weapon.right_offset.into_vec();
                if !mount.is_finite() || !left.is_finite() || !right.is_finite() ||
                    !weapon.initial_rotation_degrees.is_finite() ||
                    !weapon.rotation_rate.is_finite() ||
                    !weapon.range.is_finite() ||
                    !weapon.rate_of_fire.is_finite() ||
                    !weapon.projectile_value.is_finite() ||
                    !weapon.projectile_speed.is_finite() ||
                    weapon.targeting_passes > 3 ||
                    weapon.target_ship_id < 0 ||
                    (weapon.is_firing_manually && weapon.target_ship_id != 0) ||
                    (weapon.rl_fire_requested && !weapon.is_rl_controlled) ||
                    (weapon.is_rl_controlled && !ship.is_rl_policy_controlled) ||
                    (weapon.target_ship_id > 0 &&
                        source_ship_sides.get(&weapon.target_ship_id)
                            .is_none_or(|&side| side == ship.side)) ||
                    weapon.target_asteroid_id < 0 ||
                    (weapon.target_asteroid_id > 0 &&
                        (!source_asteroid_ids.contains(&weapon.target_asteroid_id) ||
                         weapon.is_firing_manually || weapon.target_ship_id != 0)) ||
                    !weapon.target_point.into_vec().is_finite() ||
                    !weapon.targeting_timer_elapsed.is_finite() ||
                    weapon.targeting_timer_elapsed < 0.0 ||
                    !weapon.charge_elapsed_seconds.is_finite() ||
                    weapon.charge_elapsed_seconds < 0.0 ||
                    (weapon.has_charge_state &&
                        (!matches!(weapon.fire_pattern.as_str(), "laser-builder" | "full-ship") ||
                         (weapon.charge_paused && weapon.fire_pattern != "full-ship"))) ||
                    (!weapon.has_charge_state &&
                        (weapon.charge_elapsed_seconds != 0.0 || weapon.charge_paused)) ||
                    (weapon.rate_of_fire <= 0.0 &&
                        weapon.targeting_timer_elapsed != 0.0)
                {
                    return Err(invalid(weapon.slot));
                }
                let fire_pattern = match weapon.fire_pattern.as_str() {
                    "single" => NativeFirePattern::Single,
                    "dual" => NativeFirePattern::DualCannon {
                        left_offset: left, right_offset: right,
                    },
                    "laser-builder" => NativeFirePattern::LaserBuilder,
                    "full-ship" => NativeFirePattern::FullShipTurret,
                    "beam" => NativeFirePattern::BeamCannon,
                    _ => return Err(invalid(weapon.slot)),
                };
                let range_collider = match (weapon.range_collider, weapon.range_layer, weapon.range_enabled) {
                    (None, None, None) if raw.schema_version == 20 => None,
                    (Some(collider), Some(layer), Some(enabled)) => {
                        let ShipShape::Circle { offset, radius } = collider.into_shape(ship.entity_id)
                            .map_err(|_| invalid(weapon.slot))? else { return Err(invalid(weapon.slot)) };
                        let range = NativeTurretRangeSpec { offset, radius, layer, enabled };
                        if !range.valid() { return Err(invalid(weapon.slot)); }
                        Some(range)
                    },
                    _ => return Err(invalid(weapon.slot)),
                };
                if raw.schema_version >= 22 && weapon.aim_at_front_of_ship.is_none() {
                    return Err(invalid(weapon.slot));
                }
                authored_turrets.push(NativeAuthoredTurret {
                    aim_at_front_of_ship: weapon.aim_at_front_of_ship,
                    range_collider,
                    slot: weapon.slot,
                    targeting_passes: weapon.targeting_passes,
                    ready_to_fire: weapon.ready_to_fire,
                    is_aligned_with_target: weapon.is_aligned_with_target,
                    is_rl_controlled: weapon.is_rl_controlled,
                    rl_fire_requested: weapon.rl_fire_requested,
                    manual_target: (weapon.is_firing_manually &&
                        !weapon.is_rl_controlled).then_some(weapon.target_point.into_vec()),
                    target_ship_id: (weapon.target_ship_id > 0)
                        .then_some(weapon.target_ship_id),
                    target_asteroid_id: (weapon.target_asteroid_id > 0)
                        .then_some(weapon.target_asteroid_id),
                    target_point: weapon.target_point.into_vec(),
                    targeting_timer_elapsed: weapon.targeting_timer_elapsed,
                    charge_elapsed_seconds: weapon.has_charge_state
                        .then_some(weapon.charge_elapsed_seconds),
                    charge_paused: weapon.charge_paused,
                    spec: NativeTurretSpec {
                        weapon_type: weapon.weapon_type,
                        projectile_type: weapon.projectile_type,
                        weapon_sound_type: weapon.weapon_sound_type,
                        mount_offset: mount,
                        initial_rotation_degrees: weapon.initial_rotation_degrees,
                        rotation_rate: weapon.rotation_rate,
                        range: weapon.range,
                        power: weapon.power,
                        rate_of_fire: weapon.rate_of_fire,
                        projectile_value: weapon.projectile_value,
                        projectile_speed: weapon.projectile_speed,
                        fire_pattern,
                    },
                });
            }
            // Schema28 captures CarrierShip.Carrier for ordinary game
            // children too; older exports only included this for policies.
            if raw.schema_version >= 28 &&
                (ship.parent_carrier_id < 0 ||
                ship.has_living_parent_carrier != (ship.parent_carrier_id > 0) ||
                (ship.has_living_parent_carrier && !ship.is_carrier_child) ||
                (!ship.is_carrier_child && ship.parent_carrier_id != 0) ||
                (ship.is_carrier_child && !matches!(ship.ship_type, 8 | 19)))
            {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            if ship.has_bound_policy {
                if !ship.is_rl_policy_controlled ||
                    ship.effective_vision_range < 0 ||
                    (ship.has_turrets && !ship.has_weapons) ||
                    ship.side_starting_tsv <= 0 ||
                    ship.team_retainable_mined_tsv < 0 ||
                    (ship.has_living_parent_carrier !=
                        (ship.parent_carrier_id > 0)) ||
                    (!ship.is_carrier_child &&
                        ship.parent_carrier_id != 0) ||
                    [ship.special_resource_fraction,
                     ship.special_cooldown_fraction, ship.special_phase]
                        .iter().any(|value| !value.is_finite() ||
                            *value < 0.0 || *value > 1.0)
                {
                    return Err(NativeSnapshotError::InvalidPolicySource(
                        ship.entity_id,
                    ));
                }
                let controller = ControlledShipPerception {
                    movement_disabled_for_team: ship.policy_movement_disabled,
                };
                let capability = CapabilitySource {
                    special_resource_fraction: ship.special_resource_fraction,
                    special_cooldown_fraction: ship.special_cooldown_fraction,
                    special_phase: ship.special_phase,
                    mining_possible: ship.mining_possible,
                    healing_possible: ship.healing_possible,
                    warp_possible: ship.warp_possible,
                    is_carrier_child: ship.is_carrier_child,
                    has_living_parent_carrier: ship.has_living_parent_carrier,
                    ship_mined_tsv: ship.mined_cargo,
                    team_retainable_mined_tsv: ship.team_retainable_mined_tsv,
                    side_starting_tsv: ship.side_starting_tsv,
                };
                let mut own_weapons = [None; 5];
                for weapon in ship.self_weapons {
                    if weapon.slot >= own_weapons.len() ||
                        own_weapons[weapon.slot].is_some() ||
                        occupied[weapon.slot] ||
                        !weapon.position.into_vec().is_finite() ||
                        ![weapon.range, weapon.power, weapon.rate_of_fire,
                          weapon.rotation_rate, weapon.projectile_value]
                            .iter().all(|value| value.is_finite()) ||
                        (weapon.has_projectile_speed &&
                            !weapon.projectile_speed.is_finite())
                    {
                        return Err(NativeSnapshotError::InvalidPolicySource(
                            ship.entity_id,
                        ));
                    }
                    let index = weapon.slot;
                    own_weapons[index] = Some(SelfWeapon {
                        weapon_type: weapon.weapon_type,
                        position: weapon.position.into_vec(),
                        range: weapon.range,
                        power: weapon.power,
                        rate_of_fire: weapon.rate_of_fire,
                        rotation_rate: weapon.rotation_rate,
                        projectile_value: weapon.projectile_value,
                        projectile_speed: weapon.has_projectile_speed
                            .then_some(weapon.projectile_speed),
                        turret: None,
                        has_target_ship: weapon.has_target_ship,
                    });
                }
                source_policy_inputs.insert(ship.entity_id,
                    NativeSourcePolicyInputs {
                        controller, capability,
                        parent_carrier_id: (ship.parent_carrier_id > 0)
                            .then_some(ship.parent_carrier_id),
                        own_weapons,
                    }
                );
                if !(0..=1).contains(&ship.policy_team_id) ||
                    !(0..=3).contains(&ship.policy_quarter_turns) {
                    return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                }
                source_policy_bindings.insert(
                    ship.entity_id,
                    NativeSourcePolicyBinding {
                        team_id: ship.policy_team_id as u8,
                        frame: PolicyFrame::new(ship.policy_quarter_turns as u8),
                        movement_disabled: ship.policy_movement_disabled,
                        cease_fire: ship.policy_cease_fire,
                    },
                );
            } else if ship.policy_team_id != -1 || ship.policy_quarter_turns != -1 {
                // A serialized non-controller must not masquerade as
                // having an unverified, newly sampled coordinate frame.
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
            if ship.is_rl_policy_controlled {
                active_policy_ship_ids.push(ship.entity_id);
            }
            fleet_values.push(NativeFleetShipValue {
                ship_id: ship.entity_id,
                has_persistent_fleet_value: ship.persistent_fleet,
                minerals_mined_this_level: ship.mined_cargo,
            });
            let weapon_rank_source = match ship.weapon_rank_source {
                Some(source) => {
                    let stats = bees_sim::targeting::NativeEnemyTargetStats {
                        ship_id: ship.entity_id, ship_type_letter: source.ship_type_letter,
                        last_killed: source.last_killed, fleet_damage_done: i64::from(source.fleet_damage_done),
                        firepower: source.firepower, max_range: source.max_range, speed: source.speed,
                    };
                    if !stats.valid() || source.fleet_owner_ship_id <= 0 {
                        return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                    }
                    Some(NativeWeaponRankSource { stats, fleet_owner_ship_id: source.fleet_owner_ship_id })
                },
                None if raw.schema_version < 23 => None,
                _ => return Err(NativeSnapshotError::InvalidShip(ship.entity_id)),
            };
            let target_geometry = match ship.target_geometry {
                Some(source) if source.front_offset.is_finite() => Some(NativeShipTargetGeometry {
                    front_offset: source.front_offset, bounds_latched: source.bounds_latched,
                }),
                None if raw.schema_version < 22 => None,
                _ => return Err(NativeSnapshotError::InvalidShip(ship.entity_id)),
            };
            let special_weapon = match ship.special_weapon {
                Some(source) if matches!(ship.ship_type, 0 | 10 | 19 | 22) &&
                    source.weapon_id > 0 && source.slot < 5 && source.power == source_special_power &&
                    source.power >= 0 && source.initial_target_ship_id >= 0 &&
                    source.mount_offset.into_vec().is_finite() => {
                    let charge_range = source.charge_range.map(|value| value.into_native(ship.entity_id)).transpose()?;
                    let proximity = source.proximity.map(|value| value.into_native(ship.entity_id)).transpose()?;
                    if (ship.ship_type == 0 && charge_range.is_none()) || (ship.ship_type != 0 && proximity.is_none()) {
                        return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
                    }
                    Some(bees_sim::combat_world::NativeSpecialWeaponSpec {
                        weapon_id: source.weapon_id, slot: source.slot, power: source.power,
                        initial_target_ship_id: (source.initial_target_ship_id > 0)
                            .then_some(source.initial_target_ship_id),
                        mount_offset: source.mount_offset.into_vec(),
                        linecast_offset: source.linecast_offset.map(UnityVec2::into_vec),
                        charge_range, proximity,
                    })
                },
                None if raw.schema_version < 24 || !matches!(ship.ship_type, 0 | 10 | 19 | 22) => None,
                _ => return Err(NativeSnapshotError::InvalidShip(ship.entity_id)),
            };
            entities.push(NativeAuthoredEntity::Ship(NativeAuthoredShip {
                combat_activity: ship.combat_activity.map(UnityCombatActivity::convert).transpose()?,
                special_weapon,
                target_geometry, weapon_rank_source,
                entity_id: ship.entity_id, ship_type: ship.ship_type,
                cease_fire: ship.policy_cease_fire, turrets: authored_turrets,
                side: ship.side, vitals, motion, game_movement,
                path_clearance: ship.path_clearance,
                can_override_bounds: ship.can_override_bounds,
                initial_move_order,
                original_health: ship.original_health,
                size_class: ship.size_class,
                healing_zone, warp_zone, policy_capabilities,
                fleet_ship_id: (ship.fleet_ship_id != 0)
                    .then_some(ship.fleet_ship_id),
                policy: None,
                drone_carrier_id: (ship.ship_type == 8 &&
                    (raw.schema_version >= 28 || ship.has_bound_policy) &&
                    ship.is_carrier_child && ship.parent_carrier_id > 0)
                    .then_some(ship.parent_carrier_id),
                special,
            }));
        }
        if fleet_values.is_empty() {
            return Err(NativeSnapshotError::InvalidLevelBounds);
        }
        for obstacle in raw.obstacles {
            if obstacle.entity_id <= 0 || !seen.insert(obstacle.entity_id) {
                return Err(NativeSnapshotError::DuplicateEntity(obstacle.entity_id));
            }
            let pos = obstacle.position.into_vec();
            let velocity = obstacle.velocity.into_vec();
            let pose = Pose {
                position: pos,
                rotation_degrees: obstacle.rotation_degrees,
            };
            if !pos.is_finite() || !velocity.is_finite() ||
                !pose.rotation_degrees.is_finite() ||
                !obstacle.angular_velocity_degrees.is_finite()
            {
                return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
            }
            let source_visual = source_obstacle_visual(&obstacle)?;
            let source_static_health = if obstacle.effective_max_health > 0 {
                obstacle.effective_max_health
            } else {
                obstacle.health
            }.max(1);
            let entity = match obstacle.kind.as_str() {
                "box" => {
                    if obstacle.collider_vertices.len() != 4 || obstacle.layer >= 32 {
                        return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
                    }
                    let obstacle_kind = match obstacle.is_map_border {
                        Some(true) => ObstacleKind::MapBorder,
                        Some(false) => ObstacleKind::StaticObstacle,
                        None => boxes.by_name(&obstacle.prefab_name)
                            .map(|asset| asset.kind)
                            .ok_or(NativeSnapshotError::InvalidObstacle(obstacle.entity_id))?,
                    };
                    if obstacle_kind == ObstacleKind::StaticObstacle {
                        // Source reward health remains immutable metadata;
                        // it is not a second mutable obstacle-health store.
                        source_static_discovery_values
                            .insert(obstacle.entity_id, source_static_health);
                    }
                    let mut corners = [Vec2::ZERO; 4];
                    for (target, source) in corners.iter_mut()
                        .zip(obstacle.collider_vertices.iter())
                    {
                        *target = source.into_vec();
                    }
                    NativeAuthoredEntity::BoxObstacle {
                        entity_id: obstacle.entity_id,
                        prefab_name: obstacle.prefab_name,
                        obstacle_kind,
                        collision_layer: obstacle.layer,
                        pose: Some(pose),
                        live_corners: Some(corners),
                        source_visual: source_visual.clone(),
                        kills_ships_on_contact: obstacle.kills_ships_on_contact,
                    }
                },
                "polygon" => {
                    if obstacle.layer >= 32 {
                        return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
                    }
                    let obstacle_kind = match obstacle.is_map_border {
                        Some(true) => ObstacleKind::MapBorder,
                        Some(false) => ObstacleKind::StaticObstacle,
                        None => ObstacleKind::StaticObstacle,
                    };
                    if obstacle_kind == ObstacleKind::StaticObstacle {
                        source_static_discovery_values
                            .insert(obstacle.entity_id, source_static_health);
                    }
                    let paths = if obstacle.collider_paths.is_empty() {
                        vec![obstacle.collider_vertices.iter()
                            .map(|point| point.into_vec()).collect()]
                    } else {
                        obstacle.collider_paths.iter().map(|path| path.vertices.iter()
                            .map(|point| point.into_vec()).collect()).collect()
                    };
                    if paths.is_empty() || paths.iter().map(Vec::len).sum::<usize>() > 8192 ||
                        paths.iter().any(|vertices: &Vec<Vec2>|
                        vertices.len() < 3 ||
                        vertices.iter().any(|v| !v.is_finite())) {
                        return Err(NativeSnapshotError::InvalidObstacle(
                            obstacle.entity_id,
                        ));
                    }
                    NativeAuthoredEntity::StaticGeometryObstacle {
                        entity_id: obstacle.entity_id,
                        obstacle_kind,
                        collision_layer: obstacle.layer,
                        pose: Some(pose),
                        live_shape: Some(
                            bees_sim::polygon_obstacle_assets::live_polygon_shape(paths)
                                .map_err(|_| NativeSnapshotError::InvalidObstacle(obstacle.entity_id))?,
                        ),
                        source_visual: source_visual.clone(),
                        kills_ships_on_contact: obstacle.kills_ships_on_contact,
                        source_terrain_visual: (obstacle.is_map_border != Some(true) &&
                            obstacle.visual_prefab_guid.as_deref() ==
                                Some("ae1039ce8a41d7444af952a5f2b8d702"))
                            .then_some(1),
                    }
                },
                "circle" => {
                    if obstacle.layer >= 32 || obstacle.collider_kind.as_deref() != Some("circle") ||
                        !obstacle.circle_offset.into_vec().is_finite() ||
                        !obstacle.circle_radius.is_finite() || obstacle.circle_radius <= 0.0
                    {
                        return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
                    }
                    let obstacle_kind = if obstacle.is_map_border == Some(true) {
                        ObstacleKind::MapBorder
                    } else {
                        ObstacleKind::StaticObstacle
                    };
                    if obstacle_kind == ObstacleKind::StaticObstacle {
                        source_static_discovery_values.insert(
                            obstacle.entity_id, source_static_health,
                        );
                    }
                    NativeAuthoredEntity::StaticGeometryObstacle {
                        entity_id: obstacle.entity_id,
                        obstacle_kind,
                        collision_layer: obstacle.layer,
                        pose: Some(pose),
                        live_shape: Some(ShipShape::Circle {
                            offset: obstacle.circle_offset.into_vec(),
                            radius: obstacle.circle_radius,
                        }),
                        source_visual,
                        kills_ships_on_contact: obstacle.kills_ships_on_contact,
                        source_terrain_visual: None,
                    }
                },
                "mining" => {
                    let paths = if obstacle.collider_paths.is_empty() {
                        vec![obstacle.collider_vertices.iter()
                            .map(|p| p.into_vec()).collect()]
                    } else {
                        obstacle.collider_paths.iter().map(|path| path.vertices.iter()
                            .map(|p| p.into_vec()).collect()).collect()
                    };
                    if paths.is_empty() || paths.iter().map(Vec::len).sum::<usize>() > 8192 ||
                        paths.iter().any(|path: &Vec<Vec2>| path.len() < 3 ||
                            path.iter().any(|p| !p.is_finite())) ||
                        obstacle.health <= 0 ||
                        obstacle.health > obstacle.effective_max_health ||
                        obstacle.layer >= 32
                    {
                        return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
                    }
                    let vitals = ObstacleVitals::with_original_health(
                        obstacle.health, obstacle.effective_max_health,
                        obstacle.effective_max_health,
                    ).ok_or(NativeSnapshotError::InvalidObstacle(obstacle.entity_id))?;
                    let mut body = ObstacleBody::new(
                        obstacle.entity_id, pose, obstacle.layer,
                        if paths.len() == 1 {
                            ShipShape::Polygon(Arc::from(paths.into_iter().next().unwrap().into_boxed_slice()))
                        } else {
                            ShipShape::CompoundPolygon(Arc::from(paths.into_iter().map(|path|
                                Arc::from(path.into_boxed_slice())).collect::<Vec<_>>().into_boxed_slice()))
                        },
                        velocity, obstacle.angular_velocity_degrees,
                    ).map_err(|_| NativeSnapshotError::InvalidObstacle(obstacle.entity_id))?;
                    // The exporter identifies the actual source prefab. The
                    // stage palette lists these six names in this order.
                    body.source_mining_prefab_number = match obstacle.prefab_name.as_str() {
                        "Mining Asteroid" => Some(1),
                        "Mining Asteroid 1" => Some(2),
                        "Mining Asteroid 2" => Some(3),
                        "Mining Asteroid 3" => Some(4),
                        "Mining Asteroid 4" => Some(5),
                        "Mining Asteroid 5" => Some(6),
                        _ => None,
                    };
                    NativeAuthoredEntity::MiningAsteroid {
                        obstacle: CombatObstacle {
                            entity_id: obstacle.entity_id,
                            kind: ObstacleKind::MiningAsteroid,
                            vitals: Some(vitals),
                            size_class: 0,
                        },
                        body,
                    }
                },
                "full-asteroid" => {
                    // Collision deaths remain physical until their source
                    // timer expires; their live health is exactly zero.
                    if (obstacle.is_delay_killed && (obstacle.health != 0 ||
                            !obstacle.delay_kill_timer_elapsed.is_finite() ||
                            obstacle.delay_kill_timer_elapsed < 0.0)) ||
                        (!obstacle.is_delay_killed && (obstacle.health <= 0 ||
                            obstacle.delay_kill_timer_elapsed != 0.0)) ||
                        (obstacle.has_pending_collision_plume &&
                            (!obstacle.is_delay_killed ||
                             (obstacle.collision_plume_timer_length != 0.15 &&
                              obstacle.collision_plume_timer_length != 0.25) ||
                             !obstacle.collision_plume_timer_elapsed.is_finite() ||
                             obstacle.collision_plume_timer_elapsed < 0.0 ||
                             obstacle.collision_plume_partner_id < 0 ||
                             !obstacle.collision_plume_retired_partner_position.into_vec().is_finite())) ||
                        (!obstacle.has_pending_collision_plume &&
                            (obstacle.collision_plume_timer_length != 0.0 ||
                             obstacle.collision_plume_timer_elapsed != 0.0 ||
                             obstacle.collision_plume_partner_id != 0)) ||
                        obstacle.health > obstacle.effective_max_health ||
                        obstacle.prefab_number == 0 || obstacle.speed < 2 ||
                        obstacle.shard_family_id < 0 ||
                        (obstacle.is_shard && obstacle.shard_family_id > 0 &&
                            !source_shard_ids.contains(&obstacle.shard_family_id)) ||
                        (!obstacle.is_shard && obstacle.shard_family_id != 0) {
                        return Err(NativeSnapshotError::InvalidObstacle(obstacle.entity_id));
                    }
                    NativeAuthoredEntity::FullCollisionAsteroid {
                        entity_id: obstacle.entity_id,
                        profile: FullAsteroidPrototype {
                            prefab_number: obstacle.prefab_number,
                            speed: obstacle.speed,
                        },
                        pose,
                        velocity,
                        angular_velocity_degrees: obstacle.angular_velocity_degrees,
                        health: obstacle.health,
                        effective_max_health: obstacle.effective_max_health,
                        is_shard: obstacle.is_shard,
                        has_entered_map: obstacle.has_entered_map,
                        has_touched_map_border: obstacle.has_touched_map_border,
                        shard_family_id: (obstacle.shard_family_id > 0)
                            .then_some(obstacle.shard_family_id),
                        is_delay_killed: obstacle.is_delay_killed,
                        delay_kill_timer_elapsed: obstacle.delay_kill_timer_elapsed,
                        collision_plume: obstacle.has_pending_collision_plume.then(|| (
                            obstacle.collision_plume_timer_length,
                            obstacle.collision_plume_timer_elapsed,
                            (obstacle.collision_plume_partner_id > 0)
                                .then_some(obstacle.collision_plume_partner_id),
                            (obstacle.collision_plume_partner_id > 0).then_some(
                                obstacle.collision_plume_retired_partner_position.into_vec()),
                        )),
                    }
                },
                _ => return Err(NativeSnapshotError::UnsupportedObstacle(obstacle.entity_id)),
            };
            entities.push(entity);
        }
        for piece in raw.asteroid_pieces {
            if piece.entity_id <= 0 || !seen.insert(piece.entity_id) ||
                !(1..=18).contains(&piece.prefab_number) || piece.speed < 2 ||
                piece.half_seconds > 8 || !piece.timer_elapsed.is_finite() ||
                piece.timer_elapsed < 0.0 ||
                !piece.position.into_vec().is_finite() ||
                !piece.velocity.into_vec().is_finite() ||
                !piece.rotation_degrees.is_finite() ||
                !piece.angular_velocity_degrees.is_finite()
            {
                return Err(NativeSnapshotError::InvalidObstacle(piece.entity_id));
            }
            let state = bees_sim::asteroid_fragments::AsteroidPieceState::from_source_snapshot(
                piece.entity_id,
                bees_sim::asteroid_fragments::FragmentPrototype {
                    prefab_number: piece.prefab_number, speed: piece.speed,
                },
                Pose { position: piece.position.into_vec(), rotation_degrees: piece.rotation_degrees },
                piece.velocity.into_vec(), piece.angular_velocity_degrees,
                piece.half_seconds, piece.timer_elapsed, piece.timer_start_immediate,
            ).ok_or(NativeSnapshotError::InvalidObstacle(piece.entity_id))?;
            entities.push(NativeAuthoredEntity::AsteroidPiece(state));
        }
        // MapObjects are independent Unity components, NOT Obstacle
        // subclasses: they must retain their source entity IDs, health,
        // current live collider and optional exact Fire Tank relationship.
        // Initial snapshots cannot represent ongoing damage/animation.
        for entry in raw.map_objects {
            let id = entry.entity_id;
            if id <= 0 || !seen.insert(id) || entry.max_health <= 0 ||
                entry.health <= 0 || entry.health > entry.max_health || entry.layer >= 32 ||
                entry.fire_tank_sprite_variant < -1 ||
                !entry.position.into_vec().is_finite() ||
                !entry.linear_velocity.into_vec().is_finite() ||
                !entry.rotation_degrees.is_finite() ||
                !entry.angular_velocity_degrees.is_finite()
            {
                return Err(NativeSnapshotError::InvalidMapObject(id));
            }
            let mut object = match entry.kind.as_str() {
                "generic" if entry.explosion_power == 0 &&
                    entry.linked_obstacle_id == 0 =>
                {
                    CombatMapObject::new(
                        id, bees_sim::map_object::MapObjectKind::Generic,
                        entry.max_health,
                    )
                }
                "fire-tank" => CombatMapObject::new_fire_tank(
                    id, entry.max_health, entry.explosion_power,
                    (entry.linked_obstacle_id > 0)
                        .then_some(entry.linked_obstacle_id),
                ),
                _ => return Err(NativeSnapshotError::InvalidMapObject(id)),
            }.map_err(|_| NativeSnapshotError::InvalidMapObject(id))?;
            if entry.fire_tank_sprite_variant >= 0 {
                if object.kind != bees_sim::map_object::MapObjectKind::FireTank ||
                    entry.fire_tank_sprite_variant > 1
                {
                    return Err(NativeSnapshotError::InvalidMapObject(id));
                }
                object.fire_tank_sprite_variant = Some(entry.fire_tank_sprite_variant as u8);
            }
            if entry.fire_tank_smoke_captured {
                if object.kind != bees_sim::map_object::MapObjectKind::FireTank ||
                    entry.fire_tank_smoke_positions.len() != 3 ||
                    !entry.fire_tank_smoke_frames_per_second.is_finite()
                {
                    return Err(NativeSnapshotError::InvalidMapObject(id));
                }
                let positions = entry.fire_tank_smoke_positions.iter()
                    .map(|point| point.into_vec()).collect::<Vec<_>>();
                let positions: [Vec2; 3] = positions.try_into()
                    .map_err(|_| NativeSnapshotError::InvalidMapObject(id))?;
                if positions.iter().any(|point| !point.is_finite()) {
                    return Err(NativeSnapshotError::InvalidMapObject(id));
                }
                object.fire_tank_smoke_positions = Some(positions);
                object.fire_tank_smoke_frames_per_second =
                    Some(entry.fire_tank_smoke_frames_per_second);
                object.fire_tank_has_smoke = Some(entry.fire_tank_has_smoke);
            } else if !entry.fire_tank_smoke_positions.is_empty() ||
                entry.fire_tank_has_smoke
            {
                return Err(NativeSnapshotError::InvalidMapObject(id));
            }
            if entry.fire_tank_debris_captured {
                if object.kind != bees_sim::map_object::MapObjectKind::FireTank ||
                    entry.fire_tank_debris_count < 0
                {
                    return Err(NativeSnapshotError::InvalidMapObject(id));
                }
                let debris = bees_sim::map_object::FireTankDebrisConfig {
                    count: entry.fire_tank_debris_count as u32,
                    min_speed: entry.fire_tank_debris_min_speed,
                    max_speed: entry.fire_tank_debris_max_speed,
                    max_spin: entry.fire_tank_debris_max_spin,
                    lifetime: entry.fire_tank_debris_lifetime,
                    damping: entry.fire_tank_debris_damping,
                    min_scale: entry.fire_tank_debris_min_scale,
                    max_scale: entry.fire_tank_debris_max_scale,
                };
                if !debris.valid() {
                    return Err(NativeSnapshotError::InvalidMapObject(id));
                }
                object.fire_tank_debris = Some(debris);
            }
            object.health = entry.health;

            let shape = match entry.collider_kind.as_str() {
                "box" if entry.collider_vertices.len() == 4 => {
                    let mut vertices = [Vec2::ZERO; 4];
                    for (dst, src) in vertices.iter_mut()
                        .zip(&entry.collider_vertices)
                    {
                        *dst = src.into_vec();
                    }
                    live_box_shape(vertices)
                        .map_err(|_| NativeSnapshotError::InvalidMapObject(id))?
                }
                "polygon" =>
                {
                    let paths = if entry.collider_paths.is_empty() {
                        vec![entry.collider_vertices.iter().map(|v| v.into_vec()).collect()]
                    } else {
                        entry.collider_paths.iter().map(|path| path.vertices.iter()
                            .map(|v| v.into_vec()).collect()).collect()
                    };
                    if paths.is_empty() || paths.iter().map(Vec::len).sum::<usize>() > 8192 ||
                        paths.iter().any(|path: &Vec<Vec2>| path.len() < 3 ||
                            path.iter().any(|v| !v.is_finite())) {
                        return Err(NativeSnapshotError::InvalidMapObject(id));
                    }
                    if paths.len() == 1 {
                        ShipShape::Polygon(Arc::from(paths.into_iter().next().unwrap().into_boxed_slice()))
                    } else {
                        ShipShape::CompoundPolygon(Arc::from(paths.into_iter().map(|path|
                            Arc::from(path.into_boxed_slice())).collect::<Vec<_>>().into_boxed_slice()))
                    }
                }
                "circle" if entry.collider_vertices.is_empty() => {
                    ShipShape::Circle {
                        offset: entry.circle_offset.into_vec(),
                        radius: entry.circle_radius,
                    }
                }
                _ => return Err(NativeSnapshotError::InvalidMapObject(id)),
            };
            let mut body = ObstacleBody::new(
                id,
                Pose {
                    position: entry.position.into_vec(),
                    rotation_degrees: entry.rotation_degrees,
                },
                entry.layer,
                shape,
                entry.linear_velocity.into_vec(),
                entry.angular_velocity_degrees,
            ).map_err(|_| NativeSnapshotError::InvalidMapObject(id))?;
            body.source_visual = source_quad_visual(
                id, &entry.visual_vertices, entry.visual_color,
            ).map_err(|_| NativeSnapshotError::InvalidMapObject(id))?;
            entities.push(NativeAuthoredEntity::MapObject { object, body });
        }
        let mut initial_projectiles = Vec::with_capacity(raw.projectiles.len());
        let mut tracked_root_states = HashMap::<i64, (i64, i32, usize, bool, bool, usize)>::new();
        for projectile in raw.projectiles {
            let id = projectile.entity_id;
            let supported_shot = matches!(projectile.projectile_type,
                1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15);
            let is_explosion = (13..=15).contains(&projectile.projectile_type);
            let position = projectile.position.into_vec();
            let starting_position = projectile.starting_position.into_vec();
            let velocity = projectile.velocity.into_vec();
            if id <= 0 || !seen.insert(id) || !supported_shot || projectile.power < 0 ||
                (projectile.projectile_type != 12 && !is_explosion && projectile.range <= 0) ||
                (projectile.projectile_type == 12 && projectile.range < 0) ||
                projectile.shooter_id <= 0 ||
                !matches!(projectile.shooter_side,
                    side if side == raw.bee_side || side == raw.human_side) ||
                projectile.root_shot_id <= 0 || projectile.root_shot_id > id ||
                projectile.target_id < 0 ||
                projectile.command_outcome_id != 0 ||
                !position.is_finite() || !starting_position.is_finite() ||
                !velocity.is_finite() || !projectile.angle_radians.is_finite() ||
                !projectile.rotation_degrees.is_finite() ||
                (projectile.projectile_type == 5 && (!projectile.has_rocket_timer ||
                    !projectile.rocket_timer_elapsed_seconds.is_finite() ||
                    projectile.rocket_timer_elapsed_seconds < 0.0)) ||
                (projectile.projectile_type != 5 && projectile.has_rocket_timer) ||
                (projectile.projectile_type == 8 && (!projectile.has_beam_state ||
                    projectile.weapon_slot < 0 || projectile.weapon_slot >= 5 ||
                    !projectile.beam_length_scale.is_finite() ||
                    projectile.beam_length_scale < 1.0)) ||
                (projectile.projectile_type != 8 && projectile.has_beam_state) ||
                (is_explosion && (!projectile.has_explosion_state ||
                    !projectile.explosion_elapsed_seconds.is_finite() ||
                    projectile.explosion_elapsed_seconds < 0.0 ||
                    !projectile.explosion_radius.is_finite() ||
                    projectile.explosion_radius <= 0.0)) ||
                (projectile.self_detonation &&
                    (projectile.projectile_type != 14 || !projectile.shooter_is_fire_barge)) ||
                (!is_explosion && projectile.has_explosion_state) ||
                (!is_explosion && !projectile.hit_obstacle_ids.is_empty()) ||
                (projectile.rl_track_shot && (!projectile.has_tracked_root ||
                    projectile.rl_root_active_count <= 0 ||
                    projectile.rl_root_active_count > 10_000 ||
                    projectile.rl_root_shooter_id <= 0 ||
                    projectile.rl_root_shooter_id >= projectile.root_shot_id ||
                    !matches!(projectile.rl_root_shooter_side,
                        side if side == raw.bee_side || side == raw.human_side))) ||
                (!projectile.rl_track_shot && (projectile.has_tracked_root ||
                    projectile.rl_root_active_count != 0 ||
                    projectile.rl_root_shooter_id != 0 ||
                    projectile.rl_root_shooter_side != 0 ||
                    projectile.rl_root_contact || projectile.rl_root_near)) ||
                (projectile.projectile_type == 12 && (!projectile.has_bomb_state ||
                    projectile.contacted_ship_id <= 0 ||
                    projectile.contacted_ship_id != projectile.target_id ||
                    projectile.shooter_fleet_ship_id == 0 ||
                    !projectile.bomb_timer_elapsed_seconds.is_finite() ||
                    projectile.bomb_timer_elapsed_seconds < 0.0 ||
                    !projectile.bomb_local_offset.into_vec().is_finite() ||
                    !projectile.bomb_local_rotation.is_finite())) ||
                (projectile.projectile_type != 12 && projectile.has_bomb_state) ||
                projectile.ignored_ship_ids.iter().any(|&ship_id| ship_id <= 0)
            {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            let shooter = entities.iter().find_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.entity_id == projectile.shooter_id => Some(ship),
                _ => None,
            });
            if let Some(shooter) = shooter {
                if shooter.side != projectile.shooter_side ||
                    projectile.shooter_is_fire_barge != (shooter.ship_type == 10) ||
                    id <= projectile.shooter_id
                {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                }
            } else if id <= projectile.shooter_id {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            let beam_weapon_slot = if projectile.projectile_type == 8 {
                let slot = projectile.weapon_slot as usize;
                let Some(ship) = shooter else {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                };
                if !ship.turrets.iter().any(|turret|
                    turret.slot == slot &&
                    matches!(turret.spec.fire_pattern,
                        bees_sim::combat_world::NativeFirePattern::BeamCannon) &&
                    (turret.spec.range - projectile.range as f32).abs() <= 0.001
                ) {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                }
                Some(slot as u8)
            } else {
                None
            };
            let target_id = (projectile.target_id > 0).then_some(projectile.target_id);
            if target_id.is_some_and(|target_id| !entities.iter().any(|entity|
                matches!(entity, NativeAuthoredEntity::Ship(ship) if ship.entity_id == target_id)
            )) {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            let striker_bomb = if projectile.projectile_type == 12 {
                let Some(target_id) = target_id else {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                };
                if entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == target_id => Some(ship.side),
                    _ => None,
                }) == Some(projectile.shooter_side) {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                }
                if shooter.is_some_and(|ship|
                    ship.fleet_ship_id != Some(projectile.shooter_fleet_ship_id)
                ) {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                }
                Some(NativeAuthoredStrikerBomb {
                    contacted_ship_id: projectile.contacted_ship_id,
                    shooter_fleet_ship_id: projectile.shooter_fleet_ship_id,
                    pending_damage: projectile.bomb_pending_damage,
                    timer_elapsed_seconds: projectile.bomb_timer_elapsed_seconds,
                    local_offset: projectile.bomb_local_offset.into_vec(),
                    local_rotation: projectile.bomb_local_rotation,
                })
            } else {
                None
            };
            let explosion = is_explosion.then_some(NativeAuthoredExplosion {
                elapsed_seconds: projectile.explosion_elapsed_seconds,
                radius: projectile.explosion_radius,
                harmless: projectile.explosion_harmless,
                hit_ship_ids: projectile.hit_ship_ids.clone(),
                hit_obstacle_ids: projectile.hit_obstacle_ids.clone(),
            });
            if projectile.rl_track_shot {
                let root = tracked_root_states.entry(projectile.root_shot_id).or_insert((
                    projectile.rl_root_shooter_id,
                    projectile.rl_root_shooter_side,
                    projectile.rl_root_active_count as usize,
                    projectile.rl_root_contact,
                    projectile.rl_root_near,
                    0,
                ));
                if root.0 != projectile.rl_root_shooter_id ||
                    root.1 != projectile.rl_root_shooter_side ||
                    root.2 != projectile.rl_root_active_count as usize ||
                    root.3 != projectile.rl_root_contact ||
                    root.4 != projectile.rl_root_near
                {
                    return Err(NativeSnapshotError::InvalidProjectile(id));
                }
                root.5 += 1;
            }
            let ignored_ship_ids = projectile.ignored_ship_ids;
            let mut unique_ignored = HashSet::with_capacity(ignored_ship_ids.len());
            if ignored_ship_ids.iter().any(|ship_id| !unique_ignored.insert(*ship_id)) {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            let mut unique_hits = HashSet::with_capacity(projectile.hit_ship_ids.len());
            if projectile.hit_ship_ids.iter().any(|&ship_id|
                ship_id <= 0 || !unique_hits.insert(ship_id)
            ) || (!matches!(projectile.projectile_type, 4 | 8 | 13 | 14 | 15) &&
                !projectile.hit_ship_ids.is_empty()) {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            let mut unique_hit_obstacles = HashSet::with_capacity(projectile.hit_obstacle_ids.len());
            if projectile.hit_obstacle_ids.iter().any(|&obstacle_id|
                obstacle_id <= 0 || !unique_hit_obstacles.insert(obstacle_id)
            ) {
                return Err(NativeSnapshotError::InvalidProjectile(id));
            }
            initial_projectiles.push(NativeAuthoredProjectile {
                entity_id: id,
                projectile_type: projectile.projectile_type,
                owner: ShotOwner {
                    shooter_id: projectile.shooter_id,
                    shooter_side: projectile.shooter_side,
                    shooter_is_fire_barge: projectile.shooter_is_fire_barge,
                    self_detonation: projectile.self_detonation,
                },
                power: projectile.power,
                motion: ProjectileMotion {
                    position,
                    starting_position,
                    velocity,
                    angle_radians: projectile.angle_radians,
                    range: projectile.range as f32,
                    attribution: ShotAttribution {
                        root_shot_id: projectile.root_shot_id,
                        command_outcome_id: projectile.command_outcome_id,
                    },
                },
                rotation_degrees: projectile.rotation_degrees,
                rocket_timer_elapsed_seconds: projectile.has_rocket_timer.then_some(
                    projectile.rocket_timer_elapsed_seconds,
                ),
                rocket_timer_start_immediate: projectile.rocket_timer_start_immediate,
                beam_length_scale: projectile.has_beam_state.then_some(
                    projectile.beam_length_scale,
                ),
                beam_weapon_slot,
                target_id,
                ignored_ship_ids,
                piercing_hit_ship_ids: projectile.hit_ship_ids,
                striker_bomb,
                explosion,
            });
        }
        let mut initial_projectile_roots = Vec::with_capacity(tracked_root_states.len());
        for (root_id, (shooter_id, shooter_side, expected_live, enemy_contact, near_enemy, live))
            in tracked_root_states
        {
            if live != expected_live {
                return Err(NativeSnapshotError::InvalidProjectile(root_id));
            }
            initial_projectile_roots.push(NativeAuthoredProjectileRoot {
                root_id, shooter_id, shooter_side, live_projectiles: live,
                enemy_contact, near_enemy,
            });
        }
        initial_projectile_roots.sort_unstable_by_key(|root| root.root_id);
        // Fire Tanks may break only an actual imported static Obstacle.
        // Never quietly point a blast at a nonexistent/other-kind entity.
        let static_obstacle_ids: HashSet<i64> = entities.iter()
            .filter_map(|entity| match entity {
                NativeAuthoredEntity::BoxObstacle { entity_id, obstacle_kind, .. } |
                NativeAuthoredEntity::StaticGeometryObstacle { entity_id, obstacle_kind, .. }
                    if matches!(*obstacle_kind,
                        ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) =>
                    Some(*entity_id),
                _ => None,
            }).collect();
        for entry in &entities {
            if let NativeAuthoredEntity::MapObject { object, .. } = entry {
                if object.fire_tank.and_then(|tank| tank.target_obstacle_id)
                    .is_some_and(|id| !static_obstacle_ids.contains(&id))
                {
                    return Err(NativeSnapshotError::InvalidMapObject(
                        object.entity_id,
                    ));
                }
            }
        }
        // Unity GameState.GetId allocates Stage-wide ascending entity IDs.
        // Ships and obstacles have separate source collections; merging
        // them by exact allocated ID restores the real creation order and
        // satisfies CombatWorld's monotonically increasing entity ledger.
        entities.sort_unstable_by_key(NativeAuthoredEntity::entity_id);
        let live_ships: HashMap<i64, i32> = entities.iter().filter_map(|entity|
            match entity {
                NativeAuthoredEntity::Ship(ship) =>
                    Some((ship.entity_id, ship.side)),
                _ => None,
            }
        ).collect();
        // Unity CarrierSquad.SetupCarrierSquad creates homogeneous Drone
        // or Striker groups for ONE parent Carrier. This import-only map
        // validates the authoritative ship links before commands can use
        // the source IsCarrierSquad flag. It is not kept in the live world.
        let carrier_children: HashMap<i64, (u8, Option<i64>)> =
            if raw.schema_version >= 28 {
                entities.iter().filter_map(|entity| {
                    let NativeAuthoredEntity::Ship(ship) = entity else {
                        return None;
                    };
                    let parent = match ship.ship_type {
                        8 => ship.drone_carrier_id,
                        19 => match &ship.special {
                            Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) =>
                                carrier.carrier_id,
                            _ => return None,
                        },
                        _ => return None,
                    };
                    Some((ship.entity_id, (ship.ship_type, parent)))
                }).collect()
            } else { HashMap::new() };
        let ship_types: HashMap<i64, u8> = entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => Some((ship.entity_id, ship.ship_type)),
            _ => None,
        }).collect();
        let mining_asteroid_ids: HashSet<i64> = entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::MiningAsteroid { obstacle, .. } => Some(obstacle.entity_id),
            _ => None,
        }).collect();
        let mut source_squads = Vec::with_capacity(raw.squads.len());
        let mut imported_scripted_queues = Vec::new();
        let mut squad_ids = HashSet::with_capacity(raw.squads.len());
        let mut registered_ships = HashSet::with_capacity(live_ships.len());
        let mut used_numbers = HashSet::with_capacity(raw.squads.len());
        let mut saved_ids = HashSet::new();
        for squad in raw.squads {
            if squad.item_id <= 0 || squad.side <= 0 || squad.member_ids.is_empty() {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if raw.schema_version >= 69 &&
                squad.saved_squad_is_loaded_into_level.is_none()
            {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if !squad_ids.insert(squad.item_id) {
                return Err(NativeSnapshotError::DuplicateSquad(squad.item_id));
            }
            if squad.initial_scripted_queue_repeat &&
                squad.initial_scripted_queue.is_empty() {
                return Err(NativeSnapshotError::InvalidScriptedQueue);
            }
            if !squad.initial_scripted_queue.is_empty() {
                let active_is_scripted_move = squad.initial_move_command.as_ref()
                    .is_some_and(|command| command.scripted &&
                        matches!(command.kind.as_deref(),
                            Some("move-to-point") | Some("move-to-random"))) ||
                    (raw.schema_version >= 43 &&
                        squad.initial_aggressive_command.is_some());
                if raw.schema_version < 42 || raw.has_policy_episode ||
                    !active_is_scripted_move ||
                    squad.initial_scripted_queue.len() > 256 {
                    return Err(NativeSnapshotError::InvalidScriptedQueue);
                }
                let mut orders = Vec::with_capacity(squad.initial_scripted_queue.len());
                for command in &squad.initial_scripted_queue {
                    if command.target_entity_id != 0 &&
                        (raw.schema_version < 47 ||
                         !matches!(command.kind.as_str(), "full-retreat" | "mining")) {
                        return Err(NativeSnapshotError::InvalidScriptedQueue);
                    }
                    if !command.target_entity_ids.is_empty() &&
                        (raw.schema_version < 47 || command.kind != "heal") {
                        return Err(NativeSnapshotError::InvalidScriptedQueue);
                    }
                    let order = match command.kind.as_str() {
                        "move-to-point" if command.target_squad_item_id == 0 && command.range == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::MoveToPoint {
                                destination: command.destination.into_vec(),
                            },
                        "move-to-random" if command.target_squad_item_id == 0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::MoveToRandom {
                                range: command.range,
                            },
                        "aggressive" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::Aggressive {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "retreat" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::Retreat {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "bombing-run" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::BombingRun {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "charge" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::Charge {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "circle-squad" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::CircleSquad {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "right-swipe" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::RightSwipe {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "left-swipe" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::LeftSwipe {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "in-and-out" if command.target_squad_item_id > 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::InAndOut {
                                enemy_squad_item_id: command.target_squad_item_id,
                            },
                        "hold" if command.target_squad_item_id == 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::Hold,
                        "closest-friendly" if command.target_squad_item_id == 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 =>
                            crate::policy_only_metadata::NativeScriptedOrder::ClosestFriendly,
                        "scouting" if command.target_squad_item_id == 0 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 => {
                            let mut max_sight = 0;
                            for &ship_id in &squad.member_ids {
                                let sight = source_vision.get(&ship_id)
                                    .and_then(|vision| vision.source_sight)
                                    .ok_or(NativeSnapshotError::InvalidScriptedQueue)?;
                                max_sight = max_sight.max(sight);
                            }
                            crate::policy_only_metadata::NativeScriptedOrder::Scouting {
                                max_sight: max_sight as f32,
                                human_side: raw.human_side,
                            }
                        }
                        "full-retreat" if raw.schema_version >= 47 &&
                            command.target_entity_id > 0 && command.target_squad_item_id == 0 &&
                            command.target_entity_ids.is_empty() &&
                            command.range == 0.0 && command.destination.x == 0.0 &&
                            command.destination.y == 0.0 &&
                            ship_types.get(&command.target_entity_id) == Some(&20) &&
                            ship_sides.get(&command.target_entity_id) == Some(&squad.side) =>
                            crate::policy_only_metadata::NativeScriptedOrder::FullRetreat {
                                warp_gate_id: command.target_entity_id,
                            },
                        "mining" if raw.schema_version >= 47 &&
                            command.target_entity_id > 0 && command.target_squad_item_id == 0 &&
                            command.target_entity_ids.is_empty() && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 &&
                            entities.iter().any(|entity| matches!(entity,
                                NativeAuthoredEntity::MiningAsteroid { obstacle, .. }
                                    if obstacle.entity_id == command.target_entity_id)) =>
                            crate::policy_only_metadata::NativeScriptedOrder::Mining {
                                asteroid_id: command.target_entity_id,
                            },
                        "heal" if raw.schema_version >= 47 &&
                            command.target_entity_id == 0 && command.target_squad_item_id == 0 &&
                            !command.target_entity_ids.is_empty() &&
                            command.target_entity_ids.len() <= 256 && command.range == 0.0 &&
                            command.destination.x == 0.0 && command.destination.y == 0.0 &&
                            command.target_entity_ids.iter().all(|id|
                                ship_types.get(id) == Some(&2) &&
                                ship_sides.get(id) == Some(&squad.side)) =>
                            crate::policy_only_metadata::NativeScriptedOrder::Heal {
                                beehive_ids: std::sync::Arc::from(
                                    command.target_entity_ids.clone(),
                                ),
                            },
                        _ => return Err(NativeSnapshotError::InvalidScriptedQueue),
                    };
                    if !order.valid() {
                        return Err(NativeSnapshotError::InvalidScriptedQueue);
                    }
                    orders.push(order);
                }
                if squad.initial_scripted_queue_repeat {
                    let member_is_honeybee = squad.member_ids.len() == 1 &&
                        ship_types.get(&squad.member_ids[0]) == Some(&14);
                    let active_is_pluto_opening = raw.source_level_options_id == Some(0) &&
                        squad.side == raw.bee_side && member_is_honeybee &&
                        squad.initial_move_command.as_ref().is_some_and(|command|
                            command.scripted && command.kind.as_deref() == Some("move-to-point") &&
                            (command.destination.x - 70.0).abs() <= 0.001 &&
                            (command.destination.y + 30.0).abs() <= 0.001);
                    let pending_are_pluto_random_moves = orders.len() == 5 &&
                        orders.iter().all(|order| matches!(order,
                            crate::policy_only_metadata::NativeScriptedOrder::MoveToRandom { range }
                                if (*range - 16.0).abs() <= f32::EPSILON));
                    if raw.schema_version < 48 || !active_is_pluto_opening ||
                        !pending_are_pluto_random_moves {
                        return Err(NativeSnapshotError::InvalidScriptedQueue);
                    }
                    // Pluto I's native campaign setup owns the repeat callback and
                    // reconstructs this exact sequence once the opening move ends.
                } else {
                    imported_scripted_queues.push(
                        crate::policy_only_metadata::NativeScriptedQueuePlan {
                            squad_item_id: squad.item_id,
                            repeat: false,
                            activation: crate::policy_only_metadata::NativeScriptedActivation::Immediate,
                            orders,
                        },
                    );
                }
            }
            let saved_squad_id = match squad.saved_squad_id {
                Some(0) => None,
                Some(id) if id > 0 && squad.is_minion_squad == Some(false) &&
                    saved_ids.insert(id) => Some(id),
                None if raw.schema_version < 35 => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let (hotkey_number, original_squad_count) =
                if let Some(counts) = original_squad_counts {
                    let side = usize::try_from(squad.side - 1)
                        .ok().filter(|&side| side < 2)
                        .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                    let number = squad.squad_number
                        .and_then(|number| u32::try_from(number).ok())
                        .filter(|&number| number > 0)
                        .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                    let minion = squad.is_minion_squad
                        .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                    if !minion &&
                        (!used_numbers.insert((squad.side, number)) || number > counts[side])
                    {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    ((!minion).then_some(number), Some(counts[side]))
                } else {
                    // Older Unity snapshots carried each Squad.SquadNumber
                    // before the exporter added OriginalSquadCounts. Keep
                    // exact shortcuts when that identity is explicit; the
                    // client can select it directly without guessing a wrap.
                    let number = squad.squad_number
                        .and_then(|number| u32::try_from(number).ok())
                        .filter(|&number| (1..=10).contains(&number));
                    let numbered = squad.is_minion_squad == Some(false);
                    if numbered && number.is_some_and(|number|
                        !used_numbers.insert((squad.side, number)))
                    {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    (numbered.then_some(number).flatten(), None)
                };
            for &ship_id in &squad.member_ids {
                if live_ships.get(&ship_id) != Some(&squad.side) {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
                if !registered_ships.insert(ship_id) {
                    return Err(NativeSnapshotError::DuplicateSquadShip(ship_id));
                }
            }
            let shooting_index = bees_hivemind::protocol::SHOOTING_STRATEGIES.iter()
                .position(|&name| name == squad.shooting_strategy)
                .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
            if raw.schema_version >= 31 && squad.should_chase.is_none() {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if raw.schema_version >= 32 &&
                (squad.is_matching_speed.is_none() || squad.current_speed.is_none())
            {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if raw.schema_version >= 33 && squad.cease_fire.is_none() {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            let matching_speed = if squad.is_matching_speed == Some(true) {
                let speed = squad.current_speed
                    .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if !speed.is_finite() || speed < 0.0 {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
                Some(speed)
            } else { None };
            if raw.schema_version >= 24 && squad.is_carrier_squad.is_none() {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if raw.schema_version >= 28 && squad.is_carrier_squad == Some(true) {
                let first = carrier_children.get(&squad.member_ids[0])
                    .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                // No guessed Carrier Squad or cross-parent ship transfer.
                // An orphaned squad has None as its shared parent.
                if squad.member_ids.iter().any(|id|
                    carrier_children.get(id) != Some(first)
                ) {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if raw.schema_version >= 26 && squad.banned_strategies.is_none() {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            let command_bans = squad.banned_strategies.map(|names| {
                let mut bans = Vec::with_capacity(names.len());
                for name in names {
                    let index = bees_hivemind::protocol::COMMAND_STRATEGIES.iter()
                        .position(|&candidate| candidate == name)
                        .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                    let kind = bees_hivemind::dispatch::LocalCommandKind::from_server_strategy_id((index + 1) as u8)
                        .expect("canonical command table");
                    if bans.contains(&kind) { return Err(NativeSnapshotError::InvalidSquad(squad.item_id)); }
                    bans.push(kind);
                }
                Ok(bans)
            }).transpose()?;
            let hivemind = match (
                squad.is_hivemind_controlled, squad.is_immobile,
                squad.opponent_id_decimal,
            ) {
                (Some(hivemind_controlled), Some(immobile), Some(id)) => {
                    let opponent_id = id.parse::<u64>()
                        .map_err(|_| NativeSnapshotError::InvalidSquad(squad.item_id))?;
                    // Mixed-production Levels legitimately have neural
                    // squads controlled by neither the user nor HiveMind.
                    // Only simultaneous competing authorities are invalid;
                    // an idle/source-scripted squad is also not HiveMind.
                    if opponent_id.to_string() != id ||
                        (hivemind_controlled && squad.user_controlled) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    Some(bees_gameplay::level_host::NativeHiveMindSquadSource {
                        opponent_id, hivemind_controlled, immobile,
                    })
                },
                (None, None, None) if raw.schema_version < 27 => None,
                _ => return Err(NativeSnapshotError::MissingHiveMindSource),
            };
            let custom_color_rgb = match (squad.has_custom_color, squad.custom_color) {
                (Some(true), Some(color)) if color.valid() => Some(color.rgb8()),
                (Some(true), _) => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
                // Original squad colors are only rendered when Unity's
                // HasCustomColor flag is true. Ignore unused/default color
                // channels; they must not invalidate a physics snapshot.
                _ => None,
            };
            let mother_squad_item_id = match squad.mother_squad_item_id {
                Some(id) if id > 0 => Some(id),
                Some(0) | None => None,
                Some(_) => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_move_command = match squad.initial_move_command {
                Some(command) if command.command_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    command.timeout.valid_recovery() && !command.timeout.canceled &&
                    !command.timeout.recurring => {
                    let command_kind = match command.kind.as_deref() {
                        Some("move-to-point") => bees_hivemind::dispatch::LocalCommandKind::MoveToPoint,
                        Some("move-to-random") if raw.schema_version >= 42 =>
                            bees_hivemind::dispatch::LocalCommandKind::MoveToRandom,
                        None if raw.schema_version < 42 =>
                            bees_hivemind::dispatch::LocalCommandKind::MoveToPoint,
                        _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
                    };
                    if command_kind == bees_hivemind::dispatch::LocalCommandKind::MoveToPoint &&
                        !command.scripted &&
                        (!squad.user_controlled || !squad.can_accept_input) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    Some(crate::scene_builder::NativeAuthoredMoveCommand {
                        sequence: command.command_id as u64,
                        command_kind,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        scripted: command.scripted,
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_aggressive_command = match squad.initial_aggressive_command {
                Some(command) if raw.schema_version >= 43 &&
                    command.command_id > 0 && command.enemy_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    command.target_original_queue.len() <= 256 &&
                    command.target_pending_queue.len() <= 256 &&
                    command.retained_targets.len() <= 256 &&
                    command.target_original_queue.iter().chain(&command.target_pending_queue)
                        .all(|id| *id > 0) &&
                    command.retained_targets.iter().all(|entry|
                        entry.ship_id > 0 && entry.target_ship_id > 0
                    ) => {
                    let coroutine_cursor = match command.coroutine_next_member {
                        index if index >= 0 &&
                            usize::try_from(index).ok().is_some_and(|index|
                                index <= command.coroutine_member_ids.len()) &&
                            !command.coroutine_member_ids.is_empty() &&
                            command.coroutine_member_ids == squad.member_ids =>
                                Some(usize::try_from(index).expect("nonnegative cursor")),
                        -1 if command.coroutine_member_ids.is_empty() => None,
                        _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
                    };
                    if initial_move_command.is_some() ||
                        squad.is_hivemind_controlled == Some(true) ||
                        command.consecutive_range_polls > 2 ||
                        (command.comfortably_in_range && command.consecutive_range_polls != 0) ||
                        (command.has_taken_position && !command.comfortably_in_range) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut retained_targets = Vec::with_capacity(command.retained_targets.len());
                    let mut retained_ships = HashSet::with_capacity(command.retained_targets.len());
                    for entry in command.retained_targets {
                        if !retained_ships.insert(entry.ship_id) {
                            return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                        }
                        retained_targets.push((entry.ship_id, entry.target_ship_id));
                    }
                    Some(NativeSourceAggressiveCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::ImportedAggressiveState {
                            comfortably_in_range: command.comfortably_in_range,
                            consecutive_range_polls: command.consecutive_range_polls,
                            has_taken_position: command.has_taken_position,
                            close_to_target: command.close_to_target,
                            next_coroutine_member: coroutine_cursor,
                            target_original_queue: command.target_original_queue,
                            target_pending_queue: command.target_pending_queue,
                            retained_targets,
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_circle_command = match squad.initial_circle_command {
                Some(command) if raw.schema_version >= 55 &&
                    command.command_id > 0 && command.enemy_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds -
                        if command.reached_enemy { 0.25 } else { 3.0 }).abs() <= 0.001 &&
                    command.reached_enemy == command.has_set_ideal_distance &&
                    command.ideal_distance.is_finite() && command.ideal_distance >= 0.0 &&
                    command.last_destination.into_vec().is_finite() &&
                    !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() =>
                    Some(NativeSourceCircleCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::NativeCircleInitialState {
                            reached_enemy: command.reached_enemy,
                            has_set_ideal_distance: command.has_set_ideal_distance,
                            ideal_distance: command.ideal_distance,
                            last_destination: command.last_destination.into_vec(),
                        },
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_friendly_command = match squad.initial_friendly_command {
                Some(command) if raw.schema_version >= 56 &&
                    command.command_id > 0 && command.target_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    ((command.guard && (0..=3).contains(&command.guard_position) &&
                        !command.has_timeout) ||
                     (!command.guard && command.guard_position == -1 &&
                        command.has_timeout && command.timeout.valid_recovery() &&
                        !command.timeout.canceled && !command.timeout.recurring &&
                        command.timeout.length_seconds > 0.0)) &&
                    !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() =>
                    Some(NativeSourceFriendlyCommand {
                        sequence: command.command_id as u64,
                        target_squad_item_id: command.target_squad_item_id,
                        guard_position: command.guard.then_some(command.guard_position as usize),
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        timeout: command.has_timeout.then_some(command.timeout),
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_charge_command = match squad.initial_charge_command {
                Some(command) if raw.schema_version >= 52 &&
                    command.command_id > 0 && command.enemy_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    command.timeout.valid_recovery() && !command.timeout.canceled &&
                    !command.timeout.recurring && initial_move_command.is_none() &&
                    initial_aggressive_command.is_none() &&
                    !squad.member_ids.is_empty() &&
                    squad.is_hivemind_controlled != Some(true) &&
                    squad.member_ids.iter().all(|id| ship_types.get(id) == Some(&0)) =>
                    Some(NativeSourceChargeCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_bombing_command = match squad.initial_bombing_command {
                Some(command) if raw.schema_version >= 53 &&
                    command.command_id > 0 && command.enemy_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    command.timer_loops >= 0 &&
                    (if command.fast_poll {
                        (command.command_poll.length_seconds - 0.25).abs() <= 0.001
                    } else {
                        (command.command_poll.length_seconds - 2.0).abs() <= 0.001
                    }) && !squad.member_ids.is_empty() &&
                    squad.member_ids.iter().all(|id|
                        matches!(ship_types.get(id), Some(&10) | Some(&19) | Some(&22))
                    ) && initial_move_command.is_none() &&
                    initial_aggressive_command.is_none() &&
                    initial_charge_command.is_none() &&
                    squad.is_hivemind_controlled != Some(true) => {
                    let mut striker_states = Vec::with_capacity(command.strikers.len());
                    let mut striker_ids = HashSet::with_capacity(command.strikers.len());
                    for state in command.strikers {
                        if state.ship_id <= 0 || state.returned && !state.completed ||
                            ship_types.get(&state.ship_id) != Some(&19) ||
                            !striker_ids.insert(state.ship_id) {
                            return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                        }
                        striker_states.push((state.ship_id, state.completed, state.returned));
                    }
                    striker_states.sort_unstable_by_key(|state| state.0);
                    let mut expected_strikers = squad.member_ids.iter().copied()
                        .filter(|id| ship_types.get(id) == Some(&19))
                        .collect::<Vec<_>>();
                    expected_strikers.sort_unstable();
                    if striker_states.iter().map(|state| state.0).collect::<Vec<_>>() !=
                        expected_strikers {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    Some(NativeSourceBombingCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        fast_poll: command.fast_poll,
                        timer_loops: command.timer_loops as u64,
                        strikers: striker_states,
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_mining_command = match squad.initial_mining_command {
                Some(command) if raw.schema_version >= 54 &&
                    command.command_id > 0 && command.target_asteroid_id > 0 &&
                    mining_asteroid_ids.contains(&command.target_asteroid_id) &&
                    command.mined_tsv >= 0 &&
                    command.destination_offset.into_vec().is_finite() &&
                    command.command_poll.valid_recovery() &&
                    (!command.command_poll.canceled || command.has_found_all) &&
                    command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() => {
                    let mut eligible = HashSet::with_capacity(command.mining_ship_ids.len());
                    if command.mining_ship_ids.iter().any(|id| *id <= 0 ||
                        !squad.member_ids.contains(id) ||
                        !ship_types.get(id).is_some_and(|kind|
                            bees_sim::combat_world::is_mining_ship_type(*kind)
                        ) || !eligible.insert(*id)
                    ) || command.currently_mining_ship_ids.iter().any(|id| *id <= 0 ||
                        !eligible.contains(id)
                    ) || command.currently_mining_ship_ids.iter().collect::<HashSet<_>>().len() !=
                        command.currently_mining_ship_ids.len() ||
                        command.currently_mining_ship_ids.iter().any(|id|
                            live_ships.get(id).is_none()
                        ) || (command.has_found_all && command.mining_ship_ids.iter().any(|id|
                            !command.currently_mining_ship_ids.contains(id)
                        )) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    if let Some(timer) = command.mining_poll {
                        if !timer.valid_recovery() || timer.canceled || !timer.recurring ||
                            (timer.length_seconds - 5.0).abs() > 0.001 {
                            return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                        }
                    }
                    if let Some(timer) = command.stop_moving_poll {
                        if !timer.valid_recovery() || timer.canceled || timer.recurring ||
                            (timer.length_seconds - 5.0).abs() > 0.001 ||
                            !command.has_found_all {
                            return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                        }
                    }
                    if !command.currently_mining_ship_ids.is_empty() &&
                        command.mining_poll.is_none() {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut animation_seen = HashSet::with_capacity(
                        command.mining_animation_states.len(),
                    );
                    if (raw.schema_version >= 65 && command.mining_animation_states.len() !=
                        command.currently_mining_ship_ids.len()) ||
                        command.mining_animation_states.iter().any(|state|
                            !command.currently_mining_ship_ids.contains(&state.ship_id) ||
                            !state.elapsed_seconds.is_finite() ||
                            !(0.0..=3600.0).contains(&state.elapsed_seconds) ||
                            !animation_seen.insert(state.ship_id)
                        ) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let animation_elapsed = command.mining_animation_states.into_iter()
                        .map(|state| (state.ship_id, state.elapsed_seconds)).collect();
                    Some(NativeSourceMiningCommand {
                        sequence: command.command_id as u64,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::NativeMiningInitialState {
                            target_id: command.target_asteroid_id,
                            destination_offset: command.destination_offset.into_vec(),
                            eligible: command.mining_ship_ids,
                            currently_mining: command.currently_mining_ship_ids,
                            animation_elapsed,
                            has_found_all: command.has_found_all,
                            mined_tsv: command.mined_tsv,
                            mining_timer: command.mining_poll,
                            stop_moving_timer: command.stop_moving_poll,
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_patrol_command = match squad.initial_patrol_command {
                Some(command) if raw.schema_version >= 57 && command.command_id > 0 &&
                    command.corners.iter().all(|corner| corner.into_vec().is_finite()) &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    !squad.member_ids.is_empty() && initial_move_command.is_none() &&
                    initial_aggressive_command.is_none() && initial_circle_command.is_none() &&
                    initial_friendly_command.is_none() && initial_charge_command.is_none() &&
                    initial_bombing_command.is_none() && initial_mining_command.is_none() =>
                    Some(NativeSourcePatrolCommand {
                        sequence: command.command_id as u64,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        corners: command.corners.map(UnityVec2::into_vec),
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_hold_command = match squad.initial_hold_command {
                Some(command) if raw.schema_version >= 58 && command.command_id > 0 &&
                    command.timeout.valid_recovery() && !command.timeout.canceled &&
                    !command.timeout.recurring && command.timeout.length_seconds > 0.0 &&
                    !squad.member_ids.is_empty() && initial_move_command.is_none() &&
                    initial_aggressive_command.is_none() && initial_circle_command.is_none() &&
                    initial_friendly_command.is_none() && initial_charge_command.is_none() &&
                    initial_bombing_command.is_none() && initial_mining_command.is_none() &&
                    initial_patrol_command.is_none() =>
                    Some(NativeSourceHoldCommand {
                        sequence: command.command_id as u64,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        timeout: command.timeout,
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_scouting_command = match squad.initial_scouting_command {
                Some(command) if raw.schema_version >= 59 && command.command_id > 0 &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 5.0).abs() <= 0.001 &&
                    command.has_timeout == command.timeout.is_some() &&
                    command.found_ships == command.after_sighting.is_some() &&
                    command.has_timeout != command.found_ships &&
                    command.timeout.is_none_or(|timer| timer.valid_recovery() &&
                        !timer.canceled && !timer.recurring &&
                        (timer.length_seconds - 300.0).abs() <= 0.001) &&
                    command.beacon_poll.is_some() == !command.scout_ids.is_empty() &&
                    command.beacon_poll.is_none_or(|timer| timer.valid_recovery() &&
                        !timer.canceled && timer.recurring &&
                        (timer.length_seconds - 10.0).abs() <= 0.001) &&
                    command.after_sighting.is_none_or(|timer| timer.valid_recovery() &&
                        !timer.canceled && !timer.recurring &&
                        (timer.length_seconds - 5.0).abs() <= 0.001) &&
                    !squad.member_ids.is_empty() && initial_move_command.is_none() &&
                    initial_aggressive_command.is_none() && initial_circle_command.is_none() &&
                    initial_friendly_command.is_none() && initial_charge_command.is_none() &&
                    initial_bombing_command.is_none() && initial_mining_command.is_none() &&
                    initial_patrol_command.is_none() && initial_hold_command.is_none() => {
                    let mut seen = HashSet::with_capacity(command.scout_ids.len());
                    if command.scout_ids.iter().any(|id| *id <= 0 ||
                        !squad.member_ids.contains(id) ||
                        !ship_types.get(id).is_some_and(|kind|
                            *kind == bees_sim::combat_world::SCOUT_TYPE
                        ) || !seen.insert(*id)
                    ) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    Some(NativeSourceScoutingCommand {
                        sequence: command.command_id as u64,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                        scout_ids: command.scout_ids,
                        beacon_timer: command.beacon_poll,
                        after_sighting: command.after_sighting,
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_heal_command = match squad.initial_heal_command {
                Some(command) if raw.schema_version >= 60 && command.command_id > 0 &&
                    command.earned_tsv >= 0 && command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    !command.beehive_ids.is_empty() && !squad.member_ids.is_empty() &&
                    command.healing_poll.is_none_or(|timer| timer.valid_recovery() &&
                        !timer.canceled && timer.recurring &&
                        (timer.length_seconds - 1.0).abs() <= 0.001) &&
                    (command.healing_ship_ids.is_empty() || command.healing_poll.is_some()) &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() && initial_friendly_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() &&
                    initial_mining_command.is_none() && initial_patrol_command.is_none() &&
                    initial_hold_command.is_none() && initial_scouting_command.is_none() => {
                    let mut hive_set = HashSet::with_capacity(command.beehive_ids.len());
                    if command.beehive_ids.iter().any(|id| *id <= 0 ||
                        live_ships.get(id) != Some(&squad.side) ||
                        ship_types.get(id) != Some(&2) || !hive_set.insert(*id)
                    ) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut assigned = Vec::with_capacity(command.assignments.len());
                    let mut assignment_by_ship = HashMap::with_capacity(command.assignments.len());
                    let mut per_hive = HashMap::<i64, usize>::new();
                    for assignment in command.assignments {
                        if assignment.ship_id <= 0 || assignment.beehive_id <= 0 ||
                            !squad.member_ids.contains(&assignment.ship_id) ||
                            !hive_set.contains(&assignment.beehive_id) ||
                            assignment_by_ship.insert(assignment.ship_id, assignment.beehive_id).is_some()
                        {
                            return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                        }
                        *per_hive.entry(assignment.beehive_id).or_default() += 1;
                        assigned.push((assignment.ship_id, assignment.beehive_id));
                    }
                    if per_hive.values().any(|&count| count > 4) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut queued = HashSet::with_capacity(
                        command.pending_ship_ids.len() + assignment_by_ship.len(),
                    );
                    if command.pending_ship_ids.iter().any(|id| *id <= 0 ||
                        !squad.member_ids.contains(id) || !queued.insert(*id)
                    ) || assignment_by_ship.keys().any(|id| !queued.insert(*id)) ||
                        queued.len() != command.pending_ship_ids.len() + assignment_by_ship.len() {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut active = HashSet::with_capacity(
                        command.waiting_ship_ids.len() + command.healing_ship_ids.len(),
                    );
                    if command.waiting_ship_ids.iter().chain(&command.healing_ship_ids).any(|id|
                        !assignment_by_ship.contains_key(id) || !active.insert(*id)
                    ) || active.len() != assignment_by_ship.len() {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    Some(NativeSourceHealCommand {
                        sequence: command.command_id as u64,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::NativeHealInitialState {
                            hives: command.beehive_ids,
                            pending: command.pending_ship_ids,
                            assigned,
                            waiting: command.waiting_ship_ids,
                            healing: command.healing_ship_ids,
                            healing_timer: command.healing_poll,
                            earned_tsv: command.earned_tsv,
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_full_retreat_command = match squad.initial_full_retreat_command {
                Some(command) if raw.schema_version >= 61 && command.command_id > 0 &&
                    command.gate_id > 0 &&
                    live_ships.get(&command.gate_id) == Some(&squad.side) &&
                    ship_types.get(&command.gate_id) == Some(&bees_sim::combat_world::WARP_GATE_TYPE) &&
                    command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    command.timeout.valid_recovery() && !command.timeout.canceled &&
                    !command.timeout.recurring &&
                    (command.timeout.length_seconds - command_settings.max_command_seconds).abs() <= 0.001 &&
                    (command.gate_ready &&
                        (command.gate_opening_elapsed - bees_sim::combat_world::WARP_GATE_OPENING_SECONDS).abs() <= 0.001 ||
                     !command.gate_ready &&
                        command.gate_opening_elapsed < bees_sim::combat_world::WARP_GATE_OPENING_SECONDS &&
                        command.gate_ready_loop_elapsed == 0.0) &&
                    command.gate_opening_elapsed.is_finite() &&
                    command.gate_ready_loop_elapsed.is_finite() &&
                    command.gate_ready_loop_elapsed >= 0.0 &&
                    !command.participant_ids.is_empty() && !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() && initial_friendly_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() &&
                    initial_mining_command.is_none() && initial_patrol_command.is_none() &&
                    initial_hold_command.is_none() && initial_scouting_command.is_none() &&
                    initial_heal_command.is_none() => {
                    let mut participants = HashSet::with_capacity(command.participant_ids.len());
                    if command.participant_ids.iter().any(|id| *id <= 0 ||
                        !squad.member_ids.contains(id) || *id == command.gate_id ||
                        ship_types.get(id) == Some(&bees_sim::combat_world::WARP_GATE_TYPE) ||
                        !participants.insert(*id)
                    ) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let mut waiting = HashSet::with_capacity(command.waiting_ids.len());
                    if command.waiting_ids.iter().any(|id|
                        !participants.contains(id) || !waiting.insert(*id)
                    ) {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                    let warp_poll = match command.warp_poll {
                        Some(timer) if timer.valid_recovery() && !timer.canceled &&
                            timer.recurring && (timer.length_seconds - 2.0).abs() <= 0.001 => timer,
                        None => {
                            let mut timer = bees_sim::timer::ScaledTimer::new(2.0, true, false);
                            timer.cancel();
                            timer
                        }
                        _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
                    };
                    Some(NativeSourceFullRetreatCommand {
                        sequence: command.command_id as u64,
                        gate_id: command.gate_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        timeout: command.timeout,
                        state: bees_gameplay::commands::NativeFullRetreatInitialState {
                            gate_id: command.gate_id,
                            participants: command.participant_ids,
                            waiting: command.waiting_ids,
                            warp_poll,
                            wait_precedes_timeout: command.wait_precedes_timeout,
                            gate_opening_elapsed: command.gate_opening_elapsed,
                            gate_ready_loop_elapsed: command.gate_ready_loop_elapsed,
                            earned_tsv: command.earned_tsv,
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_swipe_command = match squad.initial_swipe_command {
                Some(command) if raw.schema_version >= 62 && command.command_id > 0 &&
                    command.enemy_squad_item_id > 0 &&
                    command.command_poll.valid_recovery() && !command.command_poll.canceled &&
                    command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    command.destination_x.is_finite() && command.destination_y.is_finite() &&
                    (command.reached_enemy ||
                        (command.destination_x == 0.0 && command.destination_y == 0.0)) &&
                    matches!(command.kind.as_str(), "right" | "left") &&
                    !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() && initial_friendly_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() &&
                    initial_mining_command.is_none() && initial_patrol_command.is_none() &&
                    initial_hold_command.is_none() && initial_scouting_command.is_none() &&
                    initial_heal_command.is_none() && initial_full_retreat_command.is_none() => {
                    Some(NativeSourceSwipeCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        kind: if command.kind == "right" {
                            bees_hivemind::dispatch::LocalCommandKind::RightSwipe
                        } else {
                            bees_hivemind::dispatch::LocalCommandKind::LeftSwipe
                        },
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::NativeSwipeInitialState {
                            reached_enemy: command.reached_enemy,
                            destination: bees_sim::geometry::Vec2::new(
                                command.destination_x, command.destination_y,
                            ),
                        target_original_queue: command.target_original_queue,
                        target_pending_queue: command.target_pending_queue,
                        retained_targets: command.retained_targets.into_iter()
                            .map(|entry| (entry.ship_id, entry.target_ship_id)).collect(),
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_in_and_out_command = match squad.initial_in_and_out_command {
                Some(command) if raw.schema_version >= 63 && command.command_id > 0 &&
                    command.enemy_squad_item_id > 0 && command.command_poll.valid_recovery() &&
                    !command.command_poll.canceled && command.command_poll.recurring &&
                    (command.command_poll.length_seconds - 3.0).abs() <= 0.001 &&
                    command.target_original_queue.len() <= 256 &&
                    command.target_pending_queue.len() <= 256 &&
                    command.retained_targets.len() <= 256 &&
                    command.target_original_queue.iter().chain(&command.target_pending_queue)
                        .all(|id| *id > 0) &&
                    command.retained_targets.iter().all(|entry|
                        entry.ship_id > 0 && entry.target_ship_id > 0
                    ) && command.return_x.is_finite() && command.return_y.is_finite() &&
                    !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() && initial_friendly_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() &&
                    initial_mining_command.is_none() && initial_patrol_command.is_none() &&
                    initial_hold_command.is_none() && initial_scouting_command.is_none() &&
                    initial_heal_command.is_none() && initial_full_retreat_command.is_none() &&
                    initial_swipe_command.is_none() => {
                    Some(NativeSourceInAndOutCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        command_poll: command.command_poll,
                        state: bees_gameplay::commands::NativeInAndOutInitialState {
                            reached_enemy: command.reached_enemy,
                            return_point: bees_sim::geometry::Vec2::new(
                                command.return_x, command.return_y,
                            ),
                            target_original_queue: command.target_original_queue,
                            target_pending_queue: command.target_pending_queue,
                            retained_targets: command.retained_targets.into_iter()
                                .map(|entry| (entry.ship_id, entry.target_ship_id)).collect(),
                        },
                    })
                },
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            let initial_retreat_command = match squad.initial_retreat_command {
                Some(command) if raw.schema_version >= 64 && command.command_id > 0 &&
                    command.enemy_squad_item_id > 0 &&
                    ((command.already_safe && command.command_poll.is_none() &&
                        command.delay_finalize.is_some_and(|timer|
                            timer.valid_recovery() && !timer.canceled && !timer.recurring &&
                            (timer.length_seconds - 3.0).abs() <= 0.001
                        )) || (!command.already_safe && command.delay_finalize.is_none() &&
                        command.command_poll.is_some_and(|timer|
                            timer.valid_recovery() && !timer.canceled && timer.recurring &&
                            (timer.length_seconds - 3.0).abs() <= 0.001
                        ))) && !squad.member_ids.is_empty() &&
                    initial_move_command.is_none() && initial_aggressive_command.is_none() &&
                    initial_circle_command.is_none() && initial_friendly_command.is_none() &&
                    initial_charge_command.is_none() && initial_bombing_command.is_none() &&
                    initial_mining_command.is_none() && initial_patrol_command.is_none() &&
                    initial_hold_command.is_none() && initial_scouting_command.is_none() &&
                    initial_heal_command.is_none() && initial_full_retreat_command.is_none() &&
                    initial_swipe_command.is_none() && initial_in_and_out_command.is_none() =>
                    Some(NativeSourceRetreatCommand {
                        sequence: command.command_id as u64,
                        enemy_squad_item_id: command.enemy_squad_item_id,
                        shooting: bees_hivemind::protocol::StrategyIdentity {
                            id: (shooting_index + 1) as u8,
                            name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                        },
                        state: bees_gameplay::commands::NativeRetreatInitialState {
                            already_safe: command.already_safe,
                            command_poll: command.command_poll,
                            delay_finalize: command.delay_finalize,
                        },
                    }),
                None => None,
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            };
            if initial_circle_command.is_some() &&
                (initial_charge_command.is_some() || initial_bombing_command.is_some() ||
                    initial_mining_command.is_some()) {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            if initial_friendly_command.is_some() &&
                (initial_charge_command.is_some() || initial_bombing_command.is_some() ||
                    initial_mining_command.is_some()) {
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            source_squads.push(NativeSourceSquad {
                saved_squad_id,
                saved_squad_is_loaded_into_level: squad.saved_squad_is_loaded_into_level,
                name: squad.name,
                custom_color_rgb,
                command_bans,
                hivemind,
                is_carrier_squad: squad.is_carrier_squad,
                should_chase: squad.should_chase.unwrap_or(false),
                is_matching_speed: squad.is_matching_speed.unwrap_or(false),
                matching_speed,
                cease_fire: squad.cease_fire,
                hotkey_number,
                original_squad_count,
                is_minion_squad: squad.is_minion_squad.unwrap_or(false),
                shooting: bees_hivemind::protocol::StrategyIdentity {
                    id: (shooting_index + 1) as u8,
                    name: bees_hivemind::protocol::SHOOTING_STRATEGIES[shooting_index],
                },
                item_id: squad.item_id,
                mother_squad_item_id,
                queen_id: squad.queen_id.filter(|id| *id != 0),
                queen_wave_sequence: squad.queen_wave_sequence.filter(|sequence| *sequence != 0),
                side: squad.side,
                members: squad.member_ids,
                player_permissions: bees_gameplay::player_inputs::NativePlayerPermissions {
                    user_controlled: squad.user_controlled,
                    can_accept_input: squad.can_accept_input, locked_on: squad.locked_on,
                },
                initial_move_command,
                initial_aggressive_command,
                initial_circle_command,
                initial_friendly_command,
                initial_charge_command,
                initial_bombing_command,
                initial_mining_command,
                initial_patrol_command,
                initial_hold_command,
                initial_scouting_command,
                initial_heal_command,
                initial_full_retreat_command,
                initial_swipe_command,
                initial_in_and_out_command,
                initial_retreat_command,
            });
        }
        for squad in &source_squads {
            if let Some(command) = squad.initial_aggressive_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_circle_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_swipe_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
                let mut retained_ships = HashSet::with_capacity(
                    command.state.retained_targets.len(),
                );
                if command.state.retained_targets.iter().any(|(ship, _)|
                        !squad.members.contains(ship) ||
                        !retained_ships.insert(*ship)
                    ) {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_in_and_out_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
                let mut retained_ships = HashSet::with_capacity(
                    command.state.retained_targets.len(),
                );
                if command.state.retained_targets.iter().any(|(ship, _)|
                    !squad.members.contains(ship) || !retained_ships.insert(*ship)
                ) {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_retreat_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_friendly_command.as_ref() {
                let target = source_squads.iter().find(|candidate|
                    candidate.item_id == command.target_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if target.side != squad.side || target.item_id == squad.item_id ||
                    target.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_charge_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
            if let Some(command) = squad.initial_bombing_command.as_ref() {
                let enemy = source_squads.iter().find(|candidate|
                    candidate.item_id == command.enemy_squad_item_id
                ).ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if enemy.side == squad.side || enemy.members.is_empty() {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            }
        }
        for entity in &entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let command_owned_charge = matches!(ship.special.as_ref(),
                Some(NativeAuthoredShipSpecial::Barge {
                    initial_manual_charge: Some(state), ..
                }) if state.command_owned
            );
            if command_owned_charge && !source_squads.iter().any(|squad|
                squad.members.contains(&ship.entity_id) &&
                    squad.initial_charge_command.is_some()
            ) {
                return Err(NativeSnapshotError::InvalidShip(ship.entity_id));
            }
        }
        if registered_ships.len() != live_ships.len() {
            return Err(NativeSnapshotError::InvalidSquad(0));
        }
        let native_mission = if imported_scripted_queues.is_empty() {
            None
        } else {
            let mut mission = NativeSceneMission::default();
            mission.scripted_queues = imported_scripted_queues;
            Some(mission)
        };
        let squads_by_item_id: HashMap<_, _> = source_squads.iter()
            .map(|squad| (squad.item_id, squad)).collect();
        let queen_sequences: HashMap<i64, u64> = entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) => match &ship.special {
                Some(NativeAuthoredShipSpecial::Queen { initial, .. }) =>
                    Some((ship.entity_id, initial.next_sequence)),
                _ => None,
            },
            _ => None,
        }).collect();
        let mut queen_waves = HashSet::new();
        for squad in &source_squads {
            let beacon_members: Vec<_> = squad.members.iter().filter(|&&id|
                ship_types.get(&id) == Some(&BEACON_TYPE)
            ).copied().collect();
            if raw.schema_version >= 36 &&
                (!beacon_members.is_empty() || squad.mother_squad_item_id.is_some())
            {
                let mother_id = squad.mother_squad_item_id
                    .filter(|id| *id > 0)
                    .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                let parent = squads_by_item_id.get(&mother_id).copied()
                    .ok_or(NativeSnapshotError::InvalidSquad(squad.item_id))?;
                if squad.is_carrier_squad == Some(true) ||
                    !squad.is_minion_squad ||
                    squad.members.len() != 1 ||
                    beacon_members.as_slice() != squad.members.as_slice() ||
                    parent.item_id >= squad.item_id || parent.side != squad.side ||
                    parent.mother_squad_item_id.is_some()
                {
                    return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                }
            } else if !beacon_members.is_empty() || squad.mother_squad_item_id.is_some() {
                // Older exports did not capture MotherSquad ownership.
                // Refuse to infer it from proximity, side or fleet identity.
                return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
            }
            match (squad.queen_id, squad.queen_wave_sequence) {
                (Some(queen_id), Some(sequence)) if raw.schema_version >= 38 => {
                    if queen_id <= 0 || sequence == 0 ||
                        squad.mother_squad_item_id.is_some() ||
                        !squad.is_minion_squad || squad.members.is_empty() ||
                        !queen_waves.insert((queen_id, sequence)) ||
                        !queen_sequences.get(&queen_id).is_some_and(|latest| sequence <= *latest) ||
                        squad.members.iter().any(|id| ship_types.get(id) != Some(&22)) ||
                        !source_squads.iter().any(|candidate|
                            candidate.item_id < squad.item_id && candidate.side == squad.side &&
                            !candidate.is_minion_squad && candidate.members.contains(&queen_id))
                    {
                        return Err(NativeSnapshotError::InvalidSquad(squad.item_id));
                    }
                }
                (None, None) => {}
                _ => return Err(NativeSnapshotError::InvalidSquad(squad.item_id)),
            }
        }
        // A carrier-child policy observes the original living parent as
        // a special entity BEFORE ordinary allies. Reject dangling links
        // rather than changing the order of the learned identity scalars.
        for (&ship_id, input) in &source_policy_inputs {
            if let Some(parent_id) = input.parent_carrier_id {
                if ship_id == parent_id ||
                    live_ships.get(&parent_id) != live_ships.get(&ship_id)
                {
                    return Err(NativeSnapshotError::InvalidPolicySource(
                        ship_id,
                    ));
                }
            }
        }
        if !source_policy_bindings.is_empty() && source_episode.is_none() {
            return Err(NativeSnapshotError::InvalidEpisodeSource);
        }
        // A schema-16 export MUST include every source-controlled
        // participant: it must not silently degrade to guessed or manual
        // MA-POCA ownership when its authenticated group is absent.
        if raw.schema_version >= 16 &&
            !source_policy_bindings.is_empty() &&
            source_policy_group.is_none()
        {
            return Err(NativeSnapshotError::InvalidGroupSource);
        }
        if let Some(group) = &source_policy_group {
            let mut bound_ship_ids = HashSet::new();
            for member in &group.participants {
                if member.ship_id == 0 {
                    continue;
                }
                let Some(binding) = source_policy_bindings.get(&member.ship_id)
                else {
                    return Err(NativeSnapshotError::InvalidGroupSource);
                };
                if binding.team_id != member.team_id ||
                    binding.movement_disabled !=
                        group.movement_disabled_by_team[usize::from(member.team_id)] ||
                    live_ships.get(&member.ship_id) != Some(&member.side) ||
                    !bound_ship_ids.insert(member.ship_id)
                {
                    return Err(NativeSnapshotError::InvalidGroupSource);
                }
            }
            // Every exported policy-controlled ship must belong to its
            // actual participating Unity Agent; otherwise group rewards
            // cannot be matched to the physical action trajectories.
            if source_policy_bindings.keys().any(|id|
                !bound_ship_ids.contains(id)
            ) {
                return Err(NativeSnapshotError::InvalidGroupSource);
            }
        }
        let fleet = NativeFleetInventory::from_source(fleet_values)
            .map_err(NativeSnapshotError::Fleet)?;
        let mut initial_discovery = Vec::new();
        if raw.schema_version >= 41 || !raw.hivemind_discovery.is_empty() {
            if raw.hivemind_discovery.len() != 2 { return Err(NativeSnapshotError::InvalidHiveMindDiscovery); }
            let ship_ids = entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) => Some(ship.entity_id), _ => None,
            }).collect::<HashSet<_>>();
            let obstacle_ids = entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::BoxObstacle { entity_id, .. } |
                NativeAuthoredEntity::StaticGeometryObstacle { entity_id, .. } => Some(*entity_id),
                NativeAuthoredEntity::MiningAsteroid { obstacle, .. } => Some(obstacle.entity_id),
                NativeAuthoredEntity::FullCollisionAsteroid { entity_id, .. } => Some(*entity_id),
                _ => None,
            }).collect::<HashSet<_>>();
            let mining_ids = entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::MiningAsteroid { obstacle, .. } => Some(obstacle.entity_id), _ => None,
            }).collect::<HashSet<_>>();
            let map_object_ids = entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::MapObject { object, .. } => Some(object.entity_id), _ => None,
            }).collect::<HashSet<_>>();
            for (index, discovery) in raw.hivemind_discovery.into_iter().enumerate() {
                let side = index as i32 + 1;
                let unique_positive = |ids: &[i64]| ids.iter().all(|id| *id > 0) && ids.iter().copied().collect::<HashSet<_>>().len() == ids.len();
                if discovery.side != side || !unique_positive(&discovery.ship_ids) ||
                    !unique_positive(&discovery.obstacle_ids) || !unique_positive(&discovery.mining_asteroid_ids) ||
                    !unique_positive(&discovery.map_object_ids) ||
                    discovery.ship_ids.iter().any(|id| !ship_ids.contains(id) || source_ship_sides.get(id) == Some(&side)) ||
                    discovery.obstacle_ids.iter().any(|id| !obstacle_ids.contains(id)) ||
                    discovery.mining_asteroid_ids.iter().any(|id| !mining_ids.contains(id) || !discovery.obstacle_ids.contains(id)) ||
                    discovery.map_object_ids.iter().any(|id| !map_object_ids.contains(id)) {
                    return Err(NativeSnapshotError::InvalidHiveMindDiscovery);
                }
                initial_discovery.push(crate::scene_builder::NativeAuthoredDiscovery {
                    side, ship_ids: discovery.ship_ids, obstacle_ids: discovery.obstacle_ids,
                    mining_asteroid_ids: discovery.mining_asteroid_ids, map_object_ids: discovery.map_object_ids,
                });
            }
        }
        Ok(Self {
            native_mission,
            native_initial_full_asteroids: None,
            randomize_mining_asteroids: false,
            mining_asteroid_spawn_count_range: None,
            mining_asteroid_positions: None,
            randomize_static_obstacles: false,
            bee_side: raw.bee_side,
            human_side: raw.human_side,
            source_pool_item_count,
            source_level_options_id: raw.source_level_options_id,
            carrier_deck_configuration,
            source_frame_count: raw.source_frame_count,
            targeting_context,
            schema_version: raw.schema_version,
            level_name: raw.level_name,
            stage_name: raw.stage_name,
            activate_audio: raw.activate_audio.unwrap_or(true),
            music_location: raw.music_location,
            map_background: raw.map_background,
            bounds: Aabb { min, max },
            starting_positions,
            fixed_dt_seconds: raw.fixed_dt_seconds,
            time_scale,
            shots_harmless: raw.shots_harmless,
            lethal_map_borders: false,
            constrain_map_borders: false,
            activate_collision_asteroids: raw.activate_collision_asteroids,
            activate_mining: raw.activate_mining,
            activate_fog_of_war: raw.activate_fog_of_war,
            camera_zoom,
            camera_motion: raw.camera_motion,
            camera_edge_scrolling: raw.camera_edge_scrolling,
            activate_hivemind: raw.activate_hivemind,
            hivemind_initial_command_delay_seconds: raw.hivemind_initial_command_delay_seconds,
            has_obstacles: raw.has_obstacles,
            command_settings,
            entities,
            saved_squad_roster,
            initial_discovery,
            initial_projectiles,
            initial_projectile_roots,
            fleet_templates: Vec::new(),
            fleet_template_squads: Vec::new(),
            source_episode,
            campaign_policy_opponent_side: None,
            policy_game_timeout_seconds: None,
            source_policy_group,
            source_navigation,
            fleet,
            authored_ship_perceptions,
            active_policy_ship_ids,
            source_squads,
            source_policy_bindings,
            source_policy_inputs,
            source_vision,
            source_static_discovery_values, source_formation,
            campaign_casualty_refill_slots: HashMap::new(),
        })
    }
}


impl NativeSceneAssets {
    /// Launch a complete native, policy-only batched host from multiple
    /// independently exported Unity Levels. Gameplay, model inference,
    /// source-derived rewards and observations, presentation and
    /// notifications all use the same shared runtime. No alternate
    /// training-only physics world or placeholder policy is constructed.
    ///
    /// Every Level chooses its real model-slot mappings and squad allocator
    /// in NativeExportedPolicyLevelSetup. One common Stage fixed delta is
    /// mandatory for a synchronous batched Simulation. Check that before
    /// constructing any world so an invalid mixed-stage set cannot leave
    /// an accidentally partially started host.
    pub fn build_imported_policy_runtime<A, B, S>(
        &self,
        imported: impl IntoIterator<Item=(
            NativePhysicalScene, NativeExportedPolicyLevelSetup<A>,
        )>,
        model: B,
        connection: DurableHiveMindConnection,
        sink: S,
    ) -> Result<
        NativeHostRuntime<NativePolicyOnlyMetadata, A, B, S>,
        NativeRuntimeBuildError,
    >
    where
        A: FnMut(SquadLifetime, i64) -> Result<
            SquadLifetime, bees_gameplay::squads::SquadRosterError,
        >,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        let mut levels = Vec::new();
        for (scene, setup) in imported {
            if scene.stage_name != self.stage_name() {
                return Err(NativeRuntimeBuildError::MixedSourceStage {
                    expected: self.stage_name().to_owned(),
                    actual: scene.stage_name,
                });
            }
            let dt = scene.fixed_dt_seconds;
            levels.push((dt, scene.into_exported_policy_only_level(setup)
                .map_err(NativeRuntimeBuildError::Imported)?));
        }
        let default_step = levels.first().ok_or(NativeRuntimeBuildError::EmptyLevels)?.0;
        self.build_runtime_with_steps(default_step, levels, model, connection, sink)
    }
}
