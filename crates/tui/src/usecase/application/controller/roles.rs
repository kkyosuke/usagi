//! Lossless TOML role editor with grapheme-aware caret movement and unsaved-draft protection.

use super::{AppKey, AppState, Effect, NoteCloseChoice, SafeError};
use crate::usecase::application::environment_source::EnvironmentSourceEditor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleEditorScope {
    Global,
    Workspace,
}

impl RoleEditorScope {
    const fn other(self) -> Self {
        match self {
            Self::Global => Self::Workspace,
            Self::Workspace => Self::Global,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleClosePending {
    Close,
    SwitchScope(RoleEditorScope),
}

pub const ROLE_EDITOR_VIEWPORT_LINES: usize = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEditor {
    scope: RoleEditorScope,
    source: EnvironmentSourceEditor,
    initial_source: String,
    scroll_top: usize,
    error: Option<SafeError>,
    loading: bool,
    saving: bool,
    pending_close: Option<RoleClosePending>,
    close_choice: NoteCloseChoice,
}

impl RoleEditor {
    pub(super) fn loading(scope: RoleEditorScope) -> Self {
        Self {
            scope,
            source: EnvironmentSourceEditor::default(),
            initial_source: String::new(),
            scroll_top: 0,
            error: None,
            loading: true,
            saving: false,
            pending_close: None,
            close_choice: NoteCloseChoice::KeepEditing,
        }
    }

    #[must_use]
    pub const fn scope(&self) -> RoleEditorScope {
        self.scope
    }

    #[must_use]
    pub fn source(&self) -> &str {
        self.source.value()
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.source.cursor()
    }

    #[must_use]
    pub const fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    #[must_use]
    pub fn error(&self) -> Option<&SafeError> {
        self.error.as_ref()
    }

    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    #[must_use]
    pub const fn is_saving(&self) -> bool {
        self.saving
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.loading && self.source.value() != self.initial_source
    }

    #[must_use]
    pub const fn close_confirm(&self) -> Option<NoteCloseChoice> {
        if self.pending_close.is_some() && !self.saving {
            Some(self.close_choice)
        } else {
            None
        }
    }

    fn line_count(&self) -> usize {
        self.source.value().split('\n').count()
    }

    fn cursor_line(&self) -> usize {
        let value = self.source.value();
        let cursor = self.source.cursor().min(value.len());
        value[..cursor]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
    }

    fn max_scroll_top(&self) -> usize {
        self.line_count().saturating_sub(ROLE_EDITOR_VIEWPORT_LINES)
    }

    fn sync_scroll_to_cursor(&mut self) {
        let line = self.cursor_line();
        if line < self.scroll_top {
            self.scroll_top = line;
        } else if line >= self.scroll_top + ROLE_EDITOR_VIEWPORT_LINES {
            self.scroll_top = line + 1 - ROLE_EDITOR_VIEWPORT_LINES;
        }
        self.scroll_top = self.scroll_top.min(self.max_scroll_top());
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll_top = self.scroll_top.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll_top = self
            .scroll_top
            .saturating_add(lines)
            .min(self.max_scroll_top());
    }
}

pub(super) fn update_role_editor(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(editor) = state.role_editor.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    // Keep the draft (and any pending close/switch) until validation completes.
    if editor.saving {
        return Vec::new();
    }
    if let Some(pending) = editor.pending_close {
        return match update_close_confirm(editor, key) {
            RoleCloseOutcome::Stay(effects) => effects,
            RoleCloseOutcome::Discard => apply_pending_discard(state, pending),
        };
    }
    match key {
        AppKey::Escape => {
            if editor.is_dirty() {
                editor.pending_close = Some(RoleClosePending::Close);
                editor.close_choice = NoteCloseChoice::KeepEditing;
            } else {
                state.overlay = None;
                state.role_editor = None;
            }
            Vec::new()
        }
        AppKey::ToggleRoleScope | AppKey::Tab | AppKey::BackTab if !editor.loading => {
            let scope = editor.scope.other();
            if editor.is_dirty() {
                editor.pending_close = Some(RoleClosePending::SwitchScope(scope));
                editor.close_choice = NoteCloseChoice::KeepEditing;
                Vec::new()
            } else {
                *editor = RoleEditor::loading(scope);
                vec![Effect::LoadRoles { scope }]
            }
        }
        AppKey::SaveRoles if !editor.loading => begin_save(editor),
        _ if !editor.loading => {
            apply_edit_key(editor, key);
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn apply_edit_key(editor: &mut RoleEditor, key: &AppKey) {
    match key {
        AppKey::Left => {
            editor.source.move_cursor(false);
            editor.sync_scroll_to_cursor();
        }
        AppKey::Right => {
            editor.source.move_cursor(true);
            editor.sync_scroll_to_cursor();
        }
        AppKey::Up => {
            editor.source.move_vertical(false);
            editor.sync_scroll_to_cursor();
        }
        AppKey::Down => {
            editor.source.move_vertical(true);
            editor.sync_scroll_to_cursor();
        }
        AppKey::Home | AppKey::CtrlA => {
            editor.source.move_edge(false);
            editor.sync_scroll_to_cursor();
        }
        AppKey::End => {
            editor.source.move_edge(true);
            editor.sync_scroll_to_cursor();
        }
        AppKey::PageUp => editor.scroll_up(ROLE_EDITOR_VIEWPORT_LINES),
        AppKey::PageDown => editor.scroll_down(ROLE_EDITOR_VIEWPORT_LINES),
        AppKey::Enter => {
            editor.source.newline();
            editor.sync_scroll_to_cursor();
            editor.error = None;
        }
        AppKey::Backspace => {
            editor.source.backspace();
            editor.sync_scroll_to_cursor();
            editor.error = None;
        }
        AppKey::Delete => {
            editor.source.delete_forward();
            editor.sync_scroll_to_cursor();
            editor.error = None;
        }
        AppKey::Paste(text) => {
            editor.source.paste(text);
            editor.sync_scroll_to_cursor();
            editor.error = None;
        }
        AppKey::Char(character) if !character.is_control() => {
            editor.source.insert(&character.to_string());
            editor.sync_scroll_to_cursor();
            editor.error = None;
        }
        _ => {}
    }
}

enum RoleCloseOutcome {
    Stay(Vec<Effect>),
    Discard,
}

fn begin_save(editor: &mut RoleEditor) -> Vec<Effect> {
    editor.saving = true;
    vec![Effect::SaveRoles {
        scope: editor.scope,
        source: editor.source.value().to_owned(),
    }]
}

fn update_close_confirm(editor: &mut RoleEditor, key: &AppKey) -> RoleCloseOutcome {
    match key {
        AppKey::Left | AppKey::BackTab => {
            editor.close_choice = editor.close_choice.shifted(false);
            RoleCloseOutcome::Stay(Vec::new())
        }
        AppKey::Right | AppKey::Tab => {
            editor.close_choice = editor.close_choice.shifted(true);
            RoleCloseOutcome::Stay(Vec::new())
        }
        AppKey::Escape | AppKey::Char('k' | 'K') => {
            editor.pending_close = None;
            RoleCloseOutcome::Stay(Vec::new())
        }
        AppKey::Char('s' | 'S') => RoleCloseOutcome::Stay(begin_save(editor)),
        AppKey::Char('d' | 'D') => RoleCloseOutcome::Discard,
        AppKey::Enter => match editor.close_choice {
            NoteCloseChoice::Save => RoleCloseOutcome::Stay(begin_save(editor)),
            NoteCloseChoice::Discard => RoleCloseOutcome::Discard,
            NoteCloseChoice::KeepEditing => {
                editor.pending_close = None;
                RoleCloseOutcome::Stay(Vec::new())
            }
        },
        _ => RoleCloseOutcome::Stay(Vec::new()),
    }
}

fn apply_pending_discard(state: &mut AppState, pending: RoleClosePending) -> Vec<Effect> {
    match pending {
        RoleClosePending::SwitchScope(scope) => {
            state.role_editor = Some(RoleEditor::loading(scope));
            vec![Effect::LoadRoles { scope }]
        }
        RoleClosePending::Close => {
            state.overlay = None;
            state.role_editor = None;
            Vec::new()
        }
    }
}

pub(super) fn loaded(state: &mut AppState, scope: RoleEditorScope, source: &str) -> Vec<Effect> {
    let Some(editor) = state
        .role_editor
        .as_mut()
        .filter(|editor| editor.scope == scope)
    else {
        return Vec::new();
    };
    let finished_pending = editor.saving.then(|| editor.pending_close.take()).flatten();
    if let Some(pending) = finished_pending {
        return match pending {
            RoleClosePending::Close => {
                state.overlay = None;
                state.role_editor = None;
                Vec::new()
            }
            RoleClosePending::SwitchScope(next_scope) => {
                *editor = RoleEditor::loading(next_scope);
                vec![Effect::LoadRoles { scope: next_scope }]
            }
        };
    }
    // The save acknowledgement normally echoes the draft. Replacing it would
    // move the caret to the end of the file and discard the viewport.
    if !editor.saving || editor.source.value() != source {
        editor.source.replace(source);
        editor.sync_scroll_to_cursor();
    }
    editor.initial_source = editor.source.value().to_owned();
    editor.error = None;
    editor.loading = false;
    editor.saving = false;
    editor.pending_close = None;
    Vec::new()
}

pub(super) fn error(
    state: &mut AppState,
    scope: RoleEditorScope,
    error: &SafeError,
) -> Vec<Effect> {
    if let Some(editor) = state
        .role_editor
        .as_mut()
        .filter(|editor| editor.scope == scope)
    {
        editor.error = Some(error.clone());
        editor.loading = false;
        editor.saving = false;
        editor.pending_close = None;
    }
    Vec::new()
}
