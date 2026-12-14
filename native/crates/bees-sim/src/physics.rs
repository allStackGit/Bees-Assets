//! World-owned kinematic trigger physics.
//!
//! The current Unity Wasp/Gunship and small laser-shot prefabs use kinematic
//! Rigidbody2D with discrete collision detection and trigger colliders.
//! Their authored primary ship colliders live in native/assets/ship-colliders.json
//! and are loaded once through ship_assets. Projectile radii are still being
//! migrated into their own native asset catalog. This layer integrates prescribed velocity and reports trigger
//! *entries*; it does not implement game damage, blocking, or collision
//! impulses. The gameplay core must consume the events, just as Projectile
//! consumes Unity's OnTriggerEnter2D queue.
//!
//! Exact Unity physics step/callback ordering and the current Physics2D
//! collision-layer matrix remain to be established before parity is claimed.

use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

use crate::collision::{
    circle_overlaps_polygon, circles_overlap, polygons_overlap,
    swept_box_circle_distance, swept_box_polygon_distance, Aabb, Pose,
};
use crate::geometry::Vec2;
use crate::movement::ShipMotion;
use crate::projectile::ProjectileMotion;

/// Source SpriteRenderer geometry is presentation-only and deliberately
/// separate from an obstacle's physical collider. Coordinates use the
/// owning obstacle's local frame, as the Unity scene exporter records them.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeObstacleVisual {
    pub shape: ShipShape,
    pub color: u32,
    pub alpha: u8,
}

impl NativeObstacleVisual {
    pub fn new(vertices: Vec<Vec2>, color: [f32; 4]) -> Option<Self> {
        if vertices.len() < 3 || vertices.len() > 64 ||
            vertices.iter().any(|point| !point.is_finite()) ||
            color.iter().any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return None;
        }
        let [red, green, blue, alpha] = color.map(|value| (value * 255.0).round() as u8);
        Some(Self {
            shape: ShipShape::Polygon(Arc::from(vertices.into_boxed_slice())),
            color: (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue),
            alpha,
        })
    }

    pub fn valid(&self) -> bool {
        self.shape.valid()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct TriggerEnter {
    pub projectile_id: i64,
    pub ship_id: i64,
}

/// Separate trigger stream: Unity projectiles queue ship and obstacle
/// contacts independently and consume ship contacts first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ObstacleTriggerEnter {
    pub projectile_id: i64,
    pub obstacle_id: i64,
}

/// Primary hull overlap between a ship and a participating obstacle.
/// Near/touch classification requires the separately authored proximity
/// collider and is not implied by this contact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ShipObstacleContact {
    pub ship_id: i64,
    pub obstacle_id: i64,
}

/// Obstacle pairs have a stable, canonical ID order regardless of which
/// physical body initiated the broadphase query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ObstaclePairContact {
    pub first_obstacle_id: i64,
    pub second_obstacle_id: i64,
}

/// Proximity is directional: the source obstacle owns the larger child
/// trigger, and the target has its regular primary collider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct ObstacleProximityContact {
    pub source_obstacle_id: i64,
    pub other_obstacle_id: i64,
}

fn update_contact_changes<T: Copy + Ord>(
    current: &mut Vec<T>,
    previous: &mut Vec<T>,
    entered: &mut Vec<T>,
    exited: &mut Vec<T>,
) {
    current.sort_unstable();
    current.dedup();
    entered.clear();
    exited.clear();
    let mut previous_index = 0;
    let mut current_index = 0;
    while previous_index < previous.len() && current_index < current.len() {
        match previous[previous_index].cmp(&current[current_index]) {
            std::cmp::Ordering::Less => {
                exited.push(previous[previous_index]);
                previous_index += 1;
            }
            std::cmp::Ordering::Greater => {
                entered.push(current[current_index]);
                current_index += 1;
            }
            std::cmp::Ordering::Equal => {
                previous_index += 1;
                current_index += 1;
            }
        }
    }
    exited.extend_from_slice(&previous[previous_index..]);
    entered.extend_from_slice(&current[current_index..]);
    std::mem::swap(previous, current);
}

/// Emit just newly entered contacts from two canonical sorted sets.
/// Projectile trigger streams do not consume exits. A merge visits each
/// prior contact at most once, rather than binary-searching old contacts
/// for every pair as projectile counts increase.
fn update_contact_entries<T: Copy + Ord>(
    current: &mut Vec<T>, previous: &mut Vec<T>, entered: &mut Vec<T>,
) {
    current.sort_unstable();
    current.dedup();
    entered.clear();
    let mut old = 0;
    for &pair in current.iter() {
        while old < previous.len() && previous[old] < pair {
            old += 1;
        }
        if old == previous.len() || previous[old] != pair {
            entered.push(pair);
        }
    }
    std::mem::swap(previous, current);
}

/// Unity 2D physics layers are 0..31. The actual layer collision matrix
/// must be imported from the authoritative project settings. No permissive
/// default is provided for game execution.
#[derive(Clone, Debug)]
pub struct CollisionMatrix {
    rows: [u32; 32],
}

/// A missing/malformed project collision matrix is a setup error, not a
/// reason to permit all contacts or silently disable gameplay collisions.
#[derive(Debug)]
pub enum CollisionMatrixAssetError {
    Malformed(String),
    WrongSchema(u32),
    MissingRows(usize),
    NonSymmetric { first: u8, second: u8 },
}

#[derive(serde::Deserialize)]
struct UnityCollisionMatrixAsset {
    schema_version: u32,
    rows: Vec<u32>,
}

impl CollisionMatrix {
    const UNITY_MATRIX_JSON: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/unity-physics-matrix.json"
    ));

    pub const fn from_rows(rows: [u32; 32]) -> Self {
        Self { rows }
    }

    /// The checked-in Physics2D matrix exported from this Unity project.
    /// Native-authored Levels use the same global project setting as captured
    /// scenes; callers may still provide an explicit per-run export when they
    /// intentionally target a different project configuration.
    pub fn embedded_unity_export() -> Result<Self, CollisionMatrixAssetError> {
        Self::from_unity_export(Self::UNITY_MATRIX_JSON)
    }

    pub fn rows(&self) -> [u32; 32] { self.rows }

    /// Load the exact collision-layer relationships exported by the Unity
    /// Editor from Physics2D.GetIgnoreLayerCollision, not guesses from
    /// prefab layer numbers. Requires all 32 rows and symmetry because
    /// Unity pairwise layer filtering is reciprocal.
    pub fn from_unity_export(
        json: &str,
    ) -> Result<Self, CollisionMatrixAssetError> {
        let raw: UnityCollisionMatrixAsset = serde_json::from_str(json)
            .map_err(|error| CollisionMatrixAssetError::Malformed(error.to_string()))?;
        if raw.schema_version != 1 {
            return Err(CollisionMatrixAssetError::WrongSchema(raw.schema_version));
        }
        let len = raw.rows.len();
        let rows: [u32; 32] = raw.rows.try_into()
            .map_err(|_| CollisionMatrixAssetError::MissingRows(len))?;
        for first in 0..32 {
            for second in (first + 1)..32 {
                let ab = rows[first] & (1_u32 << second) != 0;
                let ba = rows[second] & (1_u32 << first) != 0;
                if ab != ba {
                    return Err(CollisionMatrixAssetError::NonSymmetric {
                        first: first as u8, second: second as u8,
                    });
                }
            }
        }
        Ok(Self::from_rows(rows))
    }

    #[inline]
    pub fn allows(&self, first: u8, second: u8) -> bool {
        if first >= 32 || second >= 32 {
            return false;
        }
        (self.rows[usize::from(first)] & (1u32 << second)) != 0
    }
}

/// Shared authored ship collider. Offset and dimensions are imported from
/// the actual Entity.Collider reference, not arbitrary nearby vision/range
/// sensor colliders in Unity prefabs.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ShipShape {
    Polygon(Arc<[Vec2]>),
    /// Separate active paths from one Unity PolygonCollider2D. Keeping
    /// paths distinct avoids inventing connecting edges between islands.
    CompoundPolygon(Arc<[Arc<[Vec2]>]>),
    Circle { offset: Vec2, radius: f32 },
    Box { offset: Vec2, half_extents: Vec2 },
}

const MAX_SHAPE_VERTICES: usize = 8192;

impl From<Arc<[Vec2]>> for ShipShape {
    fn from(hull: Arc<[Vec2]>) -> Self {
        Self::Polygon(hull)
    }
}

impl ShipShape {
    fn closest_local_point(&self, point: Vec2) -> Vec2 {
        match self {
            Self::Circle { offset, radius } => {
                let delta = point - *offset;
                if delta.length_squared() <= radius * radius { point }
                else { *offset + delta.normalized_or_zero() * *radius }
            },
            Self::Box { offset, half_extents } => *offset + Vec2::new(
                (point.x - offset.x).clamp(-half_extents.x, half_extents.x),
                (point.y - offset.y).clamp(-half_extents.y, half_extents.y)),
            Self::Polygon(vertices) => {
                if circle_overlaps_polygon(point, 0.0, vertices) { point }
                else { crate::collision::closest_polygon_boundary(point, vertices) }
            },
            Self::CompoundPolygon(paths) => {
                let mut closest = point;
                let mut distance = f32::INFINITY;
                for path in paths.iter() {
                    if circle_overlaps_polygon(point, 0.0, path) { return point; }
                    let candidate = crate::collision::closest_polygon_boundary(point, path);
                    let candidate_distance = (point - candidate).length_squared();
                    if candidate_distance < distance {
                        closest = candidate;
                        distance = candidate_distance;
                    }
                }
                closest
            }
        }
    }

    fn overlaps_local_segment(&self, start: Vec2, end: Vec2) -> bool {
        match self {
            Self::Circle { offset, radius } =>
                crate::collision::segment_overlaps_circle(start, end, *offset, *radius),
            Self::Polygon(vertices) => crate::collision::segment_overlaps_polygon(start, end, vertices),
            Self::CompoundPolygon(paths) => paths.iter().any(|path|
                crate::collision::segment_overlaps_polygon(start, end, path)),
            Self::Box { offset: o, half_extents: h } => {
                let vertices = [*o + Vec2::new(-h.x,-h.y), *o + Vec2::new(h.x,-h.y),
                    *o + Vec2::new(h.x,h.y), *o + Vec2::new(-h.x,h.y)];
                crate::collision::segment_overlaps_polygon(start, end, &vertices)
            },
        }
    }

    /// Conservative radius about the local origin; invariant under rotation.
    pub fn maximum_extent(&self) -> f32 {
        match self {
            Self::Polygon(points) => points.iter()
                .map(|p| p.length_squared()).fold(0.0_f32, f32::max).sqrt(),
            Self::CompoundPolygon(paths) => paths.iter().flat_map(|path| path.iter())
                .map(|p| p.length_squared()).fold(0.0_f32, f32::max).sqrt(),
            Self::Circle { offset, radius } =>
                offset.length_squared().sqrt() + *radius,
            Self::Box { offset, half_extents } =>
                Vec2::new(offset.x.abs() + half_extents.x,
                          offset.y.abs() + half_extents.y).length_squared().sqrt(),
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Polygon(vertices) => {
                (3..=MAX_SHAPE_VERTICES).contains(&vertices.len()) &&
                    vertices.iter().all(|vertex| vertex.is_finite())
            }
            Self::CompoundPolygon(paths) => {
                let vertex_count = paths.iter().try_fold(0usize, |count, path|
                    count.checked_add(path.len()));
                !paths.is_empty() && vertex_count.is_some_and(|count|
                    count <= MAX_SHAPE_VERTICES) && paths.iter().all(|path|
                    path.len() >= 3 && path.iter().all(|vertex| vertex.is_finite()))
            }
            Self::Circle { offset, radius } => {
                offset.is_finite() && radius.is_finite() && *radius >= 0.0
            }
            Self::Box { offset, half_extents } => {
                offset.is_finite() && half_extents.is_finite()
                    && half_extents.x > 0.0 && half_extents.y > 0.0
            }
        }
    }
}

/// Outcome of a geometric Hive Mind vision query. Distinguishing the
/// bounding-box rejection from the collider test lets benchmark telemetry
/// quantify the actual cost of broadphase versus narrowphase perception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisionProximity {
    RejectedByBounds,
    OutsideCollider,
    WithinRange,
}

/// A transformed collision shape with cached geometry. Ships, rockets,
/// explosions and beam projectiles all use exactly this implementation.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct WorldCollider {
    shape: ShipShape,
    // Derived collider caches are always rebuilt from their canonical
    // source shape and physical pose after checkpoint recovery. Do not
    // persist redundant polygons, centers, AABBs or cached-pose keys.
    #[serde(skip)]
    polygon_world: Vec<Vec2>,
    #[serde(skip)]
    polygon_world_parts: Vec<Vec<Vec2>>,
    #[serde(skip)]
    polygon_world_part_bounds: Vec<Option<Aabb>>,
    #[serde(skip)]
    circle_world: Vec2,
    #[serde(skip)]
    bounds: Option<Aabb>,
    #[serde(skip)]
    cached_pose: Option<Pose>,
}

impl WorldCollider {
    fn new(shape: ShipShape) -> Result<Self, PhysicsError> {
        if !shape.valid() {
            return Err(PhysicsError::InvalidCollider);
        }
        Ok(Self {
            shape,
            polygon_world: Vec::new(),
            polygon_world_parts: Vec::new(),
            polygon_world_part_bounds: Vec::new(),
            circle_world: Vec2::ZERO,
            bounds: None,
            cached_pose: None,
        })
    }

    fn replace_shape(&mut self, shape: ShipShape) -> Result<(), PhysicsError> {
        if !shape.valid() {
            return Err(PhysicsError::InvalidCollider);
        }
        self.shape = shape;
        // Old bounds belong to a different collider shape. Invalidate
        // both keys before anyone can inspect this hull between ticks.
        self.bounds = None;
        self.cached_pose = None;
        Ok(())
    }

    /// Drop transformed vertices when a body retires. The authored local
    /// shape remains available for identity checks and checkpoint recovery.
    fn release_world_cache(&mut self) -> u64 {
        let vertices = self.polygon_world.capacity().saturating_add(
            self.polygon_world_parts.iter().fold(0usize, |total, path|
                total.saturating_add(path.capacity())),
        );
        self.polygon_world = Vec::new();
        self.polygon_world_parts = Vec::new();
        self.polygon_world_part_bounds = Vec::new();
        self.bounds = None;
        self.cached_pose = None;
        vertices.min(u64::MAX as usize) as u64
    }

    #[inline]
    fn update(&mut self, pose: Pose) {
        if self.cached_pose == Some(pose) {
            return;
        }
        match &self.shape {
            ShipShape::Polygon(vertices) => {
                self.polygon_world_parts.clear();
                self.polygon_world_part_bounds.clear();
                pose.transform_into(vertices, &mut self.polygon_world);
                self.bounds = Aabb::from_points(&self.polygon_world);
            }
            ShipShape::CompoundPolygon(paths) => {
                self.polygon_world.clear();
                self.polygon_world_parts.resize_with(paths.len(), Vec::new);
                self.polygon_world_part_bounds.resize(paths.len(), None);
                let mut bounds = None;
                for ((source, target), part_bounds) in paths.iter()
                    .zip(&mut self.polygon_world_parts)
                    .zip(&mut self.polygon_world_part_bounds)
                {
                    pose.transform_into(source, target);
                    *part_bounds = Aabb::from_points(target);
                    if let Some(part) = *part_bounds {
                        bounds = Some(bounds.map_or(part, |all: Aabb| Aabb {
                            min: Vec2::new(all.min.x.min(part.min.x), all.min.y.min(part.min.y)),
                            max: Vec2::new(all.max.x.max(part.max.x), all.max.y.max(part.max.y)),
                        }));
                    }
                }
                self.bounds = bounds;
            }
            ShipShape::Box { offset, half_extents } => {
                self.polygon_world_parts.clear();
                self.polygon_world_part_bounds.clear();
                let x = half_extents.x;
                let y = half_extents.y;
                let corners = [
                    Vec2::new(offset.x - x, offset.y - y),
                    Vec2::new(offset.x + x, offset.y - y),
                    Vec2::new(offset.x + x, offset.y + y),
                    Vec2::new(offset.x - x, offset.y + y),
                ];
                pose.transform_into(&corners, &mut self.polygon_world);
                self.bounds = Aabb::from_points(&self.polygon_world);
            }
            ShipShape::Circle { offset, radius } => {
                self.polygon_world.clear();
                self.polygon_world_parts.clear();
                self.polygon_world_part_bounds.clear();
                // Centered projectile/ship circles are rotation-invariant.
                // Most moving shots use a zero local offset, so avoid a
                // sin/cos calculation on every fixed physics step.
                self.circle_world = if *offset == Vec2::ZERO &&
                    pose.rotation_degrees.is_finite()
                {
                    pose.position
                } else {
                    // Preserve the previous non-finite propagation for an
                    // invalid rotational pose, rather than hiding it.
                    pose.transform_point(*offset)
                };
                self.bounds = Some(Aabb::circle(self.circle_world, *radius));
            }
        }
        self.cached_pose = Some(pose);
    }

    /// Unity Collider2D.OverlapPoint / ClosestPoint semantics on the
    /// *authored* transformed shape. Pathfinder's dynamic clearance cells
    /// query both of these, rather than a bounding rectangle approximation.
    #[inline]
    fn contains_point(&self, point: Vec2) -> bool {
        if !self.bounds.is_some_and(|bounds|
            bounds.min.x <= point.x && point.x <= bounds.max.x &&
            bounds.min.y <= point.y && point.y <= bounds.max.y) {
            return false;
        }
        match &self.shape {
            ShipShape::Circle { radius, .. } => {
                (point - self.circle_world).length_squared() <= radius * radius
            }
            ShipShape::CompoundPolygon(_) => self.polygon_world_parts.iter()
                .zip(&self.polygon_world_part_bounds)
                .any(|(path, bounds)| bounds.is_some_and(|bounds|
                    bounds.min.x <= point.x && point.x <= bounds.max.x &&
                    bounds.min.y <= point.y && point.y <= bounds.max.y) &&
                    crate::collision::circle_overlaps_polygon(point, 0.0, path)),
            _ => crate::collision::circle_overlaps_polygon(point, 0.0, &self.polygon_world),
        }
    }

