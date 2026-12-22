//! Home の純粋な application controller。
//!
//! [`update`] は TUI-local の [`AppEvent`] を受け、状態を更新して外部へ依頼する
//! [`Effect`] を返す。daemon の wire 型はここへ持ち込まない。実行側は
//! effect は backend adapter が固有の command に変換し、テストでは test-only
//! backend の command log と event queue を使う。

mod decision;
use decision::update_decision_editor;
mod diff;
mod new;
mod notes;
mod preview;
mod pull_requests;
mod rename;
mod restore_plan;
mod roles;
mod session_overview;
pub use diff::{
    DiffDocument, DiffFile, DiffFileStatus, DiffLine, DiffLineKind, DiffMode, DiffOverlay,
    DiffPaneFocus,
};
pub use rename::RenameSessionForm;
pub use restore_plan::{RestoreItemStatus, RestorePlanEntry, RestorePlanOverlayState};
pub use roles::{ROLE_EDITOR_VIEWPORT_LINES, RoleEditor, RoleEditorScope};
pub use session_overview::{SessionOverviewEntry, SessionOverviewOverlay, SessionOverviewReport};

use chrono::{DateTime, Utc};

pub use new::{NewForm, NewMode, NewRequest, NewValidationError, validate_new_form};
pub use notes::{NoteCloseChoice, NoteEditor, NoteSection};
pub use preview::{
    ArtifactAction, ArtifactOpenOutcome, ArtifactOpenState, PreviewCandidate, PreviewFileFilter,
    PreviewOverlay, PreviewPane, PreviewSearchMatch,
};
pub use pull_requests::{PrFilter, PrOverlay};

use std::collections::{BTreeMap, BTreeSet};

use usagi_core::domain::agent::{AgentProfileId, ModelSelector};
use usagi_core::domain::id::{
    AgentContinuationRef, AgentRuntimeId, AgentRuntimeRef, OperationId, RequestId, SessionId,
    UserDecisionId, WorkspaceId,
};
use usagi_core::domain::note::Scratchpad;
use usagi_core::domain::pr_inventory::{PrEntry, PrIdentity, PrState};
use usagi_core::domain::presentation_text::{
    presentation_character_is_safe, presentation_text_is_safe, sanitize_presentation_line,
};
use usagi_core::domain::role::RoleId;
use usagi_core::domain::session_lifecycle::{
    AgentPhase, FailureStage, MAX_SESSION_NAME_LEN, SessionLifecycle, SessionLifecycleProjection,
    SessionNameError, validate_session_name_detailed,
};
use usagi_core::domain::settings::{AvailableModels, DefaultModel, EnvBindings, PrAutoOpen};
use usagi_core::domain::user_decision::{
    UserDecision, UserDecisionAnswer, UserDecisionSelectionMode, UserDecisionStatus,
};
use usagi_core::usecase::agent_phase::AgentPhaseAggregation;
use usagi_core::usecase::env::EnvScope;

use crate::usecase::application::environment_source::EnvironmentSourceEditor;
use crate::usecase::terminal_input::{
    KeyCode, KeyEventKind, LiveInput, RuntimeEvent, is_control_and_shift,
};
use crate::usecase::{agent_command, closeup, overview};

/// Home の常駐 route。これ以外の常駐 mode は作らない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeMode {
    /// 一覧を移動し、実行対象を選ぶ mode。
    Switch,
    /// active target の pane を操作する mode。
    Closeup,
}

/// application の常駐 route。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Home。常駐 route はこの 1 つで、mode は [`HomeMode`] の二択である。
    Home(HomeMode),
}

/// Home の一時的な重ね表示。常駐 mode には数えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    /// workspace scope の command surface。
    Overview,
    /// Read-only change counts and shared paths from a single workspace scan.
    SessionOverview,
    /// daemon health / Agent capacity と安全な lifecycle 操作の surface。
    Daemon,
    /// active target scope の action surface。
    Closeup,
    /// Detach confirmation. This is TUI-local: confirming it never stops a
    /// daemon-owned terminal or operation.
    QuitConfirmation,
    /// Explicit Yes/No gate before retrying a failed deletion with force.
    ForceRemoveConfirmation,
    /// active target の note / todo / decision scratchpad。
    Notes,
    /// workspace または session の environment editor。
    Environment,
    /// Global/workspace versioned role catalog source editor.
    Roles,
    /// Home 左ペインの `+ new session` に対する入力。常駐 route ではない。
    CreateSession,
    /// Edit the selected session display name.
    RenameSession,
    /// Daemon-wide pending user decisions and their answer editor.
    Decisions,
    /// Merge-confirmed sessions awaiting explicit, sequential cleanup.
    CleanupQueue,
    /// Explicit session-removal checklist opened from `session remove --select`.
    RemoveSessions,
    /// Daemon-authoritative post-restart workspace restore checklist opened from `restore`.
    RestorePlan,
    /// active target scope の Pull Request 一覧。素材は port から還流する。
    Prs,
    /// Selected session's repository file finder and read-only text preview.
    Preview,
    /// Read-only Git unified diff viewer for the active session or workspace root.
    Diff,
    /// session 作成が accept 後に失敗したことを伝える dialog。表示は safe message だけ。
    CreateSessionError,
    /// terminal の起動要求が失敗したことを伝える dialog。表示は safe message だけ。
    TerminalLaunchError,
    /// Agent の起動要求が失敗したことを伝える dialog。表示は safe message だけ。
    AgentLaunchError,
    /// session を庭のうさぎとして眺める screen saver。読み取り専用で、最初の入力を
    /// wake-up として消費して Home へ戻る。
    Garden,
}

/// Targets that keep a preview history at once.
const MAX_PREVIEW_RECENT_TARGETS: usize = 8;

/// daemon へ送る前の、TUI-local な新規 session 入力。
///
/// 左サイドバーの `+ new session` 行に inline 展開する name-only 入力。profile/model
/// は指定せず、daemon の workspace default policy に委ねる。
/// `existing` は現在表示中の session name で、同名入力を daemon へ送る前に local で弾く。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CreateSessionForm {
    name: String,
    error: Option<Notice>,
    existing: Vec<String>,
    roles: Vec<RoleChoice>,
    selected_role: Option<usize>,
    allow_unassigned_role: bool,
    branches: Vec<BranchChoice>,
    selected_branch: Option<usize>,
}

/// One Git ref offered as a session base. The label is presentation-safe while
/// `refname` is the fully-qualified identity sent to the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchChoice {
    pub label: String,
    pub refname: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionBranchCatalog {
    pub branches: Vec<BranchChoice>,
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChoice {
    pub id: RoleId,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRoleCatalog {
    pub roles: Vec<RoleChoice>,
    pub default: Option<RoleId>,
}

/// Safe daemon-owned role metadata, kept separate from persisted session annotations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRoleProjection {
    pub creator_continuation: Option<usagi_core::domain::id::AgentContinuationRef>,
    pub director_continuation: Option<usagi_core::domain::id::AgentContinuationRef>,
    pub role_id: Option<RoleId>,
    pub role_summary: Option<String>,
    pub parent_session_id: Option<SessionId>,
    pub agent_status: Option<usagi_core::domain::agent::AgentStatus>,
    pub agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
}

impl CreateSessionForm {
    /// 表示中 session の name を与えて空の form を作る。同名検出に使う。
    #[must_use]
    pub fn new(existing: Vec<String>) -> Self {
        Self {
            existing,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_catalogs(
        existing: Vec<String>,
        roles: &SessionRoleCatalog,
        branches: &SessionBranchCatalog,
    ) -> Self {
        let selected_role = roles
            .default
            .as_ref()
            .and_then(|default| roles.roles.iter().position(|role| &role.id == default));
        let selected_branch = branches
            .default
            .as_ref()
            .and_then(|default| {
                branches
                    .branches
                    .iter()
                    .position(|branch| &branch.refname == default)
            })
            .or_else(|| (!branches.branches.is_empty()).then_some(0));
        Self {
            existing,
            roles: roles.roles.clone(),
            selected_role,
            allow_unassigned_role: roles.default.is_none(),
            branches: branches.branches.clone(),
            selected_branch,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    #[must_use]
    pub fn error(&self) -> Option<&Notice> {
        self.error.as_ref()
    }

    #[must_use]
    pub fn roles(&self) -> &[RoleChoice] {
        &self.roles
    }

    #[must_use]
    pub fn selected_role(&self) -> Option<&RoleChoice> {
        self.selected_role.and_then(|index| self.roles.get(index))
    }

    #[must_use]
    pub fn selected_branch(&self) -> Option<&BranchChoice> {
        self.selected_branch
            .and_then(|index| self.branches.get(index))
    }

    fn move_branch(&mut self, backwards: bool) {
        if self.branches.is_empty() {
            self.selected_branch = None;
            return;
        }
        let current = self.selected_branch.unwrap_or(0);
        self.selected_branch = Some(if backwards {
            (current + self.branches.len() - 1) % self.branches.len()
        } else {
            (current + 1) % self.branches.len()
        });
    }

    fn move_role(&mut self, backwards: bool) {
        if self.roles.is_empty() {
            self.selected_role = None;
            return;
        }
        // Without a default, the initial unassigned choice follows the last
        // role. A configured default is used on omission, so it has no such choice.
        let count = self.roles.len() + usize::from(self.allow_unassigned_role);
        let current = self.selected_role.unwrap_or(self.roles.len());
        let next = if backwards {
            (current + count - 1) % count
        } else {
            (current + 1) % count
        };
        self.selected_role = (next < self.roles.len()).then_some(next);
    }

    fn push(&mut self, character: char) {
        self.name.push(character);
        self.revalidate();
    }

    fn paste(&mut self, text: &str) {
        self.name.push_str(text);
        self.revalidate();
    }

    fn backspace(&mut self) {
        self.name.pop();
        self.revalidate();
    }

    /// Replace the advisory session/worktree names while the form is open.
    ///
    /// A daemon refresh or the presentation layer's read-only worktree scan can
    /// discover a conflict after the user opened the inline input. Revalidate
    /// immediately so that newly known failures appear without another key
    /// press or a doomed submit.
    fn replace_existing(&mut self, existing: &[String]) {
        self.existing.clear();
        self.existing.extend_from_slice(existing);
        self.revalidate();
    }

    /// 入力のたびに name の live validation を反映する。空名は「入力途中」であって
    /// error にはせず（submit 時にだけ弾く）、不正文字・上限超過・既知 worktree との
    /// 同名は即座に行の下の error として見せる。draft は決して失わない。
    fn revalidate(&mut self) {
        if let Some(parsed) =
            usagi_core::domain::github_source::GitHubSourceRef::parse_inline(&self.name)
        {
            self.error = parsed.err().map(|_| Notice::new("invalid PR/Issue ref"));
            return;
        }
        self.error = validate_session_name_live(&self.name, &self.existing);
    }

    /// submit（Enter）時の検証。空名はここで初めて error になる。
    fn request(&mut self) -> Result<SessionCreateIntent, Notice> {
        let role_id = self.selected_role().map(|role| role.id.clone());
        if let Some(parsed) =
            usagi_core::domain::github_source::GitHubSourceRef::parse_inline(&self.name)
        {
            let source = parsed.map_err(|_| Notice::new("invalid PR/Issue ref"))?;
            let base_ref = (source.kind
                == usagi_core::domain::github_source::GitHubSourceKind::Issue)
                .then(|| self.selected_branch().map(|branch| branch.refname.clone()))
                .flatten();
            return Ok(SessionCreateIntent {
                name: String::new(),
                base_ref,
                profile: None,
                model: None,
                role_id,
                github_source: Some(source),
            });
        }
        // 空名は submit 時にだけ弾く（入力途中は error にしない）。非空の name は
        // 不正文字・上限超過・既知 worktree との同名を local validation で拒否する。
        let name = required_create_value(&self.name, "session name is required")?;
        if let Some(error) = validate_session_name_live(&self.name, &self.existing) {
            return Err(error);
        }
        Ok(SessionCreateIntent {
            name,
            base_ref: self.selected_branch().map(|branch| branch.refname.clone()),
            profile: None,
            model: None,
            role_id,
            github_source: None,
        })
    }
}

/// 入力途中でも判定できる name の validation。空名（入力途中）は `None` を返し、
/// 不正文字・上限超過・既知 worktree との同名だけを safe な error にする。
/// 返す message は利用者の入力を復唱せず、内部詳細も含めない。
fn validate_session_name_live(name: &str, existing: &[String]) -> Option<Notice> {
    let trimmed = name.trim();
    match validate_session_name_detailed(trimmed) {
        Err(SessionNameError::Empty) => return None,
        Err(SessionNameError::InvalidCharacter) => return Some(Notice::new("invalid character")),
        Err(SessionNameError::TooLong) => {
            return Some(Notice::new(format!(
                "name too long (max {MAX_SESSION_NAME_LEN})"
            )));
        }
        Ok(()) => {}
    }
    if existing.iter().any(|current| current == trimmed) {
        // `existing` is supplied from the daemon-authoritative sidebar
        // snapshot. A matching session name owns `.usagi/sessions/<name>`, so
        // surface this actionable conflict before a create request is sent.
        return Some(Notice::new("session name already exists"));
    }
    None
}

/// Validated new-session request. This is intentionally product-neutral: adapter
/// specific CLI flags and model allowlists remain daemon adapter concerns. profile
/// / model は現状 TUI の作成フローからは指定せず（常に `None`、daemon の workspace
/// default policy に委ねる）、型は将来の daemon 側選択のため `Option` を保つ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCreateIntent {
    pub name: String,
    /// Fully-qualified local or remote-tracking ref selected as the base.
    pub base_ref: Option<String>,
    pub profile: Option<AgentProfileId>,
    pub model: Option<ModelSelector>,
    /// Only the selector crosses to the daemon; definitions stay in `roles.toml`.
    pub role_id: Option<RoleId>,
    /// Optional GitHub PR or Issue seeding the session name, base ref, and memo.
    pub github_source: Option<usagi_core::domain::github_source::GitHubSourceRef>,
}

fn required_create_value(value: &str, message: &str) -> Result<String, Notice> {
    let value = value.trim();
    (!value.is_empty())
        .then(|| value.to_owned())
        .ok_or_else(|| Notice::new(message))
}

/// The daemon profile ID for a selected CLI. The mapping lives in the core
/// settings vocabulary, so the TUI never spells a product profile itself.
fn profile_for(model: DefaultModel) -> AgentProfileId {
    AgentProfileId::new(model.profile_id()).expect("vocabulary profile ID is canonical")
}

/// One editable environment variable. Values intentionally remain inside the
/// settings port and TUI-local state; they are never placed in a notice/error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentEntry {
    pub name: String,
    pub value: String,
}

/// Environment editor state for one settings scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentEditor {
    scope: EnvScope,
    entries: Vec<EnvironmentEntry>,
    /// Shared Config/Home multiline source editing state.
    source: EnvironmentSourceEditor,
    /// Only a successful read can authorize a full replacement. An empty
    /// snapshot is editable, a missing snapshot (loading or failed) is not.
    initial_source: Option<String>,
    error: Option<SafeError>,
    /// `true` while a save is in flight. Local edits and re-saves are ignored
    /// until the owning port refluxes, so a save can never be double-submitted.
    saving: bool,
    close_confirm: Option<NoteCloseChoice>,
}

/// Last observed inbox, unread markers, and completions still awaiting an
/// observation. The process deck carries this bounded state across workspaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionSnapshot {
    decisions: Vec<UserDecision>,
    answers: Vec<UserDecision>,
    unread: BTreeSet<UserDecisionId>,
    completions: BTreeMap<UserDecisionId, DecisionCompletion>,
}

/// A daemon-confirmed transition that an in-flight inbox read may predate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecisionCompletion {
    Resolved,
    Discarded,
}

/// Local navigation and draft state for a durable user decision.  The durable
/// record itself remains daemon-owned; dismissing this state never mutates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedAnswerMode {
    View,
    ConfirmDiscard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionEditor {
    decision: UserDecision,
    selected_option: usize,
    checked_options: BTreeSet<String>,
    context_column: usize,
    input_freeform: bool,
    input_comment: bool,
    comment: String,
    confirmation: Option<UserDecisionAnswer>,
    saved_answer_mode: SavedAnswerMode,
    /// First visible content row. `None` follows the active automatic anchor.
    /// Presentation resolves paging against the actual rendered viewport.
    scroll_offset: Option<usize>,
    /// Whether automatic scrolling follows the freeform draft instead.
    follow_freeform: bool,
    freeform: String,
    error: Option<SafeError>,
    close_confirm: Option<NoteCloseChoice>,
}

impl DecisionEditor {
    fn new(decision: UserDecision) -> Self {
        let scroll_offset =
            (!decision.context.is_empty() || decision.recommendation.is_some()).then_some(0);
        let input_freeform = decision.options.is_empty() && decision.allow_freeform;
        Self {
            decision,
            selected_option: 0,
            checked_options: BTreeSet::new(),
            context_column: 0,
            input_freeform,
            input_comment: false,
            comment: String::new(),
            confirmation: None,
            saved_answer_mode: SavedAnswerMode::View,
            scroll_offset,
            follow_freeform: input_freeform,
            freeform: String::new(),
            error: None,
            close_confirm: None,
        }
    }
    #[must_use]
    pub const fn close_confirm(&self) -> Option<NoteCloseChoice> {
        self.close_confirm
    }
    #[must_use]
    pub fn option_checked(&self, id: &str) -> bool {
        self.checked_options.contains(id)
    }
    #[must_use]
    pub const fn context_column(&self) -> usize {
        self.context_column
    }
    #[must_use]
    pub const fn input_freeform(&self) -> bool {
        self.input_freeform
    }
    #[must_use]
    pub fn comment(&self) -> &str {
        &self.comment
    }
    #[must_use]
    pub const fn input_comment(&self) -> bool {
        self.input_comment
    }
    #[must_use]
    pub fn confirmation(&self) -> Option<&UserDecisionAnswer> {
        self.confirmation.as_ref()
    }
    #[must_use]
    pub const fn discard_confirmation(&self) -> bool {
        matches!(self.saved_answer_mode, SavedAnswerMode::ConfirmDiscard)
    }
    #[must_use]
    pub fn decision(&self) -> &UserDecision {
        &self.decision
    }
    #[must_use]
    pub const fn selected_option(&self) -> usize {
        self.selected_option
    }
    #[must_use]
    pub const fn scroll_offset(&self) -> Option<usize> {
        self.scroll_offset
    }
    #[must_use]
    pub const fn follows_freeform(&self) -> bool {
        self.follow_freeform
    }
    #[must_use]
    pub fn freeform(&self) -> &str {
        &self.freeform
    }
    #[must_use]
    pub fn error(&self) -> Option<&SafeError> {
        self.error.as_ref()
    }
    #[must_use]
    pub fn has_unsaved_draft(&self) -> bool {
        self.decision.status == UserDecisionStatus::Pending
            && (!self.freeform.is_empty()
                || !self.comment.is_empty()
                || !self.checked_options.is_empty()
                || self.confirmation.is_some())
    }
}

/// The decisions overlay is either its persistent pending list or one answer
/// editor.  Returning from the editor keeps the list available for re-display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionOverlayState {
    show_answers: bool,
    selected: usize,
    editor: Option<DecisionEditor>,
    requested: Option<UserDecisionId>,
    error: Option<&'static str>,
    /// Keep the inbox identity across missing or delayed observations.
    exact: Option<UserDecisionId>,
}

impl DecisionOverlayState {
    #[must_use]
    pub const fn show_answers(&self) -> bool {
        self.show_answers
    }
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.requested.is_some()
    }

    #[must_use]
    pub const fn request_error(&self) -> Option<&'static str> {
        self.error
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }
    #[must_use]
    pub fn editor(&self) -> Option<&DecisionEditor> {
        self.editor.as_ref()
    }
}

/// Stable identities in the merge-confirmed cleanup queue.
///
/// Names and PR metadata remain live projections outside this state. Selection
/// can therefore survive redraws without a refreshed row rebinding to another
/// session, and every removal is revalidated immediately before dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupQueueState {
    candidates: Vec<SessionId>,
    selected: BTreeSet<SessionId>,
    cursor: usize,
    in_flight: Option<SessionId>,
    feedback: Option<Notice>,
}

/// Stable identities selected for explicit session removal.
///
/// This is separate from [`CleanupQueueState`]: cleanup admits only completed
/// sessions whose visible PRs are all merged, while the explicit selector lists
/// every lifecycle row that the daemon says can be removed. Both queues dispatch
/// one removal at a time so the workspace's bounded session-command lane never
/// receives concurrent mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveQueueState {
    candidates: Vec<SessionId>,
    selected: BTreeSet<SessionId>,
    cursor: usize,
    in_flight: Option<SessionId>,
    force: bool,
    feedback: Option<Notice>,
}

impl RemoveQueueState {
    fn new(candidates: Vec<SessionId>, cursor: usize, force: bool) -> Self {
        Self {
            cursor: cursor.min(candidates.len().saturating_sub(1)),
            candidates,
            selected: BTreeSet::new(),
            in_flight: None,
            force,
            feedback: None,
        }
    }

    #[must_use]
    pub fn candidates(&self) -> &[SessionId] {
        &self.candidates
    }

    #[must_use]
    pub fn selected(&self) -> &BTreeSet<SessionId> {
        &self.selected
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub const fn in_flight(&self) -> Option<SessionId> {
        self.in_flight
    }

    #[must_use]
    pub const fn force(&self) -> bool {
        self.force
    }

    #[must_use]
    pub fn feedback(&self) -> Option<&Notice> {
        self.feedback.as_ref()
    }
}

impl CleanupQueueState {
    fn new(candidates: Vec<SessionId>) -> Self {
        Self {
            candidates,
            selected: BTreeSet::new(),
            cursor: 0,
            in_flight: None,
            feedback: None,
        }
    }

    #[must_use]
    pub fn candidates(&self) -> &[SessionId] {
        &self.candidates
    }

    #[must_use]
    pub fn selected(&self) -> &BTreeSet<SessionId> {
        &self.selected
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub const fn in_flight(&self) -> Option<SessionId> {
        self.in_flight
    }

    #[must_use]
    pub fn feedback(&self) -> Option<&Notice> {
        self.feedback.as_ref()
    }
}

impl EnvironmentEditor {
    fn loading(scope: EnvScope) -> Self {
        Self {
            scope,
            entries: Vec::new(),
            source: EnvironmentSourceEditor::default(),
            initial_source: None,
            error: None,
            saving: false,
            close_confirm: None,
        }
    }

    /// Which stored scope this editor reads and writes.
    #[must_use]
    pub const fn scope(&self) -> EnvScope {
        self.scope
    }
    #[must_use]
    pub fn entries(&self) -> &[EnvironmentEntry] {
        &self.entries
    }
    /// The `NAME=value` line being typed.
    #[must_use]
    pub fn draft(&self) -> &str {
        self.source.value()
    }
    /// Byte cursor in the multiline source.
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.source.cursor()
    }
    /// Whether the multiline editor's Save action owns Enter.
    #[must_use]
    pub const fn is_save_focused(&self) -> bool {
        self.source.is_save_focused()
    }
    #[must_use]
    pub fn error(&self) -> Option<&SafeError> {
        self.error.as_ref()
    }
    /// Whether the initial read is still in flight (no values refluxed yet).
    #[must_use]
    pub const fn is_loading(&self) -> bool {
        self.initial_source.is_none() && self.error.is_none()
    }
    /// Whether a save is in flight; the editor rejects edits and re-saves until
    /// it clears.
    #[must_use]
    pub const fn is_saving(&self) -> bool {
        self.saving
    }
    /// Whether the editor holds unsaved changes relative to the last loaded snapshot.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.initial_source
            .as_ref()
            .is_some_and(|initial| self.source.value() != initial)
    }
    /// Active unsaved-draft close confirmation choice, if open.
    #[must_use]
    pub const fn close_confirm(&self) -> Option<NoteCloseChoice> {
        self.close_confirm
    }
    /// Whether a complete saved snapshot is available for editing.
    pub(crate) fn can_edit(&self) -> bool {
        self.initial_source.is_some() && !self.saving
    }
}

/// daemon wire と独立した TUI の target projection。
///
/// `Ord` は [`AppState`] の PR inventory を target 単位で決定的に並べるために持つ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    /// workspace root。
    Root(WorkspaceId),
    /// stable session identity で追跡する session。
    Session(SessionId),
}

impl Target {
    /// Returns the owning session, or `None` for the workspace root. This is the
    /// scope discriminator threaded through the daemon launch vocabulary.
    #[must_use]
    pub fn session_id(self) -> Option<SessionId> {
        match self {
            Self::Root(_) => None,
            Self::Session(session) => Some(session),
        }
    }
}

/// Home の navigation cursor。action row と空 workspace の中立状態を区別する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// session が無い Home で、まだ action row を明示選択していない。
    Idle,
    /// root または session target を選ぶ。
    Target(Target),
    /// `+ new session` action row を選ぶ。
    NewSession,
}

/// 非同期操作を reducer が追跡する TUI-local token。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PendingToken(u64);

impl PendingToken {
    /// テストや backend adapter が token の数値を確認する。
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Rebuild a token from its raw value. Only tests synthesize effects
    /// directly; the reducer is the sole producer at runtime.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

/// pending の操作種別。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingKind {
    /// session create request。
    CreateSession,
}

/// 操作中表示と completion の対応付け。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingOperation {
    /// backend に渡す TUI-local token。
    pub token: PendingToken,
    /// 実行中の操作。
    pub kind: PendingKind,
    /// daemon-authoritative durable operation identity.
    pub operation_id: OperationId,
    /// User interaction count at acceptance. Landing is safe only when unchanged.
    pub interaction_at_accept: u64,
}

const MAX_PRESENTATION_MESSAGE_CHARS: usize = 240;

