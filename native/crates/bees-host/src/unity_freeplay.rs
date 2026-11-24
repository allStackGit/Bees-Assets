//! Convert a Unity LevelOptions record into a portable native saved Level.
//! An authored Stage supplies physical data not present in LevelOptions.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bees_host::scene_builder::NativeAuthoredEntity;
use bees_host::unity_scene_snapshot::{NativeMapBackdrop, NativePhysicalScene,
    NativePlacedStaticBox};
use bees_sim::obstacle::ObstacleKind;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{authored_freeplay_side, can_archive_named_freeplay_level, contextual,
    invalid, load_frozen_freeplay_stage, parse_frozen_freeplay_scene, publish_portable_freeplay,
    resolve, starting_fleet_supply, uses_fish_tank_score, validate_source_supply_capacity,
    RunConfig, SavedFreeplayVariant, SourceSupplyCapacity, SupplyCapacityBasis,
    SAVED_LEVEL_MATRIX, SAVED_LEVEL_PALETTE};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceLibrary { levels: Vec<SourceLevel> }

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceLevel {
    id: i64,
    side: i32,
    name: String,
    map_index: i32,
    obstacles: Option<String>,
    obstacle_map_index: Option<usize>,
    #[serde(default)]
    obstacle_list: Vec<Obstacle>,
    asteroid_option: i32,
    fog_of_war: i32,
    mining: i32,
    supply_capacity: i32,
    #[serde(default)]
    enemy_squads: Vec<SourceSquad>,
    #[serde(default)]
    enemy_existing_squads: Vec<i64>,
    #[serde(default)]
    user_starting_position: Point,
    #[serde(default, rename = "AIStartingPosition")]
    ai_starting_position: Point,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Obstacle { position: Point, scale: Point }

#[derive(Clone, Copy, Default, Deserialize)]
struct Point { x: f32, y: f32 }

impl Point {
    fn coordinates(self) -> [f32; 2] { [self.x, self.y] }

    fn or_template(self, template: [f32; 2]) -> [f32; 2] {
        if self.x == 0.0 && self.y == 0.0 { template }
        else { self.coordinates() }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceSquad {
    side: i32,
    ships: Vec<SourceShip>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceShip { ship_type: String }

enum Terrain<'a> { None, ScaledBoxes, Template(&'a str) }

impl SourceLevel {
    fn terrain(&self) -> io::Result<Terrain<'_>> {
        let name = match self.obstacles.as_deref() {
            Some(name) => name,
            None => match self.obstacle_map_index {
                Some(0) | None => "No",
                Some(1) => "Maze",
                Some(2) => "Three Paths",
                Some(3) => "Forest",
                Some(4) => "The Wall",
                Some(_) => return Err(invalid("unknown Unity obstacle map index")),
            },
        };
        if name == "No" { return Ok(Terrain::None); }
        if !self.obstacle_list.is_empty() { return Ok(Terrain::ScaledBoxes); }
        Ok(Terrain::Template(name))
    }

    fn check_backdrop(&self, scene: &NativePhysicalScene) -> io::Result<()> {
        let expected = match self.map_index {
            -1 => return Ok(()),
            0 => NativeMapBackdrop::Pluto,
            1 => NativeMapBackdrop::Neptune,
            2 => NativeMapBackdrop::Titania,
            3 => NativeMapBackdrop::Uranus,
            _ => return Err(invalid("unknown Unity FreePlay MapIndex")),
        };
        if scene.map_background != Some(expected) {
            return Err(invalid("the native Stage backdrop differs from the saved Unity map"));
        }
        Ok(())
    }

    fn verify_opposition(&self, scene: &NativePhysicalScene, assets: &bees_host::scene_assets::NativeSceneAssets)
        -> io::Result<usize>
    {
        if !self.enemy_existing_squads.is_empty() {
            return Err(invalid("this saved opponent references an external Unity squad library"));
        }
        let ships = scene.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                Some((ship.entity_id, ship.ship_type)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let mut actual = BTreeMap::<Vec<u8>, usize>::new();
        for squad in scene.freeplay_squad_pool(self.side, true) {
            let mut kinds = squad.members.iter().filter_map(|id| ships.get(id))
                .copied().collect::<Vec<_>>();
            kinds.sort_unstable();
            *actual.entry(kinds).or_default() += 1;
        }
        let mut expected = BTreeMap::<Vec<u8>, usize>::new();
        for squad in &self.enemy_squads {
            if squad.side != self.side || squad.ships.is_empty() {
                return Err(invalid("saved Unity opponents must have nonempty squads of the saved faction"));
            }
            let mut kinds = squad.ships.iter().map(|ship|
                assets.ship_catalog().ships().iter()
                    .find(|asset| asset.name == ship.ship_type).map(|asset| asset.ship_type)
                    .ok_or_else(|| invalid("saved Unity opponent has an unknown ship class"))
            ).collect::<io::Result<Vec<_>>>()?;
            kinds.sort_unstable();
            *expected.entry(kinds).or_default() += 1;
        }
        if expected.is_empty() || actual != expected {
            return Err(invalid("the native template must contain the saved opposing squad compositions"));
        }
        Ok(self.enemy_squads.len())
    }
}

fn stage_switch(option: i32, template: Option<bool>) -> io::Result<bool> {
    match option {
        0 => Ok(false),
        1 => Ok(true),
        -1 => template.ok_or_else(|| invalid("random Unity option needs an authored native resolution")),
        _ => Err(invalid("unknown Unity FreePlay environment option")),
    }
}

fn move_fleet(document: &mut Value, scene: &NativePhysicalScene, side: i32, point: Point) -> io::Result<()> {
    if point.x == 0.0 && point.y == 0.0 { return Ok(()); }
    let homes = scene.starting_positions.ok_or_else(|| invalid("native Stage has no faction homes"))?;
    let index = usize::try_from(side - 1).ok().filter(|&value| value < 2)
        .ok_or_else(|| invalid("invalid Unity FreePlay faction"))?;
    let home = homes[index];
    let [x, y] = point.or_template([home.x, home.y]);
    if !x.is_finite() || !y.is_finite() || x < scene.bounds.min.x || x > scene.bounds.max.x ||
        y < scene.bounds.min.y || y > scene.bounds.max.y
    {
        return Err(invalid("saved Unity faction home lies outside the authored Stage"));
    }
    let delta = [f64::from(x - home.x), f64::from(y - home.y)];
    let ships = document["ships"].as_array_mut().ok_or_else(|| invalid("native template has no ships"))?;
    for ship in ships.iter_mut().filter(|ship| ship["side"].as_i64() == Some(i64::from(side))) {
        let old_x = ship["position"][0].as_f64().ok_or_else(|| invalid("native hull has no authored x position"))?;
        let old_y = ship["position"][1].as_f64().ok_or_else(|| invalid("native hull has no authored y position"))?;
        ship["position"] = json!([old_x + delta[0], old_y + delta[1]]);
    }
    document["starting_positions"][index] = json!([x, y]);
    Ok(())
}

pub(super) fn import(
    source: &Path, level_id: i64, template: &Path, save_root: &Path, keep_template_obstacles: bool,
) -> Result<PathBuf, Box<dyn Error>> {
    let library: SourceLibrary = super::unity_library_progress::read_json(source, 16 * 1024 * 1024)?;
    let mut matches = library.levels.into_iter().filter(|level| level.id == level_id);
    let level = matches.next().ok_or_else(|| invalid("Unity saved level ID was not found"))?;
    if matches.next().is_some() { return Err(invalid("duplicate Unity saved level ID").into()); }
    if !super::valid_freeplay_level_name(&level.name) || !matches!(level.side, 1 | 2) ||
        level.obstacle_list.len() > 4096 || level.supply_capacity <= 0
    {
        return Err(invalid("invalid Unity FreePlay name, faction, obstacle count or supply-capacity value").into());
    }

    let template = template.canonicalize()?;
    let root = template.parent().ok_or_else(|| invalid("native template has no asset directory"))?;
    let mut document: Value = super::unity_library_progress::read_json(&template, 1024 * 1024)?;
    let config: RunConfig = serde_json::from_value(document.clone())?;
    if !can_archive_named_freeplay_level(&config) || config.episodes_per_world != 1 ||
        uses_fish_tank_score(&config) || config.levels[0].freeplay_deployment.is_some() ||
        config.levels[0].freeplay_opponent_deployment.is_some() ||
        config.levels[0].freeplay_commander_side.is_some()
    {
        return Err(invalid("Unity FreePlay needs a standalone authored native Stage template").into());
    }

    let physical = &config.levels[0];
    let scene_path = resolve(root, &physical.scene);
    let mut scene_json: Value = super::unity_library_progress::read_json(&scene_path, 4 * 1024 * 1024)?;
    if scene_json["native_game_schema"] != 1 {
        return Err(invalid("Unity FreePlay import requires a native game scene template").into());
    }
    let mut assets = vec![(physical.scene.clone(), serde_json::to_vec(&scene_json)?)];
    for path in [&config.collision_matrix, &config.stage_palette].into_iter().flatten() {
        assets.push((path.clone(), fs::read(resolve(root, path))?));
    }
    let stage = load_frozen_freeplay_stage(&config, &assets)?;
    let draft = SavedFreeplayVariant { run: document.clone(), assets };
    let scene = parse_frozen_freeplay_scene(&draft, physical, &stage)?;
    if !super::allows_freeplay_faction_switch(physical, &scene) ||
        authored_freeplay_side(&scene) != Some(3 - level.side)
    {
        return Err(invalid("the native template must be an elimination battle with the saved player faction").into());
    }
    level.check_backdrop(&scene)?;
    let opposing_squads = level.verify_opposition(&scene, &stage)?;

    let mut layout = physical.native_layout.clone().unwrap_or_default();
    match level.terrain()? {
        terrain @ (Terrain::None | Terrain::ScaledBoxes) => {
            // These edits are a separate run layout over the fully parsed
            // scene layout. Reject a second layer of native edits whose
            // ordering could otherwise target stale or removed IDs.
            if physical.native_layout.is_some() {
                return Err(invalid("replacement obstacles need a template with its geometry in the scene").into());
            }
            layout.remove_static_ids = scene.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::BoxObstacle { entity_id, prefab_name, .. }
                    if stage.box_catalog().by_name(prefab_name)
                        .is_some_and(|asset| asset.kind == ObstacleKind::StaticObstacle) => Some(*entity_id),
                NativeAuthoredEntity::PolygonObstacle { entity_id, .. } => Some(*entity_id),
                _ => None,
            }).collect();
            if matches!(terrain, Terrain::ScaledBoxes) {
                let prefab = stage.box_catalog().by_name("_Obstacle Prefab")
                    .ok_or_else(|| invalid("native Stage lacks Unity's pooled obstacle prefab"))?;
                let mut id = scene.entities.iter().map(NativeAuthoredEntity::entity_id).max().unwrap_or(0);
                for obstacle in &level.obstacle_list {
                    id = id.checked_add(1).filter(|&value| value < i64::MAX)
                        .ok_or_else(|| invalid("saved obstacle identities exhausted"))?;
                    layout.add_static_boxes.push(NativePlacedStaticBox {
                        entity_id: id, prefab_name: "_Obstacle Prefab".into(),
                        position: obstacle.position.coordinates(),
                        rotation_degrees: prefab.default_pose.rotation_degrees,
                        local_corners: None, local_scale: Some(obstacle.scale.coordinates()),
                        kills_ships_on_contact: false,
                    });
                }
            }
        }
        Terrain::Template(name) if !keep_template_obstacles => return Err(invalid(format!(
            "saved obstacle layout {name:?} needs its authored native geometry and --keep-template-obstacles",
        )).into()),
        Terrain::Template(_) => {}
    }
    document["levels"][0]["native_layout"] = serde_json::to_value(&layout)?;

    scene_json["level_name"] = json!(level.name);
    scene_json["activate_fog_of_war"] = json!(stage_switch(level.fog_of_war, scene.activate_fog_of_war)?);
    let mining = stage_switch(level.mining, scene.activate_mining)?;
    scene_json["activate_mining"] = json!(mining);
    if !mining { scene_json["mining_asteroids"] = json!([]); }
    let asteroids = match level.asteroid_option {
        -1 => scene.activate_collision_asteroids,
        0 => false,
        1..=3 => true,
        _ => return Err(invalid("unknown Unity collision asteroid option").into()),
    };
    scene_json["activate_collision_asteroids"] = json!(asteroids);
    if !asteroids {
        scene_json["full_collision_asteroids"] = json!([]);
        scene_json["initial_random_full_asteroids"] = json!(0);
        document["levels"][0]["initial_full_asteroids"] = json!(0);
        document["levels"][0]["collision_asteroid_timer"] = Value::Null;
    } else if level.asteroid_option > 0 {
        let mut timer = physical.collision_asteroid_timer
            .ok_or_else(|| invalid("asteroid-enabled Unity levels need the authored Stage spawn rate"))?;
        if level.asteroid_option >= 2 {
            timer.minimum_seconds = if level.asteroid_option == 3 { 1 }
                else { (timer.minimum_seconds / 2).max(1) };
            timer.maximum_seconds = (timer.maximum_seconds / 2).max(timer.minimum_seconds);
        }
        document["levels"][0]["collision_asteroid_timer"] = serde_json::to_value(timer)?;
    }
    move_fleet(&mut scene_json, &scene, 3 - level.side, level.user_starting_position)?;
    move_fleet(&mut scene_json, &scene, level.side, level.ai_starting_position)?;

    let mut bundled = vec![(PathBuf::from("scene.json"), serde_json::to_vec(&scene_json)?)];
    for (original, output, key) in [
        (&config.collision_matrix, SAVED_LEVEL_MATRIX, "collision_matrix"),
        (&config.stage_palette, SAVED_LEVEL_PALETTE, "stage_palette"),
    ] {
        if let Some(original) = original {
            bundled.push((PathBuf::from(output), draft.asset(original)?.to_vec()));
            document[key] = json!(output);
        }
    }
    document["levels"][0]["scene"] = json!("scene.json");
    document["levels"][0]["supply_capacity"] = serde_json::to_value(SourceSupplyCapacity {
        player_side: 3 - level.side, max_tsv: level.supply_capacity as u64,
        basis: SupplyCapacityBasis::StartingFleet,
    })?;
    let final_config: RunConfig = serde_json::from_value(document.clone())?;
    let variant = SavedFreeplayVariant { run: document, assets: bundled };
    let final_level = &final_config.levels[0];
    let result = parse_frozen_freeplay_scene(&variant, final_level, &stage)?;
    level.verify_opposition(&result, &stage)?;
    if let Some(capacity) = final_level.supply_capacity {
        validate_source_supply_capacity(&result, capacity)?;
    }
    let used = starting_fleet_supply(&result, 3 - level.side)?;
    if used == 0 { return Err(invalid("native template has no living player fleet").into()); }
    // Run-level AI queues can reference authored resources. A disabled
    // mining field cannot leave an old explicit target in the new run.
    if !mining && final_level.scripted_queues.iter().flat_map(|queue| &queue.orders)
        .any(|command| matches!(command, super::ScriptedOrderConfig::Mining { .. }))
    {
        return Err(invalid("native template AI orders require a mining asteroid removed by this save").into());
    }
    let manifest = publish_portable_freeplay(save_root, &level.name, variant)?;
    println!("{}", json!({
        "kind": "native_unity_freeplay_imported", "level_id": level.id,
        "manifest": manifest, "opponent_squads": opposing_squads,
        "player_tsv": used, "saved_scaled_obstacles": layout.add_static_boxes.len(),
    }));
    Ok(manifest)
}