    fn contains_point_at_pose(&self, point: Vec2, pose: Pose) -> bool {
        if self.cached_pose == Some(pose) { return self.contains_point(point); }
        let point = pose.inverse_transform_point(point);
        match &self.shape {
            ShipShape::Circle { offset, radius } => {
                (point - *offset).length_squared() <= radius * radius
            }
            ShipShape::Box { offset, half_extents } => {
                let delta = point - *offset;
                delta.x.abs() <= half_extents.x && delta.y.abs() <= half_extents.y
            }
            ShipShape::Polygon(vertices) => circle_overlaps_polygon(point, 0.0, vertices),
            ShipShape::CompoundPolygon(paths) => paths.iter()
                .any(|path| circle_overlaps_polygon(point, 0.0, path)),
        }
    }

    fn overlaps_circle(&self, center: Vec2, radius: f32) -> bool {
        let bounds = Aabb { min: center - Vec2::new(radius, radius),
            max: center + Vec2::new(radius, radius) };
        if self.bounds.is_none_or(|hull| !hull.overlaps(bounds)) { return false; }
        match &self.shape {
            ShipShape::Circle { radius: own, .. } => circles_overlap(self.circle_world, *own, center, radius),
            ShipShape::CompoundPolygon(_) => {
                let circle_bounds = Aabb::circle(center, radius);
                self.polygon_world_parts.iter()
                    .zip(&self.polygon_world_part_bounds)
                    .any(|(path, bounds)| bounds.is_some_and(|bounds|
                        bounds.overlaps(circle_bounds)) &&
                        circle_overlaps_polygon(center, radius, path))
            }
            _ => circle_overlaps_polygon(center, radius, &self.polygon_world),
        }
    }

    fn input_overlaps_circle_at_pose(&self, point: Vec2, radius: f32, pose: Pose) -> bool {
        if radius == 0.0 { return self.contains_point_at_pose(point, pose); }
        if self.cached_pose == Some(pose) { return self.overlaps_circle(point, radius); }
        let point = pose.inverse_transform_point(point);
        match &self.shape {
            ShipShape::Circle { offset, radius: own } => circles_overlap(point, radius, *offset, *own),
            ShipShape::Box { offset, half_extents } => {
                let delta = point - *offset;
                let x = (delta.x.abs() - half_extents.x).max(0.0);
                let y = (delta.y.abs() - half_extents.y).max(0.0);
                x * x + y * y <= radius * radius
            }
            ShipShape::Polygon(vertices) => circle_overlaps_polygon(point, radius, vertices),
            ShipShape::CompoundPolygon(paths) => paths.iter()
                .any(|path| circle_overlaps_polygon(point, radius, path)),
        }
    }

    /// Unity HiveMindVision.CanSee uses Collider2D.ClosestPoint, not a
    /// target-center approximation. The cached broadphase AABB can cheaply
    /// reject targets beyond range, without changing the exact test for
    /// targets close enough to matter.
    #[inline]
    fn vision_proximity(&self, observer: Vec2, range_squared: f32) -> VisionProximity {
        let Some(bounds) = self.bounds else {
            return VisionProximity::RejectedByBounds;
        };
        let dx = (bounds.min.x - observer.x).max(0.0)
            .max(observer.x - bounds.max.x);
        let dy = (bounds.min.y - observer.y).max(0.0)
            .max(observer.y - bounds.max.y);
        if dx * dx + dy * dy > range_squared {
            return VisionProximity::RejectedByBounds;
        }
        if (self.closest_point(observer) - observer).length_squared()
            <= range_squared {
            VisionProximity::WithinRange
        } else {
            VisionProximity::OutsideCollider
        }
    }

    fn closest_point(&self, point: Vec2) -> Vec2 {
        if self.contains_point(point) { return point; }
        match &self.shape {
            ShipShape::Circle { radius, .. } => {
                self.circle_world +
                    (point - self.circle_world).normalized_or_zero() * *radius
            }
            ShipShape::CompoundPolygon(_) => {
                let mut closest = Vec2::ZERO;
                let mut distance = f32::INFINITY;
                for path in &self.polygon_world_parts {
                    let candidate = crate::collision::closest_polygon_boundary(point, path);
                    let candidate_distance = (point - candidate).length_squared();
                    if candidate_distance < distance {
                        distance = candidate_distance;
                        closest = candidate;
                    }
                }
                closest
            }
            _ => {
                crate::collision::closest_polygon_boundary(point, &self.polygon_world)
            }
        }
    }

    /// Exact nonnegative minimum separation between current transformed
    /// circle/box/polygon hulls, analogous to Unity Collider2D.Distance.
    /// Concave polygon boundaries remain actual authored edge geometry.
    /// Called only if the cheap swept near-pass calculation missed.
    fn separation_squared(&self, other: &Self) -> f32 {
        if self.overlaps(other) { return 0.0; }
        match (&self.shape, &other.shape) {
            (
                ShipShape::Circle { radius: first, .. },
                ShipShape::Circle { radius: second, .. },
            ) => {
                let center_distance = (self.circle_world - other.circle_world)
                    .length_squared().sqrt();
                let gap = (center_distance - first - second).max(0.0);
                gap * gap
            }
            (ShipShape::Circle { radius, .. }, _) => {
                let closest = other.closest_point(self.circle_world);
                let distance = (self.circle_world - closest)
                    .length_squared().sqrt();
                let gap = (distance - radius).max(0.0);
                gap * gap
            }
            (_, ShipShape::Circle { radius, .. }) => {
                let closest = self.closest_point(other.circle_world);
                let distance = (other.circle_world - closest)
                    .length_squared().sqrt();
                let gap = (distance - radius).max(0.0);
                gap * gap
            }
            _ => {
                // With nonintersecting polygon edges, their closest
                // boundary pair contains an endpoint of one polygon.
                // Testing both sets captures the exact edge-to-edge
                // minimum, including concave imported shapes.
                let mut nearest = f32::INFINITY;
                self.for_each_polygon(&mut |path| {
                    for &point in path {
                        let other_point = other.closest_point(point);
                        nearest = nearest.min((point - other_point).length_squared());
                    }
                    false
                });
                other.for_each_polygon(&mut |path| {
                    for &point in path {
                        let own_point = self.closest_point(point);
                        nearest = nearest.min((point - own_point).length_squared());
                    }
                    false
                });
                nearest
            }
        }
    }

    /// Read-only input selection can run after a game command changes a
    /// ship pose but before the next physics step refreshes the shared
    /// collider cache. Reuse the cached shape when current; otherwise
    /// transform a temporary hull so selection never reads old bounds.
    /// The fixed-step physics and its contact-history ownership remain
    /// untouched. This slow path is limited to changed between-tick poses.
    fn overlaps_at_pose(&self, other: &Self, pose: Pose) -> bool {
        if self.cached_pose == Some(pose) {
            return self.overlaps(other);
        }
        let mut current = self.clone();
        current.update(pose);
        current.overlaps(other)
    }

    #[inline]
    fn overlaps(&self, other: &Self) -> bool {
        if !self.bounds.zip(other.bounds)
            .is_some_and(|(a, b)| a.overlaps(b)) {
            return false;
        }
        match (&self.shape, &other.shape) {
            (ShipShape::Circle { radius: r1, .. }, ShipShape::Circle { radius: r2, .. }) => {
                circles_overlap(self.circle_world, *r1, other.circle_world, *r2)
            }
            (ShipShape::Circle { radius, .. }, _) => {
                let bounds = Aabb::circle(self.circle_world, *radius);
                other.for_each_polygon_with_bounds(&mut |path, part_bounds|
                    part_bounds.overlaps(bounds) &&
                        circle_overlaps_polygon(self.circle_world, *radius, path))
            }
            (_, ShipShape::Circle { radius, .. }) => {
                let bounds = Aabb::circle(other.circle_world, *radius);
                self.for_each_polygon_with_bounds(&mut |path, part_bounds|
                    part_bounds.overlaps(bounds) &&
                        circle_overlaps_polygon(other.circle_world, *radius, path))
            }
            _ => self.for_each_polygon_with_bounds(&mut |first, first_bounds|
                other.for_each_polygon_with_bounds(&mut |second, second_bounds|
                    first_bounds.overlaps(second_bounds) && polygons_overlap(first, second))),
        }
    }

    /// Visit every filled polygon part. Ordinary hulls and boxes stay on
    /// the allocation-free one-polygon path; compound colliders preserve
    /// the Unity paths without cross-path edges.
    fn for_each_polygon(&self, visit: &mut impl FnMut(&[Vec2]) -> bool) -> bool {
        match &self.shape {
            ShipShape::Circle { .. } => false,
            ShipShape::CompoundPolygon(_) => self.polygon_world_parts.iter()
                .any(|path| visit(path)),
            ShipShape::Polygon(_) | ShipShape::Box { .. } => visit(&self.polygon_world),
        }
    }

    /// Visit each polygon together with its cached tight bounds. Compound
    /// islands use these bounds to avoid expensive edge tests against distant
    /// paths; ordinary shapes keep the same one-polygon path.
    fn for_each_polygon_with_bounds(
        &self, visit: &mut impl FnMut(&[Vec2], Aabb) -> bool,
    ) -> bool {
        match &self.shape {
            ShipShape::Circle { .. } => false,
            ShipShape::CompoundPolygon(_) => self.polygon_world_parts.iter()
                .zip(&self.polygon_world_part_bounds)
                .any(|(path, bounds)| bounds.is_some_and(|bounds| visit(path, bounds))),
            ShipShape::Polygon(_) | ShipShape::Box { .. } => self.bounds
                .is_some_and(|bounds| visit(&self.polygon_world, bounds)),
        }
    }
}

/// Cursor hit precedence shared by the live renderer and the LAN receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShipInputHit {
    Hull,
    HealingZone,
    NearHull,
    NearHealingZone,
}