/// Normalize untrusted detail into a bounded, one-line terminal-safe summary.
///
/// Control characters become a single separating space and bidi controls
/// become a visible replacement character. This preserves useful wording
/// without allowing terminal control flow or visual reordering. The frame is a
/// second, fail-closed boundary for values which do not use these message types.
fn sanitize_presentation_message(message: &str) -> String {
    let mut sanitized = String::with_capacity(message.len().min(256));
    let mut character_count = 0;
    let mut previous_was_space = true;
    let mut truncated = false;

    for character in message.chars() {
        let character = if presentation_character_is_safe(character) {
            character
        } else if character.is_control() {
            ' '
        } else {
            '\u{fffd}'
        };
        if character == ' ' && previous_was_space {
            continue;
        }
        if character_count == MAX_PRESENTATION_MESSAGE_CHARS - 1 {
            truncated = true;
            break;
        }
        sanitized.push(character);
        character_count += 1;
        previous_was_space = character == ' ';
    }
    while sanitized.ends_with(' ') {
        sanitized.pop();
    }
    if truncated {
        sanitized.push('…');
    }
    sanitized
}

/// 画面に安全に表示できる通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// 表示する安全な文言。
    pub message: String,
}

impl Notice {
    /// 表示用に検証済みの文言を作る。
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            message: sanitize_presentation_message(&message),
        }
    }
}

/// A phase projected for one Home target. `Done` folds daemon `ended` and
/// `exited` together because neither leaves an interactive Agent pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPhase {
    /// No known Agent runtime belongs to the target.
    Absent,
    /// All known runtimes are ready.
    Ready,
    /// At least one runtime is executing work.
    Running,
    /// At least one runtime is waiting for input.
    Waiting,
    /// At least one runtime has ended or exited.
    Done,
}

impl TargetPhase {
    const fn rank(self) -> u8 {
        self.aggregation().rank()
    }

    /// The shared aggregation class of this projected phase, so a caller
    /// classifying a session reuses the core vocabulary instead of re-deriving
    /// its own mapping.
    #[must_use]
    pub const fn aggregation(self) -> AgentPhaseAggregation {
        match self {
            Self::Absent => AgentPhaseAggregation::Absent,
            Self::Ready => AgentPhaseAggregation::Ready,
            Self::Running => AgentPhaseAggregation::Running,
            Self::Waiting => AgentPhaseAggregation::Waiting,
            Self::Done => AgentPhaseAggregation::Done,
        }
    }

    fn from_agent_phase(phase: AgentPhase) -> Self {
        match AgentPhaseAggregation::from_phase(phase) {
            AgentPhaseAggregation::Absent => Self::Absent,
            AgentPhaseAggregation::Ready => Self::Ready,
            AgentPhaseAggregation::Running => Self::Running,
            AgentPhaseAggregation::Waiting => Self::Waiting,
            AgentPhaseAggregation::Done => Self::Done,
        }
    }
}

/// One runtime-local phase entry. The complete runtime reference is retained so
/// an update for one pane can never overwrite another pane in the same session.
///
/// The daemon's concrete [`AgentPhase`] is kept here instead of the session-level
/// [`TargetPhase`] fold. Callers which classify a whole target still fold through
/// [`TargetPhase::from_agent_phase`], while per-Agent surfaces (the sidebar Agent
/// row and Garden) keep `interrupted` distinct from `ended` / `exited`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePhase {
    pub runtime: AgentRuntimeRef,
    pub phase: AgentPhase,
}

/// A bounded, one-line message which is safe to show in a terminal.
///
/// Construction sanitizes defensively. Backend adapters must still map raw
/// diagnostic detail to stable user-facing summaries so filesystem paths and
/// credentials never become presentation content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeMessage(String);

impl SafeMessage {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        Self(sanitize_presentation_message(&message))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A safe error summary. `error_id` is the only diagnostic identifier retained
/// by the TUI-local projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeError {
    pub message: SafeMessage,
    pub error_id: String,
}

/// Safe daemon process lifecycle operations exposed by the Home modal.
///
/// Destructive `--force` variants deliberately stay in the CLI. These actions
/// either preserve live runtimes or are refused by the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAction {
    Start,
    Restart,
    Stop,
}

impl DaemonAction {
    pub const ALL: [Self; 3] = [Self::Start, Self::Restart, Self::Stop];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Start => "Start",
            Self::Restart => "Restart",
            Self::Stop => "Stop",
        }
    }

    #[must_use]
    pub const fn argument(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Restart => "restart",
            Self::Stop => "stop",
        }
    }

    #[must_use]
    const fn shifted(self, direction: i8) -> Self {
        let current = match self {
            Self::Start => 0,
            Self::Restart => 1,
            Self::Stop => 2,
        };
        let next = if direction > 0 {
            (current + 1) % Self::ALL.len()
        } else {
            (current + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

/// Controller-owned interaction state for the daemon management modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonControlState {
    selected: DaemonAction,
    pending: Option<(DaemonAction, PendingToken)>,
    result: Option<Result<Notice, SafeError>>,
    confirming_stop: Option<bool>,
}

impl Default for DaemonControlState {
    fn default() -> Self {
        Self {
            selected: DaemonAction::Restart,
            pending: None,
            result: None,
            confirming_stop: None,
        }
    }
}

impl DaemonControlState {
    #[must_use]
    pub const fn selected(&self) -> DaemonAction {
        self.selected
    }

    #[must_use]
    pub const fn pending(&self) -> Option<DaemonAction> {
        match self.pending {
            Some((action, _)) => Some(action),
            None => None,
        }
    }

    #[must_use]
    pub const fn result(&self) -> Option<&Result<Notice, SafeError>> {
        self.result.as_ref()
    }

    #[must_use]
    pub const fn confirming_stop(&self) -> Option<bool> {
        self.confirming_stop
    }
}

/// Feedback displayed in Home's fixed status area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feedback {
    Progress(SafeMessage),
    OperationError(SafeError),
    TerminalError(SafeError),
    Disconnected,
    /// The connection was restored; the next snapshot or replay can reconcile
    /// the visible state without requiring a key press.
    Reconnected,
    /// The daemon requested a snapshot replacement rather than applying a
    /// potentially incomplete replay.
    ResyncRequired,
}

/// Workspace-global drawer that currently owns root-pane input.
///
/// Director and the workspace terminal may both be visible. This focus is
/// therefore independent from either drawer's open flag and follows the most
/// recently opened surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceDrawerFocus {
    Director,
    Terminal,
}

/// controller が所有する application state。
// These bools are independent runtime flags (live-pane availability, forced
// action modal, Ctrl-C grace, quit-confirmation focus), not a combinable state
// machine, so a single enum would not model them.
// いずれも独立した設定で、enum にまとめると組み合わせが表現できなくなる。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    route: Route,
    overlay: Option<Overlay>,
    /// Home's right-anchored Director mode drawer.
    director_drawer_open: bool,
    /// Explicit screen inside the Director shell. Closing the drawer preserves
    /// this route so reopening returns to the same conversation.
    director_route: DirectorRoute,
    /// Home's bottom-anchored workspace-root generic terminal drawer. It is
    /// independent from Director and preserves the managed Home state beneath
    /// both drawers.
    root_terminal_drawer_open: bool,
    /// Whether the open workspace terminal keeps the same drawer UI but uses
    /// the full available screen height.
    root_terminal_full_height: bool,
    /// The open drawer that owns root-pane input. `None` iff both drawers are
    /// closed; the reducer keeps this invariant through every transition.
    workspace_drawer_focus: Option<WorkspaceDrawerFocus>,
    /// Local `New` flow inside the Director mode drawer. Candidate
    /// availability is injected with [`AvailableModels`]; opening and moving
    /// this picker performs no daemon work.
    director_new: DirectorNew,
    /// Optional workspace-configured provider model selected in the Director `New` chooser.
    director_new_model: Option<ModelSelector>,
    /// One root launch submitted from the picker. It remains fenced until the
    /// shell reports the matching completion, so repeated Enter cannot mint a
    /// second operation while the first request is in flight.
    director_launching: Option<OperationId>,
    note_editor: Option<NoteEditor>,
    saved_notes: Option<(SessionId, Scratchpad)>,
    saved_note_at: Option<DateTime<Utc>>,
    note_revision: u64,
    environment_editor: Option<EnvironmentEditor>,
    role_editor: Option<RoleEditor>,
    daemon_control: DaemonControlState,
    decisions: Vec<UserDecision>,
    decision_answers: Vec<UserDecision>,
    unread_decisions: std::collections::BTreeSet<UserDecisionId>,
    decision_completions: BTreeMap<UserDecisionId, DecisionCompletion>,
    decision_overlay: Option<DecisionOverlayState>,
    /// The visible Pull Request modal. It exists exactly while
    /// [`Overlay::Prs`] is the foreground overlay; an inventory request that has
    /// not produced a modal yet lives in [`pr_request`](Self::pr_request).
    pr_overlay: Option<PrOverlay>,
    /// Target of an explicit `p` request whose snapshot has not arrived yet.
    ///
    /// A request is not an overlay: nothing is drawn and no input is routed to
    /// it. The reducer keeps it only so the returning snapshot can open the
    /// modal on the target the user actually asked for.
    pr_request: Option<Target>,
    /// Exact inbox destination until the user changes or acts on its selection.
    pr_focus: Option<(Target, PrIdentity)>,
    /// The next new inventory must not announce a cancelled inbox visit.
    pr_cancelled: BTreeSet<Target>,
    cleanup_queue: Option<CleanupQueueState>,
    remove_queue: Option<RemoveQueueState>,
    restore_plan: Option<RestorePlanOverlayState>,
    session_overview: Option<SessionOverviewOverlay>,
    preview_overlay: Option<PreviewOverlay>,
    diff_overlay: Option<DiffOverlay>,
    /// Recently opened preview files per target, newest first. The finder shows
    /// them before anything is typed, so they outlive one overlay.
    preview_recent: Vec<(Target, Vec<String>)>,
    create_session: Option<CreateSessionForm>,
    rename_session: Option<RenameSessionForm>,
    session_labels: BTreeMap<SessionId, String>,
    create_session_error: Option<Notice>,
    terminal_launch_error: Option<Notice>,
    agent_launch_error: Option<Notice>,
    workspace: WorkspaceId,
    sessions: Vec<SessionId>,
    /// Workspace-local display preference; daemon lifecycle order is unchanged.
    session_order_revision: u64,
    /// 表示中 session の name。新規作成の同名 validation にだけ使う advisory copy で、
    /// authoritative な identity は [`sessions`](Self::sessions) が持つ。
    session_names: Vec<String>,
    favorite_sessions: std::collections::BTreeSet<SessionId>,
    session_favorites_revision: u64,
    keep_alive_sessions: std::collections::BTreeSet<SessionId>,
    session_keep_alives_revision: u64,
    /// Per-session lifecycle by stable identity, used to gate actions by
    /// capability (attach only when `can_use`). A session absent here is treated
    /// as `Available`, so pre-lifecycle callers keep their behaviour.
    session_lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
    /// Non-persistent daemon role assignment projection by stable identity.
    session_roles: BTreeMap<SessionId, SessionRoleProjection>,
    /// Daemon-authoritative PR rows by target. The workspace root and every
    /// session share this one projection, so the sidebar badge, the modal, and
    /// the modal's status tabs all read the same rows through
    /// [`prs_for`](Self::prs_for).
    prs: BTreeMap<Target, (u64, Vec<PrEntry>)>,
    session_pr_revision: u64,
    pr_auto_open: PrAutoOpen,
    pr_merge_celebrations: BTreeMap<SessionId, u64>,
    /// Read-only effective session-scope catalog used by the create picker.
    role_catalog: SessionRoleCatalog,
    branch_catalog: SessionBranchCatalog,
    selected: Selection,
    /// Managed session shown in Closeup. `None` means Home has no managed
    /// session target; workspace-root scope is deliberately not a fallback.
    active: Option<SessionId>,
    notice: Option<Notice>,
    runtimes: Vec<RuntimePhase>,
    feedback: Option<Feedback>,
    pending: Vec<PendingOperation>,
    next_pending_token: u64,
    interaction_count: u64,
    mascot_tick: u64,
    size: Option<(u16, u16)>,
    /// Whether presentation can currently draw the Garden without hiding Home
    /// behind an invisible overlay. The renderer injects this layout fact; the
    /// reducer uses it to admit both automatic and manual opening consistently.
    garden_available: bool,
    garden_sidebar_scroll: usize,
    garden_pointer: Option<(u16, u16)>,
    /// Last session press eligible to become the first half of a double click.
    /// The controller owns this stable identity after hit-testing; the shell
    /// supplies only coordinates and a monotonic timestamp.
    pending_session_click: Option<(SessionId, std::time::Duration)>,
    has_live_pane: bool,
    /// Whether the active target owns any pane tab — live, pending, ready, or
    /// interrupted history. The Closeup action modal is the launcher for an empty
    /// pane, so a target that owns a tab shows its tab strip instead (#510).
    has_pane_tab: bool,
    closeup_action_forced: bool,
    /// Agent CLIs installed on this machine, injected from the composition
    /// root's probe. Closeup refuses a `-m` selection outside this set instead
    /// of sending a launch the daemon cannot run.
    available_models: AvailableModels,
    /// The configured provider a Closeup `agent` without `-m` launches.
    default_model: DefaultModel,
    /// Workspace-configured provider models available for manual Agent launch.
    configured_agent_models: agent_command::ConfiguredAgentModels,
    ctrl_c_grace: bool,
    /// Focus of the exit prompt's three buttons. Opening the overlay resets it
    /// to [`ExitChoice::Quit`], so the historical `Ctrl-Q` + `Enter` still ends
    /// the process. The presentation layer projects this into the shared choice
    /// widget, keeping that widget out of this usecase-layer state.
    exit_choice: ExitChoice,
    /// Stable failed-delete or Switch-Ctrl-X target and focused answer (`true` = Yes).
    force_remove_confirmation: Option<(SessionId, bool)>,
    /// True when the confirmation was opened via Enter on a Failed/Delete row.
    force_remove_requires_failed_delete: bool,
}

/// The three answers the workspace exit prompt accepts.
///
/// Leaving and quitting are deliberately distinct: `Welcome` keeps the process
/// alive so another workspace can be opened without a restart, while `Quit` ends
/// the TUI. Neither is reachable without passing through the prompt, so a
/// mis-typed chord cannot fall into the wrong one (#556).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitChoice {
    /// Leave this workspace and return to the Welcome switcher. The process, and
    /// every daemon-owned terminal, keeps running.
    Welcome,
    /// End this TUI client. Daemon-owned terminals keep running.
    Quit,
    /// Stay in this workspace.
    Stay,
}

/// The drawer-local `New` flow.
///
/// `Empty` is deliberately distinct from `Choosing`: a machine with no
/// installed CLI never opens a zero-row picker and therefore cannot submit a
/// daemon request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectorNew {
    /// The conversation drawer is visible without its CLI chooser.
    #[default]
    Idle,
    /// An installed provider is highlighted but not yet confirmed.
    Choosing(DefaultModel),
    /// No supported Agent CLI is installed.
    Empty,
}

/// Explicit Director screen hierarchy. Transient Start/confirmation states are
/// layered over one of these retained routes and return to it on cancellation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DirectorRoute {
    #[default]
    Organization,
    Console,
}

impl ExitChoice {
    /// The prompt's buttons in display order. `Stay` is the cancel button and is
    /// therefore last, matching the `[ yes ] [ no ]` ordering of the two-choice
    /// confirmations.
    pub const ORDER: [Self; 3] = [Self::Welcome, Self::Quit, Self::Stay];

    /// Index of this choice in [`Self::ORDER`], for the button row's focus.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::Quit => 1,
            Self::Stay => 2,
        }
    }

    /// Move focus by one button, wrapping at both ends.
    #[must_use]
    const fn shifted(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Welcome, true) | (Self::Stay, false) => Self::Quit,
            (Self::Quit, true) | (Self::Welcome, false) => Self::Stay,
            (Self::Stay, true) | (Self::Quit, false) => Self::Welcome,
        }
    }

    /// The effects committing this choice asks the backend to run. Staying is the
    /// only answer with no effect.
    fn effects(self) -> Vec<Effect> {
        match self {
            Self::Welcome => vec![Effect::LeaveWorkspace],
            Self::Quit => vec![Effect::Detach],
            Self::Stay => Vec::new(),
        }
    }
}

impl AppState {
    /// Whether this exact session is a user favorite.
    #[must_use]
    pub fn is_favorite(&self, session: SessionId) -> bool {
        self.favorite_sessions.contains(&session)
    }

    /// Whether this exact session is pinned against automatic idle sleep / close.
    #[must_use]
    pub fn is_keep_alive(&self, session: SessionId) -> bool {
        self.keep_alive_sessions.contains(&session)
    }

    /// Daemon-authoritative set of keep-alive pinned sessions.
    #[must_use]
    pub fn keep_alive_sessions(&self) -> &std::collections::BTreeSet<SessionId> {
        &self.keep_alive_sessions
    }

    /// Local generation for change-driven sidebar keep-alive rendering.
    #[must_use]
    pub const fn session_keep_alives_revision(&self) -> u64 {
        self.session_keep_alives_revision
    }

    /// The first managed session is selected/active when present. An empty Home
    /// starts neutral instead of implicitly selecting the new-session action.
    #[must_use]
    pub fn home(workspace: WorkspaceId, sessions: Vec<SessionId>) -> Self {
        let active = sessions.first().copied();
        let selected = active.map_or(Selection::Idle, |session| {
            Selection::Target(Target::Session(session))
        });
        Self {
            route: Route::Home(HomeMode::Switch),
            overlay: None,
            director_drawer_open: false,
            director_route: DirectorRoute::Organization,
            root_terminal_drawer_open: false,
            root_terminal_full_height: false,
            workspace_drawer_focus: None,
            director_new: DirectorNew::Idle,
            director_new_model: None,
            director_launching: None,
            note_editor: None,
            saved_notes: None,
            saved_note_at: None,
            note_revision: 0,
            environment_editor: None,
            role_editor: None,
            daemon_control: DaemonControlState::default(),
            decisions: Vec::new(),
            decision_answers: Vec::new(),
            unread_decisions: std::collections::BTreeSet::new(),
            decision_completions: BTreeMap::new(),
            decision_overlay: None,
            pr_overlay: None,
            pr_request: None,
            pr_focus: None,
            pr_cancelled: BTreeSet::new(),
            cleanup_queue: None,
            remove_queue: None,
            restore_plan: None,
            session_overview: None,
            preview_overlay: None,
            diff_overlay: None,
            preview_recent: Vec::new(),
            create_session: None,
            rename_session: None,
            session_labels: BTreeMap::new(),
            create_session_error: None,
            terminal_launch_error: None,
            agent_launch_error: None,
            workspace,
            sessions,
            session_order_revision: 0,
            session_names: Vec::new(),
            favorite_sessions: std::collections::BTreeSet::new(),
            session_favorites_revision: 0,
            keep_alive_sessions: std::collections::BTreeSet::new(),
            session_keep_alives_revision: 0,
            session_lifecycles: BTreeMap::new(),
            session_roles: BTreeMap::new(),
            prs: BTreeMap::new(),
            session_pr_revision: 0,
            pr_auto_open: PrAutoOpen::default(),
            pr_merge_celebrations: BTreeMap::new(),
            role_catalog: SessionRoleCatalog::default(),
            branch_catalog: SessionBranchCatalog::default(),
            selected,
            active,
            notice: None,
            runtimes: Vec::new(),
            feedback: None,
            pending: Vec::new(),
            next_pending_token: 1,
            interaction_count: 0,
            mascot_tick: 0,
            size: None,
            garden_available: true,
            garden_sidebar_scroll: 0,
            garden_pointer: None,
            pending_session_click: None,
            has_live_pane: false,
            has_pane_tab: false,
            closeup_action_forced: false,
            available_models: AvailableModels::all(),
            default_model: DefaultModel::default(),
            configured_agent_models: agent_command::ConfiguredAgentModels::default(),
            ctrl_c_grace: false,
            exit_choice: ExitChoice::Quit,
            force_remove_confirmation: None,
            force_remove_requires_failed_delete: false,
        }
    }

    /// 常駐 route。
    #[must_use]
    pub const fn route(&self) -> Route {
        self.route
    }
    /// The pointer is display-only; stable click targets still come from the drawn frame.
    #[must_use]
    pub const fn garden_pointer(&self) -> Option<(u16, u16)> {
        self.garden_pointer
    }

    /// Requested scroll offset in the Garden session list.
    #[must_use]
    pub const fn garden_sidebar_scroll(&self) -> usize {
        self.garden_sidebar_scroll
    }

    /// 最前面 overlay。閉じても [`route`](Self::route) は変わらない。
    #[must_use]
    pub const fn overlay(&self) -> Option<Overlay> {
        self.overlay
    }
    /// Whether the frontmost Director mode drawer owns Home input.
    #[must_use]
    pub const fn director_drawer_open(&self) -> bool {
        self.director_drawer_open
    }
    /// Screen currently retained inside Director.
    #[must_use]
    pub const fn director_route(&self) -> DirectorRoute {
        self.director_route
    }
    /// Whether the workspace-root terminal drawer owns Home input.
    #[must_use]
    pub const fn root_terminal_drawer_open(&self) -> bool {
        self.root_terminal_drawer_open
    }
    /// Whether the workspace terminal occupies the full available height.
    #[must_use]
    pub const fn root_terminal_full_height(&self) -> bool {
        self.root_terminal_full_height
    }
    /// Whether either workspace-global drawer is frontmost.
    #[must_use]
    pub const fn workspace_drawer_open(&self) -> bool {
        self.director_drawer_open || self.root_terminal_drawer_open
    }
    /// The visible workspace-global drawer that currently owns input.
    #[must_use]
    pub const fn workspace_drawer_focus(&self) -> Option<WorkspaceDrawerFocus> {
        self.workspace_drawer_focus
    }
    /// Current local state of the drawer's explicit Agent CLI chooser.
    #[must_use]
    pub const fn director_new(&self) -> DirectorNew {
        self.director_new
    }
    /// Operation currently fenced by the drawer's root launch flow.
    #[must_use]
    pub const fn director_launching(&self) -> Option<OperationId> {
        self.director_launching
    }
    /// Home sidebar mascot animation frame. Only [`AppEvent::Tick`] advances it.
    #[must_use]
    pub const fn mascot_tick(&self) -> u64 {
        self.mascot_tick
    }
    /// The last successful note save, until the next authoritative snapshot.
    #[must_use]
    pub fn saved_notes(&self) -> Option<&(SessionId, Scratchpad)> {
        self.saved_notes.as_ref()
    }

    /// Revision of the save acknowledgement used by the session-row cache.
    #[must_use]
    pub const fn note_revision(&self) -> u64 {
        self.note_revision
    }

    #[must_use]
    pub const fn saved_note_at(&self) -> Option<DateTime<Utc>> {
        self.saved_note_at
    }

    /// Open note editor, including unsaved values after a save failure.
    #[must_use]
    pub fn note_editor(&self) -> Option<&NoteEditor> {
        self.note_editor.as_ref()
    }
    /// Open display-name editor, retaining its draft across save failures.
    #[must_use]
    pub fn rename_session_form(&self) -> Option<&RenameSessionForm> {
        self.rename_session.as_ref()
    }

    #[must_use]
    pub fn session_labels(&self) -> &BTreeMap<SessionId, String> {
        &self.session_labels
    }

    /// Open new-session form, including values retained after validation failure.
    #[must_use]
    pub fn create_session_form(&self) -> Option<&CreateSessionForm> {
        self.create_session.as_ref()
    }
    /// Safe message for the create-failure dialog, present exactly while
    /// [`Overlay::CreateSessionError`] is open.
    #[must_use]
    pub fn create_session_error(&self) -> Option<&Notice> {
        self.create_session_error.as_ref()
    }
    /// Safe message for the terminal-launch failure dialog, present exactly
    /// while [`Overlay::TerminalLaunchError`] is open.
    #[must_use]
    pub fn terminal_launch_error(&self) -> Option<&Notice> {
        self.terminal_launch_error.as_ref()
    }
    /// Safe message for the Agent-launch failure dialog, present exactly while
    /// [`Overlay::AgentLaunchError`] is open.
    #[must_use]
    pub fn agent_launch_error(&self) -> Option<&Notice> {
        self.agent_launch_error.as_ref()
    }
    /// Open environment editor, including unsaved values after a save failure.
    #[must_use]
    pub fn environment_editor(&self) -> Option<&EnvironmentEditor> {
        self.environment_editor.as_ref()
    }
    #[must_use]
    pub fn role_editor(&self) -> Option<&RoleEditor> {
        self.role_editor.as_ref()
    }

    /// Current selection, pending action, and safe result in the daemon modal.
    #[must_use]
    pub const fn daemon_control(&self) -> &DaemonControlState {
        &self.daemon_control
    }
    /// Pending decisions across the daemon's workspaces.
    #[must_use]
    pub fn decisions(&self) -> &[UserDecision] {
        &self.decisions
    }
    /// Saved answers still awaiting the requesting agent's receipt.
    #[must_use]
    pub fn decision_answers(&self) -> &[UserDecision] {
        &self.decision_answers
    }
    /// Pending decisions the user has not opened from the notice centre yet.
    #[must_use]
    pub fn unread_decision_ids(&self) -> &std::collections::BTreeSet<UserDecisionId> {
        &self.unread_decisions
    }
    /// Capture only when leaving a workspace, never on the frame tick.
    #[must_use]
    pub fn decision_snapshot(&self) -> DecisionSnapshot {
        DecisionSnapshot {
            decisions: self.decisions.clone(),
            answers: self.decision_answers.clone(),
            unread: self.unread_decisions.clone(),
            completions: self.decision_completions.clone(),
        }
    }
    /// Open decision list/editor state, if its overlay is visible.
    #[must_use]
    pub fn decision_overlay(&self) -> Option<&DecisionOverlayState> {
        self.decision_overlay.as_ref()
    }
    /// Open Pull Request overlay state, including its cursor and any safe error.
    #[must_use]
    pub fn pr_overlay(&self) -> Option<&PrOverlay> {
        self.pr_overlay.as_ref()
    }
    /// Target of the PR inventory request that has not produced a modal yet.
    /// A request is invisible and owns no input; the modal appears only once
    /// the daemon's snapshot proves there is something to show.
    #[must_use]
    #[cfg(test)]
    pub const fn pr_request(&self) -> Option<Target> {
        self.pr_request
    }
    /// Open merge-confirmed cleanup queue, including its stable selection.
    #[must_use]
    pub fn cleanup_queue(&self) -> Option<&CleanupQueueState> {
        self.cleanup_queue.as_ref()
    }
    /// Open explicit session-removal checklist, including stable selection.
    #[must_use]
    pub fn remove_queue(&self) -> Option<&RemoveQueueState> {
        self.remove_queue.as_ref()
    }
    /// Open workspace restore plan checklist for post-restart recovery.
    #[must_use]
    pub fn restore_plan(&self) -> Option<&RestorePlanOverlayState> {
        self.restore_plan.as_ref()
    }
    #[must_use]
    pub fn session_overview(&self) -> Option<&SessionOverviewOverlay> {
        self.session_overview.as_ref()
    }
    /// Open file preview overlay state, including finder and document state.
    #[must_use]
    pub fn preview_overlay(&self) -> Option<&PreviewOverlay> {
        self.preview_overlay.as_ref()
    }

