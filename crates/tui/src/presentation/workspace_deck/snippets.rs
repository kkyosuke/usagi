//! Prompt snippet picker and CRUD overlay, with stale response fences.

mod editor;

use super::{DeckOverlay, Key, OverlayIntent, WorkspaceDeck, modal};
use crate::presentation::snippets::{Request, Response};
use crate::presentation::widgets::TextInput;
use crate::usecase::application::controller::AppKey;
use crate::usecase::application::snippets::SnippetSaveError;
use crate::usecase::terminal_input::LiveTerminalAction;
use editor::Editor;
use usagi_core::domain::presentation_text::sanitize_presentation_line;
use usagi_core::domain::prompt_snippet::{
    EffectiveSnippet, EffectiveSnippetCatalog, SnippetDefinition,
};

const QUERY_LIMIT: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    List,
    Edit(Box<Editor>),
    ConfirmDelete {
        snippet: EffectiveSnippet,
        confirm: bool,
        deleting: bool,
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Snippets {
    input: TextInput,
    epoch: u64,
    revision: u64,
    pending: Option<Request>,
    loaded: bool,
    catalog: EffectiveSnippetCatalog,
    cursor: usize,
    mode: Mode,
    status: String,
    feedback: Option<String>,
}

fn display_title(snippet: &EffectiveSnippet) -> &str {
    snippet.title.trim()
}

fn definition_of(snippet: &EffectiveSnippet) -> SnippetDefinition {
    SnippetDefinition {
        title: snippet.title.clone(),
        body: snippet.body.clone(),
    }
}

fn is_ctrl_n(key: &Key) -> bool {
    matches!(key, Key::Char('\u{e}'))
        || matches!(key, Key::Passthrough(bytes) if bytes.as_slice() == [0x0e])
}

fn is_ctrl_e(key: &Key) -> bool {
    matches!(key, Key::LineEnd | Key::Char('\u{5}'))
        || matches!(key, Key::Passthrough(bytes) if bytes.as_slice() == [0x05])
}

fn is_ctrl_s(key: &Key) -> bool {
    matches!(
        key,
        Key::Management {
            action: AppKey::SaveRoles,
            ..
        } | Key::Char('\u{13}')
    ) || matches!(key, Key::Passthrough(bytes) if bytes.as_slice() == [0x13])
}

impl Snippets {
    fn opened(epoch: u64) -> Self {
        Self {
            epoch,
            pending: Some(Request::Load),
            status: "Loading snippets…".into(),
            ..Self::default()
        }
    }

    pub(super) fn is_mutating(&self) -> bool {
        matches!(&self.mode, Mode::Edit(editor) if editor.saving)
            || matches!(&self.mode, Mode::ConfirmDelete { deleting: true, .. })
    }

    pub(super) fn has_unsaved_draft(&self) -> bool {
        matches!(self.mode, Mode::Edit(_))
    }

    fn is_editing_or_deleting(&self) -> bool {
        matches!(self.mode, Mode::Edit(_) | Mode::ConfirmDelete { .. })
    }

    fn filtered(&self) -> Vec<&EffectiveSnippet> {
        let query = self.input.value().trim().to_ascii_lowercase();
        self.catalog
            .snippets
            .iter()
            .filter(|snippet| {
                query.is_empty()
                    || snippet.id.as_str().contains(&query)
                    || display_title(snippet).to_ascii_lowercase().contains(&query)
                    || snippet.body.to_ascii_lowercase().contains(&query)
            })
            .collect()
    }

    fn selected(&self) -> Option<&EffectiveSnippet> {
        self.filtered().get(self.cursor).copied()
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.filtered().len().saturating_sub(1));
    }

    fn refresh(&mut self) {
        if self.is_editing_or_deleting() {
            return;
        }
        self.feedback = None;
        self.revision = self.revision.wrapping_add(1);
        self.pending = Some(Request::Load);
        self.status = "Loading snippets…".into();
    }

    fn open_new_editor(&mut self) {
        self.feedback = None;
        self.mode = Mode::Edit(Box::new(Editor::new_snippet()));
    }

    fn open_edit_selected(&mut self) {
        let Some(snippet) = self.selected() else {
            return;
        };
        self.mode = Mode::Edit(Box::new(Editor::existing(snippet)));
        self.feedback = None;
    }

    fn open_delete_selected(&mut self) {
        let Some(snippet) = self.selected().cloned() else {
            return;
        };
        self.feedback = None;
        self.mode = Mode::ConfirmDelete {
            snippet,
            confirm: false,
            deleting: false,
            error: None,
        };
    }

    fn handle_list_key(&mut self, key: &Key) -> OverlayIntent {
        match key {
            Key::Escape | Key::Quit => return OverlayIntent::Cancel,
            key if is_ctrl_n(key) => {
                self.open_new_editor();
                return OverlayIntent::Stay;
            }
            key if is_ctrl_e(key) => {
                self.open_edit_selected();
                return OverlayIntent::Stay;
            }
            Key::CtrlX => {
                self.open_delete_selected();
                return OverlayIntent::Stay;
            }
            Key::Enter => {
                if let Some(snippet) = self.selected() {
                    return OverlayIntent::InsertSnippet(snippet.body.clone());
                }
                return OverlayIntent::Stay;
            }
            Key::Up => self.cursor = self.cursor.saturating_sub(1),
            Key::Down => {
                let last = self.filtered().len().saturating_sub(1);
                self.cursor = self.cursor.saturating_add(1).min(last);
            }
            Key::PageUp => self.cursor = self.cursor.saturating_sub(10),
            Key::PageDown => {
                let last = self.filtered().len().saturating_sub(1);
                self.cursor = self.cursor.saturating_add(10).min(last);
            }
            _ => {
                if super::search_input::edit(&mut self.input, key, QUERY_LIMIT) {
                    self.cursor = 0;
                }
            }
        }
        OverlayIntent::Stay
    }

    fn finish_mutation(&mut self, feedback: String) {
        self.loaded = false;
        self.catalog = EffectiveSnippetCatalog::default();
        self.cursor = 0;
        self.mode = Mode::List;
        self.feedback = Some(feedback);
        self.revision = self.revision.wrapping_add(1);
        self.pending = Some(Request::Load);
        self.status = "Loading snippets…".into();
    }
}

