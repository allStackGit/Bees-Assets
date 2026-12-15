//! Bounded, create-only snapshots for moving a native player profile between
//! machines through the existing HiveMind user-data store. Multiplayer
//! credentials remain local while safe connection preferences are preserved.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_BACKUP_BYTES: usize = 6 * 1024 * 1024;
// Local files do not pass through HiveMind's 6 MiB data limit.
const MAX_LOCAL_BACKUP_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_BACKUP_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const STREAM_MAGIC: &[u8] = b"BEESPROFILE\0V2\n";
const MAX_FILES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_PATH_COMPONENTS: usize = 64;
static NEXT_STAGING_DIRECTORY: AtomicU64 = AtomicU64::new(1);
const LOCAL_BACKUP_FORMAT: &str = "bees-native-local-profile-v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LocalProfileBackup {
    format: String,
    sha256: String,
    profile: String,
}

enum ProfileEntrySource {
    Settings(Vec<u8>),
    File(fs::File, u64),
}

/// Read a local backup or the portable format used by the online service.
pub fn restore_profile_file(source: &Path, destination: &Path) -> io::Result<usize> {
    let (mut file, metadata) = crate::private_file::open_bounded_regular_file(
        source, MAX_STREAM_BACKUP_BYTES, "native profile backup", false,
    )?;
    if metadata.len() >= STREAM_MAGIC.len() as u64 {
        let mut magic = vec![0; STREAM_MAGIC.len()];
        file.read_exact(&mut magic)?;
        if magic == STREAM_MAGIC {
            return restore_stream_profile(file, destination);
        }
    }
    drop(file);
    let (_, bytes) = crate::private_file::read_bounded_regular_file(
        source, MAX_LOCAL_BACKUP_BYTES as u64, "native profile backup",
    )?;
    let contents = std::str::from_utf8(&bytes)
        .map_err(|error| invalid(format!("native profile backup is not UTF-8: {error}")))?;
    // Also accept the original portable format used by HiveMind.
    match serde_json::from_str::<LocalProfileBackup>(contents) {
        Ok(backup) => {
            if backup.format != LOCAL_BACKUP_FORMAT ||
                backup.sha256 != format!("{:x}", Sha256::digest(backup.profile.as_bytes()))
            {
                return Err(invalid("native profile backup integrity check failed"));
            }
            restore_profile_with_limit(&backup.profile, destination, MAX_LOCAL_BACKUP_BYTES)
        }
        Err(_) => restore_profile_with_limit(contents, destination, MAX_LOCAL_BACKUP_BYTES),
    }
}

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

/// Encode a native save root as the JSON string accepted by HiveMind's
/// StoreUserData endpoint. Multiplayer credentials are stripped; no source
/// files are modified.
pub fn encode_profile(root: &Path) -> io::Result<String> {
    encode_profile_with_limit(root, MAX_BACKUP_BYTES)
}

