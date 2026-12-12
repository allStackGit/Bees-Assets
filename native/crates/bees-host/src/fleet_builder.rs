//! Unity-free fleet skirmish builder for the native game library.
//!
//! This is game *authoring*, not a second simulation. We reuse the original
//! source-authored two-player hulls and NativeLevelLayout's validated clone
//! operation, then run the ordinary native Level and replay pipeline.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bees_host::presentation::{select_library, BattleMenuRow, SQUAD_COLORS};
use bees_hivemind::protocol::SHOOTING_STRATEGIES;
use bees_host::unity_scene_snapshot::{
    NativeMapBackdrop, NativeLevelLayout, NativePlacedStaticBox, NativePlacedStaticPolygon,
    NativeSquadClone, NativeSquadMerge,
    NativeSquadShortcut,
};
use bees_sim::asteroid_assets::CollisionAsteroidCatalog;
use bees_sim::box_obstacle_assets::BoxObstacleCatalog;
use bees_sim::collision::{Aabb, Pose};
use bees_sim::geometry::Vec2;
use bees_sim::simulation::DotNetRandom;
use bees_sim::ship_assets::ShipAssetCatalog;
use serde_json::{json, Value};

use super::unity_freeplay::{
    add_stock_named_terrain, environment_random, random_collision_asteroids, random_fog,
    random_mining, stock_collision_asteroids, validate_fire_tank_contacts, SourceMap,
};
use super::{HiveMindConfig, RunConfig, OriginalGameSources, StockCarrierSquad, StockFreeplayPhysics};

const SOURCE_SCENE: &str = include_str!("../../../examples/native-two-player.scene.json");
const SOURCE_RUN: &str = include_str!("../../../examples/native-two-player.run.json");
const SOURCE_ARCHETYPES: &str = include_str!("../../../examples/native-skirmish.scene.json");
const SOURCE_QUEEN: &str = include_str!("../../../examples/native-queen.scene.json");
const BENCHMARK_SEED: u64 = 347;
const FLEET_SIZES: [usize; 8] = [1, 2, 4, 8, 16, 32, 64, 128];

pub(super) fn original_stock_sources(
    configuration: &Path, collision_matrix: &Path,
) -> Result<(OriginalGameSources, Value, Value), Box<dyn Error>> {
    let stock = super::unity_freeplay::stock_hulls(configuration)?;
    let collision_rows = super::unity_freeplay::original_collision_matrix(collision_matrix)?;
    let asteroid_max_speed_exclusive = stock_collision_asteroids()?.max_speed_exclusive;
    let mining: Vec<Value> = serde_json::from_str(include_str!(
        "../../../assets/unity-freeplay-mining.json"
    ))?;
    let ore = mining.first().ok_or_else(|| invalid("stock FreePlay has no source mining prefab"))?;
    let stock_carrier_squads = if stock["carrier_decks_configured"] == true {
        let ships = stock["ships"].as_array().ok_or_else(|| invalid("stock hull roster missing"))?;
        let by_id = ships.iter().filter_map(|ship| ship["entity_id"].as_i64().map(|id| (id, ship)))
            .collect::<HashMap<_, _>>();
        let squads = stock["squads"].as_array().ok_or_else(|| invalid("stock Carrier roster missing"))?;
        Some(squads.iter().map(|squad| {
            let members = squad["members"].as_array().filter(|members| !members.is_empty())
                .ok_or_else(|| invalid("empty stock Carrier squad"))?;
            let mut kind = None;
            let offsets = members.iter().map(|member| {
                let ship = member.as_i64().and_then(|id| by_id.get(&id))
                    .ok_or_else(|| invalid("stock Carrier squad member missing"))?;
                let class = match ship["ship_type"].as_u64() {
                    Some(8) => 8,
                    Some(19) => 19,
                    _ => return Err(invalid("invalid stock Carrier child class")),
                };
                if kind.replace(class).is_some_and(|prior| prior != class) {
                    return Err(invalid("mixed stock Carrier squad"));
                }
                serde_json::from_value(ship["formation_offset"].clone()).map_err(io::Error::other)
            }).collect::<io::Result<Vec<[f32; 2]>>>()?;
            Ok::<_, io::Error>(StockCarrierSquad { kind: kind.expect("nonempty stock squad"), offsets })
        }).collect::<io::Result<Vec<_>>>()?)
    } else { None };
    let mut result = OriginalGameSources {
        stock_physics: Some(StockFreeplayPhysics { collision_rows, asteroid_max_speed_exclusive }),
        stock_carrier_squads,
        mining_asteroid: Some(json!({
            "entity_id": 31, "position": [0, 0],
            "rotation_degrees": ore["rotation_degrees"], "layer": ore["layer"],
            "health": ore["health"], "local_vertices": ore["vertices"],
        })),
        ..OriginalGameSources::default()
    };
    let mut queen = None;
    for source in stock["ships"].as_array().ok_or_else(|| invalid("stock FreePlay hull catalog is empty"))? {
        if source["is_carrier_ship"] == true { continue; }
        let side = source["side"].as_u64().and_then(|value| value.checked_sub(1))
            .filter(|&value| value < 2).ok_or_else(|| invalid("stock FreePlay hull faction is invalid"))?;
        let mut hull = source.clone();
        // Fleet Builder gives persistent roots their own FleetShip IDs.
        // The actual free Carrier children reset this flag when installed.
        hull["persistent_fleet"] = json!(true);
        if hull["ship_type"] == 17 {
            queen = Some(hull);
        } else {
            result.ships[side as usize].push(hull);
        }
    }
    Ok((result, queen.ok_or_else(|| invalid("stock FreePlay has no original Queen"))?, stock))
}

fn original_battle_scene(root: &Path, run_name: &str) -> Result<Value, Box<dyn Error>> {
    let run_path = root.join(run_name).canonicalize()?;
    if !run_path.starts_with(root) || !run_path.is_file() {
        return Err(invalid("original source run must belong to its campaign").into());
    }
    let run: Value = serde_json::from_slice(&fs::read(&run_path)?)?;
    let levels = run["levels"].as_array()
        .filter(|levels| levels.len() == 1)
        .ok_or_else(|| invalid("original game source requires one physical Level"))?;
    let scene_name = levels[0]["scene"].as_str()
        .ok_or_else(|| invalid("original source Level has no physical scene"))?;
    let scene_path = run_path.parent()
        .ok_or_else(|| invalid("original source run has no directory"))?
        .join(scene_name).canonicalize()?;
    if !scene_path.starts_with(root) || !scene_path.is_file() {
        return Err(invalid("original scene must belong to its authored career").into());
    }
    Ok(serde_json::from_slice(&fs::read(scene_path)?)?)
}

fn original_regular_class(side: usize, kind: u8) -> bool {
    match side {
        0 => matches!(kind, 3 | 14 | 15 | 16 | 21),
        1 => matches!(kind, 6 | 7 | 11 | 12 | 13),
        _ => false,
    }
}

fn original_special_class(side: usize, kind: u8) -> bool {
    match side {
        0 => matches!(kind, 2 | 4 | 18 | 20 | 22),
        1 => matches!(kind, 0 | 5 | 8 | 9 | 10 | 18 | 19 | 20 | 22),
        _ => false,
    }
}

/// Reuse the physically authored class contracts present in the original
/// campaign instead of replacing Wasp/Gunship with approximate ship stats.
/// Every selected ship still enters the same CombatWorld and squad clones.
pub(super) fn original_campaign_hulls(
    catalog_path: &Path,
) -> Result<OriginalGameSources, Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("original campaign catalog is missing its root"))?;
    let catalog: Value = serde_json::from_slice(&fs::read(&catalog_path)?)?;
    let stages = catalog["battles"].as_array()
        .ok_or_else(|| invalid("original campaign has no playable stages"))?;
    let codex: Value = serde_json::from_str(include_str!(
        "../../../assets/ship-codex.json"
    ))?;
    // Original support and special classes retain their authored weapon,
    // vision, carrier and economy contracts. Their exact source records are
    // kept for the native roster's capability-aware clone paths.
    let mut result = OriginalGameSources::default();
    for stage in stages {
        let mut configs = Vec::new();
        if let Some(path) = stage["config"].as_str() {
            configs.push(path);
        }
        for outcome in ("on_victory", "on_defeat") {
            if let Some(path) = stage["mission"][outcome]["config"].as_str() {
                configs.push(path);
            }
        }
        for run in configs {
            let scene = original_battle_scene(root, run)?;
            if result.mining_asteroid.is_none() {
                // The source mining collider is a genuine physical game
                // obstacle. Placement is separately authored for FreePlay,
                // but the shared native simulation consumes its original
                // health and polygon instead of a 100-HP demonstration rock.
                result.mining_asteroid = scene["mining_asteroids"].as_array()
                    .into_iter().flatten().find(|ore|
                        ore["entity_id"].as_i64().is_some_and(|id| id > 0) &&
                        ore["health"].as_i64().is_some_and(|hp| hp > 0) &&
                        ore["layer"].as_u64().is_some_and(|layer| layer < 32) &&
                        ore["local_vertices"].as_array()
                            .is_some_and(|points| points.len() >= 3)
                    ).cloned();
            }
            if result.map_object.is_none() {
                result.map_object = scene["map_objects"].as_array()
                    .into_iter().flatten().find(|object|
                        object["kind"] == "generic" &&
                        object["max_health"].as_i64().is_some_and(|hp| hp > 0) &&
                        object["collider"].is_object() &&
                        object["layer"].as_u64().is_some_and(|layer| layer < 32)
                    ).cloned();
            }
            for ship in scene["ships"].as_array().into_iter().flatten()
                .chain(scene["fleet_templates"].as_array().into_iter().flatten())
            {
                let Some(side) = ship["side"].as_u64() else { continue };
                let Some(kind) = ship["ship_type"].as_u64()
                    .and_then(|kind| u8::try_from(kind).ok())
                else { continue };
                if !(1..=2).contains(&side) ||
                    !(original_regular_class((side - 1) as usize, kind) ||
                      original_special_class((side - 1) as usize, kind)) ||
                    result.ships[(side - 1) as usize].iter().any(|existing|
                        existing["ship_type"] == kind)
                {
                    continue;
                }
                let expected = &codex["ships"][usize::from(kind)];
                let regular = original_regular_class((side - 1) as usize, kind);
                if expected["ship_type"] != kind ||
                    ship["max_health"] != expected["health"] ||
                    ship["original_health"] != expected["health"] ||
                    ship["max_tsv"] != expected["tsv"] ||
                    ship["base_speed"].as_f64() != expected["speed"].as_f64() ||
                    ship["sight"]["source_sight"].as_f64() != expected["sight"].as_f64() ||
                    ship["policy"].is_object() ||
                    (kind == 9 && ship["size_class"] != 4) ||
                    (regular && ((ship["special"].is_object() &&
                        ship["special"]["kind"] != "none") ||
                        ship["special_weapon"].is_object() ||
                        ship["drone_carrier_id"].is_number())) ||
                    !ship["turrets"].is_array()
                {
                    // A source example is not a canonical original class
                    // merely because it has a familiar ship_type number.
                    continue;
                }
                let mut full_health = ship.clone();
                // Enemy campaign ships are often transient rather than
                // purchased FleetShips. Their original physical class is
                // still valid FreePlay gameplay: give the new player fleet
                // its own identity, not the enemy's historical ownership.
                full_health["health"] = expected["health"].clone();
                full_health["user_controlled"] = json!(true);
                if full_health["special"]["kind"] == "none" {
                    // A captured no-op source special is not a physical
                    // ability. Removing the absent capability makes genuine
                    // Carpenter/legacy supports eligible for the SAME
                    // native layout clone used by ordinary fleet gameplay
                    // and training, without touching their real healing,
                    // warp, mining or weapon metadata.
                    full_health.as_object_mut().ok_or_else(||
                        invalid("original source hull is not a ship record"))?
                        .remove("special");
                }
                result.ships[(side - 1) as usize].push(full_health);
            }
        }
    }
    for classes in &mut result.ships {
        classes.sort_unstable_by_key(|ship| ship["ship_type"].as_u64().unwrap_or(255));
    }
    Ok(result)
}

/// Fill FreePlay classes absent from campaign encounters. Hull contracts come
/// from the importer-checked Unity catalog; turn rates use the campaign's own
/// configured source ships so a player's RotationMultiplier is preserved.
pub(super) fn complete_campaign_hull_roster(
    sources: &mut OriginalGameSources,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let catalog = original_campaign_hull_catalog()?;
    let mut rotation_multiplier = None;
    for hull in sources.ships.iter().flatten() {
        if hull["ship_type"] == 17 { continue; }
        let speed = hull["base_speed"].as_f64();
        let rotation = hull["rotation_speed_degrees_per_second"].as_f64();
        let (Some(speed), Some(rotation)) = (speed, rotation) else { continue };
        if !speed.is_finite() || speed <= 0.0 || !rotation.is_finite() || rotation <= 0.0 {
            continue;
        }
        let multiplier = rotation / speed;
        if !multiplier.is_finite() || multiplier <= 0.0 {
            return Err(invalid("original campaign has an invalid Unity turn multiplier"));
        }
        if rotation_multiplier.is_some_and(|known: f64| (known - multiplier).abs() > 0.01) {
            return Err(invalid("original campaign ships disagree on their Unity turn multiplier"));
        }
        rotation_multiplier = Some(multiplier);
    }
    let mut added = Vec::new();
    if let Some(rotation_multiplier) = rotation_multiplier {
        let turning_radius = 360.0 / (rotation_multiplier * std::f64::consts::TAU);
        if !turning_radius.is_finite() || turning_radius <= 0.0 {
            return Err(invalid("original campaign has an invalid Unity turning radius"));
        }
        for (side, ship_type, source_hull) in &catalog {
            if sources.ships[*side].iter().any(|ship|
                ship["ship_type"].as_u64() == Some(u64::from(*ship_type))) {
                continue;
            }
            let mut hull = (*source_hull).clone();
            let speed = hull["base_speed"].as_f64()
                .filter(|speed| speed.is_finite() && *speed >= 0.0)
                .ok_or_else(|| invalid("Unity source hull has an invalid base speed"))?;
            let rotation_speed = speed * rotation_multiplier;
            if !rotation_speed.is_finite() {
                return Err(invalid("Unity source hull has an invalid rotation speed"));
            }
            hull["rotation_speed_degrees_per_second"] = json!(rotation_speed);
            hull["turning_radius"] = json!(turning_radius);
            hull["persistent_fleet"] = json!(true);
            hull["user_controlled"] = json!(true);
            sources.ships[*side].push(hull);
            added.push(*ship_type);
        }
    }
    for classes in &mut sources.ships {
        classes.sort_unstable_by_key(|ship| ship["ship_type"].as_u64().unwrap_or(255));
    }
    let missing = catalog.iter().filter_map(|(side, ship_type, _)|
        (!sources.ships[*side].iter().any(|ship|
            ship["ship_type"].as_u64() == Some(u64::from(*ship_type))))
            .then_some(*ship_type)
    ).collect();
    Ok((added, missing))
}

fn original_campaign_hull_catalog() -> io::Result<Vec<(usize, u8, Value)>> {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../assets/unity-freeplay-hulls.json"
    )).map_err(io::Error::other)?;
    let hulls = catalog["ships"].as_array()
        .ok_or_else(|| invalid("Unity hull catalog has no source ships"))?;
    let mut authored = Vec::new();
    for hull in hulls {
        let ship_type = hull["ship_type"].as_u64()
            .and_then(|kind| u8::try_from(kind).ok())
            .ok_or_else(|| invalid("Unity hull catalog has an invalid ship type"))?;
        let side = hull["side"].as_u64()
            .and_then(|side| side.checked_sub(1))
            .and_then(|side| usize::try_from(side).ok())
            .filter(|&side| side < 2)
            .ok_or_else(|| invalid("Unity hull catalog has an invalid faction"))?;
        if original_regular_class(side, ship_type) ||
            original_special_class(side, ship_type)
        {
            authored.push((side, ship_type, hull.clone()));
        }
    }
    Ok(authored)
}

/// A native example's Queen is a small synthetic training fixture (4000 HP,
/// 4000 TSV), not the original 7000 HP / 770 TSV boss. Only a complete
/// source-authored Challenge may provide the original FreePlay Queen.
pub(super) fn original_challenge_queen(
    catalog_path: &Path,
) -> Result<Value, Box<dyn Error>> {
    let catalog_path = catalog_path.canonicalize()?;
    let root = catalog_path.parent()
        .ok_or_else(|| invalid("original Challenge catalog has no directory"))?;
    let catalog: Value = serde_json::from_slice(&fs::read(&catalog_path)?)?;
    if catalog["campaign_id"] != "original-human-challenge" {
        return Err(invalid("Queen unlock requires the original Challenge career").into());
    }
    let stages = catalog["battles"].as_array()
        .ok_or_else(|| invalid("original Challenge catalog has no stages"))?;
    if stages.len() != 10 {
        return Err(invalid("Queen requires all ten authored Challenge stages").into());
    }
    let final_stage = stages.iter().find(|stage|
        stage["mission"]["id"] == "challenge-09")
        .ok_or_else(|| invalid("original Challenge has no final Queen mission"))?;
    let run_name = final_stage["config"].as_str()
        .ok_or_else(|| invalid("original Queen stage has no native run"))?;
    let scene = original_battle_scene(root, run_name)?;
    let queens = scene["ships"].as_array()
        .ok_or_else(|| invalid("original Challenge scene has no physical ships"))?
        .iter().filter(|ship|
            ship["ship_type"] == 17 && ship["side"] == 1 &&
            ship["special"]["kind"] == "queen"
        ).collect::<Vec<_>>();
    if queens.len() != 1 {
        return Err(invalid("original Queen mission must have one authentic boss hull").into());
    }
    let queen = queens[0];
    let codex: Value = serde_json::from_str(include_str!(
        "../../../assets/ship-codex.json"
    ))?;
    let expected = &codex["ships"][17];
    if (expected["ship_type"] != 17 ||
        queen["health"] != expected["health"] ||
        queen["max_health"] != expected["health"] ||
        queen["original_health"] != expected["health"] ||
        queen["max_tsv"] != expected["tsv"] ||
        queen["base_speed"].as_f64() != expected["speed"].as_f64() ||
        queen["sight"]["source_sight"].as_f64() != expected["sight"].as_f64() ||
        !queen["special"]["spawn"].is_object() ||
        !queen["turrets"].as_array().is_some_and(|turrets| turrets.len() == 5)
    ) {
        return Err(invalid(
            "Challenge Queen does not match the original ship stats and physical weapon family",
        ).into());
    }
    Ok(queen.clone())
}

pub(super) const GAME_ID: &str = "fleet-skirmish";

#[derive(Clone, Copy)]
enum Terrain {
    Open, Original, Cover, DenseCover, RandomCover, PolygonCover,
    AsteroidField, AsteroidStorm, Named(&'static str, u32),
}

impl Terrain {
    fn minimum_arena(self) -> u32 {
        match self {
            Self::Named(_, minimum) => minimum,
            Self::RandomCover | Self::PolygonCover => 512,
            _ => 0,
        }
    }

    fn has_static_obstacles(self) -> bool {
        !matches!(self, Self::Open | Self::AsteroidField | Self::AsteroidStorm)
    }

    fn initial_asteroids(self) -> usize {
        match self {
            Self::AsteroidField => 12,
            Self::AsteroidStorm => 48,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy)]
enum TerrainSetup {
    Fixed(Terrain),
    RandomCover,
    RandomLevel,
}

#[derive(Clone, Copy)]
enum EnvironmentOption<T> {
    Fixed(T),
    Random,
}

#[derive(Clone, Copy)]
struct BattleEnvironment {
    terrain: Terrain,
    map_background: NativeMapBackdrop,
    fog_of_war: bool,
    asteroid_timer: Option<[u32; 2]>,
    mining: MiningField,
    arena_size: Option<u32>,
    lethal_borders: bool,
    original_map: bool,
    seed: Option<u64>,
}

#[derive(Clone, Copy)]
enum MiningField {
    Disabled,
    Original,
    Fixed(usize),
}

impl MiningField {
    fn enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    fn run_id(self) -> String {
        match self {
            Self::Disabled => "0".into(),
            Self::Original => "original".into(),
            Self::Fixed(count) => count.to_string(),
        }
    }
}

#[derive(Clone, Copy)]
enum Objective {
    Elimination, Survival, Extraction, Withdrawal,
    Escort, Demolition, TargetFlagship, TargetFactory, TargetQueen,
}

/// Native Level waves are source-authored physical squads. This option
/// changes only when squads enter the same live combat/roster pipeline,
/// never their hulls, weapon behaviors, or trainer's simulation engine.
#[derive(Clone, Copy)]
enum ReinforcementPattern {
    AllAtStart,
    BeesTimed, HumansTimed, BothTimed,
    BeesOnDeath, HumansOnDeath, BothOnDeath,
    BeesPursueExtraction, HumansPursueExtraction,
}

impl ReinforcementPattern {
    fn includes(self, side: usize) -> bool {
        match self {
            Self::AllAtStart => false,
            Self::BeesTimed | Self::BeesOnDeath |
            Self::BeesPursueExtraction => side == 0,
            Self::HumansTimed | Self::HumansOnDeath |
            Self::HumansPursueExtraction => side == 1,
            Self::BothTimed | Self::BothOnDeath => true,
        }
    }

    fn on_command_ship_death(self) -> bool {
        matches!(self, Self::BeesOnDeath | Self::HumansOnDeath | Self::BothOnDeath)
    }

    fn on_opposing_extraction(self) -> bool {
        matches!(self, Self::BeesPursueExtraction | Self::HumansPursueExtraction)
    }

    fn label(self) -> &'static str {
        match self {
            Self::AllAtStart => "no-waves",
            Self::BeesTimed => "bee-waves",
            Self::HumansTimed => "human-waves",
            Self::BothTimed => "both-waves",
            Self::BeesOnDeath => "bee-death-reserves",
            Self::HumansOnDeath => "human-death-reserves",
            Self::BothOnDeath => "both-death-reserves",
            Self::BeesPursueExtraction => "bee-exit-pursuit",
            Self::HumansPursueExtraction => "human-exit-pursuit",
        }
    }
}

#[derive(Clone, Copy)]
enum FleetMix { Fighters, SourceClass(u8), OriginalCombined, Balanced, SupportHeavy, Specialists, Miners, Scouts, ReconMiners, Chargers, FireBarges, Siege, Gate, Detonators, Queen, Factories }

#[derive(Clone, Copy)]
enum AiTactics {
    Aggressive, TargetNearest, RetreatNearest, WarpRetreat,
    Circle, RightSwipe, LeftSwipe, InAndOut, Mixed,
}

impl AiTactics {
    fn label(self) -> &'static str {
        match self {
            Self::Aggressive => "aggressive",
            Self::TargetNearest => "target-nearest",
            Self::RetreatNearest => "defensive-retreat",
            Self::WarpRetreat => "warp-withdrawal",
            Self::Circle => "circle",
            Self::RightSwipe => "right-swipe",
            Self::LeftSwipe => "left-swipe",
            Self::InAndOut => "in-out",
            Self::Mixed => "mixed",
        }
    }

    fn source_order(self, squad_index: usize) -> &'static str {
        let tactic = match self {
            Self::Mixed => match squad_index % 5 {
                0 => Self::Aggressive,
                1 => Self::Circle,
                2 => Self::RightSwipe,
                3 => Self::LeftSwipe,
                _ => Self::InAndOut,
            },
            fixed => fixed,
        };
        match tactic {
            Self::Aggressive => "aggressive_nearest",
            Self::TargetNearest => "target_nearest_enemy",
            Self::RetreatNearest => "retreat_nearest",
            Self::WarpRetreat => "full_retreat_nearest",
            Self::Circle => "circle_nearest",
            Self::RightSwipe => "right_swipe_nearest",
            Self::LeftSwipe => "left_swipe_nearest",
            Self::InAndOut => "in_and_out_nearest",
            Self::Mixed => unreachable!("mixed doctrine resolved above"),
        }
    }
}