impl ShipInputHit {
    pub fn resolve(radius: f32, hull: impl Fn(f32) -> bool, healing: impl Fn(f32) -> bool) -> Option<Self> {
        if hull(0.0) { Some(Self::Hull) }
        else if healing(0.0) { Some(Self::HealingZone) }
        else if radius > 0.0 && hull(radius) { Some(Self::NearHull) }
        else if radius > 0.0 && healing(radius) { Some(Self::NearHealingZone) }
        else { None }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ShipBody {
    pub id: i64,
    pub motion: ShipMotion,
    pub layer: u8,
    pub active: bool,
    /// Authored shape extent, recomputed only when the hull changes.
    hull_radius_bound: f32,
    pub(crate) has_latched_target_bounds: bool,
    collider: WorldCollider,
    /// Optional Beehive.HealCollider, explicitly imported from the
    /// authored child trigger. The primary hull is NEVER enlarged to
    /// approximate its area.
    healing_zone: Option<WorldCollider>,
    /// Authored WarpGate.WarpCollider child trigger.
    warp_zone: Option<WorldCollider>,
}

impl ShipBody {
    pub fn new(
        id: i64,
        motion: ShipMotion,
        layer: u8,
        shape: impl Into<ShipShape>,
    ) -> Result<Self, PhysicsError> {
        if layer >= 32 || !motion.position.is_finite() ||
            !motion.rotation_degrees.is_finite() {
            return Err(PhysicsError::InvalidCollider);
        }
        let collider = WorldCollider::new(shape.into())?;
        // Outward padding cannot suppress an actual contact; it only causes
        // an occasional extra exact test at a numerical boundary.
        let radius = collider.shape.maximum_extent();
        let mut body = Self {
            id, motion, layer, active: true,
            hull_radius_bound: radius * 1.0001 + 0.001,
            has_latched_target_bounds: false,
            collider,
            healing_zone: None,
            warp_zone: None,
        };
        // Tick-zero perception and capability masks read the same collider
        // cache as contact physics. Construction must not require a dummy
        // simulation step before mining/healing/warp contact is observable.
        body.update_hull();
        Ok(body)
    }

    pub fn shape(&self) -> &ShipShape {
        &self.collider.shape
    }

    /// Source CheckClickCollision includes the real Beehive healing
    /// child trigger. UI adapters may inspect its immutable local shape
    /// without enlarging the combat collider or cloning the physics world.
    pub fn input_healing_zone_shape(&self) -> Option<&ShipShape> {
        self.healing_zone.as_ref().map(|zone| &zone.shape)
    }

    pub fn input_contains_point(&self, point: Vec2) -> bool {
        self.input_hit(point, 0.0).is_some()
    }

    pub fn input_hit(&self, point: Vec2, radius: f32) -> Option<ShipInputHit> {
        if !self.active || !point.is_finite() || !radius.is_finite() || radius < 0.0 { return None; }
        let pose = Pose { position: self.motion.position, rotation_degrees: self.motion.rotation_degrees };
        ShipInputHit::resolve(radius, |range| self.collider.input_overlaps_circle_at_pose(point, range, pose),
            |range| self.healing_zone.as_ref().is_some_and(|zone| zone.input_overlaps_circle_at_pose(point, range, pose)))
    }

    pub(crate) fn primary_contains_point(&self, point: Vec2) -> bool {
        self.collider.contains_point_at_pose(point, Pose {
            position: self.motion.position,
            rotation_degrees: self.motion.rotation_degrees,
        })
    }

    pub(crate) fn matches_source_geometry(&self, source: &Self) -> bool {
        self.layer == source.layer &&
        self.collider.shape == source.collider.shape &&
        self.healing_zone.as_ref().map(|zone| &zone.shape) ==
            source.healing_zone.as_ref().map(|zone| &zone.shape) &&
        self.warp_zone.as_ref().map(|zone| &zone.shape) ==
            source.warp_zone.as_ref().map(|zone| &zone.shape)
    }

    /// Cached authored primary collider bounds of a live ship.
    /// Source Squad.GetCenterPoint uses the union of member bounds,
    /// not the average of ship positions. No new geometry or allocation.
    pub fn primary_bounds(&self) -> Option<Aabb> {
        if self.active { self.collider.bounds } else { None }
    }

    /// Exact primary-hull contact at the current poses, independent of
    /// contact history and any healing, warp or selection triggers.
    pub fn primary_overlaps_ship(&self, other: &Self) -> bool {
        self.primary_overlaps_ship_at(other, self.motion.position)
    }

    pub fn primary_overlaps_ship_at(&self, other: &Self, position: Vec2) -> bool {
        if !self.active || !other.active { return false; }
        let left_pose = Pose { position, rotation_degrees: self.motion.rotation_degrees };
        let right_pose = Pose { position: other.motion.position, rotation_degrees: other.motion.rotation_degrees };
        if other.collider.cached_pose == Some(right_pose) {
            self.collider.overlaps_at_pose(&other.collider, left_pose)
        } else {
            let mut collider = other.collider.clone();
            collider.update(right_pose);
            self.collider.overlaps_at_pose(&collider, left_pose)
        }
    }

    /// Beehive.HealCollider must be provided by the real ship asset.
    /// The child trigger follows the same transform as its owner.
    pub fn set_healing_zone(
        &mut self, shape: ShipShape,
    ) -> Result<(), PhysicsError> {
        let mut zone = WorldCollider::new(shape)?;
        zone.update(Pose {
            position: self.motion.position,
            rotation_degrees: self.motion.rotation_degrees,
        });
        self.healing_zone = Some(zone);
        Ok(())
    }

    pub fn healing_zone_touches(&self, other: &ShipBody) -> bool {
        self.active && other.active &&
            self.healing_zone.as_ref().is_some_and(|zone|
                zone.overlaps(&other.collider),
            )
    }

    pub fn set_warp_zone(&mut self, shape: ShipShape)
        -> Result<(), PhysicsError>
    {
        let mut zone = WorldCollider::new(shape)?;
        zone.update(Pose {
            position: self.motion.position,
            rotation_degrees: self.motion.rotation_degrees,
        });
        self.warp_zone = Some(zone);
        Ok(())
    }

    pub fn warp_zone_touches(&self, other: &ShipBody) -> bool {
        self.active && other.active &&
            self.warp_zone.as_ref().is_some_and(|zone|
                zone.overlaps(&other.collider),
            )
    }

    /// Exact Unity ship-collider sight test. Updating the cached hull here
    /// also permits correct sight checks on newly spawned ships before
    /// their first fixed physics update.
    pub fn vision_proximity(
        &mut self, observer: Vec2, range_squared: f32,
    ) -> VisionProximity {
        if !self.active {
            return VisionProximity::RejectedByBounds;
        }
        self.update_hull();
        self.collider.vision_proximity(observer, range_squared)
    }

    /// Unity Collider2D.ClosestPoint on the *actual* current primary hull,
    /// including rotated box and concave polygon assets. The collider
    /// cache is updated only if the ship's pose changed.
    pub fn primary_closest_point(&mut self, point: Vec2) -> Vec2 {
        self.update_hull();
        self.collider.closest_point(point)
    }

    /// Read-only primary-hull query. Prefer cached world geometry; an edit
    /// between fixed steps uses the actual current pose without a stale cache,
    /// temporary polygon allocation, or mutation from presentation.
    pub fn primary_closest_point_readonly(&self, point: Vec2) -> Vec2 {
        let pose = Pose { position: self.motion.position, rotation_degrees: self.motion.rotation_degrees };
        if self.collider.cached_pose == Some(pose) { self.collider.closest_point(point) }
        else { pose.transform_point(self.collider.shape.closest_local_point(pose.inverse_transform_point(point))) }
    }

    /// Update the authored primary collider at the current pose immediately.
    /// Read-only presentation/selection and tick-zero perception must never
    /// use the previous hull's cached bounds after a prefab shape swap.
    pub fn replace_shape(&mut self, shape: ShipShape) -> Result<(), PhysicsError> {
        let radius = shape.maximum_extent();
        self.collider.replace_shape(shape)?;
        self.hull_radius_bound = radius * 1.0001 + 0.001;
        self.update_hull();
        Ok(())
    }

    fn update_hull(&mut self) {
        let pose = Pose {
            position: self.motion.position,
            rotation_degrees: self.motion.rotation_degrees,
        };
        self.collider.update(pose);
        if let Some(zone) = self.healing_zone.as_mut() {
            zone.update(pose);
        }
        if let Some(zone) = self.warp_zone.as_mut() {
            zone.update(pose);
        }
    }

    fn release_world_caches(&mut self) -> u64 {
        let mut vertices = self.collider.release_world_cache();
        if let Some(zone) = self.healing_zone.as_mut() {
            vertices = vertices.saturating_add(zone.release_world_cache());
        }
        if let Some(zone) = self.warp_zone.as_mut() {
            vertices = vertices.saturating_add(zone.release_world_cache());
        }
        vertices
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ProjectileBody {
    pub id: i64,
    pub motion: ProjectileMotion,
    pub layer: u8,
    pub active: bool,
    /// A projectile may be a stationary explosion or script-driven bomb.
    pub has_body: bool,
    /// Unity's logical projectile rotation, not the ballistic aim angle.
    pub rotation_degrees: f32,
    collider: Option<WorldCollider>,
}

impl ProjectileBody {
    /// Convenience for a circular, velocity-driven laser projectile.
    /// General projectiles are instantiated through ProjectileAssetCatalog.
    pub fn new(
        id: i64,
        motion: ProjectileMotion,
        layer: u8,
        radius: f32,
    ) -> Result<Self, PhysicsError> {
        Self::from_shape(
            id, motion, layer,
            Some(ShipShape::Circle { offset: Vec2::ZERO, radius }),
            true, 0.0,
        )
    }

    /// Shared projectile initializer, including box projectiles and
    /// invisible script-driven entities with no physical collider.
    pub fn from_shape(
        id: i64,
        motion: ProjectileMotion,
        layer: u8,
        shape: Option<ShipShape>,
        has_body: bool,
        rotation_degrees: f32,
    ) -> Result<Self, PhysicsError> {
        if layer >= 32 || !rotation_degrees.is_finite() ||
            !motion.position.is_finite() {
            return Err(PhysicsError::InvalidCollider);
        }
        let collider = shape.map(WorldCollider::new).transpose()?;
        Ok(Self {
            id, motion, layer, active: true, has_body,
            rotation_degrees, collider,
        })
    }

    pub fn shape(&self) -> Option<&ShipShape> {
        self.collider.as_ref().map(|collider| &collider.shape)
    }

    /// Cached primary geometry shared by simulation and optional rendering.
    /// A newly changed shape has no cached bounds until update_hull runs;
    /// consumers must then avoid rejecting it as offscreen.
    pub fn primary_bounds(&self) -> Option<Aabb> {
        if !self.active { return None; }
        self.collider.as_ref()?.bounds
    }

    /// Uses the actual post-physics projectile hull, including a growing beam.
    pub(crate) fn primary_overlaps_circle(&self, center: Vec2, radius: f32) -> bool {
        self.active && self.collider.as_ref().is_some_and(|collider| collider.overlaps_circle(center, radius))
    }

    /// Shapes can change at runtime: LaserBeam stretches, explosions grow.
    pub fn replace_shape(&mut self, shape: Option<ShipShape>) -> Result<(), PhysicsError> {
        self.collider = shape.map(WorldCollider::new).transpose()?;
        Ok(())
    }

    pub fn replace_circle_radius(&mut self, radius: f32) -> Result<(), PhysicsError> {
        if !radius.is_finite() || radius <= 0.0 {
            return Err(PhysicsError::InvalidCollider);
        }
        let offset = match self.shape() {
            Some(ShipShape::Circle { offset, .. }) => *offset,
            _ => return Err(PhysicsError::InvalidCollider),
        };
        self.replace_shape(Some(ShipShape::Circle { offset, radius }))
    }

    fn update_hull(&mut self) {
        if let Some(collider) = &mut self.collider {
            collider.update(Pose {
                position: self.motion.position,
                rotation_degrees: self.rotation_degrees,
            });
        }
    }

    fn release_world_cache(&mut self) -> u64 {
        if let Some(collider) = &mut self.collider {
            collider.release_world_cache()
        } else {
            0
        }
    }
}

/// An authored obstacle collider with a kinematic world transform. Static
/// obstacles and borders use zero velocity; collision asteroids use the
/// body's gameplay-supplied linear/angular velocity. This does not invent
/// Unity Rigidbody2D collision impulses, asteroid AI or prefab geometry.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ObstacleBody {
    pub id: i64,
    /// Immutable source CollisionAsteroid prefab identity. All original
    /// colliders still come from the same authored asteroid catalog.
    pub source_asteroid_prefab_number: Option<u8>,
    /// Source MiningAsteroid prefab from Stage.MiningAsteroidPrefabs.
    #[serde(default)]
    pub source_mining_prefab_number: Option<u8>,
    /// Optional authored static-terrain artwork identity; never used by physics.
    #[serde(default)]
    pub source_terrain_visual: Option<u8>,
    /// Live source renderer geometry, independent of the collision shape.
    #[serde(default)]
    pub source_visual: Option<NativeObstacleVisual>,
    pub pose: Pose,
    pub linear_velocity: Vec2,
    pub angular_velocity_degrees: f32,
    pub layer: u8,
    pub active: bool,
    /// Participants that initiate obstacle/obstacle pair and authored
    /// proximity searches (collision asteroids, not map borders).
    pub tracks_body_contacts: bool,
    /// Participants in the existing ship/obstacle entry stream. Map
    /// borders need ship enter events without initiating obstacle pair
    /// searches over every border segment.
    pub tracks_ship_contacts: bool,
    collider: WorldCollider,
    proximity_layer: Option<u8>,
    proximity_collider: Option<WorldCollider>,
    /// Navigation-only collider. Never enter it into gameplay contact pairs.
    /// Unity Pathfinder.GetObstaclePoints uses this shape preferentially.
    clearance_layer: Option<u8>,
    clearance_collider: Option<WorldCollider>,
    /// Maximum distance from the authored transform origin to primary
    /// hull/clearance shape. Conservative for every possible rotation,
    /// including shapes offset from their GameObject origin.
    primary_vision_radius: f32,
    obstacle_vision_radius: f32,
}

pub(crate) struct ObstacleRecoveryGeometry {
    layer: u8,
    primary: ShipShape,
    proximity_layer: Option<u8>,
    proximity: Option<ShipShape>,
    clearance_layer: Option<u8>,
    clearance: Option<ShipShape>,
}

impl ObstacleBody {
    pub fn new(
        id: i64,
        pose: Pose,
        layer: u8,
        shape: ShipShape,
        linear_velocity: Vec2,
        angular_velocity_degrees: f32,
    ) -> Result<Self, PhysicsError> {
        if layer >= 32 || !pose.position.is_finite() ||
            !pose.rotation_degrees.is_finite() ||
            !linear_velocity.is_finite() ||
            !angular_velocity_degrees.is_finite()
        {
            return Err(PhysicsError::InvalidCollider);
        }
        let primary_vision_radius = shape.maximum_extent();
        let mut body = Self {
            id, pose, linear_velocity, angular_velocity_degrees, layer,
            source_asteroid_prefab_number: None,
            source_mining_prefab_number: None,
            source_terrain_visual: None,
            source_visual: None,
            active: true, tracks_body_contacts: false,
            tracks_ship_contacts: false,
            collider: WorldCollider::new(shape)?,
            proximity_layer: None, proximity_collider: None,
            clearance_layer: None, clearance_collider: None,
            primary_vision_radius,
            obstacle_vision_radius: primary_vision_radius,
        };
        body.update_hull();
        Ok(body)
    }

    pub fn shape(&self) -> &ShipShape {
        &self.collider.shape
    }

    pub(crate) fn recovery_geometry(&self) -> ObstacleRecoveryGeometry {
        ObstacleRecoveryGeometry {
            layer: self.layer,
            primary: self.collider.shape.clone(),
            proximity_layer: self.proximity_layer,
            proximity: self.proximity_collider.as_ref().map(|zone| zone.shape.clone()),
            clearance_layer: self.clearance_layer,
            clearance: self.clearance_collider.as_ref().map(|zone| zone.shape.clone()),
        }
    }

    pub(crate) fn matches_recovery_geometry(&self, source: &ObstacleRecoveryGeometry) -> bool {
        self.layer == source.layer &&
        self.collider.shape == source.primary &&
        self.proximity_layer == source.proximity_layer &&
        self.proximity_collider.as_ref().map(|zone| &zone.shape) == source.proximity.as_ref() &&
        self.clearance_layer == source.clearance_layer &&
        self.clearance_collider.as_ref().map(|zone| &zone.shape) == source.clearance.as_ref()
    }

    /// Authored proximity is a distinct child trigger, not an enlarged
    /// approximation of the primary collision hull.
    pub fn set_proximity_collider(
        &mut self,
        layer: u8,
        shape: ShipShape,
    ) -> Result<(), PhysicsError> {
        if layer >= 32 {
            return Err(PhysicsError::InvalidCollider);
        }
        let mut collider = WorldCollider::new(shape)?;
        collider.update(self.pose);
        self.proximity_layer = Some(layer);
        self.proximity_collider = Some(collider);
        Ok(())
    }

    pub fn set_clearance_mapping_collider(
        &mut self,
        layer: u8,
        shape: ShipShape,
    ) -> Result<(), PhysicsError> {
        if layer >= 32 {
            return Err(PhysicsError::InvalidCollider);
        }
        let mut collider = WorldCollider::new(shape)?;
        collider.update(self.pose);
        self.obstacle_vision_radius = collider.shape.maximum_extent();
        self.clearance_layer = Some(layer);
        self.clearance_collider = Some(collider);
        Ok(())
    }

    /// Source of truth for dynamic pathfinding obstacle bounds after the
    /// latest physics step. Physics keeps the collider updated alongside
    /// its primary hull without adding a second collision pair stream.
    pub fn navigation_bounds(&self) -> Option<Aabb> {
        if !self.active { return None; }
        self.clearance_collider.as_ref().unwrap_or(&self.collider).bounds
    }

    /// This same primary collider AABB is used by the Mining command's
    /// bounded destination spread, without another geometric cache.
    /// MapObject.Collider is its own authored trigger, not the obstacle's
    /// optional pathfinder clearance shape. Project its primary bounds into
    /// native perception without inventing a sprite AABB.
    pub fn primary_bounds(&self) -> Option<Aabb> {
        if !self.active { return None; }
        self.collider.bounds
    }

    /// Read-only primary-collider overlap, also used by the player's
    /// obstacle hit testing. This never creates physical contact events.
    pub fn primary_overlaps_circle(&self, center: Vec2, radius: f32) -> bool {
        self.active && self.collider.overlaps_circle(center, radius)
    }

    /// Test the rendered deployment pose against this terrain body's
    /// primary collider without adding a ship or contact to a World.
    pub fn primary_overlaps_ship(&self, ship: &ShipBody) -> bool {
        self.primary_overlaps_ship_at(ship, ship.motion.position)
    }

    pub fn primary_overlaps_ship_at(&self, ship: &ShipBody, position: Vec2) -> bool {
        self.active && ship.active && ship.collider.overlaps_at_pose(&self.collider, Pose {
            position,
            rotation_degrees: ship.motion.rotation_degrees,
        })
    }

    /// A conservative, rotation-independent preflight for far obstacle
    /// vision. Returns true ONLY when even the farthest point of the
    /// authoritative hull cannot reach the observer's sight circle.
    ///
    /// Unlike a cached transformed AABB, this uses the current mutable
    /// pose and remains safe after obstacles_mut() or a between-tick move.
    /// It never replaces the exact Collider2D.ClosestPoint test.
    pub(crate) fn outside_vision_radius(
        &self, observer: Vec2, range: f32, map_object: bool,
    ) -> bool {
        if !self.active { return true; }
        let extent = if map_object {
            self.primary_vision_radius
        } else {
            self.obstacle_vision_radius
        };
        let limit = range + extent;
        if !limit.is_finite() || limit < 0.0 { return false; }
        let delta = self.pose.position - observer;
        delta.length_squared() > limit * limit
    }

    /// Broadphase envelope of both source sight hulls. MapObjects use
    /// their primary collider, other obstacles use their authored clearance
    /// shape when present. The union prevents missed sightings without
    /// adding another collider or changing any exact vision semantics.
    pub(crate) fn vision_bounds(&self) -> Option<Aabb> {
        let primary = self.primary_bounds()?;
        let clearance = self.navigation_bounds()?;
        Some(Aabb {
            min: Vec2::new(primary.min.x.min(clearance.min.x),
                primary.min.y.min(clearance.min.y)),
            max: Vec2::new(primary.max.x.max(clearance.max.x),
                primary.max.y.max(clearance.max.y)),
        })
    }

    /// MapObject visibility uses its primary collider, whereas Obstacle
    /// visibility uses the clearance mapping collider when available.
    pub fn vision_proximity_primary(
        &mut self, observer: Vec2, range_squared: f32,
    ) -> VisionProximity {
        if !self.active {
            return VisionProximity::RejectedByBounds;
        }
        self.update_hull();
        self.collider.vision_proximity(observer, range_squared)
    }

    pub fn navigation_shape(&self) -> &ShipShape {
        &self.clearance_collider.as_ref().unwrap_or(&self.collider).shape
    }

    /// Unity selects the clearance-mapping collider when one exists,
    /// otherwise the primary Collider2D. The authored active hull is used,
    /// not an approximate sprite rectangle or the proximity trigger.
    pub fn vision_proximity(
        &mut self, observer: Vec2, range_squared: f32,
    ) -> VisionProximity {
        if !self.active {
            return VisionProximity::RejectedByBounds;
        }
        self.update_hull();
        self.clearance_collider.as_ref().unwrap_or(&self.collider)
            .vision_proximity(observer, range_squared)
    }

    pub fn navigation_contains_point(&self, point: Vec2) -> bool {
        self.active &&
            self.clearance_collider.as_ref().unwrap_or(&self.collider)
                .contains_point(point)
    }

    pub fn navigation_closest_point(&self, point: Vec2) -> Option<Vec2> {
        if !self.active { return None; }
        Some(self.clearance_collider.as_ref().unwrap_or(&self.collider)
            .closest_point(point))
    }

    fn update_hull(&mut self) {
        self.collider.update(self.pose);
        if let Some(proximity) = &mut self.proximity_collider {
            proximity.update(self.pose);
        }
        if let Some(clearance) = &mut self.clearance_collider {
            clearance.update(self.pose);
        }
    }

    fn release_world_caches(&mut self) -> u64 {
        let mut vertices = self.collider.release_world_cache();
        if let Some(proximity) = &mut self.proximity_collider {
            vertices = vertices.saturating_add(proximity.release_world_cache());
        }
        if let Some(clearance) = &mut self.clearance_collider {
            vertices = vertices.saturating_add(clearance.release_world_cache());
        }
        vertices
    }
}

/// Closest collider reached by a moving ship-sized rectangular cast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementObstacleHit {
    pub obstacle_id: i64,
    pub distance: f32,
}

const MOVEMENT_CAST_HIT_CAPACITY: usize = 16;

/// Cumulative source-sized movement-query workload. Snapshot values between
/// windows to measure how often dense obstacle casts reach Unity's hit cap.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MovementCastMeasurements {
    #[serde(default)]
    pub casts: u64,
    #[serde(default)]
    pub obstacle_grid_rebuilds: u64,
    #[serde(default)]
    pub obstacle_grid_cells_indexed: u64,
    #[serde(default)]
    pub broadphase_candidates: u64,
    #[serde(default)]
    pub narrowphase_tests: u64,
    #[serde(default)]
    pub raw_hits: u64,
    #[serde(default)]
    pub buffers_full: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PhysicsStepCounts {
    pub integrated_bodies: u64,
    /// Transformed collider vertex capacity released from retired bodies.
    #[serde(default)]
    pub retired_collider_cache_vertices_released: u64,
    /// Historical dead hull slots bypassed by the active-only integration.
    pub inactive_ship_slots_skipped: u64,
    /// Retired pooled shots skipped during physics integration and both
    /// projectile collision phases, rather than examined each fixed step.
    pub inactive_projectile_slots_skipped: u64,
    /// Additional dead slots avoided across actual ship-grid rebuilds.
    pub inactive_ship_grid_slots_skipped: u64,
    /// Historical pooled obstacle slots bypassed by integration and grids.
    pub inactive_obstacle_slots_skipped: u64,
    pub inactive_obstacle_grid_slots_skipped: u64,
    pub broadphase_candidates: u64,
    /// Populations temporarily kept outside cells because their true
    /// bounds cross the grid edge or span >64 cells (ship/obstacle phases).
    pub ship_grid_overflow_bodies: u64,
    pub obstacle_grid_overflow_bodies: u64,
    /// Actual shared-grid population rebuilds during the fixed-step
    /// measurement window, including late collision/weapon queries.
    pub ship_grid_rebuilds: u64,
    pub obstacle_grid_rebuilds: u64,
    /// Occupied cells indexed across actual population rebuilds.
    pub ship_grid_cells_indexed: u64,
    pub obstacle_grid_cells_indexed: u64,
    /// Body-plus-proximity sources sharing one broadphase query this tick.
    #[serde(default)]
    pub obstacle_contact_queries_merged: u64,
    pub narrowphase_tests: u64,
    pub trigger_enters: u64,
    pub obstacle_trigger_enters: u64,
    pub ship_obstacle_enters: u64,
    pub ship_obstacle_exits: u64,
    pub obstacle_pair_enters: u64,
    pub obstacle_pair_exits: u64,
    pub proximity_ship_enters: u64,
    pub proximity_ship_exits: u64,
    pub proximity_obstacle_enters: u64,
    pub proximity_obstacle_exits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicsError {
    InvalidBounds,
    InvalidCollider,
    DuplicateEntityId,
    ActiveProjectileSlot,
    MissingProjectileSlot,
    ActiveObstacleSlot,
    MissingObstacleSlot,
    InvalidStep,
    UnsupportedPolicyActions,
}

/// A sparse, world-local uniform spatial grid. Ship hulls span all their
/// occupied cells. All allocations are reused between ticks. Out-of-bounds
/// or very large colliders use a bounded list of exact AABBs rather than
/// entering hundreds of cells; no collider is silently dropped.
struct SpatialGrid {
    area: Aabb,
    cell_size: f32,
    width: usize,
    height: usize,
    /// Cell coordinates mapped into a reusable dense bucket pool. Only
    /// occupied cells require storage, regardless of the world's area.
    /// Hash lookups never dictate query/event order: candidates still visit
    /// cells in original row-major coordinate order.
    cell_to_bucket: HashMap<usize, usize>,
    buckets: Vec<Vec<usize>>,
    active_buckets: usize,
    /// Sorted only on demand for very wide queries. Small contact casts
    /// use direct cell lookups, while large vision circles avoid probing
    /// thousands of empty grid coordinates per observer.
    sorted_cells: Vec<(usize, usize)>,
    sorted_cells_dirty: bool,
    /// Off-grid or wide bodies still participate in contact queries, but
    /// their retained exact bounds reject unrelated far-away queries before
    /// the expensive candidate/narrowphase stages.
    overflow: Vec<(usize, Aabb)>,
    seen: Vec<u32>,
    generation: u32,
}

impl SpatialGrid {
    fn new(area: Aabb, cell_size: f32) -> Result<Self, PhysicsError> {
        let dx = area.max.x - area.min.x;
        let dy = area.max.y - area.min.y;
        if !cell_size.is_finite() || cell_size <= 0.0
            || !dx.is_finite() || !dy.is_finite() || dx <= 0.0 || dy <= 0.0
        {
            return Err(PhysicsError::InvalidBounds);
        }
        let width = (dx / cell_size).ceil() as usize;
        let height = (dy / cell_size).ceil() as usize;
        let count = width.checked_mul(height).ok_or(PhysicsError::InvalidBounds)?;
        if count == 0 || count > 1_000_000 {
            return Err(PhysicsError::InvalidBounds);
        }
        Ok(Self {
            area, cell_size, width, height,
            // Do not allocate a width*height vector table, even for the
            // first in-grid body: many parallel training worlds are sparse.
            // The pool retains only peak *occupied* bucket storage.
            cell_to_bucket: HashMap::new(),
            buckets: Vec::new(), active_buckets: 0,
            sorted_cells: Vec::new(), sorted_cells_dirty: false,
            overflow: Vec::new(),
            seen: Vec::new(), generation: 0,
        })
    }

    fn range(&self, aabb: Aabb) -> Option<(usize, usize, usize, usize)> {
        if !self.area.overlaps(aabb) {
            return None;
        }
        let cell_x = |x: f32| ((x - self.area.min.x) / self.cell_size)
            .floor().clamp(0.0, (self.width - 1) as f32) as usize;
        let cell_y = |y: f32| ((y - self.area.min.y) / self.cell_size)
            .floor().clamp(0.0, (self.height - 1) as f32) as usize;
        Some((
            cell_x(aabb.min.x), cell_x(aabb.max.x),
            cell_y(aabb.min.y), cell_y(aabb.max.y),
        ))
    }

    fn rebuild_with(&mut self, item_count: usize, item_bounds: impl FnMut(usize) -> Option<Aabb>) {
        self.rebuild_with_indices(item_count, 0..item_count, item_bounds);
    }

    /// Spatial keys remain original dense body-slot indices, but a heavily
    /// churned fleet need not inspect thousands of retired ship slots on
    /// each new shot, proximity query or fixed physics integration.
    fn rebuild_with_indices(
        &mut self, item_count: usize,
        indices: impl IntoIterator<Item = usize>,
        mut item_bounds: impl FnMut(usize) -> Option<Aabb>,
    ) {
        for bucket in self.buckets.iter_mut().take(self.active_buckets) {
            bucket.clear();
        }
        self.cell_to_bucket.clear();
        self.active_buckets = 0;
        self.sorted_cells_dirty = true;
        self.overflow.clear();
        self.seen.resize(item_count, 0);
        for ship_index in indices {
            let Some(bounds) = item_bounds(ship_index) else { continue };
            // If a hull protrudes beyond the grid, it must remain queryable
            // even by a projectile entirely outside the grid.
            if bounds.min.x < self.area.min.x || bounds.min.y < self.area.min.y
                || bounds.max.x > self.area.max.x || bounds.max.y > self.area.max.y
            {
                self.overflow.push((ship_index, bounds));
                continue;
            }
            if let Some((min_x, max_x, min_y, max_y)) = self.range(bounds) {
                // Large authored borders/polygons otherwise write into a
                // large fraction of every grid cell on EVERY physics tick.
                // Query these few bodies by cached exact AABB instead.
                // No broadphase false negatives: overflow candidates are
                // filtered against every querying collider's true AABB.
                let columns = max_x - min_x + 1;
                let rows = max_y - min_y + 1;
                if columns.saturating_mul(rows) > 64 {
                    self.overflow.push((ship_index, bounds));
                    continue;
                }
                // The first occupied cell obtains one reusable bucket.
                for y in min_y..=max_y {
                    for x in min_x..=max_x {
                        let index = y * self.width + x;
                        let bucket = match self.cell_to_bucket.entry(index) {
                            Entry::Occupied(entry) => *entry.get(),
                            Entry::Vacant(entry) => {
                                let bucket = self.active_buckets;
                                self.active_buckets += 1;
                                if bucket == self.buckets.len() {
                                    self.buckets.push(Vec::new());
                                }
                                entry.insert(bucket);
                                bucket
                            }
                        };
                        self.buckets[bucket].push(ship_index);
                    }
                }
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.active_buckets == 0 && self.overflow.is_empty()
    }

    fn candidates(&mut self, bounds: Aabb, output: &mut Vec<usize>) {
        output.clear();
        if self.is_empty() { return; }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.seen.fill(0);
            self.generation = 1;
        }
        for &(ship_index, item_bounds) in &self.overflow {
            if !bounds.overlaps(item_bounds) { continue; }
            self.seen[ship_index] = self.generation;
            output.push(ship_index);
        }
        if self.active_buckets == 0 { return; }
        let Some((min_x, max_x, min_y, max_y)) = self.range(bounds)
            else { return };
        let query_cells = (max_x - min_x + 1)
            .saturating_mul(max_y - min_y + 1);
        // Wide queries (e.g. faction sight over a large empty arena) must
        // not spend O(arena cells) hashing positions that have no occupants.
        // Sort on first use after a rebuild and retain the scratch buffer.
        // Both paths traverse cells in the original row-major order.
        let use_sparse_scan = query_cells >
            self.active_buckets.saturating_mul(8);
        if use_sparse_scan && self.sorted_cells_dirty {
            self.sorted_cells.clear();
            self.sorted_cells.extend(self.cell_to_bucket.iter()
                .map(|(&cell, &bucket)| (cell, bucket)));
            self.sorted_cells.sort_unstable_by_key(|&(cell, _)| cell);
            self.sorted_cells_dirty = false;
        }
        let generation = self.generation;
        // Explicit disjoint borrows allow the ordered cell table and
        // lookup map to be read while only the generation marks mutate.
        let seen = &mut self.seen;
        let buckets = &self.buckets;
        let mut append_bucket = |bucket: usize| {
            for &ship_index in &buckets[bucket] {
                if seen[ship_index] != generation {
                    seen[ship_index] = generation;
                    output.push(ship_index);
                }
            }
        };
        if use_sparse_scan {
            for &(cell, bucket) in &self.sorted_cells {
                let y = cell / self.width;
                let x = cell % self.width;
                if (min_y..=max_y).contains(&y) &&
                    (min_x..=max_x).contains(&x)
                {
                    append_bucket(bucket);
                }
            }
        } else {
            for y in min_y..=max_y {
                for x in min_x..=max_x {
                    if let Some(&bucket) = self.cell_to_bucket.get(&(y * self.width + x)) {
                        append_bucket(bucket);
                    }
                }
            }
        }
    }
}

/// Work performed by an on-demand exact ship-hull contact query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShipHullOverlap {
    Ineligible,
    RejectedByDistance,
    ExactMiss,
    Contact,
}

/// The spatial grid is reused for both physical populations, never duplicated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GridContents { Stale, Ships, Obstacles, VisionObstacles }

/// The physical world's persistent fixed-tick state. The canonical ship,
/// projectile and obstacle slots (including retired bodies) keep their
/// original indices; overlap history retains trigger enter/exit continuity.
/// The reusable spatial grid is derived, never authoritative or serialized.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KinematicPhysicsCheckpoint {
    schema_version: u32,
    area: Aabb,
    cell_size: f32,
    ships: Vec<ShipBody>,
    active_ship_indices: Vec<usize>,
    projectiles: Vec<ProjectileBody>,
    active_projectile_indices: Vec<usize>,
    obstacles: Vec<ObstacleBody>,
    active_obstacle_indices: Vec<usize>,
    #[serde(default)]
    pending_retired_collider_cache_vertices: u64,
    ship_hulls_dirty: bool,
    obstacle_hulls_dirty: bool,
    overlaps_previous: Vec<TriggerEnter>,
    overlaps_current: Vec<TriggerEnter>,
    entries: Vec<TriggerEnter>,
    obstacle_overlaps_previous: Vec<ObstacleTriggerEnter>,
    obstacle_overlaps_current: Vec<ObstacleTriggerEnter>,
    obstacle_entries: Vec<ObstacleTriggerEnter>,
    ship_obstacle_previous: Vec<ShipObstacleContact>,
    ship_obstacle_current: Vec<ShipObstacleContact>,
    ship_obstacle_enters: Vec<ShipObstacleContact>,
    ship_obstacle_exits: Vec<ShipObstacleContact>,
    obstacle_pairs_previous: Vec<ObstaclePairContact>,
    obstacle_pairs_current: Vec<ObstaclePairContact>,
    obstacle_pair_enters: Vec<ObstaclePairContact>,
    obstacle_pair_exits: Vec<ObstaclePairContact>,
    proximity_ship_previous: Vec<ShipObstacleContact>,
    proximity_ship_current: Vec<ShipObstacleContact>,
    proximity_ship_enters: Vec<ShipObstacleContact>,
    proximity_ship_exits: Vec<ShipObstacleContact>,
    proximity_obstacle_previous: Vec<ObstacleProximityContact>,
    proximity_obstacle_current: Vec<ObstacleProximityContact>,
    proximity_obstacle_enters: Vec<ObstacleProximityContact>,
    proximity_obstacle_exits: Vec<ObstacleProximityContact>,
    counts: PhysicsStepCounts,
    #[serde(default)]
    movement_cast_measurements: MovementCastMeasurements,
}

/// The same physical scene type will be owned by graphical and headless
/// worlds. The caller supplies authored movement velocities and consumes
/// trigger entries; no PPO/Unity/rendering dependency is present.
pub struct KinematicPhysics {
    ships: Vec<ShipBody>,
    // Stable original slot order (not swap-removal): a dead Queen minion
    // never costs another integration or ship-grid candidate scan. Body
    // indices continue to identify the canonical original physics slots.
    active_ship_indices: Vec<usize>,
    projectiles: Vec<ProjectileBody>,
    /// Sorted original slots of living projectiles. Recycled shots retain
    /// their physical slot, but never force integration/contact walks over
    /// historical peak allocations.
    active_projectile_indices: Vec<usize>,
    obstacles: Vec<ObstacleBody>,
    /// Sorted physical obstacle slots, including reused pooled asteroids.
    /// Never holds a second copy of any collider or source entity.
    active_obstacle_indices: Vec<usize>,
    pending_retired_collider_cache_vertices: u64,
    grid: SpatialGrid,
    /// One spatial grid, rebound lazily between ship and obstacle indices.
    /// Explicit ownership prevents treating an invalidated grid as obstacles.
    grid_contents: GridContents,
    /// Mutable ship access can invalidate hull poses even while the shared
    /// grid currently contains obstacles. Keep that pending geometry change
    /// independent of which population owns the grid.
    ship_hulls_dirty: bool,
    /// Separate obstacle mutation from grid population ownership, just
    /// as for mutable ship geometry.
    obstacle_hulls_dirty: bool,
    candidates: Vec<usize>,
    overlaps_previous: Vec<TriggerEnter>,
    overlaps_current: Vec<TriggerEnter>,
    entries: Vec<TriggerEnter>,
    obstacle_overlaps_previous: Vec<ObstacleTriggerEnter>,
    obstacle_overlaps_current: Vec<ObstacleTriggerEnter>,
    obstacle_entries: Vec<ObstacleTriggerEnter>,
    ship_obstacle_previous: Vec<ShipObstacleContact>,
    ship_obstacle_current: Vec<ShipObstacleContact>,
    ship_obstacle_enters: Vec<ShipObstacleContact>,
    ship_obstacle_exits: Vec<ShipObstacleContact>,
    obstacle_pairs_previous: Vec<ObstaclePairContact>,
    obstacle_pairs_current: Vec<ObstaclePairContact>,
    obstacle_pair_enters: Vec<ObstaclePairContact>,
    obstacle_pair_exits: Vec<ObstaclePairContact>,
    proximity_ship_previous: Vec<ShipObstacleContact>,
    proximity_ship_current: Vec<ShipObstacleContact>,
    proximity_ship_enters: Vec<ShipObstacleContact>,
    proximity_ship_exits: Vec<ShipObstacleContact>,
    proximity_obstacle_previous: Vec<ObstacleProximityContact>,
    proximity_obstacle_current: Vec<ObstacleProximityContact>,
    proximity_obstacle_enters: Vec<ObstacleProximityContact>,
    proximity_obstacle_exits: Vec<ObstacleProximityContact>,
    counts: PhysicsStepCounts,
    movement_cast_measurements: MovementCastMeasurements,
    /// Reused candidate storage for source-sized BoxCast queries.
    movement_obstacle_candidates: Vec<usize>,
}

impl KinematicPhysics {
    /// Infrequent persistence only: no heap copy or serde operation is
    /// performed during a physics step unless the caller requests a save.
    pub fn checkpoint(&self) -> KinematicPhysicsCheckpoint {
        KinematicPhysicsCheckpoint {
            schema_version: 1,
            area: self.grid.area,
            cell_size: self.grid.cell_size,
            ships: self.ships.clone(),
            active_ship_indices: self.active_ship_indices.clone(),
            projectiles: self.projectiles.clone(),
            active_projectile_indices: self.active_projectile_indices.clone(),
            obstacles: self.obstacles.clone(),
            active_obstacle_indices: self.active_obstacle_indices.clone(),
            pending_retired_collider_cache_vertices:
                self.pending_retired_collider_cache_vertices,
            ship_hulls_dirty: self.ship_hulls_dirty,
            obstacle_hulls_dirty: self.obstacle_hulls_dirty,
            overlaps_previous: self.overlaps_previous.clone(),
            overlaps_current: self.overlaps_current.clone(),
            entries: self.entries.clone(),
            obstacle_overlaps_previous: self.obstacle_overlaps_previous.clone(),
            obstacle_overlaps_current: self.obstacle_overlaps_current.clone(),
            obstacle_entries: self.obstacle_entries.clone(),
            ship_obstacle_previous: self.ship_obstacle_previous.clone(),
            ship_obstacle_current: self.ship_obstacle_current.clone(),
            ship_obstacle_enters: self.ship_obstacle_enters.clone(),
            ship_obstacle_exits: self.ship_obstacle_exits.clone(),
            obstacle_pairs_previous: self.obstacle_pairs_previous.clone(),
            obstacle_pairs_current: self.obstacle_pairs_current.clone(),
            obstacle_pair_enters: self.obstacle_pair_enters.clone(),
            obstacle_pair_exits: self.obstacle_pair_exits.clone(),
            proximity_ship_previous: self.proximity_ship_previous.clone(),
            proximity_ship_current: self.proximity_ship_current.clone(),
            proximity_ship_enters: self.proximity_ship_enters.clone(),
            proximity_ship_exits: self.proximity_ship_exits.clone(),
            proximity_obstacle_previous: self.proximity_obstacle_previous.clone(),
            proximity_obstacle_current: self.proximity_obstacle_current.clone(),
            proximity_obstacle_enters: self.proximity_obstacle_enters.clone(),
            proximity_obstacle_exits: self.proximity_obstacle_exits.clone(),
            counts: self.counts,
            movement_cast_measurements: self.movement_cast_measurements,
        }
    }

    /// Replace physical state only after verifying the existing authored
    /// world's grid geometry and ALL active-slot rosters. The caller must
    /// restore the enclosing CombatWorld/Level command state at this same
    /// fixed-step boundary; this method is not a stand-alone game resume.
    pub fn restore_checkpoint(
        &mut self, snapshot: KinematicPhysicsCheckpoint,
    ) -> Result<(), PhysicsError> {
        fn slots_match<T>(indices: &[usize], bodies: &[T], active: impl Fn(&T) -> bool) -> bool {
            let mut cursor = 0;
            for (index, body) in bodies.iter().enumerate() {
                if active(body) {
                    if indices.get(cursor) != Some(&index) {
                        return false;
                    }
                    cursor += 1;
                }
            }
            cursor == indices.len()
        }
        if snapshot.schema_version != 1 ||
            snapshot.area.min.x.to_bits() != self.grid.area.min.x.to_bits() ||
            snapshot.area.min.y.to_bits() != self.grid.area.min.y.to_bits() ||
            snapshot.area.max.x.to_bits() != self.grid.area.max.x.to_bits() ||
            snapshot.area.max.y.to_bits() != self.grid.area.max.y.to_bits() ||
            snapshot.cell_size.to_bits() != self.grid.cell_size.to_bits() ||
            !slots_match(&snapshot.active_ship_indices, &snapshot.ships, |body| body.active) ||
            !slots_match(&snapshot.active_projectile_indices, &snapshot.projectiles, |body| body.active) ||
            !slots_match(&snapshot.active_obstacle_indices, &snapshot.obstacles, |body| body.active)
        {
            return Err(PhysicsError::InvalidBounds);
        }
        // Validate the three physical populations without constructing a
        // second collider engine or changing the live world on failure.
        // KinematicPhysics admits separate identity namespaces for ships,
        // projectiles and obstacles. CombatWorld may impose a stronger
        // global allocator, but this shared physical owner must not invent
        // that restriction when restoring valid standalone physics worlds.
        let mut ids = std::collections::HashSet::new();
        let ships_valid = snapshot.ships.iter().all(|body|
            ids.insert(body.id) && body.layer < 32 &&
            body.motion.position.is_finite() &&
            body.motion.rotation_degrees.is_finite() &&
            body.collider.shape.valid() &&
            body.healing_zone.as_ref().is_none_or(|zone| zone.shape.valid()) &&
            body.warp_zone.as_ref().is_none_or(|zone| zone.shape.valid()));
        ids.clear();
        let projectiles_valid = snapshot.projectiles.iter().all(|body|
            ids.insert(body.id) && body.layer < 32 &&
            body.motion.position.is_finite() &&
            body.rotation_degrees.is_finite() &&
            body.collider.as_ref().is_none_or(|collider| collider.shape.valid()));
        ids.clear();
        let obstacles_valid = snapshot.obstacles.iter().all(|body|
            ids.insert(body.id) && body.layer < 32 &&
            body.pose.position.is_finite() &&
            body.pose.rotation_degrees.is_finite() &&
            body.linear_velocity.is_finite() &&
            body.angular_velocity_degrees.is_finite() &&
            body.collider.shape.valid() &&
            body.proximity_collider.as_ref().is_none_or(|zone| zone.shape.valid()) &&
            body.clearance_collider.as_ref().is_none_or(|zone| zone.shape.valid()));
        if !(ships_valid && projectiles_valid && obstacles_valid) {
            return Err(PhysicsError::InvalidCollider);
        }
        // Contact transition logic consumes sorted, unique prior pairs.
        // Deserializing an unordered history could create false trigger
        // entries/exits and therefore change actual gameplay damage and
        // attribution on the first resumed tick.
        fn ordered_unique<T: Ord>(items: &[T]) -> bool {
            items.windows(2).all(|pair| pair[0] < pair[1])
        }
        if !ordered_unique(&snapshot.overlaps_previous) ||
            !ordered_unique(&snapshot.obstacle_overlaps_previous) ||
            !ordered_unique(&snapshot.ship_obstacle_previous) ||
            !ordered_unique(&snapshot.obstacle_pairs_previous) ||
            !ordered_unique(&snapshot.proximity_ship_previous) ||
            !ordered_unique(&snapshot.proximity_obstacle_previous)
        {
            return Err(PhysicsError::InvalidCollider);
        }
        // Reconstruct ONLY derived geometry, including child triggers, from
        // the SAME saved shapes and motions. Collider caches must never be
        // accepted as a second source of physical truth. Retained contact
        // history is not recalculated or discarded.
        let mut ships = snapshot.ships;
        let mut projectiles = snapshot.projectiles;
        let mut obstacles = snapshot.obstacles;
        for body in &mut ships {
            if body.active {
                body.update_hull();
            } else {
                body.release_world_caches();
            }
        }
        for body in &mut projectiles {
            if body.active {
                body.update_hull();
            } else {
                body.release_world_cache();
            }
        }
        for body in &mut obstacles {
            if body.active {
                body.update_hull();
            } else {
                body.release_world_caches();
            }
        }
        self.ships = ships;
        self.active_ship_indices = snapshot.active_ship_indices;
        self.projectiles = projectiles;
        self.active_projectile_indices = snapshot.active_projectile_indices;
        self.obstacles = obstacles;
        self.active_obstacle_indices = snapshot.active_obstacle_indices;
        self.pending_retired_collider_cache_vertices =
            snapshot.pending_retired_collider_cache_vertices;
        self.ship_hulls_dirty = snapshot.ship_hulls_dirty;
        self.obstacle_hulls_dirty = snapshot.obstacle_hulls_dirty;
        self.overlaps_previous = snapshot.overlaps_previous;
        self.overlaps_current = snapshot.overlaps_current;
        self.entries = snapshot.entries;
        self.obstacle_overlaps_previous = snapshot.obstacle_overlaps_previous;
        self.obstacle_overlaps_current = snapshot.obstacle_overlaps_current;
        self.obstacle_entries = snapshot.obstacle_entries;
        self.ship_obstacle_previous = snapshot.ship_obstacle_previous;
        self.ship_obstacle_current = snapshot.ship_obstacle_current;
        self.ship_obstacle_enters = snapshot.ship_obstacle_enters;
        self.ship_obstacle_exits = snapshot.ship_obstacle_exits;
        self.obstacle_pairs_previous = snapshot.obstacle_pairs_previous;
        self.obstacle_pairs_current = snapshot.obstacle_pairs_current;
        self.obstacle_pair_enters = snapshot.obstacle_pair_enters;
        self.obstacle_pair_exits = snapshot.obstacle_pair_exits;
        self.proximity_ship_previous = snapshot.proximity_ship_previous;
        self.proximity_ship_current = snapshot.proximity_ship_current;
        self.proximity_ship_enters = snapshot.proximity_ship_enters;
        self.proximity_ship_exits = snapshot.proximity_ship_exits;
        self.proximity_obstacle_previous = snapshot.proximity_obstacle_previous;
        self.proximity_obstacle_current = snapshot.proximity_obstacle_current;
        self.proximity_obstacle_enters = snapshot.proximity_obstacle_enters;
        self.proximity_obstacle_exits = snapshot.proximity_obstacle_exits;
        self.counts = snapshot.counts;
        self.movement_cast_measurements = snapshot.movement_cast_measurements;
        // Cache/buckets are reconstructible from these authoritative bodies
        // and retain NO mutable contact history. Force one lazy rebuild.
        self.grid_contents = GridContents::Stale;
        // The next sparse-grid rebuild reuses bucket storage. Clear every
        // retained bucket BEFORE resetting the active count, otherwise
        // previously occupied buckets can leak old slot indices into the
        // first post-restore collision/vision query.
        for bucket in &mut self.grid.buckets {
            bucket.clear();
        }
        self.grid.cell_to_bucket.clear();
        self.grid.active_buckets = 0;
        self.grid.sorted_cells.clear();
        self.grid.sorted_cells_dirty = false;
        self.grid.overflow.clear();
        self.grid.generation = 0;
        self.grid.seen.clear();
        self.candidates.clear();
        Ok(())
    }

    /// Validate and build the physical part of a larger CombatWorld restore
    /// without altering any live entity or overlap history if it is invalid.
    /// The caller must commit ALL gameplay owner states at one boundary.
    pub(crate) fn restored_for_same_geometry(
        &self, snapshot: KinematicPhysicsCheckpoint,
    ) -> Result<Self, PhysicsError> {
        let mut prepared = Self::new(self.grid.area, self.grid.cell_size)?;
        prepared.restore_checkpoint(snapshot)?;
        Ok(prepared)
    }

    pub fn new(area: Aabb, cell_size: f32) -> Result<Self, PhysicsError> {
        Ok(Self {
            ships: Vec::new(),
            active_ship_indices: Vec::new(),
            projectiles: Vec::new(),
            active_projectile_indices: Vec::new(),
            obstacles: Vec::new(),
            active_obstacle_indices: Vec::new(),
            pending_retired_collider_cache_vertices: 0,
            grid: SpatialGrid::new(area, cell_size)?,
            grid_contents: GridContents::Stale,
            ship_hulls_dirty: false,
            obstacle_hulls_dirty: false,
            candidates: Vec::new(),
            overlaps_previous: Vec::new(),
            overlaps_current: Vec::new(),
            entries: Vec::new(),
            obstacle_overlaps_previous: Vec::new(),
            obstacle_overlaps_current: Vec::new(),
            obstacle_entries: Vec::new(),
            ship_obstacle_previous: Vec::new(),
            ship_obstacle_current: Vec::new(),
            ship_obstacle_enters: Vec::new(),
            ship_obstacle_exits: Vec::new(),
            obstacle_pairs_previous: Vec::new(),
            obstacle_pairs_current: Vec::new(),
            obstacle_pair_enters: Vec::new(),
            obstacle_pair_exits: Vec::new(),
            proximity_ship_previous: Vec::new(),
            proximity_ship_current: Vec::new(),
            proximity_ship_enters: Vec::new(),
            proximity_ship_exits: Vec::new(),
            proximity_obstacle_previous: Vec::new(),
            proximity_obstacle_current: Vec::new(),
            proximity_obstacle_enters: Vec::new(),
            proximity_obstacle_exits: Vec::new(),
            counts: PhysicsStepCounts::default(),
            movement_cast_measurements: MovementCastMeasurements::default(),
            movement_obstacle_candidates: Vec::new(),
        })
    }

    /// Exact vision queries own only the corresponding collider's cached
    /// pose. The public ships_mut/obstacles_mut accessors conservatively
    /// invalidate the whole spatial index because arbitrary callers can
    /// move bodies. Sight queries do not move bodies or change their shapes,
    /// so they must not evict the index between consecutive observers.
    /// A changed pose is still refreshed by the existing body query.
    pub(crate) fn ship_vision_proximity(
        &mut self, index: usize, origin: Vec2, range_squared: f32,
    ) -> VisionProximity {
        self.ships[index].vision_proximity(origin, range_squared)
    }

    pub(crate) fn obstacle_vision_proximity(
        &mut self, index: usize, origin: Vec2, range_squared: f32,
    ) -> VisionProximity {
        self.obstacles[index].vision_proximity(origin, range_squared)
    }

    pub(crate) fn map_object_vision_proximity(
        &mut self, index: usize, origin: Vec2, range_squared: f32,
    ) -> VisionProximity {
        self.obstacles[index].vision_proximity_primary(origin, range_squared)
    }

    /// Cached equivalent of Collider2D.IsTouching between a ship's
    /// authored hull and an obstacle's primary collider. The fixed-step
    /// physics update maintains these poses; no geometry is allocated or
    /// reconstructed for every mining action-mask check.
    pub fn ship_obstacle_hulls_touch(&self, ship: usize, obstacle: usize) -> bool {
        let Some(ship) = self.ships.get(ship) else { return false; };
        let Some(obstacle) = self.obstacles.get(obstacle) else { return false; };
        ship.active && obstacle.active &&
            ship.collider.overlaps(&obstacle.collider)
    }

    /// Reject distant hull pairs before any polygon transform. A close
    /// candidate always uses the original exact authored geometry.
    pub fn ship_hulls_overlap_detailed(
        &mut self, a: usize, b: usize, collisions: &CollisionMatrix,
    ) -> ShipHullOverlap {
        if a == b || a >= self.ships.len() || b >= self.ships.len() ||
            !self.ships[a].active || !self.ships[b].active ||
            !collisions.allows(self.ships[a].layer, self.ships[b].layer) {
            return ShipHullOverlap::Ineligible;
        }
        let distance_limit =
            self.ships[a].hull_radius_bound + self.ships[b].hull_radius_bound;
        if (self.ships[a].motion.position - self.ships[b].motion.position)
            .length_squared() > distance_limit * distance_limit {
            return ShipHullOverlap::RejectedByDistance;
        }
        // Read the current poses even if the most recent physics step
        // predates a ship's spawn or motion change.
        self.ships[a].update_hull();
        self.ships[b].update_hull();
        if self.ships[a].collider.overlaps(&self.ships[b].collider) {
            ShipHullOverlap::Contact
        } else {
            ShipHullOverlap::ExactMiss
        }
    }

    pub fn ship_hulls_overlap(
        &mut self, a: usize, b: usize, collisions: &CollisionMatrix,
    ) -> bool {
        self.ship_hulls_overlap_detailed(a, b, collisions) ==
            ShipHullOverlap::Contact
    }

    /// Reuse the one shared grid, refreshing ship hulls only when the
    /// authoritative mutable ship API could have changed their geometry.
    /// Switching to an obstacle grid does not consume that pending work.
    fn ensure_ship_grid(&mut self) -> bool {
        if self.grid_contents == GridContents::Ships && !self.ship_hulls_dirty {
            return false;
        }
        if self.ship_hulls_dirty {
            for &index in &self.active_ship_indices {
                let ship = &mut self.ships[index];
                if ship.active { ship.update_hull(); }
            }
            self.ship_hulls_dirty = false;
        }
        self.grid.rebuild_with_indices(
            self.ships.len(), self.active_ship_indices.iter().copied(),
            |index| {
                let ship = &self.ships[index];
                if ship.active { ship.collider.bounds } else { None }
            },
        );
        self.counts.ship_grid_rebuilds += 1;
        self.counts.inactive_ship_grid_slots_skipped +=
            (self.ships.len() - self.active_ship_indices.len()) as u64;
        self.counts.ship_grid_cells_indexed += self.grid.active_buckets as u64;
        self.grid_contents = GridContents::Ships;
        true
    }

    /// Rebind the one shared spatial grid to primary obstacle hulls, or to
    /// primary-plus-clearance bounds for source vision. Mutable obstacle
    /// access invalidates the cached hulls independently of grid ownership.
    fn ensure_obstacle_grid(&mut self, include_clearance: bool) -> bool {
        let contents = if include_clearance {
            GridContents::VisionObstacles
        } else {
            GridContents::Obstacles
        };
        if self.grid_contents == contents && !self.obstacle_hulls_dirty {
            return false;
        }
        if self.obstacle_hulls_dirty {
            for &index in &self.active_obstacle_indices {
                let obstacle = &mut self.obstacles[index];
                if obstacle.active { obstacle.update_hull(); }
            }
            self.obstacle_hulls_dirty = false;
        }
        self.grid.rebuild_with_indices(
            self.obstacles.len(), self.active_obstacle_indices.iter().copied(),
            |index| {
                let obstacle = &self.obstacles[index];
                if !obstacle.active { return None; }
                if include_clearance { obstacle.vision_bounds() }
                else { obstacle.collider.bounds }
            },
        );
        self.counts.obstacle_grid_rebuilds += 1;
        self.counts.inactive_obstacle_grid_slots_skipped +=
            (self.obstacles.len() - self.active_obstacle_indices.len()) as u64;
        self.counts.obstacle_grid_cells_indexed += self.grid.active_buckets as u64;
        self.grid_contents = contents;
        true
    }

    /// Ship contacts use the real current ship grid, not the last
    /// obstacle query's grid. A tick with active obstacles leaves their
    /// grid after physics.step; an obstacle-free tick preserves the ship
    /// grid and avoids an unnecessary rebuild.
    /// Lazily rebuild once on the first active Barge query if necessary,
    /// then reuse it for all other Barges. With no Barge this costs zero.
    ///
    /// Returns true only when a ship-grid rebuild was required, so the
    /// gameplay profiler can compare actual rebuild overhead with saved
    /// narrowphase collision checks. Output is caller-reused.
    pub fn ship_contact_candidates(
        &mut self, index: usize, output: &mut Vec<usize>,
    ) -> bool {
        output.clear();
        let Some(ship) = self.ships.get(index) else { return false };
        if !ship.active { return false; }
        let rebuilt = self.ensure_ship_grid();
        let Some(bounds) = self.ships[index].collider.bounds else {
            return rebuilt;
        };
        self.grid.candidates(bounds, output);
        output.sort_unstable();
        rebuilt
    }

    /// Post-physics weapon range queries reuse the ship grid with Barge contact
    /// queries. Rebuild lazily once, preserve overflow hulls, reuse caller storage.
    pub(crate) fn circle_ship_contact_candidates(&mut self, center: Vec2, radius: f32,
        output: &mut Vec<usize>,
    ) -> bool {
        let rebuilt = self.ensure_ship_grid();
        self.grid.candidates(Aabb { min: center - Vec2::new(radius, radius),
            max: center + Vec2::new(radius, radius) }, output);
        rebuilt
    }

    /// Query MapObject range circles against the SAME obstacle grid used by
    /// projectile collisions. Active-obstacle ticks leave that grid in place;
    /// obstacle-free ticks preserve the ship grid and rebuild only if an
    /// actual obstacle query is made. Dynamic insertions invalidate it.
    pub(crate) fn circle_obstacle_contact_candidates(
        &mut self, center: Vec2, radius: f32, output: &mut Vec<usize>,
    ) -> bool {
        let rebuilt = self.ensure_obstacle_grid(false);
        self.grid.candidates(Aabb {
            min: center - Vec2::new(radius, radius),
            max: center + Vec2::new(radius, radius),
        }, output);
        rebuilt
    }

    /// One shared grid, rebound once for an entire faction-vision prepass.
    /// Unlike ordinary obstacle contacts, include clearance-mapping hulls;
    /// otherwise a sight circle could miss an obstacle whose source
    /// clearance collider extends beyond its primary physical hull.
    /// Call for all active observers BEFORE making ship grid queries.
    pub(crate) fn circle_obstacle_vision_candidates(
        &mut self, center: Vec2, radius: f32, output: &mut Vec<usize>,
    ) -> bool {
        let rebuilt = self.ensure_obstacle_grid(true);
        self.grid.candidates(Aabb {
            min: center - Vec2::new(radius, radius),
            max: center + Vec2::new(radius, radius),
        }, output);
        rebuilt
    }

    pub(crate) fn ship_primary_overlaps_circle(&self, index: usize, center: Vec2, radius: f32) -> bool {
        self.ships.get(index).is_some_and(|ship| ship.active && ship.collider.overlaps_circle(center, radius))
    }

    /// On-demand queries use the shared ship grid. Mutation through
    /// ships_mut invalidates it so the same canonical hull refresh applies
    /// before a between-tick contact check.
    pub fn current_ship_contact_candidates(
        &mut self, index: usize, output: &mut Vec<usize>,
    ) -> bool {
        self.ship_contact_candidates(index, output)
    }

    /// Source RlProjectileNearMissTelemetry.Travel broadphase:
    /// sweep the real projectile's collider bounds from its last pose
    /// to its present pose, padded by the authored 2-unit near distance.
    /// This uses the same ship grid as physical contacts and Barge charges.
    /// Output is caller-owned and reused across every shot and tick.
    pub fn projectile_near_candidates(
        &mut self, shot_index: usize, dt: f32, near_distance: f32,
        output: &mut Vec<usize>,
    ) -> bool {
        output.clear();
        let Some(shot) = self.projectiles.get(shot_index) else {
            return false;
        };
        if !shot.active { return false; }
        let Some(bounds) = shot.collider.as_ref()
            .and_then(|collider| collider.bounds) else { return false };
        let position = shot.motion.position;
        let previous = if shot.has_body {
            position - shot.motion.velocity * dt
        } else { position };
        let half_width = (bounds.max.x - bounds.min.x) * 0.5;
        let half_height = (bounds.max.y - bounds.min.y) * 0.5;
        let sweep = Aabb {
            min: Vec2::new(
                bounds.min.x.min(previous.x - half_width) - near_distance,
                bounds.min.y.min(previous.y - half_height) - near_distance,
            ),
            max: Vec2::new(
                bounds.max.x.max(previous.x + half_width) + near_distance,
                bounds.max.y.max(previous.y + half_height) + near_distance,
            ),
        };
        let rebuilt = self.ensure_ship_grid();
        self.grid.candidates(sweep, output);
        output.sort_unstable();
        output.dedup();
        rebuilt
    }

    /// Source swept centerline with Collider2D.ClosestPoint and shot
    /// collider-radius padding. A second current-collider check catches
    /// near stationary beams and non-circular shot shapes. All hulls are
    /// the real imported transformed physics shapes, not sprite AABBs.
    pub fn projectile_passed_near_ship(
        &self, shot_index: usize, ship_index: usize,
        dt: f32, near_distance: f32,
    ) -> bool {
        let Some(shot) = self.projectiles.get(shot_index) else {
            return false;
        };
        let Some(ship) = self.ships.get(ship_index) else {
            return false;
        };
        if !shot.active || !ship.active { return false; }
        let (Some(projectile), Some(bounds), Some(enemy_bounds)) = (
            shot.collider.as_ref(),
            shot.collider.as_ref().and_then(|c| c.bounds),
            ship.collider.bounds,
        ) else { return false };
        let end = shot.motion.position;
        let start = if shot.has_body {
            end - shot.motion.velocity * dt
        } else { end };
        let travel = end - start;
        let squared = travel.length_squared();
        let center = Vec2::new(
            (enemy_bounds.min.x + enemy_bounds.max.x) * 0.5,
            (enemy_bounds.min.y + enemy_bounds.max.y) * 0.5,
        );
        let t = if squared > 0.000001 {
            let delta = center - start;
            ((delta.x * travel.x + delta.y * travel.y) / squared)
                .clamp(0.0, 1.0)
        } else { 0.0 };
        let closest_pass = start + travel * t;
        let hull = ship.collider.closest_point(closest_pass);
        let radius = ((bounds.max.x - bounds.min.x) * 0.5)
            .min((bounds.max.y - bounds.min.y) * 0.5);
        let threshold = near_distance + radius;
        if (closest_pass - hull).length_squared() <= threshold * threshold {
            return true;
        }
        // Unity's second condition is Collider2D.Distance <= 2.
        // This is the actual nonnegative minimum distance between the
        // imported transformed shapes, rather than just a center probe.
        projectile.separation_squared(&ship.collider)
            <= near_distance * near_distance
    }

    pub fn ships(&self) -> &[ShipBody] { &self.ships }

    pub fn active_ship_indices(&self) -> &[usize] { &self.active_ship_indices }

    /// Mutable active-ship stream for the shared world movement pass. Keep
    /// the original append-only index ordering of the dense array, while
    /// avoiding inactive historic ships in every fixed simulation frame.
    pub fn active_ships_mut(&mut self) -> (&[usize], &mut [ShipBody]) {
        self.ship_hulls_dirty = true;
        if self.grid_contents == GridContents::Ships {
            self.grid_contents = GridContents::Stale;
        }
        (&self.active_ship_indices, &mut self.ships)
    }

    /// Read-only Selection Box query against cached authored hulls. Build
    /// one exact box collider, reuse existing narrowphase, allocate no copy
    /// of the ship roster and do not feed UI selection into contact events.
    pub fn ship_ids_overlapping_box(&self, bounds: Aabb)
        -> Result<impl Iterator<Item = i64> + '_, PhysicsError>
    {
        Ok(self.ship_slots_overlapping_box(bounds, self.active_ship_indices.iter().copied())?
            .map(move |index| self.ships[index].id))
    }

    /// Use the same exact hull query for a caller's eligible physical slots.
    pub(crate) fn ship_slots_overlapping_box<'a>(
        &'a self, bounds: Aabb, candidates: impl Iterator<Item = usize> + 'a,
    ) -> Result<impl Iterator<Item = usize> + 'a, PhysicsError> {
        let query = Self::box_query(bounds)?;
        Ok(candidates.filter(move |&index| {
            let ship = &self.ships[index];
            let pose = Pose { position: ship.motion.position,
                rotation_degrees: ship.motion.rotation_degrees };
            ship.active && ship.collider.overlaps_at_pose(&query, pose)
        }))
    }

