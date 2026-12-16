//! Workspace artifacts presented in the same compact list shape as Pull Requests.

use crate::presentation::theme::{Role, Style};
use crate::presentation::widgets::{self, modal};
use crate::usecase::application::controller::{ArtifactAction, PreviewFileFilter, PreviewOverlay};

const INNER_WIDTH: usize = 90;
const BODY_HEIGHT: usize = 15;

/// Project the validated storage path into session, retention state, and name.
fn columns(path: &str, filter: PreviewFileFilter) -> (&str, &str, &str) {
    if let Some(relative) = path.strip_prefix(".usagi/sessions/")
        && let Some((session, name)) = relative.split_once("/artifacts/")
    {
        return (session, "active", name);
    }
    if let Some(relative) = path.strip_prefix(".usagi/artifacts/")
        && let Some((session, snapshot)) = relative.split_once('/')
        && let Some((_, name)) = snapshot.split_once('/')
    {
        return (session, "retained", name);
    }
    (
        if filter == PreviewFileFilter::AllArtifacts {
            "workspace"
        } else {
            "this session"
        },
        "active",
        path.strip_prefix("artifacts/").unwrap_or(path),
    )
}

fn row(path: &str, filter: PreviewFileFilter, selected: bool, inner: usize) -> String {
    let (session, status, name) = columns(path, filter);
    let session_width = 16.min(inner / 3);
    let session = widgets::pad_to_width(
        &widgets::clip_to_width(session, session_width),
        session_width,
    );
    let status = if status == "retained" {
        Role::Feature.style()
    } else {
        Role::Success.style()
    }
    .paint(&format!("{status:<9}"));
    let name = name
        .split_once('/')
        .filter(|(directory, _)| {
            usagi_core::domain::workspace_layout::is_artifact_bundle(directory)
        })
        .map_or(name, |(_, filename)| filename);
    let name = Role::Accent.style().bold().paint(name);
    modal::content_line(
        &format!(
            "{} {session} {status} {name}",
            modal::selection_marker(selected)
        ),
        inner,
    )
}

/// Status stays inside the owning modal, where the request was made.
pub(crate) fn open_feedback(state: &PreviewOverlay, inner: usize) -> Option<String> {
    let open = state.artifact_open()?;
    Some(if let Some(error) = open.error() {
        let mut message = error.message.as_str().to_owned();
        if state.path().is_none() && error.error_id == "preview-native-format" {
            message.push_str(" Press Tab for a text preview.");
        }
        modal::error_line(&message, inner)
    } else {
        let message = match open.action() {
            ArtifactAction::CompleteDirectory(_) if open.is_opening() => "Looking for folders…",
            ArtifactAction::CompleteDirectory(_) => "No matching folders.",
            ArtifactAction::SaveTo(_) if open.is_opening() => "Saving file…",
            ArtifactAction::SaveTo(directory) => &format!("Saved to {directory}"),
            ArtifactAction::CopyPath if open.is_opening() => "Copying path…",
            ArtifactAction::CopyPath => "Path copied.",
            ArtifactAction::Open if open.is_opening() => "Opening in external app…",
            ArtifactAction::Open if open.is_unconfirmed() => {
                "Open result unconfirmed. Check the external app."
            }
            ArtifactAction::Open => "Open request sent.",
        };
        modal::content_line(&Style::new().dim().paint(message), inner)
    })
}