/// A single hull cannot be deferred: both factions need a real starting
/// squad. Hide impossible choices rather than accepting a misleading menu
/// setting with zero waves.
fn choose_reinforcements(
    fleet_sizes: [usize; 2],
    no_reserves_side: Option<usize>,
    escaping_side: Option<usize>,
) -> Result<Option<ReinforcementPattern>, Box<dyn Error>> {
    let mut patterns = vec![
        (ReinforcementPattern::AllAtStart,
         "All squads deploy at the start", "  [Ordinary skirmish]"),
    ];
    if fleet_sizes[0] > 1 && no_reserves_side != Some(0) {
        patterns.push((ReinforcementPattern::BeesTimed,
            "Bee timed reinforcement waves", "  [Additional Bees at 25s and 55s]"));
        patterns.push((ReinforcementPattern::BeesOnDeath,
            "Bee command-ship-loss reserves", "  [Bees arrive when Bee command ship dies]"));
    }
    if fleet_sizes[1] > 1 && no_reserves_side != Some(1) {
        patterns.push((ReinforcementPattern::HumansTimed,
            "Human timed reinforcement waves", "  [Additional Humans at 25s and 55s]"));
        patterns.push((ReinforcementPattern::HumansOnDeath,
            "Human command-ship-loss reserves", "  [Humans arrive when Human command ship dies]"));
    }
    if fleet_sizes.iter().all(|&size| size > 1) && no_reserves_side.is_none() {
        patterns.push((ReinforcementPattern::BothTimed,
            "Both factions receive timed waves", "  [Each side at 25s and 55s]"));
        patterns.push((ReinforcementPattern::BothOnDeath,
            "Both factions have loss-triggered reserves",
            "  [Each side reinforces when its command ship dies]"));
    }
    // Real source fleet extraction can release an enemy pursuit force
    // only AFTER the named escaping command hull crosses the actual exit.
    // On ordinary elimination missions this event can never happen, so
    // it is not an available menu choice.
    if let Some(escaper) = escaping_side {
        let pursuer = 1 - escaper;
        if fleet_sizes[pursuer] > 1 && no_reserves_side != Some(pursuer) {
            patterns.push(if pursuer == 0 {
                (ReinforcementPattern::BeesPursueExtraction,
                    "Bee pursuit after enemy extraction",
                    "  [Reserves enter after human flagship exits]")
            } else {
                (ReinforcementPattern::HumansPursueExtraction,
                    "Human pursuit after enemy extraction",
                    "  [Reserves enter after Bee flagship exits]")
            });
        }
    }
    if patterns.len() == 1 {
        return Ok(Some(ReinforcementPattern::AllAtStart));
    }
    let rows = patterns.iter().map(|(_, title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?
        .map(|index| patterns[index].0))
}

fn choose_ai_tactics(
    side: usize, has_warp_gate: bool,
) -> Result<Option<AiTactics>, Box<dyn Error>> {
    let mut options = vec![
        ("Aggressive pursuit", "  [Source Aggressive command]"),
        ("Target the nearest squad", "  [Live source TargetEnemy command]"),
        ("Disengage from nearest opponent", "  [Source defensive Retreat command]"),
        ("Circle the target", "  [Source CircleSquad command]"),
        ("Right-side swipe", "  [Source RightSwipe command]"),
        ("Left-side swipe", "  [Source LeftSwipe command]"),
        ("Strike and withdraw", "  [Source InAndOut command]"),
        ("Mixed tactics", "  [Different tactics per squad]"),
    ];
    if has_warp_gate {
        options.push(("Withdraw through own WarpGate",
            "  [Canonical FullRetreat with live gate/participant tracking]"));
    }
    let faction = if side == 0 { "Bee" } else { "Human" };
    let titles = options.iter().map(|(label, _)|
        format!("{faction} AI: {label}")
    ).collect::<Vec<_>>();
    let rows = options.iter().zip(&titles).map(|((_, status), title)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    let Some(chosen) = select_library(&rows, &mut selected, false)? else {
        return Ok(None);
    };
    Ok(Some(match chosen {
        0 => AiTactics::Aggressive,
        1 => AiTactics::TargetNearest,
        2 => AiTactics::RetreatNearest,
        3 => AiTactics::Circle,
        4 => AiTactics::RightSwipe,
        5 => AiTactics::LeftSwipe,
        6 => AiTactics::InAndOut,
        7 => AiTactics::Mixed,
        _ => AiTactics::WarpRetreat,
    }))
}

impl FleetMix {
    fn label(self) -> &'static str {
        match self {
            Self::Fighters => "fighters",
            Self::SourceClass(_) => "original-class",
            Self::OriginalCombined => "original-mixed",
            Self::Balanced => "balanced",
            Self::SupportHeavy => "support-heavy",
            Self::Specialists => "specialists",
            Self::Miners => "miners",
            Self::Scouts => "scouts",
            Self::ReconMiners => "recon-miners",
            Self::Chargers => "chargers",
            Self::FireBarges => "fire-barges",
            Self::Siege => "siege",
            Self::Gate => "warp-gate",
            Self::Detonators => "yellow-jackets",
            Self::Queen => "queen",
            Self::Factories => "factories",
        }
    }

    /// Keep a fleet composition's actual source archetypes in one place.
    /// Placement bounds and the authored physical scene must agree.
    fn support_type(self, side: usize) -> u8 {
        if matches!(self, Self::Queen) {
            // A Queen is a Bee factory regardless of which physical
            // faction the original gameplay Level has assigned her.
            17
        } else if matches!(self, Self::Gate) {
            20
        } else if side == 0 {
            2
        } else if matches!(self, Self::Factories) {
            9
        } else {
            5
        }
    }

    fn support_label(self, side: usize) -> &'static str {
        match self.support_type(side) {
            2 => "Beehives",
            5 => "Carriers",
            9 => "Factories",
            17 => "Queens",
            20 => "Warp Gates",
            _ => "support ships",
        }
    }

    fn specialist_type(self, side: usize) -> u8 {
        self.specialist_type_at(side, 0)
    }

    fn specialist_type_at(self, side: usize, slot: usize) -> u8 {
        match self {
            Self::Miners => 4,
            Self::Scouts => 18,
            Self::ReconMiners => if slot % 2 == 0 { 18 } else { 4 },
            Self::Chargers => 0,
            Self::Siege => match slot % 3 {
                0 => 0, 1 => 10, _ => 22,
            },
            Self::Detonators => 22,
            _ if side == 0 => 18,
            _ => 10,
        }
    }

    fn support_count(self, total: usize) -> usize {
        (match self {
            Self::Fighters | Self::SourceClass(_) | Self::OriginalCombined => 0,
            Self::Balanced => total.div_ceil(4).min(8),
            Self::SupportHeavy => (total / 2).min(12),
            Self::Specialists => if total >= 4 { total.div_ceil(4).min(8) } else { 0 },
            Self::Gate | Self::Queen => usize::from(total >= 2),
            Self::Factories => total.div_ceil(4).min(8),
            Self::Miners | Self::Scouts | Self::ReconMiners |
            Self::Chargers | Self::FireBarges | Self::Siege | Self::Detonators => 0,
        }).min(total.saturating_sub(1 + self.specialist_count(total)))
    }

    fn specialist_count(self, total: usize) -> usize {
        if total < 2 { return 0; }
        match self {
            Self::Miners | Self::Scouts | Self::Chargers |
            Self::FireBarges | Self::Detonators => total.div_ceil(4).min(8),
            Self::ReconMiners | Self::Siege => total.div_ceil(4).max(2).min(8)
                .min(total.saturating_sub(1)),
            Self::Specialists => 1,
            _ => 0,
        }
    }
}

impl Objective {
    fn label(self) -> &'static str {
        match self {
            Self::Elimination => "Elimination",
            Self::Survival => "Defend Command Ship",
            Self::Extraction => "Escape to Extraction",
            Self::Withdrawal => "Withdraw Fleet (Concede Battle)",
            Self::Escort => "Deliver Command Convoy",
            Self::Demolition => "Destroy Enemy Objective",
            Self::TargetFlagship => "Hunt Enemy Flagship",
            Self::TargetFactory => "Destroy Enemy Factory",
            Self::TargetQueen => "Defeat Enemy Queen",
        }
    }

    fn source_boss(self) -> Option<(i32, i64, i64, u8)> {
        match self {
            // (attacking side, physical source ship, source SavedSquad, ship class)
            Self::TargetFactory => Some((1, 14, 104, 9)),
            Self::TargetQueen => Some((2, 13, 103, 17)),
            _ => None,
        }
    }
}

/// Existing durable network source configuration, supplied by the
/// operator as BEES_NATIVE_HIVEMIND_FLEET_CONFIG. Authentication secrets
/// remain environment-owned and are never included in the battle archive.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeHiveMindFleet {
    pub(super) network: Value,
    pub(super) opponent_id: u64,
    /// A distinct original BeesServer opponent for the second spectator
    /// faction. Both share the ONE authenticated Game and command socket.
    pub(super) second_opponent_id: Option<u64>,
    pub(super) initial_delay_seconds: i32,
    pub(super) controlled_side: i32,
}

impl NativeHiveMindFleet {
    pub(super) fn controls(&self, side: i32) -> bool {
        self.controlled_side == 0 || self.controlled_side == side
    }

    pub(super) fn opponent_for_side(&self, side: i32) -> u64 {
        if self.controlled_side == 0 && side == 2 {
            self.second_opponent_id.expect("two-faction HiveMind profile was validated")
        } else {
            self.opponent_id
        }
    }
}

fn has_hivemind_profile(save_root: &Path) -> bool {
    std::env::var_os("BEES_NATIVE_HIVEMIND_FLEET_CONFIG").is_some() ||
        save_root.join("hivemind-fleet.json").exists()
}

pub(super) fn configured_hivemind_fleet(save_root: &Path)
    -> Result<Option<NativeHiveMindFleet>, Box<dyn Error>>
{
    // Match the existing saved LAN host configuration: a portable native
    // game discovers its own settings without demanding process-global
    // environment edits. An explicit environment path overrides the
    // profile for automation, Windows services and external launchers.
    let override_path = std::env::var_os("BEES_NATIVE_HIVEMIND_FLEET_CONFIG");
    let path = override_path.as_ref().map_or_else(
        || save_root.join("hivemind-fleet.json"),
        |path| PathBuf::from(path.as_os_str()));
    if !path.exists() && override_path.is_none() { return Ok(None); }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() ||
        metadata.len() == 0 || metadata.len() > 32_768
    {
        return Err(invalid("HiveMind fleet settings must be a regular JSON file under 32 KiB").into());
    }
    let config: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let opponent_id = config["opponent_id"].as_u64()
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("HiveMind fleet needs a source opponent_id"))?;
    let second_opponent_id = config.get("second_opponent_id")
        .map(|value| value.as_u64().filter(|&id|
            id > 0 && id != opponent_id
        ).ok_or_else(|| invalid("second HiveMind opponent must be positive and distinct")))
        .transpose()?;
    let initial_delay_seconds = config.get("initial_command_delay_seconds")
        .map(|value| value.as_i64().and_then(|n| i32::try_from(n).ok()))
        .unwrap_or(Some(0))
        .filter(|&seconds| seconds >= 0)
        .ok_or_else(|| invalid("HiveMind initial command delay must be a nonnegative int32"))?;
    let mut network = config.get("hivemind").cloned()
        .ok_or_else(|| invalid("HiveMind fleet config needs an existing HiveMind run configuration"))?;
    if !config.as_object().is_some_and(|obj|
            obj.keys().all(|key| matches!(key.as_str(),
                "hivemind" | "opponent_id" | "second_opponent_id" |
                "initial_command_delay_seconds")))
    {
        return Err(invalid("HiveMind fleet has unknown configuration fields").into());
    }
    network.as_object_mut()
        .ok_or_else(|| invalid("HiveMind network settings must be an object"))?
        .insert("issue_source_commands".to_owned(), json!(true));
    let validated: HiveMindConfig = serde_json::from_value(network.clone())?;
    if validated.endpoint.trim().is_empty() || validated.user_id == 0 ||
        !validated.version.is_finite() || validated.version <= 0.0 ||
        validated.reconnect_game_id.is_some()
    {
        return Err(invalid("new HiveMind fleet needs a valid endpoint, user and fresh server Game").into());
    }
    Ok(Some(NativeHiveMindFleet {
        network, opponent_id, second_opponent_id,
        initial_delay_seconds, controlled_side: 0,
    }))
}

