//! Note scratchpad and environment editor overlays.
//!
//! Both surfaces are pure renderers over controller-owned draft state. Their
//! persistence is deliberately handled by controller effects, keeping the
//! workspace state and settings owners outside presentation.

use crate::presentation::theme::Role;
use crate::presentation::widgets::modal;
use crate::usecase::application::controller::{
    EnvironmentEditor, NoteCloseChoice, NoteEditor, NoteSection, ROLE_EDITOR_VIEWPORT_LINES,
    RoleEditor, RoleEditorScope,
};
use usagi_core::usecase::env::EnvScope;

const INNER_WIDTH: usize = 62;
const MAX_ROWS: usize = 8;
const NOTES_BODY_HEIGHT: usize = 16;

fn error_line(error: Option<&str>) -> Option<String> {
    error.map(|message| {
        Role::Danger
            .style()
            .bold()
            .paint(&format!("  Error: {message}"))
    })
}

fn note_list_body(editor: &NoteEditor) -> Vec<String> {
    let mut lines = vec![modal::caption("note · todos · decisions")];
    let section = if editor.section() == NoteSection::Todos {
        "todos"
    } else {
        "decisions"
    };
    lines.push(modal::heading(&format!("[{section}]")));
    if editor.section() == NoteSection::Todos {
        if editor.scratchpad().todos().is_empty() {
            lines.push(modal::empty_notice("(no todos)"));
        }
        lines.extend(
            editor
                .scratchpad()
                .todos()
                .iter()
                .take(MAX_ROWS)
                .map(|todo| {
                    let mark = if todo.done { "x" } else { " " };
                    let text = usagi_core::domain::presentation_text::sanitize_presentation_line(
                        &todo.text,
                    );
                    modal::content_line(&format!("[{mark}] {text}"), INNER_WIDTH)
                }),
        );
    } else {
        if editor.scratchpad().decisions().is_empty() {
            lines.push(modal::empty_notice("(no decisions)"));
        }
        lines.extend(
            editor
                .scratchpad()
                .decisions()
                .iter()
                .rev()
                .take(MAX_ROWS)
                .map(|decision| {
                    let text = usagi_core::domain::presentation_text::sanitize_presentation_line(
                        &decision.text,
                    );
                    modal::content_line(
                        &format!("{}  {text}", decision.at.format("%Y-%m-%d %H:%M")),
                        INNER_WIDTH,
                    )
                }),
        );
    }
    if !editor.draft().is_empty() {
        let draft =
            usagi_core::domain::presentation_text::sanitize_presentation_line(editor.draft());
        lines.push(String::new());
        lines.push(Role::Warning.style().paint(&format!("  draft: {draft}")));
    }
    if let Some(line) = error_line(editor.error().map(|error| error.message.as_str())) {
        lines.push(String::new());
        lines.push(line);
    }
    lines.push(String::new());
    lines.push(modal::footer("Esc: close   Save: persist"));
    modal::fixed_body(lines, NOTES_BODY_HEIGHT)
}

