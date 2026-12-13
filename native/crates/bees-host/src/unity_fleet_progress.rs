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
use sha2::{Digest, Sha256};

use super::battle_catalog::{BattleCatalog, CampaignCasualtySlot};
use super::unity_library_progress::{decode_json, read_json, read_json_bytes};
use super::{invalid, load_native_fleet_edit_scene, resolve};

const FILE: &str = "unity-fleet-progress.json";
const LIMIT: u64 = 16 * 1024 * 1024;
const MAX_RECORDS: usize = 32768;

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FleetBaseline {
    pub campaign_id: String,
    pub side: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<FleetImportIdentity>,
    pub fleet: Vec<FleetShip>,
    pub squads: Vec<SquadBaseline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assignments: Vec<ImportedAssignment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<CareerOpening>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_hulls: Vec<ImportedHull>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub created_squad_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub casualty_slots: BTreeMap<i64, CampaignCasualtySlot>,
}

/// The exact fleet and squad files used to build a committed import.
#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FleetImportIdentity {
    fleet_sha256: [u8; 32],
    squads_sha256: [u8; 32],
    restore_owned: bool,
}

pub(super) struct FleetImportSource {
    fleet: Vec<u8>,
    squads: Vec<u8>,
    pub identity: FleetImportIdentity,
}

impl FleetImportSource {
    pub fn read(fleet: &Path, squads: &Path, restore_owned: bool) -> io::Result<Self> {
        let fleet = read_json_bytes(fleet, LIMIT)?;
        let squads = read_json_bytes(squads, LIMIT)?;
        let identity = FleetImportIdentity {
            fleet_sha256: Sha256::digest(&fleet).into(),
            squads_sha256: Sha256::digest(&squads).into(),
            restore_owned,
        };
        Ok(Self { fleet, squads, identity })
    }
}

#[derive(Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportedHull {
    pub fleet_id: i64,
    pub ship_type: u8,
    pub saved_squad_id: i64,
    pub price_tsv: u64,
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
    #[serde(rename = "SavedSquadId")]
    _saved_squad_id: i32,
    // The original pre-side-specific save stored one `CurrentLevel` for its
    // single campaign. Preserve that progress when importing those profiles;
    // modern per-side fields always take precedence when present.
    #[serde(default)]
    current_level: Option<usize>,
    #[serde(default)]
    current_human_campaign_level: Option<usize>,
    #[serde(default)]
    current_bee_campaign_level: Option<usize>,
    #[serde(default)]
    current_human_challenge_level: usize,
    #[serde(default)]
    current_bee_challenge_level: usize,
    #[serde(default, rename = "MinedTSV")]
    mined_tsv: u32,
    #[serde(default)]
    campaign_score: i32,
    #[serde(default)]
    challenge_score: i32,
    #[serde(default)]
    bee_campaign_wins: Option<u32>,
    #[serde(default)]
    human_campaign_wins: Option<u32>,
    // These counters belonged to the original single campaign format.
    #[serde(default)]
    bee_wins: Option<u32>,
    #[serde(default)]
    human_wins: Option<u32>,
    #[serde(default)]
    bee_challenge_wins: u32,
    #[serde(default)]
    human_challenge_wins: u32,
    titania_one_won: Option<bool>,
    titania_two_won: Option<bool>,
}

