//! Read-only Git unified diff viewer modal overlay.

use unicode_segmentation::UnicodeSegmentation;
use usagi_core::domain::presentation_text::sanitize_presentation_line;

use crate::presentation::theme::{Role, Style};
use crate::presentation::widgets::{self, modal};
use crate::usecase::application::controller::{
    DiffDocument, DiffFile, DiffFileStatus, DiffLine, DiffLineKind, DiffMode, DiffOverlay,
    DiffPaneFocus,
};

const MIN_INNER_WIDTH: usize = 108;
const MIN_BODY_HEIGHT: usize = 24;
const HORIZONTAL_MARGIN: usize = 3;
const VERTICAL_MARGIN: usize = 2;
const SPLIT_MIN_INNER: usize = 96;
const SPLIT_LIST_MAX_WIDTH: usize = 36;
const SPLIT_RULE_WIDTH: usize = 3;
const HEAD_ROWS: usize = 2;

fn desired_inner_width(width: usize) -> usize {
    width
        .saturating_sub(4 + HORIZONTAL_MARGIN * 2)
        .max(MIN_INNER_WIDTH)
}

fn desired_body_height(height: usize) -> usize {
    height
        .saturating_sub(4 + VERTICAL_MARGIN * 2)
        .max(MIN_BODY_HEIGHT)
}

fn split_list_width(inner: usize) -> Option<usize> {
    (inner >= SPLIT_MIN_INNER).then(|| SPLIT_LIST_MAX_WIDTH.min(inner / 3))
}

/// Compose the Git Diff modal over an existing Home frame.
#[must_use]
pub fn render_over(
    height: usize,
    width: usize,
    base: &[String],
    state: &DiffOverlay,
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, desired_inner_width(width));
    let desired_body = desired_body_height(height);
    let body_height = modal::reserved_body_height(height, width, desired_body);
    let content_rows = body_height.saturating_sub(HEAD_ROWS + 1);

    let mut body = vec![mode_header(state, inner), summary_line(state, inner)];

    if let Some(error) = state.error() {
        body.push(modal::error_line(error.message.as_str(), inner));
    } else if let (false, Some(document)) = (state.is_loading(), state.document()) {
        if document.files.is_empty() {
            body.push(modal::empty_notice("No changes in this scope."));
        } else if let Some(list_width) = split_list_width(inner) {
            body.extend(render_split(
                state,
                document,
                list_width,
                inner,
                content_rows,
            ));
        } else {
            body.extend(render_single(state, document, inner, content_rows));
        }
    } else {
        body.push(modal::empty_notice("Loading Git diff…"));
    }

    body.push(modal::footer(
        "Tab focus · ↑↓/jk move · [/] hunk · ←→ pan · b mode · r refresh · Esc close",
    ));
    modal::render_body_over(height, width, base, "Git diff", inner, desired_body, body)
}

fn mode_header(state: &DiffOverlay, inner: usize) -> String {
    let base_label = state
        .document()
        .filter(|document| {
            !state.is_loading() && state.error().is_none() && document.mode == DiffMode::VsBase
        })
        .map_or("base", |document| document.base_label.as_str());
    let working = format_tab("Working tree", state.mode() == DiffMode::WorkingTree);
    let vs_base_text = format!("vs {}", sanitize_presentation_line(base_label));
    let vs_base = format_tab(&vs_base_text, state.mode() == DiffMode::VsBase);
    widgets::clip_to_width(&format!("{working}   {vs_base}"), inner)
}

fn format_tab(label: &str, active: bool) -> String {
    if active {
        Role::Accent.style().bold().paint(&format!("[{label}]"))
    } else {
        Style::new().dim().paint(label)
    }
}

