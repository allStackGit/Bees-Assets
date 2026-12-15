//! Bounded identity-checked reads for files that must not follow a swapped link.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

pub(crate) fn read_bounded_regular_file(
    path: &Path, max_bytes: u64, label: &str,
) -> io::Result<(fs::Metadata, Vec<u8>)> {
    read_bounded_regular_file_with_empty(path, max_bytes, label, false)
}

pub(crate) fn read_bounded_regular_file_allow_empty(
    path: &Path, max_bytes: u64, label: &str,
) -> io::Result<(fs::Metadata, Vec<u8>)> {
    read_bounded_regular_file_with_empty(path, max_bytes, label, true)
}

fn read_bounded_regular_file_with_empty(
    path: &Path, max_bytes: u64, label: &str, allow_empty: bool,
) -> io::Result<(fs::Metadata, Vec<u8>)> {
    let (mut file, opened) = open_bounded_regular_file(path, max_bytes, label, allow_empty)?;
    let capacity = usize::try_from(opened.len()).map_err(|_|
        io::Error::new(io::ErrorKind::InvalidInput, format!("{label} is too large")))?;
    let mut contents = Vec::with_capacity(capacity);
    file.by_ref().take(max_bytes.saturating_add(1)).read_to_end(&mut contents)?;
    let finished = file.metadata()?;
    let mut unchanged = finished.len() == opened.len() &&
        finished.modified()? == opened.modified()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        unchanged &= finished.dev() == opened.dev() && finished.ino() == opened.ino() &&
            finished.ctime() == opened.ctime() && finished.ctime_nsec() == opened.ctime_nsec();
    }
    if !unchanged || contents.len() as u64 != opened.len() || contents.len() as u64 > max_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("{label} changed while reading")));
    }
    Ok((opened, contents))
}

pub(crate) fn open_bounded_regular_file(
    path: &Path, max_bytes: u64, label: &str, allow_empty: bool,
) -> io::Result<(fs::File, fs::Metadata)> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() ||
        (!allow_empty && metadata.len() == 0) || metadata.len() > max_bytes
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("{label} must be a bounded regular file")));
    }

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path swapped for a symlink or FIFO after symlink_metadata must
        // neither redirect the read nor block the host on open.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Open a reparse point itself instead of following a link swapped in
        // after symlink_metadata inspected the path. Share only reads so a
        // writer or replacement cannot change the bounded snapshot while it
        // is being copied; concurrent readers remain unaffected.
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.file_type().is_symlink() ||
        opened.len() != metadata.len() || opened.len() > max_bytes
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("{label} changed while opening")));
    }
    #[cfg(windows)]
    if !bees_private_permissions::same_file_identity(path, &file)? {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            format!("{label} changed while opening")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput,
                format!("{label} changed while opening")));
        }
    }

    Ok((file, opened))
}
