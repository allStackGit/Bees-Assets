use bees_sim::box_obstacle_assets::BoxObstacleCatalog;
use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat_world::{CombatWorld, CombatWorldError};
use bees_sim::geometry::Vec2;
use bees_sim::physics::ShipShape;
use bees_sim::simulation::{DotNetRandom, RandomStream};

// Unity Utilities.RandomCoordinate samples independent signed coordinates
// and retries centers outside the map. The final attempt is kept on exhaustion.
pub(super) fn random_coordinate(random: &mut RandomStream, bounds: Aabb, extent: Vec2) -> Vec2 {
    // Unity's random terrain and mining asteroid setup both pass
    // Vector2.zero as RandomCoordinate's origin. The map bounds only decide
    // whether a sampled point is accepted; they do not recenter the sample.
    let origin = Vec2::ZERO;
    let mut position = origin;
    for _ in 0..35 {
        let mut component = |distance: f32| {
            let value = random.unity_float(distance);
            let sign = if random.unity_next(2) > 0 { 1.0 } else { -1.0 };
            value * sign
        };
        position = origin + Vec2::new(component(extent.x), component(extent.y));
        if position != origin && position.x > bounds.min.x && position.x < bounds.max.x &&
            position.y > bounds.min.y && position.y < bounds.max.y
        {
            break;
        }
    }
    position
}

pub(super) fn spawn(
    world: &mut CombatWorld, random: &mut RandomStream, bounds: Aabb, catalog: &BoxObstacleCatalog,
) -> Result<Vec<(i64, i32)>, CombatWorldError> {
    const PREFAB: &str = "_Obstacle Prefab";
    let asset = catalog.by_name(PREFAB).ok_or(CombatWorldError::InvalidObstacle)?;
    let ShipShape::Box { offset, half_extents } = &asset.shape else {
        return Err(CombatWorldError::InvalidObstacle);
    };
    let half_map = (bounds.max - bounds.min) * 0.5;
    let mut values = Vec::new();
    let mut index = 0;
    // The original for loop samples its stop condition again on every iteration.
    while index < 1 + random.unity_next(10) as u64 {
        let (width_range, height_range) = if random.unity_next(2) == 0 { (150, 50) } else { (50, 150) };
        let width = (20 + random.unity_next(width_range)) as f32;
        let height = (20 + random.unity_next(height_range)) as f32;
        let position = random_coordinate(random, bounds,
            Vec2::new(half_map.x - 150.0, half_map.y - 150.0 - height * 0.5));
        let x = offset.x * width;
        let y = offset.y * height;
        let w = half_extents.x * width;
        let h = half_extents.y * height;
        let id = world.spawn_next_authored_box_obstacle(catalog, PREFAB, Pose {
            position, rotation_degrees: asset.default_pose.rotation_degrees,
        }, [
            Vec2::new(x-w, y-h), Vec2::new(x+w, y-h),
            Vec2::new(x+w, y+h), Vec2::new(x-w, y+h),
        ])?;
        values.push((id, asset.authored_health.max(1)));
        index += 1;
    }
    Ok(values)
}