/// Write a local archive with bounded memory. The online format remains JSON.
pub fn write_local_profile(root: &Path, output: &Path) -> io::Result<u64> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("native profile source must be a real directory"));
    }
    let root = root.canonicalize()?;
    let (excluded, settings) = private_profile_paths(&root)?;
    let mut paths = Vec::new();
    collect_files(&root, &root, &excluded, &mut paths)?;
    paths.sort();
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(invalid("native profile contains no saved data or too many files"));
    }
    let mut size = 0u64;
    bees_host::checkpoint_file::persist_new_private_file(output, |file| {
        file.write_all(STREAM_MAGIC)?;
        file.write_all(&(paths.len() as u32).to_le_bytes())?;
        size = STREAM_MAGIC.len() as u64 + 4;
        let mut seen = HashMap::new();
        let mut source_files = Vec::new();
        for relative in &paths {
            let archive_path = canonical_profile_settings_path(relative)
                .unwrap_or_else(|| relative.clone());
            let path = archive_path.to_str()
                .ok_or_else(|| invalid("native profile contains a non-UTF-8 path"))?
                .replace('\\', "/");
            validate_portable_path(&path)?;
            register_portable_path(&mut seen, &path)?;
            let source = if is_profile_settings_path(relative) {
                let bytes = settings.get(relative)
                    .ok_or_else(|| invalid("multiplayer settings changed during export"))?;
                ProfileEntrySource::Settings(sanitize_multiplayer_settings(&archive_path, bytes)?)
            } else {
                let (file, metadata) = crate::private_file::open_bounded_regular_file(
                    &root.join(relative), MAX_FILE_BYTES, "native profile file", true,
                )?;
                let length = metadata.len();
                source_files.push((relative.clone(), metadata));
                ProfileEntrySource::File(file, length)
            };
            let entry_size = match &source {
                ProfileEntrySource::Settings(bytes) => bytes.len() as u64,
                ProfileEntrySource::File(_, size) => *size,
            };
            let header = stream_entry_header(&path, entry_size);
            size = size.checked_add(header.len() as u64 + 32 + entry_size)
                .filter(|size| *size <= MAX_STREAM_BACKUP_BYTES)
                .ok_or_else(|| invalid("native profile backup exceeds its size limit"))?;
            file.write_all(&header)?;
            let digest_offset = file.stream_position()?;
            file.write_all(&[0; 32])?;
            let digest = match source {
                ProfileEntrySource::Settings(bytes) => {
                    let mut digest = Sha256::new();
                    digest.update(&header);
                    digest.update(&bytes);
                    file.write_all(&bytes)?;
                    <[u8; 32]>::from(digest.finalize())
                }
                ProfileEntrySource::File(mut source, _) => {
                    let digest = copy_profile_entry(&mut source, file, &header, entry_size)?;
                    if source.read(&mut [0; 1])? != 0 {
                        return Err(invalid("native profile file changed during export"));
                    }
                    digest
                }
            };
            let end = file.stream_position()?;
            file.seek(SeekFrom::Start(digest_offset))?;
            file.write_all(&digest)?;
            file.seek(SeekFrom::Start(end))?;
        }
        verify_profile_snapshot(&root, &excluded, &settings, &paths, source_files)?;
        Ok(())
    }).map_err(io::Error::other)?;
    Ok(size)
}

// Both portable and local exports can span many files. Check the roster,
// credential exclusions, settings and source metadata before publication.
fn verify_profile_snapshot(
    root: &Path, excluded: &HashSet<PathBuf>, settings: &HashMap<PathBuf, Vec<u8>>,
    paths: &[PathBuf], source_files: Vec<(PathBuf, fs::Metadata)>,
) -> io::Result<()> {
    let (current_excluded, current_settings) = private_profile_paths(root)?;
    if &current_excluded != excluded || &current_settings != settings {
        return Err(invalid("native profile settings changed during export"));
    }
    let mut current_paths = Vec::new();
    collect_files(root, root, &current_excluded, &mut current_paths)?;
    current_paths.sort();
    if current_paths != paths {
        return Err(invalid("native profile files changed during export"));
    }
    for (relative, original) in source_files {
        let (_, current) = crate::private_file::open_bounded_regular_file(
            &root.join(relative), MAX_FILE_BYTES, "native profile file", true,
        )?;
        if !same_profile_file_snapshot(&original, &current)? {
            return Err(invalid("native profile file changed during export"));
        }
    }
    Ok(())
}

