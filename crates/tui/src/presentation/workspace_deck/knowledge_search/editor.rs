//! Form state and bounded multiline body editor for TUI Memory creation and editing.
use super::super::{multiline_input::BodyInput, search_input};
use super::Key;
use crate::presentation::theme::Role;
use crate::presentation::widgets::{TextInput, block_caret_with_selection, modal};
use crate::usecase::application::knowledge_search::{
    Document, EditableMemory, MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS, MAX_MEMORY_TITLE_CHARS,
};
use usagi_core::domain::memory::{MemoryType, slugify};
use usagi_core::domain::presentation_text::sanitize_presentation_line;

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
    pub(super) body: BodyInput<MAX_MEMORY_BODY_BYTES>,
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

    pub(super) fn start_copy(&mut self) {
        self.overwrite = false;
        self.expected_fingerprint = None;
        self.name.clear();
        self.field = EditorField::Name;
        self.error = None;
    }

    // A copy keeps the original reader as its cancel destination.
    fn is_copy(&self) -> bool {
        !self.overwrite && self.origin.is_some()
    }

    pub(super) fn is_dirty(&self) -> bool {
        self.is_copy()
            || self.name.value() != self.initial.0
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
        if !self.overwrite {
            let slug = slugify(name);
            if slug.eq_ignore_ascii_case("memory") {
                return Err("Memory name 'memory' is reserved".to_owned());
            }
            if self.is_copy() && slug == slugify(&self.initial.0) {
                return Err("Choose a different name for the copy".to_owned());
            }
        }
        Ok(EditableMemory {
            name: name.to_owned(),
            title: title.to_owned(),
            kind: self.kind,
            body: self.body.checked_value()?.to_owned(),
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
                } else if search_input::edit(&mut self.name, key, MAX_MEMORY_NAME_CHARS) {
                    self.error = None;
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
                if self.body.edit(key) {
                    self.error = None;
                }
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
        self.body.render_error(out, inner, self.error.as_deref());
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

        self.body
            .render_lines(out, inner, body_rows, self.field == EditorField::Body);

        let save_label = if self.saving {
            "[ Saving… ]"
        } else {
            "[ Save ]"
        };
        out.push(format!(
            "{} {save_label}",
            modal::selection_marker(self.field == EditorField::Save)
        ));
        out.push(modal::footer(if self.overwrite && !self.saving {
            "Ctrl-N save as new · Ctrl-S save · Esc cancel · Tab/Shift-Tab · ←→ type"
        } else {
            "Tab/Shift-Tab field · ←→ type · Ctrl-S save · Esc cancel"
        }));
    }
}
