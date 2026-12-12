//! Imports Unity's existing local save files through the native library.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bees_host::presentation::{
    BattleMenuRow, choose_unity_save_folder, select_library_list, show_library_notice,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::battle_catalog::{BattleCatalog, CampaignProgress, MissingUnityOutcome, UnityCareerMode};
use super::unity_fleet_progress::{CareerOpening, HistoricalOutcome};
use super::{NativeLibraryGame, NativeLibraryStockFreeplay, UnityLibraryProgress, career_saves, unity_freeplay};
use unity_freeplay::{FleetFiles, OriginalSourceFiles, StockStartingSettings};

const EXPORT_MANIFEST: &str = "bees-unity-export.json";
const REQUIRED_EXPORT_FILES: [(&str, u64); 11] = [
    ("user_progress.json", 128 * 1024),
    ("user_settings_data.json", 64 * 1024),
    ("fleet_data.json", 16 * 1024 * 1024),
    ("saved_squads_data.json", 16 * 1024 * 1024),
    ("levels_data.json", 16 * 1024 * 1024),
    ("campaign_fleet_data.json", 16 * 1024 * 1024),
    ("campaign_saved_squads_data.json", 16 * 1024 * 1024),
    ("campaign_levels_data.json", 16 * 1024 * 1024),
    ("challenge_fleet_data.json", 16 * 1024 * 1024),
    ("challenge_saved_squads_data.json", 16 * 1024 * 1024),
    ("challenge_levels_data.json", 16 * 1024 * 1024),
];
const OPTIONAL_EXPORT_FILES: [(&str, u64); 3] = [
    ("configuration.json", 64 * 1024),
    ("ship-stats.json", 256 * 1024),
    ("starting-settings.json", 64 * 1024),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnitySaveManifest {
    schema_version: u8,
    kind: String,
    files_sha256: BTreeMap<String, String>,
}

impl UnitySaveManifest {
    fn read(folder: &Path) -> io::Result<Option<Self>> {
        if folder.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".pending-"))
        {
            return Err(super::invalid("Unity is still exporting this save folder"));
        }
        let manifest: Self = match super::unity_library_progress::read_json(
            &folder.join(EXPORT_MANIFEST), 8192,
        ) {
            Ok(manifest) => manifest,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if manifest.schema_version != 1 || manifest.kind != "bees_unity_save_export" ||
            REQUIRED_EXPORT_FILES.iter().any(|(name, _)|
                !manifest.files_sha256.contains_key(*name)) ||
            manifest.files_sha256.keys().any(|name|
                !REQUIRED_EXPORT_FILES.iter().chain(OPTIONAL_EXPORT_FILES.iter())
                    .any(|(allowed, _)| name.as_str() == *allowed)) ||
            manifest.files_sha256.values().any(|sha|
                sha.len() != 64 || !sha.bytes().all(|byte|
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        {
            return Err(super::invalid("Unity save export has an invalid manifest"));
        }
        Ok(Some(manifest))
    }

    fn verify_file(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| super::invalid("missing Unity export filename"))?;
        let &(_, limit) = REQUIRED_EXPORT_FILES.iter()
            .chain(OPTIONAL_EXPORT_FILES.iter())
            .find(|(file, _)| *file == name)
            .ok_or_else(|| super::invalid("unrecognized file in the Unity export"))?;
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() || metadata.len() > limit {
            return Err(super::invalid(format!("{name} is not a supported export file")));
        }
        let mut source = fs::File::open(path)?.take(limit + 1);
        let mut hash = Sha256::new();
        let mut buffer = [0; 32 * 1024];
        let mut total = 0;
        loop {
            let count = source.read(&mut buffer)?;
            if count == 0 { break; }
            total += count as u64;
            hash.update(&buffer[..count]);
        }
        if total > limit || self.files_sha256[name] != format!("{:x}", hash.finalize()) {
            return Err(super::invalid(format!("{name} changed after the Unity export")));
        }
        Ok(())
    }
}

fn verify_export_files(manifest: Option<&UnitySaveManifest>, paths: &[&Path]) -> io::Result<()> {
    if let Some(manifest) = manifest {
        for path in paths { manifest.verify_file(path)?; }
    }
    Ok(())
}

fn default_folder() -> std::io::Result<PathBuf> {
    let current = env::current_dir()?;
    let editor_save = current.join("SaveData");
    if editor_save.is_dir() { return Ok(editor_save); }
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir())
        .unwrap_or(current);
    let exports = home.join("Documents").join("Bees Unity Exports");
    if exports.is_dir() { return Ok(exports); }
    let installed = if cfg!(windows) {
        home.join("AppData").join("LocalLow")
    } else {
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
            .filter(|path| path.is_absolute()).unwrap_or_else(|| home.join(".config")).join("unity3d")
    };
    Ok(if installed.is_dir() { installed } else { home })
}