fn body(state: &PreviewOverlay, height: usize, inner: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let feedback = open_feedback(state, inner).filter(|_| height > 0);
    let footer = height > 1 || (height > 0 && feedback.is_none());
    let hints = modal::footer(
        "↑↓ move  Enter open  Tab preview  Ctrl-S save  Ctrl-C copy path  type filter  Esc close",
    );
    let split = inner < widgets::display_width(&hints) && height >= 6;
    if height >= 4 {
        lines.push(modal::caption(state.file_filter().label()));
        lines.push(format!(
            "{}  {}",
            modal::filter_line(state.filter(), state.filter().len(), None),
            Style::new().dim().paint(&format!(
                "{}/{} artifacts",
                state.visible_len(),
                state.total_files()
            )),
        ));
        if height >= 6 && !(split && height <= 8 && feedback.is_some()) {
            lines.push(modal::caption("session          state      artifact"));
        }
    }
    let detail = height >= 7 && state.selected_file().is_some();
    let purpose = state.selected_purpose().filter(|_| detail && height >= 8);
    let capacity = height.saturating_sub(
        lines.len()
            + usize::from(purpose.is_some())
            + usize::from(footer)
            + usize::from(split)
            + usize::from(detail)
            + usize::from(feedback.is_some()),
    );
    if capacity > 0 {
        if state.is_loading() {
            lines.push(modal::empty_notice("Loading artifacts…"));
        } else if let Some(error) = state.error() {
            lines.push(modal::error_line(error.message.as_str(), inner));
        } else if state.visible_len() == 0 {
            lines.push(modal::empty_notice(if state.filter().is_empty() {
                "No deliverables yet. List review files in artifacts/.index.json."
            } else {
                "No matching artifacts. Backspace edits the filter."
            }));
        } else {
            lines.extend(modal::bounded_list_rows_with(
                state.visible_len(),
                state.selected(),
                capacity,
                |index| {
                    row(
                        state.candidate_at(index).unwrap().path(),
                        state.file_filter(),
                        index == state.selected(),
                        inner,
                    )
                },
            ));
        }
    }
    if let Some(feedback) = feedback {
        lines.push(feedback);
    }
    if detail {
        // The full storage location distinguishes repeated snapshots of a file.
        lines.push(modal::content_line(
            &Style::new().dim().paint(state.selected_file().unwrap()),
            inner,
        ));
    }
    if let Some(purpose) = purpose {
        lines.push(modal::content_line(&format!("Review: {purpose}"), inner));
    }
    if split {
        lines.push(modal::footer("↑↓ move  Enter open  Tab preview  Esc close"));
        lines.push(modal::footer("Ctrl-S save  Ctrl-C copy path  type filter"));
    } else if footer {
        lines.push(if inner < widgets::display_width(&hints) {
            modal::footer("Ctrl-S save  Ctrl-C copy path  Enter open")
        } else {
            hints
        });
    }
    lines
}

