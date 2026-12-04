//! Saved, independently verifiable native battle recordings for the game menu.
//!
//! No second replay implementation: launch the original source configuration
//! with the existing NativePlayerTrace decoder and gameplay runner. A saved
//! battle is selectable only after its durable end record exists. This module
//! never traverses arbitrary user directories or loads training records.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub(super) enum RecordedSource {
    QuickBattle(PathBuf),
    TrainedBattle(PathBuf),
    CampaignSetup(PathBuf),
}

pub(super) struct RecordedBattle {
    pub title: String,
    pub status: String,
    pub game_id: String,
    pub source: RecordedSource,
    pub trace: PathBuf,
    number: u64,
    rematch: u64,
    career_generation: u32,
}

impl RecordedBattle {
    pub(super) fn quick_battle_folder(&self) -> Option<&Path> {
        let trace_directory = self.trace.parent()?;
        let original_run = if self.rematch == 0 { trace_directory } else { trace_directory.parent()? };
        original_run.parent()
    }
}

fn quick_battle_title(label: &str, number: u64, rematch: u64) -> String {
    let title = format!("{label}  |  Battle {number:06}");
    if rematch == 0 { return title; }
    format!("{title}  |  Rematch {rematch:04}")
}

/// The save layout is owned by new_library_battle_output: exactly one
/// battle-NNNNNN directory and one run directory per launched battle.
fn battle_number(name: &str, min_digits: usize) -> Option<u64> {
    numbered_folder(name, "battle-", min_digits)
}

fn numbered_folder(name: &str, prefix: &str, min_digits: usize) -> Option<u64> {
    let digits = name.strip_prefix(prefix)?;
    // The launcher uses a minimum display width, not a fixed maximum.
    // A long-running campaign must retain recordings after battle 9999,
    // just as quick battles must remain visible after battle 999999.
    if digits.len() < min_digits || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// End-of-stream discovery reads at most the final 4 KiB, even for a trace
/// containing millions of fixed-step entries. Playback still validates the
/// full exact input stream and its source/scene/model hashes at launch.
fn complete_trace(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() { return Ok(false); }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < 64 { return Ok(false); }
    let start = len.saturating_sub(4096);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.take(len - start).read_to_end(&mut tail)?;
    // Read raw bytes because this bounded tail may begin in the middle
    // of a UTF-8 player chat/notice. The complete final JSON line is
    // parsed only after splitting on newline boundaries.
    let Some(line) = tail.rsplit(|&byte| byte == b'\n')
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
    else { return Ok(false); };
    let Ok(end): Result<Value, _> = serde_json::from_slice(line) else {
        return Ok(false);
    };
    Ok(end["kind"] == "player_input_trace_end" &&
       end["failed_window"].is_null() &&
       end["user_closed"] == false)
}

/// A committed battle can outlive the process by milliseconds before
/// the final replay footer is synced. Restore only that proven projection,
/// through the same terminal host writer lease; never rerun the battle or
/// alter campaign progress while scanning the saved replay library.
fn complete_or_recover_trace(run: &Path) -> bool {
    let trace = run.join("player-inputs.jsonl");
    if complete_trace(&trace).unwrap_or(false) { return true; }
    if run.join("rollout-summary.json").is_file() &&
        run.join("native-host-checkpoint.json").is_file()
    {
        if let Err(error) = super::terminal_recording::complete_committed_recording(run) {
            // One interrupted or damaged battle must not hide the rest of
            // the player's recordings. The terminal writer still owns recovery.
            eprintln!("Native terminal replay finalization ({}): {error}", run.display());
            return false;
        }
    }
    complete_trace(&trace).unwrap_or(false)
}

struct QuickRecording {
    number: u64,
    rematch: u64,
    folder: PathBuf,
    trace: PathBuf,
}

/// Enumerate one known game's numbered battle folders, including
/// completed rounds that share the original frozen battle source.
fn completed_quick_battles(directory: &Path, include_rematches: bool)
    -> io::Result<Vec<QuickRecording>>
{
    match fs::symlink_metadata(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
        Ok(meta) if !meta.file_type().is_dir() => return Ok(Vec::new()),
        Ok(_) => {},
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned)
        else { continue };
        let Some(number) = battle_number(&name, 6) else { continue };
        if entry.file_type()?.is_dir() {
            candidates.push((number, entry.path()));
        }
    }
    // A long-running career may accumulate thousands of archived rounds.
    // Read only the latest 256 completed footers, not every old trace.
    candidates.sort_unstable_by(|left, right| right.0.cmp(&left.0));
    let mut completed = Vec::new();
    for (number, folder) in candidates {
        let run = folder.join("run");
        if !fs::symlink_metadata(&run)
            .is_ok_and(|meta| meta.file_type().is_dir()) { continue; }
        let mut rounds = vec![(0, run.clone())];
        if include_rematches {
            for entry in fs::read_dir(&run)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(rematch) = name.to_str()
                    .and_then(|name| numbered_folder(name, "replay-", 4))
                else { continue; };
                if rematch != 0 && entry.file_type()?.is_dir() {
                    rounds.push((rematch, entry.path()));
                }
            }
            rounds.sort_unstable_by_key(|(rematch, _)| std::cmp::Reverse(*rematch));
        }
        for (rematch, run) in rounds {
            // Playback creates a verification summary, with no input trace
            // of its own. Only completed live rounds can enter this browser.
            if complete_or_recover_trace(&run) {
                completed.push(QuickRecording {
                    number, rematch, folder: folder.clone(), trace: run.join("player-inputs.jsonl"),
                });
                if completed.len() == 256 { return Ok(completed); }
            }
        }
    }
    Ok(completed)
}

