//! Optional Steam identity, play-history and Web API ticket support.
//!
//! The bundled Steamworks.NET package defines the interface version and
//! callback layout. This adapter uses Steam's manual callback dispatcher so
//! it needs no C++ callback-vtable shim or additional crate dependency.

use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const INTERFACE_VERSION: &[u8] = b"SteamUser023\0";
const CLIENT_INTERFACE_VERSION: &[u8] = b"SteamClient021\0";
const USER_STATS_INTERFACE_VERSION: &[u8] = b"STEAMUSERSTATS_INTERFACE_VERSION013\0";
const INTERFACE_VERSIONS: &[u8] =
    b"SteamClient021\0SteamUser023\0STEAMUSERSTATS_INTERFACE_VERSION013\0\0";
const PLAYTIME_STAT: &[u8] = b"total_playtime\0";
const WEB_API_IDENTITY: &[u8] = b"bees-server\0";
const GET_TICKET_CALLBACK: c_int = 168; // k_iSteamUserCallbacks + 68
const MAX_TICKET_BYTES: usize = 2560;
const INIT_ERROR_BYTES: usize = 1024;

#[derive(Debug)]
pub(crate) struct SteamIdentity {
    pub user_id: u64,
    pub ticket_hex: String,
}

#[repr(C)]
struct CallbackMessage {
    user: c_int,
    callback: c_int,
    parameter: *mut u8,
    parameter_bytes: c_int,
}

#[repr(C)]
struct WebApiTicketResponse {
    ticket_handle: u32,
    result: c_int,
    ticket_bytes: c_int,
    ticket: [u8; MAX_TICKET_BYTES],
}

type Init = unsafe extern "C" fn(*const c_char, *mut c_char) -> c_int;
type Shutdown = unsafe extern "C" fn();
type GetHandle = unsafe extern "C" fn() -> c_int;
type FindUserInterface = unsafe extern "C" fn(c_int, *const c_char) -> *mut c_void;
type CreateInterface = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type GetUserStatsInterface = unsafe extern "C" fn(
    *mut c_void, c_int, c_int, *const c_char,
) -> *mut c_void;
type GetSteamId = unsafe extern "C" fn(*mut c_void) -> u64;
type IsLoggedOn = unsafe extern "C" fn(*mut c_void) -> bool;
type GetStatInt32 = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_int) -> bool;
type GetWebApiTicket = unsafe extern "C" fn(*mut c_void, *const c_char) -> u32;
type CancelWebApiTicket = unsafe extern "C" fn(*mut c_void, u32);
type DispatchInit = unsafe extern "C" fn();
type DispatchRunFrame = unsafe extern "C" fn(c_int);
type DispatchGetNext = unsafe extern "C" fn(c_int, *mut CallbackMessage) -> bool;
type DispatchFreeLast = unsafe extern "C" fn(c_int);

struct SteamApi {
    _library: DynamicLibrary,
    shutdown: Shutdown,
    pipe: c_int,
    owner: ThreadId,
    steam_user: *mut c_void,
    steam_user_stats: *mut c_void,
    get_stat_int32: Option<GetStatInt32>,
    user_id: u64,
    ticket_handle: u32,
    get_web_api_ticket: GetWebApiTicket,
    cancel_web_api_ticket: CancelWebApiTicket,
    dispatch_run_frame: DispatchRunFrame,
    dispatch_get_next: DispatchGetNext,
    dispatch_free_last: DispatchFreeLast,
}