fn same_profile_file_snapshot(original: &fs::Metadata, current: &fs::Metadata) -> io::Result<bool> {
    if original.len() != current.len() || original.modified()? != current.modified()? {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(original.dev() == current.dev() && original.ino() == current.ino() &&
            original.ctime() == current.ctime() && original.ctime_nsec() == current.ctime_nsec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        Ok(original.creation_time() == current.creation_time() &&
            original.last_write_time() == current.last_write_time())
    }
    #[cfg(not(any(unix, windows)))]
    { Ok(true) }
}

fn stream_entry_header(path: &str, size: u64) -> Vec<u8> {
    let mut header = Vec::with_capacity(12 + path.len());
    header.extend_from_slice(&(path.len() as u32).to_le_bytes());
    header.extend_from_slice(&size.to_le_bytes());
    header.extend_from_slice(path.as_bytes());
    header
}

struct StreamProfileEntry {
    path: PathBuf,
    offset: u64,
    size: u64,
    digest: [u8; 32],
}

fn read_array<const N: usize>(file: &mut fs::File) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn copy_profile_entry(
    input: &mut impl Read, output: &mut impl Write, header: &[u8], mut remaining: u64,
) -> io::Result<[u8; 32]> {
    let mut digest = Sha256::new();
    digest.update(header);
    let mut buffer = [0u8; 64 * 1024];
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..count])?;
        digest.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    Ok(digest.finalize().into())
}

fn copy_stream_entry(
    file: &mut fs::File, entry: &StreamProfileEntry, output: &mut impl Write,
) -> io::Result<()> {
    file.seek(SeekFrom::Start(entry.offset))?;
    let path = entry.path.to_str()
        .ok_or_else(|| invalid("native profile contains a non-UTF-8 path"))?
        .replace('\\', "/");
    let actual = copy_profile_entry(
        file, output, &stream_entry_header(&path, entry.size), entry.size,
    )?;
    if actual != entry.digest {
        return Err(invalid("native profile backup integrity check failed"));
    }
    Ok(())
}

fn read_stream_entry(file: &mut fs::File, entry: &StreamProfileEntry) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(entry.size as usize);
    copy_stream_entry(file, entry, &mut bytes)?;
    Ok(bytes)
}

fn restore_stream_profile(mut file: fs::File, destination: &Path) -> io::Result<usize> {
    let count = u32::from_le_bytes(read_array(&mut file)?) as usize;
    if count == 0 || count > MAX_FILES {
        return Err(invalid("unsupported or empty native profile backup"));
    }
    let mut entries = Vec::with_capacity(count);
    let mut seen = HashMap::new();
    let mut settings = Vec::new();
    let file_len = file.metadata()?.len();
    for _ in 0..count {
        let path_len = u32::from_le_bytes(read_array(&mut file)?) as usize;
        let size = u64::from_le_bytes(read_array(&mut file)?);
        if path_len == 0 || path_len > MAX_PATH_BYTES || size > MAX_FILE_BYTES {
            return Err(invalid("native profile contains an oversized entry"));
        }
        let mut path = vec![0; path_len];
        file.read_exact(&mut path)?;
        let path = String::from_utf8(path)
            .map_err(|_| invalid("native profile contains a non-UTF-8 path"))?;
        validate_portable_path(&path)?;
        register_portable_path(&mut seen, &path)?;
        let digest = read_array(&mut file)?;
        let offset = file.stream_position()?;
        let end = offset.checked_add(size).filter(|end| *end <= file_len)
            .ok_or_else(|| invalid("native profile contains a truncated entry"))?;
        let entry = StreamProfileEntry { path: PathBuf::from(&path), offset, size, digest };
        if is_profile_settings_path(&entry.path) {
            if size > 64 * 1024 {
                return Err(invalid("saved multiplayer settings are oversized"));
            }
            let bytes = read_stream_entry(&mut file, &entry)?;
            settings.push((entry.path.clone(), bytes));
        }
        file.seek(SeekFrom::Start(end))?;
        entries.push(entry);
    }
    if file.stream_position()? != file_len {
        return Err(invalid("native profile backup contains trailing bytes"));
    }
    let excluded = private_profile_paths_from_backup(&settings)?;
    restore_staged_profile(destination, |staging| {
        let mut total = 0usize;
        let mut paths = Vec::new();
        for entry in entries {
            // Verify even excluded entries before publishing the profile.
            if is_excluded_profile_path(&entry.path, &excluded) {
                copy_stream_entry(&mut file, &entry, &mut io::sink())?;
                continue;
            }
            let relative = canonical_profile_settings_path(&entry.path)
                .unwrap_or_else(|| entry.path.clone());
            let size = if is_profile_settings_path(&relative) {
                let bytes = read_stream_entry(&mut file, &entry)?;
                let bytes = sanitize_multiplayer_settings(&relative, &bytes)?;
                write_profile_file(staging, &relative, &bytes)?;
                bytes.len()
            } else {
                let mut output = create_profile_file(staging, &relative)?;
                copy_stream_entry(&mut file, &entry, &mut output)?;
                output.sync_all()?;
                entry.size as usize
            };
            total = total.checked_add(size)
                .ok_or_else(|| invalid("native profile size overflow"))?;
            paths.push(relative);
        }
        if paths.is_empty() {
            return Err(invalid("native profile backup contains no portable saved data"));
        }
        Ok((total, paths))
    })
}