/// Compose a session or workspace artifact list over the Home frame.
#[must_use]
pub fn render_over(
    height: usize,
    width: usize,
    base: &[String],
    state: &PreviewOverlay,
) -> Vec<String> {
    let inner = modal::modal_inner_width(width, INNER_WIDTH);
    if let Some(prompt) = state.save_prompt() {
        let directory = &prompt.directory;
        let input = widgets::windowed_block_caret(
            directory.value(),
            directory.cursor(),
            inner.saturating_sub(modal::BODY_INDENT_WIDTH),
            &Role::Accent.style(),
        );
        let status = if let Some(error) = prompt.error {
            modal::error_line(error, inner)
        } else if !prompt.matches.is_empty() {
            modal::caption(
                &prompt
                    .matches
                    .iter()
                    .take(6)
                    .map(|name| format!("{name}/"))
                    .collect::<Vec<_>>()
                    .join("  "),
            )
        } else {
            open_feedback(state, inner)
                .unwrap_or_else(|| modal::caption("Existing folder, e.g. ~/Downloads"))
        };
        let pending = state.artifact_open().is_some_and(|open| {
            open.is_opening() && matches!(open.action(), ArtifactAction::SaveTo(_))
        });
        let name = prompt.path.rsplit('/').next().unwrap_or_default();
        return modal::render_body_over(
            height,
            width,
            base,
            &format!("Save a copy · {name}"),
            INNER_WIDTH,
            4,
            vec![
                modal::content_line(&input, inner),
                status,
                modal::caption("Keeps the name. No overwrite."),
                modal::footer(if pending {
                    "Esc hide"
                } else {
                    "Tab complete  Enter save  Esc cancel"
                }),
            ],
        );
    }
    let body_height = modal::reserved_body_height(height, width, BODY_HEIGHT);
    modal::render_body_over(
        height,
        width,
        base,
        "Artifacts",
        INNER_WIDTH,
        BODY_HEIGHT,
        body(state, body_height, inner),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::widgets::{display_width, strip_ansi};
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, Effect, PreviewFileFilter, SafeError,
        SafeMessage, Target, update,
    };
    use usagi_core::domain::id::{SessionId, WorkspaceId};

    fn loaded(paths: Vec<String>) -> AppState {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, vec![SessionId::new()]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("artifact".into())),
        );
        let request_id = state.preview_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewLoaded {
                purposes: std::collections::BTreeMap::new(),
                target: Target::Root(workspace),
                request_id,
                path: None,
                filter: PreviewFileFilter::AllArtifacts,
                files: paths,
                changed: Vec::new(),
                lines: Vec::new(),
            }),
        );
        state
    }

    fn frame(state: &AppState, height: usize, width: usize) -> Vec<String> {
        render_over(
            height,
            width,
            &vec!["background".repeat(width); height],
            state.preview_overlay().unwrap(),
        )
    }

    fn text(state: &AppState) -> String {
        frame(state, 24, 100)
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn direct_artifact_open_shows_the_row_through_native_completion() {
        use crate::usecase::application::controller::ArtifactOpenOutcome;
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        for target in [Target::Root(workspace), Target::Session(session)] {
            let mut state = AppState::home(workspace, vec![session]);
            let path = "artifacts/report.md".to_owned();
            let _ = update(
                &mut state,
                AppEvent::OpenArtifact {
                    target,
                    path: path.clone(),
                },
            );
            let overlay = state.preview_overlay().unwrap();
            assert!(!overlay.is_loading());
            assert_eq!(overlay.selected_file(), Some(path.as_str()));
            let request_id = overlay.artifact_open().unwrap().request_id();
            let filter = overlay.file_filter();
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                    target,
                    request_id,
                    path,
                    filter,
                    result: Ok(ArtifactOpenOutcome::Sent),
                }),
            );
            let screen = text(&state);
            assert!(screen.contains("Open request sent."));
            assert!(screen.contains("report.md"));
            assert!(!screen.contains("Loading artifacts"));
        }
    }

    #[test]
    fn published_file_shows_its_name_and_selected_review_purpose() {
        let path = format!("artifacts/review-{}/spec.md", "a".repeat(64));
        let mut state = loaded(Vec::new());
        let overlay = state.preview_overlay().unwrap();
        let event = BackendEvent::PreviewLoaded {
            target: overlay.target(),
            request_id: overlay.request_id(),
            path: None,
            filter: PreviewFileFilter::AllArtifacts,
            files: vec![path.clone()],
            changed: vec![],
            lines: vec![],
            purposes: [(path, "Check permissions".to_owned())].into(),
        };
        let _ = update(&mut state, AppEvent::Backend(event));
        let screen = text(&state);
        assert!(screen.contains("spec.md"));
        assert!(screen.contains("Review: Check permissions"));
    }

    #[test]
    fn storage_paths_show_session_retention_and_artifact_names() {
        assert_eq!(
            columns("artifacts/design.md", PreviewFileFilter::Artifacts),
            ("this session", "active", "design.md")
        );
        assert_eq!(
            columns("odd.md", PreviewFileFilter::Artifacts),
            ("this session", "active", "odd.md")
        );
        assert_eq!(
            columns(
                "artifacts/workspace-member-removal/index.html",
                PreviewFileFilter::AllArtifacts
            ),
            ("workspace", "active", "workspace-member-removal/index.html")
        );
        let state = loaded(vec![
            "artifacts/workspace-member-removal/index.html".into(),
            ".usagi/sessions/alpha/artifacts/design.md".into(),
            ".usagi/artifacts/beta/00000000-0000-4000-8000-000000000000/chart.png".into(),
        ]);
        let rendered = text(&state);
        for expected in [
            "Artifacts",
            "alpha",
            "beta",
            "active",
            "retained",
            "design.md",
            "chart.png",
            "workspace",
            "workspace-member-removal/index.html",
            "Enter open",
            "Tab preview",
            "3/3 artifacts",
        ] {
            assert!(rendered.contains(expected), "{rendered}");
        }
        assert!(state.preview_overlay().unwrap().pane().path().is_none());
        assert!(state.preview_overlay().unwrap().candidate_at(100).is_none());
    }

    #[test]
    fn selection_scrolls_within_the_box_and_keeps_controls_visible() {
        let mut state = loaded(
            (0..30)
                .map(|index| format!(".usagi/sessions/調査/artifacts/report-{index:02}.md"))
                .collect(),
        );
        for _ in 0..29 {
            let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        }
        let rendered = text(&state);
        assert!(rendered.contains("report-29.md"));
        assert!(rendered.contains("↑"));
        assert!(rendered.contains("Enter open"));
        let wide = frame(&state, 13, 95);
        assert!(wide.iter().any(|row| row.contains("Enter open")
            && row.contains("Ctrl-S save")
            && row.contains("Ctrl-C copy path")
            && row.contains("Esc close")));
        let standard = frame(&state, 12, 80).join("\n");
        for hint in [
            "↑↓ move",
            "Ctrl-C copy path",
            "Ctrl-S save",
            "type filter",
            "Esc close",
        ] {
            assert!(standard.contains(hint), "{standard}");
        }
        let narrow = frame(&state, 12, 50);
        assert_eq!(narrow.len(), 12);
        assert!(narrow.iter().all(|line| display_width(line) == 50));
        assert!(narrow.join("\n").contains("Enter open"));
        assert!(narrow.join("\n").contains("Ctrl-C copy path"));
        assert!(narrow.join("\n").contains("Ctrl-S save"));
        for height in [0, 4, 8, 9, 24] {
            let _ = frame(&state, height, 100);
        }
        assert_eq!(
            body(state.preview_overlay().unwrap(), 0, 40),
            [] as [String; 0]
        );
        assert!(
            body(state.preview_overlay().unwrap(), 1, 40)
                .join("\n")
                .contains("Enter open")
        );
    }

    #[test]
    fn empty_loading_failed_and_filtered_lists_have_distinct_messages() {
        let mut state = loaded(Vec::new());
        assert!(text(&state).contains("List review files in artifacts/.index.json"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
        assert!(text(&state).contains("No matching artifacts"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("artifact".into())),
        );
        assert!(text(&state).contains("Loading artifacts"));
        let overlay = state.preview_overlay().unwrap();
        let target = overlay.target();
        let request_id = overlay.request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewError {
                target,
                request_id,
                path: None,
                filter: PreviewFileFilter::AllArtifacts,
                error: SafeError {
                    message: SafeMessage::new("Artifacts unavailable"),
                    error_id: "artifact-list".into(),
                },
            }),
        );
        assert!(text(&state).contains("Artifacts unavailable"));
    }

    fn directory_reply(state: &AppState, names: &[&str]) -> AppEvent {
        use crate::usecase::application::controller::ArtifactOpenOutcome;
        let overlay = state.preview_overlay().unwrap();
        AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
            target: overlay.target(),
            request_id: overlay.artifact_open().unwrap().request_id(),
            path: "artifacts/report.md".into(),
            filter: overlay.file_filter(),
            result: Ok(ArtifactOpenOutcome::Directories(
                names.iter().map(|name| (*name).to_owned()).collect(),
            )),
        })
    }

    fn destination(state: &AppState) -> &str {
        state
            .preview_overlay()
            .unwrap()
            .save_prompt()
            .unwrap()
            .directory
            .value()
    }

    #[test]
    fn tab_completes_the_home_prefix_cycles_folders_and_descends_into_the_unique_match() {
        let mut state = loaded(vec!["artifacts/report.md".into()]);
        let key = |state: &mut AppState, key| update(state, AppEvent::Key(key));
        let _ = key(&mut state, AppKey::SaveRoles);
        assert_eq!(destination(&state), "~/");
        let _ = key(&mut state, AppKey::Char('D'));
        let effects = key(&mut state, AppKey::Tab);
        assert!(matches!(effects.as_slice(), [Effect::Artifact {
            action: ArtifactAction::CompleteDirectory(value), ..
        }] if value == "~/D"));
        assert!(text(&state).contains("Looking for folders"));
        assert_eq!(key(&mut state, AppKey::Enter), [] as [Effect; 0]);
        let reply = directory_reply(&state, &["Documents", "Downloads"]);
        let _ = update(&mut state, reply);
        assert_eq!(destination(&state), "~/Do");
        assert!(text(&state).contains("Documents/  Downloads/"));
        for expected in ["~/Documents/", "~/Downloads/"] {
            assert_eq!(key(&mut state, AppKey::Tab), [] as [Effect; 0]);
            assert_eq!(destination(&state), expected);
        }
        let _ = key(&mut state, AppKey::Char('報'));
        let _ = key(&mut state, AppKey::Tab);
        let reply = directory_reply(&state, &["報告 書"]);
        let _ = update(&mut state, reply);
        assert_eq!(destination(&state), "~/Downloads/報告 書/");
        let _ = key(&mut state, AppKey::Tab);
        let reply = directory_reply(&state, &[]);
        let _ = update(&mut state, reply);
        assert!(text(&state).contains("No matching folders"));
        assert!(
            matches!(key(&mut state, AppKey::Enter).as_slice(), [Effect::Artifact {
            action: ArtifactAction::SaveTo(value), ..
        }] if value == "~/Downloads/報告 書/")
        );
    }

    #[test]
    fn late_completions_never_replace_new_edits_or_a_reopened_prompt() {
        let mut state = loaded(vec!["artifacts/report.md".into()]);
        let key = |state: &mut AppState, key| update(state, AppEvent::Key(key));
        for action in [AppKey::SaveRoles, AppKey::Backspace, AppKey::Tab] {
            let _ = key(&mut state, action);
        }
        assert_eq!(destination(&state), "~/");
        let reply = directory_reply(&state, &["old"]);
        let _ = key(&mut state, AppKey::Paste("/tmp/other".into()));
        let _ = update(&mut state, reply);
        assert_eq!(destination(&state), "/tmp/other");
        let _ = key(&mut state, AppKey::Tab);
        let reply = directory_reply(&state, &["other"]);
        let _ = key(&mut state, AppKey::Escape);
        assert!(state.preview_overlay().unwrap().artifact_open().is_none());
        let _ = key(&mut state, AppKey::SaveRoles);
        let _ = update(&mut state, reply);
        assert_eq!(destination(&state), "~/");
    }

    #[test]
    fn saving_a_filtered_file_keeps_the_folder_editable_until_success() {
        use crate::usecase::application::controller::ArtifactOpenOutcome;
        let mut state = loaded(vec!["artifacts/one.md".into(), "artifacts/cat.md".into()]);
        let key = |state: &mut AppState, key| update(state, AppEvent::Key(key));
        let _ = key(&mut state, AppKey::Char('c'));
        assert_eq!(key(&mut state, AppKey::SaveRoles), [] as [Effect; 0]);
        assert!(text(&state).contains("Save a copy · cat.md"));
        assert!(text(&state).contains("~/Downloads"));
        let _ = key(&mut state, AppKey::Backspace);
        let _ = key(&mut state, AppKey::Backspace);
        assert_eq!(key(&mut state, AppKey::Enter), [] as [Effect; 0]);
        assert!(text(&state).contains("Enter a destination folder"));
        for invalid in ["~/one\n~/two".to_owned(), "a".repeat(4097)] {
            let _ = key(&mut state, AppKey::Paste(invalid));
            assert_eq!(key(&mut state, AppKey::Enter), [] as [Effect; 0]);
            assert!(text(&state).contains("single folder path"));
        }
        for edit in [
            AppKey::Paste("~/保存 c".into()),
            AppKey::Home,
            AppKey::Right,
            AppKey::End,
            AppKey::Left,
            AppKey::Delete,
            AppKey::Backspace,
            AppKey::Char('先'),
            AppKey::Down,
            AppKey::CtrlC,
        ] {
            assert_eq!(key(&mut state, edit), [] as [Effect; 0]);
        }
        assert!(text(&state).contains("~/保存先"));
        for attempt in 0..2 {
            let effects = key(&mut state, AppKey::Enter);
            let overlay = state.preview_overlay().unwrap();
            let target = overlay.target();
            let request_id = overlay.artifact_open().unwrap().request_id();
            let filter = PreviewFileFilter::AllArtifacts;
            let path = "artifacts/cat.md".to_owned();
            let folder = if attempt == 0 {
                "~/保存先"
            } else {
                "~/保存先2"
            };
            assert_eq!(
                effects,
                [Effect::Artifact {
                    action: ArtifactAction::SaveTo(folder.into()),
                    target,
                    request_id,
                    path: path.clone(),
                    filter,
                }]
            );
            assert!(text(&state).contains("Saving file"));
            assert_eq!(key(&mut state, AppKey::Enter), [] as [Effect; 0]);
            let result = if attempt == 0 {
                Err(SafeError {
                    message: SafeMessage::new("Already exists"),
                    error_id: "preview-save-exists".into(),
                })
            } else {
                Ok(ArtifactOpenOutcome::Saved)
            };
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                    target,
                    request_id,
                    path,
                    filter,
                    result,
                }),
            );
            if attempt == 0 {
                assert!(text(&state).contains("Already exists"));
                assert!(text(&state).contains("~/保存先"));
                let _ = key(&mut state, AppKey::Char('2'));
                assert!(!text(&state).contains("Already exists"));
            }
        }
        let compact = frame(&state, 12, 80).join("\n");
        assert!(compact.contains("Saved to ~/保存先2"));
        assert!(compact.contains("cat.md"));
        let overlay = state.preview_overlay().unwrap();
        assert!(overlay.save_prompt().is_none());
        assert_eq!(overlay.filter(), "c");
        assert_eq!(overlay.selected_file(), Some("artifacts/cat.md"));
    }

    #[test]
    fn save_prompt_tracks_the_end_of_long_paths_and_cancel_never_changes_the_filter() {
        let mut state = loaded(vec!["artifacts/report.md".into()]);
        for key in [
            AppKey::SaveRoles,
            AppKey::Paste(format!("~/{}末尾", "あ".repeat(80))),
        ] {
            let _ = update(&mut state, AppEvent::Key(key));
        }
        let small = frame(&state, 13, 50);
        assert!(small.join("\n").contains("末尾"));
        assert!(small.join("\n").contains("Esc cancel"));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Escape)),
            [] as [Effect; 0]
        );
        assert_eq!(state.preview_overlay().unwrap().filter(), "");
        assert!(text(&state).contains("Ctrl-S save"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('z')));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::SaveRoles)),
            [] as [Effect; 0]
        );
        assert!(state.preview_overlay().unwrap().save_prompt().is_none());
    }

    #[test]
    fn ctrl_c_copies_the_filtered_selection_without_consuming_plain_c() {
        use crate::usecase::application::controller::{
            ArtifactAction, ArtifactOpenOutcome, Effect,
        };
        let mut state = loaded(vec!["artifacts/one.md".into(), "artifacts/cat.md".into()]);
        assert!(text(&state).contains("Ctrl-C copy path"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('c')));
        let effects = update(&mut state, AppEvent::Key(AppKey::CtrlC));
        let overlay = state.preview_overlay().unwrap();
        let target = overlay.target();
        let request_id = overlay.artifact_open().unwrap().request_id();
        let path = "artifacts/cat.md".to_owned();
        let filter = PreviewFileFilter::AllArtifacts;
        assert_eq!(
            effects,
            [Effect::Artifact {
                action: ArtifactAction::CopyPath,
                target,
                request_id,
                path: path.clone(),
                filter,
            }]
        );
        assert!(text(&state).contains("Copying path"));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path,
                filter,
                result: Ok(ArtifactOpenOutcome::PathCopied),
            }),
        );
        assert!(text(&state).contains("Path copied."));
        assert_eq!(state.preview_overlay().unwrap().filter(), "c");
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('z')));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::CtrlC)),
            [] as [Effect; 0]
        );
        assert!(!text(&state).contains("Path copied."));
    }

    #[test]
    fn native_open_feedback_keeps_the_finder_and_controls_visible() {
        let mut state = loaded(vec![".usagi/sessions/reports/artifacts/tests.log".into()]);
        let effects = update(&mut state, AppEvent::Key(AppKey::Enter));
        let overlay = state.preview_overlay().unwrap();
        let target = overlay.target();
        let request_id = overlay.artifact_open().unwrap().request_id();
        let path = overlay.selected_file().unwrap().to_owned();
        let filter = overlay.file_filter();
        assert_eq!(
            effects,
            [crate::usecase::application::controller::Effect::Artifact {
                action: crate::usecase::application::controller::ArtifactAction::Open,
                target,
                request_id,
                path: path.clone(),
                filter,
            }]
        );
        assert!(text(&state).contains("Opening in external app"));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path: path.clone(),
                filter,
                result: Err(SafeError {
                    message: SafeMessage::new("This file type cannot be opened externally."),
                    error_id: "preview-native-format".into(),
                }),
            }),
        );
        assert!(text(&state).contains("Press Tab for a text preview."));
        for height in 0..16 {
            let body = body(state.preview_overlay().unwrap(), height, 88);
            assert!(body.len() <= height);
            if height > 0 {
                assert!(body.join("\n").contains("cannot be opened externally"));
            }
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let request_id = state
            .preview_overlay()
            .unwrap()
            .artifact_open()
            .unwrap()
            .request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path: path.clone(),
                filter,
                result: Ok(crate::usecase::application::controller::ArtifactOpenOutcome::Sent),
            }),
        );
        let rendered = text(&state);
        assert!(rendered.contains("Open request sent."));
        assert!(rendered.contains("tests.log"));
        assert!(rendered.contains("Enter open"));
        assert_eq!(
            state.preview_overlay().unwrap().selected_file(),
            Some(path.as_str())
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let request_id = state
            .preview_overlay()
            .unwrap()
            .artifact_open()
            .unwrap()
            .request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path,
                filter,
                result: Ok(
                    crate::usecase::application::controller::ArtifactOpenOutcome::Unconfirmed,
                ),
            }),
        );
        let open = state.preview_overlay().unwrap().artifact_open().unwrap();
        assert!(open.is_unconfirmed());
        assert!(!open.is_opening());
        assert!(open.error().is_none());
        assert!(text(&state).contains("Open result unconfirmed"));
    }

    #[test]
    fn external_open_failure_preserves_the_selected_artifact_without_a_format_hint() {
        let mut state = loaded(vec!["artifacts/report.html".into()]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let overlay = state.preview_overlay().unwrap();
        let target = overlay.target();
        let request_id = overlay.artifact_open().unwrap().request_id();
        let path = overlay.selected_file().unwrap().to_owned();
        let filter = overlay.file_filter();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                target,
                request_id,
                path: path.clone(),
                filter,
                result: Err(SafeError {
                    message: SafeMessage::new("External application could not start."),
                    error_id: "artifact-open".into(),
                }),
            }),
        );
        let rendered = text(&state);
        assert!(rendered.contains("External application could not start."));
        assert!(!rendered.contains("Press Tab for a text preview."));
        assert_eq!(
            state.preview_overlay().unwrap().selected_file(),
            Some(path.as_str())
        );
        assert!(rendered.contains("Enter open"));
    }
}
