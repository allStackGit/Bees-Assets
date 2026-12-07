//! Bounded, create-only snapshots for moving a native player profile between
//! machines through the existing HiveMind user-data store.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

const MAX_BACKUP_BYTES: usize = 6 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
static NEXT_STAGING_DIRECTORY: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeProfileBackup {
    schema: u32,
    files: Vec<BackupFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupFile {
    path: String,
    contents: String,
}

/// Encode a complete native save root as the JSON string accepted by
/// HiveMind's StoreUserData endpoint. No source files are modified.
pub fn encode_profile(root: &Path) -> io::Result<String> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("native profile source must be a real directory"));
    }
    let mut paths = Vec::new();
    collect_files(root, root, &mut paths)?;
    paths.sort();
    if paths.len() > MAX_FILES {
        return Err(invalid("native profile contains too many files"));
    }
    if paths.is_empty() {
        return Err(invalid("native profile contains no saved data"));
    }

    let mut files = Vec::with_capacity(paths.len());
    for relative in paths {
        let path = root.join(&relative);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err(invalid("native profile contains a non-regular or oversized file"));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        fs::File::open(&path)?.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != metadata.len() || bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid("native profile changed while it was being read"));
        }
        let path = relative.to_str()
            .ok_or_else(|| invalid("native profile contains a non-UTF-8 path"))?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        #[cfg(not(windows))]
        let path = path.to_owned();
        validate_portable_path(&path)?;
        files.push(BackupFile {
            path,
            contents: base64::engine::general_purpose::STANDARD.encode(bytes),
        });
    }
    let encoded = serde_json::to_string(&NativeProfileBackup { schema: 1, files })
        .map_err(io::Error::other)?;
    if encoded.len() > MAX_BACKUP_BYTES {
        return Err(invalid("native profile backup exceeds HiveMind's 6 MiB limit"));
    }
    Ok(encoded)
}

/// Validate the full backup before creating a destination, then unpack into
/// a new private directory. Existing local progress is never overwritten.
pub fn restore_profile(contents: &str, destination: &Path) -> io::Result<usize> {
    if contents.len() > MAX_BACKUP_BYTES {
        return Err(invalid("native profile backup exceeds HiveMind's 6 MiB limit"));
    }
    let backup: NativeProfileBackup = serde_json::from_str(contents)
        .map_err(|error| invalid(format!("invalid native profile backup: {error}")))?;
    if backup.schema != 1 || backup.files.is_empty() || backup.files.len() > MAX_FILES {
        return Err(invalid("unsupported or empty native profile backup"));
    }

    let mut decoded = Vec::with_capacity(backup.files.len());
    let mut seen = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for file in backup.files {
        let relative = Path::new(&file.path);
        validate_portable_path(&file.path)
            .map_err(|_| invalid("native profile backup contains an unsafe path"))?;
        if !seen.insert(file.path.clone()) {
            return Err(invalid("native profile backup contains an unsafe or duplicate path"));
        }
        let bytes = base64::engine::general_purpose::STANDARD.decode(file.contents)
            .map_err(|error| invalid(format!("invalid native profile file encoding: {error}")))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid("native profile backup contains an oversized file"));
        }
        total = total.checked_add(bytes.len())
            .ok_or_else(|| invalid("native profile size overflow"))?;
        decoded.push((relative.to_path_buf(), bytes));
    }

    let parent = destination.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = destination.file_name()
        .ok_or_else(|| invalid("native profile destination needs a directory name"))?
        .to_string_lossy();
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists,
            "native profile destination already exists")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // Build beside the destination so publication is a same-volume rename.
    // A killed restore leaves only a private staging directory; it can never
    // make a partial profile look like a completed restore.
    let staging = loop {
        let sequence = NEXT_STAGING_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.restore-{}-{sequence}",
            std::process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        for (relative, bytes) in &decoded {
            let mut directory = staging.clone();
            for component in relative.parent().into_iter().flat_map(Path::components) {
                directory.push(component);
                match fs::create_dir(&directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        if !fs::symlink_metadata(&directory)?.file_type().is_dir() {
                            return Err(invalid("native profile destination contains a non-directory"));
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            let path = staging.join(relative);
            let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::collections::BTreeSet;
            let mut directories = BTreeSet::new();
            directories.insert(PathBuf::new());
            for (relative, _) in &decoded {
                let mut relative_directory = PathBuf::new();
                for component in relative.parent().into_iter().flat_map(Path::components) {
                    relative_directory.push(component);
                    directories.insert(relative_directory.clone());
                }
            }
            let mut directories = directories.into_iter().collect::<Vec<_>>();
            directories.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
            for relative in directories {
                fs::File::open(staging.join(relative))?.sync_all()?;
            }
        }
        // Recheck immediately before publish so a destination created while
        // files were being restored is rejected rather than replaced.
        match fs::symlink_metadata(destination) {
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                "native profile destination appeared during restore")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&staging, destination)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result.map(|()| total)
}

fn collect_files(root: &Path, directory: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_dir() {
            collect_files(root, &entry.path(), files)?;
        } else if metadata.file_type().is_file() {
            files.push(entry.path().strip_prefix(root).map_err(io::Error::other)?.to_path_buf());
        } else {
            return Err(invalid("native profile contains a symlink or special file"));
        }
        if files.len() > MAX_FILES {
            return Err(invalid("native profile contains too many files"));
        }
    }
    Ok(())
}

/// Backups move between Windows and Linux, so reject names that either
/// platform can interpret as a device, alternate stream, or path escape.
fn validate_portable_path(path: &str) -> io::Result<()> {
    let relative = Path::new(path);
    if relative.as_os_str().is_empty() || path.contains('\\') ||
        relative.components().any(|component| !matches!(component, Component::Normal(_))) {
        return Err(invalid("native profile backup contains an unsafe path"));
    }
    for component in relative.components() {
        let Component::Normal(name) = component else { unreachable!() };
        let name = name.to_str()
            .ok_or_else(|| invalid("native profile backup contains a non-UTF-8 path"))?;
        if name.is_empty() || name.ends_with(' ') || name.ends_with('.') ||
            name.chars().any(|ch| ch < ' ' || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\')) {
            return Err(invalid("native profile backup path is not portable across Windows and Linux"));
        }
        let device_stem = name.split('.').next().unwrap_or("").trim_end_matches([' ', '.']);
        let upper = device_stem.to_ascii_uppercase();
        if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") ||
            upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT"))
                .is_some_and(|number| matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")) ||
            ["COM", "LPT"].iter().any(|prefix| {
                upper.strip_prefix(prefix).is_some_and(|number| matches!(number, "¹" | "²" | "³"))
            }) {
            return Err(invalid("native profile backup contains a reserved Windows device name"));
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