/// Unity Level.GenerateRlTrainingObstacles: place a bounded number of real
/// lethal static colliders in the four corner cells, leaving a full-width
/// cross clear for ship movement. The per-world stream keeps native episode
/// Level creation deterministic and independent across worlds.
pub(super) fn spawn_rl_training(
    world: &mut CombatWorld, random: &mut DotNetRandom, bounds: Aabb,
    minimum_corridor_half_width: f32, catalog: &BoxObstacleCatalog,
) -> Result<Vec<(i64, i32)>, CombatWorldError> {
    const PREFAB: &str = "_Obstacle Prefab";
    const MIN_SIZE: f32 = 4.0;
    const BOUNDARY_MARGIN: f32 = 1.0;
    const MAX_AREA_FRACTION: f32 = 0.25;
    const MAX_COUNT: usize = 4;

    let asset = catalog.by_name(PREFAB).ok_or(CombatWorldError::InvalidObstacle)?;
    let ShipShape::Box { offset, half_extents } = &asset.shape else {
        return Err(CombatWorldError::InvalidObstacle);
    };
    let width = (bounds.max.x - bounds.min.x).max(0.0);
    let height = (bounds.max.y - bounds.min.y).max(0.0);
    if !minimum_corridor_half_width.is_finite() || minimum_corridor_half_width < 0.0 {
        return Err(CombatWorldError::InvalidObstacle);
    }
    if width == 0.0 || height == 0.0 { return Ok(Vec::new()); }

    let maximum_area = width * height * MAX_AREA_FRACTION;
    let center_x = (bounds.min.x + bounds.max.x) * 0.5;
    let center_y = (bounds.min.y + bounds.max.y) * 0.5;
    let corridor = (width.min(height) * 0.25).max(minimum_corridor_half_width);
    let cells = [
        (bounds.min.x + BOUNDARY_MARGIN, bounds.min.y + BOUNDARY_MARGIN,
            center_x - corridor, center_y - corridor),
        (center_x + corridor, bounds.min.y + BOUNDARY_MARGIN,
            bounds.max.x - BOUNDARY_MARGIN, center_y - corridor),
        (bounds.min.x + BOUNDARY_MARGIN, center_y + corridor,
            center_x - corridor, bounds.max.y - BOUNDARY_MARGIN),
        (center_x + corridor, center_y + corridor,
            bounds.max.x - BOUNDARY_MARGIN, bounds.max.y - BOUNDARY_MARGIN),
    ];
    let mut order = [0usize, 1, 2, 3];
    for index in (1..order.len()).rev() {
        order.swap(index, random.next((index + 1) as u32) as usize);
    }
    let desired = 1 + random.next(MAX_COUNT as u32) as usize;
    let mut used_area = 0.0f32;
    let mut values = Vec::with_capacity(desired);
    let mut random_unit = || random.next_double() as f32;

    for index in order {
        if values.len() >= desired { break; }
        let (min_x, min_y, max_x, max_y) = cells[index];
        let cell_width = (max_x - min_x).max(0.0);
        let cell_height = (max_y - min_y).max(0.0);
        if cell_width < MIN_SIZE || cell_height < MIN_SIZE { continue; }
        let maximum_width = cell_width.min(cell_width * 0.8).max(MIN_SIZE);
        let maximum_height = cell_height.min(cell_height * 0.8).max(MIN_SIZE);
        let mut obstacle_width = MIN_SIZE + (maximum_width - MIN_SIZE) * random_unit();
        let mut obstacle_height = MIN_SIZE + (maximum_height - MIN_SIZE) * random_unit();
        let remaining_area = maximum_area - used_area;
        if remaining_area < MIN_SIZE * MIN_SIZE { break; }
        let area = obstacle_width * obstacle_height;
        if area > remaining_area {
            let scale = (remaining_area / area).sqrt();
            obstacle_width *= scale;
            obstacle_height *= scale;
            if obstacle_width < MIN_SIZE || obstacle_height < MIN_SIZE { continue; }
        }
        let x = min_x + (max_x - min_x - obstacle_width) * random_unit();
        let y = min_y + (max_y - min_y - obstacle_height) * random_unit();
        let center = Vec2::new(x + obstacle_width * 0.5, y + obstacle_height * 0.5);
        let local_center = Vec2::new(offset.x * obstacle_width, offset.y * obstacle_height);
        let half = Vec2::new(half_extents.x * obstacle_width, half_extents.y * obstacle_height);
        let id = world.spawn_next_authored_box_obstacle(catalog, PREFAB, Pose {
            position: center,
            rotation_degrees: asset.default_pose.rotation_degrees,
        }, [
            local_center + Vec2::new(-half.x, -half.y),
            local_center + Vec2::new(half.x, -half.y),
            local_center + Vec2::new(half.x, half.y),
            local_center + Vec2::new(-half.x, half.y),
        ])?;
        world.configure_lethal_static_obstacle(id)?;
        values.push((id, asset.authored_health.max(1)));
        used_area += obstacle_width * obstacle_height;
    }
    Ok(values)
}