fn summary_line(state: &DiffOverlay, inner: usize) -> String {
    let text = if state.error().is_some() {
        "Diff unavailable".to_owned()
    } else if let (false, Some(document)) = (state.is_loading(), state.document()) {
        let (additions, deletions) = document.totals();
        let count = document.files.len();
        let files_word = if count == 1 { "file" } else { "files" };
        let truncated = if document.truncated {
            " · truncated"
        } else {
            ""
        };
        let hunks = state.selected_file().map_or(String::new(), |file| {
            let n = file.hunk_lines.len();
            format!(" · {n} {}", if n == 1 { "hunk" } else { "hunks" })
        });
        format!("{count} {files_word} · +{additions} -{deletions}{hunks}{truncated}")
    } else {
        "Inspecting repository changes…".to_owned()
    };
    Style::new()
        .dim()
        .paint(&widgets::clip_to_width(&text, inner))
}

fn render_split(
    state: &DiffOverlay,
    document: &DiffDocument,
    list_width: usize,
    inner: usize,
    rows: usize,
) -> Vec<String> {
    let patch_width = inner.saturating_sub(list_width + SPLIT_RULE_WIDTH);
    let left = file_pane_rows(state, document, list_width, rows);
    let right = patch_pane_rows(state, patch_width, rows);
    let rule = Style::new().dim().paint("│");
    (0..rows)
        .map(|index| {
            let l = left.get(index).map_or("", String::as_str);
            let r = right.get(index).map_or("", String::as_str);
            format!("{} {rule} {r}", widgets::pad_to_width(l, list_width))
        })
        .collect()
}

fn render_single(
    state: &DiffOverlay,
    document: &DiffDocument,
    inner: usize,
    rows: usize,
) -> Vec<String> {
    match state.focus() {
        DiffPaneFocus::Files => file_pane_rows(state, document, inner, rows),
        DiffPaneFocus::Patch => patch_pane_rows(state, inner, rows),
    }
}

fn pane_heading(title: &str, focused: bool, width: usize) -> String {
    let clipped = widgets::clip_to_width(title, width);
    if focused {
        Role::Accent.style().bold().paint(&clipped)
    } else {
        Style::new().dim().paint(&clipped)
    }
}

fn file_pane_rows(
    state: &DiffOverlay,
    document: &DiffDocument,
    width: usize,
    rows: usize,
) -> Vec<String> {
    if rows == 0 {
        return Vec::new();
    }
    let mut out = vec![pane_heading(
        "Files",
        state.focus() == DiffPaneFocus::Files,
        width,
    )];
    let list_rows = rows.saturating_sub(1);
    if list_rows == 0 {
        return out;
    }
    let formatted = document
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            file_row(
                file,
                index == state.selected_file_index(),
                state.focus() == DiffPaneFocus::Files,
                width,
            )
        })
        .collect::<Vec<_>>();
    out.extend(modal::bounded_list_rows(
        &formatted,
        state.selected_file_index(),
        list_rows,
    ));
    out
}

fn status_badge(status: DiffFileStatus) -> String {
    let style = match status {
        DiffFileStatus::Added | DiffFileStatus::Untracked => Role::Success.style().bold(),
        DiffFileStatus::Modified => Role::Warning.style().bold(),
        DiffFileStatus::Deleted => Role::Danger.style().bold(),
        DiffFileStatus::Renamed => Role::Info.style().bold(),
    };
    style.paint(status.badge())
}

fn file_row(file: &DiffFile, selected: bool, focused: bool, width: usize) -> String {
    let marker = modal::selection_marker(selected);
    let badge = status_badge(file.status);
    let counts = format!("+{}/-{}", file.additions, file.deletions);
    let safe_path = sanitize_presentation_line(&file.path);
    let prefix = format!("{marker} {badge} ");
    let prefix_width = widgets::display_width(&prefix);
    let detail_width = width.saturating_sub(prefix_width);
    let counts_width = widgets::display_width(&counts);
    let detail = if detail_width > counts_width + 2 {
        let path_budget = detail_width - counts_width - 1;
        let clipped_path = widgets::clip_to_width(&safe_path, path_budget);
        format!("{clipped_path} {counts}")
    } else {
        widgets::clip_to_width(&format!("{safe_path} {counts}"), detail_width)
    };
    let styled_detail = if selected && focused {
        Style::new().bold().paint(&detail)
    } else {
        detail
    };
    widgets::clip_to_width(&format!("{prefix}{styled_detail}"), width)
}

