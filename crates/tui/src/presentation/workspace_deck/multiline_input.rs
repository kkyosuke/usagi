//! Shared, byte-bounded Body field for the Memory and prompt snippet editors.

use super::Key;
use crate::presentation::theme::Role;
use crate::presentation::widgets::{modal, windowed_block_caret};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};
use usagi_core::domain::presentation_text::{
    presentation_character_is_safe, sanitize_presentation_line,
};

/// Budget the normalized UTF-8, stopping as soon as the whole edit cannot fit.
/// Never return a partial paste, even if its prefix ends on a grapheme boundary.
fn sanitize_bounded(text: &str, remaining: usize) -> Option<String> {
    let mut clean = String::with_capacity(text.len().min(remaining));
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let ch = match ch {
            '\r' => {
                chars.next_if_eq(&'\n');
                '\n'
            }
            '\n' | '\t' => ch,
            _ if presentation_character_is_safe(ch) => ch,
            _ => continue,
        };
        if clean.len() + ch.len_utf8() > remaining {
            return None;
        }
        clean.push(ch);
    }
    Some(clean)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct BodyInput<const MAX_BYTES: usize> {
    value: String,
    cursor: usize,
    rejected: bool,
}

impl<const MAX_BYTES: usize> BodyInput<MAX_BYTES> {
    pub(super) fn new(value: &str) -> Self {
        let mut input = Self::default();
        input.insert_text(value);
        input
    }

    pub(super) fn value(&self) -> &str {
        &self.value
    }

    /// Keep every save path blocked until the user makes a successful body edit.
    pub(super) fn checked_value(&self) -> Result<&str, String> {
        if self.rejected {
            return Err(format!(
                "Body input rejected (max {MAX_BYTES} bytes). Shorten and retry."
            ));
        }
        Ok(self.value())
    }

    /// Inserting a ZWJ or removing a newline can join adjacent graphemes.
    /// Ask for context at the splice, without scanning earlier lines.
    fn snap_cursor(&mut self) {
        let mut cursor = GraphemeCursor::new(self.cursor, self.value.len(), true);
        if !cursor.is_boundary(&self.value, 0).expect("complete buffer") {
            self.cursor = cursor
                .next_boundary(&self.value, 0)
                .expect("complete buffer")
                .expect("cursor inside a grapheme");
        }
    }

    fn insert_text(&mut self, text: &str) {
        let Some(clean) = sanitize_bounded(text, MAX_BYTES - self.value.len()) else {
            self.rejected = true;
            return;
        };
        self.value.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.snap_cursor();
    }

