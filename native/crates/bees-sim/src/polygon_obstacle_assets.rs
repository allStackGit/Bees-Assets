//! Source-authored standalone Polygon Obstacle gameplay collider.
//! The primary Obstacle.Collider is a root PolygonCollider2D, distinct
//! from the child ProximityCollider used by obstacle sensing.
//! The 208-vertex concave outline is imported with its prefab root scale.

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

use crate::collider_asset_shape::RawShape;
use crate::collision::Pose;
use crate::geometry::Vec2;
use crate::obstacle::{CombatObstacle, ObstacleKind};
use crate::physics::{ObstacleBody, PhysicsError, ShipShape};

const MANIFEST: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/polygon-obstacle-colliders.json"
));

#[derive(Debug)]
pub enum PolygonObstacleAssetError {
    Malformed(String),
    InvalidAsset,
    Physics(PhysicsError),
}

impl From<PhysicsError> for PolygonObstacleAssetError {
    fn from(error: PhysicsError) -> Self { Self::Physics(error) }
}

pub struct PolygonObstacleCatalog {
    shapes: HashMap<String, ShipShape>,
    health_by_name: HashMap<String, i32>,
    collision_layer: u8,
    default_pose: Pose,
}

#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    obstacles: Vec<RawPolygonObstacle>,
}
#[derive(Deserialize)]
struct RawPolygonObstacle {
    name: String,
    obstacle_type: u8,
    layer: u8,
    authored_health: i32,
    default_pose: RawPose,
    shape: RawShape,
}
#[derive(Deserialize)]
struct RawPose {
    position: [f32; 2],
    rotation_degrees: f32,
}

impl PolygonObstacleCatalog {
    pub fn embedded() -> Result<Self, PolygonObstacleAssetError> {
        let manifest: Manifest = serde_json::from_str(MANIFEST)
            .map_err(|error| PolygonObstacleAssetError::Malformed(error.to_string()))?;
        if manifest.schema_version != 1 || manifest.obstacles.is_empty() {
            return Err(PolygonObstacleAssetError::InvalidAsset);
        }
        let mut shapes = HashMap::with_capacity(manifest.obstacles.len());
        let mut health_by_name = HashMap::with_capacity(manifest.obstacles.len());
        let mut default_pose = None;
        let mut collision_layer = None;
        let mut common_layer = None;
        for raw in manifest.obstacles {
            if raw.name.is_empty() || raw.obstacle_type != 0 || raw.layer >= 32 ||
                raw.authored_health < 0 || !raw.default_pose.rotation_degrees.is_finite() ||
                raw.default_pose.position.iter().any(|v| !v.is_finite()) {
                return Err(PolygonObstacleAssetError::InvalidAsset);
            }
            let shape = raw.shape.into_shape()
                .ok_or(PolygonObstacleAssetError::InvalidAsset)?;
            if !matches!(&shape, ShipShape::Polygon(_) | ShipShape::CompoundPolygon(_)) ||
                shapes.contains_key(&raw.name) {
                return Err(PolygonObstacleAssetError::InvalidAsset);
            }
            if common_layer.is_some_and(|layer| layer != raw.layer) {
                return Err(PolygonObstacleAssetError::InvalidAsset);
            }
            common_layer = Some(raw.layer);
            if raw.name == "Polygon Obstacle" {
                default_pose = Some(Pose {
                    position: Vec2::new(raw.default_pose.position[0], raw.default_pose.position[1]),
                    rotation_degrees: raw.default_pose.rotation_degrees,
                });
                collision_layer = Some(raw.layer);
            }
            health_by_name.insert(raw.name.clone(), raw.authored_health);
            shapes.insert(raw.name, shape);
        }
        if !shapes.contains_key("Polygon Obstacle") {
            return Err(PolygonObstacleAssetError::InvalidAsset);
        }
        Ok(Self {
            default_pose: default_pose.ok_or(PolygonObstacleAssetError::InvalidAsset)?,
            collision_layer: collision_layer.ok_or(PolygonObstacleAssetError::InvalidAsset)?,
            shapes,
            health_by_name,
        })
    }

    pub fn authored_health_for(&self, name: Option<&str>) -> Option<i32> {
        self.health_by_name.get(name.unwrap_or("Polygon Obstacle")).copied()
    }

    pub fn collision_layer(&self) -> u8 { self.collision_layer }

    /// All worlds share the same immutable collider vertices. The level
    /// supplies optional placement, never a substitute approximate hull.
    pub fn prepare_spawn(
        &self,
        entity_id: i64,
        override_pose: Option<Pose>,
    ) -> Result<(CombatObstacle, ObstacleBody), PolygonObstacleAssetError> {
        self.prepare_spawn_with_shape(entity_id, override_pose,
            self.shapes.get("Polygon Obstacle").cloned()
                .ok_or(PolygonObstacleAssetError::InvalidAsset)?)
    }

