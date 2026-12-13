//! Authoritative game scene asset loader shared by Windows/Linux clients.
//!
//! The editor exports the 2D layer collision matrix and each Stage's exact
//! ordinary asteroid prefab order. The host loads them ONCE at setup;
//! the same collision matrix and authored asteroid pool configure every
//! native Level world, independent of whether it is rendered or headless.
//! No guessed fallback, duplicated Unity physics, or per-tick disk access.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use sha2::{Digest, Sha256};

use bees_gameplay::level_rules::NativeLevelRules;
use bees_sim::asteroid_assets::{
    AsteroidAssetError, CollisionAsteroidCatalog,
};
use bees_sim::asteroid_fragments::{AsteroidFragmentPalette, FragmentError, FragmentSpawnSettings};
use bees_sim::asteroid_spawn::{
    FullAsteroidSpawnError, FullAsteroidStage,
};
use bees_sim::combat_world::{AsteroidFragmentationConfig, CombatWorld, CombatWorldError};
use bees_sim::physics::{CollisionMatrix, CollisionMatrixAssetError};
use bees_sim::collision::Aabb;
use bees_sim::geometry::Vec2;
use bees_sim::ship_assets::{AssetError, ShipAssetCatalog};
use bees_sim::projectile_assets::{ProjectileAssetError, ProjectileAssetCatalog};
use bees_sim::box_obstacle_assets::{BoxObstacleCatalog, BoxObstacleAssetError};
use bees_sim::polygon_obstacle_assets::{PolygonObstacleCatalog, PolygonObstacleAssetError};

// Embedded collider manifests are immutable and identical for every Stage.
// Reuse their already validated Arc-backed geometry across campaign missions,
// parallel training worlds and repeated matches. Stage-specific collision
// matrices, prefab selection, rules and asset digests remain per Stage.
static SHIP_CATALOG: OnceLock<Arc<ShipAssetCatalog>> = OnceLock::new();
static PROJECTILE_CATALOG: OnceLock<Arc<ProjectileAssetCatalog>> = OnceLock::new();
static ASTEROID_CATALOG: OnceLock<Arc<CollisionAsteroidCatalog>> = OnceLock::new();
static BOX_CATALOG: OnceLock<Arc<BoxObstacleCatalog>> = OnceLock::new();
static POLYGON_CATALOG: OnceLock<Arc<PolygonObstacleCatalog>> = OnceLock::new();
static PROJECT_ENVIRONMENT: OnceLock<Result<ProjectEnvironment, ()>> = OnceLock::new();

const PROJECT_ENVIRONMENT_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/unity-freeplay-environment.json"
));

#[derive(serde::Deserialize)]
struct ProjectEnvironment {
    collision_asteroids: ProjectAsteroidPalette,
}

#[derive(serde::Deserialize)]
struct ProjectAsteroidPalette {
    max_speed_exclusive: u32,
    prefab_numbers: Vec<u8>,
    shard_prefab_numbers: Vec<u8>,
    piece_prefab_numbers: Vec<u8>,
}

fn project_environment() -> Option<&'static ProjectEnvironment> {
    PROJECT_ENVIRONMENT.get_or_init(||
        serde_json::from_str(PROJECT_ENVIRONMENT_JSON).map_err(|_| ()))
        .as_ref().ok()
}

/// Real setup work, distinct from in-game simulation steps per second.
/// Cold parses include racing initializations; warm reuse is allocation-free.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct NativeSceneAssetLoadMeasurements {
    pub embedded_catalog_parses: u8,
    pub embedded_catalog_reuses: u8,
    pub elapsed_wall_micros: u64,
}

/// Invalid embedded manifests are still reported through the exact existing
/// typed error. Never cache an error as a default/empty gameplay catalog.
fn shared_catalog<T>(
    cache: &OnceLock<Arc<T>>,
    load: impl FnOnce() -> Result<T, NativeSceneAssetError>,
    measurements: &mut NativeSceneAssetLoadMeasurements,
) -> Result<Arc<T>, NativeSceneAssetError> {
    if let Some(catalog) = cache.get() {
        measurements.embedded_catalog_reuses += 1;
        return Ok(Arc::clone(catalog));
    }
    let loaded = Arc::new(load()?);
    measurements.embedded_catalog_parses += 1;
    Ok(Arc::clone(cache.get_or_init(|| loaded)))
}

#[derive(Debug)]
pub enum NativeSceneAssetError {
    Read { path: PathBuf, error: io::Error },
    AsteroidCatalog(AsteroidAssetError),
    FragmentPalette(FragmentError),
    ShipCatalog(AssetError),
    ProjectileCatalog(ProjectileAssetError),
    BoxCatalog(BoxObstacleAssetError),
    PolygonCatalog(PolygonObstacleAssetError),
    CollisionMatrix(CollisionMatrixAssetError),
    StagePalette(FullAsteroidSpawnError),
}

