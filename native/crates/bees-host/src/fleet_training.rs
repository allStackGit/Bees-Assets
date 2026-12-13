//! A native-game entry point into the existing Python MA-POCA pipeline.
//!
//! Fleet battles and checkpoint gallery remain owned by the native game;
//! bootstrap, optimizer, holdout and publication remain solely owned by the
//! Python trainer. A job gets one private output tree and one process.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use bees_host::presentation::{select_library, select_library_list, show_library_notice, BattleMenuRow};
use bees_host::scene_builder::{NativeAuthoredEntity, NativeAuthoredShip};
use bees_host::ship_specials::NativeAuthoredShipSpecial;
use bees_host::unity_scene_snapshot::{NativeLevelLayout, NativePhysicalScene, NativeSourceSquad};
use bees_hivemind::dispatch::LocalCommandKind;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const LOCAL_OPTIMIZER_GPU_LIMIT: usize = 8;
const LOCAL_TORCH_DEVICES: [&str; LOCAL_OPTIMIZER_GPU_LIMIT + 1] = [
    "cpu", "cuda:0", "cuda:1", "cuda:2", "cuda:3",
    "cuda:4", "cuda:5", "cuda:6", "cuda:7",
];
const LOCAL_CUDA_DEVICES: [&str; LOCAL_OPTIMIZER_GPU_LIMIT] = [
    "cuda:0", "cuda:1", "cuda:2", "cuda:3",
    "cuda:4", "cuda:5", "cuda:6", "cuda:7",
];

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message.into())
}

fn choose_count(label: &str, choices: &[u32]) -> Result<Option<u32>, Box<dyn Error>> {
    let titles = choices.iter().map(|number|
        format!("{number}  |  {label}")
    ).collect::<Vec<_>>();
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Training resource]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selection = 0;
    Ok(select_library(&rows, &mut selection, false)?
        .map(|index| choices[index]))
}

struct TrainingBattle {
    path: PathBuf,
    title: String,
    freeplay: Option<super::SavedFreeplayLevel>,
}

impl TrainingBattle {
    fn source_kind(&self) -> &'static str {
        if self.freeplay.is_some() { "freeplay" } else { "fleet_skirmish" }
    }
}

fn bounded_file(path: &Path, max_bytes: u64) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta|
        meta.file_type().is_file() && meta.len() <= max_bytes
    )
}

fn freeplay_training_run(run: &super::RunConfig) -> bool {
    super::can_archive_named_freeplay_level(run) &&
        !super::uses_fish_tank_score(run) &&
        (1..=64).contains(&run.episodes_per_world)
}

fn freeplay_candidate(path: &Path) -> bool {
    bounded_file(path, 1024 * 1024) && fs::read(path).ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .is_some_and(|run| freeplay_training_run(&run))
}

fn archived_freeplay(save_root: &Path) -> Result<Vec<TrainingBattle>, Box<dyn Error>> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for level in super::list_saved_freeplay_levels(save_root)? {
        let path = if level.schema_version == 3 {
            save_root.join("saved-levels").join(&level.source_config)
        } else {
            level.source_config.clone()
        };
        if freeplay_candidate(&path) && seen.insert(path.clone()) {
            candidates.push(TrainingBattle { path, title: level.name.clone(), freeplay: Some(level) });
        }
    }
    let root = save_root.join("battles").join(super::SAVED_FREEPLAY_ROSTER_GAME_ID);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(candidates),
        Err(error) => return Err(error.into()),
    };
    let mut recorded = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let folder = entry.path();
        let marker = folder.join("native-quick-battle-start.json");
        if !bounded_file(&marker, 65536) { continue; }
        let Ok(start) = super::QuickBattleStart::load(&marker) else { continue; };
        let Ok(path) = super::generated_round_source(&root, &start) else { continue; };
        // Rematches pin the same start as their original numbered archive.
        let Ok(folder) = folder.canonicalize() else { continue; };
        if path.parent() != Some(folder.as_path()) || start.remote_host ||
            start.assets_sha256.is_none() || !freeplay_candidate(&path) || !seen.insert(path.clone())
        {
            continue;
        }
        let Some(assets_sha256) = start.assets_sha256 else { continue; };
        let title = format!("FreePlay  |  {}", entry.file_name().to_string_lossy());
        let level = super::SavedFreeplayLevel {
            schema_version: 1,
            name: title.clone(),
            source_config: path.clone(),
            source_sha256: start.source_sha256,
            assets_sha256,
            commander_side: None,
            unity_import_sha256: None,
        };
        recorded.push(TrainingBattle { path, title, freeplay: Some(level) });
    }
    recorded.sort_unstable_by(|a, b| b.path.cmp(&a.path));
    candidates.extend(recorded);
    Ok(candidates)
}

fn embedded_layout(source: &Value) -> io::Result<NativeLevelLayout> {
    if source["layout"].is_null() { return Ok(NativeLevelLayout::default()); }
    Ok(serde_json::from_value(source["layout"].clone())?)
}

fn add_clone_templates(
    templates: &mut HashMap<i64, Value>, layout: &NativeLevelLayout,
    members: &HashMap<i64, Vec<i64>>,
) -> io::Result<()> {
    for clone in &layout.clone_squads {
        let ships = members.get(&clone.source_squad_item_id)
            .filter(|ships| ships.len() == clone.ship_ids.len())
            .ok_or_else(|| invalid("FreePlay clone has no authored squad membership"))?;
        for (original, &id) in ships.iter().zip(&clone.ship_ids) {
            let template = templates.get(original).cloned()
                .ok_or_else(|| invalid("FreePlay clone has no authored hull blueprint"))?;
            templates.insert(id, template);
        }
    }
    Ok(())
}

fn freeplay_hull_templates(
    source: &Value, level_layout: Option<&NativeLevelLayout>,
    scene_bytes: &[u8], assets: &super::NativeSceneAssets,
) -> io::Result<HashMap<i64, Value>> {
    if source["native_game_schema"] != 1 {
        return Err(invalid("FreePlay training requires native authored hull blueprints"));
    }
    let mut templates = source["ships"].as_array().into_iter().flatten()
        .filter_map(|ship| Some((ship["entity_id"].as_i64()?, ship.clone())))
        .collect::<HashMap<_, _>>();
    let layout = embedded_layout(source)?;
    if !layout.clone_squads.is_empty() {
        let original = source["squads"].as_array().into_iter().flatten()
            .filter_map(|row| Some((row["item_id"].as_i64()?,
                row["members"].as_array()?.iter().map(Value::as_i64).collect::<Option<Vec<_>>>()?)))
            .collect::<HashMap<_, _>>();
        add_clone_templates(&mut templates, &layout, &original)?;
    }
    if let Some(layout) = level_layout.filter(|layout| !layout.clone_squads.is_empty()) {
        // Run-level clones use the already-applied scene layout, including
        // merged memberships. Only model-independent blueprints are copied.
        let json = std::str::from_utf8(scene_bytes).map_err(|error|
            super::contextual("FreePlay training scene UTF-8", error))?;
        let base = NativePhysicalScene::parse_scene_with_assets(json, assets)
            .map_err(|error| super::contextual("FreePlay training hull blueprints", error))?;
        let members = base.source_squads.into_iter().map(|squad| (squad.item_id, squad.members))
            .collect::<HashMap<_, _>>();
        add_clone_templates(&mut templates, layout, &members)?;
    }
    Ok(templates)
}

fn clear_roster_layout(layout: &mut NativeLevelLayout) {
    layout.clone_squads.clear();
    layout.merge_squads.clear();
    layout.remove_squads.clear();
    layout.number_squads.clear();
    layout.translate_squads.clear();
}

fn project_deployed_hull(
    mut template: Value, ship: &NativeAuthoredShip, scene: &NativePhysicalScene,
) -> io::Result<Value> {
    let id = ship.entity_id;
    let position = ship.motion.position;
    let formation = scene.authored_formation_offset(id)
        .ok_or_else(|| invalid("replacement FreePlay hull has no deployed formation"))?;
    template["entity_id"] = json!(id);
    template["position"] = json!([position.x, position.y]);
    template["formation_offset"] = json!([formation.x, formation.y]);
    template["fleet_ship_id"] = json!(ship.fleet_ship_id);
    template["persistent_fleet"] = json!(scene.fleet.get(id)
        .is_some_and(|record| record.has_persistent_fleet_value));
    template["user_controlled"] = json!(ship.motion.user_controlled);
    template["cease_fire"] = json!(ship.cease_fire);
    if let Some(weapon) = &ship.special_weapon {
        template["special_weapon"]["weapon_id"] = json!(weapon.weapon_id);
    }
    if let Some(parent) = ship.drone_carrier_id {
        template["drone_carrier_id"] = json!(parent);
    }
    if let Some(NativeAuthoredShipSpecial::Striker { carrier, .. }) = &ship.special {
        template["special"]["carrier_id"] = json!(carrier.carrier_id);
    }
    Ok(template)
}

fn project_deployed_squad(squad: &NativeSourceSquad) -> io::Result<Value> {
    let command_bans = squad.command_bans.iter().flatten().map(|kind|
        (1..=15).find(|&id| LocalCommandKind::from_server_strategy_id(id) == Some(*kind))
            .ok_or_else(|| invalid("replacement FreePlay squad has an unauthored command ban"))
    ).collect::<io::Result<Vec<_>>>()?;
    Ok(json!({
        "item_id": squad.item_id,
        "saved_squad_id": squad.saved_squad_id,
        "side": squad.side,
        "members": squad.members,
        "shooting_strategy_id": squad.shooting.id,
        "custom_color_rgb": squad.custom_color_rgb,
        "user_controlled": squad.player_permissions.user_controlled,
        "can_accept_input": squad.player_permissions.can_accept_input,
        "locked_on": squad.player_permissions.locked_on,
        "should_chase": squad.should_chase,
        "cease_fire": squad.cease_fire.unwrap_or_default(),
        "hotkey_number": squad.hotkey_number,
        "original_squad_count": squad.original_squad_count,
        "matching_speed": squad.matching_speed,
        "hivemind": squad.hivemind,
        "command_bans": command_bans,
        "is_carrier_squad": squad.is_carrier_squad.unwrap_or_default(),
    }))
}

fn freeze_freeplay_roster(
    draft: &mut super::SavedFreeplayVariant, run: &super::RunConfig,
) -> Result<(), Box<dyn Error>> {
    let mut level: super::LevelConfig = serde_json::from_value(draft.run["levels"][0].clone())?;
    let plans = [level.freeplay_deployment.as_ref(), level.freeplay_opponent_deployment.as_ref()];
    if plans.iter().all(|plan| plan.is_none()) && level.freeplay_commander_side.is_none() {
        return Ok(());
    }
    let assets = super::load_frozen_freeplay_stage(run, &draft.assets)?;
    let mut scene = super::parse_frozen_freeplay_scene(draft, &level, &assets)?;
    let commander = super::effective_freeplay_commander(&level, &scene, plans[1]);
    let bytes = draft.asset(&level.scene)?;
    let mut authored: Value = serde_json::from_slice(bytes)?;
    let mut templates = freeplay_hull_templates(&authored, level.native_layout.as_ref(), bytes, &assets)?;
    let mut imported = Vec::new();
    let mut donor_templates = HashMap::new();
    if plans.iter().any(|plan| plan.is_some()) {
        let retired = super::apply_freeplay_deployments_with_hulls(&level, &mut scene, &assets, plans,
            |slot, side, plan| {
                let (key, path) = slot.asset();
                let bytes = draft.asset(Path::new(path))?;
                let donor = super::parse_freeplay_donor(bytes, plan, side, &assets)?;
                let authored = serde_json::from_slice(bytes)?;
                donor_templates.insert(key,
                    freeplay_hull_templates(&authored, plan.layout.as_ref(), bytes, &assets)?);
                Ok(std::borrow::Cow::Owned(donor))
            },
            |slot, template, deployed| imported.push((slot.asset().0, template, deployed)),
        )?;
        level.scripted_queues.retain(|queue| !retired.contains(&queue.squad_item_id));
    }
    let player_donor_side = level.freeplay_deployment.as_ref()
        .filter(|plan| plan.donor.is_some()).map(|plan| plan.side);
    let validate_before_switch = level.supply_capacity.filter(|capacity|
        commander.is_some_and(|side| side != capacity.player_side) &&
        matches!(capacity.basis, super::SupplyCapacityBasis::SavedSquads) &&
        player_donor_side.is_none());
    if let Some(capacity) = validate_before_switch {
        super::validate_source_supply_capacity(&scene, capacity)?;
    }
    if let Some(side) = commander {
        super::apply_freeplay_commander(&mut level, &mut scene, side)?;
        authored["local_player_side"] = json!(side);
    }
    if let Some(mut capacity) = level.supply_capacity {
        if player_donor_side == Some(capacity.player_side) {
            capacity.basis = super::SupplyCapacityBasis::StartingFleet;
            level.supply_capacity = Some(capacity);
        }
        if validate_before_switch.is_none() {
            super::validate_source_supply_capacity(&scene, capacity)?;
        }
        if let Some(plan) = level.freeplay_opponent_deployment.as_ref() {
            super::validate_source_supply_capacity(&scene, super::SourceSupplyCapacity {
                player_side: plan.side, basis: super::SupplyCapacityBasis::StartingFleet, ..capacity
            })?;
        }
    }
    // The shared setup resolved cloning, merges and translations before
    // fleet selection. Persist that final roster and keep terrain edits
    // with their original native loaders.
    if let Some(layout) = level.native_layout.as_mut() {
        clear_roster_layout(layout);
    }
    if !authored["layout"].is_null() {
        let mut layout = embedded_layout(&authored)?;
        clear_roster_layout(&mut layout);
        authored["layout"] = serde_json::to_value(layout)?;
    }
    for (key, template, id) in imported {
        let hull = donor_templates.get(key).and_then(|rows| rows.get(&template)).cloned()
            .ok_or_else(|| invalid("deployed FreePlay hull has no original blueprint"))?;
        templates.insert(id, hull);
    }
    let ships = scene.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some(ship),
        _ => None,
    }).collect::<Vec<_>>();
    authored["ships"] = Value::Array(ships.iter().map(|ship| {
        let template = templates.remove(&ship.entity_id)
            .ok_or_else(|| invalid("edited FreePlay hull has no authored blueprint"))?;
        project_deployed_hull(template, ship, &scene)
    }).collect::<io::Result<_>>()?);
    authored["squads"] = Value::Array(scene.source_squads.iter()
        .map(project_deployed_squad).collect::<io::Result<_>>()?);
    let ships = ships.into_iter().map(|ship| (ship.entity_id, ship)).collect::<HashMap<_, _>>();
    let squads = scene.source_squads.iter().map(|squad| (squad.item_id, squad))
        .collect::<HashMap<_, _>>();
    draft.replace_asset(&level.scene, serde_json::to_vec(&authored)?)?;
    // Reload through the ordinary source parser and check the properties
    // that changed during deployment, including command ownership and IDs.
    let prepared = super::parse_frozen_freeplay_scene(draft, &level, &assets)?;
    let prepared_ships = prepared.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) => Some(ship),
        _ => None,
    }).collect::<Vec<_>>();
    if prepared_ships.len() != ships.len() || prepared_ships.iter().any(|ship|
        ships.get(&ship.entity_id).is_none_or(|live|
            ship.motion.position != live.motion.position ||
            ship.motion.user_controlled != live.motion.user_controlled ||
            ship.fleet_ship_id != live.fleet_ship_id ||
            ship.special_weapon.map(|weapon| weapon.weapon_id) !=
                live.special_weapon.map(|weapon| weapon.weapon_id) ||
            prepared.authored_formation_offset(ship.entity_id) !=
                scene.authored_formation_offset(ship.entity_id)
        )) || prepared.source_squads.len() != squads.len() ||
        prepared.source_squads.iter().any(|squad| squads.get(&squad.item_id).is_none_or(|live|
            squad.members != live.members ||
            squad.player_permissions.user_controlled != live.player_permissions.user_controlled ||
            squad.player_permissions.can_accept_input != live.player_permissions.can_accept_input
        ))
    {
        return Err(invalid("frozen FreePlay roster differs from the native deployment").into());
    }
    let next_squad = scene.source_squads.iter().map(|squad| squad.item_id)
        .max().unwrap_or(0).checked_add(1).filter(|&id| id < i64::MAX)
        .ok_or_else(|| invalid("deployed FreePlay squad IDs exhausted"))?;
    draft.run["next_squad_item_id"] = json!(next_squad.max(run.next_squad_item_id));
    for slot in super::FreeplayFleetSlot::ALL {
        draft.set_donor(slot, None);
    }
    let output = draft.run["levels"][0].as_object_mut()
        .ok_or_else(|| invalid("edited FreePlay Level has no run document"))?;
    for key in ["freeplay_deployment", "freeplay_opponent_deployment", "freeplay_commander_side"] {
        output.remove(key);
    }
    output.insert("scripted_queues".to_owned(), serde_json::to_value(&level.scripted_queues)?);
    if let Some(layout) = &level.native_layout {
        output.insert("native_layout".to_owned(), serde_json::to_value(layout)?);
    }
    if let Some(capacity) = level.supply_capacity {
        output.insert("supply_capacity".to_owned(), serde_json::to_value(capacity)?);
    }
    Ok(())
}

