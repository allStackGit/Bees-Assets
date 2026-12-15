//! Explicit player-owned training sessions exposed as native game battles.
//!
//! The training controller remains the sole writer of model/checkpoint data.
//! The game launcher only reads its verified publication receipts, then calls
//! the ordinary native battle runner with a fresh player-save output folder.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::RunConfig;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registration {
    schema_version: u32,
    models: Vec<RegisteredModel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisteredModel {
    id: String,
    title: String,
    receipt: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedModelRegistration {
    schema_version: u32,
    id: String,
    title: String,
    receipt: PathBuf,
}

pub(super) struct TrainedGame {
    pub id: String,
    pub title: String,
    pub status: String,
    receipt: Value,
}

pub(super) struct PinnedTrainedGame {
    source: PathBuf,
    run: Value,
    levels: Vec<(u64, i64)>,
    learner_slot: Option<u64>,
    manifest: PathBuf,
    manifest_sha256: String,
    physical_assets: Option<serde_json::Map<String, Value>>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn text_field<'a>(value: &'a Value, name: &str) -> io::Result<&'a str> {
    value.get(name).and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("trained checkpoint receipt is missing a required field"))
}

fn verified_file(path: &str, sha256: &str) -> io::Result<PathBuf> {
    if sha256.len() != 64 || !sha256.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(invalid("trained checkpoint has an invalid SHA-256 identity"));
    }
    let file = Path::new(path);
    if !file.is_absolute() {
        return Err(invalid("trained checkpoint receipt must use absolute artifact paths"));
    }
    let file = file.canonicalize()?;
    if !file.is_file() { return Err(invalid("trained checkpoint artifact is not a file")); }
    let mut hasher = Sha256::new();
    let mut stream = File::open(&file)?;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(sha256) {
        return Err(invalid("trained checkpoint artifact changed after publication"));
    }
    Ok(file)
}

/// A published training run is rooted in the learner's directory; moving
/// those JSON bytes to a player save must not retarget its authored scenes,
/// model weights or worker script. Bind every read-only file dependency to
/// the original verified source *before* archiving the run. A bare Python
/// executable name remains PATH-owned on either operating system.
fn rebase_source_files(run: &mut Value, original_run: &Path) -> io::Result<()> {
    let root = original_run.parent().ok_or_else(||
        invalid("verified trained run has no source directory"))?;
    let resolve = |value: &str| -> io::Result<PathBuf> {
        let path = Path::new(value);
        let file = if path.is_absolute() { path.to_owned() } else { root.join(path) };
        let file = file.canonicalize()?;
        if !file.is_file() {
            return Err(invalid("trained run dependency must be a regular file"));
        }
        Ok(file)
    };
    for field in ["policy_worker", "model_manifest", "collision_matrix", "stage_palette"] {
        if let Some(value) = run.get(field).and_then(Value::as_str).map(str::to_owned) {
            run[field] = json!(resolve(&value)?);
        }
    }
    if let Some(python) = run.get("python").and_then(Value::as_str).map(str::to_owned) {
        let path = Path::new(&python);
        if path.is_absolute() || path.components().count() > 1 {
            // Python uses the invocation path to find a virtual environment.
            // Resolving that symlink can silently select the system runtime.
            run["python"] = json!(super::resolve(root, path));
        }
    }
    for level in run["levels"].as_array_mut()
        .ok_or_else(|| invalid("trained run has no source Levels"))?
    {
        let value = text_field(level, "scene")?.to_owned();
        level["scene"] = json!(resolve(&value)?);
    }
    Ok(())
}