    #[must_use]
    pub fn diff_overlay(&self) -> Option<&DiffOverlay> {
        self.diff_overlay.as_ref()
    }
    /// navigation cursor。
    #[must_use]
    pub const fn selected(&self) -> Selection {
        self.selected
    }
    /// command / Closeup の managed session。
    #[must_use]
    pub const fn active(&self) -> Option<SessionId> {
        self.active
    }
    /// この Home が投影している workspace identity。
    #[must_use]
    pub const fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
    /// snapshot の stable session identity。
    #[must_use]
    pub fn sessions(&self) -> &[SessionId] {
        &self.sessions
    }
    /// Generation of manual session-order changes, used by the row cache.
    #[must_use]
    pub const fn session_order_revision(&self) -> u64 {
        self.session_order_revision
    }
    /// Generation of favorite changes used by the interactive session-row cache.
    #[must_use]
    pub const fn session_favorites_revision(&self) -> u64 {
        self.session_favorites_revision
    }
    /// Apply the local display preference to a fresh authoritative membership.
    /// Existing identities keep their positions; newly observed sessions append
    /// in snapshot order. Before the first reorder, follow snapshot order.
    pub fn order_session_snapshot(&self, sessions: &mut [SessionId]) {
        if self.session_order_revision != 0 {
            sessions.sort_by_key(|id| {
                self.sessions
                    .iter()
                    .position(|current| current == id)
                    .unwrap_or(usize::MAX)
            });
        }
    }
    /// 表示中 session の name（同名 validation 用の advisory copy）。
    #[must_use]
    pub fn session_names(&self) -> &[String] {
        &self.session_names
    }
    /// Per-session lifecycle by stable identity, for the runtime sync guard.
    #[must_use]
    pub fn session_lifecycles(&self) -> &BTreeMap<SessionId, SessionLifecycleProjection> {
        &self.session_lifecycles
    }
    #[must_use]
    pub fn session_roles(&self) -> &BTreeMap<SessionId, SessionRoleProjection> {
        &self.session_roles
    }
    /// Local generation for change-driven sidebar row reconstruction.
    #[must_use]
    pub const fn session_pr_revision(&self) -> u64 {
        self.session_pr_revision
    }
    pub fn set_pr_auto_open(&mut self, mode: PrAutoOpen) {
        self.pr_auto_open = mode;
    }
    #[must_use]
    pub fn celebrates_pr_merge(&self, session: SessionId) -> bool {
        self.pr_merge_celebrations
            .get(&session)
            .is_some_and(|until| self.mascot_tick <= *until)
    }
    #[must_use]
    #[cfg(test)]
    pub fn role_catalog(&self) -> &SessionRoleCatalog {
        &self.role_catalog
    }
    /// Whether the session at this stable identity is a usable (attachable)
    /// checkout. A session with no lifecycle projection is treated as usable;
    /// a `Failed` row reports `false`, so attach is not offered.
    #[must_use]
    pub(crate) fn session_can_use(&self, session: SessionId) -> bool {
        self.session_lifecycles
            .get(&session)
            .is_none_or(|lifecycle| lifecycle.capabilities().can_use)
    }
    /// Whether the session at this stable identity accepts a removal request.
    /// Legacy callers without lifecycle projections keep their established
    /// behavior, while a daemon-authoritative `Deleting` row cannot be retried.
    #[must_use]
    fn session_can_remove(&self, session: SessionId) -> bool {
        self.session_lifecycles
            .get(&session)
            .is_none_or(|lifecycle| lifecycle.capabilities().can_remove)
    }
    /// A cleanup candidate has a fully observed, merge-only visible PR set and
    /// no Agent which may still be producing work. The daemon remains the final
    /// authority for dirty worktrees, terminals, and Git teardown.
    fn session_can_cleanup(&self, session: SessionId) -> bool {
        let Some(prs) = self.session_prs(session) else {
            return false;
        };
        let mut visible = prs.iter().filter(|pr| pr.state != PrState::Dismissed);
        let Some(first) = visible.next() else {
            return false;
        };
        first.state == PrState::Merged
            && visible.all(|pr| pr.state == PrState::Merged)
            && self.session_can_remove(session)
            && matches!(
                self.phase_for(Target::Session(session)),
                TargetPhase::Absent | TargetPhase::Done
            )
    }
    /// 最後の safe notice。
    #[must_use]
    pub fn notice(&self) -> Option<&Notice> {
        self.notice.as_ref()
    }
    /// 実行中操作。
    #[must_use]
    pub fn pending(&self) -> &[PendingOperation] {
        &self.pending
    }
    /// Runtime phases retained for the current workspace only.
    #[must_use]
    pub fn runtimes(&self) -> &[RuntimePhase] {
        &self.runtimes
    }
    /// The current safe feedback for the fixed Home feedback area.
    #[must_use]
    pub fn feedback(&self) -> Option<&Feedback> {
        self.feedback.as_ref()
    }
    /// Aggregates phase for a target using `done > waiting > running > ready > absent`.
    #[must_use]
    pub fn phase_for(&self, target: Target) -> TargetPhase {
        let scope = target.session_id();
        self.runtimes
            .iter()
            .filter(|entry| entry.runtime.session_id == scope)
            .map(|entry| TargetPhase::from_agent_phase(entry.phase))
            .max_by_key(|phase| phase.rank())
            .unwrap_or(TargetPhase::Absent)
    }
    /// 最後に受け取った terminal geometry。
    #[must_use]
    pub const fn size(&self) -> Option<(u16, u16)> {
        self.size
    }
    /// Whether the current Home projection has a live terminal or Agent pane.
    #[must_use]
    pub const fn has_live_pane(&self) -> bool {
        self.has_live_pane
    }
    /// Monotonic count of user interactions (keys and live input) applied so far.
    ///
    /// A launch accepted at count `n` may only auto-focus its completed pane while
    /// this still reads `n`; a later key or input moves it and cancels the steal.
    /// This is the same gate the create-session flow uses via
    /// [`PendingOperation::interaction_at_accept`].
    #[must_use]
    pub const fn interaction_count(&self) -> u64 {
        self.interaction_count
    }
    /// Whether the next management `Ctrl-C` is deliberately absorbed.
    #[must_use]
    pub const fn ctrl_c_grace(&self) -> bool {
        self.ctrl_c_grace
    }
    /// Which button the exit prompt currently focuses. The presentation layer
    /// reads this to draw the shared choice buttons in the right state.
    #[must_use]
    pub const fn exit_choice(&self) -> ExitChoice {
        self.exit_choice
    }
    /// Failed-delete target and whether Yes is focused while its prompt is open.
    #[must_use]
    pub const fn force_remove_confirmation(&self) -> Option<(SessionId, bool)> {
        self.force_remove_confirmation
    }
    /// The Agent CLIs a Closeup `agent` command may select.
    #[must_use]
    pub const fn available_models(&self) -> AvailableModels {
        self.available_models
    }
    /// The provider a Closeup `agent` without `-m` launches.
    #[must_use]
    pub const fn default_model(&self) -> DefaultModel {
        self.default_model
    }
    /// Apply the observed CLI availability and the configured default provider.
    /// The composition root supplies both, so this usecase performs no PATH or
    /// settings IO of its own.
    pub const fn set_agent_models(&mut self, available: AvailableModels, default: DefaultModel) {
        self.available_models = available;
        self.default_model = default;
    }
    /// Workspace-configured provider models for manual Agent launch.
    #[must_use]
    pub fn configured_agent_models(&self) -> &agent_command::ConfiguredAgentModels {
        &self.configured_agent_models
    }
    /// Apply workspace-configured provider models loaded from `.usagi/config.toml`.
    pub fn set_configured_agent_models(
        &mut self,
        configured: agent_command::ConfiguredAgentModels,
    ) {
        self.configured_agent_models = configured;
    }
    /// Optional model currently selected in the Director `New` chooser.
    #[must_use]
    pub fn director_new_model(&self) -> Option<&ModelSelector> {
        self.director_new_model.as_ref()
    }

    /// Convert the managed active session to the target vocabulary used at
    /// daemon/pane boundaries. This never manufactures `Target::Root`.
    fn active_target(&self) -> Option<Target> {
        self.active.map(Target::Session)
    }

    /// Resolve the session whose files the Preview overlay may search.
    ///
    /// Switch is a cursor-driven inspection surface, so Preview follows the
    /// selected sidebar session just like the right-pane preview. Closeup keeps
    /// operating on its active session. Neither route manufactures a workspace
    /// root target or accepts a stale session identity.
    /// Recently opened preview files of `target`, newest first.
    fn preview_recent_of(&self, target: Target) -> Vec<String> {
        self.preview_recent
            .iter()
            .find(|(recorded, _)| *recorded == target)
            .map_or_default(|(_, files)| files.clone())
    }

    /// Replace one target's recently opened preview files.
    ///
    /// The target moves to the end, so the history that gets dropped is the one
    /// nobody has opened a file from for the longest time, not merely the one
    /// recorded first.
    pub(super) fn set_preview_recent(&mut self, target: Target, files: Vec<String>) {
        self.preview_recent
            .retain(|(recorded, _)| *recorded != target);
        self.preview_recent.push((target, files));
        if self.preview_recent.len() > MAX_PREVIEW_RECENT_TARGETS {
            self.preview_recent.remove(0);
        }
    }

    pub(crate) fn file_preview_target(&self) -> Option<Target> {
        let session = match self.route {
            Route::Home(HomeMode::Switch) => match self.selected {
                Selection::Target(Target::Session(session)) => session,
                Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => {
                    return None;
                }
            },
            Route::Home(HomeMode::Closeup) => self.active?,
        };
        self.sessions
            .contains(&session)
            .then_some(Target::Session(session))
    }

    fn rows(&self) -> Vec<Selection> {
        let mut rows = Vec::with_capacity(self.sessions.len() + 1);
        rows.extend(
            self.sessions
                .iter()
                .copied()
                .map(|id| Selection::Target(Target::Session(id))),
        );
        rows.push(Selection::NewSession);
        rows
    }

    fn move_selection(&mut self, direction: i8) {
        let rows = self.rows();
        let current = rows
            .iter()
            .position(|row| *row == self.selected)
            .unwrap_or(0);
        let next = if direction > 0 {
            (current + 1) % rows.len()
        } else {
            (current + rows.len() - 1) % rows.len()
        };
        self.selected = rows[next];
    }

    /// Move the cursor directly to `selection` when it names a live row.
    /// The presentation's sidebar layout only resolves a
    /// row that exists, but the reducer stays defensive so a stale pointer event
    /// can never point the cursor at a session that has since disappeared.
    fn select_row(&mut self, selection: Selection) {
        if self.rows().contains(&selection) {
            self.selected = selection;
        }
    }

    fn reconcile_sessions(&mut self, previous_sessions: &[SessionId]) {
        let rows = self.rows();
        if !rows.contains(&self.selected) {
            self.selected = match self.selected {
                Selection::Target(Target::Session(session)) => {
                    replacement_session(previous_sessions, &self.sessions, session, |_| true)
                        .map_or(Selection::Idle, |session| {
                            Selection::Target(Target::Session(session))
                        })
                }
                Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => {
                    self.sessions
                        .first()
                        .copied()
                        .map_or(Selection::Idle, |session| {
                            Selection::Target(Target::Session(session))
                        })
                }
            };
        }
        if let Some(active) = self.active
            && (!self.sessions.contains(&active) || !self.session_can_use(active))
        {
            self.active =
                replacement_session(previous_sessions, &self.sessions, active, |session| {
                    self.session_can_use(session)
                });
        }
        if self.active.is_none() {
            self.route = Route::Home(HomeMode::Switch);
            if self.overlay == Some(Overlay::Closeup) {
                self.overlay = None;
                self.closeup_action_forced = false;
            }
        }
    }
}

/// Semantic target resolved against the Home frame that was actually drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarPointerTarget {
    /// Select a visible row, or activate it on a second press.
    Row(Selection),
    /// Open the visible pull-request badge for this stable session.
    PullRequests(SessionId),
    /// Open the visible generated-file action for this stable session.
    Artifacts(SessionId),
}

/// Choose a deterministic surviving row at the removed session's former
/// display position. Candidates after that position win; otherwise the last
/// earlier candidate wins. The predicate lets active reconciliation exclude
/// failed/deleting sessions while cursor reconciliation retains their rows.
fn replacement_session(
    previous: &[SessionId],
    current: &[SessionId],
    removed: SessionId,
    eligible: impl Fn(SessionId) -> bool,
) -> Option<SessionId> {
    let former_index = previous
        .iter()
        .position(|session| *session == removed)
        .unwrap_or_default();
    current
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, session)| eligible(*session))
        .find(|(index, _)| *index >= former_index)
        .map(|(_, session)| session)
        .or_else(|| current.iter().copied().rfind(|session| eligible(*session)))
}

/// Fixed chrome rows (title + spacer) above the Home sidebar's row body. Mirrors
/// `views::workspace`'s `CHROME_ROWS`; a compile-time assertion there keeps the
/// hit-test and the render agreeing on the geometry.
pub(crate) const SIDEBAR_CHROME_ROWS: usize = 2;
/// Desired Home sidebar left-pane width. The split clamps it to leave the right
/// pane at least one column. Mirrors `views::workspace`'s `LEFT_WIDTH`.
pub(crate) const SIDEBAR_LEFT_WIDTH: usize = 36;
/// Established session-row footprint: summary, change history, and Agent states.
/// Presentation resolves pointer targets using its actual rendered layout.
pub(crate) const SIDEBAR_SESSION_ROW_LINES: usize = 3;
/// terminal adapter が将来投影する入力語彙。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppKey {
    /// cursor を前の row へ動かす。
    Up,
    /// cursor を次の row へ動かす。
    Down,
    /// Select the previous usable managed session. Closeup also activates it.
    PreviousSession,
    /// Select the next usable managed session. Closeup also activates it.
    NextSession,
    /// Move the focus left within a horizontal choice (the Yes/No confirmation).
    /// Outside such an overlay it is inert.
    Left,
    /// Move the focus right within a horizontal choice (the Yes/No confirmation).
    /// Outside such an overlay it is inert.
    Right,
    /// selected target を active にし Closeup を開く。
    Enter,
    /// Move to the next field in a local form.
    Tab,
    /// Move to the previous field or button in a local form/confirmation.
    BackTab,
    /// Delete the final character in the selected local form field.
    Backspace,
    /// Delete the grapheme after the cursor in an active local text editor.
    Delete,
    /// Insert one bracketed-paste payload into the focused Home input.
    Paste(String),
    /// Ctrl-A / terminals that decode it as Home while Home is in Switch mode.
    CtrlA,
    /// Ctrl-O returns Closeup to Switch. It has no effect while already in Switch.
    CtrlO,
    /// Ctrl-O ] selects the next Closeup tab.
    CtrlN,
    /// Ctrl-O [ selects the previous Closeup tab.
    CtrlP,
    /// Home navigation. Inside a create form it is deliberately inert: this
    /// string-only reducer has no byte cursor, and must never reopen the form.
    Home,
    /// End navigation in an active local text editor.
    End,
    /// Shift+arrow / Shift+Home/End text selection keys in local text editors.
    SelectLeft,
    SelectRight,
    SelectHome,
    SelectEnd,
    /// 最前面の overlay を閉じる。Home の mode は変えない。
    Escape,
    /// Management-screen Ctrl-C. It is ignored in Switch mode; live Ctrl-C is
    /// classified before it reaches this reducer and is passed through to the PTY.
    CtrlC,
    /// Management-screen Ctrl-Q. Live Ctrl-Q is likewise PTY passthrough.
    CtrlQ,
    /// Remove the selected session, purging it when it is a diagnosed integrity
    /// orphan, or dismiss the selected object from another management surface.
    CtrlX,
    /// Open the detach confirmation from a reserved live-pane action.
    OpenQuitConfirmation,
    /// Toggle the frontmost Director mode drawer. Opening is ignored while an
    /// existing modal overlay owns input; while open, this and Escape are the
    /// only keys that mutate Home state.
    ToggleDirectorDrawer,
    /// Toggle the bottom workspace-root terminal drawer (`Ctrl-O Ctrl-T`, with
    /// `Ctrl-O t` retained for compatibility). Opening explicitly asks the
    /// daemon to open or reuse the trusted root shell.
    ToggleRootTerminalDrawer,
    /// Toggle the open workspace terminal between drawer and full-height modes.
    ToggleRootTerminalFullHeight,
    /// Open a new tab in the already-open workspace-root terminal drawer.
    OpenRootTerminal,
    /// Open the Director mode drawer and its explicit New CLI picker.
    OpenDirectorNew,
    /// Open the Director Organization screen.
    OpenDirectorOrganization,
    /// Open the selected root Director Agent from its retained parent.
    OpenDirectorConsole,
    /// Move one level up inside Director without closing the drawer.
    DirectorBack,
    /// workspace scope overlay を開く。
    OpenOverview,
    /// workspace Garden を直接開く。
    OpenGarden,
    /// target scope overlay を開く。
    OpenCloseupOverlay,
    /// Open the active target's scratchpad. No keyboard chord is assigned here.
    OpenNotes,
    /// Open the active target's environment editor.
    OpenEnvironment,
    /// Open the active target's Pull Request list overlay (`Ctrl-O p`).
    OpenPrs,
    /// Open the exact PR selected in the cross-workspace inbox.
    OpenPullRequest(PrIdentity),
    /// Open the selected session's file preview overlay.
    OpenPreview,
    /// Open the selected session's or workspace root's Git diff viewer (`Ctrl-O u`).
    OpenDiff,
    /// Open the selected session's artifacts, or the workspace-wide inventory.
    OpenArtifacts,
    /// Open the daemon's durable pending decision list.
    OpenDecisions,
    /// Refresh and open the exact pending question selected in the inbox.
    OpenDecision(UserDecisionId),
    /// Move within the pending list or current decision options.
    DecisionPrevious,
    /// Move within the pending list or current decision options.
    DecisionNext,
    /// Scroll the active viewport one page towards its beginning.
    PageUp,
    /// Scroll the active viewport one page towards its end.
    PageDown,
    /// Replace the permitted freeform answer draft.
    SetDecisionFreeform(String),
    /// Submit the selected stable option or nonempty permitted freeform text.
    SubmitDecision,
    /// Choose which scratchpad section the overlay displays.
    SelectNoteSection(NoteSection),
    /// Replace the note editor draft.
    SetNoteDraft(String),
    /// Add the draft as a todo / decision, or apply it as the free-form note.
    CommitNoteDraft,
    /// Toggle a todo without removing checklist entries in bulk.
    ToggleTodo(usize),
    /// Persist the current scratchpad through its owning port.
    SaveNotes,
    /// Persist the current environment through its owning port.
    SaveEnvironment,
    /// Toggle and save the raw, lossless role catalog editor.
    ToggleRoleScope,
    SaveRoles,
    /// 将来の terminal input / command vocabulary 用の文字入力。
    Char(char),
    /// Overview modal の現在の入力を registry 経由で実行する。
    SubmitOverview(String),
    /// Closeup modal の現在の入力を registry 経由で実行する。
    SubmitCloseup(String),
}

/// Converts a non-live terminal input into Home management input.
///
/// This function is deliberately not used for a daemon-owned live pane: callers
/// must route those events through `LiveInputClassifier`, where Ctrl-A and Ctrl-O
/// remain PTY bytes. Some terminals expose Ctrl-A as byte U+0001 while others
/// report a modified `a` or `Home`; all three map to the same Home action here.
#[must_use]
pub fn classify_management_input(input: LiveInput) -> Option<AppKey> {
    let LiveInput::Key(key) = input else {
        return None;
    };
    if key.kind == KeyEventKind::Release {
        return None;
    }
    match key.code {
        KeyCode::Char('x' | 'X') if is_control_and_shift(key.modifiers) => Some(AppKey::CtrlX),
        KeyCode::Char('\u{13}') if !key.modifiers.shift && !key.modifiers.alt => {
            Some(AppKey::SaveRoles)
        }
        KeyCode::Char('s')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::SaveRoles)
        }
        KeyCode::Char('\u{f}') if !key.modifiers.shift && !key.modifiers.alt => Some(AppKey::CtrlO),
        KeyCode::Char('o')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::CtrlO)
        }
        KeyCode::Char('\u{e}') if !key.modifiers.shift && !key.modifiers.alt => Some(AppKey::CtrlN),
        KeyCode::Char('n')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::CtrlN)
        }
        KeyCode::Char('\u{10}') if !key.modifiers.shift && !key.modifiers.alt => {
            Some(AppKey::CtrlP)
        }
        KeyCode::Char('p')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::CtrlP)
        }
        KeyCode::Char('\u{1}') if !key.modifiers.shift && !key.modifiers.alt => Some(AppKey::CtrlA),
        KeyCode::Char('a')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::CtrlA)
        }
        KeyCode::Char('\u{18}') if !key.modifiers.shift && !key.modifiers.alt => {
            Some(AppKey::CtrlX)
        }
        KeyCode::Char('x')
            if key.modifiers.control && !key.modifiers.shift && !key.modifiers.alt =>
        {
            Some(AppKey::CtrlX)
        }
        KeyCode::Home => Some(AppKey::CtrlA),
        KeyCode::End => Some(AppKey::End),
        KeyCode::Delete => Some(AppKey::Delete),
        KeyCode::Enter => Some(AppKey::Enter),
        KeyCode::Tab => Some(AppKey::Tab),
        KeyCode::BackTab => Some(AppKey::BackTab),
        KeyCode::Backspace => Some(AppKey::Backspace),
        KeyCode::Escape => Some(AppKey::Escape),
        KeyCode::PageUp => Some(AppKey::PageUp),
        KeyCode::PageDown => Some(AppKey::PageDown),
        KeyCode::Up => Some(AppKey::Up),
        KeyCode::Down => Some(AppKey::Down),
        KeyCode::Left => Some(AppKey::Left),
        KeyCode::Right => Some(AppKey::Right),
        KeyCode::Char(character) if !key.modifiers.control => Some(AppKey::Char(character)),
        _ => None,
    }
}

