//! Migration of history attached to the same authored career identities.
//! Source profiles never create a native victory, reward or purchased hull.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::Path;

use bees_host::scene_builder::NativeAuthoredEntity;
use bees_host::unity_scene_snapshot::{
    NativeSavedShipPlacement, NativeSavedSquadTactics, NativeSquadColorSetting,
};
use serde::{Deserialize, Serialize};

use super::battle_catalog::BattleCatalog;
use super::unity_library_progress::read_json;
use super::{invalid, load_native_fleet_edit_scene, resolve};

const FILE: &str = "unity-fleet-progress.json";
const LIMIT: u64 = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 32768;

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FleetBaseline {
    pub campaign_id: String,
    pub side: i32,
    pub fleet: Vec<FleetShip>,
    pub squads: Vec<SquadBaseline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<ImportedAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<CareerOpening>,
}

/// The original save holds a spendable balance and aggregate score.
/// Individual pre-migration matches are not available as native receipts.
#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CareerOpening {
    pub next_level: usize,
    pub balance: u64,
    pub score: i64,
    pub bee_wins: u64,
    pub human_wins: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_outcomes: Option<BTreeMap<usize, HistoricalOutcome>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HistoricalOutcome {
    Victory,
    Defeat,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UnityCareerProfile {
    current_human_campaign_level: usize,
    #[serde(default)]
    current_human_challenge_level: usize,
    #[serde(default, rename = "MinedTSV")]
    mined_tsv: u32,
    #[serde(default)]
    campaign_score: i32,
    #[serde(default)]
    challenge_score: i32,
    #[serde(default)]
    bee_campaign_wins: u32,
    #[serde(default)]
    human_campaign_wins: u32,
    #[serde(default)]
    bee_challenge_wins: u32,
    #[serde(default)]
    human_challenge_wins: u32,
}

impl CareerOpening {
    pub fn read_profile(path: &Path, catalog: &BattleCatalog, side: i32) -> io::Result<Self> {
        let profile: UnityCareerProfile = read_json(path, 128 * 1024)?;
        let value = match catalog.unity_career_mode(side) {
            Some(super::battle_catalog::UnityCareerMode::Challenge) => Self {
                next_level: profile.current_human_challenge_level,
                balance: 0,
                score: i64::from(profile.challenge_score),
                bee_wins: u64::from(profile.bee_challenge_wins),
                human_wins: u64::from(profile.human_challenge_wins),
                resume_outcomes: None,
            },
            Some(super::battle_catalog::UnityCareerMode::Campaign) => Self {
                next_level: profile.current_human_campaign_level,
                balance: u64::from(profile.mined_tsv),
                score: i64::from(profile.campaign_score),
                bee_wins: u64::from(profile.bee_campaign_wins),
                human_wins: u64::from(profile.human_campaign_wins),
                resume_outcomes: None,
            },
            None => return Err(invalid("Unity career profile needs the original human campaign or Challenge catalog")),
        };
        Ok(value)
    }
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportedAssignment {
    pub fleet_id: i64,
    pub source_squad: i64,
    pub target_squad: i64,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct FleetShip {
    #[serde(rename = "i")]
    pub id: i64,
    #[serde(rename = "t")]
    pub ship_type: u8,
    #[serde(default, rename = "n")]
    pub name: String,
    #[serde(rename = "d")]
    pub dead: u8,
    #[serde(rename = "b")]
    pub fought: u64,
    #[serde(rename = "w")]
    pub won: u64,
    #[serde(rename = "f")]
    pub shots: u64,
    #[serde(rename = "dd")]
    pub damage_done: u64,
    #[serde(rename = "r")]
    pub damage_received: u64,
    #[serde(rename = "k")]
    pub kills: u64,
    #[serde(default, rename = "m")]
    pub minerals: u64,
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SquadBaseline {
    pub id: i64,
    pub name: String,
    pub stats: SquadStats,
    pub tactics: Option<NativeSavedSquadTactics>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SquadStats {
    pub battles_fought: u64,
    pub battles_won: u64,
    pub ships_lost: u64,
    pub damage_done: u64,
    pub damage_received: u64,
    pub kills: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SavedSquad {
    id: i64,
    side: i32,
    name: String,
    #[serde(default)]
    cease_fire: bool,
    #[serde(default)]
    is_matching_speed: bool,
    chosen_shooting_strategy: String,
    color: Color,
    stats: SquadStats,
    #[serde(default)]
    ships: Vec<SquadShip>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SquadShip {
    fleet_id: i64,
    ship_type: String,
    offset: Offset,
}

#[derive(Deserialize)]
struct Offset { x: f32, y: f32 }

#[derive(Deserialize)]
struct Color { r: f32, g: f32, b: f32, a: f32 }

impl Color {
    fn setting(&self) -> io::Result<NativeSquadColorSetting> {
        if [self.r, self.g, self.b, self.a].iter().any(|channel| !(0.0..=1.0).contains(channel)) {
            return Err(invalid("Unity SavedSquad has an invalid color"));
        }
        Ok(if self.a == 0.0 {
            NativeSquadColorSetting::Clear
        } else {
            NativeSquadColorSetting::Custom([self.r, self.g, self.b]
                .map(|channel| (channel * 255.0).round() as u8))
        })
    }
}

struct ShipProof {
    ship_type: u8,
    source_squad: i64,
    consistent_owner: bool,
    movable: bool,
}

struct SquadProof {
    sightings: usize,
    matching_settings: bool,
    should_chase: bool,
    common_offsets: HashMap<i64, [f32; 2]>,
}

fn saved_name(name: &str) -> bool {
    name.len() <= 256 && name.chars().all(|character| !character.is_control())
}

impl FleetBaseline {
    pub fn read(output: &Path) -> io::Result<Option<Self>> {
        match read_json(&output.join(FILE), LIMIT) {
            Ok(baseline) => Ok(Some(baseline)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn write(&self, output: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > LIMIT {
            return Err(invalid("projected Unity fleet baseline is too large"));
        }
        bees_host::checkpoint_file::persist_new_bytes(&output.join(FILE), &bytes)
            .map_err(|error| super::contextual("Unity FleetShip baseline", error))
    }

    pub fn validate(&self, campaign: &str) -> io::Result<()> {
        let mut ships = HashSet::new();
        let mut squads = HashSet::new();
        let mut assigned = HashSet::new();
        let live_ships = self.fleet.iter().filter(|ship| ship.dead == 0)
            .map(|ship| ship.id).collect::<HashSet<_>>();
        if self.campaign_id != campaign || !matches!(self.side, 1 | 2) ||
            self.fleet.len() > MAX_RECORDS || self.squads.len() > MAX_RECORDS ||
            self.assignments.len() > self.fleet.len() ||
            (self.fleet.is_empty() && self.squads.is_empty()) ||
            self.fleet.iter().any(|ship| ship.id <= 0 || !ships.insert(ship.id) ||
                usize::from(ship.ship_type) >= bees_sim::ship_assets::SHIP_TYPE_COUNT ||
                ship.dead > 1 || ship.won > ship.fought || !saved_name(&ship.name)) ||
            self.squads.iter().any(|squad| squad.id <= 0 || !squads.insert(squad.id) ||
                squad.stats.battles_won > squad.stats.battles_fought || !saved_name(&squad.name) ||
                squad.tactics.as_ref().is_some_and(|tactics|
                    tactics.saved_squad_id != squad.id || tactics.side != self.side ||
                    !(1..=40).contains(&tactics.shooting_strategy_id) || !tactics.placements_valid() ||
                    tactics.formation.is_some() ||
                    tactics.placements.as_ref().is_some_and(|placements|
                        placements.iter().any(|placement| !ships.contains(&placement.fleet_ship_id))))) ||
            self.assignments.iter().any(|plan|
                !assigned.insert(plan.fleet_id) || !live_ships.contains(&plan.fleet_id) ||
                plan.source_squad <= 0 || plan.source_squad == plan.target_squad ||
                !squads.contains(&plan.target_squad))
        {
            return Err(invalid("invalid or conflicting Unity fleet history"));
        }
        Ok(())
    }

    pub fn from_unity(
        catalog: &BattleCatalog, root: &Path, fleet_file: &Path, squad_file: &Path, side: i32,
    ) -> Result<Self, Box<dyn Error>> {
        let campaign = catalog.campaign_id.as_ref()
            .ok_or_else(|| invalid("Unity fleet history requires a campaign catalog"))?;
        if !matches!(side, 1 | 2) ||
            !catalog.battles.iter().filter_map(|battle| battle.mission.as_ref())
                .all(|mission| mission.player_side == side)
        {
            return Err(invalid("Unity fleet history must match the catalog's player faction").into());
        }
        let mut fleet = read_json::<Vec<FleetShip>>(fleet_file, LIMIT)?;
        let mut squads = read_json::<Vec<SavedSquad>>(squad_file, LIMIT)?;
        if fleet.len() > MAX_RECORDS || squads.len() > MAX_RECORDS {
            return Err(invalid("Unity fleet history exceeds the supported roster size").into());
        }
        squads.retain(|squad| squad.side == side);
        let initial_squads = squads.len();
        let mut memberships = HashMap::<i64, Option<i64>>::new();
        for squad in &squads {
            for ship in &squad.ships {
                memberships.entry(ship.fleet_id)
                    .and_modify(|target| *target = None).or_insert(Some(squad.id));
            }
        }
        let variant_paths = catalog.battles.iter()
            .filter(|battle| battle.mission.is_some()).flat_map(|battle| battle.configurations())
            .map(|config| resolve(root, config)).collect::<HashSet<_>>();
        let mut source_fleet = HashMap::<i64, ShipProof>::new();
        let mut source_squads = BTreeMap::<i64, SquadProof>::new();
        for path in &variant_paths {
            let scene = load_native_fleet_edit_scene(path)?;
            let ships = scene.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.side == side &&
                    scene.fleet.get(ship.entity_id).is_some_and(|item| item.has_persistent_fleet_value) =>
                    ship.fleet_ship_id.map(|id| (ship.entity_id, (id, ship.ship_type))),
                _ => None,
            }).collect::<HashMap<_, _>>();
            for squad in scene.source_squads.iter().filter(|squad|
                squad.side == side && squad.player_permissions.user_controlled)
            {
                let Some(id) = squad.saved_squad_id else { continue };
                let mut offsets = HashMap::new();
                for entity_id in &squad.members {
                    let Some(&(fleet_id, kind)) = ships.get(entity_id) else { continue; };
                    let needs_move = memberships.get(&fleet_id).copied().flatten()
                        .is_some_and(|target| target != id);
                    let movable = !needs_move || scene.can_reassign_authored_ship(side, *entity_id);
                    let proof = source_fleet.entry(fleet_id).or_insert(ShipProof {
                        ship_type: kind, source_squad: id, consistent_owner: true, movable,
                    });
                    if proof.ship_type != kind {
                        return Err(invalid("authored campaign FleetShip changes class between levels").into());
                    }
                    proof.consistent_owner &= proof.source_squad == id;
                    proof.movable &= movable;
                    if let Some(offset) = scene.authored_formation_offset(*entity_id) {
                        offsets.insert(fleet_id, [offset.x, offset.y]);
                    }
                }
                let proof = source_squads.entry(id).or_insert_with(|| SquadProof {
                    sightings: 0, matching_settings: true, should_chase: squad.should_chase,
                    common_offsets: offsets.clone(),
                });
                proof.sightings += 1;
                proof.common_offsets.retain(|id, offset| offsets.get(id) == Some(&*offset));
                proof.matching_settings &= proof.should_chase == squad.should_chase;
            }
        }
        let initial_ships = fleet.len();
        fleet.retain(|ship| source_fleet.get(&ship.id)
            .is_some_and(|proof| proof.ship_type == ship.ship_type));
        fleet.sort_unstable_by_key(|ship| ship.id);
        let verified_ships = fleet.iter().map(|ship| (ship.id, ship))
            .collect::<HashMap<_, _>>();
        let assets = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| super::contextual("original ship catalog", error))?;
        let reserved_squads = catalog.battles.iter().filter_map(|battle| battle.mission.as_ref())
            .flat_map(|mission| &mission.victory_squads)
            .map(|grant| grant.saved_squad_id).collect::<HashSet<_>>();
        let mut saved = Vec::new();
        let mut unmatched_placements = 0;
        let mut assignments = Vec::new();
        for squad in squads {
            let Some(proof) = source_squads.get(&squad.id)
                .filter(|_| !reserved_squads.contains(&squad.id))
            else { continue };
            let mut placements = Vec::new();
            for ship in squad.ships {
                let verified = verified_ships.get(&ship.fleet_id)
                    .filter(|owned| assets.by_type(owned.ship_type)
                        .is_some_and(|kind| kind.name == ship.ship_type));
                if let Some(owned) = verified {
                    let source = &source_fleet[&ship.fleet_id];
                    if owned.dead == 0 && source.consistent_owner && source.movable &&
                        source.source_squad != squad.id && proof.sightings == variant_paths.len() &&
                        memberships.get(&ship.fleet_id).copied().flatten() == Some(squad.id)
                    {
                        assignments.push(ImportedAssignment {
                            fleet_id: ship.fleet_id, source_squad: source.source_squad,
                            target_squad: squad.id,
                        });
                    }
                    if let Some([x, y]) = proof.common_offsets.get(&ship.fleet_id).copied() {
                        // SavedSquad stores the absolute slot offset. The
                        // native edit format stores a nudge from that slot.
                        let delta = [ship.offset.x - x, ship.offset.y - y];
                        if delta.iter().any(|value| value.abs() > 0.0001) {
                            placements.push(NativeSavedShipPlacement {
                                fleet_ship_id: ship.fleet_id, offset: delta,
                            });
                        }
                        continue;
                    }
                }
                unmatched_placements += 1;
            }
            let tactics = if proof.sightings == variant_paths.len() && proof.matching_settings {
                let registry = &bees_hivemind::protocol::SHOOTING_STRATEGIES;
                let shooting_strategy_id = registry.iter().position(|name|
                    *name == squad.chosen_shooting_strategy.as_str())
                    .ok_or_else(|| invalid("unrecognized Unity saved shooting strategy"))? as u8 + 1;
                Some(NativeSavedSquadTactics {
                    side, saved_squad_id: squad.id, shooting_strategy_id,
                    should_chase: proof.should_chase, cease_fire: squad.cease_fire,
                    match_speed: Some(squad.is_matching_speed), color_setting: Some(squad.color.setting()?),
                    formation: None, placements: (!placements.is_empty()).then_some(placements),
                })
            } else { None };
            saved.push(SquadBaseline { id: squad.id, name: squad.name, stats: squad.stats, tactics });
        }
        saved.sort_unstable_by_key(|squad| squad.id);
        assignments.sort_unstable_by_key(|plan| plan.fleet_id);
        let baseline = Self {
            campaign_id: campaign.clone(), side, fleet, squads: saved, assignments, opening: None,
        };
        baseline.validate(campaign)?;
        println!("{}", serde_json::json!({
            "kind": "native_unity_fleet_identity_matches",
            "matched_ships": baseline.fleet.len(),
            "unmatched_ships": initial_ships - baseline.fleet.len(),
            "matched_squads": baseline.squads.len(),
            "unmatched_squads": initial_squads - baseline.squads.len(),
            "matched_tactics": baseline.squads.iter().filter(|squad| squad.tactics.is_some()).count(),
            "unmatched_placements": unmatched_placements,
            "matched_reassignments": baseline.assignments.len(),
            "validated_stage_variants": variant_paths.len(),
        }));
        Ok(baseline)
    }
}