    /// Source CheckClickCollision also recognizes a Beehive's child healing
    /// collider. Preserve that input area without enlarging its combat hull.
    pub fn input_ship_ids_overlapping_box(&self, bounds: Aabb)
        -> Result<impl Iterator<Item = i64> + '_, PhysicsError>
    {
        let query = Self::box_query(bounds)?;
        Ok(self.active_ship_indices.iter().filter_map(move |&index| {
            let ship = &self.ships[index];
            if !ship.active { return None; }
            let pose = Pose { position: ship.motion.position,
                rotation_degrees: ship.motion.rotation_degrees };
            (ship.collider.overlaps_at_pose(&query, pose) ||
                ship.healing_zone.as_ref().is_some_and(|zone|
                    zone.overlaps_at_pose(&query, pose)))
                .then_some(ship.id)
        }))
    }

    /// Registered primary obstacle linecast, including exact circle, rotated
    /// box and concave polygon geometry. Navigation-only mapping colliders are
    /// deliberately not substituted for the physical hull.
    pub fn primary_obstacle_linecast(&self, start: Vec2, end: Vec2, layer_mask: u32)
        -> Result<bool, PhysicsError>
    {
        if !start.is_finite() || !end.is_finite() { return Err(PhysicsError::InvalidCollider); }
        let bounds = Aabb { min: Vec2::new(start.x.min(end.x), start.y.min(end.y)),
            max: Vec2::new(start.x.max(end.x), start.y.max(end.y)) };
        Ok(self.active_obstacle_indices.iter().any(|&index| {
            let body = &self.obstacles[index];
            if !body.active || body.layer >= 32 || layer_mask & (1u32 << body.layer) == 0 { return false; }
            if body.collider.cached_pose == Some(body.pose) &&
                body.collider.bounds.is_some_and(|hull| !hull.overlaps(bounds)) { return false; }
            body.shape().overlaps_local_segment(body.pose.inverse_transform_point(start),
                body.pose.inverse_transform_point(end))
        }))
    }

