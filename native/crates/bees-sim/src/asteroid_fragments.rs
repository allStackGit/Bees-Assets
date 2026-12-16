//! Source-grounded collision-asteroid fragment palettes and movement.
//!
//! The scene selects shard and debris prefabs by serialized GUID. The
//! importer resolves those GUIDs into the immutable IDs below. This module
//! is shared by the rendered game and headless simulation, never a visual-only
//! or training-only substitute for the actual collision-asteroid shards.
use serde::Deserialize;

use crate::collision::{Aabb, Pose};
use crate::geometry::Vec2;
use crate::simulation::RandomStream;
use crate::timer::ScaledTimer;

const ASSET_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"), "/../../assets/asteroid-fragments.json"
));

#[derive(Clone, Debug)]
pub struct AsteroidFragmentPalette {
    shards: Vec<u8>,
    pieces: Vec<u8>,
    piece_half_extents: Vec<Vec2>,
}

#[derive(Debug)]
pub enum FragmentError {
    Malformed(String),
    InvalidSchema(u32),
    InvalidPalette,
}

#[derive(Deserialize)]
struct RawPalette {
    schema_version: u32,
    #[serde(default)]
    shard_prefab_numbers: Option<Vec<u8>>,
    #[serde(default)]
    piece_prefab_numbers: Option<Vec<u8>>,
    #[serde(default)]
    piece_half_extents: Option<Vec<[f32; 2]>>,
}

impl AsteroidFragmentPalette {
    pub fn embedded() -> Result<Self, FragmentError> {
        Self::parse(ASSET_JSON)
    }

    pub fn parse(text: &str) -> Result<Self, FragmentError> {
        let raw: RawPalette = serde_json::from_str(text)
            .map_err(|error| FragmentError::Malformed(error.to_string()))?;
        Self::from_raw(raw)
    }

    /// Read a Stage asset document that may also carry its exact ordered
    /// breakaway shard and debris-piece prefabs. Older Stage exports omit
    /// both fields and return `None`; a half-present or invalid palette is
    /// rejected rather than silently replaced by another Stage's palette.
    pub fn from_stage_json(text: &str) -> Result<Option<Self>, FragmentError> {
        let raw: RawPalette = serde_json::from_str(text)
            .map_err(|error| FragmentError::Malformed(error.to_string()))?;
        match (&raw.shard_prefab_numbers, &raw.piece_prefab_numbers) {
            (None, None) => Ok(None),
            (Some(_), Some(_)) => Self::from_raw(raw).map(Some),
            _ => Err(FragmentError::InvalidPalette),
        }
    }

    fn from_raw(raw: RawPalette) -> Result<Self, FragmentError> {
        if raw.schema_version != 1 {
            return Err(FragmentError::InvalidSchema(raw.schema_version));
        }
        let shards = raw.shard_prefab_numbers.ok_or(FragmentError::InvalidPalette)?;
        let pieces = raw.piece_prefab_numbers.ok_or(FragmentError::InvalidPalette)?;
        let extents = raw.piece_half_extents.or_else(|| {
            serde_json::from_str::<RawPalette>(ASSET_JSON).ok()?.piece_half_extents
        }).ok_or(FragmentError::InvalidPalette)?;
        // Unity chooses a prefab by drawing an index from the serialized
        // list. Repeated entries are valid and intentionally weight the
        // authored distribution, so validate identities without deduping.
        let valid_list = |numbers: &[u8], max: u8| {
            !numbers.is_empty() &&
                numbers.iter().all(|&number| number > 0 && number <= max)
        };
        if !valid_list(&shards, 28) || !valid_list(&pieces, 18) ||
            extents.len() != 18 || extents.iter().any(|extent|
                !extent[0].is_finite() || !extent[1].is_finite() ||
                extent[0] <= 0.0 || extent[1] <= 0.0) {
            return Err(FragmentError::InvalidPalette);
        }
        Ok(Self {
            shards,
            pieces,
            piece_half_extents: extents.into_iter()
                .map(|extent| Vec2::new(extent[0], extent[1])).collect(),
        })
    }

    pub fn shard_prefabs(&self) -> &[u8] { &self.shards }
    pub fn piece_prefabs(&self) -> &[u8] { &self.pieces }
    pub fn piece_half_extents(&self, prefab_number: u8) -> Option<Vec2> {
        prefab_number.checked_sub(1)
            .and_then(|index| self.piece_half_extents.get(index as usize).copied())
    }

