//! Source Titania II player-fleet staging before the native Level is built.
//! This is one-time authored mission setup, never a second movement engine.

use std::collections::{HashMap, HashSet};

use bees_gameplay::player_inputs::NativeLevelPlayerContext;
use bees_gameplay::campaign_dialogue::TITANIA_II_CENTER;
use bees_sim::geometry::Vec2;
use bees_sim::physics::ObstacleBody;
use bees_sim::obstacle::ObstacleKind;
use bees_sim::box_obstacle_assets::BoxObstacleCatalog;
use bees_sim::asteroid_assets::CollisionAsteroidCatalog;
use bees_sim::polygon_obstacle_assets::PolygonObstacleCatalog;
use bees_sim::ship_assets::HUMAN_TARGET_TYPE;
use bees_sim::squad_movement::authored_placement_offset;

use crate::policy_only_metadata::NativePolicyOnlyMetadata;
use crate::scene_builder::{NativeAuthoredEntity, NativeAuthoredLevel, NativeAuthoredShip};

struct Placement {
    index: usize,
    position: Vec2,
    size: Vec2,
    ship_type: u8,
    source_offset: Vec2,
}

fn geometry(slots: &[Placement]) -> (Vec2, f32, f32) {
    let mut left = f32::INFINITY;
    let mut right = f32::NEG_INFINITY;
    let mut bottom = f32::INFINITY;
    let mut top = f32::NEG_INFINITY;
    for slot in slots {
        left = left.min(slot.position.x - slot.size.x * 0.5);
        right = right.max(slot.position.x + slot.size.x * 0.5);
        bottom = bottom.min(slot.position.y - slot.size.y * 0.5);
        top = top.max(slot.position.y + slot.size.y * 0.5);
    }
    (Vec2::new((left + right) * 0.5, (bottom + top) * 0.5),
     right - left, top - bottom)
}

fn place_at_center(radius: f32, occupied: &[(Vec2, f32)],
                   obstacles: &[ObstacleBody], min: Vec2, max: Vec2) -> Option<Vec2> {
    let clear = |candidate: Vec2| {
        let separation = radius + 22.0;
        candidate.x - radius >= min.x && candidate.x + radius <= max.x &&
        candidate.y - radius >= min.y && candidate.y + radius <= max.y &&
        (candidate - TITANIA_II_CENTER).length_squared() >= separation * separation &&
        !occupied.iter().any(|&(center, previous_radius)|
            (candidate - center).length_squared() <
                (radius + previous_radius) * (radius + previous_radius)) &&
        !obstacles.iter().any(|body|
            body.navigation_closest_point(candidate).is_some_and(|point|
                (candidate - point).length_squared() < radius * radius))
    };
    // Titania2Beenoculars.FindTitania2HumanSquadPlacement: first search
    // the original 24-unit rings in x-major/y-minor source order.
    for ring in 1i32..=12 {
        for x in -ring..=ring {
            for y in -ring..=ring {
                if x.abs().max(y.abs()) != ring { continue; }
                let candidate = TITANIA_II_CENTER +
                    Vec2::new(x as f32 * 24.0, y as f32 * 24.0);
                if clear(candidate) { return Some(candidate); }
            }
        }
    }
    // The original Stage then tries the lower central deployment lane,
    // followed by progressively larger 8-unit rings around that lane.
    // Crowded but playable Titania scenes must not fail construction merely
    // because the first ring search was occupied.
    let lower = TITANIA_II_CENTER + Vec2::new(0.0, -(22.0 + radius));
    if clear(lower) { return Some(lower); }
    for ring in 1i32..=32 {
        for x in -ring..=ring {
            for y in -ring..=ring {
                if x.abs().max(y.abs()) != ring { continue; }
                let candidate = lower + Vec2::new(x as f32 * 8.0, y as f32 * 8.0);
                if clear(candidate) { return Some(candidate); }
            }
        }
    }
    // A scene that has no physically clear destination remains unchanged.
    None
}