impl CareerOpening {
    pub fn read_profile(
        path: &Path, catalog: &BattleCatalog, side: i32,
        mut resume_outcomes: Option<BTreeMap<usize, HistoricalOutcome>>,
    ) -> io::Result<Self> {
        let profile: UnityCareerProfile = read_json(path, 128 * 1024)?;
        let bee_side = side == 1;
        let value = match catalog.unity_career_mode(side) {
            Some(super::battle_catalog::UnityCareerMode::Challenge) => Self {
                next_level: if bee_side { profile.current_bee_challenge_level }
                    else { profile.current_human_challenge_level },
                balance: 0,
                score: i64::from(profile.challenge_score),
                bee_wins: u64::from(profile.bee_challenge_wins),
                human_wins: u64::from(profile.human_challenge_wins),
                resume_outcomes,
            },
            Some(super::battle_catalog::UnityCareerMode::Campaign) => {
                let next_level = if bee_side {
                    profile.current_bee_campaign_level.or(profile.current_level)
                } else {
                    profile.current_human_campaign_level.or(profile.current_level)
                }.unwrap_or(0);
                if !bee_side {
                    if let Some(outcomes) = &mut resume_outcomes {
                        use bees_host::presentation::NativeCampaignPreparation::{
                            TitaniaBeenoculars, TitaniaMinesweeper,
                        };
                        let recorded = [
                            (TitaniaMinesweeper, profile.titania_one_won),
                            (TitaniaBeenoculars, profile.titania_two_won),
                        ];
                        for (mission, won) in recorded {
                            let Some(won) = won else { continue; };
                            let level = catalog.battles.iter().position(|entry|
                                entry.mission.as_ref().is_some_and(|entry|
                                    entry.preparation == Some(mission)));
                            let Some(level) = level.filter(|&level| level < next_level)
                                else { continue; };
                            // Unity initializes the flags before the missions
                            // have taken place. Only read completed levels.
                            let recorded = if won { HistoricalOutcome::Victory }
                                else { HistoricalOutcome::Defeat };
                            if outcomes.insert(level, recorded)
                                .is_some_and(|value| value != recorded)
                            {
                                return Err(invalid(format!(
                                    "supplied outcome contradicts the Unity save for Titania level {level}",
                                )));
                            }
                        }
                    }
                }
                Self {
                    next_level,
                    balance: u64::from(profile.mined_tsv),
                    score: i64::from(profile.campaign_score),
                    bee_wins: u64::from(profile.bee_campaign_wins.or(profile.bee_wins).unwrap_or(0)),
                    human_wins: u64::from(profile.human_campaign_wins.or(profile.human_wins).unwrap_or(0)),
                    resume_outcomes,
                }
            },
            None => return Err(invalid("Unity career profile needs a supported original career catalog")),
        };
        if value.next_level > catalog.battles.len() {
            return Err(invalid("Unity career level exceeds the authored catalog length"));
        }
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
    moving_from_squad: Option<i64>,
    authored_at_destination: bool,
    movable: bool,
    saved_slot_differs: bool,
}

struct SquadProof {
    sightings: usize,
    common_offsets: HashMap<i64, [f32; 2]>,
}

fn saved_name(name: &str) -> bool {
    name.len() <= 256 && name.chars().all(|character| !character.is_control())
}

fn source_saved_squad_id_offset(
    catalog: &BattleCatalog, root: &Path,
) -> io::Result<i64> {
    let mut offset = None;
    for run in catalog.battles.iter().filter(|battle| battle.mission.is_some())
        .flat_map(|battle| battle.configurations())
    {
        let run_path = resolve(root, run);
        let receipt_path = run_path.parent().ok_or_else(||
            invalid("campaign run has no directory"))?.join("original-source-receipt.json");
        let receipt: serde_json::Value = match read_json(&receipt_path, 8192) {
            Ok(receipt) => receipt,
            // Native-authored catalogs have no Unity source receipt and already
            // use native SavedSquad IDs.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let schema = receipt["unity_physical_schema_version"].as_u64().unwrap_or(0);
        let current_offset = i64::from(
            receipt["source_scene_kind"].as_str() == Some("native_game_scene") ||
                schema >= 73,
        );
        if offset.is_some_and(|expected| expected != current_offset) {
            return Err(invalid("campaign source scenes use different SavedSquad ID encodings"));
        }
        offset = Some(current_offset);
    }
    Ok(offset.unwrap_or(0))
}

// Unity Utilities.ConvertShipTypeToSide assigns a faction to FleetShip
// after reading the legacy file, which stores class but has no side field.
pub(super) fn unity_faction(kind: u8) -> i32 {
    if matches!(kind, 2 | 3 | 4 | 14 | 15 | 16 | 17 | 21 | 22) { 1 } else { 2 }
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
        let mut owned = HashSet::new();
        let mut created = HashSet::new();
        let saved_classes = self.fleet.iter().map(|ship| (ship.id, ship.ship_type))
            .collect::<HashMap<_, _>>();
        let live_ships = self.fleet.iter().filter(|ship| ship.dead == 0)
            .map(|ship| ship.id).collect::<HashSet<_>>();
        let editable_squads = self.squads.iter().filter(|squad| squad.tactics.is_some())
            .map(|squad| squad.id).collect::<HashSet<_>>();
        if self.campaign_id != campaign || !matches!(self.side, 1 | 2) ||
            self.fleet.len() > MAX_RECORDS || self.squads.len() > MAX_RECORDS ||
            self.assignments.len() > self.fleet.len() || self.owned_hulls.len() > self.fleet.len() ||
            (self.fleet.is_empty() && self.squads.is_empty()) ||
            self.fleet.iter().any(|ship| ship.id <= 0 || ship.id == i64::MAX || !ships.insert(ship.id) ||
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
                plan.source_squad <= 0 || plan.target_squad < 0 ||
                (plan.target_squad != 0 && !squads.contains(&plan.target_squad))) ||
            self.created_squad_ids.iter().any(|id| !created.insert(*id) || !squads.contains(id)) ||
            self.casualty_slots.iter().any(|(id, slot)|
                !ships.contains(id) || live_ships.contains(id) ||
                !editable_squads.contains(&slot.saved_squad_id) ||
                !slot.offset.iter().all(|coord| (-4096.0..=4096.0).contains(coord))) ||
            self.owned_hulls.iter().any(|hull|
                assigned.contains(&hull.fleet_id) || !owned.insert(hull.fleet_id) ||
                saved_classes.get(&hull.fleet_id) != Some(&hull.ship_type) ||
                unity_faction(hull.ship_type) != self.side || hull.price_tsv == 0 ||
                hull.saved_squad_id < 0 ||
                (hull.saved_squad_id != 0 &&
                    (!squads.contains(&hull.saved_squad_id) || !live_ships.contains(&hull.fleet_id))))
        {
            return Err(invalid("invalid or conflicting Unity fleet history"));
        }
        Ok(())
    }

    pub fn from_unity(
        catalog: &BattleCatalog, root: &Path, source: FleetImportSource, side: i32,
        claimed_squads: &HashSet<i64>,
    ) -> Result<Self, Box<dyn Error>> {
        let campaign = catalog.campaign_id.as_ref()
            .ok_or_else(|| invalid("Unity fleet history requires a campaign catalog"))?;
        if !matches!(side, 1 | 2) ||
            !catalog.battles.iter().filter_map(|battle| battle.mission.as_ref())
                .all(|mission| mission.player_side == side)
        {
            return Err(invalid("Unity fleet history must match the catalog's player faction").into());
        }
        let variant_paths = catalog.battles.iter()
            .filter(|battle| battle.mission.is_some()).flat_map(|battle| battle.configurations())
            .map(|config| resolve(root, config)).collect::<HashSet<_>>();
        let saved_squad_id_offset = source_saved_squad_id_offset(catalog, root)?;
        let FleetImportSource { fleet: fleet_bytes, squads: squad_bytes, identity } = source;
        let mut fleet = decode_json::<Vec<FleetShip>>(&fleet_bytes)?;
        let mut squads = decode_json::<Vec<SavedSquad>>(&squad_bytes)?;
        drop((fleet_bytes, squad_bytes));
        let restore_owned = identity.restore_owned;
        if fleet.len() > MAX_RECORDS || squads.len() > MAX_RECORDS {
            return Err(invalid("Unity fleet history exceeds the supported roster size").into());
        }
        // Schema 73 exports shift Unity SavedSquad IDs by one because native
        // reserves zero to mean unassigned. Older captures keep their
        // original positive identity encoding.
        for squad in &mut squads {
            if squad.id < 0 || squad.id > i64::MAX - saved_squad_id_offset {
                return Err(invalid("Unity SavedSquad ID is outside the persistent range").into());
            }
            squad.id += saved_squad_id_offset;
        }
        // None in an occupied entry marks a conflicting source membership.
        let mut memberships = HashMap::<i64, Option<(i64, [f32; 2])>>::new();
        for squad in &squads {
            for ship in &squad.ships {
                let owner = (squad.side == side && squad.id > 0)
                    .then_some((squad.id, [ship.offset.x, ship.offset.y]));
                memberships.entry(ship.fleet_id)
                    .and_modify(|target| *target = None).or_insert(owner);
            }
        }
        squads.retain(|squad| squad.side == side);
        let initial_squads = squads.len();
        let mut reserved_fleet_ids = HashSet::new();
        let mut conflicting_squad_ids = HashSet::new();
        let mut squads_on_routes_without_templates: Option<HashSet<i64>> = None;
        let mut prices = fleet.iter().map(|ship| ship.ship_type).filter(|&kind|
            restore_owned && usize::from(kind) < bees_sim::ship_assets::SHIP_TYPE_COUNT &&
            unity_faction(kind) == side)
            .map(|kind| (kind, None)).collect::<HashMap<u8, Option<u64>>>();
        let mut source_fleet = HashMap::<i64, ShipProof>::new();
        let mut source_squads = BTreeMap::<i64, SquadProof>::new();
        for (index, path) in variant_paths.iter().enumerate() {
            let scene = load_native_fleet_edit_scene(path)?;
            if restore_owned && scene.gameplay_sides() != [1, 2] {
                return Err(invalid("restoring owned Unity hulls requires the original faction IDs").into());
            }
            let editable = |squad: &bees_host::unity_scene_snapshot::NativeSourceSquad| {
                squad.side == side && squad.player_permissions.user_controlled &&
                    !squad.hivemind.as_ref().is_some_and(|authority| authority.hivemind_controlled)
            };
            if restore_owned {
                reserved_fleet_ids.extend(scene.entities.iter().filter_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) => ship.fleet_ship_id,
                    _ => None,
                }));
                let mut seen_ids = HashSet::new();
                let mut editable_ids = HashSet::new();
                let mut has_template = false;
                for squad in &scene.source_squads {
                    let Some(id) = squad.saved_squad_id.filter(|id| *id > 0) else { continue };
                    if !seen_ids.insert(id) || !editable(squad) {
                        conflicting_squad_ids.insert(id);
                    }
                    if editable(squad) {
                        editable_ids.insert(id);
                        has_template |= squad.is_carrier_squad != Some(true);
                    }
                }
                if !has_template {
                    if let Some(common) = &mut squads_on_routes_without_templates {
                        common.retain(|id| editable_ids.contains(id));
                    } else {
                        squads_on_routes_without_templates = Some(editable_ids);
                    }
                }
            }
            prices.retain(|&kind, known| {
                let price = scene.campaign_reserve_class_tsv(side, kind);
                if index == 0 { *known = price; }
                price.is_some() && *known == price
            });
            let ships = scene.entities.iter().filter_map(|entity| match entity {
                NativeAuthoredEntity::Ship(ship) if ship.side == side &&
                    scene.fleet.get(ship.entity_id).is_some_and(|item| item.has_persistent_fleet_value) =>
                    ship.fleet_ship_id.map(|id| (ship.entity_id, (id, ship.ship_type))),
                _ => None,
            }).collect::<HashMap<_, _>>();
            for squad in scene.source_squads.iter().filter(|squad| editable(squad)) {
                let Some(id) = squad.saved_squad_id else { continue };
                let mut offsets = HashMap::new();
                for entity_id in &squad.members {
                    let Some(&(fleet_id, kind)) = ships.get(entity_id) else { continue; };
                    let membership = memberships.get(&fleet_id);
                    let saved_slot = membership.copied().flatten();
                    let destination = match membership {
                        Some(_) => saved_slot.map(|(target, _)| target),
                        None => restore_owned.then_some(0),
                    };
                    let offset = scene.authored_formation_offset(*entity_id);
                    let saved_slot_differs = restore_owned && saved_slot.is_some_and(|(target, slot)|
                        target == id && offset.is_some_and(|offset|
                            (slot[0] - offset.x).abs() > 0.0001 ||
                            (slot[1] - offset.y).abs() > 0.0001));
                    let needs_move = destination.is_some_and(|target| target != id);
                    let movable = (!needs_move && !saved_slot_differs) ||
                        scene.can_reassign_authored_ship(side, *entity_id);
                    let proof = source_fleet.entry(fleet_id).or_insert(ShipProof {
                        ship_type: kind, moving_from_squad: None, authored_at_destination: false,
                        movable: true, saved_slot_differs: false,
                    });
                    if proof.ship_type != kind {
                        return Err(invalid("authored campaign FleetShip changes class between levels").into());
                    }
                    // The live roster resolves the owner from each route.
                    // Keep a deterministic observed source for the receipt.
                    if needs_move && id > 0 {
                        proof.moving_from_squad = Some(proof.moving_from_squad.map_or(id, |old| old.min(id)));
                    }
                    proof.authored_at_destination |= destination == Some(id) && id > 0;
                    proof.movable &= movable && (!needs_move || id > 0);
                    proof.saved_slot_differs |= saved_slot_differs;
                    if let Some(offset) = offset {
                        offsets.insert(fleet_id, [offset.x, offset.y]);
                    }
                }
                let proof = source_squads.entry(id).or_insert_with(|| SquadProof {
                    sightings: 0,
                    common_offsets: offsets.clone(),
                });
                proof.sightings += 1;
                proof.common_offsets.retain(|id, offset| offsets.get(id) == Some(&*offset));
            }
        }
        let initial_ships = fleet.len();
        let mut owned_hulls = BTreeMap::new();
        fleet.retain(|ship| {
            if let Some(proof) = source_fleet.get(&ship.id) {
                return proof.ship_type == ship.ship_type;
            }
            if ship.id <= 0 || reserved_fleet_ids.contains(&ship.id) {
                return false;
            }
            let Some(price_tsv) = prices.get(&ship.ship_type).copied().flatten() else { return false; };
            owned_hulls.insert(ship.id, ImportedHull {
                fleet_id: ship.id, ship_type: ship.ship_type, saved_squad_id: 0, price_tsv,
            });
            true
        });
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
        let mut restored_slots = 0;
        let mut casualty_slots = BTreeMap::new();
        // Unity derives reserve ownership from absence in every SavedSquad.
        // A dead hull or an ambiguous membership never implies free reserve.
        let mut assignments = if restore_owned {
            fleet.iter().filter(|ship| ship.dead == 0 && !memberships.contains_key(&ship.id))
                .filter_map(|ship| {
                    let source = source_fleet.get(&ship.id).filter(|proof| proof.movable)?;
                    Some(ImportedAssignment {
                        fleet_id: ship.id, source_squad: source.moving_from_squad?, target_squad: 0,
                    })
                }).collect::<Vec<_>>()
        } else { Vec::new() };
        let mut created_squad_ids = Vec::new();
        for squad in squads {
            if reserved_squads.contains(&squad.id) && !claimed_squads.contains(&squad.id) {
                continue;
            }
            let proof = source_squads.get(&squad.id);
            let authored_everywhere = proof.is_some_and(|proof| proof.sightings == variant_paths.len());
            let insert_on_missing_routes = restore_owned && squad.id > 0 && squad.id != i64::MAX &&
                !authored_everywhere && !conflicting_squad_ids.contains(&squad.id) &&
                squads_on_routes_without_templates.as_ref().is_none_or(|ids| ids.contains(&squad.id));
            if proof.is_none() && !insert_on_missing_routes { continue; }
            if insert_on_missing_routes { created_squad_ids.push(squad.id); }
            let deployable = (authored_everywhere || insert_on_missing_routes) &&
                !conflicting_squad_ids.contains(&squad.id);
            let mut placements = Vec::new();
            for ship in squad.ships {
                let verified = verified_ships.get(&ship.fleet_id)
                    .filter(|owned| assets.by_type(owned.ship_type)
                        .is_some_and(|kind| kind.name == ship.ship_type));
                if let Some(owned) = verified {
                    let owns_saved_slot = deployable &&
                        memberships.get(&ship.fleet_id).copied().flatten()
                            .is_some_and(|(owner, _)| owner == squad.id);
                    let offset = [ship.offset.x, ship.offset.y];
                    if owned.dead == 1 && owns_saved_slot &&
                        offset.iter().all(|coord| (-4096.0..=4096.0).contains(coord))
                    {
                        casualty_slots.insert(ship.fleet_id, CampaignCasualtySlot {
                            saved_squad_id: squad.id, offset,
                        });
                    }
                    let owns_saved_slot = owns_saved_slot && owned.dead == 0;
                    let source = source_fleet.get(&ship.fleet_id);
                    let mut placed_through_ownership = false;
                    if owns_saved_slot {
                        if let Some(hull) = owned_hulls.get_mut(&ship.fleet_id) {
                            hull.saved_squad_id = squad.id;
                            placed_through_ownership = true;
                        } else if let Some(source_squad) = source.filter(|source| source.movable)
                            .and_then(|source| source.moving_from_squad.or_else(||
                                (insert_on_missing_routes && source.authored_at_destination).then_some(squad.id)))
                        {
                            assignments.push(ImportedAssignment {
                                fleet_id: ship.fleet_id, source_squad, target_squad: squad.id,
                            });
                            placed_through_ownership = source_squad != squad.id;
                        }
                    }
                    let stays_in_squad = owns_saved_slot && source.is_some_and(|source|
                        source.authored_at_destination && source.moving_from_squad.is_none() &&
                            source.movable && source.saved_slot_differs);
                    if restore_owned && (placed_through_ownership || stays_in_squad) {
                        placements.push(NativeSavedShipPlacement {
                            fleet_ship_id: ship.fleet_id,
                            offset: [ship.offset.x, ship.offset.y],
                            absolute_slot: true,
                        });
                        restored_slots += 1;
                        continue;
                    }
                    if let Some([x, y]) = proof.and_then(|proof|
                        proof.common_offsets.get(&ship.fleet_id).copied())
                    {
                        // SavedSquad stores the absolute slot offset. The
                        // native edit format stores a nudge from that slot.
                        let delta = [ship.offset.x - x, ship.offset.y - y];
                        if delta.iter().any(|value| value.abs() > 0.0001) {
                            placements.push(NativeSavedShipPlacement {
                                fleet_ship_id: ship.fleet_id, offset: delta, absolute_slot: false,
                            });
                        }
                        continue;
                    }
                }
                unmatched_placements += 1;
            }
            let tactics = if deployable {
                let registry = &bees_hivemind::protocol::SHOOTING_STRATEGIES;
                let shooting_strategy_id = registry.iter().position(|name|
                    *name == squad.chosen_shooting_strategy.as_str())
                    .ok_or_else(|| invalid("unrecognized Unity saved shooting strategy"))? as u8 + 1;
                Some(NativeSavedSquadTactics {
                    side, saved_squad_id: squad.id, shooting_strategy_id,
                    should_chase: None,
                    cease_fire: squad.cease_fire,
                    match_speed: Some(squad.is_matching_speed), color_setting: Some(squad.color.setting()?),
                    formation: None, placements: (!placements.is_empty()).then_some(placements),
                })
            } else { None };
            saved.push(SquadBaseline { id: squad.id, name: squad.name, stats: squad.stats, tactics });
        }
        saved.sort_unstable_by_key(|squad| squad.id);
        assignments.sort_unstable_by_key(|plan| plan.fleet_id);
        created_squad_ids.sort_unstable();
        let baseline = Self {
            campaign_id: campaign.clone(), side, source: Some(identity),
            fleet, squads: saved, assignments, opening: None,
            owned_hulls: owned_hulls.into_values().collect(), created_squad_ids, casualty_slots,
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
            "restored_absolute_slots": restored_slots,
            "restored_casualty_slots": baseline.casualty_slots.len(),
            "matched_reassignments": baseline.assignments.iter()
                .filter(|plan| plan.source_squad != plan.target_squad).count(),
            "restored_authored_hulls_in_reserve": baseline.assignments.iter()
                .filter(|plan| plan.target_squad == 0).count(),
            "restored_owned_hulls": baseline.owned_hulls.len(),
            "restored_custom_squads": baseline.created_squad_ids.len(),
            "restored_owned_hulls_in_reserve": baseline.owned_hulls.iter()
                .filter(|hull| hull.saved_squad_id == 0).count(),
            "validated_stage_variants": variant_paths.len(),
        }));
        Ok(baseline)
    }
}