    pub fn choose_shard(&self, rng: &mut RandomStream) -> u8 {
        self.shards[rng.unity_next(self.shards.len() as u32) as usize]
    }

    pub fn choose_piece(&self, rng: &mut RandomStream) -> u8 {
        self.pieces[rng.unity_next(self.pieces.len() as u32) as usize]
    }
}

/// Parameters supplied by the owning Level and Stage. Unity uses
/// Stage.AsteroidMaxSpeed, Level.HalfMapWidth/Height and strict map bounds
/// when assigning an asteroid's movement. Keep these explicit rather than
/// using the broader spatial-grid bounds as a substitute.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FragmentSpawnSettings {
    pub map_bounds: Aabb,
    pub half_map_extents: Vec2,
    pub asteroid_max_speed_exclusive: u32,
    /// Unity computes ceil(OriginalHealth * CurrentHealthRatio), clamped
    /// to at least one, independently for each newly set up shard.
    pub training_health_ratio: Option<f32>,
}

impl FragmentSpawnSettings {
    pub fn valid(self) -> bool {
        self.map_bounds.min.is_finite() &&
        self.map_bounds.max.is_finite() &&
        self.map_bounds.min.x < self.map_bounds.max.x &&
        self.map_bounds.min.y < self.map_bounds.max.y &&
        self.half_map_extents.is_finite() &&
        self.half_map_extents.x > 0.0 &&
        self.half_map_extents.y > 0.0 &&
        self.asteroid_max_speed_exclusive <= (i32::MAX as u32 - 2) &&
        self.training_health_ratio.is_none_or(|ratio|
            ratio.is_finite() && ratio >= 0.0)
    }
}

/// Unity creates a pooled object only once; its randomly selected prefab
/// and Speed are retained when the same pooled object is reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FragmentPrototype {
    pub prefab_number: u8,
    pub speed: i32,
}

pub fn new_shard_prototype(
    palette: &AsteroidFragmentPalette,
    settings: FragmentSpawnSettings,
    rng: &mut RandomStream,
) -> FragmentPrototype {
    let prefab_number = palette.choose_shard(rng);
    let speed = 2 + if settings.asteroid_max_speed_exclusive == 0 {
        0
    } else {
        rng.unity_next(settings.asteroid_max_speed_exclusive) as i32
    };
    FragmentPrototype { prefab_number, speed }
}

pub fn new_piece_prototype(
    palette: &AsteroidFragmentPalette,
    settings: FragmentSpawnSettings,
    rng: &mut RandomStream,
) -> FragmentPrototype {
    let prefab_number = palette.choose_piece(rng);
    let speed = 2 + if settings.asteroid_max_speed_exclusive == 0 {
        0
    } else {
        rng.unity_next(settings.asteroid_max_speed_exclusive) as i32
    };
    FragmentPrototype { prefab_number, speed }
}

/// One fragment's movement. Unity positions the shard/piece at the killed
/// parent's position, gives it a random heading, and points its velocity at
/// a RandomCoordinate sampled near (0, 0); it inherits the parent's angular
/// velocity. Random draws use the same legacy subtractive generator as
/// Unity's `Utilities` helpers; world-local seeding keeps native arenas
/// deterministic and independent.
pub fn spawn_fragment_motion(
    rng: &mut RandomStream,
    settings: FragmentSpawnSettings,
    start: Vec2,
    parent_angular_velocity: f32,
    speed: i32,
) -> (Pose, Vec2, f32) {
    let heading = rng.unity_next(360) as f32;
    let (destination, _, _) = random_map_destination(
        rng, settings.map_bounds, settings.half_map_extents,
    );
    let velocity = (destination - start).normalized_or_zero() * speed as f32;
    (Pose { position: start, rotation_degrees: heading },
        velocity, parent_angular_velocity)
}

/// Shared Unity Utilities.RandomCoordinate behavior for ordinary asteroids
/// and their live shard children. Returns its actual draw count so the
/// owning Level can measure exhausted/expensive placement attempts without
/// a per-frame event log. The last draw remains authoritative after 35
/// unsuccessful attempts, matching the Unity source.
pub(crate) fn random_map_destination(
    rng: &mut RandomStream,
    bounds: Aabb,
    half_extents: Vec2,
) -> (Vec2, u8, bool) {
    let mut destination = Vec2::ZERO;
    for attempt in 1..=35 {
        destination = Vec2::new(
            random_coordinate(rng, half_extents.x),
            random_coordinate(rng, half_extents.y),
        );
        if destination != Vec2::ZERO &&
            destination.x > bounds.min.x &&
            destination.x < bounds.max.x &&
            destination.y > bounds.min.y &&
            destination.y < bounds.max.y {
            return (destination, attempt, true);
        }
    }
    (destination, 35, false)
}