/// Select one authoritative world from a training configuration and keep
/// exactly its first fixed-seed episode. The original run's episode_seeds
/// vector is as long as the trainer's recycle count, so retaining it after
/// setting episodes_per_world=1 would fail LevelConfig::validate_seeds.
fn focus_playable_level(run: &mut Value, selected: usize) -> io::Result<()> {
    let levels = run["levels"].as_array()
        .ok_or_else(|| invalid("trained selection has no authored Levels"))?;
    let level = levels.get(selected)
        .ok_or_else(|| invalid("selected native trained Level is no longer available"))?
        .clone();
    let episodes = run["episodes_per_world"].as_u64()
        .filter(|&count| count > 0)
        .ok_or_else(|| invalid("trained selection has no fixed episode count"))?;
    let rounds = run["max_rounds"].as_u64()
        .filter(|&count| count > 0 && count % episodes == 0)
        .ok_or_else(|| invalid("trained selection has no whole episode budget"))?;
    let mut level = level;
    if let Some(seeds) = level["episode_seeds"].as_array_mut() {
        if seeds.len() as u64 != episodes {
            return Err(invalid("trained source has an invalid episode seed schedule"));
        }
        seeds.truncate(1);
    }
    run["levels"] = json!([level]);
    run["max_rounds"] = json!(rounds / episodes);
    run["episodes_per_world"] = json!(1);
    Ok(())
}

struct ChallengeRoster {
    player_ready: [bool; 2],
    policy_teams: [Option<u64>; 2],
}

impl ChallengeRoster {
    fn inspect(scene: &Value) -> Option<Self> {
        if scene["native_game_schema"].as_u64() != Some(1) ||
            !scene["policy_episode"].is_object() || scene["bee_side"].as_i64() != Some(1) ||
            scene["human_side"].as_i64() != Some(2)
        {
            return None;
        }
        let faction = |entry: &Value| match entry["side"].as_i64() {
            Some(1) => Some(0), Some(2) => Some(1), _ => None,
        };
        let mut ships = [HashMap::new(), HashMap::new()];
        let mut policy_teams = [None, None];
        let mut living_policy = [false; 2];
        let mut invalid_team = [false; 2];
        for ship in scene["ships"].as_array()? {
            let side = faction(ship)?;
            let id = ship["entity_id"].as_i64()?;
            let alive = ship["health"].as_i64().is_none_or(|health| health > 0) && ship["is_dead"] != true;
            ships[side].insert(id, alive);
            if let Some(team) = ship["policy"]["team_id"].as_u64() {
                invalid_team[side] |= team > 1 || policy_teams[side].is_some_and(|prior| prior != team);
                policy_teams[side] = Some(team);
                living_policy[side] |= alive;
            }
        }
        let mut has_squad = [false; 2];
        let mut valid_squads = [true; 2];
        for squad in scene["squads"].as_array()? {
            let side = faction(squad)?;
            let members = squad["members"].as_array()?;
            has_squad[side] |= members.iter().any(|member|
                member.as_i64().and_then(|id| ships[side].get(&id)) == Some(&true));
            valid_squads[side] &= squad["item_id"].is_i64() && !members.is_empty() && members.iter().all(|member|
                member.as_i64().is_some_and(|id| ships[side].contains_key(&id)));
        }
        Some(Self {
            player_ready: std::array::from_fn(|side| has_squad[side] && valid_squads[side]),
            policy_teams: std::array::from_fn(|side| policy_teams[side].filter(|_|
                living_policy[side] && !invalid_team[side])),
        })
    }

    fn opponent_team(&self, level: &Value, player: usize) -> Option<u64> {
        self.policy_teams[1 - player].filter(|team|
            self.player_ready[player] && level["model_slots"].get(team.to_string().as_str()).is_some())
    }
}