impl SteamApi {
    fn initialize() -> io::Result<Self> {
        let library = DynamicLibrary::open()?;
        // Resolve every required export before initializing Steam. This keeps
        // a partial SDK install from leaving a live Steam API without a pump.
        let init: Init = unsafe { library.symbol(b"SteamInternal_SteamAPI_Init\0")? };
        let shutdown: Shutdown = unsafe { library.symbol(b"SteamAPI_Shutdown\0")? };
        let get_user: GetHandle = unsafe { library.symbol(b"SteamAPI_GetHSteamUser\0")? };
        let get_pipe: GetHandle = unsafe { library.symbol(b"SteamAPI_GetHSteamPipe\0")? };
        let find_user: FindUserInterface = unsafe {
            library.symbol(b"SteamInternal_FindOrCreateUserInterface\0")?
        };
        let create_interface: Option<CreateInterface> = unsafe {
            library.symbol(b"SteamInternal_CreateInterface\0").ok()
        };
        let get_user_stats_interface: Option<GetUserStatsInterface> = unsafe {
            library.symbol(b"SteamAPI_ISteamClient_GetISteamUserStats\0").ok()
        };
        let get_stat_int32: Option<GetStatInt32> = unsafe {
            library.symbol(b"SteamAPI_ISteamUserStats_GetStatInt32\0").ok()
        };
        let get_steam_id: GetSteamId = unsafe {
            library.symbol(b"SteamAPI_ISteamUser_GetSteamID\0")?
        };
        let logged_on: IsLoggedOn = unsafe {
            library.symbol(b"SteamAPI_ISteamUser_BLoggedOn\0")?
        };
        let get_ticket: GetWebApiTicket = unsafe {
            library.symbol(b"SteamAPI_ISteamUser_GetAuthTicketForWebApi\0")?
        };
        let cancel_ticket: CancelWebApiTicket = unsafe {
            library.symbol(b"SteamAPI_ISteamUser_CancelAuthTicket\0")?
        };
        let dispatch_init: DispatchInit = unsafe {
            library.symbol(b"SteamAPI_ManualDispatch_Init\0")?
        };
        let dispatch_run_frame: DispatchRunFrame = unsafe {
            library.symbol(b"SteamAPI_ManualDispatch_RunFrame\0")?
        };
        let dispatch_get_next: DispatchGetNext = unsafe {
            library.symbol(b"SteamAPI_ManualDispatch_GetNextCallback\0")?
        };
        let dispatch_free_last: DispatchFreeLast = unsafe {
            library.symbol(b"SteamAPI_ManualDispatch_FreeLastCallback\0")?
        };

        let mut error = [0_i8; INIT_ERROR_BYTES];
        // Steam's internal initializer consumes a double-NUL-terminated
        // interface list. User stats are optional at query time, but request
        // their interface so Unity's existing play-history stat can be read.
        if unsafe { init(INTERFACE_VERSIONS.as_ptr().cast(), error.as_mut_ptr()) } != 0 {
            let detail = unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
            return Err(io::Error::other(format!("Steam initialization failed: {detail}")));
        }
        let user_handle = unsafe { get_user() };
        let pipe = unsafe { get_pipe() };
        let steam_user = unsafe { find_user(user_handle, INTERFACE_VERSION.as_ptr().cast()) };
        if user_handle == 0 || pipe == 0 || steam_user.is_null() {
            unsafe { shutdown() };
            return Err(io::Error::other("Steam user interface is unavailable"));
        }
        let steam_user_stats = match (create_interface, get_user_stats_interface) {
            (Some(create), Some(get_stats)) => {
                let client = unsafe {
                    create(CLIENT_INTERFACE_VERSION.as_ptr().cast())
                };
                if client.is_null() { std::ptr::null_mut() } else {
                    unsafe {
                        get_stats(client, user_handle, pipe,
                            USER_STATS_INTERFACE_VERSION.as_ptr().cast())
                    }
                }
            }
            _ => std::ptr::null_mut(),
        };
        unsafe { dispatch_init() };
        if !unsafe { logged_on(steam_user) } {
            unsafe { shutdown() };
            return Err(io::Error::new(io::ErrorKind::NotConnected,
                "Steam user is not logged on"));
        }
        let user_id = unsafe { get_steam_id(steam_user) };
        if user_id == 0 {
            unsafe { shutdown() };
            return Err(io::Error::other("Steam returned an empty user identity"));
        }
        Ok(Self {
            _library: library, shutdown, pipe, owner: thread::current().id(),
            steam_user, steam_user_stats, get_stat_int32, user_id,
            ticket_handle: 0, get_web_api_ticket: get_ticket,
            cancel_web_api_ticket: cancel_ticket,
            dispatch_run_frame, dispatch_get_next, dispatch_free_last,
        })
    }

    fn has_played_before(&self) -> Option<bool> {
        if thread::current().id() != self.owner { return None; }
        let Some((stats, get_stat)) =
            (!self.steam_user_stats.is_null()).then_some(self.steam_user_stats)
                .zip(self.get_stat_int32)
        else { return None; };
        let mut total_playtime = 0;
        let read = unsafe {
            get_stat(stats, PLAYTIME_STAT.as_ptr().cast(), &mut total_playtime)
        };
        read.then_some(total_playtime > 0)
    }

