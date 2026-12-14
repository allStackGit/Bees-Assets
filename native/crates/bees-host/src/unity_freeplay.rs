//! Convert a Unity LevelOptions record into a portable native saved Level.
//! An authored Stage supplies physical data not present in LevelOptions.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bees_gameplay::level_rules::NativeCollisionAsteroidTimerSpec;
use bees_host::scene_builder::NativeAuthoredEntity;
use bees_host::unity_scene_snapshot::{NativeMapBackdrop, NativePhysicalScene,
    NativeLevelLayout, NativePlacedFireTank, NativePlacedStaticBox, NativePlacedStaticPolygon};
use bees_sim::collision::Aabb;
use bees_sim::geometry::Vec2;
use bees_sim::obstacle::ObstacleKind;
use bees_sim::simulation::RandomStream;
use bees_sim::squad_movement::authored_placement_offset;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::unity_freeplay_campaign_sources::CampaignSources;
use super::{authored_freeplay_side, can_archive_named_freeplay_level, contextual,
    invalid, load_frozen_freeplay_stage, parse_frozen_freeplay_scene, publish_portable_freeplay,
    resolve, starting_fleet_supply, uses_fish_tank_score, validate_source_supply_capacity,
    RunConfig, SavedFreeplayVariant, SourceSupplyCapacity, SupplyCapacityBasis,
    SAVED_LEVEL_MATRIX, SAVED_LEVEL_PALETTE};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceLibrary { levels: Vec<Value> }

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceLevel {
    id: i64,
    side: i32,
    name: String,
    map_index: i32,
    obstacles: Option<String>,
    obstacle_map_index: Option<usize>,
    #[serde(default, deserialize_with = "null_default")]
    obstacle_list: Vec<Obstacle>,
    asteroid_option: i32,
    fog_of_war: i32,
    mining: i32,
    supply_capacity: i32,
    #[serde(default)]
    enemy_reinforcements_option: i32,
    #[serde(default)]
    enemy_reinforcement_delay: i32,
    #[serde(default)]
    has_squad_action_box: Option<bool>,
    #[serde(default, deserialize_with = "null_default")]
    enemy_squads: Vec<SourceSquad>,
    #[serde(default, deserialize_with = "null_default")]
    enemy_reinforcements: Vec<SourceSquad>,
    #[serde(default, deserialize_with = "null_default")]
    enemy_existing_squads: Vec<i64>,
    #[serde(default, deserialize_with = "null_default")]
    user_starting_position: Point,
    #[serde(default, rename = "AIStartingPosition", deserialize_with = "null_default")]
    ai_starting_position: Point,
}

