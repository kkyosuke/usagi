//! Form state and bounded multiline body editor for TUI Memory creation and editing.
use super::super::search_input;
use super::Key;
use crate::presentation::theme::Role;
use crate::presentation::widgets::{TextInput, block_caret_with_selection, modal};
use crate::usecase::application::knowledge_search::{
    Document, EditableMemory, MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS, MAX_MEMORY_TITLE_CHARS,
};
use unicode_segmentation::UnicodeSegmentation;
use usagi_core::domain::memory::{MemoryType, slugify};
use usagi_core::domain::presentation_text::{
    presentation_character_is_safe, sanitize_presentation_line,
};

const MEMORY_KINDS: [MemoryType; 4] = [
    MemoryType::Project,
    MemoryType::User,
    MemoryType::Feedback,
    MemoryType::Reference,
];

const fn cycle_kind(kind: MemoryType, forward: bool) -> MemoryType {
    match (kind, forward) {
        (MemoryType::Project, true) | (MemoryType::Feedback, false) => MemoryType::User,
        (MemoryType::User, true) | (MemoryType::Reference, false) => MemoryType::Feedback,
        (MemoryType::Feedback, true) | (MemoryType::Project, false) => MemoryType::Reference,
        (MemoryType::Reference, true) | (MemoryType::User, false) => MemoryType::Project,
    }
}

