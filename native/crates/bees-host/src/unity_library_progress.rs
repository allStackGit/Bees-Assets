//! The original profile's aggregate history is a baseline for the native
//! library. Native battles still own their individual results and payouts.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::Path;

use bees_host::checkpoint_file::{CheckpointFileError, persist_atomic_json, persist_new_json};
use serde::{Deserialize, Serialize};

const FILENAME: &str = "unity-library-progress.json";
const MAX_SOURCE_BYTES: u64 = 128 * 1024;
const MAX_BASELINE_BYTES: u64 = 4 * 1024;
#[cfg(feature = "client")]
const COMMANDER_NAME_FILE: &str = "commander-name.json";

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct UnityLibraryProgress {
    schema_version: u8,
    #[serde(default)]
    pub bee_campaign_level: u32,
    #[serde(default)]
    pub bee_challenge_level: u32,
    #[serde(default)]
    pub bee_campaign_wins: u32,
    #[serde(default)]
    pub bee_challenge_wins: u32,
    /// Preserve the legacy Unity profile field even though current Unity
    /// gameplay no longer reads it. A native migration must not discard
    /// persisted profile data merely because the source stopped consuming it.
    #[serde(default)]
    pub hivemind_mined_tsv: u32,
    pub freeplay_bee_wins: u32,
    pub freeplay_human_wins: u32,
    pub fish_tank_bee_wins: u32,
    pub fish_tank_human_wins: u32,
    pub bee_freeplay_unlocked: bool,
    #[serde(default)]
    pub bee_campaign_unlocked: bool,
    #[serde(default)]
    pub bee_challenge_unlocked: bool,
    pub fish_tank_unlocked: bool,
    pub human_challenge_unlocked: bool,
    pub queen_unlocked: bool,
    #[serde(default)]
    pub human_freeplay_unlocked: bool,
    #[serde(default)]
    pub codex_known: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_unlocked_ships: Option<Vec<u8>>,
    #[serde(default)]
    pub freeplay_visible_ships: [Option<Vec<u8>>; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commander_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_tooltips: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mouse_edge_scrolling: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_met_scientists: Option<bool>,
    #[serde(default)]
    pub has_seen_carrier_intro: bool,
    #[serde(default)]
    pub has_seen_build_interface: bool,
    #[serde(default)]
    pub has_played_before: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_started_human_campaign: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceProfile {
    // Keep a stable identity field required so an empty or unrelated JSON
    // object cannot be accepted as a save. Older profiles still contain it.
    #[serde(rename = "SavedSquadId")]
    _saved_squad_id: i32,
    // Older local saves contain only a shared CurrentLevel field. Unity's
    // current per-mode fields read as zero when absent.
    #[serde(default, rename = "CurrentHumanCampaignLevel")]
    _human_campaign_level: u32,
    #[serde(default, rename = "CurrentHumanChallengeLevel")]
    _human_challenge_level: u32,
    #[serde(default, rename = "CurrentBeeCampaignLevel")]
    bee_campaign_level: u32,
    #[serde(default, rename = "CurrentBeeChallengeLevel")]
    bee_challenge_level: u32,
    #[serde(default)]
    bee_campaign_wins: u32,
    #[serde(default)]
    bee_challenge_wins: u32,
    #[serde(default, rename = "HivemindMinedTSV")]
    hivemind_mined_tsv: u32,
    #[serde(default)]
    bee_free_play_wins: u32,
    #[serde(default)]
    human_free_play_wins: u32,
    #[serde(default)]
    bee_fish_tank_wins: u32,
    #[serde(default)]
    human_fish_tank_wins: u32,
    #[serde(default)]
    is_bee_free_play_unlocked: bool,
    #[serde(default)]
    is_bee_campaign_unlocked: bool,
    #[serde(default)]
    is_bee_challenge_unlocked: bool,
    #[serde(default)]
    is_human_free_play_unlocked: bool,
    #[serde(default)]
    is_fish_tank_unlocked: bool,
    #[serde(default)]
    is_human_challenge_unlocked: bool,
    #[serde(default)]
    visible_bee_ship_types: Option<Vec<String>>,
    #[serde(default)]
    visible_human_ship_types: Option<Vec<String>>,
    #[serde(default)]
    visible_codex_bee_ship_types: Vec<String>,
    #[serde(default)]
    visible_codex_human_ship_types: Vec<String>,
    #[serde(default, rename = "UnlockedCampaignShips")]
    unlocked_campaign_ships: Vec<String>,
    #[serde(default)]
    player_name: Option<String>,
    #[serde(default, rename = "ShowToolTips")]
    show_tooltips: Option<bool>,
    #[serde(default)]
    use_mouse_scrolling: Option<bool>,
    #[serde(default)]
    has_seen_carrier_intro: bool,
    #[serde(default)]
    has_seen_build_interface: bool,
    #[serde(default)]
    has_played_before: bool,
    #[serde(default, rename = "HasStartedHumanCampaign")]
    has_started_human_campaign: bool,
    #[serde(default)]
    has_met_alejandra_and_emilia: Option<bool>,
}

pub(super) fn valid_commander_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count()) && name.trim() == name &&
        name.chars().all(|character| !character.is_control() && character != '\u{2028}' &&
            character != '\u{2029}')
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> io::Result<T> {
    decode_json(&read_json_bytes(path, limit)?)
}

pub(super) fn read_json_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Err(super::invalid("Unity progress input must be a bounded regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(super::invalid("Unity progress file exceeded its size limit"));
    }
    Ok(bytes)
}

pub(super) fn decode_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    serde_json::from_slice(json).map_err(io::Error::other)
}