    fn request_ticket(&mut self) -> io::Result<String> {
        if thread::current().id() != self.owner {
            return Err(io::Error::other("Steam authentication must stay on its initializing thread"));
        }
        if self.ticket_handle != 0 {
            unsafe { (self.cancel_web_api_ticket)(self.steam_user, self.ticket_handle) };
            self.ticket_handle = 0;
        }
        self.ticket_handle = unsafe {
            (self.get_web_api_ticket)(self.steam_user, WEB_API_IDENTITY.as_ptr().cast())
        };
        if self.ticket_handle == 0 {
            return Err(io::Error::other("Steam did not issue a Web API ticket"));
        }
        match self.wait_for_ticket() {
            Ok(ticket) => Ok(ticket),
            Err(error) => {
                unsafe { (self.cancel_web_api_ticket)(self.steam_user, self.ticket_handle) };
                self.ticket_handle = 0;
                Err(error)
            }
        }
    }

    fn wait_for_ticket(&mut self) -> io::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            unsafe { (self.dispatch_run_frame)(self.pipe) };
            let mut message = CallbackMessage {
                user: 0, callback: 0, parameter: std::ptr::null_mut(),
                parameter_bytes: 0,
            };
            while unsafe { (self.dispatch_get_next)(self.pipe, &mut message) } {
                let response = if message.callback == GET_TICKET_CALLBACK &&
                    usize::try_from(message.parameter_bytes).is_ok_and(|size|
                        size >= std::mem::size_of::<WebApiTicketResponse>()) &&
                    !message.parameter.is_null()
                {
                    // Steam's callback bytes are transient and must be copied
                    // before freeing this callback from the manual dispatcher.
                    let response = unsafe {
                        std::ptr::read_unaligned(message.parameter.cast::<WebApiTicketResponse>())
                    };
                    Some(response)
                } else { None };
                unsafe { (self.dispatch_free_last)(self.pipe) };
                if let Some(response) = response {
                    if response.ticket_handle != self.ticket_handle { continue; }
                    if response.result != 1 || response.ticket_bytes <= 0 ||
                        response.ticket_bytes as usize > response.ticket.len()
                    {
                        return Err(io::Error::other(format!(
                            "Steam Web API ticket request failed (result {})", response.result,
                        )));
                    }
                    return Ok(response.ticket[..response.ticket_bytes as usize]
                        .iter().map(|byte| format!("{byte:02x}"))
                        .collect());
                }
            }
            thread::sleep(Duration::from_millis(10));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut,
            "Steam Web API ticket was not ready within eight seconds"))
    }
}

impl Drop for SteamApi {
    fn drop(&mut self) {
        if self.ticket_handle != 0 {
            unsafe { (self.cancel_web_api_ticket)(self.steam_user, self.ticket_handle) };
        }
        unsafe { (self.shutdown)() };
    }
}

static STEAM_API: OnceLock<Mutex<Option<SteamApi>>> = OnceLock::new();

// Steam's client API is thread-affine. `identity` serializes access through
// this mutex and every request checks that it runs on the initializing thread.
unsafe impl Send for SteamApi {}

/// Initialize once and keep Steam alive for the process so the issued ticket
/// remains valid while the native HiveMind client uses it.
pub(crate) fn identity() -> Option<SteamIdentity> {
    let api = STEAM_API.get_or_init(|| Mutex::new(None));
    let mut api = api.lock().ok()?;
    if api.is_none() {
        match SteamApi::initialize() {
            Ok(session) => *api = Some(session),
            Err(error) => {
                eprintln!("Steam authentication unavailable; using configured identity: {error}");
                return None;
            }
        }
    }
    let session = api.as_mut()?;
    let ticket_hex = match session.request_ticket() {
        Ok(ticket) => ticket,
        Err(error) => {
            eprintln!("Steam authentication ticket unavailable; using configured identity: {error}");
            return None;
        }
    };
    Some(SteamIdentity { user_id: session.user_id, ticket_hex })
}