fn normalize_save_folder(folder: PathBuf) -> PathBuf {
    let child = folder.join("SaveData");
    if !regular_file(&folder.join("user_progress.json")) &&
        regular_file(&child.join("user_progress.json"))
    {
        child
    } else {
        folder
    }
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file())
}

pub(super) fn run(
    save_root: &Path, entries: &[NativeLibraryGame], configs: &[PathBuf],
    stock: Option<&NativeLibraryStockFreeplay>, starting: Option<&StockStartingSettings>,
    last_folder: &mut Option<PathBuf>,
) -> Result<(), Box<dyn Error>> {
    let campaign_catalogs = entries.iter().zip(configs).filter(|(entry, _)|
        matches!(entry.kind.as_str(), "campaign" | "challenge"))
        .map(|(_, config)| config.clone()).collect::<Vec<_>>();
    let mut careers = Vec::new();
    for (entry, config) in entries.iter().zip(configs).filter(|(entry, _)|
        matches!(entry.kind.as_str(), "campaign" | "challenge"))
    {
        let catalog: BattleCatalog = serde_json::from_slice(&fs::read(config)?)?;
        if let Some(mode) = catalog.unity_career_mode(2) {
            let base = career_saves::library_base(save_root, &entry.kind, &entry.id);
            careers.push(CareerImport { entry, config, catalog, mode, base });
        }
    }
    let mut selected = 0;
    let mut verified_folder = None;
    let mut expected_export = None;
    loop {
        if last_folder.as_ref().is_none_or(|path| !path.is_dir()) {
            *last_folder = choose_unity_save_folder(&default_folder()?)?.map(normalize_save_folder);
        }
        let Some(folder) = last_folder.as_ref() else { return Ok(()); };
        if verified_folder.as_ref() != Some(folder) {
            let verification = UnitySaveManifest::read(folder).and_then(|manifest| {
                if let Some(manifest) = &manifest {
                    let started = std::time::Instant::now();
                    for name in manifest.files_sha256.keys() {
                        manifest.verify_file(&folder.join(name))?;
                    }
                    println!("{}", serde_json::json!({
                        "kind": "native_unity_save_export_verified",
                        "files": manifest.files_sha256.len(),
                        "verify_wall_seconds": started.elapsed().as_secs_f64(),
                    }));
                }
                Ok(manifest)
            });
            match verification {
                Ok(manifest) => expected_export = manifest,
                Err(error) => {
                    show_library_notice("Unity Export Could Not Be Read", &[error.to_string()])?;
                    let initial = folder.parent().unwrap_or(folder);
                    let Some(chosen) = choose_unity_save_folder(initial)? else { return Ok(()); };
                    *last_folder = Some(normalize_save_folder(chosen));
                    continue;
                }
            }
            verified_folder = Some(folder.clone());
        }
        let profile = folder.join("user_progress.json");
        let controls = folder.join("user_settings_data.json");
        let fleet = folder.join("fleet_data.json");
        let squads = folder.join("saved_squads_data.json");
        let levels = folder.join("levels_data.json");
        let campaign_fleet = folder.join("campaign_fleet_data.json");
        let campaign_squads = folder.join("campaign_saved_squads_data.json");
        let campaign_levels = folder.join("campaign_levels_data.json");
        let challenge_fleet = folder.join("challenge_fleet_data.json");
        let challenge_squads = folder.join("challenge_saved_squads_data.json");
        let challenge_levels = folder.join("challenge_levels_data.json");
        let owned_fleet = regular_file(&fleet) && regular_file(&squads);
        let owned_campaign_fleet = regular_file(&campaign_fleet) && regular_file(&campaign_squads);
        let owned_challenge_fleet = regular_file(&challenge_fleet) && regular_file(&challenge_squads);
        let campaign_fleet_required = regular_file(&campaign_levels)
            .then(|| unity_freeplay::requires_external_fleet_files(&campaign_levels).ok())
            .flatten();
        let challenge_fleet_required = regular_file(&challenge_levels)
            .then(|| unity_freeplay::requires_external_fleet_files(&challenge_levels).ok())
            .flatten();
        let level_sources = stock.is_some() || !campaign_catalogs.is_empty();
        let mut rows = vec![
            BattleMenuRow { title: "Choose another save folder", status: "", unlocked: true },
            import_row("Commander profile and unlocks", regular_file(&profile)),
            import_row("Keyboard shortcuts", regular_file(&controls)),
            import_row("FreePlay fleet and squads", owned_fleet),
            BattleMenuRow {
                title: "Saved FreePlay levels",
                status: if !regular_file(&levels) { "  [File missing]" }
                    else if !level_sources { "  [Original battle assets unavailable]" } else { "" },
                unlocked: regular_file(&levels) && level_sources,
            },
            BattleMenuRow {
                title: "Saved Campaign levels",
                status: if !regular_file(&campaign_levels) { "  [File missing]" }
                    else if !level_sources { "  [Original battle assets unavailable]" }
                    else if campaign_fleet_required.is_none() { "  [Level data could not be read]" }
                    else if campaign_fleet_required == Some(true) && !owned_campaign_fleet {
                        "  [Saved enemy fleet files missing]"
                    }
                    else { "" },
                unlocked: regular_file(&campaign_levels) && level_sources &&
                    campaign_fleet_required.is_some() &&
                    (campaign_fleet_required == Some(false) || owned_campaign_fleet),
            },
            BattleMenuRow {
                title: "Saved Challenge levels",
                status: if !regular_file(&challenge_levels) { "  [File missing]" }
                    else if !level_sources { "  [Original battle assets unavailable]" }
                    else if challenge_fleet_required.is_none() { "  [Level data could not be read]" }
                    else if challenge_fleet_required == Some(true) && !owned_challenge_fleet {
                        "  [Saved enemy fleet files missing]"
                    }
                    else { "" },
                unlocked: regular_file(&challenge_levels) && level_sources &&
                    challenge_fleet_required.is_some() &&
                    (challenge_fleet_required == Some(false) || owned_challenge_fleet),
            },
        ];
        let career_start = rows.len();
        for career in &careers {
            let files = career.source_files(folder);
            let available = regular_file(&profile) && files.iter().all(|path| regular_file(path));
            let restarted = career_saves::active(&career.base)? != career.base;
            rows.push(BattleMenuRow {
                title: &career.entry.title,
                status: if restarted { "  [Career restarted]" } else if available { "  [Continue Unity career]" }
                    else { "  [Source files missing]" },
                unlocked: available && !restarted,
            });
        }
        let batch = rows.len();
        let available = rows[1..].iter().filter(|row| row.unlocked).count();
        rows.push(BattleMenuRow {
            title: "Import all available saves", status: "", unlocked: available != 0,
        });
        let Some(choice) = select_library_list("Import Unity Saves", &rows, &mut selected, false)?
            else { return Ok(()); };
        if choice == 0 {
            if let Some(chosen) = choose_unity_save_folder(folder)? {
                *last_folder = Some(normalize_save_folder(chosen));
            }
            continue;
        }
        let import = |choice: usize| -> Result<Option<(Vec<String>, bool)>, Box<dyn Error>> {
            let mut partial = false;
            let details = match choice {
                1 => {
                    verify_export_files(expected_export.as_ref(), &[&profile])?;
                    UnityLibraryProgress::import(&profile, save_root)?;
                    vec!["Commander profile and unlocks imported.".into()]
                }
                2 => {
                    verify_export_files(expected_export.as_ref(), &[&controls])?;
                    let unavailable = bees_host::presentation::import_unity_controls_for_profile(
                        &controls, Some(save_root),
                    )?;
                    let mut details = vec!["Keyboard shortcuts imported.".into()];
                    if unavailable != 0 { details.push(format!("{unavailable} shortcuts are marked Unsupported in Controls.")); }
                    details
                }
                3 => {
                    verify_export_files(expected_export.as_ref(), &[&fleet, &squads])?;
                    unity_freeplay::OwnedFreeplayFleet::import(FleetFiles { fleet: &fleet, squads: Some(&squads) }, save_root)?;
                    vec!["FreePlay fleet and squads imported.".into()]
                }
                4 => {
                    let mut inputs = vec![levels.as_path()];
                    if owned_fleet { inputs.extend([fleet.as_path(), squads.as_path()]); }
                    verify_export_files(expected_export.as_ref(), &inputs)?;
                    let report = unity_freeplay::import(
                        &levels, None, None, save_root, false,
                        owned_fleet.then_some(FleetFiles { fleet: &fleet, squads: Some(&squads) }),
                        None, &[], &campaign_catalogs,
                        OriginalSourceFiles {
                            configuration: stock.map(|paths| paths.configuration.as_path()),
                            collision_matrix: stock.map(|paths| paths.collision_matrix.as_path()),
                            starting_settings: starting,
                        },
                    )?;
                    partial = report.failed != 0;
                    let mut details = vec![
                        format!("Levels imported  {}", report.created),
                        format!("Already in the library  {}", report.unchanged),
                        format!("Could not import  {}", report.failed),
                    ];
                    details.extend(report.first_failure);
                    details
                }
                5 => {
                    let mut inputs = vec![campaign_levels.as_path()];
                    if owned_campaign_fleet {
                        inputs.extend([campaign_fleet.as_path(), campaign_squads.as_path()]);
                    }
                    verify_export_files(expected_export.as_ref(), &inputs)?;
                    let report = unity_freeplay::import(
                        &campaign_levels, None, None, save_root, false,
                        owned_campaign_fleet.then_some(FleetFiles {
                            fleet: &campaign_fleet, squads: Some(&campaign_squads),
                        }),
                        None, &[], &campaign_catalogs,
                        OriginalSourceFiles {
                            configuration: stock.map(|paths| paths.configuration.as_path()),
                            collision_matrix: stock.map(|paths| paths.collision_matrix.as_path()),
                            starting_settings: starting,
                        },
                    )?;
                    partial = report.failed != 0;
                    let mut details = vec![
                        format!("Campaign levels imported  {}", report.created),
                        format!("Already in the library  {}", report.unchanged),
                        format!("Could not import  {}", report.failed),
                    ];
                    details.extend(report.first_failure);
                    details
                }
                6 => {
                    let mut inputs = vec![challenge_levels.as_path()];
                    if owned_challenge_fleet {
                        inputs.extend([challenge_fleet.as_path(), challenge_squads.as_path()]);
                    }
                    verify_export_files(expected_export.as_ref(), &inputs)?;
                    let report = unity_freeplay::import(
                        &challenge_levels, None, None, save_root, false,
                        owned_challenge_fleet.then_some(FleetFiles {
                            fleet: &challenge_fleet, squads: Some(&challenge_squads),
                        }),
                        None, &[], &campaign_catalogs,
                        OriginalSourceFiles {
                            configuration: stock.map(|paths| paths.configuration.as_path()),
                            collision_matrix: stock.map(|paths| paths.collision_matrix.as_path()),
                            starting_settings: starting,
                        },
                    )?;
                    partial = report.failed != 0;
                    let mut details = vec![
                        format!("Challenge levels imported  {}", report.created),
                        format!("Already in the library  {}", report.unchanged),
                        format!("Could not import  {}", report.failed),
                    ];
                    details.extend(report.first_failure);
                    details
                }
                index => return careers[index - career_start].import(folder, &profile, expected_export.as_ref())
                    .map(|details| details.map(|details| (details, false))),
            };
            Ok(Some((details, partial)))
        };
        if choice == batch {
            let count = format!("  [{available} sections]");
            let confirmation = [
                BattleMenuRow { title: "Back", status: "", unlocked: true },
                BattleMenuRow { title: "Import available sections", status: &count, unlocked: true },
            ];
            if select_library_list("Import Unity Saves", &confirmation, &mut 0, false)? != Some(1) {
                continue;
            }
            let started = std::time::Instant::now();
            let mut details = Vec::new();
            let mut completed = 0;
            let mut partial = 0;
            let mut skipped = 0;
            let mut failures = 0;
            let mut first_problem = None;
            for index in 1..batch {
                let row = &rows[index];
                if !row.unlocked { continue; }
                match import(index) {
                    Ok(Some((lines, incomplete))) => {
                        if incomplete {
                            partial += 1;
                            if let Some(problem) = lines.get(3) {
                                first_problem.get_or_insert_with(|| problem.clone());
                            }
                        } else {
                            completed += 1;
                        }
                        let state = if incomplete { "partially imported" } else { "imported" };
                        details.push(format!("{}  |  {state}", row.title));
                    }
                    Ok(None) => {
                        skipped += 1;
                        details.push(format!("{}  |  skipped", row.title));
                    }
                    Err(error) => {
                        failures += 1;
                        eprintln!("Could not import {}: {error}", row.title);
                        details.push(format!("{}  |  could not import", row.title));
                        first_problem.get_or_insert_with(|| error.to_string());
                    }
                }
            }
            details.extend(first_problem);
            println!("{}", serde_json::json!({
                "kind": "native_unity_save_batch_import",
                "sections": available, "completed": completed, "partial": partial,
                "skipped": skipped, "failed": failures,
                "elapsed_seconds": started.elapsed().as_secs_f64(),
            }));
            show_library_notice("Unity Import Result", &details)?;
            continue;
        }
        match import(choice) {
            Ok(Some((details, _))) => show_library_notice("Unity Import Result", &details)?,
            Ok(None) => {},
            Err(error) => {
                let title = rows[choice].title;
                eprintln!("Could not import {title}: {error}");
                show_library_notice("Unity Import Failed", &[title.to_owned(), error.to_string()])?;
            }
        }
    }
}

