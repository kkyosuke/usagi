//! Memory picker, exact-source reader, and CRUD editor, with stale response fences.
mod editor;

use super::{DeckOverlay, Key, OverlayIntent, WorkspaceDeck, modal};
use crate::presentation::knowledge_search::{Request, Response};
use crate::presentation::widgets::TextInput;
use crate::usecase::application::controller::AppKey;
use crate::usecase::application::knowledge_search::{Document, QUERY_LIMIT, Results};
use crate::usecase::terminal_input::LiveTerminalAction;
use editor::Editor;
use usagi_core::domain::presentation_text::sanitize_presentation_line;

const MAX_HORIZONTAL_OFFSET: usize = 524_288;
pub(crate) const SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(80);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    List,
    Read {
        document: Document,
        lines: Vec<String>,
        scroll: usize,
        horizontal: usize,
    },
    Edit(Box<Editor>),
    ConfirmDelete {
        document: Document,
        return_to_read: bool,
        confirm: bool,
        deleting: bool,
        error: Option<String>,
    },
}

enum EditOutcome {
    Stay(Option<Request>),
    StartCopy,
    CancelToOrigin(Option<Document>),
    CancelOverlay,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Search {
    input: TextInput,
    epoch: u64,
    revision: u64,
    pending: Option<Request>,
    dispatch_not_before: Option<std::time::Instant>,
    has_results: bool,
    results: Results,
    cursor: usize,
    mode: Mode,
    status: String,
    feedback: Option<String>,
}

fn is_ctrl_n(key: &Key) -> bool {
    matches!(key, Key::Char('\u{e}'))
        || matches!(key, Key::Passthrough(bytes) if bytes.as_slice() == [0x0e])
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

impl Search {
    fn opened(epoch: u64) -> Self {
        Self {
            epoch,
            pending: Some(Request::Search(String::new())),
            status: "Searching…".into(),
            ..Self::default()
        }
    }

    fn rows(&self) -> Vec<&Document> {
        self.results.documents.iter().collect()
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

    fn queue(&mut self, request: Request) {
        self.revision = self.revision.wrapping_add(1);
        self.pending = Some(request);
        self.dispatch_not_before = None;
    }

    fn queue_debounced_search(&mut self) {
        self.results = Results::default();
        self.has_results = false;
        self.mode = Mode::List;
        self.cursor = 0;
        self.feedback = None;
        self.status = "Searching…".into();
        self.revision = self.revision.wrapping_add(1);
        self.pending = Some(Request::Search(self.input.value().to_owned()));
        self.dispatch_not_before = Some(std::time::Instant::now() + SEARCH_DEBOUNCE);
    }

    fn fence(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.pending = None;
        self.dispatch_not_before = None;
    }

    fn refresh(&mut self) {
        self.results = Results::default();
        self.has_results = false;
        self.mode = Mode::List;
        self.cursor = 0;
        self.feedback = None;
        self.status = "Searching…".into();
        self.queue(Request::Search(self.input.value().to_owned()));
    }

    fn open_new_editor(&mut self) {
        self.fence();
        self.feedback = None;
        self.mode = Mode::Edit(Box::new(Editor::new_memory()));
        self.status = "New memory".into();
    }

    fn open_reader(&mut self, document: Document) {
        let path = document.path.clone();
        self.feedback = None;
        self.mode = Mode::Read {
            document,
            lines: Vec::new(),
            scroll: 0,
            horizontal: 0,
        };
        self.status = "Loading document…".into();
        self.queue(Request::Read(path));
    }

    fn open_delete_confirmation(&mut self, document: Document, return_to_read: bool) {
        let path = document.path.clone();
        self.fence();
        self.feedback = None;
        self.mode = Mode::ConfirmDelete {
            document,
            return_to_read,
            confirm: false,
            deleting: false,
            error: None,
        };
        self.status = format!("Delete {path}?");
    }

    fn prepare_editor_save(editor: &mut Editor) -> Option<Request> {
        editor.close_confirm = None;
        match editor.validate() {
            Ok(memory) => {
                let overwrite = editor.overwrite;
                editor.error = None;
                editor.saving = true;
                Some(Request::Save { memory, overwrite })
            }
            Err(message) => {
                editor.error = Some(message);
                None
            }
        }
    }

    fn cancel_to_origin(&mut self, origin: Option<Document>) {
        if let Some(document) = origin {
            self.open_reader(document);
        } else {
            self.mode = Mode::List;
            self.fence();
            self.status = self.summary();
        }
    }

    fn handle_read_navigation(
        lines: &[String],
        scroll: &mut usize,
        horizontal: &mut usize,
        key: &Key,
    ) {
        match key {
            Key::Up | Key::PageUp => {
                *scroll = scroll.saturating_sub(if matches!(key, Key::Up) { 1 } else { 10 });
            }
            Key::Down | Key::PageDown => {
                *scroll = scroll
                    .saturating_add(if matches!(key, Key::Down) { 1 } else { 10 })
                    .min(lines.len().saturating_sub(1));
            }
            Key::Home => *scroll = 0,
            Key::End => *scroll = lines.len().saturating_sub(1),
            Key::Left => *horizontal = horizontal.saturating_sub(10),
            Key::Right => *horizontal = horizontal.saturating_add(10).min(MAX_HORIZONTAL_OFFSET),
            _ => {}
        }
    }

    fn finish_mutation(&mut self, feedback: String) {
        self.results = Results::default();
        self.cursor = 0;
        self.mode = Mode::List;
        self.feedback = Some(feedback);
        self.has_results = false;
        self.status = "Searching…".into();
        self.queue(Request::Search(self.input.value().to_owned()));
    }

    fn handle_list_key(&mut self, key: &Key) -> OverlayIntent {
        let mut query_changed = false;
        match key {
            Key::Escape | Key::Quit => return OverlayIntent::Cancel,
            key if is_ctrl_n(key) => self.open_new_editor(),
            Key::CtrlX => {
                if let Some(document) = self.rows().get(self.cursor).copied().cloned() {
                    self.open_delete_confirmation(document, false);
                }
            }
            Key::Enter => {
                if let Some(document) = self.rows().get(self.cursor).copied().cloned() {
                    self.open_reader(document);
                }
            }
            Key::Up | Key::PageUp => {
                self.cursor =
                    self.cursor
                        .saturating_sub(if matches!(key, Key::Up) { 1 } else { 5 });
            }
            Key::Down | Key::PageDown => {
                self.cursor = self
                    .cursor
                    .saturating_add(if matches!(key, Key::Down) { 1 } else { 5 })
                    .min(self.rows().len().saturating_sub(1));
            }
            _ => query_changed = super::search_input::edit(&mut self.input, key, QUERY_LIMIT),
        }
        if query_changed {
            self.queue_debounced_search();
        }
        OverlayIntent::Stay
    }

    fn discard_outcome(editor: &mut Editor, close_overlay: bool) -> EditOutcome {
        if close_overlay {
            EditOutcome::CancelOverlay
        } else {
            EditOutcome::CancelToOrigin(editor.origin.take())
        }
    }

    fn handle_edit_key(editor: &mut Editor, key: &Key) -> EditOutcome {
        use crate::usecase::application::controller::NoteCloseChoice;

        if let Some((choice, close_overlay)) = editor.close_confirm {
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
                Key::Char('s' | 'S') => EditOutcome::Stay(Self::prepare_editor_save(editor)),
                Key::Char('d' | 'D') => Self::discard_outcome(editor, close_overlay),
                Key::Enter => match choice {
                    NoteCloseChoice::Save => EditOutcome::Stay(Self::prepare_editor_save(editor)),
                    NoteCloseChoice::Discard => Self::discard_outcome(editor, close_overlay),
                    NoteCloseChoice::KeepEditing => {
                        editor.close_confirm = None;
                        EditOutcome::Stay(None)
                    }
                },
                _ => EditOutcome::Stay(None),
            };
        }
        match key {
            key if editor.overwrite && is_ctrl_n(key) => EditOutcome::StartCopy,
            Key::Escape => {
                if editor.is_dirty() {
                    editor.close_confirm = Some((NoteCloseChoice::KeepEditing, false));
                    EditOutcome::Stay(None)
                } else {
                    EditOutcome::CancelToOrigin(editor.origin.take())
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
                    .then(|| Self::prepare_editor_save(editor))
                    .flatten(),
            ),
        }
    }

    pub(super) fn handle(&mut self, key: &Key) -> OverlayIntent {
        if self.is_mutating() {
            return OverlayIntent::Stay;
        }
        if matches!(key, Key::Live(LiveTerminalAction::OpenKnowledgeSearch)) {
            if !self.is_editing_or_deleting() {
                self.refresh();
            }
            return OverlayIntent::Stay;
        }
        match &mut self.mode {
            Mode::Edit(editor) => match Self::handle_edit_key(editor, key) {
                EditOutcome::Stay(Some(request)) => {
                    self.status = "Saving memory…".into();
                    self.queue(request);
                    OverlayIntent::Stay
                }
                EditOutcome::Stay(None) => OverlayIntent::Stay,
                EditOutcome::StartCopy => {
                    editor.start_copy();
                    self.fence();
                    self.status = "Choose an unused name for the copy".into();
                    OverlayIntent::Stay
                }
                EditOutcome::CancelToOrigin(origin) => {
                    self.cancel_to_origin(origin);
                    OverlayIntent::Stay
                }
                EditOutcome::CancelOverlay => OverlayIntent::Cancel,
            },
            Mode::ConfirmDelete {
                document,
                return_to_read,
                confirm,
                deleting,
                error,
            } => match key {
                Key::Left | Key::Right | Key::Tab | Key::BackTab => {
                    *confirm = !*confirm;
                    OverlayIntent::Stay
                }
                Key::Char('y' | 'Y') => {
                    let target = document.clone();
                    *deleting = true;
                    *error = None;
                    self.status = "Deleting memory…".into();
                    self.queue(Request::Delete(target));
                    OverlayIntent::Stay
                }
                Key::Enter => {
                    if *confirm {
                        let target = document.clone();
                        *deleting = true;
                        *error = None;
                        self.status = "Deleting memory…".into();
                        self.queue(Request::Delete(target));
                    } else {
                        let origin = (*return_to_read).then(|| document.clone());
                        self.cancel_to_origin(origin);
                    }
                    OverlayIntent::Stay
                }
                Key::Char('n' | 'N') | Key::Escape => {
                    let origin = (*return_to_read).then(|| document.clone());
                    self.cancel_to_origin(origin);
                    OverlayIntent::Stay
                }
                Key::Quit => OverlayIntent::Cancel,
                _ => OverlayIntent::Stay,
            },
            Mode::Read {
                document,
                lines,
                scroll,
                horizontal,
            } => {
                match key {
                    Key::Escape => self.cancel_to_origin(None),
                    Key::Quit => return OverlayIntent::Cancel,
                    Key::Char('e' | 'E') => {
                        let path = document.path.clone();
                        self.status = "Loading memory for edit…".into();
                        self.queue(Request::Load(path));
                    }
                    key if matches!(key, Key::Char('n' | 'N')) || is_ctrl_n(key) => {
                        self.open_new_editor();
                    }
                    Key::CtrlX => {
                        let document = document.clone();
                        self.open_delete_confirmation(document, true);
                    }
                    _ => Self::handle_read_navigation(lines, scroll, horizontal, key),
                }
                OverlayIntent::Stay
            }
            Mode::List => self.handle_list_key(key),
        }
    }

    fn summary(&self) -> String {
        format!(
            "{} results · {} omitted · {} unavailable (max 100)",
            self.results.documents.len(),
            self.results.omitted,
            self.results.errors.len()
        )
    }

    fn status_with_feedback(&self) -> String {
        match &self.feedback {
            Some(feedback) => format!("{feedback} · {}", self.summary()),
            None => self.summary(),
        }
    }
}

impl WorkspaceDeck {
    pub(crate) fn open_knowledge_search(&mut self) {
        self.notice = None;
        if let Some(DeckOverlay::Knowledge(search)) = &mut self.overlay {
            if !search.is_editing_or_deleting() {
                search.refresh();
            }
            return;
        }
        self.knowledge_epoch = self.knowledge_epoch.wrapping_add(1);
        self.overlay = Some(DeckOverlay::Knowledge(Box::new(Search::opened(
            self.knowledge_epoch,
        ))));
    }

    pub(crate) fn knowledge_search_token(&self) -> Option<(u64, u64)> {
        match &self.overlay {
            Some(DeckOverlay::Knowledge(search)) => Some((search.epoch, search.revision)),
            _ => None,
        }
    }

    pub(crate) fn take_knowledge_request_due(
        &mut self,
        now: std::time::Instant,
    ) -> Option<((u64, u64), Request)> {
        let Some(DeckOverlay::Knowledge(search)) = &mut self.overlay else {
            return None;
        };
        if search.dispatch_not_before.is_some_and(|until| now < until) {
            return None;
        }
        search.dispatch_not_before = None;
        let request = search.pending.take()?;
        Some(((search.epoch, search.revision), request))
    }

    #[cfg(test)]
    pub(crate) fn take_knowledge_request(&mut self) -> Option<((u64, u64), Request)> {
        self.take_knowledge_request_due(std::time::Instant::now() + SEARCH_DEBOUNCE)
    }

    pub(crate) fn apply_knowledge_response(
        &mut self,
        token: (u64, u64),
        response: Response,
    ) -> bool {
        let Some(DeckOverlay::Knowledge(search)) = &mut self.overlay else {
            return false;
        };
        if (search.epoch, search.revision) != token {
            return false;
        }
        match response {
            Response::Search(results) if matches!(search.mode, Mode::List) => {
                search.results = results;
                search.has_results = true;
                search.cursor = search.cursor.min(search.rows().len().saturating_sub(1));
                search.status = search.status_with_feedback();
            }
            Response::Read(result) => {
                let Mode::Read {
                    document,
                    lines,
                    scroll,
                    ..
                } = &mut search.mode
                else {
                    return false;
                };
                match result {
                    Ok(preview) => {
                        *document = preview.document;
                        let read_lines = preview.lines;
                        let needle = search.input.value().to_lowercase();
                        *scroll = read_lines
                            .iter()
                            .position(|line| line.to_lowercase().contains(&needle))
                            .unwrap_or(0);
                        search.status =
                            format!("{} lines · current file (max 512 KiB)", read_lines.len());
                        *lines = read_lines;
                    }
                    Err(error) => search.status = error,
                }
            }
            Response::Loaded(result) => {
                let Mode::Read { document, .. } = &search.mode else {
                    return false;
                };
                match result {
                    Ok(memory) => {
                        let origin = document.clone();
                        search.status = format!("Editing {}", memory.name);
                        search.mode = Mode::Edit(Box::new(Editor::existing(memory, origin)));
                    }
                    Err(error) => search.status = error,
                }
            }
            Response::Saved(result) => {
                let Mode::Edit(editor) = &mut search.mode else {
                    return false;
                };
                match result {
                    Ok(saved) => search.finish_mutation(format!("Saved memory '{}'", saved.name)),
                    Err(error) => {
                        editor.saving = false;
                        editor.error = Some(error);
                        search.status = "Save failed".into();
                    }
                }
            }
            Response::Deleted(result) => {
                let Mode::ConfirmDelete {
                    document,
                    deleting,
                    error,
                    ..
                } = &mut search.mode
                else {
                    return false;
                };
                match result {
                    Ok(removed) => {
                        let path = document.path.clone();
                        search.finish_mutation(if removed {
                            format!("Deleted {path}")
                        } else {
                            format!("Memory already absent: {path}")
                        });
                    }
                    Err(err) => {
                        *deleting = false;
                        *error = Some(err);
                        search.status = "Delete failed".into();
                    }
                }
            }
            Response::Search(_) => return false,
        }
        true
    }
}

fn render_list(search: &Search, inner: usize, reserved: usize, body: &mut Vec<String>) {
    body.push(modal::filter_line(
        search.input.value(),
        search.input.cursor(),
        search.input.selection(),
    ));
    let show_subtitle = reserved >= body.len() + 4;
    if show_subtitle {
        body.push("Memory · Ctrl-O m refresh".to_owned());
    }
    body.extend(
        search
            .results
            .errors
            .iter()
            .map(|error| modal::error_line(&sanitize_presentation_line(error), inner)),
    );
    let rows = search.rows();
    let show_path = rows.get(search.cursor).is_some() && reserved >= body.len() + 3;
    let visible = reserved
        .saturating_sub(body.len() + 1 + usize::from(show_path))
        .clamp(1, 25);
    let (start, end) = modal::list_window(rows.len(), search.cursor, visible);
    if rows.is_empty() && search.has_results && search.pending.is_none() {
        body.push("No matching memories".into());
    }
    for (index, document) in rows.iter().enumerate().take(end).skip(start) {
        body.push(format!(
            "{} {} · {}",
            modal::selection_marker(index == search.cursor),
            sanitize_presentation_line(&document.title),
            sanitize_presentation_line(&document.detail)
        ));
    }
    if show_path && let Some(document) = rows.get(search.cursor) {
        body.push(sanitize_presentation_line(&document.path));
    }
    body.push(modal::footer(
        "Enter read · Ctrl-N new · Ctrl-X delete · Esc close · ↑↓ select",
    ));
}

pub(super) fn render(
    deck: &WorkspaceDeck,
    search: &Search,
    height: usize,
    width: usize,
    base: &[String],
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, 110);
    let mut body = vec![
        sanitize_presentation_line(&format!("Workspace: {}", deck.active_path().display())),
        sanitize_presentation_line(&search.status),
    ];
    if let Some(notice) = deck.notice() {
        body.push(modal::error_line(
            &sanitize_presentation_line(notice),
            inner,
        ));
    }
    let reserved = modal::reserved_body_height(height, width, height);
    let title = match &search.mode {
        Mode::Read {
            document,
            lines,
            scroll,
            horizontal,
        } => {
            body.push(sanitize_presentation_line(&document.title));
            body.push(sanitize_presentation_line(&document.path));
            let visible = reserved.saturating_sub(body.len() + 1).clamp(1, 25);
            body.extend(lines.iter().enumerate().skip(*scroll).take(visible).map(
                |(index, line)| {
                    format!(
                        "{}: {}",
                        index + 1,
                        unicode_segmentation::UnicodeSegmentation::graphemes(
                            sanitize_presentation_line(line).as_str(),
                            true
                        )
                        .skip(*horizontal)
                        .collect::<String>()
                    )
                },
            ));
            body.push(modal::footer(
                "e edit · n new · Ctrl-X delete · Esc results · ↑↓ scroll · ←→ pan",
            ));
            "Search Memory"
        }
        Mode::Edit(editor) => {
            let overhead = body.len() + 9;
            let body_rows = reserved.saturating_sub(overhead).clamp(1, 14);
            editor.render_lines(&mut body, inner, body_rows);
            if editor.overwrite {
                "Edit Memory"
            } else {
                "New Memory"
            }
        }
        Mode::ConfirmDelete {
            document,
            confirm,
            deleting,
            error,
            ..
        } => {
            if let Some(err) = error {
                body.push(modal::error_line(&sanitize_presentation_line(err), inner));
            }
            body.push(sanitize_presentation_line(&format!(
                "Delete memory \"{}\"?",
                document.title
            )));
            body.push(sanitize_presentation_line(&document.path));
            if *deleting {
                body.push("Deleting memory…".into());
            } else {
                body.push("This removes the markdown file and updates MEMORY.md.".into());
                body.push(String::new());
                body.push(modal::content_line(
                    &modal::confirm_yes_no_buttons(*confirm),
                    inner,
                ));
                body.push(modal::footer(
                    "Enter: select · y: yes · Esc/n: no · ←→/Tab: choose",
                ));
            }
            "Delete Memory"
        }
        Mode::List => {
            render_list(search, inner, reserved, &mut body);
            "Search Memory"
        }
    };
    modal::render_body_over(height, width, base, title, inner, body.len(), body)
}

#[cfg(test)]
mod tests;