/// Resolve immutable authored obstacle bodies using the same source prefabs
/// and exact navigation hulls that the ordinary CombatWorld installs.
/// Called only during one-time campaign or reinforcement authoring.
pub(crate) fn authored_obstacle_bodies(
    entities: &[NativeAuthoredEntity],
) -> Result<Vec<ObstacleBody>, &'static str> {
    let boxes = BoxObstacleCatalog::embedded().map_err(|_| "Native level needs valid source box assets")?;
    let polygons = PolygonObstacleCatalog::embedded().map_err(|_| "Native level needs valid source polygon assets")?;
    let mut obstacles = Vec::new();
    let asteroids = CollisionAsteroidCatalog::embedded().map_err(|_| "Native level needs valid source asteroid assets")?;
    for entity in entities {
            let body = match entity {
                NativeAuthoredEntity::BoxObstacle {
                    entity_id, prefab_name, obstacle_kind, collision_layer,
                    pose, live_corners, ..
                } => {
                    if *obstacle_kind != ObstacleKind::StaticObstacle { continue; }
                    let body = if let Some(corners) = live_corners {
                        let shape = bees_sim::box_obstacle_assets::live_box_shape(*corners)
                            .map_err(|_| "Native level box obstacle has invalid geometry")?;
                        let pose = pose.ok_or("Native level live box has no pose")?;
                        ObstacleBody::new(*entity_id, pose, *collision_layer,
                            shape, Vec2::ZERO, 0.0)
                            .map_err(|_| "Native level box obstacle has invalid geometry")?
                    } else {
                        let asset = boxes.by_name(prefab_name)
                            .ok_or("Native level obstacle lacks its source prefab")?;
                        asset.prepare_spawn(*entity_id, *pose)
                            .map_err(|_| "Native level box obstacle has invalid geometry")?.1
                    };
                    body
                }
                NativeAuthoredEntity::StaticGeometryObstacle {
                    entity_id, obstacle_kind, collision_layer, pose, live_paths, live_circle, ..
                } => {
                    if *obstacle_kind != ObstacleKind::StaticObstacle { continue; }
                    let body = if let Some((offset, radius)) = live_circle {
                        let pose = pose.ok_or("Native level live circle has no pose")?;
                        ObstacleBody::new(*entity_id, pose, *collision_layer,
                            bees_sim::collision::ShipShape::Circle { offset: *offset, radius: *radius },
                            Vec2::ZERO, 0.0)
                            .map_err(|_| "Native level circle obstacle has invalid geometry")?
                    } else if let Some(paths) = live_paths {
                        let shape = bees_sim::polygon_obstacle_assets::live_polygon_shape(paths.clone())
                            .map_err(|_| "Native level polygon obstacle has invalid geometry")?;
                        let pose = pose.ok_or("Native level live polygon has no pose")?;
                        ObstacleBody::new(*entity_id, pose, *collision_layer,
                            shape, Vec2::ZERO, 0.0)
                            .map_err(|_| "Native level polygon obstacle has invalid geometry")?
                    } else {
                        polygons.prepare_spawn(*entity_id, *pose)
                            .map_err(|_| "Native level polygon obstacle has invalid geometry")?.1
                    };
                    body
                }
                NativeAuthoredEntity::MapObject { body, .. } |
                NativeAuthoredEntity::MiningAsteroid { body, .. } => body.clone(),
                NativeAuthoredEntity::FullCollisionAsteroid {
                    entity_id, profile, pose, velocity,
                    angular_velocity_degrees, effective_max_health, ..
                } => {
                    let (_, body) = asteroids
                        .prepare_spawn(profile.prefab_number, *entity_id,
                            *pose, *velocity, *angular_velocity_degrees,
                            Some(*effective_max_health))
                        .map_err(|_| "Native level asteroid has invalid source geometry")?;
                    body
                },
                NativeAuthoredEntity::Ship(_) |
                NativeAuthoredEntity::AsteroidPiece(_) => continue,
            };
            if body.active { obstacles.push(body); }
    }

    Ok(obstacles)
}