/// Owned per Stage; cloneable immutable collision configuration and
/// catalog-sharing asteroid pool setup. Scene asset loading happens
/// before any policy decisions or physical simulation steps.
pub struct NativeSceneAssets {
    stage_name: String,
    source_assets_sha256: String,
    collision_matrix: CollisionMatrix,
    asteroid_stage: FullAsteroidStage,
    fragment_palette: AsteroidFragmentPalette,
    ship_catalog: Arc<ShipAssetCatalog>,
    projectile_catalog: Arc<ProjectileAssetCatalog>,
    box_catalog: Arc<BoxObstacleCatalog>,
    polygon_catalog: Arc<PolygonObstacleCatalog>,
    load_measurements: NativeSceneAssetLoadMeasurements,
}

impl NativeSceneAssets {
    /// Original Stage.AsteroidMaxSpeed, imported from the checked-in Stage
    /// prefab. A missing value in native run configuration can inherit this
    /// only when the default Stage prefab palette is also in use.
    pub fn project_asteroid_max_speed_exclusive() -> Option<u32> {
        project_environment()
            .map(|source| source.collision_asteroids.max_speed_exclusive)
    }

    pub fn load(
        unity_collision_matrix_path: &Path,
        unity_stage_palette_path: &Path,
        expected_stage_name: &str,
        authored_map_settings: FragmentSpawnSettings,
    ) -> Result<Self, NativeSceneAssetError> {
        let read = |path: &Path| {
            fs::read_to_string(path).map_err(|error| NativeSceneAssetError::Read {
                path: path.to_path_buf(), error,
            })
        };
        let matrix_json = read(unity_collision_matrix_path)?;
        let stage_json = read(unity_stage_palette_path)?;
        Self::from_asset_json(&matrix_json, &stage_json, expected_stage_name, authored_map_settings)
    }

    /// Native gameplay and training authoring can provide a collision layer
    /// matrix and exact ordered asteroid prefab roster directly. These go
    /// through the same symmetric-matrix and prefab catalog validators as
    /// legacy Stage exports; no second physics or asteroid rules are added.
    pub fn from_native_stage(
        rows: [u32; 32], prefab_numbers: &[u8], expected_stage_name: &str,
        authored_map_settings: FragmentSpawnSettings,
    ) -> Result<Self, NativeSceneAssetError> {
        Self::from_native_stage_with_fragments(
            rows, prefab_numbers, expected_stage_name, authored_map_settings,
            None, None,
        )
    }

    /// Native Stage authoring can provide the ordered breakaway shard and
    /// debris-piece prefab lists alongside its ordinary asteroid roster.
    pub fn from_native_stage_with_fragments(
        rows: [u32; 32], prefab_numbers: &[u8], expected_stage_name: &str,
        authored_map_settings: FragmentSpawnSettings,
        shard_prefab_numbers: Option<&[u8]>,
        piece_prefab_numbers: Option<&[u8]>,
    ) -> Result<Self, NativeSceneAssetError> {
        if shard_prefab_numbers.is_some() != piece_prefab_numbers.is_some() {
            return Err(NativeSceneAssetError::FragmentPalette(FragmentError::InvalidPalette));
        }
        let matrix = serde_json::json!({
            "schema_version": 1,
            "rows": rows,
        }).to_string();
        let mut palette = serde_json::json!({
            "schema_version": 1,
            "stage_name": expected_stage_name,
            "asteroid_max_speed_exclusive":
                authored_map_settings.asteroid_max_speed_exclusive,
            "prefab_numbers": prefab_numbers,
        });
        if let (Some(shards), Some(pieces)) =
            (shard_prefab_numbers, piece_prefab_numbers)
        {
            palette["shard_prefab_numbers"] = serde_json::json!(shards);
            palette["piece_prefab_numbers"] = serde_json::json!(pieces);
        }
        let palette = palette.to_string();
        Self::from_asset_json(&matrix, &palette, expected_stage_name, authored_map_settings)
    }

