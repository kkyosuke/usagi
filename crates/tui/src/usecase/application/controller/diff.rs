//! Pure Git diff viewer state and reducer for the Home Diff overlay.

use usagi_core::domain::id::RequestId;

use super::{AppKey, AppState, Effect, Overlay, SafeError, Target};

const PAGE_STEP: usize = 10;
const HORIZONTAL_STEP: usize = 8;
const MAX_HORIZONTAL_OFFSET: usize = 4_096;

/// Which Git comparison range the Diff overlay displays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffMode {
    /// Working tree and staged changes against `HEAD`, plus untracked files.
    #[default]
    WorkingTree,
    /// Changes relative to the repository integration base, plus untracked files.
    VsBase,
}

impl DiffMode {
    /// Flip between working-tree diff and integration-base diff.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::WorkingTree => Self::VsBase,
            Self::VsBase => Self::WorkingTree,
        }
    }

    /// Parse optional `diff` command arguments (`""`, `"working"`, `"base"`).
    ///
    /// # Errors
    ///
    /// Returns a usage message when the arguments are not recognized.
    pub fn parse_arguments(arguments: &str) -> Result<Self, &'static str> {
        match arguments.trim() {
            "" | "working" => Ok(Self::WorkingTree),
            "base" => Ok(Self::VsBase),
            _ => Err("invalid diff arguments (usage: diff [base])"),
        }
    }
}

/// Change category for one file inside a [`DiffDocument`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
}

impl DiffFileStatus {
    /// Compact single-character badge rendered next to the file path.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
        }
    }
}

/// Semantic kind of one rendered unified-diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Header,
    Hunk,
    Context,
    Added,
    Removed,
}

/// One sanitized line inside a file's unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// Parsed diff section for a single repository-relative file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub status: DiffFileStatus,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
    /// Line indices inside [`Self::lines`] whose kind is [`DiffLineKind::Hunk`].
    pub hunk_lines: Vec<usize>,
}

/// Bounded Git diff snapshot returned by the background diff loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffDocument {
    pub mode: DiffMode,
    pub base_label: String,
    pub files: Vec<DiffFile>,
    pub truncated: bool,
}

impl DiffDocument {
    /// Total added and deleted lines across all retained files.
    #[must_use]
    pub fn totals(&self) -> (usize, usize) {
        self.files.iter().fold((0, 0), |(add, del), file| {
            (add + file.additions, del + file.deletions)
        })
    }
}

/// Which side of the Diff overlay currently owns vertical navigation keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffPaneFocus {
    #[default]
    Files,
    Patch,
}

impl DiffPaneFocus {
    /// Switch between the file list and the patch viewport.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Files => Self::Patch,
            Self::Patch => Self::Files,
        }
    }
}

/// Pure controller state for the TUI Git diff viewer overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOverlay {
    target: Target,
    request_id: RequestId,
    mode: DiffMode,
    loading: bool,
    error: Option<SafeError>,
    document: Option<DiffDocument>,
    selected_file: usize,
    focus: DiffPaneFocus,
    scroll: usize,
    horizontal: usize,
}

impl DiffOverlay {
    /// Start a fresh diff load for `target` in `mode`.
    #[must_use]
    pub fn loading(target: Target, mode: DiffMode) -> Self {
        Self {
            target,
            request_id: RequestId::new(),
            mode,
            loading: true,
            error: None,
            document: None,
            selected_file: 0,
            focus: DiffPaneFocus::Files,
            scroll: 0,
            horizontal: 0,
        }
    }

    #[must_use]
    pub const fn target(&self) -> Target {
        self.target
    }

    #[must_use]
    pub const fn request_id(&self) -> RequestId {
        self.request_id
    }