/// reducer の入力。実 terminal adapter はこの語彙へ変換するだけでよい。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEvent {
    /// Open an exact artifact selected by the process search picker.
    OpenArtifact { target: Target, path: String },
    /// live terminal input。現行 Home reducer は接続 seam を提供し、pane routing は runtime 合成側が担う。
    Input(LiveInput),
    /// The runtime's current live-pane availability, sampled on every event.
    /// The reducer treats it as a *level* and reacts only on the edge: a
    /// live→non-live transition arms the one-shot Ctrl-C grace, while a
    /// non-live→live transition drops an unforced Closeup action modal. A
    /// re-sampled level that has not changed is inert, so an overlay opened in
    /// the same event batch (quit confirmation, PR / Preview, notes) and the
    /// Ctrl-C grace both survive the next sample.
    LivePaneAvailability(bool),
    /// Whether the active target owns any pane tab, sampled by the shell from
    /// the pane registry.
    ///
    /// Like [`Self::LivePaneAvailability`] this is a level, and only its edge
    /// matters. A non-live tab — an interrupted Agent history above all — can be
    /// selected and acted on without changing overlay state. A forced action
    /// modal and every other overlay are left untouched.
    ///
    /// `error` is the pane's safe failure message (set when a launch failed
    /// rather than the pane exiting cleanly). When the last tab disappears, a
    /// `Some` value becomes the empty Closeup's notice so the user sees why the
    /// pane never came up instead of a silent bounce back.
    PaneTabAvailability {
        available: bool,
        error: Option<String>,
    },
    /// Open the selected unusable session only to reach pane tabs the daemon
    /// still owns. The runtime emits this event after proving that exact target
    /// has a retained tab, so a failed/deleting checkout gains no launch or
    /// filesystem capability while its Agent can still receive Ctrl-D.
    RetainedPaneActivated(Target),
    /// キー入力。
    Key(AppKey),
    /// terminal size の変更。
    Resize { width: u16, height: u16 },
    /// Presentation-level Garden layout availability for the current terminal.
    GardenAvailability(bool),
    /// 定期 tick。
    Tick,
    /// backend snapshot / notice。
    Backend(BackendEvent),
    /// request completion。
    OperationResult(OperationResult),
    /// A session create that finished while its workspace was not the composed
    /// project.
    ///
    /// Its `OperationResult` sink was a clone of that composition's completion
    /// channel and died with it, and the pending row it would have matched is
    /// gone too. The shell replays the outcome here so a create the user started
    /// before switching projects is still reported when they come back (#768).
    CarriedCreateOutcome {
        /// Name the user typed, so a success names its session.
        name: String,
        /// `None` when the daemon created the session, otherwise the safe
        /// message the create-failure dialog shows.
        error: Option<String>,
    },
    /// The shell finished exactly one drawer-originated workspace-root Agent
    /// launch. A mismatched operation is ignored, preserving the in-flight
    /// fence against stale or replayed completions.
    DirectorLaunchFinished {
        operation: OperationId,
        succeeded: bool,
    },
    /// One terminal open request failed after it left the reducer. The message
    /// is presentation-safe and becomes a dismissible dialog when no other
    /// modal owns input; otherwise it remains available through the Home notice.
    TerminalLaunchFailed(Notice),
    /// One Agent launch request failed after it left the reducer. The message
    /// is presentation-safe and becomes a dismissible dialog when no other
    /// modal owns input; otherwise it remains available through the Home notice.
    AgentLaunchFailed(Notice),
    /// The runtime observed that the workspace-root Shell drawer owns no tabs.
    /// This is an explicit close rather than the user-facing toggle: both
    /// workspace drawers may be open while Director owns focus, and replaying a
    /// toggle in that state would open/focus Shell and request a new terminal.
    RootTerminalDrawerEmptied,
    /// The runtime observed the last active workspace-root Agent disappearing.
    /// Interrupted history remains available when Director is opened again,
    /// but the foreground drawer must not linger without an interactive Agent.
    DirectorDrawerEmptied,
    /// A pointer press moved input ownership to one of the already-open
    /// workspace drawers. Geometry and z-order stay presentation concerns; the
    /// reducer owns the focus invariant shared with keyboard toggles.
    WorkspaceDrawerFocused(WorkspaceDrawerFocus),
    /// A page move resolved against the decision's rendered content and size.
    DecisionScrolled {
        decision_id: UserDecisionId,
        offset: usize,
    },
    /// A sidebar press resolved by the presentation's rendered layout. A miss
    /// clears the pending double click. Stable identities remain fenced here.
    Pointer {
        target: Option<SidebarPointerTarget>,
        at: std::time::Duration,
    },
    /// Time elapsed since the last *user* interaction, measured by the shell on a
    /// monotonic clock. The reducer holds no clock of its own (design
    /// `document/proposals/15-session-garden.md`): it only compares the injected
    /// duration against [`GARDEN_IDLE_THRESHOLD`] and opens the screen saver when
    /// the Home underneath is eligible.
    ///
    /// Ticks, daemon/backend events, and Agent output are not interactions and
    /// never reach this event, so a workspace whose Agents are busy still shows
    /// the garden once its *user* has stopped touching the keyboard.
    IdleElapsed(std::time::Duration),
    /// An interaction with the open Garden, already resolved against the
    /// frame's own plot layout by presentation. The reducer never sees a cell or
    /// terminal capacity, so CJK labels and resize cannot
    /// move a rabbit away from the session it draws.
    GardenClick(GardenClick),
    /// Passive motion over the Garden, without activating a session.
    GardenHover { column: u16, row: u16 },
    /// Focus one stable session row without activating its Closeup. The process
    /// deck uses this when returning to a workspace whose controller was torn
    /// down during a project switch.
    FocusSession(SessionId),
    /// Restore a saved sidebar order when entering a workspace.
    RestoreSessionOrder(Vec<SessionId>),
    /// Carry the daemon-wide decision observation through a project switch
    /// without treating its existing questions as newly arrived.
    RestoreDecisions(DecisionSnapshot),
    /// Open one stable session without relying on list position. The process
    /// deck uses this after a Garden visit switched to another workspace.
    VisitSession(SessionId),
    /// Presentation could not allocate the Garden's minimum layout. Manual
    /// commands fail visibly instead of leaving an invisible input owner.
    GardenUnavailable,
}

/// What an interaction with the open Garden resolved to.
///
/// Resolved by presentation from the `SessionId`- and `AgentRuntimeId`-tagged
/// rectangles the garden renderer returns for the frame currently on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GardenClick {
    /// Scroll only the session list, keeping Garden and the covered Home intact.
    Scroll { offset: usize },
    /// A session's plot. Its stable project/session pair becomes the process
    /// shell's visit target; this reducer activates it only when `workspace`
    /// names its own Home.
    ///
    /// `agent` is the exact rabbit that was pressed, when the press landed on
    /// one. The reducer's activation does not depend on it: the shell uses it to
    /// focus that Agent's own tab inside the Closeup this activation opens, and
    /// a rabbit whose tab has meanwhile gone simply lands on the session.
    Visit {
        workspace: WorkspaceId,
        session: SessionId,
        agent: Option<AgentRuntimeId>,
    },
    /// Anywhere else in the garden. The click is consumed and the Home from
    /// before the screen saver comes back.
    Dismiss,
}

/// How long Home must go without a user interaction before the Garden opens.
pub const GARDEN_IDLE_THRESHOLD: std::time::Duration = std::time::Duration::from_mins(5);

impl From<RuntimeEvent<BackendEvent>> for AppEvent {
    fn from(event: RuntimeEvent<BackendEvent>) -> Self {
        match event {
            RuntimeEvent::Input(input) => Self::Input(input),
            RuntimeEvent::Resize { width, height } => Self::Resize { width, height },
            RuntimeEvent::Tick => Self::Tick,
            RuntimeEvent::Backend(event) => Self::Backend(event),
        }
    }
}

/// backend が TUI-local projection として返す event。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// Persisted workspace-local session favorites.
    SessionFavorites(std::collections::BTreeSet<SessionId>),
    /// Daemon-authoritative sessions pinned against automatic idle sleep / close.
    SessionKeepAlives(std::collections::BTreeSet<SessionId>),
    /// stable identity で表した session snapshot。
    Sessions(Vec<SessionId>),
    /// 表示中 session の name。新規作成の同名 validation にだけ使う advisory copy で、
    /// [`Sessions`](Self::Sessions) の identity 同期とは独立に還流してよい。
    SessionNames(Vec<String>),
    SessionLabels(BTreeMap<SessionId, String>),
    SessionRenamed {
        session: SessionId,
        request_id: RequestId,
        result: Result<(), String>,
    },
    /// Per-session lifecycle keyed by stable identity, so the reducer can gate
    /// actions by capability (a `Failed` row is not attachable but is removable).
    /// A session absent here is treated as `Available`, so it refluxes
    /// independently of [`Sessions`](Self::Sessions).
    SessionLifecycles(BTreeMap<SessionId, SessionLifecycleProjection>),
    /// Safe daemon role metadata, independent of persisted `SessionRecord` rows.
    SessionRoles(BTreeMap<SessionId, SessionRoleProjection>),
    /// Effective session-scope picker catalog. Role instructions are omitted.
    SessionRoleCatalog(SessionRoleCatalog),
    /// Local and remote-tracking refs available as session bases.
    SessionBranchCatalog(SessionBranchCatalog),
    /// backend が safe と保証した notice。
    Notice(Notice),
    /// Completion of one daemon lifecycle action from the management modal.
    DaemonControlFinished {
        workspace: WorkspaceId,
        action: DaemonAction,
        token: PendingToken,
        result: Result<Notice, SafeError>,
    },
    /// A phase event for exactly one Agent runtime pane.
    RuntimePhase {
        runtime: AgentRuntimeRef,
        phase: AgentPhase,
    },
    /// Safe progress, error, or connection feedback. Raw protocol details are
    /// deliberately excluded from the TUI event vocabulary.
    Feedback(Feedback),
    /// Scratchpad data returned by its persistence owner.
    NotesLoaded {
        request_id: RequestId,
        target: Target,
        scratchpad: Scratchpad,
    },
    /// A safe scratchpad read/save failure.
    NotesError {
        request_id: RequestId,
        target: Target,
        error: SafeError,
    },
    /// The memo changed since the editor read it, including a possible clear.
    NotesConflict {
        request_id: RequestId,
        target: Target,
        current: Option<String>,
    },
    /// A successful note write, fenced separately from reads.
    NotesSaved {
        request_id: RequestId,
        target: Target,
        scratchpad: Scratchpad,
        updated_at: Option<DateTime<Utc>>,
    },
    /// A workspace snapshot has caught up with a saved memo.
    SessionNoteObserved {
        session: SessionId,
        note: Option<String>,
        updated_at: Option<DateTime<Utc>>,
    },
    /// Environment bindings returned by the settings owner: the edited scope's
    /// own bindings, plus the global ones a workspace inherits (empty when the
    /// edited scope *is* global).
    EnvironmentLoaded {
        scope: EnvScope,
        entries: Vec<EnvironmentEntry>,
        inherited: Vec<EnvironmentEntry>,
    },
    EnvironmentSaved {
        scope: EnvScope,
        entries: Vec<EnvironmentEntry>,
        inherited: Vec<EnvironmentEntry>,
    },
    /// A safe environment read/save failure.
    EnvironmentError {
        scope: EnvScope,
        error: SafeError,
    },
    RolesLoaded {
        scope: RoleEditorScope,
        source: String,
    },
    RolesError {
        scope: RoleEditorScope,
        error: SafeError,
    },
    /// Atomic daemon-wide snapshot, fenced to the observing workspace composition.
    Decisions {
        workspace: WorkspaceId,
        decisions: Vec<UserDecision>,
    },
    DecisionsUnavailable {
        workspace: WorkspaceId,
    },
    /// Daemon confirmation after resolve.  The item remains visible until this arrives.
    DecisionResolved {
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
    },
    DecisionDiscarded {
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
    },
    /// A safe resolve failure; the draft and pending item stay retryable.
    DecisionError {
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        error: SafeError,
    },
    /// Pull Request list returned by its snapshot owner for one target.
    PullRequestsLoaded {
        target: Target,
        /// Monotonic daemon inventory revision. Late completions cannot replace
        /// a newer sidebar/modal projection.
        revision: u64,
        prs: Vec<PrEntry>,
    },
    /// A safe Pull Request read failure.
    PullRequestsError {
        target: Target,
        error: SafeError,
    },
    /// Repository file candidates or one selected file returned by the overlay
    /// data owner. `path: None` carries the finder candidates; `Some` carries
    /// that file's safe UTF-8 lines.
    PreviewLoaded {
        target: Target,
        /// Unique identity of the request; value-equal A-B-A loads stay fenced.
        request_id: RequestId,
        path: Option<String>,
        /// Finder group that originated this request.
        filter: PreviewFileFilter,
        files: Vec<String>,
        purposes: std::collections::BTreeMap<String, String>,
        /// Files changed from the integration base. Populated only for an All
        /// listing, which shows them as the finder's starting point.
        changed: Vec<String>,
        lines: Vec<String>,
    },
    /// A safe preview read failure.
    PreviewError {
        target: Target,
        /// Unique identity of the request; value-equal A-B-A loads stay fenced.
        request_id: RequestId,
        path: Option<String>,
        /// Finder group that originated this request.
        filter: PreviewFileFilter,
        error: SafeError,
    },
    /// Bounded Git diff document returned by the overlay data owner.
    DiffLoaded {
        target: Target,
        request_id: RequestId,
        document: DiffDocument,
    },
    /// A safe Git diff load failure for one target and request.
    DiffError {
        target: Target,
        request_id: RequestId,
        error: SafeError,
    },
    /// Native viewer result, fenced independently from finder/document reads.
    ArtifactOpenFinished {
        target: Target,
        request_id: RequestId,
        path: String,
        filter: PreviewFileFilter,
        result: Result<ArtifactOpenOutcome, SafeError>,
    },
    /// A missing report is a failed scan, distinct from a successful empty workspace.
    SessionOverviewFinished {
        workspace: WorkspaceId,
        request_id: RequestId,
        report: Option<SessionOverviewReport>,
    },
    /// Daemon-authoritative workspace restore plan loaded for the restore modal.
    RestorePlanLoaded {
        workspace: WorkspaceId,
        plan: usagi_core::domain::restore_plan::WorkspaceRestorePlan,
    },
    /// Safe failure loading the workspace restore plan.
    RestorePlanError {
        workspace: WorkspaceId,
        message: String,
    },
    /// Outcome of one independent item restore triggered from the restore modal.
    RestoreItemCompleted {
        workspace: WorkspaceId,
        continuation: usagi_core::domain::restore_plan::RestoreContinuationRef,
        operation_id: OperationId,
        result: Result<(), String>,
    },
}

/// 非同期 request の成否。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationResult {
    /// 完了した request の token。
    pub token: PendingToken,
    /// 成功したか。
    pub succeeded: bool,
    /// Created stable identity, supplied only by a successful daemon lifecycle final.
    pub created: Option<SessionId>,
    /// 画面へ表示してよい補足。失敗時は safe message だけを渡す。
    pub notice: Option<Notice>,
}

/// Pane owner に委譲する tab selection の方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabDirection {
    Next,
    Previous,
}

/// reducer が要求する外部操作。daemon wire 型への変換は adapter 側の責務。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    RenameSession {
        session: SessionId,
        request_id: RequestId,
        name: String,
    },
    /// Read workspace-local session favorites and manual display order.
    LoadSessionPreferences,
    /// Persist an explicit move, using stable session identities.
    SaveSessionOrder(Vec<SessionId>),
    /// Toggle one exact session under the preference store lock.
    ToggleSessionFavorite {
        session: SessionId,
    },
    /// Ask the pane owner to move its stable tab selection without exposing tab
    /// identities to this controller.
    SelectTab {
        direction: TabDirection,
    },
    /// session create を backend に依頼する。
    CreateSession {
        workspace: WorkspaceId,
        token: PendingToken,
        operation_id: OperationId,
        intent: SessionCreateIntent,
    },
    /// 次の snapshot を要求する。
    RefreshSessions {
        workspace: WorkspaceId,
    },
    /// Opt in to a single background comparison across managed worktrees.
    LoadSessionOverview {
        workspace: WorkspaceId,
        request_id: RequestId,
    },
    /// workspace scope command を backend adapter に依頼する。
    WorkspaceCommand {
        workspace: WorkspaceId,
        command: overview::Command,
    },
    /// Fetch the read-only post-restart workspace restore plan from the daemon.
    LoadRestorePlan {
        workspace: WorkspaceId,
    },
    /// Execute one explicitly confirmed restore plan item under its own durable operation.
    ExecuteRestoreItem {
        workspace: WorkspaceId,
        continuation: usagi_core::domain::restore_plan::RestoreContinuationRef,
        target: usagi_core::domain::restore_plan::RestoreResumeTarget,
        operation_id: OperationId,
    },
    /// Execute one non-force daemon lifecycle action outside the daemon-owned
    /// connection being controlled.
    DaemonControl {
        workspace: WorkspaceId,
        action: DaemonAction,
        token: PendingToken,
    },
    /// Read an active target's scratchpad through the existing persistence owner.
    LoadNotes {
        request_id: RequestId,
        target: Target,
    },
    /// Save an edited scratchpad through the existing persistence owner.
    SaveNotes {
        request_id: RequestId,
        target: Target,
        expected_note: Option<String>,
        scratchpad: Scratchpad,
    },
    /// Read one scope's environment bindings through the settings owner.
    LoadEnvironment {
        scope: EnvScope,
    },
    /// Save one scope's environment bindings through the settings owner.
    SaveEnvironment {
        scope: EnvScope,
        entries: Vec<EnvironmentEntry>,
    },
    LoadRoles {
        scope: RoleEditorScope,
    },
    SaveRoles {
        scope: RoleEditorScope,
        source: String,
    },
    /// Fetch the daemon-authoritative pending snapshot for one workspace.
    RefreshDecisions {
        workspace: WorkspaceId,
    },
    /// Resolve one pending decision using only a locally validated answer.
    ResolveDecision {
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
    },
    /// Discard a saved answer only after explicit human confirmation.
    DiscardDecision {
        workspace: WorkspaceId,
        decision_id: UserDecisionId,
    },
    /// target の terminal を開くか再利用する。
    OpenTerminal {
        target: Target,
        /// Durable identity used to make a repeated reducer delivery harmless.
        operation_id: OperationId,
        /// Normalized terminal UX mode: `open` or `new`.
        arguments: String,
    },
    /// Open the selected target's worktree in the platform terminal. Unlike
    /// [`Self::OpenTerminal`], this does not create an embedded daemon pane.
    OpenExternalTerminal {
        target: Target,
    },
    /// Start an Agent through the daemon for the active scope. `session` is
    /// absent for a workspace-root Agent. The operation ID is generated by the
    /// TUI and survives acceptance/replay.
    LaunchAgent {
        workspace: WorkspaceId,
        session: Option<SessionId>,
        operation_id: OperationId,
        profile: Option<AgentProfileId>,
        model: Option<ModelSelector>,
    },
    /// Explicit provider-native resume for an interrupted session. The daemon
    /// validates retained metadata and creates a new PTY/runtime.
    ResumeAgent {
        workspace: WorkspaceId,
        session: SessionId,
        operation_id: OperationId,
    },
    /// Stop quiescent resumable Agents without removing their session.
    SleepSession {
        workspace: WorkspaceId,
        session: SessionId,
    },
    /// Stop quiescent resumable Agents across every non-keep-alive available session.
    SleepAllSessions {
        workspace: WorkspaceId,
    },
    /// Pin or unpin one available session against automatic idle sleep / close.
    SetSessionKeepAlive {
        workspace: WorkspaceId,
        session: SessionId,
        keep_alive: bool,
    },
    /// Run a workspace session-cache dry-run, apply, or status check.
    RunSessionCache {
        workspace: WorkspaceId,
        apply: bool,
        status: bool,
    },
    /// Clear one local continuation-scoped dismissal. This effect never asks
    /// the daemon to spawn or provider-resume a runtime.
    ReopenAgent {
        workspace: WorkspaceId,
        continuation: AgentContinuationRef,
    },
    /// selected session を削除する。root はこの effect に変換しない。
    RemoveSession {
        workspace: WorkspaceId,
        session: SessionId,
        force: bool,
        /// Whether the confirmed recovery may discard an unmerged session branch.
        force_delete_branch: bool,
        /// Whether the exact target is a diagnosed integrity orphan whose
        /// unregistered files and unmerged commits may be discarded.
        purge_orphan: bool,
    },
    /// Detach this TUI client and end the process. The adapter owns the
    /// connection cleanup; this effect intentionally carries no terminal or
    /// operation cancellation.
    Detach,
    /// Leave this workspace for the Welcome switcher without ending the process.
    ///
    /// The connection cleanup is identical to [`Self::Detach`] — the adapter
    /// drops this workspace's ports, so the daemon releases the subscriptions and
    /// its terminals keep running. What differs is only what the shell does next:
    /// it re-enters the entry screens instead of returning from the TUI (#556).
    LeaveWorkspace,
    /// Read a target's Pull Request list through the daemon snapshot owner.
    /// The completion returns as [`BackendEvent::PullRequestsLoaded`] / `Error`.
    LoadPullRequests {
        target: Target,
    },
    /// Replace the resident PR observer's stable session set. The production
    /// adapter performs no RPC on this call; it only wakes its background lane.
    SyncPullRequestTargets {
        sessions: Vec<SessionId>,
    },
    /// List one filtered group of a target's repository files (`path: None`) or
    /// read one selected file (`path: Some`) through the overlay data owner.
    LoadPreview {
        target: Target,
        request_id: RequestId,
        path: Option<String>,
        filter: PreviewFileFilter,
    },
    /// Discard pending and in-flight preview work after leaving the overlay.
    CancelPreview,
    /// Load a bounded Git diff document for `target` in `mode`.
    LoadDiff {
        target: Target,
        request_id: RequestId,
        mode: DiffMode,
    },
    /// Discard pending and in-flight diff work after leaving the overlay.
    CancelDiff,
    /// Perform an explicit platform action on the selected artifact.
    Artifact {
        action: ArtifactAction,
        target: Target,
        request_id: RequestId,
        path: String,
        filter: PreviewFileFilter,
    },
    /// Open one already-selected Pull Request URL through the browser opener.
    /// URL validation stays with the executor; the reducer forwards the raw URL.
    OpenPullRequest {
        url: String,
    },
    /// Copy one selected canonical URL to the OS clipboard.
    CopyPullRequest {
        url: String,
    },
    /// Persist a user-owned dismissed tombstone for one session PR.
    DismissPullRequest {
        session: SessionId,
        url: String,
    },
}

/// Reduce one event, then restore the invariants the modal surfaces share with
/// the foreground overlay.
#[must_use]
pub fn update(state: &mut AppState, event: AppEvent) -> Vec<Effect> {
    let mut effects = update_event(state, event);
    effects.extend(reconcile_modal_surfaces(state));
    effects
}

/// Keep the modal surfaces consistent with the foreground overlay.
///
/// Arms all over the reducer release the foreground when their own surface
/// takes over — a live pane appearing under a Closeup, for one — and they
/// cannot each remember what every modal owns. So the rule is applied once,
/// after every event: **a modal that is not the foreground does not exist**.
/// Without it the projection would keep drawing a box that no longer receives
/// any key, because input is routed by the foreground overlay alone.
///
/// A pending PR request is not a modal and survives on Home, but any surface
/// the user opens after asking supersedes it. Editors whose draft must outlive
/// the foreground (notes, environment) are deliberately left alone; the
/// projection is what stops drawing them.
fn reconcile_modal_surfaces(state: &mut AppState) -> Vec<Effect> {
    if state.overlay != Some(Overlay::SessionOverview) {
        state.session_overview = None;
    }
    if state.overlay != Some(Overlay::Prs) {
        state.pr_overlay = None;
    }
    if state.overlay.is_some() {
        state.pr_request = None;
    }
    if state.pr_focus.as_ref().is_some_and(|(target, _)| {
        state.pr_request != Some(*target)
            && state
                .pr_overlay
                .as_ref()
                .is_none_or(|overlay| overlay.target() != *target)
    }) {
        state.pr_focus = None;
    }
    // Dropping the preview or diff overlay also ends the scan behind it, like
    // every other way the overlay closes. `take` keeps this to the drop that
    // happens here: the Escape paths have already cleared the overlay and
    // cancelled their own.
    let mut effects = Vec::new();
    if state.overlay != Some(Overlay::Preview) && state.preview_overlay.take().is_some() {
        effects.push(Effect::CancelPreview);
    }
    if state.overlay != Some(Overlay::Diff) && state.diff_overlay.take().is_some() {
        effects.push(Effect::CancelDiff);
    }
    effects
}

#[must_use]
#[allow(clippy::too_many_lines)] // Keep the exhaustive event dispatch in one decision table.
fn update_event(state: &mut AppState, event: AppEvent) -> Vec<Effect> {
    pull_requests::cancel_inbox_wait(state, &event);
    match event {
        AppEvent::OpenArtifact { target, path } => open_artifact_path(state, target, path),
        AppEvent::Backend(event) => update_backend_event(state, event),
        AppEvent::Key(key) => {
            state.pending_session_click = None;
            update_key(state, key)
        }
        AppEvent::RetainedPaneActivated(target) => update_retained_pane_activated(state, target),
        AppEvent::LivePaneAvailability(has_live_pane) => {
            update_live_pane_availability(state, has_live_pane)
        }
        AppEvent::PaneTabAvailability { available, error } => {
            update_pane_tab_availability(state, available, error)
        }
        AppEvent::TerminalLaunchFailed(error) => {
            state.notice = Some(error.clone());
            if state.overlay.is_none() {
                state.terminal_launch_error = Some(error);
                state.overlay = Some(Overlay::TerminalLaunchError);
            }
            Vec::new()
        }
        AppEvent::AgentLaunchFailed(error) => {
            state.notice = Some(error.clone());
            if state.overlay.is_none() {
                state.agent_launch_error = Some(error);
                state.overlay = Some(Overlay::AgentLaunchError);
            }
            Vec::new()
        }
        AppEvent::Resize { width, height } => update_resize(state, width, height),
        AppEvent::GardenAvailability(available) => {
            state.garden_available = available;
            if !available && state.overlay == Some(Overlay::Garden) {
                state.overlay = None;
            }
            Vec::new()
        }
        AppEvent::Pointer { target, at } => update_pointer(state, target, at),
        AppEvent::IdleElapsed(elapsed) => update_idle(state, elapsed),
        AppEvent::GardenClick(click) => update_garden_click(state, click),
        AppEvent::GardenHover { column, row } => {
            if state.overlay == Some(Overlay::Garden) {
                state.garden_pointer = Some((column, row));
            }
            Vec::new()
        }
        AppEvent::FocusSession(session) => focus_session(state, session),
        AppEvent::RestoreSessionOrder(order) => {
            // A cached deck order or a move made while the initial read was
            // pending already reflects the rows the user is working with.
            if state.session_order_revision == 0 {
                restore_session_order(state, &order)
            } else {
                Vec::new()
            }
        }
        AppEvent::RestoreDecisions(snapshot) => decision::restore(state, snapshot),
        AppEvent::VisitSession(session) => visit_session(state, session),
        AppEvent::GardenUnavailable => {
            if state.overlay == Some(Overlay::Garden) {
                state.overlay = None;
                state.notice = Some(Notice::new(
                    "garden is unavailable at the current terminal size",
                ));
            }
            Vec::new()
        }
        // A live input is classified by `LiveInputClassifier` before reaching
        // this reducer. It still clears a pending grace, because grace is an
        // event-based one-shot rather than a timeout.
        AppEvent::Input(_) => {
            state.ctrl_c_grace = false;
            state.interaction_count = state.interaction_count.saturating_add(1);
            Vec::new()
        }
        AppEvent::Tick => update_tick(state),
        AppEvent::DirectorLaunchFinished {
            operation,
            succeeded,
        } => update_director_launch_finished(state, operation, succeeded),
        AppEvent::RootTerminalDrawerEmptied => {
            state.root_terminal_drawer_open = false;
            state.root_terminal_full_height = false;
            if state.workspace_drawer_focus == Some(WorkspaceDrawerFocus::Terminal) {
                state.workspace_drawer_focus = state
                    .director_drawer_open
                    .then_some(WorkspaceDrawerFocus::Director);
            }
            Vec::new()
        }
        AppEvent::DirectorDrawerEmptied => {
            state.director_drawer_open = false;
            reset_director_new(state);
            if state.workspace_drawer_focus == Some(WorkspaceDrawerFocus::Director) {
                state.workspace_drawer_focus = state
                    .root_terminal_drawer_open
                    .then_some(WorkspaceDrawerFocus::Terminal);
            }
            Vec::new()
        }
        AppEvent::WorkspaceDrawerFocused(focus) => update_workspace_drawer_focused(state, focus),
        AppEvent::DecisionScrolled {
            decision_id,
            offset,
        } => decision::scroll(state, decision_id, offset),
        AppEvent::OperationResult(result) => update_operation_result(state, result),
        AppEvent::CarriedCreateOutcome { name, error } => {
            update_carried_create_outcome(state, &name, error)
        }
    }
}

