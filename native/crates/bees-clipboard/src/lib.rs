//! Read bounded Unicode clipboard text for native forms.
//! Keep platform FFI outside the host crate, which forbids unsafe code.

#![deny(unsafe_op_in_unsafe_fn)]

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