/// Unity Titania I keeps authored targets when they point to distinct live
/// Obstacle components. If a prefab repeats a target or omits one, source
/// setup assigns the nearest unused obstacle in registration order.
pub(crate) fn repair_titania1_fire_tank_links(
    entities: &mut [NativeAuthoredEntity],
) -> Result<(), &'static str> {
    let boxes = BoxObstacleCatalog::embedded().map_err(|_| "Invalid source box assets")?;
    let targets: HashSet<_> = entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::BoxObstacle { entity_id, obstacle_kind, .. } =>
            matches!(*obstacle_kind,
                ObstacleKind::StaticObstacle | ObstacleKind::MapBorder)
                .then_some(*entity_id),
        NativeAuthoredEntity::StaticGeometryObstacle { entity_id, obstacle_kind, .. }
            if matches!(*obstacle_kind, ObstacleKind::StaticObstacle | ObstacleKind::MapBorder) =>
                Some(*entity_id),
        NativeAuthoredEntity::FullCollisionAsteroid { entity_id, .. } => Some(*entity_id),
        NativeAuthoredEntity::MiningAsteroid { obstacle, .. } => Some(obstacle.entity_id),
        NativeAuthoredEntity::AsteroidPiece(piece) => Some(piece.entity_id),
        _ => None,
    }).collect();
    let tanks: Vec<_> = entities.iter().enumerate().filter_map(|(index, entity)| {
        let NativeAuthoredEntity::MapObject { object, body } = entity else { return None; };
        object.fire_tank.map(|config| (index, body.pose.position, config.target_obstacle_id))
    }).collect();
    if tanks.is_empty() || targets.len() < tanks.len() {
        return Err("Titania I needs a distinct source obstacle for every Fire Tank");
    }

    let mut assigned = HashSet::with_capacity(tanks.len());
    if tanks.iter().all(|&(_, _, target)|
        target.is_some_and(|target| targets.contains(&target) && assigned.insert(target)))
    {
        return Ok(());
    }

    let mut candidates = authored_obstacle_bodies(entities)?.into_iter()
        .filter(|body| targets.contains(&body.id))
        .map(|body| (body.id, body.pose.position)).collect::<Vec<_>>();
    // Navigation placement intentionally omits MapBorder. Fire Tank target
    // repair follows the source Obstacle component list, which can include
    // border boxes, so materialize those only for this authoring pass.
    for entity in entities.iter() {
        let NativeAuthoredEntity::BoxObstacle {
            entity_id, prefab_name, obstacle_kind, collision_layer,
            pose, live_corners, ..
        } = entity else { continue; };
        if *obstacle_kind != ObstacleKind::MapBorder { continue; }
        let body = if let Some(corners) = live_corners {
            let shape = bees_sim::box_obstacle_assets::live_box_shape(*corners)
                .map_err(|_| "Native level border obstacle has invalid geometry")?;
            let pose = pose.ok_or("Native level live border has no pose")?;
            ObstacleBody::new(*entity_id, pose, *collision_layer,
                shape, Vec2::ZERO, 0.0)
                .map_err(|_| "Native level border obstacle has invalid geometry")?
        } else {
            let asset = boxes.by_name(prefab_name)
                .ok_or("Native level border lacks its source prefab")?;
            asset.prepare_spawn(*entity_id, *pose)
                .map_err(|_| "Native level border obstacle has invalid geometry")?.1
        };
        if body.active { candidates.push((body.id, body.pose.position)); }
    }
    for entity in entities.iter() {
        let NativeAuthoredEntity::StaticGeometryObstacle {
            entity_id, obstacle_kind, collision_layer, pose, live_paths, live_circle, ..
        } = entity else { continue; };
        if *obstacle_kind != ObstacleKind::MapBorder { continue; }
        let pose = pose.ok_or("Native level map border polygon has no pose")?;
        let shape = if let Some((offset, radius)) = live_circle {
            bees_sim::collision::ShipShape::Circle { offset: *offset, radius: *radius }
        } else {
            let paths = live_paths.as_ref()
                .ok_or("Native level map border lacks live polygon geometry")?;
            bees_sim::polygon_obstacle_assets::live_polygon_shape(paths.clone())
                .map_err(|_| "Native level border polygon has invalid geometry")?
        };
        let body = ObstacleBody::new(*entity_id, pose, *collision_layer,
            shape, Vec2::ZERO, 0.0)
            .map_err(|_| "Native level border polygon has invalid geometry")?;
        if body.active { candidates.push((body.id, body.pose.position)); }
    }
    for entity in entities.iter() {
        if let NativeAuthoredEntity::AsteroidPiece(piece) = entity {
            if piece.active { candidates.push((piece.entity_id, piece.pose.position)); }
        }
    }
    assigned.clear();
    let mut repaired = Vec::with_capacity(tanks.len());
    for (index, position, _) in tanks {
        let obstacle = candidates.iter().filter(|(id, _)| !assigned.contains(id))
            .min_by(|(_, left), (_, right)|
                (*left - position).length_squared().total_cmp(
                    &(*right - position).length_squared()))
            .ok_or("Titania I has too few active source obstacles")?;
        assigned.insert(obstacle.0);
        repaired.push((index, obstacle.0));
    }
    for (index, obstacle_id) in repaired {
        let NativeAuthoredEntity::MapObject { object, .. } = &mut entities[index] else {
            unreachable!("selected Fire Tank");
        };
        object.fire_tank.as_mut().expect("selected Fire Tank").target_obstacle_id = Some(obstacle_id);
    }
    Ok(())
}