fn patch_pane_rows(state: &DiffOverlay, width: usize, rows: usize) -> Vec<String> {
    if rows == 0 {
        return Vec::new();
    }
    let Some(file) = state.selected_file() else {
        return vec![Style::new().dim().paint("No file selected.")];
    };
    let header_text = format!(
        "{} (+{} -{})",
        sanitize_presentation_line(&file.path),
        file.additions,
        file.deletions
    );
    let mut out = vec![pane_heading(
        &header_text,
        state.focus() == DiffPaneFocus::Patch,
        width,
    )];
    let body_rows = rows.saturating_sub(1);
    if body_rows == 0 {
        return out;
    }
    if file.lines.is_empty() {
        out.push(Style::new().dim().paint("(no textual diff)"));
        return out;
    }
    out.extend(
        file.lines
            .iter()
            .skip(state.scroll())
            .take(body_rows)
            .map(|line| format_diff_line(line, state.horizontal(), width)),
    );
    out
}

fn pan_by_display_width(text: &str, skip_cols: usize) -> String {
    if skip_cols == 0 {
        return text.to_owned();
    }
    let mut skipped = 0;
    let mut out = String::new();
    for grapheme in text.graphemes(true) {
        let width = widgets::display_width(grapheme);
        if skipped < skip_cols {
            if skipped + width > skip_cols {
                out.push(' ');
            }
            skipped += width;
        } else {
            out.push_str(grapheme);
        }
    }
    out
}

fn format_diff_line(line: &DiffLine, horizontal: usize, width: usize) -> String {
    let safe = sanitize_presentation_line(&line.text);
    let panned = pan_by_display_width(&safe, horizontal);
    let clipped = widgets::clip_to_width(&panned, width);
    match line.kind {
        DiffLineKind::Added => Role::Success.style().paint(&clipped),
        DiffLineKind::Removed => Role::Danger.style().paint(&clipped),
        DiffLineKind::Hunk => Role::Info.style().bold().paint(&clipped),
        DiffLineKind::Header => Style::new().dim().paint(&clipped),
        DiffLineKind::Context => clipped,
    }
}

#[cfg(test)]
mod tests {
    use usagi_core::domain::id::{SessionId, WorkspaceId};

