//! Local save-folder selection using the same input and list UI as the game.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use minifb::{Key, KeyRepeat, ScaleMode, Window, WindowOptions};

use super::multiplayer_menu::TypedText;
use super::{BattleMenuRow, select_library_list, show_library_notice, text};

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
    const WIDTH: usize = 800;
    const HEIGHT: usize = 480;
    const TEXT: [u8; 3] = [232, 240, 250];
    const MUTED: [u8; 3] = [155, 178, 206];
    let mut window = Window::new("Bees | Unity save folder", WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let typed = Rc::new(RefCell::new(String::new()));
    window.set_input_callback(Box::new(TypedText(Rc::clone(&typed))));
    let mut value = String::new();
    // Byte offsets always remain on UTF-8 character boundaries.
    let mut cursor = 0;
    let mut invalid_folder = false;
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(None); }
        for character in typed.borrow_mut().drain(..) {
            if value.len() + character.len_utf8() <= 4096 {
                value.insert(cursor, character);
                cursor += character.len_utf8();
            }
            invalid_folder = false;
        }
        for key in window.get_keys_pressed(KeyRepeat::Yes) {
            match key {
                Key::Home => cursor = 0,
                Key::End => cursor = value.len(),
                Key::Left => {
                    cursor = value[..cursor].char_indices().next_back()
                        .map_or(0, |(index, _)| index);
                }
                Key::Right => {
                    if let Some(character) = value[cursor..].chars().next() {
                        cursor += character.len_utf8();
                    }
                }
                Key::Backspace if cursor > 0 => {
                    let previous = value[..cursor].char_indices().next_back()
                        .map_or(0, |(index, _)| index);
                    value.drain(previous..cursor);
                    cursor = previous;
                    invalid_folder = false;
                }
                Key::Delete if cursor < value.len() => {
                    let next = cursor + value[cursor..].chars().next()
                        .expect("cursor is on a character boundary").len_utf8();
                    value.drain(cursor..next);
                    invalid_folder = false;
                }
                Key::Enter if !value.trim().is_empty() => {
                    let path = current.join(value.trim());
                    match path.canonicalize().and_then(|path| {
                        if fs::metadata(&path)?.is_dir() { Ok(path) } else { Err(io::ErrorKind::NotADirectory.into()) }
                    }) {
                        Ok(path) => return Ok(Some(path)),
                        Err(_) => invalid_folder = true,
                    }
                }
                _ => {}
            }
        }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 76, "Open a folder", 2, TEXT);
        let current_path = current.to_string_lossy();
        text::draw_centered(&mut pixels, WIDTH, 130, text::fit_tail(&current_path, WIDTH - 100), 1, MUTED);
        let before = text::fit_tail(&value[..cursor], WIDTH - 100);
        let remaining = (WIDTH - 100).saturating_sub(text::width(before, 1));
        let after = text::fit(&value[cursor..], remaining);
        text::draw_at(&mut pixels, WIDTH, 50, 230, before, 1, TEXT);
        let caret_x = 50 + text::width(before, 1);
        text::draw_at(&mut pixels, WIDTH, caret_x, 230, after, 1, TEXT);
        for y in 230..230 + text::HEIGHT {
            pixels[y * WIDTH + caret_x] = 0xe8f0fa;
        }
        if invalid_folder {
            text::draw_centered(&mut pixels, WIDTH, 288, "Choose an existing folder", 1, TEXT);
        }
        text::draw_centered(&mut pixels, WIDTH, 390, "Enter: open   Esc: cancel", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(None)
}