    /// Apply a current source transform scale to the original 208-vertex
    /// physics outline. Preserve its concavity and winding instead of
    /// replacing it with a convex hull or bounding box. This allocation
    /// happens during scene installation, never in fixed-step physics.
    pub fn scaled_local_vertices(
        &self, scale: [f32; 2],
    ) -> Result<Vec<Vec2>, PolygonObstacleAssetError> {
        let mut paths = self.scaled_local_paths(scale)?;
        if paths.len() != 1 { return Err(PolygonObstacleAssetError::InvalidAsset); }
        Ok(paths.pop().unwrap())
    }

    pub fn scaled_local_paths(
        &self, scale: [f32; 2],
    ) -> Result<Vec<Vec<Vec2>>, PolygonObstacleAssetError> {
        self.scaled_local_paths_for(None, scale)
    }

    pub fn scaled_local_paths_for(
        &self, name: Option<&str>, scale: [f32; 2],
    ) -> Result<Vec<Vec<Vec2>>, PolygonObstacleAssetError> {
        let [sx, sy] = scale;
        if !sx.is_finite() || !sy.is_finite() ||
            !(1.0e-4..=4096.0).contains(&sx.abs()) ||
            !(1.0e-4..=4096.0).contains(&sy.abs()) {
            return Err(PolygonObstacleAssetError::InvalidAsset);
        }
        let shape = self.shapes.get(name.unwrap_or("Polygon Obstacle"))
            .ok_or(PolygonObstacleAssetError::InvalidAsset)?;
        let source_paths: Vec<&[Vec2]> = match shape {
            ShipShape::Polygon(vertices) => vec![vertices],
            ShipShape::CompoundPolygon(paths) => paths.iter().map(AsRef::as_ref).collect(),
            _ => return Err(PolygonObstacleAssetError::InvalidAsset),
        };
        let scaled = source_paths.into_iter().map(|path| path.iter().map(|v|
            Vec2::new(v.x * sx, v.y * sy)).collect::<Vec<_>>()).collect::<Vec<_>>();
        if scaled.iter().flatten().any(|v| !v.is_finite()) {
            return Err(PolygonObstacleAssetError::InvalidAsset);
        }
        Ok(scaled)
    }

    /// The active Unity PolygonCollider2D path transformed into its owning
    /// obstacle's local coordinates. Source may resize/reparent the prefab;
    /// no convex-hull, bounding box or guessed scale substitutes are used.
    pub fn prepare_spawn_live_polygon(
        &self, entity_id: i64, pose: Pose, vertices: Vec<Vec2>,
    ) -> Result<(CombatObstacle, ObstacleBody), PolygonObstacleAssetError> {
        self.prepare_spawn_live_paths(entity_id, pose, vec![vertices])
    }

    pub fn prepare_spawn_live_paths(
        &self, entity_id: i64, pose: Pose, paths: Vec<Vec<Vec2>>,
    ) -> Result<(CombatObstacle, ObstacleBody), PolygonObstacleAssetError> {
        let shape = live_polygon_shape(paths)?;
        self.prepare_spawn_with_shape(
            entity_id, Some(pose), shape,
        )
    }

    fn prepare_spawn_with_shape(
        &self, entity_id: i64,
        override_pose: Option<Pose>, shape: ShipShape,
    ) -> Result<(CombatObstacle, ObstacleBody), PolygonObstacleAssetError> {
        let body = ObstacleBody::new(
            entity_id,
            override_pose.unwrap_or(self.default_pose),
            self.collision_layer,
            shape,
            Vec2::ZERO,
            0.0,
        )?;
        let obstacle = CombatObstacle {
            entity_id,
            kind: ObstacleKind::StaticObstacle,
            vitals: None,
            size_class: 0,
        };
        Ok((obstacle, body))
    }
}

pub fn live_polygon_shape(paths: Vec<Vec<Vec2>>) -> Result<ShipShape, PolygonObstacleAssetError> {
    if paths.is_empty() || paths.iter().map(Vec::len).sum::<usize>() > 8192 ||
        paths.iter().any(|vertices| vertices.len() < 3 ||
            vertices.iter().any(|v| !v.is_finite()))
    {
        return Err(PolygonObstacleAssetError::InvalidAsset);
    }
    Ok(if paths.len() == 1 {
        ShipShape::Polygon(Arc::from(paths.into_iter().next().unwrap().into_boxed_slice()))
    } else {
        ShipShape::CompoundPolygon(Arc::from(paths.into_iter().map(|path|
            Arc::from(path.into_boxed_slice())).collect::<Vec<_>>().into_boxed_slice()))
    })
}
