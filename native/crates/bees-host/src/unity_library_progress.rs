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

#[derive(Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct UnityLibraryProgress {
    schema_version: u8,
    pub freeplay_bee_wins: u32,
    pub freeplay_human_wins: u32,
    pub fish_tank_bee_wins: u32,
    pub fish_tank_human_wins: u32,
    pub bee_freeplay_unlocked: bool,
    pub fish_tank_unlocked: bool,
    pub human_challenge_unlocked: bool,
    pub queen_unlocked: bool,
    #[serde(default)]
    pub human_freeplay_unlocked: bool,
    #[serde(default)]
    pub codex_known: Vec<u8>,
    #[serde(default)]
    pub freeplay_visible_ships: [Option<Vec<u8>>; 2],
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SourceProfile {
    // Present in every original profile. Requiring this field also keeps
    // arbitrary JSON and unrelated Bees data files out of the importer.
    #[serde(rename = "CurrentHumanCampaignLevel")]
    _human_campaign_level: u32,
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
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path, limit: u64) -> io::Result<T> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Err(super::invalid("Unity progress input must be a bounded regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(super::invalid("Unity progress file exceeded its size limit"));
    }
    let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    serde_json::from_slice(json).map_err(io::Error::other)
}

impl UnityLibraryProgress {
    fn read(save_root: &Path) -> io::Result<Self> {
        let profile: Self = read_json(&save_root.join(FILENAME), MAX_BASELINE_BYTES)?;
        if profile.schema_version != 1 ||
            profile.codex_known.iter().any(|&kind|
                usize::from(kind) >= bees_sim::ship_assets::SHIP_TYPE_COUNT) ||
            profile.codex_known.windows(2).any(|types| types[0] >= types[1]) ||
            profile.freeplay_visible_ships.iter().flatten().any(|types|
                types.iter().any(|&kind| usize::from(kind) >= bees_sim::ship_assets::SHIP_TYPE_COUNT) ||
                types.windows(2).any(|kinds| kinds[0] >= kinds[1]))
        {
            return Err(super::invalid("unsupported imported Unity progress version"));
        }
        Ok(profile)
    }

    pub fn load(save_root: &Path) -> Self {
        match Self::read(save_root) {
            Ok(profile) => profile,
            Err(error) if error.kind() == ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("Could not read imported Unity library progress: {error}");
                Self::default()
            }
        }
    }

    fn codex_types<'a>(names: impl Iterator<Item = &'a String>) -> io::Result<Vec<u8>> {
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| super::contextual("original ship catalog", error))?;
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
        Ok(known)
    }

    fn visible_freeplay_types(names: Option<&[String]>) -> io::Result<Option<Vec<u8>>> {
        let Some(names) = names else { return Ok(None); };
        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .map_err(|error| super::contextual("original ship catalog", error))?;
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

    pub fn for_career(output: &Path, identity: &str) -> Self {
        let output = super::career_saves::base_for_output(output);
        let Some(group) = output.parent().filter(|_|
            output.file_name().is_some_and(|name| name == identity))
        else { return Self::default() };
        if group.file_name().is_none_or(|name| name != "campaigns" && name != "challenges") {
            return Self::default();
        }
        group.parent().map(Self::load).unwrap_or_default()
    }

    pub fn import(source: &Path, save_root: &Path) -> io::Result<()> {
        let input: SourceProfile = read_json(source, MAX_SOURCE_BYTES)?;
        let codex_known = Self::codex_types(input.visible_codex_bee_ship_types.iter()
            .chain(&input.visible_codex_human_ship_types))?;
        let freeplay_visible_ships = [
            Self::visible_freeplay_types(input.visible_bee_ship_types.as_deref())?,
            Self::visible_freeplay_types(input.visible_human_ship_types.as_deref())?,
        ];
        let profile = Self {
            schema_version: 1,
            freeplay_bee_wins: input.bee_free_play_wins,
            freeplay_human_wins: input.human_free_play_wins,
            fish_tank_bee_wins: input.bee_fish_tank_wins,
            fish_tank_human_wins: input.human_fish_tank_wins,
            bee_freeplay_unlocked: input.is_bee_free_play_unlocked,
            human_freeplay_unlocked: input.is_human_free_play_unlocked,
            codex_known,
            freeplay_visible_ships,
            fish_tank_unlocked: input.is_fish_tank_unlocked,
            human_challenge_unlocked: input.is_human_challenge_unlocked,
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
                let previous = existing.freeplay_visible_ships.clone();
                for (old, supplied) in existing.freeplay_visible_ships.iter_mut()
                    .zip(&profile.freeplay_visible_ships)
                {
                    if old.is_none() { old.clone_from(supplied); }
                }
                if existing != profile {
                    return Err(io::Error::new(ErrorKind::AlreadyExists,
                        "this native library already has a different Unity progress baseline"));
                }
                if previous != profile.freeplay_visible_ships {
                    persist_atomic_json(&path, &profile)
                        .map_err(|error| super::contextual("Unity FreePlay progress upgrade", error))?;
                }
            }
            Err(error) => return Err(super::contextual("imported Unity progress", error)),
        }
        println!("{}", serde_json::json!({
            "kind": "native_unity_library_progress_imported",
            "file": path,
            "progress": profile,
        }));
        Ok(())
    }
}
