use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use bees_host::unity_scene_snapshot::NativePhysicalScene;
use serde_json::Value;

use super::{contextual, invalid, resolve, RunConfig};
use super::unity_library_progress::read_json;

#[derive(Default)]
pub(super) struct CampaignSources {
    pub(super) donors: Vec<Value>,
    pub(super) collision_rows: Option<[u32; 32]>,
}

fn contained(root: &Path, path: PathBuf) -> io::Result<PathBuf> {
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(root) || !canonical.is_file() {
        return Err(invalid("FreePlay campaign source escapes its bundle"));
    }
    Ok(canonical)
}

impl CampaignSources {
    pub(super) fn load(catalogs: &[PathBuf], require_matrix: bool) -> Result<Self, Box<dyn Error>> {
        let mut sources = Self::default();
        let mut visited = HashSet::new();
        for catalog in catalogs {
            let catalog = catalog.canonicalize()?;
            let root = catalog.parent().ok_or_else(|| invalid("campaign catalog has no directory"))?;
            let library: Value = read_json(&catalog, 4 * 1024 * 1024)?;
            let battles = library["battles"].as_array()
                .filter(|battles| !battles.is_empty())
                .ok_or_else(|| invalid("FreePlay campaign catalog has no authored battles"))?;
            for battle in battles {
                let configs = [&battle["config"], &battle["mission"]["on_victory"]["config"],
                    &battle["mission"]["on_defeat"]["config"]];
                for config in configs.into_iter().filter_map(Value::as_str) {
                    let path = contained(root, root.join(config))?;
                    if !visited.insert(path.clone()) { continue; }
                    if visited.len() > 128 {
                        return Err(invalid("FreePlay campaign sources exceed 128 distinct battles").into());
                    }
                    let run: RunConfig = read_json(&path, 1024 * 1024)?;
                    let [level] = run.levels.as_slice() else {
                        return Err(invalid("FreePlay campaign source needs one authored Level").into());
                    };
                    let run_root = path.parent().expect("canonical run file has a directory");
                    let scene_path = contained(root, resolve(run_root, &level.scene))?;
                    for asset in [&run.collision_matrix, &run.stage_palette].into_iter().flatten() {
                        contained(root, resolve(run_root, asset))?;
                    }
                    let mut scene: Value = read_json(&scene_path, 4 * 1024 * 1024)?;
                    if scene["native_game_schema"] != 1 {
                        return Err(invalid("FreePlay campaign source requires native game scenes").into());
                    }
                    let stage = super::load_run_stage_assets(&run, run_root)?;
                    let scene_text = serde_json::to_string(&scene)?;
                    let verified = NativePhysicalScene::parse_scene_with_assets(&scene_text, &stage)
                        .map_err(|error| contextual("FreePlay campaign source scene", error))?;
                    if verified.gameplay_sides() != [1, 2] {
                        return Err(invalid("campaign FreePlay source uses different faction IDs").into());
                    }
                    if require_matrix {
                        let rows = stage.collision_matrix_rows();
                        if sources.collision_rows.is_some_and(|expected| expected != rows) {
                            return Err(invalid("campaign sources disagree on the FreePlay collision matrix").into());
                        }
                        sources.collision_rows = Some(rows);
                    }
                    let fields = scene.as_object_mut().expect("verified native game scene is an object");
                    fields.retain(|key, _| matches!(key.as_str(),
                        "ships" | "squads" | "fleet_templates" | "fleet_template_squads"));
                    sources.donors.push(scene);
                }
            }
        }
        if !catalogs.is_empty() && sources.donors.is_empty() {
            return Err(invalid("campaign catalogs contained no native FreePlay hull sources").into());
        }
        Ok(sources)
    }
}