fn update_workspace_drawer_focused(
    state: &mut AppState,
    focus: WorkspaceDrawerFocus,
) -> Vec<Effect> {
    let open = match focus {
        WorkspaceDrawerFocus::Director => state.director_drawer_open,
        WorkspaceDrawerFocus::Terminal => state.root_terminal_drawer_open,
    };
    if open {
        if focus == WorkspaceDrawerFocus::Director {
            state.root_terminal_full_height = false;
        }
        state.workspace_drawer_focus = Some(focus);
    }
    Vec::new()
}

fn update_resize(state: &mut AppState, width: u16, height: u16) -> Vec<Effect> {
    // The frame loop re-applies the real terminal size every frame, so
    // this arrives as a *level*. Only its edge closes the Garden: a
    // screen saver must not survive a resize the user just performed,
    // but an unchanged re-sample is inert.
    if state.overlay == Some(Overlay::Garden)
        && state
            .size
            .is_some_and(|previous| previous != (width, height))
    {
        state.overlay = None;
    }
    state.size = Some((width, height));
    Vec::new()
}

fn update_retained_pane_activated(state: &mut AppState, target: Target) -> Vec<Effect> {
    let Target::Session(session) = target else {
        return Vec::new();
    };
    if state.selected != Selection::Target(target)
        || !state.sessions.contains(&session)
        || state.session_can_use(session)
    {
        return Vec::new();
    }
    state.active = Some(session);
    state.route = Route::Home(HomeMode::Closeup);
    state.closeup_action_forced = false;
    state.overlay = None;
    Vec::new()
}

fn update_live_pane_availability(state: &mut AppState, has_live_pane: bool) -> Vec<Effect> {
    // The runtime samples this level on every event; only an actual edge
    // may move the grace one-shot or the Closeup overlay. A repeated
    // level is inert so an overlay opened in the same batch (quit
    // confirmation, PR / Preview, notes) and the Ctrl-C grace persist.
    if has_live_pane == state.has_live_pane {
        return Vec::new();
    }
    state.ctrl_c_grace = state.has_live_pane && !has_live_pane;
    state.has_live_pane = has_live_pane;
    if state.workspace_drawer_open() {
        return Vec::new();
    }
    if matches!(state.route, Route::Home(HomeMode::Closeup))
        && has_live_pane
        && !state.closeup_action_forced
        && state.overlay == Some(Overlay::Closeup)
    {
        state.overlay = None;
    }
    Vec::new()
}

fn update_tick(state: &mut AppState) -> Vec<Effect> {
    state.mascot_tick = state.mascot_tick.saturating_add(1);
    state
        .pr_merge_celebrations
        .retain(|_, until| state.mascot_tick <= *until);
    Vec::new()
}

fn update_director_launch_finished(
    state: &mut AppState,
    operation: OperationId,
    succeeded: bool,
) -> Vec<Effect> {
    if state.director_launching == Some(operation) {
        state.director_launching = None;
        if succeeded {
            state.director_route = DirectorRoute::Console;
        }
    }
    Vec::new()
}

fn update_operation_result(state: &mut AppState, result: OperationResult) -> Vec<Effect> {
    let pending = state
        .pending
        .iter()
        .position(|pending| pending.token == result.token)
        .map(|index| state.pending.remove(index));
    state.notice = result.notice.clone();
    if result.succeeded {
        if let (Some(pending), Some(created)) = (pending, result.created)
            && pending.interaction_at_accept == state.interaction_count
        {
            state.sessions.push(created);
            state.selected = Selection::Target(Target::Session(created));
            state.active = Some(created);
            state.route = Route::Home(HomeMode::Closeup);
            state.closeup_action_forced = false;
            state.overlay = None;
        }
    } else if pending.is_some_and(|pending| pending.kind == PendingKind::CreateSession)
        && state.overlay.is_none()
        && !state.workspace_drawer_open()
    {
        // A create accepted by the daemon later failed. Surface the safe
        // message as a dismissible dialog over Home. The form was already
        // cleared at submit and the pending row is now removed, so closing
        // the dialog leaves no stale create input or half-created state.
        // A concurrently open overlay keeps the notice fallback instead of
        // being clobbered by the dialog.
        state.create_session_error = result.notice;
        state.overlay = Some(Overlay::CreateSessionError);
    }
    Vec::new()
}

/// Report a create that finished while its workspace was not the composed
/// project.
///
/// There is no pending row to match here and no form to clear: both died with
/// the composition that started the create. The outcome still has to reach the
/// user, so a success names the session that arrived and a failure keeps the
/// same create-failure dialog — including its rule that an overlay the user
/// already has open is never clobbered (#768).
fn update_carried_create_outcome(
    state: &mut AppState,
    name: &str,
    error: Option<String>,
) -> Vec<Effect> {
    let Some(message) = error else {
        state.notice = Some(Notice::new(format!("session {name} created")));
        return Vec::new();
    };
    let notice = Notice::new(message);
    // The live path notices unconditionally and opens the dialog on top; keep
    // the two reports identical so dismissing either leaves the same Home.
    state.notice = Some(notice.clone());
    if state.overlay.is_none() && !state.workspace_drawer_open() {
        state.create_session_error = Some(notice);
        state.overlay = Some(Overlay::CreateSessionError);
    }
    Vec::new()
}

fn update_pane_tab_availability(
    state: &mut AppState,
    has_pane_tab: bool,
    error: Option<String>,
) -> Vec<Effect> {
    if has_pane_tab == state.has_pane_tab {
        return Vec::new();
    }
    state.has_pane_tab = has_pane_tab;
    if state.workspace_drawer_open() {
        return Vec::new();
    }
    if !matches!(state.route, Route::Home(HomeMode::Closeup)) {
        return Vec::new();
    }
    if has_pane_tab {
        // Only the launcher steps aside: a forced action modal the user
        // opened explicitly, and every other overlay, stay as they are.
        if !state.closeup_action_forced && state.overlay == Some(Overlay::Closeup) {
            state.overlay = None;
        }
    } else if !state.has_live_pane && state.overlay.is_none() {
        // A pane that failed to launch (rather than exiting cleanly)
        // carries a safe reason; retain it on the empty Closeup so the
        // failed shortcut is not indistinguishable from a no-op.
        if let Some(message) = error {
            state.notice = Some(Notice::new(message));
        }
    }
    Vec::new()
}

/// update backend event.
fn update_backend_event(state: &mut AppState, event: BackendEvent) -> Vec<Effect> {
    match event {
        BackendEvent::DecisionsUnavailable { workspace } => decision::unavailable(state, workspace),
        BackendEvent::SessionFavorites(favorites) => update_session_favorites(state, favorites),
        BackendEvent::SessionKeepAlives(flags) => update_session_keep_alives(state, flags),
        BackendEvent::Decisions {
            workspace,
            decisions,
        } => update_decisions(state, workspace, decisions),
        BackendEvent::DecisionResolved {
            workspace,
            decision_id,
        } => decision::complete(state, workspace, decision_id, DecisionCompletion::Resolved),
        BackendEvent::DecisionDiscarded {
            workspace,
            decision_id,
        } => decision::complete(state, workspace, decision_id, DecisionCompletion::Discarded),
        BackendEvent::DecisionError {
            workspace,
            decision_id,
            error,
        } => update_decision_error(state, workspace, decision_id, error),
        BackendEvent::RolesLoaded { scope, source } => roles::loaded(state, scope, &source),
        BackendEvent::RolesError { scope, error } => roles::error(state, scope, &error),
        event @ (BackendEvent::NotesLoaded { .. }
        | BackendEvent::NotesSaved { .. }
        | BackendEvent::NotesConflict { .. }
        | BackendEvent::NotesError { .. }
        | BackendEvent::SessionNoteObserved { .. }
        | BackendEvent::EnvironmentLoaded { .. }
        | BackendEvent::EnvironmentSaved { .. }
        | BackendEvent::EnvironmentError { .. }
        | BackendEvent::PullRequestsLoaded { .. }
        | BackendEvent::PullRequestsError { .. }
        | BackendEvent::PreviewLoaded { .. }
        | BackendEvent::PreviewError { .. }
        | BackendEvent::DiffLoaded { .. }
        | BackendEvent::DiffError { .. }
        | BackendEvent::ArtifactOpenFinished { .. }) => {
            let _ = update_editor_backend(state, &event);
            // 候補が届いた直後の選択にも側 pane を追随させる。
            preview::sync_preview_pane(state)
        }
        BackendEvent::Sessions(sessions) => update_session_snapshot(state, sessions),
        BackendEvent::SessionLabels(labels) => {
            state.session_labels = labels;
            Vec::new()
        }
        BackendEvent::SessionRenamed {
            session,
            request_id,
            result,
        } => rename::complete(state, session, request_id, result),
        BackendEvent::SessionNames(names) => update_session_names(state, names),
        BackendEvent::SessionLifecycles(lifecycles) => update_session_lifecycles(state, lifecycles),
        BackendEvent::SessionRoles(roles) => {
            state.session_roles = roles;
            Vec::new()
        }
        BackendEvent::SessionRoleCatalog(catalog) => {
            state.role_catalog = catalog;
            Vec::new()
        }
        BackendEvent::SessionBranchCatalog(catalog) => {
            state.branch_catalog = catalog;
            Vec::new()
        }
        BackendEvent::DaemonControlFinished {
            workspace,
            action,
            token,
            result,
        } => update_daemon_control_finished(state, workspace, action, token, result),
        BackendEvent::Notice(notice) => update_backend_notice(state, notice),
        BackendEvent::RuntimePhase { runtime, phase } => {
            update_runtime_phase(state, runtime, phase)
        }
        BackendEvent::SessionOverviewFinished {
            workspace,
            request_id,
            report,
        } => session_overview::complete(state, workspace, request_id, report),
        BackendEvent::RestorePlanLoaded { workspace, plan } => {
            restore_plan::apply_restore_plan_loaded(state, workspace, plan)
        }
        BackendEvent::RestorePlanError { workspace, message } => {
            restore_plan::apply_restore_plan_error(state, workspace, message)
        }
        BackendEvent::RestoreItemCompleted {
            workspace,
            continuation,
            operation_id,
            result,
        } => restore_plan::apply_restore_item_completed(
            state,
            workspace,
            continuation,
            operation_id,
            result,
        ),
        BackendEvent::Feedback(feedback) => update_backend_feedback(state, feedback),
    }
}

fn update_decisions(
    state: &mut AppState,
    workspace: WorkspaceId,
    decisions: Vec<usagi_core::domain::user_decision::UserDecision>,
) -> Vec<Effect> {
    decision::update(
        state,
        decision::Event::Snapshot {
            workspace,
            decisions,
        },
    )
}

fn update_decision_error(
    state: &mut AppState,
    workspace: WorkspaceId,
    decision_id: UserDecisionId,
    error: SafeError,
) -> Vec<Effect> {
    decision::update(
        state,
        decision::Event::Error {
            workspace,
            decision_id,
            error,
        },
    )
}

fn update_backend_feedback(state: &mut AppState, feedback: Feedback) -> Vec<Effect> {
    let refresh_prs = matches!(feedback, Feedback::Reconnected | Feedback::ResyncRequired);
    state.feedback = Some(feedback);
    if refresh_prs {
        vec![Effect::SyncPullRequestTargets {
            sessions: state.sessions.clone(),
        }]
    } else {
        Vec::new()
    }
}

fn update_session_names(state: &mut AppState, names: Vec<String>) -> Vec<Effect> {
    state.session_names = names;
    if let Some(form) = state.create_session.as_mut() {
        form.replace_existing(&state.session_names);
    }
    Vec::new()
}

fn update_session_favorites(state: &mut AppState, favorites: BTreeSet<SessionId>) -> Vec<Effect> {
    if state.favorite_sessions != favorites {
        state.favorite_sessions = favorites;
        state.session_favorites_revision = state.session_favorites_revision.saturating_add(1);
    }
    Vec::new()
}

fn update_session_keep_alives(
    state: &mut AppState,
    keep_alives: BTreeSet<SessionId>,
) -> Vec<Effect> {
    let filtered: BTreeSet<SessionId> = keep_alives
        .into_iter()
        .filter(|id| state.sessions.contains(id))
        .collect();
    if state.keep_alive_sessions != filtered {
        state.keep_alive_sessions = filtered;
        state.session_keep_alives_revision = state.session_keep_alives_revision.saturating_add(1);
    }
    Vec::new()
}

fn update_backend_notice(state: &mut AppState, notice: Notice) -> Vec<Effect> {
    if let Some(queue) = state.cleanup_queue.as_mut()
        && let Some(failed) = queue.in_flight.take()
    {
        queue.selected.remove(&failed);
        queue.feedback = Some(notice.clone());
    }
    if let Some(queue) = state.remove_queue.as_mut()
        && let Some(failed) = queue.in_flight.take()
    {
        queue.selected.remove(&failed);
        queue.feedback = Some(notice.clone());
    }
    state.notice = Some(notice);
    Vec::new()
}

fn update_daemon_control_finished(
    state: &mut AppState,
    workspace: WorkspaceId,
    action: DaemonAction,
    token: PendingToken,
    result: Result<Notice, SafeError>,
) -> Vec<Effect> {
    if workspace != state.workspace || state.daemon_control.pending != Some((action, token)) {
        return Vec::new();
    }
    state.daemon_control.pending = None;
    state.notice = Some(match &result {
        Ok(notice) => notice.clone(),
        Err(error) => Notice::new(error.message.as_str()),
    });
    state.daemon_control.result = Some(result);
    Vec::new()
}

fn update_runtime_phase(
    state: &mut AppState,
    runtime: AgentRuntimeRef,
    phase: AgentPhase,
) -> Vec<Effect> {
    // The runtime's terminal must belong to its own scope, and a session
    // runtime must name a known session. A workspace-root runtime (no
    // session) is always in scope for the active workspace.
    if runtime.terminal.workspace_id != state.workspace
        || runtime.terminal.session_id != runtime.session_id
        || runtime
            .session_id
            .is_some_and(|session| !state.sessions.contains(&session))
    {
        return Vec::new();
    }
    if let Some(entry) = state
        .runtimes
        .iter_mut()
        .find(|entry| entry.runtime.fences(&runtime))
    {
        entry.phase = phase;
    } else {
        state.runtimes.push(RuntimePhase { runtime, phase });
    }
    reconcile_cleanup_queue(state);
    Vec::new()
}

fn update_session_snapshot(state: &mut AppState, mut sessions: Vec<SessionId>) -> Vec<Effect> {
    state.order_session_snapshot(&mut sessions);
    // Never combine a press from before an authoritative snapshot with
    // one after it, even when the same stable ID remains visible.
    state.pending_session_click = None;
    let previous_sessions = std::mem::replace(&mut state.sessions, sessions);
    let before_keep_alive_len = state.keep_alive_sessions.len();
    state
        .keep_alive_sessions
        .retain(|id| state.sessions.contains(id));
    if state.keep_alive_sessions.len() != before_keep_alive_len {
        state.session_keep_alives_revision = state.session_keep_alives_revision.saturating_add(1);
    }
    if state
        .saved_notes
        .as_ref()
        .is_some_and(|(id, _)| !state.sessions.contains(id))
    {
        state.saved_notes = None;
        state.saved_note_at = None;
        state.note_revision = state.note_revision.saturating_add(1);
    }
    state
        .runtimes
        // A workspace-root runtime (no session) is always retained; a
        // session runtime is dropped when its session is gone.
        .retain(|entry| {
            entry
                .runtime
                .session_id
                .is_none_or(|session| state.sessions.contains(&session))
        });
    pull_requests::forget_untracked_targets(state);
    state.reconcile_sessions(&previous_sessions);
    reconcile_force_remove_confirmation(state);
    let mut effects = vec![Effect::SyncPullRequestTargets {
        sessions: state.sessions.clone(),
    }];
    effects.extend(preview::forget_untracked_target(state));
    effects.extend(continue_cleanup_after_snapshot(state));
    effects.extend(continue_remove_after_snapshot(state));
    effects
}

fn update_session_lifecycles(
    state: &mut AppState,
    lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
) -> Vec<Effect> {
    state.session_lifecycles = lifecycles;
    let sessions = state.sessions.clone();
    state.reconcile_sessions(&sessions);
    reconcile_force_remove_confirmation(state);
    let failed = state
        .cleanup_queue
        .as_ref()
        .and_then(CleanupQueueState::in_flight)
        .filter(|session| {
            state
                .session_lifecycles
                .get(session)
                .is_some_and(|projection| {
                    projection.lifecycle == SessionLifecycle::Failed
                        && projection.failure_stage == Some(FailureStage::Delete)
                })
        });
    if let Some(failed) = failed
        && let Some(queue) = state.cleanup_queue.as_mut()
    {
        queue.in_flight = None;
        queue.selected.remove(&failed);
        queue.feedback = Some(Notice::new("cleanup paused after removal failed"));
    }
    let failed = state
        .remove_queue
        .as_ref()
        .and_then(RemoveQueueState::in_flight)
        .filter(|session| {
            state
                .session_lifecycles
                .get(session)
                .is_some_and(|projection| {
                    projection.lifecycle == SessionLifecycle::Failed
                        && projection.failure_stage == Some(FailureStage::Delete)
                })
        });
    if let Some(failed) = failed
        && let Some(queue) = state.remove_queue.as_mut()
    {
        queue.in_flight = None;
        queue.selected.remove(&failed);
        queue.feedback = Some(Notice::new("removal paused after a session failed"));
    }
    reconcile_cleanup_queue(state);
    reconcile_remove_queue(state);
    preview::forget_untracked_target(state)
}

#[allow(clippy::too_many_lines)] // Exhaustive reflux routing keeps every editor completion fenced in one match.
fn update_editor_backend(state: &mut AppState, event: &BackendEvent) -> bool {
    match event {
        BackendEvent::ArtifactOpenFinished {
            target,
            request_id,
            path,
            filter,
            result,
        } => {
            preview::artifact_open_finished(state, *target, *request_id, path, *filter, result);
        }
        BackendEvent::NotesLoaded {
            request_id,
            target,
            scratchpad,
        } => notes::loaded(state, *request_id, *target, scratchpad),
        BackendEvent::NotesSaved {
            request_id,
            target,
            scratchpad,
            updated_at,
        } => notes::saved(state, *request_id, *target, scratchpad, *updated_at),
        BackendEvent::NotesConflict {
            request_id,
            target,
            current,
        } => notes::conflict(state, *request_id, *target, current.as_deref()),
        BackendEvent::NotesError {
            request_id,
            target,
            error,
        } => notes::failed(state, *request_id, *target, error),
        BackendEvent::SessionNoteObserved {
            session,
            note,
            updated_at,
        } => notes::observed(state, *session, note.as_deref(), *updated_at),
        BackendEvent::EnvironmentLoaded {
            scope,
            entries,
            inherited: _,
        } => {
            if let Some(editor) = state
                .environment_editor
                .as_mut()
                .filter(|editor| editor.scope == *scope && editor.is_loading())
            {
                let bindings = entries
                    .iter()
                    .map(|entry| (entry.name.clone(), entry.value.clone()))
                    .collect::<EnvBindings>();
                match EnvironmentSourceEditor::from_bindings(&bindings) {
                    Ok(source) => {
                        editor.entries.clone_from(entries);
                        editor.initial_source = Some(source.value().to_owned());
                        editor.source = source;
                    }
                    Err(message) => {
                        editor.error = Some(SafeError {
                            message: SafeMessage::new(message),
                            error_id: "environment-uneditable".to_owned(),
                        });
                    }
                }
            }
        }
        BackendEvent::EnvironmentSaved {
            scope,
            entries,
            inherited: _,
        } => {
            let close_after_save = state
                .environment_editor
                .as_ref()
                .is_some_and(|editor| editor.scope == *scope && editor.saving);
            if close_after_save {
                state.overlay = None;
                state.environment_editor = None;
            } else if let Some(editor) = state
                .environment_editor
                .as_mut()
                .filter(|editor| editor.scope == *scope && editor.can_edit())
            {
                editor.entries.clone_from(entries);
                editor.error = None;
                editor.close_confirm = None;
            }
        }
        BackendEvent::EnvironmentError { scope, error } => {
            if let Some(editor) = state
                .environment_editor
                .as_mut()
                .filter(|editor| editor.scope == *scope)
            {
                editor.error = Some(error.clone());
                editor.saving = false;
                editor.close_confirm = None;
            }
        }
        BackendEvent::PullRequestsLoaded {
            target,
            revision,
            prs,
        } => {
            pull_requests::absorb(state, *target, *revision, prs);
            reconcile_cleanup_queue(state);
        }
        BackendEvent::PullRequestsError { target, error } => {
            pull_requests::fail(state, *target, error);
        }
        BackendEvent::PreviewLoaded {
            target,
            request_id,
            path,
            filter,
            files,
            changed,
            purposes,
            lines,
        } => {
            if let Some(overlay) = state.preview_overlay.as_mut().filter(|overlay| {
                overlay.target == *target
                    && overlay.path.is_none()
                    && overlay.file_filter == *filter
                    && overlay.pane().owns(*request_id)
                    && overlay.pane().path() == path.as_deref()
            }) {
                overlay.pane_mut().loaded(
                    lines
                        .iter()
                        .map(|line| sanitize_presentation_line(line))
                        .collect(),
                );
                return true;
            }
            if let Some(overlay) = state.preview_overlay.as_mut().filter(|overlay| {
                overlay.target == *target
                    && overlay.request_id == *request_id
                    && overlay.path.as_ref() == path.as_ref()
                    && overlay.file_filter == *filter
            }) {
                if path.is_none() {
                    let safe = |paths: &Vec<String>| {
                        paths
                            .iter()
                            .filter(|path| presentation_text_is_safe(path))
                            .cloned()
                            .collect::<Vec<_>>()
                    };
                    overlay.set_files(safe(files), safe(changed));
                    overlay.purposes = purposes
                        .iter()
                        .map(|(path, purpose)| (path.clone(), sanitize_presentation_line(purpose)))
                        .collect();
                } else {
                    overlay.lines = lines
                        .iter()
                        .map(|line| sanitize_presentation_line(line))
                        .collect();
                    overlay.scroll = 0;
                    overlay.match_scroll = None;
                    overlay.search.clear();
                    overlay.search_editing = false;
                    overlay.current_match = 0;
                }
                overlay.loading = false;
                overlay.error = None;
            }
        }
        BackendEvent::PreviewError {
            target,
            request_id,
            path,
            filter,
            error,
        } => {
            if let Some(overlay) = state.preview_overlay.as_mut().filter(|overlay| {
                overlay.target == *target
                    && overlay.path.is_none()
                    && overlay.file_filter == *filter
                    && overlay.pane().owns(*request_id)
                    && overlay.pane().path() == path.as_deref()
            }) {
                overlay.pane_mut().failed(error.clone());
                return true;
            }
            if let Some(overlay) = state.preview_overlay.as_mut().filter(|overlay| {
                overlay.target == *target
                    && overlay.request_id == *request_id
                    && overlay.path.as_ref() == path.as_ref()
                    && overlay.file_filter == *filter
            }) {
                overlay.loading = false;
                overlay.error = Some(error.clone());
            }
        }
        BackendEvent::DiffLoaded {
            target,
            request_id,
            document,
        } => {
            diff::apply_diff_loaded(state, *target, *request_id, document.clone());
        }
        BackendEvent::DiffError {
            target,
            request_id,
            error,
        } => {
            diff::apply_diff_error(state, *target, *request_id, error.clone());
        }
        _ => return false,
    }
    true
}

fn update_key(state: &mut AppState, key: AppKey) -> Vec<Effect> {
    state.interaction_count = state.interaction_count.saturating_add(1);
    // These carry an explicit Inbox choice. The process-level owner has
    // already checked unsaved surfaces before replacing its background modal.
    if matches!(&key, AppKey::OpenDecision(_) | AppKey::OpenPullRequest(_)) {
        return update_management_key(state, key);
    }
    // Existing modal overlays have precedence even if an asynchronous
    // completion opened one while the drawer was already visible.
    if let Some(overlay) = state.overlay {
        return update_overlay(state, overlay, key);
    }
    if state.workspace_drawer_focus == Some(WorkspaceDrawerFocus::Director) {
        return update_director_drawer_key(state, key);
    }
    if state.workspace_drawer_focus == Some(WorkspaceDrawerFocus::Terminal) {
        return update_root_terminal_drawer_key(state, &key);
    }
    if matches!(key, AppKey::ToggleDirectorDrawer) {
        state.director_drawer_open = true;
        state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Director);
        reset_director_new(state);
        return Vec::new();
    }

    if matches!(key, AppKey::OpenDirectorNew) {
        state.director_drawer_open = true;
        state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Director);
        open_director_new(state);
        return Vec::new();
    }
    if matches!(key, AppKey::ToggleRootTerminalDrawer) {
        state.root_terminal_drawer_open = true;
        state.root_terminal_full_height = false;
        state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Terminal);
        return vec![Effect::OpenTerminal {
            target: Target::Root(state.workspace),
            operation_id: OperationId::new(),
            arguments: "open".to_owned(),
        }];
    }
    if !matches!(key, AppKey::CtrlC) {
        state.ctrl_c_grace = false;
    }
    match key {
        AppKey::CtrlC => {
            if matches!(state.route, Route::Home(HomeMode::Switch)) {
                return Vec::new();
            }
            if std::mem::take(&mut state.ctrl_c_grace) {
                state.notice = Some(Notice::new("Ctrl-C ignored after leaving live pane"));
                Vec::new()
            } else {
                state.exit_choice = ExitChoice::Quit;
                state.overlay = Some(Overlay::QuitConfirmation);
                Vec::new()
            }
        }
        AppKey::CtrlQ | AppKey::OpenQuitConfirmation => {
            state.exit_choice = ExitChoice::Quit;
            state.overlay = Some(Overlay::QuitConfirmation);
            Vec::new()
        }
        AppKey::OpenNotes | AppKey::OpenEnvironment => {
            update_editor_key(state, &key).unwrap_or_default()
        }
        key => update_management_key(state, key),
    }
}