    fn prev_boundary(&self) -> usize {
        self.value[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self) -> usize {
        self.value[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |grapheme| self.cursor + grapheme.len())
    }

    fn line_start(&self, offset: usize) -> usize {
        self.value[..offset]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self, offset: usize) -> usize {
        self.value[offset..]
            .find('\n')
            .map_or(self.value.len(), |index| offset + index)
    }

    fn move_vertical(&mut self, down: bool) {
        let line_start = self.line_start(self.cursor);
        let (start, end) = if down {
            let end = self.line_end(self.cursor);
            if end == self.value.len() {
                return;
            }
            (end + 1, self.line_end(end + 1))
        } else {
            if line_start == 0 {
                return;
            }
            (self.line_start(line_start - 1), line_start - 1)
        };
        let column = self.value[line_start..self.cursor].graphemes(true).count();
        self.cursor = self.value[start..end]
            .grapheme_indices(true)
            .nth(column)
            .map_or(end, |(index, _)| start + index);
    }

    /// Returns true only when the draft changed. Cursor movement and no-op
    /// edits must not dismiss a rejected paste.
    pub(super) fn edit(&mut self, key: &Key) -> bool {
        let before = self.value.len();
        match key {
            Key::Char(ch) => self.insert_text(ch.encode_utf8(&mut [0; 4])),
            Key::Enter => self.insert_text("\n"),
            Key::Paste(text) => self.insert_text(text),
            Key::Backspace | Key::Delete => {
                let range = if matches!(key, Key::Backspace) {
                    self.prev_boundary()..self.cursor
                } else {
                    self.cursor..self.next_boundary()
                };
                self.cursor = range.start;
                self.value.drain(range);
                self.snap_cursor();
            }
            Key::Left => self.cursor = self.prev_boundary(),
            Key::Right => self.cursor = self.next_boundary(),
            Key::Up => self.move_vertical(false),
            Key::Down => self.move_vertical(true),
            Key::Home | Key::LineStart => self.cursor = self.line_start(self.cursor),
            Key::End | Key::LineEnd => self.cursor = self.line_end(self.cursor),
            _ => {}
        }
        let changed = self.value.len() != before;
        if changed {
            self.rejected = false;
        }
        changed
    }

    fn caret_line_and_offset(&self) -> (usize, usize) {
        let before = &self.value[..self.cursor];
        let line = before.bytes().filter(|byte| *byte == b'\n').count();
        (line, self.cursor - self.line_start(self.cursor))
    }

    pub(super) fn render_error(&self, out: &mut Vec<String>, inner: usize, error: Option<&str>) {
        if let Some(message) = self.checked_value().err().as_deref().or(error) {
            out.push(modal::error_line(
                &sanitize_presentation_line(message),
                inner,
            ));
        }
    }

    pub(super) fn render_lines(
        &self,
        out: &mut Vec<String>,
        inner: usize,
        rows: usize,
        active: bool,
    ) {
        out.push(format!("{} Body:", modal::selection_marker(active)));
        let lines = self.value.split('\n').collect::<Vec<_>>();
        let (caret_line, caret_offset) = self.caret_line_and_offset();
        let (start, end) = modal::list_window(lines.len(), caret_line, rows);
        let body_width = inner.saturating_sub(4).max(1);
        for (index, line) in lines.iter().enumerate().take(end).skip(start) {
            let sanitized = sanitize_presentation_line(line);
            // The buffer contains only safe text and tabs, which display as
            // one ASCII space, so sanitizing preserves UTF-8 byte offsets.
            let rendered = if active && index == caret_line {
                windowed_block_caret(&sanitized, caret_offset, body_width, &Role::Accent.style())
            } else {
                sanitized
            };
            out.push(format!("    {rendered}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_multiline_movement_and_line_edges() {
        let mut body = BodyInput::<64>::default();
        for key in [
            Key::Backspace,
            Key::Delete,
            Key::Left,
            Key::Right,
            Key::Char('a'),
            Key::Char('b'),
            Key::Char('\u{1}'),
            Key::Enter,
            Key::Paste("cd\r\nef\rg".into()),
            Key::Up,
            Key::Up,
            Key::Up,
            Key::Home,
            Key::End,
            Key::Down,
            Key::Down,
            Key::Down,
            Key::Down,
            Key::Home,
            Key::End,
            Key::LineStart,
            Key::LineEnd,
            Key::Left,
            Key::Right,
            Key::Backspace,
            Key::Up,
            Key::Up,
            Key::Up,
            Key::Up,
            Key::Home,
            Key::Delete,
            Key::Char('A'),
            Key::Other,
        ] {
            body.edit(&key);
        }
        assert_eq!(body.value(), "Ab\ncd\nef\n");
        assert_eq!(body.clone(), body);
        assert!(format!("{body:?}").contains("BodyInput"));
    }

    #[test]
    fn exact_movement_and_caret_coordinates() {
        let mut body = BodyInput::<64>::new("abcd\nefgh\nijkl");
        assert_eq!(body.caret_line_and_offset(), (2, 4));

        body.edit(&Key::Left);
        body.edit(&Key::Left);
        assert_eq!(body.caret_line_and_offset(), (2, 2));
        body.edit(&Key::Char('Z'));
        assert_eq!(body.value(), "abcd\nefgh\nijZkl");

        body.edit(&Key::Home);
        assert_eq!(body.caret_line_and_offset(), (2, 0));
        body.edit(&Key::Char('H'));
        assert_eq!(body.value(), "abcd\nefgh\nHijZkl");
        assert_eq!(body.caret_line_and_offset(), (2, 1));

        body.edit(&Key::Up);
        assert_eq!(body.caret_line_and_offset(), (1, 1));
        body.edit(&Key::Char('U'));
        assert_eq!(body.value(), "abcd\neUfgh\nHijZkl");
        assert_eq!(body.caret_line_and_offset(), (1, 2));

        body.edit(&Key::End);
        assert_eq!(body.caret_line_and_offset(), (1, 5));
        body.edit(&Key::Char('E'));
        assert_eq!(body.value(), "abcd\neUfghE\nHijZkl");

        body.edit(&Key::Up);
        assert_eq!(body.caret_line_and_offset(), (0, 4));
        body.edit(&Key::Char('T'));
        assert_eq!(body.value(), "abcdT\neUfghE\nHijZkl");
    }

    #[test]
    fn filters_unsafe_controls_and_counts_only_normalized_bytes() {
        let mut body = BodyInput::<6>::default();
        assert!(body.edit(&Key::Paste("あ\r\n\u{1b}\t\u{202e}\r".into())));
        assert_eq!(body.checked_value().unwrap(), "あ\n\t\n");
        assert!(!body.edit(&Key::Enter));
        assert!(body.checked_value().is_err());
        assert!(body.edit(&Key::Backspace));
        assert_eq!(body.checked_value().unwrap(), "あ\n\t");
        assert!(body.edit(&Key::Enter));
        assert_eq!(body.checked_value().unwrap(), "あ\n\t\n");
    }

    #[test]
    fn overflowing_edits_reject_the_whole_input_and_preserve_the_cursor() {
        let mut body = BodyInput::<4>::new("ab");
        body.edit(&Key::Left);
        for text in ["日本語ab", "e\u{301}x", "xあ", "xyz"] {
            assert!(!body.edit(&Key::Paste(text.into())));
            assert_eq!(body.value(), "ab");
            assert_eq!(body.caret_line_and_offset(), (0, 1));
            assert!(body.checked_value().is_err());
        }
        for key in [Key::Right, Key::Delete, Key::Char('\u{1}'), Key::Left] {
            assert!(!body.edit(&key));
            assert!(body.checked_value().is_err());
        }
        assert!(body.edit(&Key::Paste("xy".into())));
        assert_eq!(body.checked_value().unwrap(), "axyb");
        let oversized = BodyInput::<4>::new("abあ");
        assert_eq!(oversized.value(), "");
        assert!(oversized.checked_value().is_err());
    }

    #[test]
    fn inserting_and_deleting_can_join_clusters_around_the_caret() {
        let mut body = BodyInput::<64>::new("before\n👩💻");
        body.edit(&Key::Left);
        body.edit(&Key::Paste("\u{200d}".into()));
        assert_eq!(body.value(), "before\n👩\u{200d}💻");
        assert_eq!(body.caret_line_and_offset(), (1, "👩\u{200d}💻".len()));
        body.edit(&Key::Backspace);
        assert_eq!(body.value(), "before\n");

        for key in [Key::Backspace, Key::Delete] {
            let mut joined = BodyInput::<64>::new("e\n\u{301}z");
            joined.edit(&Key::Home);
            if key == Key::Delete {
                joined.edit(&Key::Left);
            }
            joined.edit(&key);
            assert_eq!(joined.caret_line_and_offset(), (0, "e\u{301}".len()));
            joined.edit(&Key::Backspace);
            assert_eq!(joined.value(), "z");
        }
    }
}
