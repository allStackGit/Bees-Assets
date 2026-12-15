//! Local save-folder selection using the same input and list UI as the game.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use minifb::{Key, KeyRepeat, MouseButton, ScaleMode, Window, WindowOptions};

use super::multiplayer_menu::TypedText;
use super::text_edit::TextCursor;
use super::{BattleMenuRow, select_library_list, show_library_notice, text, virtual_window_mouse};

fn folder_children(folder: &Path) -> io::Result<Vec<(std::ffi::OsString, PathBuf)>> {
    let mut children = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| name.starts_with(".pending-")) { continue; }
        if entry.file_type()?.is_dir() {
            children.push((name, entry.path()));
        }
    }
    children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
}

pub fn choose_unity_save_folder(initial: &Path) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    // A remembered folder can disappear or become inaccessible between
    // opening the import menu and selecting it. Start at the nearest folder
    // that can actually be listed so the user can still choose another one.
    let mut opened = None;
    let mut first_error = None;
    for candidate in initial.ancestors() {
        match candidate.canonicalize().and_then(|path| {
            folder_children(&path).map(|children| (path, children))
        }) {
            Ok(result) => { opened = Some(result); break; }
            Err(error) => { if first_error.is_none() { first_error = Some(error); } }
        }
    }
    let (mut folder, mut children) = opened.ok_or_else(|| first_error.take().unwrap_or_else(||
        io::Error::new(io::ErrorKind::NotFound, "no accessible folder")))?;
    if let Some(error) = first_error {
        show_library_notice("Starting Folder Could Not Be Opened", &[
            initial.display().to_string(), error.to_string(),
        ])?;
    }
    let mut selected = 0;
    loop {
        let title = format!("Unity save folder | {}", folder.display());
        let child_names = children.iter().map(|(name, _)| name.to_string_lossy())
            .collect::<Vec<_>>();
        let mut rows = vec![
            BattleMenuRow { title: "Use this folder", status: "", unlocked: true },
            BattleMenuRow {
                title: "Parent folder", status: "", unlocked: folder.parent().is_some(),
            },
            BattleMenuRow { title: "Enter a folder path", status: "", unlocked: true },
        ];
        rows.extend(child_names.iter().map(|name| BattleMenuRow {
            title: name, status: "  [Folder]", unlocked: true,
        }));
        let next = match select_library_list(&title, &rows, &mut selected, false)? {
            None => return Ok(None),
            Some(0) => return Ok(Some(folder)),
            Some(1) => folder.parent().map(Path::to_owned),
            Some(2) => enter_folder(&folder)?,
            Some(index) => Some(children[index - 3].1.clone()),
        };
        if let Some(next) = next {
            match folder_children(&next) {
                Ok(next_children) => {
                    folder = next;
                    children = next_children;
                    selected = 0;
                }
                Err(error) => show_library_notice("Folder Could Not Be Opened", &[
                    next.display().to_string(), error.to_string(),
                ])?,
            }
        }
    }
}

fn enter_folder(current: &Path) -> Result<Option<PathBuf>, minifb::Error> {
    enter_path(current, None)
}

/// Enter a local path for a profile operation. The caller validates whether
/// the operation requires an existing file or a new destination.
pub fn enter_profile_path(current: &Path, prompt: &str) -> Result<Option<PathBuf>, minifb::Error> {
    enter_path(current, Some(prompt))
}

fn enter_path(current: &Path, prompt: Option<&str>) -> Result<Option<PathBuf>, minifb::Error> {
    const WIDTH: usize = 800;
    const HEIGHT: usize = 480;
    const TEXT: [u8; 3] = [232, 240, 250];
    const MUTED: [u8; 3] = [155, 178, 206];
    let mut window = Window::new("Bees | Local path", WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let typed = Rc::new(RefCell::new(String::new()));
    window.set_input_callback(Box::new(TypedText(Rc::clone(&typed))));
    let mut value = String::new();
    let mut cursor = TextCursor::default();
    let mut invalid_folder = false;
    let mut mouse_down = false;
    let mut dragging = None;
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(None); }
        let input = std::mem::take(&mut *typed.borrow_mut());
        if cursor.edit(&window, &mut value, &input, 4096, WIDTH - 100) {
            invalid_folder = false;
        }
        let pressed = window.get_mouse_down(MouseButton::Left);
        if pressed {
            if let Some((x, y)) = virtual_window_mouse(&window, WIDTH, HEIGHT) {
                if !mouse_down && (50.0..(WIDTH - 50) as f32).contains(&x) &&
                    (220.0..260.0).contains(&y)
                {
                    let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);
                    cursor.click_from_pointer(&value, WIDTH - 100, x - 50.0, shift);
                    dragging = Some(x);
                } else if mouse_down && dragging.is_some_and(|previous|
                    previous != x || x < 50.0 || x > (WIDTH - 50) as f32)
                {
                    cursor.place_from_pointer(&value, WIDTH - 100, x - 50.0, true);
                    dragging = Some(x);
                }
            }
        } else {
            dragging = None;
        }
        mouse_down = pressed;
        if window.is_key_pressed(Key::Enter, KeyRepeat::No) && !value.trim().is_empty() {
            let path = current.join(value.trim());
            if prompt.is_some() {
                return Ok(Some(path));
            }
            match path.canonicalize().and_then(|path| {
                if fs::metadata(&path)?.is_dir() { Ok(path) } else { Err(io::ErrorKind::NotADirectory.into()) }
            }) {
                Ok(path) => return Ok(Some(path)),
                Err(_) => invalid_folder = true,
            }
        }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 76, prompt.unwrap_or("Open a folder"), 2, TEXT);
        let current_path = current.to_string_lossy();
        text::draw_centered(&mut pixels, WIDTH, 130, text::fit_tail(&current_path, WIDTH - 100), 1, MUTED);
        cursor.draw(&mut pixels, WIDTH, 50, 230, WIDTH - 100, &value, TEXT);
        if invalid_folder {
            text::draw_centered(&mut pixels, WIDTH, 288, "Choose an existing folder", 1, TEXT);
        }
        text::draw_centered(&mut pixels, WIDTH, 390, "Ctrl+A select   Ctrl+C/X/V copy, cut, paste   Enter open   Esc cancel", 1, MUTED);
        text::draw_centered(&mut pixels, WIDTH, 412, "Ctrl+Z undo   Ctrl+Y redo", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(None)
}
