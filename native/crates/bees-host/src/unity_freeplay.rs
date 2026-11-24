//! Convert a Unity LevelOptions record into a portable native saved Level.
//! An authored Stage supplies physical data not present in LevelOptions.

use std::collections::{BTreeMap, HashMap, VecDeque};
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
    chosen_shooting_strategy: Option<String>,
    cease_fire: Option<bool>,
    is_matching_speed: Option<bool>,
    color: Option<SourceColor>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceShip { ship_type: String, offset: Option<Point> }

#[derive(Deserialize)]
struct SourceColor { r: f32, g: f32, b: f32, a: f32 }

impl SourceColor {
    fn rgb(&self) -> io::Result<Option<[u8; 3]>> {
        if [self.r, self.g, self.b, self.a].iter().any(|value| !(0.0..=1.0).contains(value)) {
            return Err(invalid("saved Unity opponent has an invalid color"));
        }
        Ok((self.a != 0.0).then(|| [self.r, self.g, self.b].map(|value| (value * 255.0).round() as u8)))
    }
}

struct OpponentMatch<'a> {
    item_id: i64,
    saved: &'a SourceSquad,
    ships: Vec<(i64, &'a SourceShip)>,
}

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

    fn match_opposition(
        &self, scene: &NativePhysicalScene, assets: &bees_host::scene_assets::NativeSceneAssets,
    ) -> io::Result<Vec<OpponentMatch<'_>>> {
        if !self.enemy_existing_squads.is_empty() {
            return Err(invalid("this saved opponent references an external Unity squad library"));
        }
        let ships = scene.entities.iter().filter_map(|entity| match entity {
            NativeAuthoredEntity::Ship(ship) if !ship.vitals.is_dead() =>
                Some((ship.entity_id, ship.ship_type)),
            _ => None,
        }).collect::<HashMap<_, _>>();
        let mut candidates = BTreeMap::<Vec<u8>, VecDeque<_>>::new();
        for squad in scene.freeplay_squad_pool(self.side, true) {
            let mut kinds = squad.members.iter().filter_map(|id| ships.get(id))
                .copied().collect::<Vec<_>>();
            kinds.sort_unstable();
            candidates.entry(kinds).or_default().push_back(squad);
        }
        let mismatch = || invalid("the native template must contain the saved opposing squad compositions");
        let mut matched = Vec::new();
        let ship_catalog = assets.ship_catalog();
        for squad in &self.enemy_squads {
            if squad.side != self.side || squad.ships.is_empty() {
                return Err(invalid("saved Unity opponents must have nonempty squads of the saved faction"));
            }
            let kinds = squad.ships.iter().map(|ship|
                ship_catalog.ships().iter()
                    .find(|asset| asset.name == ship.ship_type).map(|asset| asset.ship_type)
                    .ok_or_else(|| invalid("saved Unity opponent has an unknown ship class"))
            ).collect::<io::Result<Vec<_>>>()?;
            let mut key = kinds.clone();
            key.sort_unstable();
            let authored = candidates.get_mut(&key).and_then(VecDeque::pop_front)
                .ok_or_else(mismatch)?;
            let mut available = HashMap::<u8, VecDeque<i64>>::new();
            for &id in &authored.members {
                if let Some(&kind) = ships.get(&id) {
                    available.entry(kind).or_default().push_back(id);
                }
            }
            let slots = squad.ships.iter().zip(kinds).map(|(ship, kind)| {
                let id = available.get_mut(&kind).and_then(VecDeque::pop_front).ok_or_else(mismatch)?;
                Ok((id, ship))
            }).collect::<io::Result<Vec<_>>>()?;
            matched.push(OpponentMatch { item_id: authored.item_id, saved: squad, ships: slots });
        }
        if matched.is_empty() || candidates.values().any(|squads| !squads.is_empty()) {
            return Err(mismatch());
        }
        Ok(matched)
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

fn translate_ship(ship: &mut Value, delta: [f64; 2]) -> io::Result<()> {
    let x = ship["position"][0].as_f64().ok_or_else(|| invalid("native hull has no authored x position"))?;
    let y = ship["position"][1].as_f64().ok_or_else(|| invalid("native hull has no authored y position"))?;
    ship["position"] = json!([x + delta[0], y + delta[1]]);
    Ok(())
}

fn apply_squad_settings(squad: &mut Value, saved: &SourceSquad, slowest: Option<f64>) -> io::Result<()> {
    if let Some(name) = &saved.chosen_shooting_strategy {
        let shooter = bees_hivemind::protocol::SHOOTING_STRATEGIES.iter()
            .position(|strategy| *strategy == name.as_str())
            .ok_or_else(|| invalid("unrecognized Unity opponent shooting strategy"))? + 1;
        squad["shooting_strategy_id"] = json!(shooter);
    }
    if let Some(color) = &saved.color { squad["custom_color_rgb"] = json!(color.rgb()?); }
    if let Some(cease_fire) = saved.cease_fire { squad["cease_fire"] = json!(cease_fire); }
    if let Some(matching) = saved.is_matching_speed {
        squad["matching_speed"] = json!(if matching { slowest } else { None });
    }
    Ok(())
}