struct FrozenTrainingBattle {
    run: Value,
    assets: Vec<(PathBuf, Vec<u8>)>,
}

impl FrozenTrainingBattle {
    fn choose(
        save_root: &Path, level: &super::SavedFreeplayLevel,
        fleets: &[&super::recorded_library::RecordedBattle],
        access: Option<&super::FreeplayRosterAccess<'_>>,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        let source = super::verify_saved_freeplay_level(save_root, level)?;
        let bytes = fs::read(&source)?;
        if format!("{:x}", Sha256::digest(&bytes)) != level.source_sha256 {
            return Err(invalid("saved FreePlay Level changed during training selection").into());
        }
        let run: super::RunConfig = serde_json::from_slice(&bytes)?;
        if !freeplay_training_run(&run) {
            return Err(invalid("saved FreePlay Level is not an authored training battle").into());
        }
        let root = source.parent().ok_or_else(|| invalid("missing FreePlay source folder"))?;
        let mut draft = super::SavedFreeplayVariant {
            assets: super::capture_saved_freeplay_assets(root, &run, level)?,
            run: serde_json::from_slice(&bytes)?,
        };
        draft.detach_owned_fleet();
        let mut owned_side = None;
        if let Some(access) = access.filter(|access|
            run.episodes_per_world == 1 && access.unlocked.iter().any(|&unlocked| unlocked))
        {
            let options = [
                BattleMenuRow { title: "Use the saved fleets", status: "", unlocked: true },
                BattleMenuRow { title: "Select from my Bee fleet", status: "", unlocked: access.unlocked[0] },
                BattleMenuRow { title: "Select from my Human fleet", status: "", unlocked: access.unlocked[1] },
            ];
            let mut selected = 0;
            loop {
                let Some(choice) = select_library_list("Training fleets", &options, &mut selected, false)?
                    else { return Ok(None); };
                if choice == 0 { break; }
                let side = choice as i32;
                let prepared = {
                    let root = save_root.join("battles").join(super::SAVED_FREEPLAY_ROSTER_GAME_ID);
                    let _writer = super::battle_catalog::CampaignWriterLease::acquire(&root)?;
                    super::unity_freeplay::choose_owned_training_deployment(&draft, access, side)?
                };
                match prepared {
                    Some(super::SavedFreeplaySelection::Variant(rebuilt)) => {
                        draft = rebuilt;
                        owned_side = Some(side);
                        break;
                    }
                    Some(super::SavedFreeplaySelection::Cancelled) => continue,
                    _ => show_library_notice("No owned fleet can deploy", &[
                        "Choose the saved fleets or try the other faction.".to_owned(),
                    ])?,
                }
            }
        }
        let Some(edited) = super::choose_freeplay_rosters(
            &mut draft, &level.name, fleets, super::FreeplayRosterUse::Training,
        )? else { return Ok(None); };
        let started = std::time::Instant::now();
        let run: super::RunConfig = serde_json::from_value(draft.run.clone())?;
        freeze_freeplay_roster(&mut draft, &run)?;
        println!("{}", json!({
            "kind": "native_training_freeplay_roster_frozen", "edited": edited || owned_side.is_some(),
            "owned_fleet_side": owned_side,
            "freeze_wall_seconds": started.elapsed().as_secs_f64(),
        }));
        let super::SavedFreeplayVariant { run: mut document, mut assets } = draft;
        // Archive the selected bytes within the job. Preparation and retry
        // can then use the same Stage even if the user deletes the Level.
        let names = if run.native_stage.is_some() {
            &["scene.json"][..]
        } else {
            &["scene.json", super::SAVED_LEVEL_MATRIX, super::SAVED_LEVEL_PALETTE][..]
        };
        if assets.len() != names.len() {
            return Err(invalid("unexpected saved FreePlay training assets").into());
        }
        for ((path, _), name) in assets.iter_mut().zip(names) {
            *path = PathBuf::from(*name);
        }
        document["levels"][0]["scene"] = json!(names[0]);
        if names.len() == 3 {
            document["collision_matrix"] = json!(names[1]);
            document["stage_palette"] = json!(names[2]);
        }
        Ok(Some(Self { run: document, assets }))
    }

    fn persist(self, job: &Path) -> Result<(PathBuf, BTreeMap<PathBuf, String>), Box<dyn Error>> {
        let folder = job.join("source");
        fs::create_dir(&folder)?;
        let mut digests = BTreeMap::new();
        for (name, bytes) in self.assets {
            bees_host::checkpoint_file::persist_new_bytes(&folder.join(&name), &bytes)
                .map_err(|error| super::contextual("training FreePlay asset", error))?;
            digests.insert(name, format!("{:x}", Sha256::digest(&bytes)));
        }
        let name = PathBuf::from("run.json");
        let source = folder.join(&name);
        super::persist_new_json(&source, &self.run)
            .map_err(|error| super::contextual("training FreePlay source", error))?;
        digests.insert(name, sha256_file(&source)?);
        Ok((source, digests))
    }
}

fn archived_battles(save_root: &Path) -> Result<Vec<TrainingBattle>, Box<dyn Error>> {
    let root = save_root.join("battles").join("fleet-skirmish");
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut battles = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() ||
            !entry.file_name().to_string_lossy().starts_with("battle-")
        {
            continue;
        }
        let run_path = entry.path().join("replay-source-run.json");
        // One interrupted or damaged historical save must not prevent
        // training from every other archived battle. Read only the same
        // bounded regular run files that the native replay gallery accepts.
        if !fs::symlink_metadata(&run_path).is_ok_and(|meta|
            meta.file_type().is_file() && meta.len() <= 1024 * 1024
        ) {
            continue;
        }
        let run: Value = match fs::read(&run_path)
            .ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()) {
            Some(run) => run,
            None => {
                eprintln!("Skipping damaged saved native fleet battle: {}", run_path.display());
                continue;
            }
        };
        let Some(levels) = run["levels"].as_array() else { continue };
        if !matches!(run["episodes_per_world"].as_u64(), Some(1..=64)) ||
            !run["run_id"].as_str().is_some_and(|id| id.starts_with("native-fleet-")) ||
            levels.len() != 1 ||
            (!levels[0]["reinforcements"].is_null() &&
             !levels[0]["reinforcements"].is_array()) ||
            (!levels[0]["survival"].is_null() && !levels[0]["extraction"].is_null())
        {
            continue;
        }
        let Some(scene_ref) = levels[0]["scene"].as_str() else { continue };
        let scene_path = if Path::new(scene_ref).is_absolute() {
            PathBuf::from(scene_ref)
        } else {
            entry.path().join(scene_ref)
        };
        if !fs::symlink_metadata(&scene_path).is_ok_and(|meta|
            meta.file_type().is_file() && meta.len() <= 4 * 1024 * 1024
        ) {
            continue;
        }
        let title = format!(
            "{}  |  {}",
            entry.file_name().to_string_lossy(),
            run["run_id"].as_str().unwrap_or("Fleet Skirmish"),
        );
        battles.push(TrainingBattle { path: run_path, title, freeplay: None });
    }
    battles.sort_unstable_by(|a, b| b.path.cmp(&a.path));
    Ok(battles)
}

/// Resolve tooling at runtime: never bake the developer's checkout path into
/// a Windows/Linux game executable. Packaged games can ship tools alongside
/// their binary, or the user can point BEES_NATIVE_TOOLS to the existing
/// project directory. No separate learner implementation is introduced.
fn converter_script() -> Result<PathBuf, Box<dyn Error>> {
    let mut roots = Vec::new();
    if let Some(root) = env::var_os("BEES_NATIVE_TOOLS") {
        roots.push(PathBuf::from(root));
    }
    let cwd = env::current_dir()?;
    roots.push(cwd.join("native").join("tools"));
    roots.push(cwd.join("tools"));
    if let Some(parent) = env::current_exe()?.parent() {
        roots.push(parent.join("tools"));
        roots.push(parent.join("native").join("tools"));
    }
    for root in roots {
        let path = root.join("prepare_fleet_training.py");
        if path.is_file() {
            return Ok(path.canonicalize()?);
        }
    }
    Err(invalid(
        "native MA-POCA tools not installed; provide BEES_NATIVE_TOOLS pointing to native/tools",
    ).into())
}


fn approved_hub_plan() -> Result<Option<(PathBuf, String, u16, String)>, Box<dyn Error>> {
    let Some(path) = env::var_os("BEES_NATIVE_HUB_PLAN") else {
        return Ok(None);
    };
    let plan = PathBuf::from(path).canonicalize()?;
    let bytes = fs::read(&plan)?;
    let source: Value = serde_json::from_slice(&bytes)?;
    let collectors = source["collectors"].as_array();
    if source["schema_version"].as_u64() != Some(1) ||
        source["kind"].as_str() != Some("native_hub_round_dispatch") ||
        source["schedule_start"].as_bool() != Some(true) ||
        source["confirm_unattended_start"].as_bool() != Some(true) ||
        source["confirm_gpu_start"].as_bool().is_none() ||
        !collectors.is_some_and(|items| (1..=16).contains(&items.len()))
    {
        return Err(invalid(
            "native Hub plan requires 1-16 allocated machines and explicit unattended Start approval"
        ).into());
    }
    let listener = env::var("BEES_NATIVE_BUNDLE_LISTEN").map_err(|_|
        invalid("Hub fleet training requires BEES_NATIVE_BUNDLE_LISTEN=HOST:PORT")
    )?;
    let token = env::var("BEES_NATIVE_BUNDLE_TOKEN").map_err(|_|
        invalid("Hub fleet training requires an operator-owned BEES_NATIVE_BUNDLE_TOKEN")
    )?;
    if !(32..=256).contains(&token.len()) ||
        !token.bytes().all(|ch| (33..=126).contains(&ch)) {
        return Err(invalid("native collector bundle token must be 32..256 printable ASCII characters").into());
    }
    if listener.is_empty() || listener.len() > 255 ||
        !listener.rsplit_once(':').is_some_and(|(host, port)|
            !host.is_empty() && port.parse::<u16>().is_ok_and(|n| n != 0))
    {
        return Err(invalid("native collector receiver requires valid HOST:PORT").into());
    }
    let port = match env::var("BEES_NATIVE_HUB_PORT") {
        Ok(value) => value.parse::<u16>().ok().filter(|value| *value > 0)
            .ok_or_else(|| invalid("BEES_NATIVE_HUB_PORT must be between 1 and 65535"))?,
        Err(env::VarError::NotPresent) => 7148,
        Err(error) => return Err(error.into()),
    };
    Ok(Some((plan, listener, port, format!("{:x}", Sha256::digest(&bytes)))))
}