fn encode_profile_with_limit(root: &Path, limit: usize) -> io::Result<String> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.file_type().is_dir() {
        return Err(invalid("native profile source must be a real directory"));
    }
    let root = root.canonicalize()?;
    let (excluded, settings) = private_profile_paths(&root)?;
    let mut paths = Vec::new();
    collect_files(&root, &root, &excluded, &mut paths)?;
    paths.sort();
    if paths.len() > MAX_FILES {
        return Err(invalid("native profile contains too many files"));
    }
    if paths.is_empty() {
        return Err(invalid("native profile contains no saved data"));
    }

    let mut portable_paths = HashMap::new();
    let mut files = Vec::with_capacity(paths.len());
    let mut source_files = Vec::new();
    let mut estimated_json_bytes = br#"{"schema":1,"files":[]}"#.len();
    for relative in &paths {
        let source_path = root.join(relative);
        let metadata = fs::symlink_metadata(&source_path)?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err(invalid("native profile contains a non-regular or oversized file"));
        }
        let archive_relative = canonical_profile_settings_path(relative)
            .unwrap_or_else(|| relative.clone());
        let path = archive_relative.to_str()
            .ok_or_else(|| invalid("native profile contains a non-UTF-8 path"))?;
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        #[cfg(not(windows))]
        let path = path.to_owned();
        validate_portable_path(&path)?;
        register_portable_path(&mut portable_paths, &path)?;

        // Settings are already snapshotted and will be sanitized. Use the
        // sanitized size for preflight so removed credentials cannot cause
        // an otherwise valid portable backup to exceed the size limit.
        let sanitized_settings = if is_profile_settings_path(relative) {
            let bytes = settings.get(relative)
                .ok_or_else(|| invalid("multiplayer settings appeared during profile export"))?;
            Some(sanitize_multiplayer_settings(&archive_relative, bytes)?)
        } else {
            None
        };
        // Bound allocation before reading or base64-encoding ordinary files.
        let content_len = match &sanitized_settings {
            Some(bytes) => bytes.len(),
            None => usize::try_from(metadata.len())
                .map_err(|_| invalid("native profile file size overflow"))?,
        };
        let preflight_entry_bytes = serialized_backup_file_size(
            &path, content_len,
        )?;
        let separator_bytes = if files.is_empty() { 0 } else { 1 };
        if estimated_json_bytes.checked_add(separator_bytes)
            .and_then(|size| size.checked_add(preflight_entry_bytes))
            .is_none_or(|size| size > limit)
        {
            return Err(invalid("native profile backup exceeds its size limit"));
        }
        let contents = if let Some(bytes) = sanitized_settings {
            bytes
        } else {
            let (opened_metadata, bytes) = crate::private_file::read_bounded_regular_file_allow_empty(
                &source_path, MAX_FILE_BYTES, "native profile file",
            )?;
            if !same_profile_file_snapshot(&metadata, &opened_metadata)? ||
                bytes.len() as u64 != metadata.len() {
                return Err(invalid("native profile changed while it was being read"));
            }
            source_files.push((relative.clone(), opened_metadata));
            bytes
        };
        let entry_bytes = serialized_backup_file_size(&path, contents.len())?;
        let next_json_bytes = estimated_json_bytes.checked_add(separator_bytes)
            .and_then(|size| size.checked_add(entry_bytes))
            .ok_or_else(|| invalid("native profile backup size overflow"))?;
        if next_json_bytes > limit {
            return Err(invalid("native profile backup exceeds its size limit"));
        }
        estimated_json_bytes = next_json_bytes;
        files.push(BackupFile {
            path,
            contents: base64::engine::general_purpose::STANDARD.encode(contents),
        });
    }
    verify_profile_snapshot(&root, &excluded, &settings, &paths, source_files)?;
    let encoded = serde_json::to_string(&NativeProfileBackup { schema: 1, files })
        .map_err(io::Error::other)?;
    if encoded.len() > limit {
        return Err(invalid("native profile backup exceeds its size limit"));
    }
    Ok(encoded)
}