impl TrainedGame {
    /// Retain the exact displayed publication across arena selection.
    /// The learner can publish a new round while the player is in a menu.
    pub fn pin(&self) -> Result<PinnedTrainedGame, Box<dyn Error>> {
        let receipt = &self.receipt;
        let record = match receipt["kind"].as_str() {
            Some("native_training_latest_playable" | "native_continual_champion_playable") => receipt,
            Some("native_training_best_evaluated") => &receipt["selected"],
            _ => return Err(invalid("unknown native checkpoint selection").into()),
        };
        let run = verified_file(
            text_field(receipt, "playable_run")?,
            text_field(receipt, "playable_run_sha256")?,
        )?;
        let manifest = verified_file(
            text_field(record, "manifest")?,
            text_field(record, "manifest_sha256")?,
        )?;
        let checkpoint = verified_file(
            text_field(record, "checkpoint")?,
            text_field(record, "checkpoint_sha256")?,
        )?;
        let manifest_bytes = read_gallery_document(&manifest, MAX_GALLERY_RECEIPT_BYTES)?;
        if !format!("{:x}", Sha256::digest(&manifest_bytes)).eq_ignore_ascii_case(
            text_field(record, "manifest_sha256")?,
        ) {
            return Err(invalid("trained manifest changed while opening its publication").into());
        }
        let recorded_model: Value = serde_json::from_slice(&manifest_bytes)?;
        if recorded_model["format"] != "bees-native-model-v1" {
            return Err(invalid("trained game requires an authenticated native model manifest").into());
        }
        let learner_slot = receipt.get("learner_slot").and_then(Value::as_u64);
        let checkpoint_sha = text_field(record, "checkpoint_sha256")?;
        let selected = recorded_model["models"].as_array().is_some_and(|models|
            models.iter().any(|model|
                (model["backend"] == "mlagents" ||
                    (receipt["kind"] == "native_continual_champion_playable" &&
                     model["backend"] == "onnx")) &&
                model["sha256"].as_str() == Some(checkpoint_sha) &&
                learner_slot.is_none_or(|slot| model["slot"].as_u64() == Some(slot)))
        );
        if !selected {
            return Err(invalid("trained checkpoint does not match its model manifest").into());
        }
        let bytes = read_gallery_document(&run, MAX_GALLERY_RUN_BYTES)?;
        if !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(text_field(receipt, "playable_run_sha256")?) {
            return Err(invalid("trained run changed while opening its publication").into());
        }
        let config: RunConfig = serde_json::from_slice(&bytes)?;
        let root = run.parent().ok_or_else(|| invalid("trained run has no directory"))?;
        if config.model_manifest.as_ref().map(|path| super::resolve(root, path).canonicalize())
            .transpose()?.as_ref() != Some(&manifest)
        {
            return Err(invalid("trained run uses a different manifest from its published checkpoint").into());
        }
        if config.levels.is_empty() {
            return Err(invalid("trained game contains no playable Levels").into());
        }
        let physical_assets = receipt.get("physical_assets_sha256").map(|inventory| inventory.as_object()
            .ok_or_else(|| invalid("invalid trained game physical inventory"))).transpose()?;
        if let Some(inventory) = physical_assets {
            let mut names = HashSet::new();
            for asset in config.levels.iter().map(|level| &level.scene)
                .chain(config.collision_matrix.iter()).chain(config.stage_palette.iter())
            {
                let name = asset.to_str()
                    .filter(|name| name.strip_prefix("physical-").and_then(|value|
                        value.strip_suffix(".json")).is_some_and(|digest|
                            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())))
                    .ok_or_else(|| invalid("invalid trained game physical asset name"))?;
                if names.insert(name) {
                    let sha = inventory.get(name).and_then(Value::as_str)
                        .ok_or_else(|| invalid("trained game physical asset is missing from its inventory"))?;
                    let path = root.join(name);
                    if fs::symlink_metadata(&path)?.file_type().is_symlink() {
                        return Err(invalid("trained game physical asset cannot be a symlink").into());
                    }
                    let path = path.to_str().ok_or_else(|| invalid("invalid trained game asset path"))?;
                    verified_file(path, sha)?;
                }
            }
            if names.len() != inventory.len() {
                return Err(invalid("trained game physical assets differ from its inventory").into());
            }
        }
        let _ = checkpoint; // explicit verification is the model identity.
        Ok(PinnedTrainedGame {
            source: run,
            run: serde_json::from_slice(&bytes)?,
            levels: config.levels.iter().map(|level| (level.world_id, level.level_id)).collect(),
            learner_slot,
            manifest,
            manifest_sha256: text_field(record, "manifest_sha256")?.to_owned(),
            physical_assets: physical_assets.cloned(),
        })
    }
}

impl PinnedTrainedGame {
    pub fn playable_levels(&self) -> &[(u64, i64)] {
        &self.levels
    }