/// All machine allocation and start authorization stays in the unchanged
/// user-approved Hub plan. The native game chooses only the aggregate World
/// budget and forwards it to the already existing native Hub coordinator.
fn hub_arguments(
    command: &mut Command, job: &Path, source: &Value,
) -> Result<(), Box<dyn Error>> {
    let plan = PathBuf::from(source["hub_plan"].as_str()
        .ok_or_else(|| invalid("Hub training invocation is missing its approved plan"))?);
    let bytes = fs::read(&plan)?;
    let expected = source["hub_plan_sha256"].as_str()
        .ok_or_else(|| invalid("Hub training invocation is missing pinned plan identity"))?;
    if format!("{:x}", Sha256::digest(&bytes)) != expected {
        return Err(invalid("approved Hub machine allocation changed since native training selection").into());
    }
    let listener = source["hub_receiver_listen"].as_str()
        .ok_or_else(|| invalid("native collector upload receiver is missing"))?;
    let port = source["hub_port"].as_u64()
        .filter(|value| (1..=65535).contains(value))
        .ok_or_else(|| invalid("native Hub operator port is invalid"))?;
    // None delegates sizing to train_policy_session's existing Hub
    // allocator, which derives an initial bounded World population from
    // each machine's approved CPU and RAM lease. A manually selected
    // budget remains exact and the same approved collector partitioner
    // validates whether every machine can receive its share.
    let worlds = if source["hub_worlds"].is_null() {
        None
    } else {
        Some(source["hub_worlds"].as_u64()
            .filter(|value| (1..=16384).contains(value))
            .ok_or_else(|| invalid("native Hub World budget is invalid"))?)
    };
    // The learner receives archives over its authenticated streaming
    // receiver. These are separate per-job directories, not shared
    // checkpoints or uncontrolled writes to Experiment Hub's data root.
    let inbox = job.join("bundle-inbox");
    let outbox = job.join("collector-input-outbox");
    fs::create_dir_all(&inbox)?;
    fs::create_dir_all(&outbox)?;
    if let Some(worlds) = worlds {
        command.arg("--hub-auto-worlds").arg(worlds.to_string());
    }
    command.arg("--bundle-inbox").arg(inbox)
        .arg("--collector-input-outbox").arg(outbox)
        .arg("--bundle-receiver-listen").arg(listener)
        .arg("--hub-dispatch-plan").arg(plan)
        .arg("--hub-dispatch-port").arg(port.to_string())
        .arg("--auto-balance-collectors");
    Ok(())
}

fn valid_torch_device(device: &str) -> bool {
    // CUDA and ROCm use the same PyTorch device names. The training
    // interpreter validates actual availability before using a chosen
    // device; the game does not guess PCI or visible GPU topology.
    device == "cpu" || device == "cuda" ||
        device.strip_prefix("cuda:")
            .and_then(|index| index.parse::<usize>().ok())
            .is_some_and(|index| index < LOCAL_OPTIMIZER_GPU_LIMIT)
}

fn is_local_cuda_device(device: &str) -> bool {
    LOCAL_CUDA_DEVICES.contains(&device)
}

fn append_training_arguments(
    command: &mut Command, job: &Path, recipe: &Value,
) -> Result<(), Box<dyn Error>> {
    // First launch and resume must execute the same immutable training recipe.
    let rounds = recipe["rounds"].as_u64()
        .filter(|n| (1..=99_999).contains(n))
        .ok_or_else(|| invalid("invalid training round count"))?;
    let side = recipe["learner_side"].as_u64().unwrap_or(1);
    if ![1, 2].contains(&side) || recipe["evaluation_side"].as_u64() != Some(side) {
        return Err(invalid("training learner and holdout sides do not match").into());
    }
    // Generated fixed-seed holdouts are the trainer's own CombatWorld arenas,
    // not another evaluation engine or a second battle lifecycle.
    let holdout_worlds = recipe["holdout_worlds"].as_u64()
        .filter(|worlds| matches!(*worlds, 8 | 16 | 32 | 64 | 128))
        .ok_or_else(|| invalid("invalid native fixed-holdout arena count"))?;
    let slot = side - 1;
    // Native Simulation resets the original CombatWorld and policy routing
    // after each episode without respawning a process or reloading weights.
    // Keep this part of the immutable model bootstrap identity on resume.
    let episodes = recipe["episodes_per_world"].as_u64().unwrap_or(1);
    if ![1, 2, 4, 8, 16].contains(&episodes) {
        return Err(invalid("invalid native episodes-per-arena count").into());
    }
    command.arg("--operator-stop-file").arg(job.join("stop.request"))
        .arg("--episodes-per-world").arg(episodes.to_string())
        .arg("--train-rounds").arg(rounds.to_string())
        .arg("--learner-slot").arg(slot.to_string());
    if !recipe["self_play_refresh_every"].is_null() {
        let every = recipe["self_play_refresh_every"].as_u64()
            .filter(|n| rounds > 1 && (1..=99_999).contains(n))
            .ok_or_else(|| invalid("invalid self-play refresh interval"))?;
        command.arg("--self-play-opponent-slot").arg((1-slot).to_string())
            .arg("--self-play-refresh-every").arg(every.to_string());
    }
    if !recipe["early_stop_patience"].is_null() {
        let patience = recipe["early_stop_patience"].as_u64()
            .filter(|n| rounds >= 10 && (1..=99_999).contains(n))
            .ok_or_else(|| invalid("invalid fixed-holdout early stopping policy"))?;
        command.arg("--early-stop-patience").arg(patience.to_string());
    }
    let evaluation_every = recipe["evaluation_every"].as_u64().unwrap_or(1);
    if ![1, 2, 5, 10, 25, 50, 100, 250, 500, 1000].contains(&evaluation_every) ||
        evaluation_every > rounds
    {
        return Err(invalid("invalid native fixed-holdout evaluation cadence").into());
    }
    command.arg("--evaluation-every").arg(evaluation_every.to_string());
    if !recipe["evaluation_physics_workers"].is_null() {
        let n = recipe["evaluation_physics_workers"].as_u64()
            .filter(|n| (1..=128).contains(n) && *n <= holdout_worlds)
            .ok_or_else(|| invalid("invalid in-game native holdout worker allocation"))?;
        command.arg("--evaluation-physics-workers").arg(n.to_string());
    }
    // Keep the fixed holdout on its separately selected physical device;
    // training and resume must both forward this immutable job setting.
    if let Some(device) = recipe["evaluation_inference_device"].as_str() {
        if !valid_torch_device(device) || device == "cuda" {
            return Err(invalid("invalid native holdout inference device").into());
        }
        command.arg("--evaluation-inference-device").arg(device);
    } else if !recipe["evaluation_inference_device"].is_null() {
        return Err(invalid("invalid native holdout inference device").into());
    }
    if !recipe["monitor_evaluation_gpus"].is_null() {
        let gpus = recipe["monitor_evaluation_gpus"].as_array()
            .filter(|gpus| (2..=4).contains(&gpus.len()))
            .ok_or_else(|| invalid("invalid native monitoring GPU allocation"))?;
        let mut seen = std::collections::HashSet::new();
        for gpu in gpus {
            let name = gpu.as_str()
                .filter(|gpu| is_local_cuda_device(gpu))
                .ok_or_else(|| invalid("native monitor requires a supported CUDA/ROCm GPU"))?;
            if !seen.insert(name) {
                return Err(invalid("native monitor GPUs must be distinct").into());
            }
        }
        if recipe["rollout_binary"].is_null() {
            return Err(invalid("parallel native monitoring requires a compiled rollout binary").into());
        }
        command.arg("--parallel-monitor-suites").arg(gpus.len().to_string());
        command.arg("--monitor-evaluation-gpus");
        for gpu in gpus {
            command.arg(gpu.as_str().expect("validated GPU string"));
        }
    }
    if recipe["hub_plan"].is_string() {
        if !recipe["worlds"].is_null() || !recipe["physics_workers"].is_null() ||
            !recipe["rollout_processes"].is_null()
        {
            return Err(invalid("Hub allocation cannot also claim local CPU workers").into());
        }
        hub_arguments(command, job, recipe)?;
    } else {
        if !recipe["hub_worlds"].is_null() {
            return Err(invalid("local allocation cannot claim distributed Worlds").into());
        }
        let worlds = recipe["worlds"].as_u64()
            .filter(|n| (1..=1024).contains(n))
            .ok_or_else(|| invalid("invalid native local World count"))?;
        let physics = recipe["physics_workers"].as_u64()
            .filter(|n| (1..=128).contains(n))
            .ok_or_else(|| invalid("invalid native physics worker count"))?;
        command.arg("--rollout-worlds").arg(worlds.to_string())
            .arg("--physics-workers").arg(physics.to_string());
        if !recipe["rollout_processes"].is_null() {
            let processes = recipe["rollout_processes"].as_u64()
                .filter(|n| (1..=256).contains(n) && *n <= worlds)
                .ok_or_else(|| invalid("invalid native rollout process count"))?;
            if recipe["rollout_binary"].is_null() {
                return Err(invalid("native rollout processes require a compiled binary").into());
            }
            command.arg("--rollout-workers").arg(processes.to_string());
        }
    }
    // The learner's local holdout evaluator always needs the same native
    // binary, even when its training experience comes entirely from Hub.
    // This is NOT a Hub collector allocation or remote process request.
    if !recipe["rollout_binary"].is_null() {
        let binary = PathBuf::from(recipe["rollout_binary"].as_str()
            .ok_or_else(|| invalid("invalid native rollout executable path"))?);
        let expected = recipe["rollout_binary_sha256"].as_str()
            .ok_or_else(|| invalid("missing pinned native rollout executable identity"))?;
        if !binary.is_file() || sha256_file(&binary)? != expected {
            return Err(invalid("compiled native rollout executable changed since training selection").into());
        }
        command.arg("--rollout-binary").arg(binary);
    } else if !recipe["rollout_binary_sha256"].is_null() {
        return Err(invalid("native rollout executable digest has no binary").into());
    }
    if !recipe["curriculum_plan"].is_null() {
        let plan = PathBuf::from(recipe["curriculum_plan"].as_str()
            .ok_or_else(|| invalid("invalid source-authored Stage curriculum plan"))?);
        let expected = recipe["curriculum_plan_sha256"].as_str()
            .ok_or_else(|| invalid("native curriculum plan has no pinned source identity"))?;
        if !plan.is_file() || sha256_file(&plan)? != expected {
            return Err(invalid("native curriculum plan changed after experiment selection").into());
        }
        command.arg("--curriculum-plan").arg(plan);
    } else if !recipe["curriculum_plan_sha256"].is_null() {
        return Err(invalid("native curriculum has a digest without an authored plan").into());
    }
    if !recipe["trainer_config"].is_null() {
        let config = PathBuf::from(recipe["trainer_config"].as_str()
            .ok_or_else(|| invalid("invalid pinned trainer configuration path"))?);
        let expected = recipe["trainer_config_sha256"].as_str()
            .ok_or_else(|| invalid("missing pinned PPO configuration identity"))?;
        if !config.starts_with(job) || !config.is_file() ||
            format!("{:x}", Sha256::digest(fs::read(&config)?)) != expected {
            return Err(invalid("native PPO configuration changed since experiment creation").into());
        }
        command.arg("--trainer-config").arg(config);
    } else if !recipe["trainer_config_sha256"].is_null() {
        return Err(invalid("orphan native trainer configuration digest").into());
    }
    let device = recipe["optimizer_device"].as_str()
        .filter(|value| valid_torch_device(value))
        .ok_or_else(|| invalid("invalid native optimizer device"))?;
    // Native PPO supports synchronized local GPU gradient updates
    // through the same Python trainer and the same CombatWorld rollouts.
    // Pin the allocation in this job's immutable invocation so resuming
    // cannot silently switch the optimizer's local process count.
    let learner_gpus = recipe["learner_gpus"].as_u64().unwrap_or(1);
    if !(1..=LOCAL_OPTIMIZER_GPU_LIMIT as u64).contains(&learner_gpus) ||
        (learner_gpus > 1 && device != "cuda:0") {
        return Err(invalid(
            "multi-GPU native PPO requires the local CUDA/ROCm device group starting at cuda:0",
        ).into());
    }
    if learner_gpus > 1 {
        command.arg("--learner-gpus").arg(learner_gpus.to_string());
    }
    let inference = recipe["inference_device"].as_str().unwrap_or("cpu");
    if !valid_torch_device(inference) || inference == "cuda" ||
        (inference != "cpu" && recipe["hub_plan"].is_string())
    {
        return Err(invalid(
            "native GPU policy inference requires an explicitly selected local GPU"
        ).into());
    }
    // The resident policy worker and PPO optimizer are independent processes.
    // The selected inference GPU is an explicit user allocation: it need not
    // match the optimizer GPU, and CPU optimization may use GPU inference.
    command.arg("--inference-device").arg(inference);
    let saves = PathBuf::from(recipe["save_root"].as_str()
        .ok_or_else(|| invalid("missing native save directory"))?);
    let game_id = recipe["game_id"].as_str()
        .ok_or_else(|| invalid("missing native trained game ID"))?;
    let title = recipe["title"].as_str()
        .ok_or_else(|| invalid("missing native trained game title"))?;
    if !saves.is_dir() || !job.starts_with(saves.join("training").join("fleet-skirmish")) {
        return Err(invalid("training job is not owned by the saved native game").into());
    }
    command.arg("--optimizer-device").arg(device)
        .arg("--holdout-worlds").arg(holdout_worlds.to_string())
        .arg("--evaluation-side").arg(side.to_string())
        .arg("--library-save-root").arg(saves)
        .arg("--library-game-id").arg(game_id)
        .arg("--library-game-title").arg(title);
    Ok(())
}