impl UnityLibraryProgress {
    fn merge_types(existing: &mut Vec<u8>, imported: &[u8]) {
        existing.extend_from_slice(imported);
        existing.sort_unstable();
        existing.dedup();
    }

    fn merge_optional_types(existing: &mut Option<Vec<u8>>, imported: &Option<Vec<u8>>) {
        if let Some(imported) = imported {
            if let Some(existing) = existing {
                Self::merge_types(existing, imported);
            } else {
                *existing = Some(imported.clone());
            }
        }
    }

    /// A missing progress record is the native equivalent of Unity creating
    /// its first UserProgressData file. Use it to show the source first-run
    /// commander-name prompt before any campaign dialogue is authored.
    pub fn is_new_profile(&self) -> bool {
        self.schema_version == 0
    }

    fn read(save_root: &Path) -> io::Result<Self> {
        let profile: Self = read_json(&save_root.join(FILENAME), MAX_BASELINE_BYTES)?;
        if profile.schema_version != 1 ||
            profile.commander_name.as_deref().is_some_and(|name| !valid_commander_name(name)) ||
            profile.codex_known.iter().any(|&kind|
                usize::from(kind) >= bees_sim::ship_assets::SHIP_TYPE_COUNT) ||
            profile.codex_known.windows(2).any(|types| types[0] >= types[1]) ||
            profile.campaign_unlocked_ships.as_ref().is_some_and(|types|
                types.iter().any(|&kind|
                usize::from(kind) >= bees_sim::ship_assets::SHIP_TYPE_COUNT) ||
                types.windows(2).any(|types| types[0] >= types[1])) ||
            profile.freeplay_visible_ships.iter().flatten().any(|types|
                types.iter().any(|&kind| usize::from(kind) >= bees_sim::ship_assets::SHIP_TYPE_COUNT) ||
                types.windows(2).any(|kinds| kinds[0] >= kinds[1]))
        {
            return Err(super::invalid("unsupported imported Unity progress version"));
        }
        Ok(profile)
    }

    pub fn load(save_root: &Path) -> io::Result<Self> {
        match Self::read(save_root) {
            Ok(profile) => Ok(profile),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(super::contextual("read native library progress", error)),
        }
    }

    #[cfg(feature = "client")]
    pub(super) fn commander_display_name(&self, save_root: &Path) -> Option<String> {
        match read_json::<String>(&save_root.join(COMMANDER_NAME_FILE), 1024) {
            Ok(name) if valid_commander_name(&name) => return Some(name),
            Ok(_) => eprintln!("Could not read the native commander name"),
            Err(error) if error.kind() == ErrorKind::NotFound => {},
            Err(error) => eprintln!("Could not read the native commander name: {error}"),
        }
        self.commander_name.clone()
    }