    pub fn challenge_levels(&self) -> Result<Vec<[bool; 2]>, Box<dyn Error>> {
        if self.learner_slot.is_none_or(|slot| u32::try_from(slot).is_err()) || self.run["hivemind"].is_object() ||
            self.run["model_updates"].as_array().is_some_and(|updates| !updates.is_empty())
        {
            return Ok(vec![[false; 2]; self.levels.len()]);
        }
        let levels = self.run["levels"].as_array().ok_or_else(|| invalid("trained run lacks arenas"))?;
        let root = self.source.parent().ok_or_else(|| invalid("trained run has no source directory"))?;
        let mut rosters = HashMap::new();
        levels.iter().map(|level| {
            let path = super::resolve(root, Path::new(text_field(level, "scene")?));
            let roster = match rosters.entry(path) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let inspected = (|| -> Result<Option<ChallengeRoster>, Box<dyn Error>> {
                        let source = entry.key().canonicalize()?;
                        let scene = serde_json::from_slice(&self.read_physical_asset(&source)?)?;
                        Ok(ChallengeRoster::inspect(&scene))
                    })();
                    let roster = match inspected {
                        Ok(roster) => roster,
                        Err(error) => {
                            eprintln!("Could not inspect trained challenge arena {}: {error}", entry.key().display());
                            None
                        }
                    };
                    entry.insert(roster)
                }
            };
            Ok(std::array::from_fn(|side| roster.as_ref().is_some_and(|roster|
                roster.opponent_team(level, side).is_some())))
        }).collect()
    }

    pub fn choose_level(&self, mut accepts: impl FnMut(usize) -> bool)
        -> Result<Option<usize>, minifb::Error>
    {
        use bees_host::presentation::{select_library_list, show_library_notice, BattleMenuRow};
        let choices = self.levels.iter().enumerate().filter(|(index, _)| accepts(*index)).collect::<Vec<_>>();
        match choices.as_slice() {
            [] => {
                show_library_notice("No compatible trained arena", &[
                    "This faction needs a playable squad and a policy-controlled opponent.".to_owned(),
                ])?;
                Ok(None)
            }
            [(index, _)] => Ok(Some(*index)),
            _ => {
                let titles = choices.iter().map(|(index, (world, level))|
                    format!("Scenario {}  |  Level {level}  |  World {world}", index + 1)).collect::<Vec<_>>();
                let rows = titles.iter().map(|title| BattleMenuRow { title, status: "", unlocked: true })
                    .collect::<Vec<_>>();
                Ok(select_library_list("Choose a trained arena", &rows, &mut 0, false)?
                    .map(|index| choices[index].0))
            }
        }
    }

    fn rebase_for_archive(&self, run: &mut Value) -> io::Result<()> {
        rebase_source_files(run, &self.source)?;
        let manifest = text_field(run, "model_manifest")?;
        if Path::new(manifest) != self.manifest.as_path() {
            return Err(invalid("trained model manifest changed during arena selection"));
        }
        Ok(())
    }

    fn archive_policy_runtime(run: &mut Value, parent: &Path, uses_mlagents: bool)
        -> Result<usize, Box<dyn Error>>
    {
        let worker = Path::new(text_field(run, "policy_worker")?);
        let relative = Path::new(super::ARCHIVED_POLICY_WORKER);
        if !worker.ends_with(relative) {
            // Manually registered custom workers keep their original runtime.
            return Ok(0);
        }
        let root = worker.ancestors().nth(relative.components().count())
            .ok_or_else(|| invalid("trained policy worker has no runtime root"))?;
        let mut hashes = std::collections::BTreeMap::new();
        for relative in super::policy_runtime_sources(uses_mlagents)? {
            let source = root.join(&relative).canonicalize()?;
            if !source.starts_with(root) || !source.is_file() {
                return Err(invalid("trained policy runtime source escaped its worker root").into());
            }
            let bytes = fs::read(&source)?;
            let target = super::replay_asset_path(parent, &relative, true)?
                .ok_or_else(|| invalid("trained policy runtime archive path is unsafe"))?;
            bees_host::checkpoint_file::persist_new_bytes(&target, &bytes)
                .map_err(|error| super::contextual("archive trained policy runtime", error))?;
            hashes.insert(relative, format!("{:x}", Sha256::digest(&bytes)));
        }
        run["policy_worker"] = json!(super::ARCHIVED_POLICY_WORKER);
        run["policy_runtime_sha256"] = serde_json::to_value(&hashes)?;
        Ok(hashes.len())
    }

    fn archive_policy(&self, run: &mut Value, parent: &Path) -> Result<(), Box<dyn Error>> {
        let started = std::time::Instant::now();
        let bytes = read_gallery_document(&self.manifest, MAX_GALLERY_RECEIPT_BYTES)?;
        if !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(&self.manifest_sha256) {
            return Err(invalid("trained model manifest changed during arena selection").into());
        }
        let mut manifest: Value = serde_json::from_slice(&bytes)?;
        let root = self.manifest.parent().ok_or_else(|| invalid("trained manifest has no directory"))?;
        let models = manifest["models"].as_array_mut().filter(|models| !models.is_empty())
            .ok_or_else(|| invalid("trained manifest has no model slots"))?;
        let uses_mlagents = models.iter().any(|model| model["backend"] == "mlagents");
        let mut copied = HashSet::new();
        for model in models {
            let digest = text_field(model, "sha256")?;
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(invalid("trained model slot has an invalid SHA-256 identity").into());
            }
            let filename = format!("replay-model-{}.model", digest.to_ascii_lowercase());
            if copied.insert(filename.clone()) {
                let source = super::resolve(root, Path::new(text_field(model, "path")?));
                bees_host::checkpoint_file::persist_new_verified_copy(&parent.join(&filename), &source, digest)
                    .map_err(|error| super::contextual("archive trained model checkpoint", error))?;
            }
            model["path"] = json!(filename);
        }
        let name = "replay-model-manifest.json";
        super::persist_new_json(&parent.join(name), &manifest)
            .map_err(|error| super::contextual("archive trained model manifest", error))?;
        run["model_manifest"] = json!(name);
        let runtime_files = Self::archive_policy_runtime(run, parent, uses_mlagents)?;
        println!("{}", json!({
            "kind": "native_trained_policy_archived", "checkpoint_files": copied.len(),
            "runtime_files": runtime_files,
            "source_manifest_sha256": self.manifest_sha256,
            "copy_wall_seconds": started.elapsed().as_secs_f64(),
        }));
        Ok(())
    }

    fn read_physical_asset(&self, path: &Path) -> io::Result<Vec<u8>> {
        let bytes = fs::read(path)?;
        if let Some(inventory) = &self.physical_assets {
            let digest = path.file_name().and_then(|name| name.to_str())
                .and_then(|name| inventory.get(name)).and_then(Value::as_str)
                .ok_or_else(|| invalid("selected trained arena asset is missing from its inventory"))?;
            if !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(digest) {
                return Err(invalid("selected trained arena asset changed during arena selection"));
            }
        }
        Ok(bytes)
    }

    fn archive_source_asset(&self, source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
        let bytes = self.read_physical_asset(source)?;
        bees_host::checkpoint_file::persist_new_bytes(target, &bytes)
            .map_err(|error| super::contextual("archive trained game asset", error))?;
        Ok(())
    }

    fn archive_stage_assets(&self, run: &mut Value, parent: &Path) -> Result<(), Box<dyn Error>> {
        for (field, filename) in [
            ("collision_matrix", "replay-stage-collision-matrix.json"),
            ("stage_palette", "replay-stage-asteroid-palette.json"),
        ] {
            if let Some(source) = run[field].as_str() {
                self.archive_source_asset(Path::new(source), &parent.join(filename))?;
                run[field] = json!(filename);
            }
        }
        Ok(())
    }

    /// Make the selected checkpoint playable from the regular native
    /// library. Only scene controller ownership and policy route change;
    /// CombatWorld, physical assets, source rewards and policy ABI do not.
    /// Freeze the authored scene beside the already archived run so a
    /// future training publication cannot change this battle's replay.
    pub fn archive_challenge(
        &self, parent: &Path, human_side: i32, level_index: usize,
    ) -> Result<PathBuf, Box<dyn Error>> {
        use std::io::Write;
        if !matches!(human_side, 1 | 2) {
            return Err(invalid("trained challenge side must be 1 or 2").into());
        }
        let learner_slot = self.learner_slot
            .ok_or_else(|| invalid("trained challenge receipt lacks a learner model slot"))?;
        let mut run = self.run.clone();
        if run["hivemind"].is_object() || run["model_updates"].as_array()
            .is_some_and(|updates| !updates.is_empty())
        {
            return Err(invalid("interactive trained challenge requires an offline source").into());
        }
        focus_playable_level(&mut run, level_index)?;
        self.rebase_for_archive(&mut run)?;
        let authored_scene = Path::new(text_field(&run["levels"][0], "scene")?);
        let mut scene: Value = serde_json::from_slice(&self.read_physical_asset(authored_scene)?)?;
        let roster = ChallengeRoster::inspect(&scene)
            .ok_or_else(|| invalid("interactive trained challenge needs a native-authored policy scene"))?;
        let team = roster.opponent_team(&run["levels"][0], human_side as usize - 1)
            .ok_or_else(|| invalid("selected faction needs playable squads and a routed policy opponent"))?;
        let ships = scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("trained challenge scene has no ship roster"))?;
        for ship in ships {
            let is_human = ship["side"].as_i64() == Some(i64::from(human_side));
            if is_human {
                ship.as_object_mut().ok_or_else(||
                    invalid("trained challenge ship is not a JSON object"))?
                    .remove("policy");
            }
            ship["user_controlled"] = Value::Bool(is_human);
        }
        let mut human_squads = HashSet::new();
        let squads = scene["squads"].as_array_mut().ok_or_else(||
            invalid("trained challenge scene has no squads"))?;
        let numberable = |squad: &Value| squad["side"].as_i64() == Some(i64::from(human_side)) &&
            squad["is_carrier_squad"] != true;
        // Training removes shortcuts when it gives both sides to policies.
        // Restore source-order shortcuts for normal squads when taking over.
        let number_squads = squads.iter().filter(|squad| numberable(squad))
            .all(|squad| squad["hotkey_number"].is_null());
        let total = u32::try_from(squads.iter().filter(|squad| numberable(squad)).count())?;
        let mut number = 0;
        for squad in squads {
            let is_human = squad["side"].as_i64() == Some(i64::from(human_side));
            squad["user_controlled"] = Value::Bool(is_human);
            squad["can_accept_input"] = Value::Bool(is_human);
            if is_human {
                if number_squads && numberable(squad) {
                    number += 1;
                    squad["hotkey_number"] = json!(number);
                    squad["original_squad_count"] = json!(total);
                }
                let id = squad["item_id"].as_i64()
                    .ok_or_else(|| invalid("trained challenge player squad has no ID"))?;
                human_squads.insert(id);
            } else {
                let source = squad.as_object_mut().ok_or_else(||
                    invalid("trained challenge squad is not a JSON object"))?;
                source.remove("hotkey_number");
                source.remove("original_squad_count");
            }
        }
        scene["local_player_side"] = json!(human_side);
        // This is a genuine playable match with a selected model opponent,
        // not an RL collector. Its real policy routes and authored deadline
        // stay intact, while terminal/draw rules come from the ordinary
        // native game and no frozen training rewards enter the encounter.
        // Match the Python challenge publisher's exact game-scene contract.
        scene["policy_gameplay"] = Value::Bool(true);
        // Source side identity, hulls, weapons, collision objects and
        // original policy coordinate frames stay put.
        let level = &mut run["levels"][0];
        if let Some(queues) = level["scripted_queues"].as_array_mut() {
            queues.retain(|queue| !queue["squad_item_id"].as_i64()
                .is_some_and(|id| human_squads.contains(&id)));
        }
        let slots = level["model_slots"].as_object_mut()
            .ok_or_else(|| invalid("trained challenge source has no policy slots"))?;
        slots.insert(team.to_string(), json!(learner_slot));
        level.as_object_mut().ok_or_else(||
            invalid("trained challenge Level is not an object"))?.remove("groups");

        let run_name = text_field(&run, "run_id")?.to_owned();
        run["run_id"] = json!(format!(
            "{run_name}-challenge-side-{human_side}-level-{}", level_index + 1
        ));
        run["policy_capture"] = Value::Null;
        run["host_recovery_checkpoint"] = json!("native-host-checkpoint.json");
        run["connection_checkpoint"] = json!("challenge-connection.json");
        run["notifications"] = json!("challenge-events.jsonl");
        run["rollout_summary"] = json!("challenge-summary.json");

        let scene_path = parent.join("replay-source-scene.json");
        let mut scene_out = fs::OpenOptions::new().create_new(true)
            .write(true).open(&scene_path)?;
        serde_json::to_writer_pretty(&mut scene_out, &scene)?;
        scene_out.write_all(b"\n")?;
        scene_out.sync_all()?;
        run["levels"][0]["scene"] = json!("replay-source-scene.json");
        self.archive_stage_assets(&mut run, parent)?;
        self.archive_policy(&mut run, parent)?;
        let run_path = parent.join("replay-source-run.json");
        let mut run_out = fs::OpenOptions::new().create_new(true)
            .write(true).open(&run_path)?;
        serde_json::to_writer_pretty(&mut run_out, &run)?;
        run_out.write_all(b"\n")?;
        run_out.sync_all()?;
        Ok(run_path)
    }

    /// Freeze the verified source configuration and its authored scenes,
    /// resolving external model/worker paths relative to the ORIGINAL run
    /// before relocating the file. Later training publications cannot
    /// change this played battle's initial physical world or controller
    /// identity, and replay never silently resolves assets in save-root.
    pub fn archive_playable(&self, parent: &Path, level_index: usize)
        -> Result<PathBuf, Box<dyn Error>>
    {
        use std::io::Write;
        let mut archived_run = self.run.clone();
        focus_playable_level(&mut archived_run, level_index)?;
        self.rebase_for_archive(&mut archived_run)?;
        let run_name = text_field(&archived_run, "run_id")?.to_owned();
        archived_run["run_id"] = json!(format!(
            "{run_name}-original-level-{}", level_index + 1
        ));
        // A selected playable policy is a live game, not a training
        // behavior-capture job. Its sampler and physical World recover
        // together through the existing native host transaction.
        archived_run["policy_capture"] = Value::Null;
        archived_run["host_recovery_checkpoint"] =
            json!("native-host-checkpoint.json");
        let levels = archived_run["levels"].as_array_mut()
            .ok_or_else(|| invalid("trained replay requires source Levels"))?;
        for (index, level) in levels.iter_mut().enumerate() {
            let source = PathBuf::from(text_field(level, "scene")?);
            let filename = format!("replay-level-{index}.scene.json");
            self.archive_source_asset(&source, &parent.join(&filename))?;
            level["scene"] = json!(filename);
        }
        self.archive_stage_assets(&mut archived_run, parent)?;
        self.archive_policy(&mut archived_run, parent)?;
        let archived = parent.join("replay-source-run.json");
        let mut output = fs::OpenOptions::new().write(true).create_new(true)
            .open(&archived)?;
        serde_json::to_writer_pretty(&mut output, &archived_run)?;
        output.write_all(b"\n")?;
        output.sync_all()?;
        Ok(archived)
    }
}