    /// Any mutable access can change ship positions or hull geometry.
    /// Do not invalidate a currently valid obstacle grid for a ship-only
    /// mutation; defer hull refresh until a ship-grid query actually occurs.
    pub fn ships_mut(&mut self) -> &mut [ShipBody] {
        self.ship_hulls_dirty = true;
        if self.grid_contents == GridContents::Ships {
            self.grid_contents = GridContents::Stale;
        }
        &mut self.ships
    }

    /// Read-only UI target query against the same cached obstacle hulls as
    /// gameplay. It creates no contact events or alternate obstacle state.
    pub fn obstacle_ids_overlapping_box(&self, bounds: Aabb)
        -> Result<impl Iterator<Item = i64> + '_, PhysicsError>
    {
        let query = Self::box_query(bounds)?;
        Ok(self.active_obstacle_indices.iter().filter_map(move |&index| {
            let body = &self.obstacles[index];
            (body.active && body.collider.overlaps_at_pose(&query, body.pose))
                .then_some(body.id)
        }))
    }

    fn box_query(bounds: Aabb) -> Result<WorldCollider, PhysicsError> {
        if !bounds.min.is_finite() || !bounds.max.is_finite() ||
            bounds.min.x >= bounds.max.x || bounds.min.y >= bounds.max.y {
            return Err(PhysicsError::InvalidCollider);
        }
        let mut query = WorldCollider::new(ShipShape::Box {
            offset: (bounds.min + bounds.max) * 0.5,
            half_extents: (bounds.max - bounds.min) * 0.5,
        })?;
        query.update(Pose { position: Vec2::ZERO, rotation_degrees: 0.0 });
        Ok(query)
    }
    pub fn projectiles(&self) -> &[ProjectileBody] { &self.projectiles }
    /// Physical slot order remains stable across reuse; callers must
    /// retire shots through retire_projectile instead of toggling active.
    pub fn active_projectile_indices(&self) -> &[usize] { &self.active_projectile_indices }
    pub fn projectiles_mut(&mut self) -> &mut [ProjectileBody] { &mut self.projectiles }
    pub fn counts(&self) -> PhysicsStepCounts { self.counts }
    pub fn movement_cast_measurements(&self) -> MovementCastMeasurements {
        self.movement_cast_measurements
    }
    pub fn trigger_entries(&self) -> &[TriggerEnter] { &self.entries }
    pub fn obstacle_trigger_entries(&self) -> &[ObstacleTriggerEnter] { &self.obstacle_entries }
    pub fn obstacles(&self) -> &[ObstacleBody] { &self.obstacles }
    pub fn active_obstacle_indices(&self) -> &[usize] { &self.active_obstacle_indices }
    /// Current shared-grid occupancy and retained bucket count. The latter
    /// is a per-world high-water memory gauge, not an arena-size estimate.
    /// Both numbers are read without scanning the physics population.
    pub fn spatial_grid_bucket_usage(&self) -> (usize, usize) {
        (self.grid.active_buckets, self.grid.buckets.len())
    }
    /// A mutable obstacle borrow can retire or move a collider between
    /// fixed ticks. Preserve an existing ship grid; rebuild obstacle
    /// geometry only if an obstacle query actually needs it.
    pub fn obstacles_mut(&mut self) -> &mut [ObstacleBody] {
        self.obstacle_hulls_dirty = true;
        if matches!(self.grid_contents,
            GridContents::Obstacles | GridContents::VisionObstacles) {
            self.grid_contents = GridContents::Stale;
        }
        &mut self.obstacles
    }