impl WorkspaceDeck {
    pub fn open_snippets(&mut self) {
        if let Some(DeckOverlay::Snippets(snippets)) = &mut self.overlay {
            snippets.refresh();
            return;
        }
        self.knowledge_epoch = self.knowledge_epoch.wrapping_add(1);
        self.overlay = Some(DeckOverlay::Snippets(Box::new(Snippets::opened(
            self.knowledge_epoch,
        ))));
    }

    #[must_use]
    pub fn snippets_token(&self) -> Option<(u64, u64)> {
        match &self.overlay {
            Some(DeckOverlay::Snippets(snippets)) => Some((snippets.epoch, snippets.revision)),
            _ => None,
        }
    }

    pub(crate) fn take_snippets_request(&mut self) -> Option<((u64, u64), Request)> {
        let Some(DeckOverlay::Snippets(snippets)) = &mut self.overlay else {
            return None;
        };
        snippets
            .pending
            .take()
            .map(|request| ((snippets.epoch, snippets.revision), request))
    }

    pub(crate) fn apply_snippets_response(
        &mut self,
        token: (u64, u64),
        response: Response,
    ) -> bool {
        let Some(DeckOverlay::Snippets(snippets)) = &mut self.overlay else {
            return false;
        };
        if (snippets.epoch, snippets.revision) != token {
            return false;
        }
        match response {
            Response::Loaded(Ok(catalog)) => {
                snippets.loaded = true;
                snippets.catalog = catalog;
                snippets.clamp_cursor();
                snippets.status = if snippets.catalog.snippets.is_empty() {
                    "No snippets yet · press Ctrl-N to create".into()
                } else {
                    format!("{} snippets", snippets.catalog.snippets.len())
                };
            }
            Response::Loaded(Err(error)) => {
                snippets.loaded = true;
                snippets.status = error;
            }
            Response::Saved(Ok(id)) => {
                if !matches!(snippets.mode, Mode::Edit(_)) {
                    return false;
                }
                snippets.finish_mutation(format!("Saved snippet '{id}'"));
            }
            Response::Saved(Err(error)) => {
                let Mode::Edit(editor) = &mut snippets.mode else {
                    return false;
                };
                editor.saving = false;
                match error {
                    SnippetSaveError::Conflict => editor.target = editor::Target::Conflict,
                    SnippetSaveError::Failed(message) => editor.error = Some(message),
                }
            }
            Response::Deleted(Ok(removed)) => {
                let Mode::ConfirmDelete { snippet, .. } = &snippets.mode else {
                    return false;
                };
                let id = snippet.id.clone();
                let scope = snippet.scope.as_str();
                let message = if removed {
                    format!("Deleted {scope} snippet '{id}'")
                } else {
                    format!("Snippet '{id}' already absent in {scope} catalog")
                };
                snippets.finish_mutation(message);
            }
            Response::Deleted(Err(error)) => {
                let Mode::ConfirmDelete {
                    deleting,
                    error: slot,
                    ..
                } = &mut snippets.mode
                else {
                    return false;
                };
                *deleting = false;
                *slot = Some(error);
            }
        }
        true
    }
}