/// A quick game's self-contained original RunConfig is copied *before*
/// play and retains the exact bytes hashed by the authoritative replay
/// trace. A newer packaged level must not silently replace its physical
/// map or fleet. The full trace loader validates these frozen bytes at play.
fn frozen_quick_battle_source(folder:&Path)->Option<PathBuf> {
    let run=folder.join("replay-source-run.json");
    let meta=fs::symlink_metadata(&run).ok()?;
    if !meta.file_type().is_file() || meta.len()>1024*1024 {return None;}
    let document:Value=serde_json::from_slice(&fs::read(&run).ok()?).ok()?;
    let levels=document["levels"].as_array()?;
    if levels.len()!=1 {return None;}
    let matrix = document["collision_matrix"].as_str();
    let palette = document["stage_palette"].as_str();
    if matrix.is_some() != palette.is_some() { return None; }
    let donors = super::FreeplayFleetSlot::ALL.into_iter()
        .filter(|slot| !levels[0][slot.field()]["donor"].is_null())
        .map(|slot| slot.asset().1);
    for asset in std::iter::once(levels[0]["scene"].as_str()?)
        .chain(matrix).chain(palette).chain(donors)
    {
        let asset = super::replay_asset_path(folder, Path::new(asset), false).ok()??;
        let meta = fs::symlink_metadata(asset).ok()?;
        if !meta.file_type().is_file() || meta.len() > 4 * 1024 * 1024 {
            return None;
        }
    }
    Some(run)
}