fn memo_body(editor: &NoteEditor, body_height: usize, inner_width: usize) -> Vec<String> {
    let mut lines = vec![modal::caption("Shared with agent")];
    if editor.confirmation() {
        let save_label = if let Some(note) = editor.conflict_preview() {
            if note.is_empty() {
                lines.push(modal::heading("Memo cleared elsewhere"));
            } else {
                lines.push(modal::heading("Memo changed · saved version"));
                let (preview, _) = wrapped_memo(
                    &note,
                    0,
                    inner_width.saturating_sub(modal::BODY_INDENT_WIDTH),
                    false,
                );
                let rows = body_height.saturating_sub(4);
                let truncated = preview.len() > rows;
                for row in preview
                    .iter()
                    .take(rows.saturating_sub(usize::from(truncated)))
                {
                    lines.push(modal::content_line(row, inner_width));
                }
                if truncated {
                    lines.push(modal::caption("… preview only"));
                }
            }
            "Overwrite"
        } else {
            lines.push(modal::heading("Save changes before closing?"));
            "Save"
        };
        let buttons = [
            (NoteCloseChoice::Save, save_label),
            (NoteCloseChoice::Discard, "Discard"),
            (NoteCloseChoice::KeepEditing, "Keep editing"),
        ]
        .into_iter()
        .map(|(choice, label)| {
            if editor.close_choice() == choice {
                Role::Accent.style().bold().paint(&format!("[{label}]"))
            } else {
                label.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
        if body_height == 1 {
            return vec![modal::content_line(&buttons, inner_width)];
        }
        lines.push(modal::content_line(&buttons, inner_width));
        lines.push(modal::footer("←→ select  Enter confirm  Esc edit"));
        return fit_memo_body(lines, body_height);
    }
    let (source, cursor_line) = wrapped_memo(
        editor.draft(),
        editor.source().cursor(),
        inner_width.saturating_sub(modal::BODY_INDENT_WIDTH),
        !editor.loading_state() && !editor.read_failed() && !editor.saving(),
    );
    let max_rows = MAX_ROWS.min(body_height.saturating_sub(5)).max(1);
    let start = cursor_line.saturating_sub(max_rows - 1);
    for line in source.iter().skip(start).take(max_rows) {
        lines.push(modal::content_line(line, inner_width));
    }
    if source.len() > start + max_rows {
        lines.push(modal::caption("↓ more"));
    } else if start > 0 {
        lines.push(modal::caption("↑ more"));
    }
    if let Some(line) = error_line(editor.error().map(|error| error.message.as_str())) {
        lines.push(line);
    }
    lines.push(String::new());
    lines.push(modal::caption(if editor.loading_state() {
        "Loading…"
    } else if editor.read_failed() {
        "Could not load memo"
    } else if editor.saving() {
        "Saving…"
    } else if editor.modified() {
        "Unsaved changes"
    } else {
        "Saved"
    }));
    lines.push(modal::footer(if editor.read_failed() {
        "Enter: retry   Esc: close"
    } else if inner_width < 54 {
        "Ctrl-S: save  Enter: ↵  Esc: close"
    } else {
        "Ctrl-S: save and close   Enter: newline   Esc: cancel"
    }));
    fit_memo_body(lines, body_height)
}

// Wrap before styling so ANSI and the caret marker never count as text cells.
// Byte offsets stay tied to the draft, including tabs (rendered as one space).
fn wrapped_memo(
    value: &str,
    cursor: usize,
    width: usize,
    show_cursor: bool,
) -> (Vec<String>, usize) {
    use crate::presentation::widgets::{block_caret, display_width};
    use unicode_segmentation::UnicodeSegmentation;

    let width = width.max(2);
    let mut rows = Vec::new();
    let mut offset = 0;
    let mut caret_row = 0;
    for logical in value.split('\n') {
        let mut start = 0;
        let mut cells = 0;
        let mut segments = Vec::new();
        for (index, grapheme) in logical.grapheme_indices(true) {
            let size = if grapheme == "\t" {
                1
            } else {
                display_width(grapheme)
            };
            if cells + size > width && index > start {
                segments.push((start, &logical[start..index]));
                start = index;
                cells = 0;
            }
            cells += size;
        }
        segments.push((start, &logical[start..]));
        if cells >= width && cursor == offset + logical.len() {
            segments.push((logical.len(), ""));
        }
        let last = segments.len() - 1;
        for (index, (start, segment)) in segments.into_iter().enumerate() {
            let local_start = offset + start;
            let is_caret = cursor >= local_start
                && (cursor < local_start + segment.len()
                    || (index == last && cursor == local_start + segment.len()));
            let line = usagi_core::domain::presentation_text::sanitize_presentation_line(segment);
            let style = Role::Accent.style();
            if is_caret {
                caret_row = rows.len();
            }
            rows.push(if is_caret && show_cursor {
                let caret_offset =
                    usagi_core::domain::presentation_text::sanitize_presentation_line(
                        &segment[..(cursor - local_start).min(segment.len())],
                    )
                    .len();
                block_caret(&line, caret_offset, &style)
            } else {
                style.paint(&line)
            });
        }
        offset += logical.len() + 1;
    }
    (rows, caret_row)
}

/// The Switch preview and editor use the same compact border and pane width.
pub(super) fn memo_card(
    editor: &NoteEditor,
    width: usize,
    height: usize,
    label: &str,
) -> Vec<String> {
    let inner = width.saturating_sub(4);
    let label = usagi_core::domain::presentation_text::sanitize_presentation_line(label);
    modal::compact_boxed(
        &Role::Accent
            .style()
            .bold()
            .paint(&format!("Memo · {label} · editing")),
        inner,
        &memo_body(
            editor,
            height.saturating_sub(2).min(NOTES_BODY_HEIGHT),
            inner,
        ),
    )
}

fn fit_memo_body(mut lines: Vec<String>, height: usize) -> Vec<String> {
    let footer = lines.pop().unwrap_or_default();
    let status = lines.pop().unwrap_or_default();
    lines.truncate(height.saturating_sub(2));
    lines.resize(height.saturating_sub(2), String::new());
    if height > 1 {
        lines.push(status);
    }
    if height > 0 {
        lines.push(footer);
    }
    lines
}

/// Render a memo with the selected session's visible label in the title.
#[must_use]
pub fn render_notes_for_over(
    height: usize,
    width: usize,
    base: &[String],
    editor: &NoteEditor,
    label: &str,
) -> Vec<String> {
    let (normalized_height, normalized_width) =
        crate::presentation::widgets::normalize_size(height, width);
    // On a tiny terminal, use the background margins for status and shortcuts.
    let body_height =
        modal::reserved_body_height(normalized_height, normalized_width, NOTES_BODY_HEIGHT)
            .max(normalized_height.saturating_sub(4).min(2));
    let label = usagi_core::domain::presentation_text::sanitize_presentation_line(label);
    let body = if editor.section() == NoteSection::Note {
        memo_body(
            editor,
            body_height,
            INNER_WIDTH.min(normalized_width.saturating_sub(6)),
        )
    } else {
        note_list_body(editor)
    };
    modal::render_over(
        height,
        width,
        base,
        &format!("Memo · {label}"),
        INNER_WIDTH,
        &body,
    )
}

/// Render the environment editor over an existing Home frame without replacing its background.
#[must_use]
pub fn render_environment_over(
    height: usize,
    width: usize,
    base: &[String],
    editor: &EnvironmentEditor,
) -> Vec<String> {
    if let Some(choice) = editor.close_confirm() {
        let body = modal::draft_close_prompt_lines(choice, INNER_WIDTH);
        return modal::render_over(height, width, base, "Environment", INNER_WIDTH, &body);
    }
    if !editor.can_edit() {
        let body = if editor.is_saving() {
            vec![modal::caption("Saving environment…")]
        } else if let Some(error) = editor.error() {
            vec![
                Role::Danger
                    .style()
                    .paint(&modal::content_line(error.message.as_str(), INNER_WIDTH)),
                modal::footer("Esc: close   Reopen the editor to retry"),
            ]
        } else {
            vec![modal::caption("Loading environment…")]
        };
        return modal::render_over(height, width, base, "Environment", INNER_WIDTH, &body);
    }
    let scope = match editor.scope() {
        EnvScope::Global => usagi_core::usecase::settings::SettingsScope::Global,
        EnvScope::Workspace => usagi_core::usecase::settings::SettingsScope::Workspace,
    };
    super::config::render_environment_source_over(
        height,
        width,
        base,
        super::config::EnvironmentSource {
            scope,
            value: editor.draft(),
            cursor: editor.cursor(),
            error: editor.error().map(|error| error.message.as_str()),
            save_focused: editor.is_save_focused(),
        },
    )
}

/// Render the lossless TOML role editor. Validation failures remain inline and
/// leave the complete source available for correction.
#[must_use]
pub fn render_roles_over(
    height: usize,
    width: usize,
    base: &[String],
    editor: &RoleEditor,
) -> Vec<String> {
    let reserved = modal::reserved_body_height(height, width, 18);
    let scope = match editor.scope() {
        RoleEditorScope::Global => "global",
        RoleEditorScope::Workspace => "workspace",
    };
    let mut lines = vec![modal::caption(&format!(
        "{scope} roles.toml · versioned TOML"
    ))];
    if let Some(choice) = editor.close_confirm() {
        lines.extend(modal::draft_close_prompt_lines(choice, INNER_WIDTH));
        return modal::render_over(
            height,
            width,
            base,
            "Roles",
            INNER_WIDTH,
            &modal::fixed_body(lines, reserved),
        );
    }
    let error = error_line(editor.error().map(|error| error.message.as_str()));
    let chrome = 1 + usize::from(error.is_some()) + 2;
    let viewport_lines = reserved
        .saturating_sub(chrome)
        .min(ROLE_EDITOR_VIEWPORT_LINES);
    if editor.is_loading() {
        lines.push(modal::empty_notice("(loading…)"));
    } else if viewport_lines > 0 {
        let source = editor.source();
        let cursor = editor.cursor().min(source.len());
        let cursor_line = source[..cursor]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let cursor_line_start = source[..cursor].rfind('\n').map_or(0, |index| index + 1);
        let start = if viewport_lines < ROLE_EDITOR_VIEWPORT_LINES
            && cursor_line >= editor.scroll_top() + viewport_lines
        {
            cursor_line + 1 - viewport_lines
        } else {
            editor.scroll_top()
        };
        let content_width = INNER_WIDTH.saturating_sub(modal::BODY_INDENT_WIDTH);
        let style = Role::Accent.style();
        lines.extend(
            source
                .split('\n')
                .enumerate()
                .skip(start)
                .take(viewport_lines)
                .map(|(line_index, line)| {
                    let clean =
                        usagi_core::domain::presentation_text::sanitize_presentation_line(line);
                    let rendered = if line_index == cursor_line && !editor.is_saving() {
                        let caret_offset =
                            usagi_core::domain::presentation_text::sanitize_presentation_line(
                                &line[..(cursor - cursor_line_start).min(line.len())],
                            )
                            .len();
                        crate::presentation::widgets::windowed_block_caret(
                            &clean,
                            caret_offset,
                            content_width,
                            &style,
                        )
                    } else {
                        clean
                    };
                    modal::content_line(&rendered, INNER_WIDTH)
                }),
        );
    }
    if let Some(line) = error {
        lines.push(line);
    }
    lines.push(modal::footer(if editor.is_saving() {
        "Saving…"
    } else {
        "Ctrl-S: validate + save   Tab: scope   Esc: close"
    }));
    lines.push(modal::footer(
        "←→↑↓: move   Home/End: edge   PgUp/PgDn: page",
    ));
    modal::render_over(
        height,
        width,
        base,
        "Roles",
        INNER_WIDTH,
        &modal::fixed_body(lines, reserved),
    )
}

#[cfg(test)]
mod tests {
    use super::{render_environment_over, render_notes_for_over, render_roles_over};
    use crate::presentation::widgets::{display_width, strip_ansi};
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, Effect, EnvironmentEntry, NoteSection,
        RoleEditorScope, SafeError, SafeMessage, Target, update,
    };
    use chrono::{TimeZone, Utc};
    use usagi_core::domain::id::{SessionId, WorkspaceId};
    use usagi_core::domain::note::{Scratchpad, SessionDecision, SessionTodo};
    use usagi_core::usecase::env::EnvScope;

    fn base() -> Vec<String> {
        (0..24)
            .map(|row| format!("home-row-{row}-{}", ".".repeat(72)))
            .collect()
    }

    #[test]
    fn memo_wrap_keeps_caret_on_boundaries_and_preserves_unicode_and_tabs() {
        use super::wrapped_memo;
        use crate::presentation::frame::INPUT_CURSOR_MARKER;
        for (value, cursor, width, expected, caret_row) in [
            ("abcdef", 2, 2, vec!["ab", "cd", "ef"], 1),
            ("abcd", 4, 2, vec!["ab", "cd", " "], 2),
            ("日本語", 6, 4, vec!["日本", "語"], 1),
            ("a\tb", 2, 2, vec!["a ", "b"], 1),
            ("e\u{301}x", 0, 2, vec!["e\u{301}x"], 0),
            ("a\n\nb", 2, 4, vec!["a", " ", "b"], 1),
            ("", 0, 0, vec![" "], 0),
        ] {
            let (rows, actual) = wrapped_memo(value, cursor, width, true);
            assert_eq!(actual, caret_row);
            assert_eq!(
                rows.iter().map(|s| strip_ansi(s)).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                rows.iter()
                    .filter(|s| s.contains(INPUT_CURSOR_MARKER))
                    .count(),
                1
            );
            assert!(rows[caret_row].contains(INPUT_CURSOR_MARKER));
        }
        let (rows, caret) = wrapped_memo("abcdef", 1, 2, false);
        assert_eq!(caret, 0);
        assert!(rows.iter().all(|s| !s.contains(INPUT_CURSOR_MARKER)));
    }

    #[test]
    fn memo_card_keeps_its_draft_when_resize_leaves_room_only_for_borders_or_footer() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, vec![SessionId::new()]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('n')));
        let editor = state.note_editor().unwrap();
        let draft = editor.draft().to_owned();
        for height in [2, 3, 4] {
            let frame = super::memo_card(editor, 40, height, "session");
            assert_eq!(frame.len(), height);
            assert!(frame.iter().all(|line| display_width(line) <= 40));
            if height == 3 {
                assert!(frame.iter().any(|line| line.contains("Ctrl-S")));
            }
        }
        assert_eq!(editor.draft(), draft);
    }

    fn memo_with_draft() -> (AppState, Target) {
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut state = AppState::home(WorkspaceId::new(), vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target,
                scratchpad: Scratchpad::default(),
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Paste("draft".into())));
        (state, target)
    }

    #[test]
    fn memo_conflict_previews_the_stored_version_safely_and_defaults_to_keep_editing() {
        let (mut state, target) = memo_with_draft();
        for (current, expected) in [
            (Some("Agent\u{1b} edit\r\nnext\nthird".into()), "Agent edit"),
            (Some("short update".into()), "short update"),
            (Some("\u{1b}\u{202e}".into()), "\u{fffd}"),
            (None, "Memo cleared elsewhere"),
        ] {
            let _ = update(&mut state, AppEvent::Key(AppKey::SaveNotes));
            let request_id = state.note_editor().unwrap().request_id();
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::NotesConflict {
                    request_id,
                    target,
                    current,
                }),
            );
            let editor = state.note_editor().unwrap();
            assert_eq!(editor.draft(), "draft");
            let card = super::memo_card(editor, 40, 8, "memo");
            let rendered = strip_ansi(&card.join("\n"));
            assert!(rendered.contains(expected), "{rendered}");
            assert!(
                rendered.contains("Overwrite Discard [Keep editing]"),
                "{rendered}"
            );
            let tiny = super::memo_card(editor, 40, 3, "memo");
            assert!(strip_ansi(&tiny.join("\n")).contains("[Keep editing]"));
            let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        }
    }

    #[test]
    fn memo_overwrite_after_session_removal_shows_the_error_and_keeps_the_draft() {
        let (mut state, target) = memo_with_draft();
        let _ = update(&mut state, AppEvent::Key(AppKey::SaveNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesConflict {
                request_id,
                target,
                current: Some("Agent edit".into()),
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Right));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Sessions(vec![])),
        );
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Enter)),
            [] as [Effect; 0]
        );
        let editor = state.note_editor().unwrap();
        assert_eq!(editor.draft(), "draft");
        let card = super::memo_card(editor, 60, 10, "memo");
        let rendered = strip_ansi(&card.join("\n"));
        assert!(rendered.contains("no longer available"), "{rendered}");
        assert!(rendered.contains("draft"), "{rendered}");
    }

    #[test]
    fn memo_editor_keeps_caret_status_and_footer_visible_and_labels_the_session() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('n')));
        let request_id = state.note_editor().unwrap().request_id();
        let loading = super::render_notes_for_over(
            24,
            80,
            &base(),
            state.note_editor().unwrap(),
            "issue-123",
        )
        .join("\n");
        assert!(loading.contains("Loading"));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesError {
                request_id,
                target: Target::Session(session),
                error: SafeError {
                    message: SafeMessage::new("Could not read memo"),
                    error_id: "memo-read".into(),
                },
            }),
        );
        let failed = super::render_notes_for_over(
            24,
            80,
            &base(),
            state.note_editor().unwrap(),
            "issue-123",
        )
        .join("\n");
        assert!(failed.contains("Could not read memo") && failed.contains("Enter: retry"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target: Target::Session(session),
                scratchpad: Scratchpad {
                    note: Some(format!(
                        "{}\n{}",
                        "line\n".repeat(12),
                        "長いメモ".repeat(35)
                    )),
                    ..Default::default()
                },
            }),
        );
        for (height, width) in [(24, 80), (12, 40), (6, 20)] {
            let frame = super::render_notes_for_over(
                height,
                width,
                &base(),
                state.note_editor().unwrap(),
                "issue-123",
            );
            let plain = frame
                .iter()
                .map(|line| crate::presentation::widgets::strip_ansi(line))
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(frame.len(), height);
            assert!(frame.iter().all(|line| display_width(line) <= width));
            assert!(plain.contains("Ctrl-S"), "{plain}");
            if width == 80 {
                assert!(plain.contains("issue-123"));
                assert!(plain.contains("↑ more"));
            }
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let confirmation = super::render_notes_for_over(
            24,
            80,
            &base(),
            state.note_editor().unwrap(),
            "issue-123",
        )
        .join("\n");
        assert!(confirmation.contains("Save changes"));
        assert!(confirmation.contains("Keep editing"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
        assert!(
            super::render_notes_for_over(
                24,
                80,
                &base(),
                state.note_editor().unwrap(),
                "issue-123"
            )
            .join("\n")
            .contains("Saving")
        );
    }

    #[test]
    fn overlays_keep_background_visible_and_render_editor_values() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target: Target::Session(session),
                scratchpad: Scratchpad::default(),
            }),
        );
        let empty_notes =
            render_notes_for_over(0, 0, &base(), state.note_editor().unwrap(), "session");
        let notes_height = empty_notes
            .iter()
            .filter(|line| line.contains('│') || line.contains('┌') || line.contains('└'))
            .count();
        assert!(empty_notes.join("\n").contains("Saved"));
        assert_eq!(empty_notes.len(), 24);
        for (section, expected) in [
            (NoteSection::Todos, "no todos"),
            (NoteSection::Decisions, "no decisions"),
        ] {
            let _ = update(
                &mut state,
                AppEvent::Key(AppKey::SelectNoteSection(section)),
            );
            assert!(
                render_notes_for_over(24, 80, &base(), state.note_editor().unwrap(), "session")
                    .join("\n")
                    .contains(expected)
            );
        }
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SelectNoteSection(NoteSection::Note)),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target: Target::Session(session),
                scratchpad: Scratchpad {
                    note: Some("remember this\nand this".into()),
                    todos: vec![SessionTodo::new("first"), SessionTodo::new("second")],
                    decisions: vec![SessionDecision::new(
                        Utc.with_ymd_and_hms(2026, 7, 13, 12, 0, 0).unwrap(),
                        "keep the port boundary",
                    )],
                },
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SetNoteDraft("draft survives".into())),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesError {
                request_id,
                target: Target::Session(session),
                error: SafeError {
                    message: SafeMessage::new("Could not save notes"),
                    error_id: "safe-notes".into(),
                },
            }),
        );
        let notes = render_notes_for_over(24, 80, &base(), state.note_editor().unwrap(), "session");
        assert!(notes[0].starts_with("home-row-0-"));
        assert!(notes.join("\n").contains("draft survives"));
        assert!(notes.join("\n").contains("Could not save notes"));
        assert!(notes.iter().all(|line| display_width(line) == 80));
        assert_eq!(
            notes_height,
            notes
                .iter()
                .filter(|line| line.contains('│') || line.contains('┌') || line.contains('└'))
                .count()
        );
        for (section, expected) in [
            (NoteSection::Todos, "first"),
            (NoteSection::Decisions, "keep the port boundary"),
        ] {
            let _ = update(
                &mut state,
                AppEvent::Key(AppKey::SelectNoteSection(section)),
            );
            let frame =
                render_notes_for_over(24, 80, &base(), state.note_editor().unwrap(), "session");
            assert!(frame.join("\n").contains(expected));
        }
    }

    #[test]
    fn memo_scroll_and_legacy_list_drafts_survive_default_size_rendering() {
        let session = SessionId::new();
        let mut state = AppState::home(WorkspaceId::new(), vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                request_id,
                target: Target::Session(session),
                scratchpad: Scratchpad {
                    note: Some("\t日本語のメモ\n".repeat(12)),
                    ..Default::default()
                },
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
        let top =
            super::render_notes_for_over(0, 0, &base(), state.note_editor().unwrap(), "issue-123");
        assert_eq!(top.len(), 24);
        assert!(top.join("\n").contains("↓ more"));
        assert!(top.join("\n").contains("Saved"));
        assert!(!top.join("\n").contains('\t'));
        for section in [NoteSection::Todos, NoteSection::Decisions] {
            let _ = update(
                &mut state,
                AppEvent::Key(AppKey::SelectNoteSection(section)),
            );
            let _ = update(
                &mut state,
                AppEvent::Key(AppKey::SetNoteDraft("pending list item".into())),
            );
            let _ = update(&mut state, AppEvent::Key(AppKey::SaveNotes));
            let request_id = state.note_editor().unwrap().request_id();
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::NotesError {
                    request_id,
                    target: Target::Session(session),
                    error: SafeError {
                        message: SafeMessage::new("Could not save notes"),
                        error_id: "safe-notes".into(),
                    },
                }),
            );
            let frame = super::render_notes_for_over(
                24,
                80,
                &base(),
                state.note_editor().unwrap(),
                "issue-123",
            )
            .join("\n");
            assert!(frame.contains("draft: pending list item"));
            assert!(frame.contains("Could not save notes"));
        }
    }

    #[test]
    fn uneditable_environment_never_displays_a_partial_draft_or_offers_save() {
        for (open, submit, scope, value) in [
            (
                AppKey::OpenOverview,
                AppKey::SubmitOverview("env global".to_owned()),
                EnvScope::Global,
                "first\nOTHER=second",
            ),
            (
                AppKey::OpenCloseupOverlay,
                AppKey::SubmitCloseup("env".to_owned()),
                EnvScope::Workspace,
                "first\u{7}second",
            ),
        ] {
            let mut state = AppState::home(WorkspaceId::new(), vec![SessionId::new()]);
            let _ = update(&mut state, AppEvent::Key(open));
            let _ = update(&mut state, AppEvent::Key(submit));
            let loading =
                render_environment_over(24, 80, &base(), state.environment_editor().unwrap());
            assert!(loading.join("\n").contains("Loading environment"));
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                    scope,
                    entries: vec![EnvironmentEntry {
                        name: "PRIVATE".to_owned(),
                        value: value.to_owned(),
                    }],
                    inherited: Vec::new(),
                }),
            );
            for key in [
                AppKey::Paste("NEW=data".to_owned()),
                AppKey::Tab,
                AppKey::Enter,
                AppKey::SaveRoles,
                AppKey::SaveEnvironment,
            ] {
                assert_eq!(update(&mut state, AppEvent::Key(key)), [] as [Effect; 0]);
            }
            let editor = state.environment_editor().unwrap();
            assert!(!editor.is_loading() && !editor.is_dirty());
            assert_eq!(editor.draft(), "");
            let frame = render_environment_over(24, 80, &base(), editor).join("\n");
            assert!(frame.contains("settings.json") && frame.contains("Esc: close"));
            assert!(!frame.contains("PRIVATE") && !frame.contains("first"));
            assert!(!frame.contains("Save"));
            let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
            assert!(state.environment_editor().is_none());
        }
    }

    #[test]
    fn environment_explicit_clear_survives_escape_and_a_failed_save() {
        let mut state = AppState::home(WorkspaceId::new(), Vec::new());
        let scope = EnvScope::Workspace;
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenEnvironment));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope,
                entries: vec![EnvironmentEntry {
                    name: "A".into(),
                    value: "1".into(),
                }],
                inherited: Vec::new(),
            }),
        );
        for _ in 0..3 {
            let _ = update(&mut state, AppEvent::Key(AppKey::Backspace));
        }
        let save = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
        assert_eq!(
            save,
            vec![Effect::SaveEnvironment {
                scope,
                entries: Vec::new()
            }]
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let editor = state.environment_editor().unwrap();
        assert!(
            render_environment_over(24, 80, &base(), editor)
                .join("\n")
                .contains("Saving environment")
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentError {
                scope,
                error: SafeError {
                    message: SafeMessage::new("Save failed"),
                    error_id: "save-failed".to_owned(),
                },
            }),
        );
        let editor = state.environment_editor().unwrap();
        assert!(editor.is_dirty() && editor.error().is_some());
        assert_eq!(update(&mut state, AppEvent::Key(AppKey::SaveRoles)), save);
    }

    #[test]
    fn closeup_environment_overlay_matches_workspace_config_editor() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, vec![SessionId::new()]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenCloseupOverlay));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitCloseup("env".to_owned())),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope: EnvScope::Workspace,
                entries: vec![EnvironmentEntry {
                    name: "RUST_LOG".to_owned(),
                    value: "debug".to_owned(),
                }],
                inherited: vec![EnvironmentEntry {
                    name: "GLOBAL_TOKEN".to_owned(),
                    value: "op://vault/item/token".to_owned(),
                }],
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentError {
                scope: EnvScope::Workspace,
                error: SafeError {
                    message: SafeMessage::new("Could not save environment"),
                    error_id: "safe-closeup-environment".to_owned(),
                },
            }),
        );

        let frame = render_environment_over(40, 80, &base(), state.environment_editor().unwrap())
            .join("\n");
        assert!(frame.contains("workspace env only (global values stay unchanged)"));
        assert!(frame.contains("one NAME=value binding per line"));
        assert!(frame.contains("RUST_LOG=debug"));
        assert!(frame.contains("Could not save environment"));
        assert!(!frame.contains("GLOBAL_TOKEN"));
        assert!(frame.contains("[ Save ]"));
        assert!(frame.contains("Ctrl-S: save"));
        assert!(frame.contains("Enter: newline/save   Tab: switch   Esc: cancel"));
        assert!(frame.contains("\u{1b}[37;48;5;236m"));
        let save_row = frame
            .lines()
            .map(strip_ansi)
            .find(|line| line.contains("[ Save ]"))
            .unwrap();
        assert_eq!(
            display_width(&save_row[..save_row.find("[ Save ]").unwrap()]) + 4,
            40,
            "Closeup Save must be centered in an 80-column frame"
        );
        let rows = frame.lines().map(strip_ansi).collect::<Vec<_>>();
        let save_index = rows
            .iter()
            .position(|line| line.contains("[ Save ]"))
            .unwrap();
        let footer_index = rows
            .iter()
            .position(|line| line.contains("Ctrl-S: save"))
            .unwrap();
        assert_eq!(footer_index, save_index + 2);
    }

    #[test]
    fn overview_environment_overlays_match_config_editors() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("env".to_owned())),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope: EnvScope::Workspace,
                entries: vec![EnvironmentEntry {
                    name: "RUST_LOG".to_owned(),
                    value: "debug".to_owned(),
                }],
                inherited: Vec::new(),
            }),
        );
        let workspace_frame =
            render_environment_over(40, 80, &base(), state.environment_editor().unwrap())
                .join("\n");
        assert!(workspace_frame.contains("workspace env only (global values stay unchanged)"));
        assert!(workspace_frame.contains("RUST_LOG=debug"));
        assert!(workspace_frame.contains("[ Save ]"));
        assert!(!workspace_frame.contains("Tab: global"));

        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("env global".to_owned())),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::EnvironmentLoaded {
                scope: EnvScope::Global,
                entries: Vec::new(),
                inherited: Vec::new(),
            }),
        );
        let global_frame =
            render_environment_over(40, 80, &base(), state.environment_editor().unwrap())
                .join("\n");
        assert!(global_frame.contains("global env (inherited by every workspace)"));
        assert!(global_frame.contains("Ctrl-S: save"));
        assert!(global_frame.contains("[ Save ]"));
        assert!(!global_frame.contains("Tab: workspace"));

        // Dirty Escape renders the shared Save / Discard / Keep editing modal.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('X')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let confirm = render_environment_over(40, 80, &base(), state.environment_editor().unwrap())
            .join("\n");
        assert!(confirm.contains("Save changes before closing?"));
        assert!(confirm.contains("[Keep editing]"));
    }

    #[test]
    fn role_editor_renders_lossless_source_and_inline_validation_error() {
        let mut state = AppState::home(WorkspaceId::new(), Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("roles global".into())),
        );
        let loading = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(loading.contains("loading"));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RolesLoaded {
                scope: RoleEditorScope::Global,
                source: "# comment\nversion = 1\n".into(),
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::SaveRoles));
        let saving = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(saving.contains("Saving"));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RolesError {
                scope: RoleEditorScope::Global,
                error: SafeError {
                    message: SafeMessage::new("invalid default role"),
                    error_id: "roles-invalid".into(),
                },
            }),
        );
        let frame = render_roles_over(24, 80, &base(), state.role_editor().unwrap());
        let text = frame.join("\n");
        assert!(text.contains("# comment"));
        assert!(text.contains("invalid default role"));
        assert!(frame.iter().all(|line| display_width(line) == 80));

        let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
        let workspace = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(workspace.contains("workspace roles.toml"));

        let source = (0..30)
            .map(|line| format!("line-{line:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RolesLoaded {
                scope: RoleEditorScope::Workspace,
                source,
            }),
        );
        let tail = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(!tail.contains("line-00"));
        assert!(tail.contains("line-29"));
        let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
        let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
        let head = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(head.contains("line-00"));
        assert!(!head.contains("line-29"));
        assert!(head.contains("PgUp/PgDn"));

        // Short height re-centers viewport on cursor line; ultra-short keeps footer without panic.
        let short_tail = render_roles_over(
            12,
            80,
            &vec![String::new(); 12],
            state.role_editor().unwrap(),
        )
        .join("\n");
        assert!(short_tail.contains("line-29"));
        assert!(short_tail.contains("Ctrl-S: validate + save"));
        let tiny = render_roles_over(9, 80, &vec![String::new(); 9], state.role_editor().unwrap())
            .join("\n");
        assert!(tiny.contains("Ctrl-S: validate + save"));

        // Dirty Escape renders the shared Save / Discard / Keep editing modal.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('!')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let confirm = render_roles_over(24, 80, &base(), state.role_editor().unwrap()).join("\n");
        assert!(confirm.contains("Save changes before closing?"));
        assert!(confirm.contains("[Keep editing]"));
    }
}