impl<A> NativeAuthoredLevel<NativePolicyOnlyMetadata, A> {
    /// Unity StageTitania2HumanFleetAtCenter runs BEFORE the briefing and
    /// before its four initial enemy arrivals. Reposition real player squads
    /// only when the source snapshot has not already staged them (the source
    /// StartingPositions entry is the authoritative signal).
    ///
    /// Search original source ring positions against the same physical
    /// static colliders used by the native Level and its pathfinder.
    pub(crate) fn stage_titania2_player_fleet(
        &mut self, player_side: i32,
    ) -> Result<(), &'static str> {
        if !(1..=2).contains(&player_side) {
            return Err("Titania II needs source player side 1 or 2");
        }
        let index = (player_side - 1) as usize;
        let start_positions = self.metadata.hivemind_starting_positions
            .ok_or("Titania II needs source Stage starting positions")?;
        if start_positions[index].unity_equal(TITANIA_II_CENTER) {
            // Already positioned in a captured live Unity campaign scene.
            return Ok(());
        }
        // Materialize only the immutable source obstacle hulls for the
        // one-time staging decision. This neither builds a second CombatWorld
        // nor creates a campaign-specific movement or collision engine.
        let has_obstacles = self.metadata.player_formation_options().has_obstacles;
        let obstacles = if has_obstacles {
            // Unity's placement query uses ConfigData.ObstaclesLayerMask
            // (layer 19), not all active colliders. Do not let a decorative
            // MapBorder or a separate trigger reject a valid fleet position.
            authored_obstacle_bodies(&self.entities)?.into_iter()
                .filter(|body| body.layer == 19).collect()
        } else { Vec::new() };