    /// Exact shape sweep of the same rotated sprite-sized rectangle that
    /// Ship.Geometry.GetObstacleInPath passes to Physics2D.BoxCastNonAlloc.
    /// A fixed 16-result buffer mirrors Unity's BoxCastNonAlloc capacity.
    /// The shared obstacle grid narrows exact tests to swept-AABB candidates.
    /// Native captures the first 16 primary layer-19 collider hits in stable
    /// physics-slot order, then filters gameplay kind and IsDead and selects
    /// the nearest eligible result. Box2D's own result ordering is not
    /// emulated. Only primary obstacle hulls are consulted:
    /// map borders, child proximity and pathfinder clearance are not casts.
    /// Collider ordering ties are broken by stable entity ID.
    pub fn cast_ship_movement_box(
        &mut self,
        origin: Vec2,
        size: Vec2,
        angle_degrees: f32,
        destination: Vec2,
        mut should_avoid: impl FnMut(&ObstacleBody) -> bool,
    ) -> Result<Option<MovementObstacleHit>, PhysicsError> {
        if !origin.is_finite() || !destination.is_finite() ||
            !size.is_finite() || size.x <= 0.0 || size.y <= 0.0 ||
            !angle_degrees.is_finite() {
            return Err(PhysicsError::InvalidCollider);
        }
        let delta = destination - origin;
        let distance = delta.length_squared().sqrt();
        if !distance.is_finite() { return Err(PhysicsError::InvalidCollider); }
        let direction = if distance > 0.0 {
            delta * (1.0 / distance)
        } else { Vec2::ZERO };
        let half = size * 0.5;
        let pose = Pose { position: origin, rotation_degrees: angle_degrees };
        let corners = [
            pose.transform_point(Vec2::new(-half.x, -half.y)),
            pose.transform_point(Vec2::new(half.x, -half.y)),
            pose.transform_point(Vec2::new(half.x, half.y)),
            pose.transform_point(Vec2::new(-half.x, half.y)),
        ];
        let Some(initial_bounds) = Aabb::from_points(&corners) else {
            return Err(PhysicsError::InvalidCollider);
        };
        let sweep_bounds = Aabb {
            min: Vec2::new(
                initial_bounds.min.x.min(initial_bounds.min.x + delta.x),
                initial_bounds.min.y.min(initial_bounds.min.y + delta.y),
            ),
            max: Vec2::new(
                initial_bounds.max.x.max(initial_bounds.max.x + delta.x),
                initial_bounds.max.y.max(initial_bounds.max.y + delta.y),
            ),
        };
        // Rebind the one shared broadphase to obstacles only when its current
        // owner or mutable collider hulls require it. Movement casts happen
        // outside the fixed physics integration phase, so this path also
        // handles obstacle edits made between steps.
        let rebuilt_grid = self.ensure_obstacle_grid(false);
        let grid = &mut self.grid;
        let candidates = &mut self.movement_obstacle_candidates;
        grid.candidates(sweep_bounds, candidates);
        candidates.sort_unstable();
        let candidate_count = candidates.len() as u64;

        let mut hits = [(usize::MAX, 0.0_f32); MOVEMENT_CAST_HIT_CAPACITY];
        let mut hit_count = 0;
        let mut narrowphase_tests = 0_u64;
        for &index in candidates.iter() {
            let obstacle = &self.obstacles[index];
            if !obstacle.active || obstacle.layer != 19 { continue; }
            let collider = &obstacle.collider;
            if !collider.bounds.is_some_and(|bounds| bounds.overlaps(sweep_bounds)) {
                continue;
            }
            narrowphase_tests += 1;
            let distance_to_hit = match &collider.shape {
                ShipShape::Circle { radius, .. } => swept_box_circle_distance(
                    &corners, direction, distance, collider.circle_world, *radius,
                ),
                ShipShape::CompoundPolygon(_) => collider.polygon_world_parts.iter()
                    .zip(&collider.polygon_world_part_bounds)
                    .filter_map(|(path, bounds)| bounds
                        .filter(|bounds| bounds.overlaps(sweep_bounds))
                        .and_then(|_| swept_box_polygon_distance(
                            &corners, direction, distance, path,
                        )))
                    .min_by(f32::total_cmp),
                _ => swept_box_polygon_distance(
                    &corners, direction, distance, &collider.polygon_world,
                ),
            };
            if let Some(hit) = distance_to_hit {
                if hit_count < MOVEMENT_CAST_HIT_CAPACITY {
                    hits[hit_count] = (index, hit);
                    hit_count += 1;
                    if hit_count == MOVEMENT_CAST_HIT_CAPACITY {
                        break;
                    }
                }
            }
        }
        self.movement_cast_measurements.casts =
            self.movement_cast_measurements.casts.saturating_add(1);
        if rebuilt_grid {
            self.movement_cast_measurements.obstacle_grid_rebuilds = self
                .movement_cast_measurements.obstacle_grid_rebuilds.saturating_add(1);
            self.movement_cast_measurements.obstacle_grid_cells_indexed = self
                .movement_cast_measurements.obstacle_grid_cells_indexed
                .saturating_add(self.grid.active_buckets as u64);
        }
        self.movement_cast_measurements.broadphase_candidates = self
            .movement_cast_measurements.broadphase_candidates
            .saturating_add(candidate_count);
        self.movement_cast_measurements.narrowphase_tests = self
            .movement_cast_measurements.narrowphase_tests
            .saturating_add(narrowphase_tests);
        self.movement_cast_measurements.raw_hits = self
            .movement_cast_measurements.raw_hits
            .saturating_add(hit_count as u64);
        if hit_count == MOVEMENT_CAST_HIT_CAPACITY {
            self.movement_cast_measurements.buffers_full = self
                .movement_cast_measurements.buffers_full.saturating_add(1);
        }
        Ok(hits[..hit_count].iter().filter_map(|&(index, distance)| {
            let obstacle = &self.obstacles[index];
            should_avoid(obstacle).then_some(MovementObstacleHit {
                obstacle_id: obstacle.id, distance,
            })
        }).min_by(|first, second|
            first.distance.total_cmp(&second.distance)
                .then_with(|| first.obstacle_id.cmp(&second.obstacle_id))
        ))
    }
    pub fn ship_obstacle_entries(&self) -> &[ShipObstacleContact] { &self.ship_obstacle_enters }
    /// Existing sorted fixed-tick hull contacts, reused by static obstacle
    /// OnTriggerStay2D without a second sensor or collision allocation.
    pub fn ship_obstacle_overlaps(&self) -> &[ShipObstacleContact] { &self.ship_obstacle_current }
    pub fn ship_obstacle_exits(&self) -> &[ShipObstacleContact] { &self.ship_obstacle_exits }
    pub fn obstacle_pair_entries(&self) -> &[ObstaclePairContact] { &self.obstacle_pair_enters }
    pub fn obstacle_pair_exits(&self) -> &[ObstaclePairContact] { &self.obstacle_pair_exits }
    pub fn proximity_ship_entries(&self) -> &[ShipObstacleContact] { &self.proximity_ship_enters }
    pub fn proximity_ship_exits(&self) -> &[ShipObstacleContact] { &self.proximity_ship_exits }
    pub fn proximity_obstacle_entries(&self) -> &[ObstacleProximityContact] { &self.proximity_obstacle_enters }
    pub fn proximity_obstacle_exits(&self) -> &[ObstacleProximityContact] { &self.proximity_obstacle_exits }