/// Terminal rows the TUI assumes when it has not observed a size yet. Mirrors
/// `widgets::normalize_size`; the assertion there keeps the two agreeing.
pub(crate) const NORMALIZED_TERMINAL_ROWS: usize = 24;
/// Rows the director drawer spends on chrome around the launch picker's candidate
/// rows: the Home header above the drawer, the panel's top and bottom borders,
/// two vertical padding rows, the route breadcrumb, its separator, and the
/// footer hint.
/// The Director drawer tests compare its rendered candidate rows against
/// `director_picker_capacity` so rendering and the launch gate stay in agreement.
pub(crate) const DIRECTOR_PICKER_CHROME_ROWS: usize = 8;

/// Candidate rows the launch picker can draw at `height` terminal rows.
///
/// This is the launch gate's half of the picker geometry: a terminal too short
/// for a single candidate row shows no highlighted CLI, so Enter must not mint
/// a launch the operator never saw.
#[must_use]
pub(crate) fn director_picker_capacity(height: usize) -> usize {
    let height = if height == 0 {
        NORMALIZED_TERMINAL_ROWS
    } else {
        height
    };
    height.saturating_sub(DIRECTOR_PICKER_CHROME_ROWS)
}

fn director_picker_shows_selection(state: &AppState) -> bool {
    state
        .size
        .is_none_or(|(_, height)| director_picker_capacity(usize::from(height)) > 0)
}

fn update_director_drawer_key(state: &mut AppState, key: AppKey) -> Vec<Effect> {
    if let Some(effects) = update_director_shell_key(state, &key) {
        return effects;
    }
    if state.director_launching.is_some() {
        return Vec::new();
    }
    if update_director_route_key(state, &key) {
        return Vec::new();
    }
    match (state.director_new, key) {
        (DirectorNew::Idle, AppKey::OpenDirectorNew) => {
            open_director_new(state);
            Vec::new()
        }
        (DirectorNew::Idle, AppKey::Escape) => {
            if state.director_route == DirectorRoute::Organization {
                state.director_drawer_open = false;
                state.workspace_drawer_focus = state
                    .root_terminal_drawer_open
                    .then_some(WorkspaceDrawerFocus::Terminal);
            } else {
                director_back(state);
            }
            Vec::new()
        }
        (DirectorNew::Choosing(_) | DirectorNew::Empty, AppKey::Escape | AppKey::CtrlC) => {
            reset_director_new(state);
            Vec::new()
        }
        (DirectorNew::Choosing(selected), direction @ (AppKey::Up | AppKey::Down)) => {
            let candidates = agent_command::launch_targets(
                state.available_models,
                &state.configured_agent_models,
            );
            if candidates.is_empty() {
                state.director_new = DirectorNew::Empty;
                state.director_new_model = None;
                return Vec::new();
            }
            let index = candidates
                .iter()
                .position(|candidate| {
                    candidate.cli == selected && candidate.model == state.director_new_model
                })
                .unwrap_or(0);
            let target_index = if matches!(direction, AppKey::Up) {
                (index + candidates.len() - 1) % candidates.len()
            } else {
                (index + 1) % candidates.len()
            };
            let chosen = &candidates[target_index];
            state.director_new = DirectorNew::Choosing(chosen.cli);
            state.director_new_model.clone_from(&chosen.model);
            Vec::new()
        }
        (DirectorNew::Choosing(selected), AppKey::Enter)
            if state.director_launching.is_none() && director_picker_shows_selection(state) =>
        {
            let operation_id = OperationId::new();
            let model = state.director_new_model.take();
            state.director_new = DirectorNew::Idle;
            state.director_launching = Some(operation_id);

            vec![Effect::LaunchAgent {
                workspace: state.workspace,
                session: None,
                operation_id,
                profile: Some(profile_for(selected)),
                model,
            }]
        }
        // Empty, submitted, and unsupported drawer input are all inert. In
        // particular Enter while a root launch is fenced cannot mint a second
        // operation, and Enter on a terminal too short to draw the highlighted
        // candidate cannot launch a CLI the operator never saw.
        _ => Vec::new(),
    }
}

fn reset_director_new(state: &mut AppState) {
    state.director_new = DirectorNew::Idle;
    state.director_new_model = None;
}

fn update_director_shell_key(state: &mut AppState, key: &AppKey) -> Option<Vec<Effect>> {
    // Each drawer toggles independently: an already-open Shell closes from
    // Director exactly as an open Director closes from the Shell, leaving
    // Director focused instead of stealing focus back to the Shell.
    if matches!(key, AppKey::ToggleRootTerminalDrawer) && state.root_terminal_drawer_open {
        state.root_terminal_drawer_open = false;
        state.root_terminal_full_height = false;
        return Some(Vec::new());
    }
    if matches!(key, AppKey::ToggleRootTerminalDrawer) {
        state.root_terminal_drawer_open = true;
        state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Terminal);
        return Some(vec![Effect::OpenTerminal {
            target: Target::Root(state.workspace),
            operation_id: OperationId::new(),
            arguments: "open".to_owned(),
        }]);
    }
    if matches!(key, AppKey::ToggleDirectorDrawer) {
        state.director_drawer_open = false;
        state.workspace_drawer_focus = state
            .root_terminal_drawer_open
            .then_some(WorkspaceDrawerFocus::Terminal);
        reset_director_new(state);
        return Some(Vec::new());
    }
    (state.director_launching.is_some() && matches!(key, AppKey::Escape)).then(Vec::new)
}

fn update_director_route_key(state: &mut AppState, key: &AppKey) -> bool {
    match key {
        AppKey::OpenDirectorOrganization => {
            state.director_route = DirectorRoute::Organization;
            reset_director_new(state);
            true
        }
        AppKey::OpenDirectorConsole => {
            state.director_route = DirectorRoute::Console;
            reset_director_new(state);
            true
        }
        AppKey::DirectorBack => {
            if state.director_launching.is_none() {
                director_back(state);
            }
            true
        }
        _ => false,
    }
}

fn director_back(state: &mut AppState) {
    if !matches!(state.director_new, DirectorNew::Idle) {
        reset_director_new(state);
        return;
    }
    state.director_route = DirectorRoute::Organization;
}

fn open_director_new(state: &mut AppState) {
    if state.director_launching.is_some() {
        return;
    }
    state.director_new_model = None;
    state.director_new = if state.available_models.is_empty() {
        DirectorNew::Empty
    } else {
        let selected = if state.available_models.contains(state.default_model) {
            state.default_model
        } else {
            state
                .available_models
                .iter()
                .next()
                .expect("non-empty availability has a first candidate")
        };
        DirectorNew::Choosing(selected)
    };
}

/// Close the exit prompt and hand its answer to the backend. The overlay always
/// closes, so a committed answer never leaves the prompt on screen even when the
/// answer itself is "stay".
fn commit_exit_choice(state: &mut AppState, choice: ExitChoice) -> Vec<Effect> {
    state.overlay = None;
    state.exit_choice = choice;
    choice.effects()
}

/// Whether `session` is eligible for force-removal, returning `Some(purge_orphan)`.
fn session_eligible_for_force_remove(
    state: &AppState,
    session: SessionId,
    requires_failed_delete: bool,
) -> Option<bool> {
    if !state.sessions.contains(&session) {
        return None;
    }
    let failed_delete = state
        .session_lifecycles
        .get(&session)
        .is_some_and(|projection| {
            projection.lifecycle == SessionLifecycle::Failed
                && projection.failure_stage == Some(FailureStage::Delete)
        });
    if requires_failed_delete {
        return failed_delete.then_some(false);
    }
    let integrity_orphan = state
        .session_lifecycles
        .get(&session)
        .is_some_and(|projection| {
            projection.lifecycle == SessionLifecycle::Failed
                && projection.failure_stage == Some(FailureStage::Integrity)
        });
    if integrity_orphan {
        return Some(true);
    }
    (failed_delete || state.session_can_remove(session)).then_some(false)
}

/// Close the force-remove prompt and, only for an affirmative answer, dispatch
/// the exact stable session with force. A refreshed/missing target fails closed.
fn commit_force_remove(state: &mut AppState, confirmed: bool) -> Vec<Effect> {
    let target = state
        .force_remove_confirmation
        .take()
        .map(|(session, _)| session);
    let requires_failed_delete = state.force_remove_requires_failed_delete;
    state.force_remove_requires_failed_delete = false;
    state.overlay = None;
    let Some((session, purge_orphan)) = target.and_then(|session| {
        session_eligible_for_force_remove(state, session, requires_failed_delete)
            .map(|purge_orphan| (session, purge_orphan))
    }) else {
        return Vec::new();
    };
    if !confirmed {
        return Vec::new();
    }
    vec![Effect::RemoveSession {
        workspace: state.workspace,
        session,
        force: true,
        force_delete_branch: true,
        purge_orphan,
    }]
}

/// Drop a confirmation as soon as its daemon-authoritative target is no longer
/// eligible. This prevents a stale modal from retargeting a refreshed row.
fn reconcile_force_remove_confirmation(state: &mut AppState) {
    let Some((session, _)) = state.force_remove_confirmation else {
        return;
    };
    if session_eligible_for_force_remove(state, session, state.force_remove_requires_failed_delete)
        .is_some()
    {
        return;
    }
    state.force_remove_confirmation = None;
    state.force_remove_requires_failed_delete = false;
    if state.overlay == Some(Overlay::ForceRemoveConfirmation) {
        state.overlay = None;
    }
}

fn dismiss_closeup_action_modal(state: &mut AppState) {
    state.closeup_action_forced = false;
    state.overlay = None;
}

fn cleanup_candidates(state: &AppState) -> Vec<SessionId> {
    let in_flight = state
        .cleanup_queue
        .as_ref()
        .and_then(CleanupQueueState::in_flight);
    state
        .sessions
        .iter()
        .copied()
        .filter(|session| Some(*session) == in_flight || state.session_can_cleanup(*session))
        .collect()
}

/// Rebuild only queue membership. Checked identities survive while eligible;
/// newly merged sessions join in workspace order, and stale rows disappear.
fn reconcile_cleanup_queue(state: &mut AppState) {
    let candidates = cleanup_candidates(state);
    let Some(queue) = state.cleanup_queue.as_mut() else {
        return;
    };
    queue.candidates = candidates;
    queue
        .selected
        .retain(|session| queue.candidates.contains(session));
    queue.cursor = queue.cursor.min(queue.candidates.len().saturating_sub(1));
}

fn begin_next_cleanup(state: &mut AppState, continuing: bool) -> Vec<Effect> {
    if let Some(queue) = state.cleanup_queue.as_mut()
        && queue.in_flight.is_some()
    {
        queue.feedback = Some(Notice::new("waiting for the current removal"));
        return Vec::new();
    }
    reconcile_cleanup_queue(state);
    let next =
        state.cleanup_queue.as_ref().and_then(|queue| {
            queue.candidates.iter().copied().find(|session| {
                queue.selected.contains(session) && state.session_can_cleanup(*session)
            })
        });
    let Some(session) = next else {
        if let Some(queue) = state.cleanup_queue.as_mut() {
            queue.feedback = Some(Notice::new(if continuing {
                "cleanup complete"
            } else if queue.candidates.is_empty() {
                "no merge-confirmed sessions are ready"
            } else {
                "select sessions with Space"
            }));
        }
        return Vec::new();
    };
    let queue = state
        .cleanup_queue
        .as_mut()
        .expect("a cleanup candidate belongs to an open queue");
    queue.in_flight = Some(session);
    queue.feedback = None;
    vec![Effect::RemoveSession {
        workspace: state.workspace,
        session,
        force: false,
        force_delete_branch: false,
        purge_orphan: false,
    }]
}

fn update_cleanup_queue(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(queue) = state.cleanup_queue.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    match key {
        AppKey::Escape => {
            state.overlay = None;
            state.cleanup_queue = None;
        }
        AppKey::Up if !queue.candidates.is_empty() => {
            queue.cursor = queue
                .cursor
                .checked_sub(1)
                .unwrap_or(queue.candidates.len() - 1);
        }
        AppKey::Down if !queue.candidates.is_empty() => {
            queue.cursor = (queue.cursor + 1) % queue.candidates.len();
        }
        AppKey::Char(' ') if queue.in_flight.is_none() => {
            if let Some(session) = queue.candidates.get(queue.cursor).copied() {
                if !queue.selected.insert(session) {
                    queue.selected.remove(&session);
                }
                queue.feedback = None;
            }
        }
        AppKey::Char('a' | 'A') if queue.in_flight.is_none() => {
            if queue.selected.len() == queue.candidates.len() {
                queue.selected.clear();
            } else {
                queue.selected = queue.candidates.iter().copied().collect();
            }
            queue.feedback = None;
        }
        AppKey::Enter => return begin_next_cleanup(state, false),
        _ => {}
    }
    Vec::new()
}

fn continue_cleanup_after_snapshot(state: &mut AppState) -> Vec<Effect> {
    let completed = state
        .cleanup_queue
        .as_ref()
        .and_then(CleanupQueueState::in_flight)
        .filter(|session| !state.sessions.contains(session));
    let Some(completed) = completed else {
        reconcile_cleanup_queue(state);
        return Vec::new();
    };
    let queue = state
        .cleanup_queue
        .as_mut()
        .expect("the completed cleanup belongs to an open queue");
    queue.in_flight = None;
    queue.selected.remove(&completed);
    queue.feedback = None;
    begin_next_cleanup(state, true)
}

fn remove_candidates(state: &AppState) -> Vec<SessionId> {
    let in_flight = state
        .remove_queue
        .as_ref()
        .and_then(RemoveQueueState::in_flight);
    state
        .sessions
        .iter()
        .copied()
        .filter(|session| Some(*session) == in_flight || state.session_can_remove(*session))
        .collect()
}

/// Rebuild explicit selector membership from the latest lifecycle snapshot.
/// Checked stable identities survive only while the same session remains
/// removable; a deleting in-flight target stays visible until completion.
fn reconcile_remove_queue(state: &mut AppState) {
    let candidates = remove_candidates(state);
    let Some(queue) = state.remove_queue.as_mut() else {
        return;
    };
    queue.candidates = candidates;
    queue
        .selected
        .retain(|session| queue.candidates.contains(session));
    queue.cursor = queue.cursor.min(queue.candidates.len().saturating_sub(1));
}

fn begin_next_remove(state: &mut AppState, continuing: bool) -> Vec<Effect> {
    if let Some(queue) = state.remove_queue.as_mut()
        && queue.in_flight.is_some()
    {
        queue.feedback = Some(Notice::new("waiting for the current removal"));
        return Vec::new();
    }
    reconcile_remove_queue(state);
    let next =
        state.remove_queue.as_ref().and_then(|queue| {
            queue.candidates.iter().copied().find(|session| {
                queue.selected.contains(session) && state.session_can_remove(*session)
            })
        });
    let Some(session) = next else {
        if let Some(queue) = state.remove_queue.as_mut() {
            queue.feedback = Some(Notice::new(if continuing {
                "removal complete"
            } else if queue.candidates.is_empty() {
                "no sessions can be removed"
            } else {
                "select sessions with Space"
            }));
        }
        return Vec::new();
    };
    let force = state
        .remove_queue
        .as_ref()
        .is_some_and(RemoveQueueState::force);
    let queue = state
        .remove_queue
        .as_mut()
        .expect("a removal candidate belongs to an open queue");
    queue.in_flight = Some(session);
    queue.feedback = None;
    vec![Effect::RemoveSession {
        workspace: state.workspace,
        session,
        force,
        force_delete_branch: force,
        purge_orphan: false,
    }]
}

fn update_remove_queue(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(queue) = state.remove_queue.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    match key {
        AppKey::Escape => {
            state.overlay = None;
            state.remove_queue = None;
        }
        AppKey::Up | AppKey::Char('k') if !queue.candidates.is_empty() => {
            queue.cursor = queue
                .cursor
                .checked_sub(1)
                .unwrap_or(queue.candidates.len() - 1);
        }
        AppKey::Down | AppKey::Char('j') if !queue.candidates.is_empty() => {
            queue.cursor = (queue.cursor + 1) % queue.candidates.len();
        }
        AppKey::Char(' ') if queue.in_flight.is_none() => {
            if let Some(session) = queue.candidates.get(queue.cursor).copied() {
                if !queue.selected.insert(session) {
                    queue.selected.remove(&session);
                }
                queue.feedback = None;
            }
        }
        AppKey::Enter => return begin_next_remove(state, false),
        _ => {}
    }
    Vec::new()
}

fn continue_remove_after_snapshot(state: &mut AppState) -> Vec<Effect> {
    let completed = state
        .remove_queue
        .as_ref()
        .and_then(RemoveQueueState::in_flight)
        .filter(|session| !state.sessions.contains(session));
    let Some(completed) = completed else {
        reconcile_remove_queue(state);
        return Vec::new();
    };
    let queue = state
        .remove_queue
        .as_mut()
        .expect("the completed removal belongs to an open queue");
    queue.in_flight = None;
    queue.selected.remove(&completed);
    queue.feedback = None;
    begin_next_remove(state, true)
}

fn update_overlay(state: &mut AppState, overlay: Overlay, key: AppKey) -> Vec<Effect> {
    if let Some(effects) = update_overlay_control_chord(state, overlay, &key) {
        return effects;
    }
    // Garden replaces the whole Home frame, so opening it here would discard a
    // command draft or confirmation instead of restoring that front surface on
    // wake. Keep the explicit shortcut subject to the same foreground guard as
    // idle auto-open.
    if matches!(key, AppKey::OpenGarden) {
        return Vec::new();
    }
    if matches!(overlay, Overlay::Closeup) && matches!(key, AppKey::Escape) {
        dismiss_closeup_action_modal(state);
        return Vec::new();
    }
    if overlay == Overlay::CreateSessionError && matches!(key, AppKey::Escape | AppKey::Enter) {
        state.create_session_error = None;
        state.overlay = None;
        return Vec::new();
    }
    if overlay == Overlay::TerminalLaunchError && matches!(key, AppKey::Escape | AppKey::Enter) {
        state.terminal_launch_error = None;
        state.overlay = None;
        return Vec::new();
    }
    if overlay == Overlay::AgentLaunchError && matches!(key, AppKey::Escape | AppKey::Enter) {
        state.agent_launch_error = None;
        state.overlay = None;
        return Vec::new();
    }
    match overlay {
        Overlay::Decisions => update_decisions_overlay(state, key),
        Overlay::CleanupQueue => update_cleanup_queue(state, &key),
        Overlay::RemoveSessions => update_remove_queue(state, &key),
        Overlay::SessionOverview => session_overview::key(state, &key),
        Overlay::RestorePlan => restore_plan::update_restore_plan(state, &key),
        Overlay::QuitConfirmation => match key {
            // Each answer has its own letter so leaving and quitting are never
            // the same keystroke: `w` returns to Welcome, `q`/`y` end the
            // process, `n`/Esc stay. Enter commits whichever button is focused,
            // and opening the overlay resets focus to Quit, so the historical
            // `Ctrl-Q` + `Enter` still ends the process (#556).
            AppKey::Char('w' | 'W') => commit_exit_choice(state, ExitChoice::Welcome),
            AppKey::Char('q' | 'Q' | 'y' | 'Y') => commit_exit_choice(state, ExitChoice::Quit),
            AppKey::Char('n' | 'N') | AppKey::Escape => commit_exit_choice(state, ExitChoice::Stay),
            AppKey::Enter => commit_exit_choice(state, state.exit_choice),
            AppKey::Right | AppKey::Tab => {
                state.exit_choice = state.exit_choice.shifted(true);
                Vec::new()
            }
            AppKey::Left | AppKey::BackTab => {
                state.exit_choice = state.exit_choice.shifted(false);
                Vec::new()
            }
            _ => Vec::new(),
        },
        Overlay::ForceRemoveConfirmation => match key {
            AppKey::Char('y' | 'Y') => commit_force_remove(state, true),
            AppKey::Char('n' | 'N') | AppKey::Escape => commit_force_remove(state, false),
            AppKey::Enter => commit_force_remove(
                state,
                state
                    .force_remove_confirmation
                    .is_some_and(|(_, confirm)| confirm),
            ),
            AppKey::Left | AppKey::Right | AppKey::Tab | AppKey::BackTab => {
                if let Some((_, confirm)) = state.force_remove_confirmation.as_mut() {
                    *confirm = !*confirm;
                }
                Vec::new()
            }
            _ => Vec::new(),
        },
        Overlay::Notes => notes::key(state, &key),
        Overlay::Environment => update_environment_overlay(state, &key),
        Overlay::Roles => roles::update_role_editor(state, &key),
        Overlay::CreateSession => update_create_session_form(state, &key),
        Overlay::RenameSession => rename::key(state, &key),
        // Dismissal is handled by the early Enter/Escape/Ctrl-C branch above; any
        // other key is inert while the create-failure dialog owns input.
        Overlay::Prs => pull_requests::update_key(state, &key),
        Overlay::Preview => preview::update_preview_overlay(state, &key),
        Overlay::Diff => diff::update_diff_overlay(state, &key),
        Overlay::Overview if matches!(key, AppKey::Escape) => {
            state.overlay = None;
            Vec::new()
        }
        Overlay::Daemon => update_daemon_control(state, &key),
        // Presentation resolves list scrolling against the drawn viewport as
        // GardenClick::Scroll. Any key reaching this reducer wakes Home.
        Overlay::Garden => {
            state.overlay = None;
            Vec::new()
        }
        Overlay::CreateSessionError | Overlay::TerminalLaunchError | Overlay::AgentLaunchError => {
            Vec::new()
        }
        Overlay::Overview | Overlay::Closeup => update_management_key(state, key),
    }
}

fn close_environment_overlay(state: &mut AppState) {
    state.overlay = None;
    state.note_editor = None;
    state.environment_editor = None;
}