fn sha256_file(path: &Path) -> io::Result<String> {
    // Unlike trainer YAML, rollout executables may be tens of MiB: hash in
    // bounded chunks without retaining or copying binary bytes into Rust.
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 { break; }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn available_rollout_binary() -> Result<Option<PathBuf>, Box<dyn Error>> {
    let executable = if cfg!(windows) { "policy_rollout.exe" } else { "policy_rollout" };
    if let Some(value) = env::var_os("BEES_NATIVE_ROLLOUT_BINARY") {
        let file = PathBuf::from(value).canonicalize()?;
        if !file.is_file() {
            return Err(invalid("configured native policy rollout binary is missing").into());
        }
        return Ok(Some(file));
    }
    let cwd = env::current_dir()?;
    let mut candidates = vec![
        cwd.join("native/target/release").join(executable),
        cwd.join("native/target/debug").join(executable),
    ];
    if let Some(parent) = env::current_exe()?.parent() {
        candidates.insert(0, parent.join(executable));
        candidates.push(parent.join("native/target/release").join(executable));
    }
    Ok(candidates.into_iter().find(|path| path.is_file())
       .map(|path| path.canonicalize()).transpose()?)
}

fn choose_trainer_config(save_root: &Path) -> Result<Option<Option<PathBuf>>, Box<dyn Error>> {
    // User-authored PPO configs belong to the player's saved experiments,
    // not the source game or the compiled Rust binary.
    let directory = save_root.join("training").join("configurations");
    let mut configs = Vec::new();
    if directory.is_dir() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if !file_type.is_file() ||
                !matches!(path.extension().and_then(|s| s.to_str()), Some("yaml" | "yml"))
            {
                continue;
            }
            if entry.metadata()?.len() > 1_048_576 {
                return Err(invalid("native PPO configuration cannot exceed 1 MiB").into());
            }
            configs.push(path.canonicalize()?);
        }
    }
    configs.sort_unstable();
    let mut titles = vec!["Project default PPO configuration".to_string()];
    titles.extend(configs.iter().map(|path|
        path.file_name().map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "PPO configuration".to_string())
    ));
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Pinned for training]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index|
        if index == 0 { None } else { Some(configs[index - 1].clone()) }
    ))
}


fn choose_curriculum_plan(save_root: &Path)
    -> Result<Option<Option<PathBuf>>, Box<dyn Error>>
{
    let directory = save_root.join("training").join("curricula");
    if !directory.is_dir() {
        return Ok(Some(None));
    }
    let mut plans = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() ||
            entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if entry.metadata()?.len() > 1_048_576 {
            return Err(invalid("native curriculum Stage plan exceeds 1 MiB").into());
        }
        plans.push(entry.path().canonicalize()?);
    }
    if plans.is_empty() {
        return Ok(Some(None));
    }
    plans.sort_unstable();
    let mut titles = vec!["One fixed physical fleet throughout training".to_owned()];
    titles.extend(plans.iter().map(|path|
        path.file_name().map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Native curriculum Stage plan".to_owned())
    ));
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Existing source-authored Stage transitions]",
        unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index|
        if index == 0 { None } else { Some(plans[index - 1].clone()) }
    ))
}

fn pin_trainer_config(
    job: &Path, source: Option<&Path>,
) -> Result<(Option<PathBuf>, Option<String>), Box<dyn Error>> {
    let Some(source) = source else { return Ok((None, None)); };
    let contents = fs::read(source)?;
    if contents.is_empty() || contents.len() > 1_048_576 {
        return Err(invalid("native PPO configuration must contain 1 byte..1 MiB").into());
    }
    let sha = format!("{:x}", Sha256::digest(&contents));
    let destination = job.join("trainer-config.yaml");
    let mut file = OpenOptions::new().write(true).create_new(true).open(&destination)?;
    use std::io::Write;
    file.write_all(&contents)?;
    file.sync_all()?;
    if format!("{:x}", Sha256::digest(fs::read(source)?)) != sha {
        return Err(invalid("PPO configuration changed during native experiment selection").into());
    }
    Ok((Some(destination), Some(sha)))
}

/// A game-only release can play without Python or Rust. Keep training
/// actions inaccessible unless their canonical runtime is actually present.
pub(super) fn training_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if converter_script().is_err() { return false; }
        let python = env::var_os("BEES_NATIVE_PYTHON")
            .unwrap_or_else(|| std::ffi::OsString::from(
                if cfg!(windows) { "python" } else { "python3" }
            ));
        preflight_training_python(&python).is_ok()
    })
}

fn preflight_training_python(python: &std::ffi::OsStr) -> Result<(), Box<dyn Error>> {
    const CHECK: &str = concat!(
        "import importlib.util, sys\n",
        "required = ('numpy', 'torch', 'mlagents', 'mlagents_envs', 'onnxruntime', 'psutil')\n",
        "missing = [name for name in required if importlib.util.find_spec(name) is None]\n",
        "if missing:\n",
        " print('Missing MA-POCA packages: ' + ', '.join(missing))\n",
        " sys.exit(1)\n",
    );
    let result = Command::new(python).arg("-c").arg(CHECK).output().map_err(|error|
        invalid(format!("could not start native training Python; set BEES_NATIVE_PYTHON to a configured interpreter: {error}"))
    )?;
    if !result.status.success() {
        let message = String::from_utf8_lossy(&result.stdout).trim().to_owned();
        let detail = if message.is_empty() {
            String::from_utf8_lossy(&result.stderr).trim().to_owned()
        } else { message };
        return Err(invalid(format!(
            "native fleet training needs its MA-POCA Python packages; install Training/bees_learner_requirements.txt or configure BEES_NATIVE_PYTHON{}",
            if detail.is_empty() { String::new() } else { format!(" ({detail})") },
        )).into());
    }
    Ok(())
}