/// Exact serialized size of one backup file object, including its JSON
/// escaping and standard base64 expansion but excluding the array comma.
fn serialized_backup_file_size(path: &str, content_len: usize) -> io::Result<usize> {
    let encoded_path_len = serde_json::to_string(path)
        .map_err(io::Error::other)?.len();
    let base64_len = content_len.checked_add(2)
        .and_then(|size| size.checked_div(3))
        .and_then(|size| size.checked_mul(4))
        .ok_or_else(|| invalid("native profile backup size overflow"))?;
    b"{\"path\":".len()
        .checked_add(encoded_path_len)
        .and_then(|size| size.checked_add(b",\"contents\":".len()))
        .and_then(|size| size.checked_add(base64_len))
        .and_then(|size| size.checked_add(3)) // content quotes and object close
        .ok_or_else(|| invalid("native profile backup size overflow"))
}

/// Validate the full backup before creating a destination, then unpack into
/// a new private directory. Existing local progress is never overwritten.
pub fn restore_profile(contents: &str, destination: &Path) -> io::Result<usize> {
    restore_profile_with_limit(contents, destination, MAX_BACKUP_BYTES)
}

fn restore_profile_with_limit(contents: &str, destination: &Path, limit: usize) -> io::Result<usize> {
    if contents.len() > limit {
        return Err(invalid("native profile backup exceeds its size limit"));
    }
    let backup: NativeProfileBackup = serde_json::from_str(contents)
        .map_err(|error| invalid(format!("invalid native profile backup: {error}")))?;
    if backup.schema != 1 || backup.files.is_empty() || backup.files.len() > MAX_FILES {
        return Err(invalid("unsupported or empty native profile backup"));
    }

    let mut decoded = Vec::with_capacity(backup.files.len());
    let mut seen = HashMap::new();
    for file in backup.files {
        let source_relative = Path::new(&file.path);
        validate_portable_path(&file.path)
            .map_err(|_| invalid("native profile backup contains an unsafe path"))?;
        let relative = canonical_profile_settings_path(source_relative)
            .unwrap_or_else(|| source_relative.to_path_buf());
        let canonical = relative.to_str()
            .ok_or_else(|| invalid("native profile backup contains a non-UTF-8 path"))?;
        register_portable_path(&mut seen, canonical)?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(file.contents)
            .map_err(|error| invalid(format!("invalid native profile file encoding: {error}")))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid("native profile backup contains an oversized file"));
        }
        // The cloud backup is untrusted input. Export already removes local
        // credentials, but an older or modified remote record could put them
        // back into these settings. Enforce the same machine-local boundary
        // before any restored bytes are staged on disk.
        decoded.push((relative.to_path_buf(), bytes));
    }

    // Backups can come from the remote user-data store, so do not trust the
    // exporter to have omitted bearer sessions, invites, or credential files
    // named by older/modified multiplayer settings. Canonicalize and strip
    // those files before creating any destination or staging directory.
    let excluded = private_profile_paths_from_backup(&decoded)?;
    let mut sanitized = Vec::with_capacity(decoded.len());
    let mut total = 0usize;
    for (relative, bytes) in decoded {
        if is_excluded_profile_path(&relative, &excluded) { continue; }
        let bytes = if is_profile_settings_path(&relative) {
            sanitize_multiplayer_settings(&relative, &bytes)?
        } else {
            bytes
        };
        total = total.checked_add(bytes.len())
            .ok_or_else(|| invalid("native profile size overflow"))?;
        sanitized.push((relative, bytes));
    }
    if sanitized.is_empty() {
        return Err(invalid("native profile backup contains no portable saved data"));
    }
    let decoded = sanitized;

    restore_staged_profile(destination, |staging| {
        let mut paths = Vec::with_capacity(decoded.len());
        for (relative, bytes) in &decoded {
            write_profile_file(staging, relative, bytes)?;
            paths.push(relative.clone());
        }
        Ok((total, paths))
    })
}