fn import_row(title: &str, available: bool) -> BattleMenuRow<'_> {
    BattleMenuRow {
        title, status: if available { "" } else { "  [Source files missing]" }, unlocked: available,
    }
}

struct CareerImport<'a> {
    entry: &'a NativeLibraryGame,
    config: &'a Path,
    catalog: BattleCatalog,
    mode: UnityCareerMode,
    base: PathBuf,
}

impl CareerImport<'_> {
    fn source_files(&self, folder: &Path) -> [PathBuf; 2] {
        let prefix = match self.mode {
            UnityCareerMode::Campaign => "campaign",
            UnityCareerMode::Challenge => "challenge",
        };
        [folder.join(format!("{prefix}_fleet_data.json")),
         folder.join(format!("{prefix}_saved_squads_data.json"))]
    }

    fn import(
        &self, folder: &Path, profile: &Path, expected_export: Option<&UnitySaveManifest>,
    ) -> Result<Option<Vec<String>>, Box<dyn Error>> {
        let started = std::time::Instant::now();
        let [fleet, squads] = self.source_files(folder);
        verify_export_files(expected_export, &[profile, &fleet, &squads])?;
        let mut opening = CareerOpening::read_profile(profile, &self.catalog, 2, Some(BTreeMap::new()))?;
        let recorded_outcomes = opening.resume_outcomes.as_ref().map_or(0, BTreeMap::len);
        loop {
            let mut progress = CampaignProgress::default();
            match self.catalog.seed_unity_resume(&mut progress, 2, Some(&opening)) {
                Ok(()) => break,
                Err(error) => {
                    let Some(missing) = error.get_ref().and_then(|cause| cause.downcast_ref::<MissingUnityOutcome>())
                        else { return Err(error.into()); };
                    let mission = self.catalog.battles.get(missing.level)
                        .ok_or_else(|| super::invalid("original Unity mission outcome has no mission"))?;
                    let title = format!("Result in Unity | {}", mission.title);
                    let rows = ["Victory", "Defeat", "Cancel import"].map(|title| BattleMenuRow {
                        title, status: "", unlocked: true,
                    });
                    let outcome = match select_library_list(&title, &rows, &mut 2, false)? {
                        Some(0) => HistoricalOutcome::Victory,
                        Some(1) => HistoricalOutcome::Defeat,
                        _ => return Ok(None),
                    };
                    opening.resume_outcomes.as_mut().expect("Unity resume owns its outcomes")
                        .insert(missing.level, outcome);
                }
            }
        }
        verify_export_files(expected_export, &[profile, &fleet, &squads])?;
        let next_level = opening.next_level;
        let outcomes = opening.resume_outcomes.take();
        let supplied_outcomes = outcomes.as_ref().map_or(0, BTreeMap::len) - recorded_outcomes;
        super::run_import_unity_fleet_history(self.config, &self.base, 2, &fleet, &squads,
            Some(profile), outcomes, true)?;
        println!("{}", serde_json::json!({
            "kind": "native_library_unity_career_imported", "game_id": self.entry.id,
            "next_level": next_level, "supplied_outcomes": supplied_outcomes,
            "recorded_outcomes": recorded_outcomes,
            "elapsed_seconds": started.elapsed().as_secs_f64(),
        }));
        let status = self.catalog.battles.get(next_level)
            .map(|mission| format!("Next mission  {}", mission.title))
            .unwrap_or_else(|| "The original career is complete.".into());
        Ok(Some(vec![format!("{} imported.", self.entry.title), status]))
    }
}