    use super::*;
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, SafeError, SafeMessage, Target, update,
    };

    fn plain(lines: &[String]) -> String {
        let mut out = String::new();
        for line in lines {
            let mut chars = line.chars().peekable();
            while let Some(ch) = chars.next() {
                if ch == '\u{1b}' && chars.peek() == Some(&'[') {
                    let _ = chars.next();
                    for next in chars.by_ref() {
                        if next == 'm' {
                            break;
                        }
                    }
                } else {
                    out.push(ch);
                }
            }
            out.push('\n');
        }
        out
    }

    fn loaded_state(document: DiffDocument) -> AppState {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        let request_id = state.diff_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Session(session),
                request_id,
                document,
            }),
        );
        state
    }

    #[test]
    fn renders_loading_error_and_empty_diff_states() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        let base = vec![" ".repeat(120); 32];

        let loading = plain(&render_over(32, 120, &base, state.diff_overlay().unwrap()));
        assert!(loading.contains("Git diff"));
        assert!(loading.contains("Loading Git diff…"));

        let request_id = state.diff_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffError {
                target: Target::Session(session),
                request_id,
                error: SafeError {
                    message: SafeMessage::new("Git failed"),
                    error_id: "diff-err".into(),
                },
            }),
        );
        let errored = plain(&render_over(32, 120, &base, state.diff_overlay().unwrap()));
        assert!(errored.contains("Git failed"));
        assert!(errored.contains("Diff unavailable"));

        let empty_state = loaded_state(DiffDocument {
            mode: DiffMode::WorkingTree,
            base_label: "HEAD".to_owned(),
            files: Vec::new(),
            truncated: false,
        });
        let empty = plain(&render_over(
            32,
            120,
            &base,
            empty_state.diff_overlay().unwrap(),
        ));
        assert!(empty.contains("No changes in this scope."));
    }

    fn rich_diff_document() -> DiffDocument {
        DiffDocument {
            mode: DiffMode::VsBase,
            base_label: "refs/heads/main".to_owned(),
            truncated: true,
            files: vec![
                DiffFile {
                    path: "src/lib.rs".to_owned(),
                    status: DiffFileStatus::Modified,
                    additions: 1,
                    deletions: 1,
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Header,
                            text: "diff --git a/src/lib.rs b/src/lib.rs".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Hunk,
                            text: "@@ -1,2 +1,2 @@".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Context,
                            text: " fn main() {}".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Removed,
                            text: "-old_line".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Added,
                            text: "+new_line".to_owned(),
                        },
                    ],
                    hunk_lines: vec![1],
                },
                DiffFile {
                    path: "src/added.rs".to_owned(),
                    status: DiffFileStatus::Added,
                    additions: 1,
                    deletions: 0,
                    lines: Vec::new(),
                    hunk_lines: Vec::new(),
                },
                DiffFile {
                    path: "src/deleted.rs".to_owned(),
                    status: DiffFileStatus::Deleted,
                    additions: 0,
                    deletions: 3,
                    lines: Vec::new(),
                    hunk_lines: Vec::new(),
                },
                DiffFile {
                    path: "src/renamed.rs".to_owned(),
                    status: DiffFileStatus::Renamed,
                    additions: 0,
                    deletions: 0,
                    lines: Vec::new(),
                    hunk_lines: Vec::new(),
                },
                DiffFile {
                    path: "src/untracked.rs".to_owned(),
                    status: DiffFileStatus::Untracked,
                    additions: 2,
                    deletions: 0,
                    lines: Vec::new(),
                    hunk_lines: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn renders_split_and_narrow_views_across_all_statuses_and_line_kinds() {
        let mut state = loaded_state(rich_diff_document());

        let wide_base = vec![" ".repeat(130); 34];
        let wide = plain(&render_over(
            34,
            130,
            &wide_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(wide.contains("[vs refs/heads/main]"));
        assert!(wide.contains("5 files · +4 -4 · 1 hunk · truncated"));
        assert!(wide.contains("src/lib.rs"));
        assert!(wide.contains("@@ -1,2 +1,2 @@"));
        assert!(wide.contains("+new_line"));
        assert!(wide.contains("-old_line"));

        // Narrow viewport shows Files first, then Patch after Tab.
        let narrow_base = vec![" ".repeat(76); 26];
        let narrow_files = plain(&render_over(
            26,
            76,
            &narrow_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(narrow_files.contains("Files"));
        assert!(narrow_files.contains("src/untracked.rs"));

        let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
        let narrow_patch = plain(&render_over(
            26,
            76,
            &narrow_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(narrow_patch.contains("src/lib.rs (+1 -1)"));
        assert!(narrow_patch.contains("+new_line"));
    }

    #[test]
    fn renders_empty_file_patch_and_tiny_viewports_safely() {
        let mut state = loaded_state(rich_diff_document());
        let wide_base = vec![" ".repeat(130); 34];

        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let empty_file = plain(&render_over(
            34,
            130,
            &wide_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(empty_file.contains("(no textual diff)"));

        let tiny_base = vec![" ".repeat(60); 6];
        let _ = render_over(6, 60, &tiny_base, state.diff_overlay().unwrap());
        let zero_rows_overlay = state.diff_overlay().unwrap();
        assert_eq!(
            file_pane_rows(
                zero_rows_overlay,
                zero_rows_overlay.document().unwrap(),
                40,
                0
            ),
            [] as [String; 0]
        );
        assert_eq!(
            file_pane_rows(
                zero_rows_overlay,
                zero_rows_overlay.document().unwrap(),
                40,
                1
            )
            .len(),
            1
        );
        assert_eq!(patch_pane_rows(zero_rows_overlay, 40, 0), [] as [String; 0]);
        assert_eq!(patch_pane_rows(zero_rows_overlay, 40, 1).len(), 1);

        let no_selection =
            DiffOverlay::loading(Target::Root(WorkspaceId::new()), DiffMode::WorkingTree);
        assert_eq!(patch_pane_rows(&no_selection, 40, 2).len(), 1);
    }

    #[test]
    fn renders_single_file_working_tree_tab_bold_highlight_cjk_pan_and_sanitization() {
        let mut state = loaded_state(DiffDocument {
            mode: DiffMode::WorkingTree,
            base_label: "HEAD".to_owned(),
            truncated: false,
            files: vec![DiffFile {
                path: "src/\x1b[31m\u{202e}one.rs".to_owned(),
                status: DiffFileStatus::Modified,
                additions: 1,
                deletions: 0,
                lines: vec![DiffLine {
                    kind: DiffLineKind::Added,
                    text: "+あいうえお\x1b[31m\u{202e}abc".to_owned(),
                }],
                hunk_lines: Vec::new(),
            }],
        });

        let wide_base = vec![" ".repeat(120); 28];
        let raw_lines = render_over(28, 120, &wide_base, state.diff_overlay().unwrap());
        let text = plain(&raw_lines);
        // WorkingTree mode must label the second tab "vs base", not "vs HEAD".
        assert!(text.contains("[Working tree]"));
        assert!(text.contains("vs base"));
        assert!(!text.contains("vs HEAD"));
        // Singular "1 file" and "0 hunks".
        assert!(text.contains("1 file · +1 -0 · 0 hunks"));
        // Raw ANSI/bidi payloads are neutralized.
        assert!(!text.contains('\u{202e}'));

        // Focused selected file row applies bold directly to the path/counts span (after badge reset).
        let row = file_row(
            state.diff_overlay().unwrap().selected_file().unwrap(),
            true,
            true,
            40,
        );
        assert!(
            row.contains("\x1b[1msrc/\u{fffd}[31m\u{fffd}one.rs +1/-0\x1b[0m"),
            "bold must wrap path+counts after inner resets: {row:?}"
        );
        // Tiny width hits the fallback detail clip branch cleanly.
        let tiny_row = file_row(
            state.diff_overlay().unwrap().selected_file().unwrap(),
            false,
            false,
            6,
        );
        assert!(widgets::display_width(&tiny_row) <= 6);

        // Display-width horizontal panning aligns CJK wide chars cleanly.
        assert_eq!(pan_by_display_width("あいうえおabc", 0), "あいうえおabc");
        assert_eq!(pan_by_display_width("あいうえおabc", 2), "いうえおabc");
        assert_eq!(pan_by_display_width("あいうえおabc", 1), " いうえおabc");

        // Reload and error clear stale summary totals instead of showing old counts.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        let reloading = plain(&render_over(
            28,
            120,
            &wide_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(reloading.contains("Inspecting repository changes…"));
        assert!(!reloading.contains("1 file"));

        let req_id = state.diff_overlay().unwrap().request_id();
        let target = state.diff_overlay().unwrap().target();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffError {
                target,
                request_id: req_id,
                error: SafeError {
                    message: SafeMessage::new("refresh failed"),
                    error_id: "diff-err".into(),
                },
            }),
        );
        let errored = plain(&render_over(
            28,
            120,
            &wide_base,
            state.diff_overlay().unwrap(),
        ));
        assert!(errored.contains("Diff unavailable"));
        assert!(errored.contains("refresh failed"));
        assert!(!errored.contains("1 file"));
    }
}