pub(crate) fn random_unit_float(rng: &mut RandomStream) -> f32 {
    rng.unity_float(1.0)
}

fn random_coordinate(rng: &mut RandomStream, half_extent: f32) -> f32 {
    let distance = rng.unity_float(half_extent);
    let sign = if rng.unity_next(2) > 0 { 1.0 } else { -1.0 };
    distance * sign
}

/// The Unity AsteroidPiece has no gameplay collider. It is kept separately
/// from KinematicPhysics but remains accessible to rendering and snapshots.
/// The 0.5-second timer starts immediately; its ninth invocation removes
/// the piece, matching AsteroidPiece.DeathTimer at HalfSeconds == 8.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsteroidPieceState {
    pub entity_id: i64,
    pub prototype: FragmentPrototype,
    pub pose: Pose,
    pub velocity: Vec2,
    pub angular_velocity_degrees: f32,
    pub half_seconds: u8,
    pub active: bool,
    timer: ScaledTimer,
}

impl AsteroidPieceState {
    pub fn valid_recovery(&self) -> bool {
        self.entity_id > 0 && self.prototype.prefab_number > 0 &&
        self.prototype.prefab_number <= 18 && self.prototype.speed >= 2 &&
        self.pose.position.is_finite() &&
        self.pose.rotation_degrees.is_finite() &&
        self.velocity.is_finite() &&
        self.angular_velocity_degrees.is_finite() &&
        self.half_seconds <= 8 && self.timer.valid_recovery() &&
        self.timer.length_seconds == 0.5 && self.timer.recurring &&
        (self.active != self.timer.canceled)
    }

    pub fn new(
        entity_id: i64,
        prototype: FragmentPrototype,
        pose: Pose,
        velocity: Vec2,
        angular_velocity_degrees: f32,
    ) -> Self {
        Self {
            entity_id, prototype, pose, velocity, angular_velocity_degrees,
            half_seconds: 0, active: true,
            timer: ScaledTimer::new(0.5, true, false),
        }
    }

    /// Rehydrate one live Unity AsteroidPiece without restarting its fade
    /// timer or consuming random values. Prefab and speed are pool-owned.
    pub fn from_source_snapshot(
        entity_id: i64,
        prototype: FragmentPrototype,
        pose: Pose,
        velocity: Vec2,
        angular_velocity_degrees: f32,
        half_seconds: u8,
        timer_elapsed_seconds: f32,
        timer_start_immediate: bool,
    ) -> Option<Self> {
        let state = Self {
            entity_id, prototype, pose, velocity, angular_velocity_degrees,
            half_seconds, active: true,
            timer: ScaledTimer::from_source_phase(
                0.5, timer_elapsed_seconds, true, timer_start_immediate,
            )?,
        };
        state.valid_recovery().then_some(state)
    }

    /// ConfigData.FadingAsteroidPiecesColors is white at alpha 0.9..0.1.
    /// DeathTimer kills at HalfSeconds == 8, so the last (0.1) entry is
    /// never applied by the current Unity source.
    pub fn sprite_opacity(&self) -> f32 {
        if !self.active { return 0.0; }
        if self.half_seconds == 0 { 1.0 }
        else { 1.0 - (self.half_seconds as f32 / 10.0) }
    }

    /// Base Obstacle.Kill used by a Fire Tank target ends the visual piece
    /// immediately and cancels its fade timer.
    pub(crate) fn kill(&mut self) -> bool {
        if !self.active { return false; }
        self.active = false;
        self.timer.cancel();
        true
    }

    /// Returns the authored fade-color index, if one was reached this step.
    /// The piece deactivates when the ninth scheduled callback is due.
    pub fn advance(&mut self, dt: f32) -> Option<u8> {
        if !self.active { return None; }
        self.pose.position += self.velocity * dt;
        self.pose.rotation_degrees += self.angular_velocity_degrees * dt;
        let due = self.timer.begin_update(dt)?;
        let fade = if self.half_seconds == 8 {
            self.active = false;
            self.timer.cancel();
            None
        } else {
            let index = self.half_seconds;
            self.half_seconds += 1;
            Some(index)
        };
        self.timer.finish_update(due);
        fade
    }
}
