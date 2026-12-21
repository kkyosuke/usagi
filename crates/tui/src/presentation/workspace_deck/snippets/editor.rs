//! Form state and bounded multiline body editor for TUI prompt snippet creation and editing.

use super::super::{multiline_input::BodyInput, search_input};
use super::{Key, definition_of, display_title};
use crate::presentation::theme::Role;
use crate::presentation::widgets::{TextInput, block_caret_with_selection, modal};
use usagi_core::domain::presentation_text::sanitize_presentation_line;
use usagi_core::domain::prompt_snippet::{
    EffectiveSnippet, MAX_SNIPPET_BODY_BYTES, MAX_SNIPPET_ID_BYTES, MAX_SNIPPET_TITLE_CHARS,
    SnippetDefinition, SnippetId, SnippetScope,
};

fn render_scopes(active: SnippetScope) -> &'static str {
    match active {
        SnippetScope::Workspace => "[workspace] global",
        SnippetScope::Global => "workspace [global]",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EditorField {
    Scope,
    Id,
    Title,
    Body,
    Save,
}

impl EditorField {
    const fn next(self, first: Self) -> Self {
        match self {
            Self::Scope => Self::Id,
            Self::Id => Self::Title,
            Self::Title => Self::Body,
            Self::Body => Self::Save,
            Self::Save => first,
        }
    }

    fn prev(self, first: Self) -> Self {
        match self {
            Self::Scope => Self::Save,
            field if field == first => Self::Save,
            Self::Id => Self::Scope,
            Self::Title => Self::Id,
            Self::Body => Self::Title,
            Self::Save => Self::Body,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    New,
    Edit(SnippetDefinition),
    Conflict,
    Copy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Editor {
    pub(super) target: Target,
    pub(super) scope: SnippetScope,
    pub(super) field: EditorField,
    pub(super) id: TextInput,
    pub(super) title: TextInput,
    pub(super) body: BodyInput<MAX_SNIPPET_BODY_BYTES>,
    initial: (SnippetScope, String, String, String),
    pub(super) close_confirm: Option<(
        crate::usecase::application::controller::NoteCloseChoice,
        bool,
    )>,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
}

impl Editor {
    pub(super) fn new_snippet() -> Self {
        Self {
            target: Target::New,
            scope: SnippetScope::Workspace,
            field: EditorField::Scope,
            id: TextInput::new(),
            title: TextInput::new(),
            body: BodyInput::default(),
            initial: (
                SnippetScope::Workspace,
                String::new(),
                String::new(),
                String::new(),
            ),
            close_confirm: None,
            saving: false,
            error: None,
        }
    }

    pub(super) fn existing(snippet: &EffectiveSnippet) -> Self {
        let body = BodyInput::new(&snippet.body);
        let initial = (
            snippet.scope,
            snippet.id.as_str().to_owned(),
            display_title(snippet).to_owned(),
            body.value().to_owned(),
        );
        Self {
            // Keep the stored definition separate from normalized input.
            target: Target::Edit(definition_of(snippet)),
            scope: snippet.scope,
            field: EditorField::Title,
            id: TextInput::with_value(snippet.id.as_str()),
            title: TextInput::with_value(display_title(snippet)),
            body,
            initial,
            close_confirm: None,
            saving: false,
            error: None,
        }
    }

    pub(super) const fn first_field(&self) -> EditorField {
        match self.target {
            Target::New => EditorField::Scope,
            Target::Copy => EditorField::Id,
            Target::Edit(_) | Target::Conflict => EditorField::Title,
        }
    }

    pub(super) fn start_copy(&mut self) {
        self.target = Target::Copy;
        self.id.clear();
        self.field = EditorField::Id;
        self.error = None;
    }

    pub(super) fn is_dirty(&self) -> bool {
        matches!(self.target, Target::Conflict | Target::Copy)
            || self.scope != self.initial.0
            || self.id.value() != self.initial.1
            || self.title.value() != self.initial.2
            || self.body.value() != self.initial.3
    }

    pub(super) fn validate(&self) -> Result<(SnippetScope, SnippetId, SnippetDefinition), String> {
        let id = SnippetId::new(self.id.value().trim()).map_err(|error| error.to_string())?;
        if self.target == Target::Copy && id.as_str() == self.initial.1 {
            return Err("Choose a different ID for the copy.".into());
        }
        let definition = SnippetDefinition {
            title: self.title.value().trim().to_owned(),
            body: self.body.checked_value()?.to_owned(),
        };
        definition.validate().map_err(str::to_owned)?;
        Ok((self.scope, id, definition))
    }

    /// Apply a key to the active editor field. Returns `true` when Save is activated via Enter.
    pub(super) fn handle_field_key(&mut self, key: &Key) -> bool {
        if matches!(key, Key::Tab) {
            self.field = self.field.next(self.first_field());
            return false;
        }
        if matches!(key, Key::BackTab) {
            self.field = self.field.prev(self.first_field());
            return false;
        }
        match self.field {
            EditorField::Scope => {
                match key {
                    Key::Left | Key::Right | Key::Char('h' | 'l' | ' ') => {
                        self.scope = self.scope.toggle();
                    }
                    Key::Enter => self.field = EditorField::Id,
                    _ => {}
                }
                false
            }
            EditorField::Id => {
                if matches!(key, Key::Enter) {
                    self.field = EditorField::Title;
                } else {
                    search_input::edit(&mut self.id, key, MAX_SNIPPET_ID_BYTES);
                }
                false
            }
            EditorField::Title => {
                if matches!(key, Key::Enter) {
                    self.field = EditorField::Body;
                } else {
                    search_input::edit(&mut self.title, key, MAX_SNIPPET_TITLE_CHARS);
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
        let error = if self.target == Target::Conflict {
            Some("Changed or deleted. Ctrl-N to save under a new ID.")
        } else {
            self.error.as_deref()
        };
        self.body.render_error(out, inner, error);
        let scope_line = if self.first_field() == EditorField::Scope {
            format!(
                "{} Scope: {}",
                modal::selection_marker(self.field == EditorField::Scope),
                render_scopes(self.scope)
            )
        } else {
            format!("  Scope: {} (read-only)", self.scope.as_str())
        };
        out.push(scope_line);

        let id_line = if self.first_field() == EditorField::Title {
            format!(
                "  ID: {} (read-only)",
                sanitize_presentation_line(self.id.value())
            )
        } else if self.field == EditorField::Id {
            format!(
                "{} ID: {}",
                modal::selection_marker(true),
                block_caret_with_selection(
                    self.id.value(),
                    self.id.cursor(),
                    self.id.selection(),
                    &Role::Accent.style(),
                )
            )
        } else {
            format!("  ID: {}", sanitize_presentation_line(self.id.value()))
        };
        out.push(id_line);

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

        self.body
            .render_lines(out, inner, body_rows, self.field == EditorField::Body);

        let save_label = if self.saving {
            "[ Saving… ]"
        } else if self.target == Target::Conflict {
            "[ Save as new ]"
        } else {
            "[ Save ]"
        };
        out.push(format!(
            "{} {save_label}",
            modal::selection_marker(self.field == EditorField::Save)
        ));
        out.push(modal::footer(match self.target {
            Target::New => "Tab/Shift-Tab field · ←→ scope · Ctrl-S save · Esc cancel",
            Target::Conflict => "Ctrl-N save as new · Esc cancel",
            _ => "Tab/Shift-Tab field · Ctrl-S save · Esc cancel",
        }));
    }
}