    /// Use the repository's exported Unity project matrix and Stage prefab
    /// palette wherever a native Stage leaves those shared assets unspecified.
    pub fn from_native_stage_with_project_assets(
        rows: Option<[u32; 32]>, prefab_numbers: Option<&[u8]>, expected_stage_name: &str,
        authored_map_settings: FragmentSpawnSettings,
        shard_prefab_numbers: Option<&[u8]>,
        piece_prefab_numbers: Option<&[u8]>,
    ) -> Result<Self, NativeSceneAssetError> {
        let rows = match rows {
            Some(rows) => rows,
            None => bees_sim::physics::CollisionMatrix::embedded_unity_export()
                .map_err(NativeSceneAssetError::CollisionMatrix)?.rows(),
        };
        let needs_project_palette = prefab_numbers.is_none() ||
            shard_prefab_numbers.is_none() || piece_prefab_numbers.is_none();
        let project_palette = if needs_project_palette {
            let source = project_environment().ok_or_else(||
                NativeSceneAssetError::StagePalette(
                    FullAsteroidSpawnError::InvalidPrefabPalette,
                ))?;
            if source.collision_asteroids.prefab_numbers.is_empty() ||
                source.collision_asteroids.shard_prefab_numbers.is_empty() ||
                source.collision_asteroids.piece_prefab_numbers.is_empty() {
                return Err(NativeSceneAssetError::StagePalette(
                    FullAsteroidSpawnError::InvalidPrefabPalette,
                ));
            }
            Some(&source.collision_asteroids)
        } else { None };
        let prefab_numbers = match (prefab_numbers, project_palette) {
            (Some(value), _) => value,
            (None, Some(palette)) => palette.prefab_numbers.as_slice(),
            (None, None) => return Err(NativeSceneAssetError::StagePalette(
                FullAsteroidSpawnError::InvalidPrefabPalette,
            )),
        };
        let shard_prefab_numbers = match (shard_prefab_numbers, project_palette) {
            (Some(value), _) => Some(value),
            (None, Some(palette)) => Some(palette.shard_prefab_numbers.as_slice()),
            (None, None) => None,
        };
        let piece_prefab_numbers = match (piece_prefab_numbers, project_palette) {
            (Some(value), _) => Some(value),
            (None, Some(palette)) => Some(palette.piece_prefab_numbers.as_slice()),
            (None, None) => None,
        };
        Self::from_native_stage_with_fragments(
            rows, prefab_numbers, expected_stage_name, authored_map_settings,
            shard_prefab_numbers, piece_prefab_numbers,
        )
    }

    pub fn from_asset_json(
        matrix_json: &str, stage_json: &str, expected_stage_name: &str,
        authored_map_settings: FragmentSpawnSettings,
    ) -> Result<Self, NativeSceneAssetError> {
        let started = Instant::now();
        let mut load_measurements = NativeSceneAssetLoadMeasurements::default();
        let collision_matrix = CollisionMatrix::from_unity_export(matrix_json)
            .map_err(NativeSceneAssetError::CollisionMatrix)?;
        let catalog = shared_catalog(&ASTEROID_CATALOG, || {
            CollisionAsteroidCatalog::embedded().map_err(NativeSceneAssetError::AsteroidCatalog)
        }, &mut load_measurements)?;
        let asteroid_stage = FullAsteroidStage::from_unity_export(
            stage_json, expected_stage_name, catalog, authored_map_settings,
        ).map_err(NativeSceneAssetError::StagePalette)?;
        // BreakawayAsteroids/AsteroidPieces belong to Stage.Prefabs, just
        // like CollisionAsteroidPrefabs. Prefer those exact ordered lists
        // from this Stage export; retain the embedded palette only for old
        // exports that predate the two optional fields.
        let fragment_palette = match AsteroidFragmentPalette::from_stage_json(stage_json)
            .map_err(NativeSceneAssetError::FragmentPalette)? {
            Some(palette) => palette,
            None => {
                load_measurements.embedded_catalog_parses += 1;
                AsteroidFragmentPalette::embedded()
                    .map_err(NativeSceneAssetError::FragmentPalette)?
            }
        };
        let ship_catalog = shared_catalog(&SHIP_CATALOG, || {
            ShipAssetCatalog::embedded().map_err(NativeSceneAssetError::ShipCatalog)
        }, &mut load_measurements)?;
        let projectile_catalog = shared_catalog(&PROJECTILE_CATALOG, || {
            ProjectileAssetCatalog::embedded().map_err(NativeSceneAssetError::ProjectileCatalog)
        }, &mut load_measurements)?;
        let box_catalog = shared_catalog(&BOX_CATALOG, || {
            BoxObstacleCatalog::embedded().map_err(NativeSceneAssetError::BoxCatalog)
        }, &mut load_measurements)?;
        let polygon_catalog = shared_catalog(&POLYGON_CATALOG, || {
            PolygonObstacleCatalog::embedded().map_err(NativeSceneAssetError::PolygonCatalog)
        }, &mut load_measurements)?;
        let source_assets_sha256 =
            Self::stage_source_sha256(matrix_json.as_bytes(), stage_json.as_bytes());
        load_measurements.elapsed_wall_micros =
            started.elapsed().as_micros().min(u64::MAX as u128) as u64;
        Ok(Self {
            stage_name: expected_stage_name.to_owned(),
            source_assets_sha256,
            collision_matrix, asteroid_stage, fragment_palette,
            ship_catalog, projectile_catalog, box_catalog, polygon_catalog,
            load_measurements,
        })
    }