fn prepare_snippet_save(editor: &mut Editor) -> Option<Request> {
    editor.close_confirm = None;
    let expected = match &editor.target {
        editor::Target::Conflict => {
            editor.start_copy();
            return None;
        }
        editor::Target::Edit(original) => Some(original.clone()),
        editor::Target::New | editor::Target::Copy => None,
    };
    match editor.validate() {
        Ok((scope, id, definition)) => {
            editor.error = None;
            editor.saving = true;
            Some(Request::Save {
                scope,
                id,
                definition,
                expected,
            })
        }
        Err(message) => {
            editor.error = Some(message);
            None
        }
    }
}

enum EditOutcome {
    Stay(Option<Request>),
    ReturnToList,
    CancelOverlay,
}

fn handle_edit_key(editor: &mut Editor, key: &Key) -> EditOutcome {
    use crate::usecase::application::controller::NoteCloseChoice;

    if let Some((choice, close_overlay)) = editor.close_confirm {
        let discard = if close_overlay {
            EditOutcome::CancelOverlay
        } else {
            EditOutcome::ReturnToList
        };
        return match key {
            Key::Left | Key::BackTab => {
                editor.close_confirm = Some((choice.shifted(false), close_overlay));
                EditOutcome::Stay(None)
            }
            Key::Right | Key::Tab => {
                editor.close_confirm = Some((choice.shifted(true), close_overlay));
                EditOutcome::Stay(None)
            }
            Key::Escape | Key::Char('k' | 'K') => {
                editor.close_confirm = None;
                EditOutcome::Stay(None)
            }
            Key::Char('s' | 'S') => EditOutcome::Stay(prepare_snippet_save(editor)),
            Key::Char('d' | 'D') => discard,
            Key::Enter => match choice {
                NoteCloseChoice::Save => EditOutcome::Stay(prepare_snippet_save(editor)),
                NoteCloseChoice::Discard => discard,
                NoteCloseChoice::KeepEditing => {
                    editor.close_confirm = None;
                    EditOutcome::Stay(None)
                }
            },
            _ => EditOutcome::Stay(None),
        };
    }
    match key {
        key if is_ctrl_n(key) && editor.target == editor::Target::Conflict => {
            editor.start_copy();
            EditOutcome::Stay(None)
        }
        Key::Escape => {
            if editor.is_dirty() {
                editor.close_confirm = Some((NoteCloseChoice::KeepEditing, false));
                EditOutcome::Stay(None)
            } else {
                EditOutcome::ReturnToList
            }
        }
        Key::Quit => {
            if editor.is_dirty() {
                editor.close_confirm = Some((NoteCloseChoice::KeepEditing, true));
                EditOutcome::Stay(None)
            } else {
                EditOutcome::CancelOverlay
            }
        }
        _ => EditOutcome::Stay(
            (is_ctrl_s(key) || editor.handle_field_key(key))
                .then(|| prepare_snippet_save(editor))
                .flatten(),
        ),
    }
}

pub(super) fn handle(snippets: &mut Snippets, key: &Key) -> OverlayIntent {
    if snippets.is_mutating() {
        return OverlayIntent::Stay;
    }
    if matches!(key, Key::Live(LiveTerminalAction::OpenSnippets)) {
        snippets.refresh();
        return OverlayIntent::Stay;
    }
    match &mut snippets.mode {
        Mode::Edit(editor) => match handle_edit_key(editor, key) {
            EditOutcome::Stay(Some(request)) => {
                snippets.revision = snippets.revision.wrapping_add(1);
                snippets.pending = Some(request);
                OverlayIntent::Stay
            }
            EditOutcome::Stay(None) => OverlayIntent::Stay,
            EditOutcome::ReturnToList => {
                snippets.mode = Mode::List;
                OverlayIntent::Stay
            }
            EditOutcome::CancelOverlay => {
                snippets.mode = Mode::List;
                OverlayIntent::Cancel
            }
        },
        Mode::ConfirmDelete {
            snippet,
            confirm,
            deleting,
            error,
        } => match key {
            Key::Left | Key::Right | Key::Tab | Key::BackTab => {
                *confirm = !*confirm;
                OverlayIntent::Stay
            }
            Key::Escape | Key::Char('n' | 'N') => {
                snippets.mode = Mode::List;
                OverlayIntent::Stay
            }
            Key::Quit => OverlayIntent::Cancel,
            Key::Enter if !*confirm => {
                snippets.mode = Mode::List;
                OverlayIntent::Stay
            }
            Key::Char('y' | 'Y') | Key::Enter => {
                *deleting = true;
                *error = None;
                snippets.revision = snippets.revision.wrapping_add(1);
                snippets.pending = Some(Request::Delete {
                    scope: snippet.scope,
                    id: snippet.id.clone(),
                    expected: definition_of(snippet),
                });
                OverlayIntent::Stay
            }
            _ => OverlayIntent::Stay,
        },
        Mode::List => snippets.handle_list_key(key),
    }
}

