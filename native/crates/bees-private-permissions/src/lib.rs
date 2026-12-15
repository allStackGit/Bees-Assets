//! Apply owner-only permissions to native multiplayer credential paths.
//!
//! Unix callers create these paths with mode 0700/0600. Windows callers
//! replace inherited DACLs with protected ACLs granting access only to
//! SYSTEM and the current owner. Keep the platform-specific unsafe code in
//! this small boundary crate; gameplay and host crates forbid unsafe code.

#![deny(unsafe_op_in_unsafe_fn)]

use std::{io, path::Path};

/// Publish a completed entry without replacing an existing destination.
#[cfg(target_os = "linux")]
pub fn publish_new_entry(source: &Path, target: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;

    let path = |value: &Path| CString::new(value.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL"));
    let source_path = path(source)?;
    let target_path = path(target)?;
    // SAFETY: the C strings remain valid for the duration of the syscall.
    let result = unsafe {
        libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, source_path.as_ptr(),
            libc::AT_FDCWD, target_path.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if result == 0 { return Ok(()); }
    let error = io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)) &&
        fs::symlink_metadata(source)?.file_type().is_file()
    {
        return fs::hard_link(source, target);
    }
    Err(error)
}

/// Move a file with explicit Windows replacement and write-through flags.
#[cfg(windows)]
pub fn move_file_windows(source: &Path, target: &Path, flags: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide_path = |path: &Path| -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL"));
        }
        wide.push(0);
        Ok(wide)
    };
    let source = wide_path(source)?;
    let target = wide_path(target)?;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    // SAFETY: both paths are valid null-terminated buffers during the call.
    let moved = unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), flags) };
    if moved != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Protect an existing private credential file from inherited Windows ACLs.
pub fn protect_private_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    { protect(path, false) }
    #[cfg(not(windows))]
    { let _ = path; Ok(()) }
}

/// Protect an existing private credential directory and its children.
pub fn protect_private_directory(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    { protect(path, true) }
    #[cfg(not(windows))]
    { let _ = path; Ok(()) }
}

/// Compare a path's current filesystem identity with an already-open file.
/// Windows `Metadata` does not expose the volume/file ID on all supported
/// toolchains, so keep the handle query in this crate's unsafe boundary.
#[cfg(windows)]
pub fn same_file_identity(path: &Path, file: &std::fs::File) -> io::Result<bool> {
    use std::{
        ffi::c_void,
        os::windows::{ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
        ptr,
    };

    #[repr(C)]
    #[derive(Default)]
    struct FileTime { low: u32, high: u32 }

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileInformationByHandle(
            file: *mut c_void,
            information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    fn information(handle: *mut c_void) -> io::Result<ByHandleFileInformation> {
        let mut result = ByHandleFileInformation::default();
        // SAFETY: `handle` is a live Windows file handle and `result` points
        // to a correctly sized, writable BY_HANDLE_FILE_INFORMATION value.
        let succeeded = unsafe { GetFileInformationByHandle(handle, &mut result) };
        if succeeded == 0 { Err(io::Error::last_os_error()) } else { Ok(result) }
    }

    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const SHARE_READ_WRITE_DELETE: u32 = 0x1 | 0x2 | 0x4;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    // SAFETY: `name` is null-terminated UTF-16 and all other arguments are
    // valid CreateFileW values. Opening the reparse point itself ensures the
    // comparison observes a swapped link instead of following its target.
    let handle = unsafe {
        CreateFileW(name.as_ptr(), FILE_READ_ATTRIBUTES, SHARE_READ_WRITE_DELETE,
            ptr::null_mut(), OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut())
    };
    if handle == (-1_isize) as *mut c_void {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a valid owned handle, transferred exactly
    // once to OwnedHandle for deterministic closure on every return path.
    let path_handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let before = information(path_handle.as_raw_handle() as *mut c_void)?;
    let opened = information(file.as_raw_handle() as *mut c_void)?;
    let identity = |value: &ByHandleFileInformation| (
        value.volume_serial_number, value.file_index_high, value.file_index_low,
    );
    Ok(identity(&before) == identity(&opened))
}

#[cfg(windows)]
fn protect(path: &Path, directory: bool) -> io::Result<()> {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};

    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let sddl = if directory {
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;OW)"
    } else {
        "D:P(A;;FA;;;SY)(A;;FA;;;OW)"
    };
    let wide_sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut descriptor: *mut c_void = ptr::null_mut();

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            value: *const u16,
            revision: u32,
            descriptor: *mut *mut c_void,
            size: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(
            path: *const u16,
            information: u32,
            descriptor: *const c_void,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    // SAFETY: the SDDL input is null-terminated UTF-16, and the converter
    // initializes descriptor to a Windows-owned allocation on success.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut(),
        )
    };
    if converted == 0 { return Err(io::Error::last_os_error()); }

    // DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION.
    // SAFETY: path is null-terminated UTF-16 and descriptor came from the
    // Windows SDDL converter above; LocalFree releases it below.
    let applied = unsafe {
        SetFileSecurityW(wide_path.as_ptr(), 0x0000_0004 | 0x8000_0000, descriptor)
    };
    let result = if applied == 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    // SAFETY: descriptor is the allocation returned by the SDDL converter.
    unsafe { LocalFree(descriptor); }
    result
}
