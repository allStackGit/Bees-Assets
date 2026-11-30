use std::sync::{Arc, OnceLock};

use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat_world::{CombatWorld, CombatWorldError};
use bees_sim::geometry::Vec2;
use bees_sim::simulation::RandomStream;
use serde::Deserialize;

const PREFABS: &str = include_str!("../../../../assets/unity-freeplay-mining.json");

#[derive(Deserialize)]
struct MiningPrefab {
    layer: u8,
    health: i32,
    rotation_degrees: f32,
    vertices: Vec<[f32; 2]>,
}

struct MiningPrototype {
    layer: u8,
    health: i32,
    rotation_degrees: f32,
    outline: Arc<[Vec2]>,
}

static PALETTE: OnceLock<Option<Vec<MiningPrototype>>> = OnceLock::new();

fn load_palette() -> Option<Vec<MiningPrototype>> {
    let prefabs: Vec<MiningPrefab> = serde_json::from_str(PREFABS).ok()?;
    if prefabs.is_empty() {
        return None;
    }
    prefabs.into_iter().map(|prefab| {
        let outline = prefab.vertices.into_iter()
            .map(|[x, y]| Vec2::new(x, y)).collect::<Vec<_>>();
        if outline.len() < 3 || outline.iter().any(|point| !point.is_finite()) ||
            prefab.health <= 0 || prefab.layer >= 32 || !prefab.rotation_degrees.is_finite()
        {
            return None;
        }
        Some(MiningPrototype {
            layer: prefab.layer, health: prefab.health,
            rotation_degrees: prefab.rotation_degrees, outline: outline.into(),
        })
    }).collect()
}

pub(super) fn spawn(
    world: &mut CombatWorld, random: &mut RandomStream, bounds: Aabb,
) -> Result<(), CombatWorldError> {
    let palette = PALETTE.get_or_init(load_palette).as_ref()
        .ok_or(CombatWorldError::InvalidObstacle)?;
    let half = (bounds.max - bounds.min) * 0.5;
    let center = bounds.min + half;
    let inset = Vec2::new(half.x.floor() - 64.0, half.y.floor() - 64.0);
    let count = 1 + random.next_below(5);
    for _ in 0..count {
        let prototype = &palette[random.next_below(palette.len() as u64) as usize];
        let mut position = center;
        // Unity retries local coordinates up to 35 times; only centers,
        // without collider padding or overlap avoidance, are sampled.
        for _ in 0..35 {
            let mut component = |distance: f32| {
                let fraction = (random.next_u64() >> 40) as f32 / 16_777_216.0;
                let sign = if random.next_below(2) == 0 { -1.0 } else { 1.0 };
                fraction * distance * sign
            };
            position = center + Vec2::new(component(inset.x), component(inset.y));
            if position != center && position.x > bounds.min.x && position.x < bounds.max.x &&
                position.y > bounds.min.y && position.y < bounds.max.y
            {
                break;
            }
        }
        world.spawn_mining_asteroid(
            Pose { position, rotation_degrees: prototype.rotation_degrees },
            prototype.layer, prototype.health, Arc::clone(&prototype.outline),
        )?;
    }
    Ok(())
}