fn write_profile_file(staging: &Path, relative: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = create_profile_file(staging, relative)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn create_profile_file(staging: &Path, relative: &Path) -> io::Result<fs::File> {
    let mut directory = staging.to_path_buf();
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
    fs::OpenOptions::new().write(true).create_new(true).open(path)
}

fn restore_staged_profile(
    destination: &Path,
    fill: impl FnOnce(&Path) -> io::Result<(usize, Vec<PathBuf>)>,
) -> io::Result<usize> {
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
    // Restrict inherited Windows ACLs before writing any profile data.
    // Unix staging is already created with mode 0700 above.
    #[cfg(windows)]
    if let Err(error) = bees_private_permissions::protect_private_directory(&staging) {
        let _ = fs::remove_dir(&staging);
        return Err(error);
    }
    let mut total = 0;
    let result = (|| {
        let (size, paths) = fill(&staging)?;
        total = size;
        #[cfg(unix)]
        {
            use std::collections::BTreeSet;
            let mut directories = BTreeSet::new();
            directories.insert(PathBuf::new());
            for relative in &paths {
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
        publish_profile_directory(&staging, destination)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result.map(|()| total)
}

/// Publish a complete profile without replacing even an empty directory
/// created by another process during restore.
#[cfg(any(target_os = "linux", windows))]
fn publish_profile_directory(staging: &Path, destination: &Path) -> io::Result<()> {
    bees_host::checkpoint_file::publish_new_entry(staging, destination)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn publish_profile_directory(_staging: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported,
        "create-only native profile publication is unavailable on this platform"))
}

/// Multiplayer invites and saved server settings contain or point at bearer
/// tokens and private TLS keys. Keep them machine-local when a profile is
/// backed up; restoring those paths onto another machine would be unusable
/// even if they did not expose the original credentials.
fn private_profile_paths(root: &Path) -> io::Result<(HashSet<PathBuf>, HashMap<PathBuf, Vec<u8>>)> {
    let mut settings = HashMap::new();
    let mut excluded = HashSet::from([
        PathBuf::from("multiplayer-session.json"),
        PathBuf::from("multiplayer-spectator-session.json"),
        PathBuf::from("multiplayer-invites"),
    ]);
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let Some(settings_path) = canonical_profile_settings_path(Path::new(&entry.file_name()))
            else { continue };
        let (_, bytes) = crate::private_file::read_bounded_regular_file_allow_empty(
            &path, 64 * 1024, "saved multiplayer settings",
        )?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(format!("saved multiplayer settings are invalid: {error}")))?;
        if !value.is_object() {
            return Err(invalid("saved multiplayer settings must be a JSON object"));
        }
        let fields: &[&str] = if settings_path == Path::new("multiplayer.json") {
            &["token_file"]
        } else {
            &["tokens_file", "tls_private_key_der"]
        };
        for field in fields {
            let Some(configured) = value.get(*field).and_then(serde_json::Value::as_str) else {
                continue;
            };
            let configured = Path::new(configured);
            let lexical = if configured.is_absolute() {
                configured.strip_prefix(root).ok().and_then(normalize_relative_path)
            } else {
                normalize_relative_path(configured)
            };
            if let Some(relative) = lexical {
                excluded.insert(relative);
            }
            let candidate = if configured.is_absolute() {
                configured.to_path_buf()
            } else {
                root.join(configured)
            };
            if let Ok(canonical) = candidate.canonicalize() {
                if let Ok(relative) = canonical.strip_prefix(root) {
                    if let Some(relative) = normalize_relative_path(relative) {
                        excluded.insert(relative);
                    }
                }
            }
        }
        settings.insert(PathBuf::from(entry.file_name()), bytes);
    }
    Ok((excluded, settings))
}

/// Root-level multiplayer settings are read case-insensitively by Windows.
/// Give those well-known files one portable archive spelling on both systems.
fn canonical_profile_settings_path(path: &Path) -> Option<PathBuf> {
    if !path.parent().is_none_or(|parent| parent.as_os_str().is_empty()) {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    ["multiplayer.json", "multiplayer-host.json"]
        .into_iter().find(|known| name.eq_ignore_ascii_case(known))
        .map(PathBuf::from)
}

fn is_profile_settings_path(path: &Path) -> bool {
    canonical_profile_settings_path(path).is_some()
}

fn private_profile_paths_from_backup(
    files: &[(PathBuf, Vec<u8>)],
) -> io::Result<HashSet<PathBuf>> {
    let mut excluded = HashSet::from([
        PathBuf::from("multiplayer-session.json"),
        PathBuf::from("multiplayer-spectator-session.json"),
        PathBuf::from("multiplayer-invites"),
    ]);
    for (path, bytes) in files {
        let Some(settings_path) = canonical_profile_settings_path(path) else { continue };
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| invalid(format!("saved multiplayer settings are invalid: {error}")))?;
        let fields: &[&str] = if settings_path == Path::new("multiplayer.json") {
            &["token_file"]
        } else {
            &["tokens_file", "tls_private_key_der"]
        };
        for field in fields {
            let Some(configured) = value.get(*field).and_then(serde_json::Value::as_str) else {
                continue;
            };
            if configured.contains(':') { continue; }
            let portable = configured.replace('\\', "/");
            if let Some(relative) = normalize_relative_path(Path::new(&portable)) {
                excluded.insert(relative);
            }
        }
    }
    Ok(excluded)
}

fn is_excluded_profile_path(path: &Path, excluded: &HashSet<PathBuf>) -> bool {
    let key = |path: &Path| path.to_string_lossy().replace('\\', "/").to_uppercase();
    let candidate = key(path);
    excluded.iter().any(|item| {
        let excluded = key(item);
        candidate == excluded || candidate.strip_prefix(&excluded)
            .is_some_and(|suffix| suffix.starts_with('/'))
    })
}

fn normalize_relative_path(path: &Path) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => relative.push(name),
            Component::CurDir => {}
            Component::ParentDir if !relative.pop() => return None,
            Component::ParentDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

/// Preserve server addresses and play roles so restored profiles keep their
/// multiplayer setup, but require credentials and TLS secrets to be provided
/// again on the destination machine.
fn sanitize_multiplayer_settings(path: &Path, contents: &[u8]) -> io::Result<Vec<u8>> {
    let mut value = serde_json::from_slice::<serde_json::Value>(contents)
        .map_err(|error| invalid(format!("saved multiplayer settings are invalid: {error}")))?;
    let object = value.as_object_mut()
        .ok_or_else(|| invalid("saved multiplayer settings must be a JSON object"))?;
    if path == Path::new("multiplayer.json") {
        if object.get("address").and_then(serde_json::Value::as_str).is_none() ||
            !matches!(object.get("side").and_then(serde_json::Value::as_i64), Some(1 | 2))
        {
            return Err(invalid("saved multiplayer join settings are incomplete"));
        }
        let spectator = object.get("spectator")
            .and_then(serde_json::Value::as_bool).unwrap_or(false);
        object.retain(|key, _| matches!(key.as_str(), "address" | "side" | "spectator"));
        object.insert("token_file".into(), serde_json::Value::String(String::new()));
        object.insert("spectator".into(), serde_json::Value::Bool(spectator));
    } else {
        if object.get("game_id").and_then(serde_json::Value::as_str).is_none() ||
            object.get("listen").and_then(serde_json::Value::as_str).is_none()
        {
            return Err(invalid("saved multiplayer host settings are incomplete"));
        }
        object.retain(|key, _| matches!(key.as_str(), "game_id" | "listen"));
        object.insert("tokens_file".into(), serde_json::Value::String(String::new()));
    }
    serde_json::to_vec_pretty(&value).map_err(io::Error::other)
}

fn collect_files(
    root: &Path, directory: &Path, excluded: &HashSet<PathBuf>, files: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let relative = entry.path().strip_prefix(root)
            .map_err(io::Error::other)?.to_path_buf();
        if is_excluded_profile_path(&relative, excluded) { continue; }
        let relative_text = relative.to_str()
            .ok_or_else(|| invalid("native profile contains a non-UTF-8 path"))?;
        #[cfg(windows)]
        let relative_text = relative_text.replace('\\', "/");
        #[cfg(windows)]
        let relative_text = relative_text.as_str();
        validate_portable_path(relative_text)?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_dir() {
            collect_files(root, &entry.path(), excluded, files)?;
        } else if metadata.file_type().is_file() {
            files.push(relative);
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
    // Bound work before component collision checks or filesystem traversal.
    if path.len() > MAX_PATH_BYTES || path.split('/').count() > MAX_PATH_COMPONENTS ||
        path.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err(invalid("native profile backup path is too long or noncanonical"));
    }
    let relative = Path::new(path);
    if relative.as_os_str().is_empty() || path.contains('\\') ||
        relative.components().any(|component| !matches!(component, Component::Normal(_))) {
        return Err(invalid("native profile backup contains an unsafe path"));
    }
    for component in relative.components() {
        let Component::Normal(name) = component else { unreachable!() };
        let name = name.to_str()
            .ok_or_else(|| invalid("native profile backup contains a non-UTF-8 path"))?;
        // Linux filesystems commonly limit one component to 255 encoded
        // bytes; Windows filesystems limit it to 255 UTF-16 code units.
        // Check both independently so a backup accepted on one platform
        // remains restorable on the other, including non-BMP filenames.
        if name.is_empty() || name.len() > 255 || name.encode_utf16().count() > 255 ||
            name.ends_with(' ') || name.ends_with('.') ||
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

/// Track every path component using a case-folded key and its original
/// spelling. Windows cannot represent two names that differ only by case;
/// rejecting those archives on both platforms keeps backups portable and
/// prevents restore from silently merging distinct Linux directories.
fn register_portable_path(
    paths: &mut HashMap<String, (String, bool)>, path: &str,
) -> io::Result<()> {
    let components = path.split('/').collect::<Vec<_>>();
    for index in 0..components.len() {
        let original = components[..=index].join("/");
        let key = original.to_uppercase();
        let is_directory = index + 1 != components.len();
        match paths.get(&key) {
            Some((existing, existing_is_directory))
                if existing != &original || !existing_is_directory || !is_directory =>
            {
                return Err(invalid("native profile contains paths that collide on Windows"));
            }
            Some(_) => {}
            None => { paths.insert(key, (original, is_directory)); }
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