        let mut index_by_id = HashMap::new();
        for (index, entity) in self.entities.iter().enumerate() {
            if let NativeAuthoredEntity::Ship(ship) = entity {
                if index_by_id.insert(ship.entity_id, index).is_some() {
                    return Err("Titania II contains duplicate source ship identities");
                }
            }
        }
        // Already-deployed opposing hulls are genuine initial-World bodies.
        // Keep player staging clear of them as well as obstacles and other
        // newly staged player squads; deferred waves have been removed by
        // the normal scene constructor before this method is invoked.
        let mut occupied: Vec<(Vec2, f32)> = Vec::new();
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            if ship.side == player_side || ship.vitals.is_dead() { continue; }
            let size = self.metadata.ship_catalog.sprite_size(ship.ship_type)
                .ok_or("Titania II opposing ship lacks source sprite dimensions")?;
            if !size.is_finite() || size.x <= 0.0 || size.y <= 0.0 ||
                !ship.motion.position.is_finite() {
                return Err("Titania II opposing ship has invalid physical geometry");
            }
            occupied.push((ship.motion.position, size.x.max(size.y) * 0.5 + 8.0));
        }
        // Resolve the complete fleet before modifying the physical scene.
        // A malformed later squad must not leave earlier squads relocated.
        let mut placements = Vec::new();
        let mut staged_ship_ids = HashSet::new();
        let mut slots = Vec::new();
        let bounds = self.broadphase_bounds;
        // Level.State.GetSquadsBySide preserves this authored squad order.
        for squad in &self.squads {
            if squad.side != player_side || squad.members.is_empty() { continue; }
            slots.clear();
            for &id in &squad.members {
                if !staged_ship_ids.insert(id) {
                    return Err("Titania II player ship belongs to multiple staged squads");
                }
                let &index = index_by_id.get(&id)
                    .ok_or("Titania II player squad references an absent ship")?;
                let NativeAuthoredEntity::Ship(NativeAuthoredShip {
                    ship_type, motion, ..
                }) = &self.entities[index] else {
                    return Err("Titania II player squad references a non-ship entity");
                };
                let size = self.metadata.ship_catalog.sprite_size(*ship_type)
                    .ok_or("Titania II player ship has no authored sprite dimensions")?;
                let offset = self.metadata.stored_formation_offset(id)
                    .ok_or("Titania II player ship has no source formation offset")?;
                if !offset.is_finite() {
                    return Err("Titania II player formation offset is nonfinite");
                }
                slots.push(Placement {
                    index, position: motion.position, size,
                    ship_type: *ship_type, source_offset: offset,
                });
            }
            // Unity creates the protected HumanTarget only AFTER staging
            // the player's pre-existing fleet. The imported native target
            // must remain anchored at the defended center, not be relocated.
            if slots.iter().any(|slot| slot.ship_type == HUMAN_TARGET_TYPE) {
                continue;
            }
            // Placement extents must describe the ACTUAL staged formation,
            // not the original ships' unrelated map positions. A squad
            // imported in a widely scattered state may compact here, while
            // the source adjusted formation of a compact squad may expand.
            let member_count = slots.len();
            for slot in &mut slots {
                slot.position = authored_placement_offset(
                    slot.ship_type, member_count, slot.source_offset,
                );
                if !slot.position.is_finite() {
                    return Err("Titania II fleet placement is nonfinite");
                }
            }
            let (formation_center, width, height) = geometry(&slots);
            let radius = width.max(height) * 0.5 + 8.0;
            if !radius.is_finite() || !formation_center.is_finite() {
                return Err("Titania II fleet size is nonfinite");
            }
            let chosen = place_at_center(radius, &occupied, &obstacles,
                bounds.min, bounds.max)
                .ok_or("Titania II cannot place player fleet inside the physical map")?;
            for slot in &mut slots {
                slot.position = chosen + slot.position - formation_center;
                if !slot.position.is_finite() {
                    return Err("Titania II fleet placement is nonfinite");
                }
            }
            let (actual_center, actual_width, actual_height) = geometry(&slots);
            occupied.push((actual_center, actual_width.max(actual_height) * 0.5 + 8.0));
            placements.extend(slots.iter().map(|slot| (slot.index, slot.position)));
        }
        for (index, position) in placements {
            let NativeAuthoredEntity::Ship(ship) = &mut self.entities[index] else {
                unreachable!("validated physical ship index");
            };
            ship.motion.position = position;
        }
        self.metadata.hivemind_starting_positions.as_mut()
            .expect("source starting positions validated")[index] = TITANIA_II_CENTER;
        Ok(())
    }
}