    #[must_use]
    pub const fn mode(&self) -> DiffMode {
        self.mode
    }

    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.loading
    }

    #[must_use]
    pub const fn error(&self) -> Option<&SafeError> {
        self.error.as_ref()
    }

    #[must_use]
    pub const fn document(&self) -> Option<&DiffDocument> {
        self.document.as_ref()
    }

    #[must_use]
    pub const fn selected_file_index(&self) -> usize {
        self.selected_file
    }

    #[must_use]
    pub fn selected_file(&self) -> Option<&DiffFile> {
        self.document
            .as_ref()
            .and_then(|document| document.files.get(self.selected_file))
    }

    #[must_use]
    pub const fn focus(&self) -> DiffPaneFocus {
        self.focus
    }

    #[must_use]
    pub const fn scroll(&self) -> usize {
        self.scroll
    }

    #[must_use]
    pub const fn horizontal(&self) -> usize {
        self.horizontal
    }

    fn reload(&mut self, mode: DiffMode) -> Effect {
        self.mode = mode;
        self.request_id = RequestId::new();
        self.loading = true;
        self.error = None;
        Effect::LoadDiff {
            target: self.target,
            request_id: self.request_id,
            mode: self.mode,
        }
    }

    fn select_file(&mut self, index: usize) {
        let count = self.document.as_ref().map_or(0, |doc| doc.files.len());
        let next = if count == 0 { 0 } else { index.min(count - 1) };
        if next != self.selected_file {
            self.selected_file = next;
            self.scroll = 0;
            self.horizontal = 0;
        }
    }

    fn max_patch_scroll(&self) -> usize {
        self.selected_file()
            .map_or(0, |file| file.lines.len().saturating_sub(1))
    }

    fn jump_next_hunk(&mut self) {
        let Some(file) = self.selected_file() else {
            return;
        };
        if let Some(&line) = file.hunk_lines.iter().find(|&&line| line > self.scroll) {
            self.scroll = line;
            self.focus = DiffPaneFocus::Patch;
        }
    }

    fn jump_previous_hunk(&mut self) {
        let Some(file) = self.selected_file() else {
            return;
        };
        if let Some(&line) = file
            .hunk_lines
            .iter()
            .rev()
            .find(|&&line| line < self.scroll)
        {
            self.scroll = line;
            self.focus = DiffPaneFocus::Patch;
        }
    }

    fn move_vertical(&mut self, delta: isize) {
        match self.focus {
            DiffPaneFocus::Files => {
                let target = if delta < 0 {
                    self.selected_file.saturating_sub(delta.unsigned_abs())
                } else {
                    self.selected_file.saturating_add(delta.unsigned_abs())
                };
                self.select_file(target);
            }
            DiffPaneFocus::Patch => {
                let max_scroll = self.max_patch_scroll();
                self.scroll = if delta < 0 {
                    self.scroll.saturating_sub(delta.unsigned_abs())
                } else {
                    self.scroll
                        .saturating_add(delta.unsigned_abs())
                        .min(max_scroll)
                };
            }
        }
    }

    fn jump_start(&mut self) {
        match self.focus {
            DiffPaneFocus::Files => self.select_file(0),
            DiffPaneFocus::Patch => self.scroll = 0,
        }
    }

    fn jump_end(&mut self) {
        match self.focus {
            DiffPaneFocus::Files => {
                let last = self
                    .document
                    .as_ref()
                    .map_or(0, |doc| doc.files.len().saturating_sub(1));
                self.select_file(last);
            }
            DiffPaneFocus::Patch => self.scroll = self.max_patch_scroll(),
        }
    }
}

/// Absorb a completed diff load if it matches the open overlay's exact target and request.
pub(super) fn apply_diff_loaded(
    state: &mut AppState,
    target: Target,
    request_id: RequestId,
    document: DiffDocument,
) {
    let Some(overlay) = state.diff_overlay.as_mut() else {
        return;
    };
    if state.overlay != Some(Overlay::Diff)
        || overlay.target != target
        || overlay.request_id != request_id
    {
        return;
    }
    // A deletion and an untracked replacement can share a path. Prefer the
    // selected patch, falling back to the path when its status has changed.
    let preserved = overlay.selected_file().and_then(|previous| {
        document
            .files
            .iter()
            .position(|file| file.path == previous.path && file.status == previous.status)
            .or_else(|| {
                document
                    .files
                    .iter()
                    .position(|file| file.path == previous.path)
            })
    });
    overlay.mode = document.mode;
    overlay.loading = false;
    overlay.error = None;
    let next_index = preserved.unwrap_or_else(|| {
        overlay
            .selected_file
            .min(document.files.len().saturating_sub(1))
    });
    let path_changed = preserved.is_none();
    overlay.selected_file = next_index;
    overlay.document = Some(document);
    if path_changed {
        overlay.scroll = 0;
        overlay.horizontal = 0;
    } else {
        overlay.scroll = overlay.scroll.min(overlay.max_patch_scroll());
    }
}