/// Read the same Steam statistic used by the original Unity startup flow.
/// Missing Steam, an unavailable stats interface, or an unset stat leaves
/// the local first-run decision unchanged.
pub(crate) fn has_played_before() -> Option<bool> {
    let api = STEAM_API.get_or_init(|| Mutex::new(None));
    let mut api = api.lock().ok()?;
    if api.is_none() {
        match SteamApi::initialize() {
            Ok(session) => *api = Some(session),
            Err(error) => {
                eprintln!("Steam play history unavailable; using local profile: {error}");
                return None;
            }
        }
    }
    api.as_ref()?.has_played_before()
}

struct DynamicLibrary(*mut c_void);

impl DynamicLibrary {
    fn open() -> io::Result<Self> {
        let mut candidates = Vec::new();
        if let Some(path) = std::env::var_os("BEES_NATIVE_STEAM_API") {
            return Self::open_path(Path::new(&path).as_os_str());
        }
        let filename = library_filename();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() { candidates.push(parent.join(&filename)); }
        }
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../");
        candidates.push(repo.join("com.rlabrecque.steamworks.net/Plugins").join(&filename));
        #[cfg(target_os = "macos")]
        candidates.push(repo.join(
            "com.rlabrecque.steamworks.net/Plugins/steam_api.bundle/Contents/MacOS/libsteam_api.dylib",
        ));
        for path in candidates {
            if path.is_file() {
                if let Ok(library) = Self::open_path(path.as_os_str()) { return Ok(library); }
            }
        }
        // Also permit normal platform loader paths for packaged installations.
        Self::open_path(OsStr::new(&filename))
    }

    fn open_path(path: &OsStr) -> io::Result<Self> {
        platform::open(path).map(Self)
    }

    unsafe fn symbol<T: Copy>(&self, name: &'static [u8]) -> io::Result<T> {
        debug_assert_eq!(name.last(), Some(&0));
        let pointer = platform::symbol(self.0, name.as_ptr().cast())?;
        if std::mem::size_of::<T>() != std::mem::size_of_val(&pointer) {
            return Err(io::Error::other("Steam API function pointer has an unexpected size"));
        }
        Ok(std::mem::transmute_copy(&pointer))
    }
}

impl Drop for DynamicLibrary {
    fn drop(&mut self) { unsafe { platform::close(self.0) } }
}

#[cfg(windows)]
fn library_filename() -> String {
    if cfg!(target_pointer_width = "64") { "steam_api64.dll" } else { "steam_api.dll" }.into()
}

#[cfg(target_os = "linux")]
fn library_filename() -> String { "libsteam_api.so".into() }

#[cfg(target_os = "macos")]
fn library_filename() -> String { "libsteam_api.dylib".into() }

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }
    pub fn open(path: &OsStr) -> io::Result<*mut c_void> {
        let path: Vec<u16> = path.encode_wide().chain(Some(0)).collect();
        let handle = unsafe { LoadLibraryW(path.as_ptr()) };
        if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(handle) }
    }
    pub fn symbol(module: *mut c_void, name: *const c_char) -> io::Result<*mut c_void> {
        let address = unsafe { GetProcAddress(module, name) };
        if address.is_null() { Err(io::Error::last_os_error()) } else { Ok(address) }
    }
    pub unsafe fn close(module: *mut c_void) { let _ = FreeLibrary(module); }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    #[cfg(target_os = "linux")]
    #[link(name = "dl")]
    extern "C" {
        fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }
    #[cfg(target_os = "macos")]
    extern "C" {
        fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
        fn dlerror() -> *const c_char;
    }
    const RTLD_NOW: c_int = 2;
    fn last_error() -> io::Error {
        let error = unsafe { dlerror() };
        if error.is_null() { io::Error::other("dynamic loader failed") }
        else { io::Error::other(unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned()) }
    }
    pub fn open(path: &OsStr) -> io::Result<*mut c_void> {
        let path = CString::new(path.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Steam library path contains NUL"))?;
        let handle = unsafe { dlopen(path.as_ptr(), RTLD_NOW) };
        if handle.is_null() { Err(last_error()) } else { Ok(handle) }
    }
    pub fn symbol(module: *mut c_void, name: *const c_char) -> io::Result<*mut c_void> {
        let address = unsafe { dlsym(module, name) };
        if address.is_null() { Err(last_error()) } else { Ok(address) }
    }
    pub unsafe fn close(module: *mut c_void) { let _ = dlclose(module); }
}
