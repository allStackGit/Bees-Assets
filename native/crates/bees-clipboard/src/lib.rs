//! Read and write bounded Unicode clipboard text for native forms.
//! Keep platform FFI outside the host crate, which forbids unsafe code.

#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(target_os = "linux")]
static XLIB_THREADED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
type XErrorHandler = unsafe extern "C" fn(
    *mut x11_dl::xlib::Display, *mut x11_dl::xlib::XErrorEvent,
) -> std::ffi::c_int;
#[cfg(target_os = "linux")]
static PREVIOUS_X_ERROR_HANDLER: std::sync::OnceLock<Option<XErrorHandler>> = std::sync::OnceLock::new();
#[cfg(target_os = "linux")]
thread_local! {
    static CLIPBOARD_OWNER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_os = "linux")]
unsafe extern "C" fn clipboard_x_error(
    display: *mut x11_dl::xlib::Display, error: *mut x11_dl::xlib::XErrorEvent,
) -> std::ffi::c_int {
    // A requestor can disappear between SelectionRequest and our reply.
    // Ignore only BadWindow from clipboard property writes or replies on
    // the owner thread. Forward all other errors to the prior handler.
    if CLIPBOARD_OWNER.try_with(|owner| owner.get()).unwrap_or(false) && !error.is_null() {
        // SAFETY: Xlib supplies a valid error event to its error handler.
        let event = unsafe { &*error };
        if event.error_code == 3 && matches!(event.request_code, 18 | 25) { return 0; }
    }
    if let Some(Some(previous)) = PREVIOUS_X_ERROR_HANDLER.get() {
        // SAFETY: Forward the original Xlib callback arguments unchanged.
        return unsafe { previous(display, error) };
    }
    0
}

/// Initialize Xlib threading before the client opens its first window.
#[cfg(target_os = "linux")]
pub fn initialize() {
    XLIB_THREADED.get_or_init(|| x11_dl::xlib::Xlib::open().is_ok_and(|x| {
        // SAFETY: Called at client startup before any other Xlib operation.
        let initialized = unsafe { (x.XInitThreads)() != 0 };
        // Keep the library loaded so its threading state survives until exit.
        if initialized {
            // SAFETY: Install before any client windows are opened. Other
            // threads' errors continue to use the previous handler.
            let previous = unsafe { (x.XSetErrorHandler)(Some(clipboard_x_error)) };
            let _ = PREVIOUS_X_ERROR_HANDLER.set(previous);
            std::mem::forget(x);
        }
        initialized
    }));
}

#[cfg(not(target_os = "linux"))]
pub fn initialize() {}

#[cfg(windows)]
pub fn read_text() -> Option<String> {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(window: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(memory: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(memory: *mut c_void) -> i32;
        fn GlobalSize(memory: *mut c_void) -> usize;
    }

    // SAFETY: The clipboard owns the handle. Its bounded contents are
    // copied while locked, then the handle and clipboard are released.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 { return None; }
        let result = (|| {
            let handle = GetClipboardData(13); // CF_UNICODETEXT
            if handle.is_null() { return None; }
            let units = GlobalSize(handle) / 2;
            if units == 0 || units > 4097 { return None; }
            let data = GlobalLock(handle);
            if data.is_null() { return None; }
            let units = std::slice::from_raw_parts(data.cast::<u16>(), units);
            let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
            let text = String::from_utf16(&units[..end]).ok();
            GlobalUnlock(handle);
            text
        })();
        CloseClipboard();
        result
    }
}

#[cfg(target_os = "linux")]
pub fn read_text() -> Option<String> {
    use std::ptr;
    use std::time::{Duration, Instant};
    use x11_dl::xlib;

    let x = xlib::Xlib::open().ok()?;
    // SAFETY: All X resources belong to this separate connection and are
    // released before it closes. Property data is copied before XFree.
    // Selection events cannot consume the client's window events.
    unsafe {
        let display = (x.XOpenDisplay)(ptr::null());
        if display.is_null() { return None; }
        let window = (x.XCreateSimpleWindow)(
            display, (x.XDefaultRootWindow)(display), 0, 0, 1, 1, 0, 0, 0,
        );
        let result = (|| {
            let atom = |name: &[u8]| (x.XInternAtom)(display, name.as_ptr().cast(), 0);
            let clipboard = atom(b"CLIPBOARD\0");
            let utf8 = atom(b"UTF8_STRING\0");
            let property = atom(b"_BEES_CLIPBOARD_TEXT\0");
            (x.XConvertSelection)(display, clipboard, utf8, property, window, 0);
            (x.XFlush)(display);
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if (x.XPending)(display) == 0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                let mut event: xlib::XEvent = std::mem::zeroed();
                (x.XNextEvent)(display, &mut event);
                if event.get_type() != xlib::SelectionNotify { continue; }
                if event.selection.property != property { return None; }
                let (mut actual, mut format, mut count, mut remaining) = (0, 0, 0, 0);
                let mut data = ptr::null_mut();
                let status = (x.XGetWindowProperty)(
                    display, window, property, 0, 1024, 1, utf8,
                    &mut actual, &mut format, &mut count, &mut remaining, &mut data,
                );
                let text = if status == 0 && actual == utf8 && format == 8 &&
                    remaining == 0 && !data.is_null() && count <= 4096
                {
                    std::str::from_utf8(std::slice::from_raw_parts(data, count as usize))
                        .ok().map(str::to_owned)
                } else { None };
                if !data.is_null() { (x.XFree)(data.cast()); }
                return text;
            }
            None
        })();
        (x.XDestroyWindow)(display, window);
        (x.XCloseDisplay)(display);
        result
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn read_text() -> Option<String> { None }

/// Publish text to the system clipboard. A failed write leaves the editor's
/// selection intact so a cut cannot discard text without copying it.
#[cfg(windows)]
pub fn write_text(text: &str) -> bool {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        fn CreateWindowExW(ex: u32, class: *const u16, title: *const u16, style: u32,
            x: i32, y: i32, w: i32, h: i32, parent: *mut c_void, menu: *mut c_void,
            instance: *mut c_void, param: *mut c_void) -> *mut c_void;
        fn DestroyWindow(window: *mut c_void) -> i32;
        fn OpenClipboard(window: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, memory: *mut c_void) -> *mut c_void;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(flags: u32, size: usize) -> *mut c_void;
        fn GlobalLock(memory: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(memory: *mut c_void) -> i32;
        fn GlobalFree(memory: *mut c_void) -> *mut c_void;
    }
    if text.len() > 4096 || text.contains('\0') { return false; }
    let units = text.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let class = [83_u16, 84, 65, 84, 73, 67, 0]; // STATIC
    // SAFETY: The hidden window owns the clipboard while it is populated.
    // Ownership of movable memory transfers to Windows only on success.
    unsafe {
        let null = std::ptr::null_mut();
        let window = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0x80000000,
            0, 0, 1, 1, null, null, null, null);
        if window.is_null() { return false; }
        let memory = GlobalAlloc(0x0002, units.len() * 2);
        if memory.is_null() { DestroyWindow(window); return false; }
        let destination = GlobalLock(memory);
        if destination.is_null() {
            GlobalFree(memory); DestroyWindow(window); return false;
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), destination.cast::<u16>(), units.len());
        GlobalUnlock(memory);
        let mut transferred = false;
        if OpenClipboard(window) != 0 {
            if EmptyClipboard() != 0 {
                transferred = !SetClipboardData(13, memory).is_null();
            }
            CloseClipboard();
        }
        if !transferred { GlobalFree(memory); }
        DestroyWindow(window);
        transferred
    }
}

