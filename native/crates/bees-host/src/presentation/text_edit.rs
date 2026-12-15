//! Shared keyboard editing for native path and connection fields.

use std::ops::Range;
use std::time::{Duration, Instant};

use minifb::{Key, KeyRepeat, Window};

use super::text;

fn word_class(character: char) -> u8 {
    if character.is_whitespace() { 0 }
    else if character.is_alphanumeric() || character == '_' { 1 }
    else { 2 }
}

fn previous_word(value: &str, position: usize) -> usize {
    let mut characters = value[..position].char_indices().rev().peekable();
    while characters.peek().is_some_and(|(_, ch)| word_class(*ch) == 0) {
        characters.next();
    }
    let Some((mut start, ch)) = characters.next() else { return 0; };
    let class = word_class(ch);
    while let Some(&(index, ch)) = characters.peek() {
        if word_class(ch) != class { break; }
        start = index;
        characters.next();
    }
    start
}

fn next_word(value: &str, position: usize) -> usize {
    let mut characters = value[position..].char_indices().peekable();
    let Some(&(_, ch)) = characters.peek() else { return value.len(); };
    let class = word_class(ch);
    while characters.peek().is_some_and(|(_, ch)| word_class(*ch) == class) {
        characters.next();
    }
    while characters.peek().is_some_and(|(_, ch)| word_class(*ch) == 0) {
        characters.next();
    }
    characters.peek().map_or(value.len(), |(index, _)| position + index)
}

#[derive(Clone)]
struct EditSnapshot {
    value: String,
    position: usize,
    anchor: Option<usize>,
}

#[derive(Default)]
pub(super) struct TextCursor {
    position: usize,
    view_start: usize,
    anchor: Option<usize>,
    undo: Vec<EditSnapshot>,
    redo: Vec<EditSnapshot>,
    typing: Option<(Instant, usize)>,
    last_click: Option<(Instant, f32)>,
}

impl TextCursor {
    pub(super) fn at_end(value: &str) -> Self {
        Self { position: value.len(), ..Self::default() }
    }

    fn snapshot(&self, value: &str) -> EditSnapshot {
        EditSnapshot { value: value.to_owned(), position: self.position, anchor: self.anchor }
    }

    fn restore(&mut self, value: &mut String, snapshot: EditSnapshot) {
        *value = snapshot.value;
        self.position = snapshot.position;
        self.anchor = snapshot.anchor;
        self.typing = None;
    }

    fn undo_or_redo(&mut self, value: &mut String, redo: bool) -> bool {
        let previous = if redo { self.redo.pop() } else { self.undo.pop() };
        let Some(previous) = previous else { return false; };
        let current = self.snapshot(value);
        if redo { self.undo.push(current); } else { self.redo.push(current); }
        self.restore(value, previous);
        true
    }

    fn selection(&self) -> Range<usize> {
        let anchor = self.anchor.unwrap_or(self.position);
        anchor.min(self.position)..anchor.max(self.position)
    }

    fn move_to(&mut self, position: usize, extend: bool) {
        if extend {
            self.anchor.get_or_insert(self.position);
        } else {
            self.anchor = None;
        }
        self.position = position;
    }

    fn replace_selection(&mut self, value: &mut String, replacement: &str) {
        let range = self.selection();
        self.position = range.start + replacement.len();
        value.replace_range(range, replacement);
        self.anchor = None;
    }