fn new_training_job(save_root: &Path) -> io::Result<(PathBuf, String)> {
    let root = save_root.join("training").join("fleet-skirmish");
    fs::create_dir_all(&root)?;
    for number in 1..u32::MAX {
        let name = format!("training-{number:06}");
        let folder = root.join(&name);
        match fs::create_dir(&folder) {
            Ok(()) => return Ok((folder, format!("fleet-{name}"))),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(invalid("native fleet training job directory IDs exhausted"))
}

/// The game's existing gallery discovers model receipts between menu turns.
/// Training is a child worker with its own separate stdout/stderr; closing
/// the native window does not make the game a checkpoint writer or owner.
pub(super) fn choose_and_train(
    save_root: &Path, fleets: &[&super::recorded_library::RecordedBattle],
    access: Option<&super::FreeplayRosterAccess<'_>>,
) -> Result<(), Box<dyn Error>> {
    let mut battles = archived_battles(save_root)?;
    battles.extend(archived_freeplay(save_root)?);
    if battles.is_empty() {
        println!("No saved Fleet Builder or FreePlay battles available for training.");
        return Ok(());
    }
    let rows = battles.iter().map(|battle| BattleMenuRow {
        title: &battle.title,
        status: if battle.freeplay.is_some() { "  [FreePlay]" } else { "  [Fleet Builder]" },
        unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    let Some(index) = select_library(&rows, &mut selected, false)? else {
        return Ok(());
    };
    // A saved fleet uses identical physical reinforcements in gameplay
    // and training. Only authenticated model-capable ships may switch from
    // their scripted AI to policy inference when a wave actually arrives.
    let battle = &battles[index];
    let source_kind = battle.source_kind();
    let frozen = if let Some(level) = &battle.freeplay {
        let Some(frozen) = FrozenTrainingBattle::choose(save_root, level, fleets, access)? else { return Ok(()); };
        Some(frozen)
    } else {
        None
    };
    let selected_run: Value = match &frozen {
        Some(frozen) => frozen.run.clone(),
        None => serde_json::from_slice(&fs::read(&battle.path)?)?,
    };
    let policy_reinforcements = if selected_run["levels"][0]["reinforcements"]
        .as_array().is_some_and(|waves| !waves.is_empty())
    {
        let options = [
            BattleMenuRow {
                title: "Scripted reinforcement AI",
                status: "  [Original saved-fleet training behavior]", unlocked: true,
            },
            BattleMenuRow {
                title: "Train reinforcement policies on arrival",
                status: "  [Only matching native policy ship classes]", unlocked: true,
            },
        ];
        let mut choice = 0;
        let Some(selection) = select_library(&options, &mut choice, false)? else {
            return Ok(());
        };
        selection == 1
    } else {
        false
    };
    // Production-length sessions use the same resumable checkpoint lineage
    // as short experiments. A player can request a graceful round-boundary
    // stop from the existing training gallery instead of being limited to
    // the previous 100-round menu ceiling.
    let Some(rounds) = choose_count("MA-POCA optimizer rounds",
        &[1, 3, 10, 25, 100, 250, 500, 1000, 2500, 5000, 10000])?
        else { return Ok(()); };
    let Some(trainer_source) = choose_trainer_config(save_root)? else {
        return Ok(());
    };
    let curriculum_plan = if rounds > 1 {
        let Some(plan) = choose_curriculum_plan(save_root)? else {
            return Ok(());
        };
        plan
    } else {
        None
    };
    let curriculum_plan_sha256 = curriculum_plan.as_ref()
        .map(|path| sha256_file(path)).transpose()?;
    let Some(episodes_per_world) = choose_count(
        "Episodes per persistent native arena", &[1, 2, 4, 8, 16],
    )? else { return Ok(()); };
    let sides = [
        BattleMenuRow {
            title: "Train Bees faction",
            status: "  [Policy team 0; evaluate Bees]", unlocked: true,
        },
        BattleMenuRow {
            title: "Train Humans faction",
            status: "  [Policy team 1; evaluate Humans]", unlocked: true,
        },
    ];
    let mut side_choice = 0;
    let Some(side_index) = select_library(&sides, &mut side_choice, false)? else {
        return Ok(());
    };
    let learner_side = side_index as u32 + 1;
    let learner_slot = side_index as u32;
    let opponent_slot = 1 - learner_slot;
    let refresh_every = if rounds > 1 {
        let rows = [
            BattleMenuRow {
                title: "Fixed Opponent",
                status: "  [Train learner only]", unlocked: true,
            },
            BattleMenuRow {
                title: "Self-Play (refresh every round)",
                status: "  [Update real opponent policy]", unlocked: true,
            },
            BattleMenuRow {
                title: "Self-Play (refresh every 3 rounds)",
                status: "  [Stabler opponent updates]", unlocked: true,
            },
            BattleMenuRow {
                title: "Self-Play (refresh every 5 rounds)",
                status: "  [Longer opponent generations]", unlocked: true,
            },
        ];
        let mut selected = 0;
        let Some(index) = select_library(&rows, &mut selected, false)? else {
            return Ok(());
        };
        match index { 1 => Some(1_u32), 2 => Some(3), 3 => Some(5), _ => None }
    } else {
        None
    };
    let evaluation_every = if rounds >= 10 {
        let choices = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000].into_iter()
            .filter(|&interval| interval <= rounds).collect::<Vec<_>>();
        let Some(interval) = choose_count(
            "Fixed-seed holdout every N optimizer rounds", &choices,
        )? else { return Ok(()); };
        interval
    } else {
        1
    };
    let early_stop_patience = if rounds >= 10 {
        let choices = [
            BattleMenuRow {
                title: "Full selected training rounds",
                status: "  [No early stopping]", unlocked: true,
            },
            BattleMenuRow {
                title: "Stop after 3 stagnant holdouts",
                status: "  [Verified learning plateau]", unlocked: true,
            },
            BattleMenuRow {
                title: "Stop after 5 stagnant holdouts",
                status: "  [Conservative early stop]", unlocked: true,
            },
        ];
        let mut selected = 0;
        let Some(chosen) = select_library(&choices, &mut selected, false)? else {
            return Ok(());
        };
        match chosen { 1 => Some(3_u32), 2 => Some(5_u32), _ => None }
    } else {
        None
    };
    // A configured Hub plan is opt-in, not a prerequisite for local
    // training. An expired or malformed Hub plan must never prevent the
    // player from running an ordinary CPU-only experiment.
    let use_hub = if env::var_os("BEES_NATIVE_HUB_PLAN").is_some() {
        let rows = [
            BattleMenuRow {
                title: "Local CPU arenas", status: "  [This computer]",
                unlocked: true,
            },
            BattleMenuRow {
                title: "Experiment Hub machines", status: "  [Approved resource plan]",
                unlocked: true,
            },
        ];
        let mut selected = 0;
        let Some(choice) = select_library(&rows, &mut selected, false)? else {
            return Ok(());
        };
        choice == 1
    } else {
        false
    };
    let hub = if use_hub { approved_hub_plan()? } else { None };
    let (worlds, workers, hub_worlds, rollout_processes, rollout_binary) = if use_hub {
        let approved = hub.as_ref()
            .ok_or_else(|| invalid("selected Hub training has no approved source allocation"))?;
        let plan: Value = serde_json::from_slice(&fs::read(&approved.0)?)?;
        let machines = plan["collectors"].as_array()
            .filter(|items| (1..=16).contains(&items.len()))
            .ok_or_else(|| invalid("Hub collector allocation changed during native selection"))?
            .len() as u32;
        // The existing portable allocator admits at most 1,024 genuine
        // World identities per leased collector. Expose its full capacity
        // without offering impossible choices for smaller machine groups.
        let choices = [16, 32, 64, 128, 256, 512, 1024,
            2048, 4096, 8192, 16384].into_iter()
            .filter(|worlds| *worlds >= machines && *worlds <= machines * 1024)
            .collect::<Vec<u32>>();
        let titles = std::iter::once(
            "Automatically size arenas from approved Hub CPU and RAM".to_owned()
        ).chain(choices.iter().map(|worlds|
            format!("{worlds}  |  Total distributed native arenas")
        )).collect::<Vec<_>>();
        let rows = titles.iter().map(|title| BattleMenuRow {
            title, status: "  [Existing native Hub collector allocator]",
            unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0;
        let Some(choice) = select_library(&rows, &mut selected, false)? else {
            return Ok(());
        };
        let worlds = (choice != 0).then(|| choices[choice - 1]);
        // A distributed learner still evaluates holdouts on its own host.
        // Forward a prebuilt rollout executable if available; remote jobs
        // continue using only Hub-approved allocations.
        (None, None, worlds, None, available_rollout_binary()?)
    } else {
        let Some(worlds) = choose_count(
            "Parallel native arenas", &[1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024],
        )? else { return Ok(()); };
        let binary = available_rollout_binary()?;
        let processes = if binary.is_some() {
            let choices = [1, 2, 4, 8, 16, 32, 64, 128, 256].into_iter()
                .filter(|&count| count <= worlds).collect::<Vec<_>>();
            let Some(count) = choose_count("Persistent rollout processes", &choices)? else {
                return Ok(());
            };
            Some(count)
        } else {
            None
        };
        let Some(workers) = choose_count(
            "CPU physics workers per rollout process", &[1, 2, 4, 8, 16, 32, 64, 128],
        )? else { return Ok(()); };
        (Some(worlds), Some(workers), None, processes, binary)
    };
    let optimizer_titles = LOCAL_TORCH_DEVICES.iter().map(|device| {
        if *device == "cpu" { "CPU optimizer".to_owned() }
        else { format!("CUDA / ROCm GPU {}", &device[5..]) }
    }).collect::<Vec<_>>();
    let device_rows = optimizer_titles.iter().zip(LOCAL_TORCH_DEVICES)
        .map(|(title, device)| BattleMenuRow {
            title,
            status: if device == "cpu" { "  [Optimizer]" }
                else { "  [Dedicated optimizer device]" },
            unlocked: true,
        }).collect::<Vec<_>>();
    let mut device_selection = 0;
    let Some(device) = select_library(&device_rows, &mut device_selection, false)?
        else { return Ok(()); };
    let optimizer_device = LOCAL_TORCH_DEVICES[device];
    let learner_gpus = if device == 1 {
        // The user explicitly chooses the local process count; never infer
        // extra optimizer ranks from the number of visible devices.
        let rows = [1, 2, 3, 4, 5, 6, 7, 8].map(|count| BattleMenuRow {
            title: match count {
                1 => "One GPU for PPO updates",
                2 => "Two GPUs for PPO updates",
                3 => "Three GPUs for PPO updates",
                4 => "Four GPUs for PPO updates",
                5 => "Five GPUs for PPO updates",
                6 => "Six GPUs for PPO updates",
                7 => "Seven GPUs for PPO updates",
                _ => "Eight GPUs for PPO updates",
            },
            status: match count {
                1 => "  [One synchronized optimizer rank]",
                2 => "  [Distributed gradients; CUDA/ROCm GPUs 0–1]",
                3 => "  [Distributed gradients; CUDA/ROCm GPUs 0–2]",
                4 => "  [Distributed gradients; CUDA/ROCm GPUs 0–3]",
                5 => "  [Distributed gradients; CUDA/ROCm GPUs 0–4]",
                6 => "  [Distributed gradients; CUDA/ROCm GPUs 0–5]",
                7 => "  [Distributed gradients; CUDA/ROCm GPUs 0–6]",
                _ => "  [Distributed gradients; CUDA/ROCm GPUs 0–7]",
            },
            unlocked: true,
        });
        let mut selected = 0;
        let Some(choice) = select_library(&rows, &mut selected, false)? else {
            return Ok(());
        };
        (choice + 1) as u32
    } else { 1_u32 };
    let inference_device = if !use_hub {
        let inference_titles = LOCAL_TORCH_DEVICES.iter().map(|device| {
            if *device == "cpu" { "CPU policy inference".to_owned() }
            else { format!("GPU {} policy inference", &device[5..]) }
        }).collect::<Vec<_>>();
        let rows = inference_titles.iter().zip(LOCAL_TORCH_DEVICES)
            .map(|(title, device)| BattleMenuRow {
                title,
                status: if device == "cpu" { "  [Local CPU resident model]" }
                    else { "  [CUDA / ROCm resident model]" },
                unlocked: true,
            }).collect::<Vec<_>>();
        let mut choice = if device == 0 { 0 } else { device };
        let Some(selected) = select_library(&rows, &mut choice, false)? else {
            return Ok(());
        };
        LOCAL_TORCH_DEVICES[selected]
    } else {
        // Hub collector GPU allocation belongs to the approved per-machine
        // plan; a local device index must not be forwarded to remote agents.
        "cpu"
    };

    // Fixed holdouts run on the local host even when training collectors
    // are distributed. Record their device independently of the PPO
    // optimizer so evaluations can use a secondary CUDA/ROCm card.
    let evaluation_titles = LOCAL_TORCH_DEVICES.iter().map(|device| {
        if *device == "cpu" { "CPU evaluation inference".to_owned() }
        else { format!("CUDA / ROCm GPU {} evaluation inference", &device[5..]) }
    }).collect::<Vec<_>>();
    let evaluation_rows = evaluation_titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Independent fixed-holdout device]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut evaluation_selection = 0;
    let Some(evaluation_index) = select_library(
        &evaluation_rows, &mut evaluation_selection, false,
    )? else { return Ok(()); };
    let evaluation_inference_device = LOCAL_TORCH_DEVICES[evaluation_index];
    let Some(holdout_worlds) = choose_count(
        "Fixed-seed native holdout arenas", &[8, 16, 32, 64, 128],
    )? else { return Ok(()); };
    // Local holdout physics capacity is chosen separately from training
    // collectors. Hub reservations are not silently transferred to this host.
    let holdout_worker_options = [1, 2, 4, 8, 16, 32].into_iter()
        .filter(|count| *count <= holdout_worlds).collect::<Vec<_>>();
    let Some(evaluation_physics_workers) = choose_count(
        "Holdout CPU physics workers", &holdout_worker_options,
    )? else { return Ok(()); };

    // Rotated source curricula may include independently authored fixed
    // holdout maps. The session validates each original source and its
    // exact seed plan; the game only chooses local physical GPU allocation.
    let monitor_count = if let Some(plan) = &curriculum_plan {
        let source: Value = serde_json::from_slice(&fs::read(plan)?)?;
        source["rotation"]["monitor_run_configs"].as_array()
            .map_or(0, Vec::len)
    } else { 0 };
    let monitor_evaluation_gpus: Option<Vec<String>> =
        if monitor_count >= 2 && rollout_binary.is_some() {
            let choices = [(0usize, "Serial fixed-source monitoring"),
                (2, "Two exclusive GPU monitoring lanes"),
                (3, "Three exclusive GPU monitoring lanes"),
                (4, "Four exclusive GPU monitoring lanes")];
            let eligible = choices.iter().filter(|(count, _)|
                *count <= monitor_count
            ).collect::<Vec<_>>();
            let rows = eligible.iter().map(|(_, title)| BattleMenuRow {
                title, status: "  [Separate native evaluation processes]",
                unlocked: true,
            }).collect::<Vec<_>>();
            let mut selected = 0;
            let Some(index) = select_library(&rows, &mut selected, false)?
                else { return Ok(()); };
            let count = eligible[index].0;
            if count == 0 { None } else {
                let options = LOCAL_CUDA_DEVICES;
                let mut gpus: Vec<String> = Vec::with_capacity(count);
                for lane in 0..count {
                    let remaining = options.iter().copied().filter(|name|
                        !gpus.iter().any(|selected| selected == name)
                    ).collect::<Vec<_>>();
                    let labels = remaining.iter().map(|name|
                        format!("Monitoring lane {}: {}", lane + 1, name)
                    ).collect::<Vec<_>>();
                    let rows = labels.iter().map(|title| BattleMenuRow {
                        title, status: "  [Dedicated CUDA/ROCm GPU]",
                        unlocked: true,
                    }).collect::<Vec<_>>();
                    let mut choice = 0;
                    let Some(index) = select_library(&rows, &mut choice, false)?
                        else { return Ok(()); };
                    gpus.push(remaining[index].to_owned());
                }
                Some(gpus)
            }
        } else { None };

    // Resolve and validate before allocating a permanent job name. GPU
    // availability and the Python environment are validated by the existing
    // bootstrap and learner, not guessed from operating-system strings.
    let converter = converter_script()?;
    let python = env::var_os("BEES_NATIVE_PYTHON")
        .unwrap_or_else(|| std::ffi::OsString::from(
            if cfg!(windows) { "python" } else { "python3" }
        ));
    preflight_training_python(&python)?;
    let saves = save_root.canonicalize()?;
    let (job, game_id) = new_training_job(&saves)?;
    let (source, title, source_snapshot_sha256) = match frozen {
        Some(frozen) => {
            let (source, digests) = frozen.persist(&job)?;
            (source, battle.title.clone(), Some(digests))
        }
        None => {
            let source = battle.path.canonicalize()?;
            let run: Value = serde_json::from_slice(&fs::read(&source)?)?;
            (source, run["run_id"].as_str().unwrap_or("Native Fleet").to_owned(), None)
        }
    };
    let (trainer_config, trainer_config_sha256) =
        pin_trainer_config(&job, trainer_source.as_deref())?;
    let prepared = job.join("prepared");
    let model = job.join("model");
    // The game does not own learning state, but it needs the original
    // user-selected immutable invocation to resume through the trainer's
    // existing verified bootstrap/session contracts.
    let recipe = json!({
        "schema_version": 1,
        "kind": "native_game_fleet_training_invocation",
        "source": source,
        "source_kind": source_kind,
        "source_snapshot_sha256": source_snapshot_sha256,
        "freeplay_archive": battle.freeplay.as_ref().map(|level| json!({
            "run_sha256": level.source_sha256,
            "assets_sha256": level.assets_sha256,
        })),
        "rounds": rounds,
        "episodes_per_world": episodes_per_world,
        "policy_reinforcements": policy_reinforcements,
        "learner_side": learner_side,
        "self_play_refresh_every": refresh_every,
        "early_stop_patience": early_stop_patience,
        "evaluation_every": evaluation_every,
        // Holdout allocation is a separate explicit local choice. A Hub
        // collector's leased CPU capacity is never presumed available here.
        "evaluation_physics_workers": evaluation_physics_workers,
        "evaluation_inference_device": evaluation_inference_device,
        "monitor_evaluation_gpus": monitor_evaluation_gpus,
        "trainer_config": trainer_config,
        "trainer_config_sha256": trainer_config_sha256,
        "curriculum_plan": curriculum_plan,
        "curriculum_plan_sha256": curriculum_plan_sha256,
        "worlds": worlds,
        "physics_workers": workers,
        "rollout_processes": rollout_processes,
        "rollout_binary": rollout_binary,
        "rollout_binary_sha256": rollout_binary.as_ref()
            .map(|binary| sha256_file(binary)).transpose()?,
        "hub_worlds": hub_worlds,
        "hub_plan": if use_hub { hub.as_ref().map(|h| h.0.clone()) } else { None },
        "hub_receiver_listen": if use_hub { hub.as_ref().map(|h| h.1.clone()) } else { None },
        "hub_port": if use_hub { hub.as_ref().map(|h| h.2) } else { None },
        "hub_plan_sha256": if use_hub { hub.as_ref().map(|h| h.3.clone()) } else { None },
        "optimizer_device": optimizer_device,
        "learner_gpus": learner_gpus,
        "inference_device": inference_device,
        "holdout_worlds": holdout_worlds,
        "evaluation_side": learner_side,
        "game_id": game_id,
        "title": format!("Trained: {title}"),
        "save_root": saves,
    });
    let mut recipe_file = OpenOptions::new().write(true).create_new(true)
        .open(job.join("invocation.json"))?;
    serde_json::to_writer_pretty(&mut recipe_file, &recipe)?;
    use std::io::Write;
    recipe_file.write_all(b"\n")?;
    recipe_file.sync_all()?;
    let stdout_path = job.join("trainer.stdout.log");
    let stderr_path = job.join("trainer.stderr.log");
    let stdout = OpenOptions::new().write(true).create_new(true).open(&stdout_path)?;
    let stderr = OpenOptions::new().write(true).create_new(true).open(&stderr_path)?;
    let mut command = Command::new(python);
    command.arg(&converter).arg(&source).arg(&prepared)
        .arg("--source-kind").arg(source_kind);
    if policy_reinforcements {
        command.arg("--policy-reinforcements");
    }
    command.arg("--bootstrap-output").arg(&model)
        .arg("--bootstrap-args");
    append_training_arguments(&mut command, &job, &recipe)?;
    let process = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()?;
    println!("{}", json!({
        "kind": "native_fleet_training_started",
        "job": job,
        "source": source,
        "source_kind": source_kind,
        "pid": process.id(),
        "worlds": worlds,
        "physics_workers": workers,
        "rollout_processes": rollout_processes,
        "rollout_binary": rollout_binary,
        "hub_worlds": hub_worlds,
        "allocation": if use_hub { "experiment_hub" } else { "local" },
        "optimizer_device": optimizer_device,
        "learner_gpus": learner_gpus,
        "inference_device": inference_device,
        "evaluation_inference_device": evaluation_inference_device,
        "rounds": rounds,
        "episodes_per_world": episodes_per_world,
        "learner_side": learner_side,
        "self_play_refresh_every": refresh_every,
        "early_stop_patience": early_stop_patience,
        "evaluation_every": evaluation_every,
        "holdout_worlds": holdout_worlds,
        "evaluation_physics_workers": evaluation_physics_workers,
        "policy_reinforcements": policy_reinforcements,
        "stdout": stdout_path,
        "stderr": stderr_path,
        "model": model,
        "game_id": game_id,
    }));
    reap_native_process(process, stderr_path, "training");
    println!("Native fleet training started. Progress is recorded in the training job logs; completed verified checkpoints will appear in the game library.");
    Ok(())
}




fn reap_native_process(mut child: Child, stderr_path: PathBuf, purpose: &'static str) {
    // Command::spawn is intentionally nonblocking for the game. Child::drop
    // does NOT reap a terminated child on Unix, so one lightweight waiter
    // owns each actual process until it finishes. The learner still owns
    // model checkpoints, round locks and all continuation decisions.
    std::thread::spawn(move || {
        use std::io::Write;
        let pid = child.id();
        let outcome = child.wait();
        let record = match outcome {
            Ok(status) => json!({
                "kind": format!("native_fleet_{purpose}_process_exit"),
                "pid": pid,
                "success": status.success(),
                "exit_code": status.code(),
            }),
            Err(error) => json!({
                "kind": format!("native_fleet_{purpose}_process_wait_error"),
                "pid": pid,
                "error": error.to_string(),
            }),
        };
        // Append only after the child has closed its own redirected stderr;
        // no polling, extra log database or checkpoint owner is introduced.
        if let Ok(mut file) = OpenOptions::new().append(true).open(stderr_path) {
            let _ = writeln!(file, "{record}");
            let _ = file.sync_all();
        }
    });
}

fn recent_job_logs(job: &Path) -> io::Result<(PathBuf, PathBuf, Option<String>)> {
    // Read only the latest completed or active attempt's diagnostic tail.
    // This is display-only: the native trainer's receipts, not log text,
    // remain the authority for accepted training steps and model identity.
    let mut last = None;
    for entry in fs::read_dir(job)? {
        let entry = entry?;
        let filename = entry.file_name().to_string_lossy().into_owned();
        let Some(number) = filename.strip_prefix("trainer-resume-")
            .and_then(|name| name.strip_suffix(".stderr.log")) else { continue };
        if number.len() == 6 && number.bytes().all(|ch| ch.is_ascii_digit()) &&
            last.as_ref().is_none_or(|(old, _): &(String, PathBuf)| number > old.as_str())
        {
            last = Some((number.to_string(), entry.path()));
        }
    }
    let stderr = last.as_ref().map_or_else(
        || job.join("trainer.stderr.log"), |(_, path)| path.clone(),
    );
    let stdout = last.as_ref().map_or_else(
        || job.join("trainer.stdout.log"), |(number, _)|
            job.join(format!("trainer-resume-{number}.stdout.log")),
    );
    let message = if stderr.is_file() {
        let mut file = File::open(&stderr)?;
        let size = file.metadata()?.len();
        file.seek(SeekFrom::Start(size.saturating_sub(16 * 1024)))?;
        let mut tail = Vec::with_capacity((size.min(16 * 1024)) as usize);
        file.take(16 * 1024).read_to_end(&mut tail)?;
        String::from_utf8_lossy(&tail).lines()
            .rev().map(str::trim).find(|line| !line.is_empty())
            .map(|line| line.chars().take(180).collect::<String>())
    } else {
        None
    };
    Ok((stdout, stderr, message))
}

fn latest_child_exit(message: Option<&str>) -> Option<bool> {
    let status = serde_json::from_str::<Value>(message?).ok()?;
    if status["kind"].as_str() != Some("native_fleet_training_process_exit") {
        return None;
    }
    status["success"].as_bool()
}

/// A game-menu read of learner-owned atomic progress. No polling, process
/// supervision, second measurement journal or checkpoint inspection occurs.
pub(super) fn inspect_training_jobs(save_root: &Path) -> Result<(), Box<dyn Error>> {
    let root = save_root.join("training").join("fleet-skirmish");
    if !root.is_dir() {
        println!("No saved native fleet training jobs.");
        return Ok(());
    }
    let mut jobs = fs::read_dir(&root)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()) &&
            entry.file_name().to_string_lossy().starts_with("training-"))
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    jobs.sort_unstable_by(|a, b| b.cmp(a));
    if jobs.is_empty() {
        println!("No saved native fleet training jobs.");
        return Ok(());
    }
    let mut labels = Vec::with_capacity(jobs.len());
    let mut statuses = Vec::with_capacity(jobs.len());
    for job in &jobs {
        let path = job.join("model").join("session").join("session-progress.json");
        let progress = fs::read(&path).ok().and_then(|bytes|
            serde_json::from_slice::<Value>(&bytes).ok()
        );
        let completed = progress.as_ref()
            .and_then(|data| data["completed_rounds"].as_u64());
        let target = progress.as_ref()
            .and_then(|data| data["target_rounds"].as_u64());
        let sps = progress.as_ref()
            .and_then(|data|
                data["useful_training_throughput"]
                    ["world_steps_per_training_wall_second"].as_f64());
        let rounds = match (completed, target) {
            (Some(done), Some(total)) => format!("{done}/{total} optimizer rounds"),
            _ => "Preparing native model / training".to_string(),
        };
        let speed = sps.filter(|value| value.is_finite())
            .map_or(String::new(), |value| format!("  |  {value:.0} measured SPS"));
        labels.push(format!(
            "{}  |  {rounds}{speed}",
            job.file_name().map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "training".to_string())
        ));
        let stopped = progress.as_ref()
            .and_then(|row| row["holdout_stopping"]["stop"].as_bool()) == Some(true);
        let (_, _, diagnostic) = recent_job_logs(job)?;
        let exited = latest_child_exit(diagnostic.as_deref());
        let has_playable = job.join("model").join("session")
            .join("latest-playable.json").is_file();
        let finished = completed.zip(target)
            .is_some_and(|(done, total)| done >= total);
        statuses.push(if stopped {
            "  [Stopped at measured holdout plateau]"
        } else if finished {
            "  [Training complete]"
        } else if job.join("stop.request").is_file() {
            if exited == Some(true) {
                "  [Stopped after completed optimizer round; resumable]"
            } else {
                "  [Stop requested; current optimizer round may finish]"
            }
        } else if exited == Some(false) {
            if has_playable {
                "  [Last attempt failed; playable checkpoint retained]"
            } else {
                "  [Training process failed; inspect diagnostics]"
            }
        } else if has_playable {
            "  [Playable checkpoint]"
        } else if diagnostic.is_some() {
            "  [No checkpoint; recent diagnostics]"
        } else {
            "  [No published checkpoint]"
        });
    }
    let rows = labels.iter().zip(&statuses).map(|(title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selection = 0;
    let Some(index) = select_library(&rows, &mut selection, false)? else {
        return Ok(());
    };
    let job = &jobs[index];
    let (stdout, stderr, diagnostic) = recent_job_logs(job)?;
    let progress = job.join("model").join("session").join("session-progress.json");
    println!("{}", json!({
        "kind": "native_fleet_training_job",
        "job": job,
        "progress": if progress.is_file() {
            Some(serde_json::from_slice::<Value>(&fs::read(&progress)?)?)
        } else {
            None
        },
        "stdout": stdout,
        "stderr": stderr,
        "recent_diagnostic": diagnostic,
        "model": job.join("model"),
    }));
    let snapshot = if progress.is_file() {
        Some(serde_json::from_slice::<Value>(&fs::read(&progress)?)?)
    } else {
        None
    };
    let done = snapshot.as_ref().is_some_and(|state| {
        state["holdout_stopping"]["stop"].as_bool() == Some(true) ||
        state["completed_rounds"].as_u64().zip(state["target_rounds"].as_u64())
            .is_some_and(|(complete, target)| complete >= target)
    });
    let can_resume = training_available() &&
        job.join("invocation.json").is_file() && !done;
    let mut details = vec![
        ("Back to Game Library".to_string(),
         "  [Inspection complete]".to_string(), true),
        ("Resume Training Job".to_string(),
         "  [Original source/checkpoint]".to_string(), can_resume),
        ("Request Graceful Stop".to_string(),
         "  [Finish current optimizer round, preserve checkpoint]".to_string(),
         !done && !job.join("stop.request").exists()),
        ("Evaluate Latest Checkpoint".to_string(),
         "  [Independent native fixed-source evaluation]".to_string(),
         job.join("model").join("session").join("latest-playable.json").is_file()),
        ("Evaluate Best Holdout Checkpoint".to_string(),
         "  [Independent native fixed-source evaluation]".to_string(),
         job.join("model").join("session").join("best-evaluated.json").is_file()),
        ("Evaluate Historical Optimizer Round".to_string(),
         "  [Choose verified historical checkpoint]".to_string(),
         job.join("model").join("session").is_dir()),
        ("Inspect Standalone Evaluations".to_string(),
         "  [Completed verified results and pending attempts]".to_string(),
         job.join("evaluations").is_dir()),
    ];
    if let Some(message) = diagnostic {
        details.push((
            format!("Latest training diagnostic: {message}"),
            "  [See current attempt log for context]".to_string(), false,
        ));
    }
    if let Some(measurement) = &snapshot {
        let steps = measurement["total_world_steps"].as_u64().unwrap_or(0);
        let policy_rows = measurement["total_policy_rows"].as_u64().unwrap_or(0);
        details.push((
            format!("Simulation: {steps} World steps / {policy_rows} policy rows"),
            "  [Verified training output]".to_string(), false,
        ));
        if let Some(sps) = measurement["useful_training_throughput"]
            ["world_steps_per_training_wall_second"].as_f64()
            .filter(|number| number.is_finite())
        {
            details.push((
                format!("Useful training SPS: {sps:.1}"),
                "  [Collection + optimizer wall time]".to_string(), false,
            ));
        }
        if let Some(sps) = measurement["world_steps_per_rollout_wall_second"]
            .as_f64().filter(|number| number.is_finite())
        {
            let distributed = measurement["rollout_wall_seconds_scope"].as_str() ==
                Some("sum_of_independent_collector_wall_seconds");
            details.push((
                format!("Native rollout efficiency: {sps:.1} World steps/s"),
                if distributed {
                    "  [Sum of collector wall times; not fleet-wide SPS]"
                } else {
                    "  [Local rollout wall time]"
                }.to_string(), false,
            ));
        }
        if let Some(model) = measurement["sampled_model_inference"].as_object() {
            let latency = model.get("microseconds_per_sampled_policy_row")
                .and_then(Value::as_f64)
                .filter(|number| number.is_finite());
            let rows = model.get("sampled_rows").and_then(Value::as_u64);
            let rounds = model.get("rounds_with_samples").and_then(Value::as_u64);
            if let (Some(us), Some(rows), Some(rounds)) = (latency, rows, rounds) {
                details.push((
                    format!("Sampled model forward: {us:.1} µs/row ({rows} rows, {rounds} rounds)"),
                    "  [Sampled calls; not whole-fleet GPU utilization]".to_string(), false,
                ));
            }
        }
        let physics = measurement["total_parallel_physics_rounds"].as_u64();
        let serialized = measurement["total_serialized_stage_arenas"].as_u64();
        if let (Some(physics), Some(serialized)) = (physics, serialized) {
            if physics > 0 || serialized > 0 {
                details.push((
                    format!("Physics parallel rounds: {physics}  |  Stage-serialized arenas: {serialized}"),
                    "  [Measured native scheduling, not requested CPU allocation]".to_string(), false,
                ));
            }
        }
        let composition = &measurement["useful_training_throughput"]
            ["critical_path_phase_composition"];
        if let (Some(collection), Some(processing), Some(update)) = (
            composition["collection_wall_fraction"].as_f64(),
            composition["learner_trajectory_processing_wall_fraction"].as_f64(),
            composition["learner_ppo_update_wall_fraction"].as_f64(),
        ) {
            if [collection, processing, update].iter().all(|value|
                value.is_finite() && *value >= 0.0 && *value <= 1.0)
            {
                details.push((
                    format!("Training time: {:.1}% collection | {:.1}% trajectory | {:.1}% PPO",
                        collection * 100.0, processing * 100.0, update * 100.0),
                    "  [Measured critical path; excludes holdout and setup]".to_string(),
                    false,
                ));
            }
        } else {
            let optimize = measurement["sum_round_optimizer_wall_seconds"]
                .as_f64().unwrap_or(0.0);
            let collect = measurement["sum_round_rollout_wall_seconds"]
                .as_f64().unwrap_or(0.0);
            let distributed = measurement["rollout_wall_seconds_scope"].as_str() ==
                Some("sum_of_independent_collector_wall_seconds");
            details.push((
                format!("Learner: {optimize:.1}s | {}: {collect:.1}s",
                    if distributed { "Summed collector work" } else { "Local rollout" }),
                if distributed {
                    "  [Collector seconds overlap; not fleet elapsed time]"
                } else {
                    "  [Measured local work]"
                }.to_string(), false,
            ));
        }
        if let Some(rate) = measurement["learner_pipeline_wall_time"]
            ["optimizer_input_steps_per_update_wall_second"].as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            details.push((
                format!("PPO optimizer throughput: {rate:.0} input rows/s"),
                "  [Measured PPO update time; excludes trajectory ingest]".to_string(),
                false,
            ));
        }
        if let Some(rate) = measurement["latest_holdout"]["side_win_rate"]
            .as_f64().filter(|number| number.is_finite())
        {
            details.push((
                format!("Latest holdout win rate: {:.1}%", rate * 100.0),
                "  [Independent fixed-seed evaluation]".to_string(), false,
            ));
        }
        if let Some(rate) = measurement["best_evaluated"]["side_win_rate"]
            .as_f64().filter(|number| number.is_finite())
        {
            details.push((
                format!("Best evaluated win rate: {:.1}%", rate * 100.0),
                "  [Verified checkpoint selection]".to_string(), false,
            ));
        }
        if let Some(stages) = measurement["curriculum"]["stages"].as_array() {
            let active_start = measurement["curriculum"]["active_stage_start_round"]
                .as_u64().unwrap_or(1);
            details.push((
                format!("Native curriculum: {} physical Stage(s), active from round {active_start}",
                    stages.len()),
                "  [Shared simulator, one policy checkpoint lineage]".to_string(),
                false,
            ));
            for (index, stage) in stages.iter().enumerate() {
                let start = stage["start_round"].as_u64().unwrap_or(1);
                let completed = stage["completed_rounds"].as_u64().unwrap_or(0);
                let sps = stage["world_steps_per_training_wall_second"].as_f64()
                    .filter(|number| number.is_finite())
                    .map_or("SPS pending".to_string(), |number|
                        format!("{number:.0} measured SPS")
                    );
                let outcome = stage["fixed_reference_side_win_rate"].as_f64()
                    .filter(|number| number.is_finite())
                    .map_or("holdout pending".to_string(), |number|
                        format!("{:.1}% holdout wins", number * 100.0)
                    );
                details.push((
                    format!("Stage {} (round {start}): {completed} rounds | {sps} | {outcome}", index + 1),
                    "  [Verified per-stage source and learning]".to_string(), false,
                ));
            }
        }
        if let Some(count) = measurement["self_play_opponent_promotions"].as_u64() {
            details.push((
                format!("Self-play opponent promotions: {count}"),
                "  [Completed model generations]".to_string(), false,
            ));
        }
        if let Some(gpu) = measurement["multi_gpu_optimizer"].as_object() {
            let rounds = gpu.get("completed_synchronized_gpu_rounds")
                .and_then(Value::as_u64);
            let minibatches = gpu.get("total_synchronized_minibatches")
                .and_then(Value::as_u64);
            let seconds = gpu.get("sum_largest_gpu_update_wall_seconds")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0);
            if let (Some(rounds), Some(minibatches), Some(seconds)) =
                (rounds, minibatches, seconds)
            {
                details.push((
                    format!("Two-GPU PPO: {rounds} synced rounds  |  {minibatches} minibatches  |  {seconds:.1}s updates"),
                    "  [Measured synchronized gradient updates; not simulation SPS]".to_string(),
                    false,
                ));
            }
        }
        if let Some(distributed) = measurement["distributed_collection_wall_time"]
            .as_object()
        {
            if let Some(count) = distributed.get("distributed_rounds")
                .and_then(Value::as_u64)
            {
                details.push((
                    format!("Distributed collector rounds: {count}"),
                    "  [Experiment Hub measured collection]".to_string(), false,
                ));
            }
        }
    }
    let actions = details.iter().map(|(title, status, enabled)| BattleMenuRow {
        title: title.as_str(), status: status.as_str(), unlocked: *enabled,
    }).collect::<Vec<_>>();
    let mut action = 0;
    match select_library(&actions, &mut action, false)? {
        Some(1) => resume_training_job(job)?,
        Some(2) => {
            // The Python learner alone owns its live subprocesses and
            // checkpoint commits. A tiny create-once file requests that it
            // stop before starting its next optimizer round. No PID kill,
            // second controller, or incomplete model publication.
            OpenOptions::new().write(true).create_new(true)
                .open(job.join("stop.request"))?;
            println!("Graceful native training stop requested; the current round may finish before the learner exits.");
        }
        Some(3) => evaluate_training_checkpoint(job, NativeEvaluationCheckpoint::Latest)?,
        Some(4) => evaluate_training_checkpoint(job, NativeEvaluationCheckpoint::Best)?,
        Some(5) => choose_historical_checkpoint(job)?,
        Some(6) => inspect_training_evaluations(job)?,
        _ => {},
    }
    Ok(())
}


/// Run an independent fixed-source evaluation of a verified native
/// checkpoint. Gameplay and the Python evaluator still share the one
/// CombatWorld and policy manifest; no second learner or scoring engine.
enum NativeEvaluationCheckpoint {
    Latest,
    Best,
    Historical(PathBuf),
}

fn choose_historical_checkpoint(job: &Path) -> Result<(), Box<dyn Error>> {
    let home = job.join("model").join("session");
    let mut choices = Vec::new();
    for entry in fs::read_dir(&home)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|name|
            name.strip_prefix("round-")) else { continue };
        let Some((number, attempt)) = rest.split_once("-attempt-")
            else { continue };
        if number.len() != 5 || attempt.len() != 3 ||
            !number.bytes().all(|value| value.is_ascii_digit()) ||
            !attempt.bytes().all(|value| value.is_ascii_digit()) {
            continue;
        }
        let receipt = entry.path().join("round-result.json");
        if fs::symlink_metadata(&receipt).is_ok_and(|meta|
            meta.file_type().is_file() && meta.len() <= 4 * 1024 * 1024) {
            let value: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
            if value["schema_version"].as_u64() != Some(1) ||
                value["kind"].as_str() != Some("native_training_round_complete") {
                return Err(invalid("historical native training round receipt is invalid").into());
            }
            let round = number.parse::<u32>()?;
            let ordinal = attempt.parse::<u32>()?;
            choices.push((round, ordinal, receipt, value));
        }
    }
    choices.sort_unstable_by_key(|(round, attempt, _, _)| (*round, *attempt));
    if choices.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(invalid("multiple committed historical attempts claim the same optimizer round").into());
    }
    if choices.is_empty() {
        println!("No committed historical optimizer rounds can be evaluated.");
        return Ok(());
    }
    let titles = choices.iter().map(|(round, attempt, _, record)| {
        let steps = record["learner_metrics"]["optimizer_input_steps"].as_u64()
            .unwrap_or(0);
        format!("Round {round:05} (attempt {attempt:03}) | {steps} optimizer input steps")
    }).collect::<Vec<_>>();
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Immutable round receipt]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = choices.len() - 1;
    if let Some(index) = select_library(&rows, &mut selected, false)? {
        evaluate_training_checkpoint(job,
            NativeEvaluationCheckpoint::Historical(choices[index].2.clone()))?;
    }
    Ok(())
}