fn render_kinds(active: MemoryType) -> String {
    MEMORY_KINDS
        .iter()
        .map(|kind| {
            if *kind == active {
                format!("[{}]", kind.as_str())
            } else {
                kind.as_str().to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn sanitize_bounded(text: &str, max_bytes: usize) -> String {
    let filtered = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|ch| *ch == '\n' || *ch == '\t' || presentation_character_is_safe(*ch))
        .collect::<String>();
    let mut out = String::new();
    for grapheme in filtered.graphemes(true) {
        if out.len() + grapheme.len() > max_bytes {
            break;
        }
        out.push_str(grapheme);
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct BodyInput {
    value: String,
    cursor: usize,
}

impl BodyInput {
    pub(super) fn new(value: &str) -> Self {
        let value = sanitize_bounded(value, MAX_MEMORY_BODY_BYTES);
        let cursor = value.len();
        Self { value, cursor }
    }

    pub(super) fn value(&self) -> &str {
        &self.value
    }

    fn boundary_at_or_after(&self, line_start: usize, byte_offset: usize) -> usize {
        let local_offset = byte_offset.saturating_sub(line_start);
        self.value[line_start..]
            .grapheme_indices(true)
            .map(|(index, _)| line_start + index)
            .find(|index| *index >= line_start + local_offset)
            .unwrap_or(self.value.len())
    }

    fn insert_text(&mut self, text: &str) {
        let remaining = MAX_MEMORY_BODY_BYTES.saturating_sub(self.value.len());
        let clean = sanitize_bounded(text, remaining);
        let line_start = self.value[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        self.value.insert_str(self.cursor, &clean);
        self.cursor = self.boundary_at_or_after(line_start, self.cursor + clean.len());
    }

    fn backspace(&mut self) {
        if let Some((prev, _)) = self.value[..self.cursor].grapheme_indices(true).next_back() {
            self.value.drain(prev..self.cursor);
            self.cursor = prev;
        }
    }

    fn delete_forward(&mut self) {
        if let Some(grapheme) = self.value[self.cursor..].graphemes(true).next() {
            let end = self.cursor + grapheme.len();
            self.value.drain(self.cursor..end);
        }
    }

    fn move_left(&mut self) {
        if let Some((prev, _)) = self.value[..self.cursor].grapheme_indices(true).next_back() {
            self.cursor = prev;
        }
    }

    fn move_right(&mut self) {
        if let Some(grapheme) = self.value[self.cursor..].graphemes(true).next() {
            self.cursor += grapheme.len();
        }
    }

    fn move_line_start(&mut self) {
        self.cursor = self.value[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
    }

    fn move_line_end(&mut self) {
        self.cursor = self.value[self.cursor..]
            .find('\n')
            .map_or(self.value.len(), |offset| self.cursor + offset);
    }

    fn move_vertical(&mut self, down: bool) {
        let line_start = self.value[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let line_end = self.value[self.cursor..]
            .find('\n')
            .map_or(self.value.len(), |offset| self.cursor + offset);
        let column = self.value[line_start..self.cursor].graphemes(true).count();
        let (target_start, target_end) = if down {
            if line_end == self.value.len() {
                return;
            }
            let start = line_end + 1;
            let end = self.value[start..]
                .find('\n')
                .map_or(self.value.len(), |offset| start + offset);
            (start, end)
        } else {
            if line_start == 0 {
                return;
            }
            let end = line_start - 1;
            let start = self.value[..end].rfind('\n').map_or(0, |index| index + 1);
            (start, end)
        };
        let target = &self.value[target_start..target_end];
        let offset = target
            .grapheme_indices(true)
            .nth(column)
            .map_or(target.len(), |(index, _)| index);
        self.cursor = target_start + offset;
    }

    pub(super) fn edit(&mut self, key: &Key) {
        match key {
            Key::Char(ch) => self.insert_text(&ch.to_string()),
            Key::Enter => self.insert_text("\n"),
            Key::Paste(text) => self.insert_text(text),
            Key::Backspace => self.backspace(),
            Key::Delete => self.delete_forward(),
            Key::Left => self.move_left(),
            Key::Right => self.move_right(),
            Key::Up => self.move_vertical(false),
            Key::Down => self.move_vertical(true),
            Key::Home | Key::LineStart => self.move_line_start(),
            Key::End | Key::LineEnd => self.move_line_end(),
            _ => {}
        }
    }

    pub(super) fn caret_line_and_offset(&self) -> (usize, usize) {
        let before = &self.value[..self.cursor];
        let line = before.bytes().filter(|byte| *byte == b'\n').count();
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        (line, self.cursor - line_start)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditorField {
    Name,
    Title,
    Kind,
    Body,
    Save,
}

impl EditorField {
    const fn next(self, overwrite: bool) -> Self {
        match self {
            Self::Name => Self::Title,
            Self::Title => Self::Kind,
            Self::Kind => Self::Body,
            Self::Body => Self::Save,
            Self::Save => {
                if overwrite {
                    Self::Title
                } else {
                    Self::Name
                }
            }
        }
    }

    const fn prev(self, overwrite: bool) -> Self {
        match self {
            Self::Name => Self::Save,
            Self::Title => {
                if overwrite {
                    Self::Save
                } else {
                    Self::Name
                }
            }
            Self::Kind => Self::Title,
            Self::Body => Self::Kind,
            Self::Save => Self::Body,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Editor {
    pub(super) overwrite: bool,
    pub(super) origin: Option<Document>,
    pub(super) expected_fingerprint: Option<String>,
    pub(super) field: EditorField,
    pub(super) name: TextInput,
    pub(super) title: TextInput,
    pub(super) kind: MemoryType,
    pub(super) body: BodyInput,
    initial: (String, String, MemoryType, String),
    pub(super) close_confirm: Option<(
        crate::usecase::application::controller::NoteCloseChoice,
        bool,
    )>,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
}

impl Editor {
    pub(super) fn new_memory() -> Self {
        Self {
            overwrite: false,
            origin: None,
            expected_fingerprint: None,
            field: EditorField::Name,
            name: TextInput::new(),
            title: TextInput::new(),
            kind: MemoryType::Project,
            body: BodyInput::default(),
            initial: (
                String::new(),
                String::new(),
                MemoryType::Project,
                String::new(),
            ),
            close_confirm: None,
            saving: false,
            error: None,
        }
    }

    pub(super) fn existing(memory: EditableMemory, origin: Document) -> Self {
        let body = BodyInput::new(&memory.body);
        let initial = (
            memory.name.clone(),
            memory.title.clone(),
            memory.kind,
            body.value().to_owned(),
        );
        Self {
            overwrite: true,
            origin: Some(origin),
            expected_fingerprint: memory.expected_fingerprint,
            field: EditorField::Title,
            name: TextInput::with_value(memory.name),
            title: TextInput::with_value(memory.title),
            kind: memory.kind,
            body,
            initial,
            close_confirm: None,
            saving: false,
            error: None,
        }
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.name.value() != self.initial.0
            || self.title.value() != self.initial.1
            || self.kind != self.initial.2
            || self.body.value() != self.initial.3
    }

    pub(super) fn validate(&self) -> Result<EditableMemory, String> {
        let name = self.name.value().trim();
        if name.is_empty() {
            return Err("Memory name is required".to_owned());
        }
        let title = self.title.value().trim();
        if title.is_empty() {
            return Err("Memory title is required".to_owned());
        }
        if !self.overwrite && slugify(name).eq_ignore_ascii_case("memory") {
            return Err("Memory name 'memory' is reserved".to_owned());
        }
        Ok(EditableMemory {
            name: name.to_owned(),
            title: title.to_owned(),
            kind: self.kind,
            body: self.body.value().to_owned(),
            expected_fingerprint: self.expected_fingerprint.clone(),
        })
    }

    /// Apply a key to the active editor field. Returns `true` when Save is activated via Enter.
    pub(super) fn handle_field_key(&mut self, key: &Key) -> bool {
        if matches!(key, Key::Tab) {
            self.field = self.field.next(self.overwrite);
            return false;
        }
        if matches!(key, Key::BackTab) {
            self.field = self.field.prev(self.overwrite);
            return false;
        }
        match self.field {
            EditorField::Name => {
                if matches!(key, Key::Enter) {
                    self.field = EditorField::Title;
                } else {
                    search_input::edit(&mut self.name, key, MAX_MEMORY_NAME_CHARS);
                }
                false
            }
            EditorField::Title => {
                if matches!(key, Key::Enter) {
                    self.field = EditorField::Kind;
                } else {
                    search_input::edit(&mut self.title, key, MAX_MEMORY_TITLE_CHARS);
                }
                false
            }
            EditorField::Kind => {
                match key {
                    Key::Left | Key::Char('h') => self.kind = cycle_kind(self.kind, false),
                    Key::Right | Key::Char('l' | ' ') => self.kind = cycle_kind(self.kind, true),
                    Key::Enter => self.field = EditorField::Body,
                    _ => {}
                }
                false
            }
            EditorField::Body => {
                self.body.edit(key);
                false
            }
            EditorField::Save => matches!(key, Key::Enter),
        }
    }

    pub(super) fn render_lines(&self, out: &mut Vec<String>, inner: usize, body_rows: usize) {
        if let Some((choice, _)) = self.close_confirm {
            out.extend(modal::draft_close_prompt_lines(choice, inner));
            return;
        }
        if let Some(error) = &self.error {
            out.push(modal::error_line(&sanitize_presentation_line(error), inner));
        }
        let name_line = if self.overwrite {
            format!(
                "  Name: {} (read-only)",
                sanitize_presentation_line(self.name.value())
            )
        } else if self.field == EditorField::Name {
            format!(
                "{} Name: {}",
                modal::selection_marker(true),
                block_caret_with_selection(
                    self.name.value(),
                    self.name.cursor(),
                    self.name.selection(),
                    &Role::Accent.style(),
                )
            )
        } else {
            format!("  Name: {}", sanitize_presentation_line(self.name.value()))
        };
        out.push(name_line);

        let title_line = if self.field == EditorField::Title {
            format!(
                "{} Title: {}",
                modal::selection_marker(true),
                block_caret_with_selection(
                    self.title.value(),
                    self.title.cursor(),
                    self.title.selection(),
                    &Role::Accent.style(),
                )
            )
        } else {
            format!(
                "  Title: {}",
                sanitize_presentation_line(self.title.value())
            )
        };
        out.push(title_line);

        out.push(format!(
            "{} Type: {}",
            modal::selection_marker(self.field == EditorField::Kind),
            render_kinds(self.kind)
        ));

        out.push(format!(
            "{} Body:",
            modal::selection_marker(self.field == EditorField::Body)
        ));
        let lines = self.body.value().split('\n').collect::<Vec<_>>();
        let (caret_line, caret_offset) = self.body.caret_line_and_offset();
        let (start, end) = modal::list_window(lines.len(), caret_line, body_rows);
        let body_width = inner.saturating_sub(4).max(1);
        for (index, line) in lines.iter().enumerate().take(end).skip(start) {
            if self.field == EditorField::Body && index == caret_line {
                let sanitized = sanitize_presentation_line(line);
                let safe_offset =
                    sanitize_presentation_line(&line[..caret_offset.min(line.len())]).len();
                out.push(format!(
                    "    {}",
                    crate::presentation::widgets::windowed_block_caret(
                        &sanitized,
                        safe_offset,
                        body_width,
                        &Role::Accent.style()
                    )
                ));
            } else {
                out.push(format!("    {}", sanitize_presentation_line(line)));
            }
        }

        let save_label = if self.saving {
            "[ Saving… ]"
        } else {
            "[ Save ]"
        };
        out.push(format!(
            "{} {save_label}",
            modal::selection_marker(self.field == EditorField::Save)
        ));
        out.push(modal::footer(
            "Tab/Shift-Tab field · ←→ type · Ctrl-S save · Esc cancel",
        ));
    }
}