fn apply_opposition(document: &mut Value, squads: &[OpponentMatch<'_>]) -> io::Result<usize> {
    let ships_by_id = document["ships"].as_array().ok_or_else(|| invalid("native template has no ships"))?
        .iter().enumerate().filter_map(|(index, ship)| ship["entity_id"].as_i64().map(|id| (id, index)))
        .collect::<HashMap<_, _>>();
    let squads_by_id = document["squads"].as_array().ok_or_else(|| invalid("native template has no squads"))?
        .iter().enumerate().filter_map(|(index, squad)| squad["item_id"].as_i64().map(|id| (id, index)))
        .collect::<HashMap<_, _>>();
    let mut parent_deltas = HashMap::<i64, [f64; 2]>::new();
    let mut parent_settings = HashMap::new();
    let mut restored_slots = 0;
    for entry in squads {
        let id = entry.item_id;
        let index = *squads_by_id.get(&id)
            .ok_or_else(|| invalid("saved enemy squads must be physically authored before native layout edits"))?;
        let mut slowest = None::<f64>;
        for &(entity, saved) in &entry.ships {
            parent_settings.insert(entity, entry.saved);
            let ship_index = *ships_by_id.get(&entity)
                .ok_or_else(|| invalid("saved enemy hulls must be physically authored in the native scene"))?;
            let ship = &mut document["ships"][ship_index];
            if let Some(cease_fire) = entry.saved.cease_fire { ship["cease_fire"] = json!(cease_fire); }
            let speed = ship["base_speed"].as_f64().ok_or_else(|| invalid("native hull has no source speed"))?;
            slowest = Some(slowest.map_or(speed, |prior| prior.min(speed)));
            if let Some(offset) = saved.offset {
                let [x, y] = offset.coordinates();
                let old_x = ship["formation_offset"][0].as_f64()
                    .ok_or_else(|| invalid("native hull has no authored x formation slot"))?;
                let old_y = ship["formation_offset"][1].as_f64()
                    .ok_or_else(|| invalid("native hull has no authored y formation slot"))?;
                if !x.is_finite() || !y.is_finite() {
                    return Err(invalid("Unity squad slot must be finite"));
                }
                let delta = [f64::from(x) - old_x, f64::from(y) - old_y];
                translate_ship(ship, delta)?;
                ship["formation_offset"] = json!([x, y]);
                parent_deltas.insert(entity, delta);
                restored_slots += 1;
            }
        }
        apply_squad_settings(&mut document["squads"][index], entry.saved, slowest)?;
    }
    let mut decks = HashMap::new();
    let ships = document["ships"].as_array_mut().ok_or_else(|| invalid("native template has no ships"))?;
    for ship in ships {
        let parent = ship["drone_carrier_id"].as_i64().or_else(|| {
            (ship["special"]["kind"] == "striker").then(|| ship["special"]["carrier_id"].as_i64()).flatten()
        });
        if let Some(delta) = parent.and_then(|id| parent_deltas.get(&id)) {
            translate_ship(ship, *delta)?;
        }
        if let Some(saved) = parent.and_then(|id| parent_settings.get(&id)).copied() {
            if let Some(cease_fire) = saved.cease_fire { ship["cease_fire"] = json!(cease_fire); }
            let id = ship["entity_id"].as_i64().ok_or_else(|| invalid("Carrier child has no authored identity"))?;
            let speed = ship["base_speed"].as_f64().ok_or_else(|| invalid("Carrier child has no source speed"))?;
            decks.insert(id, (saved, speed));
        }
    }
    for squad in document["squads"].as_array_mut().into_iter().flatten() {
        if squad["is_carrier_squad"] != true { continue; }
        let members = squad["members"].as_array().into_iter().flatten().filter_map(Value::as_i64)
            .filter_map(|id| decks.get(&id)).collect::<Vec<_>>();
        if let Some((saved, _)) = members.first().copied() {
            let speed = members.iter().map(|(_, speed)| *speed).reduce(f64::min);
            apply_squad_settings(squad, saved, speed)?;
        }
    }
    Ok(restored_slots)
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
        translate_ship(ship, delta)?;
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
    let opposition = level.match_opposition(&scene, &stage)?;
    let opposing_squads = opposition.len();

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
    let restored_slots = apply_opposition(&mut scene_json, &opposition)?;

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
    level.match_opposition(&result, &stage)?;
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
        "restored_opponent_slots": restored_slots,
        "player_tsv": used, "saved_scaled_obstacles": layout.add_static_boxes.len(),
    }));
    Ok(manifest)
}
