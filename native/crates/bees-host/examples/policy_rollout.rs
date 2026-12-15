#![recursion_limit = "1024"]

#[path = "../src/launch.rs"]
mod launch;
#[path = "../src/private_file.rs"]
mod private_file;

#[cfg(target_os = "linux")]
fn bind_rollout_parent() -> std::io::Result<()> {
    use std::ffi::{c_int, c_ulong};

    let Some(expected) = std::env::var_os("BEES_NATIVE_ROLLOUT_PARENT_PID") else {
        return Ok(());
    };
    let expected: c_int = expected.to_str().and_then(|value| value.parse().ok())
        .filter(|&pid| pid > 0)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput,
            "invalid native rollout parent identity"))?;
    unsafe extern "C" {
        fn prctl(option: c_int, ...) -> c_int;
        fn getppid() -> c_int;
    }
    const PR_SET_PDEATHSIG: c_int = 1;
    const SIGTERM: c_ulong = 15;
    // PR_SET_PDEATHSIG must precede the parent check to close the race
    // where the supervisor exits just before this process registers.
    let result = unsafe { prctl(PR_SET_PDEATHSIG, SIGTERM, 0 as c_ulong, 0 as c_ulong, 0 as c_ulong) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { getppid() } != expected {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound,
            "native rollout supervisor has exited"));
    }
    std::env::remove_var("BEES_NATIVE_ROLLOUT_PARENT_PID");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().nth(1).as_deref() ==
        Some(std::ffi::OsStr::new("--native-source-runtime-sha256"))
    {
        println!("{}", env!("BEES_NATIVE_SOURCE_RUNTIME_SHA256"));
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    bind_rollout_parent()?;
    launch::run()
}