pub(super) fn requires_external_fleet_files(source: &Path) -> io::Result<bool> {
    let library: SourceLibrary = super::unity_library_progress::read_json(source, 16 * 1024 * 1024)?;
    for record in library.levels {
        let level: SourceLevel = serde_json::from_value(record).map_err(io::Error::other)?;
        if !level.enemy_existing_squads.is_empty() {
            return Ok(true);
        }
        let embedded_squads = level.enemy_squads.iter().chain(
            (level.enemy_reinforcements_option == 1).then_some(&level.enemy_reinforcements)
                .into_iter().flatten(),
        );
        if embedded_squads.flat_map(|squad| &squad.ships)
            .any(|ship| ship.fleet_id.is_some_and(|id| id >= 0))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Obstacle { position: Point, scale: Point }

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
struct Point { x: f32, y: f32 }

impl Point {
    fn coordinates(self) -> [f32; 2] { [self.x, self.y] }

    fn nonzero_coordinates(self) -> Option<[f32; 2]> {
        (self.x != 0.0 || self.y != 0.0).then(|| self.coordinates())
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct SourceSquad {
    id: Option<i64>,
    name: Option<String>,
    side: i32,
    ships: Vec<SourceShip>,
    chosen_shooting_strategy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    should_chase: Option<bool>,
    cease_fire: Option<bool>,
    is_matching_speed: Option<bool>,
    color: Option<SourceColor>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct SourceShip { fleet_id: Option<i64>, ship_type: String, offset: Option<Point> }

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq)]
struct ExternalFleetShip {
    #[serde(rename = "i")]
    id: i64,
    #[serde(rename = "t")]
    kind: u8,
    #[serde(rename = "d")]
    dead: u8,
}

#[derive(Clone, Copy)]
pub(super) struct FleetFiles<'a> {
    pub squads: Option<&'a Path>,
    pub fleet: &'a Path,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
struct SourceColor { r: f32, g: f32, b: f32, a: f32 }

impl SourceColor {
    fn rgb(&self) -> io::Result<Option<[u8; 3]>> {
        if [self.r, self.g, self.b, self.a].iter().any(|value| !(0.0..=1.0).contains(value)) {
            return Err(invalid("saved Unity opponent has an invalid color"));
        }
        Ok((self.a != 0.0).then(|| [self.r, self.g, self.b].map(|value| (value * 255.0).round() as u8)))
    }
}

fn read_original_fleet(
    file: &Path, ships: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<HashMap<i64, ExternalFleetShip>, Box<dyn Error>> {
    let records: Vec<ExternalFleetShip> =
        super::unity_library_progress::read_json(file, 16 * 1024 * 1024)?;
    validate_original_fleet(records, ships).map_err(Into::into)
}

fn validate_original_fleet(
    records: Vec<ExternalFleetShip>, ships: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<HashMap<i64, ExternalFleetShip>> {
    let mut fleet = HashMap::new();
    for ship in records {
        if ship.dead > 1 || ships.by_type(ship.kind).is_none() || fleet.insert(ship.id, ship).is_some() {
            return Err(invalid("external Unity fleet has a duplicate or invalid hull"));
        }
    }
    Ok(fleet)
}

fn living_external_squad(
    mut squad: SourceSquad, fleet: &HashMap<i64, ExternalFleetShip>,
    ships: &bees_sim::ship_assets::ShipAssetCatalog, active_hulls: &mut HashSet<i64>,
) -> io::Result<SourceSquad> {
    let mut living = Vec::new();
    for ship in squad.ships {
        let fleet_id = ship.fleet_id.ok_or_else(|| invalid("external Unity squad member has no FleetId"))?;
        let record = fleet.get(&fleet_id)
            .ok_or_else(|| invalid(format!("external Unity FleetShip {fleet_id} was not found")))?;
        if ships.by_type(record.kind).is_none_or(|kind| kind.name != ship.ship_type) {
            return Err(invalid(format!("external Unity FleetShip {fleet_id} changed ship class")));
        }
        if record.dead == 1 { continue; }
        if !active_hulls.insert(fleet_id) {
            return Err(invalid(format!("external Unity FleetShip {fleet_id} is assigned twice")));
        }
        living.push(ship);
    }
    squad.ships = living;
    Ok(squad)
}

fn filter_embedded_fleet_losses(
    squads: &mut Vec<SourceSquad>, fleet: &HashMap<i64, ExternalFleetShip>,
    ships: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<usize> {
    let mut removed = 0;
    for squad in squads.iter_mut() {
        let mut living = Vec::with_capacity(squad.ships.len());
        for ship in squad.ships.drain(..) {
            let Some(id) = ship.fleet_id.filter(|id| *id >= 0) else {
                // Unity-generated hulls use negative FleetShip IDs and have
                // no persistent dead/live record to consult.
                living.push(ship);
                continue;
            };
            let record = fleet.get(&id)
                .ok_or_else(|| invalid(format!("embedded Unity FleetShip {id} was not found")))?;
            if ships.by_type(record.kind).is_none_or(|kind| kind.name != ship.ship_type) {
                return Err(invalid(format!("embedded Unity FleetShip {id} changed ship class")));
            }
            if record.dead == 1 {
                removed += 1;
            } else {
                living.push(ship);
            }
        }
        squad.ships = living;
    }
    squads.retain(|squad| !squad.ships.is_empty());
    Ok(removed)
}

fn resolve_saved_squads(
    squad_list: &mut Vec<SourceSquad>, ids: &[i64], side: i32, files: FleetFiles<'_>,
    ships: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<usize, Box<dyn Error>> {
    let mut squads = HashMap::new();
    let squad_file = files.squads.ok_or_else(|| invalid(
        "saved Unity opponent IDs require --enemy-squads",
    ))?;
    for squad in super::unity_library_progress::read_json::<Vec<SourceSquad>>(squad_file, 16 * 1024 * 1024)? {
        let id = squad.id.ok_or_else(|| invalid("external Unity SavedSquad has no Id"))?;
        if squads.insert(id, squad).is_some() {
            return Err(invalid("external Unity squad library contains duplicate IDs").into());
        }
    }
    let fleet = read_original_fleet(files.fleet, ships)?;
    let mut squad_ids = squad_list.iter().filter_map(|squad| squad.id).collect::<HashSet<_>>();
    let mut active_hulls = squad_list.iter().flat_map(|squad| &squad.ships)
        .filter_map(|ship| ship.fleet_id).collect::<HashSet<_>>();
    let prior_count = squad_list.len();
    for id in ids.iter().copied() {
        if !squad_ids.insert(id) {
            return Err(invalid(format!("Unity saved squad {id} occurs more than once")).into());
        }
        let mut squad = squads.remove(&id)
            .ok_or_else(|| invalid(format!("external Unity saved squad {id} was not found")))?;
        if squad.side != side {
            return Err(invalid(format!("external Unity saved squad {id} belongs to the wrong faction")).into());
        }
        squad = living_external_squad(squad, &fleet, ships, &mut active_hulls)?;
        // LevelConstructor omits empty squads after filtering deaths.
        if !squad.ships.is_empty() {
            squad_list.push(squad);
        }
    }
    Ok(squad_list.len() - prior_count)
}

#[derive(Clone, Copy)]
pub(super) struct PlayerDeployment<'a> {
    pub files: FleetFiles<'a>,
    pub squad_ids: &'a [i64],
}

struct SquadMatch<'a> {
    item_id: i64,
    saved: &'a SourceSquad,
    ships: Vec<(i64, &'a SourceShip)>,
}

pub(super) const NAMED_FREEPLAY_TERRAIN: &[(&str, u32)] = &[
    ("Maze", 512), ("Three Paths", 512), ("Forest", 512), ("The Wall", 512),
    ("Bee-noculars", 512), ("Bluer Pastures", 512), ("Minesweeper", 512),
    ("On the Defensive", 1024), ("On the Offensive", 1024), ("Pressing Forward", 1024),
    ("Pushback", 512),
];

#[derive(Clone, Copy)]
pub(super) struct FreeplaySetup {
    map_index: i32,
    terrain: &'static str,
    minimum_map_size: u32,
    asteroid_option: i32,
    fog_of_war: i32,
    mining: i32,
    pub(super) supply: Option<i32>,
}

impl Default for FreeplaySetup {
    fn default() -> Self {
        Self { map_index: -1, terrain: "No", minimum_map_size: 0, asteroid_option: -1,
            fog_of_war: -1, mining: -1, supply: None }
    }
}

pub(super) fn choose_custom_freeplay() -> Result<Option<FreeplaySetup>, Box<dyn Error>> {
    use bees_host::presentation::{enter_freeplay_supply, select_library_list, BattleMenuRow};

    let maps = source_maps()?;
    let planets = std::iter::once(("Random planet", -1, u32::MAX))
        .chain(maps.iter().enumerate().map(|(index, map)|
            (map.title(), index as i32, (map.half_extents[0] * 2.0) as u32)))
        .collect::<Vec<_>>();
    let terrain = [("Open field", "No", 0), ("Random obstacle field", "", 0)]
        .into_iter().chain(NAMED_FREEPLAY_TERRAIN.iter().map(|&(name, size)| (name, name, size)))
        .collect::<Vec<_>>();
    let flags = [("Random", -1), ("Off", 0), ("On", 1)];
    let asteroids = [("Random", -1), ("Off", 0), ("Normal", 1), ("Frequent", 2), ("Very frequent", 3)];

    let mut planet = 0;
    let mut ground = 0;
    let mut asteroid = 0;
    let mut fog = 0;
    let mut mining = 0;
    let mut supply = None;
    let mut selected = 0;
    loop {
        let settings = [
            ("Planet", format!("  [{}]", planets[planet].0)),
            ("Obstacles", format!("  [{}]", terrain[ground].0)),
            ("Collision asteroids", format!("  [{}]", asteroids[asteroid].0)),
            ("Fog of war", format!("  [{}]", flags[fog].0)),
            ("Mining", format!("  [{}]", flags[mining].0)),
            ("Supply limit", supply.map_or_else(|| "  [Faction default]".to_owned(),
                |cap| format!("  [{cap} TSV]"))),
        ];
        let rows = std::iter::once(BattleMenuRow {
            title: "Choose opposing fleet", status: "", unlocked: true,
        }).chain(settings.iter().map(|(title, status)|
            BattleMenuRow { title, status, unlocked: true }
        )).collect::<Vec<_>>();
        match select_library_list("Custom FreePlay", &rows, &mut selected, false)? {
            None => return Ok(None),
            Some(0) => return Ok(Some(FreeplaySetup {
                map_index: planets[planet].1, terrain: terrain[ground].1, minimum_map_size: terrain[ground].2,
                asteroid_option: asteroids[asteroid].1, fog_of_war: flags[fog].1,
                mining: flags[mining].1, supply,
            })),
            Some(1) => {
                let choices = planets.iter().map(|&(title, _, size)| BattleMenuRow {
                    title, status: "", unlocked: size >= terrain[ground].2,
                }).collect::<Vec<_>>();
                let mut choice = planet;
                if let Some(index) = select_library_list("Planet", &choices, &mut choice, false)? { planet = index; }
            }
            Some(2) => {
                let choices = terrain.iter().map(|&(title, _, size)| BattleMenuRow {
                    title, status: "", unlocked: size <= planets[planet].2,
                }).collect::<Vec<_>>();
                let mut choice = ground;
                if let Some(index) = select_library_list("Obstacles", &choices, &mut choice, false)? { ground = index; }
            }
            Some(option @ 3..=5) => {
                let (choices, choice) = match option {
                    3 => (&asteroids[..], &mut asteroid),
                    4 => (&flags[..], &mut fog),
                    _ => (&flags[..], &mut mining),
                };
                let choices = choices.iter().map(|&(title, _)|
                    BattleMenuRow { title, status: "", unlocked: true }).collect::<Vec<_>>();
                let mut cursor = *choice;
                if let Some(index) = select_library_list(settings[option - 1].0, &choices, &mut cursor, false)? {
                    *choice = index;
                }
            }
            Some(6) => {
                let choices = ["Use faction default", "Enter a supply limit"].map(|title|
                    BattleMenuRow { title, status: "", unlocked: true });
                match select_library_list("Supply Limit", &choices, &mut usize::from(supply.is_some()), false)? {
                    Some(0) => supply = None,
                    Some(1) => {
                        if let Some(cap) = enter_freeplay_supply(supply)? { supply = Some(cap); }
                    }
                    _ => {}
                }
            }
            _ => unreachable!("FreePlay menu choice comes from the visible rows"),
        }
    }
}

enum Terrain { None, ScaledBoxes, Random, Named(String) }

#[derive(Deserialize)]
struct LegacyEnvironment {
    layouts: HashMap<String, Vec<LegacyStaticObstacle>>,
    collision_asteroids: LegacyCollisionAsteroids,
}

#[derive(Deserialize)]
pub(super) struct LegacyCollisionAsteroids {
    minimum_seconds: u32,
    maximum_seconds: u32,
    pub(super) max_speed_exclusive: u32,
    pub(super) prefab_numbers: Vec<u8>,
    pub(super) shard_prefab_numbers: Vec<u8>,
    pub(super) piece_prefab_numbers: Vec<u8>,
}

impl LegacyCollisionAsteroids {
    pub(super) fn timer(&self, option: i32) -> NativeCollisionAsteroidTimerSpec {
        let mut minimum_seconds = self.minimum_seconds.max(1);
        let mut maximum_seconds = self.maximum_seconds.max(minimum_seconds);
        if option >= 2 {
            minimum_seconds = if option == 3 { 1 } else { (minimum_seconds / 2).max(1) };
            maximum_seconds = (maximum_seconds / 2).max(minimum_seconds);
        }
        NativeCollisionAsteroidTimerSpec {
            minimum_seconds: minimum_seconds as f32,
            maximum_seconds: maximum_seconds as f32,
        }
    }
}

#[derive(Deserialize)]
struct LegacyStaticObstacle {
    position: [f32; 2],
    rotation_degrees: f32,
    health: i32,
    shape: LegacyStaticShape,
    #[serde(default)]
    visual_children: Vec<serde_json::Value>,
    #[serde(default)]
    visual_prefab_guid: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyStaticShape {
    Box { corners: [[f32; 2]; 4] },
    Polygon { vertices: Vec<[f32; 2]> },
}

#[derive(Deserialize)]
struct NamedLayout {
    walls: Vec<LegacyStaticObstacle>,
    fire_tanks: Vec<SourceFireTank>,
}

#[derive(Deserialize)]
struct SourceFireTank {
    wall: usize,
    position: [f32; 2],
    rotation_degrees: f32,
    layer: u8,
    max_health: i32,
    explosion_power: i32,
    local_vertices: Vec<[f32; 2]>,
}

fn find_named_layout(
    name: &str, legacy: &mut HashMap<String, Vec<LegacyStaticObstacle>>,
) -> Result<NamedLayout, Box<dyn Error>> {
    if let Some(walls) = legacy.remove(name) {
        return Ok(NamedLayout { walls, fire_tanks: Vec::new() });
    }
    let mut layouts: HashMap<String, NamedLayout> = serde_json::from_str(
        include_str!("../../../assets/unity-freeplay-resource-layouts.json"),
    )?;
    layouts.remove(name).ok_or_else(|| invalid(format!(
        "saved obstacle layout {name:?} needs authored native geometry and --keep-template-obstacles",
    )).into())
}

pub(super) fn add_stock_named_terrain(
    name: &str, layout: &mut NativeLevelLayout, last_id: &mut i64,
) -> Result<(), Box<dyn Error>> {
    let source = find_named_layout(name, &mut stock_environment()?.layouts)?;
    add_named_terrain(layout, source, last_id)?;
    Ok(())
}

pub(super) fn validate_fire_tank_contacts(
    layout: &NativeLevelLayout, stage: &bees_host::scene_assets::NativeSceneAssets,
) -> io::Result<()> {
    let rows = stage.collision_matrix_rows();
    let projectiles = stage.projectile_catalog();
    let layers = layout.add_fire_tanks.iter().map(|tank| tank.layer).collect::<HashSet<_>>();
    for layer in layers {
        if layer >= 32 || !projectiles.projectiles().iter().any(|shot|
            shot.shape.is_some() && rows[usize::from(layer)] & (1_u32 << shot.collision_layer) != 0)
        {
            return Err(invalid("the Fire Tank layer needs projectile contact in the source collision matrix"));
        }
    }
    Ok(())
}

fn add_named_terrain(
    layout: &mut NativeLevelLayout, source: NamedLayout, last_id: &mut i64,
) -> io::Result<()> {
    let mut wall_ids = Vec::with_capacity(source.walls.len());
    for obstacle in source.walls {
        let entity_id = next_identity(last_id)?;
        wall_ids.push(entity_id);
        let LegacyStaticObstacle { position, rotation_degrees, health, shape, visual_children,
            visual_prefab_guid } = obstacle;
        let visual = match (visual_prefab_guid.as_deref(), visual_children.len()) {
            (None, 0) => None,
            (Some("ae1039ce8a41d7444af952a5f2b8d702"), 26) => Some(1),
            _ => return Err(invalid("unknown composite terrain artwork")),
        };
        match shape {
            LegacyStaticShape::Box { corners } if visual.is_none() => layout.add_static_boxes.push(NativePlacedStaticBox {
                entity_id, position, rotation_degrees, prefab_name: "_Obstacle Prefab".into(),
                local_corners: Some(corners), local_scale: None,
                kills_ships_on_contact: false, authored_health: Some(health),
            }),
            LegacyStaticShape::Polygon { vertices } =>
                layout.add_static_polygons.push(NativePlacedStaticPolygon {
                    entity_id, position, rotation_degrees, prefab_name: None,
                    local_vertices: Some(vertices),
                    local_scale: None, kills_ships_on_contact: false, authored_health: Some(health),
                    source_terrain_visual: visual,
                }),
            LegacyStaticShape::Box { .. } => return Err(invalid("composite terrain requires polygon geometry")),
        }
    }
    for tank in source.fire_tanks {
        let linked_obstacle_id = *wall_ids.get(tank.wall)
            .ok_or_else(|| invalid("authored Fire Tank references an unknown wall"))?;
        layout.add_fire_tanks.push(NativePlacedFireTank {
            entity_id: next_identity(last_id)?, linked_obstacle_id,
            position: tank.position, rotation_degrees: tank.rotation_degrees,
            layer: tank.layer, local_vertices: tank.local_vertices,
            explosion_power: tank.explosion_power, max_health: tank.max_health,
        });
    }
    Ok(())
}

#[derive(Deserialize)]
pub(super) struct SourceMap {
    backdrop: NativeMapBackdrop,
    bounds_max: [f32; 2],
    pub(super) half_extents: [f32; 2],
    camera_zoom: [f32; 2],
    player_home: [f32; 2],
    ai_home: [f32; 2],
    borders: Vec<SourceMapBorder>,
}

#[derive(Deserialize)]
struct SourceMapBorder {
    prefab_name: String,
    position: [f32; 2],
    rotation_degrees: f32,
    corners: [[f32; 2]; 4],
}

fn source_maps() -> Result<Vec<SourceMap>, serde_json::Error> {
    serde_json::from_str(include_str!("../../../assets/unity-freeplay-maps.json"))
}

fn stock_environment() -> Result<LegacyEnvironment, serde_json::Error> {
    serde_json::from_str(include_str!("../../../assets/unity-freeplay-environment.json"))
}

pub(super) fn stock_collision_asteroids() -> Result<LegacyCollisionAsteroids, serde_json::Error> {
    Ok(stock_environment()?.collision_asteroids)
}

impl SourceMap {
    fn title(&self) -> &'static str {
        match self.backdrop {
            NativeMapBackdrop::Pluto => "Pluto",
            NativeMapBackdrop::Neptune => "Neptune",
            NativeMapBackdrop::Titania => "Titania",
            NativeMapBackdrop::Uranus => "Uranus",
        }
    }

    pub(super) fn faction_homes(&self, player_side: i32) -> [[f32; 2]; 2] {
        if player_side == 1 { [self.player_home, self.ai_home] }
        else { [self.ai_home, self.player_home] }
    }

    pub(super) fn random_backdrop(random: &mut RandomStream, minimum_size: u32)
        -> io::Result<NativeMapBackdrop>
    {
        let eligible = source_maps()?.into_iter()
            .filter(|map| map.half_extents[0] * 2.0 >= minimum_size as f32)
            .collect::<Vec<_>>();
        if eligible.is_empty() {
            return Err(invalid("no original planet fits the selected obstacle layout"));
        }
        Ok(eligible[random.unity_next(eligible.len() as u32) as usize].backdrop)
    }

    pub(super) fn for_backdrop(backdrop: NativeMapBackdrop) -> io::Result<Self> {
        source_maps()?.into_iter().find(|map| map.backdrop == backdrop)
            .ok_or_else(|| invalid("native FreePlay map catalog is missing the selected planet"))
    }

    pub(super) fn add_borders(
        &self, layout: &mut NativeLevelLayout, last_id: &mut i64,
    ) -> io::Result<()> {
        for border in &self.borders {
            layout.add_map_borders.push(NativePlacedStaticBox {
                entity_id: next_identity(last_id)?, prefab_name: border.prefab_name.clone(),
                position: border.position, rotation_degrees: border.rotation_degrees,
                local_corners: Some(border.corners), local_scale: None,
                kills_ships_on_contact: false, authored_health: None,
            });
        }
        Ok(())
    }

    pub(super) fn bounds(&self) -> Aabb {
        let [x, y] = self.bounds_max;
        Aabb { min: Vec2::new(-x, -y), max: Vec2::new(x, y) }
    }

    pub(super) fn apply(&self, scene: &mut Value, run: &mut Value) {
        let [x, y] = self.bounds_max;
        let bounds = json!({ "min": [-x, -y], "max": [x, y] });
        scene["bounds"] = bounds.clone();
        scene["map_half_extents"] = json!(self.half_extents);
        scene["camera_zoom"] = json!(self.camera_zoom);
        scene["lethal_map_borders"] = json!(false);
        scene["constrain_map_borders"] = json!(false);
        if let Some(layout) = scene.get_mut("layout").and_then(Value::as_object_mut) {
            layout.remove("add_map_borders");
        }
        run["fragment_spawn"]["map_bounds"] = bounds;
        run["fragment_spawn"]["half_map_extents"] = json!(self.half_extents);
    }
}

impl SourceLevel {
    fn terrain(&self) -> io::Result<Terrain> {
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
        if name.is_empty() { return Ok(Terrain::Random); }
        Ok(Terrain::Named(name.to_owned()))
    }

    fn map(&self, random: &mut RandomStream) -> Result<SourceMap, Box<dyn Error>> {
        let maps = source_maps()?;
        if maps.is_empty() {
            return Err(invalid("native FreePlay map catalog is empty").into());
        }
        let index = if self.map_index == -1 {
            random.unity_next(maps.len() as u32) as usize
        } else {
            usize::try_from(self.map_index).map_err(|_| invalid("unknown Unity FreePlay MapIndex"))?
        };
        maps.into_iter().nth(index).ok_or_else(|| invalid("unknown Unity FreePlay MapIndex").into())
    }

    fn match_opposition(
        &self, scene: &NativePhysicalScene, assets: &bees_host::scene_assets::NativeSceneAssets,
    ) -> io::Result<Vec<SquadMatch<'_>>> {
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
            matched.push(SquadMatch { item_id: authored.item_id, saved: squad, ships: slots });
        }
        if matched.is_empty() || candidates.values().any(|squads| !squads.is_empty()) {
            return Err(mismatch());
        }
        Ok(matched)
    }

}

pub(super) fn environment_random(seed: u64) -> RandomStream {
    RandomStream::new(seed ^ 0x052d_72a9_cd3e_8b14)
}

pub(super) fn random_collision_asteroids(random: &mut RandomStream, static_terrain: bool) -> bool {
    random.unity_next(if static_terrain { 4 } else { 2 }) == 0
}

pub(super) fn random_fog(random: &mut RandomStream) -> bool {
    random.unity_next(2) == 0
}

pub(super) fn random_mining(random: &mut RandomStream, obstacles_or_asteroids: bool) -> bool {
    !obstacles_or_asteroids && random.unity_next(2) == 0
}

fn stage_switch(option: i32, resolve_random: impl FnOnce() -> bool) -> io::Result<bool> {
    match option {
        0 => Ok(false),
        1 => Ok(true),
        -1 => Ok(resolve_random()),
        _ => Err(invalid("unknown Unity FreePlay environment option")),
    }
}

pub(super) fn translate_ship(ship: &mut Value, delta: [f64; 2]) -> io::Result<()> {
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
    if let Some(chase) = saved.should_chase { squad["should_chase"] = json!(chase); }
    if let Some(matching) = saved.is_matching_speed {
        squad["matching_speed"] = json!(if matching { slowest } else { None });
    }
    Ok(())
}

fn apply_saved_squad_settings(document: &mut Value, squads: &[SquadMatch<'_>]) -> io::Result<usize> {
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
                let old = position(ship, "formation_offset")?;
                let kind = ship["ship_type"].as_u64().and_then(|kind| u8::try_from(kind).ok())
                    .ok_or_else(|| invalid("native hull has no authored class"))?;
                if !x.is_finite() || !y.is_finite() {
                    return Err(invalid("Unity squad slot must be finite"));
                }
                let adjustment = |[x, y]: [f32; 2]| authored_placement_offset(kind, entry.ships.len(), Vec2::new(x, y));
                let movement = adjustment([x, y]) - adjustment(old);
                let delta = [f64::from(movement.x), f64::from(movement.y)];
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

fn move_fleet(
    document: &mut Value, scene: &NativePhysicalScene, side: i32, [x, y]: [f32; 2],
) -> io::Result<()> {
    let homes = scene.starting_positions.ok_or_else(|| invalid("native Stage has no faction homes"))?;
    let index = usize::try_from(side - 1).ok().filter(|&value| value < 2)
        .ok_or_else(|| invalid("invalid Unity FreePlay faction"))?;
    let home = homes[index];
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

struct RebuiltFleet<'a> {
    matches: Vec<SquadMatch<'a>>,
    retired_squads: HashSet<i64>,
    retired_ships: HashSet<i64>,
    new_owners: HashSet<i64>,
    next_squad: i64,
    formation_rows: usize,
}

fn carrier_parent(ship: &Value) -> Option<i64> {
    ship["drone_carrier_id"].as_i64().or_else(||
        (ship["special"]["kind"] == "striker")
            .then(|| ship["special"]["carrier_id"].as_i64()).flatten())
}

fn next_identity(last: &mut i64) -> io::Result<i64> {
    *last = last.checked_add(1).filter(|&id| id < i64::MAX)
        .ok_or_else(|| invalid("native FreePlay identities exhausted"))?;
    Ok(*last)
}

fn configured_roster_edits(layout: &Value) -> bool {
    ["clone_squads", "merge_squads", "translate_squads", "remove_squads", "number_squads"]
        .into_iter().any(|key| layout[key].as_array().is_some_and(|edits| !edits.is_empty()))
}

fn clone_hull(
    source: &Value, id: i64, next_ship: &mut i64, position: [f32; 2], offset: [f32; 2],
    parent: Option<i64>, user_controlled: bool,
) -> io::Result<Value> {
    let mut ship = source.clone();
    ship["entity_id"] = json!(id);
    ship["fleet_ship_id"] = json!(id);
    ship["persistent_fleet"] = json!(parent.is_none());
    ship["user_controlled"] = json!(user_controlled);
    ship["position"] = json!(position);
    ship["formation_offset"] = json!(offset);
    ship["mined_cargo"] = json!(0);
    let special_kind = ship["special"]["kind"].as_str().map(str::to_owned);
    match special_kind.as_deref() {
        // Unity Queen.Setup starts a new immediate spawn timer; no campaign
        // wave, minion count, or timer progress belongs to a reconstructed
        // FreePlay hull.
        Some("queen") => {
            let spawn = ship["special"]["spawn"].as_object_mut()
                .ok_or_else(|| invalid("Queen prototype has no spawn state"))?;
            spawn.insert("initial_until_next_wave_seconds".into(), json!(0.0));
            spawn.insert("initial_start_immediate".into(), json!(true));
            spawn.insert("initial_next_wave_sequence".into(), json!(0));
            spawn.insert("initial_minions_spawned".into(), json!(0));
            spawn.insert("initial_max_concurrent_waves".into(), json!(0));
            spawn.insert("initial_active_waves".into(), json!([]));
        }
        // Scout.Setup re-enables beacon drops and starts fully charged.
        // Cooldown/drop counters are runtime-owned, so only the authored
        // game-scene switch is represented here.
        Some("scout") => ship["special"]["enabled"] = json!(true),
        _ => {}
    }
    if ship["special_weapon"].is_object() {
        ship["special_weapon"]["weapon_id"] = json!(next_identity(next_ship)?);
    }
    set_ability_controller(&mut ship, user_controlled)?;
    if let Some(parent) = parent {
        if ship["ship_type"] == 8 {
            ship["drone_carrier_id"] = json!(parent);
        } else {
            ship["special"]["carrier_id"] = json!(parent);
            ship["special"]["offset_from_center"] = json!(offset);
        }
    }
    Ok(ship)
}

pub(super) fn set_ability_controller(ship: &mut Value, user_controlled: bool) -> io::Result<()> {
    match ship["special"]["kind"].as_str() {
        Some("queen") => {
            let minion = &mut ship["special"]["spawn"]["minion"];
            let range = minion["sight"]["effective_range"].as_i64()
                .ok_or_else(|| invalid("Queen prototype is missing its minion vision range"))?;
            minion["vision_registered"] = json!(!user_controlled);
            minion["sight"]["enabled"] = json!(!user_controlled && range > 0);
            minion["sight"]["trigger_range"] = json!(if user_controlled { 0 } else { range });
            minion["sight"]["fog_radius"] = json!(user_controlled.then_some(range));
        }
        Some("scout") => {
            let beacon = &mut ship["special"]["beacon"];
            beacon["hivemind_registered"] = json!(!user_controlled);
            beacon["hivemind_vision_enabled"] = json!(!user_controlled);
        }
        _ => {}
    }
    Ok(())
}

fn position(value: &Value, field: &str) -> io::Result<[f32; 2]> {
    let read = |axis| value[field][axis].as_f64().map(|value| value as f32)
        .filter(|value| value.is_finite()).ok_or_else(|| invalid("invalid authored fleet coordinate"));
    Ok([read(0_usize)?, read(1_usize)?])
}

struct HullPrototype<'a> {
    ship: &'a Value,
    decks: Vec<Vec<&'a Value>>,
    stock_decks: bool,
}

fn collect_hull_templates<'a>(
    document: &'a Value, side: i32, prototypes: &mut HashMap<u8, HullPrototype<'a>>,
) -> io::Result<()> {
    let ships = document["ships"].as_array().ok_or_else(|| invalid("native hull source has no ships"))?;
    let squads = document["squads"].as_array().ok_or_else(|| invalid("native hull source has no squads"))?;
    let all_ships = || ships.iter().chain(document["fleet_templates"].as_array().into_iter().flatten());
    let all_squads = || squads.iter().chain(document["fleet_template_squads"].as_array().into_iter().flatten());
    let mut hulls_by_id = HashMap::new();
    for ship in all_ships() {
        let id = ship["entity_id"].as_i64().ok_or_else(|| invalid("native hull has no source identity"))?;
        hulls_by_id.insert(id, ship);
    }
    let mut carrier_decks = HashMap::<i64, Vec<Vec<&Value>>>::new();
    for group in all_squads().filter(|group| group["is_carrier_squad"] == true) {
        let members = group["members"].as_array().into_iter().flatten()
            .filter_map(Value::as_i64).filter_map(|id| hulls_by_id.get(&id).copied())
            .collect::<Vec<_>>();
        let Some(parent) = members.first().and_then(|child| carrier_parent(child)) else { continue };
        if members.iter().any(|ship| carrier_parent(ship) != Some(parent) ||
            !matches!(ship["ship_type"].as_u64(), Some(8 | 19)))
        {
            return Err(invalid("Carrier prototype has mixed deck ownership or classes"));
        }
        carrier_decks.entry(parent).or_default().push(members);
    }
    let supplied_stock_decks = document["stock_hulls"] == true &&
        document["carrier_decks_configured"] == true;
    for ship in all_ships() {
        let id = ship["entity_id"].as_i64().expect("validated native hull identity");
        if ship["side"].as_i64() != Some(i64::from(side)) ||
            !ship["policy"].is_null() || ship["health"] != ship["max_health"] ||
            ship["mined_cargo"].as_i64().unwrap_or(0) != 0 || ship["is_carrier_ship"] == true ||
            carrier_parent(ship).is_some()
        {
            continue;
        }
        let Some(kind) = ship["ship_type"].as_u64().and_then(|kind| u8::try_from(kind).ok())
            .filter(|kind| !matches!(*kind, 1 | 23))
        else { continue };
        if kind == 5 && !supplied_stock_decks && !carrier_decks.get(&id).is_some_and(|decks|
            [8, 19].into_iter().all(|class| decks.iter().flatten()
                .any(|child| child["ship_type"] == class)))
        {
            continue;
        }
        prototypes.entry(kind).or_insert_with(|| HullPrototype {
            ship, decks: carrier_decks.get(&id).cloned().unwrap_or_default(),
            stock_decks: supplied_stock_decks,
        });
    }
    Ok(())
}

fn highest_scene_identity(scene: &NativePhysicalScene, document: &Value) -> i64 {
    ["ships", "fleet_templates"].into_iter()
        .flat_map(|key| document[key].as_array().into_iter().flatten())
        .flat_map(|ship| [
            ship["entity_id"].as_i64(), ship["fleet_ship_id"].as_i64(),
            ship["special_weapon"]["weapon_id"].as_i64(),
        ].into_iter().flatten())
        .chain(scene.entities.iter().map(NativeAuthoredEntity::entity_id))
        .max().unwrap_or(0)
}

/// Place intact formations from a saved faction home. The source spacing
/// remains between rows and columns even when the home is near a map edge.
struct FormationRows {
    bounds: Aabb,
    home: Vec2,
    left: f32,
    right: f32,
    bottom: f32,
    top: f32,
    current_y: f32,
    row_floor: f32,
    row_ceiling: f32,
    prefer_right: bool,
    toward_top: bool,
    rows: usize,
}

impl FormationRows {
    fn new(bounds: Aabb, home: Vec2) -> Self {
        Self {
            bounds, home, left: 0.0, right: 0.0, bottom: 0.0, top: 0.0,
            current_y: home.y, row_floor: bounds.min.y, row_ceiling: bounds.max.y,
            prefer_right: false,
            toward_top: home.y <= bounds.min.y + (bounds.max.y - bounds.min.y) * 0.5,
            rows: 0,
        }
    }

    fn place(&mut self, footprint: Aabb) -> io::Result<Vec2> {
        let available = Aabb {
            min: self.bounds.min - footprint.min,
            max: self.bounds.max - footprint.max,
        };
        let fits_x = |x| x >= available.min.x && x <= available.max.x;
        let fits_y = |y| y >= available.min.y && y <= available.max.y;
        if available.min.x > available.max.x || available.min.y > available.max.y {
            return Err(invalid("saved Unity formation exceeds native map dimensions"));
        }

        if self.rows > 0 && self.current_y + footprint.min.y >= self.row_floor &&
            self.current_y + footprint.max.y <= self.row_ceiling
        {
            let candidates = [
                self.left - 10.0 - footprint.max.x, self.right + 10.0 - footprint.min.x,
            ];
            let preferred = usize::from(self.prefer_right);
            for side in [preferred, 1 - preferred] {
                let x = candidates[side];
                if fits_x(x) {
                    self.left = self.left.min(x + footprint.min.x);
                    self.right = self.right.max(x + footprint.max.x);
                    self.bottom = self.bottom.min(self.current_y + footprint.min.y);
                    self.top = self.top.max(self.current_y + footprint.max.y);
                    self.prefer_right = side == 0;
                    return Ok(Vec2::new(x, self.current_y));
                }
            }
        }

        let x = self.home.x.clamp(available.min.x, available.max.x);
        let y = if self.rows == 0 {
            self.home.y.clamp(available.min.y, available.max.y)
        } else {
            let floor = self.top + 20.0;
            let ceiling = self.bottom - 20.0;
            let above = (floor - footprint.min.y, floor, self.bounds.max.y);
            let below = (ceiling - footprint.max.y, self.bounds.min.y, ceiling);
            let candidates = if self.toward_top { [above, below] } else { [below, above] };
            let (y, row_floor, row_ceiling) = candidates.into_iter().find(|&(y, _, _)| fits_y(y))
                .ok_or_else(|| invalid("saved Unity fleets exceed the native map deployment area"))?;
            self.row_floor = row_floor;
            self.row_ceiling = row_ceiling;
            y
        };
        self.left = x + footprint.min.x;
        self.right = x + footprint.max.x;
        if self.rows == 0 {
            self.bottom = y + footprint.min.y;
            self.top = y + footprint.max.y;
        } else {
            self.bottom = self.bottom.min(y + footprint.min.y);
            self.top = self.top.max(y + footprint.max.y);
        }
        self.current_y = y;
        self.prefer_right = false;
        self.rows += 1;
        Ok(Vec2::new(x, y))
    }
}

fn rebuild_fleet<'a>(
    saved_squads: &'a [SourceSquad], side: i32, document: &mut Value, scene: &NativePhysicalScene,
    assets: &bees_host::scene_assets::NativeSceneAssets, next_squad: i64,
    layout: &NativeLevelLayout, donors: &[Value], use_template_hulls: bool,
) -> io::Result<RebuiltFleet<'a>> {
    if configured_roster_edits(&document["layout"]) ||
        configured_roster_edits(&serde_json::to_value(layout).map_err(io::Error::other)?)
    {
        return Err(invalid("fleet reconstruction requires physical hulls in the native scene"));
    }
    let user_controlled = authored_freeplay_side(scene) == Some(side);
    let ships = document["ships"].as_array().ok_or_else(|| invalid("native template has no ships"))?;
    let squads = document["squads"].as_array().ok_or_else(|| invalid("native template has no squads"))?;
    let all_ships = || ships.iter().chain(document["fleet_templates"].as_array().into_iter().flatten());
    let all_squads = || squads.iter().chain(document["fleet_template_squads"].as_array().into_iter().flatten());
    let mut prototypes = HashMap::new();
    if use_template_hulls {
        collect_hull_templates(document, side, &mut prototypes)?;
    }
    for donor in donors {
        collect_hull_templates(donor, side, &mut prototypes)?;
    }
    let mut retired_ships = scene.freeplay_squad_pool(side, !user_controlled).into_iter()
        .flat_map(|squad| squad.members.iter().copied()).collect::<HashSet<_>>();
    let children = ships.iter().filter(|ship| carrier_parent(ship)
        .is_some_and(|parent| retired_ships.contains(&parent)))
        .filter_map(|ship| ship["entity_id"].as_i64()).collect::<HashSet<_>>();
    retired_ships.extend(children);
    let mut retired_squads = HashSet::new();
    for squad in squads {
        let members = squad["members"].as_array().ok_or_else(|| invalid("native squad has no member list"))?;
        if members.iter().filter_map(Value::as_i64).any(|id| retired_ships.contains(&id)) {
            if squad["side"].as_i64() != Some(i64::from(side)) ||
                members.iter().any(|id| id.as_i64().is_none_or(|id| !retired_ships.contains(&id)))
            {
                return Err(invalid("opposing fleet shares a squad with an unrelated authored hull"));
            }
            retired_squads.insert(squad["item_id"].as_i64()
                .ok_or_else(|| invalid("native squad has no source identity"))?);
        }
    }
    let last_placement = layout.add_static_boxes.iter().chain(&layout.add_map_borders)
        .map(|item| item.entity_id)
        .chain(layout.add_static_polygons.iter().map(|item| item.entity_id))
        .chain(layout.add_fire_tanks.iter().map(|item| item.entity_id))
        .max().unwrap_or(0);
    let mut last_ship = highest_scene_identity(scene, document).max(last_placement);
    let mut last_squad = all_squads().filter_map(|squad| squad["item_id"].as_i64())
        .max().unwrap_or(0).max(next_squad.saturating_sub(1));
    let unit_catalog = assets.ship_catalog();
    let homes = document["starting_positions"].as_array()
        .ok_or_else(|| invalid("native template has no faction homes"))?;
    let home = homes.get((side - 1) as usize)
        .ok_or_else(|| invalid("native template has no faction home"))?;
    let home = [home[0].as_f64().unwrap_or(f64::NAN) as f32, home[1].as_f64().unwrap_or(f64::NAN) as f32];
    if !home.into_iter().all(f32::is_finite) {
        return Err(invalid("native faction home is invalid"));
    }
    let mut saved_ids = all_squads().filter(|squad| squad["item_id"].as_i64()
        .is_none_or(|id| !retired_squads.contains(&id)))
        .filter_map(|squad| squad["saved_squad_id"].as_i64()).collect::<HashSet<_>>();
    let mut generated_ships = Vec::new();
    let mut generated_squads = Vec::new();
    let mut stock_decks: Vec<Vec<usize>> = Vec::new();
    let mut matches = Vec::new();
    let mut new_owners = HashSet::new();
    let mut rows = FormationRows::new(scene.bounds, Vec2::new(home[0], home[1]));
    for (index, squad) in saved_squads.iter().enumerate() {
        if squad.side != side || squad.ships.is_empty() {
            return Err(invalid("saved Unity fleets must have nonempty squads of the saved faction"));
        }
        let mut row = Vec::with_capacity(squad.ships.len());
        let mut min = Vec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for ship in &squad.ships {
            let kind = unit_catalog.ships().iter().find(|asset| asset.name == ship.ship_type)
                .map(|asset| asset.ship_type).ok_or_else(|| invalid("saved Unity opponent has an unknown ship class"))?;
            let source = prototypes.get(&kind).ok_or_else(|| invalid(format!(
                "native hull sources lack {} on the selected faction", ship.ship_type,
            )))?;
            let [x, y] = ship.offset.ok_or_else(|| invalid("reconstructed Unity hull needs its saved slot"))?
                .coordinates();
            let slot = authored_placement_offset(kind, squad.ships.len(), Vec2::new(x, y));
            if !x.is_finite() || !y.is_finite() || !slot.is_finite() {
                return Err(invalid("Unity squad slot must be finite"));
            }
            let half = unit_catalog.sprite_size(kind)
                .ok_or_else(|| invalid("opponent lacks its original hull dimensions"))? * 0.5;
            min.x = min.x.min(slot.x - half.x);
            min.y = min.y.min(slot.y - half.y);
            max.x = max.x.max(slot.x + half.x);
            max.y = max.y.max(slot.y + half.y);
            row.push((ship, source, [x, y], slot));
        }
        let center = rows.place(Aabb { min, max })?;
        let item = next_identity(&mut last_squad)?;
        let mut main = Vec::new();
        let mut decks = Vec::new();
        for (saved, source, slot, adjusted) in row {
            let id = next_identity(&mut last_ship)?;
            let placed = center + adjusted;
            let at = [placed.x, placed.y];
            generated_ships.push(clone_hull(source.ship, id, &mut last_ship, at, slot, None, user_controlled)?);
            main.push((id, saved));
            if !source.decks.is_empty() {
                let origin = position(source.ship, "position")?;
                for members in &source.decks {
                    let mut deck = Vec::new();
                    let mut placements = Vec::new();
                    for child in members {
                        let id_child = next_identity(&mut last_ship)?;
                        let slot = position(child, "formation_offset")?;
                        let at_child = if source.stock_decks {
                            let kind = child["ship_type"].as_u64().unwrap_or(0) as u8;
                            let adjusted = authored_placement_offset(kind, members.len(), Vec2::new(slot[0], slot[1]));
                            placements.push(generated_ships.len());
                            [adjusted.x, adjusted.y]
                        } else {
                            let start = position(child, "position")?;
                            [at[0] + start[0] - origin[0], at[1] + start[1] - origin[1]]
                        };
                        generated_ships.push(clone_hull(child, id_child, &mut last_ship, at_child, slot, Some(id), user_controlled)?);
                        deck.push(id_child);
                    }
                    if !placements.is_empty() {
                        stock_decks.push(placements);
                    }
                    decks.push((next_identity(&mut last_squad)?, deck));
                }
            }
        }
        let squad_json = |id, members, is_carrier: bool| {
            let mut squad = json!({
                "item_id": id, "side": side, "members": members,
                "shooting_strategy_id": 1, "is_carrier_squad": is_carrier,
                "user_controlled": user_controlled, "can_accept_input": user_controlled,
            });
            if user_controlled && !is_carrier {
                squad["hotkey_number"] = json!(index + 1);
                squad["original_squad_count"] = json!(saved_squads.len());
            }
            squad
        };
        let mut root = squad_json(item, main.iter().map(|(id, _)| *id).collect::<Vec<_>>(), false);
        if user_controlled {
            if let Some(saved_id) = squad.id.filter(|&id| id > 0 && saved_ids.insert(id)) {
                root["saved_squad_id"] = json!(saved_id);
            }
        }
        generated_squads.push(root);
        new_owners.insert(item);
        for (deck_id, members) in decks {
            generated_squads.push(squad_json(deck_id, members, true));
            new_owners.insert(deck_id);
        }
        matches.push(SquadMatch { item_id: item, saved: squad, ships: main });
        if generated_ships.len() > 4096 { return Err(invalid("saved Unity fleet exceeds 4096 hulls")); }
    }
    // Unity deploys the ordinary formations first, then each independent
    // Carrier deck in its formation. Only authored donor decks retain a
    // captured placement relative to their parent.
    for members in stock_decks {
        let mut min = Vec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for &index in &members {
            let child = &generated_ships[index];
            let kind = child["ship_type"].as_u64().unwrap_or(0) as u8;
            let [x, y] = position(child, "position")?;
            let half = unit_catalog.sprite_size(kind)
                .ok_or_else(|| invalid("Carrier child lacks source hull dimensions"))? * 0.5;
            min.x = min.x.min(x - half.x);
            min.y = min.y.min(y - half.y);
            max.x = max.x.max(x + half.x);
            max.y = max.y.max(y + half.y);
        }
        let offset = rows.place(Aabb { min, max })?;
        for index in members {
            translate_ship(&mut generated_ships[index], [f64::from(offset.x), f64::from(offset.y)])?;
        }
    }
    let next_squad = next_identity(&mut last_squad)?;
    let ships = document["ships"].as_array_mut().expect("validated native ship list");
    ships.retain(|ship| ship["entity_id"].as_i64().is_none_or(|id| !retired_ships.contains(&id)));
    ships.extend(generated_ships);
    let squads = document["squads"].as_array_mut().expect("validated native squad list");
    squads.retain(|squad| squad["item_id"].as_i64().is_none_or(|id| !retired_squads.contains(&id)));
    squads.extend(generated_squads);
    Ok(RebuiltFleet { matches, retired_squads, retired_ships, new_owners,
        next_squad, formation_rows: rows.rows })
}

#[derive(Clone, Copy)]
pub(super) struct OriginalSourceFiles<'a> {
    pub(super) configuration: Option<&'a Path>,
    pub(super) collision_matrix: Option<&'a Path>,
    pub(super) starting_settings: Option<&'a StockStartingSettings>,
}

pub(super) fn stock_hulls(configuration: &Path) -> Result<Value, Box<dyn Error>> {
    #[derive(Deserialize)]
    struct SourceConfiguration {
        #[serde(rename = "RotationMultiplier")]
        rotation_multiplier: u32,
        #[serde(rename = "CarrierSquadCount")]
        carrier_squads: Option<usize>,
        #[serde(rename = "CarrierCarryDroneMax")]
        drones: Option<usize>,
        #[serde(rename = "CarrierCarryStrikerMax")]
        strikers: Option<usize>,
    }
    #[derive(Deserialize)]
    struct StockCatalog {
        ships: Vec<Value>,
        carrier_columns: Vec<[f32; 2]>,
    }
    let source: SourceConfiguration = super::unity_library_progress::read_json(configuration, 1024 * 1024)?;
    if source.rotation_multiplier == 0 || source.rotation_multiplier > i32::MAX as u32 {
        return Err(invalid("invalid Unity configuration RotationMultiplier").into());
    }
    let rotation = source.rotation_multiplier as f32;
    let turning_radius = (360.0 / rotation) / (2.0 * std::f32::consts::PI);
    let StockCatalog { mut ships, carrier_columns } = serde_json::from_str(
        include_str!("../../../assets/unity-freeplay-hulls.json"),
    )?;
    for ship in &mut ships {
        let speed = ship["base_speed"].as_f64()
            .filter(|speed| speed.is_finite() && *speed >= 0.0)
            .ok_or_else(|| invalid("stock Unity hull has an invalid base speed"))?;
        let movement = speed as f32 * rotation;
        ship["turning_radius"] = json!(turning_radius);
        match ship["ship_type"].as_u64() {
            Some(17) => {
                ship["rotation_speed_degrees_per_second"] = json!(movement / 4.0);
                let minion = &mut ship["special"]["spawn"]["minion"];
                let speed = minion["base_speed"].as_f64()
                    .ok_or_else(|| invalid("stock Queen has no minion speed"))? as f32;
                minion["rotation_speed"] = json!(speed * rotation);
                minion["turning_radius"] = json!(turning_radius);
            }
            Some(18) => {
                ship["rotation_speed_degrees_per_second"] = json!(movement);
                let beacon = &mut ship["special"]["beacon"];
                let speed = beacon["base_speed"].as_f64()
                    .ok_or_else(|| invalid("stock Scout has no Beacon speed"))? as f32;
                beacon["rotation_speed"] = json!(speed * rotation);
            }
            _ => ship["rotation_speed_degrees_per_second"] = json!(movement),
        }
    }
    let mut deck_squads = Vec::new();
    let carrier_decks_configured = match (source.carrier_squads, source.drones, source.strikers) {
        (Some(count), Some(drones), Some(strikers)) => {
            if count > 4096 || drones > carrier_columns.len() || strikers > carrier_columns.len() ||
                count * (drones + strikers) > 4096
            {
                return Err(invalid("Unity Carrier capacity exceeds the source deck or native fleet limits").into());
            }
            let stock = |kind| ships.iter().find(|ship| ship["ship_type"] == kind).cloned()
                .ok_or_else(|| invalid("stock Carrier deck hull is missing"));
            let carrier = stock(5)?.get("entity_id").and_then(Value::as_i64)
                .ok_or_else(|| invalid("stock Carrier has no identity"))?;
            let prototypes = [(8, stock(8)?, drones), (19, stock(19)?, strikers)];
            let mut identity = 1_000_i64;
            for _ in 0..count {
                for (kind, source, capacity) in &prototypes {
                    let mut members = Vec::with_capacity(*capacity);
                    for offset in carrier_columns.iter().take(*capacity).copied() {
                        let mut child = source.clone();
                        let id = next_identity(&mut identity)?;
                        child["entity_id"] = json!(id);
                        child["is_carrier_ship"] = json!(true);
                        child["formation_offset"] = json!(offset);
                        if *kind == 8 {
                            child["drone_carrier_id"] = json!(carrier);
                        } else {
                            child["special"]["carrier_id"] = json!(carrier);
                        }
                        ships.push(child);
                        members.push(id);
                    }
                    if !members.is_empty() {
                        deck_squads.push(json!({ "is_carrier_squad": true, "members": members }));
                    }
                }
            }
            true
        }
        (None, None, None) => false,
        _ => return Err(invalid("Unity configuration has an incomplete Carrier deck capacity").into()),
    };
    Ok(json!({
        "ships": ships, "squads": deck_squads, "stock_hulls": true,
        "carrier_decks_configured": carrier_decks_configured,
    }))
}

pub(super) fn original_collision_matrix(path: &Path) -> Result<[u32; 32], Box<dyn Error>> {
    let source: Value = super::unity_library_progress::read_json(path, 16 * 1024)?;
    let matrix = bees_sim::physics::CollisionMatrix::from_unity_export(&source.to_string())
        .map_err(|error| contextual("original Unity collision matrix", error))?;
    Ok(matrix.rows())
}

fn built_in_stage(
    player_side: i32, collision_rows: [u32; 32], level_id: i64,
) -> Result<(Value, Value), Box<dyn Error>> {
    let mut run: Value = serde_json::from_str(include_str!("../../../examples/native-two-player.run.json"))?;
    let mut scene: Value = serde_json::from_str(include_str!("../../../examples/native-two-player.scene.json"))?;
    const STAGE: &str = "Native FreePlay Import";
    run["run_id"] = json!("native-freeplay-import");
    run["stage_name"] = json!(STAGE);
    run["native_stage"]["collision_matrix_rows"] = json!(collision_rows);
    run["levels"][0]["seed"] = json!(u64::from_le_bytes(level_id.to_le_bytes()));
    scene["stage_name"] = json!(STAGE);
    scene["local_player_side"] = json!(player_side);
    for ship in scene["ships"].as_array_mut().ok_or_else(|| invalid("embedded stage has no ships"))? {
        ship["user_controlled"] = json!(ship["side"] == player_side);
    }
    for squad in scene["squads"].as_array_mut().ok_or_else(|| invalid("embedded stage has no squads"))? {
        let controlled = squad["side"] == player_side;
        squad["user_controlled"] = json!(controlled);
        squad["can_accept_input"] = json!(controlled);
    }
    Ok((run, scene))
}

fn default_player_squad(
    donors: &[Value], catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    player_side: i32, capacity: i32,
) -> io::Result<SourceSquad> {
    let mut prototypes = HashMap::new();
    for donor in donors {
        collect_hull_templates(donor, player_side, &mut prototypes)?;
    }
    let preferred = if player_side == 1 { [21, 3, 14, 15, 16] } else { [13, 12, 6, 7, 11] };
    let kind = preferred.into_iter().find(|kind| prototypes.get(kind).is_some_and(|source|
        source.ship["max_tsv"].as_i64().is_some_and(|tsv| tsv > 0 && tsv <= i64::from(capacity))))
        .and_then(|kind| catalog.by_type(kind))
        .ok_or_else(|| invalid("the available stock or authored hulls contain no affordable player fighter"))?;
    Ok(SourceSquad {
        id: None, name: None, side: player_side, chosen_shooting_strategy: None, cease_fire: None,
        is_matching_speed: None, color: None, should_chase: None,
        ships: vec![SourceShip { fleet_id: None, ship_type: kind.name.clone(), offset: Some(Point::default()) }],
    })
}

#[derive(Clone, Copy)]
pub(super) enum OpponentClasses {
    Mixed,
    Swarms,
    Powerful,
    OneRandomClass,
    Fixed(u8),
}

impl OpponentClasses {
    pub(super) fn includes(self, side: i32, kind: u8) -> bool {
        // ConfigData's faction-specific SwarmShips and PowerfulShips.
        match self {
            Self::Mixed | Self::OneRandomClass => true,
            Self::Swarms if side == 1 => matches!(kind, 14 | 15 | 22),
            Self::Swarms => matches!(kind, 18 | 5 | 13),
            Self::Powerful if side == 1 => matches!(kind, 17 | 3 | 16),
            Self::Powerful => matches!(kind, 11 | 10 | 6 | 7),
            Self::Fixed(class) => class == kind,
        }
    }
}

pub(super) struct SavedOpposition(Vec<SourceSquad>);

pub(super) enum FreeplayOpposition {
    Generated { count: usize, classes: OpponentClasses, available: Vec<u8> },
    Saved(SavedOpposition),
}

const IMPORTED_FREEPLAY_FLEET: &str = "unity-freeplay-fleet.json";
const NATIVE_FREEPLAY_FLEET: &str = "native-freeplay-fleet.json";
const FREEPLAY_SQUAD_EDIT: &str = "freeplay-squad-edit.json";
const FREEPLAY_SQUAD_EDIT_BYTES: u64 = 256 * 1024;
const FREEPLAY_FACTION_RESET: &str = "freeplay-faction-reset.json";
const FREEPLAY_FACTION_RESET_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const LEGACY_FREEPLAY_SQUAD_SIZE: usize = 10;
const FREEPLAY_SQUAD_SIZE_LIMIT: usize = 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreeplaySquadEditRecord {
    schema_version: u8,
    baseline: String,
    edit: FreeplaySquadEdit,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreeplayFactionReset {
    schema_version: u8,
    baseline: String,
    side: i32,
    hulls: Vec<FreeplayResetHull>,
    score_before_reset: super::NativeFreeplayTotals,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FreeplayResetHull {
    old_id: i64,
    new_id: i64,
    kind: u8,
}

fn read_faction_reset(path: &Path) -> io::Result<Option<FreeplayFactionReset>> {
    let file = path.join(FREEPLAY_FACTION_RESET);
    let reset = match super::unity_library_progress::read_json::<FreeplayFactionReset>(
        &file, FREEPLAY_FACTION_RESET_BYTES,
    ) {
        Ok(reset) => reset,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if reset.schema_version != 1 || !matches!(reset.side, 1 | 2) ||
        reset.baseline.len() != 64 ||
        !reset.baseline.bytes().all(|byte| byte.is_ascii_hexdigit()) || reset.hulls.len() > 32768 ||
        path.join("native-quick-battle-start.json").exists() || path.join(FREEPLAY_SQUAD_EDIT).exists()
    {
        return Err(invalid("invalid native FreePlay faction reset record"));
    }
    Ok(Some(reset))
}

/// The same archive record owns the roster change and the scoreboard cutoff.
pub(super) fn latest_faction_reset_score(
    save_root: &Path,
) -> io::Result<Option<super::NativeFreeplayTotals>> {
    let root = save_root.join("battles").join(super::SAVED_FREEPLAY_ROSTER_GAME_ID);
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut latest = None;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() { continue; }
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|name| name.strip_prefix("battle-"))
            .and_then(|name| name.parse::<u64>().ok()) else { continue; };
        if latest.as_ref().is_some_and(|(prior, _)| number <= *prior) { continue; }
        let path = entry.path();
        match fs::symlink_metadata(path.join(FREEPLAY_FACTION_RESET)) {
            Ok(_) => latest = Some((number, path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
    }
    let Some((_, path)) = latest else { return Ok(None); };
    let reset = read_faction_reset(&path)?.ok_or_else(|| invalid("latest FreePlay reset is missing"))?;
    Ok(Some(reset.score_before_reset))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum FreeplaySquadEdit {
    Create { squad: SourceSquad },
    Rename { id: i64, name: String },
    NameHull { id: i64, name: String },
    Tactics { id: i64, setting: FreeplaySquadSetting },
    Formation { id: i64, slots: Vec<super::OwnedFreeplayReserveSlot> },
    AddReserve { id: i64, source_id: i64, placement: FreeplayReservePlacement },
    RemoveHull { id: i64, source_id: i64 },
    TransferHull { from: i64, to: i64, source_id: i64, placement: FreeplayReservePlacement },
    Disband { id: i64 },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum FreeplaySquadSetting {
    ShootingStrategy(Option<String>),
    CeaseFire(Option<bool>),
    MatchSpeed(Option<bool>),
    Chase(Option<bool>),
    Color(Option<SourceColor>),
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum FreeplayReservePlacement {
    ReplaceCasualty { lost_id: i64 },
    AddSlot { offset: Point },
}

fn valid_freeplay_squad_name(name: &str) -> bool {
    (1..=32).contains(&name.chars().count()) &&
        name.trim() == name && name.chars().all(|ch| !ch.is_control())
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct OwnedFreeplayFleet {
    schema_version: u8,
    squads: Vec<SourceSquad>,
    #[serde(default)]
    reserve: Vec<ExternalFleetShip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unity_history: Option<UnityFreeplayHistory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unity_vacancies: Option<UnityFreeplayVacancies>,
    /// Legacy FleetShip exports may omit counters entirely. Keep the dead
    /// hull identities even when they have no squad slot or statistics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unity_unrecorded_losses: Vec<ExternalFleetShip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_supply: Option<[i32; 2]>,
    #[serde(skip)]
    highest_saved_squad_id: i64,
    #[serde(skip)]
    lost_hulls: HashSet<i64>,
    #[serde(skip)]
    retired_squads: BTreeMap<i64, (i32, Option<String>)>,
    #[serde(skip)]
    reset_hulls: BTreeMap<i64, u8>,
    #[serde(skip)]
    hull_names: BTreeMap<i64, String>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct UnityFreeplayVacancies {
    // A reimport can enrich a roster after native battles or squad edits
    // were recorded. Their historical inputs still project in the old order.
    after_battle: u64,
    squads: Vec<UnityCasualtySquad>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct UnityCasualtySquad {
    original_index: usize,
    template: SourceSquad,
    dead_ids: Vec<i64>,
}

impl UnityFreeplayVacancies {
    fn validate(
        &self, fleet: &OwnedFreeplayFleet, living: &HashSet<i64>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<()> {
        if self.squads.is_empty() || self.squads.len() > 4096 ||
            self.squads.windows(2).any(|pair| pair[0].original_index >= pair[1].original_index)
        {
            return Err(invalid("invalid Unity FreePlay casualty inventory"));
        }
        let saved = fleet.squads.iter().filter_map(|squad| squad.id.map(|id| (id, squad)))
            .collect::<HashMap<_, _>>();
        let mut ids = HashSet::new();
        let mut dead_slots = 0;
        let mut extinct_squads = 0;
        for record in &self.squads {
            let template = &record.template;
            let id = template.id.filter(|&id| ids.insert(id))
                .ok_or_else(|| invalid("Unity FreePlay casualty squad has no unique ID"))?;
            let dead = record.dead_ids.iter().copied().collect::<HashSet<_>>();
            if dead.is_empty() || dead.len() != record.dead_ids.len() ||
                template.ships.len() > 1024 || !matches!(template.side, 1 | 2)
            {
                return Err(invalid("invalid Unity FreePlay casualty slots"));
            }
            if template.ships.iter().filter(|ship| ship.fleet_id.is_some_and(|id| dead.contains(&id)))
                .count() != dead.len()
            {
                return Err(invalid("Unity FreePlay casualty IDs do not match the saved slots"));
            }
            let mut seen_dead = HashSet::new();
            for ship in &template.ships {
                let Some(id) = ship.fleet_id.filter(|id| dead.contains(id)) else { continue; };
                let kind = catalog.ships().iter().find(|kind| kind.name == ship.ship_type);
                if living.contains(&id) || !seen_dead.insert(id) ||
                    ship.offset.is_none_or(|offset| !offset.coordinates().iter().all(|value| value.is_finite())) ||
                    kind.is_none_or(|kind| {
                        fleet.unity_history.as_ref().and_then(|history| history.fleet_ships.get(&id))
                            .is_some_and(|ship| ship.dead != 1 || ship.ship_type != kind.ship_type)
                    })
                {
                    return Err(invalid("invalid Unity FreePlay casualty hull identity"));
                }
            }
            let mut survivors = template.clone();
            survivors.ships.retain(|ship| ship.fleet_id.is_none_or(|id| !dead.contains(&id)));
            if survivors.ships.is_empty() {
                if saved.contains_key(&id) { return Err(invalid("extinct Unity squad still has living hulls")); }
                apply_squad_settings(&mut json!({}), template, None)?;
                extinct_squads += 1;
            } else if saved.get(&id).is_none_or(|squad| **squad != survivors) {
                return Err(invalid("Unity FreePlay casualties do not match their living squad"));
            }
            dead_slots += dead.len();
        }
        let living_slots = fleet.squads.iter().map(|squad| squad.ships.len()).sum::<usize>();
        if extinct_squads + fleet.squads.len() > 4096 ||
            dead_slots + living_slots + fleet.reserve.len() > 32768
        {
            return Err(invalid("Unity FreePlay casualty inventory exceeds its size limit"));
        }
        Ok(())
    }
}

#[derive(Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct UnityFreeplayHistory {
    fleet_ships: BTreeMap<i64, super::unity_fleet_progress::FleetShip>,
    squads: BTreeMap<i64, HistoricalUnitySquad>,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
struct HistoricalUnitySquad {
    commander: Option<String>,
    #[serde(flatten)]
    stats: super::unity_fleet_progress::SquadStats,
}

#[derive(Deserialize)]
struct UnitySquadWithHistory {
    #[serde(rename = "Stats")]
    stats: Option<HistoricalUnitySquad>,
    #[serde(flatten)]
    squad: SourceSquad,
}

impl UnityFreeplayHistory {
    fn has_records(&self) -> bool {
        !self.fleet_ships.is_empty() || !self.squads.is_empty()
    }

    fn lifetime_totals(&self, progress: &ImportedFreeplayProgress) -> Value {
        let ships = self.fleet_ships.iter().map(|(&id, base)| {
            let native = progress.fleet_ships.get(&id);
            let kills = native.map_or(Some(0), |entry| entry.kills)
                .map(|kills| base.kills.saturating_add(kills));
            (id, json!({
                "battles_fought": base.fought.saturating_add(native.map_or(0, |entry| entry.battles_fought)),
                "battles_won": base.won.saturating_add(native.map_or(0, |entry| entry.battles_won)),
                "minerals_mined": base.minerals.saturating_add(native.map_or(0, |entry| entry.minerals_mined)),
                "kills": kills, "lost": base.dead == 1 || native.is_some_and(|entry| entry.lost),
            }))
        }).collect::<BTreeMap<_, _>>();
        let squads = self.squads.iter().map(|(&id, base)| {
            let native = progress.squads.get(&id);
            let kills = native.map_or(Some(0), |entry| entry.kills)
                .map(|kills| base.stats.kills.saturating_add(kills));
            (id, json!({
                "battles_fought": base.stats.battles_fought.saturating_add(native.map_or(0, |entry| entry.battles_fought)),
                "battles_won": base.stats.battles_won.saturating_add(native.map_or(0, |entry| entry.battles_won)),
                "ships_lost": base.stats.ships_lost.saturating_add(native.map_or(0, |entry| entry.ships_lost)),
                "kills": kills,
            }))
        }).collect::<BTreeMap<_, _>>();
        json!({
            "fleet_ships": ships, "squads": squads,
            "native_squad_attribution_complete": progress.battles_without_squad_attribution == 0,
        })
    }

    fn read_fleet(
        &mut self, file: &Path, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<HashMap<i64, ExternalFleetShip>, Box<dyn Error>> {
        let original: Vec<Value> =
            super::unity_library_progress::read_json(file, 16 * 1024 * 1024)?;
        let mut identities = Vec::with_capacity(original.len());
        for row in original {
            let identity = serde_json::from_value::<ExternalFleetShip>(row.clone())?;
            // Earlier migration inputs sometimes carry only the identity
            // fields. A row with history must supply valid original counters.
            if ["b", "w", "f", "dd", "r", "k", "m"].iter().any(|key| row.get(*key).is_some()) {
                let stats = serde_json::from_value::<super::unity_fleet_progress::FleetShip>(row)?;
                if self.fleet_ships.insert(identity.id, stats).is_some() {
                    return Err(invalid("duplicate Unity FreePlay ship history").into());
                }
            }
            identities.push(identity);
        }
        Ok(validate_original_fleet(identities, catalog)?)
    }

    fn validate(&self, catalog: &bees_sim::ship_assets::ShipAssetCatalog) -> io::Result<()> {
        if self.fleet_ships.len() > 32768 || self.squads.len() > 4096 ||
            self.fleet_ships.iter().any(|(&id, ship)|
                id != ship.id || ship.dead > 1 || ship.won > ship.fought ||
                    catalog.by_type(ship.ship_type).is_none()) ||
            self.squads.values().any(|squad| squad.stats.battles_won > squad.stats.battles_fought)
        {
            return Err(invalid("invalid imported Unity FreePlay history"));
        }
        Ok(())
    }
}

#[derive(Default, Serialize)]
pub(super) struct ImportedFreeplayProgress {
    settled_battles: usize,
    battles_without_squad_attribution: usize,
    replaced_hulls: usize,
    saved_reserve_squads: usize,
    squad_edits: usize,
    imported_vacancies: usize,
    faction_resets: usize,
    reissued_hulls: usize,
    fleet_ships: BTreeMap<i64, OwnedFreeplayShipStats>,
    squads: BTreeMap<i64, OwnedFreeplaySquadStats>,
}

#[derive(Serialize)]
struct OwnedFreeplayShipStats {
    side: i32,
    ship_type: u8,
    battles_fought: u64,
    battles_won: u64,
    minerals_mined: u64,
    observed_turret_shots: Option<u64>,
    enemy_damage_done_tsv: u64,
    damage_received_tsv: u64,
    kills: Option<u64>,
    lost: bool,
}

#[derive(Serialize)]
struct OwnedFreeplaySquadStats {
    side: i32,
    battles_fought: u64,
    battles_won: u64,
    ships_lost: u64,
    combat_complete: bool,
    enemy_damage_done_tsv: u64,
    damage_received_tsv: u64,
    kills: Option<u64>,
}

impl ImportedFreeplayProgress {
    fn record_battle(&mut self, outcome: SettledOwnedFreeplay)
        -> io::Result<HashSet<i64>>
    {
        let mut dead = HashSet::new();
        let mut fought_squads = HashSet::new();
        for ship in outcome.ships {
            let kind = ship.ship_type.ok_or_else(|| invalid("FreePlay result is missing a ship class"))?;
            let stats = self.fleet_ships.entry(ship.fleet_ship_id).or_insert(OwnedFreeplayShipStats {
                side: ship.side, ship_type: kind, battles_fought: 0, battles_won: 0,
                minerals_mined: 0, observed_turret_shots: Some(0), enemy_damage_done_tsv: 0, damage_received_tsv: 0,
                kills: Some(0), lost: false,
            });
            if (stats.side, stats.ship_type) != (ship.side, kind) {
                return Err(invalid("an imported FreePlay hull changed class or faction across battles"));
            }
            if stats.lost { continue; }
            stats.battles_fought = stats.battles_fought.saturating_add(1);
            stats.battles_won = stats.battles_won.saturating_add(u64::from(outcome.winner == Some(ship.side)));
            let minerals = u64::try_from(ship.minerals_mined_this_level)
                .map_err(|_| invalid("invalid FreePlay mineral result"))?;
            stats.minerals_mined = stats.minerals_mined.saturating_add(minerals);
            if let Some(combat) = ship.combat {
                stats.observed_turret_shots = stats.observed_turret_shots
                    .map(|shots| shots.saturating_add(combat.observed_turret_shots));
                stats.enemy_damage_done_tsv = stats.enemy_damage_done_tsv.saturating_add(combat.enemy_tsv_damage_done);
                stats.damage_received_tsv = stats.damage_received_tsv.saturating_add(combat.tsv_damage_received);
                stats.kills = stats.kills.zip(combat.source_kills).map(|(a, b)| a.saturating_add(b));
            } else {
                stats.observed_turret_shots = None;
                stats.kills = None;
            }
            if let Some(&saved_squad_id) = outcome.saved_squads.get(&ship.fleet_ship_id) {
                let squad = self.squads.entry(saved_squad_id).or_insert(OwnedFreeplaySquadStats {
                    side: ship.side, battles_fought: 0, battles_won: 0, ships_lost: 0, combat_complete: true,
                    enemy_damage_done_tsv: 0, damage_received_tsv: 0, kills: Some(0),
                });
                if squad.side != ship.side {
                    return Err(invalid("an imported FreePlay squad changed faction across battles"));
                }
                if fought_squads.insert(saved_squad_id) {
                    squad.battles_fought = squad.battles_fought.saturating_add(1);
                    squad.battles_won = squad.battles_won.saturating_add(
                        u64::from(outcome.winner == Some(ship.side)));
                }
                squad.ships_lost = squad.ships_lost.saturating_add(u64::from(ship.is_dead == Some(true)));
                if let Some(combat) = ship.combat {
                    squad.enemy_damage_done_tsv = squad.enemy_damage_done_tsv
                        .saturating_add(combat.enemy_tsv_damage_done);
                    squad.damage_received_tsv = squad.damage_received_tsv
                        .saturating_add(combat.tsv_damage_received);
                    squad.kills = squad.kills.zip(combat.source_kills).map(|(a, b)| a.saturating_add(b));
                } else {
                    squad.combat_complete = false;
                    squad.kills = None;
                }
            }
            if ship.is_dead == Some(true) {
                dead.insert(ship.fleet_ship_id);
                stats.lost = true;
            }
        }
        self.settled_battles += 1;
        self.battles_without_squad_attribution += usize::from(!outcome.tracks_saved_squads);
        Ok(dead)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum OwnedFreeplayBattleKey {
    LegacySeed(u64),
    Nonce(u64),
}

struct SettledOwnedFreeplay {
    key: OwnedFreeplayBattleKey,
    winner: Option<i32>,
    ships: Vec<super::CampaignFleetShipOutcome>,
    saved_squads: HashMap<i64, i64>,
    tracks_saved_squads: bool,
    side: i32,
    created_squads: Vec<super::OwnedFreeplaySquadDraft>,
}

impl OwnedFreeplayFleet {
    pub(super) fn import(files: FleetFiles<'_>, save_root: &Path) -> Result<(), Box<dyn Error>> {
        use bees_host::checkpoint_file::{persist_atomic_json, persist_new_json};
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| contextual("original FreePlay ship catalog", error))?;
        let mut history = UnityFreeplayHistory::default();
        let fleet = history.read_fleet(files.fleet, &catalog)?;
        let squad_file = files.squads.ok_or_else(|| invalid(
            "Unity FreePlay fleet import requires --squads",
        ))?;
        let original: Vec<UnitySquadWithHistory> =
            super::unity_library_progress::read_json(squad_file, 16 * 1024 * 1024)?;
        let mut imported = Self {
            schema_version: 1, squads: Vec::new(), reserve: Vec::new(),
            unity_history: None, unity_vacancies: None, unity_unrecorded_losses: Vec::new(),
            native_supply: None, highest_saved_squad_id: 0,
            lost_hulls: HashSet::new(), retired_squads: BTreeMap::new(),
            reset_hulls: BTreeMap::new(), hull_names: BTreeMap::new(),
        };
        let mut ids = HashSet::new();
        let mut casualties = Vec::new();
        for (original_index, UnitySquadWithHistory { squad, stats }) in original.into_iter().enumerate() {
            let id = squad.id.ok_or_else(|| invalid("Unity FreePlay squad has no Id"))?;
            if !matches!(squad.side, 1 | 2) || !ids.insert(id) {
                return Err(invalid("Unity FreePlay squads need unique IDs and a valid faction").into());
            }
            if let Some(stats) = stats {
                history.squads.insert(id, stats);
            }
            let dead_ids = squad.ships.iter().filter_map(|ship| ship.fleet_id)
                .filter(|id| fleet.get(id).is_some_and(|hull| hull.dead == 1))
                .collect::<Vec<_>>();
            let living = if dead_ids.is_empty() {
                living_external_squad(squad, &fleet, &catalog, &mut HashSet::new())?
            } else {
                let living = living_external_squad(squad.clone(), &fleet, &catalog, &mut HashSet::new())?;
                casualties.push(UnityCasualtySquad { original_index, template: squad, dead_ids });
                living
            };
            if !living.ships.is_empty() { imported.squads.push(living); }
        }
        if !casualties.is_empty() {
            imported.unity_vacancies = Some(UnityFreeplayVacancies { after_battle: 0, squads: casualties });
        }
        imported.unity_unrecorded_losses = fleet.values().filter(|ship|
            ship.dead == 1 && !history.fleet_ships.contains_key(&ship.id))
            .copied().collect();
        imported.unity_unrecorded_losses.sort_unstable_by_key(|ship| ship.id);
        imported.unity_history = history.has_records().then_some(history);
        let assigned = imported.squads.iter().flat_map(|squad| &squad.ships)
            .filter_map(|ship| ship.fleet_id).collect::<HashSet<_>>();
        imported.reserve = fleet.into_values()
            .filter(|ship| ship.dead == 0 && !assigned.contains(&ship.id)).collect();
        imported.reserve.sort_by_key(|ship| ship.id);
        let archive = save_root.join("battles").join(super::SAVED_FREEPLAY_ROSTER_GAME_ID);
        let _archives = super::battle_catalog::CampaignWriterLease::acquire(&archive)?;
        let _writer = super::battle_catalog::CampaignWriterLease::acquire(save_root)?;
        if Self::load_file(&save_root.join(NATIVE_FREEPLAY_FLEET), &catalog)?.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                "this library already owns a native FreePlay fleet").into());
        }
        let path = save_root.join(IMPORTED_FREEPLAY_FLEET);
        if let Some(mut existing) = Self::load_file(&path, &catalog)? {
            let history_conflict = existing.unity_history.as_ref().zip(imported.unity_history.as_ref())
                .is_some_and(|(old, new)| old != new);
            let vacancies_conflict = existing.unity_vacancies.as_ref().zip(imported.unity_vacancies.as_ref())
                .is_some_and(|(old, new)| old.squads != new.squads);
            if history_conflict || vacancies_conflict || existing.baseline()? != imported.baseline()? {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                    "this library already has a different imported FreePlay fleet").into());
            }
            let mut upgraded = false;
            // A later export may include counters for these same ships.
            // A typed identity remains valid with or without those records.
            let mut old_losses = existing.unity_unrecorded_losses.iter()
                .map(|ship| (ship.id, ship.kind)).collect::<BTreeMap<_, _>>();
            for &ship in &imported.unity_unrecorded_losses {
                match old_losses.insert(ship.id, ship.kind) {
                    Some(kind) if kind != ship.kind =>
                        return Err(invalid("imported FreePlay casualty changed ship class").into()),
                    Some(_) => {},
                    None => {
                        existing.unity_unrecorded_losses.push(ship);
                        upgraded = true;
                    }
                }
            }
            existing.unity_unrecorded_losses.sort_unstable_by_key(|ship| ship.id);
            if existing.unity_history.is_none() && imported.unity_history.is_some() {
                existing.unity_history = imported.unity_history.take();
                upgraded = true;
            }
            if existing.unity_vacancies.is_none() {
                if let Some(mut vacancies) = imported.unity_vacancies.take() {
                    vacancies.after_battle = super::latest_library_battle_number(&archive)?;
                    existing.unity_vacancies = Some(vacancies);
                    upgraded = true;
                }
            }
            imported = existing;
            if upgraded {
                imported.validate_portable(&catalog)?;
                persist_atomic_json(&path, &imported)
                    .map_err(|error| contextual("Unity FreePlay roster upgrade", error))?;
            }
        } else {
            imported.validate_portable(&catalog)?;
            persist_new_json(&path, &imported)
                .map_err(|error| contextual("saved Unity FreePlay fleet", error))?;
        }
        println!("{}", json!({
            "kind": "native_unity_freeplay_fleet_imported", "file": path,
            "squads": imported.squads.len(),
            "living_squad_members": imported.squads.iter().map(|squad| squad.ships.len()).sum::<usize>(),
            "living_reserve_hulls": imported.reserve.len(),
            "historical_ships": imported.unity_history.as_ref().map_or(0, |data| data.fleet_ships.len()),
            "historical_squads": imported.unity_history.as_ref().map_or(0, |data| data.squads.len()),
            "imported_casualty_slots": imported.unity_vacancies.as_ref().map_or(0, |data|
                data.squads.iter().map(|squad| squad.dead_ids.len()).sum::<usize>()),
        }));
        Ok(())
    }

    fn load_file(path: &Path, catalog: &bees_sim::ship_assets::ShipAssetCatalog)
        -> io::Result<Option<Self>>
    {
        let stored: Self = match super::unity_library_progress::read_json(path, 16 * 1024 * 1024) {
            Ok(stored) => stored,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        stored.validate(catalog)?;
        let native = path.file_name().is_some_and(|file| file == NATIVE_FREEPLAY_FLEET);
        if native != stored.is_native() {
            return Err(invalid("FreePlay fleet has an invalid ownership source"));
        }
        Ok(Some(stored))
    }

    pub(super) fn load_owned(
        save_root: &Path, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<Option<Self>> {
        if let Some(fleet) = Self::load_file(&save_root.join(IMPORTED_FREEPLAY_FLEET), catalog)? {
            return Ok(Some(fleet));
        }
        Self::load_file(&save_root.join(NATIVE_FREEPLAY_FLEET), catalog)
    }

    pub(super) fn open_or_seed(
        save_root: &Path, settings: Option<&StockStartingSettings>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        if let Some(fleet) = Self::load_owned(save_root, catalog)? {
            return Ok(Some(fleet));
        }
        let Some(settings) = settings else { return Ok(None); };
        let _writer = super::battle_catalog::CampaignWriterLease::acquire(save_root)?;
        if let Some(fleet) = Self::load_owned(save_root, catalog)? {
            return Ok(Some(fleet));
        }
        let fleet = settings.seed_owned_fleet(catalog)?;
        fleet.validate(catalog)?;
        bees_host::checkpoint_file::persist_new_json(&save_root.join(NATIVE_FREEPLAY_FLEET), &fleet)
            .map_err(|error| contextual("native FreePlay fleet bootstrap", error))?;
        println!("{}", json!({
            "kind": "native_freeplay_fleet_initialized", "owned_hulls": fleet.reserve.len(),
            "supply_capacity": fleet.native_supply,
        }));
        Ok(Some(fleet))
    }

    pub(super) fn is_native(&self) -> bool {
        self.native_supply.is_some()
    }

    pub(super) fn owned_supply(&self, side: usize) -> Option<i32> {
        self.native_supply.map(|caps| caps[side])
    }

    fn validate_portable(&self, catalog: &bees_sim::ship_assets::ShipAssetCatalog) -> io::Result<()> {
        self.validate(catalog)?;
        if serde_json::to_vec(self).map_err(io::Error::other)?.len() > 16 * 1024 * 1024 {
            return Err(invalid("native FreePlay fleet exceeds its portable file size"));
        }
        Ok(())
    }

    fn validate(&self, catalog: &bees_sim::ship_assets::ShipAssetCatalog) -> io::Result<()> {
        if self.schema_version != 1 || self.squads.len() > 4096 ||
            (self.squads.is_empty() && self.reserve.is_empty() && self.unity_vacancies.is_none()) ||
            self.squads.iter().map(|squad| squad.ships.len()).sum::<usize>() + self.reserve.len() > 32768
        {
            return Err(invalid("invalid native FreePlay fleet schema or size"));
        }
        if self.native_supply.is_some_and(|caps| self.unity_history.is_some() || self.unity_vacancies.is_some() ||
            !self.unity_unrecorded_losses.is_empty() || caps.into_iter().any(|cap| cap <= 0))
        {
            return Err(invalid("native FreePlay fleet has invalid starting supply"));
        }
        if let Some(history) = &self.unity_history {
            history.validate(catalog)?;
        }
        let matches_history = |id, kind| self.unity_history.as_ref()
            .and_then(|history| history.fleet_ships.get(&id))
            .is_none_or(|ship| ship.ship_type == kind && ship.dead == 0);
        let mut ids = HashSet::new();
        let mut assigned = HashSet::new();
        for squad in &self.squads {
            if !matches!(squad.side, 1 | 2) || squad.id.is_none_or(|id| !ids.insert(id)) ||
                !(1..=1024).contains(&squad.ships.len())
            {
                return Err(invalid("invalid imported FreePlay squad"));
            }
            apply_squad_settings(&mut json!({}), squad, None)?;
            let mut members = HashSet::new();
            for ship in &squad.ships {
                let kind = catalog.ships().iter().find(|kind| kind.name == ship.ship_type);
                if ship.fleet_id.zip(kind).is_none_or(|(id, kind)|
                    !members.insert(id) || !matches_history(id, kind.ship_type)) ||
                    ship.offset.is_none_or(|offset| !offset.coordinates().iter().all(|x| x.is_finite()))
                {
                    return Err(invalid("invalid imported FreePlay fleet slot"));
                }
            }
            assigned.extend(members);
        }
        if self.reserve.iter().any(|ship|
            ship.dead != 0 || !assigned.insert(ship.id) || catalog.by_type(ship.kind).is_none() ||
                !matches_history(ship.id, ship.kind)
        ) {
            return Err(invalid("invalid imported FreePlay reserve hull"));
        }
        if let Some(vacancies) = &self.unity_vacancies {
            vacancies.validate(self, &assigned, catalog)?;
        }
        if self.unity_unrecorded_losses.len() > 32768 ||
            self.unity_unrecorded_losses.windows(2).any(|pair| pair[0].id >= pair[1].id) ||
            self.unity_unrecorded_losses.iter().any(|ship|
                ship.id <= 0 || ship.id == i64::MAX || ship.dead != 1 || assigned.contains(&ship.id) ||
                catalog.by_type(ship.kind).is_none() ||
                self.unity_history.as_ref().and_then(|history| history.fleet_ships.get(&ship.id))
                    .is_some_and(|record| record.dead != 1 || record.ship_type != ship.kind))
        {
            return Err(invalid("invalid original FreePlay casualty identities"));
        }
        Ok(())
    }

    fn baseline(&self) -> Result<String, serde_json::Error> {
        // Keep the field order and contents of the original roster-only
        // serialization, including for battles recorded before history import.
        #[derive(Serialize)]
        struct Roster<'a> {
            schema_version: u8,
            squads: &'a [SourceSquad],
            reserve: &'a [ExternalFleetShip],
        }
        let roster = Roster {
            schema_version: self.schema_version, squads: &self.squads, reserve: &self.reserve,
        };
        let mut digest = Sha256::new();
        if self.is_native() {
            digest.update(b"native-freeplay-fleet-v1\0");
        }
        digest.update(serde_json::to_vec(&roster)?);
        Ok(format!("{:x}", digest.finalize()))
    }

    pub(super) fn with_battle_progress(
        self, save_root: &Path, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<(Self, String, ImportedFreeplayProgress), Box<dyn Error>> {
        self.load_progress(save_root, catalog)
    }

    fn load_progress(
        mut self, save_root: &Path, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<(Self, String, ImportedFreeplayProgress), Box<dyn Error>> {
        let baseline = self.baseline()?;
        let progress = self.project_battles(save_root, &baseline, catalog)?;
        if progress.settled_battles != 0 || progress.squad_edits != 0 ||
            progress.imported_vacancies != 0 || progress.faction_resets != 0
        {
            println!("{}", json!({
                "kind": "native_owned_freeplay_progress_loaded",
                "settled_battles": progress.settled_battles,
                "fleet_losses": progress.fleet_ships.values().filter(|ship| ship.lost).count(),
                "replaced_hulls": progress.replaced_hulls,
                "saved_reserve_squads": progress.saved_reserve_squads,
                "squad_edits": progress.squad_edits,
                "imported_vacancies": progress.imported_vacancies,
                "faction_resets": progress.faction_resets,
                "reissued_hulls": progress.reissued_hulls,
                "remaining_reserve": self.reserve.len(),
            }));
        }
        Ok((self, baseline, progress))
    }

    pub(super) fn print_status(save_root: &Path) -> Result<(), Box<dyn Error>> {
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| contextual("original FreePlay ship catalog", error))?;
        let mut fleet = Self::load_owned(save_root, &catalog)?
            .ok_or_else(|| invalid("this library has no owned FreePlay fleet"))?;
        let baseline = fleet.baseline()?;
        let progress = fleet.project_battles(save_root, &baseline, &catalog)?;
        let lifetime = fleet.unity_history.as_ref().map(|history| history.lifetime_totals(&progress));
        let vacancies = fleet.squads.iter().filter_map(|squad| {
            let count = squad.ships.iter().filter(|ship| is_freeplay_casualty(ship, &fleet.lost_hulls)).count();
            squad.id.filter(|_| count != 0).map(|id| (id, count))
        }).collect::<BTreeMap<_, _>>();
        for squad in &mut fleet.squads {
            squad.ships.retain(|ship| !is_freeplay_casualty(ship, &fleet.lost_hulls));
        }
        fleet.squads.retain(|squad| !squad.ships.is_empty());
        println!("{}", serde_json::to_string_pretty(&json!({
            "kind": "native_freeplay_fleet_status",
            "fleet_source": if fleet.is_native() { "native" } else { "unity" },
            "native_supply_capacity": fleet.native_supply,
            "native_progress": progress,
            "unity_history": fleet.unity_history,
            "lifetime_totals": lifetime,
            "fleet_ship_names": fleet.hull_names,
            "living_squads": fleet.squads,
            "squad_vacancies": vacancies,
            "living_reserves": fleet.reserve.iter().map(|ship| json!({
                "fleet_ship_id": ship.id, "ship_type": ship.kind,
            })).collect::<Vec<_>>(),
        }))?);
        Ok(())
    }

    fn project_battles(
        &mut self, save_root: &Path, baseline: &str, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<ImportedFreeplayProgress, Box<dyn Error>> {
        let root = save_root.join("battles").join(super::SAVED_FREEPLAY_ROSTER_GAME_ID);
        let mut battles = Vec::new();
        match fs::read_dir(&root) {
            Ok(entries) => for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() { continue; }
                if let Some(number) = entry.file_name().to_str().and_then(|name|
                    name.strip_prefix("battle-")).and_then(|number| number.parse::<u64>().ok())
                {
                    battles.push((number, entry.path()));
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        battles.sort_unstable_by_key(|(number, _)| *number);
        self.highest_saved_squad_id = self.squads.iter().filter_map(|squad| squad.id)
            .chain(self.unity_history.iter().flat_map(|history| history.squads.keys().copied()))
            .max().unwrap_or(0).max(0);
        let mut seen = HashSet::new();
        let mut progress = ImportedFreeplayProgress::default();
        let mut vacancies = self.unity_vacancies.take();
        let mut reset_factions = [false; 2];
        for (number, path) in battles {
            if vacancies.as_ref().is_some_and(|data| number > data.after_battle) {
                progress.imported_vacancies += self.restore_unity_vacancies(
                    &vacancies.take().expect("historical FreePlay casualties are pending"),
                    reset_factions,
                );
            }
            if let Some(reset) = read_faction_reset(&path)? {
                if reset.baseline != baseline {
                    return Err(invalid("FreePlay faction reset belongs to a different fleet").into());
                }
                let reissued = self.apply_faction_reset(&reset, &progress, catalog)?;
                progress.reissued_hulls += reissued;
                progress.faction_resets += 1;
                reset_factions[(reset.side - 1) as usize] = true;
                continue;
            }
            let edit = super::unity_library_progress::read_json::<FreeplaySquadEditRecord>(
                &path.join(FREEPLAY_SQUAD_EDIT), FREEPLAY_SQUAD_EDIT_BYTES,
            );
            match edit {
                Ok(record) => {
                    if record.schema_version != 1 || record.baseline != baseline ||
                        path.join("native-quick-battle-start.json").exists()
                    {
                        return Err(invalid("FreePlay squad edit has an invalid archive identity").into());
                    }
                    progress.replaced_hulls += self.apply_squad_edit(&record.edit, catalog)?;
                    progress.squad_edits += 1;
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(contextual("archived FreePlay squad edit", error).into()),
            }
            let Some(outcome) = owned_freeplay_result(&path, baseline)? else { continue; };
            if seen.insert(outcome.key) {
                if !outcome.created_squads.is_empty() {
                    self.install_reserve_squads(outcome.side, &outcome.created_squads, catalog)?;
                    progress.saved_reserve_squads += outcome.created_squads.len();
                }
                if let Some(highest) = outcome.saved_squads.values().max() {
                    self.highest_saved_squad_id = self.highest_saved_squad_id.max(*highest);
                }
                let dead = progress.record_battle(outcome)?;
                if !dead.is_empty() {
                    progress.replaced_hulls += self.apply_losses(&dead, catalog);
                }
            }
        }
        if let Some(data) = vacancies {
            progress.imported_vacancies += self.restore_unity_vacancies(&data, reset_factions);
        }
        Ok(progress)
    }

    fn restore_unity_vacancies(
        &mut self, data: &UnityFreeplayVacancies, reset_factions: [bool; 2],
    ) -> usize {
        let mut restored = 0;
        for saved in &data.squads {
            // Reimport may find previously unknown casualty slots after an
            // archived faction reset. Their identities remain in history,
            // and their old formations must stay out of the live fleet.
            if reset_factions[(saved.template.side - 1) as usize] { continue; }
            let mut template = saved.template.clone();
            let id = template.id.expect("imported casualties have a saved squad ID");
            let all_vacant = template.ships.len() == saved.dead_ids.len();
            let destination = self.squads.iter().position(|squad| squad.id == Some(id));
            if all_vacant {
                // A pre-upgrade save can already have assigned this old ID.
                if destination.is_some() || self.retired_squads.contains_key(&id) { continue; }
                self.highest_saved_squad_id = self.highest_saved_squad_id.max(id);
                self.squads.insert(saved.original_index.min(self.squads.len()), template);
            } else if let Some(index) = destination {
                let squad = &mut self.squads[index];
                let dead = saved.dead_ids.iter().copied().collect::<HashSet<_>>();
                for (slot, ship) in template.ships.drain(..).enumerate() {
                    if ship.fleet_id.is_some_and(|id| dead.contains(&id)) {
                        squad.ships.insert(slot.min(squad.ships.len()), ship);
                    }
                }
            } else {
                continue;
            }
            self.lost_hulls.extend(saved.dead_ids.iter().copied());
            restored += saved.dead_ids.len();
        }
        restored
    }

    fn install_reserve_squads(
        &mut self, side: i32, drafts: &[super::OwnedFreeplaySquadDraft],
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<()> {
        if !self.is_native() {
            return Err(invalid("reserve squad creation belongs to a native FreePlay fleet"));
        }
        let mut squad_ids = self.squads.iter().filter_map(|squad| squad.id).collect::<HashSet<_>>();
        let mut reserve = self.reserve.iter().map(|ship| (ship.id, ship.kind)).collect::<HashMap<_, _>>();
        for draft in drafts {
            if self.retired_squads.contains_key(&draft.id) || !squad_ids.insert(draft.id) {
                return Err(invalid("FreePlay reserve squad reused a saved identity"));
            }
            let mut ships = Vec::with_capacity(draft.slots.len());
            for slot in &draft.slots {
                let kind = reserve.remove(&slot.source_id)
                    .filter(|&kind| super::unity_fleet_progress::unity_faction(kind) == side)
                    .and_then(|kind| catalog.by_type(kind))
                    .ok_or_else(|| invalid("saved FreePlay squad no longer owns its reserve hull"))?;
                ships.push(SourceShip {
                    fleet_id: Some(slot.source_id), ship_type: kind.name.clone(),
                    offset: Some(Point { x: slot.offset[0], y: slot.offset[1] }),
                });
            }
            self.highest_saved_squad_id = self.highest_saved_squad_id.max(draft.id);
            self.squads.push(SourceSquad {
                id: Some(draft.id), name: Some(draft.name.clone()), side, ships,
                chosen_shooting_strategy: None, cease_fire: None, is_matching_speed: None,
                color: None, should_chase: None,
            });
        }
        self.reserve.retain(|ship| reserve.contains_key(&ship.id));
        Ok(())
    }

    pub(super) fn manage_squads(
        save_root: &Path, settings: Option<&StockStartingSettings>, sources: &super::OriginalGameSources,
        queen: Option<&Value>, originals: OriginalSourceFiles<'_>, unlocked: [bool; 2],
        score_before_reset: impl Fn() -> Result<super::NativeFreeplayTotals, Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        use bees_host::presentation::{select_library_list, BattleMenuRow};

        let factions = ["Bee FreePlay Fleet", "Human FreePlay Fleet"];
        let milestones = ["  [Finish Uranus III to unlock]", "  [Finish Pluto IV to unlock]"];
        let faction_rows = std::array::from_fn::<_, 2, _>(|side| BattleMenuRow {
            title: factions[side],
            status: if unlocked[side] { "" } else { milestones[side] },
            unlocked: unlocked[side],
        });
        let mut selected = usize::from(!unlocked[0]);
        let Some(side) = select_library_list("Manage FreePlay Fleet", &faction_rows, &mut selected, false)?
            else { return Ok(()); };
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| contextual("original FreePlay ship catalog", error))?;
        let fleet = Self::open_or_seed(save_root, settings, &catalog)?
            .ok_or_else(|| invalid("this library has no owned FreePlay fleet"))?;
        let (mut fleet, baseline, progress) = fleet.load_progress(save_root, &catalog)?;
        let faction = factions[side];
        let squad_limit = settings.map_or(LEGACY_FREEPLAY_SQUAD_SIZE, StockStartingSettings::squad_limit);
        let mut selected = 0;
        loop {
            let practice_squads = fleet.practice_candidates(side, sources, queen, &catalog);
            let mut reserves = fleet.reserve.iter()
                .filter(|ship| super::unity_fleet_progress::unity_faction(ship.kind) == side as i32 + 1)
                .filter_map(|ship| {
                    let hull = stock_deployable_hull(side, ship.kind, sources, queen)?;
                    let kind = catalog.by_type(ship.kind)?;
                    let cost = original_hull_supply(hull)?;
                    Some(bees_host::presentation::FreeplaySquadRow {
                        item_id: ship.id,
                        label: format!("{}  |  {cost} TSV", fleet.hull_title(ship.id, &kind.name)),
                        supply: 1, deployed: false, required: false,
                    })
                }).collect::<Vec<_>>();
            let available = format!("  [{} deployable reserve hulls]", reserves.len());
            let can_create = !reserves.is_empty() && fleet.squads.len() < 4096;
            let squads = fleet.squads.iter().filter(|squad| squad.side == side as i32 + 1)
                .map(|squad| {
                    let id = squad.id.expect("owned FreePlay squad has an identity");
                    let name = squad.name.as_deref().filter(|name| !name.trim().is_empty())
                        .map_or_else(|| format!("Squad #{id}"), str::to_owned);
                    let vacancies = squad.ships.iter()
                        .filter(|ship| is_freeplay_casualty(ship, &fleet.lost_hulls)).count();
                    let living = squad.ships.len() - vacancies;
                    (id, name, format!("  [{living} hulls, {vacancies} vacant]"))
                }).collect::<Vec<_>>();
            let mut rows = vec![
                BattleMenuRow { title: "Create saved squad", status: &available, unlocked: can_create },
                BattleMenuRow { title: "Fleet and squad records", status: "", unlocked: true },
                BattleMenuRow { title: "Reset this faction", status: "", unlocked: true },
                BattleMenuRow {
                    title: "Practice with saved squads",
                    status: "",
                    unlocked: !practice_squads.is_empty(),
                },
            ];
            rows.extend(squads.iter().map(|(_, name, status)| BattleMenuRow {
                title: name, status, unlocked: true,
            }));
            let Some(choice) = select_library_list(faction, &rows, &mut selected, false)?
                else { return Ok(()); };
            let edit = if choice == 0 {
                let Some(ids) = bees_host::presentation::choose_freeplay_reserve(
                    faction, &mut reserves, squad_limit,
                )? else { continue; };
                let mut last_id = fleet.highest_saved_squad_id;
                let id = next_identity(&mut last_id)?;
                let proposed = format!("Squad #{id}");
                let Some(name) = bees_host::presentation::enter_saved_squad_name(&proposed)?
                    else { continue; };
                let mut ships = Vec::with_capacity(ids.len());
                for id in ids {
                    let ship = fleet.reserve.iter().find(|ship| ship.id == id)
                        .ok_or_else(|| invalid("selected FreePlay hull is no longer in reserve"))?;
                    ships.push(ship);
                }
                let mut squad = reserve_squad_formation(side, id, name, &ships, &catalog)?;
                let Some(slots) = choose_freeplay_formation(
                    squad.name.as_deref().expect("new FreePlay squad has a name"),
                    &squad, &fleet.lost_hulls, &catalog,
                )? else { continue; };
                apply_freeplay_formation(&mut squad, &slots)?;
                FreeplaySquadEdit::Create { squad }
            } else if choice == 1 {
                let Some(edit) = fleet.choose_career_record(side as i32 + 1, &progress, &catalog)?
                    else { continue; };
                edit
            } else if choice == 2 {
                let confirmation = [
                    BattleMenuRow { title: "Keep this fleet", status: "", unlocked: true },
                    BattleMenuRow {
                        title: "Reset fleet and FreePlay scores",
                        status: "  [Both scores start over. This faction's hulls return to reserve.]",
                        unlocked: true,
                    },
                ];
                if select_library_list(faction, &confirmation, &mut 0, false)? != Some(1) {
                    continue;
                }
                let _writer = super::battle_catalog::CampaignWriterLease::acquire(save_root)?;
                return fleet.commit_faction_reset(
                    save_root, &baseline, side as i32 + 1, &progress, &catalog, score_before_reset()?,
                );
            } else if choice == 3 {
                let copies = practice_squads.into_iter().map(|(squad, cost)| (squad.clone(), cost)).collect();
                if let Some(variant) = prepare_squad_practice(side, copies, sources, originals, &catalog)?
                {
                    super::run_squad_practice(save_root, variant)?;
                }
                continue;
            } else {
                let (id, name, _) = &squads[choice - 4];
                let squad = fleet.squads.iter().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad to edit no longer exists"))?;
                let mut vacancies = HashMap::new();
                for ship in &squad.ships {
                    if let Some(id) = ship.fleet_id.filter(|id| fleet.lost_hulls.contains(id)) {
                        vacancies.entry(ship.ship_type.as_str()).or_insert(id);
                    }
                }
                let can_add_slot = squad.ships.len() < squad_limit;
                let reserve_by_id = fleet.reserve.iter().map(|ship| (ship.id, ship))
                    .collect::<HashMap<_, _>>();
                let additions = reserves.iter().filter_map(|row| {
                    let reserve = reserve_by_id.get(&row.item_id)?;
                    let kind = catalog.by_type(reserve.kind)?;
                    let replacement = vacancies.get(kind.name.as_str()).copied();
                    (can_add_slot || replacement.is_some()).then_some((row, reserve.kind, replacement))
                }).collect::<Vec<_>>();
                let living = squad.ships.iter().filter(|ship| !is_freeplay_casualty(ship, &fleet.lost_hulls))
                    .collect::<Vec<_>>();
                let mut duplicate = duplicate_freeplay_squad(squad,
                    reserves.iter().filter_map(|row| reserve_by_id.get(&row.item_id).copied()),
                    squad_limit, &catalog);
                let actions = [
                    BattleMenuRow { title: "Rename squad", status: "", unlocked: true },
                    BattleMenuRow { title: "Set squad tactics and color", status: "", unlocked: true },
                    BattleMenuRow { title: "Edit formation", status: "", unlocked: true },
                    BattleMenuRow { title: "Add reserve hull", status: "", unlocked: !additions.is_empty() },
                    BattleMenuRow { title: "Remove hull or vacant slot", status: "",
                        unlocked: squad.ships.len() > 1 },
                    BattleMenuRow {
                        title: "Duplicate squad",
                        status: if duplicate.is_some() { "" } else { "  [Needs matching reserve hulls]" },
                        unlocked: duplicate.is_some() && fleet.squads.len() < 4096,
                    },
                    BattleMenuRow { title: "Disband squad", status: "", unlocked: true },
                    BattleMenuRow { title: "Transfer hull to another squad", status: "",
                        unlocked: !living.is_empty() && squads.len() > 1 },
                ];
                match select_library_list(name, &actions, &mut 0, false)? {
                    Some(0) => {
                        let Some(new_name) = bees_host::presentation::enter_saved_squad_name(name)?
                            else { continue; };
                        if new_name == *name { continue; }
                        FreeplaySquadEdit::Rename { id: *id, name: new_name }
                    }
                    Some(1) => {
                        let Some(setting) = choose_freeplay_squad_setting(name, squad)?
                            else { continue; };
                        FreeplaySquadEdit::Tactics { id: *id, setting }
                    }
                    Some(2) => {
                        let Some(slots) = choose_freeplay_formation(name, squad, &fleet.lost_hulls, &catalog)?
                            else { continue; };
                        if slots.is_empty() { continue; }
                        FreeplaySquadEdit::Formation { id: *id, slots }
                    }
                    Some(3) => {
                        let rows = additions.iter().map(|(row, _, replace)| BattleMenuRow {
                            title: &row.label, status: if replace.is_some() { "  [Fills vacancy]" } else { "" },
                            unlocked: true,
                        }).collect::<Vec<_>>();
                        let Some(index) = select_library_list("Add Reserve Hull", &rows, &mut 0, false)?
                            else { continue; };
                        let (row, kind, replace) = additions[index];
                        let placement = if let Some(lost_id) = replace {
                            FreeplayReservePlacement::ReplaceCasualty { lost_id }
                        } else {
                            let offset = freeplay_new_slot(squad, kind, &catalog)?;
                            FreeplayReservePlacement::AddSlot { offset }
                        };
                        FreeplaySquadEdit::AddReserve { id: *id, source_id: row.item_id, placement }
                    }
                    Some(4) => {
                        let slots = squad.ships.iter().filter_map(|ship| {
                            let id = ship.fleet_id?;
                            Some((id, fleet.hull_title(id, &ship.ship_type), fleet.lost_hulls.contains(&id)))
                        }).collect::<Vec<_>>();
                        let rows = slots.iter().map(|(_, title, vacant)| BattleMenuRow {
                            title, status: if *vacant { "  [Vacant slot]" } else { "  [Returns to reserve]" }, unlocked: true,
                        }).collect::<Vec<_>>();
                        let Some(index) = select_library_list("Remove Formation Slot", &rows, &mut 0, false)?
                            else { continue; };
                        let source_id = slots[index].0;
                        FreeplaySquadEdit::RemoveHull { id: *id, source_id }
                    }
                    Some(5) => {
                        let Some(mut squad) = duplicate.take() else { continue; };
                        let mut last_id = fleet.highest_saved_squad_id;
                        let id = next_identity(&mut last_id)?;
                        let proposed = format!("Squad #{id}");
                        let initial = squad.name.as_deref().filter(|name| valid_freeplay_squad_name(name))
                            .unwrap_or(&proposed);
                        let Some(name) = bees_host::presentation::enter_saved_squad_name(initial)?
                            else { continue; };
                        squad.id = Some(id);
                        squad.name = Some(name);
                        FreeplaySquadEdit::Create { squad }
                    }
                    Some(6) => {
                        let confirmation = [
                            BattleMenuRow { title: "Keep squad", status: "", unlocked: true },
                            BattleMenuRow { title: "Disband and release its surviving hulls", status: "", unlocked: true },
                        ];
                        if select_library_list(name, &confirmation, &mut 0, false)? != Some(1) {
                            continue;
                        }
                        FreeplaySquadEdit::Disband { id: *id }
                    }
                    Some(7) => {
                        let Some(edit) = fleet.choose_hull_transfer(squad, name, squad_limit, &catalog)?
                            else { continue; };
                        edit
                    }
                    _ => continue,
                }
            };
            fleet.commit_squad_edit(save_root, &baseline, edit, &catalog)?;
        }
    }

    fn hull_name(&self, id: i64) -> Option<&str> {
        self.hull_names.get(&id).map(String::as_str).or_else(|| {
            self.unity_history.as_ref()?.fleet_ships.get(&id).map(|record| record.name.as_str())
        }).filter(|name| !name.trim().is_empty())
    }

    fn choose_hull_transfer(
        &self, source: &SourceSquad, name: &str, squad_limit: usize,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<FreeplaySquadEdit>, Box<dyn Error>> {
        use bees_host::presentation::{select_library_list, BattleMenuRow};

        let from = source.id.expect("saved FreePlay squad has an identity");
        let destinations = self.squads.iter().filter(|squad|
            squad.id != source.id && squad.side == source.side).collect::<Vec<_>>();
        let accepts = |squad: &SourceSquad, hull: &SourceShip| {
            !squad.ships.iter().any(|ship| ship.fleet_id == hull.fleet_id) &&
                (squad.ships.len() < squad_limit || freeplay_casualty_slot(squad, &hull.ship_type, &self.lost_hulls).is_some())
        };
        let hulls = source.ships.iter().filter_map(|hull| {
            let id = hull.fleet_id.filter(|id| !self.lost_hulls.contains(id))?;
            let title = self.hull_title(id, &hull.ship_type);
            Some((id, hull, title, destinations.iter().any(|squad| accepts(squad, hull))))
        }).collect::<Vec<_>>();
        let rows = hulls.iter().map(|(_, _, title, enabled)| BattleMenuRow {
            title, status: if *enabled { "" } else { "  [No squad has room for this hull]" }, unlocked: *enabled,
        }).collect::<Vec<_>>();
        let Some(index) = select_library_list(name, &rows, &mut 0, false)? else { return Ok(None); };
        let (source_id, hull, _, _) = &hulls[index];
        let destinations = destinations.into_iter().filter(|squad| accepts(squad, hull)).map(|squad| {
            let id = squad.id.expect("saved FreePlay squad has an identity");
            let title = squad.name.as_deref().filter(|name| !name.trim().is_empty())
                .map_or_else(|| format!("Squad #{id}"), str::to_owned);
            let vacancy = freeplay_casualty_slot(squad, &hull.ship_type, &self.lost_hulls);
            (id, squad, title, vacancy)
        }).collect::<Vec<_>>();
        let rows = destinations.iter().map(|(_, _, title, vacancy)| BattleMenuRow {
            title, status: if vacancy.is_some() { "  [Fills vacancy]" } else { "" }, unlocked: true,
        }).collect::<Vec<_>>();
        let heading = if source.ships.len() == 1 { "Transfer Hull and Retire Empty Squad" } else { "Transfer Hull To" };
        let Some(index) = select_library_list(heading, &rows, &mut 0, false)? else { return Ok(None); };
        let (to, squad, _, vacancy) = &destinations[index];
        let placement = if let Some(lost_id) = *vacancy {
            FreeplayReservePlacement::ReplaceCasualty { lost_id }
        } else {
            let kind = catalog.ships().iter().find(|kind| kind.name == hull.ship_type)
                .ok_or_else(|| invalid("transferred FreePlay hull has an unknown class"))?;
            let offset = freeplay_new_slot(squad, kind.ship_type, catalog)?;
            FreeplayReservePlacement::AddSlot { offset }
        };
        Ok(Some(FreeplaySquadEdit::TransferHull { from, to: *to, source_id: *source_id, placement }))
    }

    fn hull_title(&self, id: i64, class: &str) -> String {
        self.hull_name(id).map_or_else(|| format!("{class}  #{id}"),
            |name| format!("{name}  |  {class}  #{id}"))
    }

    fn knows_hull(&self, id: i64) -> bool {
        self.reset_hulls.contains_key(&id) || self.lost_hulls.contains(&id) ||
            self.unity_unrecorded_losses.binary_search_by_key(&id, |ship| ship.id).is_ok() ||
            self.reserve.iter().any(|ship| ship.id == id) ||
            self.squads.iter().flat_map(|squad| &squad.ships).any(|ship| ship.fleet_id == Some(id)) ||
            self.unity_history.as_ref().is_some_and(|history| history.fleet_ships.contains_key(&id))
    }

    fn choose_career_record(
        &self, side: i32, progress: &ImportedFreeplayProgress,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<FreeplaySquadEdit>, Box<dyn Error>> {
        use bees_host::presentation::{select_library_list, BattleMenuRow};

        let rows = ["Fleet hull records", "Saved squad records"].map(|title| BattleMenuRow {
            title, status: "", unlocked: true,
        });
        match select_library_list("FreePlay Records", &rows, &mut 0, false)? {
            Some(0) => self.choose_hull_record(side, progress, catalog),
            Some(1) => {
                self.show_squad_records(side, progress)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn career_hulls(
        &self, side: i32, progress: &ImportedFreeplayProgress,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> BTreeMap<i64, (u8, &'static str)> {
        let known_kind = |kind| super::unity_fleet_progress::unity_faction(kind) == side;
        let history = self.unity_history.as_ref();
        let mut known = BTreeMap::new();
        if let Some(history) = history {
            known.extend(history.fleet_ships.iter().filter(|(_, ship)| known_kind(ship.ship_type))
                .map(|(&id, ship)| (id, (ship.ship_type, if ship.dead == 1 { "Lost" } else { "Owned" }))));
        }
        known.extend(self.unity_unrecorded_losses.iter().filter(|ship| known_kind(ship.kind))
            .map(|ship| (ship.id, (ship.kind, "Lost"))));
        known.extend(progress.fleet_ships.iter().filter(|(_, ship)| ship.side == side)
            .map(|(&id, ship)| (id, (ship.ship_type, if ship.lost { "Lost" } else { "Owned" }))));
        known.extend(self.reserve.iter().filter(|ship| known_kind(ship.kind))
            .map(|ship| (ship.id, (ship.kind, "Reserve"))));
        for squad in self.squads.iter().filter(|squad| squad.side == side) {
            for ship in &squad.ships {
                let Some(id) = ship.fleet_id else { continue; };
                if let Some(kind) = catalog.ships().iter().find(|kind| kind.name == ship.ship_type) {
                    let placement = if self.lost_hulls.contains(&id) { "Lost" } else { "Assigned" };
                    known.insert(id, (kind.ship_type, placement));
                }
            }
        }
        known.extend(self.reset_hulls.iter().filter(|(_, kind)| known_kind(**kind))
            .map(|(&id, &kind)| (id, (kind, "Retired"))));
        known
    }

    fn career_inspection(
        &self, side: i32, progress: &ImportedFreeplayProgress,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> bees_host::fleet_inventory::NativeFleetCareerHistory {
        use bees_host::fleet_inventory::{NativeFleetCareerHistory, NativeFleetCareerStats, NativeFleetCombatStats};
        let records: Vec<_> = self.career_hulls(side, progress, catalog).into_iter()
            .filter(|(_, (_, placement))| !matches!(*placement, "Lost" | "Retired"))
            .map(|(id, _)| {
                let imported = self.unity_history.as_ref().and_then(|history| history.fleet_ships.get(&id));
                let native = progress.fleet_ships.get(&id);
                let scores = hull_record_scores(imported, native);
                let fought = imported.map_or(0, |ship| ship.fought)
                    .saturating_add(native.map_or(0, |ship| ship.battles_fought));
                (id, scores, fought)
            }).collect();
        let ranks = freeplay_record_ranks(records.iter().map(|&(id, scores, _)| (id, scores)));
        let ships = records.into_iter().map(|(id, scores, fought)| {
            let combat = scores[0].zip(scores[1]).zip(scores[2]).map(|(((shots, _), (damage, _)), (received, _))|
                NativeFleetCombatStats {
                    observed_turret_shots: shots, enemy_tsv_damage_done: damage,
                    tsv_damage_received: received, source_kills: scores[3].map(|(kills, _)| kills),
                    ..NativeFleetCombatStats::default()
                });
            (id, NativeFleetCareerStats {
                fleet_ship_id: id,
                name: self.hull_name(id).map(str::to_owned),
                battles_fought: Some(fought),
                battles_won: scores[4].map(|(wins, _)| wins),
                combat,
                minerals_mined: scores[5].map(|(minerals, _)| minerals),
                ranks: std::array::from_fn(|metric| ranks[metric].get(&id).map(|rank| *rank as u64)),
            })
        }).collect();
        NativeFleetCareerHistory { complete: false, ships }
    }

    fn choose_hull_record(
        &self, side: i32, progress: &ImportedFreeplayProgress,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<FreeplaySquadEdit>, Box<dyn Error>> {
        use bees_host::presentation::{enter_fleet_hull_name, select_library_list, show_freeplay_record, BattleMenuRow};

        let history = self.unity_history.as_ref();
        let known = self.career_hulls(side, progress, catalog);
        let items = known.into_iter().filter_map(|(id, (kind, placement))| {
            let class = &catalog.by_type(kind)?.name;
            Some((id, self.hull_title(id, class), format!("  [{placement}]"), !matches!(placement, "Lost" | "Retired")))
        }).collect::<Vec<_>>();
        if items.is_empty() {
            show_freeplay_record("Fleet Hull Records", &["No hulls recorded for this faction".to_owned()], false)?;
            return Ok(None);
        }
        let ranks = freeplay_record_ranks(items.iter().filter(|(_, _, _, alive)| *alive)
            .map(|(id, _, _, _)| (*id, hull_record_scores(
                history.and_then(|history| history.fleet_ships.get(id)),
                progress.fleet_ships.get(id),
            ))));
        let rows = items.iter().map(|(_, title, status, _)| BattleMenuRow {
            title, status, unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0;
        while let Some(index) = select_library_list("Fleet Hull Records", &rows, &mut selected, false)? {
            let (id, title, _, _) = &items[index];
            let old = history.and_then(|history| history.fleet_ships.get(id));
            let earned = progress.fleet_ships.get(id);
            let scores = hull_record_scores(old, earned);
            let detail = |label, metric: usize| ranked_freeplay_count(label,
                scores[metric].map(|(value, _)| value), ranks[metric].get(id).copied());
            let fought = old.map_or(0, |value| value.fought)
                .saturating_add(earned.map_or(0, |value| value.battles_fought));
            let details = [
                format!("Battles fought  {fought}"),
                detail("Battles won", 4),
                detail("Turret shots", 0),
                detail("Enemy damage", 1),
                detail("Damage received", 2),
                detail("Kills", 3),
                detail("Minerals mined", 5),
            ];
            if show_freeplay_record(title, &details, self.knows_hull(*id))? {
                let current = self.hull_name(*id).unwrap_or_default();
                if let Some(name) = enter_fleet_hull_name(current)? {
                    if name != current { return Ok(Some(FreeplaySquadEdit::NameHull { id: *id, name })); }
                }
            }
        }
        Ok(None)
    }

    fn show_squad_records(&self, side: i32, progress: &ImportedFreeplayProgress) -> Result<(), Box<dyn Error>> {
        use bees_host::presentation::{select_library_list, show_freeplay_record, BattleMenuRow};

        let history = self.unity_history.as_ref();
        let mut items = BTreeMap::new();
        for (id, (faction, name)) in &self.retired_squads {
            if *faction == side {
                items.insert(*id, (name.as_deref(), "  [Disbanded]"));
            }
        }
        for squad in self.squads.iter().filter(|squad| squad.side == side) {
            if let Some(id) = squad.id {
                items.insert(id, (squad.name.as_deref(), ""));
            }
        }
        for (&id, stats) in &progress.squads {
            if stats.side == side { items.entry(id).or_insert((None, "  [Historical]")); }
        }
        let items = items.into_iter().map(|(id, (name, status))|
            (id, name.filter(|name| !name.trim().is_empty())
                .map_or_else(|| format!("Squad #{id}"), str::to_owned), status)
        ).collect::<Vec<_>>();
        if items.is_empty() {
            show_freeplay_record("Saved Squad Records", &["No squads recorded for this faction".to_owned()], false)?;
            return Ok(());
        }
        let ranks = freeplay_record_ranks(self.squads.iter().filter(|squad| squad.side == side)
            .filter_map(|squad| squad.id.map(|id| {
                let mut scores = squad_record_scores(
                    history.and_then(|history| history.squads.get(&id)).map(|record| &record.stats),
                    progress.squads.get(&id),
                );
                if progress.battles_without_squad_attribution != 0 { scores.fill(None); }
                (id, scores)
            })));
        let rows = items.iter().map(|(_, title, status)| BattleMenuRow { title, status, unlocked: true })
            .collect::<Vec<_>>();
        let mut selected = 0;
        while let Some(index) = select_library_list("Saved Squad Records", &rows, &mut selected, false)? {
            let (id, title, _) = &items[index];
            let old = history.and_then(|history| history.squads.get(id));
            let legacy = old.map(|record| &record.stats);
            let earned = progress.squads.get(id);
            let scores = squad_record_scores(legacy, earned);
            let detail = |label, metric: usize| ranked_freeplay_count(label,
                scores[metric].map(|(value, _)| value), ranks[metric].get(id).copied());
            let fought = legacy.map_or(0, |value| value.battles_fought)
                .saturating_add(earned.map_or(0, |value| value.battles_fought));
            let mut details = Vec::new();
            if let Some(commander) = old.and_then(|record| record.commander.as_deref()).filter(|name| !name.is_empty()) {
                details.push(format!("Commander  {commander}"));
            }
            if let Some(squad) = self.squads.iter().find(|squad| squad.id == Some(*id)) {
                let living = squad.ships.iter().filter(|ship| !is_freeplay_casualty(ship, &self.lost_hulls)).count();
                details.push(format!("Living hulls  {living} / {}", squad.ships.len()));
            }
            details.extend([
                format!("Battles fought  {fought}"),
                detail("Battles won", 4),
                detail("Ships lost", 3),
                detail("Enemy damage", 0),
                detail("Damage received", 1),
                detail("Kills", 2),
            ]);
            if progress.battles_without_squad_attribution != 0 {
                details.push("Some older battles have no saved-squad attribution".to_owned());
            }
            show_freeplay_record(title, &details, false)?;
        }
        Ok(())
    }

    fn roster_hull_kinds(
        &self, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<BTreeMap<i64, u8>> {
        let mut kinds = self.reserve.iter().map(|ship| (ship.id, ship.kind)).collect::<BTreeMap<_, _>>();
        for ship in self.squads.iter().flat_map(|squad| &squad.ships) {
            if let Some(id) = ship.fleet_id {
                let kind = catalog.ships().iter().find(|kind| kind.name == ship.ship_type)
                    .ok_or_else(|| invalid("FreePlay reset found an unknown owned ship class"))?;
                kinds.insert(id, kind.ship_type);
            }
        }
        Ok(kinds)
    }

    fn historical_hull_kinds<'a>(
        &'a self, progress: &'a ImportedFreeplayProgress,
    ) -> impl Iterator<Item = (i64, u8)> + 'a {
        self.unity_history.iter().flat_map(|history| history.fleet_ships.iter())
            .map(|(&id, ship)| (id, ship.ship_type))
            .chain(self.unity_unrecorded_losses.iter().map(|ship| (ship.id, ship.kind)))
            .chain(progress.fleet_ships.iter().map(|(&id, ship)| (id, ship.ship_type)))
            .chain(self.reset_hulls.iter().map(|(&id, &kind)| (id, kind)))
    }

    fn commit_faction_reset(
        &mut self, save_root: &Path, baseline: &str, side: i32,
        progress: &ImportedFreeplayProgress, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
        score_before_reset: super::NativeFreeplayTotals,
    ) -> Result<(), Box<dyn Error>> {
        let started = std::time::Instant::now();
        let mut known = self.roster_hull_kinds(catalog)?;
        known.extend(self.historical_hull_kinds(progress));
        // Unity FleetShip IDs are signed 32-bit. This leaves room for a
        // later enriched import while keeping all prior native IDs unique.
        let mut last_id = known.last_key_value().map_or(0, |(&id, _)| id).max(i64::from(i32::MAX));
        let hulls = known.into_iter().filter(|(id, kind)|
            super::unity_fleet_progress::unity_faction(*kind) == side && !self.reset_hulls.contains_key(id)
        ).map(|(old_id, kind)| Ok(FreeplayResetHull {
            old_id, new_id: next_identity(&mut last_id)?, kind,
        })).collect::<io::Result<Vec<_>>>()?;
        let reset = FreeplayFactionReset {
            schema_version: 1, baseline: baseline.to_owned(), side, hulls, score_before_reset,
        };
        let reissued_hulls = self.apply_faction_reset(&reset, progress, catalog)?;
        let output = super::new_library_battle_output(save_root, super::SAVED_FREEPLAY_ROSTER_GAME_ID)?;
        let directory = output.parent().ok_or_else(|| invalid("FreePlay reset has no archive directory"))?;
        bees_host::checkpoint_file::persist_new_json(&directory.join(FREEPLAY_FACTION_RESET), &reset)
            .map_err(|error| contextual("commit FreePlay faction reset", error))?;
        println!("{}", json!({
            "kind": "native_freeplay_faction_reset", "side": side,
            "reissued_hulls": reissued_hulls, "commit_wall_seconds": started.elapsed().as_secs_f64(),
        }));
        Ok(())
    }

    fn apply_faction_reset(
        &mut self, reset: &FreeplayFactionReset, progress: &ImportedFreeplayProgress,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<usize> {
        let kind_belongs = |kind| super::unity_fleet_progress::unity_faction(kind) == reset.side;
        let roster = self.roster_hull_kinds(catalog)?;
        let mut known = roster.clone();
        known.extend(self.historical_hull_kinds(progress));
        let mut replaced = HashSet::new();
        let mut issued = HashSet::new();
        if reset.hulls.len() > 32768 || reset.hulls.iter().any(|hull|
            !kind_belongs(hull.kind) || known.get(&hull.old_id) != Some(&hull.kind) ||
            self.reset_hulls.contains_key(&hull.old_id) || !replaced.insert(hull.old_id) ||
            hull.new_id <= i64::from(i32::MAX) || hull.new_id == i64::MAX ||
            known.contains_key(&hull.new_id) || !issued.insert(hull.new_id)
        ) || roster.iter().any(|(id, &kind)| kind_belongs(kind) && !replaced.contains(id))
        {
            return Err(invalid("FreePlay reset does not match the owned faction roster"));
        }

        self.reserve.retain(|ship| !kind_belongs(ship.kind));
        let retired_squads = &mut self.retired_squads;
        self.squads.retain(|squad| {
            if squad.side != reset.side { return true; }
            if let Some(id) = squad.id {
                retired_squads.insert(id, (squad.side, squad.name.clone()));
            }
            false
        });
        for hull in &reset.hulls {
            self.reset_hulls.insert(hull.old_id, hull.kind);
            self.reserve.push(ExternalFleetShip { id: hull.new_id, kind: hull.kind, dead: 0 });
        }
        Ok(reset.hulls.len())
    }

    fn commit_squad_edit(
        &mut self, save_root: &Path, baseline: &str, edit: FreeplaySquadEdit,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<(), Box<dyn Error>> {
        let action = match &edit {
            FreeplaySquadEdit::Create { .. } => "create",
            FreeplaySquadEdit::Rename { .. } => "rename",
            FreeplaySquadEdit::NameHull { .. } => "name_hull",
            FreeplaySquadEdit::Tactics { .. } => "tactics",
            FreeplaySquadEdit::Formation { .. } => "formation",
            FreeplaySquadEdit::AddReserve { .. } => "add_reserve",
            FreeplaySquadEdit::RemoveHull { .. } => "remove_hull",
            FreeplaySquadEdit::TransferHull { .. } => "transfer_hull",
            FreeplaySquadEdit::Disband { .. } => "disband",
        };
        let replaced = self.apply_squad_edit(&edit, catalog)?;
        let output = super::new_library_battle_output(save_root, super::SAVED_FREEPLAY_ROSTER_GAME_ID)?;
        let directory = output.parent().ok_or_else(|| invalid("FreePlay edit has no archive directory"))?;
        let record = FreeplaySquadEditRecord { schema_version: 1, baseline: baseline.to_owned(), edit };
        bees_host::checkpoint_file::persist_new_json(&directory.join(FREEPLAY_SQUAD_EDIT), &record)
            .map_err(|error| contextual("commit FreePlay squad edit", error))?;
        println!("{}", json!({
            "kind": "native_freeplay_squad_edit_committed", "action": action,
            "remaining_reserve": self.reserve.len(), "replaced_hulls": replaced,
        }));
        Ok(())
    }

    fn apply_squad_edit(
        &mut self, edit: &FreeplaySquadEdit, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<usize> {
        match edit {
            FreeplaySquadEdit::Create { squad } => {
                let id = squad.id.filter(|id| (1..i64::MAX).contains(id) &&
                    !self.retired_squads.contains_key(id) && !self.squads.iter().any(|squad| squad.id == Some(*id)))
                    .ok_or_else(|| invalid("new FreePlay squad reused a saved identity"))?;
                if self.squads.len() >= 4096 || !(1..=FREEPLAY_SQUAD_SIZE_LIMIT).contains(&squad.ships.len()) ||
                    !matches!(squad.side, 1 | 2) ||
                    !squad.name.as_deref().is_some_and(valid_freeplay_squad_name)
                {
                    return Err(invalid("invalid new FreePlay squad"));
                }
                apply_squad_settings(&mut json!({}), squad, None)?;
                let reserve = self.reserve.iter().map(|ship| (ship.id, ship.kind)).collect::<HashMap<_, _>>();
                let mut assigned = HashSet::new();
                for ship in &squad.ships {
                    let kind = ship.fleet_id.filter(|&id| assigned.insert(id))
                        .and_then(|id| reserve.get(&id).copied())
                        .filter(|&kind| super::unity_fleet_progress::unity_faction(kind) == squad.side)
                        .and_then(|kind| catalog.by_type(kind));
                    if kind.is_none_or(|kind| kind.name != ship.ship_type) ||
                        ship.offset.is_none_or(|offset| !offset.coordinates().iter().all(|x| x.is_finite()))
                    {
                        return Err(invalid("new FreePlay squad needs unique, owned allied reserve hulls"));
                    }
                }
                self.reserve.retain(|ship| !assigned.contains(&ship.id));
                self.squads.push(squad.clone());
                self.highest_saved_squad_id = self.highest_saved_squad_id.max(id);
            }
            FreeplaySquadEdit::Rename { id, name } => {
                if !valid_freeplay_squad_name(name) { return Err(invalid("invalid FreePlay squad name")); }
                let squad = self.squads.iter_mut().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad to rename no longer exists"))?;
                squad.name = Some(name.clone());
            }
            FreeplaySquadEdit::NameHull { id, name } => {
                if !valid_freeplay_squad_name(name) || !self.knows_hull(*id) {
                    return Err(invalid("FreePlay hull name needs a known owned hull and a valid name"));
                }
                self.hull_names.insert(*id, name.clone());
            }
            FreeplaySquadEdit::Tactics { id, setting } => {
                let squad = self.squads.iter_mut().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad to edit no longer exists"))?;
                match setting {
                    FreeplaySquadSetting::ShootingStrategy(strategy) => {
                        if strategy.as_ref().is_some_and(|strategy|
                            !bees_hivemind::protocol::SHOOTING_STRATEGIES.contains(&strategy.as_str()))
                        {
                            return Err(invalid("unknown FreePlay squad shooting strategy"));
                        }
                        squad.chosen_shooting_strategy = strategy.clone();
                    }
                    FreeplaySquadSetting::CeaseFire(value) => squad.cease_fire = *value,
                    FreeplaySquadSetting::MatchSpeed(value) => squad.is_matching_speed = *value,
                    FreeplaySquadSetting::Chase(value) => squad.should_chase = *value,
                    FreeplaySquadSetting::Color(color) => {
                        if let Some(color) = color { color.rgb()?; }
                        squad.color = color.clone();
                    }
                }
            }
            FreeplaySquadEdit::Formation { id, slots } => {
                let squad = self.squads.iter_mut().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad formation no longer exists"))?;
                apply_freeplay_formation(squad, slots)?;
            }
            FreeplaySquadEdit::AddReserve { id, source_id, placement } => {
                let squad = self.squads.iter_mut().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad receiving a hull no longer exists"))?;
                let index = self.reserve.iter().position(|ship| ship.id == *source_id &&
                    super::unity_fleet_progress::unity_faction(ship.kind) == squad.side)
                    .ok_or_else(|| invalid("added FreePlay hull is not in its faction's reserve"))?;
                let kind = catalog.by_type(self.reserve[index].kind)
                    .ok_or_else(|| invalid("added FreePlay hull has an unknown class"))?;
                let replaced = place_freeplay_hull(squad, *source_id, &kind.name, placement, &self.lost_hulls)?;
                self.reserve.remove(index);
                return Ok(replaced);
            }
            FreeplaySquadEdit::TransferHull { from, to, source_id, placement } => {
                if from == to || self.lost_hulls.contains(source_id) {
                    return Err(invalid("transfer needs a living hull and a different saved squad"));
                }
                let source = self.squads.iter().position(|squad| squad.id == Some(*from))
                    .ok_or_else(|| invalid("FreePlay squad transferring a hull no longer exists"))?;
                let destination = self.squads.iter().position(|squad| squad.id == Some(*to) &&
                    squad.side == self.squads[source].side)
                    .ok_or_else(|| invalid("FreePlay transfer destination must be an allied saved squad"))?;
                let index = self.squads[source].ships.iter().position(|ship| ship.fleet_id == Some(*source_id))
                    .ok_or_else(|| invalid("transferred FreePlay hull is outside its squad"))?;
                let class = self.squads[source].ships[index].ship_type.clone();
                let replaced = place_freeplay_hull(&mut self.squads[destination], *source_id, &class,
                    placement, &self.lost_hulls)?;
                self.squads[source].ships.remove(index);
                if self.squads[source].ships.is_empty() {
                    let squad = self.squads.remove(source);
                    self.retired_squads.insert(*from, (squad.side, squad.name));
                }
                return Ok(replaced);
            }
            FreeplaySquadEdit::RemoveHull { id, source_id } => {
                let squad = self.squads.iter_mut().find(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad releasing a hull no longer exists"))?;
                if squad.ships.len() <= 1 {
                    return Err(invalid("cannot remove the final slot of a FreePlay squad"));
                }
                let index = squad.ships.iter().position(|ship| ship.fleet_id == Some(*source_id))
                    .ok_or_else(|| invalid("FreePlay hull is outside its squad"))?;
                let ship = squad.ships.remove(index);
                if !self.lost_hulls.contains(source_id) && !self.squads.iter().flat_map(|squad| &squad.ships)
                    .any(|ship| ship.fleet_id == Some(*source_id))
                {
                    self.reserve.push(release_freeplay_hull(*source_id, &ship.ship_type, catalog)?);
                }
            }
            FreeplaySquadEdit::Disband { id } => {
                let index = self.squads.iter().position(|squad| squad.id == Some(*id))
                    .ok_or_else(|| invalid("FreePlay squad to disband no longer exists"))?;
                let squad = self.squads.remove(index);
                self.retired_squads.insert(*id, (squad.side, squad.name.clone()));
                let still_assigned = self.squads.iter().flat_map(|squad| &squad.ships)
                    .filter_map(|ship| ship.fleet_id).collect::<HashSet<_>>();
                let mut replaced = 0;
                for ship in squad.ships {
                    let Some(id) = ship.fleet_id.filter(|id|
                        !self.lost_hulls.contains(id) && !still_assigned.contains(id))
                        else { continue; };
                    let vacancy = self.squads.iter_mut().filter(|other| other.side == squad.side)
                        .flat_map(|other| &mut other.ships).find(|slot|
                            slot.ship_type == ship.ship_type && is_freeplay_casualty(slot, &self.lost_hulls));
                    if let Some(slot) = vacancy {
                        slot.fleet_id = Some(id);
                        replaced += 1;
                    } else {
                        self.reserve.push(release_freeplay_hull(id, &ship.ship_type, catalog)?);
                    }
                }
                return Ok(replaced);
            }
        }
        Ok(0)
    }

    fn apply_losses(&mut self, dead: &HashSet<i64>, catalog: &bees_sim::ship_assets::ShipAssetCatalog)
        -> usize
    {
        self.lost_hulls.extend(dead.iter().copied());
        self.reserve.retain(|ship| !dead.contains(&ship.id));
        let mut replaced = 0;
        for squad in &mut self.squads {
            for ship in squad.ships.iter_mut().filter(|ship| is_freeplay_casualty(ship, &self.lost_hulls)) {
                let Some(kind) = catalog.ships().iter().find(|kind| kind.name == ship.ship_type)
                    else { continue; };
                if let Some(index) = self.reserve.iter().position(|spare| spare.kind == kind.ship_type) {
                    ship.fleet_id = Some(self.reserve.remove(index).id);
                    replaced += 1;
                }
            }
        }
        replaced
    }

    pub(super) fn has_deployable_fleet(
        &self, side: usize, cap: Option<i32>, sources: &super::OriginalGameSources, queen: Option<&Value>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> bool {
        let fits = |cost: u64| cap.is_none_or(|cap| cost <= cap as u64);
        self.squads.iter().filter(|squad| squad.side == side as i32 + 1)
            .any(|squad| imported_squad_supply(squad.ships.iter()
                .filter(|ship| !is_freeplay_casualty(ship, &self.lost_hulls)),
                side, sources, queen, catalog).is_some_and(fits))
            || self.reserve.iter().any(|ship|
                stock_deployable_hull(side, ship.kind, sources, queen)
                    .and_then(original_hull_supply).is_some_and(fits))
    }

    fn saved_opposition_candidates<'a>(
        &'a self, side: usize, stock: &'a super::OriginalGameSources, queen: Option<&'a Value>,
        catalog: &'a bees_sim::ship_assets::ShipAssetCatalog,
    ) -> impl Iterator<Item = (&'a SourceSquad, u64)> + 'a {
        self.squads.iter().filter(move |squad| {
            squad.side == side as i32 + 1 &&
                squad.ships.iter().any(|ship| !is_freeplay_casualty(ship, &self.lost_hulls))
        }).filter_map(move |squad| {
            imported_squad_supply(squad.ships.iter(), side, stock, queen, catalog)
                .map(|cost| (squad, cost))
        })
    }

    pub(super) fn has_saved_opposition(
        &self, side: usize, stock: &super::OriginalGameSources, queen: Option<&Value>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> bool {
        self.saved_opposition_candidates(side, stock, queen, catalog).next().is_some()
    }

    pub(super) fn choose_saved_opposition(
        &self, side: usize, stock: &super::OriginalGameSources, queen: Option<&Value>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<SavedOpposition>, Box<dyn Error>> {
        let candidates = self.saved_opposition_candidates(side, stock, queen, catalog)
            .map(|(squad, cost)| (squad.clone(), cost)).collect::<Vec<_>>();
        let Some(mut selection) = pick_starting_fleet("Opposing squad copies", candidates, None, catalog)?
            else { return Ok(None); };
        // Squad Maker's ConvertToUnsavedSquad restores every template slot
        // with a fresh combatant. Partially vacant squads may still be copied.
        for squad in &mut selection.squads {
            squad.id = None;
            for ship in &mut squad.ships { ship.fleet_id = None; }
        }
        Ok(Some(SavedOpposition(selection.squads)))
    }

    pub(super) fn choose_fleet(
        self, tracking: Option<(String, &ImportedFreeplayProgress)>, side: usize, cap: Option<i32>, squad_limit: usize,
        sources: &super::OriginalGameSources, queen: Option<&Value>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<StartingFleet>, Box<dyn Error>> {
        let native = self.is_native();
        let mut next_draft = self.highest_saved_squad_id;
        let first_draft = next_draft;
        let title = if native { "Owned FreePlay fleet" } else { "Imported Unity FreePlay fleet" };
        let mut candidates = Vec::new();
        for mut squad in self.squads.iter().filter(|squad| squad.side == side as i32 + 1).cloned() {
            squad.ships.retain(|ship| !is_freeplay_casualty(ship, &self.lost_hulls));
            if let Some(cost) = imported_squad_supply(squad.ships.iter(), side, sources, queen, catalog) {
                candidates.push((squad, cost));
            }
        }
        let mut reserve_by_class = BTreeMap::<u8, Vec<i64>>::new();
        for ship in &self.reserve {
            reserve_by_class.entry(ship.kind).or_default().push(ship.id);
        }
        for (kind, ids) in reserve_by_class {
            let Some(hull) = stock_deployable_hull(side, kind, sources, queen) else { continue; };
            let unit = original_hull_supply(hull)
                .ok_or_else(|| invalid("original FreePlay reserve hull has invalid supply value"))?;
            let (_, maximum) = generated_squad_size(kind)?;
            let maximum = maximum.min(squad_limit);
            let count = cap.map_or(maximum, |cap| (cap as u64 / unit).min(maximum as u64) as usize);
            if count == 0 { continue; }
            for ids in ids.chunks(count) {
                let mut squad = source_formation_squad(side as i32 + 1, kind, ids.len(), catalog)?;
                if native && tracking.is_some() {
                    squad.id = Some(next_identity(&mut next_draft)?);
                }
                for (ship, &id) in squad.ships.iter_mut().zip(ids) {
                    ship.fleet_id = Some(id);
                }
                squad.name = Some(format!("Reserve {} squad", squad.ships[0].ship_type));
                candidates.push((squad, unit * ids.len() as u64));
            }
        }
        Ok(pick_starting_fleet(title, candidates, cap, catalog)?
            .map(|mut fleet| {
                if let Some((baseline, progress)) = tracking {
                    fleet.tracking_baseline = Some(baseline);
                    fleet.fleet_inspection = Some(self.career_inspection(side as i32 + 1, progress, catalog));
                    if native {
                        fleet.created_squad_ids.extend(fleet.squads.iter().filter_map(|squad|
                            squad.id.filter(|&id| id > first_draft)));
                    }
                }
                fleet
            }))
    }

    fn practice_candidates(
        &self, side: usize, sources: &super::OriginalGameSources, queen: Option<&Value>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Vec<(&SourceSquad, u64)> {
        self.squads.iter().filter(|squad| squad.side == side as i32 + 1 &&
            squad.ships.iter().any(|ship| !is_freeplay_casualty(ship, &self.lost_hulls)))
            .filter_map(|squad| {
                // The original practice battle restores every formation
                // slot of a chosen squad with a fresh copy.
                let supply = imported_squad_supply(squad.ships.iter(), side, sources, queen, catalog)?;
                Some((squad, supply))
            })
            .collect()
    }
}

pub(super) fn prepare_campaign_practice(
    source: &NativePhysicalScene, side: i32, progress: &super::battle_catalog::CampaignProgress<'_>,
    sources: &super::OriginalGameSources, queen: Option<&Value>, originals: OriginalSourceFiles<'_>,
) -> Result<Option<SavedFreeplayVariant>, Box<dyn Error>> {
    let faction = (side - 1) as usize;
    let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .map_err(|error| contextual("campaign practice ship catalog", error))?;
    let hulls: HashMap<_, _> = source.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) if ship.side == side &&
            !ship.vitals.is_dead() && source.fleet.get(ship.entity_id)
                .is_some_and(|entry| entry.has_persistent_fleet_value) =>
            Some((ship.entity_id, ship.ship_type)),
        _ => None,
    }).collect();
    let candidates: Vec<_> = source.source_squads.iter().filter(|squad|
        squad.side == side && squad.player_permissions.user_controlled &&
        squad.is_carrier_squad != Some(true) &&
        squad.hivemind.as_ref().is_none_or(|owner| !owner.hivemind_controlled)
    ).filter_map(|squad| {
        let id = squad.saved_squad_id.filter(|&id| id > 0)?;
        let ships = squad.members.iter().filter_map(|id| hulls.get(id).map(|kind| (id, kind)))
            .map(|(&entity, &kind)| {
                let offset = source.authored_formation_offset(entity)?;
                Some(SourceShip {
                    fleet_id: None, ship_type: catalog.by_type(kind)?.name.clone(),
                    offset: Some(Point { x: offset.x, y: offset.y }),
                })
            }).collect::<Option<Vec<_>>>()?;
        let supply = imported_squad_supply(ships.iter(), faction, sources, queen, &catalog)?;
        let color = squad.custom_color_rgb.map(|[r, g, b]| SourceColor {
            r: f32::from(r) / 255.0, g: f32::from(g) / 255.0,
            b: f32::from(b) / 255.0, a: 1.0,
        });
        Some((SourceSquad {
            id: None, name: Some(progress.squad_label(id)), side, ships,
            chosen_shooting_strategy: Some(squad.shooting.name.to_owned()),
            should_chase: Some(squad.should_chase),
            cease_fire: squad.cease_fire,
            is_matching_speed: Some(squad.matching_speed.is_some()),
            color,
        }, supply))
    }).collect();
    if candidates.is_empty() {
        use bees_host::presentation::{BattleMenuRow, select_library_list};
        let rows = [BattleMenuRow {
            title: "Return to campaign",
            status: "",
            unlocked: true,
        }];
        select_library_list("No saved squads available for practice", &rows, &mut 0, false)?;
        return Ok(None);
    }
    prepare_squad_practice(faction, candidates, sources, originals, &catalog)
}

fn prepare_squad_practice(
    side: usize, mut candidates: Vec<(SourceSquad, u64)>, sources: &super::OriginalGameSources,
    originals: OriginalSourceFiles<'_>,
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<Option<SavedFreeplayVariant>, Box<dyn Error>> {
    use bees_host::presentation::{BattleMenuRow, select_library_list};

    for (squad, _) in &mut candidates {
        squad.id = None;
        for ship in &mut squad.ships { ship.fleet_id = None; }
    }
    let Some(fleet) = pick_starting_fleet("Choose practice squads", candidates, None, catalog)? else {
        return Ok(None);
    };
    let maps = source_maps()?;
    let rows = maps.iter().map(|map| BattleMenuRow {
        title: map.title(),
        status: "",
        unlocked: true,
    }).collect::<Vec<_>>();
    let Some(map_index) = select_library_list("Practice Arena", &rows, &mut 0, false)? else {
        return Ok(None);
    };
    let setup = FreeplaySetup {
        map_index: i32::try_from(map_index)?,
        asteroid_option: 0,
        fog_of_war: 0,
        mining: 0,
        ..FreeplaySetup::default()
    };
    let mut entropy = [0; 8];
    getrandom::getrandom(&mut entropy).map_err(|_| invalid("squad practice requires OS entropy"))?;
    let seed = u64::from_le_bytes(entropy);
    let mut random = RandomStream::new(seed ^ 0x5960_7d18_99b2_8a64);
    let mut available = sources.ships[1 - side].iter().filter_map(|ship|
        ship["ship_type"].as_u64().and_then(|kind| u8::try_from(kind).ok()))
        .filter(|&kind| stock_deployable_hull(1 - side, kind, sources, None).is_some())
        .collect::<Vec<_>>();
    available.sort_unstable();
    available.dedup();
    let opposition = FreeplayOpposition::Generated {
        count: 4 * (random.unity_next(3) as usize + 1),
        classes: OpponentClasses::Mixed,
        available,
    };
    prepare_generated_freeplay_run(
        side as i32 + 1, seed, opposition, originals, Some(fleet), Some(setup), true,
        None,
    ).map(Some)
}

type FreeplayRankScore = (u64, u64);

fn hull_record_scores(
    imported: Option<&super::unity_fleet_progress::FleetShip>, native: Option<&OwnedFreeplayShipStats>,
) -> [Option<FreeplayRankScore>; 6] {
    let combat = native.is_none_or(|record| record.observed_turret_shots.is_some());
    let add = |base: u64, delta: Option<u64>| delta.map(|value| (base.saturating_add(value), 1));
    let battles = imported.map_or(0, |record| record.fought)
        .saturating_add(native.map_or(0, |record| record.battles_fought));
    let wins = imported.map_or(0, |record| record.won)
        .saturating_add(native.map_or(0, |record| record.battles_won));
    [
        add(imported.map_or(0, |record| record.shots),
            native.map_or(Some(0), |record| record.observed_turret_shots)),
        add(imported.map_or(0, |record| record.damage_done),
            combat.then(|| native.map_or(0, |record| record.enemy_damage_done_tsv))),
        add(imported.map_or(0, |record| record.damage_received),
            combat.then(|| native.map_or(0, |record| record.damage_received_tsv))),
        add(imported.map_or(0, |record| record.kills), native.map_or(Some(0), |record| record.kills)),
        Some((wins, battles.max(1))),
        add(imported.map_or(0, |record| record.minerals),
            Some(native.map_or(0, |record| record.minerals_mined))),
    ]
}

fn squad_record_scores(
    imported: Option<&super::unity_fleet_progress::SquadStats>, native: Option<&OwnedFreeplaySquadStats>,
) -> [Option<FreeplayRankScore>; 5] {
    let combat = native.is_none_or(|record| record.combat_complete);
    let add = |base: u64, delta: Option<u64>| delta.map(|value| (base.saturating_add(value), 1));
    let battles = imported.map_or(0, |record| record.battles_fought)
        .saturating_add(native.map_or(0, |record| record.battles_fought));
    let wins = imported.map_or(0, |record| record.battles_won)
        .saturating_add(native.map_or(0, |record| record.battles_won));
    [
        add(imported.map_or(0, |record| record.damage_done),
            combat.then(|| native.map_or(0, |record| record.enemy_damage_done_tsv))),
        add(imported.map_or(0, |record| record.damage_received),
            combat.then(|| native.map_or(0, |record| record.damage_received_tsv))),
        add(imported.map_or(0, |record| record.kills), native.map_or(Some(0), |record| record.kills)),
        add(imported.map_or(0, |record| record.ships_lost),
            Some(native.map_or(0, |record| record.ships_lost))),
        Some((wins, battles.max(1))),
    ]
}

fn freeplay_record_ranks<const N: usize>(
    records: impl Iterator<Item = (i64, [Option<FreeplayRankScore>; N])>,
) -> [BTreeMap<i64, usize>; N] {
    let mut candidates = std::array::from_fn::<_, N, _>(|_| Vec::new());
    let mut complete = [true; N];
    for (id, scores) in records {
        for (metric, score) in scores.into_iter().enumerate() {
            if let Some(score) = score { candidates[metric].push((id, score)); }
            else { complete[metric] = false; }
        }
    }
    let compare = bees_host::fleet_inventory::NativeFleetRankMetric::compare;
    std::array::from_fn(|metric| {
        if !complete[metric] { return BTreeMap::new(); }
        let entries = &mut candidates[metric];
        entries.sort_unstable_by(|a, b| compare(b.1, a.1).then_with(|| a.0.cmp(&b.0)));
        let mut ranks = BTreeMap::new();
        let mut previous = None;
        let mut rank = 0;
        for (index, &(id, score)) in entries.iter().enumerate() {
            if previous.is_none_or(|prior| !compare(prior, score).is_eq()) {
                rank = index + 1;
            }
            ranks.insert(id, rank);
            previous = Some(score);
        }
        ranks
    })
}

fn ranked_freeplay_count(label: &str, value: Option<u64>, rank: Option<usize>) -> String {
    let Some(value) = value else { return format!("{label}  Unavailable in older records"); };
    match rank {
        Some(rank) => format!("{label}  {value}   (Faction rank #{rank})"),
        None => format!("{label}  {value}"),
    }
}

fn owned_freeplay_result(path: &Path, baseline: &str)
    -> Result<Option<SettledOwnedFreeplay>, Box<dyn Error>>
{
    let source = path.join("replay-source-run.json");
    let receipt_path = path.join("run").join("rollout-summary.json");
    let summary: Value = match super::unity_library_progress::read_json(&receipt_path, 32 * 1024 * 1024) {
        Ok(summary) => summary,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let owned = super::unity_library_progress::read_json::<Value>(&source, 1024 * 1024)
                .is_ok_and(|run| run["imported_freeplay_fleet"]["baseline"] == baseline);
            if owned { return Err(contextual("archived FreePlay result", error).into()); }
            return Ok(None);
        }
    };
    if summary["kind"] != "run_final" || summary["battle_score_mode"] != "freeplay" ||
        summary["player_input_playback"] != false || summary["user_closed"] != false ||
        !summary["failed_window"].is_null() || summary["cleanup_errors"] != json!([]) ||
        summary["battle_terminal_receipt"]["kind"] != "battle_result" ||
        summary["battle_terminal_receipt"]["protocol"] != 1 ||
        summary["imported_freeplay_fleet"]["baseline"] != baseline
    {
        return Ok(None);
    }
    let winner = match summary["battle_terminal_receipt"].get("winner_side") {
        Some(Value::Null) => None,
        Some(side) if matches!(side.as_i64(), Some(1 | 2)) => side.as_i64().map(|side| side as i32),
        _ => return Err(invalid("archived FreePlay result has an invalid winner").into()),
    };
    let outcome: super::ImportedFreeplayOutcome =
        serde_json::from_value(summary["imported_freeplay_fleet"].clone())?;
    let start = super::QuickBattleStart::load(&path.join("native-quick-battle-start.json"))?;
    let bytes = fs::read(source)?;
    if format!("{:x}", Sha256::digest(&bytes)) != start.source_sha256 {
        return Err(invalid("archived FreePlay result no longer matches its source").into());
    }
    let config: RunConfig = serde_json::from_slice(&bytes)?;
    let owner = config.imported_freeplay_fleet.filter(|plan| plan.baseline == baseline)
        .ok_or_else(|| invalid("archived FreePlay result has no matching tracked fleet"))?;
    let source_types = owner.ships.iter().map(|ship| (ship.source_id, ship.ship_type))
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    for ship in &outcome.ships {
        if ship.side != owner.side ||
            source_types.get(&ship.fleet_ship_id).copied() != ship.ship_type ||
            ship.ship_type.is_none() || !seen.insert(ship.fleet_ship_id) || ship.is_dead.is_none()
        {
            return Err(invalid("archived FreePlay result has an invalid tracked hull").into());
        }
    }
    let saved_squads = owner.ships.iter().filter_map(|ship|
        ship.saved_squad_id.map(|saved| (ship.source_id, saved))
    ).collect::<HashMap<_, _>>();
    let mut drafts = HashSet::new();
    let mut created_squads = Vec::new();
    for draft in owner.created_squads {
        if !draft.slots.iter().any(|slot| seen.contains(&slot.source_id)) {
            continue;
        }
        if draft.id <= 0 || !drafts.insert(draft.id) || draft.name.is_empty() ||
            !(1..=1024).contains(&draft.slots.len()) ||
            draft.slots.iter().any(|slot| !seen.contains(&slot.source_id) ||
                saved_squads.get(&slot.source_id) != Some(&draft.id) ||
                slot.offset.iter().any(|value| !value.is_finite()))
        {
            return Err(invalid("archived FreePlay reserve squad does not match the deployed roster").into());
        }
        created_squads.push(draft);
    }
    let key = match owner.battle_nonce {
        Some(nonce) => OwnedFreeplayBattleKey::Nonce(nonce),
        None => OwnedFreeplayBattleKey::LegacySeed(config.levels.first().and_then(|level| level.seed)
            .ok_or_else(|| invalid("archived FreePlay result has no original seed"))?),
    };
    Ok(Some(SettledOwnedFreeplay {
        key, winner, ships: outcome.ships, saved_squads,
        tracks_saved_squads: owner.tracks_saved_squads, side: owner.side, created_squads,
    }))
}

fn original_hull_supply(hull: &Value) -> Option<u64> {
    hull["max_tsv"].as_u64().filter(|&tsv| tsv > 0)
}

fn choose_freeplay_squad_setting(
    name: &str, squad: &SourceSquad,
) -> Result<Option<FreeplaySquadSetting>, Box<dyn Error>> {
    use bees_hivemind::protocol::SHOOTING_STRATEGIES;
    use bees_host::presentation::{enter_saved_squad_color, select_library_list, BattleMenuRow};

    let strategy = squad.chosen_shooting_strategy.as_deref();
    let strategy_status = format!("  [{}]", strategy.unwrap_or("Hull defaults"));
    let color = squad.color.as_ref().map(SourceColor::rgb).transpose()?;
    let color_status = match color {
        None => "  [Hull defaults]".to_owned(),
        Some(None) => "  [No custom color]".to_owned(),
        Some(Some([r, g, b])) => format!("  [#{r:02X}{g:02X}{b:02X}]"),
    };
    let toggle_status = |value| match value {
        None => "  [Hull defaults]",
        Some(true) => "  [On]",
        Some(false) => "  [Off]",
    };
    let actions = [
        BattleMenuRow { title: "Shooting strategy", status: &strategy_status, unlocked: true },
        BattleMenuRow { title: "Cease fire", status: toggle_status(squad.cease_fire), unlocked: true },
        BattleMenuRow { title: "Match speed", status: toggle_status(squad.is_matching_speed), unlocked: true },
        BattleMenuRow { title: "Chase enemies", status: toggle_status(squad.should_chase), unlocked: true },
        BattleMenuRow { title: "Squad color", status: &color_status, unlocked: true },
    ];
    let Some(action) = select_library_list(name, &actions, &mut 0, false)? else { return Ok(None); };
    let setting = match action {
        0 => {
            let entries = std::iter::once(None).chain(SHOOTING_STRATEGIES.iter().copied().map(Some))
                .collect::<Vec<_>>();
            let rows = entries.iter().map(|entry| BattleMenuRow {
                title: entry.unwrap_or("Use hull defaults"), status: "", unlocked: true,
            }).collect::<Vec<_>>();
            let mut selected = entries.iter().position(|&entry| entry == strategy).unwrap_or(0);
            select_library_list("Shooting Strategy", &rows, &mut selected, false)?
                .filter(|&choice| entries[choice] != strategy)
                .map(|choice| FreeplaySquadSetting::ShootingStrategy(entries[choice].map(str::to_owned)))
        }
        1..=3 => {
            let toggles: [(&str, Option<bool>, fn(Option<bool>) -> FreeplaySquadSetting); 3] = [
                ("Cease Fire", squad.cease_fire, FreeplaySquadSetting::CeaseFire),
                ("Match Speed", squad.is_matching_speed, FreeplaySquadSetting::MatchSpeed),
                ("Chase Enemies", squad.should_chase, FreeplaySquadSetting::Chase),
            ];
            let (heading, current, set) = toggles[action - 1];
            let values = [None, Some(true), Some(false)];
            let rows = ["Use hull defaults", "On", "Off"].map(|title| BattleMenuRow {
                title, status: "", unlocked: true,
            });
            let mut selected = values.iter().position(|&value| value == current).unwrap_or(0);
            select_library_list(heading, &rows, &mut selected, false)?
                .filter(|&choice| values[choice] != current)
                .map(|choice| set(values[choice]))
        }
        4 => {
            let rows = ["Use hull defaults", "Clear custom color", "Enter RGB color"].map(|title| BattleMenuRow {
                title, status: "", unlocked: true,
            });
            let mut selected = color.map_or(0, |value| if value.is_some() { 2 } else { 1 });
            let next = match select_library_list("Squad Color", &rows, &mut selected, false)? {
                Some(0) => Some(None),
                Some(1) => Some(Some(None)),
                Some(2) => enter_saved_squad_color(color.flatten().unwrap_or([0x75, 0xdb, 0xab]))?
                    .map(|rgb| Some(Some(rgb))),
                _ => None,
            };
            next.filter(|&next| next != color).map(|next| {
                let color = next.map(|rgb| {
                    let [r, g, b] = rgb.unwrap_or([0; 3]).map(|value| f32::from(value) / 255.0);
                    SourceColor { r, g, b, a: if rgb.is_some() { 1.0 } else { 0.0 } }
                });
                FreeplaySquadSetting::Color(color)
            })
        }
        _ => None,
    };
    Ok(setting)
}

fn choose_freeplay_formation(
    name: &str, squad: &SourceSquad, lost: &HashSet<i64>,
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<Option<Vec<super::OwnedFreeplayReserveSlot>>, Box<dyn Error>> {
    use bees_host::presentation::edit_freeplay_formation;

    let mut slots = squad.ships.iter().map(|ship| {
        if ship.fleet_id.is_none() { return Err(invalid("FreePlay formation slot has no hull ID")); }
        freeplay_formation_slot(ship, catalog, is_freeplay_casualty(ship, lost))
            .ok_or_else(|| invalid("FreePlay formation hull has no sprite size"))
    }).collect::<io::Result<Vec<_>>>()?;
    if !edit_freeplay_formation(name, &mut slots)? { return Ok(None); }
    let changed = squad.ships.iter().zip(slots).filter_map(|(ship, slot)| {
        let source_id = ship.fleet_id?;
        (ship.offset.unwrap_or_default().coordinates() != slot.offset)
            .then_some(super::OwnedFreeplayReserveSlot { source_id, offset: slot.offset })
    }).collect::<Vec<_>>();
    Ok(Some(changed))
}

fn apply_freeplay_formation(squad: &mut SourceSquad, slots: &[super::OwnedFreeplayReserveSlot]) -> io::Result<()> {
    let positions = squad.ships.iter().enumerate().filter_map(|(index, ship)|
        ship.fleet_id.map(|id| (id, index))).collect::<HashMap<_, _>>();
    let mut changes = HashMap::with_capacity(slots.len());
    for slot in slots {
        let [x, y] = slot.offset;
        let index = *positions.get(&slot.source_id)
            .ok_or_else(|| invalid("FreePlay formation references a hull outside its squad"))?;
        if [x, y].iter().any(|value| !(-4096.0..=4096.0).contains(value)) ||
            changes.insert(index, Point { x, y }).is_some()
        {
            return Err(invalid("invalid or duplicate FreePlay formation slot"));
        }
    }
    for (index, offset) in changes {
        squad.ships[index].offset = Some(offset);
    }
    Ok(())
}

fn freeplay_formation_slot(
    ship: &SourceShip, catalog: &bees_sim::ship_assets::ShipAssetCatalog, vacant: bool,
) -> Option<bees_host::presentation::FreeplayFormationSlot> {
    let ship_type = catalog.ships().iter().find(|kind| kind.name == ship.ship_type)?.ship_type;
    let footprint = catalog.sprite_size(ship_type)?;
    let hull = ship.fleet_id.map_or_else(|| ship.ship_type.clone(), |id| format!("{}  #{id}", ship.ship_type));
    Some(bees_host::presentation::FreeplayFormationSlot {
        hull, ship_type, offset: ship.offset.unwrap_or_default().coordinates(),
        footprint: [footprint.x, footprint.y], vacant,
    })
}

fn release_freeplay_hull(
    id: i64, name: &str, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<ExternalFleetShip> {
    let kind = catalog.ships().iter().find(|kind| kind.name == name)
        .ok_or_else(|| invalid("released FreePlay hull has an unknown class"))?;
    Ok(ExternalFleetShip { id, kind: kind.ship_type, dead: 0 })
}

fn freeplay_new_slot(
    squad: &SourceSquad, kind: u8, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<Point> {
    let mut right = 0.0_f32;
    for ship in &squad.ships {
        let kind = catalog.ships().iter().find(|kind| kind.name == ship.ship_type)
            .ok_or_else(|| invalid("existing FreePlay hull has an unknown class"))?;
        let size = catalog.sprite_size(kind.ship_type)
            .ok_or_else(|| invalid("existing FreePlay hull has no sprite size"))?;
        right = right.max(ship.offset.unwrap_or_default().x + size.x / 2.0);
    }
    let size = catalog.sprite_size(kind).ok_or_else(|| invalid("reserve hull has no sprite size"))?;
    Ok(Point { x: (right + size.x / 2.0 + 2.0).clamp(-4096.0, 4096.0), y: 0.0 })
}

fn freeplay_casualty_slot(squad: &SourceSquad, class: &str, lost: &HashSet<i64>) -> Option<i64> {
    squad.ships.iter().filter(|ship| ship.ship_type == class)
        .filter_map(|ship| ship.fleet_id).find(|id| lost.contains(id))
}

fn place_freeplay_hull(
    squad: &mut SourceSquad, id: i64, class: &str, placement: &FreeplayReservePlacement, lost: &HashSet<i64>,
) -> io::Result<usize> {
    if squad.ships.iter().any(|ship| ship.fleet_id == Some(id)) {
        return Err(invalid("FreePlay squad already contains this hull"));
    }
    match placement {
        FreeplayReservePlacement::ReplaceCasualty { lost_id } => {
            let vacancy = squad.ships.iter_mut().find(|ship|
                ship.fleet_id == Some(*lost_id) && lost.contains(lost_id) && ship.ship_type == class)
                .ok_or_else(|| invalid("FreePlay hull cannot fill that casualty slot"))?;
            vacancy.fleet_id = Some(id);
            Ok(1)
        }
        FreeplayReservePlacement::AddSlot { offset } => {
            if squad.ships.len() >= FREEPLAY_SQUAD_SIZE_LIMIT ||
                offset.coordinates().iter().any(|value| !(-4096.0..=4096.0).contains(value))
            {
                return Err(invalid("invalid new FreePlay squad slot"));
            }
            squad.ships.push(SourceShip { fleet_id: Some(id), ship_type: class.to_owned(), offset: Some(*offset) });
            Ok(0)
        }
    }
}

fn duplicate_freeplay_squad<'a>(
    template: &SourceSquad, reserves: impl Iterator<Item = &'a ExternalFleetShip>,
    squad_limit: usize, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Option<SourceSquad> {
    if !(1..=squad_limit).contains(&template.ships.len()) { return None; }
    let mut available = HashMap::<&str, VecDeque<i64>>::new();
    for ship in reserves {
        let kind = catalog.by_type(ship.kind)?;
        available.entry(&kind.name).or_default().push_back(ship.id);
    }
    let mut duplicate = template.clone();
    for ship in &mut duplicate.ships {
        ship.fleet_id = Some(available.get_mut(ship.ship_type.as_str())?.pop_front()?);
    }
    Some(duplicate)
}

fn reserve_squad_formation(
    side: usize, id: i64, name: String, reserves: &[&ExternalFleetShip],
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<SourceSquad> {
    let hulls = reserves.iter().map(|ship| {
        let kind = catalog.by_type(ship.kind).ok_or_else(|| invalid("unknown reserve hull class"))?;
        let size = catalog.sprite_size(ship.kind).ok_or_else(|| invalid("reserve hull has no sprite size"))?;
        Ok((*ship, &kind.name, size))
    }).collect::<io::Result<Vec<_>>>()?;
    let mut ships = Vec::with_capacity(hulls.len());
    let clearance = 2.0;
    let mut y = 0.0;
    for row in hulls.chunks(3) {
        let width = row.iter().map(|(_, _, size)| size.x + clearance).sum::<f32>() - clearance;
        let height = row.iter().map(|(_, _, size)| size.y).fold(0.0_f32, f32::max);
        let mut x = -width / 2.0;
        for (ship, class, size) in row {
            ships.push(SourceShip {
                fleet_id: Some(ship.id), ship_type: (*class).clone(),
                offset: Some(Point { x: x + size.x / 2.0, y: y - height / 2.0 }),
            });
            x += size.x + clearance;
        }
        y -= height + clearance;
    }
    let center_y = (y + clearance) / 2.0;
    for ship in &mut ships {
        if let Some(offset) = &mut ship.offset { offset.y -= center_y; }
    }
    Ok(SourceSquad {
        id: Some(id), name: Some(name), side: side as i32 + 1, ships,
        chosen_shooting_strategy: None, cease_fire: None, is_matching_speed: None,
        color: None, should_chase: None,
    })
}

fn is_freeplay_casualty(ship: &SourceShip, lost: &HashSet<i64>) -> bool {
    ship.fleet_id.is_some_and(|id| lost.contains(&id))
}

fn imported_squad_supply<'a>(
    mut ships: impl Iterator<Item = &'a SourceShip>, side: usize,
    sources: &super::OriginalGameSources, queen: Option<&Value>,
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Option<u64> {
    ships.try_fold(0_u64, |total, ship| {
        let kind = catalog.ships().iter().find(|kind| kind.name == ship.ship_type)?.ship_type;
        let unit = original_hull_supply(stock_deployable_hull(side, kind, sources, queen)?)?;
        total.checked_add(unit)
    }).filter(|&total| total != 0)
}

fn stock_deployable_hull<'a>(
    side: usize, kind: u8, sources: &'a super::OriginalGameSources, queen: Option<&'a Value>,
) -> Option<&'a Value> {
    if kind == 5 && sources.stock_carrier_squads.is_none() { return None; }
    if kind == 17 && side == 0 { return queen; }
    sources.ships[side].iter().find(|ship| ship["ship_type"] == kind)
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct StockStartingSettings {
    supply_capacity: [i32; 2],
    max_squad_size: Option<usize>,
    bee_starting_ships: Vec<BTreeMap<String, usize>>,
    human_starting_ships: Vec<BTreeMap<String, usize>>,
}

pub(super) struct StartingFleet {
    supply_capacity: i32,
    squads: Vec<SourceSquad>,
    tracking_baseline: Option<String>,
    fleet_inspection: Option<bees_host::fleet_inventory::NativeFleetCareerHistory>,
    created_squad_ids: Vec<i64>,
}

impl StockStartingSettings {
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let settings: Self = super::unity_library_progress::read_json(path, 128 * 1024)?;
        for entries in [&settings.bee_starting_ships, &settings.human_starting_ships] {
            let mut names = HashSet::new();
            let mut total = 0_usize;
            for (name, &count) in entries.iter().flatten() {
                if name.is_empty() || !names.insert(name) || count > 4096 {
                    return Err(invalid("invalid original FreePlay starting ship count"));
                }
                total = total.checked_add(count).ok_or_else(|| invalid("starting ship count overflow"))?;
            }
            if !(1..=4096).contains(&total) {
                return Err(invalid("original FreePlay needs 1–4096 starting ships per faction"));
            }
        }
        if settings.supply_capacity.iter().any(|&cap| cap <= 0) {
            return Err(invalid("original FreePlay supply capacity must be positive"));
        }
        if !(1..=FREEPLAY_SQUAD_SIZE_LIMIT).contains(&settings.squad_limit()) {
            return Err(invalid("invalid original FreePlay squad size limit"));
        }
        Ok(settings)
    }

    pub(super) fn squad_limit(&self) -> usize {
        self.max_squad_size.unwrap_or(LEGACY_FREEPLAY_SQUAD_SIZE)
    }

    fn seed_owned_fleet(
        &self, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<OwnedFreeplayFleet> {
        let mut reserve = Vec::new();
        for (side, entries) in [&self.bee_starting_ships, &self.human_starting_ships].into_iter().enumerate() {
            for (name, &count) in entries.iter().flatten() {
                if count == 0 { continue; }
                let kind = catalog.ships().iter().find(|ship| ship.name == *name)
                    .ok_or_else(|| invalid(format!("unknown original starting ship class {name:?}")))?.ship_type;
                if super::unity_fleet_progress::unity_faction(kind) != side as i32 + 1 {
                    return Err(invalid(format!("original starting ship {name:?} belongs to the other faction")));
                }
                for _ in 0..count {
                    reserve.push(ExternalFleetShip { id: reserve.len() as i64 + 1, kind, dead: 0 });
                }
            }
        }
        Ok(OwnedFreeplayFleet {
            schema_version: 1, squads: Vec::new(), reserve,
            unity_history: None, unity_vacancies: None, unity_unrecorded_losses: Vec::new(),
            native_supply: Some(self.supply_capacity), highest_saved_squad_id: 0,
            lost_hulls: HashSet::new(), retired_squads: BTreeMap::new(),
            reset_hulls: BTreeMap::new(), hull_names: BTreeMap::new(),
        })
    }

    pub(super) fn choose_fleet(
        &self, side: usize, supply_override: Option<i32>, sources: &super::OriginalGameSources,
        queen: Option<&Value>, catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Result<Option<StartingFleet>, Box<dyn Error>> {
        let cap = supply_override.unwrap_or_else(|| self.supply_capacity(side));
        let entries = if side == 0 { &self.bee_starting_ships } else { &self.human_starting_ships };
        let mut candidates = Vec::new();
        for (name, &inventory) in entries.iter().flatten().filter(|(_, count)| **count > 0) {
            let kind = catalog.ships().iter().find(|hull| hull.name == *name)
                .ok_or_else(|| invalid(format!("unknown original starting ship class {name:?}")))?
                .ship_type;
            if kind == 17 && queen.is_none() || kind == 5 && sources.stock_carrier_squads.is_none() {
                continue;
            }
            let hull = stock_deployable_hull(side, kind, sources, queen)
                .ok_or_else(|| invalid(format!("starting ship {name:?} has no original faction hull")))?;
            let unit = original_hull_supply(hull)
                .ok_or_else(|| invalid(format!("starting ship {name:?} has invalid supply value")))?;
            let (_, max_count) = generated_squad_size(kind)?;
            let max_count = max_count.min(self.squad_limit());
            let squad_limit = (cap as u64 / unit).min(max_count as u64) as usize;
            if squad_limit == 0 { continue; }
            let mut available = inventory;
            while available > 0 {
                let count = available.min(squad_limit);
                candidates.push((source_formation_squad(side as i32 + 1, kind, count, catalog)?,
                                 unit * count as u64));
                available -= count;
            }
        }
        pick_starting_fleet("Original starting fleet", candidates, Some(cap), catalog)
    }

    pub(super) fn supply_capacity(&self, side: usize) -> i32 {
        self.supply_capacity[side]
    }
}

fn pick_starting_fleet(
    title: &str, candidates: Vec<(SourceSquad, u64)>, cap: Option<i32>,
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> Result<Option<StartingFleet>, Box<dyn Error>> {
    use bees_host::presentation::{choose_freeplay_squads, FreeplaySquadRow};

    let cap_value = cap.map(|value| value as u64);
    let mut remaining = cap_value.unwrap_or(i32::MAX as u64);
    let mut deployed_ids = HashSet::new();
    let mut rows = candidates.iter().enumerate().map(|(index, (squad, cost))| {
        let deployed = *cost <= remaining &&
            squad.ships.iter().filter_map(|ship| ship.fleet_id).all(|id| !deployed_ids.contains(&id));
        if deployed {
            remaining -= *cost;
            deployed_ids.extend(squad.ships.iter().filter_map(|ship| ship.fleet_id));
        }
        let class = &squad.ships[0].ship_type;
        let name = squad.name.as_deref().filter(|name| !name.trim().is_empty())
            .map_or_else(|| format!("{class} squad"), str::to_owned);
        FreeplaySquadRow {
            item_id: index as i64 + 1, supply: *cost, deployed, required: false,
            label: format!("{name}  |  {} ships  |  {cost} TSV", squad.ships.len()),
        }
    }).collect::<Vec<_>>();
    if rows.is_empty() {
        return Err(invalid("this faction has no deployable original FreePlay squads").into());
    }
    let formations = candidates.iter().map(|(squad, _)| squad.ships.iter()
        .map(|ship| freeplay_formation_slot(ship, catalog, false))
        .collect::<Option<Vec<_>>>().unwrap_or_default()).collect::<Vec<_>>();
    let Some(picked) = choose_freeplay_squads(title, &mut rows, &formations, 0, cap_value, |ids| {
        let mut members = HashSet::new();
        for id in ids {
            for member in candidates[*id as usize - 1].0.ships.iter().filter_map(|ship| ship.fleet_id) {
                if !members.insert(member) {
                    return Err("Two selected squads contain the same FleetShip.".into());
                }
            }
        }
        Ok(())
    })? else { return Ok(None); };
    let selected = picked.into_iter().collect::<HashSet<_>>();
    let mut squads = Vec::with_capacity(selected.len());
    let mut supply = 0_u64;
    for (index, (squad, cost)) in candidates.into_iter().enumerate() {
        if selected.contains(&(index as i64 + 1)) {
            squads.push(squad);
            supply = supply.checked_add(cost).ok_or_else(|| invalid("selected fleet supply overflow"))?;
        }
    }
    let supply_capacity = cap.map_or_else(|| i32::try_from(supply), Ok)?;
    Ok(Some(StartingFleet {
        supply_capacity, squads, tracking_baseline: None, fleet_inspection: None, created_squad_ids: Vec::new(),
    }))
}

struct GeneratedFreeplay {
    seed: u64,
    opposition: FreeplayOpposition,
    starting_fleet: Option<StartingFleet>,
    setup: Option<FreeplaySetup>,
}

fn source_armed_class(kind: u8) -> bool {
    matches!(kind, 3 | 6 | 7 | 11 | 12 | 13 | 15 | 16 | 17 | 21)
}

fn generated_squad_size(kind: u8) -> io::Result<(usize, usize)> {
    Ok(match kind {
        2 | 5 | 10 | 11 | 17 | 20 => (1, 1),
        0 | 3 | 4 | 9 | 14 | 18 => (1, 3),
        12 | 13 | 21 => (2, 7),
        6 | 7 | 16 => (1, 5),
        15 | 22 => (4, 9),
        // The two ordinary Carrier-capable hulls use the original default
        // ten-ship formation. Free deck children still belong to their Carrier.
        8 | 19 => (10, 10),
        _ => return Err(invalid("unknown original random squad class")),
    })
}

fn generated_squad(
    side: i32, kind: u8, names: &bees_sim::ship_assets::ShipAssetCatalog,
    random: &mut RandomStream,
) -> io::Result<SourceSquad> {
    let (minimum, maximum) = generated_squad_size(kind)?;
    let count = if minimum == maximum { minimum }
        else { minimum + random.unity_next((maximum - minimum + 1) as u32) as usize };
    source_formation_squad(side, kind, count, names)
}

fn source_formation_squad(
    side: i32, kind: u8, count: usize, names: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<SourceSquad> {
    let name = &names.by_type(kind)
        .ok_or_else(|| invalid("original squad class is missing its hull name"))?.name;
    // ConfigData's GeneratedSquadFormationOffsets tables, expressed in
    // source ShipOffset units. Medium hulls use their own table at any count.
    let ships = (0..count).map(|slot| {
        let [x, y] = if matches!(kind, 6 | 7 | 16) {
            [(slot % 3) as f32 * 0.75 - 0.75,
             [0.75, -0.75, 2.25][slot / 3] * 0.6]
        } else if count <= 4 && matches!(kind, 0 | 2 | 3 | 4 | 5 | 9 | 10 | 11 | 17 | 20) {
            [if slot % 2 == 0 { -0.5 } else { 0.5 },
             if slot < 2 { 0.6 } else { -0.9 }]
        } else if count <= 4 {
            [if slot % 2 == 0 { -0.25 } else { 0.25 },
             if slot < 2 { 0.3 } else { -0.6 }]
        } else {
            [(slot % 3) as f32 * 0.5 - 0.5, [0.0, -0.6, 0.6, -1.2][slot / 3]]
        };
        SourceShip {
            fleet_id: None, ship_type: name.clone(), offset: Some(Point { x: x * 15.0, y: y * 15.0 }),
        }
    }).collect();
    Ok(SourceSquad {
        id: None, name: None, side, ships, chosen_shooting_strategy: None, cease_fire: None,
        is_matching_speed: None, color: None, should_chase: None,
    })
}

fn generate_opposition(
    seed: u64, count: usize, classes: OpponentClasses, available: &[u8],
    side: i32, obstacles: bool, donors: &[Value], catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<Vec<SourceSquad>> {
    let mut prototypes = HashMap::new();
    for donor in donors {
        collect_hull_templates(donor, side, &mut prototypes)?;
    }
    let mut palette = available.iter().copied()
        .filter(|&kind| prototypes.contains_key(&kind) && classes.includes(side, kind)).collect::<Vec<_>>();
    if palette.is_empty() || !(1..=16).contains(&count) {
        return Err(invalid("random FreePlay requires an original faction roster and 1–16 squads"));
    }
    let mut random = RandomStream::new(seed ^ 0xcae9_71f2_3a65_b013);
    if matches!(classes, OpponentClasses::OneRandomClass) {
        let selected = palette[random.unity_next(palette.len() as u32) as usize];
        palette = vec![selected];
    }
    let mut has_armed = false;
    let mut queens = 0;
    let mut squads = Vec::with_capacity(count);
    let mut eligible = Vec::with_capacity(palette.len());
    for index in 0..count {
        let allow_queen = palette.len() == 1 || (!obstacles && queens < 2);
        eligible.clear();
        eligible.extend(palette.iter().copied().filter(|&kind| kind != 17 || allow_queen));
        if index + 1 == count && !has_armed &&
            eligible.iter().any(|&kind| source_armed_class(kind))
        {
            eligible.retain(|&kind| source_armed_class(kind));
        }
        let kind = loop {
            let candidate = eligible[random.unity_next(eligible.len() as u32) as usize];
            if candidate != 17 || palette.len() == 1 || random.unity_next(4) == 3 {
                break candidate;
            }
        };
        queens += usize::from(kind == 17);
        has_armed |= source_armed_class(kind);
        squads.push(generated_squad(side, kind, catalog, &mut random)?);
    }
    Ok(squads)
}

fn owned_fleet_tracking(
    baseline: String, side: i32, plan: &RebuiltFleet<'_>, draft_ids: &[i64],
    catalog: &bees_sim::ship_assets::ShipAssetCatalog,
) -> io::Result<super::ImportedFreeplayTracking> {
    let ships = plan.matches.iter().flat_map(|squad| {
        squad.ships.iter().map(move |(battle_id, source)| Ok(super::ImportedFreeplayShip {
            source_id: source.fleet_id.ok_or_else(|| invalid("tracked FreePlay hull lacks its original ID"))?,
            battle_id: *battle_id,
            ship_type: catalog.ships().iter().find(|kind| kind.name == source.ship_type)
                .ok_or_else(|| invalid("tracked FreePlay hull lacks its original ship class"))?.ship_type,
            saved_squad_id: squad.saved.id,
        }))
    }).collect::<io::Result<Vec<_>>>()?;
    let created_squads = plan.matches.iter().filter_map(|entry| {
        let id = entry.saved.id.filter(|id| draft_ids.contains(id))?;
        Some((id, entry.saved))
    }).map(|(id, saved)| {
        let name = saved.name.clone().ok_or_else(|| invalid("reserve squad has no name"))?;
        let slots = saved.ships.iter().map(|ship| Ok(super::OwnedFreeplayReserveSlot {
            source_id: ship.fleet_id.ok_or_else(|| invalid("reserve hull is missing its owned identity"))?,
            offset: ship.offset.ok_or_else(|| invalid("reserve hull has no formation slot"))?.coordinates(),
        })).collect::<io::Result<Vec<_>>>()?;
        Ok(super::OwnedFreeplaySquadDraft { id, name, slots })
    }).collect::<io::Result<Vec<_>>>()?;
    Ok(super::ImportedFreeplayTracking {
        baseline, battle_nonce: None, side, ships, tracks_saved_squads: true, created_squads,
        inspection_sha256: None,
    })
}

pub(super) fn choose_owned_saved_deployment(
    draft: &SavedFreeplayVariant, name: &str, access: &super::FreeplayRosterAccess<'_>,
    preferred_side: Option<i32>,
) -> Result<Option<super::SavedFreeplaySelection>, Box<dyn Error>> {
    choose_owned_deployment(draft, OwnedDeploymentUse::SavedLevel(name), access, preferred_side)
}

pub(super) fn choose_owned_training_deployment(
    draft: &SavedFreeplayVariant, access: &super::FreeplayRosterAccess<'_>, side: i32,
) -> Result<Option<super::SavedFreeplaySelection>, Box<dyn Error>> {
    choose_owned_deployment(draft, OwnedDeploymentUse::Training, access, Some(side))
}

pub(super) fn choose_owned_freeplay_rematch(
    folder: &Path, draft: SavedFreeplayVariant, access: &super::FreeplayRosterAccess<'_>,
    owner: &super::ImportedFreeplayTracking,
) -> Result<super::SavedFreeplaySelection, Box<dyn Error>> {
    use super::SavedFreeplaySelection;

    // An abandoned attempt still owns the same deployment. Archive a fresh
    // copy so the restarted battle can settle under the existing identity.
    if owned_freeplay_result(folder, &owner.baseline)?.is_none() {
        return Ok(SavedFreeplaySelection::Variant(draft));
    }
    if let Some(selection) = choose_owned_deployment(&draft, OwnedDeploymentUse::Rematch, access, Some(owner.side))? {
        return Ok(selection);
    }
    bees_host::presentation::show_library_notice("FreePlay rematch unavailable", &[
        "The current owned fleet cannot deploy on this map.".to_owned(),
    ])?;
    Ok(SavedFreeplaySelection::Cancelled)
}

#[derive(Clone, Copy)]
enum OwnedDeploymentUse<'a> { SavedLevel(&'a str), Rematch, Training }

fn choose_owned_deployment(
    draft: &SavedFreeplayVariant, purpose: OwnedDeploymentUse<'_>, access: &super::FreeplayRosterAccess<'_>,
    preferred_side: Option<i32>,
) -> Result<Option<super::SavedFreeplaySelection>, Box<dyn Error>> {
    use bees_host::presentation::{select_library_list, BattleMenuRow};
    use super::SavedFreeplaySelection;

    let run: RunConfig = serde_json::from_value(draft.run.clone())?;
    if run.episodes_per_world != 1 { return Ok(None); }
    let level = &run.levels[0];
    let stage = load_frozen_freeplay_stage(&run, &draft.assets)?;
    let scene = parse_frozen_freeplay_scene(draft, level, &stage)?;
    if !super::allows_freeplay_faction_switch(level, &scene) { return Ok(None); }
    let authored = authored_freeplay_side(&scene)
        .ok_or_else(|| invalid("saved FreePlay level has no authored commander"))?;
    let side = preferred_side.or(level.freeplay_commander_side).unwrap_or(authored);
    let side_index = usize::try_from(side - 1).ok().filter(|&index| index < 2)
        .ok_or_else(|| invalid("saved FreePlay faction is invalid"))?;
    if !access.unlocked[side_index] { return Ok(None); }
    let catalog = stage.ship_catalog();
    let training = matches!(purpose, OwnedDeploymentUse::Training);
    let fleet = if training {
        OwnedFreeplayFleet::load_owned(access.save_root, catalog)?
    } else {
        OwnedFreeplayFleet::open_or_seed(access.save_root, access.starting, catalog)?
    };
    let Some(fleet) = fleet else { return Ok(None); };
    let (fleet, baseline, progress) = fleet.with_battle_progress(access.save_root, catalog)?;

    let map_cap = level.supply_capacity.filter(|cap| cap.player_side == side).map(|cap| cap.max_tsv);
    let account_cap = access.starting.map(|settings| settings.supply_capacity(side_index))
        .or_else(|| fleet.owned_supply(side_index)).map(|cap| cap as u64);
    let capacity = map_cap.or(account_cap);
    let replaceable = scene.freeplay_squad_pool(side, side != authored).into_iter()
        .flat_map(|squad| squad.members.iter().copied()).collect::<HashSet<_>>();
    let replaceable_supply = scene.entities.iter().filter_map(|entity| match entity {
        NativeAuthoredEntity::Ship(ship) if replaceable.contains(&ship.entity_id) &&
            !ship.vitals.is_dead() => u64::try_from(ship.vitals.max_tsv()).ok(),
        _ => None,
    }).fold(0_u64, u64::saturating_add);
    let fixed = starting_fleet_supply(&scene, side)?.saturating_sub(replaceable_supply);
    let available = capacity.map(|cap| i32::try_from(cap.saturating_sub(fixed)).unwrap_or(i32::MAX));
    if !fleet.has_deployable_fleet(side_index, available, access.stock, access.queen, catalog) {
        return Ok(None);
    }
    if let OwnedDeploymentUse::SavedLevel(name) = purpose {
        let rows = [
            BattleMenuRow { title: "Deploy current owned fleet", status: "  [Battle counts toward fleet records]", unlocked: true },
            BattleMenuRow { title: "Use frozen battle setup", status: "", unlocked: true },
        ];
        match select_library_list(name, &rows, &mut 0, false)? {
            Some(0) => {}
            Some(_) => return Ok(None),
            None => return Ok(Some(SavedFreeplaySelection::Cancelled)),
        }
    }
    let squad_limit = access.starting.map_or(LEGACY_FREEPLAY_SQUAD_SIZE, StockStartingSettings::squad_limit);
    let Some(fleet) = fleet.choose_fleet((!training).then_some((baseline, &progress)), side_index, available, squad_limit,
        access.stock, access.queen, catalog)?
        else { return Ok(Some(SavedFreeplaySelection::Cancelled)); };

    let started = std::time::Instant::now();
    let rebuilt = install_owned_saved_deployment(draft.clone(), run, &stage, &scene, side, authored,
        fleet, capacity, access.stock_hulls)?;
    println!("{}", json!({
        "kind": "native_owned_saved_freeplay_prepared", "side": side, "training": training,
        "setup_wall_seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(Some(SavedFreeplaySelection::Variant(rebuilt)))
}

fn install_owned_saved_deployment(
    mut draft: SavedFreeplayVariant, run: RunConfig, stage: &bees_host::scene_assets::NativeSceneAssets,
    scene: &NativePhysicalScene, side: i32, authored: i32,
    fleet: StartingFleet, capacity: Option<u64>, stock: &Value,
) -> Result<SavedFreeplayVariant, Box<dyn Error>> {
    use super::FreeplayFleetSlot;

    let mut level = run.levels.into_iter().next()
        .ok_or_else(|| invalid("owned FreePlay deployment has no Level"))?;
    let mut document: Value = serde_json::from_slice(draft.asset(&level.scene)?)?;
    let layout = level.native_layout.clone().unwrap_or_default();
    let plan = rebuild_fleet(&fleet.squads, side, &mut document, scene, stage, run.next_squad_item_id,
        &layout, std::slice::from_ref(stock), false)?;
    apply_saved_squad_settings(&mut document, &plan.matches)?;
    let groups = plan.matches.iter().map(|squad|
        squad.ships.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    ).collect::<Vec<_>>();
    draft.replace_asset(&level.scene, serde_json::to_vec(&document)?)?;
    let mut new_scene = place_freeplay_formations(&mut draft, &level, stage, &mut document, &groups)?;
    let replaced = if side == authored { FreeplayFleetSlot::Player } else { FreeplayFleetSlot::Opponent };
    match replaced {
        FreeplayFleetSlot::Player => level.freeplay_deployment = None,
        FreeplayFleetSlot::Opponent => level.freeplay_opponent_deployment = None,
    }
    draft.set_donor(replaced, None);
    let ai_owners = new_scene.source_squads.iter().filter(|squad| squad.side != side)
        .map(|squad| squad.item_id).collect::<HashSet<_>>();
    let mut repair = HashSet::new();
    level.scripted_queues.retain(|queue| {
        if plan.retired_squads.contains(&queue.squad_item_id) { return false; }
        let affected = super::freeplay_queue_references_omission(queue, &plan.retired_squads, &plan.retired_ships);
        if affected && ai_owners.contains(&queue.squad_item_id) {
            repair.insert(queue.squad_item_id);
            return false;
        }
        true
    });
    if level.scripted_queues.iter().any(|queue|
        super::freeplay_queue_references_omission(queue, &plan.retired_squads, &plan.retired_ships))
    {
        return Err(invalid("an authored order requires the saved fleet being replaced").into());
    }
    super::add_freeplay_ai_orders(&mut level.scripted_queues, &new_scene, &repair);
    level.freeplay_commander_side = (side != authored).then_some(side);
    let authored_orders = serde_json::to_value(&level.scripted_queues)?;
    let plans = [level.freeplay_deployment.as_ref(), level.freeplay_opponent_deployment.as_ref()];
    if plans.iter().any(|plan| plan.is_some()) {
        let removed = super::apply_freeplay_deployments(&level, &mut new_scene, stage, plans, |slot, side, plan|
            super::parse_freeplay_donor(draft.asset(Path::new(slot.asset().1))?, plan, side, stage)
                .map(std::borrow::Cow::Owned))?;
        level.scripted_queues.retain(|queue| !removed.contains(&queue.squad_item_id));
    }
    if let Some(commander) = super::effective_freeplay_commander(&level, &new_scene, plans[1]) {
        super::apply_freeplay_commander(&mut level, &mut new_scene, commander)?;
    }
    let expected = groups.iter().flatten().copied().collect::<HashSet<_>>();
    let deployed = new_scene.freeplay_deployable_squads(side).into_iter()
        .flat_map(|squad| squad.members.iter().copied()).collect::<HashSet<_>>();
    if !expected.is_subset(&deployed) {
        return Err(invalid("saved Level did not deploy the complete owned fleet").into());
    }
    let max_tsv = capacity.unwrap_or(starting_fleet_supply(&new_scene, side)?);
    let supply = SourceSupplyCapacity { player_side: side, max_tsv, basis: SupplyCapacityBasis::StartingFleet };
    validate_source_supply_capacity(&new_scene, supply)?;

    let output = draft.run["levels"][0].as_object_mut()
        .ok_or_else(|| invalid("saved FreePlay Level has no run document"))?;
    output.remove(replaced.field());
    output.remove("freeplay_commander_side");
    if side != authored {
        output.insert("freeplay_commander_side".to_owned(), json!(side));
    }
    output.insert("scripted_queues".to_owned(), authored_orders);
    output.insert("supply_capacity".to_owned(), serde_json::to_value(supply)?);
    let allocator = new_scene.source_squads.iter().map(|squad| squad.item_id)
        .max().unwrap_or(0).checked_add(1).filter(|&id| id < i64::MAX)
        .ok_or_else(|| invalid("replacement FreePlay squad IDs exhausted"))?;
    draft.run["next_squad_item_id"] = json!(plan.next_squad.max(allocator));
    draft.run["host_recovery_checkpoint"] = json!("native-host-checkpoint.json");
    if let Some(baseline) = fleet.tracking_baseline {
        let mut tracking = owned_fleet_tracking(baseline, side, &plan, &fleet.created_squad_ids, stage.ship_catalog())?;
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).map_err(|_| invalid("owned FreePlay deployment needs OS entropy"))?;
        tracking.battle_nonce = Some(u64::from_le_bytes(nonce));
        draft.run["imported_freeplay_fleet"] = serde_json::to_value(tracking)?;
        if let Some(history) = fleet.fleet_inspection.as_ref() {
            draft.attach_fleet_inspection(history)?;
        }
    } else {
        draft.detach_owned_fleet();
    }
    Ok(draft)
}

fn place_freeplay_formations(
    draft: &mut SavedFreeplayVariant, level: &super::LevelConfig,
    stage: &bees_host::scene_assets::NativeSceneAssets, document: &mut Value, groups: &[Vec<i64>],
) -> Result<NativePhysicalScene, Box<dyn Error>> {
    let scene = parse_frozen_freeplay_scene(draft, level, stage)?;
    let shifts = scene.fit_freeplay_formations(groups, stage)
        .map_err(|error| contextual("FreePlay formation placement", error))?;
    if shifts.is_empty() { return Ok(scene); }
    let ships = document["ships"].as_array_mut()
        .ok_or_else(|| invalid("saved FreePlay fleet has no physical hull list"))?;
    for ship in ships {
        if let Some(shift) = ship["entity_id"].as_i64().and_then(|id| shifts.get(&id)) {
            translate_ship(ship, [f64::from(shift.x), f64::from(shift.y)])?;
        }
    }
    let bytes = serde_json::to_vec(document)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(invalid("relocated FreePlay scene exceeds the portable replay size limit").into());
    }
    draft.replace_asset(&level.scene, bytes)?;
    println!("{}", json!({ "kind": "native_freeplay_formation_placement",
        "relocated_hulls": shifts.len(), "formations": groups.len() }));
    Ok(parse_frozen_freeplay_scene(draft, level, stage)?)
}

pub(super) fn prepare_generated_freeplay(
    player_side: i32, seed: u64, opposition: FreeplayOpposition,
    originals: OriginalSourceFiles<'_>, starting_fleet: Option<StartingFleet>,
    setup: Option<FreeplaySetup>,
) -> Result<SavedFreeplayVariant, Box<dyn Error>> {
    prepare_generated_freeplay_run(player_side, seed, opposition, originals, starting_fleet, setup, false, None)
}

const FISH_TANK_EPISODES: usize = 64;

pub(super) fn prepare_generated_fish_tank(
    seed: u64, stock: &super::OriginalGameSources,
    visible_ships: &[Option<Vec<u8>>; 2], queen: Option<&Value>,
    hivemind_network: &Value, hivemind_opponents: [u64; 2],
    originals: OriginalSourceFiles<'_>,
) -> Result<SavedFreeplayVariant, Box<dyn Error>> {
    const EPISODE_SEED_STEP: u64 = 0x9e37_79b9_7f4a_7c15;
    let started = std::time::Instant::now();
    let hivemind_initial_delay_seconds = fish_tank_initial_command_delay()?;
    let sources = FreeplaySources::load(None, &[], &[], originals)?;
    let mut variant = prepare_generated_fish_tank_episode(
        seed, stock, visible_ships, queen, hivemind_network, hivemind_opponents,
        hivemind_initial_delay_seconds, originals, &sources,
    )?;
    let mut episode_scenes = Vec::with_capacity(FISH_TANK_EPISODES - 1);
    let mut asteroid_timers = Vec::with_capacity(FISH_TANK_EPISODES - 1);
    for episode in 1..FISH_TANK_EPISODES {
        let episode_seed = seed.wrapping_add((episode as u64).wrapping_mul(EPISODE_SEED_STEP));
        let round = prepare_generated_fish_tank_episode(
            episode_seed, stock, visible_ships, queen, hivemind_network,
            hivemind_opponents, hivemind_initial_delay_seconds, originals, &sources,
        )?;
        let source_scene_path = PathBuf::from(round.run["levels"][0]["scene"].as_str()
            .ok_or_else(|| invalid("generated Fish Tank episode has no scene path"))?);
        let scene = round.assets.iter().find(|(path, _)| path == &source_scene_path)
            .ok_or_else(|| invalid("generated Fish Tank episode scene asset is missing"))?;
        let scene_path = PathBuf::from(format!(
            "fish-tank-episodes/episode-{episode:02}.scene.json",
        ));
        variant.assets.push((scene_path.clone(), scene.1.clone()));
        episode_scenes.push(scene_path);
        asteroid_timers.push(round.run["levels"][0]["collision_asteroid_timer"].clone());
    }
    variant.run["levels"][0]["fish_tank_episode_scenes"] = json!(episode_scenes);
    variant.run["levels"][0]["fish_tank_episode_collision_asteroid_timers"] =
        json!(asteroid_timers);
    println!("{}", json!({
        "kind": "native_fish_tank_episode_scenes_prepared",
        "episodes": FISH_TANK_EPISODES,
        "scene_prepare_wall_seconds": started.elapsed().as_secs_f64(),
    }));
    Ok(variant)
}

fn prepare_generated_fish_tank_episode(
    seed: u64, stock: &super::OriginalGameSources,
    visible_ships: &[Option<Vec<u8>>; 2], queen: Option<&Value>,
    hivemind_network: &Value, hivemind_opponents: [u64; 2],
    hivemind_initial_delay_seconds: i32,
    originals: OriginalSourceFiles<'_>, sources: &FreeplaySources,
) -> Result<SavedFreeplayVariant, Box<dyn Error>> {
    let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .map_err(|error| contextual("Fish Tank ship catalog", error))?;
    let count_range = fish_tank_squad_count_range()?;
    let mut random = RandomStream::new(seed ^ 0x6a09_e667_f3bc_c909);
    let count = count_range.0 + random.unity_next((count_range.1 - count_range.0 + 1) as u32) as usize;
    let mut rosters: [Vec<SourceSquad>; 2] = std::array::from_fn(|_| Vec::new());
    for side_index in 0..2 {
        let side = side_index as i32 + 1;
        let mut available = stock.ships[side_index].iter().filter_map(|hull| {
            u8::try_from(hull["ship_type"].as_u64()?).ok()
        }).filter(|kind| !matches!(kind, 1 | 17 | 23) &&
            (*kind != 5 || stock.stock_carrier_squads.is_some()) &&
            visible_ships[side_index].as_ref().is_none_or(|types| types.contains(kind)))
            .collect::<Vec<_>>();
        if side_index == 0 && queen.is_some() && visible_ships[0].as_ref()
            .is_none_or(|types| types.contains(&17))
        {
            available.push(17);
        }
        available.sort_unstable();
        available.dedup();
        rosters[side_index] = generate_opposition(
            seed ^ (side_index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
            count, OpponentClasses::Mixed, &available, side, false, &sources.donors, &catalog,
        )?;
    }
    let bee_supply = rosters[0].iter().flat_map(|squad| &squad.ships).try_fold(0_u64, |total, ship| {
        let kind = catalog.ships().iter().find(|entry| entry.name == ship.ship_type)
            .map(|entry| entry.ship_type).ok_or_else(|| invalid("Fish Tank hull class is missing"))?;
        let hull = if kind == 17 { queen } else { stock.ships[0].iter()
            .find(|hull| hull["ship_type"].as_u64() == Some(u64::from(kind))) };
        let supply = hull.and_then(original_hull_supply)
            .ok_or_else(|| invalid("Fish Tank hull has no original supply value"))?;
        total.checked_add(supply).ok_or_else(|| invalid("Fish Tank supply overflow"))
    })?;
    let starting_fleet = StartingFleet {
        supply_capacity: i32::try_from(bee_supply).map_err(|_| invalid("Fish Tank supply exceeds the native limit"))?,
        squads: std::mem::take(&mut rosters[0]), tracking_baseline: None,
        fleet_inspection: None, created_squad_ids: Vec::new(),
    };
    let setup = fish_tank_environment_setup(seed);
    let mut variant = prepare_generated_freeplay_run(
        1, seed, FreeplayOpposition::Saved(SavedOpposition(std::mem::take(&mut rosters[1]))),
        originals, Some(starting_fleet), Some(setup), false, Some(sources),
    )?;
    let scene_path = PathBuf::from(variant.run["levels"][0]["scene"].as_str()
        .ok_or_else(|| invalid("generated Fish Tank has no physical scene"))?);
    let scene_asset = variant.assets.iter_mut()
        .find(|(path, _)| path.as_path() == scene_path.as_path())
        .ok_or_else(|| invalid("generated Fish Tank scene asset is missing"))?;
    let mut scene: Value = serde_json::from_slice(&scene_asset.1)?;
    let mobility = {
        let ships = scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("generated Fish Tank scene has no ships"))?;
        for ship in ships.iter_mut() {
            ship["user_controlled"] = json!(false);
            set_ability_controller(ship, false)?;
        }
        ships.iter().filter_map(|ship| Some((
            ship["entity_id"].as_i64()?,
            ship["base_speed"].as_f64().is_some_and(|speed| speed > 0.0),
        ))).collect::<HashMap<_, _>>()
    };
    if scene["targeting_context"].is_object() {
        scene["targeting_context"]["has_player"] = json!(false);
    }
    for squad in scene["squads"].as_array_mut()
        .ok_or_else(|| invalid("generated Fish Tank scene has no squads"))?
    {
        squad["user_controlled"] = json!(false);
        squad["can_accept_input"] = json!(false);
        let side = squad["side"].as_u64()
            .and_then(|side| usize::try_from(side).ok())
            .filter(|&side| (1..=2).contains(&side))
            .map(|side| side - 1)
            .ok_or_else(|| invalid("Fish Tank squad has an invalid faction"))?;
        let members = squad["members"].as_array()
            .ok_or_else(|| invalid("Fish Tank squad has no physical roster"))?;
        let mobile = members.iter().filter_map(Value::as_i64)
            .any(|id| mobility.get(&id).copied().unwrap_or(false));
        squad["hivemind"] = json!({
            "opponent_id": hivemind_opponents[side],
            "hivemind_controlled": true,
            "immobile": !mobile,
        });
    }
    scene["activate_hivemind"] = json!(true);
    scene["hivemind_initial_command_delay_seconds"] = json!(hivemind_initial_delay_seconds);
    scene["level_name"] = json!("Fish Tank");
    scene_asset.1 = serde_json::to_vec(&scene)?;
    variant.run["episodes_per_world"] = json!(FISH_TANK_EPISODES);
    variant.run["fish_tank"] = json!(true);
    variant.run["run_id"] = json!("native-fish-tank");
    variant.run["hivemind"] = hivemind_network.clone();
    if let Some(level) = variant.run["levels"].as_array_mut()
        .and_then(|levels| levels.first_mut()).and_then(Value::as_object_mut)
    {
        level.remove("freeplay_commander_side");
    }
    variant.detach_owned_fleet();
    Ok(variant)
}

fn fish_tank_environment_setup(seed: u64) -> FreeplaySetup {
    let mut random = RandomStream::new(seed ^ 0x510e_527f_ade6_82d1);
    // Level.RandomizeOptions uses independent coin tosses for terrain and
    // collision asteroids in HiveMind training. AsteroidOption 1 and 2 both
    // occur, with the source's extra coin selecting doubled spawn frequency.
    let static_obstacles = random.unity_next(2) == 0;
    let asteroids = random.unity_next(2) == 0;
    let asteroid_option = if !asteroids { 0 }
        else if random.unity_next(2) == 0 { 1 } else { 2 };
    let mining = !static_obstacles && !asteroids && random.unity_next(2) == 0;
    FreeplaySetup {
        map_index: -1,
        terrain: if static_obstacles { "" } else { "No" },
        minimum_map_size: 0,
        asteroid_option,
        // Fish Tank disables the user controller, so Unity never enables fog.
        fog_of_war: 0,
        mining: i32::from(mining),
        supply: None,
    }
}

fn fish_tank_squad_count_range() -> io::Result<(usize, usize)> {
    if fish_tank_scene_integer_property("UseFullyRandomSquads")? != 1 {
        return Err(invalid("Fish Tank source scene does not enable random squads"));
    }
    let minimum = usize::try_from(fish_tank_scene_integer_property("GeneratedSquadCountMinimum")?)
        .map_err(|_| invalid("invalid Hivemind Training squad minimum"))?;
    let maximum = usize::try_from(fish_tank_scene_integer_property("GeneratedSquadCountOverride")?)
        .map_err(|_| invalid("invalid Hivemind Training squad maximum"))?;
    if minimum == 0 || maximum < minimum || maximum > 16 {
        return Err(invalid("invalid Fish Tank squad count range"));
    }
    Ok((minimum, maximum))
}

fn fish_tank_initial_command_delay() -> io::Result<i32> {
    let delay = fish_tank_scene_integer_property("InitialCommandDelay")?;
    if delay < 0 { return Err(invalid("invalid Fish Tank HiveMind delay")); }
    Ok(delay)
}

fn fish_tank_scene_integer_property(property: &str) -> io::Result<i32> {
    let scene = include_str!("../../../../Scenes/Hivemind Training.unity");
    let marker = format!("propertyPath: {property}\n      value: ");
    scene.split_once(&marker).and_then(|(_, tail)| tail.lines().next())
        .ok_or_else(|| invalid("Hivemind Training scene is missing a required setting"))?
        .parse().map_err(|_| invalid("invalid Hivemind Training setting"))
}

fn prepare_generated_freeplay_run(
    player_side: i32, seed: u64, opposition: FreeplayOpposition,
    originals: OriginalSourceFiles<'_>, starting_fleet: Option<StartingFleet>,
    setup: Option<FreeplaySetup>, practice: bool,
    prepared_sources: Option<&FreeplaySources>,
) -> Result<SavedFreeplayVariant, Box<dyn Error>> {
    let side = 3 - player_side;
    let (name, run_id, prepared_kind) = match (practice, setup.is_some()) {
        (true, _) => ("Squad Practice", "native-squad-practice", "native_squad_practice_prepared"),
        (false, true) => ("Custom FreePlay", "native-custom-freeplay", "native_custom_freeplay_prepared"),
        (false, false) => ("Random FreePlay", "native-random-freeplay", "native_random_freeplay_prepared"),
    };
    let settings = setup.unwrap_or_default();
    let mut map_index = settings.map_index;
    if map_index == -1 && settings.minimum_map_size != 0 {
        let candidates = source_maps()?.iter().enumerate()
            .filter(|(_, map)| map.half_extents[0] * 2.0 >= settings.minimum_map_size as f32)
            .map(|(index, _)| index as i32).collect::<Vec<_>>();
        if candidates.is_empty() { return Err(invalid("no original planet fits the selected terrain").into()); }
        let mut selector = environment_random(seed);
        map_index = candidates[selector.unity_next(candidates.len() as u32) as usize];
    }
    let level = SourceLevel {
        id: i64::from_le_bytes(seed.to_le_bytes()), side,
        name: name.into(), map_index,
        obstacles: Some(settings.terrain.into()), obstacle_map_index: None, obstacle_list: Vec::new(),
        asteroid_option: settings.asteroid_option, fog_of_war: settings.fog_of_war,
        mining: settings.mining, supply_capacity: 1,
        enemy_reinforcements_option: 0, enemy_reinforcement_delay: 0,
        enemy_reinforcements: Vec::new(),
        has_squad_action_box: None,
        enemy_squads: Vec::new(), enemy_existing_squads: Vec::new(),
        user_starting_position: Point::default(), ai_starting_position: Point::default(),
    };
    let copied_opposition = matches!(&opposition, FreeplayOpposition::Saved(_));
    let options = GeneratedFreeplay { seed, opposition, starting_fleet, setup };
    let started = std::time::Instant::now();
    let loaded_sources = if prepared_sources.is_none() {
        Some(FreeplaySources::load(None, &[], &[], originals)?)
    } else { None };
    let sources = prepared_sources.or(loaded_sources.as_ref())
        .expect("generated FreePlay source catalog is initialized");
    let (mut variant, mut report) = prepare_freeplay(
        level, None, false, None, None, sources, originals.starting_settings, Some(options),
    )?;
    report["kind"] = json!(prepared_kind);
    report["seed"] = json!(seed);
    report["opposition_source"] = json!(if copied_opposition { "saved_squad_copies" } else { "generated" });
    report["prepare_wall_seconds"] = json!(started.elapsed().as_secs_f64());
    println!("{report}");
    variant.run["run_id"] = json!(run_id);
    variant.run["host_recovery_checkpoint"] = if practice { Value::Null }
        else { json!("native-host-checkpoint.json") };
    Ok(variant)
}

/// Physical inputs common to every level in an import. The donor order
/// still determines which authentic hull template is used for a class.
#[derive(Default)]
struct FreeplaySources {
    donors: Vec<Value>,
    explicit_donor_sides: Vec<[i32; 2]>,
    collision_rows: Option<[u32; 32]>,
    original_campaign_map_indices: HashMap<i64, i32>,
    campaign_donor_count: usize,
    stock_hull_count: usize,
}

impl FreeplaySources {
    fn load(
        template: Option<&Path>, hull_sources: &[PathBuf],
        campaign_catalogs: &[PathBuf], originals: OriginalSourceFiles<'_>,
    ) -> Result<Self, Box<dyn Error>> {
        if template.is_some() && originals.collision_matrix.is_some() {
            return Err(invalid("choose either the template's collision rules or --collision-matrix").into());
        }
        let campaign = CampaignSources::load(campaign_catalogs,
            template.is_none() && originals.collision_matrix.is_none())?;
        let collision_rows = originals.collision_matrix.map(original_collision_matrix).transpose()?
            .or(campaign.collision_rows);
        let mut donors = Vec::new();
        let mut explicit_donor_sides = Vec::new();
        for path in hull_sources {
            let root = path.parent().ok_or_else(|| invalid("native hull source has no asset directory"))?;
            let run: RunConfig = super::unity_library_progress::read_json(path, 1024 * 1024)?;
            if !can_archive_named_freeplay_level(&run) {
                return Err(invalid("FreePlay hull sources need a standalone authored native run").into());
            }
            let donor: Value = super::unity_library_progress::read_json(
                &resolve(root, &run.levels[0].scene), 4 * 1024 * 1024,
            )?;
            if donor["native_game_schema"] != 1 || !donor["policy_episode"].is_null() ||
                donor["activate_hivemind"] == true
            {
                return Err(invalid("FreePlay hull sources must be ordinary native game scenes").into());
            }
            let source_json = serde_json::to_string(&donor)?;
            let stage = super::load_run_stage_assets(&run, root)?;
            let verified = NativePhysicalScene::parse_scene_with_assets(&source_json, &stage)
                .map_err(|error| contextual("authored FreePlay hull source", error))?;
            explicit_donor_sides.push(verified.gameplay_sides());
            donors.push(donor);
        }
        let campaign_donor_count = campaign.donors.len();
        let original_campaign_map_indices = campaign.original_campaign_map_indices;
        donors.extend(campaign.donors);
        let stock = originals.configuration.map(stock_hulls).transpose()?;
        let stock_hull_count = stock.as_ref().and_then(|stock| stock["ships"].as_array())
            .map_or(0, |ships| ships.iter().filter_map(|ship| ship["ship_type"].as_u64())
                .collect::<HashSet<_>>().len());
        donors.extend(stock);
        Ok(Self {
            donors, explicit_donor_sides, collision_rows,
            original_campaign_map_indices, campaign_donor_count, stock_hull_count,
        })
    }
}

pub(super) struct FreeplayImportReport {
    pub(super) created: usize,
    pub(super) unchanged: usize,
    pub(super) failed: usize,
    pub(super) first_failure: Option<String>,
}

pub(super) fn import(
    source: &Path, level_id: Option<i64>, template: Option<&Path>, save_root: &Path,
    keep_template_obstacles: bool, external: Option<FleetFiles<'_>>, player: Option<PlayerDeployment<'_>>,
    hull_sources: &[PathBuf], campaign_catalogs: &[PathBuf], originals: OriginalSourceFiles<'_>,
) -> Result<FreeplayImportReport, Box<dyn Error>> {
    let library: SourceLibrary = super::unity_library_progress::read_json(source, 16 * 1024 * 1024)?;
    let mut counts = HashMap::new();
    for record in &library.levels {
        if let Some(id) = record["Id"].as_i64() { *counts.entry(id).or_insert(0) += 1; }
    }
    if level_id.is_some_and(|id| !counts.contains_key(&id)) {
        return Err(invalid("Unity saved level ID was not found").into());
    }
    let started = std::time::Instant::now();
    let sources = if library.levels.is_empty() { FreeplaySources::default() }
        else { FreeplaySources::load(template, hull_sources, campaign_catalogs, originals)? };
    let source_prepare_wall_seconds = started.elapsed().as_secs_f64();
    let import_one = |record: Value| -> Result<(String, SavedFreeplayVariant, Value), Box<dyn Error>> {
        let mut level: SourceLevel = serde_json::from_value(record)?;
        if counts.get(&level.id) != Some(&1) {
            return Err(invalid("duplicate Unity saved level ID").into());
        }
        let source_level_id = level.id;
        let database_map_index = level.map_index;
        if let Some(&canonical_map_index) =
            sources.original_campaign_map_indices.get(&level.id)
        {
            level.map_index = canonical_map_index;
        }
        let name = level.name.clone();
        let (variant, mut report) = prepare_freeplay(
            level, template, keep_template_obstacles, external, player, &sources,
            originals.starting_settings, None,
        )?;
        if let Some(&canonical_map_index) =
            sources.original_campaign_map_indices.get(&source_level_id)
        {
            if database_map_index != canonical_map_index {
                report["source_campaign_map_index_correction"] = json!({
                    "database_map_index": database_map_index,
                    "catalog_map_index": canonical_map_index,
                });
            }
        }
        Ok((name, variant, report))
    };
    if let Some(id) = level_id {
        let record = library.levels.into_iter().find(|record| record["Id"].as_i64() == Some(id))
            .ok_or_else(|| invalid("Unity saved level ID was not found"))?;
        let (name, variant, mut report) = import_one(record)?;
        report["kind"] = json!("native_unity_freeplay_imported");
        report["source_prepare_wall_seconds"] = json!(source_prepare_wall_seconds);
        report["manifest"] = json!(publish_portable_freeplay(save_root, &name, variant)?);
        println!("{report}");
        return Ok(FreeplayImportReport { created: 1, unchanged: 0, failed: 0, first_failure: None });
    }

    // Hold the same writer across a bulk retry, so two importers cannot
    // both publish an identical level before observing its committed save.
    let _writer = super::battle_catalog::CampaignWriterLease::acquire(&save_root.join("saved-levels"))?;
    let mut imported = super::find_imported_freeplay_levels(save_root)?;
    let (mut created, mut unchanged, mut failed) = (0, 0, 0);
    let mut first_failure = None;
    for (index, record) in library.levels.into_iter().enumerate() {
        let id = record["Id"].as_i64();
        match import_one(record).and_then(|(name, variant, mut report)| {
            let fingerprint = super::freeplay_import_fingerprint(&name, &variant)?;
            if imported.contains(&fingerprint) { return Ok(false); }
            let path = super::publish_imported_portable_freeplay(save_root, &name, variant, &fingerprint)?;
            imported.insert(fingerprint);
            report["kind"] = json!("native_unity_freeplay_imported");
            report["manifest"] = json!(path);
            println!("{report}");
            Ok(true)
        }) {
            Ok(true) => created += 1,
            Ok(false) => unchanged += 1,
            Err(error) => {
                failed += 1;
                eprintln!("Could not import Unity FreePlay row {} (ID {id:?}): {error}", index + 1);
                first_failure.get_or_insert_with(|| format!("Level {}: {error}", index + 1));
            }
        }
    }
    println!("{}", json!({
        "kind": "native_unity_freeplay_library_import", "created": created,
        "unchanged": unchanged, "failed": failed, "wall_seconds": started.elapsed().as_secs_f64(),
        "source_prepare_wall_seconds": source_prepare_wall_seconds,
    }));
    Ok(FreeplayImportReport { created, unchanged, failed, first_failure })
}

fn prepare_freeplay(
    mut level: SourceLevel, template: Option<&Path>, keep_template_obstacles: bool,
    external: Option<FleetFiles<'_>>, player: Option<PlayerDeployment<'_>>,
    sources: &FreeplaySources, starting_settings: Option<&StockStartingSettings>,
    generated: Option<GeneratedFreeplay>,
) -> Result<(SavedFreeplayVariant, Value), Box<dyn Error>> {
    if !super::valid_freeplay_level_name(&level.name) || !matches!(level.side, 1 | 2) ||
        level.obstacle_list.len() > 4096 || (level.supply_capacity <= 0 && level.supply_capacity != -1)
    {
        return Err(invalid("invalid Unity FreePlay name, faction, obstacle count or supply-capacity value").into());
    }

    let builtin = template.is_none();
    let player_side = 3 - level.side;
    let (mut document, mut scene_json, source_root) = if let Some(template) = template {
        let template = template.canonicalize()?;
        let root = template.parent().ok_or_else(|| invalid("native template has no asset directory"))?;
        let document: Value = super::unity_library_progress::read_json(&template, 1024 * 1024)?;
        let run: RunConfig = serde_json::from_value(document.clone())?;
        let level = run.levels.first().ok_or_else(|| invalid("native template has no authored Level"))?;
        let scene: Value = super::unity_library_progress::read_json(
            &resolve(root, &level.scene), 4 * 1024 * 1024,
        )?;
        (document, scene, Some(root.to_owned()))
    } else {
        if keep_template_obstacles {
            return Err(invalid("retaining template obstacles requires --template").into());
        }
        let rows = sources.collision_rows.ok_or_else(|| invalid("FreePlay import requires --template, --campaign-catalog or --collision-matrix"))?;
        let (run, scene) = built_in_stage(player_side, rows, level.id)?;
        (run, scene, None)
    };
    let config: RunConfig = serde_json::from_value(document.clone())?;
    if !can_archive_named_freeplay_level(&config) || config.episodes_per_world != 1 ||
        uses_fish_tank_score(&config) || config.levels[0].freeplay_deployment.is_some() ||
        config.levels[0].freeplay_opponent_deployment.is_some() ||
        config.levels[0].freeplay_commander_side.is_some()
    {
        return Err(invalid("Unity FreePlay needs a standalone authored native Stage template").into());
    }

    let physical = &config.levels[0];
    let used_faction_supply_default = level.supply_capacity == -1;
    if used_faction_supply_default {
        level.supply_capacity = starting_settings
            .map(|settings| settings.supply_capacity((player_side - 1) as usize))
            .or_else(|| physical.supply_capacity
                .filter(|capacity| capacity.player_side == player_side)
                .and_then(|capacity| i32::try_from(capacity.max_tsv).ok().filter(|&cap| cap > 0)))
            .ok_or_else(|| invalid("Unity Level uses its faction supply default; provide --starting-settings"))?;
    }
    if scene_json["native_game_schema"] != 1 {
        return Err(invalid("Unity FreePlay import requires a native game scene").into());
    }
    let mut assets = vec![(physical.scene.clone(), serde_json::to_vec(&scene_json)?)];
    if let Some(root) = source_root.as_deref() {
        for path in [&config.collision_matrix, &config.stage_palette].into_iter().flatten() {
            assets.push((path.clone(), fs::read(resolve(root, path))?));
        }
    }
    let stage = load_frozen_freeplay_stage(&config, &assets)?;
    let draft = SavedFreeplayVariant { run: document.clone(), assets };
    let mut scene = parse_frozen_freeplay_scene(&draft, physical, &stage)?;
    if !super::allows_freeplay_faction_switch(physical, &scene) ||
        authored_freeplay_side(&scene) != Some(3 - level.side)
    {
        return Err(invalid("the native template must be an elimination battle with the saved player faction").into());
    }
    // Resolve Unity's unset environment options once so every copy of the
    // archived setup and every replay uses the same physical environment.
    let seed = physical.seed.unwrap_or_else(|| u64::from_le_bytes(level.id.to_le_bytes()));
    let mut environment_random = environment_random(seed);
    let source_map = level.map(&mut environment_random)?;
    let backdrop = source_map.backdrop;
    if sources.explicit_donor_sides.iter().any(|&sides| sides != scene.gameplay_sides()) {
        return Err(invalid("FreePlay hull source uses different faction IDs").into());
    }
    let donors = sources.donors.as_slice();
    let has_authored_enemy_reserve_roster = !level.enemy_reinforcements.is_empty();
    let has_embedded_fleet_ids = level.enemy_squads.iter()
        .chain(level.enemy_reinforcements.iter()
            .filter(|_| level.enemy_reinforcements_option == 1))
        .flat_map(|squad| &squad.ships)
        .any(|ship| ship.fleet_id.is_some_and(|id| id >= 0));
    let filtered_inline_losses = if has_embedded_fleet_ids {
        let files = external.ok_or_else(|| invalid(
            "embedded Unity opponent FleetIds require --enemy-squads and --enemy-fleet",
        ))?;
        let fleet = read_original_fleet(files.fleet, stage.ship_catalog())?;
        let mut filtered = filter_embedded_fleet_losses(
            &mut level.enemy_squads, &fleet, stage.ship_catalog(),
        )?;
        if level.enemy_reinforcements_option == 1 {
            filtered += filter_embedded_fleet_losses(
                &mut level.enemy_reinforcements, &fleet, stage.ship_catalog(),
            )?;
        }
        filtered
    } else {
        0
    };
    let external_squads = if level.enemy_existing_squads.is_empty() {
        0
    } else {
        let files = external.ok_or_else(|| invalid(
            "saved Unity opponents reference external IDs and require --enemy-squads and --enemy-fleet",
        ))?;
        resolve_saved_squads(&mut level.enemy_squads, &level.enemy_existing_squads,
            level.side, files, stage.ship_catalog())?
    };
    let initial_enemy_squad_count = level.enemy_squads.len();
    // Unity's LevelConstructor adds these squads to the enemy override roster
    // only when reinforcement mode is enabled. Keep them in the physical
    // source roster so the native Level can stage them through its normal
    // timed reinforcement scheduler rather than deploying them at time zero.
    let reserve_roster = if has_authored_enemy_reserve_roster {
        &level.enemy_reinforcements
    } else {
        &level.enemy_squads
    };
    let active_reinforcements = level.enemy_reinforcements_option == 1 &&
        !reserve_roster.is_empty();
    if active_reinforcements {
        // Unity uses the initial enemy roster as the reinforcement roster
        // when the option is enabled without an explicitly saved reserve.
        let reinforcements = if has_authored_enemy_reserve_roster {
            level.enemy_reinforcements.clone()
        } else {
            level.enemy_squads.clone()
        };
        if reinforcements.iter().any(|squad|
            squad.side != level.side || squad.ships.is_empty())
        {
            return Err(invalid("Unity enemy reinforcements must be nonempty squads of the saved enemy faction").into());
        }
        level.enemy_squads.extend(reinforcements);
    }
    let mut player_squads = player.map(|selection| {
        let mut squads = Vec::new();
        resolve_saved_squads(&mut squads, selection.squad_ids, player_side,
            selection.files, stage.ship_catalog())?;
        if squads.is_empty() {
            return Err(invalid("selected Unity player squads contain no living ships").into());
        }
        Ok::<_, Box<dyn Error>>(squads)
    }).transpose()?;
    let mut layout = physical.native_layout.clone().unwrap_or_default();
    let mut environment = stock_environment()?;
    let scaled_boxes = matches!(level.terrain()?, Terrain::ScaledBoxes);
    let terrain = level.terrain()?;
    let named = if let Terrain::Named(name) = &terrain {
        if keep_template_obstacles { None } else {
            Some(find_named_layout(&name, &mut environment.layouts)?)
        }
    } else { None };
    let named_obstacle_count = named.as_ref().map_or(0, |terrain| terrain.walls.len());
    let fire_tank_count = named.as_ref().map_or(0, |terrain| terrain.fire_tanks.len());
    let randomize_terrain = matches!(terrain, Terrain::Random) && !keep_template_obstacles;
    let replace_terrain = matches!(terrain, Terrain::None | Terrain::ScaledBoxes) ||
        named.is_some() || randomize_terrain;
    if replace_terrain {
        // A second layout can refer to static IDs in the scene's original layout.
        if physical.native_layout.is_some() {
            return Err(invalid("replacement obstacles need a template with its geometry in the scene").into());
        }
        for entity in &scene.entities {
            match entity {
                NativeAuthoredEntity::BoxObstacle { entity_id, obstacle_kind, .. }
                    if *obstacle_kind == ObstacleKind::StaticObstacle =>
                    layout.remove_static_ids.push(*entity_id),
                NativeAuthoredEntity::StaticGeometryObstacle { entity_id, obstacle_kind, .. }
                    if *obstacle_kind == ObstacleKind::StaticObstacle =>
                    layout.remove_static_ids.push(*entity_id),
                NativeAuthoredEntity::MapObject { object, .. } =>
                    layout.remove_map_object_ids.push(object.entity_id),
                _ => {}
            }
        }
    }

    scene_json["level_name"] = json!(level.name);
    scene_json["map_background"] = json!(backdrop);
    scene_json["music_location"] = json!(backdrop.freeplay_music());
    if replace_terrain {
        scene_json["randomize_static_obstacles"] = json!(randomize_terrain);
    }
    let has_static_terrain = !matches!(terrain, Terrain::None);
    let asteroid_option = match level.asteroid_option {
        -1 => i32::from(random_collision_asteroids(&mut environment_random, has_static_terrain)),
        option @ 0..=3 => option,
        _ => return Err(invalid("unknown Unity collision asteroid option").into()),
    };
    let asteroids = asteroid_option > 0;
    let fog = stage_switch(level.fog_of_war, || random_fog(&mut environment_random))?;
    let mining = stage_switch(level.mining, ||
        random_mining(&mut environment_random, has_static_terrain || asteroids))?;
    scene_json["activate_fog_of_war"] = json!(fog);
    scene_json["activate_mining"] = json!(mining);
    if !mining { scene_json["mining_asteroids"] = json!([]); }
    let randomize_mining = mining && scene_json["mining_asteroids"].as_array().is_none_or(Vec::is_empty);
    scene_json["randomize_mining_asteroids"] = json!(randomize_mining);
    // Preserve a source-authored count range when random mining remains
    // enabled; otherwise make Unity's Level.Reset default explicit. A range
    // must not survive after selecting fixed, authored resource positions.
    if randomize_mining {
        if !scene_json["mining_asteroid_spawn_count_range"].is_array() {
            scene_json["mining_asteroid_spawn_count_range"] = json!([1, 5]);
        }
    } else {
        scene_json["mining_asteroid_spawn_count_range"] = Value::Null;
    }
    scene_json["activate_collision_asteroids"] = json!(asteroids);
    scene_json["full_collision_asteroids"] = json!([]);
    scene_json["initial_random_full_asteroids"] = json!(0);
    document["levels"][0]["initial_full_asteroids"] = json!(0);
    document["levels"][0]["unity_asteroid_option"] = json!(asteroid_option);
    let source_asteroids = asteroids.then_some(&environment.collision_asteroids);
    if let Some(source) = source_asteroids {
        let timer = source.timer(asteroid_option);
        if !timer.valid() {
            return Err(invalid("invalid source FreePlay asteroid cadence").into());
        }
        document["levels"][0]["collision_asteroid_timer"] = serde_json::to_value(timer)?;
        document["fragment_spawn"]["asteroid_max_speed_exclusive"] = json!(source.max_speed_exclusive);
        document["fragment_spawn"]["training_health_ratio"] = Value::Null;
        if config.native_stage.is_some() {
            document["native_stage"]["asteroid_prefab_numbers"] = json!(source.prefab_numbers);
            document["native_stage"]["shard_prefab_numbers"] = json!(source.shard_prefab_numbers);
            document["native_stage"]["piece_prefab_numbers"] = json!(source.piece_prefab_numbers);
        }
    } else {
        document["levels"][0]["collision_asteroid_timer"] = Value::Null;
    }
    let fit_generated_formations = generated.as_ref().is_some_and(|options|
        options.setup.is_some() || matches!(&options.opposition, FreeplayOpposition::Saved(_)));
    let mut tracking_baseline = None;
    let mut fleet_inspection = None;
    let mut created_squad_ids = Vec::new();
    if let Some(mut options) = generated {
        let catalog = stage.ship_catalog();
        level.enemy_squads = match options.opposition {
            FreeplayOpposition::Saved(SavedOpposition(squads)) => squads,
            FreeplayOpposition::Generated { count, classes, available } => generate_opposition(
                options.seed, count, classes, &available, level.side, asteroids || has_static_terrain,
                donors, catalog,
            )?,
        };
        if let Some(starting) = options.starting_fleet.take() {
            level.supply_capacity = starting.supply_capacity;
            tracking_baseline = starting.tracking_baseline;
            fleet_inspection = starting.fleet_inspection;
            created_squad_ids = starting.created_squad_ids;
            player_squads = Some(starting.squads);
        } else if let Some(cap) = options.setup.and_then(|setup| setup.supply) {
            level.supply_capacity = cap;
            player_squads = Some(vec![default_player_squad(donors, catalog, player_side, cap)?]);
        } else {
            let mut player_random = RandomStream::new(options.seed ^ 0x6758_50ae_66ae_bdc3);
            let starter = if player_side == 1 { 21 } else { 13 };
            // Size the native starter fleet to the generated battle. It uses
            // original homogeneous squad sizes and can be replaced in the roster menu.
            let fleet = (0..level.enemy_squads.len().min(12)).map(|_| generated_squad(
                player_side, starter, catalog, &mut player_random,
            )).collect::<io::Result<Vec<_>>>()?;
            let mut prototypes = HashMap::new();
            for donor in donors {
                collect_hull_templates(donor, player_side, &mut prototypes)?;
            }
            let value = prototypes.get(&starter).and_then(|hull| hull.ship["max_tsv"].as_i64())
                .and_then(|tsv| i32::try_from(tsv).ok()).filter(|&tsv| tsv > 0)
                .ok_or_else(|| invalid("the random FreePlay starter is missing its original supply value"))?;
            level.supply_capacity = value.checked_mul(fleet.iter().map(|squad| squad.ships.len() as i32).sum())
                .ok_or_else(|| invalid("random FreePlay supply capacity overflow"))?;
            player_squads = Some(fleet);
        }
    } else if builtin && player_squads.is_none() {
        player_squads = Some(vec![default_player_squad(
            donors, stage.ship_catalog(), player_side, level.supply_capacity,
        )?]);
    }
    if level.enemy_squads.is_empty() {
        return Err(invalid("saved Unity opposition needs at least one living squad").into());
    }
    source_map.apply(&mut scene_json, &mut document);
    scene.bounds = source_map.bounds();
    layout.add_map_borders.clear();
    move_fleet(&mut scene_json, &scene, player_side,
        level.user_starting_position.nonzero_coordinates().unwrap_or(source_map.player_home))?;
    move_fleet(&mut scene_json, &scene, level.side,
        level.ai_starting_position.nonzero_coordinates().unwrap_or(source_map.ai_home))?;
    let rebuilt = if builtin || active_reinforcements || level.match_opposition(&scene, &stage).is_err() {
        Some(rebuild_fleet(&level.enemy_squads, level.side, &mut scene_json, &scene,
            &stage, config.next_squad_item_id, &layout, donors, !builtin)?)
    } else { None };
    let direct;
    let all_opposition = if let Some(plan) = &rebuilt {
        document["next_squad_item_id"] = json!(plan.next_squad);
        plan.matches.as_slice()
    } else {
        direct = level.match_opposition(&scene, &stage)?;
        direct.as_slice()
    };
    if all_opposition.len() < initial_enemy_squad_count {
        return Err(invalid("native FreePlay template lost an authored enemy squad during reconstruction").into());
    }
    let opposition = &all_opposition[..initial_enemy_squad_count];
    let restored_slots = apply_saved_squad_settings(&mut scene_json, all_opposition)?;
    if active_reinforcements {
        let reinforcement_matches = &all_opposition[initial_enemy_squad_count..];
        if reinforcement_matches.is_empty() {
            return Err(invalid("enabled Unity reinforcements have no living ships").into());
        }
        let delay = if level.enemy_reinforcement_delay > 0 {
            level.enemy_reinforcement_delay
        } else {
            60
        };
        let wave = json!({
            "after_seconds": delay,
            "squad_item_ids": reinforcement_matches.iter().map(|squad| squad.item_id).collect::<Vec<_>>(),
            "spawn": null,
            "entry": null
        });
        if !document["levels"][0]["reinforcements"].is_array() {
            document["levels"][0]["reinforcements"] = json!([]);
        }
        let waves = document["levels"][0]["reinforcements"].as_array_mut()
            .expect("initialized reinforcement list");
        let insertion = waves.iter().position(|existing|
            existing["after_seconds"].as_f64().is_some_and(|time| time > f64::from(delay)))
            .unwrap_or(waves.len());
        waves.insert(insertion, wave);
    }
    let player_plan = player_squads.as_ref().map(|squads| {
        let next = rebuilt.as_ref().map_or(config.next_squad_item_id, |plan| plan.next_squad);
        rebuild_fleet(squads, player_side, &mut scene_json, &scene, &stage, next, &layout, donors, !builtin)
    }).transpose()?;
    if let Some(plan) = &player_plan {
        document["next_squad_item_id"] = json!(plan.next_squad);
        apply_saved_squad_settings(&mut scene_json, &plan.matches)?;
    }

    if let (Some(baseline), Some(plan)) = (tracking_baseline, &player_plan) {
        document["imported_freeplay_fleet"] = serde_json::to_value(owned_fleet_tracking(
            baseline, player_side, plan, &created_squad_ids, stage.ship_catalog(),
        )?)?;
    }

    // The run layout is applied after the complete rebuilt fleet is parsed.
    let mut id = highest_scene_identity(&scene, &scene_json);
    if let Some(obstacles) = named {
        add_named_terrain(&mut layout, obstacles, &mut id)?;
    } else if scaled_boxes {
        let prefab = stage.box_catalog().by_name("_Obstacle Prefab")
            .ok_or_else(|| invalid("native Stage lacks Unity's pooled obstacle prefab"))?;
        for obstacle in &level.obstacle_list {
            layout.add_static_boxes.push(NativePlacedStaticBox {
                entity_id: next_identity(&mut id)?, prefab_name: "_Obstacle Prefab".into(),
                position: obstacle.position.coordinates(),
                rotation_degrees: prefab.default_pose.rotation_degrees,
                local_corners: None, local_scale: Some(obstacle.scale.coordinates()),
                kills_ships_on_contact: false, authored_health: None,
            });
        }
    }
    source_map.add_borders(&mut layout, &mut id)?;
    document["levels"][0]["native_layout"] = serde_json::to_value(&layout)?;

    let scene_bytes = serde_json::to_vec(&scene_json)?;
    if scene_bytes.len() > 4 * 1024 * 1024 {
        return Err(invalid("converted native scene exceeds the portable replay size limit").into());
    }
    let mut bundled = vec![(PathBuf::from("scene.json"), scene_bytes)];
    for (original, output, key) in [
        (&config.collision_matrix, SAVED_LEVEL_MATRIX, "collision_matrix"),
        (&config.stage_palette, SAVED_LEVEL_PALETTE, "stage_palette"),
    ] {
        if let Some(original) = original {
            let bytes = match (key, source_asteroids) {
                ("stage_palette", Some(source)) => serde_json::to_vec(&json!({
                    "schema_version": 1, "stage_name": config.stage_name,
                    "asteroid_max_speed_exclusive": source.max_speed_exclusive,
                    "prefab_numbers": source.prefab_numbers,
                }))?,
                _ => draft.asset(original)?.to_vec(),
            };
            bundled.push((PathBuf::from(output), bytes));
            document[key] = json!(output);
        }
    }
    document["levels"][0]["scene"] = json!("scene.json");
    if let Some(enabled) = level.has_squad_action_box {
        document["levels"][0]["has_squad_action_box"] = json!(enabled);
    }
    document["levels"][0]["supply_capacity"] = serde_json::to_value(SourceSupplyCapacity {
        player_side: 3 - level.side, max_tsv: level.supply_capacity as u64,
        basis: SupplyCapacityBasis::StartingFleet,
    })?;
    let final_config: RunConfig = serde_json::from_value(document.clone())?;
    let mut variant = SavedFreeplayVariant { run: document, assets: bundled };
    if let Some(history) = fleet_inspection.as_ref() {
        variant.attach_fleet_inspection(history)?;
    }
    let stage = load_frozen_freeplay_stage(&final_config, &variant.assets)?;
    validate_fire_tank_contacts(&layout, &stage)?;
    let mut final_level = final_config.levels.into_iter().next()
        .ok_or_else(|| invalid("converted FreePlay run has no level"))?;
    let result = if fit_generated_formations {
        let groups = rebuilt.iter().chain(&player_plan).flat_map(|plan|
            plan.matches.iter().map(|squad| squad.ships.iter().map(|(id, _)| *id).collect::<Vec<_>>())
        ).collect::<Vec<_>>();
        place_freeplay_formations(&mut variant, &final_level, &stage, &mut scene_json, &groups)?
    } else {
        parse_frozen_freeplay_scene(&variant, &final_level, &stage)?
    };
    level.match_opposition(&result, &stage)?;
    if let Some(plan) = &player_plan {
        if authored_freeplay_side(&result) != Some(player_side) {
            return Err(invalid("restored Unity fleet lost its player command authority").into());
        }
        let deployed = result.freeplay_deployable_squads(player_side).into_iter()
            .map(|squad| (squad.item_id, squad)).collect::<HashMap<_, _>>();
        if plan.matches.iter().any(|restored|
            deployed.get(&restored.item_id).is_none_or(|actual|
                !actual.player_permissions.can_accept_input ||
                !actual.members.iter().copied().eq(restored.ships.iter().map(|(id, _)| *id))))
        {
            return Err(invalid("restored Unity player squad membership differs from the saved roster").into());
        }
    }
    if rebuilt.is_some() || player_plan.is_some() {
        let retired_squads = rebuilt.iter().chain(&player_plan)
            .flat_map(|plan| plan.retired_squads.iter().copied()).collect::<HashSet<_>>();
        let retired_ships = rebuilt.iter().chain(&player_plan)
            .flat_map(|plan| plan.retired_ships.iter().copied()).collect::<HashSet<_>>();
        let ai_owners = result.source_squads.iter().filter(|squad|
            squad.side == level.side && !squad.player_permissions.user_controlled)
            .map(|squad| squad.item_id).collect::<HashSet<_>>();
        let mut needs_ai = rebuilt.as_ref().map_or_else(HashSet::new, |plan| plan.new_owners.clone());
        final_level.scripted_queues.retain(|queue| {
            if retired_squads.contains(&queue.squad_item_id) { return false; }
            if ai_owners.contains(&queue.squad_item_id) &&
                super::freeplay_queue_references_omission(queue, &retired_squads, &retired_ships)
            {
                needs_ai.insert(queue.squad_item_id);
                return false;
            }
            true
        });
        if final_level.scripted_queues.iter().any(|queue|
            super::freeplay_queue_references_omission(queue, &retired_squads, &retired_ships))
        {
            return Err(invalid("the Stage retains an authored order that refers to a replaced fleet").into());
        }
        super::add_freeplay_ai_orders(&mut final_level.scripted_queues, &result, &needs_ai);
        variant.run["levels"][0]["scripted_queues"] = serde_json::to_value(&final_level.scripted_queues)?;
    }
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
    if final_level.scripted_queues.iter().flat_map(|queue| &queue.orders)
        .any(|command| matches!(command, super::ScriptedOrderConfig::BombardMapObject {
            target_map_object_id,
        } if layout.remove_map_object_ids.contains(target_map_object_id)))
    {
        return Err(invalid("native template AI orders target a map object removed by this save").into());
    }
    let report = json!({
        "level_id": level.id, "opponent_squads": opposition.len(),
        "rebuilt_opposition": rebuilt.is_some(),
        "resolved_external_opponent_squads": external_squads,
        "filtered_embedded_fleet_losses": filtered_inline_losses,
        "validated_hull_sources": donors.len(),
        "campaign_hull_sources": sources.campaign_donor_count, "stock_hull_classes": sources.stock_hull_count,
        "built_in_stage": builtin,
        "restored_opponent_slots": restored_slots,
        "opponent_formation_rows": rebuilt.as_ref().map(|plan| plan.formation_rows),
        "player_formation_rows": player_plan.as_ref().map(|plan| plan.formation_rows),
        "restored_player_squads": player_plan.as_ref().map_or(0, |plan| plan.matches.len()),
        "player_tsv": used, "supply_capacity": level.supply_capacity,
        "used_faction_supply_default": used_faction_supply_default,
        "named_layout_obstacles": named_obstacle_count,
        "named_layout_fire_tanks": fire_tank_count,
        "randomize_static_obstacles": scene_json["randomize_static_obstacles"].as_bool().unwrap_or(false),
        "map_background": backdrop, "source_map_borders": source_map.borders.len(),
        "source_map_half_extents": source_map.half_extents,
        "activate_fog_of_war": fog, "activate_mining": mining, "collision_asteroid_option": asteroid_option,
        "randomize_mining_asteroids": randomize_mining,
        "collision_asteroid_timer": final_level.collision_asteroid_timer,
        "saved_scaled_obstacles": if matches!(terrain, Terrain::ScaledBoxes) {
            layout.add_static_boxes.len()
        } else { 0 },
    });
    Ok((variant, report))
}