#[derive(Clone)]
pub(super) struct FleetChoice {
    /// None preserves the source's two human-controlled factions.
    player_side: Option<i32>,
    fleet_sizes: [usize; 2],
    squad_sizes: [usize; 2],
    specialist_squad_sizes: [usize; 2],
    mix: [FleetMix; 2],
    /// Authenticated original Challenge hull, copied into a new FreePlay
    /// scene before the battle's immutable source checkpoint is committed.
    queen_archetype: Option<Value>,
    factory_archetype: Option<Value>,
    source_fighter: [Option<Value>; 2],
    /// Ordinary source-authored combat classes, used by the unified
    /// physical fleet roster instead of a synthetic Mixed Fleet policy.
    original_fighters: [Vec<Value>; 2],
    /// Canonical original campaign archetypes for support, specialists,
    /// and starter ships; demo archetypes remain only for sandbox games.
    original_hulls: [Vec<Value>; 2],
    original_mining_asteroid: Option<Value>,
    original_map_object: Option<Value>,
    stock_physics: Option<StockFreeplayPhysics>,
    carrier_deck: CarrierDeck,
    environment: BattleEnvironment,
    /// Existing SavedSquad colors and shooting strategy IDs.
    colors: [Option<[u8; 3]>; 2],
    shooting_priorities: [u8; 2],
    ai_both: bool,
    /// Headless benchmark allocation is independent of native game AI.
    /// FishTank spectators use both scripted factions but still need
    /// ordinary one-World gameplay, replay and durable crash recovery.
    benchmark: bool,
    spectator_episodes: usize,
    ai_tactics: [AiTactics; 2],
    hivemind: Option<NativeHiveMindFleet>,
    objective: Objective,
    reinforcements: ReinforcementPattern,
    /// Mission ownership is independent of whose input commands this host
    /// accepts. Both local/remote players retain full command permissions.
    objective_side: Option<i32>,
    benchmark_worlds: usize,
    benchmark_workers: usize,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn choose(
    save_root: &Path, queen_archetype: Option<&Value>,
    factory_archetype: Option<&Value>, sources: &OriginalGameSources,
) -> Result<Option<FleetChoice>, Box<dyn Error>> {
    choose_for_preferred_side(
        save_root, None, queen_archetype, factory_archetype, sources,
    )
}

/// Original FreePlay SwitchSides leaves the active Level and opens Squad
/// Maker with the other faction selected. The player's existing physical
/// world is never re-owned while it is running.
pub(super) fn choose_for_preferred_side(
    save_root: &Path, preferred_side: Option<i32>,
    queen_archetype: Option<&Value>, factory_archetype: Option<&Value>,
    sources: &OriginalGameSources,
) -> Result<Option<FleetChoice>,Box<dyn Error>> {
    let fighters = &sources.ships;
    if preferred_side.is_some_and(|side|!matches!(side,1|2)) {
        return Err(invalid("preferred Fleet Builder side must be Bee or Human").into());
    }
    let has_network = has_hivemind_profile(save_root);
    let mut choices = vec![
        ("Bees commander vs Human AI", "  [Player side 1]"),
        ("Humans commander vs Bee AI", "  [Player side 2]"),
        ("Two local commanders", "  [Both factions]"),
        ("Watch AI vs AI battle", "  [Original physical game; spectator view]"),
    ];
    if has_network {
        choices.extend([
            ("Bees commander vs Human HiveMind", "  [Live network command AI]"),
            ("Humans commander vs Bee HiveMind", "  [Live network command AI]"),
            ("Watch HiveMind vs HiveMind", "  [Two distinct server opponents; one physical game]"),
        ]);
    }
    let rows = choices.iter().map(|(title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selection = usize::from(preferred_side == Some(2));
    let Some(mode) = select_library(&rows, &mut selection, false)? else {
        return Ok(None);
    };
    let Some(fleet_sizes) = choose_sizes()? else { return Ok(None); };
    // Shared-screen play and spectators use an unfiltered viewpoint.
    let Some(environment) = choose_environment(
        fleet_sizes, sources.stock_physics.is_some(), !matches!(mode, 2 | 3 | 6), false,
    )? else { return Ok(None); };
    let Some(mix) = choose_mix(
        fleet_sizes, environment.mining.enabled(), environment.arena_size, queen_archetype.is_some(),
        factory_archetype.is_some(), sources,
    )? else { return Ok(None); };
    let Some(original_roster) = choose_original_composition(mix, fleet_sizes, fighters)?
        else { return Ok(None); };
    let Some((colors, shooting_priorities)) = choose_squad_preferences()? else { return Ok(None); };
    let Some(carrier_deck) = choose_carrier_deck(fleet_sizes, mix, sources)? else { return Ok(None); };
    let Some(squad_sizes) = choose_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let Some(specialist_squad_sizes) =
        choose_specialist_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let mut ai_tactics = [AiTactics::Aggressive; 2];
    for side in 0..2_usize {
        let scripted = mode == 3 ||
            (mode == 0 && side == 1) || (mode == 1 && side == 0);
        if scripted {
            let Some(value) = choose_ai_tactics(
                side, matches!(mix[side], FleetMix::Gate),
            )? else { return Ok(None); };
            ai_tactics[side] = value;
        }
    }
    let spectator_episodes = if matches!(mode, 3 | 6) {
        let Some(count) = choose_resource(
            "AI-vs-AI battles in this spectator session", &[1, 4, 16, 64],
        )? else { return Ok(None); };
        count
    } else { 1 };
    let Some(objective) = choose_objective(mix, sources)? else { return Ok(None); };
    let player_side = match mode {
        0 | 4 => Some(1),
        1 | 5 => Some(2),
        _ => None,
    };
    let hivemind = match mode {
        4 | 5 => Some(NativeHiveMindFleet {
            controlled_side: if mode == 4 { 2 } else { 1 },
            ..configured_hivemind_fleet(save_root)?
                .ok_or_else(|| invalid("selected HiveMind profile vanished"))?
        }),
        6 => {
            let configured = configured_hivemind_fleet(save_root)?
                .ok_or_else(|| invalid("two-faction HiveMind profile vanished"))?;
            if configured.second_opponent_id.is_none() {
                return Err(invalid(
                    "HiveMind-vs-HiveMind requires a distinct second_opponent_id in hivemind-fleet.json",
                ).into());
            }
            Some(NativeHiveMindFleet { controlled_side: 0, ..configured })
        }
        _ => None,
    };
    let objective_side = match objective {
        Objective::Elimination => None,
        Objective::TargetFactory => Some(1),
        Objective::TargetQueen => Some(2),
        _ => {
            // A local player can own the mission OR intercept an AI-owned
            // objective. The same playable objective-side choice already
            // exists for LAN and fixed native evaluations.
            let Some(side) = choose_objective_side()? else { return Ok(None); };
            Some(side)
        },
    };
    let reinforcements = if matches!(objective, Objective::Survival) {
        // Preserve the original dedicated incoming-enemy wave objective.
        ReinforcementPattern::AllAtStart
    } else {
        let reserved_side = if matches!(objective, Objective::Withdrawal) {
            objective_side.map(|side| (side - 1) as usize)
        } else {
            // Named factory / queen must be present before first tick.
            objective.source_boss().map(|(attacker, _, _, _)|
                (2 - attacker) as usize)
        };
        let escaping_side = objective_side
            .filter(|_| matches!(objective, Objective::Extraction | Objective::Withdrawal))
            .map(|side| (side - 1) as usize);
        let Some(pattern) = choose_reinforcements(
            fleet_sizes, reserved_side, escaping_side,
        )? else {
            return Ok(None);
        };
        pattern
    };
    Ok(Some(FleetChoice {
        player_side, fleet_sizes, squad_sizes, specialist_squad_sizes, mix, queen_archetype: queen_archetype.cloned(),
        factory_archetype: factory_archetype.cloned(),
        source_fighter: std::array::from_fn(|side|
            match mix[side] {
                FleetMix::SourceClass(kind) => fighters[side].iter()
                    .find(|ship| ship["ship_type"] == kind).cloned(),
                FleetMix::OriginalCombined => original_roster[side].first().cloned(),
                _ => None,
            }),
        original_fighters: original_roster,
        original_hulls: fighters.clone(),
        original_mining_asteroid: sources.mining_asteroid.clone(),
        original_map_object: sources.map_object.clone(),
        stock_physics: sources.stock_physics,
        carrier_deck, environment, colors, shooting_priorities,
        ai_both: matches!(mode, 3 | 6), benchmark: false, spectator_episodes, ai_tactics, hivemind, objective,
        reinforcements, objective_side, benchmark_worlds: 1, benchmark_workers: 1,
    }))
}

/// The existing private host authenticates a separate remote commander
/// per side; no new network controller, simulation or permission model.
pub(super) fn choose_multiplayer(
    authenticated_side: Option<i32>, spectator_available: bool, save_root: &Path,
    queen_archetype: Option<&Value>, factory_archetype: Option<&Value>,
    sources: &OriginalGameSources,
) -> Result<Option<FleetChoice>, Box<dyn Error>> {
    let fighters = &sources.ships;
    // The native host's authenticated token map is the sole authority
    // over player sides. With only one commander, the other side can use
    // the SAME source-scripted FreePlay squad director as local games;
    // HiveMind remains an independent explicit option when configured.
    let opponent_mode = if authenticated_side.is_some() {
        let hive_available = has_hivemind_profile(save_root);
        let rows = [
            BattleMenuRow { title: "Remote commander vs native game AI",
                status: "  [Original scripted FreePlay squads]", unlocked: true },
            BattleMenuRow { title: "Remote commander vs HiveMind",
                status: "  [Existing authenticated socket AI]",
                unlocked: hive_available },
            BattleMenuRow { title: "Watch native AI vs AI battles",
                status: "  [Read-only authenticated spectators; source Fish Tank]",
                unlocked: spectator_available },
            BattleMenuRow { title: "Watch HiveMind vs HiveMind",
                status: "  [Two configured socket opponents; read-only spectators]",
                unlocked: hive_available && spectator_available },
        ];
        let mut selected = 0_usize;
        let Some(mode) = select_library(&rows, &mut selected, false)?
            else { return Ok(None); };
        if (mode == 1 || mode == 3) && !hive_available {
            return Err(invalid("native HiveMind opponent requires a configured profile").into());
        }
        if (mode == 2 || mode == 3) && !spectator_available {
            return Err(invalid("hosted AI viewing needs private spectator credentials").into());
        }
        mode + 1
    } else if spectator_available {
        // Independent commander tokens can still host Fish Tank for both
        // spectator factions. Only the selected source fleet determines
        // whether there are any real human-commandable squads; a token
        // cannot promote AI ships to player ownership.
        let hive_available = has_hivemind_profile(save_root);
        let rows = [
            BattleMenuRow { title: "Two remote commanders",
                status: "  [Original Bees and Humans player squads]",
                unlocked: true },
            BattleMenuRow { title: "Watch native AI vs AI battles",
                status: "  [Both sides have independent viewer invitations]",
                unlocked: true },
            BattleMenuRow { title: "Watch HiveMind vs HiveMind",
                status: "  [Two configured opponents; spectator-only World]",
                unlocked: hive_available },
        ];
        let mut selected = 0_usize;
        let Some(mode) = select_library(&rows, &mut selected, false)?
            else { return Ok(None); };
        if mode == 2 && !hive_available {
            return Err(invalid("hosted HiveMind opponents need a configured profile").into());
        }
        [0, 3, 4][mode]
    } else {
        // Without independently scoped viewer secrets the two player
        // tokens still represent exactly two genuine commander seats.
        0
    };
    let use_scripted_ai = opponent_mode == 1;
    let use_hivemind = opponent_mode == 2;
    let watch_scripted_ai = opponent_mode == 3;
    let watch_hivemind = opponent_mode == 4;
    let hivemind = if use_hivemind || watch_hivemind {
        let configured = configured_hivemind_fleet(save_root)?
            .ok_or_else(|| invalid("selected HiveMind profile vanished"))?;
        if watch_hivemind && configured.second_opponent_id.is_none() {
            return Err(invalid(
                "hosted HiveMind-vs-HiveMind requires a distinct second_opponent_id",
            ).into());
        }
        Some(NativeHiveMindFleet {
            controlled_side: if watch_hivemind { 0 } else {
                3 - authenticated_side.expect("one authorized remote commander")
            },
            ..configured
        })
    } else { None };
    let Some(fleet_sizes) = choose_sizes()? else { return Ok(None); };
    // Remote commanders can each have a separately filtered viewpoint.
    let Some(environment) = choose_environment(
        fleet_sizes, sources.stock_physics.is_some(), !watch_scripted_ai && !watch_hivemind, false,
    )? else { return Ok(None); };
    let Some(mix) = choose_mix(fleet_sizes, environment.mining.enabled(), environment.arena_size,
        queen_archetype.is_some(), factory_archetype.is_some(), sources)? else { return Ok(None); };
    let Some(original_roster) = choose_original_composition(mix, fleet_sizes, fighters)?
        else { return Ok(None); };
    let Some((colors, shooting_priorities)) = choose_squad_preferences()? else { return Ok(None); };
    let Some(carrier_deck) = choose_carrier_deck(fleet_sizes, mix, sources)? else { return Ok(None); };
    let Some(squad_sizes) = choose_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let Some(specialist_squad_sizes) =
        choose_specialist_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let mut ai_tactics = [AiTactics::Aggressive; 2];
    for side in 0..2_usize {
        let scripted = watch_scripted_ai || (
            use_scripted_ai && authenticated_side != Some(side as i32 + 1)
        );
        if scripted {
            let Some(doctrine) = choose_ai_tactics(
                side, matches!(mix[side], FleetMix::Gate),
            )? else { return Ok(None); };
            ai_tactics[side] = doctrine;
        }
    }
    let spectator_episodes = if watch_scripted_ai || watch_hivemind {
        let Some(count) = choose_resource(
            "AI-vs-AI battles in this hosted spectator session",
            &[1, 4, 16, 64],
        )? else { return Ok(None); };
        count
    } else { 1 };
    let Some(objective) = choose_objective(mix, sources)? else { return Ok(None); };
    let objective_side = match objective {
        Objective::Elimination => None,
        Objective::TargetFactory => Some(1),
        Objective::TargetQueen => Some(2),
        _ => {
            let Some(side) = choose_objective_side()? else { return Ok(None); };
            Some(side)
        },
    };
    let reinforcements = if matches!(objective, Objective::Survival) {
        ReinforcementPattern::AllAtStart
    } else {
        let reserved_side = if matches!(objective, Objective::Withdrawal) {
            objective_side.map(|side| (side - 1) as usize)
        } else {
            // Named factory / queen must be present before first tick.
            objective.source_boss().map(|(attacker, _, _, _)|
                (2 - attacker) as usize)
        };
        let escaping_side = objective_side
            .filter(|_| matches!(objective, Objective::Extraction | Objective::Withdrawal))
            .map(|side| (side - 1) as usize);
        let Some(pattern) = choose_reinforcements(
            fleet_sizes, reserved_side, escaping_side,
        )? else {
            return Ok(None);
        };
        pattern
    };
    Ok(Some(FleetChoice {
        player_side: if use_hivemind || use_scripted_ai {
            authenticated_side
        } else { None },
        fleet_sizes, squad_sizes, specialist_squad_sizes, mix, queen_archetype: queen_archetype.cloned(),
        factory_archetype: factory_archetype.cloned(),
        source_fighter: std::array::from_fn(|side|
            match mix[side] {
                FleetMix::SourceClass(kind) => fighters[side].iter()
                    .find(|ship| ship["ship_type"] == kind).cloned(),
                FleetMix::OriginalCombined => original_roster[side].first().cloned(),
                _ => None,
            }),
        original_fighters: original_roster,
        original_hulls: fighters.clone(),
        original_mining_asteroid: sources.mining_asteroid.clone(),
        original_map_object: sources.map_object.clone(),
        stock_physics: sources.stock_physics,
        carrier_deck, environment, colors, shooting_priorities,
        ai_both: watch_scripted_ai || watch_hivemind,
        benchmark: false,
        spectator_episodes,
        ai_tactics,
        hivemind, objective, reinforcements, objective_side,
        benchmark_worlds: 1, benchmark_workers: 1,
    }))
}

/// The actual headless native runner measures steps/s and wall time with
/// exactly the same collision, command and ship code used in windowed play.
pub(super) fn choose_benchmark(
    queen_archetype: Option<&Value>, factory_archetype: Option<&Value>,
    sources: &OriginalGameSources,
) -> Result<Option<FleetChoice>, Box<dyn Error>> {
    let fighters = &sources.ships;
    let Some(fleet_sizes) = choose_sizes()? else { return Ok(None); };
    let Some(environment) = choose_environment(
        fleet_sizes, sources.stock_physics.is_some(), true, true,
    )? else { return Ok(None); };
    let Some(mix) = choose_mix(fleet_sizes, environment.mining.enabled(), environment.arena_size,
        queen_archetype.is_some(), factory_archetype.is_some(), sources)? else { return Ok(None); };
    let Some(original_roster) = choose_original_composition(mix, fleet_sizes, fighters)?
        else { return Ok(None); };
    let Some((colors, shooting_priorities)) = choose_squad_preferences()? else { return Ok(None); };
    let Some(carrier_deck) = choose_carrier_deck(fleet_sizes, mix, sources)? else { return Ok(None); };
    let Some(squad_sizes) = choose_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let Some(specialist_squad_sizes) =
        choose_specialist_squad_sizes(fleet_sizes, mix)? else { return Ok(None); };
    let mut ai_tactics = [AiTactics::Aggressive; 2];
    for side in 0..2 {
        // The headless benchmark must use exactly the same available AI
        // doctrine set as playable native battles. In particular, the
        // source FullRetreat command requires a real allied WarpGate.
        let Some(value) = choose_ai_tactics(
            side, matches!(mix[side], FleetMix::Gate),
        )? else { return Ok(None); };
        ai_tactics[side] = value;
    }
    let Some(objective) = choose_objective(mix, sources)? else { return Ok(None); };
    let objective_side = match objective {
        Objective::Elimination => None,
        Objective::TargetFactory => Some(1),
        Objective::TargetQueen => Some(2),
        _ => {
            let Some(side) = choose_objective_side()? else { return Ok(None); };
            Some(side)
        },
    };
    // The same published real-wave scenario can be profiled across many
    // arenas, so dynamic admission costs are measurable rather than guessed.
    let reinforcements = if matches!(objective, Objective::Survival) {
        ReinforcementPattern::AllAtStart
    } else {
        let reserved_side = if matches!(objective, Objective::Withdrawal) {
            objective_side.map(|side| (side - 1) as usize)
        } else {
            // Named factory / queen must be present before first tick.
            objective.source_boss().map(|(attacker, _, _, _)|
                (2 - attacker) as usize)
        };
        let escaping_side = objective_side
            .filter(|_| matches!(objective, Objective::Extraction | Objective::Withdrawal))
            .map(|side| (side - 1) as usize);
        let Some(pattern) = choose_reinforcements(
            fleet_sizes, reserved_side, escaping_side,
        )? else {
            return Ok(None);
        };
        pattern
    };
    let Some(worlds) = choose_resource("Concurrent physical arenas",
        &[1, 2, 4, 8, 16, 32])? else { return Ok(None); };
    let workers = [1, 2, 4, 8, 16, 32].into_iter()
        .filter(|&count| count <= worlds).collect::<Vec<_>>();
    let Some(threads) = choose_resource("CPU physics workers", &workers)?
        else { return Ok(None); };
    Ok(Some(FleetChoice {
        player_side: None, fleet_sizes, squad_sizes, specialist_squad_sizes, mix, queen_archetype: queen_archetype.cloned(),
        factory_archetype: factory_archetype.cloned(),
        source_fighter: std::array::from_fn(|side|
            match mix[side] {
                FleetMix::SourceClass(kind) => fighters[side].iter()
                    .find(|ship| ship["ship_type"] == kind).cloned(),
                FleetMix::OriginalCombined => original_roster[side].first().cloned(),
                _ => None,
            }),
        original_fighters: original_roster,
        original_hulls: fighters.clone(),
        original_mining_asteroid: sources.mining_asteroid.clone(),
        original_map_object: sources.map_object.clone(),
        stock_physics: sources.stock_physics,
        carrier_deck, environment, colors, shooting_priorities,
        ai_both: true,
        benchmark: true,
        spectator_episodes: 1,
        ai_tactics, hivemind: None, objective, objective_side,
        reinforcements, benchmark_worlds: worlds, benchmark_workers: threads,
    }))
}

/// All 40 source shooting strategies and the original saved-squad
/// color palette are part of the built playable roster, not presentation
/// state layered on top of the simulation. The clone and restart paths
/// consume these exact scene bytes without any second squad builder.
fn choose_squad_preferences()
    -> Result<Option<([Option<[u8; 3]>; 2], [u8; 2])>, Box<dyn Error>>
{
    let mut colors = [None; 2];
    let mut strategies = [1; 2];
    for side in 0..2 {
        let faction = if side == 0 { "Bee" } else { "Human" };
        let color_titles = std::iter::once(format!("{faction}: source squad colors"))
            .chain(SQUAD_COLORS.iter().map(|&rgb| format!(
                "{faction}: custom #{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2],
            ))).collect::<Vec<_>>();
        let color_rows = color_titles.iter().map(|title| BattleMenuRow {
            title, status: "Original SavedSquad artwork palette", unlocked: true,
        }).collect::<Vec<_>>();
        let mut initial = 0;
        let Some(color) = select_library(&color_rows, &mut initial, false)? else {
            return Ok(None);
        };
        colors[side] = color.checked_sub(1).map(|index| SQUAD_COLORS[index]);

        let titles = SHOOTING_STRATEGIES.iter().enumerate().map(|(index, name)|
            format!("{faction} squad targeting {}: {name}", index + 1)
        ).collect::<Vec<_>>();
        let rows = titles.iter().map(|title| BattleMenuRow {
            title, status: "Original automatic weapon target priority", unlocked: true,
        }).collect::<Vec<_>>();
        let mut initial = 0;
        let Some(choice) = select_library(&rows, &mut initial, false)? else {
            return Ok(None);
        };
        strategies[side] = u8::try_from(choice + 1)
            .expect("source has exactly 40 shooting priorities");
    }
    Ok(Some((colors, strategies)))
}

fn new_environment_seed() -> io::Result<u64> {
    let mut seed = [0; 8];
    getrandom::getrandom(&mut seed).map_err(|_|
        invalid("original FreePlay environment needs a random seed"))?;
    Ok(u64::from_le_bytes(seed))
}

fn choose_environment(
    fleet_sizes: [usize; 2], stock: bool, allow_fog: bool, benchmark: bool,
) -> Result<Option<BattleEnvironment>, Box<dyn Error>> {
    use EnvironmentOption::{Fixed, Random};

    let Some(setup) = choose_terrain(fleet_sizes, stock)? else { return Ok(None); };
    let seed = if stock && !benchmark { new_environment_seed()? } else { BENCHMARK_SEED };
    let mut random = environment_random(seed);
    let (terrain, random_level) = match setup {
        TerrainSetup::Fixed(terrain) => (terrain, false),
        TerrainSetup::RandomCover => {
            let terrain = if random.unity_next(2) == 0 { Terrain::RandomCover } else { Terrain::Open };
            (terrain, false)
        }
        TerrainSetup::RandomLevel => (Terrain::Open, true),
    };
    let planet = if random_level {
        Random
    } else {
        let Some(planet) = choose_planet(stock)? else { return Ok(None); };
        planet
    };
    let map_background = match planet {
        Fixed(backdrop) => backdrop,
        Random => SourceMap::random_backdrop(&mut random, terrain.minimum_arena())?,
    };
    let (arena_size, lethal_borders, original_map) = if random_level {
        (Some(original_planet_size(map_background)?), false, true)
    } else {
        let Some(arena) = choose_arena_size(terrain, map_background, stock)? else { return Ok(None); };
        arena
    };
    let asteroids = if random_level {
        Random
    } else {
        let Some(asteroids) = choose_collision_asteroid_timer(stock)? else { return Ok(None); };
        asteroids
    };
    let asteroid_timer = match asteroids {
        Fixed(timer) => timer,
        Random => if random_collision_asteroids(&mut random, terrain.has_static_obstacles()) {
            let timer = stock_collision_asteroids()?.timer(1);
            Some([timer.minimum_seconds as u32, timer.maximum_seconds as u32])
        } else { None },
    };
    let visibility = if !allow_fog {
        Fixed(false)
    } else if random_level {
        Random
    } else {
        let Some(visibility) = choose_visibility(stock)? else { return Ok(None); };
        visibility
    };
    let fog_of_war = match visibility {
        Fixed(enabled) => enabled,
        Random => random_fog(&mut random),
    };
    let mineral_option = if random_level {
        Random
    } else {
        let Some(mineral_option) = choose_mining_field(terrain, arena_size, original_map, stock)?
            else { return Ok(None); };
        mineral_option
    };
    let mining = match mineral_option {
        Fixed(field) => field,
        Random => {
            let obstacles = terrain.has_static_obstacles() || terrain.initial_asteroids() > 0
                || asteroid_timer.is_some();
            if random_mining(&mut random, obstacles) {
                MiningField::Original
            } else {
                MiningField::Disabled
            }
        }
    };
    let used_random = !matches!(setup, TerrainSetup::Fixed(_)) ||
        matches!(terrain, Terrain::RandomCover) ||
        matches!(planet, Random) || matches!(asteroids, Random)
        || matches!(visibility, Random) || matches!(mineral_option, Random);
    Ok(Some(BattleEnvironment {
        terrain, map_background, fog_of_war, asteroid_timer, mining, arena_size,
        lethal_borders, original_map, seed: used_random.then_some(seed),
    }))
}

/// Choose the source planetary artwork and regional soundtrack. The
/// physical map is selected separately.
fn choose_planet(stock: bool)
    -> Result<Option<EnvironmentOption<NativeMapBackdrop>>, Box<dyn Error>>
{
    use EnvironmentOption::{Fixed, Random};
    let mut planets = vec![
        (Fixed(NativeMapBackdrop::Pluto), "Pluto", "Original 512-unit planet"),
        (Fixed(NativeMapBackdrop::Neptune), "Neptune", "Original 1024-unit planet"),
        (Fixed(NativeMapBackdrop::Titania), "Titania", "Original 512-unit moon"),
        (Fixed(NativeMapBackdrop::Uranus), "Uranus", "Original 1024-unit planet with rings"),
    ];
    if stock {
        planets.push((Random, "Random planet", "  [Choose an original planet that fits the terrain]"));
    }
    let rows = planets.iter().map(|(_, title, caption)| BattleMenuRow {
        title, status: caption, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| planets[index].0))
}

fn choose_visibility(stock: bool) -> Result<Option<EnvironmentOption<bool>>, Box<dyn Error>> {
    use EnvironmentOption::{Fixed, Random};
    let mut options = vec![
        (Fixed(false), "All visible", "  [No fog of war]"),
        (Fixed(true), "Fog of war", "  [Source ship vision and discovery]"),
    ];
    if stock {
        options.push((Random, "Random visibility", "  [Equal chance of fog or full visibility]"));
    }
    let rows = options.iter().map(|(_, title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| options[index].0))
}

fn choose_mining_field(
    terrain: Terrain, arena_size: Option<u32>, original_map: bool, stock: bool,
) -> Result<Option<EnvironmentOption<MiningField>>, Box<dyn Error>> {
    use EnvironmentOption::{Fixed, Random};
    let spacious = arena_size.is_some_and(|size| size >= 512);
    if matches!(terrain, Terrain::Cover | Terrain::DenseCover | Terrain::RandomCover) && !spacious {
        return Ok(Some(Fixed(MiningField::Disabled)));
    }
    let mut choices = vec![(Fixed(MiningField::Disabled), "No mineral deposits", "")];
    if original_map || matches!(terrain, Terrain::Named(..)) {
        choices.push((Fixed(MiningField::Original), "Original mineral field",
            "  [1–5 deposits from the original palette]"));
    }
    if stock {
        choices.push((Random, "Random minerals", "  [May appear without obstacles or asteroids]"));
    }
    // Fixed deposits require authored cover to resolve their clearance at setup.
    if !matches!(terrain, Terrain::Named(..)) &&
        !(original_map && matches!(terrain, Terrain::RandomCover))
    {
        choices.push((Fixed(MiningField::Fixed(2)), "Two mineable asteroids", ""));
        if spacious {
            choices.push((Fixed(MiningField::Fixed(8)), "Eight mineable asteroids", ""));
            choices.push((Fixed(MiningField::Fixed(16)), "Sixteen mineable asteroids", ""));
        }
    }
    let rows = choices.iter().map(|(_, title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| choices[index].0))
}

fn choose_resource(label: &str, options: &[usize]) -> Result<Option<usize>, Box<dyn Error>> {
    let titles = options.iter().map(|count| format!("{count}  |  {label}"))
        .collect::<Vec<_>>();
    let rows = titles.iter().map(|title| BattleMenuRow {
        title, status: "  [Measured allocation]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0_usize;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| options[index]))
}

fn choose_sizes() -> Result<Option<[usize; 2]>, Box<dyn Error>> {
    let mut fleet_sizes = [1_usize, 1_usize];
    for (index, title) in ["Bees fleet", "Humans fleet"].into_iter().enumerate() {
        let descriptions = FLEET_SIZES.iter().map(|&size|
            format!("{size} ships  |  {title}{}",
                if size > 64 { "  |  Original classes on large maps" } else { "" })
        ).collect::<Vec<_>>();
        let rows = descriptions.iter().map(|description| BattleMenuRow {
            title: description, status: "  [Physical ships]", unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0_usize;
        let Some(choice) = select_library(&rows, &mut selected, false)? else {
            return Ok(None);
        };
        fleet_sizes[index] = FLEET_SIZES[choice];
    }
    Ok(Some(fleet_sizes))
}

/// Source-authoritative SquadMaker mix selection. Counts affect only
/// how many already-authored physical ships are admitted, not their
/// combat stats, skills, AI, or native PPO rollout path.
fn choose_original_composition(
    mix: [FleetMix; 2], sizes: [usize; 2], fighters: &[Vec<Value>; 2],
) -> Result<Option<[Vec<Value>; 2]>, Box<dyn Error>> {
    let mut roster = [Vec::new(), Vec::new()];
    for side in 0..2 {
        if !matches!(mix[side], FleetMix::OriginalCombined) { continue; }
        let available = fighters[side].iter().filter(|ship|
            ship["ship_type"].as_u64().is_some_and(|kind|
                original_regular_class(side, kind as u8))
        ).collect::<Vec<_>>();
        if available.len() < 2 || sizes[side] < 2 || sizes[side] > 128 {
            return Err(invalid("source original mix has no valid physical class selection").into());
        }
        let mut remaining = sizes[side];
        for (index, source) in available.iter().enumerate() {
            let count = if index + 1 == available.len() {
                remaining
            } else if remaining == 0 {
                0
            } else {
                let mut counts = vec![0_usize, 1, 2, 4, 8, 16, 32, 64, 128,
                    remaining / (available.len() - index), remaining];
                counts.retain(|count| *count <= remaining);
                counts.sort_unstable();
                counts.dedup();
                let kind = source["ship_type"].as_u64()
                    .ok_or_else(|| invalid("original mixed hull has no source class"))?;
                let codex: Value = serde_json::from_str(include_str!(
                    "../../../assets/ship-codex.json"
                ))?;
                let name = codex["ships"][kind as usize]["name"].as_str()
                    .ok_or_else(|| invalid("original mixed class has no native Codex entry"))?;
                // Keep only a few meaningful count choices regardless of
                // fleet size. The final class receives remaining capacity.
                let names = counts.iter().map(|count| format!(
                    "{count} {name}  |  {} slots remaining",
                    remaining - count,
                )).collect::<Vec<_>>();
                let rows = names.iter().zip(&counts).map(|(name, count)| BattleMenuRow {
                    title: name,
                    status: if *count == 0 { "  [Do not include this class]" }
                        else { "  [Real physical ships]" },
                    unlocked: true,
                }).collect::<Vec<_>>();
                let mut selected = counts.iter().position(|count|
                    *count == remaining / (available.len() - index)).unwrap_or(0);
                let Some(choice) = select_library(&rows, &mut selected, false)?
                    else { return Ok(None); };
                counts[choice]
            };
            remaining -= count;
            roster[side].extend(std::iter::repeat_with(|| (**source).clone()).take(count));
        }
        if remaining != 0 || roster[side].len() != sizes[side] {
            return Err(invalid("original mixed fleet lost its authored physical ship count").into());
        }
    }
    Ok(Some(roster))
}

fn choose_mix(
    fleet_sizes: [usize; 2], mining_field: bool, arena_size: Option<u32>,
    bee_queen_unlocked: bool, factory_available: bool,
    sources: &OriginalGameSources,
) -> Result<Option<[FleetMix; 2]>, Box<dyn Error>>
{
    let fighters = &sources.ships;
    let stock = sources.stock_physics.is_some();
    let mut choices = [FleetMix::Fighters; 2];
    for side in 0..2 {
        let total = fleet_sizes[side];
        // The dense 10x15 large-fleet layout is sourced from 6x6 Wasp
        // and Gunship sprites. Its 12-unit grid cannot fit the source
        // Beehive's 34-unit sprite or a 19-unit Fire Barge without
        // physical overlap. Keep that benchmark honest and deterministic.
        if total > 64 && !arena_size.is_some_and(|size| size >= 512) {
            continue;
        }
        let support_name = if side == 0 { "Beehives" } else { "Carriers" };
        let mut options = vec![
            (FleetMix::Fighters, format!("{total} fighters  |  No support")),
            (FleetMix::Balanced, format!(
                "{} fighters, {} {support_name}  |  Balanced",
                total - FleetMix::Balanced.support_count(total),
                FleetMix::Balanced.support_count(total),
            )),
            (FleetMix::SupportHeavy, format!(
                "{} fighters, {} {support_name}  |  Support-heavy",
                total - FleetMix::SupportHeavy.support_count(total),
                FleetMix::SupportHeavy.support_count(total),
            )),
            (FleetMix::Specialists, format!(
                "{} fighters, 1 {}, {} {support_name}  |  Specialist",
                total - FleetMix::Specialists.support_count(total) - 1,
                if side == 0 { "Scout" } else { "Fire Barge" },
                FleetMix::Specialists.support_count(total),
            )),
        ];
        if total == 1 || total > 64 { options.truncate(1); }
        if total <= 128 {
            let codex: Value = serde_json::from_str(include_str!(
                "../../../assets/ship-codex.json"
            ))?;
            for ship in &fighters[side] {
                let Some(kind) = ship["ship_type"].as_u64()
                    .and_then(|kind| u8::try_from(kind).ok())
                else { continue };
                if !original_regular_class(side, kind) { continue; }
                if (side == 0 && kind == 21) || (side == 1 && kind == 13) {
                    continue; // already offered as the source default
                }
                let name = codex["ships"][usize::from(kind)]["name"].as_str()
                    .ok_or_else(|| invalid("source fighter has no original Codex name"))?;
                options.push((FleetMix::SourceClass(kind), format!(
                    "{total} {name} ships  |  Original physical class",
                )));
            }
            if total > 1 && fighters[side].iter().filter(|ship|
                ship["ship_type"].as_u64().is_some_and(|kind|
                    original_regular_class(side, kind as u8))
            ).count() > 1 {
                options.push((
                    FleetMix::OriginalCombined,
                    format!("{total} mixed original vessels  |  All sourced classes"),
                ));
            }
        }
        if total == 1 || total > 64 {
            // A 1v1 is still an original playable game. The single
            // source-authored combat class never needs dummy support
            // vessels, wave slots or a different physics implementation.
            // Similarly, 128 authentic hulls use their real geometry on
            // large maps, without making 128 Carriers or Beehives fit
            // inside a historical compact Source Stage.
            let rows = options.iter().map(|(_, title)| BattleMenuRow {
                title, status: "  [Original physical ship]", unlocked: true,
            }).collect::<Vec<_>>();
            let mut selected = 0_usize;
            let Some(index) = select_library(&rows, &mut selected, false)?
                else { return Ok(None) };
            choices[side] = options[index].0;
            continue;
        }
        if side == usize::from(stock) {
            let scouts = FleetMix::Scouts.specialist_count(total);
            options.push((FleetMix::Scouts, format!(
                "{} fighters, {scouts} Scouts  |  Source deployed Beacons and vision",
                total - scouts,
            )));
        }
        if side == 0 {
            if mining_field {
                let miners = FleetMix::Miners.specialist_count(total);
                options.push((FleetMix::Miners, format!(
                    "{} fighters, {} Carpenter Bees  |  Source mineral mining",
                    total - miners, miners,
                )));
                if total >= 3 && !stock {
                    let mixed = FleetMix::ReconMiners.specialist_count(total);
                    options.push((FleetMix::ReconMiners, format!(
                        "{} fighters, {} Scouts and {} Carpenter Bees  |  Beacon recon + mining",
                        total - mixed, mixed.div_ceil(2), mixed / 2,
                    )));
                }
            }
            if !stock {
                options.push((FleetMix::Gate, format!(
                    "{} fighters, 1 Warp Gate  |  Source FullRetreat evacuation", total - 1,
                )));
            } else {
                let count = FleetMix::Detonators.specialist_count(total);
                options.push((FleetMix::Detonators, format!(
                    "{} fighters, {count} Yellow Jackets  |  Source physical detonations", total - count,
                )));
            }
            if bee_queen_unlocked && arena_size.is_some_and(|size| size >= 1024) {
                options.push((FleetMix::Queen, format!(
                    "{} fighters, 1 Bee Queen  |  Challenge completion reward",
                    total - 1,
                )));
            }
        } else {
            let charges = FleetMix::Chargers.specialist_count(total);
            options.push((FleetMix::Chargers, format!(
                "{} fighters, {} Barges  |  Independent physical Charge weapons",
                total - charges, charges,
            )));
            let barges = FleetMix::FireBarges.specialist_count(total);
            options.push((FleetMix::FireBarges, format!(
                "{} fighters, {} Fire Barges  |  Source area-damage weapon crews",
                total - barges, barges,
            )));
            if stock {
                options.push((FleetMix::Gate, format!(
                    "{} fighters, 1 Warp Gate  |  Source FullRetreat evacuation", total - 1,
                )));
            } else {
                let detonators = FleetMix::Detonators.specialist_count(total);
                options.push((FleetMix::Detonators, format!(
                    "{} fighters, {} Yellow Jackets  |  Source physical detonations",
                    total - detonators, detonators,
                )));
                if total >= 3 {
                    let siege = FleetMix::Siege.specialist_count(total);
                    options.push((FleetMix::Siege, format!(
                        "{} fighters, {} Barges, {} Fire Barges, {} Yellow Jackets  |  Combined assault",
                        total - siege, (siege + 2) / 3, (siege + 1) / 3, siege / 3,
                    )));
                }
                if bee_queen_unlocked && arena_size.is_some_and(|size| size >= 1024) {
                    options.push((FleetMix::Queen, format!(
                        "{} fighters, 1 Queen  |  Source Yellow Jacket waves",
                        total - 1,
                    )));
                }
            }
            if factory_available {
                let count = FleetMix::Factories.support_count(total);
                options.push((FleetMix::Factories, format!(
                    "{} fighters, {} Factories  |  Original source production hulls",
                    total - count, count,
                )));
            }
        }
        if fighters.iter().any(|classes| !classes.is_empty()) {
            // The original game must never present a selection that
            // silently substitutes a synthetic development fixture for a
            // real source Beehive, Carrier, Scout or special weapon.
            options.retain(|(mix, _)| {
                let has_class = |kind: u8| fighters[side].iter()
                    .any(|source| source["ship_type"] == kind);
                let supports = mix.support_count(total);
                let specialists = mix.specialist_count(total);
                (supports == 0 || matches!(mix, FleetMix::Queen) ||
                    has_class(mix.support_type(side))) &&
                (0..specialists).all(|slot|
                    has_class(mix.specialist_type_at(side, slot))) &&
                !(supports > 0 && mix.support_type(side) == 5 &&
                    !(has_class(8) && has_class(19)))
            });
        }
        let rows = options.iter().map(|(_, title)| BattleMenuRow {
            title, status: "  [Real source hulls]", unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0_usize;
        let Some(index) = select_library(&rows, &mut selected, false)?
            else { return Ok(None); };
        choices[side] = options[index].0;
    }
    Ok(Some(choices))
}

#[derive(Clone)]
enum CarrierDeck {
    Custom(usize),
    Stock(Vec<StockCarrierSquad>),
}

/// Source CarrierShip complements are free game hulls, but must still
/// occupy genuine physical space and execution work. Offer original
/// independently commanded decks in small, medium and large versions.
fn choose_carrier_deck(
    fleet_sizes: [usize; 2], mix: [FleetMix; 2], sources: &OriginalGameSources,
) -> Result<Option<CarrierDeck>, Box<dyn Error>> {
    let carriers = if mix[1].support_type(1) == 5 {
        mix[1].support_count(fleet_sizes[1])
    } else { 0 };
    if carriers == 0 { return Ok(Some(CarrierDeck::Custom(1))); }
    if let Some(squads) = &sources.stock_carrier_squads {
        return Ok(Some(CarrierDeck::Stock(squads.clone())));
    }
    let choices = [1_usize, 2, 4].into_iter()
        .filter(|&per_type| carriers * per_type <= 48)
        .collect::<Vec<_>>();
    let labels = choices.iter().map(|&per_type| format!(
        "{per_type} Drones + {per_type} Strikers per Carrier  |  {} free physical ships",
        2 * carriers * per_type,
    )).collect::<Vec<_>>();
    let rows = labels.iter().map(|label| BattleMenuRow {
        title: label, status: "  [Authentic Carrier families]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0_usize;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| CarrierDeck::Custom(choices[index])))
}

/// Each original special ship keeps its individual physical weapon and
/// ability; one command SquadLifetime can own several compatible ships.
fn choose_specialist_squad_sizes(
    fleet_sizes: [usize; 2], mix: [FleetMix; 2],
) -> Result<Option<[usize; 2]>, Box<dyn Error>> {
    let mut widths = [1_usize; 2];
    for side in 0..2_usize {
        let count = mix[side].specialist_count(fleet_sizes[side]);
        if count < 2 { continue; }
        // Mixed compositions may contain only one hull of each original
        // class. Do not offer a command-group size which cannot actually
        // merge two compatible ships.
        let largest_cohort = (0..count).map(|slot|
            mix[side].specialist_type_at(side, slot)
        ).fold(HashMap::<u8, usize>::new(), |mut counts, kind| {
            *counts.entry(kind).or_default() += 1;
            counts
        }).into_values().max().unwrap_or(0);
        if largest_cohort < 2 { continue; }
        let options = [1_usize, 2, 4].into_iter()
            .filter(|&size| size <= largest_cohort).collect::<Vec<_>>();
        let titles = options.iter().map(|&width| format!(
            "{width} same-class specialist{} per squad  |  {} total physical specialists",
            if width == 1 { "" } else { "s" }, count,
        )).collect::<Vec<_>>();
        let rows = titles.iter().map(|title| BattleMenuRow {
            title, status: "  [Shared native squad command]", unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0_usize;
        let Some(index) = select_library(&rows, &mut selected, false)? else {
            return Ok(None);
        };
        widths[side] = options[index];
    }
    Ok(Some(widths))
}

/// One physical squad may contain several original ships. This reduces
/// command scheduling overhead in large games while preserving each ship's
/// weapon, position, fleet identity, and policy/gameplay simulation.
fn choose_squad_sizes(
    fleet_sizes: [usize; 2], mix: [FleetMix; 2],
) -> Result<Option<[usize; 2]>, Box<dyn Error>> {
    let mut selected_sizes = [1_usize; 2];
    for side in 0..2_usize {
        let fighters = fleet_sizes[side] -
            mix[side].support_count(fleet_sizes[side]) -
            mix[side].specialist_count(fleet_sizes[side]);
        if fighters < 2 { continue; }
        let options = [1_usize, 2, 4, 8].into_iter()
            .filter(|&size| size <= fighters).collect::<Vec<_>>();
        let labels = options.iter().map(|size| {
            format!("{} fighter{} per squad  |  {} independent command groups",
                size, if *size == 1 { "" } else { "s" }, fighters.div_ceil(*size))
        }).collect::<Vec<_>>();
        let rows = labels.iter().map(|title| BattleMenuRow {
            title, status: "  [Shared game and training squads]", unlocked: true,
        }).collect::<Vec<_>>();
        let mut selected = 0_usize;
        let Some(index) = select_library(&rows, &mut selected, false)? else {
            return Ok(None);
        };
        selected_sizes[side] = options[index];
    }
    Ok(Some(selected_sizes))
}

fn choose_objective(mix: [FleetMix; 2], sources: &OriginalGameSources)
    -> Result<Option<Objective>, Box<dyn Error>>
{
    let mut choices = vec![
        (Objective::Elimination, "Eliminate all opposing ships", "  [Standard battle]"),
        (Objective::Survival, "Defend your command ship for 90 seconds", "  [Incoming waves]"),
        (Objective::Extraction, "Reach the enemy-side extraction zone", "  [Tactical escape]"),
        (Objective::Withdrawal, "Withdraw surviving fleet", "  [Uranus withdrawal: completed defeat]"),
        (Objective::Escort, "Escort your command ship to extraction", "  [Defend the convoy]"),
        (Objective::Demolition, "Destroy a fortified MapObject", "  [90-second assault]"),
        (Objective::TargetFlagship, "Destroy the enemy flagship", "  [Physical commander hull]"),
    ];
    if sources.ships.iter().any(|ships| !ships.is_empty()) &&
        sources.map_object.is_none()
    {
        // A production original game cannot substitute the demo target
        // collider when the authored campaign has no matching MapObject.
        choices.retain(|(kind, _, _)| !matches!(kind, Objective::Demolition));
    }
    if matches!(mix[1], FleetMix::Factories) {
        choices.push((
            Objective::TargetFactory,
            "Destroy the Human Factory",
            "  [Original production hull; Bee assault, Human defense]",
        ));
    }
    if matches!(mix[0], FleetMix::Queen) {
        choices.push((
            Objective::TargetQueen,
            "Defeat the original Bee Queen",
            "  [Physical Queen boss with genuine Yellow Jacket waves]",
        ));
    }
    let rows = choices.iter().map(|(_, title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0_usize;
    Ok(select_library(&rows, &mut selected, false)?
        .map(|index| choices[index].0))
}

fn choose_objective_side() -> Result<Option<i32>, Box<dyn Error>> {
    let choices = [
        BattleMenuRow {
            title: "Bees mission objective", status: "  [Faction 1]", unlocked: true,
        },
        BattleMenuRow {
            title: "Humans mission objective", status: "  [Faction 2]", unlocked: true,
        },
    ];
    let mut selected = 0;
    Ok(select_library(&choices, &mut selected, false)?
        .map(|index| index as i32 + 1))
}

fn original_planet_size(backdrop: NativeMapBackdrop) -> io::Result<u32> {
    Ok((SourceMap::for_backdrop(backdrop)?.half_extents[0] * 2.0) as u32)
}

fn choose_arena_size(
    terrain: Terrain, backdrop: NativeMapBackdrop, stock: bool,
) -> Result<Option<(Option<u32>, bool, bool)>, Box<dyn Error>> {
    let mut choices = vec![
        (None, false, false, "Classic map", "  [320 x 200]"),
        (Some(512), false, false, "Medium arena", "  [512 x 512]"),
        (Some(1024), false, false, "Large arena", "  [1024 x 1024]"),
        (Some(2048), false, false, "Very large arena", "  [2048 x 2048]"),
        (Some(512), true, false, "Hazard arena", "  [512 x 512, lethal border contacts]"),
        (Some(1024), true, false, "Large hazard arena", "  [1024 x 1024, lethal border contacts]"),
    ];
    if stock {
        choices.push((Some(original_planet_size(backdrop)?), false, true, "Original planet map",
            "  [Original bounds, borders and camera zoom]"));
    }
    let minimum = terrain.minimum_arena();
    let rows = choices.iter().map(|(size, _, _, title, status)| BattleMenuRow {
        title, status, unlocked: size.unwrap_or(0) >= minimum,
    }).collect::<Vec<_>>();
    let mut selected = if stock && rows.last().is_some_and(|row| row.unlocked) {
        choices.len() - 1
    } else {
        rows.iter().position(|row| row.unlocked).expect("large arena is available")
    };
    Ok(select_library(&rows, &mut selected, false)?.map(|index| {
        let (size, lethal, original, _, _) = choices[index];
        (size, lethal, original)
    }))
}

fn choose_collision_asteroid_timer(stock: bool)
    -> Result<Option<EnvironmentOption<Option<[u32; 2]>>>, Box<dyn Error>>
{
    use EnvironmentOption::{Fixed, Random};
    let mut choices = vec![(Fixed(None), "No timed asteroids", "  [Initial physical field only]")];
    if stock {
        choices.push((Random, "Random timed asteroids", "  [Original chance and timing]"));
        let source = stock_collision_asteroids()?;
        for (option, title) in [(1, "Original asteroid cadence"), (2, "Original frequent asteroids"),
            (3, "Original asteroid storm")]
        {
            let timer = source.timer(option);
            choices.push((Fixed(Some([timer.minimum_seconds as u32, timer.maximum_seconds as u32])), title,
                "  [Source Stage timing]"));
        }
    }
    choices.extend([
        (Fixed(Some([45, 90])), "Occasional arrivals", "  [Every 45-90 simulation seconds]"),
        (Fixed(Some([20, 45])), "Regular arrivals", "  [Every 20-45 simulation seconds]"),
        (Fixed(Some([10, 20])), "Frequent arrivals", "  [Every 10-20 simulation seconds]"),
        (Fixed(Some([1, 5])), "Constant asteroid hazard", "  [Every 1-5 simulation seconds]"),
    ]);
    let rows = choices.iter().map(|(_, title, status)| BattleMenuRow {
        title, status, unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0;
    Ok(select_library(&rows, &mut selected, false)?.map(|index| choices[index].0))
}

fn choose_terrain(fleet_sizes: [usize; 2], stock: bool)
    -> Result<Option<TerrainSetup>, Box<dyn Error>> {
    let compact = fleet_sizes.into_iter().all(|size| size <= 16);
    let mut choices = vec![
        (TerrainSetup::Fixed(Terrain::Open), "Open field", "  [No static obstacles]", true),
        (TerrainSetup::Fixed(Terrain::Original), "Classic duel", "  [Original minor cover]", true),
        (TerrainSetup::Fixed(Terrain::Cover), "Flanking cover", "  [Two physical obstacles]", true),
        (TerrainSetup::Fixed(Terrain::DenseCover), "Dense cover", "  [Four physical obstacles]", true),
        (TerrainSetup::Fixed(Terrain::RandomCover), "Random original cover", "  [Random box obstacles]", true),
        (TerrainSetup::Fixed(Terrain::PolygonCover), "Polygon obstacle field", "  [Two source polygon colliders]", compact),
        (TerrainSetup::Fixed(Terrain::AsteroidField), "Moving asteroid field", "  [12 collision asteroids]", true),
        (TerrainSetup::Fixed(Terrain::AsteroidStorm), "Asteroid storm", "  [48 collision asteroids]", true),
    ];
    if stock {
        choices.extend([
            (TerrainSetup::RandomLevel, "Random Level",
                "  [Original planet, asteroids, visibility and minerals]", true),
            (TerrainSetup::RandomCover, "Randomly enable cover",
                "  [Equal chance of an open field or random obstacles]", true),
        ]);
        for &(name, size) in super::unity_freeplay::NAMED_FREEPLAY_TERRAIN
        {
            choices.push((TerrainSetup::Fixed(Terrain::Named(name, size)), name, "  [Original obstacle layout]", true));
        }
    }
    let rows = choices.iter().map(|(_, title, status, unlocked)| BattleMenuRow {
        title, status, unlocked: *unlocked,
    }).collect::<Vec<_>>();
    let mut choice = 0;
    Ok(select_library(&rows, &mut choice, false)?.map(|index| choices[index].0))
}

/// Reuse the existing source collider prefab, not an approximate visual
/// barrier. Both live game and training share its authentic collision and
/// navigation behavior through NativeLevelLayout.
/// Keep 1..64 fleets on their original fixed near-first layout, so
/// pre-existing saved battles and performance measurements retain the same
/// physical spawn geometry. Fighter-only large fleets use a denser, disjoint
/// source-centered 10x15 grid. On the native 320x200 arena that occupies
/// x -147..-39 (Bees) and 39..147 (Humans), y -84..84, keeping
/// hulls away from borders and the central authored cover lane.
fn fleet_offsets(side: usize, count: usize) -> Vec<[f32; 2]> {
    let large = count > 64;
    let columns = if large {
        if side == 0 { -6_i32..=3 } else { -3_i32..=6 }
    } else if side == 0 { -4_i32..=3 } else { -3_i32..=4 };
    let rows = if large { -7_i32..=7 } else { -4_i32..=4 };
    let mut positions = rows.flat_map(|row|
        columns.clone().filter_map(move |column|
            (row != 0 || column != 0).then_some((column, row))
        )
    ).collect::<Vec<_>>();
    positions.sort_unstable_by_key(|&(column, row)|
        (column * column + row * row, row.abs(), column.abs(), row, column)
    );
    let spacing_y = if large { 12.0 } else { 18.0 };
    let mut offsets = vec![[0.0, 0.0]];
    offsets.extend(positions.into_iter().take(count.saturating_sub(1))
        .map(|(x, y)| [x as f32 * 12.0, y as f32 * spacing_y]));
    offsets
}

/// Fit real sprite extents, not just squad centers, in each faction's
/// physical half of the native arena. The source Wasp/Gunship remains at
/// its original center; larger support hulls occupy the backline first,
/// then the authentic specialist and fighter squads fill available cells.
/// Combat, collision, AI and inference still use the same source geometry.
/// This one-time authoring search does not run inside any simulation tick.
fn mixed_fleet_offsets(
    side: usize, total: usize, mix: FleetMix,
    [half_map_x, half_map_y]: [f32; 2], catalog: &ShipAssetCatalog,
    original_classes: &[u8],
) -> Result<Vec<[f32; 2]>, Box<dyn Error>> {
    let support = mix.support_count(total);
    let specialist = mix.specialist_count(total);
    let fighters = total - support - specialist;
    let fighter_kind = match mix {
        FleetMix::SourceClass(kind) => kind,
        FleetMix::OriginalCombined => *original_classes.first()
            .ok_or_else(|| invalid("mixed original fleet has no physical class sources"))?,
        _ => if side == 0 { 21 } else { 13 },
    };
    let support_kind = mix.support_type(side);
    let fighter_size = catalog.sprite_size(fighter_kind)
        .ok_or_else(|| invalid("source fighter has no sprite extents"))?;
    let home = if side == 0 { -75.0 } else { 75.0 };
    let mut offsets = vec![[0.0, 0.0]; total];
    let mut occupied = vec![(home, 0.0, fighter_size.x * 0.5, fighter_size.y * 0.5)];
    // Preserve every old 320x200 placement. On a larger authored native
    // arena, expand only AFTER the established placement cells run out.
    // This allows original Dreadnoughts and Flagships to form substantial
    // fleets instead of failing because the old Wasp-only lane was full.
    let mut y_rows = (-22_i32..=22).collect::<Vec<_>>();
    let max_row = ((half_map_y - 5.0) / 4.0).floor() as i32;
    if max_row > 22 {
        y_rows.extend((23..=max_row).flat_map(|row| [-row, row]));
    }
    y_rows.sort_unstable_by_key(|&row| (row.abs(), row));
    let mut outer_x = (-151_i32..=-35).step_by(4).collect::<Vec<_>>();
    let mut inner_x = outer_x.clone();
    inner_x.reverse();
    let far = (half_map_x - 8.0).floor() as i32;
    if far >= 155 {
        let extra = (155..=far).step_by(4).map(|value| -value);
        outer_x.extend(extra.clone());
        inner_x.extend(extra);
    }
    for index in (fighters + specialist..total)
        .chain(fighters..fighters + specialist)
        .chain(1..fighters)
    {
        let kind = if matches!(mix, FleetMix::OriginalCombined) {
            original_classes[index % original_classes.len()]
        } else if index >= fighters + specialist { support_kind }
            else if index >= fighters {
                mix.specialist_type_at(side, index - fighters)
            } else { fighter_kind };
        let size = catalog.sprite_size(kind)
            .ok_or_else(|| invalid("source mixed fleet has no sprite extents"))?;
        let half_x = size.x * 0.5;
        let half_y = size.y * 0.5;
        if matches!(mix, FleetMix::Queen) && kind == 17 {
            // A Queen is a genuine 128-unit-class factory, not a fighter
            // squeezed into the classic 320x200 lane. Its source-local
            // Yellow Jacket wave offset is rotated by its own body pose.
            // A large real Stage gives the Queen AND spawned minions enough
            // room without altering CombatWorld's source spawn rules.
            let queen_x = if side == 0 { -200.0_f32 } else { 200.0_f32 };
            if queen_x.abs() + half_x + 16.0 >= half_map_x ||
                half_y + 16.0 >= half_map_y ||
                occupied.iter().any(|&(x, y, half_other_x, half_other_y)|
                    (queen_x - x).abs() < half_x + half_other_x + 2.0 &&
                    y.abs() < half_y + half_other_y + 2.0)
            {
                return Err(invalid("source Queen needs an unobstructed large native arena").into());
            }
            offsets[index] = [queen_x - home, 0.0];
            occupied.push((queen_x, 0.0, half_x, half_y));
            continue;
        }
        let columns = if index >= fighters + specialist {
            &outer_x
        } else {
            &inner_x
        };
        let mut placed = false;
        for &column in columns {
            let x = if side == 0 { column as f32 } else { -(column as f32) };
            if x.abs() - half_x < 30.0 ||
                x.abs() + half_x > half_map_x - 2.0 {
                continue;
            }
            for &row in &y_rows {
                let y = row as f32 * 4.0;
                if y.abs() + half_y > half_map_y - 5.0 ||
                    occupied.iter().any(|&(other_x, other_y, other_half_x, other_half_y)| {
                        (x - other_x).abs() < half_x + other_half_x + 2.0 &&
                        (y - other_y).abs() < half_y + other_half_y + 2.0
                    })
                {
                    continue;
                }
                offsets[index] = [x - home, y];
                occupied.push((x, y, half_x, half_y));
                placed = true;
                break;
            }
            if placed { break; }
        }
        if !placed {
            return Err(invalid(
                "mixed fleet cannot fit its authentic ship hulls inside the selected map"
            ).into());
        }
    }
    Ok(offsets)
}

/// Placement is resolved once at authoring time against all selected real
/// ship extents. A free Striker must begin inside the same Level, separate
/// from its Carrier and every other authored ship; the shared game will
/// handle its flight, bombing, rearming, and eventual retirement.
fn place_free_carrier_child(
    parent: [f32; 2], size: [f32; 2],
    occupied: &mut Vec<(f32, f32, f32, f32)>,
) -> Result<[f32; 2], Box<dyn Error>> {
    let (half_x, half_y) = (size[0] * 0.5, size[1] * 0.5);
    let mut best: Option<(f32, [f32; 2])> = None;
    for x in (35..=151).step_by(4) {
        let x = x as f32;
        if x - half_x < 30.0 || x + half_x > 158.0 { continue; }
        for y in (-92..=92).step_by(4) {
            let y = y as f32;
            if y.abs() + half_y > 96.0 { continue; }
            if occupied.iter().any(|&(other_x, other_y, other_half_x, other_half_y)|
                (x - other_x).abs() < half_x + other_half_x + 2.0 &&
                (y - other_y).abs() < half_y + other_half_y + 2.0
            ) {
                continue;
            }
            let score = (x - (parent[0] - 31.0)).powi(2) +
                (y - parent[1]).powi(2);
            if best.is_none_or(|(prior, _)| score < prior) {
                best = Some((score, [x, y]));
            }
        }
    }
    let (_, position) = best.ok_or_else(||
        invalid("no unobstructed source-sized space for the Carrier's free deck"))?;
    occupied.push((position[0], position[1], half_x, half_y));
    Ok(position)
}

/// Source Level.GenerateRandomObstacles: choose 1..10 source StaticObstacle
/// rectangles with 20..169 x 20..69 units (random orientation), within
/// the original 150-unit inset. This is source *authoring*, not a second
/// gameplay RNG: once authored, the immutable scene contains every exact
/// collider, so local clients, dedicated hosts, replay and native PPO
/// execute identical physical geometry on Linux and Windows.
fn original_obstacle_coordinate(
    rng: &mut DotNetRandom, max_distance: Vec2, half_size: f32,
) -> Vec2 {
    let mut point = Vec2::ZERO;
    for _ in 0..35 {
        let x = (rng.next_double() as f32 * max_distance.x) *
            if rng.next(2) > 0 { 1.0 } else { -1.0 };
        let y = (rng.next_double() as f32 * max_distance.y) *
            if rng.next(2) > 0 { 1.0 } else { -1.0 };
        point = Vec2::new(x, y);
        if point != Vec2::ZERO && point.x > -half_size && point.x < half_size &&
            point.y > -half_size && point.y < half_size {
            break;
        }
    }
    point
}

fn original_random_cover(size: u32, seed: u64)
    -> Result<Vec<NativePlacedStaticBox>, Box<dyn Error>>
{
    if size < 512 || size > 4000 {
        return Err(invalid(
            "original random cover requires a native arena at least 512 units wide",
        ).into());
    }
    let mut rng=DotNetRandom::new(seed as i32);
    // The run seed is persisted with the battle. Seeded source draws make
    // an authored layout reproducible across native clients and platforms.
    let mut result=Vec::with_capacity(10);
    let half_size = size as f32 * 0.5;
    let mut index = 0;
    // Unity evaluates RandomInt(10) in the for-loop condition each pass.
    // Keep that draw interleaved with each obstacle's authored RNG calls.
    while index < 1 + rng.next(10) {
        let wide=rng.next(2)==0;
        let (width,height)=if wide {
            (20+rng.next(150),20+rng.next(50))
        } else {(20+rng.next(50),20+rng.next(150))};
        // Unity subtracts half of the obstacle's Y scale from the original
        // MaxY-150 spawn distance before choosing its random coordinate.
        let margin=half_size-150.0;
        let position=original_obstacle_coordinate(
            &mut rng,
            Vec2::new(margin, margin-height as f32*0.5),
            half_size,
        );
        let hw=width as f32*0.5;
        let hh=height as f32*0.5;
        result.push(NativePlacedStaticBox {
            entity_id:20_201+index as i64,
            prefab_name:"Box".to_owned(),
            position:[position.x,position.y],
            rotation_degrees:0.0,
            // Use the full original StaticObstacle scale, not the fixed
            // 25x source Box prefab. The same native collider installer
            // reads these local corners for every execution mode.
            local_corners:Some([
                [-hw,-hh],[hw,-hh],[hw,hh],[-hw,hh],
            ]),
            local_scale: None, kills_ships_on_contact: false, authored_health: None,
        });
        index += 1;
    }
    Ok(result)
}

/// Reposition physical source MiningAsteroid colliders when the player
/// explicitly combines ore with static terrain. Source LevelOptions allow
/// both, but a fixed 320x200 duel's center cover overlaps its default ore.
/// Use each verified source box's REAL collider bounds, and the ore's
/// authored polygon vertices, solely to choose collision-free placements
/// on the larger map. After authoring the single CombatWorld owns mining,
/// obstacles, damage, navigation and rewards for game and training.
fn place_minerals_around_cover(
    scene:&mut Value,layout:&NativeLevelLayout,size:u32,
) -> Result<(),Box<dyn Error>> {
    if size<512 {return Err(invalid("cover with mining needs a 512+ physical map").into());}
    let boxes=BoxObstacleCatalog::embedded().map_err(|_|
        invalid("mining and cover need authentic source box colliders"))?;
    let mut occupied=Vec::<Aabb>::with_capacity(layout.add_static_boxes.len()+16);
    for placement in &layout.add_static_boxes {
        let asset=boxes.by_name(&placement.prefab_name)
            .ok_or_else(||invalid("static mining cover has no original prefab"))?;
        let pose=Pose {
            position:Vec2::new(placement.position[0],placement.position[1]),
            rotation_degrees:placement.rotation_degrees,
        };
        let (_,body)=match placement.local_corners {
            Some(corners)=>asset.prepare_spawn_live_box(
                placement.entity_id,pose,
                corners.map(|corner|Vec2::new(corner[0],corner[1])),
            ),
            None=>asset.prepare_spawn(placement.entity_id,Some(pose)),
        }.map_err(|_|invalid("invalid original obstacle collider in mining layout"))?;
        let bounds=body.primary_bounds().ok_or_else(||
            invalid("original obstacle has no physical cover bounds"))?;
        occupied.push(bounds);
    }
    let ores=scene["mining_asteroids"].as_array_mut()
        .ok_or_else(||invalid("combined mining scene lacks physical source ore"))?;
    for ore in ores.iter_mut() {
        let vertices=ore["local_vertices"].as_array().ok_or_else(||
            invalid("combined mining needs the original asteroid polygon"))?;
        let mut half=[0.0_f32;2];
        for vertex in vertices {
            let point=vertex.as_array().filter(|pair|pair.len()==2)
                .ok_or_else(||invalid("invalid original ore collider vertex"))?;
            for axis in 0..2 {
                let coordinate=point[axis].as_f64()
                    .filter(|number|number.is_finite())
                    .ok_or_else(||invalid("non-finite mining polygon"))?
                    .abs() as f32;
                half[axis]=half[axis].max(coordinate);
            }
        }
        if half.iter().any(|&extent|extent<=0.0 || extent>80.0) {
            return Err(invalid("invalid original mining asteroid dimensions").into());
        }
        let top=(size as f32*0.5-40.0).min(380.0);
        let mut chosen=None;
        'search: for row in 0..24_u32 {
            let y=top-row as f32*35.0;
            if y<130.0 {break;}
            for sign in [1.0_f32,-1.0] {
                for x in [0.0_f32,-36.0,36.0,-72.0,72.0] {
                    let center=Vec2::new(x,y*sign);
                    let safety=Vec2::new(half[0]+4.0,half[1]+4.0);
                    let area=Aabb {min:center-safety,max:center+safety};
                    if occupied.iter().all(|box_bounds|!box_bounds.overlaps(area)) {
                        chosen=Some((center,area));
                        break 'search;
                    }
                }
            }
        }
        let (center,area)=chosen.ok_or_else(||
            invalid("no unblocked source-sized mining deposit positions in the selected cover"))?;
        ore["position"]=json!([center.x,center.y]);
        occupied.push(area);
    }
    Ok(())
}

fn cover_box(id: i64, position: [f32; 2]) -> NativePlacedStaticBox {
    NativePlacedStaticBox {
        entity_id: id, prefab_name: "Box".to_owned(),
        position, rotation_degrees: 0.0, local_corners: None,
        local_scale: None, kills_ships_on_contact: false, authored_health: None,
    }
}

/// The unmodified native headless runner writes the authoritative timing
/// and physics counters. Show those exact measurements in the game menu,
/// while keeping the full JSON analysis artifact in the numbered save.
pub(super) fn show_benchmark_result(run_dir: &Path) -> Result<(), Box<dyn Error>> {
    let file = run_dir.join("rollout-summary.json");
    let summary: Value = serde_json::from_slice(&fs::read(&file)?)?;
    let metrics = &summary["throughput"];
    let sps = metrics["world_steps_per_execution_second"].as_f64()
        .ok_or_else(|| invalid("native benchmark omitted measured SPS"))?;
    let steps = metrics["successful_world_steps"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted executed steps"))?;
    let wall = metrics["execution_wall_seconds"].as_f64()
        .ok_or_else(|| invalid("native benchmark omitted execution time"))?;
    let workers = metrics["requested_physics_workers"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted CPU worker allocation"))?;
    let arenas = summary["native_layouts"].as_array()
        .ok_or_else(|| invalid("native benchmark omitted physical Level count"))?
        .len();
    if !sps.is_finite() || !wall.is_finite() || wall <= 0.0 ||
        !summary["failed_window"].is_null() {
        return Err(invalid("native benchmark has no complete valid measurement").into());
    }
    // The most recent simulator bug duplicated worlds before their AI
    // queues existed. Refuse to present an apparently high SPS number
    // for an arena with no intended combat orders.
    let command_plan = &summary["scripted_command_plan"];
    let worlds_with_orders = command_plan["worlds_with_orders"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted AI World coverage"))?;
    let queue_count = command_plan["configured_queues"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted AI squad commands"))?;
    let order_count = command_plan["configured_orders"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted authored command work"))?;
    let minimum_queues = command_plan["min_queues_per_world"].as_u64()
        .ok_or_else(|| invalid("native benchmark omitted per-arena AI coverage"))?;
    if worlds_with_orders != arenas as u64 || minimum_queues == 0 ||
        order_count < queue_count {
        return Err(invalid("native benchmark contains an arena without authentic AI commands").into());
    }
    let scripted = &summary["scripted_command_work_current_episodes"];
    let started_commands = scripted["commands_started"].as_u64().unwrap_or(0);
    let nearest_queries = scripted["nearest_enemy_resolutions"].as_u64().unwrap_or(0);
    let nearest_candidates = scripted["nearest_enemy_candidates_scanned"]
        .as_u64().unwrap_or(0);
    // These outcomes are emitted by the same durable terminal journal as
    // the playable game. Report physical mission completion alongside SPS,
    // not just whichever faction happened to eliminate its opponent.
    let mut objective_results = serde_json::Map::new();
    if let Some(scenes) = summary["evaluation"]["by_scene_sha256"].as_object() {
        for source in scenes.values() {
            if let Some(kinds) = source["mission_outcomes"].as_object() {
                for (kind, counts) in kinds {
                    let attempts = counts["attempts"].as_u64().ok_or_else(||
                        invalid("native mission benchmark has no physical attempt count"))?;
                    let completions = counts["completions"].as_u64().ok_or_else(||
                        invalid("native mission benchmark has no physical completion count"))?;
                    if completions > attempts {
                        return Err(invalid("native mission benchmark has impossible objective successes").into());
                    }
                    let totals = objective_results.entry(kind.clone()).or_insert_with(|| json!({
                        "attempts": 0_u64, "completions": 0_u64,
                    }));
                    let prior_attempts = totals["attempts"].as_u64().unwrap_or(0);
                    let prior_completions = totals["completions"].as_u64().unwrap_or(0);
                    totals["attempts"] = json!(prior_attempts + attempts);
                    totals["completions"] = json!(prior_completions + completions);
                }
            }
        }
    }
    for counts in objective_results.values_mut() {
        let attempts = counts["attempts"].as_u64().unwrap_or(0);
        let completions = counts["completions"].as_u64().unwrap_or(0);
        counts["completion_rate"] = json!(if attempts > 0 {
            completions as f64 / attempts as f64
        } else { 0.0 });
    }
    let admissions = &summary["reinforcement_arrivals"];
    let waves_arrived = admissions["waves"].as_u64().unwrap_or(0);
    let squads_arrived = admissions["squads"].as_u64().unwrap_or(0);
    let ships_arrived = admissions["ships"].as_u64().unwrap_or(0);
    // Separate configured tactical coverage from actually executed
    // source commands. The latter are episode-local counters, not an
    // invented measure of all lifetime combat maneuvers.
    let configured_tactics = command_plan["configured_tactical_maneuvers"]
        .as_u64().unwrap_or(0);
    let circles = scripted["circle_nearest_commands_started"].as_u64().unwrap_or(0);
    let swipes = scripted["swipe_nearest_commands_started"].as_u64().unwrap_or(0);
    let strike_retreats = scripted["in_and_out_nearest_commands_started"]
        .as_u64().unwrap_or(0);
    println!("{}", json!({
        "kind": "native_fleet_benchmark_complete",
        "world_steps": steps,
        "world_steps_per_execution_second": sps,
        "execution_wall_seconds": wall,
        "arenas": arenas,
        "cpu_physics_workers": workers,
        "scripted_ai_queues": queue_count,
        "scripted_ai_orders": order_count,
        "configured_tactical_maneuver_orders": configured_tactics,
        "scripted_worlds": worlds_with_orders,
        "current_episodes_circle_commands_started": circles,
        "current_episodes_swipe_commands_started": swipes,
        "current_episodes_in_and_out_commands_started": strike_retreats,
        "scripted_commands_started_current_episodes": started_commands,
        "nearest_enemy_queries_current_episodes": nearest_queries,
        "nearest_enemy_candidates_current_episodes": nearest_candidates,
        "reinforcement_waves_arrived": waves_arrived,
        "reinforcement_squads_arrived": squads_arrived,
        "reinforcement_ships_arrived": ships_arrived,
        "physical_mission_outcomes": objective_results,
        "summary": file,
    }));
    let labels = [
        format!("Measured simulation: {sps:.1} world steps/s"),
        format!("Arenas: {arenas}  |  CPU physics workers: {workers}"),
        format!("AI combat: {queue_count} squads / {order_count} source orders in {worlds_with_orders} arenas"),
        format!("Current episodes: {started_commands} real scripted commands activated"),
        format!("Tactics: {configured_tactics} prepared / {circles} Circle / {swipes} Swipe / {strike_retreats} In-Out started"),
        format!("Current AI targeting: {nearest_queries} retarget checks / {nearest_candidates} live candidates"),
        format!("Real reinforcements: {waves_arrived} waves / {squads_arrived} squads / {ships_arrived} ships deployed"),
        format!("Completed: {steps} world steps in {wall:.2}s"),
        "Full timing, physics and scripted-command measurements: rollout-summary.json".to_owned(),
    ];
    let rows = labels.iter().map(|title| BattleMenuRow {
        title, status: "  [Native benchmark]", unlocked: true,
    }).collect::<Vec<_>>();
    let mut selected = 0_usize;
    let _ = select_library(&rows, &mut selected, false)?;
    Ok(())
}

/// Resize the source Map around its true center and install the exact four
/// Unity MapBorder trigger boxes. This edits only the authored scene/layout
/// and the rollout's fragment bounds: windowed, LAN, policy and benchmarks
/// all subsequently use the same ordinary CombatWorld collider records.
fn apply_native_arena(
    scene: &mut Value, run: &mut Value,
    layout: &mut NativeLevelLayout, size: u32,
) -> Result<(), Box<dyn Error>> {
    let lower = scene["bounds"]["min"].as_array()
        .ok_or_else(|| invalid("native arena is missing source map bounds"))?;
    let upper = scene["bounds"]["max"].as_array()
        .ok_or_else(|| invalid("native arena is missing source map bounds"))?;
    if lower.len() != 2 || upper.len() != 2 {
        return Err(invalid("native arena source bounds have the wrong dimension").into());
    }
    let mut middle = [0.0_f32; 2];
    for axis in 0..2 {
        let min = lower[axis].as_f64()
            .ok_or_else(|| invalid("native arena source minimum is missing"))?;
        let max = upper[axis].as_f64()
            .ok_or_else(|| invalid("native arena source maximum is missing"))?;
        if !min.is_finite() || !max.is_finite() || min >= max {
            return Err(invalid("native arena source bounds are not finite").into());
        }
        middle[axis] = ((min + max) * 0.5) as f32;
    }
    // 4-unit source map steps; keep square bounds within NavigationGrid's
    // existing one-million-cell hard cap. The UI offers bounded sizes.
    if size < 64 || size > 4000 || size % 4 != 0 {
        return Err(invalid("invalid source-sized native arena").into());
    }
    // The imported Unity scene already contains the four live MapBorder
    // colliders. Remove those exact authenticated entities before adding
    // replacements for the selected native map size; otherwise their old
    // 512-unit wall geometry remains active inside the resized arena.
    let box_catalog = BoxObstacleCatalog::embedded()
        .map_err(|_| invalid("native arena needs verified source border prefabs"))?;
    let source_obstacles = scene["obstacles"].as_array()
        .ok_or_else(|| invalid("native arena is missing its source obstacle list"))?;
    let resized_border_ids = source_obstacles.iter().filter_map(|obstacle| {
        if obstacle["kind"].as_str() != Some("box") { return None; }
        let prefab = obstacle["prefab_name"].as_str()?;
        let id = obstacle["entity_id"].as_i64()?;
        box_catalog.by_name(prefab)
            .is_some_and(|asset| asset.kind == bees_sim::obstacle::ObstacleKind::MapBorder)
            .then_some(id)
    }).collect::<Vec<_>>();
    layout.remove_map_border_ids.extend(resized_border_ids);
    let half = size as f32 * 0.5;
    let [x, y] = middle;
    scene["bounds"] = json!({
        "min": [x - half, y - half], "max": [x + half, y + half],
    });
    scene["starting_positions"] = json!([
        [x - half * 0.5, y], [x + half * 0.5, y],
    ]);
    run["fragment_spawn"]["map_bounds"] = scene["bounds"].clone();
    run["fragment_spawn"]["half_map_extents"] = json!([half, half]);

    let center = half + 12.0;
    let overhung = half + 24.0;
    let border_specs = [
        ("Top Border", [x, y + center], [overhung, 12.0]),
        ("Bottom Border Variant", [x, y - center], [overhung, 12.0]),
        ("Left Border Variant", [x - center, y], [12.0, overhung]),
        ("Right Border Variant", [x + center, y], [12.0, overhung]),
    ];
    layout.add_map_borders.extend(
        border_specs.into_iter().enumerate().map(|(index, (name, position, half))|
            NativePlacedStaticBox {
                // Distinct from source ships, cloned fighter IDs and the
                // cover obstacles at 20_001..20_004.
                entity_id: 20_101 + index as i64,
                prefab_name: name.into(),
                position,
                rotation_degrees: 0.0,
                local_corners: Some([
                    [-half[0], -half[1]], [half[0], -half[1]],
                    [half[0], half[1]], [-half[0], half[1]],
                ]),
                local_scale: None, kills_ships_on_contact: false, authored_health: None,
            }
        ),
    );
    Ok(())
}

/// Put generated obstacle identities beyond Unity's complete Stage pool
/// namespace and all cloned hull/weapon identities. A long-lived source
/// Level can legitimately have exhausted the small IDs used by old native
/// terrain presets.
fn rebase_generated_terrain_ids(
    scene: &Value, layout: &mut NativeLevelLayout,
) -> Result<(), Box<dyn Error>> {
    let mut highest = 0_i64;
    if let Some(next_source_id) = scene["source_pool_item_count"].as_i64()
        .filter(|id| *id > 0)
    {
        highest = highest.max(next_source_id - 1);
    }
    for field in ["ships", "obstacles", "asteroid_pieces", "map_objects", "projectiles"] {
        if let Some(entries) = scene[field].as_array() {
            for entry in entries {
                if let Some(id) = entry["entity_id"].as_i64() {
                    highest = highest.max(id);
                }
            }
        }
    }
    let cloned_hulls = layout.clone_squads.iter()
        .flat_map(|clone| clone.ship_ids.iter().copied())
        .collect::<Vec<_>>();
    highest = highest.max(cloned_hulls.iter().copied().max().unwrap_or(0));
    // Clone Bomb IDs are allocated immediately above the largest source or
    // cloned hull ID. Reserve one slot per clone so generated terrain cannot
    // collide with any of those new weapon identities.
    let clone_weapon_reserve = i64::try_from(cloned_hulls.len())
        .map_err(|_| invalid("native clone weapon identity reserve overflow"))?;
    highest = highest.checked_add(clone_weapon_reserve)
        .ok_or_else(|| invalid("native generated entity identity exhausted"))?;

    let mut next = highest.checked_add(1)
        .ok_or_else(|| invalid("native generated entity identity exhausted"))?;
    let mut remapped = HashMap::new();
    let mut assign = |id: &mut i64| -> Result<(), Box<dyn Error>> {
        if *id <= 0 || remapped.contains_key(&*id) {
            return Err(invalid("generated native terrain has duplicate or invalid identity").into());
        }
        let replacement = next;
        next = next.checked_add(1)
            .ok_or_else(|| invalid("generated native terrain identity exhausted"))?;
        remapped.insert(*id, replacement);
        *id = replacement;
        Ok(())
    };
    for placement in &mut layout.add_static_boxes { assign(&mut placement.entity_id)?; }
    for placement in &mut layout.add_map_borders { assign(&mut placement.entity_id)?; }
    for placement in &mut layout.add_static_polygons { assign(&mut placement.entity_id)?; }
    for placement in &mut layout.add_fire_tanks { assign(&mut placement.entity_id)?; }
    drop(assign);
    for tank in &mut layout.add_fire_tanks {
        if let Some(&replacement) = remapped.get(&tank.linked_obstacle_id) {
            tank.linked_obstacle_id = replacement;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum DeploymentAxis {
    Horizontal,
    North,
    South,
}

impl DeploymentAxis {
    fn rotate(self, [x, y]: [f32; 2]) -> [f32; 2] {
        match self {
            Self::Horizontal => [x, y],
            Self::North => [-y, x],
            Self::South => [y, -x],
        }
    }

    fn heading(self) -> f32 {
        match self {
            Self::Horizontal => 0.0,
            Self::North => 90.0,
            Self::South => -90.0,
        }
    }

    fn faction_area(self, bounds: Aabb, side: usize) -> Aabb {
        let mut area = bounds;
        match (self, side) {
            (Self::Horizontal, 0) => area.max.x = 0.0,
            (Self::Horizontal, _) => area.min.x = 0.0,
            (Self::North, 0) | (Self::South, 1) => area.max.y = 0.0,
            _ => area.min.y = 0.0,
        }
        area
    }

    fn world_position(self, x: f32) -> Vec2 {
        let [x, y] = self.rotate([x, 0.0]);
        Vec2::new(x, y)
    }

    fn rotate_field(self, entity: &mut Value, field: &str) -> io::Result<()> {
        let position: [f32; 2] = serde_json::from_value(entity[field].take())
            .map_err(io::Error::other)?;
        entity[field] = json!(self.rotate(position));
        Ok(())
    }

    fn rotate_heading(self, entity: &mut Value, field: &str) -> io::Result<()> {
        let heading = entity[field].as_f64().filter(|value| value.is_finite())
            .ok_or_else(|| invalid("original planet deployment needs a finite heading"))?;
        entity[field] = json!((heading + f64::from(self.heading())).rem_euclid(360.0));
        Ok(())
    }

    fn rotate_fleet(self, scene: &mut Value, layout: &mut NativeLevelLayout) -> io::Result<()> {
        let ships = scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("original planet deployment needs a physical fleet"))?;
        for ship in ships {
            self.rotate_field(ship, "position")?;
            self.rotate_field(ship, "formation_offset")?;
            self.rotate_heading(ship, "rotation_degrees")?;
            if let Some(turrets) = ship["turrets"].as_array_mut() {
                for turret in turrets {
                    self.rotate_heading(turret, "initial_rotation_degrees")?;
                }
            }
            if ship["special"]["kind"] == "striker" {
                self.rotate_field(&mut ship["special"], "offset_from_center")?;
            }
        }
        for clone in &mut layout.clone_squads {
            clone.by = self.rotate(clone.by);
        }
        Ok(())
    }

    fn rotate_custom_terrain(self, scene: &mut Value, layout: &mut NativeLevelLayout)
        -> io::Result<()>
    {
        for wall in &mut layout.add_static_boxes {
            wall.position = self.rotate(wall.position);
            wall.rotation_degrees += self.heading();
        }
        for wall in &mut layout.add_static_polygons {
            wall.position = self.rotate(wall.position);
            wall.rotation_degrees += self.heading();
        }
        if let Some(deposits) = scene["mining_asteroids"].as_array_mut() {
            for deposit in deposits {
                self.rotate_field(deposit, "position")?;
                self.rotate_heading(deposit, "rotation_degrees")?;
            }
        }
        Ok(())
    }
}

/// Conservative clearance from the authored outlines. The runtime still
/// uses the original polygons for all collisions and navigation.
fn named_terrain_bounds(layout: &NativeLevelLayout) -> Vec<Aabb> {
    fn world_bounds(position: [f32; 2], rotation_degrees: f32, vertices: &[[f32; 2]])
        -> Option<Aabb>
    {
        let pose = Pose { position: Vec2::new(position[0], position[1]), rotation_degrees };
        let points = vertices.iter().map(|&[x, y]| pose.transform_point(Vec2::new(x, y)))
            .collect::<Vec<_>>();
        Aabb::from_points(&points)
    }
    layout.add_static_boxes.iter().filter_map(|wall| {
        world_bounds(wall.position, wall.rotation_degrees, wall.local_corners.as_ref()?)
    }).chain(layout.add_static_polygons.iter().filter_map(|wall| {
        world_bounds(wall.position, wall.rotation_degrees, wall.local_vertices.as_deref()?)
    })).chain(layout.add_fire_tanks.iter().filter_map(|tank| {
        world_bounds(tank.position, tank.rotation_degrees, &tank.local_vertices)
    })).collect()
}

fn find_clear_placement(
    ships: &[Aabb], terrain: &[Aabb], area: Aabb, preferred: Vec2,
) -> Option<Vec2> {
    let first = *ships.first()?;
    let fleet = ships.iter().fold(first, |fleet, ship| Aabb {
        min: Vec2::new(fleet.min.x.min(ship.min.x), fleet.min.y.min(ship.min.y)),
        max: Vec2::new(fleet.max.x.max(ship.max.x), fleet.max.y.max(ship.max.y)),
    });
    let min = area.min - fleet.min;
    let max = area.max - fleet.max;
    let valid = |offset: Vec2| {
        offset.x >= min.x && offset.y >= min.y && offset.x <= max.x && offset.y <= max.y &&
            ships.iter().all(|ship| {
                let hull = Aabb { min: ship.min + offset, max: ship.max + offset };
                terrain.iter().all(|wall| !hull.overlaps(*wall))
            })
    };
    if valid(preferred) {
        return Some(preferred);
    }
    if min.x > max.x || min.y > max.y {
        return None;
    }
    let nearest = Vec2::new(preferred.x.clamp(min.x, max.x), preferred.y.clamp(min.y, max.y));
    if valid(nearest) {
        return Some(nearest);
    }
    let axis = |min: f32, max: f32, desired: f32| {
        let mut candidates = vec![min, max, desired.clamp(min, max)];
        candidates.extend(((min / 8.0).ceil() as i32..=(max / 8.0).floor() as i32)
            .map(|step| step as f32 * 8.0));
        candidates
    };
    let xs = axis(min.x, max.x, preferred.x);
    let ys = axis(min.y, max.y, preferred.y);
    let mut candidates = xs.into_iter().flat_map(|x|
        ys.iter().map(move |&y| Vec2::new(x, y))
    ).collect::<Vec<_>>();
    candidates.sort_by(|&a, &b|
        (a - preferred).length_squared().total_cmp(&(b - preferred).length_squared()));
    candidates.into_iter().find(|&offset| valid(offset))
}

fn clear_objective_point(
    point: Vec2, radius: f32, terrain: &[Aabb], area: Aabb,
) -> io::Result<Vec2> {
    if terrain.is_empty() {
        return Ok(point);
    }
    let offset = find_clear_placement(&[Aabb::circle(point, radius)], terrain, area, Vec2::ZERO)
        .ok_or_else(|| invalid("the original layout has no clear space for this objective"))?;
    Ok(point + offset)
}

fn place_fleets(
    scene: &mut Value, physical: &bees_host::unity_scene_snapshot::NativePhysicalScene,
    terrain: &[Aabb], axis: DeploymentAxis, preferred_homes: Option<[[f32; 2]; 2]>,
) -> Result<bool, Box<dyn Error>> {
    use bees_host::scene_builder::NativeAuthoredEntity;

    let mut formations = [Vec::new(), Vec::new()];
    let mut occupied = terrain.to_vec();
    for entity in &physical.entities {
        let ship = match entity {
            NativeAuthoredEntity::Ship(ship) => ship,
            NativeAuthoredEntity::MiningAsteroid { body, .. } => {
                occupied.extend(body.primary_bounds());
                continue;
            }
            _ => continue,
        };
        let side = match ship.side {
            1 => 0,
            2 => 1,
            _ => return Err(invalid("named FreePlay layout has an unknown faction").into()),
        };
        let (sin, cos) = ship.motion.rotation_degrees.to_radians().sin_cos();
        let (w, h) = (ship.game_movement.half_width, ship.game_movement.half_height);
        let half = Vec2::new(w * cos.abs() + h * sin.abs() + 2.0,
                             w * sin.abs() + h * cos.abs() + 2.0);
        formations[side].push(Aabb {
            min: ship.motion.position - half, max: ship.motion.position + half,
        });
    }
    let homes = physical.starting_positions
        .ok_or_else(|| invalid("FreePlay layout is missing deployment homes"))?;
    let mut translated = false;
    for side in 0..2 {
        let area = axis.faction_area(physical.bounds, side);
        let preferred = preferred_homes.map_or(Vec2::ZERO, |points| {
            let [x, y] = points[side];
            Vec2::new(x, y) - homes[side]
        });
        let offset = find_clear_placement(&formations[side], &occupied, area, preferred)
            .ok_or_else(|| invalid("the original layout cannot fit these formations in this arena"))?;
        if offset == Vec2::new(0.0, 0.0) { continue; }
        for ship in scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("named FreePlay layout is missing its roster"))?
            .iter_mut().filter(|ship| ship["side"].as_u64() == Some(side as u64 + 1))
        {
            super::unity_freeplay::translate_ship(ship, [f64::from(offset.x), f64::from(offset.y)])?;
        }
        let home = homes[side] + offset;
        scene["starting_positions"][side] = json!([home.x, home.y]);
        translated = true;
    }
    Ok(translated)
}

/// Freeze a complete custom battle beside its eventual input trace. Replays
/// load these exact authored scene/config bytes, not today's library template.
pub(super) fn archive(
    parent: &Path, selected: FleetChoice,
) -> Result<PathBuf, Box<dyn Error>> {
    let environment = selected.environment;
    let mut scene: Value = serde_json::from_str(SOURCE_SCENE)?;
    let mut run: Value = serde_json::from_str(SOURCE_RUN)?;
    if let Some(physics) = selected.stock_physics {
        run["native_stage"]["collision_matrix_rows"] = json!(physics.collision_rows);
        run["fragment_spawn"]["asteroid_max_speed_exclusive"] =
            json!(physics.asteroid_max_speed_exclusive);
    }
    scene["map_background"] = json!(environment.map_background);
    scene["music_location"] = json!(environment.map_background.freeplay_music());
    // This is the same native FogOfWarVision switch consumed by the
    // actual Level; camera and policy perception read that shared state.
    scene["activate_fog_of_war"] = json!(environment.fog_of_war);
    let original_game = selected.original_hulls.iter().any(|ships| !ships.is_empty());
    for side in 0..2 {
        let expected = if side == 0 { 21_u8 } else { 13_u8 };
        let source = selected.source_fighter[side].as_ref()
            .or_else(|| selected.original_hulls[side].iter()
                .find(|ship| ship["ship_type"] == expected));
        let Some(source) = source else {
            if original_game {
                return Err(invalid("complete original FreePlay needs its authentic Wasp and Gunship starters").into());
            }
            continue;
        };
        let kind = match selected.mix[side] {
            FleetMix::SourceClass(kind) => kind,
            FleetMix::OriginalCombined => source["ship_type"].as_u64()
                .and_then(|kind| u8::try_from(kind).ok())
                .ok_or_else(|| invalid("original mixed fleet has no source starter class"))?,
            _ => expected,
        };
        if source["ship_type"] != kind || source["side"] != side + 1 ||
            source["policy"].is_object() || source["special"].is_object() ||
            source["special_weapon"].is_object() {
            return Err(invalid("original FreePlay source class is not an ordinary physical fighter").into());
        }
        let id = 11_i64 + side as i64;
        let ships = scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("native FreePlay source lost its physical roster"))?;
        let starter = ships.iter_mut().find(|ship| ship["entity_id"] == id &&
            ship["side"] == side + 1
        ).ok_or_else(|| invalid("native FreePlay starter fighter is missing"))?;
        let position = starter["position"].clone();
        let rotation = starter["rotation_degrees"].clone();
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| player == side as i32 + 1);
        let mut ship = source.clone();
        ship["entity_id"] = json!(id);
        ship["fleet_ship_id"] = json!(id);
        ship["persistent_fleet"] = json!(true);
        ship["position"] = position;
        ship["rotation_degrees"] = rotation;
        ship["formation_offset"] = json!([0.0, 0.0]);
        ship["user_controlled"] = json!(controlled);
        *starter = ship;
    }
    let squads = scene["squads"].as_array_mut()
        .ok_or_else(|| invalid("built-in fleet template has no squads"))?;
    if squads.len() != 2 || squads[0]["item_id"] != 101 ||
        squads[1]["item_id"] != 102 ||
        squads[0]["side"] != 1 || squads[1]["side"] != 2
    {
        return Err(invalid("built-in fleet template has incompatible source squads").into());
    }
    for squad in squads {
        let side = squad["side"].as_i64()
            .ok_or_else(|| invalid("fleet template squad is missing its faction"))?;
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| i64::from(player) == side);
        squad["user_controlled"] = json!(controlled);
        squad["can_accept_input"] = json!(controlled);
    }
    // Source Ship.HasUser and Squad.IsUserControlled are separate
    // permissions. Change both when authoring an AI side, rather than
    // leaving the AI's physical hull masquerading as a player ship.
    for ship in scene["ships"].as_array_mut().ok_or_else(||
        invalid("fleet template has no authentic physical ships"))?
    {
        let side = ship["side"].as_i64().ok_or_else(||
            invalid("fleet template ship is missing its source faction"))?;
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| i64::from(player) == side);
        ship["user_controlled"] = json!(controlled);
    }
    if selected.ai_both {
        scene.as_object_mut().ok_or_else(||
            invalid("fleet source scene must be a JSON object"))?
            .remove("local_player_side");
    } else {
        scene["local_player_side"] = json!(selected.player_side.unwrap_or(2));
    }
    scene["level_name"] = json!(format!(
        "Fleet Skirmish: {} Bees vs {} Humans ({})",
        selected.fleet_sizes[0], selected.fleet_sizes[1],
        selected.objective.label(),
    ));

    let mut cloned = NativeLevelLayout::default();
    let mut squad_ids = [vec![101_i64], vec![102_i64]];
    let mut support_squads = Vec::new();
    let mut scout_squads = HashMap::<i64, f64>::new();
    let mut miner_squads = Vec::new();
    let mut bombing_squads = Vec::new();
    let mut charger_squads = Vec::new();
    // Carrier roots are source FleetShips; their individual free Strikers
    // are materialized after every ordinary hull position is known.
    let mut carrier_parents: Vec<(i64, i64, [f32; 2], bool)> = Vec::new();
    let catalog = ShipAssetCatalog::embedded()
        .map_err(|_| invalid("native source ship collider catalogue is incomplete"))?;
    let original_kinds: [Vec<u8>; 2] = std::array::from_fn(|side|
        selected.original_fighters[side].iter().filter_map(|ship|
            ship["ship_type"].as_u64().and_then(|kind| u8::try_from(kind).ok())
        ).collect()
    );
    let source_map = environment.original_map
        .then(|| SourceMap::for_backdrop(environment.map_background)).transpose()?;
    let player_side = selected.player_side.unwrap_or(2);
    let preferred_homes = source_map.as_ref().map(|map| map.faction_homes(player_side));
    let deployment_axis = if source_map.is_none() { DeploymentAxis::Horizontal }
        else if player_side == 1 { DeploymentAxis::North }
        else { DeploymentAxis::South };
    let deployed_home = environment.arena_size.map_or(75.0, |size| size as f32 * 0.25);
    let [half_x, half_y] = if let Some(map) = &source_map {
        let bounds = map.bounds();
        [bounds.max.x, bounds.max.y]
    } else if let Some(size) = environment.arena_size {
        [size as f32 * 0.5; 2]
    } else {
        [160.0, 100.0]
    };
    // Offsets are authored around the template's +/-75 homes. Reserve
    // the outward shift that will be applied to both roots and clones.
    let placement_extents = [half_x - (deployed_home - 75.0), half_y];
    let offsets = [
        if matches!(selected.mix[0], FleetMix::Fighters) {
            fleet_offsets(0, selected.fleet_sizes[0])
        } else {
            mixed_fleet_offsets(0, selected.fleet_sizes[0], selected.mix[0],
                placement_extents, &catalog, &original_kinds[0])?
        },
        if matches!(selected.mix[1], FleetMix::Fighters) {
            fleet_offsets(1, selected.fleet_sizes[1])
        } else {
            mixed_fleet_offsets(1, selected.fleet_sizes[1], selected.mix[1],
                placement_extents, &catalog, &original_kinds[1])?
        },
    ];
    let support_count = [
        selected.mix[0].support_count(selected.fleet_sizes[0]),
        selected.mix[1].support_count(selected.fleet_sizes[1]),
    ];
    let specialist_count = [
        selected.mix[0].specialist_count(selected.fleet_sizes[0]),
        selected.mix[1].specialist_count(selected.fleet_sizes[1]),
    ];
    let fighter_count = [
        selected.fleet_sizes[0] - support_count[0] - specialist_count[0],
        selected.fleet_sizes[1] - support_count[1] - specialist_count[1],
    ];
    // Embed the actual side-specific source Beehive and Carrier
    // archetypes ONLY when requested. Their healing/support capabilities,
    // fleet metadata, visuals and colliders come from a known native game
    // scene, never from an approximate handcrafted stats table.
    let mut source_archetypes: Value = serde_json::from_str(SOURCE_ARCHETYPES)?;
    if original_game {
        let templates = source_archetypes["ships"].as_array_mut()
            .ok_or_else(|| invalid("native original game has no archetype registry"))?;
        for (side, originals) in selected.original_hulls.iter().enumerate() {
            for source in originals {
                let Some(kind) = source["ship_type"].as_u64()
                    .and_then(|value| u8::try_from(value).ok())
                else { continue };
                if !original_special_class(side, kind) { continue; }
                // Each native support/specialist imports its original
                // health/TSV, exact collision, weapon and lifecycle fields.
                // The ordinary CombatWorld consumes it for gameplay AND RL.
                if let Some(existing) = templates.iter_mut().find(|ship|
                    ship["side"] == side + 1 && ship["ship_type"] == kind)
                {
                    *existing = source.clone();
                } else {
                    templates.push(source.clone());
                }
            }
        }
        for side in 0..2 {
            let support = selected.mix[side].support_count(selected.fleet_sizes[side]);
            let specialist = selected.mix[side].specialist_count(selected.fleet_sizes[side]);
            let needed = (support > 0).then(|| selected.mix[side].support_type(side))
                .into_iter().chain((0..specialist).map(|index|
                    selected.mix[side].specialist_type_at(side, index)));
            for kind in needed {
                if kind == 17 { continue; } // Queen supplied by separate completed Challenge
                if !selected.original_hulls[side].iter().any(|ship|
                    ship["ship_type"] == kind)
                {
                    return Err(invalid(
                        "original campaign has no canonical specialist or support source for this fleet",
                    ).into());
                }
            }
            if support > 0 && selected.mix[side].support_type(side) == 5 {
                for kind in [8, 19] {
                    if !selected.original_hulls[1].iter().any(|ship|
                        ship["ship_type"] == kind)
                    {
                        return Err(invalid(
                            "original Carrier requires authentic Drone and Striker children",
                        ).into());
                    }
                }
            }
        }
    }
    if selected.mix.iter().any(|mix| matches!(mix, FleetMix::Queen)) {
        let queen = selected.queen_archetype.as_ref()
            .ok_or_else(|| invalid("original Queen FreePlay requires an authenticated Challenge boss"))?;
        // The source physical hull and its timed Yellow Jacket template
        // are faction-independent. Gameplay assigns spawned minions the
        // parent's true side. Never implement a separate Bee-side factory.
        let archetypes = source_archetypes["ships"].as_array_mut()
            .ok_or_else(|| invalid("native source archetypes are not a ship roster"))?;
        for side in 0..2 {
            if matches!(selected.mix[side], FleetMix::Queen) {
                let mut authored = (*queen).clone();
                authored["side"] = json!(side as i32 + 1);
                archetypes.push(authored);
            }
        }
    }
    if matches!(selected.mix[1], FleetMix::Factories) {
        let factory = selected.factory_archetype.as_ref()
            .ok_or_else(|| invalid("native FreePlay Factory requires an original campaign source"))?;
        source_archetypes["ships"].as_array_mut()
            .ok_or_else(|| invalid("native source archetypes have no ship list"))?
            .push(factory.clone());
    }
    if !original_game && support_count[1] > 0 && selected.mix[1].support_type(1) == 5 {
        // The sandbox Carrier carries both Drone and Striker combat
        // complements. Reuse the exact source-authored Drone hull and
        // weapon from the existing native game scene, discarding only
        // that example's external policy ownership. This does NOT
        // construct a new projectile or approximate its combat physics.
        let source: Value = serde_json::from_str(SOURCE_QUEEN)?;
        let mut drone = source["ships"].as_array()
            .and_then(|ships| ships.iter().find(|ship|
                ship["side"] == 2 && ship["ship_type"] == 8 &&
                ship["drone_carrier_id"].as_i64().is_some()))
            .ok_or_else(|| invalid("native original Carrier lacks a Drone source hull"))?
            .clone();
        drone.as_object_mut()
            .ok_or_else(|| invalid("native Drone source must be an object"))?
            .remove("policy");
        source_archetypes["ships"].as_array_mut()
            .ok_or_else(|| invalid("native Carrier archetypes lost their ship list"))?
            .push(drone);
    }
    if matches!(environment.mining, MiningField::Original) {
        scene["activate_mining"] = json!(true);
        scene["randomize_mining_asteroids"] = json!(true);
        if !scene["mining_asteroid_spawn_count_range"].is_array() {
            scene["mining_asteroid_spawn_count_range"] = json!([1, 5]);
        }
    } else {
        // Do not inherit an old random-field range from a copied source scene
        // when this generated battle uses fixed or disabled mining.
        scene["mining_asteroid_spawn_count_range"] = Value::Null;
    }
    if let MiningField::Fixed(ore_count) = environment.mining {
        // Duplicate the original authenticated physical mining collider
        // into a new, nonconflicting native scene identity. Its ore/health,
        // collision layer, and eventual depletion are handled by the shared
        // CombatWorld and Level, not by this fleet authoring screen.
        let mine = if original_game {
            selected.original_mining_asteroid.as_ref()
                .ok_or_else(|| invalid(
                    "original FreePlay mineral field needs its actual campaign asteroid"
                ))?.clone()
        } else {
            source_archetypes["mining_asteroids"]
                .as_array().and_then(|ores| ores.first())
                .ok_or_else(|| invalid("native sandbox has no mineable asteroid archetype"))?
                .clone()
        };
        // Source mining geometry is authoritative, but deployment
        // positions remain the player's selected FreePlay map layout.
        // Do not accidentally transport Neptune's mission coordinates
        // into an unrelated 320x200 skirmish map.
        let position = if original_game {
            json!([-2.0, 70.0])
        } else {
            mine["position"].clone()
        };
        let original = position.as_array().ok_or_else(||
            invalid("source mineable asteroid has no physical position"))?;
        let x = original.first().and_then(Value::as_f64)
            .ok_or_else(|| invalid("source mineable asteroid has no X coordinate"))?;
        let y = original.get(1).and_then(Value::as_f64)
            .ok_or_else(|| invalid("source mineable asteroid has no Y coordinate"))?;
        if !x.is_finite() || !y.is_finite() ||
            !matches!(ore_count, 2 | 8 | 16) ||
            (ore_count > 2 &&
                !environment.arena_size.is_some_and(|size| size >= 512)) ||
            (matches!(environment.terrain,
                Terrain::Cover | Terrain::DenseCover | Terrain::RandomCover) &&
                !environment.arena_size.is_some_and(|size|size>=512))
        {
            return Err(invalid("native mineral field needs a valid physical arena and source ore").into());
        }
        // Original two deposits retain their precise source coordinates;
        // additional mineable ores are neutral physical placements on a
        // larger map, with authentic original polygon, health and collision
        // layers. Their central lane lies outside both deployed fleet
        // halves and the classic map's small lower-center obstacle.
        const RICH_ORE: [[f64; 2]; 14] = [
            [-60.0, 60.0], [60.0, -60.0],
            [-60.0, -60.0], [60.0, 60.0],
            [-30.0, 30.0], [30.0, -30.0],
            [-30.0, -30.0], [30.0, 30.0],
            [-60.0, 0.0], [60.0, 0.0],
            [0.0, 100.0], [0.0, -100.0],
            [-30.0, 100.0], [30.0, -100.0],
        ];
        let positions = [[x, y], [-x, -y]].into_iter()
            .chain(RICH_ORE)
            .take(ore_count);
        // Keep these source body identities well below cloned fighter IDs,
        // and disjoint from every original live ship, MapObject and cover.
        let mut resources = Vec::with_capacity(ore_count);
        for (index, position) in positions.enumerate() {
            let mut ore = mine.clone();
            ore["entity_id"] = json!(31_i64 + index as i64);
            ore["position"] = json!(position);
            resources.push(ore);
        }
        scene["activate_mining"] = json!(true);
        scene["mining_asteroids"] = json!(resources);
    }
    let available = source_archetypes["ships"].as_array().ok_or_else(||
        invalid("native skirmish has no source ship archetypes"))?;
    for side in 0..2_usize {
        if support_count[side] == 0 { continue; }
        let side_id = side as i64 + 1;
        let archetype = selected.mix[side].support_type(side);
        let template = available.iter().find(|ship|
            ship["side"].as_i64() == Some(side_id) &&
            ship["ship_type"].as_u64() == Some(archetype)
        ).ok_or_else(|| invalid("native mixed fleet is missing its source support archetype"))?;
        let ship_id = 13 + side as i64;
        let squad_id = 103 + side as i64;
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| i64::from(player) == side_id);
        let offset = offsets[side][fighter_count[side] + specialist_count[side]];
        let mut ship = template.clone();
        ship["entity_id"] = json!(ship_id);
        ship["position"] = json!([
            (if side == 0 { -75.0 } else { 75.0 }) + offset[0], offset[1],
        ]);
        ship["user_controlled"] = json!(controlled);
        if archetype == 17 {
            let spawn = ship["special"]["spawn"].as_object_mut()
                .ok_or_else(|| invalid("native Queen support hull has no spawn state"))?;
            spawn.insert("initial_until_next_wave_seconds".into(), json!(0.0));
            spawn.insert("initial_start_immediate".into(), json!(true));
            spawn.insert("initial_next_wave_sequence".into(), json!(0));
            spawn.insert("initial_minions_spawned".into(), json!(0));
            spawn.insert("initial_max_concurrent_waves".into(), json!(0));
            spawn.insert("initial_active_waves".into(), json!([]));
        }
        ship["fleet_ship_id"] = json!(ship_id);
        if side == 1 && archetype == 5 {
            carrier_parents.push((ship_id, squad_id, [75.0 + offset[0], offset[1]], controlled));
        }
        scene["ships"].as_array_mut().ok_or_else(||
            invalid("native mixed fleet scene lost its physical roster"))?
            .push(ship);
        scene["squads"].as_array_mut().ok_or_else(||
            invalid("native mixed fleet scene lost its real squad roster"))?
            .push(json!({
                "item_id": squad_id, "side": side_id,
                "members": [ship_id],
                "shooting_strategy_id": 1,
                "user_controlled": controlled,
                "can_accept_input": controlled,
                "command_bans": [],
            }));
    }
    // Source special abilities are genuine ships, not cloned fighter stats.
    // Only the first specialist of each side is authored; its physical
    // beacon/charge definitions come from the same game scenario as combat.
    for side in 0..2_usize {
        if specialist_count[side] == 0 { continue; }
        let side_id = side as i64 + 1;
        let specialist_type = selected.mix[side].specialist_type(side);
        let template = available.iter().find(|ship|
            ship["side"].as_i64() == Some(side_id) &&
            ship["ship_type"].as_u64() == Some(specialist_type)
        ).ok_or_else(|| invalid("native specialist hull has no authentic source archetype"))?;
        let ship_id = 15 + side as i64;
        let squad_id = 105 + side as i64;
        let offset = offsets[side][fighter_count[side]];
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| i64::from(player) == side_id);
        let mut ship = template.clone();
        ship["entity_id"] = json!(ship_id);
        ship["fleet_ship_id"] = json!(ship_id);
        // Imported scenes may reuse the same mission-local special weapon
        // ID. Assign a fresh FreePlay owner identity before CombatWorld
        // binds the real source Charge/Bomb/Detonation behavior.
        if ship["special_weapon"].is_object() {
            ship["special_weapon"]["weapon_id"] =
                json!(7_000_i64 + side as i64 * 256 + fighter_count[side] as i64);
        }
        ship["position"] = json!([
            (if side == 0 { -75.0 } else { 75.0 }) + offset[0], offset[1],
        ]);
        ship["user_controlled"] = json!(controlled);
        if specialist_type == 18 {
            ship["special"]["enabled"] = json!(true);
        }
        scene["ships"].as_array_mut().ok_or_else(||
            invalid("native specialist fleet lost its physical scene ships"))?
            .push(ship);
        scene["squads"].as_array_mut().ok_or_else(||
            invalid("native specialist fleet lost its physical source squads"))?
            .push(json!({
                "item_id": squad_id, "side": side_id, "members": [ship_id],
                "shooting_strategy_id": 1,
                "user_controlled": controlled, "can_accept_input": controlled,
                "command_bans": [],
            }));
        match specialist_type {
            4 => miner_squads.push(squad_id),
            0 => charger_squads.push(squad_id),
            18 => {
                let sight = template["sight"]["source_sight"].as_f64()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| invalid("authored Scout has no source sight range"))?;
                scout_squads.insert(squad_id, sight);
            }
            10 | 22 => bombing_squads.push(squad_id),
            _ => return Err(invalid("unowned native specialist combat role").into()),
        }
    }
    for side in 0..2_usize {
        for index in 1..selected.fleet_sizes[side] {
            if matches!(selected.mix[side], FleetMix::OriginalCombined) {
                let classes = &selected.original_fighters[side];
                if classes.len() < 2 {
                    return Err(invalid("combined original fleet needs multiple real source classes").into());
                }
                let template = &classes[index % classes.len()];
                if template["side"] != side + 1 ||
                    template["policy"].is_object() ||
                    template["special"].is_object() ||
                    template["special_weapon"].is_object()
                {
                    return Err(invalid("combined original fleet cannot clone a policy or special ship").into());
                }
                // Every distinct class remains its own original physical
                // ship (including authentic turret/range, vision, and
                // sprite metadata), yet all enter the ONE game/learner
                // command roster and authoritative CombatWorld.
                let ship_id = 600_i64 + side as i64 * 200 + index as i64;
                let squad_id = 700_i64 + side as i64 * 200 + index as i64;
                let controlled = !selected.ai_both &&
                    selected.player_side.is_none_or(|player|
                        player == side as i32 + 1);
                let offset = offsets[side][index];
                let mut ship = template.clone();
                ship["entity_id"] = json!(ship_id);
                ship["fleet_ship_id"] = json!(ship_id);
                ship["persistent_fleet"] = json!(true);
                ship["user_controlled"] = json!(controlled);
                ship["position"] = json!([
                    (if side == 0 { -75.0 } else { 75.0 }) + offset[0], offset[1],
                ]);
                ship["formation_offset"] = json!([0.0, 0.0]);
                scene["ships"].as_array_mut()
                    .ok_or_else(|| invalid("native mixed source lost its physical ship list"))?
                    .push(ship);
                scene["squads"].as_array_mut()
                    .ok_or_else(|| invalid("native mixed source lost its physical squad list"))?
                    .push(json!({
                        "item_id": squad_id, "side": side as i32 + 1,
                        "members": [ship_id], "shooting_strategy_id": 1,
                        "user_controlled": controlled, "can_accept_input": controlled,
                        "command_bans": [],
                    }));
                squad_ids[side].push(squad_id);
                continue;
            }
            let specialist = specialist_count[side] != 0 &&
                (fighter_count[side]..fighter_count[side] + specialist_count[side])
                    .contains(&index);
            let supporting = index >= fighter_count[side] + specialist_count[side];
            let support_origin = fighter_count[side] + specialist_count[side];
            if specialist {
                if index == fighter_count[side] {
                    // The first specialty hull is the source template.
                    squad_ids[side].push(105 + side as i64);
                } else if matches!(selected.mix[side], FleetMix::Miners) {
                    // A Carpenter Bee has no source-owned child, active
                    // special weapon or lifecycle contract. It is safe to
                    // use the shared clone path for this ordinary miner.
                    let side_base = (side as i64 + 1) * 100;
                    let new_squad = 2_000 + side_base + index as i64;
                    let new_ship = 10_000 + side_base + index as i64;
                    let offset = offsets[side][index];
                    let origin = offsets[side][fighter_count[side]];
                    cloned.clone_squads.push(NativeSquadClone {
                        source_squad_item_id: 105 + side as i64,
                        new_squad_item_id: new_squad,
                        ship_ids: vec![new_ship],
                        by: [offset[0] - origin[0], offset[1] - origin[1]],
                        count_as_fleet_value: true,
                        carrier_links: Vec::new(),
                    });
                    squad_ids[side].push(new_squad);
                    miner_squads.push(new_squad);
                } else {
                    // Independent Scouts, Carpenter Bees, Barges, Fire
                    // Barges and Yellow Jackets all use their ORIGINAL
                    // hulls. Only ordinary homogeneous Carpenter squads
                    // may clone a source body. Mixed formations must
                    // preserve per-unit abilities and weapon identities.
                    let side_id = side as i64 + 1;
                    let specialist_index = index - fighter_count[side];
                    let ship_type = selected.mix[side]
                        .specialist_type_at(side, specialist_index);
                    let template = available.iter().find(|ship|
                        ship["side"].as_i64() == Some(side_id) &&
                        ship["ship_type"] == ship_type
                    ).ok_or_else(|| invalid("multi-specialist fleet lacks physical source class"))?;
                    let expected_special = match ship_type {
                        4 if side == 0 => None,
                        18 => Some("scout"),
                        0 if side == 1 => Some("barge"),
                        10 if side == 1 => Some("fire_barge"),
                        22 => Some("yellow_jacket"),
                        _ => return Err(invalid("source specialist class conflicts with faction").into()),
                    };
                    let scout = ship_type == 18;
                    let miner = ship_type == 4;
                    if expected_special.is_some_and(|kind| template["special"]["kind"] != kind) ||
                        (miner && template.get("special").is_some()) ||
                        (scout && !template["special"]["beacon"].is_object()) ||
                        (!scout && !miner && !template["special_weapon"].is_object())
                    {
                        return Err(invalid("native specialist lacks its source ability contract").into());
                    }
                    // Allocate below the 10,000+ cloned-ship space, with
                    // disjoint per-side entity/squad identities and unique
                    // physical Bomb weapon IDs. Scout Beacons allocate
                    // their own runtime identities through CombatWorld.
                    let ship_id = 600_i64 + side as i64 * 200 + index as i64;
                    let squad_id = 700_i64 + side as i64 * 200 + index as i64;
                    let weapon_id = 7_000_i64 + side as i64 * 256 + index as i64;
                    let offset = offsets[side][index];
                    let controlled = !selected.ai_both &&
                        selected.player_side.is_none_or(|player| player == side as i32 + 1);
                    let mut ship = template.clone();
                    ship["entity_id"] = json!(ship_id);
                    ship["fleet_ship_id"] = json!(ship_id);
                    if scout {
                        ship["special"]["enabled"] = json!(true);
                    }
                    if !scout && !miner {
                        ship["special_weapon"]["weapon_id"] = json!(weapon_id);
                    }
                    ship["position"] = json!([
                        (if side == 0 { -75.0 } else { 75.0 }) + offset[0], offset[1],
                    ]);
                    ship["formation_offset"] = json!([0.0, 0.0]);
                    ship["user_controlled"] = json!(controlled);
                    scene["ships"].as_array_mut()
                        .ok_or_else(|| invalid("native specialist scene lost ship roster"))?
                        .push(ship);
                    scene["squads"].as_array_mut()
                        .ok_or_else(|| invalid("native specialist scene lost squad roster"))?
                        .push(json!({
                            "item_id": squad_id, "side": side_id, "members": [ship_id],
                            "shooting_strategy_id": 1,
                            "user_controlled": controlled,
                            "can_accept_input": controlled,
                            "command_bans": [],
                        }));
                    squad_ids[side].push(squad_id);
                    match ship_type {
                        4 => miner_squads.push(squad_id),
                        18 => {
                            let sight = template["sight"]["source_sight"].as_f64()
                                .filter(|v| v.is_finite() && *v > 0.0)
                                .ok_or_else(|| invalid("source Scout has no authenticated sight"))?;
                            scout_squads.insert(squad_id, sight);
                        }
                        0 => charger_squads.push(squad_id),
                        10 | 22 => bombing_squads.push(squad_id),
                        _ => unreachable!("validated source specialist role"),
                    }
                }
                continue;
            }
            let source_squad = if supporting {
                103 + side as i64
            } else { 101 + side as i64 };
            if supporting && index == support_origin {
                // The first support ship is already a real source hull,
                // not a duplicated or simulated clone.
                squad_ids[side].push(source_squad);
                support_squads.push(source_squad);
                continue;
            }
            // Independent source-compatible entity/Stage identities per
            // side, stable when the opposite fleet's composition changes.
            let side_base = (side as i64 + 1) * 100;
            let new_squad = 2_000 + side_base + index as i64;
            let new_ship = 10_000 + side_base + index as i64;
            let offset = offsets[side][index];
            let base = if supporting { offsets[side][support_origin] }
                else { [0.0, 0.0] };
            if supporting && matches!(selected.mix[side].support_type(side), 5 | 9) {
                // Both authentic Carriers (with source-owned Drone/Striker
                // children) and real production Factories require independent
                // physical FleetShip ownership. Use the original source
                // body for every copy, never clone a relationship-bearing
                // or historically saved ship through a generic squad edit.
                // Only the Carrier gets its existing free flight deck.
                let authored_ship_id = 100 + index as i64;
                let authored_squad_id = 200 + index as i64;
                let mut carrier = scene["ships"].as_array()
                    .and_then(|ships| ships.iter().find(|ship|
                        ship["entity_id"] == 14))
                    .ok_or_else(|| invalid("native human support Carrier template is missing"))?
                    .clone();
                carrier["entity_id"] = json!(authored_ship_id);
                carrier["fleet_ship_id"] = json!(authored_ship_id);
                carrier["position"] = json!([75.0 + offset[0], offset[1]]);
                let controlled = !selected.ai_both &&
                    selected.player_side.is_none_or(|player| player == 2);
                carrier["user_controlled"] = json!(controlled);
                scene["ships"].as_array_mut().ok_or_else(||
                    invalid("native scene has no physical carrier roster"))?.push(carrier);
                scene["squads"].as_array_mut().ok_or_else(||
                    invalid("native scene has no carrier squad registry"))?.push(json!({
                        "item_id": authored_squad_id,
                        "side": 2, "members": [authored_ship_id],
                        "shooting_strategy_id": 1,
                        "user_controlled": controlled,
                        "can_accept_input": controlled,
                        "command_bans": [],
                    }));
                if matches!(selected.mix[side], FleetMix::Factories) {
                    // Factories retain original production hull and
                    // fleet health; they have no Carrier flight deck.
                    if scene["ships"].as_array()
                        .and_then(|ships| ships.last())
                        .is_none_or(|ship| ship["ship_type"] != 9)
                    {
                        return Err(invalid(
                            "native Factory fleet is missing its original production class",
                        ).into());
                    }
                } else {
                    carrier_parents.push((
                        authored_ship_id, authored_squad_id,
                        [75.0 + offset[0], offset[1]], controlled,
                    ));
                }
                squad_ids[side].push(authored_squad_id);
                support_squads.push(authored_squad_id);
                continue;
            }
            cloned.clone_squads.push(NativeSquadClone {
                source_squad_item_id: source_squad,
                new_squad_item_id: new_squad,
                ship_ids: vec![new_ship],
                by: [offset[0] - base[0], offset[1] - base[1]],
                // An intentionally built fighter/support fleet has real
                // independent combat value even though the cloned squads
                // are not persistent SavedSquads in a player's campaign.
                // Legacy ad-hoc scene clones still default to false.
                count_as_fleet_value: true,
                carrier_links: Vec::new(),
            });
            squad_ids[side].push(new_squad);
            if supporting { support_squads.push(new_squad); }
        }
    }
    let mut carrier_children = HashMap::<i64, Vec<i64>>::new();
    let mut free_striker_squads = Vec::<(i64, bool)>::new();
    let mut free_drone_squads = Vec::<(i64, bool)>::new();
    let mut deck_hulls = 0_i64;
    let mut deck_squad_count = 0_i64;
    if !carrier_parents.is_empty() {
        let striker_template = available.iter().find(|ship|
            ship["side"] == 2 && ship["ship_type"] == 19
        ).ok_or_else(|| invalid("authored Carrier has no original Striker child template"))?;
        if striker_template["special"]["kind"] != "striker" ||
            !striker_template["special_weapon"].is_object()
        {
            return Err(invalid("authored Carrier Striker has no physical Bomb weapon").into());
        }
        let striker_size = catalog.sprite_size(19)
            .ok_or_else(|| invalid("original Striker sprite extents are missing"))?;
        let drone_template = available.iter().find(|ship|
            ship["side"] == 2 && ship["ship_type"] == 8
        ).ok_or_else(|| invalid("authored Carrier has no original Drone child template"))?;
        if !drone_template["turrets"].as_array().is_some_and(|weapons| !weapons.is_empty()) ||
            drone_template.get("policy").is_some()
        {
            return Err(invalid("native Carrier Drone needs an original, non-policy turret").into());
        }
        let drone_size = catalog.sprite_size(8)
            .ok_or_else(|| invalid("original Drone sprite extents are missing"))?;
        // All allocated source hulls and stage clones are placed according
        // to these exact offsets. Reserve their extents before choosing
        // the free child's new physical position.
        let mut occupied = Vec::new();
        for side in 0..2_usize {
            for index in 0..selected.fleet_sizes[side] {
                let kind = if matches!(selected.mix[side], FleetMix::OriginalCombined) {
                    original_kinds[side][index % original_kinds[side].len()]
                } else if let FleetMix::SourceClass(kind) = selected.mix[side] {
                    kind
                } else if index >= fighter_count[side] + specialist_count[side] {
                    selected.mix[side].support_type(side)
                } else if index >= fighter_count[side] {
                    selected.mix[side].specialist_type_at(
                        side, index - fighter_count[side],
                    )
                } else if side == 0 { 21 } else { 13 };
                let extents = catalog.sprite_size(kind)
                    .ok_or_else(|| invalid("native Carrier fleet has no source sprite extents"))?;
                let offset = offsets[side][index];
                let x = (if side == 0 { -75.0 } else { 75.0 }) + offset[0];
                occupied.push((x, offset[1], extents.x * 0.5, extents.y * 0.5));
            }
        }
        let formations = match &selected.carrier_deck {
            CarrierDeck::Stock(squads) => squads.clone(),
            CarrierDeck::Custom(size) => (0..*size).flat_map(|_| [19, 8].map(|kind|
                StockCarrierSquad { kind, offsets: vec![[0.0, 0.0]] }
            )).collect(),
        };
        for (parent_id, parent_squad, parent_position, controlled) in carrier_parents {
            let mut children = Vec::with_capacity(formations.len());
            for formation in &formations {
                let (template, size) = if formation.kind == 8 {
                    (drone_template, drone_size)
                } else {
                    (striker_template, striker_size)
                };
                let slots = if formation.offsets.len() == 1 {
                    &[[0.0, 0.0]][..]
                } else {
                    formation.offsets.as_slice()
                };
                // Reserve the complete formation before installing any member.
                let footprint = Aabb::from_points(&slots.iter().map(|slot|
                    Vec2::new(slot[0], slot[1])).collect::<Vec<_>>())
                    .ok_or_else(|| invalid("Carrier formation must contain at least one hull"))?;
                let midpoint = (footprint.min + footprint.max) * 0.5;
                let extents = footprint.max - footprint.min + size;
                let position = place_free_carrier_child(parent_position,
                    [extents.x, extents.y], &mut occupied)?;
                let mut members = Vec::with_capacity(slots.len());
                for (slot, offset) in slots.iter().zip(&formation.offsets) {
                    // Keep free deck IDs below every generated roster clone.
                    if deck_hulls >= 2_000 {
                        return Err(invalid("Carrier complement exceeds the native fleet layout capacity").into());
                    }
                    let id = 4_000 + deck_hulls;
                    let mut ship = template.clone();
                    ship["entity_id"] = json!(id);
                    ship["position"] = json!([
                        position[0] + slot[0] - midpoint.x,
                        position[1] + slot[1] - midpoint.y,
                    ]);
                    ship["formation_offset"] = json!(offset);
                    ship["user_controlled"] = json!(controlled);
                    ship["persistent_fleet"] = json!(false);
                    ship["fleet_ship_id"] = json!(parent_id);
                    ship["is_carrier_ship"] = json!(true);
                    if formation.kind == 8 {
                        ship["drone_carrier_id"] = json!(parent_id);
                    } else {
                        ship["special"]["carrier_id"] = json!(parent_id);
                        ship["special"]["offset_from_center"] = json!(offset);
                        ship["special_weapon"]["weapon_id"] = json!(30_000 + deck_hulls);
                    }
                    scene["ships"].as_array_mut().ok_or_else(||
                        invalid("native Carrier source lost its ship registry"))?.push(ship);
                    members.push(id);
                    deck_hulls += 1;
                }
                let squad_id = 4_000 + deck_squad_count;
                deck_squad_count += 1;
                scene["squads"].as_array_mut().ok_or_else(||
                    invalid("native Carrier source lost its squad registry"))?.push(json!({
                        "item_id": squad_id, "side": 2, "members": members,
                        "shooting_strategy_id": selected.shooting_priorities[1],
                        "user_controlled": controlled, "can_accept_input": controlled,
                        "is_carrier_squad": true, "command_bans": [],
                    }));
                if formation.kind == 8 {
                    free_drone_squads.push((squad_id, controlled));
                } else {
                    free_striker_squads.push((squad_id, controlled));
                }
                children.push(squad_id);
            }
            carrier_children.insert(parent_squad, children);
        }
    }
    if let Some(hivemind) = &selected.hivemind {
        // This is the original game's per-squad HiveMind ownership, not
        // scripted AI disguised as a network request. Even human squads
        // carry explicit non-HiveMind authority while Stage activation is
        // enabled. The ordinary DurableHiveMindConnection will manage
        // authentication, command hashes, outcomes and continuation.
        let mobility = scene["ships"].as_array()
            .ok_or_else(|| invalid("HiveMind battle has no physical ships"))?
            .iter().map(|ship| {
                let id = ship["entity_id"].as_i64()
                    .ok_or_else(|| invalid("HiveMind hull needs a physical identity"))?;
                let speed = ship["base_speed"].as_f64()
                    .filter(|speed| speed.is_finite() && *speed >= 0.0)
                    .ok_or_else(|| invalid("HiveMind hull needs authentic movement speed"))?;
                Ok::<_, io::Error>((id, speed > 0.0))
            }).collect::<Result<HashMap<_, _>, _>>()?;
        for squad in scene["squads"].as_array_mut()
            .ok_or_else(|| invalid("HiveMind battle has no source squads"))?
        {
            let side = squad["side"].as_i64()
                .ok_or_else(|| invalid("HiveMind squad lacks faction ownership"))?;
            let members = squad["members"].as_array()
                .ok_or_else(|| invalid("HiveMind squad lacks source physical members"))?;
            if members.is_empty() {
                return Err(invalid("HiveMind cannot own an empty native squad").into());
            }
            let mobile = members.iter().map(|member|
                member.as_i64().and_then(|id| mobility.get(&id).copied())
            ).collect::<Option<Vec<_>>>()
                .ok_or_else(|| invalid("HiveMind squad references an unknown physical hull"))?
                .into_iter().any(|mobile| mobile);
            squad["hivemind"] = json!({
                "opponent_id": hivemind.opponent_for_side(
                    i32::try_from(side).expect("validated Bee or Human side")),
                "hivemind_controlled": hivemind.controls(
                    i32::try_from(side).expect("validated Bee or Human side")),
                "immobile": !mobile,
            });
        }
        scene["activate_hivemind"] = json!(true);
        scene["hivemind_initial_command_delay_seconds"] =
            json!(hivemind.initial_delay_seconds);
        run["hivemind"] = hivemind.network.clone();
    }
    let level_name = scene["level_name"].as_str()
        .unwrap_or("Fleet Skirmish").to_owned();
    // The same Stage-owned full-asteroid pool is used in game play,
    // scripted AI, headless benchmarks and model training. Its Create-time
    // prefab/speed RNG and later physical fragmentation remain canonical.
    // Only a scenario's initial count changes; no alternate obstacle or
    // spawn loop is introduced for the fleet builder.
    let full_asteroids = environment.terrain.initial_asteroids();
    if full_asteroids > 0 || environment.asteroid_timer.is_some() {
        // Source two-player duels intentionally use one small prefab.
        // Asteroid scenarios instead author the complete REAL collider
        // palette. Each creation still draws its type and speed through
        // the same World RNG/Stage pool; no generated substitute hulls or
        // simplified collisions are introduced for the larger encounters.
        let palette = if selected.stock_physics.is_some() {
            let stock = stock_collision_asteroids()?;
            run["native_stage"]["shard_prefab_numbers"] = json!(stock.shard_prefab_numbers);
            run["native_stage"]["piece_prefab_numbers"] = json!(stock.piece_prefab_numbers);
            stock.prefab_numbers
        } else {
            CollisionAsteroidCatalog::embedded().map_err(|_|
                invalid("native moving asteroid terrain needs the source collider catalog")
            )?.asteroids().iter().map(|asset| asset.prefab_number).collect()
        };
        run["native_stage"]["asteroid_prefab_numbers"] = json!(palette);
    }
    scene["activate_collision_asteroids"] =
        json!(full_asteroids > 0 || environment.asteroid_timer.is_some());
    scene["initial_random_full_asteroids"] = json!(full_asteroids);
    if let Some([minimum,maximum])=environment.asteroid_timer {
        run["levels"][0]["collision_asteroid_timer"] = json!({
            "minimum_seconds":minimum,"maximum_seconds":maximum,
        });
    }
    scene["level_name"] = json!(format!(
        "{level_name}  |  Support: {} {}, {} {}  |  Specialist hulls: {} Bees, {} Humans",
        support_count[0],
        selected.mix[0].support_label(0),
        support_count[1],
        selected.mix[1].support_label(1),
        specialist_count[0], specialist_count[1],
    ));
    if environment.mining.enabled() {
        let title = scene["level_name"].as_str().unwrap_or("Fleet Skirmish");
        scene["level_name"] = json!(format!("{title}  |  Physical mineral field"));
    }
    if !matches!(environment.terrain, Terrain::Original) {
        // The two-player template's id=30 tiny box is a real authored
        // static collider. Remove it when choosing a different map.
        cloned.remove_static_ids.push(30);
    }
    let cover = match environment.terrain {
        Terrain::Open | Terrain::Original |
        Terrain::AsteroidField | Terrain::AsteroidStorm |
        Terrain::RandomCover | Terrain::PolygonCover | Terrain::Named(..) => &[][..],
        // Keep all cover in the map's central no-spawn lane. Native
        // 64- and 128-ship fleets occupy x<=-39 and x>=39; prefab
        // half-width is 25 and never overlaps a fresh ship by design.
        Terrain::Cover => &[[0.0, 52.0], [0.0, -52.0]][..],
        Terrain::DenseCover if matches!(selected.objective, Objective::Demolition) => &[
            // Keep a genuine unobstructed center lane for the physical
            // objective's radius-7 collider; the two nearest source
            // boxes end at y=-10 and y=10 respectively.
            [0.0, -80.0], [0.0, -35.0],
            [0.0, 35.0], [0.0, 80.0],
        ][..],
        Terrain::DenseCover => &[
            [0.0, -75.0], [0.0, -20.0],
            [0.0, 35.0], [0.0, 90.0],
        ][..],
    };
    cloned.add_static_boxes.extend(cover.iter().enumerate().map(|(index, &position)|
        cover_box(20_001 + index as i64, position)
    ));
    if let Terrain::Named(name, minimum) = environment.terrain {
        if environment.arena_size.is_none_or(|size| size < minimum) {
            return Err(invalid("the selected original layout needs a larger arena").into());
        }
        let mut last_terrain_id = 20_399;
        add_stock_named_terrain(name, &mut cloned, &mut last_terrain_id)?;
        let title = scene["level_name"].as_str().unwrap_or("Fleet Skirmish");
        scene["level_name"] = json!(format!("{title}  |  {name}"));
    }
    if matches!(environment.terrain,Terrain::PolygonCover) {
        if environment.arena_size.is_none_or(|size|size<512) ||
            selected.fleet_sizes.into_iter().any(|size|size>16)
        {
            return Err(invalid(
                "native polygon terrain needs a 512+ arena and at most 16 ships per side",
            ).into());
        }
        // Exercise both shipped concave source families in this terrain:
        // the standalone 208-vertex obstacle and Forest's 18-vertex block.
        // Their exact outlines flow through the same windowed, headless,
        // and PPO world builder.
        cloned.add_static_polygons.extend([
            NativePlacedStaticPolygon {
                entity_id:20_301, position:[0.0,-100.0],
                rotation_degrees:0.0,prefab_name:Some("Block (2)".into()),local_vertices:None,
                local_scale: None, kills_ships_on_contact: false, authored_health: None,
                source_terrain_visual: Some(1),
            },
            NativePlacedStaticPolygon {
                entity_id:20_302, position:[0.0,100.0],
                rotation_degrees:0.0,prefab_name:None,local_vertices:None,
                local_scale: None, kills_ships_on_contact: false, authored_health: None,
                source_terrain_visual: None,
            },
        ]);
    }
    if matches!(environment.terrain,Terrain::RandomCover) {
        if environment.original_map {
            scene["randomize_static_obstacles"] = json!(true);
        } else {
            let size = environment.arena_size.ok_or_else(||
                invalid("random cover requires a sufficiently large map"))?;
            let seed = environment.seed.ok_or_else(||
                invalid("random cover requires a persisted environment seed"))?;
            cloned.add_static_boxes.extend(original_random_cover(size, seed)?);
        }
    }
    if let Some(size) = environment.arena_size {
        if let Some(map) = &source_map {
            map.apply(&mut scene, &mut run);
            let mut last_border_id = 20_100;
            map.add_borders(&mut cloned, &mut last_border_id)?;
            scene["starting_positions"] =
                json!([deployment_axis.rotate([-deployed_home, 0.0]),
                       deployment_axis.rotate([deployed_home, 0.0])]);
        } else {
            apply_native_arena(&mut scene, &mut run, &mut cloned, size)?;
            scene["lethal_map_borders"] = json!(environment.lethal_borders);
            scene["constrain_map_borders"] = json!(!environment.lethal_borders);
        }
        // Move the original physical fleet and free Carrier complements
        // together, maintaining all authored relative hull/weapon offsets.
        // Clones resolve against these shifted source ships in the SAME
        // native layout installer. The shared Stage homes now match real
        // initial player/HiveMind positions rather than empty map space.
        let target_home = f64::from(deployed_home);
        for ship in scene["ships"].as_array_mut()
            .ok_or_else(|| invalid("native arena lost its physical ship list"))?
        {
            let side = ship["side"].as_i64()
                .ok_or_else(|| invalid("native arena hull has no faction"))?;
            let shift = match side {
                1 => 75.0 - target_home,
                2 => target_home - 75.0,
                _ => return Err(invalid("native arena contains an unknown faction").into()),
            };
            let position = ship["position"].as_array_mut()
                .ok_or_else(|| invalid("native arena hull lacks a physical position"))?;
            let x = position.first().and_then(Value::as_f64)
                .ok_or_else(|| invalid("native arena hull has no valid X coordinate"))?;
            if !x.is_finite() {
                return Err(invalid("native arena hull has invalid position").into());
            }
            position[0] = json!(x + shift);
        }
        let name = scene["level_name"].as_str().unwrap_or("Fleet Skirmish");
        scene["level_name"] = json!(format!("{name}  |  Arena: {size} x {size}{}",
            if environment.original_map { " (original planet)" }
            else if environment.lethal_borders { " (lethal borders)" } else { "" }));
    }
    // The sources and their true physical identities have all been
    // authored by now. Group only ordinary fighters, leaving original
    // specialist, support, Carrier and transient minion ownership intact.
    // The shared native Level merges these command owners after cloning
    // all physical bodies, before gameplay or RL policy registration.
    for side in 0..2_usize {
        let originals = std::mem::take(&mut squad_ids[side]);
        let mut groups = Vec::with_capacity(originals.len());
        for members in originals[..fighter_count[side]]
            .chunks(selected.squad_sizes[side])
        {
            let &primary = members.first()
                .ok_or_else(|| invalid("fighter squad group is empty"))?;
            groups.push(primary);
            if members.len() > 1 {
                cloned.merge_squads.push(NativeSquadMerge {
                    primary_squad_item_id: primary,
                    merged_squad_item_ids: members[1..].to_vec(),
                });
            }
        }
        // Group independent physical specialists only with the same
        // original hull class. An authored Scout Beacon, Barge charge,
        // Fire Barge explosion or Yellow Jacket detonation stays on its
        // OWN real ship: grouping changes the source squad command owner,
        // not any weapon, spawn or fleet record. Order cohorts by first
        // appearance for stable keyboard and reinforcement identities.
        let specialist_start = fighter_count[side];
        let specialist_end = specialist_start + specialist_count[side];
        let mut cohorts = Vec::<(u8, Vec<i64>)>::new();
        for (slot, &squad) in originals[specialist_start..specialist_end]
            .iter().enumerate()
        {
            let kind = selected.mix[side].specialist_type_at(side, slot);
            if let Some((_, members)) = cohorts.iter_mut()
                .find(|(class, _)| *class == kind)
            {
                members.push(squad);
            } else {
                cohorts.push((kind, vec![squad]));
            }
        }
        for (_, members) in cohorts {
            for cohort in members.chunks(selected.specialist_squad_sizes[side]) {
                let &primary = cohort.first()
                    .ok_or_else(|| invalid("native specialist squad is empty"))?;
                groups.push(primary);
                if cohort.len() > 1 {
                    cloned.merge_squads.push(NativeSquadMerge {
                        primary_squad_item_id: primary,
                        merged_squad_item_ids: cohort[1..].to_vec(),
                    });
                }
            }
        }
        groups.extend_from_slice(&originals[specialist_end..]);
        squad_ids[side] = groups;
    }
    // The same source hotkey metadata that GameState sets up for Unity's
    // initial player squads is now available to both local commanders and
    // independently authenticated LAN clients. Each side receives its own
    // stable 1..9,0 mapping after grouped squads have been constructed.
    for side in 0..2_usize {
        let controlled = !selected.ai_both &&
            selected.player_side.is_none_or(|player| player == side as i32 + 1);
        if !controlled { continue; }
        let count = u32::try_from(squad_ids[side].len())
            .map_err(|_| invalid("native player squad count overflow"))?;
        for (index, &squad_item_id) in squad_ids[side].iter().take(10).enumerate() {
            cloned.number_squads.push(NativeSquadShortcut {
                squad_item_id, side: side as i32 + 1,
                number: index as u32 + 1,
                original_squad_count: count,
            });
        }
    }
    if matches!(environment.mining, MiningField::Fixed(_)) &&
        matches!(environment.terrain,
            Terrain::Cover | Terrain::DenseCover | Terrain::RandomCover)
    {
        let size=environment.arena_size.ok_or_else(||
            invalid("mixed cover-and-mining authoring needs a real large map"))?;
        place_minerals_around_cover(&mut scene,&cloned,size)?;
    }
    if environment.original_map {
        deployment_axis.rotate_fleet(&mut scene, &mut cloned)?;
        if !matches!(environment.terrain, Terrain::Named(..)) {
            deployment_axis.rotate_custom_terrain(&mut scene, &mut cloned)?;
        }
    }
    rebase_generated_terrain_ids(&scene, &mut cloned)?;
    run["levels"][0]["native_layout"] = serde_json::to_value(&cloned)?;
    // Clamp the extraction trigger inside its physical arena, leaving
    // space for the collider and activation radius on smaller maps.
    // Preserve the original quarter-arena travel distance on large maps:
    // pushing the destination to the distant border would make the
    // 90-second escort mission unreachable at authentic ship speeds.
    let extraction_x = environment.arena_size
        .map_or(125.0, |size| (size as f32 * 0.25 + 50.0)
            .min(size as f32 * 0.5 - 18.0));
    let arena_bounds = Aabb {
        min: Vec2::new(-half_x, -half_y), max: Vec2::new(half_x, half_y),
    };
    let mut objective_terrain = if matches!(environment.terrain, Terrain::Named(..)) {
        named_terrain_bounds(&cloned)
    } else {
        Vec::new()
    };
    const EXTRACTION_RADIUS: f32 = 10.0;
    let mut extraction_point = [0.0; 2];
    let mut demolition_approaches = [[0.0; 2]; 2];
    let mut deferred_squads = Vec::new();
    if matches!(selected.objective, Objective::Survival) {
        let defender = selected.objective_side.ok_or_else(||
            invalid("survival requires a real defending faction"))?;
        let defenders_first_ship = if defender == 1 { 11 } else { 12 };
        run["levels"][0]["survival"] = json!({
            "defending_side": defender,
            "protected_ship_id": defenders_first_ship,
            "seconds": 90.0,
        });
    } else if matches!(selected.objective,
        Objective::Extraction | Objective::Withdrawal | Objective::Escort)
    {
        let player = selected.objective_side.ok_or_else(||
            invalid("extraction and escort require a real objective faction"))?;
        let destination = deployment_axis.faction_area(arena_bounds, (2 - player) as usize);
        // Preserve the earlier travel budget when an authored planetary
        // home is farther from the center than the custom arena's start.
        let distance = preferred_homes.map_or(extraction_x, |homes| {
            let home_distance = homes[(player - 1) as usize][1].abs();
            (extraction_x + deployed_home - home_distance).max(EXTRACTION_RADIUS)
        });
        let point = clear_objective_point(
            deployment_axis.world_position(if player == 1 { distance } else { -distance }),
            EXTRACTION_RADIUS, &objective_terrain, destination,
        )?;
        extraction_point = [point.x, point.y];
        if !objective_terrain.is_empty() {
            objective_terrain.push(Aabb::circle(point, EXTRACTION_RADIUS));
        }
        run["levels"][0]["extraction"] = json!({
            "player_side": player,
            "center": extraction_point,
            "half_extents": [6.0, 6.0],
            "activation_radius": EXTRACTION_RADIUS,
            "layer": 19,
        });
        if matches!(selected.objective, Objective::Withdrawal) {
            // Source Uranus II withdrawal is a completed DEFEAT, never
            // a fabricated extraction victory. Real surviving hulls
            // and their already mined resources remain in the World.
            run["levels"][0]["extraction"]["retreat_on_exit"] = json!(true);
            // A human commander must explicitly open the corridor. AI-vs-AI
            // benchmarks and a non-human mission owner retain the existing
            // active-zone scenario until scripted AI can issue a recorded
            // player-authorized retreat input.
            let human_owner = !selected.ai_both && !selected.benchmark &&
                selected.player_side.is_none_or(|side| side == player) &&
                !selected.hivemind.as_ref().is_some_and(|network|
                    network.controls(player));
            if human_owner {
                run["levels"][0]["extraction"]["requires_player_activation"] =
                    json!(true);
            }
        }
        if matches!(selected.objective, Objective::Escort) {
            // The first commander is a real mobile, immediately deployed
            // hull in either faction. Delivery and death use the same
            // extraction collider and shared terminal as headless training.
            run["levels"][0]["escort"] = json!({
                "escorting_side": player,
                "escorted_ship_id": if player == 1 { 11 } else { 12 },
                "seconds": 90.0,
            });
        }
    } else if matches!(selected.objective,
        Objective::TargetFlagship | Objective::TargetFactory | Objective::TargetQueen)
    {
        let attacker = selected.objective_side.ok_or_else(||
            invalid("target-ship mission requires an authentic attacking faction"))?;
        // Both command ships are real, initially deployed source hulls.
        // TargetShipObjective shares the exact combat death and reserved
        // reinforcement lifecycle of all other game terminal modes.
        run["levels"][0]["target_ship"] = json!({
            "attacking_side": attacker,
            "target_ship_id": if let Some((required_attacker, ship_id, _, kind)) =
                selected.objective.source_boss()
            {
                let defender = (2 - required_attacker) as usize;
                if attacker != required_attacker || support_count[defender] == 0 ||
                    !matches!((selected.mix[defender], kind),
                        (FleetMix::Factories, 9) | (FleetMix::Queen, 17)) ||
                    !scene["ships"].as_array().is_some_and(|ships|
                        ships.iter().any(|ship| ship["entity_id"] == ship_id &&
                            ship["ship_type"] == kind &&
                            ship["side"] == 3 - required_attacker))
                {
                    return Err(invalid("boss objective requires its real deployed source hull").into());
                }
                ship_id
            } else if attacker == 1 { 12 } else { 11 },
        });
    } else if matches!(selected.objective, Objective::Demolition) {
        let attacker = selected.objective_side.ok_or_else(||
            invalid("demolition requires a real attacking faction"))?;
        // This is a *physical* native MapObject, not a cosmetic marker:
        // authored collision, durable health, point-fire and terminal
        // logic all belong to the normal CombatWorld. Choose a fresh
        // identity distinct from the duel's original ships/obstacle.
        let target_id = 91_i64;
        let map_objects = scene.as_object_mut().ok_or_else(||
            invalid("fleet source scene must be a JSON object"))?
            .entry("map_objects").or_insert_with(|| json!([]));
        let mut target = if original_game {
            let mut source = environment.original_map_object.clone()
                .ok_or_else(|| invalid(
                    "original demolition game has no authored physical MapObject",
                ))?;
            if source["kind"] != "generic" ||
                !source["max_health"].as_i64().is_some_and(|hp| hp > 0) ||
                !source["collider"].is_object()
            {
                return Err(invalid(
                    "original demolition target is not a healthy physical MapObject",
                ).into());
            }
            source["entity_id"] = json!(target_id);
            source["position"] = json!([0.0, 0.0]);
            source["rotation_degrees"] = json!(0.0);
            source["health"] = source["max_health"].clone();
            source
        } else {
            json!({
                "entity_id": target_id,
                "kind": "generic",
                "position": [0.0, 0.0],
                "rotation_degrees": 0.0,
                "layer": 18,
                "max_health": 240,
                "collider": { "kind": "circle", "offset": [0.0, 0.0], "radius": 7.0 },
            })
        };
        let mut center = Vec2::new(0.0, 0.0);
        if !objective_terrain.is_empty() {
            let radius = bees_host::unity_scene_snapshot::NativePhysicalScene::authored_collider_radius(
                target["collider"].clone(),
            ).ok_or_else(|| invalid("demolition target has no valid collider"))?;
            center = clear_objective_point(center, radius, &objective_terrain, arena_bounds)?;
            target["position"] = json!([center.x, center.y]);
            objective_terrain.push(Aabb::circle(center, radius));
        }
        for (side, approach) in demolition_approaches.iter_mut().enumerate() {
            let distance = if attacker == side as i32 + 1 { 28.0 } else { 16.0 };
            let ideal = center + deployment_axis.world_position(if side == 0 { -distance } else { distance });
            let point = clear_objective_point(ideal, 4.0, &objective_terrain, arena_bounds)?;
            *approach = [point.x, point.y];
        }
        map_objects.as_array_mut().ok_or_else(||
            invalid("fleet scene has invalid MapObjects"))?.push(target);
        run["levels"][0]["demolition"] = json!({
            "attacking_side": attacker,
            "target_map_object_id": target_id,
            "seconds": 90.0,
        });
    }

    // Every wave is an ordinary source-identified physical squad, not a
    // fabricated wave spawner. Preserve the survival game's original enemy
    // waves; other game modes can defer either or both fleets as selected.
    // Keep the first squad per faction alive at tick zero. Physics reserves
    // every later hull, so no early elimination silently discards a wave.
    let defer_side = |side: usize| {
        if matches!(selected.objective, Objective::Survival) {
            selected.objective_side != Some(side as i32 + 1)
        } else {
            selected.reinforcements.includes(side)
        }
    };
    let mut wave_times_and_squads = Vec::new();
    for side in 0..2_usize {
        if !defer_side(side) { continue; }
        let late = &squad_ids[side][1..];
        for (index, &squad) in late.iter().enumerate() {
            let seconds = if (selected.reinforcements.on_command_ship_death() ||
                selected.reinforcements.on_opposing_extraction()) &&
                !matches!(selected.objective, Objective::Survival)
            {
                // Events are ordered with other authored wave triggers
                // and have no time barrier; they fire on the real source
                // commander death inside the shared combat transaction.
                0
            } else if index < late.len().div_ceil(2) { 25_u32 } else { 55 };
            wave_times_and_squads.push((seconds, side, squad));
            deferred_squads.push(squad);
            if let Some(children) = carrier_children.get(&squad) {
                // Native Level admits both authentic Carrier child
                // squads with their parent in the same reinforcement
                // transaction. No orphan Drone or Striker may enter
                // battle before its actual persistent Carrier.
                deferred_squads.extend(children.iter().copied());
            }
        }
    }
    if !wave_times_and_squads.is_empty() {
        // The native wave constructor requires nondecreasing source times
        // for timed plans. Death-triggered plans are separate event gates.
        // Stable faction/squad ties also preserve physical spawn order.
        wave_times_and_squads.sort_unstable_by_key(|&(seconds, side, squad)|
            (seconds, side, squad));
        run["levels"][0]["reinforcements"] = json!(
            wave_times_and_squads.iter().map(|&(seconds, side, squad)| {
                let mut group = vec![squad];
                if let Some(children) = carrier_children.get(&squad) {
                    group.extend(children.iter().copied());
                }
                if seconds == 0 {
                    // The pursuit gate waits on the opposing physical
                    // command ship's actual ShipExtracted event. Ordinary
                    // death reserves still use their own faction's real
                    // ShipDied callback. No UI flag or simulated exit.
                    if selected.reinforcements.on_opposing_extraction() {
                        json!({
                            "on_ship_extracted": if side == 0 { 12 } else { 11 },
                            "squad_item_ids": group,
                        })
                    } else {
                        json!({
                            "on_ship_destroyed": if side == 0 { 11 } else { 12 },
                            "squad_item_ids": group,
                        })
                    }
                } else {
                    json!({
                        "after_seconds": seconds as f32,
                        "squad_item_ids": group,
                    })
                }
            }).collect::<Vec<_>>()
        );
    }
    run["next_squad_item_id"] = json!(if deck_squad_count == 0 { 3_000 } else { 4_000 + deck_squad_count });
    run["run_id"] = json!(format!(
        "native-fleet-{}v{}-squad-{}v{}-mix-{}v{}-support-{}v{}-specialist-{}v{}-{}-{}-owner{}-ore{}-fog{}",
        selected.fleet_sizes[0], selected.fleet_sizes[1],
        selected.squad_sizes[0], selected.squad_sizes[1],
        selected.mix[0].label(), selected.mix[1].label(),
        support_count[0], support_count[1],
        specialist_count[0], specialist_count[1],
        if selected.benchmark { "benchmark" }
        else if selected.ai_both { "spectator" }
        else { selected.player_side.map_or("local", |side|
            if side == 1 { "bees" } else { "humans" }) },
        match selected.objective {
            Objective::Elimination => "elimination",
            Objective::Survival => "survival",
            Objective::Extraction => "extraction",
            Objective::Withdrawal => "withdrawal",
            Objective::Escort => "escort",
            Objective::Demolition => "demolition",
            Objective::TargetFlagship => "flagship-hunt",
            Objective::TargetFactory => "factory-assault",
            Objective::TargetQueen => "queen-boss",
        },
        selected.objective_side.unwrap_or(0),
        environment.mining.run_id(), u8::from(environment.fog_of_war),
    ));
    // A change in terrain, physical border rules or map scale changes
    // gameplay and training outcomes. Keep those source parameters in
    // the saved run identity for comparable replays and experiments.
    let arena_label = environment.arena_size
        .map_or_else(|| "source".to_owned(), |size| size.to_string());
    let terrain_label = match environment.terrain {
        Terrain::Open => "open",
        Terrain::Original => "original",
        Terrain::Cover => "cover",
        Terrain::DenseCover => "dense-cover",
        Terrain::RandomCover => "random-cover",
        Terrain::PolygonCover => "polygon-cover",
        Terrain::AsteroidField => "asteroid-field",
        Terrain::AsteroidStorm => "asteroid-storm",
        Terrain::Named(name, _) => name,
    }.to_ascii_lowercase().replace(' ', "-");
    let run_id = run["run_id"].as_str()
        .ok_or_else(|| invalid("native fleet has no saved run identity"))?;
    run["run_id"] = json!(format!(
        "{run_id}-arena{arena_label}-{terrain_label}-borders{}",
        if environment.original_map { "original-planet" }
        else if environment.arena_size.is_none() { "source" }
        else if environment.lethal_borders { "lethal" } else { "solid" },
    ));
    // Source hull classes can have identical menu/mix labels but very
    // different health, sight, weapons and terminal outcomes. Include
    // their actual immutable class IDs in every saved game identity.
    if selected.source_fighter.iter().any(Option::is_some) {
        let id = run["run_id"].as_str()
            .ok_or_else(|| invalid("source fighter has no immutable run identity"))?;
        let a = selected.source_fighter[0].as_ref()
            .and_then(|ship| ship["ship_type"].as_u64()).unwrap_or(21);
        let b = selected.source_fighter[1].as_ref()
            .and_then(|ship| ship["ship_type"].as_u64()).unwrap_or(13);
        // A flexible original fleet can field 64 ships per faction.
        // Store compact sorted class counts, not one long token per
        // physical ship, in the durable replay/session identity.
        let mixed = original_kinds.iter().map(|classes| {
            let mut counts = std::collections::BTreeMap::<u8, usize>::new();
            for &kind in classes { *counts.entry(kind).or_default() += 1; }
            counts.iter().map(|(kind, count)| format!("{kind}x{count}"))
                .collect::<Vec<_>>().join("_")
        }).collect::<Vec<_>>();
        run["run_id"] = json!(format!(
            "{id}-original-classes-{a}v{b}-mix-{}v{}",
            if mixed[0].is_empty() { "none" } else { mixed[0].as_str() },
            if mixed[1].is_empty() { "none" } else { mixed[1].as_str() },
        ));
    }
    let id = run["run_id"].as_str()
        .ok_or_else(|| invalid("planetary art selection needs a saved run identity"))?
        .to_owned();
    let planet = match environment.map_background {
        NativeMapBackdrop::Pluto => "pluto",
        NativeMapBackdrop::Neptune => "neptune",
        NativeMapBackdrop::Titania => "titania",
        NativeMapBackdrop::Uranus => "uranus",
    };
    run["run_id"] = json!(format!("{id}-planet-{planet}"));
    if let Some([minimum,maximum])=environment.asteroid_timer {
        let identity=run["run_id"].as_str()
            .ok_or_else(||invalid("timed asteroid battle has no run identity"))?
            .to_owned();
        run["run_id"]=json!(format!(
            "{identity}-timed-asteroids-{minimum}to{maximum}s",
        ));
    }
    if selected.ai_both || !matches!(selected.ai_tactics,
        [AiTactics::Aggressive, AiTactics::Aggressive])
    {
        let id = run["run_id"].as_str()
            .ok_or_else(|| invalid("AI doctrine lacks source identity"))?;
        run["run_id"] = json!(format!(
            "{id}-doctrine-{}v{}",
            selected.ai_tactics[0].label(), selected.ai_tactics[1].label(),
        ));
    }
    if selected.specialist_squad_sizes != [1, 1] {
        let id = run["run_id"].as_str()
            .ok_or_else(|| invalid("specialist squad has no saved run identity"))?;
        run["run_id"] = json!(format!(
            "{id}-specialist-group-{}v{}",
            selected.specialist_squad_sizes[0], selected.specialist_squad_sizes[1],
        ));
    }
    if support_count[1] > 0 && selected.mix[1].support_type(1) == 5 {
        let id = run["run_id"].as_str()
            .ok_or_else(|| invalid("Carrier fleet is missing its saved source ID"))?;
        run["run_id"] = json!(match &selected.carrier_deck {
            CarrierDeck::Custom(count) => format!("{id}-deck{count}"),
            CarrierDeck::Stock(_) => format!("{id}-stock-deck-{deck_squad_count}s-{deck_hulls}h"),
        });
    }
    if let Some(hivemind) = &selected.hivemind {
        let id = run["run_id"].as_str()
            .ok_or_else(|| invalid("HiveMind battle is missing its run identity"))?;
        run["run_id"] = json!(if let Some(second) =
            hivemind.second_opponent_id.filter(|_| hivemind.controlled_side == 0) {
            format!("{id}-hivemind-both-{}v{second}", hivemind.opponent_id)
        } else {
            format!("{id}-hivemind-side{}", hivemind.controlled_side)
        });
    }
    // Different arrival patterns must have different immutable source IDs,
    // especially when saved battles later become separate PPO experiments.
    if !wave_times_and_squads.is_empty() &&
        !matches!(selected.objective, Objective::Survival)
    {
        let run_id = run["run_id"].as_str()
            .ok_or_else(|| invalid("native fleet run identity is missing"))?
            .to_owned();
        run["run_id"] = json!(format!(
            "{run_id}-{}", selected.reinforcements.label(),
        ));
    }
    if selected.ai_both && !selected.benchmark {
        // FishTank-style spectator sessions repeat the exact same physics
        // World with new episode seeds and native source AI commands. No
        // second game, training policy, or headless benchmark is involved.
        // Terminal fleets are reset by the ordinary Level lifecycle.
        if !matches!(selected.spectator_episodes, 1 | 4 | 16 | 64) {
            return Err(invalid("Fish Tank series must contain 1, 4, 16, or 64 battles").into());
        }
        // The source budget is per physical battle. A long spectator
        // series must not silently time out after the original first
        // match's 12,000 simulation rounds. Recycle through the existing
        // Level lifecycle, with one immutable run budget across episodes.
        let single_battle_budget = run["max_rounds"].as_u64()
            .ok_or_else(|| invalid("Fish Tank source has no physical round budget"))?;
        // The canonical terminal counts fixed dt in f32. Permit a small
        // number of additional physical ticks per episode for rounding
        // and same-tick episode turnover without consuming the next
        // battle's timeout budget. Do not shorten the authored deadline.
        let per_battle_budget = single_battle_budget
            .checked_add(if selected.spectator_episodes > 1 { 32 } else { 0 })
            .ok_or_else(|| invalid("Fish Tank physical budget overflows"))?;
        let series_budget = per_battle_budget
            .checked_mul(selected.spectator_episodes as u64)
            .ok_or_else(|| invalid("Fish Tank series round budget overflows"))?
        run["max_rounds"] = json!(series_budget);
        run["episodes_per_world"] = json!(selected.spectator_episodes);
        if selected.spectator_episodes > 1 {
            // The normal one-battle game is deliberately unbounded by a
            // fabricated mission deadline. A multi-battle Fish Tank must
            // instead finish every physical episode, even if a scripted
            // patrol or surviving turret stalemates. The shared game
            // terminal records a draw at the SOURCE single-battle budget,
            // after which the existing Level reset owns the next match.
            let fixed_dt = scene["fixed_dt_seconds"].as_f64()
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .ok_or_else(|| invalid("Fish Tank source has no fixed physical step"))?;
            let timeout = single_battle_budget as f64 * fixed_dt;
            if !timeout.is_finite() || timeout <= 0.0 ||
                timeout > f64::from(f32::MAX)
            {
                return Err(invalid("Fish Tank episode timeout is outside physical limits").into());
            }
            run["levels"][0]["game_timeout_seconds"] = json!(timeout as f32);
        }
        run["status_every_rounds"] = json!(2_000);
    }
    if selected.benchmark {
        // A repeatable multi-CPU stress case: the runner does no GUI or
        // Python inference here, and writes its normal sampled CPU/SPS
        // measurements in run/rollout-summary.json.
        // Mission deadlines are 90s. A 6,000-step benchmark with twelve
        // episodes would time out before physical objective completion and
        // report arbitrary fast throughput. Leave every authored episode
        // enough fixed-step budget to execute and measure the same terminal
        // used in the actual playable mission.
        let mission = !matches!(selected.objective, Objective::Elimination);
        run["max_rounds"] = json!(if mission { 12_000 } else { 6_000 });
        run["episodes_per_world"] = json!(if mission { 2 } else { 12 });
        run["rounds_per_window"] = json!(128);
        run["timing_sample_period"] = json!(32);
        run["status_every_rounds"] = json!(2_000);
        run["physics_workers"] = json!(selected.benchmark_workers);
    }
    // AI squads use the ordinary source command director and target real
    // opposing SquadLifetimes, not an approximate trainer-only opponent.
    // Cycling through the entire opposite roster lets battle AI switch
    // targets as individual ships die; local-human squads own no script.
    let mut queues = Vec::new();
    for side in 0..2_usize {
        if selected.hivemind.as_ref().is_some_and(|hivemind|
                hivemind.controls(side as i32 + 1)) ||
            (!selected.ai_both &&
             selected.player_side.is_none_or(|player| player == side as i32 + 1))
        {
            continue;
        }
        for (position, &owner) in squad_ids[side].iter().enumerate() {
            let supporting = support_squads.contains(&owner);
            let scout = scout_squads.get(&owner).copied();
            let miner = miner_squads.contains(&owner);
            let bomber = bombing_squads.contains(&owner);
            let charger = charger_squads.contains(&owner);
            // A source-authored Aggressive lifetime still owns all
            // physical movement, weapon targeting and enemy deaths.
            // Do not store O(allies * enemies) scripted target lists
            // for a large battle: after one target dies the nearest live
            // opponent is chosen deterministically from the actual roster.
            // Passive support has no guns. Only scripted squads reach
            // this loop; a player's commander never loses input authority.
            let mission_owner = selected.objective_side == Some(side as i32 + 1);
            let orders = if supporting && mission_owner && side == 1 &&
                !matches!(selected.mix[side], FleetMix::Queen | FleetMix::Factories) &&
                matches!(selected.objective,
                    Objective::Extraction | Objective::Withdrawal)
            {
                // The original Carrier is a mobile source ship. It must
                // physically reach extraction alongside its fighters;
                // passive Beehives and WarpGates remain immobile support.
                vec![json!({"kind": "move_to_point", "destination": extraction_point})]
            } else if supporting && mission_owner && side == 1 &&
                !matches!(selected.mix[side], FleetMix::Queen | FleetMix::Factories) &&
                matches!(selected.objective, Objective::Escort)
            {
                // Mobile Carriers defend the moving command convoy with
                // the same Guard lifetime used by the other escorts.
                vec![json!({
                    "kind": "guard",
                    "friendly_squad_item_id": squad_ids[side][0],
                })]
            } else if supporting {
                vec![json!({"kind": "hold"})]
            } else if mission_owner &&
                matches!(selected.objective, Objective::Survival) &&
                position == 0
            {
                // The protected hull stays alive behind the defense. Its
                // normal physical turrets can still attack nearby enemies;
                // sending it on Aggressive pursuit defeats the objective.
                vec![json!({"kind": "hold"})]
            } else if mission_owner &&
                matches!(selected.objective,
                    Objective::Extraction | Objective::Withdrawal)
            {
                // The original Uranus withdrawal awards the opponent a
                // victory only after the final eligible ship physically
                // exits the shared CombatWorld. Miner AI can collect real
                // ore before returning; no model-only reward is invented.
                let mut commands = Vec::new();
                if matches!(selected.objective, Objective::Withdrawal) &&
                    miner && environment.mining.enabled()
                {
                    commands.push(json!({"kind": "mining_nearest"}));
                }
                commands.push(json!({"kind": "move_to_point", "destination": extraction_point}));
                commands
            } else if mission_owner &&
                matches!(selected.objective, Objective::Escort) &&
                position == 0
            {
                // The first physical squad owns the escorted commander.
                // Its remaining allies protect it using the original
                // squad combat strategies.
                vec![json!({"kind": "move_to_point", "destination": extraction_point})]
            } else if mission_owner &&
                matches!(selected.objective, Objective::Escort)
            {
                // The rest of the convoy's mobile squads follow its
                // real command ship through native Guard lifetime
                // semantics. Nearest-enemy pursuit would abandon the
                // moving escort target.
                vec![json!({
                    "kind": "guard",
                    "friendly_squad_item_id": squad_ids[side][0],
                })]
            } else if !mission_owner &&
                matches!(selected.objective, Objective::Demolition) &&
                position == 0
            {
                // One physical defender holds the objective instead of
                // chasing the first decoy across the arena. Its weapons
                // remain normal automatically acquired combat turrets.
                vec![
                    json!({"kind": "move_to_point", "destination": demolition_approaches[side]}),
                    json!({"kind": "hold"}),
                ]
            } else if mission_owner &&
                matches!(selected.objective, Objective::Demolition) &&
                    scout.is_none() && !miner && !bomber && !charger
            {
                // Approach within the actual turret firing range, then
                // use the source point-fire controller against the live
                // authored MapObject collider. No custom weapon simulator.
                vec![
                    json!({"kind": "move_to_point", "destination": demolition_approaches[side]}),
                    json!({"kind": "bombard_map_object", "target_map_object_id": 91}),
                ]
            } else if mission_owner &&
                matches!(selected.objective,
                    Objective::TargetFlagship | Objective::TargetFactory | Objective::TargetQueen) &&
                !bomber && !charger && scout.is_none()
            {
                // The original TargetEnemy command follows the physical
                // commander squad's authenticated lifetime. Eliminating
                // bystanders never completes this specific objective.
                vec![json!({
                    "kind": "target_enemy",
                    "enemy_squad_item_id": selected.objective.source_boss()
                        .map_or(squad_ids[1 - side][0], |(_, _, squad, _)| squad),
                })]
            } else if !mission_owner &&
                matches!(selected.objective,
                    Objective::TargetFlagship | Objective::TargetFactory | Objective::TargetQueen) &&
                position == 0
            {
                // The actual flagship holds its starting defensive lane
                // instead of chasing a distant decoy into the attacking
                // fleet. Its original turrets keep firing automatically.
                vec![json!({"kind": "hold"})]
            } else if !mission_owner &&
                matches!(selected.objective,
                    Objective::TargetFlagship | Objective::TargetFactory | Objective::TargetQueen) &&
                !bomber && !charger && scout.is_none() && !miner
            {
                // Protect the real hull with the shared Guard command's
                // changing live formation, pursuit and target lifetime.
                vec![json!({
                    "kind": "guard",
                    "friendly_squad_item_id": selected.objective.source_boss()
                        .map_or(squad_ids[side][0], |(_, _, squad, _)| squad),
                })]
            } else if miner {
                // A genuine source Carpenter Bee uses the existing
                // authored mining order; on depletion it selects the next
                // visible physical ore body rather than minting minerals.
                vec![json!({"kind": "mining_nearest"})]
            } else if let Some(max_sight) = scout {
                // The real Scouting command owns vision, discovery and
                // Beacon deployment. Moving to one arbitrary waypoint
                // would skip its distinctive physical mechanics.
                vec![json!({
                    "kind": "scouting",
                    "max_sight": max_sight,
                    "human_side": scene["human_side"],
                })]
            } else if bomber {
                vec![json!({"kind": "bombing_nearest"})]
            } else if charger {
                vec![json!({"kind": "charge_nearest"})]
            } else {
                // Between real combat orders, allied fighter squads can
                // repair at an existing Beehive. An unavailable heal never
                // grants health; the scripted director advances to the
                // ordinary source maneuver on its next fixed tick.
                let mut orders = Vec::new();
                if support_count[side] > 0 && selected.mix[side].support_type(side) == 2 {
                    orders.push(json!({"kind": "heal_available"}));
                }
                orders.push(json!({"kind": selected.ai_tactics[side].source_order(position)}));
                orders
            };
            // Only commands that physically complete a one-shot goal
            // terminate their script. Escort defenders and ordinary
            // bombardment interceptors still need repeated live target
            // selection as opposing squads are killed.
            let one_shot_goal = mission_owner && match selected.objective {
                Objective::Extraction | Objective::Withdrawal => true,
                Objective::Escort | Objective::Survival => position == 0,
                Objective::Demolition =>
                    !supporting && scout.is_none() && !miner && !bomber && !charger,
                _ => false,
            };
            let mut queue = json!({
                "squad_item_id": owner,
                "repeat": !supporting && !one_shot_goal &&
                    !matches!(selected.ai_tactics[side], AiTactics::WarpRetreat),
                "orders": orders,
            });
            if deferred_squads.contains(&owner) {
                queue["activation"] = json!({"kind": "on_deployment"});
            }
            queues.push(queue);
        }
    }
    // Free Strikers and Drones remain physically real members of their
    // Carrier family. Use the existing BombingRun for enemy Strikers and
    // normal targeting for enemy Drones; player-owned or HiveMind-owned
    // decks retain their actual command authority without competing AI.
    for (children, command) in [
        (free_striker_squads, "bombing_nearest"),
        (free_drone_squads, "aggressive_nearest"),
    ] {
        for (child_squad, player_controlled) in children {
            if player_controlled || selected.hivemind.as_ref()
                .is_some_and(|hivemind| hivemind.controls(2))
            { continue; }
            // Carrier Drones defend the real escorted command squad rather
            // than chasing distant enemies away from the convoy. Strikers
            // retain their source bombing role; both use ordinary Level
            // commands, movement and weapon targeting.
            let extraction = selected.objective_side == Some(2) &&
                matches!(selected.objective,
                    Objective::Extraction | Objective::Withdrawal);
            let escort_guard = command == "aggressive_nearest" &&
                selected.objective_side == Some(2) &&
                matches!(selected.objective, Objective::Escort);
            let orders = if extraction {
                // Extraction terminates only after every mobile friendly
                // ship exits, including physically independent Carrier
                // children. A bombing/attack loop would keep an otherwise
                // evacuated fleet permanently in the battle.
                vec![json!({
                    "kind": "move_to_point",
                    "destination": extraction_point,
                })]
            } else if escort_guard {
                vec![json!({
                    "kind": "guard",
                    "friendly_squad_item_id": squad_ids[1][0],
                })]
            } else {
                vec![json!({"kind": command})]
            };
            let mut queue = json!({
                "squad_item_id": child_squad,
                "repeat": !extraction,
                "orders": orders,
            });
            if deferred_squads.contains(&child_squad) {
                queue["activation"] = json!({"kind": "on_deployment"});
            }
            queues.push(queue);
        }
    }
    run["levels"][0]["scripted_queues"] = json!(queues);
    // Direct and cloned squads share the same authored Scene source. Every
    // spawned reinforcement, child Carrier squad and default fighter gets
    // the correct target strategy and custom color through the ONE Level
    // materializer rather than a second post-spawn UI authority.
    for squad in scene["squads"].as_array_mut()
        .ok_or_else(|| invalid("fleet archive lost its original squad registry"))?
    {
        let side = squad["side"].as_u64()
            .and_then(|side| side.checked_sub(1))
            .and_then(|side| usize::try_from(side).ok())
            .filter(|&side| side < 2)
            .ok_or_else(|| invalid("original fleet squad has an invalid side"))?;
        squad["shooting_strategy_id"] = json!(selected.shooting_priorities[side]);
        if let Some(rgb) = selected.colors[side] {
            squad["custom_color_rgb"] = json!(rgb);
        }
    }
    // Preserve every visual/tactical selection in the durable physical
    // run identity used by replays and native training conversions.
    let identity = run["run_id"].as_str()
        .ok_or_else(|| invalid("squad preferences need a source run identity"))?
        .to_owned();
    let paint = |color: Option<[u8; 3]>| color.map_or_else(
        || "source".to_owned(),
        |rgb| format!("{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2]),
    );
    run["run_id"] = json!(format!(
        "{identity}-priority-{}v{}-paint-{}v{}",
        selected.shooting_priorities[0], selected.shooting_priorities[1],
        paint(selected.colors[0]), paint(selected.colors[1]),
    ));
    if let Some(seed) = environment.seed {
        run["levels"][0]["seed"] = json!(seed);
    } else if !selected.benchmark && (scene["randomize_static_obstacles"] == true ||
        scene["randomize_mining_asteroids"] == true)
    {
        run["levels"][0]["seed"] = json!(new_environment_seed()?);
    }
    if selected.benchmark {
        // Every independent World must have the same fully authored AI
        // commands, physical hulls and objectives. Fan out only AFTER
        // queues are installed; otherwise all but World 1 become idle
        // and an apparent SPS improvement measures no meaningful combat.
        // The native runtime remaps per-World Stage squad lifetimes.
        let original = run["levels"][0].clone();
        run["levels"] = Value::Array((0..selected.benchmark_worlds)
            .map(|index| {
                let mut level = original.clone();
                level["world_id"] = json!(index as u64 + 1);
                level["level_id"] = json!(index as i64 + 1);
                level["seed"] = json!(BENCHMARK_SEED + (index as u64) * 1_009);
                level
            }).collect());
    }
    if selected.stock_physics.is_some() {
        for hull in scene["ships"].as_array_mut().into_iter().flatten() {
            let controlled = hull["user_controlled"] == true;
            super::unity_freeplay::set_ability_controller(hull, controlled)?;
        }
    }
    let scene_path = parent.join("replay-source-scene.json");
    let run_path = parent.join("replay-source-run.json");
    // Saved battles, recorded replays, and trainable source archives own
    // their scene in this same directory. Resolve it relative to the run,
    // not the developer's absolute Windows/Linux save path, so moving or
    // copying a complete battle archive preserves its physical identity.
    for level in run["levels"].as_array_mut().ok_or_else(||
        invalid("native fleet build has no physical Levels"))?
    {
        level["scene"] = json!("replay-source-scene.json");
    }
    // Generated playable fleets continue the same native World after an
    // interruption. Headless benchmark/trainable cohorts retain their
    // independent performance and checkpoint configuration.
    if !selected.benchmark {
        run["host_recovery_checkpoint"] = json!("native-host-checkpoint.json");
    }
    // Benchmark worlds share identical source and layout. Validate that
    // physical roster once, before making the run discoverable.
    let started = std::time::Instant::now();
    let config: RunConfig = serde_json::from_value(run.clone())?;
    let level = config.levels.first()
        .ok_or_else(|| invalid("native fleet build has no physical Levels"))?;
    let stage = super::load_run_stage_assets(&config, parent)?;
    let parse_physical = |scene: &Value| -> Result<_, Box<dyn Error>> {
        let mut physical = bees_host::unity_scene_snapshot::NativePhysicalScene::parse_scene_with_assets(
            &serde_json::to_string(scene)?, &stage,
        ).map_err(|error| super::contextual("generated fleet scene", error))?;
        if let Some(layout) = &level.native_layout {
            physical.apply_native_layout(layout, stage.box_catalog(), stage.polygon_catalog())
                .map_err(|error| super::contextual("generated fleet layout", error))?;
        }
        Ok(physical)
    };
    if let Some(layout) = &level.native_layout {
        validate_fire_tank_contacts(layout, &stage)?;
    }
    let mut physical = parse_physical(&scene)?;
    if (environment.original_map || matches!(environment.terrain, Terrain::Named(..))) &&
        place_fleets(&mut scene, &physical, &objective_terrain, deployment_axis, preferred_homes)?
    {
        physical = parse_physical(&scene)?;
    }
    let validation_wall_seconds = started.elapsed().as_secs_f64();

    super::persist_new_json(&scene_path, &scene)?;
    // A run link can exist even if its final directory sync failed.
    // Keep its scene whenever publication has reached that point.
    if let Err(error) = super::persist_new_json(&run_path, &run) {
        if matches!(run_path.try_exists(), Ok(false)) {
            if let Err(cleanup) = fs::remove_file(&scene_path) {
                return Err(io::Error::other(format!(
                    "could not publish generated fleet ({error:?}) or remove its new scene ({cleanup})"
                )).into());
            }
        }
        return Err(error.into());
    }
    println!("{}", json!({
        "kind": "native_freeplay_source_verified",
        "physical_entities": physical.entities.len(),
        "worlds": config.levels.len(),
        "validation_wall_seconds": validation_wall_seconds,
    }));
    if !carrier_children.is_empty() {
        println!("{}", json!({
            "kind": "native_freeplay_carrier_decks_authored",
            "carriers": carrier_children.len(),
            "carrier_squads": deck_squad_count,
            "carrier_hulls": deck_hulls,
            "source_configuration": matches!(&selected.carrier_deck, CarrierDeck::Stock(_)),
        }));
    }
    Ok(run_path)
}