    /// Standalone physics callers get duplicate-ID validation. The shared
    /// CombatWorld already validates IDs against its ship, obstacle and shot
    /// maps (and the source-monotonic ID stream) before insertion, so it uses
    /// the crate-private insertion methods below without scanning all bodies.
    pub fn add_obstacle(&mut self, body: ObstacleBody) -> Result<usize, PhysicsError> {
        if self.obstacles.iter().any(|other| other.id == body.id) {
            return Err(PhysicsError::DuplicateEntityId);
        }
        Ok(self.insert_prevalidated_obstacle(body))
    }

    pub(crate) fn insert_prevalidated_obstacle(&mut self, mut body: ObstacleBody) -> usize {
        // The caller may have changed the authored pose after construction.
        // Update this body's primary, proximity and navigation-only hulls
        // before it becomes queryable, without rescanning other obstacles.
        body.update_hull();
        let index = self.obstacles.len();
        self.obstacles.push(body);
        if self.obstacles[index].active {
            self.active_obstacle_indices.push(index);
        }
        if matches!(self.grid_contents,
            GridContents::Obstacles | GridContents::VisionObstacles) {
            self.grid_contents = GridContents::Stale;
        }
        index
    }

    /// Centralized physical retirement for asteroid pooling and destroyed
    /// static/MapObject/mining colliders. Preserve the historical entity
    /// slot and overlap history; later reuse registers its new live ID.
    pub(crate) fn retire_obstacle(&mut self, index: usize) {
        debug_assert!(self.obstacles[index].active);
        let position = self.active_obstacle_indices.binary_search(&index)
            .expect("active obstacle's slot is registered");
        self.active_obstacle_indices.remove(position);
        self.pending_retired_collider_cache_vertices = self
            .pending_retired_collider_cache_vertices
            .saturating_add(self.obstacles[index].release_world_caches());
        self.obstacles[index].active = false;
        if matches!(self.grid_contents,
            GridContents::Obstacles | GridContents::VisionObstacles) {
            self.grid_contents = GridContents::Stale;
        }
    }

    pub fn add_ship(&mut self, ship: ShipBody) -> Result<usize, PhysicsError> {
        if self.ships.iter().any(|other| other.id == ship.id) {
            return Err(PhysicsError::DuplicateEntityId);
        }
        Ok(self.insert_prevalidated_ship(ship))
    }

    pub(crate) fn insert_prevalidated_ship(&mut self, mut ship: ShipBody) -> usize {
        // A newly constructed body normally has current world hulls, but
        // callers may have adjusted its pose or child colliders before
        // registration. Refresh only that body, not every existing ship:
        // inserting a fleet must not trigger O(fleet size) geometry work
        // on the next between-tick spatial query.
        ship.update_hull();
        let index = self.ships.len();
        self.ships.push(ship);
        if self.ships[index].active {
            self.active_ship_indices.push(index);
        }
        // Invalidate a ship-owned grid so it includes the new collider.
        // Keep any pending dirtiness from prior ships_mut() calls intact;
        // the newly inserted hull does not make old hulls dirty.
        if self.grid_contents == GridContents::Ships {
            self.grid_contents = GridContents::Stale;
        }
        index
    }

    /// Canonical ship retirement. Do not reuse its slot: retained projectiles
    /// and recorded contact IDs must continue to refer to their original
    /// attacker/victim without being rebound to a later Queen minion.
    pub(crate) fn retire_ship(&mut self, index: usize) {
        debug_assert!(self.ships[index].active);
        let position = self.active_ship_indices.binary_search(&index)
            .expect("active ship's slot is registered");
        self.active_ship_indices.remove(position);
        self.pending_retired_collider_cache_vertices = self
            .pending_retired_collider_cache_vertices
            .saturating_add(self.ships[index].release_world_caches());
        self.ships[index].active = false;
        if self.grid_contents == GridContents::Ships {
            self.grid_contents = GridContents::Stale;
        }
    }

    pub fn add_projectile(&mut self, projectile: ProjectileBody) -> Result<usize, PhysicsError> {
        if self.projectiles.iter().any(|other| other.id == projectile.id) {
            return Err(PhysicsError::DuplicateEntityId);
        }
        Ok(self.insert_prevalidated_projectile(projectile))
    }

    pub(crate) fn insert_prevalidated_projectile(&mut self, mut projectile: ProjectileBody) -> usize {
        // ProjectileBody::from_shape leaves cached world bounds empty.
        // Populate only this newly spawned shot's hull so between-tick
        // range and presentation queries can observe its real shape.
        // Contact events still arise exclusively during physics.step().
        projectile.update_hull();
        let index = self.projectiles.len();
        self.projectiles.push(projectile);
        if self.projectiles[index].active {
            self.active_projectile_indices.push(index);
        }
        index
    }

    /// One source of truth for projectile retirement. Keep entity IDs in
    /// historical contact streams but remove dormant slots from each tick.
    pub(crate) fn retire_projectile(&mut self, index: usize) {
        debug_assert!(self.projectiles[index].active);
        let position = self.active_projectile_indices.binary_search(&index)
            .expect("active projectile slot must be registered");
        self.active_projectile_indices.remove(position);
        self.pending_retired_collider_cache_vertices = self
            .pending_retired_collider_cache_vertices
            .saturating_add(self.projectiles[index].release_world_cache());
        self.projectiles[index].active = false;
    }

    /// Recycle the physical storage of an ended projectile without allowing
    /// a new shot to inherit its old contact cache. Projectile IDs remain
    /// unique; the trigger pair set is keyed by ID, never by the array slot.
    pub fn replace_ended_projectile(
        &mut self,
        index: usize,
        projectile: ProjectileBody,
    ) -> Result<(), PhysicsError> {
        let slot = self.projectiles.get(index)
            .ok_or(PhysicsError::MissingProjectileSlot)?;
        if slot.active {
            return Err(PhysicsError::ActiveProjectileSlot);
        }
        if self.projectiles.iter().any(|other| other.id == projectile.id) {
            return Err(PhysicsError::DuplicateEntityId);
        }
        self.replace_ended_projectile_prevalidated(index, projectile)
    }

    /// CombatWorld validates replacement IDs against its monotonic allocator
    /// and active entity maps before using this path, avoiding a historical
    /// body scan for every pooled shot.
    pub(crate) fn replace_ended_projectile_prevalidated(
        &mut self,
        index: usize,
        mut projectile: ProjectileBody,
    ) -> Result<(), PhysicsError> {
        let slot = self.projectiles.get_mut(index)
            .ok_or(PhysicsError::MissingProjectileSlot)?;
        if slot.active {
            return Err(PhysicsError::ActiveProjectileSlot);
        }
        projectile.update_hull();
        *slot = projectile;
        if slot.active {
            let insertion = self.active_projectile_indices.binary_search(&index)
                .expect_err("reused projectile slot must not already be active");
            self.active_projectile_indices.insert(insertion, index);
        }
        Ok(())
    }

    /// Reuse a destroyed obstacle's physical slot. Entity IDs are never
    /// reused; trigger pairs refer to IDs, not to array indices.
    pub fn replace_ended_obstacle(
        &mut self,
        index: usize,
        mut obstacle: ObstacleBody,
    ) -> Result<(), PhysicsError> {
        let slot = self.obstacles.get(index)
            .ok_or(PhysicsError::MissingObstacleSlot)?;
        if slot.active {
            return Err(PhysicsError::ActiveObstacleSlot);
        }
        if self.obstacles.iter().any(|other| other.id == obstacle.id) {
            return Err(PhysicsError::DuplicateEntityId);
        }
        let slot = &mut self.obstacles[index];
        obstacle.update_hull();
        *slot = obstacle;
        if slot.active {
            let insertion = self.active_obstacle_indices.binary_search(&index)
                .expect_err("reused obstacle slot still registered active");
            self.active_obstacle_indices.insert(insertion, index);
        }
        if matches!(self.grid_contents,
            GridContents::Obstacles | GridContents::VisionObstacles) {
            self.grid_contents = GridContents::Stale;
        }
        Ok(())
    }

    /// Advance kinematic positions once. Set body velocities/headings from
    /// the shared gameplay controllers before calling this. Trigger contacts
    /// are based on the resulting discrete state, never swept from A to B.
    pub fn step(&mut self, dt: f32, collision_matrix: &CollisionMatrix) -> Result<&[TriggerEnter], PhysicsError> {
        if !dt.is_finite() || dt <= 0.0 {
            return Err(PhysicsError::InvalidStep);
        }
        self.counts = PhysicsStepCounts::default();
        self.counts.retired_collider_cache_vertices_released =
            std::mem::take(&mut self.pending_retired_collider_cache_vertices);
        self.counts.inactive_ship_slots_skipped =
            (self.ships.len() - self.active_ship_indices.len()) as u64;
        self.counts.inactive_obstacle_slots_skipped =
            (self.obstacles.len() - self.active_obstacle_indices.len()) as u64;
        self.counts.inactive_projectile_slots_skipped =
            (self.projectiles.len() - self.active_projectile_indices.len()) as u64;
        let mut has_active_ships = false;
        for &index in &self.active_ship_indices {
            let ship = &mut self.ships[index];
            if !ship.active { continue; }
            has_active_ships = true;
            ship.motion.position += ship.motion.body_velocity * dt;
            ship.update_hull();
            self.counts.integrated_bodies += 1;
        }
        // The fixed-step integration refreshed every active hull. No
        // between-tick ship mutation remains unrefreshed at this boundary.
        self.ship_hulls_dirty = false;
        // An uncollidable scripted shot cannot query ship contacts. Gather
        // this during the mandatory integration pass rather than scanning
        // allocated (often retired) projectile slots again.
        let mut has_physical_projectiles = false;
        for &index in &self.active_projectile_indices {
            let projectile = &mut self.projectiles[index];
            if !projectile.active { continue; }
            if projectile.has_body {
                projectile.motion.position += projectile.motion.velocity * dt;
                self.counts.integrated_bodies += 1;
            }
            projectile.update_hull();
            has_physical_projectiles |= projectile.collider.as_ref()
                .is_some_and(|collider| collider.bounds.is_some());
        }
        // All contact phases share these frame-local eligibility flags.
        // Derive them during mandatory obstacle integration, not through a
        // separate scan or retained registry. In particular the asteroid
        // proximity-to-ship pass happens before the obstacle grid rebuild.
        let mut active_obstacle_count = 0usize;
        let mut has_ship_contact_obstacles = false;
        let mut has_body_contact_obstacles = false;
        let mut has_ship_proximity_sources = false;
        for &index in &self.active_obstacle_indices {
            let obstacle = &mut self.obstacles[index];
            if !obstacle.active { continue; }
            active_obstacle_count += 1;
            obstacle.pose.position += obstacle.linear_velocity * dt;
            obstacle.pose.rotation_degrees += obstacle.angular_velocity_degrees * dt;
            obstacle.update_hull();
            has_ship_contact_obstacles |= obstacle.tracks_ship_contacts &&
                obstacle.collider.bounds.is_some();
            has_body_contact_obstacles |= obstacle.tracks_body_contacts;
            has_ship_proximity_sources |= obstacle.tracks_body_contacts &&
                obstacle.proximity_layer.is_some() &&
                obstacle.proximity_collider.as_ref()
                    .is_some_and(|collider| collider.bounds.is_some());
            self.counts.integrated_bodies += 1;
        }
        self.obstacle_hulls_dirty = false;
        // Ship contacts require both a live ship and an actual contact
        // source. Empty fleets and asteroids without an authored proximity
        // collider do not justify rebuilding the ship population. Preserve
        // the overlap-history reconciliation below even in these cases.
        // Later weapon/vision queries can rebuild the grid on demand.
        let needs_ship_grid = has_active_ships &&
            (has_physical_projectiles || has_ship_proximity_sources);
        if needs_ship_grid {
            self.grid.rebuild_with_indices(
                self.ships.len(), self.active_ship_indices.iter().copied(),
                |index| {
                    let ship = &self.ships[index];
                    if ship.active { ship.collider.bounds } else { None }
                },
            );
            self.counts.ship_grid_rebuilds += 1;
            self.counts.inactive_ship_grid_slots_skipped +=
                (self.ships.len() - self.active_ship_indices.len()) as u64;
            self.counts.ship_grid_cells_indexed += self.grid.active_buckets as u64;
            self.grid_contents = GridContents::Ships;
            self.counts.ship_grid_overflow_bodies = self.grid.overflow.len() as u64;
        } else {
            self.grid_contents = GridContents::Stale;
        }
        self.overlaps_current.clear();
        let projectiles_to_check = if has_active_ships && has_physical_projectiles {
            self.active_projectile_indices.as_slice()
        } else { &[] };
        for &index in projectiles_to_check {
            let projectile = &self.projectiles[index];
            if !projectile.active { continue; }
            let Some(projectile_collider) = &projectile.collider else { continue };
            let Some(area) = projectile_collider.bounds else { continue };
            self.grid.candidates(area, &mut self.candidates);
            self.counts.broadphase_candidates += self.candidates.len() as u64;
            for &index in &self.candidates {
                let ship = &self.ships[index];
                if !ship.active || !collision_matrix.allows(projectile.layer, ship.layer) {
                    continue;
                }
                let Some(bounds) = ship.collider.bounds else { continue };
                if !area.overlaps(bounds) {
                    continue;
                }
                self.counts.narrowphase_tests += 1;
                if ship.collider.overlaps(projectile_collider) {
                    self.overlaps_current.push(TriggerEnter {
                        projectile_id: projectile.id,
                        ship_id: ship.id,
                    });
                }
            }
        }
        // Proximity-to-ship checks reuse the ship grid before it is rebuilt
        // for obstacles. Unity's child layer is evaluated independently
        // from the primary asteroid hull layer. With no collision asteroid,
        // preserve exits but skip scanning static obstacles.
        self.proximity_ship_current.clear();
        if has_active_ships && has_ship_proximity_sources {
            for &slot in &self.active_obstacle_indices {
                let obstacle = &self.obstacles[slot];
                if !obstacle.active || !obstacle.tracks_body_contacts { continue; }
                let (Some(proximity), Some(layer)) = (
                    obstacle.proximity_collider.as_ref(), obstacle.proximity_layer,
                ) else { continue };
                let Some(bounds) = proximity.bounds else { continue };
                self.grid.candidates(bounds, &mut self.candidates);
                self.counts.broadphase_candidates += self.candidates.len() as u64;
                for &index in &self.candidates {
                    let ship = &self.ships[index];
                    if !ship.active || !collision_matrix.allows(layer, ship.layer) {
                        continue;
                    }
                    let Some(other_bounds) = ship.collider.bounds else { continue };
                    if !bounds.overlaps(other_bounds) { continue; }
                    self.counts.narrowphase_tests += 1;
                    if proximity.overlaps(&ship.collider) {
                        self.proximity_ship_current.push(ShipObstacleContact {
                            ship_id: ship.id, obstacle_id: obstacle.id,
                        });
                    }
                }
            }
        }
        update_contact_changes(
            &mut self.proximity_ship_current, &mut self.proximity_ship_previous,
            &mut self.proximity_ship_enters, &mut self.proximity_ship_exits,
        );
        self.counts.proximity_ship_enters = self.proximity_ship_enters.len() as u64;
        self.counts.proximity_ship_exits = self.proximity_ship_exits.len() as u64;

        // Reuse the same grid for obstacle queries only when this tick
        // has a contact source that can query them. Static-only obstacles
        // with no physical shots have no projectile, ship, or asteroid pair
        // contacts to process. Leave the grid for later on-demand queries,
        // instead of rebuilding an unused obstacle population every tick.
        // A contact query needs a real participant on both ends. A lone
        // asteroid cannot hit itself, and a border without any living ships
        // cannot emit a ship/obstacle contact. Keep the exit reconciliation
        // below active even when all sources disappear.
        let needs_obstacle_grid = active_obstacle_count > 0 &&
            (has_physical_projectiles ||
             (has_active_ships && has_ship_contact_obstacles) ||
             (active_obstacle_count > 1 && has_body_contact_obstacles));
        if needs_obstacle_grid {
            self.grid.rebuild_with_indices(
                self.obstacles.len(), self.active_obstacle_indices.iter().copied(),
                |index| {
                    let obstacle = &self.obstacles[index];
                    if obstacle.active { obstacle.collider.bounds } else { None }
                },
            );
            self.counts.obstacle_grid_rebuilds += 1;
            self.counts.inactive_obstacle_grid_slots_skipped +=
                (self.obstacles.len() - self.active_obstacle_indices.len()) as u64;
            self.counts.obstacle_grid_cells_indexed += self.grid.active_buckets as u64;
            self.grid_contents = GridContents::Obstacles;
            self.counts.obstacle_grid_overflow_bodies = self.grid.overflow.len() as u64;
        }
        // Obstacle contacts retain their own overlap history and queue.
        // A shot can contact a ship and an obstacle in the same physics tick.
        self.obstacle_overlaps_current.clear();
        // There is no obstacle grid to query when no active obstacle
        // exists, and no projectile overlap to detect without an active
        // physical shot. Skip historical inactive projectile slots in those
        // cases, but still reconcile the previous overlap history below.
        if active_obstacle_count > 0 && has_physical_projectiles && !self.grid.is_empty() {
            for &index in &self.active_projectile_indices {
                let projectile = &self.projectiles[index];
                if !projectile.active { continue; }
                let Some(projectile_collider) = &projectile.collider else { continue };
                let Some(area) = projectile_collider.bounds else { continue };
                self.grid.candidates(area, &mut self.candidates);
                self.counts.broadphase_candidates += self.candidates.len() as u64;
                for &index in &self.candidates {
                    let obstacle = &self.obstacles[index];
                    if !obstacle.active ||
                        !collision_matrix.allows(projectile.layer, obstacle.layer) {
                        continue;
                    }
                    let Some(bounds) = obstacle.collider.bounds else { continue };
                    if !area.overlaps(bounds) { continue; }
                    self.counts.narrowphase_tests += 1;
                    if obstacle.collider.overlaps(projectile_collider) {
                        self.obstacle_overlaps_current.push(ObstacleTriggerEnter {
                            projectile_id: projectile.id,
                            obstacle_id: obstacle.id,
                        });
                    }
                }
            }
        }
        // These overlap streams describe PRIMARY body geometry only. Unity
        // CollisionAsteroid also has a separate proximity collider; that
        // proximity state must be imported before combat damage is enabled.
        self.proximity_obstacle_current.clear();
        self.obstacle_pairs_current.clear();
        if active_obstacle_count > 1 && has_body_contact_obstacles {
            // Moving asteroids need both their large proximity zone and
            // their exact physical hull contacts. Query the SAME obstacle
            // grid once per source, using the union of both AABBs, then
            // run the original independent narrowphase tests. This avoids
            // duplicate spatial hash probes in densely populated fields
            // without changing which contacts are emitted or their sort.
            for &source_index in &self.active_obstacle_indices {
                let source = &self.obstacles[source_index];
                if !source.active || !source.tracks_body_contacts { continue; }
                let proximity = source.proximity_collider.as_ref()
                    .zip(source.proximity_layer)
                    .and_then(|(collider, layer)| collider.bounds
                        .map(|bounds| (collider, layer, bounds)));
                let hull_bounds = source.collider.bounds;
                let query = match (hull_bounds, proximity.as_ref()) {
                    (Some(hull), Some((_, _, vicinity))) => Aabb {
                        min: Vec2::new(hull.min.x.min(vicinity.min.x),
                            hull.min.y.min(vicinity.min.y)),
                        max: Vec2::new(hull.max.x.max(vicinity.max.x),
                            hull.max.y.max(vicinity.max.y)),
                    },
                    (Some(hull), None) => hull,
                    (None, Some((_, _, vicinity))) => *vicinity,
                    (None, None) => continue,
                };
                self.grid.candidates(query, &mut self.candidates);
                self.counts.obstacle_contact_queries_merged +=
                    u64::from(hull_bounds.is_some() && proximity.is_some());
                self.counts.broadphase_candidates += self.candidates.len() as u64;
                for &index in &self.candidates {
                    let other = &self.obstacles[index];
                    if !other.active || other.id == source.id { continue; }
                    let Some(other_bounds) = other.collider.bounds else { continue };
                    if let Some((collider, layer, bounds)) = proximity {
                        if collision_matrix.allows(layer, other.layer) &&
                            bounds.overlaps(other_bounds)
                        {
                            self.counts.narrowphase_tests += 1;
                            if collider.overlaps(&other.collider) {
                                self.proximity_obstacle_current.push(ObstacleProximityContact {
                                    source_obstacle_id: source.id,
                                    other_obstacle_id: other.id,
                                });
                            }
                        }
                    }
                    if let Some(bounds) = hull_bounds {
                        if !(other.tracks_body_contacts && index < source_index) &&
                            collision_matrix.allows(source.layer, other.layer) &&
                            bounds.overlaps(other_bounds)
                        {
                            self.counts.narrowphase_tests += 1;
                            if source.collider.overlaps(&other.collider) {
                                self.obstacle_pairs_current.push(ObstaclePairContact {
                                    first_obstacle_id: source.id.min(other.id),
                                    second_obstacle_id: source.id.max(other.id),
                                });
                            }
                        }
                    }
                }
            }
        }
        update_contact_changes(
            &mut self.proximity_obstacle_current, &mut self.proximity_obstacle_previous,
            &mut self.proximity_obstacle_enters, &mut self.proximity_obstacle_exits,
        );
        self.counts.proximity_obstacle_enters = self.proximity_obstacle_enters.len() as u64;
        self.counts.proximity_obstacle_exits = self.proximity_obstacle_exits.len() as u64;

        self.ship_obstacle_current.clear();
        // Keep the exit reconciliation below even when the last eligible
        // asteroid/border was retired during the preceding combat tick.
        let ships_to_check = if has_active_ships && has_ship_contact_obstacles {
            self.active_ship_indices.as_slice()
        } else { &[] };
        for &slot in ships_to_check {
            let ship = &self.ships[slot];
            if !ship.active { continue; }
            let Some(bounds) = ship.collider.bounds else { continue };
            self.grid.candidates(bounds, &mut self.candidates);
            self.counts.broadphase_candidates += self.candidates.len() as u64;
            for &index in &self.candidates {
                let obstacle = &self.obstacles[index];
                if !obstacle.active || !obstacle.tracks_ship_contacts ||
                    !collision_matrix.allows(ship.layer, obstacle.layer) {
                    continue;
                }
                let Some(obstacle_bounds) = obstacle.collider.bounds else { continue };
                if !bounds.overlaps(obstacle_bounds) { continue; }
                self.counts.narrowphase_tests += 1;
                if ship.collider.overlaps(&obstacle.collider) {
                    self.ship_obstacle_current.push(ShipObstacleContact {
                        ship_id: ship.id, obstacle_id: obstacle.id,
                    });
                }
            }
        }
        update_contact_changes(
            &mut self.ship_obstacle_current, &mut self.ship_obstacle_previous,
            &mut self.ship_obstacle_enters, &mut self.ship_obstacle_exits,
        );
        self.counts.ship_obstacle_enters = self.ship_obstacle_enters.len() as u64;
        self.counts.ship_obstacle_exits = self.ship_obstacle_exits.len() as u64;
        update_contact_changes(
            &mut self.obstacle_pairs_current, &mut self.obstacle_pairs_previous,
            &mut self.obstacle_pair_enters, &mut self.obstacle_pair_exits,
        );
        self.counts.obstacle_pair_enters = self.obstacle_pair_enters.len() as u64;
        self.counts.obstacle_pair_exits = self.obstacle_pair_exits.len() as u64;

        update_contact_entries(
            &mut self.obstacle_overlaps_current,
            &mut self.obstacle_overlaps_previous,
            &mut self.obstacle_entries,
        );
        self.counts.obstacle_trigger_enters = self.obstacle_entries.len() as u64;
        // Stable event ordering is necessary for reproducible outcome credit.
        // Unity callback order may differ: parity must be checked explicitly.
        update_contact_entries(
            &mut self.overlaps_current, &mut self.overlaps_previous,
            &mut self.entries,
        );
        self.counts.trigger_enters = self.entries.len() as u64;
        Ok(&self.entries)
    }
}


