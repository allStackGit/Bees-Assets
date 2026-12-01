//! Imports Unity's existing local save files through the native library.

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use bees_host::presentation::{
    BattleMenuRow, choose_unity_save_folder, select_library_list, show_library_notice,
};

use super::{NativeLibraryGame, NativeLibraryStockFreeplay, UnityLibraryProgress, unity_freeplay};
use unity_freeplay::{FleetFiles, OriginalSourceFiles, StockStartingSettings};

fn default_folder() -> std::io::Result<PathBuf> {
    Ok(env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from).filter(|path| path.is_dir()).unwrap_or(env::current_dir()?))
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
    let mut selected = 0;
    loop {
        if last_folder.as_ref().is_none_or(|path| !path.is_dir()) {
            *last_folder = choose_unity_save_folder(&default_folder()?)?;
        }
        let Some(folder) = last_folder.as_ref() else { return Ok(()); };
        let profile = folder.join("user_progress.json");
        let controls = folder.join("user_settings_data.json");
        let fleet = folder.join("fleet_data.json");
        let squads = folder.join("saved_squads_data.json");
        let levels = folder.join("levels_data.json");
        let owned_fleet = regular_file(&fleet) && regular_file(&squads);
        let level_sources = stock.is_some() || !campaign_catalogs.is_empty();
        let rows = [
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
        let Some(choice) = select_library_list("Import Unity Saves", &rows, &mut selected, false)?
            else { return Ok(()); };
        if choice == 0 {
            if let Some(chosen) = choose_unity_save_folder(folder)? {
                *last_folder = Some(chosen);
            }
            continue;
        }
        let result = (|| -> Result<Vec<String>, Box<dyn Error>> {
            Ok(match choice {
                1 => {
                    UnityLibraryProgress::import(&profile, save_root)?;
                    vec!["Commander profile and unlocks imported.".into()]
                }
                2 => {
                    bees_host::presentation::import_unity_controls(&controls)?;
                    vec!["Keyboard shortcuts imported.".into()]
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
                    vec![
                        format!("Levels imported  {}", report.created),
                        format!("Already in the library  {}", report.unchanged),
                        format!("Could not import  {}", report.failed),
                    ]
                }
                _ => return Err(super::invalid("unknown Unity import selection").into()),
            })
        })();
        match result {
            Ok(details) => show_library_notice("Unity Import Result", &details)?,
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
