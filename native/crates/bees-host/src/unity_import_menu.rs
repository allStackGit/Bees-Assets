//! Imports Unity's existing local save files through the native library.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use bees_host::presentation::{
    BattleMenuRow, choose_unity_save_folder, select_library_list, show_library_notice,
};

use super::battle_catalog::{BattleCatalog, CampaignProgress, MissingUnityOutcome, UnityCareerMode};
use super::unity_fleet_progress::{CareerOpening, HistoricalOutcome};
use super::{NativeLibraryGame, NativeLibraryStockFreeplay, UnityLibraryProgress, career_saves, unity_freeplay};
use unity_freeplay::{FleetFiles, OriginalSourceFiles, StockStartingSettings};

fn default_folder() -> std::io::Result<PathBuf> {
    let current = env::current_dir()?;
    let editor_save = current.join("SaveData");
    if editor_save.is_dir() { return Ok(editor_save); }
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from).filter(|path| path.is_dir()).unwrap_or(current);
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
    loop {
        if last_folder.as_ref().is_none_or(|path| !path.is_dir()) {
            *last_folder = choose_unity_save_folder(&default_folder()?)?.map(normalize_save_folder);
        }
        let Some(folder) = last_folder.as_ref() else { return Ok(()); };
        let profile = folder.join("user_progress.json");
        let controls = folder.join("user_settings_data.json");
        let fleet = folder.join("fleet_data.json");
        let squads = folder.join("saved_squads_data.json");
        let levels = folder.join("levels_data.json");
        let owned_fleet = regular_file(&fleet) && regular_file(&squads);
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
        let Some(choice) = select_library_list("Import Unity Saves", &rows, &mut selected, false)?
            else { return Ok(()); };
        if choice == 0 {
            if let Some(chosen) = choose_unity_save_folder(folder)? {
                *last_folder = Some(normalize_save_folder(chosen));
            }
            continue;
        }
        let result = (|| -> Result<Option<Vec<String>>, Box<dyn Error>> {
            Ok(Some(match choice {
                1 => {
                    UnityLibraryProgress::import(&profile, save_root)?;
                    vec!["Commander profile and unlocks imported.".into()]
                }
                2 => {
                    let skipped = bees_host::presentation::import_unity_controls_for_profile(
                        &controls, Some(save_root),
                    )?;
                    let mut details = vec!["Keyboard shortcuts imported.".into()];
                    if skipped != 0 { details.push(format!("Used defaults for {skipped} unsupported shortcuts.")); }
                    details
                }
                3 => {
                    unity_freeplay::OwnedFreeplayFleet::import(FleetFiles { fleet: &fleet, squads: &squads }, save_root)?;
                    vec!["FreePlay fleet and squads imported.".into()]
                }
                4 => {
                    let report = unity_freeplay::import(
                        &levels, None, None, save_root, false,
                        owned_fleet.then_some(FleetFiles { fleet: &fleet, squads: &squads }),
                        None, &[], &campaign_catalogs,
                        OriginalSourceFiles {
                            configuration: stock.map(|paths| paths.configuration.as_path()),
                            collision_matrix: stock.map(|paths| paths.collision_matrix.as_path()),
                            starting_settings: starting,
                        },
                    )?;
                    let mut details = vec![
                        format!("Levels imported  {}", report.created),
                        format!("Already in the library  {}", report.unchanged),
                        format!("Could not import  {}", report.failed),
                    ];
                    details.extend(report.first_failure);
                    details
                }
                index => return careers[index - career_start].import(folder, &profile),
            }))
        })();
        match result {
            Ok(Some(details)) => show_library_notice("Unity Import Result", &details)?,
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

    fn import(&self, folder: &Path, profile: &Path) -> Result<Option<Vec<String>>, Box<dyn Error>> {
        let started = std::time::Instant::now();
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
        let [fleet, squads] = self.source_files(folder);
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
