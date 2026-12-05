use std::sync::{Arc, OnceLock};

use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat_world::{CombatWorld, CombatWorldError};
use bees_sim::geometry::Vec2;
use bees_sim::simulation::RandomStream;
use serde::Deserialize;

use super::freeplay_terrain::random_coordinate;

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
    world: &mut CombatWorld, random: &mut RandomStream, bounds: Aabb, half: Vec2,
) -> Result<i32, CombatWorldError> {
    let palette = PALETTE.get_or_init(load_palette).as_ref()
        .ok_or(CombatWorldError::InvalidObstacle)?;
    let inset = Vec2::new(half.x - 64.0, half.y - 64.0);
    let count = 1 + random.unity_next(5);
    let mut discovery: i32 = 0;
    for _ in 0..count {
        let prototype = &palette[random.unity_next(palette.len() as u32) as usize];
        let position = random_coordinate(random, bounds, inset);
        world.spawn_mining_asteroid(
            Pose { position, rotation_degrees: prototype.rotation_degrees },
            prototype.layer, prototype.health, Arc::clone(&prototype.outline),
        )?;
        discovery = discovery.checked_add(prototype.health).ok_or(CombatWorldError::InvalidObstacle)?;
    }
    Ok(discovery)
}
