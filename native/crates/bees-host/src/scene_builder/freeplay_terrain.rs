use bees_sim::box_obstacle_assets::BoxObstacleCatalog;
use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat_world::{CombatWorld, CombatWorldError};
use bees_sim::geometry::Vec2;
use bees_sim::physics::ShipShape;
use bees_sim::simulation::RandomStream;

// Unity Utilities.RandomCoordinate samples independent signed coordinates
// and retries centers outside the map. The final attempt is kept on exhaustion.
pub(super) fn random_coordinate(random: &mut RandomStream, bounds: Aabb, extent: Vec2) -> Vec2 {
    let center = bounds.min + (bounds.max - bounds.min) * 0.5;
    let mut position = center;
    for _ in 0..35 {
        let mut component = |distance: f32| {
            let fraction = (random.next_u64() >> 40) as f32 / 16_777_216.0;
            let sign = if random.next_below(2) == 0 { -1.0 } else { 1.0 };
            fraction * distance * sign
        };
        position = center + Vec2::new(component(extent.x), component(extent.y));
        if position != center && position.x > bounds.min.x && position.x < bounds.max.x &&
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
    while index < 1 + random.next_below(10) {
        let (width_range, height_range) = if random.next_below(2) == 0 { (150, 50) } else { (50, 150) };
        let width = (20 + random.next_below(width_range)) as f32;
        let height = (20 + random.next_below(height_range)) as f32;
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