pub(super) fn render(
    deck: &WorkspaceDeck,
    snippets: &Snippets,
    height: usize,
    width: usize,
    base: &[String],
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, 96);
    let mut lines = vec![format!(
        "Workspace: {}",
        sanitize_presentation_line(&deck.active_path().display().to_string())
    )];
    if let Some(notice) = deck.notice() {
        lines.push(modal::error_line(
            &sanitize_presentation_line(notice),
            inner,
        ));
    }
    let reserved = modal::reserved_body_height(height, width, height);
    let title = match &snippets.mode {
        Mode::List => {
            render_list(snippets, &mut lines, reserved);
            "Prompt Snippets"
        }
        Mode::Edit(editor) => {
            let overhead = lines.len() + 9;
            let body_rows = reserved.saturating_sub(overhead).clamp(1, 12);
            editor.render_lines(&mut lines, inner, body_rows);
            if editor.first_field() == editor::EditorField::Title {
                "Edit Snippet"
            } else {
                "New Snippet"
            }
        }
        Mode::ConfirmDelete {
            snippet,
            confirm,
            deleting,
            error,
        } => {
            if let Some(message) = error {
                lines.push(modal::error_line(
                    &sanitize_presentation_line(message),
                    inner,
                ));
            }
            lines.push(format!(
                "Delete {} snippet '{}' ({})?",
                snippet.scope.as_str(),
                sanitize_presentation_line(snippet.id.as_str()),
                sanitize_presentation_line(display_title(snippet))
            ));
            if snippet.shadows_global {
                lines.push("The global snippet with the same ID will become active again.".into());
            }
            if *deleting {
                lines.push("Deleting snippet…".into());
            } else {
                lines.push(String::new());
                lines.push(modal::content_line(
                    &modal::confirm_yes_no_buttons(*confirm),
                    inner,
                ));
                lines.push(modal::footer(
                    "Enter: select · y: yes · Esc/n: no · ←→/Tab: choose",
                ));
            }
            "Delete Snippet"
        }
    };
    modal::render_over(height, width, base, title, inner, &lines)
}

fn render_list(snippets: &Snippets, lines: &mut Vec<String>, reserved: usize) {
    lines.push(modal::filter_line(
        snippets.input.value(),
        snippets.input.cursor(),
        snippets.input.selection(),
    ));
    lines.push(sanitize_presentation_line(&snippets.status));
    if let Some(feedback) = &snippets.feedback {
        lines.push(sanitize_presentation_line(feedback));
    }
    let rows = snippets.filtered();
    let available = reserved.saturating_sub(lines.len() + 1);
    if rows.is_empty() && snippets.loaded {
        lines.push("No matching snippets".into());
    } else {
        let preview_budget = if available >= 8 {
            5
        } else if available >= 3 {
            2
        } else {
            0
        };
        let max_rows = available.saturating_sub(preview_budget).clamp(1, 10);
        let (start, end) = modal::list_window(rows.len(), snippets.cursor, max_rows);
        for (index, snippet) in rows.iter().enumerate().take(end).skip(start) {
            let badge = if snippet.shadows_global {
                "workspace · overrides global"
            } else {
                snippet.scope.as_str()
            };
            lines.push(format!(
                "{} {} · {} [{}]",
                modal::selection_marker(index == snippets.cursor),
                sanitize_presentation_line(snippet.id.as_str()),
                sanitize_presentation_line(display_title(snippet)),
                badge
            ));
        }
        if preview_budget > 0
            && let Some(selected) = rows.get(snippets.cursor)
        {
            let max_preview_lines = preview_budget.saturating_sub(1);
            lines.push("Preview:".into());
            let total_lines = selected.body.lines().count();
            let show = if total_lines > max_preview_lines && max_preview_lines > 1 {
                max_preview_lines - 1
            } else {
                max_preview_lines
            };
            for preview_line in selected.body.lines().take(show) {
                lines.push(format!("  {}", sanitize_presentation_line(preview_line)));
            }
            if total_lines > show {
                lines.push(format!("  … +{} more line(s)", total_lines - show));
            }
        }
    }
    lines.push(modal::footer(
        "Enter insert · Ctrl-N new · Ctrl-E edit · Ctrl-X delete · Esc close",
    ));
}

#[cfg(test)]
mod tests;