    fn visible_parts<'a>(&self, value: &'a str, width: usize) -> (&'a str, &'a str) {
        let start = if self.view_start <= self.position && value.is_char_boundary(self.view_start) {
            self.view_start
        } else { 0 };
        let before = text::fit_tail(&value[start..self.position], width.saturating_sub(1));
        let after = text::fit(&value[self.position..], width.saturating_sub(text::width(before, 1)));
        (before, after)
    }

    fn update_view(&mut self, value: &str, width: usize) {
        let (before, _) = self.visible_parts(value, width);
        self.view_start = self.position - before.len();
    }

    /// Place the caret using the same visible glyphs and scrolling as drawing.
    /// Extending preserves the initial selection anchor during a drag.
    pub(super) fn place_from_pointer(&mut self, value: &str, width: usize, x: f32, extend: bool) {
        let (before, after) = self.visible_parts(value, width);
        let start = self.position - before.len();
        let end = self.position + after.len();
        let mut position = end;
        let mut advance = 0usize;
        for (offset, ch) in value[start..end].char_indices() {
            let mut encoded = [0; 4];
            let glyph_width = text::width(ch.encode_utf8(&mut encoded), 1);
            if x < advance as f32 + glyph_width as f32 * 0.5 {
                position = start + offset;
                break;
            }
            advance += glyph_width;
        }
        if extend && x < 0.0 && start > 0 {
            position = value[..start].char_indices().next_back().map_or(0, |(i, _)| i);
        } else if extend && x > width as f32 && end < value.len() {
            position = end + value[end..].chars().next().map_or(0, char::len_utf8);
        }
        self.move_to(position, extend);
        self.view_start = start;
        self.update_view(value, width);
        self.typing = None;
    }

    pub(super) fn click_from_pointer(&mut self, value: &str, width: usize, x: f32, shift: bool) {
        let now = Instant::now();
        let double_click = !shift && self.last_click.is_some_and(|(time, previous_x)|
            now.duration_since(time) <= Duration::from_millis(400) && (x - previous_x).abs() <= 4.0);
        self.place_from_pointer(value, width, x, shift);
        if double_click && !value.is_empty() {
            let at = if self.position == value.len() {
                value.char_indices().next_back().map_or(0, |(i, _)| i)
            } else { self.position };
            let class = word_class(value[at..].chars().next().unwrap());
            let mut start = at;
            while let Some((index, ch)) = value[..start].char_indices().next_back() {
                if word_class(ch) != class { break; }
                start = index;
            }
            let mut end = at;
            for ch in value[at..].chars() {
                if word_class(ch) != class { break; }
                end += ch.len_utf8();
            }
            self.anchor = Some(start);
            self.position = end;
            self.update_view(value, width);
            self.last_click = None;
        } else {
            self.last_click = Some((now, x));
        }
    }

    /// Apply text input and navigation while retaining UTF-8 boundaries.
    pub(super) fn edit(&mut self, window: &Window, value: &mut String,
                       typed: &str, limit: usize, width: usize) -> bool {
        let changed = self.edit_inner(window, value, typed, limit);
        self.update_view(value, width);
        changed
    }

    fn edit_inner(&mut self, window: &Window, value: &mut String,
                  typed: &str, limit: usize) -> bool {
        // AltGr can be reported as Ctrl+RightAlt on Windows keyboards.
        let control = (window.is_key_down(Key::LeftCtrl) || window.is_key_down(Key::RightCtrl))
            && !window.is_key_down(Key::RightAlt);
        let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);
        if control && window.is_key_pressed(Key::Z, KeyRepeat::No) {
            return self.undo_or_redo(value, shift);
        }
        if control && window.is_key_pressed(Key::Y, KeyRepeat::No) {
            return self.undo_or_redo(value, true);
        }
        let pressed = |key| window.is_key_pressed(key, KeyRepeat::Yes);
        let may_edit = !typed.is_empty() ||
            (control && (window.is_key_pressed(Key::X, KeyRepeat::No) ||
                window.is_key_pressed(Key::V, KeyRepeat::No))) ||
            pressed(Key::Backspace) || window.is_key_pressed(Key::Delete, KeyRepeat::No);
        let before = may_edit.then(|| self.snapshot(value));
        let cursor_before = (self.position, self.anchor);
        let plain_typing = !control && !typed.is_empty() && self.selection().is_empty() &&
            !pressed(Key::Backspace) && !window.is_key_pressed(Key::Delete, KeyRepeat::No);
        let mut changed = false;
        if control && window.is_key_pressed(Key::A, KeyRepeat::No) {
            self.anchor = Some(0);
            self.position = value.len();
        } else if control && (window.is_key_pressed(Key::C, KeyRepeat::No) ||
            window.is_key_pressed(Key::X, KeyRepeat::No))
        {
            let range = self.selection();
            if !range.is_empty() && bees_clipboard::write_text(&value[range]) &&
                window.is_key_pressed(Key::X, KeyRepeat::No)
            {
                self.replace_selection(value, "");
                changed = true;
            }
        } else {
            let pasted = if control && window.is_key_pressed(Key::V, KeyRepeat::No) {
                bees_clipboard::read_text()
            } else { None };
            let input = if control { pasted.as_deref().unwrap_or("") } else { typed };
            if !input.is_empty() {
                let available = limit.saturating_sub(value.len() - self.selection().len());
                let mut replacement = String::new();
                for ch in input.chars().filter(|ch| !ch.is_control()) {
                    if replacement.len() + ch.len_utf8() <= available {
                        replacement.push(ch);
                    }
                }
                if !replacement.is_empty() {
                    self.replace_selection(value, &replacement);
                    changed = true;
                }
            }
        }
        let range = self.selection();
        if window.is_key_pressed(Key::Home, KeyRepeat::No) {
            self.move_to(0, shift);
        } else if window.is_key_pressed(Key::End, KeyRepeat::No) {
            self.move_to(value.len(), shift);
        } else if pressed(Key::Left) {
            let next = if control { previous_word(value, self.position) }
            else if !shift && !range.is_empty() { range.start } else {
                value[..self.position].char_indices().next_back().map_or(0, |(i, _)| i)
            };
            self.move_to(next, shift);
        } else if pressed(Key::Right) {
            let next = if control { next_word(value, self.position) }
            else if !shift && !range.is_empty() { range.end } else {
                self.position + value[self.position..].chars().next().map_or(0, char::len_utf8)
            };
            self.move_to(next, shift);
        }
        let backspace = pressed(Key::Backspace);
        if backspace || window.is_key_pressed(Key::Delete, KeyRepeat::No) {
            let range = self.selection();
            if !range.is_empty() {
                self.replace_selection(value, "");
                changed = true;
            } else if backspace {
                if self.position > 0 {
                    let previous = if control { previous_word(value, self.position) } else {
                        value[..self.position].char_indices().next_back()
                            .map_or(0, |(i, _)| i)
                    };
                    value.drain(previous..self.position);
                    self.move_to(previous, false);
                    changed = true;
                }
            } else if let Some(ch) = value[self.position..].chars().next() {
                let end = if control { next_word(value, self.position) }
                    else { self.position + ch.len_utf8() };
                value.drain(self.position..end);
                self.anchor = None;
                changed = true;
            }
        }
        if changed {
            self.last_click = None;
            let now = Instant::now();
            let continued = plain_typing && self.typing.is_some_and(|(time, position)|
                position == cursor_before.0 && now.duration_since(time) < Duration::from_millis(600));
            if !continued {
                if let Some(before) = before {
                    if self.undo.len() == 64 { self.undo.remove(0); }
                    self.undo.push(before);
                }
            }
            self.redo.clear();
            self.typing = plain_typing.then_some((now, self.position));
        } else if cursor_before != (self.position, self.anchor) {
            self.typing = None;
        }
        changed
    }

    pub(super) fn draw_unfocused(&self, pixels: &mut [u32], stride: usize, x: usize, top: usize,
                                 width: usize, value: &str, color: [u8; 3]) {
        let (before, after) = self.visible_parts(value, width);
        text::draw_at(pixels, stride, x, top, before, 1, color);
        text::draw_at(pixels, stride, x + text::width(before, 1), top, after, 1, color);
    }

    pub(super) fn draw(&self, pixels: &mut [u32], stride: usize, x: usize, top: usize,
                       width: usize, value: &str, color: [u8; 3]) {
        let (before, after) = self.visible_parts(value, width);
        let start = self.position - before.len();
        let end = self.position + after.len();
        let selected = self.selection();
        let left = selected.start.max(start);
        let right = selected.end.min(end);
        if left < right {
            let x0 = x + text::width(&value[start..left], 1);
            let x1 = x + text::width(&value[start..right], 1);
            for y in top..top + text::HEIGHT {
                pixels[y * stride + x0..y * stride + x1].fill(0x456b98);
            }
        }
        text::draw_at(pixels, stride, x, top, before, 1, color);
        let caret_x = x + text::width(before, 1);
        text::draw_at(pixels, stride, caret_x, top, after, 1, color);
        for y in top..top + text::HEIGHT {
            pixels[y * stride + caret_x] = 0xe8f0fa;
        }
    }
}