    #[cfg(feature = "client")]
    pub(super) fn save_commander_name(save_root: &Path, name: &str) -> io::Result<()> {
        if !valid_commander_name(name) {
            return Err(super::invalid("commander name must contain 1–64 supported characters"));
        }
        let path = save_root.join(COMMANDER_NAME_FILE);
        let _writer = super::battle_catalog::CampaignWriterLease::acquire(save_root)?;
        persist_atomic_json(&path, &name).map_err(|error| super::contextual("save native commander name", error))
    }

    fn codex_types<'a>(
        names: impl Iterator<Item = &'a String>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> Vec<u8> {
        let mut known = Vec::new();
        for name in names {
            if let Some(ship) = catalog.ships().iter().find(|ship| ship.name == *name) {
                known.push(ship.ship_type);
            } else {
                eprintln!("Unknown Unity Codex ship class: {name:?}");
            }
        }
        known.sort_unstable();
        known.dedup();
        known
    }

    fn visible_freeplay_types(
        names: Option<&[String]>,
        catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(names) = names else { return Ok(None); };
        let mut kinds = names.iter().map(|name| {
            catalog.ships().iter().find(|ship| ship.name == *name ||
                ship.name.chars().filter(|ch| !ch.is_ascii_whitespace()).eq(name.chars()))
                .map(|ship| ship.ship_type)
                .ok_or_else(|| super::invalid(format!("unknown Unity FreePlay ship class {name:?}")))
        }).collect::<io::Result<Vec<_>>>()?;
        kinds.sort_unstable();
        kinds.dedup();
        Ok(Some(kinds))
    }

    fn campaign_unlocked_types(
        names: &[String], catalog: &bees_sim::ship_assets::ShipAssetCatalog,
    ) -> io::Result<Vec<u8>> {
        let mut kinds = names.iter().map(|name| {
            catalog.ships().iter().find(|ship| ship.name == *name ||
                ship.name.chars().filter(|ch| !ch.is_ascii_whitespace()).eq(name.chars()))
                .map(|ship| ship.ship_type)
                .ok_or_else(|| super::invalid(format!(
                    "unknown Unity campaign ship unlock {name:?}")))
        }).collect::<io::Result<Vec<_>>>()?;
        kinds.sort_unstable();
        kinds.dedup();
        Ok(kinds)
    }

    pub fn for_career(output: &Path, identity: &str) -> io::Result<Self> {
        let generation = super::career_saves::generation_for_output(output);
        let output = super::career_saves::base_for_output(output);
        let Some(group) = output.parent().filter(|_|
            output.file_name().is_some_and(|name| name == identity))
        else { return Ok(Self::default()) };
        if group.file_name().is_none_or(|name| name != "campaigns" && name != "challenges") {
            return Ok(Self::default());
        }
        let mut profile = match group.parent() {
            Some(root) => Self::load(root)?,
            None => Self::default(),
        };
        if group.file_name().is_some_and(|name| name == "campaigns") &&
            generation.is_some_and(|generation| generation > 0)
        {
            // Unity ResetCampaign restores Scout/Gunship access and clears
            // the campaign contact flag. Shared Codex/FreePlay unlocks stay
            // global, while each restarted native career begins anew.
            let mut starting_ships = vec![bees_sim::combat_world::SCOUT_TYPE,
                bees_sim::ship_assets::GUNSHIP_TYPE];
            starting_ships.sort_unstable();
            profile.campaign_unlocked_ships = Some(starting_ships);
            profile.has_met_scientists = Some(false);
        }
        Ok(profile)
    }

    pub fn import(source: &Path, save_root: &Path) -> io::Result<()> {
        let input: SourceProfile = read_json(source, MAX_SOURCE_BYTES)?;
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| super::contextual("original ship catalog", error))?;
        let codex_known = Self::codex_types(input.visible_codex_bee_ship_types.iter()
            .chain(&input.visible_codex_human_ship_types), &catalog);
        let campaign_unlocked_ships = Self::campaign_unlocked_types(
            &input.unlocked_campaign_ships, &catalog)?;
        let freeplay_visible_ships = [
            Self::visible_freeplay_types(input.visible_bee_ship_types.as_deref(), &catalog)?,
            Self::visible_freeplay_types(input.visible_human_ship_types.as_deref(), &catalog)?,
        ];
        let profile = Self {
            schema_version: 1,
            bee_campaign_level: input.bee_campaign_level,
            bee_challenge_level: input.bee_challenge_level,
            bee_campaign_wins: input.bee_campaign_wins,
            bee_challenge_wins: input.bee_challenge_wins,
            hivemind_mined_tsv: input.hivemind_mined_tsv,
            freeplay_bee_wins: input.bee_free_play_wins,
            freeplay_human_wins: input.human_free_play_wins,
            fish_tank_bee_wins: input.bee_fish_tank_wins,
            fish_tank_human_wins: input.human_fish_tank_wins,
            bee_freeplay_unlocked: input.is_bee_free_play_unlocked,
            bee_campaign_unlocked: input.is_bee_campaign_unlocked,
            bee_challenge_unlocked: input.is_bee_challenge_unlocked,
            human_freeplay_unlocked: input.is_human_free_play_unlocked,
            codex_known,
            campaign_unlocked_ships: Some(campaign_unlocked_ships),
            freeplay_visible_ships,
            fish_tank_unlocked: input.is_fish_tank_unlocked,
            human_challenge_unlocked: input.is_human_challenge_unlocked,
            commander_name: input.player_name.as_deref().map(str::trim)
                .filter(|name| valid_commander_name(name)).map(str::to_owned),
            campaign_tooltips: input.show_tooltips,
            // Unity's UserProgressData loader defaults an absent
            // UseMouseScrolling field to true. Preserve that behavior for
            // older/sparse profiles instead of treating absence as Off.
            mouse_edge_scrolling: Some(input.use_mouse_scrolling.unwrap_or(true)),
            has_met_scientists: input.has_met_alejandra_and_emilia,
            has_seen_carrier_intro: input.has_seen_carrier_intro,
            has_seen_build_interface: input.has_seen_build_interface,
            has_played_before: input.has_played_before,
            has_started_human_campaign: Some(input.has_started_human_campaign),
            queen_unlocked: input.visible_bee_ship_types.as_ref()
                .is_some_and(|types| types.iter().any(|kind| kind == "Queen")) &&
                input.visible_codex_bee_ship_types.iter().any(|kind| kind == "Queen"),
        };
        let _writer = super::battle_catalog::CampaignWriterLease::acquire(save_root)?;
        let path = save_root.join(FILENAME);
        match persist_new_json(&path, &profile) {
            Ok(()) => {}
            Err(CheckpointFileError::Io(error)) if error.kind() == ErrorKind::AlreadyExists => {
                let mut existing = Self::read(save_root)?;
                let previous = existing.clone();
                for (old, supplied) in existing.freeplay_visible_ships.iter_mut()
                    .zip(&profile.freeplay_visible_ships)
                {
                    Self::merge_optional_types(old, supplied);
                }
                Self::merge_types(&mut existing.codex_known, &profile.codex_known);
                Self::merge_optional_types(
                    &mut existing.campaign_unlocked_ships,
                    &profile.campaign_unlocked_ships,
                );
                // Presentation preferences belong to the imported profile.
                // A reimport may refresh them without re-seeding the career.
                if let Some(name) = &profile.commander_name {
                    existing.commander_name = Some(name.clone());
                }
                existing.campaign_tooltips = profile.campaign_tooltips.or(existing.campaign_tooltips);
                existing.mouse_edge_scrolling = profile.mouse_edge_scrolling.or(existing.mouse_edge_scrolling);
                existing.has_met_scientists = match (
                    existing.has_met_scientists,
                    profile.has_met_scientists,
                ) {
                    (Some(existing), Some(imported)) => Some(existing || imported),
                    (existing, imported) => existing.or(imported),
                };
                existing.has_seen_carrier_intro |= profile.has_seen_carrier_intro;
                existing.has_seen_build_interface |= profile.has_seen_build_interface;
                existing.has_played_before |= profile.has_played_before;
                existing.has_started_human_campaign = match (
                    existing.has_started_human_campaign,
                    profile.has_started_human_campaign,
                ) {
                    (Some(existing), Some(imported)) => Some(existing || imported),
                    (existing, imported) => existing.or(imported),
                };
                existing.bee_campaign_level = existing.bee_campaign_level
                    .max(profile.bee_campaign_level);
                existing.bee_challenge_level = existing.bee_challenge_level
                    .max(profile.bee_challenge_level);
                existing.bee_campaign_wins = existing.bee_campaign_wins
                    .max(profile.bee_campaign_wins);
                existing.bee_challenge_wins = existing.bee_challenge_wins
                    .max(profile.bee_challenge_wins);
                existing.hivemind_mined_tsv = existing.hivemind_mined_tsv
                    .max(profile.hivemind_mined_tsv);
                existing.freeplay_bee_wins = existing.freeplay_bee_wins
                    .max(profile.freeplay_bee_wins);
                existing.freeplay_human_wins = existing.freeplay_human_wins
                    .max(profile.freeplay_human_wins);
                existing.fish_tank_bee_wins = existing.fish_tank_bee_wins
                    .max(profile.fish_tank_bee_wins);
                existing.fish_tank_human_wins = existing.fish_tank_human_wins
                    .max(profile.fish_tank_human_wins);
                existing.bee_campaign_unlocked |= profile.bee_campaign_unlocked;
                existing.bee_challenge_unlocked |= profile.bee_challenge_unlocked;
                existing.bee_freeplay_unlocked |= profile.bee_freeplay_unlocked;
                existing.human_challenge_unlocked |= profile.human_challenge_unlocked;
                existing.human_freeplay_unlocked |= profile.human_freeplay_unlocked;
                existing.fish_tank_unlocked |= profile.fish_tank_unlocked;
                existing.queen_unlocked |= profile.queen_unlocked;
                let mut expected = profile.clone();
                expected.commander_name.clone_from(&existing.commander_name);
                expected.campaign_tooltips = existing.campaign_tooltips;
                expected.mouse_edge_scrolling = existing.mouse_edge_scrolling;
                expected.codex_known.clone_from(&existing.codex_known);
                expected.campaign_unlocked_ships.clone_from(&existing.campaign_unlocked_ships);
                expected.freeplay_visible_ships.clone_from(&existing.freeplay_visible_ships);
                expected.has_met_scientists = existing.has_met_scientists;
                expected.has_seen_carrier_intro = existing.has_seen_carrier_intro;
                expected.has_seen_build_interface = existing.has_seen_build_interface;
                expected.has_played_before = existing.has_played_before;
                expected.bee_campaign_level = existing.bee_campaign_level;
                expected.bee_challenge_level = existing.bee_challenge_level;
                expected.bee_campaign_wins = existing.bee_campaign_wins;
                expected.bee_challenge_wins = existing.bee_challenge_wins;
                expected.hivemind_mined_tsv = existing.hivemind_mined_tsv;
                expected.freeplay_bee_wins = existing.freeplay_bee_wins;
                expected.freeplay_human_wins = existing.freeplay_human_wins;
                expected.fish_tank_bee_wins = existing.fish_tank_bee_wins;
                expected.fish_tank_human_wins = existing.fish_tank_human_wins;
                expected.bee_campaign_unlocked = existing.bee_campaign_unlocked;
                expected.bee_challenge_unlocked = existing.bee_challenge_unlocked;
                expected.bee_freeplay_unlocked = existing.bee_freeplay_unlocked;
                expected.human_challenge_unlocked = existing.human_challenge_unlocked;
                expected.human_freeplay_unlocked = existing.human_freeplay_unlocked;
                expected.fish_tank_unlocked = existing.fish_tank_unlocked;
                expected.queen_unlocked = existing.queen_unlocked;
                expected.has_started_human_campaign = existing.has_started_human_campaign;
                if existing != expected {
                    return Err(io::Error::new(ErrorKind::AlreadyExists,
                        "this native library already has a different Unity progress baseline"));
                }
                if previous != existing {
                    persist_atomic_json(&path, &existing)
                        .map_err(|error| super::contextual("Unity progress upgrade", error))?;
                }
            }
            Err(error) => return Err(super::contextual("imported Unity progress", error)),
        }
        let mut imported_progress = profile.clone();
        imported_progress.commander_name = None;
        println!("{}", serde_json::json!({
            "kind": "native_unity_library_progress_imported",
            "file": path,
            "progress": imported_progress,
            "commander_name_imported": profile.commander_name.is_some(),
            "view_preferences_imported": profile.campaign_tooltips.is_some() ||
                profile.mouse_edge_scrolling.is_some(),
        }));
        Ok(())
    }
}