/// Absorb a failed diff load if it matches the open overlay's exact target and request.
pub(super) fn apply_diff_error(
    state: &mut AppState,
    target: Target,
    request_id: RequestId,
    error: SafeError,
) {
    let Some(overlay) = state.diff_overlay.as_mut() else {
        return;
    };
    if state.overlay != Some(Overlay::Diff)
        || overlay.target != target
        || overlay.request_id != request_id
    {
        return;
    }
    overlay.loading = false;
    overlay.error = Some(error);
}

/// Handle one management key while the Diff overlay owns input.
pub(super) fn update_diff_overlay(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(overlay) = state.diff_overlay.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    match key {
        AppKey::Escape | AppKey::Char('q') => {
            state.overlay = None;
            state.diff_overlay = None;
            vec![Effect::CancelDiff]
        }
        AppKey::Tab => {
            overlay.focus = overlay.focus.toggle();
            Vec::new()
        }
        AppKey::Enter => {
            if overlay.focus == DiffPaneFocus::Files && overlay.selected_file().is_some() {
                overlay.focus = DiffPaneFocus::Patch;
            }
            Vec::new()
        }
        AppKey::Up | AppKey::Char('k') => {
            overlay.move_vertical(-1);
            Vec::new()
        }
        AppKey::Down | AppKey::Char('j') => {
            overlay.move_vertical(1);
            Vec::new()
        }
        AppKey::PageUp => {
            overlay.move_vertical(-PAGE_STEP.cast_signed());
            Vec::new()
        }
        AppKey::PageDown => {
            overlay.move_vertical(PAGE_STEP.cast_signed());
            Vec::new()
        }
        AppKey::Home | AppKey::Char('g') => {
            overlay.jump_start();
            Vec::new()
        }
        AppKey::Char('G') => {
            overlay.jump_end();
            Vec::new()
        }
        AppKey::Left | AppKey::Char('h') => {
            overlay.horizontal = overlay.horizontal.saturating_sub(HORIZONTAL_STEP);
            Vec::new()
        }
        AppKey::Right | AppKey::Char('l') => {
            overlay.horizontal = overlay
                .horizontal
                .saturating_add(HORIZONTAL_STEP)
                .min(MAX_HORIZONTAL_OFFSET);
            Vec::new()
        }
        AppKey::Char(']') => {
            overlay.jump_next_hunk();
            Vec::new()
        }
        AppKey::Char('[') => {
            overlay.jump_previous_hunk();
            Vec::new()
        }
        AppKey::Char('b') => {
            let next_mode = overlay.mode.toggle();
            vec![overlay.reload(next_mode)]
        }
        AppKey::Char('r') => {
            let mode = overlay.mode;
            vec![overlay.reload(mode)]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use usagi_core::domain::id::{RequestId, SessionId, WorkspaceId};

    use super::*;
    use crate::usecase::application::controller::{AppEvent, BackendEvent, SafeMessage, update};

    fn sample_doc(mode: DiffMode) -> DiffDocument {
        DiffDocument {
            mode,
            base_label: match mode {
                DiffMode::WorkingTree => "HEAD".to_owned(),
                DiffMode::VsBase => "refs/heads/main".to_owned(),
            },
            truncated: false,
            files: vec![
                DiffFile {
                    path: "src/a.rs".to_owned(),
                    status: DiffFileStatus::Modified,
                    additions: 2,
                    deletions: 1,
                    lines: vec![
                        DiffLine {
                            kind: DiffLineKind::Header,
                            text: "diff --git a/src/a.rs b/src/a.rs".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Hunk,
                            text: "@@ -1,2 +1,3 @@".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Removed,
                            text: "-old".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Added,
                            text: "+new".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Hunk,
                            text: "@@ -10,1 +11,2 @@".to_owned(),
                        },
                        DiffLine {
                            kind: DiffLineKind::Added,
                            text: "+more".to_owned(),
                        },
                    ],
                    hunk_lines: vec![1, 4],
                },
                DiffFile {
                    path: "src/b.rs".to_owned(),
                    status: DiffFileStatus::Untracked,
                    additions: 1,
                    deletions: 0,
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Added,
                        text: "+hello".to_owned(),
                    }],
                    hunk_lines: Vec::new(),
                },
            ],
        }
    }

    #[test]
    fn mode_status_and_document_totals_cover_all_variants() {
        assert_eq!(DiffMode::WorkingTree.toggle(), DiffMode::VsBase);
        assert_eq!(DiffMode::VsBase.toggle(), DiffMode::WorkingTree);
        assert_eq!(DiffMode::parse_arguments(""), Ok(DiffMode::WorkingTree));
        assert_eq!(
            DiffMode::parse_arguments(" working "),
            Ok(DiffMode::WorkingTree)
        );
        assert_eq!(DiffMode::parse_arguments("base"), Ok(DiffMode::VsBase));
        assert!(DiffMode::parse_arguments("unknown").is_err());

        assert_eq!(DiffFileStatus::Added.badge(), "A");
        assert_eq!(DiffFileStatus::Modified.badge(), "M");
        assert_eq!(DiffFileStatus::Deleted.badge(), "D");
        assert_eq!(DiffFileStatus::Renamed.badge(), "R");
        assert_eq!(DiffFileStatus::Untracked.badge(), "?");

        assert_eq!(DiffPaneFocus::Files.toggle(), DiffPaneFocus::Patch);
        assert_eq!(DiffPaneFocus::Patch.toggle(), DiffPaneFocus::Files);

        assert_eq!(sample_doc(DiffMode::WorkingTree).totals(), (3, 1));
    }

    #[test]
    fn diff_overlay_fences_stale_responses_and_recovers_from_errors() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);

        let effects = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        assert_eq!(state.overlay(), Some(Overlay::Diff));
        let overlay = state.diff_overlay().expect("diff overlay open");
        assert_eq!(overlay.target(), Target::Session(session));
        assert_eq!(overlay.mode(), DiffMode::WorkingTree);
        assert!(overlay.is_loading());
        let request_id = overlay.request_id();
        assert_eq!(
            effects,
            vec![Effect::LoadDiff {
                target: Target::Session(session),
                request_id,
                mode: DiffMode::WorkingTree,
            }]
        );

        // Stale request id and wrong target are ignored.
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Session(session),
                request_id: RequestId::new(),
                document: sample_doc(DiffMode::WorkingTree),
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffError {
                target: Target::Root(workspace),
                request_id,
                error: SafeError {
                    message: SafeMessage::new("wrong target"),
                    error_id: "diff-wrong".into(),
                },
            }),
        );
        assert!(state.diff_overlay().unwrap().is_loading());

        // Matching error surfaces safely without closing.
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffError {
                target: Target::Session(session),
                request_id,
                error: SafeError {
                    message: SafeMessage::new("git unavailable"),
                    error_id: "diff-failed".into(),
                },
            }),
        );
        let overlay = state.diff_overlay().unwrap();
        assert!(!overlay.is_loading());
        assert_eq!(overlay.error().unwrap().message.as_str(), "git unavailable");

        // Hunk jumps on empty document are safe no-ops.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(']')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('[')));

        // Refresh mints a new request id and loads the document.
        let refresh_effects = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        let refresh_id = state.diff_overlay().unwrap().request_id();
        assert_ne!(refresh_id, request_id);
        assert_eq!(
            refresh_effects,
            vec![Effect::LoadDiff {
                target: Target::Session(session),
                request_id: refresh_id,
                mode: DiffMode::WorkingTree,
            }]
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Session(session),
                request_id: refresh_id,
                document: sample_doc(DiffMode::WorkingTree),
            }),
        );
        assert!(!state.diff_overlay().unwrap().is_loading());
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);
        assert_eq!(
            state
                .diff_overlay()
                .unwrap()
                .document()
                .unwrap()
                .files
                .len(),
            2
        );
    }

    #[test]
    fn diff_overlay_navigates_files_hunks_modes_and_cancels_on_close() {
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
                document: sample_doc(DiffMode::WorkingTree),
            }),
        );

        // Hunk jumps, vertical/horizontal scroll, file switching, and focus toggle.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('[')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 0);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(']')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 1);
        assert_eq!(state.diff_overlay().unwrap().focus(), DiffPaneFocus::Patch);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(']')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 4);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(']')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 4);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('[')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 1);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 2);
        let _ = update(&mut state, AppEvent::Key(AppKey::Up));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 1);
        let _ = update(&mut state, AppEvent::Key(AppKey::PageDown));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 5);
        let _ = update(&mut state, AppEvent::Key(AppKey::PageUp));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 0);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('G')));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 5);
        let _ = update(&mut state, AppEvent::Key(AppKey::Home));
        assert_eq!(state.diff_overlay().unwrap().scroll(), 0);
        let _ = update(&mut state, AppEvent::Key(AppKey::Right));
        assert_eq!(state.diff_overlay().unwrap().horizontal(), 8);
        let _ = update(&mut state, AppEvent::Key(AppKey::Left));
        assert_eq!(state.diff_overlay().unwrap().horizontal(), 0);

        // Switch focus back to Files and navigate between files.
        let _ = update(&mut state, AppEvent::Key(AppKey::Tab));
        assert_eq!(state.diff_overlay().unwrap().focus(), DiffPaneFocus::Files);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('G')));
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 1);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('g')));
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('j')));
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 1);
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('k')));
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.diff_overlay().unwrap().focus(), DiffPaneFocus::Patch);
        // Enter while already focused on Patch is a safe no-op.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.diff_overlay().unwrap().focus(), DiffPaneFocus::Patch);
        // Unmapped key is a safe no-op.
        assert_eq!(update(&mut state, AppEvent::Key(AppKey::Char('z'))), []);

        // Mode toggle preserves selected file path when still present in new document.
        let toggle_effects = update(&mut state, AppEvent::Key(AppKey::Char('b')));
        let base_id = state.diff_overlay().unwrap().request_id();
        assert_eq!(
            toggle_effects,
            vec![Effect::LoadDiff {
                target: Target::Session(session),
                request_id: base_id,
                mode: DiffMode::VsBase,
            }]
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Session(session),
                request_id: base_id,
                document: sample_doc(DiffMode::VsBase),
            }),
        );
        assert_eq!(state.diff_overlay().unwrap().mode(), DiffMode::VsBase);
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);

        // Close cancels in-flight diff work.
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Char('q'))),
            vec![Effect::CancelDiff]
        );
        assert_eq!(state.overlay(), None);
        assert!(state.diff_overlay().is_none());

        // Responses arriving after close are ignored cleanly.
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Session(session),
                request_id: base_id,
                document: sample_doc(DiffMode::VsBase),
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffError {
                target: Target::Session(session),
                request_id: base_id,
                error: SafeError {
                    message: SafeMessage::new("late"),
                    error_id: "diff-late".into(),
                },
            }),
        );
    }

    #[test]
    fn diff_overlay_preserves_untracked_selection_after_staged_deletion() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        let mut doc = sample_doc(DiffMode::WorkingTree);
        let target = Target::Root(workspace);
        let id = state.diff_overlay().unwrap().request_id();
        apply_diff_loaded(&mut state, target, id, doc.clone());
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));

        let _ = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        let id = state.diff_overlay().unwrap().request_id();
        let mut deleted = doc.files[1].clone();
        deleted.status = DiffFileStatus::Deleted;
        doc.files.insert(1, deleted);
        apply_diff_loaded(&mut state, target, id, doc.clone());
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 2);

        // After staging the replacement it has only one tracked row.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        let id = state.diff_overlay().unwrap().request_id();
        doc.files.remove(1);
        doc.files[1].status = DiffFileStatus::Modified;
        doc.files.swap(0, 1);
        apply_diff_loaded(&mut state, target, id, doc);
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);
    }

    #[test]
    fn diff_overlay_handles_empty_document_and_missing_state_safely() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        // Missing diff_overlay with Overlay::Diff clears cleanly.
        state.overlay = Some(Overlay::Diff);
        assert_eq!(update_diff_overlay(&mut state, &AppKey::Down), []);
        assert_eq!(state.overlay, None);

        // Empty diff document clamps file selection to 0 safely.
        let effects = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        let request_id = state.diff_overlay().unwrap().request_id();
        assert_eq!(
            effects,
            vec![Effect::LoadDiff {
                target: Target::Root(workspace),
                request_id,
                mode: DiffMode::WorkingTree,
            }]
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DiffLoaded {
                target: Target::Root(workspace),
                request_id,
                document: DiffDocument {
                    mode: DiffMode::WorkingTree,
                    base_label: "HEAD".to_owned(),
                    files: Vec::new(),
                    truncated: false,
                },
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        assert_eq!(state.diff_overlay().unwrap().selected_file_index(), 0);
        // Superseding the foreground overlay drops diff_overlay and cancels work.
        state.overlay = None;
        let cancel_effects = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        assert!(cancel_effects.contains(&Effect::CancelDiff));
        assert!(state.diff_overlay().is_none());

        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        assert_eq!(
            update(&mut state, AppEvent::Key(AppKey::Escape)),
            vec![Effect::CancelDiff]
        );
    }
}