    /// The exact same 32-layer physics matrix is installed in the one
    /// NativeLevelRules used by headless and rendered simulation worlds.
    pub fn level_rules(&self) -> NativeLevelRules {
        NativeLevelRules { collision_matrix: self.collision_matrix.clone() }
    }

    pub fn source_assets_sha256(&self) -> &str { &self.source_assets_sha256 }

    pub fn stage_source_sha256(matrix: &[u8], palette: &[u8]) -> String {
        let mut digest = Sha256::new();
        for source in [matrix, palette] {
            digest.update((source.len() as u64).to_le_bytes());
            digest.update(source);
        }
        format!("{:x}", digest.finalize())
    }

    pub fn collision_matrix_rows(&self) -> [u32; 32] {
        self.collision_matrix.rows()
    }

    pub fn stage_name(&self) -> &str { &self.stage_name }

    /// Original Stage.Prefabs.CollisionAsteroidPrefabs is the legal source
    /// palette for both its random asteroid pool and explicitly pre-placed
    /// source asteroids. Keep this ownership in the one loaded Stage.
    pub fn has_stage_asteroid_prefab(&self, prefab: u8) -> bool {
        self.asteroid_stage.prefabs.contains(&prefab)
    }

    pub fn has_stage_shard_prefab(&self, prefab: u8) -> bool {
        self.fragment_palette.shard_prefabs().contains(&prefab)
    }

    /// A pre-placed full asteroid retains its original Create-time speed.
    /// It must belong to the same Stage's [2, 2 + RandomInt(max)) pool
    /// range as a newly spawned asteroid, not merely have a valid prefab.
    pub fn has_stage_asteroid_speed(&self, speed: i32) -> bool {
        let delta = i64::from(speed) -
            i64::from(bees_sim::asteroid_spawn::MINIMUM_ASTEROID_SPEED);
        let max = i64::from(self.asteroid_stage.settings.asteroid_max_speed_exclusive);
        delta >= 0 && (if max == 0 { delta == 0 } else { delta < max })
    }

    /// Source Stage.AsteroidPieces and their Create-time speed range are
    /// independently authored from the collision-asteroid pool.
    pub fn has_stage_piece_prefab(&self, prefab: u8) -> bool {
        self.fragment_palette.piece_prefabs().contains(&prefab)
    }

    pub fn has_stage_fragment_speed(&self, speed: i32) -> bool {
        self.has_stage_asteroid_speed(speed)
    }

    pub fn load_measurements(&self) -> NativeSceneAssetLoadMeasurements {
        self.load_measurements
    }

    pub fn ship_catalog(&self) -> &ShipAssetCatalog { &self.ship_catalog }

    /// Share immutable prefab geometry and sprite sizes among all Levels.
    pub fn shared_ship_catalog(&self) -> Arc<ShipAssetCatalog> {
        Arc::clone(&self.ship_catalog)
    }
    pub fn collision_asteroid_catalog(&self) -> &CollisionAsteroidCatalog {
        &self.asteroid_stage.catalog
    }
    pub fn box_catalog(&self) -> &BoxObstacleCatalog { &self.box_catalog }
    pub fn polygon_catalog(&self) -> &PolygonObstacleCatalog { &self.polygon_catalog }

    pub fn projectile_catalog(&self) -> Arc<ProjectileAssetCatalog> {
        Arc::clone(&self.projectile_catalog)
    }

    /// Register the Stage's source-authored collision asteroid pool in the
    /// canonical world. A new world/episode gets its own pool accounting
    /// while sharing cached immutable polygon assets across worlds.
    pub fn configure_combat_world(
        &self, world: &mut CombatWorld,
    ) -> Result<(), CombatWorldError> {
        self.configure_combat_world_for_map(world, None)
    }

    /// The Stage supplies immutable asteroid prefab identities, maximum
    /// speed and training durability; each Level supplies its own actual
    /// map-local spawn rectangle. No alternate world or random selection
    /// rules are introduced for multi-map headless training.
    pub fn configure_combat_world_for_map(
        &self,
        world: &mut CombatWorld,
        map_geometry: Option<(Aabb, Vec2)>,
    ) -> Result<(), CombatWorldError> {
        let mut stage = self.asteroid_stage.clone();
        if let Some((bounds, half_extents)) = map_geometry {
            stage.settings.map_bounds = bounds;
            stage.settings.half_map_extents = half_extents;
        }
        // Both configurations use the same map-local Stage settings.
        // Extract the fragment inputs before moving the owned Stage into
        // the world; avoid duplicating its authored prefab roster for every
        // parallel physical Level.
        let fragments = AsteroidFragmentationConfig {
            catalog: Arc::clone(&stage.catalog),
            palette: self.fragment_palette.clone(),
            settings: stage.settings,
        };
        world.configure_full_asteroid_stage(stage)?;
        world.configure_asteroid_fragments(fragments)
    }
}