/// Restrict recordings to game IDs already validated by NativeLibrary and
/// to their directly owned save directories; no recursive filesystem walk.
pub(super) fn list(
    save_root: &Path, games: impl Iterator<Item = (String, String, PathBuf)>,
) -> io::Result<Vec<RecordedBattle>> {
    let mut clips = Vec::new();
    for (game_id, title, config) in games {
        let directory = save_root.join("battles").join(&game_id);
        for QuickRecording { number, rematch, folder, trace } in
            completed_quick_battles(&directory, true)?
        {
            let archived = match fs::symlink_metadata(folder.join("replay-source-run.json")) {
                Ok(_) => match frozen_quick_battle_source(&folder) {
                    Some(path) => Some(path),
                    // An advertised archive must not substitute today's
                    // source if one of its frozen inputs is gone.
                    None => continue,
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(_) => continue,
            };
            clips.push(RecordedBattle {
                title: quick_battle_title(&title, number, rematch),
                status: if archived.is_some() {
                    "  [Archived source replay]".to_owned()
                } else {"  [Recorded]".to_owned()},
                game_id: game_id.clone(),
                source: RecordedSource::QuickBattle(
                    archived.unwrap_or_else(||config.clone()),
                ),
                trace,
                number,
                rematch,
                career_generation: 0,
            });
        }
    }
    sort_recent(&mut clips);
    Ok(clips)
}

/// Fleet skirmishes are generated inside the game and each battle owns
/// a different physical source layout. Replay must load the particular
/// archived scene and run, not a mutable global quick-battle template.
/// The same original player-input trace reader verifies all playbacks.
pub(super) fn list_fleet_builds(save_root: &Path, include_rematches: bool)
    -> io::Result<Vec<RecordedBattle>>
{
    list_frozen_battles(save_root, "fleet-skirmish", "Fleet Skirmish", include_rematches)
}

pub(super) fn list_frozen_battles(
    save_root: &Path, game_id: &str, title: &str, include_rematches: bool,
) -> io::Result<Vec<RecordedBattle>> {
    let directory = save_root.join("battles").join(game_id);
    let mut clips = Vec::new();
    let mut sources = HashSet::new();
    let mut digests = HashMap::new();
    for QuickRecording { number, rematch, folder, trace } in
        completed_quick_battles(&directory, include_rematches)?
    {
        let Some(run) = frozen_quick_battle_source(&folder)
            .or_else(|| super::recorded_generated_round_source(&folder, &mut digests))
        else { continue; };
        if !include_rematches && !sources.insert(run.clone()) { continue; }
        clips.push(RecordedBattle {
            title: quick_battle_title(title, number, rematch),
            status: "  [Custom replay]".to_owned(),
            game_id: game_id.to_owned(),
            source: RecordedSource::QuickBattle(run),
            trace,
            number,
            rematch,
            career_generation: 0,
        });
    }
    sort_recent(&mut clips);
    Ok(clips)
}

/// Numbered battle archives own their recordings even when the original
/// training registration has been removed. Registrations supply titles.
pub(super) fn list_trained(
    save_root: &Path, models: impl Iterator<Item = (String, String)>,
) -> io::Result<Vec<RecordedBattle>> {
    let mut clips = Vec::new();
    let mut digests = HashMap::new();
    let mut titles = models.collect::<BTreeMap<_, _>>();
    let root = save_root.join("battles");
    match fs::read_dir(&root) {
        Ok(entries) => for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() { continue; }
            let name = entry.file_name();
            let Some(game_id) = name.to_str().filter(|name| super::trained_game_archive_id(name)) else { continue; };
            titles.entry(game_id.to_owned()).or_insert_with(|| format!("Trained battle ({game_id})"));
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(clips),
        Err(error) => return Err(error),
    }
    for (game_id, title) in titles {
        let directory = root.join(&game_id);
        for QuickRecording { number, rematch, folder, trace } in
            completed_quick_battles(&directory, true)?
        {
            let frozen = folder.join("replay-source-run.json");
            let frozen = match fs::symlink_metadata(&frozen) {
                Ok(meta) if meta.file_type().is_file() && meta.len() <= 1024 * 1024 => frozen,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some(source) = super::recorded_generated_round_source(&folder, &mut digests)
                    else { continue; };
                    source
                }
                _ => continue,
            };
            clips.push(RecordedBattle {
                title: quick_battle_title(&title, number, rematch),
                status: "  [Trained replay]".to_owned(),
                game_id: game_id.clone(),
                source: RecordedSource::TrainedBattle(frozen),
                trace,
                number,
                rematch,
                career_generation: 0,
            });
        }
    }
    sort_recent(&mut clips);
    Ok(clips)
}

/// Career battles use the original campaign ledger and therefore cannot
/// replay by loading today's edited fleet. The adjacent immutable setup is
/// the only permitted source of the battle-start fleet projection.
pub(super) fn list_campaigns(
    save_root: &Path, campaigns: impl Iterator<Item = (String, String)>,
) -> io::Result<Vec<RecordedBattle>> {
    list_career_replays(save_root, campaigns, "campaigns")
}

