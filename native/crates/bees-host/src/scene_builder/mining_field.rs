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
    prefab_number: u8,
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
    if prefabs.len() > 6 { return None; }
    prefabs.into_iter().enumerate().map(|(index, prefab)| {
        let outline = prefab.vertices.into_iter()
            .map(|[x, y]| Vec2::new(x, y)).collect::<Vec<_>>();
        if outline.len() < 3 || outline.iter().any(|point| !point.is_finite()) ||
            prefab.health <= 0 || prefab.layer >= 32 || !prefab.rotation_degrees.is_finite()
        {
            return None;
        }
        Some(MiningPrototype {
            prefab_number: (index + 1) as u8,
            layer: prefab.layer, health: prefab.health,
            rotation_degrees: prefab.rotation_degrees, outline: outline.into(),
        })
    }).collect()
}

/// Identify an imported source prefab by its exact authored local polygon.
/// Unknown or ambiguous mining geometry keeps its hull presentation.
pub(crate) fn source_prefab_for_polygon(health: i32, vertices: &[[f32; 2]]) -> Option<u8> {
    let palette = PALETTE.get_or_init(load_palette).as_ref()?;
    let mut matches = palette.iter().filter(|prefab|
        prefab.health == health && prefab.outline.len() == vertices.len() &&
        prefab.outline.iter().zip(vertices).all(|(point, &[x, y])|
            (point.x - x).abs() <= 0.0001 && (point.y - y).abs() <= 0.0001));
    let number = matches.next()?.prefab_number;
    matches.next().is_none().then_some(number)
}

pub(super) fn spawn(
    world: &mut CombatWorld, random: &mut RandomStream, bounds: Aabb, half: Vec2,
    count_range: Option<[u8; 2]>, authored_positions: Option<&[[f32; 2]]>,
) -> Result<i32, CombatWorldError> {
    let [minimum, maximum] = count_range.unwrap_or([1, 5]);
    if minimum > maximum || maximum > 64 {
        return Err(CombatWorldError::InvalidObstacle);
    }
    // Unity draws the count before entering its pooled spawn loop, including
    // for a fixed-count mission where Random.Next(1) still advances the RNG.
    let count = minimum + random.unity_next(u32::from(maximum - minimum) + 1) as u8;
    if authored_positions.is_some_and(|positions| positions.len() != usize::from(count)) {
        return Err(CombatWorldError::InvalidObstacle);
    }
    if count == 0 { return Ok(0); }
    let palette = PALETTE.get_or_init(load_palette).as_ref()
        .ok_or(CombatWorldError::InvalidObstacle)?;
    let inset = Vec2::new(half.x - 64.0, half.y - 64.0);
    let mut discovery: i32 = 0;
    for index in 0..count {
        let prototype = &palette[random.unity_next(palette.len() as u32) as usize];
        // Source mission methods sometimes reposition pooled asteroids after
        // Setup. Consume the same random placement draw before applying that
        // source-authored coordinate so prefab selection and later RNG draws
        // remain aligned with the Level setup sequence.
        let randomized_position = random_coordinate(random, bounds, inset);
        let position = authored_positions.map_or(randomized_position, |positions|
            Vec2::new(positions[index as usize][0], positions[index as usize][1]));
        if !position.is_finite() || position.x < bounds.min.x || position.x > bounds.max.x ||
            position.y < bounds.min.y || position.y > bounds.max.y
        {
            return Err(CombatWorldError::InvalidObstacle);
        }
        world.spawn_authored_mining_asteroid(
            Pose { position, rotation_degrees: prototype.rotation_degrees },
            prototype.layer, prototype.health, Arc::clone(&prototype.outline),
            Some(prototype.prefab_number),
        )?;
        discovery = discovery.checked_add(prototype.health).ok_or(CombatWorldError::InvalidObstacle)?;
    }
    Ok(discovery)
}
