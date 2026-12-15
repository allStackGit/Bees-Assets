//! Shared keyboard editing for native path and connection fields.

use std::ops::Range;

use minifb::{Key, KeyRepeat, Window};

use super::text;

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
            for ch in input.chars().filter(|ch| !ch.is_control()) {
                let selected = self.selection();
                if value.len() - selected.len() + ch.len_utf8() <= limit {
                    self.replace_selection(value, ch.encode_utf8(&mut [0; 4]));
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
            let next = if !shift && !range.is_empty() { range.start } else {
                value[..self.position].char_indices().next_back().map_or(0, |(i, _)| i)
            };
            self.move_to(next, shift);
        } else if pressed(Key::Right) {
            let next = if !shift && !range.is_empty() { range.end } else {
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
                    let previous = value[..self.position].char_indices().next_back()
                        .map_or(0, |(i, _)| i);
                    value.drain(previous..self.position);
                    self.move_to(previous, false);
                    changed = true;
                }
            } else if let Some(ch) = value[self.position..].chars().next() {
                value.drain(self.position..self.position + ch.len_utf8());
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