fn update_environment_overlay(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    if let Some(editor) = state.environment_editor.as_mut()
        && let Some(choice) = editor.close_confirm
    {
        return match key {
            AppKey::Left | AppKey::BackTab => {
                editor.close_confirm = Some(choice.shifted(false));
                Vec::new()
            }
            AppKey::Right | AppKey::Tab => {
                editor.close_confirm = Some(choice.shifted(true));
                Vec::new()
            }
            AppKey::Escape | AppKey::Char('k' | 'K') => {
                editor.close_confirm = None;
                Vec::new()
            }
            AppKey::Char('d' | 'D') => {
                close_environment_overlay(state);
                Vec::new()
            }
            AppKey::Char('s' | 'S') => {
                editor.close_confirm = None;
                save_environment_source(state, true)
            }
            AppKey::Enter => match choice {
                NoteCloseChoice::Save => {
                    editor.close_confirm = None;
                    save_environment_source(state, true)
                }
                NoteCloseChoice::Discard => {
                    close_environment_overlay(state);
                    Vec::new()
                }
                NoteCloseChoice::KeepEditing => {
                    editor.close_confirm = None;
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };
    }
    if matches!(key, AppKey::Escape) {
        if let Some(editor) = state.environment_editor.as_mut() {
            if editor.is_saving() {
                return Vec::new();
            }
            if editor.is_dirty() {
                editor.close_confirm = Some(NoteCloseChoice::KeepEditing);
                return Vec::new();
            }
        }
        close_environment_overlay(state);
        Vec::new()
    } else {
        update_editor_key(state, key).unwrap_or_default()
    }
}

fn update_daemon_control(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    if let Some(confirm) = state.daemon_control.confirming_stop {
        return match key {
            AppKey::Left | AppKey::Right | AppKey::Tab | AppKey::BackTab => {
                state.daemon_control.confirming_stop = Some(!confirm);
                Vec::new()
            }
            AppKey::Char('y' | 'Y') => submit_daemon_action(state, DaemonAction::Stop),
            AppKey::Enter => {
                if confirm {
                    submit_daemon_action(state, DaemonAction::Stop)
                } else {
                    state.daemon_control.confirming_stop = None;
                    Vec::new()
                }
            }
            AppKey::Char('n' | 'N') | AppKey::Escape => {
                state.daemon_control.confirming_stop = None;
                Vec::new()
            }
            _ => Vec::new(),
        };
    }
    match key {
        AppKey::Escape => {
            state.overlay = None;
            Vec::new()
        }
        AppKey::Up | AppKey::Left | AppKey::BackTab if state.daemon_control.pending.is_none() => {
            state.daemon_control.selected = state.daemon_control.selected.shifted(-1);
            state.daemon_control.result = None;
            Vec::new()
        }
        AppKey::Down | AppKey::Right | AppKey::Tab if state.daemon_control.pending.is_none() => {
            state.daemon_control.selected = state.daemon_control.selected.shifted(1);
            state.daemon_control.result = None;
            Vec::new()
        }
        AppKey::Char('s' | 'S') if state.daemon_control.pending.is_none() => {
            submit_daemon_action(state, DaemonAction::Start)
        }
        AppKey::Char('r' | 'R') if state.daemon_control.pending.is_none() => {
            submit_daemon_action(state, DaemonAction::Restart)
        }
        AppKey::Char('x' | 'X') if state.daemon_control.pending.is_none() => {
            state.daemon_control.selected = DaemonAction::Stop;
            state.daemon_control.confirming_stop = Some(false);
            state.daemon_control.result = None;
            Vec::new()
        }
        AppKey::Enter if state.daemon_control.pending.is_none() => {
            if state.daemon_control.selected == DaemonAction::Stop {
                state.daemon_control.confirming_stop = Some(false);
                state.daemon_control.result = None;
                Vec::new()
            } else {
                submit_daemon_action(state, state.daemon_control.selected)
            }
        }
        _ => Vec::new(),
    }
}

fn submit_daemon_action(state: &mut AppState, action: DaemonAction) -> Vec<Effect> {
    let token = PendingToken(state.next_pending_token);
    state.next_pending_token += 1;
    state.daemon_control.selected = action;
    state.daemon_control.pending = Some((action, token));
    state.daemon_control.result = None;
    state.daemon_control.confirming_stop = None;
    vec![Effect::DaemonControl {
        workspace: state.workspace,
        action,
        token,
    }]
}

/// Resolve global quit chords at the frontmost-overlay boundary. Returning
/// `Some` means the overlay consumed the key, so route-level detach handling can
/// never observe it. New ordinary overlays inherit the fail-safe swallow branch;
/// the Artifacts modal handles its own copy shortcut without dismissing.
fn update_overlay_control_chord(
    state: &mut AppState,
    overlay: Overlay,
    key: &AppKey,
) -> Option<Vec<Effect>> {
    match key {
        AppKey::CtrlQ => Some(Vec::new()),
        AppKey::CtrlC
            if overlay == Overlay::Preview
                && state
                    .preview_overlay
                    .as_ref()
                    .is_some_and(|preview| preview.file_filter().is_artifacts()) =>
        {
            None
        }
        AppKey::CtrlC => {
            match overlay {
                // Close only the action modal and return input to its underlying
                // Closeup, whether it is the base surface or a live pane.
                Overlay::Closeup => {
                    dismiss_closeup_action_modal(state);
                }
                // The create-failure dialog treats Ctrl-C as acknowledgement;
                // route remains untouched beneath the dismissed dialog.
                Overlay::CreateSessionError => {
                    state.create_session_error = None;
                    state.overlay = None;
                }
                Overlay::TerminalLaunchError => {
                    state.terminal_launch_error = None;
                    state.overlay = None;
                }
                Overlay::AgentLaunchError => {
                    state.agent_launch_error = None;
                    state.overlay = None;
                }
                _ => {}
            }
            Some(Vec::new())
        }
        _ => None,
    }
}

fn reconcile_decision_overlay(state: &mut AppState) {
    let Some(overlay) = state.decision_overlay.as_mut() else {
        return;
    };
    if let Some(editor) = &overlay.editor {
        let current = state
            .decisions
            .iter()
            .chain(&state.decision_answers)
            .find(|item| item.decision_id == editor.decision.decision_id);
        if let Some(current) = current {
            if current.status != editor.decision.status {
                overlay.show_answers = current.status == UserDecisionStatus::Resolved;
                overlay.editor = Some(DecisionEditor::new(current.clone()));
            }
        } else {
            overlay.editor = None;
            if overlay.exact.is_some() {
                overlay.error =
                    Some("This question is no longer available. Close and refresh the inbox.");
            }
        }
    }
    let rows = if overlay.show_answers {
        &state.decision_answers
    } else {
        &state.decisions
    };
    overlay.selected = overlay.selected.min(rows.len().saturating_sub(1));
}

fn update_decisions_overlay(state: &mut AppState, key: AppKey) -> Vec<Effect> {
    let Some(overlay) = state.decision_overlay.as_mut() else {
        return Vec::new();
    };
    if overlay.requested.is_some() || overlay.error.is_some() {
        if key == AppKey::Escape {
            state.overlay = None;
            // Keep the cancelled identity until the next observation so a
            // delayed result cannot reopen a question after closing its error.
            overlay.requested = overlay.requested.or(overlay.exact);
        }
        return Vec::new();
    }
    if let Some(editor) = overlay.editor.as_mut()
        && let Some(choice) = editor.close_confirm
    {
        return match decision::update_close_confirm(
            editor.decision.owner.workspace_id,
            editor,
            choice,
            &key,
        ) {
            decision::DecisionCloseOutcome::KeepOpen(effects) => effects,
            decision::DecisionCloseOutcome::Discard => {
                overlay.editor = None;
                overlay.exact = None;
                Vec::new()
            }
        };
    }
    if let Some(editor) = overlay.editor.as_mut()
        && editor.confirmation.is_none()
        && !editor.discard_confirmation()
        && matches!(&key, AppKey::Escape)
    {
        if editor.has_unsaved_draft() {
            editor.close_confirm = Some(NoteCloseChoice::KeepEditing);
            return Vec::new();
        }
        overlay.editor = None;
        overlay.exact = None;
        return Vec::new();
    }
    if let Some(editor) = overlay.editor.as_mut() {
        return update_decision_editor(editor.decision.owner.workspace_id, editor, key);
    }
    let rows = if overlay.show_answers {
        &state.decision_answers
    } else {
        &state.decisions
    };
    match key {
        AppKey::Tab | AppKey::BackTab => {
            overlay.show_answers = !overlay.show_answers;
            overlay.selected = 0;
            return vec![Effect::RefreshDecisions {
                workspace: state.workspace,
            }];
        }
        AppKey::Escape => {
            state.overlay = None;
            state.decision_overlay = None;
        }
        AppKey::DecisionPrevious | AppKey::Up => {
            overlay.selected = overlay.selected.saturating_sub(1);
        }
        AppKey::DecisionNext | AppKey::Down => {
            overlay.selected = (overlay.selected + 1).min(rows.len().saturating_sub(1));
        }
        AppKey::Enter => {
            if let Some(decision) = rows.get(overlay.selected).cloned() {
                overlay.editor = Some(DecisionEditor::new(decision));
            }
        }
        _ => {}
    }
    Vec::new()
}

fn restore_session_order(state: &mut AppState, order: &[SessionId]) -> Vec<Effect> {
    state.sessions.sort_by_key(|id| {
        order
            .iter()
            .position(|saved| saved == id)
            .unwrap_or(usize::MAX)
    });
    state.session_order_revision = state.session_order_revision.saturating_add(1);
    Vec::new()
}

/// Move only the cursor's row; stable selected/active identities do not change.
fn reorder_selected_session(state: &mut AppState, direction: TabDirection) -> Vec<Effect> {
    let Selection::Target(Target::Session(session)) = state.selected else {
        return Vec::new();
    };
    let Some(index) = state.sessions.iter().position(|id| *id == session) else {
        return Vec::new();
    };
    let next = match direction {
        TabDirection::Previous => index.saturating_sub(1),
        TabDirection::Next => (index + 1).min(state.sessions.len() - 1),
    };
    if index != next {
        state.sessions.swap(index, next);
        state.session_order_revision = state.session_order_revision.saturating_add(1);
        state.pending_session_click = None;
        return vec![Effect::SaveSessionOrder(state.sessions.clone())];
    }
    Vec::new()
}

/// Move between usable managed sessions without exposing the synthetic create
/// row or a failed/deleting checkout as a navigation destination. Switch keeps
/// its cursor semantics; Closeup updates the active target and remains Closeup.
fn navigate_session(state: &mut AppState, direction: TabDirection) -> Vec<Effect> {
    if state.overlay.is_some() || state.workspace_drawer_open() {
        return Vec::new();
    }
    let anchor = if matches!(state.route, Route::Home(HomeMode::Closeup)) {
        state.active
    } else {
        match state.selected {
            Selection::Target(Target::Session(session)) => Some(session),
            Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => {
                state.active
            }
        }
    };
    let candidates = state
        .sessions
        .iter()
        .copied()
        .filter(|session| state.session_can_use(*session))
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return Vec::new();
    }
    let current = anchor.and_then(|session| {
        candidates
            .iter()
            .position(|candidate| *candidate == session)
    });
    let index = match (current, direction) {
        (Some(index), TabDirection::Next) => (index + 1) % candidates.len(),
        (Some(index), TabDirection::Previous) => (index + candidates.len() - 1) % candidates.len(),
        (None, TabDirection::Next) => 0,
        (None, TabDirection::Previous) => candidates.len() - 1,
    };
    let session = candidates[index];
    state.selected = Selection::Target(Target::Session(session));
    if matches!(state.route, Route::Home(HomeMode::Closeup)) {
        state.active = Some(session);
        state.closeup_action_forced = false;
    }
    Vec::new()
}

/// Open the pending-decision list and ask its owner for a fresh snapshot.
fn open_decisions(state: &mut AppState, requested: Option<UserDecisionId>) -> Vec<Effect> {
    if requested.is_none() {
        state.unread_decisions.clear();
    }
    state.overlay = Some(Overlay::Decisions);
    state.decision_overlay = Some(DecisionOverlayState {
        show_answers: state.decisions.is_empty() && !state.decision_answers.is_empty(),
        selected: 0,
        editor: None,
        requested,
        error: None,
        exact: requested,
    });
    vec![Effect::RefreshDecisions {
        workspace: state.workspace,
    }]
}

#[allow(clippy::too_many_lines)] // Exhaustive Home command ownership remains visible in one reducer table.
fn update_management_key(state: &mut AppState, key: AppKey) -> Vec<Effect> {
    match key {
        AppKey::Char('r')
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            rename::open(state)
        }
        AppKey::Char('f')
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            match state.selected {
                Selection::Target(Target::Session(session))
                    if state.sessions.contains(&session) =>
                {
                    vec![Effect::ToggleSessionFavorite { session }]
                }
                _ => Vec::new(),
            }
        }
        AppKey::Char('k')
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            match state.selected {
                Selection::Target(Target::Session(session))
                    if state.sessions.contains(&session) =>
                {
                    if !state.session_can_use(session) {
                        state.notice = Some(Notice::new("session is not available"));
                        return Vec::new();
                    }
                    let keep_alive = !state.is_keep_alive(session);
                    state.notice = Some(Notice::new(if keep_alive {
                        "Enabling session keep-alive"
                    } else {
                        "Disabling session keep-alive"
                    }));
                    vec![Effect::SetSessionKeepAlive {
                        workspace: state.workspace,
                        session,
                        keep_alive,
                    }]
                }
                _ => Vec::new(),
            }
        }
        AppKey::Char('s')
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            match state.selected {
                Selection::Target(Target::Session(session))
                    if state.sessions.contains(&session) =>
                {
                    if !state.session_can_use(session) {
                        state.notice = Some(Notice::new("session is not available"));
                        return Vec::new();
                    }
                    state.notice = Some(Notice::new("Putting idle Agent to sleep"));
                    vec![Effect::SleepSession {
                        workspace: state.workspace,
                        session,
                    }]
                }
                _ => Vec::new(),
            }
        }
        AppKey::Char('P')
            if state.route == Route::Home(HomeMode::Switch) && state.overlay.is_none() =>
        {
            reorder_selected_session(state, TabDirection::Previous)
        }
        AppKey::Char('N')
            if state.route == Route::Home(HomeMode::Switch) && state.overlay.is_none() =>
        {
            reorder_selected_session(state, TabDirection::Next)
        }
        AppKey::OpenDecisions => open_decisions(state, None),
        AppKey::OpenDecision(decision_id) => open_decisions(state, Some(decision_id)),
        AppKey::Up => {
            state.move_selection(-1);
            Vec::new()
        }
        AppKey::Down => {
            state.move_selection(1);
            Vec::new()
        }
        AppKey::PreviousSession => navigate_session(state, TabDirection::Previous),
        AppKey::NextSession => navigate_session(state, TabDirection::Next),
        AppKey::OpenOverview | AppKey::Char(':') => {
            state.overlay = Some(Overlay::Overview);
            Vec::new()
        }
        AppKey::OpenGarden => {
            state.garden_pointer = None;
            state.overlay = Some(Overlay::Garden);
            state.notice = None;
            Vec::new()
        }
        AppKey::OpenCloseupOverlay => {
            if state.active.is_none() {
                return Vec::new();
            }
            state.overlay = Some(Overlay::Closeup);
            state.closeup_action_forced = state.has_live_pane;
            Vec::new()
        }
        AppKey::CtrlA => match state.route {
            Route::Home(HomeMode::Switch) => open_create_session(state),
            Route::Home(HomeMode::Closeup) => {
                if state.active.is_none() {
                    state.route = Route::Home(HomeMode::Switch);
                    return Vec::new();
                }
                state.overlay = Some(Overlay::Closeup);
                state.closeup_action_forced = state.has_live_pane;
                Vec::new()
            }
        },
        AppKey::CtrlO => {
            if matches!(state.route, Route::Home(HomeMode::Closeup)) {
                state.route = Route::Home(HomeMode::Switch);
                state.closeup_action_forced = false;
                state.overlay = None;
            }
            Vec::new()
        }
        // Tab cycling belongs to the tab strip, not to a live PTY: a target whose
        // only tabs are interrupted Agent history must still be able to move its
        // selection onto the tab it wants to resume. A live pane is itself a tab,
        // so this is a strict widening of the live-pane condition.
        AppKey::CtrlN
            if state.has_pane_tab && matches!(state.route, Route::Home(HomeMode::Closeup)) =>
        {
            vec![Effect::SelectTab {
                direction: TabDirection::Next,
            }]
        }
        AppKey::CtrlP
            if state.has_pane_tab && matches!(state.route, Route::Home(HomeMode::Closeup)) =>
        {
            vec![Effect::SelectTab {
                direction: TabDirection::Previous,
            }]
        }
        // Ctrl-X force-removes only the cursor's session, discarding a dirty
        // worktree and an unmerged branch. Keep this unavailable while an overlay
        // owns input, and never turn the workspace root, the new-session row, or
        // an ineligible lifecycle into a deletion target.
        AppKey::CtrlX
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            remove_selected_session(state)
        }
        AppKey::SubmitOverview(input) => submit_overview(state, &input),
        AppKey::SubmitCloseup(input) => submit_closeup(state, &input),
        AppKey::OpenPrs => pull_requests::open(state),
        AppKey::OpenPullRequest(identity) => pull_requests::open_identity(state, &identity),
        AppKey::OpenPreview => open_preview(state),
        AppKey::OpenDiff => open_diff(state),
        AppKey::OpenArtifacts => {
            let target = state
                .file_preview_target()
                .unwrap_or(Target::Root(state.workspace));
            open_artifacts(state, target, "")
        }
        AppKey::Char('n')
            if state.overlay.is_none() && matches!(state.route, Route::Home(HomeMode::Switch)) =>
        {
            notes::open(state)
        }
        AppKey::Char('a')
            if matches!(state.route, Route::Home(HomeMode::Closeup)) && !state.has_pane_tab =>
        {
            submit_empty_closeup_shortcut(state, "agent")
        }
        AppKey::Char('t')
            if matches!(state.route, Route::Home(HomeMode::Closeup)) && !state.has_pane_tab =>
        {
            submit_empty_closeup_shortcut(state, "terminal")
        }
        AppKey::Enter
            if matches!(state.route, Route::Home(HomeMode::Closeup)) && !state.has_pane_tab =>
        {
            state.overlay = Some(Overlay::Closeup);
            state.closeup_action_forced = false;
            Vec::new()
        }
        AppKey::Enter | AppKey::Char('t') => activate_selected(state),
        AppKey::CtrlN
        | AppKey::CtrlP
        | AppKey::CtrlX
        | AppKey::Escape
        | AppKey::Tab
        | AppKey::BackTab
        | AppKey::Left
        | AppKey::Right
        | AppKey::Backspace
        | AppKey::Delete
        | AppKey::Paste(_)
        | AppKey::Home
        | AppKey::End
        | AppKey::SelectLeft
        | AppKey::SelectRight
        | AppKey::SelectHome
        | AppKey::SelectEnd
        | AppKey::Char(_)
        | AppKey::CtrlC
        | AppKey::CtrlQ
        | AppKey::OpenQuitConfirmation
        | AppKey::ToggleDirectorDrawer
        | AppKey::ToggleRootTerminalDrawer
        | AppKey::ToggleRootTerminalFullHeight
        | AppKey::OpenRootTerminal
        | AppKey::OpenDirectorNew
        | AppKey::OpenDirectorOrganization
        | AppKey::OpenDirectorConsole
        | AppKey::DirectorBack
        | AppKey::OpenNotes
        | AppKey::OpenEnvironment
        | AppKey::SelectNoteSection(_)
        | AppKey::SetNoteDraft(_)
        | AppKey::CommitNoteDraft
        | AppKey::ToggleTodo(_)
        | AppKey::SaveNotes
        | AppKey::SaveEnvironment
        | AppKey::ToggleRoleScope
        | AppKey::SaveRoles
        | AppKey::DecisionPrevious
        | AppKey::DecisionNext
        | AppKey::PageUp
        | AppKey::PageDown
        | AppKey::SetDecisionFreeform(_)
        | AppKey::SubmitDecision => Vec::new(),
    }
}

/// Toggle Director while the Shell owns input. An already-open Director closes
/// without taking focus from the Shell, mirroring the Shell toggle inside
/// Director; a closed one opens and takes focus.
fn toggle_director_from_root_terminal(state: &mut AppState) {
    reset_director_new(state);
    if state.director_drawer_open {
        state.director_drawer_open = false;
        return;
    }
    state.root_terminal_full_height = false;
    state.director_drawer_open = true;
    state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Director);
}

fn update_root_terminal_drawer_key(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    match key {
        AppKey::ToggleRootTerminalDrawer => {
            state.root_terminal_drawer_open = false;
            state.root_terminal_full_height = false;
            state.workspace_drawer_focus = state
                .director_drawer_open
                .then_some(WorkspaceDrawerFocus::Director);
            Vec::new()
        }
        AppKey::ToggleRootTerminalFullHeight => {
            state.root_terminal_full_height = !state.root_terminal_full_height;
            Vec::new()
        }
        AppKey::ToggleDirectorDrawer => {
            toggle_director_from_root_terminal(state);
            Vec::new()
        }
        AppKey::OpenDirectorNew => {
            state.root_terminal_full_height = false;
            state.director_drawer_open = true;
            state.workspace_drawer_focus = Some(WorkspaceDrawerFocus::Director);
            open_director_new(state);
            Vec::new()
        }
        AppKey::OpenRootTerminal => vec![Effect::OpenTerminal {
            target: Target::Root(state.workspace),
            operation_id: OperationId::new(),
            arguments: "new".to_owned(),
        }],
        // The root shell owns ordinary input, including Escape. All other Home
        // mutations remain inert while the drawer is frontmost.
        AppKey::CtrlN
        | AppKey::CtrlP
        | AppKey::PreviousSession
        | AppKey::NextSession
        | AppKey::Escape
        | AppKey::Tab
        | AppKey::BackTab
        | AppKey::Left
        | AppKey::Right
        | AppKey::Backspace
        | AppKey::Delete
        | AppKey::Paste(_)
        | AppKey::Home
        | AppKey::End
        | AppKey::SelectLeft
        | AppKey::SelectRight
        | AppKey::SelectHome
        | AppKey::SelectEnd
        | AppKey::Char(_)
        | AppKey::CtrlA
        | AppKey::CtrlO
        | AppKey::CtrlC
        | AppKey::CtrlQ
        | AppKey::CtrlX
        | AppKey::OpenQuitConfirmation
        | AppKey::OpenOverview
        | AppKey::OpenDirectorOrganization
        | AppKey::OpenDirectorConsole
        | AppKey::DirectorBack
        | AppKey::OpenCloseupOverlay
        | AppKey::OpenNotes
        | AppKey::OpenEnvironment
        | AppKey::OpenGarden
        | AppKey::OpenPrs
        | AppKey::OpenPullRequest(_)
        | AppKey::OpenPreview
        | AppKey::OpenDiff
        | AppKey::OpenArtifacts
        | AppKey::OpenDecisions
        | AppKey::OpenDecision(_)
        | AppKey::DecisionPrevious
        | AppKey::DecisionNext
        | AppKey::PageUp
        | AppKey::PageDown
        | AppKey::SetDecisionFreeform(_)
        | AppKey::SubmitDecision
        | AppKey::SelectNoteSection(_)
        | AppKey::SetNoteDraft(_)
        | AppKey::CommitNoteDraft
        | AppKey::ToggleTodo(_)
        | AppKey::SaveNotes
        | AppKey::SaveEnvironment
        | AppKey::ToggleRoleScope
        | AppKey::SaveRoles
        | AppKey::SubmitOverview(_)
        | AppKey::SubmitCloseup(_)
        | AppKey::Enter
        | AppKey::Up
        | AppKey::Down => Vec::new(),
    }
}

/// Request confirmation before force-removing Switch's selected session.
///
/// Ctrl-X discards an uncommitted worktree and an unmerged branch for the exact
/// selected identity, so it opens [`Overlay::ForceRemoveConfirmation`] with the
/// safe `[ no ]` choice selected by default. Confirmation commits the exact
/// `SessionId` and re-checks eligibility before dispatching.
fn remove_selected_session(state: &mut AppState) -> Vec<Effect> {
    let Selection::Target(Target::Session(session)) = state.selected else {
        return Vec::new();
    };
    if session_eligible_for_force_remove(state, session, false).is_none() {
        return Vec::new();
    }
    state.force_remove_confirmation = Some((session, false));
    state.force_remove_requires_failed_delete = false;
    state.overlay = Some(Overlay::ForceRemoveConfirmation);
    Vec::new()
}

fn update_editor_key(state: &mut AppState, key: &AppKey) -> Option<Vec<Effect>> {
    let environment_open = state.overlay == Some(Overlay::Environment);
    if let Some(effects) = update_environment_source_key(state, key, environment_open) {
        return Some(effects);
    }
    match key {
        AppKey::OpenNotes => Some(notes::open(state)),
        AppKey::OpenEnvironment => Some(open_environment_source(state, EnvScope::Workspace)),
        AppKey::SelectNoteSection(_)
        | AppKey::SetNoteDraft(_)
        | AppKey::CommitNoteDraft
        | AppKey::ToggleTodo(_)
        | AppKey::SaveNotes => Some(notes::key(state, key)),
        _ => None,
    }
}

fn update_environment_source_key(
    state: &mut AppState,
    key: &AppKey,
    environment_open: bool,
) -> Option<Vec<Effect>> {
    if !environment_source_is_open(state, environment_open) {
        return None;
    }
    match key {
        AppKey::Tab | AppKey::BackTab => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.toggle_save_focus();
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Enter => Some(enter_environment_source(state, environment_open)),
        AppKey::Char(character) => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.insert(&character.to_string());
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Backspace => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.backspace();
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Delete => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.delete_forward();
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Home | AppKey::CtrlA => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.move_edge(false);
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::End => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.move_edge(true);
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Left | AppKey::Right => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.move_cursor(matches!(key, AppKey::Right));
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Up | AppKey::Down => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.move_vertical(matches!(key, AppKey::Down));
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::Paste(text) => {
            if let Some(editor) = editable_environment(state, environment_open) {
                editor.source.paste(text);
                editor.error = None;
            }
            Some(Vec::new())
        }
        AppKey::SaveEnvironment | AppKey::SaveRoles => {
            Some(save_environment_source(state, environment_open))
        }
        // The open editor owns other keys too. Falling through to OpenNotes
        // (Ctrl-O s) or OpenEnvironment would replace its draft.
        _ => Some(Vec::new()),
    }
}

fn environment_source_is_open(state: &AppState, environment_open: bool) -> bool {
    environment_open && state.environment_editor.as_ref().is_some()
}

fn enter_environment_source(state: &mut AppState, environment_open: bool) -> Vec<Effect> {
    let save_focused = state
        .environment_editor
        .as_ref()
        .is_some_and(EnvironmentEditor::is_save_focused);
    if save_focused {
        save_environment_source(state, environment_open)
    } else {
        if let Some(editor) = editable_environment(state, environment_open) {
            editor.source.newline();
            editor.error = None;
        }
        Vec::new()
    }
}

fn save_environment_source(state: &mut AppState, environment_open: bool) -> Vec<Effect> {
    let Some(editor) = editable_environment(state, environment_open) else {
        return Vec::new();
    };
    let bindings = match editor.source.parse() {
        Ok(bindings) => bindings,
        Err(message) => {
            editor.error = Some(SafeError {
                message: SafeMessage::new(message),
                error_id: "environment-invalid-source".to_owned(),
            });
            editor.source.focus_source();
            return Vec::new();
        }
    };
    editor.entries = bindings
        .into_iter()
        .map(|(name, value)| EnvironmentEntry { name, value })
        .collect();
    editor.saving = true;
    vec![Effect::SaveEnvironment {
        scope: editor.scope,
        entries: editor.entries.clone(),
    }]
}

/// The environment editor when it owns input and accepts edits.
fn editable_environment(
    state: &mut AppState,
    environment_open: bool,
) -> Option<&mut EnvironmentEditor> {
    state
        .environment_editor
        .as_mut()
        .filter(|editor| environment_open && editor.can_edit())
}

/// The scope named by the `env` command's argument. No argument edits this
/// workspace's own bindings — the common case — and `global` edits the bindings
/// every workspace inherits. Anything else is refused rather than guessed.
fn environment_scope(arguments: &str) -> Option<EnvScope> {
    match arguments.trim() {
        "" | "workspace" => Some(EnvScope::Workspace),
        "global" => Some(EnvScope::Global),
        _ => None,
    }
}

/// Open the Config-style environment source editor pinned to `scope`.
fn open_environment_source(state: &mut AppState, scope: EnvScope) -> Vec<Effect> {
    state.overlay = Some(Overlay::Environment);
    state.note_editor = None;
    state.environment_editor = Some(EnvironmentEditor::loading(scope));
    vec![Effect::LoadEnvironment { scope }]
}

fn open_workspace_artifacts(state: &mut AppState, arguments: &str) -> Vec<Effect> {
    let target = Target::Root(state.workspace);
    open_artifacts(state, target, arguments)
}

fn open_artifacts(state: &mut AppState, target: Target, arguments: &str) -> Vec<Effect> {
    let target = match arguments.trim() {
        "" => target,
        "all" => Target::Root(state.workspace),
        _ => {
            state.notice = Some(Notice::new("usage: artifact [all]"));
            return Vec::new();
        }
    };
    let filter = match target {
        Target::Root(_) => PreviewFileFilter::AllArtifacts,
        Target::Session(_) => PreviewFileFilter::Artifacts,
    };
    let mut overlay = PreviewOverlay::loading(target, Vec::new());
    overlay.file_filter = filter;
    let request_id = overlay.request_id();
    state.closeup_action_forced = false;
    state.overlay = Some(Overlay::Preview);
    state.preview_overlay = Some(overlay);
    state.pr_overlay = None;
    state.notice = None;
    vec![Effect::LoadPreview {
        target,
        request_id,
        path: None,
        filter,
    }]
}

