//! Apply owner-only permissions to native multiplayer credential paths.
//!
//! Unix callers create these paths with mode 0700/0600. Windows callers
//! replace inherited DACLs with protected ACLs granting access only to
//! SYSTEM and the current owner. Keep the platform-specific unsafe code in
//! this small boundary crate; gameplay and host crates forbid unsafe code.

#![deny(unsafe_op_in_unsafe_fn)]

use std::{io, path::Path};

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