/// Minimal physics-only entrypoint for the existing multi-world scheduler.
/// This is not a gameplay or training rules implementation: actions are
/// explicitly rejected until the complete shared game controller is ported.
pub struct KinematicPhysicsRules {
    pub collision_matrix: CollisionMatrix,
}

impl crate::simulation::GameRules<KinematicPhysics> for KinematicPhysicsRules {
    type Error = PhysicsError;

    fn step(
        &self,
        world: &mut crate::simulation::World<KinematicPhysics>,
        decisions: &[crate::policy::Decision],
        dt_seconds: f32,
    ) -> Result<crate::telemetry::StepCounts, Self::Error> {
        if !decisions.is_empty() {
            return Err(PhysicsError::UnsupportedPolicyActions);
        }
        world.state.step(dt_seconds, &self.collision_matrix)?;
        let counts = world.state.counts();
        Ok(crate::telemetry::StepCounts {
            decisions: 0,
            active_ships: world.state.active_ship_indices().len() as u32,
            active_projectiles: world.state.active_projectile_indices().len() as u32,
            inactive_projectile_slots_skipped: counts.inactive_projectile_slots_skipped,
            integrated_bodies: counts.integrated_bodies,
            retired_collider_cache_vertices_released:
                counts.retired_collider_cache_vertices_released,
            broadphase_candidates: counts.broadphase_candidates,
            ship_grid_overflow_bodies: counts.ship_grid_overflow_bodies,
            obstacle_grid_overflow_bodies: counts.obstacle_grid_overflow_bodies,
            ship_grid_rebuilds: counts.ship_grid_rebuilds,
            obstacle_grid_rebuilds: counts.obstacle_grid_rebuilds,
            ship_grid_cells_indexed: counts.ship_grid_cells_indexed,
            obstacle_grid_cells_indexed: counts.obstacle_grid_cells_indexed,
            narrowphase_tests: counts.narrowphase_tests,
            trigger_enters: counts.trigger_enters + counts.obstacle_trigger_enters +
                counts.ship_obstacle_enters + counts.obstacle_pair_enters +
                counts.proximity_ship_enters + counts.proximity_obstacle_enters,
            events: counts.trigger_enters + counts.obstacle_trigger_enters +
                counts.ship_obstacle_enters + counts.ship_obstacle_exits +
                counts.obstacle_pair_enters + counts.obstacle_pair_exits +
                counts.proximity_ship_enters + counts.proximity_ship_exits +
                counts.proximity_obstacle_enters + counts.proximity_obstacle_exits,
            ..crate::telemetry::StepCounts::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projectile::SMALL_LASER_SHOT_RADIUS;
    use crate::ship_assets::ShipAssetCatalog;
    use crate::projectile_assets::ProjectileAssetCatalog;

    fn gunship_shape() -> ShipShape {
        ShipAssetCatalog::embedded().unwrap().by_type(13).unwrap().shape.clone()
    }

    fn matrix_for_test() -> CollisionMatrix {
        let mut rows = [0u32; 32];
        rows[10] = 1u32 << 12;
        CollisionMatrix::from_rows(rows)
    }

    #[test]
    fn trigger_enters_only_once_and_respects_collision_layers() {
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-25.0, -25.0), max: Vec2::new(25.0, 25.0) },
            8.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            2,
            ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 4.0),
            12,
            gunship_shape(),
        ).unwrap()).unwrap();
        physics.add_projectile(ProjectileBody::new(
            5,
            ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 10.0, 5, 1),
            10,
            SMALL_LASER_SHOT_RADIUS,
        ).unwrap()).unwrap();

        assert_eq!(physics.step(0.02, &matrix_for_test()).unwrap().len(), 1);
        assert!(physics.step(0.02, &matrix_for_test()).unwrap().is_empty());
        assert_eq!(physics.counts().narrowphase_tests, 1);
        physics.projectiles_mut()[0].motion.position = Vec2::new(20.0, 20.0);
        assert!(physics.step(0.02, &matrix_for_test()).unwrap().is_empty());
        physics.projectiles_mut()[0].motion.position = Vec2::ZERO;
        assert_eq!(physics.step(0.02, &matrix_for_test()).unwrap().len(), 1);

        let blocked = CollisionMatrix::from_rows([0; 32]);
        assert!(physics.step(0.02, &blocked).unwrap().is_empty());
    }

    #[test]
    fn shared_simulation_scheduler_executes_real_collision_step() {
        use crate::simulation::{Simulation, World, WorldId};

        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-16.0, -16.0), max: Vec2::new(16.0, 16.0) },
            8.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            1, ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 4.0),
            12, gunship_shape(),
        ).unwrap()).unwrap();
        physics.add_projectile(ProjectileBody::new(
            2, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 10.0, 2, 0),
            10, SMALL_LASER_SHOT_RADIUS,
        ).unwrap()).unwrap();

        let mut scheduler = Simulation::new(
            KinematicPhysicsRules { collision_matrix: matrix_for_test() },
            0.02,
        ).unwrap();
        scheduler.add_world(World::new(WorldId(5), 123, physics)).unwrap();
        let first = scheduler.step_world(0, &[]).unwrap();
        assert_eq!(first.events, 1);
        let second = scheduler.step_world(0, &[]).unwrap();
        assert_eq!(second.events, 0);
        assert_eq!(scheduler.measurements().ticks, 2);
        assert_eq!(scheduler.measurements().events, 1);
    }

    #[test]
    fn box_and_circle_hulls_use_authored_shapes_not_polygon_approximations() {
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-10.0, -10.0), max: Vec2::new(10.0, 10.0) },
            4.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            1, ShipMotion::new(Vec2::new(0.0, 0.0), 30.0, 0.0, 0.0, 2.0),
            12, ShipShape::Box {
                offset: Vec2::ZERO, half_extents: Vec2::new(2.0, 1.0),
            },
        ).unwrap()).unwrap();
        physics.add_ship(ShipBody::new(
            2, ShipMotion::new(Vec2::new(6.0, 0.0), 0.0, 0.0, 0.0, 2.0),
            12, ShipShape::Circle {
                offset: Vec2::new(0.5, 0.0), radius: 1.0,
            },
        ).unwrap()).unwrap();
        physics.add_projectile(ProjectileBody::new(
            3, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 10.0, 3, 0),
            10, 0.5,
        ).unwrap()).unwrap();
        assert_eq!(physics.step(0.02, &matrix_for_test()).unwrap()[0].ship_id, 1);
        physics.projectiles_mut()[0].motion.position = Vec2::new(6.5, 0.0);
        assert_eq!(physics.step(0.02, &matrix_for_test()).unwrap()[0].ship_id, 2);
    }

    #[test]
    fn flagship_box_shot_hits_polygon_with_real_asset_dimensions() {
        let catalog = ProjectileAssetCatalog::embedded().unwrap();
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            8.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            1, ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 2.0),
            12, gunship_shape(),
        ).unwrap()).unwrap();
        let flagship = catalog.by_type(4).unwrap();
        assert!(matches!(&flagship.shape, Some(ShipShape::Box { .. })));
        physics.add_projectile(flagship.spawn_physics_body(
            2, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 30.0, 2, 0),
            45.0,
        ).unwrap()).unwrap();

        let mut rows = [0u32; 32];
        rows[18] = 1u32 << 12;
        let mask = CollisionMatrix::from_rows(rows);
        assert_eq!(physics.step(0.02, &mask).unwrap(), &[TriggerEnter {
            projectile_id: 2, ship_id: 1,
        }]);
    }

    #[test]
    fn stationary_explosion_contacts_once_and_scripted_bomb_has_no_contact() {
        let catalog = ProjectileAssetCatalog::embedded().unwrap();
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-20.0, -20.0), max: Vec2::new(20.0, 20.0) },
            8.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            1, ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 2.0),
            12, gunship_shape(),
        ).unwrap()).unwrap();

        let explosion = catalog.by_type(13).unwrap();
        assert!(!explosion.has_body);
        let moving_motion = ProjectileMotion::new(Vec2::ZERO, 100.0, 0.0, 30.0, 2, 0);
        physics.add_projectile(explosion.spawn_physics_body(
            2, moving_motion, 0.0,
        ).unwrap()).unwrap();

        let bomb = catalog.by_type(12).unwrap();
        assert!(bomb.shape.is_none());
        physics.add_projectile(bomb.spawn_physics_body(
            3, ProjectileMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 3, 0),
            0.0,
        ).unwrap()).unwrap();

        let mut rows = [0u32; 32];
        rows[18] = 1u32 << 12;
        rows[0] = 1u32 << 12;
        let mask = CollisionMatrix::from_rows(rows);
        assert_eq!(physics.step(0.02, &mask).unwrap(),
            &[TriggerEnter { projectile_id: 2, ship_id: 1 }]);
        assert_eq!(physics.projectiles()[0].motion.position, Vec2::ZERO);
        assert!(physics.step(0.02, &mask).unwrap().is_empty());
    }

    #[test]
    fn ship_contact_prefilter_preserves_offset_hulls_and_shape_replacement() {
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(-100.0, -100.0), max: Vec2::new(100.0, 100.0) },
            8.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            1, ShipMotion::new(Vec2::ZERO, 0.0, 0.0, 0.0, 2.0),
            12, ShipShape::Box {
                offset: Vec2::new(5.0, 0.0),
                half_extents: Vec2::new(1.0, 1.0),
            },
        ).unwrap()).unwrap();
        physics.add_ship(ShipBody::new(
            2, ShipMotion::new(Vec2::new(30.0, 0.0), 0.0, 0.0, 0.0, 2.0),
            13, ShipShape::Circle { offset: Vec2::ZERO, radius: 0.5 },
        ).unwrap()).unwrap();
        let mut rows = [0u32; 32];
        rows[12] |= 1u32 << 13;
        let allowed = CollisionMatrix::from_rows(rows);
        assert_eq!(physics.ship_hulls_overlap_detailed(0, 1, &allowed),
            ShipHullOverlap::RejectedByDistance);
        physics.ships_mut()[1].motion.position = Vec2::new(5.9, 0.0);
        assert_eq!(physics.ship_hulls_overlap_detailed(0, 1, &allowed),
            ShipHullOverlap::Contact);
        physics.ships_mut()[0].replace_shape(
            ShipShape::Circle { offset: Vec2::ZERO, radius: 0.5 },
        ).unwrap();
        assert_eq!(physics.ship_hulls_overlap_detailed(0, 1, &allowed),
            ShipHullOverlap::RejectedByDistance);
        assert_eq!(physics.ship_hulls_overlap_detailed(
            0, 1, &CollisionMatrix::from_rows([0; 32]),
        ), ShipHullOverlap::Ineligible);
    }

    #[test]
    fn out_of_bounds_hulls_are_not_dropped_from_grid() {
        let mut physics = KinematicPhysics::new(
            Aabb { min: Vec2::new(0.0, 0.0), max: Vec2::new(10.0, 10.0) }, 4.0,
        ).unwrap();
        physics.add_ship(ShipBody::new(
            9, ShipMotion::new(Vec2::new(-1.0, -1.0), 0.0, 0.0, 0.0, 4.0),
            12, gunship_shape(),
        ).unwrap()).unwrap();
        physics.add_projectile(ProjectileBody::new(
            10, ProjectileMotion::new(Vec2::new(-1.0, -1.0), 0.0, 0.0, 20.0, 10, 0),
            10, 0.5,
        ).unwrap()).unwrap();
        assert_eq!(physics.step(0.02, &matrix_for_test()).unwrap().len(), 1);
    }
}
