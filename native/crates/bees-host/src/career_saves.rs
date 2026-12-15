//! The active library career is selected independently of its immutable history.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const RESTARTS: &str = "career-restarts";
const ACTIVE: &str = "active-career.json";
const PREFIX: &str = "restart-";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ActiveCareer {
    schema_version: u8,
    generation: u32,
}

pub(super) fn library_base(save_root: &Path, kind: &str, id: &str) -> PathBuf {
    let folder = if kind == "challenge" { "challenges" } else { "campaigns" };
    save_root.join(folder).join(id)
}

fn generation_name(generation: u32) -> String {
    format!("{PREFIX}{generation:06}")
}

fn number(name: &str) -> Option<u32> {
    let generation = name.strip_prefix(PREFIX)?.parse().ok()?;
    (generation > 0 && name == generation_name(generation)).then_some(generation)
}

fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(super::invalid("native career folder must be a real directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn active_generation(base: &Path) -> io::Result<u32> {
    if !directory(base)? { return Ok(0); }
    let record = match super::unity_library_progress::read_json::<ActiveCareer>(&base.join(ACTIVE), 1024) {
        Ok(record) => record,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    if record.schema_version != 1 || record.generation == 0 {
        return Err(super::invalid("invalid active native career generation"));
    }
    let restarts = base.join(RESTARTS);
    if !directory(&restarts)? || !directory(&restarts.join(generation_name(record.generation)))? {
        return Err(super::invalid("active native career folder is missing"));
    }
    Ok(record.generation)
}

pub(super) fn active(base: &Path) -> io::Result<PathBuf> {
    Ok(match active_generation(base)? {
        0 => base.to_owned(),
        generation => base.join(RESTARTS).join(generation_name(generation)),
    })
}

/// Read only published generations. A directory created before a failed
/// pointer commit is excluded from history.
pub(super) fn history(base: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    let active = active_generation(base)?;
    let mut paths = vec![(0, base.to_owned())];
    if active != 0 {
        for entry in fs::read_dir(base.join(RESTARTS))? {
            let entry = entry?;
            let Some(generation) = entry.file_name().to_str().and_then(number) else { continue; };
            if generation <= active {
                if !entry.file_type()?.is_dir() {
                    return Err(super::invalid("published native career is not a real directory"));
                }
                paths.push((generation, entry.path()));
            }
        }
        paths.sort_unstable_by_key(|(generation, _)| *generation);
        // A published restart advances the pointer by exactly one. Missing
        // generations would otherwise silently remove matches from career
        // totals and archived fleet history.
        for (expected, (generation, _)) in paths.iter().enumerate() {
            if u64::from(*generation) != expected as u64 {
                return Err(super::invalid("published native career history is incomplete"));
            }
        }
        if paths.last().map(|(generation, _)| *generation) != Some(active) {
            return Err(super::invalid("published native career history is incomplete"));
        }
    }
    Ok(paths)
}

fn library_career(root: &Path) -> Option<(&Path, u32)> {
    fn is_base(path: &Path) -> bool {
        path.parent().and_then(Path::file_name)
            .is_some_and(|group| group == "campaigns" || group == "challenges")
    }
    if is_base(root) { return Some((root, 0)); }
    let restarts = root.parent()?.file_name()?;
    let base = root.parent()?.parent()?;
    if restarts != RESTARTS || !is_base(base) { return None; }
    Some((base, number(root.file_name()?.to_str()?)?))
}

pub(super) fn base_for_output(root: &Path) -> &Path {
    library_career(root).map_or(root, |(base, _)| base)
}

pub(super) fn generation_for_output(root: &Path) -> Option<u32> {
    library_career(root).map(|(_, generation)| generation)
}

/// CLI callers keep using the stable library career directory after a reset.
/// Explicit generations can still be inspected directly and the writer lease
/// rejects mutations of archived generations.
pub(super) fn resolve_requested_output(root: PathBuf) -> io::Result<PathBuf> {
    if let Some((base, 0)) = library_career(&root) {
        return active(base);
    }
    Ok(root)
}

#[cfg(feature = "client")]
pub(super) fn profile_root(career: &Path) -> Option<&Path> {
    let (base, _) = library_career(career)?;
    base.parent()?.parent()
}

#[cfg(feature = "client")]
pub(super) fn battle_profile_root(output: &Path) -> Option<&Path> {
    for folder in output.ancestors() {
        let Some(number) = folder.file_name().and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("battle-")) else { continue; };
        if number.len() < 4 || number.parse::<u64>().is_err() { continue; }
        let game = folder.parent()?;
        if let Some(profile) = profile_root(game) {
            return Some(profile);
        }
        if game.parent().and_then(Path::file_name).is_some_and(|group| group == "battles") {
            return game.parent()?.parent();
        }
    }
    None
}

pub(super) fn related_history(root: &Path) -> io::Result<Vec<(u32, PathBuf)>> {
    match library_career(root) {
        Some((base, _)) => history(base),
        None => Ok(vec![(0, root.to_owned())]),
    }
}

/// Check after acquiring the actual career lease. A chooser left open
/// during a restart cannot launch or edit an archived career.
pub(super) fn ensure_writable(root: &Path) -> io::Result<()> {
    if let Some((base, generation)) = library_career(root) {
        if generation != active_generation(base)? {
            return Err(super::invalid("this native career was archived by a restart"));
        }
    }
    Ok(())
}

#[cfg(feature = "client")]
pub(super) fn restart(base: &Path) -> io::Result<u32> {
    use super::battle_catalog::CampaignWriterLease;

    let restarts = base.join(RESTARTS);
    if directory(base)? {
        directory(&restarts)?;
    }
    let _restart = CampaignWriterLease::acquire(&restarts)?;
    let current = active_generation(base)?;
    // Do not publish another generation over an incomplete archive.
    history(base)?;
    let root = if current == 0 { base.to_owned() }
        else { restarts.join(generation_name(current)) };
    let _career = CampaignWriterLease::acquire(&root)?;
    let generation = current.checked_add(1)
        .ok_or_else(|| super::invalid("native career generations exhausted"))?;
    let next = restarts.join(generation_name(generation));
    match fs::create_dir(&next) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists &&
            directory(&next)? && fs::read_dir(&next)?.next().is_none() => {}
        Err(error) => return Err(error),
    }
    #[cfg(unix)]
    fs::File::open(&restarts)?.sync_all()?;
    bees_host::checkpoint_file::persist_atomic_json(
        &base.join(ACTIVE), &ActiveCareer { schema_version: 1, generation },
    ).map_err(|error| super::contextual("publish native career restart", error))?;
    Ok(generation)
}