fn evaluate_training_checkpoint(
    job: &Path, checkpoint_choice: NativeEvaluationCheckpoint,
) -> Result<(), Box<dyn Error>> {
    let session = job.join("model").join("session");
    let config: Value = serde_json::from_slice(
        &fs::read(session.join("session-config.json"))?
    )?;
    let source = config["evaluation_config"]["path"].as_str()
        .ok_or_else(|| invalid("native training has no pinned evaluation configuration"))?;
    let source_sha = config["evaluation_config"]["sha256"].as_str()
        .ok_or_else(|| invalid("native evaluation configuration lacks its original hash"))?;
    let source = PathBuf::from(source);
    if sha256_file(&source)? != source_sha {
        return Err(invalid("native evaluation source changed since training").into());
    }
    let (selection, selection_name) = match checkpoint_choice {
        NativeEvaluationCheckpoint::Latest => {
            let selection: Value = serde_json::from_slice(
                &fs::read(session.join("latest-playable.json"))?)?;
            if selection["schema_version"].as_u64() != Some(1) ||
                selection["kind"].as_str() != Some("native_training_latest_playable") {
                return Err(invalid("latest native checkpoint selection is invalid").into());
            }
            (selection, "latest_checkpoint")
        }
        NativeEvaluationCheckpoint::Best => {
            let selected: Value = serde_json::from_slice(
                &fs::read(session.join("best-evaluated.json"))?)?;
            if selected["schema_version"].as_u64() != Some(1) ||
                selected["kind"].as_str() != Some("native_training_best_evaluated") {
                return Err(invalid("best native checkpoint selection is invalid").into());
            }
            (selected, "best_fixed_holdout")
        }
        NativeEvaluationCheckpoint::Historical(receipt) => {
            if !receipt.starts_with(&session) || receipt.file_name()
                .is_none_or(|file| file != "round-result.json") {
                return Err(invalid("historical checkpoint is outside its native session").into());
            }
            let mut selected: Value = serde_json::from_slice(&fs::read(&receipt)?)?;
            let directory_name = receipt.parent()
                .and_then(|directory| directory.file_name())
                .and_then(|name| name.to_str())
                .ok_or_else(|| invalid("historical round directory has no name"))?;
            let number = directory_name.strip_prefix("round-")
                .and_then(|rest| rest.split_once("-attempt-"))
                .and_then(|(round, attempt)|
                    (round.len() == 5 && attempt.len() == 3 &&
                     round.bytes().all(|byte| byte.is_ascii_digit()) &&
                     attempt.bytes().all(|byte| byte.is_ascii_digit()))
                        .then_some(round))
                .ok_or_else(|| invalid("invalid historical optimizer round directory identity"))?
                .parse::<u64>()?;
            selected["round"] = json!(number);
            if selected["learner_metrics"]["learner_slot"].as_u64() !=
                config["learner_slot"].as_u64() {
                return Err(invalid("historical model belongs to another learner slot").into());
            }
            if selected["schema_version"].as_u64() != Some(1) ||
                selected["kind"].as_str() != Some("native_training_round_complete") {
                return Err(invalid("historical native training receipt is invalid").into());
            }
            let learner = receipt.parent()
                .ok_or_else(|| invalid("historical round directory missing"))?
                .join("learner");
            for (key, file) in [
                ("next_manifest", "manifest.json"),
                ("next_checkpoint", "checkpoint.pt"),
            ] {
                let path = selected[key].as_str()
                    .ok_or_else(|| invalid("historical optimizer omitted its selected artifact"))?;
                if Path::new(path).canonicalize()? != learner.join(file).canonicalize()? {
                    return Err(invalid("historical model artifact left its original committed round").into());
                }
            }
            (selected, "historical_verified_round")
        }
    };
    let best = selection_name == "best_fixed_holdout";
    let historical = selection_name == "historical_verified_round";
    let model = if best { &selection["selected"] } else { &selection };
    let manifest = model[if historical { "next_manifest" } else { "manifest" }].as_str()
        .ok_or_else(|| invalid("selected checkpoint lacks its verified model manifest"))?;
    let manifest_sha = model[if historical { "next_manifest_sha256" } else { "manifest_sha256" }].as_str()
        .ok_or_else(|| invalid("selected checkpoint lacks its model manifest digest"))?;
    let checkpoint = model[if historical { "next_checkpoint" } else { "checkpoint" }].as_str()
        .ok_or_else(|| invalid("selected checkpoint lacks its physical policy artifact"))?;
    let checkpoint_sha = model[if historical { "next_checkpoint_sha256" } else { "checkpoint_sha256" }].as_str()
        .ok_or_else(|| invalid("selected checkpoint lacks its artifact digest"))?;
    let learner_slot = config["learner_slot"].as_u64()
        .filter(|slot| *slot < (1u64 << 32))
        .ok_or_else(|| invalid("native session has no valid learner policy slot"))?;
    let training_round = if historical {
        model["learner_metrics"]["round"].as_u64()
            .or_else(|| model["round"].as_u64())
    } else if best {
        model["round"].as_u64()
    } else {
        selection["completed_rounds"].as_u64()
    };

    if sha256_file(Path::new(manifest))? != manifest_sha ||
        sha256_file(Path::new(checkpoint))? != checkpoint_sha {
        return Err(invalid("selected native policy checkpoint or manifest changed").into());
    }
    let trained_side = config["evaluation_side"].as_u64()
        .filter(|side| matches!(*side, 1 | 2))
        .ok_or_else(|| invalid("native evaluation requires original learner faction"))?;
    if best && selection["learner_side"].as_u64() != Some(trained_side) {
        return Err(invalid("best checkpoint belongs to a different faction").into());
    }
    // A self-play recipe pins real learner and reference model slots.
    // The established evaluator can rotate the candidate onto either
    // authored physical faction without manufacturing a new simulator.
    let matchup = config["learner_slot"].as_u64().zip(
        config["self_play"]["opponent_slot"].as_u64()
    ).filter(|(candidate, reference)| candidate != reference);
    let side = if matchup.is_some() {
        let rows = [
            BattleMenuRow {
                title: "Evaluate candidate on training faction",
                status: "  [Original authored side]", unlocked: true,
            },
            BattleMenuRow {
                title: "Evaluate candidate on opposite faction",
                status: "  [Native side-swapped policy matchup]", unlocked: true,
            },
        ];
        let mut chosen = 0;
        match select_library(&rows, &mut chosen, false)? {
            Some(0) => trained_side,
            Some(1) => 3 - trained_side,
            _ => return Ok(()),
        }
    } else { trained_side };
    let Some(seed) = choose_count(
        "Independent policy sampling seed", &[0, 1, 42, 2026, 10007],
    )? else { return Ok(()); };
    let evaluator = converter_script()?.with_file_name("evaluate_policy.py");
    if !evaluator.is_file() {
        return Err(invalid("native fixed-source policy evaluator is not installed").into());
    }
    let evaluation_root = job.join("evaluations");
    fs::create_dir_all(&evaluation_root)?;
    if fs::symlink_metadata(&evaluation_root)?.file_type().is_symlink() {
        return Err(invalid("native evaluation output must not be a symlink").into());
    }
    let invocation: Value = serde_json::from_slice(
        &fs::read(job.join("invocation.json"))?
    )?;
    // Standalone evaluations are new, independent runs. Their physical
    // resources need not match the optimizer or the training holdout, while
    // the pinned source, learner model, and sampling seed remain unchanged.
    let default_workers = config["evaluation_physics_workers"].as_u64()
        .or_else(|| invocation["evaluation_physics_workers"].as_u64())
        .filter(|number| (1..=128).contains(number))
        .unwrap_or(1);
    let worker_options = [1u32, 2, 4, 8, 16, 32, 64, 128];
    let worker_titles = std::iter::once(format!(
        "Use training holdout allocation ({default_workers} CPU workers)"
    )).chain(worker_options.iter().map(|number|
        format!("{number} native CPU physics workers")
    )).collect::<Vec<_>>();
    let worker_rows = worker_titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Independent evaluation allocation]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut worker_selection = 0;
    let Some(worker_index) = select_library(
        &worker_rows, &mut worker_selection, false,
    )? else { return Ok(()); };
    let evaluation_workers = if worker_index == 0 {
        default_workers
    } else {
        worker_options[worker_index - 1] as u64
    };
    let default_device = config["evaluation_inference_device"].as_str()
        .or_else(|| invocation["evaluation_inference_device"].as_str());
    if default_device.is_some_and(|device|
        !valid_torch_device(device) || device == "cuda")
    {
        return Err(invalid("native evaluation has an invalid recorded inference device").into());
    }
    let devices = LOCAL_TORCH_DEVICES;
    let device_titles = std::iter::once(format!(
        "Use recorded evaluation device ({})",
        default_device.unwrap_or("manifest default")
    )).chain(devices.iter().map(|device|
        format!("Evaluate on {device}")
    )).collect::<Vec<_>>();
    let device_rows = device_titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Independent evaluation inference]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut device_selection = 0;
    let Some(device_index) = select_library(
        &device_rows, &mut device_selection, false,
    )? else { return Ok(()); };
    let evaluation_device = if device_index == 0 {
        default_device
    } else {
        Some(devices[device_index - 1])
    };
    let python = env::var_os("BEES_NATIVE_PYTHON")
        .unwrap_or_else(|| std::ffi::OsString::from(
            if cfg!(windows) { "python" } else { "python3" }
        ));
    preflight_training_python(&python)?;
    let mut command = Command::new(python);
    let mut output = None;
    for number in 1..u32::MAX {
        let name = format!("evaluation-{number:06}");
        let destination = evaluation_root.join(&name);
        let log_path = evaluation_root.join(format!("{name}.log"));
        if destination.exists() || log_path.exists() { continue; }
        match OpenOptions::new().write(true).create_new(true).open(&log_path) {
            Ok(log) => {
                output = Some((destination, log_path, log));
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let (destination, log_path, log) = output.ok_or_else(||
        invalid("native evaluation job identifiers exhausted"))?;
    command.arg(&evaluator).arg(&source).arg(manifest).arg(&destination)
        .arg("--learner-side").arg(side.to_string())
        .arg("--policy-seed").arg(seed.to_string())
        .arg("--selected-checkpoint").arg(checkpoint)
        .arg("--selected-checkpoint-sha256").arg(checkpoint_sha)
        .arg("--selected-learner-slot").arg(learner_slot.to_string());
    if let Some(round) = training_round {
        command.arg("--selected-training-round").arg(round.to_string());
    }
    if side != trained_side {
        let (candidate, reference) = matchup
            .ok_or_else(|| invalid("opposing-faction evaluation has no reference policy"))?;
        command.arg("--candidate-slot").arg(candidate.to_string())
            .arg("--reference-slot").arg(reference.to_string());
    }
    command.arg("--physics-workers").arg(evaluation_workers.to_string());
    if let Some(device) = evaluation_device {
        command.arg("--inference-device").arg(device);
    }
    if let Some(binary) = invocation["rollout_binary"].as_str() {
        if sha256_file(Path::new(binary))? != invocation["rollout_binary_sha256"]
            .as_str().ok_or_else(|| invalid("native evaluation rollout binary has no digest"))? {
            return Err(invalid("native evaluation rollout binary changed").into());
        }
        command.arg("--rollout-binary").arg(binary);
    }
    // The evaluator itself verifies pinned model weights, source dependencies,
    // actual physics completion and per-scene outcomes before publication.
    let stdout = log.try_clone()?;
    let child = command.stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(log))
        .spawn()?;
    println!("{}", json!({
        "kind": "native_fleet_evaluation_started",
        "job": job,
        "selection": selection_name,
        "policy_seed": seed,
        "candidate_physical_side": side,
        "candidate_slot": matchup.map(|(candidate, _)| candidate),
        "reference_slot": matchup.map(|(_, reference)| reference),
        "source": source,
        "manifest": manifest,
        "checkpoint": checkpoint,
        "checkpoint_sha256": checkpoint_sha,
        "learner_slot": learner_slot,
        "training_round": training_round,
        "evaluation_inference_device": evaluation_device,
        "evaluation_physics_workers": evaluation_workers,
        "output": destination,
        "log": log_path,
        "pid": child.id(),
    }));
    reap_native_process(child, log_path, "evaluation");
    Ok(())
}

/// Read already committed fixed-source evaluation receipts without
/// reconstructing wins from logs or unverified intermediate rollouts.
fn inspect_training_evaluations(job: &Path) -> Result<(), Box<dyn Error>> {
    let root = job.join("evaluations");
    if !root.is_dir() {
        println!("No standalone evaluations for this native training job.");
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() ||
            !entry.file_name().to_string_lossy().starts_with("evaluation-") {
            continue;
        }
        let path = entry.path().join("evaluation-result.json");
        let complete = fs::symlink_metadata(&path).is_ok_and(|metadata|
            metadata.file_type().is_file() && metadata.len() <= 4 * 1024 * 1024);
        let result = if complete {
            let parsed: Value = serde_json::from_slice(&fs::read(path)?)?;
            if parsed["kind"].as_str() != Some("native_policy_evaluation_complete") ||
                parsed["schema_version"].as_u64() != Some(1) {
                return Err(invalid("standalone native evaluation has an invalid completion receipt").into());
            }
            Some(parsed)
        } else { None };
        entries.push((entry.file_name().to_string_lossy().into_owned(), result));
    }
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    if entries.is_empty() {
        println!("No standalone evaluations for this native training job.");
        return Ok(());
    }
    let titles = entries.iter().map(|(name, result)| {
        let Some(row) = result else { return format!("{name} | In progress or interrupted"); };
        let attributed = &row["candidate_terminal_matchup"]["counts"];
        let wins = attributed["wins"].as_u64()
            .or_else(|| row["side_victories"].as_u64()).unwrap_or(0);
        let episodes = row["episodes"].as_u64().unwrap_or(0);
        let draws = attributed["draws"].as_u64()
            .or_else(|| row["draws"].as_u64()).unwrap_or(0);
        let side = row["candidate_side_assignment"]["candidate_physical_side"]
            .as_u64().or_else(|| row["learner_side"].as_u64()).unwrap_or(0);
        let seed = row["policy_sampling_seed"].as_u64().unwrap_or(0);
        let training_round = row["selected_training_checkpoint"]["training_round"]
            .as_u64().map(|n| format!(" | round {n}")).unwrap_or_default();
        let speed = row["world_steps_per_wall_second"].as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .map_or(String::new(), |value| format!(" | {value:.0} SPS"));
        format!("{name}{training_round} | side {side} | seed {seed} | {wins}/{episodes} wins, {draws} draws{speed}")
    }).collect::<Vec<_>>();
    let rows = titles.iter().zip(&entries).map(|(title, (_, result))| BattleMenuRow {
        title,
        status: if result.is_some() {
            "  [Completed and verified native evaluation]"
        } else {
            "  [Incomplete or failed evaluation attempt]"
        },
        unlocked: true,
    }).collect::<Vec<_>>();
    let mut selection = 0;
    if let Some(index) = select_library(&rows, &mut selection, false)? {
        let (name, result) = &entries[index];
        println!("{}", json!({
            "kind": "native_fleet_evaluation_inspection",
            "job": job, "evaluation": name,
            "result": result,
        }));
    }
    Ok(())
}

/// A stopped native game job has exactly one source contract and one model
/// lineage. Let the existing bootstrapper decide whether its finished model
/// may be reused; never copy checkpoints or fabricate a session cursor.
fn resume_training_job(job: &Path) -> Result<(), Box<dyn Error>> {
    let recipe: Value = serde_json::from_slice(
        &fs::read(job.join("invocation.json"))?
    )?;
    if recipe["schema_version"].as_u64() != Some(1) ||
        recipe["kind"].as_str() != Some("native_game_fleet_training_invocation") {
        return Err(invalid("native fleet training job lacks its immutable invocation").into());
    }
    let source = PathBuf::from(recipe["source"].as_str()
        .ok_or_else(|| invalid("native training source is missing"))?);
    let saves = PathBuf::from(recipe["save_root"].as_str()
        .ok_or_else(|| invalid("native training save root is missing"))?);
    let game_id = recipe["game_id"].as_str()
        .ok_or_else(|| invalid("native training game ID is missing"))?;
    let title = recipe["title"].as_str()
        .ok_or_else(|| invalid("native training game title is missing"))?;
    let rounds = recipe["rounds"].as_u64()
        .filter(|n| (1..=99_999).contains(n))
        .ok_or_else(|| invalid("invalid native training round count"))?;
    let model = job.join("model");
    let prepared = job.join("prepared");
    if !saves.is_dir() ||
        !job.starts_with(saves.join("training").join("fleet-skirmish")) {
        return Err(invalid("native training job ownership changed").into());
    }
    // Published prepared and model are frozen, hash-verified inputs.
    // A replay archive may legitimately be relocated or deleted after the
    // model is initialized; continuation must depend on the immutable
    // training lineage, not on a second mutable copy of the original battle.
    if prepared.is_dir() {
        if !prepared.join("training-source.json").is_file() {
            return Err(invalid("native prepared fleet source has no complete receipt").into());
        }
    } else if !source.is_file() {
        return Err(invalid("native original fleet battle is missing and no prepared training source exists").into());
    }
    if let Some(digests) = recipe["source_snapshot_sha256"].as_object()
        .filter(|_| !prepared.is_dir())
    {
        let snapshot = job.join("source");
        if source != snapshot.join("run.json") || !digests.contains_key("run.json") ||
            !digests.contains_key("scene.json") || !matches!(digests.len(), 2 | 4)
        {
            return Err(invalid("FreePlay training snapshot identity is incomplete").into());
        }
        for (file, expected) in digests {
            if !matches!(file.as_str(), "run.json" | "scene.json" |
                super::SAVED_LEVEL_MATRIX | super::SAVED_LEVEL_PALETTE)
            {
                return Err(invalid("FreePlay training snapshot contains an unknown asset").into());
            }
            let asset = snapshot.join(file);
            if !fs::symlink_metadata(&asset)?.file_type().is_file() ||
                expected.as_str() != Some(sha256_file(&asset)?.as_str())
            {
                return Err(invalid("FreePlay training snapshot changed before preparation").into());
            }
        }
    }
    let progress = model.join("session").join("session-progress.json");
    if progress.is_file() {
        let snapshot: Value = serde_json::from_slice(&fs::read(&progress)?)?;
        if snapshot["completed_rounds"].as_u64().is_some_and(|count| count >= rounds) {
            println!("Native fleet training already finished all requested optimizer rounds.");
            return Ok(());
        }
        if snapshot["holdout_stopping"]["stop"].as_bool() == Some(true) {
            println!("Native fleet training already stopped on its approved fixed-holdout learning plateau.");
            return Ok(());
        }
    }
    let converter = converter_script()?;
    let bootstrap = converter.with_file_name("bootstrap_policy.py");
    if !bootstrap.is_file() {
        return Err(invalid("native policy bootstrap script is missing").into());
    }
    let python = env::var_os("BEES_NATIVE_PYTHON")
        .unwrap_or_else(|| std::ffi::OsString::from(
            if cfg!(windows) { "python" } else { "python3" }
        ));
    preflight_training_python(&python)?;
    let mut command = Command::new(python);
    if model.is_dir() {
        if !model.join("receipt.json").is_file() {
            return Err(invalid("native model bootstrap is incomplete; no valid model to resume").into());
        }
        command.arg(&bootstrap).arg(&model).arg("--resume")
            .arg("--clear-stop-request")
            .arg("--scenario").arg("custom")
            .arg("--source-scene").arg(prepared.join("battle.policy.scene.json"))
            .arg("--source-run").arg(prepared.join("battle.policy.run.json"));
    } else if prepared.is_dir() {
        command.arg(&bootstrap).arg(&model)
            .arg("--scenario").arg("custom")
            .arg("--source-scene").arg(prepared.join("battle.policy.scene.json"))
            .arg("--source-run").arg(prepared.join("battle.policy.run.json"));
    } else {
        command.arg(&converter).arg(&source).arg(&prepared)
            .arg("--source-kind").arg(recipe["source_kind"].as_str().unwrap_or("fleet_skirmish"));
        if recipe["policy_reinforcements"].as_bool() == Some(true) {
            command.arg("--policy-reinforcements");
        }
        command.arg("--bootstrap-output").arg(&model)
            .arg("--bootstrap-args");
    }
    append_training_arguments(&mut command, job, &recipe)?;
    let mut pair = None;
    for index in 1..u32::MAX {
        let stdout_path = job.join(format!("trainer-resume-{index:06}.stdout.log"));
        let stderr_path = job.join(format!("trainer-resume-{index:06}.stderr.log"));
        match OpenOptions::new().write(true).create_new(true).open(&stdout_path) {
            Ok(stdout) => {
                let stderr = OpenOptions::new().write(true).create_new(true)
                    .open(&stderr_path)?;
                pair = Some((stdout_path, stderr_path, stdout, stderr));
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let (stdout_path, stderr_path, stdout, stderr) =
        pair.ok_or_else(|| invalid("native training resume log identities exhausted"))?;
    let child = command.stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()?;
    println!("{}", json!({
        "kind": "native_fleet_training_resumed",
        "job": job, "pid": child.id(), "model": model,
        "stdout": stdout_path, "stderr": stderr_path,
        "rounds": rounds, "worlds": recipe["worlds"],
        "hub_worlds": recipe["hub_worlds"],
    }));
    reap_native_process(child, stderr_path, "training");
    println!("Existing native fleet training lineage resumed; the learner validates its original bootstrap, receipts and source before proceeding.");
    Ok(())
}