// Keep a finite bound for malformed or externally populated save roots,
// but do not cap ordinary experiment history at just 32 latest/best jobs.
// The existing native library menu already pages its selectable rows.
const MAX_TRAINED_GALLERY_ENTRIES: usize = 4096;
const MAX_GALLERY_REGISTRATION_BYTES: u64 = 64 * 1024;
const MAX_GALLERY_RECEIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GALLERY_RUN_BYTES: u64 = 256 * 1024 * 1024;

fn read_gallery_document(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    crate::private_file::read_bounded_regular_file(path, limit, "native game gallery document")
        .map(|(_, bytes)| bytes)
}

/// Explicit manual registrations and independently published job receipts.
/// Each training job owns one atomic JSON registration under trained-models.d;
/// simultaneous jobs cannot lose each other's entries by rewriting a shared
/// manifest. Only this bounded save-root folder is scanned, never the
/// trainer's workspace or arbitrary assets.
pub(super) fn load(save_root: &Path) -> Result<Vec<TrainedGame>, Box<dyn Error>> {
    let manifest = save_root.join("trained-models.json");
    let mut registrations = if manifest.is_file() {
        match read_gallery_document(&manifest, MAX_GALLERY_RECEIPT_BYTES).ok()
            .and_then(|bytes| serde_json::from_slice::<Registration>(&bytes).ok()) {
            Some(registry) if registry.schema_version == 1 => registry.models,
            _ => {
                eprintln!(
                    "Ignoring unreadable or unsupported native manual gallery {}; independently published checkpoints remain available",
                    manifest.display(),
                );
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    if registrations.len() > MAX_TRAINED_GALLERY_ENTRIES {
        return Err(invalid("native game gallery exceeds its bounded registration inventory").into());
    }

    let published = save_root.join("trained-models.d");
    if published.exists() {
        if !fs::symlink_metadata(&published)?.file_type().is_dir() {
            return Err(invalid("native trained-model publication directory is invalid").into());
        }
        let mut files = Vec::new();
        for entry in fs::read_dir(&published)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|part| part.to_str()) != Some("json") {
                continue; // pending atomic writes are deliberately invisible
            }
            if !entry.file_type()?.is_file() {
                eprintln!(
                    "Ignoring non-regular native training registration {}",
                    path.display(),
                );
                continue;
            }
            files.push(path);
            if registrations.len() + files.len() > MAX_TRAINED_GALLERY_ENTRIES {
                return Err(invalid("native game gallery exceeds its bounded registration inventory").into());
            }
        }
        // read_dir order is OS/filesystem dependent. Stable IDs must give
        // stable menu ordering on Linux and Windows even when 32 learners
        // publish independently while a player is in a native battle.
        files.sort_unstable();
        for path in files {
            // Independent completed jobs publish atomically. A single stale
            // or damaged job entry must not make the entire native game
            // inaccessible, including other valid playable checkpoints.
            let registered = (|| -> Result<RegisteredModel, Box<dyn Error>> {
                let registration: PublishedModelRegistration =
                    serde_json::from_slice(&read_gallery_document(
                        &path, MAX_GALLERY_REGISTRATION_BYTES,
                    )?)?;
                if registration.schema_version != 1 ||
                    path.file_stem().and_then(|part| part.to_str()) != Some(registration.id.as_str()) {
                    return Err(invalid("published model ID differs from its registration filename").into());
                }
                Ok(RegisteredModel {
                    id: registration.id, title: registration.title,
                    receipt: registration.receipt,
                })
            })();
            match registered {
                Ok(registration) => registrations.push(registration),
                Err(error) => eprintln!(
                    "Ignoring invalid native training registration {}: {error}",
                    path.display(),
                ),
            }
        }
    }

    let mut seen = HashSet::new();
    let mut games = Vec::with_capacity(registrations.len());
    for model in registrations {
        if seen.contains(&model.id) {
            eprintln!("Ignoring duplicate native trained-model registration: {}", model.id);
            continue;
        }
        let registered = (|| -> Result<TrainedGame, Box<dyn Error>> {
            if model.id.is_empty() || model.id.len() > 40 ||
                !model.id.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'-' || ch == b'_') ||
                model.title.trim().is_empty() || model.title.len() > 120 ||
                model.receipt.as_os_str().is_empty() {
                return Err(invalid("native trained-model registration has an invalid name").into());
            }
            let receipt = if model.receipt.is_absolute() {
                model.receipt.canonicalize()?
            } else {
                save_root.join(&model.receipt).canonicalize()?
            };
            if !receipt.is_file() {
                return Err(invalid("native trained-model receipt is not a file").into());
            }
            let kind: Value = serde_json::from_slice(&read_gallery_document(
                &receipt, MAX_GALLERY_RECEIPT_BYTES,
            )?)?;
            let (label, counter, unit) = match (kind["schema_version"].as_u64(), kind["kind"].as_str()) {
                (Some(1), Some("native_training_latest_playable")) => ("[Latest checkpoint]", "completed_rounds", "rounds"),
                (Some(1), Some("native_training_best_evaluated")) => ("[Best holdout]", "completed_rounds", "rounds"),
                (Some(1), Some("native_continual_champion_playable")) => ("[Approved champion]", "training_step", "learner rows"),
                _ => return Err(invalid("gallery requires a verified native playable checkpoint receipt").into()),
            };
            let count = kind[counter].as_u64()
                .ok_or_else(|| invalid("trained-model receipt omits completed training count"))?;
            Ok(TrainedGame {
                id: format!("trained-{}", model.id),
                title: model.title.clone(),
                status: format!("  {label}  {count} {unit}"),
                receipt: kind,
            })
        })();
        match registered {
            Ok(game) => {
                seen.insert(model.id);
                games.push(game);
            }
            Err(error) => eprintln!(
                "Ignoring invalid native trained-model registration {}: {error}",
                model.id,
            ),
        }
    }
    Ok(games)
}
