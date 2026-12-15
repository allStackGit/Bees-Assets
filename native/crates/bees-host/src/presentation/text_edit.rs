//! Shared keyboard editing for native path and connection fields.

use std::ops::Range;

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

#[derive(Clone, Copy, Default)]
pub(super) struct TextCursor {
    position: usize,
    anchor: Option<usize>,
}

impl TextCursor {
    pub(super) fn at_end(value: &str) -> Self {
        Self { position: value.len(), anchor: None }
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

    /// Apply text input and navigation while retaining UTF-8 boundaries.
    pub(super) fn edit(&mut self, window: &Window, value: &mut String,
                       typed: &str, limit: usize) -> bool {
        // AltGr can be reported as Ctrl+RightAlt on Windows keyboards.
        let control = (window.is_key_down(Key::LeftCtrl) || window.is_key_down(Key::RightCtrl))
            && !window.is_key_down(Key::RightAlt);
        let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);
        let pressed = |key| window.is_key_pressed(key, KeyRepeat::Yes);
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
        changed
    }

    pub(super) fn draw(&self, pixels: &mut [u32], stride: usize, x: usize, top: usize,
                       width: usize, value: &str, color: [u8; 3]) {
        let trailing_width = text::width(&value[self.position..], 1).min(width / 2);
        let before = text::fit_tail(&value[..self.position], width - trailing_width);
        let after = text::fit(&value[self.position..], width - text::width(before, 1));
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