/// Challenge and Campaign retain independent progress, but their original
/// authoritative input recordings and immutable career replay setup are
/// identical. Reuse one replay discovery/reader instead of a second format.
pub(super) fn list_challenges(
    save_root: &Path, challenges: impl Iterator<Item = (String, String)>,
) -> io::Result<Vec<RecordedBattle>> {
    list_career_replays(save_root, challenges, "challenges")
}

fn list_career_replays(
    save_root: &Path, careers: impl Iterator<Item = (String, String)>,
    save_folder: &str,
) -> io::Result<Vec<RecordedBattle>> {
    let mut clips = Vec::new();
    for (game_id, title) in careers {
        let base = save_root.join(save_folder).join(&game_id);
        let mut included = 0_usize;
        'generations: for (generation, directory) in super::career_saves::history(&base)?.into_iter().rev() {
            match fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
                Ok(meta) if !meta.file_type().is_dir() => continue,
                Ok(_) => {},
            }
            let mut candidates = Vec::new();
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned)
                else { continue };
                let Some(number) = battle_number(&name, 4) else { continue };
                if entry.file_type()?.is_dir() {
                    candidates.push((number, entry.path()));
                }
            }
            candidates.sort_unstable_by(|left,right| right.0.cmp(&left.0));
            for (number, battle_path) in candidates {
                let run = battle_path.join("run");
                if !fs::symlink_metadata(&run)
                    .is_ok_and(|meta| meta.file_type().is_dir()) { continue; }
                let trace = run.join("player-inputs.jsonl");
                if !complete_or_recover_trace(&run) { continue; }

                let setup = battle_path.join("campaign-replay-setup.json");
                let Ok(metadata) = fs::symlink_metadata(&setup) else { continue };
                if !metadata.file_type().is_file() || metadata.len() > 256 * 1024 {
                    continue;
                }
                let Ok(bytes) = fs::read(&setup) else { continue };
                let Ok(stored): Result<Value, _> = serde_json::from_slice(&bytes) else {
                    continue;
                };
                // Newer saved careers use the same immutable replay setup
                // with additional pinned physical World and source identities.
                // CampaignReplaySetup validates those when opening the replay.
                if !matches!(stored["schema_version"].as_u64(), Some(1..=6)) ||
                    stored["kind"] != "native_campaign_replay_setup" { continue; }
                let Some(mission_id) = stored["mission_id"].as_str()
                    .filter(|name| !name.is_empty() && name.len() <= 80)
                else { continue };
                clips.push(RecordedBattle {
                    title: if generation == 0 {
                        format!("{title}: {mission_id}  |  Battle {number:04}")
                    } else {
                        format!("{title}: {mission_id}  |  Restart {generation}  |  Battle {number:04}")
                    },
                    status: if save_folder == "challenges" {
                        "  [Challenge replay]".to_owned()
                    } else { "  [Career replay]".to_owned() },
                    // Replays are ordinary game outputs, not campaign receipts.
                    game_id: format!("{}-replay-{game_id}",
                        if save_folder == "challenges" { "challenge" } else { "campaign" }),
                    source: RecordedSource::CampaignSetup(setup),
                    trace,
                    number,
                    rematch: 0,
                    career_generation: generation,
                });
                included += 1;
                if included == 256 { break 'generations; }
            }
        }
    }
    sort_recent(&mut clips);
    Ok(clips)
}

pub(super) fn sort_recent(clips: &mut Vec<RecordedBattle>) {
    // Recent launches first, deterministic within one game and across OSes.
    clips.sort_by(|left,right|
        right.career_generation.cmp(&left.career_generation)
            .then_with(|| right.number.cmp(&left.number))
            .then_with(|| left.game_id.cmp(&right.game_id))
            .then_with(|| right.rematch.cmp(&left.rematch)));
    clips.truncate(256);
}