fn open_artifact_path(state: &mut AppState, target: Target, path: String) -> Vec<Effect> {
    let available = match target {
        Target::Root(workspace) => workspace == state.workspace,
        Target::Session(session) => {
            state.sessions.contains(&session)
                && state
                    .session_lifecycles
                    .get(&session)
                    .is_none_or(|projection| projection.lifecycle.capabilities().can_use)
        }
    };
    if !available {
        return Vec::new();
    }
    let mut overlay = PreviewOverlay::loading(target, Vec::new());
    overlay.file_filter = match target {
        Target::Root(_) => PreviewFileFilter::AllArtifacts,
        Target::Session(_) => PreviewFileFilter::Artifacts,
    };
    // Direct opens already have their only row and never request a listing.
    overlay.set_files(vec![path], Vec::new());
    overlay.loading = false;
    state.closeup_action_forced = false;
    state.overlay = Some(Overlay::Preview);
    state.preview_overlay = Some(overlay);
    state.pr_overlay = None;
    state.notice = None;
    preview::update_preview_overlay(state, &AppKey::Enter)
}

fn open_preview(state: &mut AppState) -> Vec<Effect> {
    let Some(target) = state.file_preview_target() else {
        return Vec::new();
    };
    state.overlay = Some(Overlay::Preview);
    let overlay = PreviewOverlay::loading(target, state.preview_recent_of(target));
    let request_id = overlay.request_id();
    state.preview_overlay = Some(overlay);
    state.pr_overlay = None;
    vec![Effect::LoadPreview {
        target,
        request_id,
        path: None,
        filter: PreviewFileFilter::All,
    }]
}

fn open_diff(state: &mut AppState) -> Vec<Effect> {
    let target = state
        .file_preview_target()
        .unwrap_or(Target::Root(state.workspace));
    open_diff_for_target(state, target, DiffMode::WorkingTree)
}

fn open_diff_for_target(state: &mut AppState, target: Target, mode: DiffMode) -> Vec<Effect> {
    let overlay = DiffOverlay::loading(target, mode);
    let request_id = overlay.request_id();
    state.closeup_action_forced = false;
    state.overlay = Some(Overlay::Diff);
    state.diff_overlay = Some(overlay);
    state.pr_overlay = None;
    state.notice = None;
    vec![Effect::LoadDiff {
        target,
        request_id,
        mode,
    }]
}

fn submit_diff_command(state: &mut AppState, target: Target, arguments: &str) -> Vec<Effect> {
    match DiffMode::parse_arguments(arguments) {
        Ok(mode) => open_diff_for_target(state, target, mode),
        Err(message) => {
            state.notice = Some(Notice::new(message));
            Vec::new()
        }
    }
}

fn submit_overview(state: &mut AppState, input: &str) -> Vec<Effect> {
    if state.overlay != Some(Overlay::Overview) {
        return Vec::new();
    }
    match overview::interpret(input) {
        Ok(overview::Command::Artifacts { arguments }) => {
            open_workspace_artifacts(state, &arguments)
        }
        Ok(overview::Command::Config { arguments }) => submit_overview_config(state, arguments),
        Ok(overview::Command::Daemon { arguments }) => {
            if arguments.trim().is_empty() {
                state.overlay = Some(Overlay::Daemon);
                state.daemon_control = DaemonControlState::default();
                state.notice = None;
            } else {
                state.notice = Some(Notice::new("daemon takes no arguments (usage: daemon)"));
            }
            Vec::new()
        }
        Ok(overview::Command::Diff { arguments }) => {
            submit_diff_command(state, Target::Root(state.workspace), &arguments)
        }
        Ok(overview::Command::Clean { arguments }) => {
            if overview::parse_clean(&arguments).is_err() {
                state.notice = Some(Notice::new(
                    "invalid clean arguments (usage: clean [--apply [--force]])",
                ));
                Vec::new()
            } else {
                state.overlay = None;
                state.notice = Some(Notice::new("Inspecting orphan session resources"));
                vec![Effect::WorkspaceCommand {
                    workspace: state.workspace,
                    command: overview::Command::Clean { arguments },
                }]
            }
        }
        Ok(overview::Command::Garden { arguments }) => {
            if arguments.trim().is_empty() {
                if state.garden_available {
                    state.garden_pointer = None;
                    state.overlay = Some(Overlay::Garden);
                    state.notice = None;
                } else {
                    state.overlay = None;
                    state.notice = Some(Notice::new(
                        "Garden needs a terminal at least 64 columns wide and 14 rows tall",
                    ));
                }
            } else {
                state.notice = Some(Notice::new("garden takes no arguments (usage: garden)"));
            }
            Vec::new()
        }
        Ok(overview::Command::Env { arguments }) => {
            if let Some(scope) = environment_scope(&arguments) {
                open_environment_source(state, scope)
            } else {
                state.notice = Some(Notice::new(
                    "env takes an optional scope (usage: env [workspace|global])",
                ));
                Vec::new()
            }
        }
        Ok(overview::Command::Restore { arguments }) => {
            restore_plan::open_restore_plan(state, &arguments)
        }
        Ok(overview::Command::Roles { arguments }) => {
            let scope = match arguments.trim() {
                "" | "workspace" => Some(RoleEditorScope::Workspace),
                "global" => Some(RoleEditorScope::Global),
                _ => None,
            };
            if let Some(scope) = scope {
                state.overlay = Some(Overlay::Roles);
                state.role_editor = Some(RoleEditor::loading(scope));
                vec![Effect::LoadRoles { scope }]
            } else {
                state.notice = Some(Notice::new(
                    "roles takes an optional scope (usage: roles [workspace|global])",
                ));
                Vec::new()
            }
        }
        Ok(overview::Command::Session { arguments }) => submit_overview_session(state, &arguments),
        Err(error) => {
            state.notice = Some(Notice::new(error.to_string()));
            Vec::new()
        }
    }
}

fn submit_overview_config(state: &mut AppState, arguments: String) -> Vec<Effect> {
    if arguments.trim().is_empty() {
        state.overlay = None;
        state.notice = None;
        vec![Effect::WorkspaceCommand {
            workspace: state.workspace,
            command: overview::Command::Config { arguments },
        }]
    } else {
        state.notice = Some(Notice::new("config takes no arguments (usage: config)"));
        Vec::new()
    }
}

fn submit_overview_session(state: &mut AppState, arguments: &str) -> Vec<Effect> {
    let command = match overview::parse_session(arguments) {
        Ok(command) => command,
        Err(message) => {
            state.notice = Some(Notice::new(message));
            return Vec::new();
        }
    };
    match command {
        overview::SessionCommand::Create {
            name,
            role_id,
            base_ref,
            github_source,
        } => {
            state.overlay = None;
            request_create_session(
                state,
                SessionCreateIntent {
                    name,
                    base_ref,
                    profile: None,
                    model: None,
                    role_id,
                    github_source,
                },
            )
        }
        overview::SessionCommand::Overview => session_overview::open(state),
        overview::SessionCommand::List => {
            state.overlay = None;
            state.notice = Some(Notice::new("Refreshing sessions"));
            vec![Effect::RefreshSessions {
                workspace: state.workspace,
            }]
        }
        overview::SessionCommand::Cleanup => {
            let candidates = cleanup_candidates(state);
            state.overlay = Some(Overlay::CleanupQueue);
            state.remove_queue = None;
            state.cleanup_queue = Some(CleanupQueueState::new(candidates));
            state.notice = None;
            vec![Effect::SyncPullRequestTargets {
                sessions: state.sessions.clone(),
            }]
        }
        overview::SessionCommand::Resume { name } => {
            state.overlay = None;
            let Some(session) = find_session_by_name(state, &name) else {
                return Vec::new();
            };
            state.notice = Some(Notice::new("Resuming provider conversation"));
            vec![Effect::ResumeAgent {
                workspace: state.workspace,
                session,
                operation_id: OperationId::new(),
            }]
        }
        overview::SessionCommand::Sleep { name } => {
            state.overlay = None;
            let Some(session) = find_session_by_name(state, &name) else {
                return Vec::new();
            };
            if !state.session_can_use(session) {
                state.notice = Some(Notice::new("session is not available"));
                return Vec::new();
            }
            state.notice = Some(Notice::new("Putting idle Agent to sleep"));
            vec![Effect::SleepSession {
                workspace: state.workspace,
                session,
            }]
        }
        overview::SessionCommand::SleepAll => {
            state.overlay = None;
            state.notice = Some(Notice::new("Putting idle Agents to sleep"));
            vec![Effect::SleepAllSessions {
                workspace: state.workspace,
            }]
        }
        overview::SessionCommand::KeepAlive { name, keep_alive } => {
            submit_overview_session_keep_alive(state, &name, keep_alive)
        }
        overview::SessionCommand::Cache { apply, status } => {
            submit_overview_session_cache(state, apply, status)
        }
        overview::SessionCommand::SelectRemove { force } => open_remove_selector(state, force),
        overview::SessionCommand::Remove {
            name,
            force,
            force_delete_branch,
            purge_orphan,
        } => remove_named_session(state, &name, force, force_delete_branch, purge_orphan),
    }
}

fn find_session_by_name(state: &mut AppState, name: &str) -> Option<SessionId> {
    let Some(session) = state
        .session_names
        .iter()
        .position(|candidate| candidate == name)
        .and_then(|index| state.sessions.get(index).copied())
    else {
        state.notice = Some(Notice::new("session was not found"));
        return None;
    };
    Some(session)
}

fn submit_overview_session_keep_alive(
    state: &mut AppState,
    name: &str,
    keep_alive: bool,
) -> Vec<Effect> {
    state.overlay = None;
    let Some(session) = find_session_by_name(state, name) else {
        return Vec::new();
    };
    if !state.session_can_use(session) {
        state.notice = Some(Notice::new("session is not available"));
        return Vec::new();
    }
    state.notice = Some(Notice::new(if keep_alive {
        "Enabling session keep-alive"
    } else {
        "Disabling session keep-alive"
    }));
    vec![Effect::SetSessionKeepAlive {
        workspace: state.workspace,
        session,
        keep_alive,
    }]
}

fn submit_overview_session_cache(state: &mut AppState, apply: bool, status: bool) -> Vec<Effect> {
    state.overlay = None;
    state.notice = Some(Notice::new(if apply {
        "Running session cache cleanup"
    } else if status {
        "Checking session cache cleanup status"
    } else {
        "Previewing session cache cleanup"
    }));
    vec![Effect::RunSessionCache {
        workspace: state.workspace,
        apply,
        status,
    }]
}

fn open_remove_selector(state: &mut AppState, force: bool) -> Vec<Effect> {
    let candidates = remove_candidates(state);
    let cursor = match state.selected {
        Selection::Target(Target::Session(selected)) => candidates
            .iter()
            .position(|candidate| *candidate == selected)
            .unwrap_or_default(),
        Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => 0,
    };
    state.overlay = Some(Overlay::RemoveSessions);
    state.cleanup_queue = None;
    state.remove_queue = Some(RemoveQueueState::new(candidates, cursor, force));
    state.notice = None;
    Vec::new()
}

fn remove_named_session(
    state: &mut AppState,
    name: &str,
    force: bool,
    force_delete_branch: bool,
    purge_orphan: bool,
) -> Vec<Effect> {
    let session = state
        .session_names
        .iter()
        .position(|candidate| candidate == name)
        .and_then(|index| state.sessions.get(index).copied());
    let Some(session) = session else {
        state.notice = Some(Notice::new("session was not found"));
        return Vec::new();
    };
    if !state.session_can_remove(session) {
        state.notice = Some(Notice::new("session cannot be removed"));
        return Vec::new();
    }
    state.overlay = None;
    state.remove_queue = None;
    state.notice = Some(Notice::new("Removing session"));
    vec![Effect::RemoveSession {
        workspace: state.workspace,
        session,
        force,
        force_delete_branch,
        purge_orphan,
    }]
}

fn submit_closeup(state: &mut AppState, input: &str) -> Vec<Effect> {
    if state.overlay != Some(Overlay::Closeup) {
        return Vec::new();
    }
    let Some(active_session) = state
        .active
        .filter(|session| state.sessions.contains(session) && state.session_can_use(*session))
    else {
        // Managed-session Closeup has no workspace-root fallback. A stale modal
        // is dismissed without emitting terminal/Agent/diff effects.
        state.overlay = None;
        state.route = Route::Home(HomeMode::Switch);
        state.closeup_action_forced = false;
        return Vec::new();
    };
    let active_target = Target::Session(active_session);
    let command = match closeup::interpret(input) {
        Ok(command) => command,
        Err(error) => {
            state.notice = Some(Notice::new(error.to_string()));
            return Vec::new();
        }
    };
    let command_name = command.name();
    // Which CLI an accepted `agent` resolved to, so the confirmation names the
    // selection (including when it came from the configured default).
    let mut selection = None;
    let effect = match command {
        closeup::Command::Terminal { arguments } => match terminal_arguments(&arguments) {
            Ok(arguments) if arguments == "new" => Some(Effect::OpenExternalTerminal {
                target: active_target,
            }),
            Ok(arguments) => Some(Effect::OpenTerminal {
                target: active_target,
                operation_id: OperationId::new(),
                arguments,
            }),
            Err(error) => {
                state.notice = Some(error);
                None
            }
        },
        // `agent [-m <cli>[:<model>]]` selects one installed CLI and optional
        // workspace-configured model; an omitted `-m` uses the configured
        // default. A workspace-root Agent (`Target::Root`) runs in the trusted
        // repository root; a session Agent runs in that session's worktree.
        closeup::Command::Agent { arguments } => {
            match agent_command::parse_with_models(
                &arguments,
                state.default_model,
                state.available_models,
                &state.configured_agent_models,
            ) {
                Ok(request) => {
                    selection = Some(request.notice_label());
                    Some(Effect::LaunchAgent {
                        workspace: state.workspace,
                        session: Some(active_session),
                        operation_id: OperationId::new(),
                        profile: Some(profile_for(request.model)),
                        model: request.runtime_model,
                    })
                }
                Err(error) => {
                    state.notice = Some(Notice::new(error));
                    None
                }
            }
        }
        closeup::Command::Close { arguments } => {
            if let Some(force) = parse_close_force(&arguments) {
                // One meaning of "force" across every TUI removal: `-f` drops a
                // dirty worktree *and* an unmerged branch, exactly like Switch's
                // `Ctrl-X`.
                Some(Effect::RemoveSession {
                    workspace: state.workspace,
                    session: active_session,
                    force,
                    force_delete_branch: force,
                    purge_orphan: false,
                })
            } else {
                state.notice = Some(Notice::new("invalid close arguments"));
                None
            }
        }
        closeup::Command::Artifacts { arguments } => {
            return open_artifacts(state, active_target, &arguments);
        }
        closeup::Command::Diff { arguments } => {
            return submit_diff_command(state, active_target, &arguments);
        }
        // `env` owns the workspace-scoped editor rather than a per-session effect,
        // so it opens the editor and returns before the shared dismiss/notice tail.
        closeup::Command::Env { arguments } => return submit_closeup_env(state, &arguments),
    };
    if effect.is_some() {
        dismiss_closeup_action_modal(state);
        state.notice = Some(Notice::new(match selection {
            Some(selection) => format!("Requested {command_name} {selection}"),
            None => format!("Requested {command_name}"),
        }));
    }
    effect.into_iter().collect()
}

/// Dispatch one primary action from an empty Closeup without making the action
/// modal its default surface. The existing command boundary remains the single
/// owner of validation, notices, and effect construction.
fn submit_empty_closeup_shortcut(state: &mut AppState, input: &str) -> Vec<Effect> {
    state.overlay = Some(Overlay::Closeup);
    state.closeup_action_forced = false;
    submit_closeup(state, input)
}

/// Normalize the two supported terminal forms at the controller boundary.
/// Empty input is intentionally `open`: it reuses an exact daemon-owned
/// terminal when one exists and launches only when inventory is empty.
fn terminal_arguments(arguments: &str) -> Result<String, Notice> {
    match arguments.trim() {
        "" | "open" => Ok("open".to_owned()),
        "new" => Ok("new".to_owned()),
        _ => Err(Notice::new("terminal accepts only `open` or `new`")),
    }
}

fn parse_close_force(arguments: &str) -> Option<bool> {
    crate::usecase::session_remove::parse(arguments)
        .ok()
        .filter(|request| request.target.is_none())
        .map(|request| request.force)
}

/// Open the environment editor from Closeup, reusing the Overview `env` grammar.
/// The editor is workspace-scoped, so a Closeup launch edits the same bindings as
/// Overview rather than any session-specific environment.
fn submit_closeup_env(state: &mut AppState, arguments: &str) -> Vec<Effect> {
    if arguments.trim().is_empty() {
        open_environment_source(state, EnvScope::Workspace)
    } else {
        state.notice = Some(Notice::new("env takes no arguments (usage: env)"));
        Vec::new()
    }
}

/// Maximum elapsed time between presses on one stable session identity.
const SIDEBAR_DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// Resolve a Home sidebar press and apply it. An open overlay (a modal or the
/// inline create form) owns the pointer, so a background click is inert and
/// invalidates any earlier first press. Root, `+ new session`, and misses retain
/// their single-click selection behavior but cannot become double clicks.
fn update_pointer(
    state: &mut AppState,
    target: Option<SidebarPointerTarget>,
    at: std::time::Duration,
) -> Vec<Effect> {
    if state.overlay.is_some() || state.workspace_drawer_open() {
        state.pending_session_click = None;
        return Vec::new();
    }
    let Some(target) = target else {
        state.pending_session_click = None;
        return Vec::new();
    };
    let session = match target {
        SidebarPointerTarget::Row(Selection::Target(Target::Session(session)))
        | SidebarPointerTarget::PullRequests(session)
        | SidebarPointerTarget::Artifacts(session) => Some(session),
        SidebarPointerTarget::Row(_) => None,
    };
    if session.is_some_and(|session| !state.sessions.contains(&session)) {
        state.pending_session_click = None;
        return Vec::new();
    }
    // A real press supersedes background auto-focus just like a keystroke.
    state.ctrl_c_grace = false;
    state.interaction_count = state.interaction_count.saturating_add(1);
    let selection = match target {
        SidebarPointerTarget::PullRequests(session) => {
            state.pending_session_click = None;
            return pull_requests::open_for(state, Target::Session(session));
        }
        SidebarPointerTarget::Artifacts(session) => {
            state.pending_session_click = None;
            return if state.session_can_use(session) {
                open_artifacts(state, Target::Session(session), "")
            } else {
                Vec::new()
            };
        }
        SidebarPointerTarget::Row(selection) => selection,
    };
    state.select_row(selection);
    let Selection::Target(Target::Session(session)) = selection else {
        state.pending_session_click = None;
        return Vec::new();
    };
    let doubled = state
        .pending_session_click
        .is_some_and(|(previous, previous_at)| {
            previous == session
                && at
                    .checked_sub(previous_at)
                    .is_some_and(|elapsed| elapsed <= SIDEBAR_DOUBLE_CLICK)
        });
    if doubled {
        // Consume both presses so a third press starts a fresh pair.
        state.pending_session_click = None;
        activate_selected(state)
    } else {
        state.pending_session_click = Some((session, at));
        Vec::new()
    }
}

/// Open the Garden once Home has been idle for [`GARDEN_IDLE_THRESHOLD`].
///
/// The duration is injected (see [`AppEvent::IdleElapsed`]), so this reducer
/// stays a pure comparison and needs no clock to test.
fn update_idle(state: &mut AppState, elapsed: std::time::Duration) -> Vec<Effect> {
    if elapsed >= GARDEN_IDLE_THRESHOLD && garden_may_auto_open(state) {
        state.garden_pointer = None;
        state.overlay = Some(Overlay::Garden);
    }
    Vec::new()
}

/// Whether an idle Home may be covered by the screen saver.
///
/// Any open overlay keeps the garden away: that is what protects a confirmation
/// dialog, an unsent form draft, and the read-only surfaces alike, without this
/// predicate having to enumerate them. The Director drawer is excluded for the
/// same reason. Everything left — ordinary Switch, and a Closeup with no overlay
/// in front of it, live terminal included — is eligible, and the daemon-owned
/// processes behind it keep running.
///
/// Terminal size is *not* checked here. The minimum the garden needs is a
/// renderer layout fact owned by presentation, which suppresses the event
/// entirely on a terminal too small to draw a garden (`presentation::views::
/// workspace::garden_fits`).
fn garden_may_auto_open(state: &AppState) -> bool {
    state.garden_available && state.overlay.is_none() && !state.workspace_drawer_open()
}

/// Reduce a click the presentation layer already resolved against the garden's
/// own hitboxes.
///
/// List scrolling keeps the Garden open. Other clicks close it; a target also
/// activates its session. A session that
/// disappeared from the snapshot between the frame and the press is a stale
/// target, so it closes the garden and does nothing else.
fn update_garden_click(state: &mut AppState, click: GardenClick) -> Vec<Effect> {
    if state.overlay != Some(Overlay::Garden) {
        return Vec::new();
    }
    if let GardenClick::Scroll { offset } = click {
        state.garden_sidebar_scroll = offset;
        return Vec::new();
    }
    state.overlay = None;
    state.garden_sidebar_scroll = 0;
    let GardenClick::Visit {
        workspace, session, ..
    } = click
    else {
        return Vec::new();
    };
    if workspace != state.workspace {
        return Vec::new();
    }
    visit_session(state, session)
}

fn visit_session(state: &mut AppState, session: SessionId) -> Vec<Effect> {
    focus_session(state, session);
    let selection = Selection::Target(Target::Session(session));
    if state.selected != selection {
        return Vec::new();
    }
    // The same activation the sidebar performs, including its refusal to attach
    // an unusable checkout. The garden adds no target semantics of its own.
    activate_selected(state)
}

fn focus_session(state: &mut AppState, session: SessionId) -> Vec<Effect> {
    state.select_row(Selection::Target(Target::Session(session)));
    Vec::new()
}

fn activate_selected(state: &mut AppState) -> Vec<Effect> {
    match state.selected {
        Selection::Target(Target::Session(session))
            if state
                .session_lifecycles
                .get(&session)
                .is_some_and(|projection| {
                    projection.lifecycle == SessionLifecycle::Failed
                        && projection.failure_stage == Some(FailureStage::Delete)
                }) =>
        {
            state.force_remove_confirmation = Some((session, false));
            state.force_remove_requires_failed_delete = true;
            state.overlay = Some(Overlay::ForceRemoveConfirmation);
            Vec::new()
        }
        // A Failed row is not a usable checkout (`can_use=false`): it stays
        // selected so it can be removed, but activation does not attach it or open
        // its Closeup terminal surface. Usable targets and the workspace root are
        // unaffected.
        Selection::Target(Target::Session(session)) if !state.session_can_use(session) => {
            Vec::new()
        }
        Selection::Target(Target::Session(session)) if state.sessions.contains(&session) => {
            state.active = Some(session);
            state.route = Route::Home(HomeMode::Closeup);
            state.closeup_action_forced = false;
            state.overlay = None;
            state.create_session = None;
            state.rename_session = None;
            state.note_editor = None;
            state.environment_editor = None;
            state.role_editor = None;
            if let Some(overlay) = state.decision_overlay.as_mut() {
                overlay.editor = None;
                overlay.requested = overlay.requested.or(overlay.exact);
            }
            state.force_remove_confirmation = None;
            state.force_remove_requires_failed_delete = false;
            Vec::new()
        }
        // Root and stale session selections are not Home rows and cannot open a
        // managed Closeup.
        Selection::Idle | Selection::Target(Target::Root(_) | Target::Session(_)) => Vec::new(),
        Selection::NewSession => open_create_session(state),
    }
}

fn open_create_session(state: &mut AppState) -> Vec<Effect> {
    // Ctrl-A opens this persistent sidebar action directly, so keep the visual
    // cursor and the inline form on the same `+ new session` row. The active
    // target remains unchanged.
    state.selected = Selection::NewSession;
    state.create_session = Some(CreateSessionForm::with_catalogs(
        state.session_names.clone(),
        &state.role_catalog,
        &state.branch_catalog,
    ));
    state.overlay = Some(Overlay::CreateSession);
    Vec::new()
}

fn update_create_session_form(state: &mut AppState, key: &AppKey) -> Vec<Effect> {
    let Some(form) = state.create_session.as_mut() else {
        state.overlay = None;
        return Vec::new();
    };
    match key {
        AppKey::Escape => {
            state.create_session = None;
            state.overlay = None;
            Vec::new()
        }
        AppKey::Backspace => {
            form.backspace();
            Vec::new()
        }
        AppKey::Paste(text) => {
            form.paste(text);
            Vec::new()
        }
        AppKey::Up => {
            form.move_branch(true);
            Vec::new()
        }
        AppKey::Down => {
            form.move_branch(false);
            Vec::new()
        }
        AppKey::Tab => {
            form.move_role(false);
            Vec::new()
        }
        AppKey::BackTab => {
            form.move_role(true);
            Vec::new()
        }
        AppKey::Char(character) if !character.is_control() => {
            form.push(*character);
            Vec::new()
        }
        AppKey::Enter => match form.request() {
            Ok(intent) => {
                state.create_session = None;
                state.overlay = None;
                request_create_session(state, intent)
            }
            Err(error) => {
                form.error = Some(error);
                Vec::new()
            }
        },
        // Ctrl-A/Home/Tab and unsupported keys must never retrigger create or edit
        // a removed field while this name-only form owns input.
        _ => Vec::new(),
    }
}

fn request_create_session(state: &mut AppState, intent: SessionCreateIntent) -> Vec<Effect> {
    let token = PendingToken(state.next_pending_token);
    state.next_pending_token += 1;
    let operation_id = OperationId::new();
    state.pending.push(PendingOperation {
        token,
        kind: PendingKind::CreateSession,
        operation_id,
        interaction_at_accept: state.interaction_count,
    });
    vec![Effect::CreateSession {
        workspace: state.workspace,
        token,
        operation_id,
        intent,
    }]
}

#[cfg(test)]
mod tests;