#[cfg(target_os = "linux")]
pub fn write_text(text: &str) -> bool {
    if XLIB_THREADED.get() != Some(&true) || text.len() > 4096 || text.contains('\0') {
        return false;
    }
    let text = text.to_owned();
    let (ready, response) = std::sync::mpsc::sync_channel(1);
    // X11 serves clipboard contents on demand. The owner must remain alive
    // until another application takes the selection.
    let worker = std::thread::Builder::new().name("bees-clipboard-owner".into())
        .spawn(move || {
            use std::ptr;
            use x11_dl::xlib;
            let Ok(x) = xlib::Xlib::open() else { let _ = ready.send(false); return; };
            CLIPBOARD_OWNER.with(|owner| owner.set(true));
            // SAFETY: This thread exclusively owns its display and window.
            // All X events and property data are handled before closing them.
            unsafe {
                let display = (x.XOpenDisplay)(ptr::null());
                if display.is_null() { let _ = ready.send(false); return; }
                let window = (x.XCreateSimpleWindow)(display, (x.XDefaultRootWindow)(display),
                    0, 0, 1, 1, 0, 0, 0);
                let atom = |name: &[u8]| (x.XInternAtom)(display, name.as_ptr().cast(), 0);
                let clipboard = atom(b"CLIPBOARD\0");
                let targets = atom(b"TARGETS\0");
                let utf8 = atom(b"UTF8_STRING\0");
                let plain = atom(b"text/plain\0");
                let plain_utf8 = atom(b"text/plain;charset=utf-8\0");
                (x.XSetSelectionOwner)(display, clipboard, window, 0);
                let owned = (x.XGetSelectionOwner)(display, clipboard) == window;
                let _ = ready.send(owned);
                if owned {
                    loop {
                        let mut event: xlib::XEvent = std::mem::zeroed();
                        (x.XNextEvent)(display, &mut event);
                        if event.get_type() == xlib::SelectionClear { break; }
                        if event.get_type() != xlib::SelectionRequest { continue; }
                        let request = event.selection_request;
                        let property = if request.property == 0 { request.target } else { request.property };
                        let mut accepted = false;
                        if request.selection == clipboard && request.target == targets {
                            let mut supported = vec![targets, utf8, plain, plain_utf8];
                            if text.is_ascii() { supported.push(31); } // XA_STRING
                            (x.XChangeProperty)(display, request.requestor, property, 4, 32,
                                xlib::PropModeReplace, supported.as_ptr().cast(), supported.len() as i32);
                            accepted = true;
                        } else if request.selection == clipboard &&
                            (request.target == utf8 || request.target == plain ||
                             request.target == plain_utf8 || (request.target == 31 && text.is_ascii())) {
                            (x.XChangeProperty)(display, request.requestor, property, request.target, 8,
                                xlib::PropModeReplace, text.as_ptr(), text.len() as i32);
                            accepted = true;
                        }
                        let mut reply: xlib::XEvent = std::mem::zeroed();
                        reply.selection = xlib::XSelectionEvent {
                            type_: xlib::SelectionNotify, serial: 0, send_event: 1, display,
                            requestor: request.requestor, selection: request.selection,
                            target: request.target, property: if accepted { property } else { 0 },
                            time: request.time,
                        };
                        (x.XSendEvent)(display, request.requestor, 0, 0, &mut reply);
                        (x.XFlush)(display);
                    }
                }
                (x.XDestroyWindow)(display, window);
                (x.XCloseDisplay)(display);
            }
        });
    worker.is_ok() && response.recv().unwrap_or(false)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn write_text(_text: &str) -> bool { false }
