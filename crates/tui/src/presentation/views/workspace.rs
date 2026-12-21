//! Workspace 画面（ホーム）。
//!
//! workspace を開いている間の主画面。全幅の **header** の下を 2 ペインに割る:
//!
//! - 左ペイン **session menu** — セッション一覧（session）・作成 action・キー操作の footer。
//! - 右ペイン **closeup** — フォーカス中セッションの header・タブ切替の tabmenu・content・footer。
//!
//! 状態 [`Workspace`] は core の workspace と永続化済み [`WorkspaceState`] から構築する、端末 IO を
//! 持たない純粋な値である。[`render`] が 1 フレーム分の行（ANSI 付き `Vec<String>`）に変換する。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::usecase::application::daemon_health::{
    DaemonHealth, DaemonHealthTracker, HealthLevel, HealthReason,
};
use chrono::{DateTime, Utc};
use usagi_core::domain::agent::{
    AgentInventory, AgentRuntimeInventoryState, ProviderResumeProjection, ProviderResumeReason,
};
use usagi_core::domain::pr_inventory::PrEntry;
use usagi_core::domain::pullrequest::{PrLink, PrState};
use usagi_core::domain::session::SessionRecord;
use usagi_core::domain::session_lifecycle::{
    AgentPhase, FailureStage, SessionLifecycle, SessionLifecycleProjection,
};
use usagi_core::domain::settings::IconMode;
use usagi_core::domain::workspace::Workspace as WorkspaceRecord;
use usagi_core::domain::workspace_state::WorkspaceState;
use usagi_core::infrastructure::ipc::{AgentConcurrency, BuildIdentity, DaemonMetrics};
use usagi_core::usecase::session_state::SessionStateCounts;

use crate::presentation::frame::TERMINAL_CURSOR_MARKER;
use crate::presentation::layouts::panes;
use crate::presentation::theme::{Color, Role, Style};
use crate::presentation::views::cleanup_modal::{self, CleanupEntry, CleanupModal};
use crate::presentation::views::closeup_modal::{self, CloseupModal};
use crate::presentation::views::daemon_modal;
use crate::presentation::views::decision_modal;
use crate::presentation::views::diff_modal;
use crate::presentation::views::director_drawer::{self, DIRECTOR_ICON, DirectorDrawerProjection};
use crate::presentation::views::overview_modal::{self, OverviewModal};
use crate::presentation::views::pr_modal::{self, PrModal};
use crate::presentation::views::preview_modal;
use crate::presentation::views::remove_modal::{self, RemoveEntry, RemoveModal};
use crate::presentation::views::restore_plan_modal::{
    self, RestorePlanModal, RestorePlanRow, RestoreRowStatus,
};
use crate::presentation::views::root_terminal_drawer::{
    self, ROOT_TERMINAL_ICON, RootTerminalDrawerProjection,
};
use crate::presentation::views::text_overlay::{self, OverlayDocument, TextOverlay};
use crate::presentation::widgets;
pub use crate::presentation::widgets::live_terminal::TerminalViewProjection;
use crate::usecase::application::controller::{
    AppState, CreateSessionForm, DiffOverlay, Feedback, GardenClick, HomeMode, Notice, Overlay,
    PrOverlay, PreviewOverlay, RestoreItemStatus, Selection, SessionOverviewOverlay,
    SessionRoleProjection, Target, TargetPhase,
};
use crate::usecase::application::interrupted_tab::InterruptedScreenHistory;
use crate::usecase::application::metrics::{ArtifactCount, GitDiff};
use crate::usecase::application::pane::{
    PaneKind, PaneRegistry, PaneSelection, PaneState, PaneTab,
};
use crate::usecase::application::runtime_identities_are_valid;
use crate::usecase::application::terminal_selection::TerminalPoint;
use usagi_core::domain::id::{
    AgentContinuationRef, AgentRuntimeId, SessionId, TerminalRef, WorkspaceId,
};

mod session_overview;
mod sidebar;
use sidebar::SidebarLayout;
pub use sidebar::sidebar_pointer_target;

/// 左ペイン（session menu）の希望表示幅。ここだけを変更して sidebar 幅を調整する。
const LEFT_WIDTH: usize = 36;
/// header・rule の 2 行を除いた本文（ペイン）領域の先頭からのオフセット。
const CHROME_ROWS: usize = 2;
// Keep the established sidebar dimensions stable. Rendering and pointer
// resolution both use SidebarLayout, including variable-height decorations.
const _: () = assert!(LEFT_WIDTH == crate::usecase::application::controller::SIDEBAR_LEFT_WIDTH);
const _: () = assert!(CHROME_ROWS == crate::usecase::application::controller::SIDEBAR_CHROME_ROWS);
/// session 1 行が占める行数（まとめ / 変更履歴 / Agent）。session の行数は Agent の
/// 有無で変えず、Agent の状態変化でも session 一覧の並びを安定させる。
const SESSION_ROW_LINES: usize = 3;
const _: () = assert!(
    SESSION_ROW_LINES == crate::usecase::application::controller::SIDEBAR_SESSION_ROW_LINES
);
/// Nerd Font glyphs used by Home's compact chrome.
const CPU_ICON: &str = "\u{f2db}";
const PEAK_RSS_LABEL: &str = "\u{f233} peak RSS";
const AGENT_ICON: &str = "\u{f085}";
const DECISION_NOTICE_ICON: &str = "\u{f0f3}";
const PR_ICON: &str = "\u{ea64}";
/// nf-md-package_variant: a box for generated artifacts.
const ARTIFACT_ICON: &str = "\u{f03d6}";
const SIDEBAR_ARTIFACTS_MIN_WIDTH: usize = 16;
const SESSION_CURSOR_ICON: &str = "\u{f0907}";
const SWITCH_ICON: &str = "\u{f0ec}";
const CLOSEUP_ICON: &str = "\u{f00e}";
const NOTE_ICON: &str = "\u{f249}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IconSet {
    cpu: &'static str,
    memory: &'static str,
    agents: &'static str,
    decision: &'static str,
    pull_request: &'static str,
    artifacts: &'static str,
    session_cursor: &'static str,
    note: &'static str,
}

const fn icon_set(mode: IconMode) -> IconSet {
    match mode {
        IconMode::NerdFont => IconSet {
            cpu: CPU_ICON,
            memory: PEAK_RSS_LABEL,
            agents: AGENT_ICON,
            decision: DECISION_NOTICE_ICON,
            pull_request: PR_ICON,
            artifacts: ARTIFACT_ICON,
            session_cursor: SESSION_CURSOR_ICON,
            note: NOTE_ICON,
        },
        IconMode::Text => IconSet {
            cpu: "CPU",
            memory: "peak RSS",
            agents: "Agents",
            decision: "!",
            pull_request: "PR",
            artifacts: "Artifacts",
            session_cursor: ">",
            note: "▤",
        },
    }
}
/// daemon が Agent concurrency を報告しない場合の表示。`0` と読み違えられない
/// 1 文字にするため em dash を使う。
const UNREPORTED: char = '—';
/// health indicator の警告記号。**Nerd Font ではなく** BMP の U+26A0 で、mascot の
/// speech bubble（[`abnormal_daemon_speech`]）と同じ語彙を使う。
const HEALTH_GLYPH: char = '\u{26a0}';
/// sidecar が始まるまでに mascot block が使う桁数（indent 1 + うさぎ 10 + 間隔 4）。
/// health badge はこれを引いた残りにだけ書き、狭幅では段階的に縮退する。
const SIDECAR_GUTTER: usize = 15;
const MEBIBYTE: u64 = 1_048_576;
const GIBIBYTE: u64 = 1_073_741_824;

/// Returns the PTY viewport that is visible inside the right-hand pane.
#[must_use]
pub fn terminal_viewport(raw_height: usize, raw_width: usize) -> (usize, usize) {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    let split = panes::split(width, LEFT_WIDTH);
    (
        // Header/tab chrome (3) plus the footer gap and footer (2) do not
        // display PTY cells. The PTY geometry must match the selectable output
        // viewport exactly, otherwise mouse rows drift as output scrolls.
        height.saturating_sub(CHROME_ROWS + 5).max(1),
        split.right.max(1),
    )
}

/// Home snapshot の session 表示情報。
///
/// `id` が selection / active と照合する唯一の identity である。`label` は表示専用で、
/// 同名・変更・並び替えがあっても target の同一性には使わない。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Independent display flags projected from daemon/workspace state.
pub struct ProjectedSession {
    /// Managed branch derived from the canonical record name, not its display label.
    pub branch: String,
    /// daemon / snapshot が与える stable session identity。
    pub id: SessionId,
    /// sidebar に表示する名前。
    pub label: String,
    /// sidebar に表示する起源などの補足。
    pub detail: String,
    /// daemon snapshot が与えた session の cwd。
    pub cwd: PathBuf,
    /// `last_active` がない旧 record では `created_at` を使う表示安全な更新時刻。
    pub last_modified: DateTime<Utc>,
    /// note scratchpad に表示できる内容があるか。icon の幅は常に予約する。
    pub has_notes: bool,
    /// Free-form session memo for the read-only Switch preview.
    pub memo: Option<String>,
    /// dismissed を除いた PR の件数。表示 glyph は global icon mode から決める。
    pub pr_count: usize,
    /// True while daemon-owned removal is pending.
    pub removing: bool,
    /// Safe interrupted/resume projection; provider-native IDs never enter the
    /// presentation model.
    pub agent_resume: Option<ProviderResumeProjection>,
    /// Daemon-authoritative lifecycle for this row. The sidebar derives per-row
    /// affordances from [`SessionLifecycle::capabilities`] (a `Failed` row is not
    /// attachable but is removable) and, for `Failed`, shows
    /// [`failure_summary`](Self::failure_summary).
    pub lifecycle: SessionLifecycle,
    /// Typed failure stage used for compact delete-failure recovery UI.
    pub failure_stage: Option<FailureStage>,
    /// Safe failure summary shown on a `Failed` row; `None` for other lifecycles.
    pub failure_summary: Option<String>,
    /// Safe display-only role ID from the daemon projection.
    pub role_id: Option<String>,
    /// Immediate organizational parent. `None` means a direct report to the
    /// Director (or a legacy session outside the role catalog).
    pub parent_session_id: Option<SessionId>,
    /// Number of visible session ancestors in the sidebar. Direct reports to the
    /// implicit Director use zero because the Director is not rendered there.
    pub organization_depth: usize,
    /// User-owned favorite marker; independent of lifecycle and role.
    pub favorite: bool,
    /// Daemon-authoritative keep-alive pin protecting idle Agents/terminals.
    pub keep_alive: bool,
}

/// Keep the common one-digit badge column stable even before a PR is detected.
const PR_RESERVE_WIDTH: usize = 3;

impl ProjectedSession {
    /// daemon snapshot record を、stable identity を保った sidebar projection へ変換する。
    #[must_use]
    pub fn from_record(id: SessionId, record: &SessionRecord) -> Self {
        Self {
            id,
            label: record.display_label().to_owned(),
            branch: format!("usagi/{}", record.name),
            detail: record.origin.as_str().to_owned(),
            cwd: record.root.clone(),
            last_modified: record.last_active_or_created(),
            has_notes: !record.notes.is_empty(),
            memo: record.notes.note.clone(),
            pr_count: PrLink::visible_count(&record.prs),
            removing: false,
            agent_resume: None,
            // Lifecycle is daemon-authoritative and joined by stable ID before
            // `project_sessions`; a record with no snapshot lifecycle
            // (e.g. the non-interactive Home fallback) defaults to `Available`,
            // the only state those legacy paths ever projected.
            lifecycle: SessionLifecycle::Available,
            failure_stage: None,
            failure_summary: None,
            role_id: None,
            parent_session_id: None,
            organization_depth: 0,
            favorite: false,
            keep_alive: false,
        }
    }
}

fn organization_label(session: &ProjectedSession) -> String {
    let mut prefix = String::new();
    if session.favorite {
        prefix.push_str("★ ");
    }
    if session.keep_alive {
        prefix.push_str("∞ ");
    }
    let label = if prefix.is_empty() {
        session.label.clone()
    } else {
        format!("{prefix}{}", session.label)
    };
    if session.organization_depth == 0 {
        return label;
    }
    format!(
        "{}└─ {}",
        "  ".repeat(session.organization_depth.saturating_sub(1)),
        label
    )
}

/// Paint favorite and keep-alive markers independently, restoring row style after each.
fn paint_organization_label(session: &ProjectedSession, label: &str, style: Style) -> String {
    let mut out = String::new();
    let mut remaining = label;
    if session.favorite
        && let Some((prefix, suffix)) = remaining.split_once('★')
    {
        out.push_str(&style.paint(prefix));
        out.push_str(&style.fg(Role::Favorite.color()).paint("★"));
        remaining = suffix;
    }
    if session.keep_alive
        && let Some((prefix, suffix)) = remaining.split_once('∞')
    {
        out.push_str(&style.paint(prefix));
        out.push_str(&style.fg(Role::Info.color()).paint("∞"));
        remaining = suffix;
    }
    out.push_str(&style.paint(remaining));
    out
}

pub(crate) fn role_identity(role: &str) -> String {
    match role {
        "director" => format!("{DIRECTOR_ICON} Director"),
        "manager" => "◆ Manager".to_owned(),
        "worker" => "● Worker".to_owned(),
        "reviewer" => "◇ Reviewer".to_owned(),
        custom => format!("• {}", widgets::clip_to_width(custom, 12)),
    }
}

fn role_badge(session: &ProjectedSession) -> String {
    session
        .role_id
        .as_ref()
        .map_or_default(|role| format!("  {}", role_identity(role)))
}

fn garden_session_label(session: &ProjectedSession, names: &BTreeMap<SessionId, &str>) -> String {
    let role = session
        .role_id
        .as_deref()
        .map_or_default(|role| format!("{} · ", role_identity(role)));
    let lineage = session
        .parent_session_id
        .and_then(|parent| names.get(&parent))
        .map_or_else(
            || session.label.clone(),
            |parent| format!("{parent} › {}", session.label),
        );
    format!("{role}{lineage}")
}

pub(crate) fn visible_pr_entries(prs: &[PrEntry]) -> usize {
    prs.iter().filter(|pr| pr.is_visible()).count()
}

fn pr_summary(visible: usize, mode: IconMode) -> Option<String> {
    let icon = icon_set(mode).pull_request;
    (visible > 0).then(|| match mode {
        IconMode::NerdFont => format!("{icon} {visible}"),
        IconMode::Text => format!("{icon}{visible}"),
    })
}

fn artifacts_summary(count: ArtifactCount, mode: IconMode) -> Option<String> {
    let count = match count {
        ArtifactCount::Ready(0) => return None,
        ArtifactCount::Ready(count) => count.to_string(),
        ArtifactCount::Unavailable => "!".to_owned(),
    };
    Some(format!("{} {count}", icon_set(mode).artifacts))
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GardenMotion {
    Full,
    Reduced,
}

impl GardenMotion {
    const fn is_reduced(self) -> bool {
        matches!(self, Self::Reduced)
    }
}

/// controller の Home state を描画可能な session / action row へ投影した値。
///
/// session の順番は controller snapshot の `SessionId` 順を使い、表示情報は ID で結合する。
/// そのため表示名や入力 `Vec` の index を identity として扱わない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeProjection {
    workspace_name: String,
    icon_mode: IconMode,
    sessions: Arc<[ProjectedSession]>,
    selected: Selection,
    active: Option<SessionId>,
    /// Session drawn in the right pane. Switch previews the row under the
    /// cursor, including while Director is open; every other case shows the
    /// command target ([`preview_session`]).
    preview: Option<SessionId>,
    mode: HomeMode,
    /// Phase line of the previewed session, not of the command target: the right
    /// pane is one surface and must not mix two sessions' material.
    preview_phase: TargetPhase,
    /// 表示中 session の running / waiting / failed 件数。daemon 権威の lifecycle と
    /// Agent phase 集約から [`SessionStateCounts::tally`] で毎フレーム導出する派生値で、
    /// `DaemonMetrics` にも controller state にも別の情報源を作らない。
    session_states: SessionStateCounts,
    feedback: Option<Feedback>,
    /// Safe controller notice surfaced in the Home notice banner when no unread
    /// decision banner occupies that row.
    notice: Option<String>,
    mascot_tick: u64,
    /// 最新の daemon observation。毎フレーム外部から与える描画素材で、controller
    /// state（reducer）には持たせない。`None` は metrics 導入前と同じ静かな mascot を保つ。
    metrics: Option<DaemonMetrics>,
    /// この client process の build。Daemon modal が daemon の報告する build と比べる。
    /// `None` なら比較せず daemon の build だけを表示する。
    client_build: Option<BuildIdentity>,
    /// daemon health の観測器。**診断専用の描画素材**で、reducer state にも操作の
    /// 権威にもならない。既定値（一度も観測していない）は indicator を出さないため、
    /// 正常時の frame は health 導入前と同一である。
    health: DaemonHealthTracker,
    /// sidebar の git 差分列。stable `SessionId` で session 行に結合する非永続の描画素材で、
    /// controller state には持たせない。空なら差分列を描かず metrics 導入前の frame を保つ。
    git_diffs: Arc<BTreeMap<SessionId, GitDiff>>,
    /// Artifact counts and scan failures refreshed off the frame thread.
    artifact_counts: Arc<BTreeMap<SessionId, ArtifactCount>>,
    /// 選択中 live terminal の viewport 素材。`None` は live terminal 非表示で、右ペインは
    /// 既存の pane strip をそのまま描く。
    terminal_view: Option<Arc<TerminalViewProjection>>,
    pane_tabs: Vec<HomePaneTab>,
    pane_error: Option<String>,
    /// Non-sensitive detail of the selected interrupted Agent tab (#510). It
    /// replaces the phase line while a read-only history tab is selected.
    pane_detail: Option<String>,
    /// Verified read-only last screen for the selected interrupted tab.
    interrupted_history: Option<InterruptedScreenHistory>,
    /// Workspace transition progress replaces only the right-pane content.
    /// The project bar and cached session sidebar remain stable around it.
    content_loading: Option<ContentLoading>,
    /// Whether an explicit or forced Closeup action modal covers the right pane
    /// this frame. Empty Closeup remains a plain pane until Enter opens it.
    closeup_action_visible: bool,
    foreground_overlay: Option<Overlay>,
    decision_overlay: Option<crate::usecase::application::controller::DecisionOverlayState>,
    decisions: Vec<usagi_core::domain::user_decision::UserDecision>,
    decision_answers: Vec<usagi_core::domain::user_decision::UserDecision>,
    decision_owners: decision_modal::OwnerNames,
    unread_decision_ids: std::collections::BTreeSet<usagi_core::domain::id::UserDecisionId>,
    /// Open Pull Request overlay projection, drawn above the sidebar/pane frame.
    pr_overlay: Option<PrOverlay>,
    /// Open file preview overlay projection, drawn above the frame.
    preview_overlay: Option<PreviewOverlay>,
    /// Open Git diff viewer overlay projection, drawn above the frame.
    diff_overlay: Option<DiffOverlay>,
    /// Merge-confirmed cleanup queue projected with current session labels.
    cleanup_queue: Option<CleanupModal>,
    /// Explicit removal checklist projected with current session labels.
    remove_queue: Option<RemoveModal>,
    /// Post-restart workspace restore checklist modal, when open.
    restore_plan: Option<RestorePlanModal>,
    /// Persisted Overview command-palette input, when its overlay is open. The
    /// runtime owns this so the caret and filter survive across frames.
    overview_modal: Option<OverviewModal>,
    session_overview: Option<SessionOverviewOverlay>,
    /// Overview の `daemon` command が開く status / lifecycle control surface。
    daemon_overlay: Option<crate::usecase::application::controller::DaemonControlState>,
    /// session ごとの Agent 群。sidebar の agent 行と Garden の plot が読む唯一の
    /// 素材で、controller の runtime-local phase に daemon inventory を重ねたもの。
    /// 2 つの surface で別々に畳むと、同じ session の Agent 数が画面の 2 か所で
    /// 食い違うため、ここで 1 度だけ束ねる。
    session_agents: BTreeMap<SessionId, Vec<widgets::agent_status::AgentStatus>>,
    /// Exact fences for cached runtime phases while a fresh inventory is pending.
    runtime_terminals: BTreeMap<AgentRuntimeId, TerminalRef>,
    /// Garden の描画素材。overlay が閉じている間は `None` で、開いている frame だけ
    /// session と、それに属する runtime-local phase を庭の projection へ写す。
    garden_sessions: Option<Vec<widgets::garden::GardenSession>>,
    /// Header scope and stable project ownership for the process-level Garden.
    /// A one-project Home uses its workspace name; the deck replaces both when
    /// more open projects contribute cached plots.
    garden_scope: String,
    garden_sidebar_scroll: usize,
    garden_pointer: Option<(u16, u16)>,
    garden_workspaces: BTreeMap<SessionId, WorkspaceId>,
    /// Composition root が一度だけ解決した Garden の motion preference。
    garden_motion: GardenMotion,
    /// Canonical Garden animation tick supplied by the composition root's
    /// monotonic logical clock. `None` keeps pure renderer fixtures compatible
    /// with an explicitly injected wall clock; production always supplies it.
    garden_tick: Option<u64>,
    /// Latest coherent daemon Agent inventory projected to safe display rows.
    daemon_runtimes: Option<Vec<daemon_modal::AgentRuntimeRow>>,
    /// Persisted Closeup action-modal input, when its overlay is open.
    closeup_modal: Option<CloseupModal>,
    /// Inline `+ new session` name draft, present exactly when the create form
    /// owns input. The sidebar row renders it as a name-only caret in place of the
    /// static `+ new session` label; profile/model are never part of this flow.
    create_draft: Option<CreateDraft>,
    create_role: Option<String>,
    /// Name of a create request the daemon is still fulfilling. Present exactly
    /// while a create worker owns the port; the sidebar draws it as a three-line
    /// loading skeleton just above `+ new session` (`document/03-tui.md`) until
    /// the daemon's `session.created` row replaces it.
    create_pending: Option<String>,
    /// Frontmost Director mode drawer material, including its explicit route,
    /// Director Organization projection and optional
    /// Console terminal.
    director_drawer: Option<DirectorDrawerProjection>,
    /// Background activity and attention counts surfaced on the `[ ♛ Director ]`
    /// Home header button even while the drawer is closed.
    director_header_status: DirectorHeaderStatus,
    /// Frontmost bottom-anchored workspace-root generic terminal drawer.
    root_terminal_drawer: Option<RootTerminalDrawerProjection>,
    /// Whether the input classifier is currently waiting for a key after `Ctrl-O`.
    leader_pending: bool,
}

/// Compact background-activity and attention counts rendered on the Home
/// header's `[ ♛ Director ]` drawer button.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectorHeaderStatus {
    /// Active root Director and/or delegated child sessions currently running/starting.
    pub running: usize,
    /// Root Director or delegated child sessions waiting for input/permission.
    pub waiting: usize,
    /// Delegated child sessions in a failed lifecycle or failed agent state.
    pub failed: usize,
}

impl DirectorHeaderStatus {
    /// Total count requiring user attention (`waiting + failed`).
    #[must_use]
    pub const fn attention(self) -> usize {
        self.waiting.saturating_add(self.failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContentLoading {
    Pending,
    Visible { label: String, frame: usize },
}

/// Left-sidebar draft for the inline new-session input.
///
/// A projection of the controller's `CreateSessionForm`: just the typed name and
/// any validation message the reducer attached. It replaces the former centered
/// three-field modal.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CreateDraft {
    name: String,
    error: Option<String>,
    branch: Option<String>,
}

impl From<&CreateSessionForm> for CreateDraft {
    fn from(form: &CreateSessionForm) -> Self {
        Self {
            name: form.name().to_owned(),
            error: form.error().map(clone_notice_message),
            branch: form.selected_branch().map(|branch| branch.label.clone()),
        }
    }
}

fn create_role_label(form: &CreateSessionForm) -> Option<String> {
    if form.roles().is_empty() {
        return None;
    }
    Some(
        form.selected_role()
            .map_or("(none)", |role| role.id.as_str())
            .to_owned(),
    )
}

fn clone_notice_message(notice: &Notice) -> String {
    notice.message.clone()
}

fn project_cleanup_queue(state: &AppState, sessions: &[ProjectedSession]) -> Option<CleanupModal> {
    let queue = state.cleanup_queue()?;
    let entries = queue
        .candidates()
        .iter()
        .filter_map(|session| {
            let projected = sessions.iter().find(|entry| entry.id == *session)?;
            let merged_prs = state
                .session_prs(*session)
                .unwrap_or_default()
                .iter()
                .filter(|pr| pr.state == PrState::Merged)
                .count();
            Some(CleanupEntry {
                label: projected.label.clone(),
                merged_prs,
                selected: queue.selected().contains(session),
                removing: queue.in_flight() == Some(*session),
            })
        })
        .collect();
    Some(CleanupModal {
        entries,
        cursor: queue.cursor(),
        feedback: queue.feedback().map(clone_notice_message),
    })
}

fn project_remove_queue(state: &AppState, sessions: &[ProjectedSession]) -> Option<RemoveModal> {
    let queue = state.remove_queue()?;
    let entries = queue
        .candidates()
        .iter()
        .filter_map(|session| {
            let projected = sessions.iter().find(|entry| entry.id == *session)?;
            Some(RemoveEntry {
                label: projected.label.clone(),
                selected: queue.selected().contains(session),
                removing: queue.in_flight() == Some(*session),
            })
        })
        .collect();
    Some(RemoveModal {
        entries,
        cursor: queue.cursor(),
        force: queue.force(),
        feedback: queue.feedback().map(clone_notice_message),
    })
}

fn project_runtime_terminals(
    state: &AppState,
) -> BTreeMap<usagi_core::domain::id::AgentRuntimeId, TerminalRef> {
    state
        .runtimes()
        .iter()
        .map(|entry| {
            (
                entry.runtime.agent_runtime_id,
                entry.runtime.terminal.clone(),
            )
        })
        .collect()
}

fn project_restore_plan(
    state: &AppState,
    sessions: &[ProjectedSession],
) -> Option<RestorePlanModal> {
    if state.overlay() != Some(Overlay::RestorePlan) {
        return None;
    }
    let plan = state.restore_plan()?;
    let rows = plan
        .entries
        .iter()
        .map(|entry| {
            let scope_label = match entry.item.session_id {
                None => "root".to_owned(),
                Some(session_id) => sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map_or_else(|| "session".to_owned(), |session| session.label.clone()),
            };
            let kind_badge = match entry.item.kind {
                usagi_core::domain::restore_plan::RestoreItemKind::Agent => "Agent",
                usagi_core::domain::restore_plan::RestoreItemKind::Terminal => "Term",
            };
            let status = match &entry.status {
                RestoreItemStatus::Pending => RestoreRowStatus::Pending,
                RestoreItemStatus::InFlight(_) => RestoreRowStatus::InFlight,
                RestoreItemStatus::Succeeded => RestoreRowStatus::Succeeded,
                RestoreItemStatus::Failed(message) => RestoreRowStatus::Failed(message.clone()),
            };
            RestorePlanRow {
                kind_badge,
                scope_label,
                label: entry.item.label.clone(),
                has_checkpoint: entry.item.screen_checkpoint.is_some(),
                resumable: entry.item.resumable,
                selected: entry.selected,
                reason: entry.item.reason.clone(),
                status,
            }
        })
        .collect();
    Some(RestorePlanModal {
        loading: plan.loading,
        error: plan.error.clone(),
        rows,
        cursor: plan.cursor,
        feedback: plan.feedback.clone(),
    })
}

fn project_session_agents(
    state: &AppState,
    sessions: &[ProjectedSession],
) -> BTreeMap<SessionId, Vec<widgets::agent_status::AgentStatus>> {
    let mut session_agents: BTreeMap<SessionId, Vec<widgets::agent_status::AgentStatus>> =
        BTreeMap::new();
    for entry in state.runtimes() {
        let Some(session_id) = entry.runtime.session_id else {
            // workspace-root の runtime は session 行に属さない。
            continue;
        };
        if !sessions.iter().any(|session| session.id == session_id) {
            // 古い、あるいは他 workspace の runtime は行を作らない。
            continue;
        }
        session_agents
            .entry(session_id)
            .or_default()
            .push(widgets::agent_status::AgentStatus {
                runtime_id: entry.runtime.agent_runtime_id,
                phase: entry.phase,
            });
    }
    session_agents
}

fn project_garden_sessions(
    state: &AppState,
    sessions: &[ProjectedSession],
    session_agents: &BTreeMap<SessionId, Vec<widgets::agent_status::AgentStatus>>,
) -> Option<Vec<widgets::garden::GardenSession>> {
    (state.overlay() == Some(crate::usecase::application::controller::Overlay::Garden)).then(|| {
        let names = sessions
            .iter()
            .map(|session| (session.id, session.label.as_str()))
            .collect::<BTreeMap<_, _>>();
        let pending_decisions = state
            .decisions()
            .iter()
            .filter(|decision| {
                decision.status == usagi_core::domain::user_decision::UserDecisionStatus::Pending
            })
            .filter_map(|decision| decision.owner.session_id)
            .fold(BTreeMap::new(), |mut counts, session| {
                *counts.entry(session).or_insert(0_usize) += 1;
                counts
            });
        sessions
            .iter()
            .map(|session| widgets::garden::GardenSession {
                sidebar: widgets::garden::sidebar::SessionDetails {
                    name: session.label.clone(),
                    branch: session.branch.clone(),
                    ..Default::default()
                },
                id: session.id,
                label: garden_session_label(session, &names),
                lifecycle: session.lifecycle,
                failure_summary: session.failure_summary.clone(),
                agents_observed: true,
                pending_decisions: pending_decisions
                    .get(&session.id)
                    .copied()
                    .unwrap_or_default(),
                pr_merged: state.celebrates_pr_merge(session.id),
                agents: session_agents.get(&session.id).cloned().unwrap_or_default(),
                agent_status: state
                    .session_roles()
                    .get(&session.id)
                    .and_then(|projection| projection.agent_status),
            })
            .collect()
    })
}

/// Home の右ペインに投影する tab strip の 1 項目。
///
/// tab の identity / 選択は pane reducer が所有する。この型はその state を描画向けの安全な
/// label と選択フラグへ変換しただけの値である。
#[derive(Debug, Clone, PartialEq, Eq)]
struct HomePaneTab {
    label: String,
    base_label: String,
    selected: bool,
    pending: bool,
    agent_terminal: Option<TerminalRef>,
}

/// Join daemon-observed row material with controller-owned ordering, PR and
/// organization state. This is the single Home-session projection policy used
/// by both the interactive frame loop and one-shot rendering.
#[must_use]
pub(crate) fn project_sessions(
    state: &AppState,
    snapshot_sessions: &[ProjectedSession],
) -> Vec<ProjectedSession> {
    // Build one stable-identity index, then retain the controller's order.
    // The former nested scan made a rebuild O(state sessions × snapshot
    // sessions), even though both sides already carry the authoritative ID.
    let snapshot_by_id = snapshot_sessions
        .iter()
        .map(|session| (session.id, session))
        .collect::<HashMap<_, _>>();
    state
        .sessions()
        .iter()
        .filter_map(|id| {
            let mut session = (*snapshot_by_id.get(id)?).clone();
            session.favorite = state.is_favorite(*id);
            session.keep_alive = state.is_keep_alive(*id);
            if let Some(prs) = state.session_prs(*id) {
                session.pr_count = visible_pr_entries(prs);
            }
            session.role_id = state
                .session_roles()
                .get(id)
                .and_then(|projection| projection.role_id.as_ref())
                .map(ToString::to_string);
            if let Some(role) = state.session_roles().get(id) {
                session.parent_session_id = role.parent_session_id;
                session.organization_depth = 0;
                let mut parent = role.parent_session_id;
                let mut seen = BTreeSet::from([*id]);
                while let Some(parent_id) = parent
                    && state.sessions().contains(&parent_id)
                    && seen.insert(parent_id)
                {
                    session.organization_depth += 1;
                    parent = state
                        .session_roles()
                        .get(&parent_id)
                        .and_then(|projection| projection.parent_session_id);
                }
            }
            if let Some((_, notes)) = state.saved_notes().filter(|(saved_id, _)| *saved_id == *id) {
                session.memo.clone_from(&notes.note);
                session.has_notes = !notes.is_empty();
            }
            Some(session)
        })
        .collect()
}

fn project_decision_owners(
    workspace: WorkspaceId,
    name: &str,
    sessions: &[ProjectedSession],
) -> decision_modal::OwnerNames {
    decision_modal::OwnerNames {
        workspaces: BTreeMap::from([(workspace, name.to_owned())]),
        sessions: sessions
            .iter()
            .map(|session| (session.id, session.label.clone()))
            .collect(),
    }
}

impl HomeProjection {
    /// The Home surface whose pane geometry this projection describes.
    #[must_use]
    pub const fn mode(&self) -> HomeMode {
        self.mode
    }

    /// `state` を snapshot 表示情報へ安全に結合する。
    ///
    /// state にある ID だけをその順番で採用する。欠損した表示情報は描画せず、controller
    /// 側の snapshot reconciliation が selected / active を surviving session
    /// または `+ new session` / active なしへ縮退させる。
    #[must_use]
    pub fn from_state(
        state: &AppState,
        workspace_name: &str,
        snapshot_sessions: &[ProjectedSession],
    ) -> Self {
        let sessions = project_sessions(state, snapshot_sessions);
        Self::from_ordered_state(state, workspace_name, Arc::from(sessions))
    }

    /// Build from an already ordered, stable-ID joined row projection. This is
    /// the frame loop's change-driven path: unrelated metrics, clock, overlay or
    /// terminal updates retain the same owned rows without cloning label/path.
    pub(crate) fn from_ordered_state(
        state: &AppState,
        workspace_name: &str,
        sessions: Arc<[ProjectedSession]>,
    ) -> Self {
        let create_form = state
            .create_session_form()
            .filter(|_| state.overlay() == Some(Overlay::CreateSession));
        let create_draft = create_form.map(CreateDraft::from);
        let cleanup_queue = project_cleanup_queue(state, &sessions);
        let remove_queue = project_remove_queue(state, &sessions);
        let restore_plan = project_restore_plan(state, &sessions);
        let create_role = create_form.and_then(create_role_label);
        let preview = preview_session(state);
        // Derived before the sessions move into the projection: the counts are a
        // fold of the same daemon-authoritative rows, not a second source.
        let session_states = session_state_counts(state, &sessions);
        // Agent 群は sidebar の agent 行と Garden の plot が同じものを読む。runtime-local
        // phase を session ごとに 1 度だけ束ね、両 surface に同じ集合を配る。
        let session_agents = project_session_agents(state, &sessions);
        // Garden が開いている frame だけ庭の projection を作る。閉じている間は素材を
        // 持たないので、通常の Home frame は Garden 導入前と同じ経路で描かれる。
        let garden_sessions = project_garden_sessions(state, &sessions, &session_agents);
        let garden_workspaces =
            garden_workspace_index(state.workspace(), garden_sessions.as_deref());
        let decision_owners = project_decision_owners(state.workspace(), workspace_name, &sessions);
        let (director_drawer, root_terminal_drawer) = project_workspace_drawers(state);
        Self {
            workspace_name: workspace_name.to_owned(),
            icon_mode: IconMode::default(),
            sessions,
            selected: state.selected(),
            active: state.active(),
            preview,
            mode: match state.route() {
                crate::usecase::application::controller::Route::Home(mode) => mode,
            },
            preview_phase: preview.map_or(TargetPhase::Absent, |session| {
                state.phase_for(Target::Session(session))
            }),
            session_states,
            feedback: state.feedback().cloned(),
            notice: state.notice().map(clone_notice_message),
            mascot_tick: state.mascot_tick(),
            metrics: None,
            client_build: None,
            health: DaemonHealthTracker::default(),
            git_diffs: Arc::new(BTreeMap::new()),
            artifact_counts: Arc::new(BTreeMap::new()),
            terminal_view: None,
            pane_tabs: Vec::new(),
            pane_error: None,
            pane_detail: None,
            interrupted_history: None,
            content_loading: None,
            // Only an explicit/forced `Overlay::Closeup` shows the action modal.
            closeup_action_visible: matches!(
                state.route(),
                crate::usecase::application::controller::Route::Home(HomeMode::Closeup)
            ) && state.overlay()
                == Some(crate::usecase::application::controller::Overlay::Closeup),
            foreground_overlay: state.overlay(),
            // Same rule as the modals above. The reducer keeps this one's draft
            // across a foreground change, so only the projection hides it.
            decision_overlay: state
                .decision_overlay()
                .filter(|_| state.overlay() == Some(Overlay::Decisions))
                .cloned(),
            decisions: state.decisions().to_vec(),
            decision_answers: state.decision_answers().to_vec(),
            decision_owners,
            unread_decision_ids: state.unread_decision_ids().clone(),
            // The foreground overlay is the single source of truth for what a
            // modal owns, so a PR modal that is not the foreground is not drawn
            // and can never cover the surface holding the keyboard.
            pr_overlay: state
                .pr_overlay()
                .filter(|_| state.overlay() == Some(Overlay::Prs))
                .cloned(),
            preview_overlay: state
                .preview_overlay()
                .filter(|_| state.overlay() == Some(Overlay::Preview))
                .cloned(),
            diff_overlay: state
                .diff_overlay()
                .filter(|_| state.overlay() == Some(Overlay::Diff))
                .cloned(),
            cleanup_queue,
            remove_queue,
            restore_plan,
            overview_modal: None,
            session_overview: state.session_overview().cloned(),
            daemon_overlay: (state.overlay()
                == Some(crate::usecase::application::controller::Overlay::Daemon))
            .then(|| state.daemon_control().clone()),
            session_agents,
            runtime_terminals: project_runtime_terminals(state),
            garden_sessions,
            garden_scope: workspace_name.to_owned(),
            garden_sidebar_scroll: state.garden_sidebar_scroll(),
            garden_pointer: state.garden_pointer(),
            garden_workspaces,
            garden_motion: GardenMotion::Full,
            garden_tick: None,
            daemon_runtimes: None,
            closeup_modal: None,
            create_draft,
            create_role,
            // Seeded by the shell's in-flight create via `with_create_pending`;
            // the reducer never owns the pending name because its snapshot arrives
            // through the daemon transport, not `AppState`.
            create_pending: None,
            director_drawer,
            director_header_status: DirectorHeaderStatus::default(),
            root_terminal_drawer,
            leader_pending: false,
        }
    }

    /// Attach whether `Ctrl-O` is currently armed waiting for a follow-up key.
    #[must_use]
    pub const fn with_leader_pending(mut self, leader_pending: bool) -> Self {
        self.leader_pending = leader_pending;
        self
    }

    /// Attach the global icon preference resolved by the composition root.
    #[must_use]
    pub const fn with_icon_mode(mut self, icon_mode: IconMode) -> Self {
        self.icon_mode = icon_mode;
        self
    }

    /// Attach the composition-owned motion preference without teaching the
    /// renderer or reducer to read process environment.
    #[must_use]
    pub fn with_garden_reduced_motion(mut self, reduced_motion: bool) -> Self {
        self.garden_motion = if reduced_motion {
            GardenMotion::Reduced
        } else {
            GardenMotion::Full
        };
        self
    }

    /// Attach and canonicalize the Garden's monotonic animation clock after all
    /// active/deck Agent projections are present. Identical visible poses fold
    /// onto one value, so material equality can suppress their redraws.
    #[must_use]
    pub(crate) fn with_garden_tick(
        mut self,
        raw_height: usize,
        raw_width: usize,
        tick: u64,
    ) -> Self {
        let Some(sessions) = self.garden_sessions.as_deref() else {
            return self;
        };
        let (height, width) = widgets::normalize_size(raw_height, raw_width);
        self.garden_tick = widgets::garden::sidebar::canonical_tick(
            height,
            width,
            sessions,
            tick,
            self.garden_motion.is_reduced(),
        );
        self
    }

    /// Replace the active-only Garden with the process deck's ordered plots.
    /// This is inert while Garden is closed, so ordinary Home material does not
    /// retain inactive project rows.
    #[must_use]
    pub(crate) fn with_deck_garden(
        mut self,
        scope: String,
        mut sessions: Vec<(WorkspaceId, widgets::garden::GardenSession)>,
    ) -> Self {
        if self.garden_sessions.is_none() {
            return self;
        }
        self.garden_scope = scope;
        for (workspace, session) in &mut sessions {
            session.pending_decisions = self
                .decisions
                .iter()
                .filter(|decision| {
                    decision.owner.workspace_id == *workspace
                        && decision.owner.session_id == Some(session.id)
                })
                .count();
        }
        self.garden_workspaces = sessions
            .iter()
            .map(|(workspace, session)| (session.id, *workspace))
            .collect();
        self.garden_sessions = Some(sessions.into_iter().map(|(_, session)| session).collect());
        self
    }

    pub(crate) fn garden_sessions(&self) -> Option<&[widgets::garden::GardenSession]> {
        self.garden_sessions.as_deref()
    }

    /// Add cached source names from other project tabs; current session labels
    /// keep priority over a deck cache last observed before a project switch.
    #[must_use]
    pub(crate) fn with_decision_owners(mut self, mut owners: decision_modal::OwnerNames) -> Self {
        owners.workspaces.extend(self.decision_owners.workspaces);
        owners.sessions.extend(self.decision_owners.sessions);
        self.decision_owners = owners;
        self
    }

    /// Canonical tick that materially identifies the visible Garden pose.
    pub(crate) const fn garden_animation_tick(&self) -> Option<u64> {
        self.garden_tick
    }

    /// Attach the name of a create request the daemon is still fulfilling, so the
    /// sidebar draws its loading skeleton. `None` while no create worker owns the
    /// port.
    #[must_use]
    pub fn with_create_pending(mut self, name: Option<String>) -> Self {
        self.create_pending = name;
        self
    }

    /// Replace the right pane with workspace-open progress while retaining the
    /// locally cached session list.
    #[must_use]
    pub fn with_content_loading(mut self, label: impl Into<String>, frame: usize) -> Self {
        self.content_loading = Some(ContentLoading::Visible {
            label: label.into(),
            frame,
        });
        self
    }

    /// Keep the right pane neutral during the short grace period before a
    /// workspace-open spinner is warranted.
    #[must_use]
    pub fn with_content_pending(mut self) -> Self {
        self.content_loading = Some(ContentLoading::Pending);
        self
    }

    /// Attach the runtime's persisted command modal input so the
    /// overlay renders its live caret and selection instead of a rebuilt, empty
    /// modal. Each is `None` unless its overlay is open.
    #[must_use]
    pub fn with_overlay_modals(
        mut self,
        overview: Option<OverviewModal>,
        closeup: Option<CloseupModal>,
    ) -> Self {
        self.overview_modal = overview;
        self.closeup_modal = closeup;
        self
    }

    /// pane reducer の tab と stable selection を右ペインへ投影する。
    ///
    /// pending/live の identity は reducer に残し、表示層は identity を文字列や index に
    /// 置換して操作しない。同名 tab も選択状態は `TabSelection` で区別される。
    #[must_use]
    pub fn with_pane(mut self, pane: &PaneState) -> Self {
        self.pane_tabs = pane
            .tabs()
            .iter()
            .map(|tab| HomePaneTab {
                label: pane_tab_label(tab),
                base_label: pane_tab_label(tab),
                selected: pane_tab_selected(tab, pane.selected()),
                pending: matches!(tab, PaneTab::Pending(_)),
                agent_terminal: match tab {
                    PaneTab::Live(pane) if pane.kind == PaneKind::Agent => {
                        Some(pane.terminal.clone())
                    }
                    PaneTab::Interrupted(pane) => Some(pane.tab.last_terminal.clone()),
                    _ => None,
                },
            })
            .collect();
        self.pane_error = pane.error().map(str::to_owned);
        self.pane_detail = pane
            .tabs()
            .iter()
            .find(|tab| pane_tab_selected(tab, pane.selected()))
            .and_then(|tab| match tab {
                PaneTab::Interrupted(interrupted) => Some(interrupted_detail(interrupted)),
                PaneTab::InterruptedTerminal(interrupted) => {
                    Some(interrupted_terminal_detail(interrupted))
                }
                PaneTab::Pending(_) | PaneTab::Live(_) | PaneTab::Ready(_) => None,
            });
        self
    }

    /// Attach a verified read-only persisted screen snapshot for the focused
    /// interrupted tab.
    #[must_use]
    pub fn with_interrupted_history(mut self, history: Option<InterruptedScreenHistory>) -> Self {
        self.interrupted_history = history;
        self
    }

    /// Attach the latest daemon observation for the mascot sidecar without
    /// touching controller or input state. `None` leaves the sidecar empty so the
    /// home frame stays identical to its pre-metrics form.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Option<DaemonMetrics>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Attach this client's build so the Daemon modal can say whether the
    /// daemon it reports on runs a different build.
    #[must_use]
    pub fn with_client_build(mut self, build: Option<BuildIdentity>) -> Self {
        self.client_build = build;
        self
    }

    /// Attach the latest coherent daemon Agent inventory to Garden and the
    /// status modal. Runtime identity is shortened only for the modal; Garden
    /// joins by stable `SessionId` / `AgentRuntimeId`, never visible labels.
    ///
    /// The inventory bounds membership: a runtime it no longer holds in a
    /// present state ([`present_agent_phase`]) leaves neither a rabbit nor a
    /// sidebar glyph, even when this TUI still remembers the last runtime-local
    /// phase it pushed. Production additionally intersects interrupted rows with
    /// the pane reducer's exact membership below.
    #[cfg(test)]
    #[must_use]
    fn with_agent_inventory(mut self, inventory: Option<&AgentInventory>) -> Self {
        self.apply_agent_inventory(inventory, None);
        self
    }

    /// Production projection that takes interrupted membership from the pane
    /// reducer which already applied scope, live-lineage, dismissal, and exact
    /// session fences. The inventory remains the phase/detail authority, but an
    /// interrupted runtime cannot create a sidebar/Garden entry without its tab.
    #[must_use]
    pub(crate) fn with_agent_inventory_and_panes(
        mut self,
        inventory: Option<&AgentInventory>,
        panes: &PaneRegistry,
    ) -> Self {
        let interrupted = panes.interrupted_terminals();
        if inventory.is_none() {
            // A phase push can outlive its tab, even retaining a Running phase
            // after the conversation was interrupted and dismissed. During the
            // daemon modal's loading state, exact pane ownership still fences
            // these cached rows instead of reviving unfiltered history.
            let visible = panes
                .live_terminals()
                .into_iter()
                .chain(interrupted.values().cloned())
                .collect::<std::collections::BTreeSet<_>>();
            self.session_agents.retain(|_, agents| {
                agents.retain(|agent| {
                    self.runtime_terminals
                        .get(&agent.runtime_id)
                        .is_some_and(|terminal| visible.contains(terminal))
                });
                !agents.is_empty()
            });
        }
        // These fences are reconciliation input, not drawn frame material.
        self.runtime_terminals.clear();
        self.apply_agent_inventory(inventory, Some(&interrupted));
        self
    }

    fn apply_agent_inventory(
        &mut self,
        inventory: Option<&AgentInventory>,
        interrupted: Option<&BTreeMap<AgentContinuationRef, TerminalRef>>,
    ) {
        if let Some(inventory) = inventory {
            for tab in &mut self.pane_tabs {
                if let Some(terminal) = &tab.agent_terminal {
                    let provenance = inventory
                        .runtimes
                        .iter()
                        .find(|item| item.runtime.terminal.fences(terminal))
                        .and_then(|item| item.launch_provenance.as_ref());
                    tab.label = format!(
                        "{} [{}]",
                        tab.base_label,
                        daemon_modal::origin_label(provenance)
                    );
                }
            }
        }
        if let Some(inventory) = inventory {
            // Present runtimes per session, from the one observation that also
            // decides the Closeup tab strip.
            let mut present: BTreeMap<SessionId, Vec<(AgentRuntimeId, AgentPhase)>> =
                BTreeMap::new();
            for item in &inventory.runtimes {
                let Some(session_id) = item.runtime.session_id else {
                    // Workspace-root runtimes belong to no session row.
                    continue;
                };
                if !self.sessions.iter().any(|session| session.id == session_id) {
                    // A stale or foreign session cannot create a row or a plot.
                    continue;
                }
                let Some(phase) = present_agent_phase(item.state, item.reported_phase) else {
                    // Exited, reclaimed, and unavailable runtimes own no tab.
                    continue;
                };
                if item.state == AgentRuntimeInventoryState::Interrupted
                    && interrupted.is_some_and(|tabs| {
                        tabs.get(&item.continuation) != Some(&item.runtime.terminal)
                    })
                {
                    continue;
                }
                present
                    .entry(session_id)
                    .or_default()
                    .push((item.runtime.agent_runtime_id, phase));
            }
            // Drop what the inventory does not hold any more, then add the
            // runtimes this TUI has not seen a phase push for. Runtime-local
            // phases stay authoritative for the *phase* of a surviving runtime:
            // they are more precise than the coarse durable state (notably
            // `Waiting`).
            self.session_agents.retain(|session_id, agents| {
                let held = present.get(session_id);
                agents.retain(|agent| {
                    held.is_some_and(|held| {
                        held.iter()
                            .any(|(runtime_id, _)| *runtime_id == agent.runtime_id)
                    })
                });
                !agents.is_empty()
            });
            for (session_id, held) in present {
                let agents = self.session_agents.entry(session_id).or_default();
                for (runtime_id, phase) in held {
                    if agents.iter().any(|agent| agent.runtime_id == runtime_id) {
                        continue;
                    }
                    agents.push(widgets::agent_status::AgentStatus { runtime_id, phase });
                }
            }
        }
        // Garden は sidebar と同じ束を描く。inventory を重ねたあとに配り直すことで、
        // 庭とサイドバーが別々の Agent 数を出す余地を残さない。
        if let Some(garden_sessions) = self.garden_sessions.as_mut() {
            for session in garden_sessions.iter_mut() {
                session.agents = self
                    .session_agents
                    .get(&session.id)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        self.daemon_runtimes = inventory.map(|inventory| {
            inventory
                .runtimes
                .iter()
                .map(|item| {
                    let scope = item.runtime.session_id.map_or_else(
                        || "root".to_owned(),
                        |session_id| {
                            self.sessions
                                .iter()
                                .find(|session| session.id == session_id)
                                .map_or_else(
                                    || format!("session #{}", short_id(&session_id.to_string())),
                                    |session| session.label.clone(),
                                )
                        },
                    );
                    daemon_modal::AgentRuntimeRow {
                        integration: item.integration,
                        scope,
                        runtime_id: short_id(&item.runtime.agent_runtime_id.to_string()),
                        state: item.state,
                        origin: daemon_modal::origin_label(item.launch_provenance.as_ref()),
                    }
                })
                .collect()
        });
    }

    /// Attach the diagnostic daemon-health observer for the sidecar indicator.
    ///
    /// It is draw material only: no operation, ownership decision, or reducer
    /// event reads it. The default (nothing observed) draws no indicator, so a
    /// healthy or daemon-less workspace keeps the frame it has today.
    #[must_use]
    pub const fn with_health(mut self, health: DaemonHealthTracker) -> Self {
        self.health = health;
        self
    }

    /// Attach the asynchronously refreshed Git observations drawn as the sidebar
    /// diff columns without touching controller or input state. The diffs join to
    /// session rows by stable `SessionId`; an empty map leaves the sidebar in its
    /// pre-diff form.
    #[must_use]
    pub fn with_git_diffs(mut self, diffs: &BTreeMap<SessionId, GitDiff>) -> Self {
        self.git_diffs = Arc::new(diffs.clone());
        self
    }

    #[must_use]
    pub(crate) fn with_shared_git_diffs(
        mut self,
        diffs: Arc<BTreeMap<SessionId, GitDiff>>,
    ) -> Self {
        self.git_diffs = diffs;
        self
    }

    /// Attach background artifact counts without reading the filesystem in a frame.
    #[must_use]
    pub fn with_artifact_counts(mut self, counts: Arc<BTreeMap<SessionId, ArtifactCount>>) -> Self {
        self.artifact_counts = counts;
        self
    }

    fn artifacts_action(&self, session: &ProjectedSession, width: usize) -> Option<String> {
        if !session.lifecycle.capabilities().can_use || width < SIDEBAR_ARTIFACTS_MIN_WIDTH {
            return None;
        }
        artifacts_summary(*self.artifact_counts.get(&session.id)?, self.icon_mode)
            .filter(|label| widgets::display_width(label) < width)
    }

    /// Attach the focused live terminal's viewport rows, scroll offset and
    /// feedback for the right pane without touching controller or input state.
    /// `None` keeps the right pane on its existing tab strip.
    #[must_use]
    pub fn with_terminal_view(mut self, view: Option<TerminalViewProjection>) -> Self {
        self.terminal_view = view.map(Arc::new);
        self
    }

    #[must_use]
    pub(crate) fn with_shared_terminal_view(
        mut self,
        view: Option<Arc<TerminalViewProjection>>,
    ) -> Self {
        self.terminal_view = view;
        self
    }

    /// Borrow the focused live terminal projection for a shell-owned overlay
    /// that needs to rebuild the current Home frame.
    #[must_use]
    pub(crate) fn terminal_view(&self) -> Option<&TerminalViewProjection> {
        self.terminal_view.as_deref()
    }

    /// Replace the open drawer's presentation material without changing its
    /// controller-owned open/closed or focus state. A closed drawer ignores
    /// supplied material, keeping runtime inventory from opening UI implicitly.
    #[must_use]
    pub fn with_director_drawer(mut self, mut projection: DirectorDrawerProjection) -> Self {
        if let Some(existing) = &self.director_drawer {
            projection.focused = existing.focused;
            self.director_drawer = Some(projection);
        }
        self
    }

    /// The drawn Director drawer projection, when open.
    #[must_use]
    pub const fn director_drawer(&self) -> Option<&DirectorDrawerProjection> {
        self.director_drawer.as_ref()
    }

    /// Attach background Director/worker activity counts for the Home header
    /// `[ ♛ Director ]` button without changing drawer open/focus state.
    #[must_use]
    pub const fn with_director_header_status(mut self, status: DirectorHeaderStatus) -> Self {
        self.director_header_status = status;
        self
    }

    /// Replace the open root-terminal drawer's presentation material without
    /// changing its controller-owned open/closed or focus state.
    #[must_use]
    pub fn with_root_terminal_drawer(
        mut self,
        mut projection: RootTerminalDrawerProjection,
    ) -> Self {
        if let Some(existing) = &self.root_terminal_drawer {
            projection.focused = existing.focused;
            self.root_terminal_drawer = Some(projection);
        }
        self
    }

    /// Collapse the animation clock onto the frame it actually draws.
    ///
    /// `mascot_tick` advances on every 16ms tick, so comparing two projections
    /// for render equality would always disagree even on a completely idle
    /// Home. Only four surfaces read the clock: the sidebar rabbit, the removal
    /// shimmer, a pending tab's wave, and the create skeleton. The last three
    /// exist only while their subject does, so when none of them is on screen
    /// the clock can be folded onto the rabbit's representative tick and the
    /// shell can skip the redraw (#554). The decorative rabbit is deliberately
    /// slowed by [`widgets::mascot::canonical_tick`] while transient progress
    /// animations continue to use the full-rate clock.
    ///
    /// Call this last — after every `with_*` step — because the pending tab and
    /// the create skeleton only become visible through those steps.
    #[must_use]
    pub fn collapse_animation_clock(mut self) -> Self {
        // Garden replaces the whole Home surface. Its own canonical tick is the
        // only animation material on screen, so a sidebar mascot tick must not
        // invalidate the hidden frame underneath it.
        if self.garden_sessions.is_some() {
            self.mascot_tick = 0;
            return self;
        }
        let drives_a_per_tick_animation = self.create_pending.is_some()
            || self.sessions.iter().any(|session| session.removing)
            || self.pane_tabs.iter().any(|tab| tab.pending);
        if !drives_a_per_tick_animation {
            self.mascot_tick = widgets::mascot::canonical_tick(self.mascot_tick);
        }
        self
    }

    /// 左 sidebar の rows。managed sessions の末尾に `+ new session` を置く。
    #[must_use]
    pub fn rows(&self) -> Vec<Selection> {
        let mut rows = Vec::with_capacity(self.sessions.len() + 1);
        rows.extend(
            self.sessions
                .iter()
                .map(|session| Selection::Target(Target::Session(session.id))),
        );
        rows.push(Selection::NewSession);
        rows
    }

    /// Whether the right pane owns keyboard input on this frame.
    ///
    /// A Closeup route receives input when its selected tab is a live terminal
    /// and no foreground surface covers it. The pane is drawn dim on other
    /// frames: Switch routes input to the sidebar, pending or interrupted tabs
    /// have no live terminal, and overlays, action modals, or conversation
    /// drawers own input while open.
    fn right_pane_focused(&self) -> bool {
        self.mode == HomeMode::Closeup
            && self.terminal_view.is_some()
            && self.director_drawer.is_none()
            && self.root_terminal_drawer.is_none()
            && !self.closeup_action_visible
            && self.foreground_overlay.is_none()
            && self.overview_modal.is_none()
            && self.pr_overlay.is_none()
            && self.preview_overlay.is_none()
            && self.diff_overlay.is_none()
            && self.decision_overlay.is_none()
            && self.remove_queue.is_none()
    }

    fn active_label(&self) -> &str {
        self.session_label(self.active)
    }

    /// Label of the session the right pane previews. Switch names the row under
    /// the cursor; Closeup names the target it operates on.
    fn preview_label(&self) -> &str {
        self.session_label(self.preview)
    }

    fn session_label(&self, session: Option<SessionId>) -> &str {
        match session {
            Some(id) => self
                .sessions
                .iter()
                .find(|session| session.id == id)
                .map_or("No session selected", |session| session.label.as_str()),
            None => "No session selected",
        }
    }

    /// Visible label of one stable session, including unavailable fallback.
    #[must_use]
    pub fn label_for_session(&self, session: SessionId) -> &str {
        self.session_label(Some(session))
    }
}

fn garden_workspace_index(
    workspace: WorkspaceId,
    sessions: Option<&[widgets::garden::GardenSession]>,
) -> BTreeMap<SessionId, WorkspaceId> {
    sessions.map_or_else(BTreeMap::new, |sessions| {
        sessions
            .iter()
            .map(|session| (session.id, workspace))
            .collect()
    })
}

/// The session the right pane previews.
///
/// Switch owns sidebar navigation, so its right pane follows the cursor: moving
/// it is how the user looks at another session before choosing to act on it.
/// Closeup and the `+ new session` action row show the command target instead.
/// Opening Director does not change this background projection: the drawer is a
/// foreground surface, so the visible Switch pane continues to describe the
/// selected row. `WorkspaceRuntime::preview_pane` resolves the same session so
/// the tab strip and the header name one session.
fn preview_session(state: &AppState) -> Option<SessionId> {
    let crate::usecase::application::controller::Route::Home(mode) = state.route();
    if mode == HomeMode::Switch
        && let Selection::Target(Target::Session(session)) = state.selected()
    {
        return Some(session);
    }
    state.active()
}

fn pane_tab_label(tab: &PaneTab) -> String {
    match tab {
        // Interrupted history is labelled from the closed provider vocabulary
        // only, so no provider-native identity can reach the tab strip.
        PaneTab::Interrupted(pane) => match pane.resuming {
            Some(_) => format!(
                "{} (resuming)",
                crate::usecase::application::interrupted_tab::provider_label(pane.tab.provider)
            ),
            None => pane.tab.safe_label(),
        },
        PaneTab::InterruptedTerminal(pane) => match pane.resuming {
            Some(_) => "Terminal (resuming)".to_owned(),
            None => pane.tab.safe_label(),
        },
        PaneTab::Pending(pending) => match pending.kind {
            PaneKind::Terminal => "Terminal".to_owned(),
            PaneKind::Agent => "Agent".to_owned(),
            PaneKind::Diff => "Diff".to_owned(),
        },
        PaneTab::Live(live) => match live.kind {
            PaneKind::Terminal => "Terminal".to_owned(),
            PaneKind::Agent => "Agent".to_owned(),
            PaneKind::Diff => "Diff".to_owned(),
        },
        PaneTab::Ready(ready) => match ready.kind {
            PaneKind::Diff => "Diff".to_owned(),
            PaneKind::Terminal | PaneKind::Agent => "Pane".to_owned(),
        },
    }
}

fn pane_tab_selected(tab: &PaneTab, selection: &PaneSelection) -> bool {
    // Each tab kind carries its own stable selection key, so comparing keys is
    // enough: a mismatched kind or identity simply compares unequal.
    *selection == PaneSelection::Tab(tab.selection())
}

/// Workspace 画面でキーボードが操作する対象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// セッション一覧から操作対象を選ぶ。
    Switch,
    /// 選択中セッションのタブやアクションを操作する。
    Closeup,
}

impl Mode {
    const ALL: [Self; 2] = [Self::Switch, Self::Closeup];

    fn label(self) -> &'static str {
        match self {
            Self::Switch => "Switch",
            Self::Closeup => "Closeup",
        }
    }
}
/// Daemon-authoritative session cache backing the controller Home projection.
///
/// Home row state, selection, input, and rendering live in the controller
/// (`AppState`/`render_home`); this view only holds the registry record, the
/// session records, their stable identities, and daemon-owned lifecycle/role
/// projections. Frame-local metrics and Git observations live in the
/// application-layer `MetricsProjection` instead of this view cache.
#[derive(Debug, Clone)]
pub struct Workspace {
    record: WorkspaceRecord,
    state: WorkspaceState,
    /// Stable daemon session identities, aligned with `state.sessions`.
    session_ids: Vec<SessionId>,
    /// Daemon-authoritative lifecycle projection by stable ID. Non-persistent;
    /// refreshed from each lifecycle snapshot. A session absent from this map
    /// is treated as `Available`.
    session_lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
    /// Non-persistent safe role metadata from the daemon snapshot.
    session_roles: BTreeMap<SessionId, SessionRoleProjection>,
    /// Daemon-authoritative sessions pinned with keep-alive.
    session_keep_alives: BTreeSet<SessionId>,
    /// Daemon-observed highest-priority live phase across root runtimes.
    root_agent_phase: Option<AgentPhase>,
    /// Monotonic generation of daemon-derived row material. It is a cache key,
    /// never an authority; the records and stable IDs above remain the `SSoT`.
    material_revision: u64,
}

impl Workspace {
    /// Build the cache from daemon-authoritative workspace state and session
    /// identities. The identities fence pane requests and completions.
    ///
    /// # Panics
    ///
    /// Panics when the daemon session records and identities are not aligned or
    /// an identity occurs more than once.
    #[must_use]
    pub fn with_runtime_ids(
        workspace: WorkspaceRecord,
        state: WorkspaceState,
        session_ids: Vec<SessionId>,
    ) -> Self {
        assert!(
            runtime_identities_are_valid(state.sessions.len(), &session_ids),
            "daemon session records and identities must be aligned and unique"
        );
        Self {
            record: workspace,
            state,
            session_ids,
            session_lifecycles: BTreeMap::new(),
            session_roles: BTreeMap::new(),
            session_keep_alives: BTreeSet::new(),
            root_agent_phase: None,
            material_revision: 0,
        }
    }

    /// workspace 名。
    #[must_use]
    pub fn name(&self) -> &str {
        &self.record.name
    }

    /// workspace の絶対パス。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.record.path
    }

    /// セッション一覧。
    #[must_use]
    pub fn sessions(&self) -> &[SessionRecord] {
        &self.state.sessions
    }

    /// Daemon identities aligned with [`Self::sessions`].
    #[must_use]
    pub fn session_ids(&self) -> &[SessionId] {
        &self.session_ids
    }

    /// Replace sidebar rows and their daemon-issued runtime identities from one
    /// lifecycle snapshot. The vectors are aligned by snapshot order; names
    /// remain display-only and are never used to recover an identity.
    ///
    /// # Panics
    ///
    /// Panics when the daemon session records and identities are not aligned or
    /// an identity occurs more than once.
    pub fn replace_sessions_with_runtime_ids(
        &mut self,
        sessions: Vec<SessionRecord>,
        session_ids: Vec<SessionId>,
    ) {
        assert!(
            runtime_identities_are_valid(sessions.len(), &session_ids),
            "daemon session records and identities must be aligned and unique"
        );
        let changed = self.state.sessions != sessions || self.session_ids != session_ids;
        self.state.sessions = sessions;
        self.session_ids = session_ids;
        if changed {
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    /// Replace the daemon-authoritative lifecycle projection keyed by stable ID.
    pub fn set_session_lifecycles(
        &mut self,
        lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
    ) {
        if self.session_lifecycles != lifecycles {
            self.session_lifecycles = lifecycles;
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    /// The lifecycle projection keyed by stable ID, joined onto each observed
    /// row before `project_sessions` applies controller-owned material.
    #[must_use]
    pub fn session_lifecycles(&self) -> &BTreeMap<SessionId, SessionLifecycleProjection> {
        &self.session_lifecycles
    }

    /// Replace role metadata and group session rows by their saved parentage.
    ///
    /// # Panics
    ///
    /// Panics if the internal record/identity alignment invariant is violated.
    pub fn set_session_roles(&mut self, roles: BTreeMap<SessionId, SessionRoleProjection>) {
        if self.session_roles != roles {
            self.session_roles = roles;
            self.material_revision = self.material_revision.saturating_add(1);
        }
        // Each snapshot replaces rows in daemon order, even when role metadata
        // is unchanged. Group descendants before publishing IDs to navigation
        // and records to rendering, keeping both projections aligned.
        let order = organization_order(&self.session_ids, &self.session_roles);
        if order != self.session_ids {
            let mut records = std::mem::take(&mut self.state.sessions)
                .into_iter()
                .zip(self.session_ids.iter().copied())
                .map(|(record, id)| (id, record))
                .collect::<HashMap<_, _>>();
            self.state.sessions = order
                .iter()
                .map(|id| records.remove(id).expect("ordered session has a record"))
                .collect();
            self.session_ids = order;
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    #[must_use]
    pub fn session_roles(&self) -> &BTreeMap<SessionId, SessionRoleProjection> {
        &self.session_roles
    }

    /// Replace the daemon-observed highest-priority live root Agent phase.
    pub fn set_root_agent_phase(&mut self, phase: Option<AgentPhase>) {
        if self.root_agent_phase != phase {
            self.root_agent_phase = phase;
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    #[must_use]
    pub const fn root_agent_phase(&self) -> Option<AgentPhase> {
        self.root_agent_phase
    }

    /// Replace the daemon-authoritative set of keep-alive pinned sessions.
    pub fn set_session_keep_alives(&mut self, keep_alives: BTreeSet<SessionId>) {
        if self.session_keep_alives != keep_alives {
            self.session_keep_alives = keep_alives;
            self.material_revision = self.material_revision.saturating_add(1);
        }
    }

    #[must_use]
    pub fn session_keep_alives(&self) -> &BTreeSet<SessionId> {
        &self.session_keep_alives
    }

    #[must_use]
    pub const fn material_revision(&self) -> u64 {
        self.material_revision
    }

    /// The workspace record passed to the daemon lifecycle command port.
    #[must_use]
    pub fn record(&self) -> &WorkspaceRecord {
        &self.record
    }
}

/// Stable preorder: preserve snapshot order among roots and siblings, while
/// keeping each subtree together. Missing parents are roots; cycles are visited
/// once through the fallback seeds, without recursion or losing any session.
fn organization_order(
    ids: &[SessionId],
    roles: &BTreeMap<SessionId, SessionRoleProjection>,
) -> Vec<SessionId> {
    let known = ids.iter().copied().collect::<BTreeSet<_>>();
    let mut children = BTreeMap::<Option<SessionId>, Vec<SessionId>>::new();
    for id in ids {
        let parent = roles
            .get(id)
            .and_then(|role| role.parent_session_id)
            .filter(|parent| parent != id && known.contains(parent));
        children.entry(parent).or_default().push(*id);
    }
    let mut emitted = BTreeSet::new();
    let mut ordered = Vec::with_capacity(ids.len());
    for seed in children.get(&None).into_iter().flatten().chain(ids) {
        let mut pending = vec![*seed];
        while let Some(id) = pending.pop() {
            if !emitted.insert(id) {
                continue;
            }
            ordered.push(id);
            if let Some(descendants) = children.get(&Some(id)) {
                pending.extend(descendants.iter().rev().copied());
            }
        }
    }
    ordered
}

// ── header ──────────────────────────────────────────────────────────────────

/// Mode labels use compact Nerd Font glyphs when configured and readable text
/// alone in fallback mode; the active mode alone receives the accent style.
fn mode_toggle(current: Mode, icon_mode: IconMode) -> String {
    Mode::ALL
        .iter()
        .map(|mode| {
            let name = mode.label().to_ascii_lowercase();
            let label = match (icon_mode, mode) {
                (IconMode::NerdFont, Mode::Switch) => format!("{SWITCH_ICON} {name}"),
                (IconMode::NerdFont, Mode::Closeup) => format!("{CLOSEUP_ICON} {name}"),
                (IconMode::Text, _) => name,
            };
            if *mode == current {
                Role::Accent.style().bold().paint(&label)
            } else {
                Style::new().dim().paint(&label)
            }
        })
        .collect::<Vec<_>>()
        .join("  ")
}

/// Clickable Home-header actions. Rendering and hit-testing are projected by the
/// same [`HomeHeaderLayout`], so notice/button ranges cannot drift from CJK or
/// narrow-width clipping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeHeaderAction {
    RootTerminal,
    Director,
    Decisions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HomeHeaderLayout {
    line: String,
    actions: Vec<(HomeHeaderAction, std::ops::Range<usize>)>,
}

impl HomeHeaderLayout {
    fn action_at(&self, column: usize) -> Option<HomeHeaderAction> {
        self.actions
            .iter()
            .find_map(|(action, range)| range.contains(&column).then_some(*action))
    }
}

/// Resolve a header click with the exact layout used by [`render_home`].
#[must_use]
pub fn home_header_action_at(
    width: usize,
    home: &HomeProjection,
    column: u16,
    row: u16,
) -> Option<HomeHeaderAction> {
    (row == 0)
        .then(|| home_header_layout(width, home).action_at(usize::from(column)))
        .flatten()
}

fn project_workspace_drawers(
    state: &AppState,
) -> (
    Option<DirectorDrawerProjection>,
    Option<RootTerminalDrawerProjection>,
) {
    use crate::usecase::application::controller::WorkspaceDrawerFocus;

    let focus = state.workspace_drawer_focus();
    let director = state
        .director_drawer_open()
        .then(|| DirectorDrawerProjection {
            focused: focus == Some(WorkspaceDrawerFocus::Director),
            ..DirectorDrawerProjection::default()
        });
    let root_terminal = state
        .root_terminal_drawer_open()
        .then(|| RootTerminalDrawerProjection {
            focused: focus == Some(WorkspaceDrawerFocus::Terminal),
            ..RootTerminalDrawerProjection::default()
        });
    (director, root_terminal)
}

fn header_drawer_button(icon: char, label: &str, focused: bool) -> String {
    let text = format!("[ {icon} {label} ]");
    if focused {
        Role::Accent.style().bold().reverse().paint(&text)
    } else {
        Style::new().dim().paint(&text)
    }
}

fn director_header_button(status: DirectorHeaderStatus, focused: bool) -> String {
    let attention = status.attention();
    let text = if attention > 0 {
        format!("[ {DIRECTOR_ICON} Director !{attention} ]")
    } else if status.running > 0 {
        format!("[ {DIRECTOR_ICON} Director ·{} ]", status.running)
    } else {
        format!("[ {DIRECTOR_ICON} Director ]")
    };
    if focused {
        Role::Accent.style().bold().reverse().paint(&text)
    } else if attention > 0 {
        Role::Warning.style().bold().paint(&text)
    } else if status.running > 0 {
        Role::Accent.style().paint(&text)
    } else {
        Style::new().dim().paint(&text)
    }
}

fn home_header_layout(width: usize, home: &HomeProjection) -> HomeHeaderLayout {
    let icons = icon_set(home.icon_mode);
    let mode = match home.mode {
        HomeMode::Switch => Mode::Switch,
        HomeMode::Closeup => Mode::Closeup,
    };
    // The drawer button reads as one more entry in the same right-hand strip as
    // the mode toggle, so it follows the toggle's active/inactive contrast: the
    // accent belongs to whatever is currently in front. A closed or unfocused
    // drawer is dim like an unselected mode when idle, surfaces subtle accent /
    // warning counts when Director or delegated children are active or need
    // attention, and takes accent plus reverse when focused.
    let director = director_header_button(
        home.director_header_status,
        home.director_drawer
            .as_ref()
            .is_some_and(|drawer| drawer.focused),
    );
    // The badge stays while any decision is pending, so a decision that was
    // seen in the list but not answered is still discoverable. Unread
    // decisions are emphasized in bold.
    let pending_notice_candidates = if home.decisions.is_empty() {
        Vec::new()
    } else {
        let style = if home.unread_decision_ids.is_empty() {
            Role::Warning.style()
        } else {
            Role::Warning.style().bold()
        };
        let count = home.decisions.len();
        vec![
            style.paint(&format!("{} Reply needed ({count})", icons.decision)),
            style.paint(&format!("{} Reply ({count})", icons.decision)),
            style.paint(&format!("!{count}")),
        ]
    };
    let saved_answers_notice = (home.decisions.is_empty() && !home.decision_answers.is_empty())
        .then(|| {
            Style::new()
                .dim()
                .paint(&format!("Saved answers ({})", home.decision_answers.len()))
        });
    let root_terminal = header_drawer_button(
        ROOT_TERMINAL_ICON,
        "Shell",
        home.root_terminal_drawer
            .as_ref()
            .is_some_and(|drawer| drawer.focused),
    );
    let mode = mode_toggle(mode, home.icon_mode);

    // Preserve Director first, then pending `Reply needed (N)` (compacting to
    // `Reply (N)` or `!N` on very narrow headers) so narrow terminals never
    // hide actionable prompts behind secondary controls, then Shell, mode, and
    // finally non-urgent `Saved answers (N)`.
    let mut used = widgets::display_width(&director);
    let mut try_admit = |segment: String| -> Option<String> {
        let segment_width = widgets::display_width(&segment);
        (used.saturating_add(2).saturating_add(segment_width) <= width).then(|| {
            used += 2 + segment_width;
            segment
        })
    };
    let mut admitted_notice = pending_notice_candidates
        .into_iter()
        .find_map(&mut try_admit);
    let admitted_terminal = try_admit(root_terminal);
    let admitted_mode = try_admit(mode);
    if admitted_notice.is_none() {
        admitted_notice = saved_answers_notice.and_then(&mut try_admit);
    }
    let mut right_segments = Vec::with_capacity(4);
    if let Some(notice) = admitted_notice {
        right_segments.push((Some(HomeHeaderAction::Decisions), notice));
    }
    if let Some(mode) = admitted_mode {
        right_segments.push((None, mode));
    }
    if let Some(root_terminal) = admitted_terminal {
        right_segments.push((Some(HomeHeaderAction::RootTerminal), root_terminal));
    }
    right_segments.push((Some(HomeHeaderAction::Director), director));

    if used > width {
        let button = widgets::clip_to_width(&right_segments.last().expect("button").1, width);
        let button_width = widgets::display_width(&button);
        return HomeHeaderLayout {
            line: widgets::pad_to_width(&button, width),
            actions: (button_width > 0)
                .then_some((HomeHeaderAction::Director, 0..button_width))
                .into_iter()
                .collect(),
        };
    }

    let right_width = used;
    let left_width = width.saturating_sub(right_width);
    let mut line = " ".repeat(left_width);
    let mut actions = Vec::new();
    let mut cursor = left_width;
    for (index, (action, segment)) in right_segments.into_iter().enumerate() {
        if index > 0 {
            line.push_str("  ");
            cursor += 2;
        }
        let segment_width = widgets::display_width(&segment);
        if let Some(action) = action {
            actions.push((action, cursor..cursor + segment_width));
        }
        line.push_str(&segment);
        cursor += segment_width;
    }
    HomeHeaderLayout { line, actions }
}

/// Header の下に呼吸できる余白を作る全幅の空行。
fn header_spacer(width: usize) -> String {
    " ".repeat(width)
}

// ── left pane: session menu ─────────────────────────────────────────────────

/// Git summary columns are sized once for the entire sidebar.  This keeps the
/// time, commit, and line-count cells at the same positions for every session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SidebarDiffColumns {
    ahead: usize,
    behind: usize,
    added: usize,
    removed: usize,
}

fn sidebar_diff_columns(
    session_ids: &[SessionId],
    diffs: &BTreeMap<SessionId, GitDiff>,
) -> SidebarDiffColumns {
    session_ids.iter().filter_map(|id| diffs.get(id)).fold(
        SidebarDiffColumns::default(),
        |columns, diff| SidebarDiffColumns {
            ahead: columns.ahead.max(decimal_digits(diff.ahead)),
            behind: columns.behind.max(decimal_digits(diff.behind)),
            added: columns.added.max(decimal_digits(diff.added)),
            removed: columns.removed.max(decimal_digits(diff.removed)),
        },
    )
}

fn decimal_digits(mut value: usize) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

fn sidebar_metadata(
    metadata: &str,
    diff: Option<&GitDiff>,
    columns: SidebarDiffColumns,
    pr: Option<&str>,
    pr_width: usize,
    width: usize,
    dim: bool,
) -> String {
    let diff_width = sidebar_git_summary_width(columns);
    let diff = if diff_width == 0 {
        String::new()
    } else {
        diff.map_or_else(
            || " ".repeat(diff_width),
            |diff| git_diff_text(diff, columns, dim),
        )
    };
    let pr_badge = pr.map(|pr| Role::Info.style().underline().paint(pr));
    let pr = pr_badge.as_ref().map_or_else(
        || " ".repeat(pr_width),
        |badge| {
            format!(
                "{}{}",
                " ".repeat(pr_width.saturating_sub(widgets::display_width(badge))),
                badge
            )
        },
    );
    let separator = usize::from(diff_width > 0 && pr_width > 0);
    let right_width = diff_width + separator + pr_width;
    let right = if separator == 0 {
        format!("{diff}{pr}")
    } else {
        format!("{diff} {pr}")
    };
    let available = width;
    if right_width > available {
        let priority = pr_badge.as_deref().unwrap_or(&diff);
        let clipped = widgets::clip_to_width(priority, available);
        let gap = available.saturating_sub(widgets::display_width(&clipped));
        return format!("{}{clipped}", " ".repeat(gap));
    }
    let prefix = widgets::clip_to_width(metadata, available.saturating_sub(right_width));
    let gap = available
        .saturating_sub(widgets::display_width(&prefix))
        .saturating_sub(right_width);
    format!("{prefix}{}{right}", " ".repeat(gap))
}

fn sidebar_pr_width(sessions: &[ProjectedSession], icon_mode: IconMode) -> usize {
    sessions
        .iter()
        .filter_map(|session| pr_summary(session.pr_count, icon_mode))
        .map(|summary| widgets::display_width(&summary))
        .max()
        .unwrap_or_default()
        .max(PR_RESERVE_WIDTH)
}

fn sidebar_git_summary_width(columns: SidebarDiffColumns) -> usize {
    if columns == SidebarDiffColumns::default() {
        return 0;
    }
    let commits = usize::from(columns.ahead > 0) * (columns.ahead + 1)
        + usize::from(columns.ahead > 0 && columns.behind > 0)
        + usize::from(columns.behind > 0) * (columns.behind + 1);
    let lines = columns.added + columns.removed + 5;
    commits + lines + usize::from(commits > 0)
}

fn git_diff_text(diff: &GitDiff, columns: SidebarDiffColumns, dim: bool) -> String {
    let commit_style = |color| {
        let style = Style::new().fg(color);
        if dim { style.dim() } else { style }
    };
    let commits = match (columns.ahead > 0, columns.behind > 0) {
        (true, true) => format!(
            "{} {}",
            commit_style(Color::Cyan).paint(&format!(
                "↑{:>width$}",
                diff.ahead,
                width = columns.ahead
            )),
            commit_style(Color::Magenta).paint(&format!(
                "↓{:>width$}",
                diff.behind,
                width = columns.behind
            )),
        ),
        (true, false) => commit_style(Color::Cyan).paint(&format!(
            "↑{:>width$}",
            diff.ahead,
            width = columns.ahead
        )),
        (false, true) => commit_style(Color::Magenta).paint(&format!(
            "↓{:>width$}",
            diff.behind,
            width = columns.behind
        )),
        (false, false) => String::new(),
    };
    let success = if dim {
        Role::Success.style().dim()
    } else {
        Role::Success.style()
    };
    let danger = if dim {
        Role::Danger.style().dim()
    } else {
        Role::Danger.style()
    };
    let lines = format!(
        "{} {}",
        success.paint(&format!("+ {:>added$}", diff.added, added = columns.added)),
        danger.paint(&format!(
            "- {:>removed$}",
            diff.removed,
            removed = columns.removed
        )),
    );
    if commits.is_empty() {
        lines
    } else {
        format!("{commits} {lines}")
    }
}

/// Fold the joined Home rows into the workspace's running / waiting / failed
/// counts.
///
/// Both inputs are daemon-authoritative and already on this frame: the
/// per-session lifecycle joined onto [`ProjectedSession`] from the lifecycle
/// snapshot, and the session-scope Agent phase the controller aggregates from the
/// daemon's phase reports. The classification itself lives in
/// [`usagi_core::usecase::session_state`], beside the phase aggregation it reuses,
/// so the rule is stated once instead of in a view.
fn session_state_counts(state: &AppState, sessions: &[ProjectedSession]) -> SessionStateCounts {
    let classified = sessions
        .iter()
        .map(|session| {
            (
                session.lifecycle,
                state.phase_for(Target::Session(session.id)).aggregation(),
            )
        })
        .collect::<Vec<_>>();
    SessionStateCounts::tally(&classified)
}

/// The mascot sidecar line summarising session state, or `None` when there is
/// nothing to summarise.
///
/// A class with no session is omitted rather than drawn as `0`, and an entirely
/// quiet workspace (no session at all included) yields no line, so the sidecar
/// stays as short as the news it carries. The line is independent of
/// [`DaemonMetrics`]: it is drawn even while the daemon observation is
/// unavailable.
fn session_state_sidecar(counts: SessionStateCounts) -> Option<String> {
    if counts.is_empty() {
        return None;
    }
    // Role vocabulary is the theme's own: running is Success, waiting is
    // Warning, a failed checkout is Danger.
    let segments = [
        (counts.running, "run", Role::Success),
        (counts.waiting, "wait", Role::Warning),
        (counts.failed, "fail", Role::Danger),
    ]
    .into_iter()
    .filter(|(count, _, _)| *count > 0)
    .map(|(count, label, role)| role.style().paint(&format!("{label} {count}")))
    .collect::<Vec<_>>();
    Some(segments.join(" "))
}

#[cfg(test)]
fn mascot_metrics(metrics: Option<&DaemonMetrics>, frame: usize) -> Vec<String> {
    mascot_metrics_with_icon_mode(metrics, frame, IconMode::default())
}

fn mascot_metrics_with_icon_mode(
    metrics: Option<&DaemonMetrics>,
    frame: usize,
    icon_mode: IconMode,
) -> Vec<String> {
    let icons = icon_set(icon_mode);
    metrics.map_or_else(
        || {
            // Replace exactly one character in the status text while sweeping;
            // this keeps the label's layout stable instead of appending a rail.
            let waiting = widgets::shimmer_text_with(
                "waiting daemon",
                frame,
                widgets::Shimmer {
                    style: Style::new().fg(Color::White).bold(),
                    base_style: Style::new().fg(Color::White).dim(),
                    speed: 5,
                },
            );
            vec![waiting]
        },
        |metrics| {
            let cpu_label = format!("{} {}%", icons.cpu, metrics.cpu_percent_hundredths / 100);
            let cpu = load_style(u64::from(metrics.cpu_percent_hundredths), 3_000, 12_000)
                .paint(&cpu_label);
            let memory = load_style(metrics.resident_memory_bytes, 512 * MEBIBYTE, 2 * GIBIBYTE)
                .paint(&format!(
                    "{} {}",
                    icons.memory,
                    format_memory(metrics.resident_memory_bytes)
                ));
            // The sidecar is bottom-aligned beside the rabbit, so the Agent
            // concurrency row goes *above* the process row: the CPU/memory line
            // keeps the bottom position it has drawn at since it was introduced,
            // and the session-state summary stays the topmost line.
            vec![
                agent_concurrency_row_with_icon_mode(metrics.agent_concurrency, icon_mode),
                format!("{cpu} {memory}"),
            ]
        },
    )
}

/// The sidecar's Agent concurrency row: how many of the daemon's Agent
/// concurrency slots are in use, over the limit it admits from.
///
/// Both numbers come from the daemon's own admission authority
/// ([`DaemonMetrics::agent_concurrency`]); this view never counts runtimes itself
/// and never restates the daemon's limit. It is the **Agent** pool, not the
/// generic terminal capacity.
///
/// `None` means the daemon reported nothing (a peer older than metrics schema 3),
/// which is drawn as a dash so it cannot be read as an idle `0`.
#[cfg(test)]
fn agent_concurrency_row(concurrency: Option<AgentConcurrency>) -> String {
    agent_concurrency_row_with_icon_mode(concurrency, IconMode::default())
}

fn agent_concurrency_row_with_icon_mode(
    concurrency: Option<AgentConcurrency>,
    icon_mode: IconMode,
) -> String {
    let agent_icon = icon_set(icon_mode).agents;
    // The mascot row is pink, so a calm value sets white explicitly for the same
    // reason `load_style` does.
    let calm = Style::new().fg(Color::White).dim();
    match concurrency {
        None => calm.paint(&format!("{agent_icon} {UNREPORTED}")),
        Some(concurrency) => {
            let style = if concurrency.is_saturated() {
                // The next Agent launch is refused, which is worth the strongest
                // colour the sidecar has.
                Role::Danger.style()
            } else if concurrency.reaches_fraction(3, 4) {
                Role::Warning.style()
            } else {
                calm
            };
            style.paint(&format!(
                "{agent_icon} {}/{}",
                concurrency.in_use, concurrency.limit
            ))
        }
    }
}

/// mascot の sidecar に出す行を上から順に組む。
///
/// sidecar はうさぎの 3 行に対して最大 3 行を許すため、health・session 件数・metrics の
/// 3 行が揃っても mascot の予約行数（[`widgets::mascot::MascotBlock::reserved_rows`]）は
/// 変わらない。health の badge は「異常時だけ」の行なので最上段に置き、常設の
/// 件数・metrics 行の上へ載せる。**health が `Ok` のときの戻り値は health 導入前と同一である。**
#[cfg(test)]
fn sidecar_labels(
    width: usize,
    metrics: Option<&DaemonMetrics>,
    health: DaemonHealth,
    session_states: SessionStateCounts,
) -> Vec<String> {
    sidecar_labels_with_icon_mode(width, metrics, health, session_states, IconMode::default())
}

fn sidecar_labels_with_icon_mode(
    width: usize,
    metrics: Option<&DaemonMetrics>,
    health: DaemonHealth,
    session_states: SessionStateCounts,
    icon_mode: IconMode,
) -> Vec<String> {
    let badge = health_badge(health, width);
    // session 件数は lifecycle / phase projection だけから決まるので、daemon の観測が
    // 無くても出る。
    let counts = session_state_sidecar(session_states);
    // 観測が無いときは Agent concurrency 行も CPU / メモリ行も出さない（metrics 導入前と
    // 同じ静けさ）。health だけが非 Ok なら badge 行だけが出る。
    let mut metric_rows = metrics
        .map_or_default(|metrics| mascot_metrics_with_icon_mode(Some(metrics), 0, icon_mode));
    // 供給元は 4 つあるが、sidecar はうさぎの 3 行にしか載らない。4 つとも語ることが
    // あるときは **Agent concurrency 行が譲る**。異常な daemon の方が急を要する報せで
    // あり、ここで明示的に落としておかないと widget の `take(3)` が代わりに最下段の
    // CPU / メモリ行を無言で捨てる（[`widgets::mascot::sidebar_block_with_sidecar`]）。
    if badge.is_some() && counts.is_some() && metric_rows.len() > 1 {
        metric_rows.remove(0);
    }
    let mut labels = Vec::new();
    labels.extend(badge);
    labels.extend(counts);
    labels.extend(metric_rows);
    labels
}

/// daemon health の 1 行。診断だけを短く伝え、raw な出力・path・secret は載せない。
///
/// 幅が足りなければ記号 1 文字へ縮退し、記号すら置けない幅では行を出さない。
fn health_badge(health: DaemonHealth, width: usize) -> Option<String> {
    let reason = health.reason()?;
    let budget = width.saturating_sub(SIDECAR_GUTTER);
    let glyph = HEALTH_GLYPH.to_string();
    if budget < widgets::display_width(&glyph) {
        return None;
    }
    let text = format!("{HEALTH_GLYPH} {}", health_reason_label(reason));
    let label = if widgets::display_width(&text) <= budget {
        text
    } else {
        glyph
    };
    let style = if health.level() == HealthLevel::Danger {
        Role::Danger.style().bold()
    } else {
        Role::Warning.style().bold()
    };
    Some(style.paint(&label))
}

/// 閉じた理由 enum から表示文言へ。free text を通さないため、raw output は載り得ない。
const fn health_reason_label(reason: HealthReason) -> &'static str {
    match reason {
        HealthReason::DaemonUnresponsive => "daemon unresponsive",
        HealthReason::MetricsStalled => "metrics lag",
        HealthReason::TerminalOutputDropped => "output dropped",
        HealthReason::TerminalBackpressure => "output backed up",
        HealthReason::PrScanIncomplete => "PR scan partial",
        HealthReason::MetricsUpdatesDropped => "updates dropped",
        HealthReason::BackgroundWorkerStopped => "worker stopped",
    }
}

fn load_style(value: u64, busy: u64, hot: u64) -> Style {
    if value >= hot {
        Role::Danger.style()
    } else if value >= busy {
        Role::Warning.style()
    } else {
        // The mascot row is pink. Set white explicitly so a calm metric does
        // not inherit that outer foreground colour before becoming dim.
        Style::new().fg(Color::White).dim()
    }
}

fn format_memory(bytes: u64) -> String {
    if bytes >= GIBIBYTE {
        let gibibytes = bytes / GIBIBYTE;
        let tenths = bytes % GIBIBYTE * 10 / GIBIBYTE;
        format!("{gibibytes}.{tenths}GiB")
    } else {
        format!("{}MiB", bytes / MEBIBYTE)
    }
}

// ── right pane: closeup ─────────────────────────────────────────────────────

// ── composition ─────────────────────────────────────────────────────────────

/// Pins a right-pane footer while preserving one blank breathing row above it.
/// Tiny terminals degrade to a footer-only row rather than overflowing.
fn with_footer_gap(mut rows: Vec<String>, height: usize, footer: String) -> Vec<String> {
    if height == 0 {
        return Vec::new();
    }
    if height == 1 {
        return vec![footer];
    }
    let body_cap = height - 2;
    rows.truncate(body_cap);
    rows.resize(body_cap, String::new());
    rows.push(String::new());
    rows.push(footer);
    rows
}

/// Convert a frame-cell pointer position into the retained-terminal viewport row
/// and column currently rendered in the right pane, or `None` when the pointer is
/// outside the live content window. `rows_len` and `scroll` describe the same
/// bottom-anchored window [`widgets::live_terminal`] draws, so a drag maps back to
/// the exact cell under the cursor. This shares the pane geometry (chrome rows,
/// split, content window) with [`render_home`] rather than duplicating it.
#[must_use]
pub fn terminal_point_at(
    raw_height: usize,
    raw_width: usize,
    rows_len: usize,
    scroll: usize,
    column: u16,
    row: u16,
) -> Option<TerminalPoint> {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    let split = panes::split(width, LEFT_WIDTH);
    // The divider occupies one column between the panes.
    let right_left = split.left.saturating_add(1);
    let body_height = height.saturating_sub(CHROME_ROWS);
    let content_cap = body_height.saturating_sub(
        widgets::live_terminal::RIGHT_PANE_CONTENT_TOP + widgets::live_terminal::FOOTER_ROWS,
    );
    widgets::live_terminal::retained_point_at(
        widgets::live_terminal::ViewportGeometry {
            left: right_left,
            top: CHROME_ROWS + widgets::live_terminal::RIGHT_PANE_CONTENT_TOP,
            rows: content_cap,
            cols: split.right,
        },
        rows_len,
        scroll,
        column,
        row,
    )
}

/// Resolve a click on the right-pane chip row to its displayed tab index.
///
/// This uses the same normalized frame geometry, pane split, prefix, and tab
/// widget arithmetic as [`render_home`]. Foreground-surface ownership remains a
/// runtime concern: callers must reject clicks while Switch or an overlay owns
/// input.
#[must_use]
pub fn right_pane_tab_at(
    raw_height: usize,
    raw_width: usize,
    home: &HomeProjection,
    column: u16,
    row: u16,
) -> Option<usize> {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    if usize::from(row) != CHROME_ROWS || usize::from(row) >= height || home.pane_tabs.is_empty() {
        return None;
    }
    let split = panes::split(width, LEFT_WIDTH);
    let right_left = split.left.saturating_add(1);
    let right_column = usize::from(column).checked_sub(right_left)?;
    let header = format!(" {}", home.preview_label());
    let tabs = home
        .pane_tabs
        .iter()
        .map(|tab| widgets::session_tab::Tab {
            label: &tab.label,
            selected: tab.selected,
            pending_frame: tab.pending.then_some(home.mascot_tick),
        })
        .collect::<Vec<_>>();
    widgets::session_tab::tab_at(split.right, &header, &tabs, right_column)
}

/// Whether an inventory state still owns a Closeup tab and its display phase.
/// Only a live process can carry a more precise lifecycle hook report.
///
/// `None` means the runtime is gone: `Exited` / `Reclaimed` were closed and
/// `Unavailable` (spawn failure, unprovable ownership) never became attachable.
/// None of the three is an interrupted tab either, so drawing them would put a
/// rabbit and a sidebar glyph on an Agent the user cannot open.
pub(crate) fn present_agent_phase(
    state: AgentRuntimeInventoryState,
    reported_phase: Option<AgentPhase>,
) -> Option<AgentPhase> {
    match state {
        AgentRuntimeInventoryState::Reserved => Some(AgentPhase::Ready),
        AgentRuntimeInventoryState::Live => reported_phase.or(Some(AgentPhase::Running)),
        AgentRuntimeInventoryState::Interrupted => Some(AgentPhase::Interrupted),
        AgentRuntimeInventoryState::Sleeping
        | AgentRuntimeInventoryState::Exited
        | AgentRuntimeInventoryState::Reclaimed
        | AgentRuntimeInventoryState::Unavailable => None,
    }
}

/// 壁時計から Garden の animation tick を導く。
///
/// Garden 専用 timer を持たず、frame の素材である `now` だけから決まるので、同じ
/// 時刻の再描画は同じ frame になる。
///
/// 解像度は **1 秒**である。interactive shell は frame material の壁時計を秒へ切り捨てて
/// 再描画を間引くため、それより細かい tick は観測できない（描画されない animation を
/// 定義しても、pose が飛ぶだけで滑らかにはならない）。
fn garden_tick(now: DateTime<Utc>) -> u64 {
    now.timestamp().unsigned_abs() % widgets::garden::ANIMATION_CYCLE_TICKS
}

/// Garden が Home frame を置き換えている frame を、rows と hitbox の両方で返す。
///
/// 描画と hit test の**単一の layout 関数**である。click 解決が座標から session 順を
/// 再計算しないのは、[`render_home_at`] が描いたのと同じ呼び出しが返した
/// `SessionId` 付き rectangle をそのまま使うためで、CJK label・端末 resize・表示上限で
/// click target がずれる余地がない。
///
/// overlay が閉じているか、端末が Garden の最小サイズに満たない場合は `None`（この
/// frame は通常の Home であり、click も通常の Home の hit test に従う）。
fn garden_frame(
    raw_height: usize,
    raw_width: usize,
    home: &HomeProjection,
    now: DateTime<Utc>,
) -> Option<widgets::garden::sidebar::GardenView> {
    let sessions = home.garden_sessions.as_ref()?;
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    widgets::garden::sidebar::render_at(
        height,
        width,
        &home.garden_scope,
        sessions,
        widgets::garden::sidebar::ViewOptions {
            tick: home.garden_tick.unwrap_or_else(|| garden_tick(now)),
            reduced_motion: home.garden_motion.is_reduced(),
            scroll: home.garden_sidebar_scroll,
            pointer: home.garden_pointer,
        },
        now.with_timezone(&chrono::Local).time(),
    )
}

/// Garden を描ける端末サイズか。
///
/// 自動表示の抑止に使う。reducer は overlay と drawer の eligibility だけを持ち、
/// 「何桁・何行あれば庭が描けるか」は renderer の layout 事実なので presentation 側に
/// 置く（高さ 14 行未満・幅 64 桁未満では screen saver で操作可能な一覧を覆わない）。
/// 判定は [`widgets::garden::render`] と同じ正規化サイズで行う。
#[must_use]
pub fn garden_fits(raw_height: usize, raw_width: usize) -> bool {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    height >= widgets::garden::MIN_HEIGHT && width >= widgets::garden::MIN_WIDTH
}

/// Garden 上の click を、frame と同じ layout の hitbox で解決する。
///
/// `None` は「この frame は Garden ではない」で、呼び出し側は通常の Home の hit test
/// を続ける。
///
/// うさぎの rectangle は区画の内側にあり、frame では区画より先に並ぶ。最初に当たった
/// rectangle を採るので、うさぎを押せば `agent` 付きの [`GardenClick::Visit`]、区画の
/// nameplate や余白を押せば session だけの `Visit` になる。
#[must_use]
pub fn garden_click_at(
    raw_height: usize,
    raw_width: usize,
    home: &HomeProjection,
    now: DateTime<Utc>,
    column: u16,
    row: u16,
) -> Option<GardenClick> {
    let frame = garden_frame(raw_height, raw_width, home, now)?;
    let (column, row) = (usize::from(column), usize::from(row));
    if let Some(sidebar) = frame.sidebar
        && column >= sidebar.column
        && column < sidebar.column + sidebar.width
        && row > 0
        && row <= sidebar.footer_row
    {
        if row == sidebar.footer_row {
            let offset = if column < sidebar.column + sidebar.width / 2 {
                sidebar.scroll.saturating_sub(sidebar.page_size)
            } else {
                sidebar
                    .scroll
                    .saturating_add(sidebar.page_size)
                    .min(sidebar.max_scroll)
            };
            return Some(GardenClick::Scroll { offset });
        }
        if !frame
            .hitboxes
            .iter()
            .any(|hitbox| hitbox.contains(column, row))
        {
            return Some(GardenClick::Scroll {
                offset: sidebar.scroll,
            });
        }
    }
    Some(
        frame
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.contains(column, row))
            .and_then(|hitbox| {
                home.garden_workspaces
                    .get(&hitbox.session_id)
                    .copied()
                    .map(|workspace| GardenClick::Visit {
                        workspace,
                        session: hitbox.session_id,
                        agent: hitbox.agent,
                    })
            })
            .unwrap_or(GardenClick::Dismiss),
    )
}

/// Resolve a list scroll against the viewport currently on screen. Wheel input
/// outside the list keeps the ordinary Garden wake-up behavior.
#[must_use]
pub fn garden_scroll_at(
    raw_height: usize,
    raw_width: usize,
    home: &HomeProjection,
    now: DateTime<Utc>,
    lines: isize,
    position: Option<(u16, u16)>,
) -> Option<GardenClick> {
    let sidebar = garden_frame(raw_height, raw_width, home, now)?.sidebar?;
    if let Some((column, row)) = position
        && (usize::from(column) < sidebar.column
            || usize::from(column) >= sidebar.column + sidebar.width
            || row == 0
            || usize::from(row) > sidebar.footer_row)
    {
        return None;
    }
    Some(GardenClick::Scroll {
        offset: sidebar
            .scroll
            .saturating_add_signed(lines)
            .min(sidebar.max_scroll),
    })
}

/// controller projection の Home frame を描く。
///
/// 既存 Workspace view と同じ header / 2-pane geometry / viewport を使う。左側の gutter は
/// navigation cursor と command target を stable [`Selection`] / [`Target`] identity から別々に
/// 投影する。Switch では cursor が優先し、Closeup では cursor を抑止して current marker を残す。
#[must_use]
pub fn render_home(raw_height: usize, raw_width: usize, home: &HomeProjection) -> Vec<String> {
    render_home_at(raw_height, raw_width, home, Utc::now())
}

/// Horizontal band available to the workspace terminal drawer.
///
/// A normally sized Director and the Shell share one composition layer, so the
/// Shell ends where the Director begins. At the narrow breakpoint Director is
/// intentionally full-width; retaining the Shell's normal width there avoids a
/// zero-column PTY and lets the foreground Director occlude it safely.
#[must_use]
pub(crate) fn root_terminal_available_width(
    raw_height: usize,
    raw_width: usize,
    director_open: bool,
) -> usize {
    let (_, width) = widgets::normalize_size(raw_height, raw_width);
    if !director_open {
        return width;
    }
    let director = director_drawer::geometry(raw_height, raw_width);
    if director.full_width {
        width
    } else {
        director.left
    }
}

/// [`render_home`] against an explicit wall clock.
///
/// The sidebar's per-session relative timestamps are the only part of the Home
/// frame that depends on the current time. The interactive shell passes the
/// clock in so that time is part of the frame's material and a redraw can be
/// skipped exactly when nothing — the clock included — has changed (#554).
#[must_use]
pub fn render_home_at(
    raw_height: usize,
    raw_width: usize,
    home: &HomeProjection,
    now: DateTime<Utc>,
) -> Vec<String> {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    // Garden は Home の全幅レイヤーなので、収まるなら frame をそのまま置き換える。
    // 収まらない端末では Garden を開かず Home を保つ（操作できる一覧を警告画面で
    // 覆わない）。
    if let Some(frame) = garden_frame(raw_height, raw_width, home, now) {
        return frame.frame.rows;
    }
    let body_height = height.saturating_sub(CHROME_ROWS);
    let mut frame = Vec::with_capacity(height);
    frame.push(home_header_line(width, home));
    frame.push(home_notice_banner(width, home));
    let director_geometry = home
        .director_drawer
        .as_ref()
        .map(|_| director_drawer::geometry(height, width));
    let root_terminal_width =
        root_terminal_available_width(height, width, director_geometry.is_some());
    // The Shell drawer is an overlay like Director: Home keeps its full body
    // height underneath, so opening it neither reflows the sidebar (the mascot
    // stays on its row) nor looks like a terminal resize.
    let split = panes::split(width, LEFT_WIDTH);
    let right = home_right_pane(body_height, split.right, home);
    frame.extend(panes::join(
        body_height,
        &home_left_pane(body_height, split.left, home, now),
        &right,
        split,
    ));
    // Header, notice, and the full-height body always fill `height` exactly;
    // truncation only guards terminals shorter than the chrome.
    frame.truncate(height);
    // Side-by-side drawers are peers: paint Director's dimmed Home background
    // first, then restore the Shell in its left-hand band. At the narrow
    // full-width breakpoint they overlap, so whichever drawer owns focus paints
    // last on top and input always lands on a visible surface.
    let director_is_full_width = director_geometry.is_some_and(|geometry| geometry.full_width);
    let shell_focused = home
        .root_terminal_drawer
        .as_ref()
        .is_some_and(|drawer| drawer.focused);
    let director_in_front = director_is_full_width && !shell_focused;
    if !director_in_front && let Some(drawer) = &home.director_drawer {
        frame = director_drawer::render_over(height, width, &frame, drawer);
    }
    if !director_in_front && let Some(drawer) = &home.root_terminal_drawer {
        frame = root_terminal_drawer::render_over_for(
            height,
            width,
            root_terminal_width,
            &frame,
            drawer,
        );
    }
    if director_in_front && let Some(drawer) = &home.director_drawer {
        frame = director_drawer::render_over(height, width, &frame, drawer);
    }
    render_home_modals(height, width, home, frame, now)
}

fn render_home_modals(
    height: usize,
    width: usize,
    home: &HomeProjection,
    frame: Vec<String>,
    now: DateTime<Utc>,
) -> Vec<String> {
    if let Some(modal) = &home.overview_modal {
        overview_modal::render_over(height, width, &frame, modal)
    } else if let Some(overview) = &home.session_overview {
        session_overview::render_over(height, width, &frame, overview)
    } else if let Some(modal) = &home.remove_queue {
        remove_modal::render_over(height, width, &frame, modal)
    } else if let Some(modal) = &home.cleanup_queue {
        cleanup_modal::render_over(height, width, &frame, modal)
    } else if let Some(modal) = &home.restore_plan {
        restore_plan_modal::render_over(height, width, &frame, modal)
    } else if let Some(control) = &home.daemon_overlay {
        daemon_modal::render_over(
            height,
            width,
            &frame,
            daemon_modal::DaemonProjection {
                metrics: home.metrics.as_ref(),
                client_build: home.client_build.as_ref(),
                health: home.health.evaluate(now.timestamp_millis()),
                sessions: home.session_states,
                session_total: home.sessions.len(),
                runtimes: home.daemon_runtimes.as_deref(),
                control,
            },
        )
    } else if let Some(overlay) = &home.pr_overlay {
        render_pr_overlay(height, width, &frame, overlay)
    } else if let Some(overlay) = &home.preview_overlay {
        render_preview_overlay(height, width, &frame, overlay)
    } else if let Some(overlay) = &home.diff_overlay {
        diff_modal::render_over(height, width, &frame, overlay)
    } else if let Some(overlay) = &home.decision_overlay {
        decision_modal::render_over(
            height,
            width,
            &frame,
            overlay,
            if overlay.show_answers() {
                &home.decision_answers
            } else {
                &home.decisions
            },
            &home.decision_owners,
        )
    } else if home.closeup_action_visible {
        // Prefer the runtime's persisted action modal (its caret and selection),
        // titled with the active target. Fall back to a fresh modal only for the
        // non-interactive snapshot path that has no runtime input state.
        let modal = home
            .closeup_modal
            .clone()
            .unwrap_or_else(|| CloseupModal::new(home.active_label()))
            .with_session(home.active_label());
        closeup_modal::render_over(height, width, &frame, &modal)
    } else {
        frame
    }
}

/// Compose the Pull Request overlay over `base`. A fetch error renders as a safe
/// unavailable notice; otherwise the list modal is drawn at its selection.
fn render_pr_overlay(
    height: usize,
    width: usize,
    base: &[String],
    overlay: &PrOverlay,
) -> Vec<String> {
    if let Some(error) = overlay.error() {
        return text_overlay::render_over(
            height,
            width,
            base,
            &TextOverlay::new(
                "Pull Request",
                OverlayDocument::Unavailable(error.message.as_str().to_owned()),
            ),
        );
    }
    pr_modal::render_over(
        height,
        width,
        base,
        &PrModal::with_selection(overlay.prs(), overlay.selected()).with_filter(overlay.filter()),
    )
}

/// Compose the file finder or selected text document over `base`.
fn render_preview_overlay(
    height: usize,
    width: usize,
    base: &[String],
    overlay: &PreviewOverlay,
) -> Vec<String> {
    preview_modal::render_over(height, width, base, overlay)
}

/// Apply the inactive treatment whenever the right pane does not own input
/// ([`HomeProjection::right_pane_focused`]). Modals are composed after this
/// frame, preserving their foreground styles.
fn dim_inactive_right_pane(inactive: bool, right: Vec<String>) -> Vec<String> {
    if inactive {
        right
            .into_iter()
            // An inactive preview does not own text input. Drop the live PTY's
            // renderer-only cursor marker as well as dimming its visual cell,
            // otherwise the host cursor (and IME candidate window) still says
            // that the terminal has focus in Switch or behind an overlay.
            .map(|line| widgets::dim_ansi(&line.replace(TERMINAL_CURSOR_MARKER, "")))
            .collect()
    } else {
        right
    }
}

fn home_header_line(width: usize, home: &HomeProjection) -> String {
    home_header_layout(width, home).line
}

fn home_notice_banner(width: usize, home: &HomeProjection) -> String {
    let decision = home
        .decisions
        .iter()
        .find(|item| home.unread_decision_ids.contains(&item.decision_id));
    if let Some(decision) = decision {
        return widgets::clip_to_width(
            &Role::Warning.style().paint(&format!(
                "  {} Reply needed · {}: {}  (click Reply needed)",
                icon_set(home.icon_mode).decision,
                decision_modal::owner_label(decision, &home.decision_owners),
                decision.title
            )),
            width,
        );
    }
    if let Some(notice) = home.notice.as_deref() {
        return widgets::pad_to_width(
            &Style::new()
                .dim()
                .paint(&widgets::clip_to_width(&format!("  {notice}"), width)),
            width,
        );
    }
    header_spacer(width)
}

fn home_left_pane(
    height: usize,
    width: usize,
    home: &HomeProjection,
    now: DateTime<Utc>,
) -> Vec<String> {
    if height == 0 {
        return Vec::new();
    }
    let layout = SidebarLayout::new(height, width, home, now);
    let session_ids = home
        .sessions
        .iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();
    let columns = sidebar_diff_columns(&session_ids, &home.git_diffs);
    let pr_width = sidebar_pr_width(&home.sessions, home.icon_mode);
    let mut lines = Vec::with_capacity(height);
    for row in &layout.rows {
        if let Some(selection) = row.selection {
            lines.extend(
                home_row_lines_at(width, home, selection, columns, pr_width, now)
                    .into_iter()
                    .take(row.height),
            );
        } else {
            let name = home
                .create_pending
                .as_deref()
                .expect("sidebar skeleton rows require a pending create");
            lines.extend(
                create_skeleton_lines(width, name, home.mascot_tick, home.icon_mode)
                    .into_iter()
                    .take(row.height),
            );
        }
    }
    lines.resize(layout.content_capacity, String::new());
    if height == 1 {
        return lines;
    }
    if let Some(mascot) = layout.mascot {
        lines.extend(mascot.rows().iter().cloned());
        lines.push(String::new());
    }
    let (mode, hints) = match home.mode {
        HomeMode::Switch => (
            "[switch]",
            "←→ project / ↑↓ select / Enter closeup / n memo / Ctrl-X force remove / Ctrl-? help",
        ),
        HomeMode::Closeup => (
            "[closeup]",
            "a agent / t terminal / Enter actions / Ctrl-O controls / Ctrl-? help",
        ),
    };
    // Replace only the mode label so arming the leader never moves the hints.
    let dim = Style::new().dim();
    let label = if home.leader_pending {
        Role::Warning
            .style()
            .bold()
            .reverse()
            .paint(&widgets::pad_to_width(
                "Ctrl-O …",
                widgets::display_width(mode),
            ))
    } else {
        dim.paint(mode)
    };
    lines.push(widgets::clip_to_width(
        &format!("{label} {}", dim.paint(hints)),
        width,
    ));
    lines
}

fn home_viewport_start(
    width: usize,
    home: &HomeProjection,
    rows: &[Selection],
    selected: usize,
    capacity: usize,
) -> usize {
    let mut start = 0;
    while start < selected
        && rows[start..=selected]
            .iter()
            .map(|row| home_row_height_at(width, home, *row))
            .sum::<usize>()
            > capacity
    {
        start += 1;
    }
    start
}

/// Rows the create loading skeleton occupies, matching a session row's height so
/// the daemon's landed `session.created` row replaces it without shifting the
/// sidebar.
const CREATE_SKELETON_ROWS: usize = SESSION_ROW_LINES;

/// Three-line loading skeleton for a create the daemon is still fulfilling, drawn
/// just above `+ new session` (`document/03-tui.md`). The activity glyph and the
/// typed name share one slow left-to-right wave — the same [`widgets::Shimmer`]
/// sweep the removal skeleton and pending tabs use — so a pending create reads as
/// loading, not a static row. `tick` is the shared sidebar mascot frame, so the
/// wave advances only on `AppEvent::Tick`. New-session feedback uses Success
/// (green), never Accent (cyan), and is never a cursor or current target. The
/// final placeholder mirrors the landed session's Agent row so replacement does
/// not move the rows below it.
fn create_skeleton_lines(width: usize, name: &str, tick: u64, icon_mode: IconMode) -> Vec<String> {
    let wave = widgets::Shimmer {
        style: Role::Success.style().bold(),
        base_style: Role::Success.style().dim(),
        speed: 4,
    };
    let frame = usize::try_from(tick).unwrap_or(usize::MAX);
    vec![
        widgets::pad_to_width(
            &format!(
                "  {}",
                widgets::shimmer_text_with(&format!("+ {name}"), frame, wave)
            ),
            width,
        ),
        widgets::pad_to_width(
            &format!("  {}", widgets::shimmer_text_with("creating…", frame, wave)),
            width,
        ),
        widgets::pad_to_width(
            &format!(
                "  {}",
                widgets::shimmer_text_with(
                    &format!("{} …", icon_set(icon_mode).agents),
                    frame,
                    wave,
                )
            ),
            width,
        ),
    ]
}

fn home_row_height(row: Selection) -> usize {
    if matches!(row, Selection::Target(Target::Session(_))) {
        SESSION_ROW_LINES
    } else {
        1
    }
}

/// Row height accounting for the inline create form. When the `+ new session` row
/// owns input its height is the number of lines `new_session_input_lines` draws
/// (caret row plus any wrapped error), so the viewport reserves exactly what is
/// rendered. Every other row falls back to the static [`home_row_height`].
fn home_row_height_at(width: usize, home: &HomeProjection, row: Selection) -> usize {
    if let (Selection::NewSession, Some(draft)) = (row, home.create_draft.as_ref()) {
        return create_session_input_lines(width, draft, home.create_role.as_deref()).len();
    }
    home_row_height(row)
}

/// Resolve a Home sidebar row label's established colour precedence.
///
/// `+ new session` is a Success (green) affordance in every mode:
/// resolve it before the generic accent branches so the Switch cursor only adds
/// bold and it never falls through to the accent (cyan) `selected` colour that
/// real targets use. A non-cursor `+ new session` in Switch still takes the
/// shared inactive dim, and Closeup keeps it Success but unbolded. Every other
/// row keeps the established order: selected cursor (accent bold) → Switch
/// inactive dim → current (accent bold) → plain accent.
fn home_row_label_style(row: Selection, selected: bool, current: bool, mode: HomeMode) -> Style {
    if matches!(row, Selection::NewSession) {
        return if selected {
            Role::Success.style().bold()
        } else if mode == HomeMode::Switch {
            Style::new().dim()
        } else {
            Role::Success.style()
        };
    }
    if selected {
        Role::Accent.style().bold()
    } else if mode == HomeMode::Switch {
        Style::new().dim()
    } else if current {
        Role::Accent.style().bold()
    } else {
        Role::Accent.style()
    }
}

/// Render a `Failed` session row: a danger-toned label tagged `failed` with its
/// safe failure reason below. The row is not a usable checkout (attach is gated
/// in the controller by `can_use=false`) but stays removable (`can_remove=true`).
fn home_failed_row_lines(
    session: &ProjectedSession,
    row: Selection,
    width: usize,
    selected: bool,
    current: bool,
    icon_mode: IconMode,
) -> Vec<String> {
    let label_width = if session.failure_stage == Some(FailureStage::Delete) {
        width.saturating_sub(2)
    } else {
        width.saturating_sub(9)
    };
    let badge = role_badge(session);
    let clipped = widgets::clip_to_width(
        &organization_label(session),
        label_width.saturating_sub(widgets::display_width(&badge)),
    );
    let style = if selected {
        Role::Danger.style().bold()
    } else {
        Role::Danger.style().dim()
    };
    let label = paint_organization_label(session, &clipped, style);
    let marker = home_row_marker(row, selected, current, icon_mode);
    if session.failure_stage == Some(FailureStage::Delete) {
        let first = widgets::pad_to_width(&format!("{marker} {label}{badge}"), width);
        let detail = format!(
            "{} remove failed",
            home_session_continuation_marker(selected, current)
        );
        return vec![
            first,
            widgets::pad_to_width(&Style::new().dim().paint(&detail), width),
            widgets::pad_to_width("", width),
        ];
    }
    let tag = Role::Danger.style().dim().paint("failed");
    let first = widgets::pad_to_width(&format!("{marker} {label}{badge}  {tag}"), width);
    let reason = session
        .failure_summary
        .as_deref()
        .unwrap_or("session create failed");
    let reason = format!(
        "{} {reason}",
        home_session_continuation_marker(selected, current)
    );
    let reason = Style::new()
        .dim()
        .paint(&widgets::clip_to_width(&reason, width));
    // 使用できない session に Agent 行は無いが、行数は生きた session と揃える。
    // hit-test は行数を Agent ではなく row 種別だけで決めるため（[`SESSION_ROW_LINES`]）。
    vec![
        first,
        widgets::pad_to_width(&reason, width),
        widgets::pad_to_width("", width),
    ]
}

#[allow(clippy::too_many_lines)] // One total row renderer keeps lifecycle, badge, and viewport height composition aligned.
fn home_row_lines_at(
    width: usize,
    home: &HomeProjection,
    row: Selection,
    columns: SidebarDiffColumns,
    pr_width: usize,
    now: DateTime<Utc>,
) -> Vec<String> {
    // When the create form owns input, the `+ new session` row becomes an inline
    // name-only caret in place of its static label, with any validation error
    // wrapped to the sidebar width below it. The row height therefore varies with
    // the error, which `home_row_height_at` derives from the same builder so the
    // viewport math stays aligned.
    if let (Selection::NewSession, Some(draft)) = (row, home.create_draft.as_ref()) {
        return create_session_input_lines(width, draft, home.create_role.as_deref());
    }
    let target = match row {
        Selection::Target(target) => Some(target),
        Selection::Idle | Selection::NewSession => None,
    };
    let (label, detail, session) = match row {
        // Root is not part of managed Home rows. Keep the branch total for
        // stale synthetic projections without rendering a hidden root action.
        // Idle is likewise not a row, but remains total for defensive callers.
        Selection::Idle | Selection::Target(Target::Root(_)) => ("", "", None),
        Selection::Target(Target::Session(id)) => home
            .sessions
            .iter()
            .find(|session| session.id == id)
            .map_or(("", "", None), |session| {
                (
                    session.label.as_str(),
                    session.detail.as_str(),
                    Some(session),
                )
            }),
        Selection::NewSession => ("+ new session", "", None),
    };
    let selected = home.mode == HomeMode::Switch && home.selected == row;
    if let Some(session) = session.filter(|session| session.removing) {
        let wave = widgets::Shimmer {
            style: Role::Danger.style().bold(),
            base_style: Role::Danger.style().dim(),
            speed: 4,
        };
        let frame = usize::try_from(home.mascot_tick).unwrap_or(usize::MAX);
        let badge = role_badge(session);
        let label = widgets::shimmer_text_with(&organization_label(session), frame, wave);
        let label = if session.favorite {
            label.replacen('★', &Role::Favorite.style().paint("★"), 1)
        } else {
            label
        };
        let marker = home_row_marker(row, selected, false, home.icon_mode);
        return vec![
            widgets::pad_to_width(
                &format!(
                    "{marker} {} {label}{badge}",
                    Role::Danger.style().bold().paint("✂")
                ),
                width,
            ),
            String::new(),
            String::new(),
        ];
    }
    let current = target.and_then(Target::session_id) == home.active;
    // The green rail identifies the Closeup command target. Switch already has
    // an explicit cursor, so retaining the previous target's rail there creates
    // two competing selections.
    let current_marker = current && home.mode == HomeMode::Closeup;
    if let Some(session) = session.filter(|session| session.lifecycle == SessionLifecycle::Failed) {
        return home_failed_row_lines(
            session,
            row,
            width,
            selected,
            current_marker,
            home.icon_mode,
        );
    }
    let marker = home_row_marker(row, selected, current_marker, home.icon_mode);
    let badge = session.map_or_default(role_badge);
    let owned_label = session.map(organization_label);
    let label = if session.is_some() {
        widgets::clip_to_width(
            owned_label.as_deref().unwrap_or(label),
            width
                .saturating_sub(6)
                .saturating_sub(widgets::display_width(&badge)),
        )
    } else {
        label.to_string()
    };
    let style = home_row_label_style(row, selected, current, home.mode);
    let label = session.map_or_else(
        || style.paint(&label),
        |session| paint_organization_label(session, &label, style),
    );
    let first = if let Some(session) = session {
        // Keep the note column stable without showing an unexplained placeholder.
        let note = if session.has_notes {
            icon_set(home.icon_mode).note
        } else {
            " "
        };
        widgets::pad_to_width(
            &format!(
                "{marker} {label}{badge}  {}",
                Style::new().dim().paint(note)
            ),
            width,
        )
    } else {
        widgets::pad_to_width(
            &format!("{marker} {label}  {}", Style::new().dim().paint(detail)),
            width,
        )
    };
    if let Some(session) = session {
        let modified = widgets::relative_session_time(session.last_modified, now);
        let mut facts = Vec::new();
        if let Some(resume) = session.agent_resume.and_then(resume_label) {
            facts.push(resume.to_owned());
        }
        facts.push(modified);
        let metadata = format!(
            "{} {}",
            home_session_continuation_marker(selected, current_marker),
            facts.join(" · ")
        );
        // Draw the same Git summary columns as the legacy sidebar. A non-cursor
        // Switch row is inactive even when its Git cells contain ANSI spans:
        // compose its dim treatment after the spans so
        // their resets cannot make the relative time bright. The cursor row
        // keeps its established marker emphasis. Column widths still reuse the
        // shared `sidebar_metadata` so both render paths align identically.
        let inactive = home.mode == HomeMode::Switch && !selected;
        // A selected Switch row keeps its descriptive prefix subdued while its
        // Git cells remain at normal intensity. Closeup owns input, so its
        // entire metadata row stays at normal intensity. Inactive Switch rows
        // are dimmed as a whole below.
        let metadata = if home.mode == HomeMode::Switch && !inactive {
            Style::new().dim().paint(&metadata)
        } else {
            metadata
        };
        let pr = pr_summary(session.pr_count, home.icon_mode);
        let metadata = sidebar_metadata(
            &metadata,
            home.git_diffs.get(&session.id),
            columns,
            pr.as_deref(),
            pr_width,
            width,
            inactive,
        );
        let metadata = if inactive {
            widgets::dim_ansi(&metadata)
        } else {
            metadata
        };
        let agents = home
            .session_agents
            .get(&session.id)
            .map_or(&[][..], Vec::as_slice);
        let artifacts = home.artifacts_action(session, width);
        let agent_width = artifacts
            .as_ref()
            .map_or(width, |label| width - widgets::display_width(label) - 1);
        let agent_line = sidebar_agent_line_with_icon_mode(
            agents,
            agent_width,
            selected,
            current_marker,
            inactive,
            home.icon_mode,
        );
        vec![
            first,
            widgets::pad_to_width(&metadata, width),
            if let Some(label) = artifacts {
                with_artifacts_action(&agent_line, width, &label)
            } else {
                agent_line
            },
        ]
    } else {
        vec![first]
    }
}

fn with_artifacts_action(agents: &str, width: usize, label: &str) -> String {
    let remaining = width - widgets::display_width(label);
    format!(
        "{}{}",
        widgets::pad_to_width(
            &widgets::clip_to_width(agents.trim_end(), remaining - 1),
            remaining
        ),
        Role::Info.style().underline().paint(label),
    )
}

/// session 行の 3 行目: その session に属する Agent の状態。
///
/// 記号は Agent 1 体につき 1 つで、注意を要する順に並ぶ（[`widgets::agent_status`]）。
/// Garden の plot と同じ語彙・同じ順序なので、庭で見た並びがそのまま sidebar でも読める。
/// Agent を 1 体も持たない session は [`UNREPORTED`] を出し、「0 体」と「まだ観測して
/// いない」を同じ空行に潰さない。
///
/// 色は phase そのものの情報なので、cursor 行では落とさない。cursor でない Switch 行
/// （`inactive`）だけを、2 行目の Git 列と同じ規則で行ごと沈める。
#[cfg(test)]
fn sidebar_agent_line(
    agents: &[widgets::agent_status::AgentStatus],
    width: usize,
    selected: bool,
    current: bool,
    inactive: bool,
) -> String {
    sidebar_agent_line_with_icon_mode(
        agents,
        width,
        selected,
        current,
        inactive,
        IconMode::default(),
    )
}

fn sidebar_agent_line_with_icon_mode(
    agents: &[widgets::agent_status::AgentStatus],
    width: usize,
    selected: bool,
    current: bool,
    inactive: bool,
    icon_mode: IconMode,
) -> String {
    // Preserve the phase symbols on unusually narrow panes. Text fallback uses
    // the compact `A` only when spelling out `Agents` would consume the useful content.
    let agent_label = match icon_mode {
        IconMode::NerdFont => icon_set(icon_mode).agents,
        IconMode::Text if width >= 16 => icon_set(icon_mode).agents,
        IconMode::Text => "A",
    };
    let icon = Style::new().dim().paint(agent_label);
    let prefix = format!(
        "{} {icon} ",
        home_session_continuation_marker(selected, current)
    );
    let content_width = width.saturating_sub(widgets::display_width(&prefix));
    let content = if agents.is_empty() {
        widgets::clip_to_width(
            &Style::new().dim().paint(&UNREPORTED.to_string()),
            content_width,
        )
    } else {
        widgets::agent_status::status_line(agents, content_width)
    };
    let line = format!("{prefix}{content}");
    let line = if inactive {
        widgets::dim_ansi(&line)
    } else {
        line
    };
    widgets::pad_to_width(&line, width)
}

fn resume_label(projection: ProviderResumeProjection) -> Option<&'static str> {
    if !projection.interrupted {
        return None;
    }
    Some(if projection.resumable {
        "interrupted · resume available"
    } else {
        match projection.reason {
            ProviderResumeReason::ProviderMetadataUnavailable
            | ProviderResumeReason::ExplicitResumeAvailable => "interrupted · resume unavailable",
            ProviderResumeReason::AmbiguousProviderMetadata => {
                "interrupted · resume metadata ambiguous"
            }
            ProviderResumeReason::IncompatibleProviderMetadata => {
                "interrupted · resume metadata incompatible"
            }
            ProviderResumeReason::LiveOrOwnershipUnknown => {
                "interrupted · resume ownership unknown"
            }
            ProviderResumeReason::SourceAlreadySuperseded => "interrupted · already resumed",
        }
    })
}

/// Build the inline `+ new session` sidebar lines: the caret row, then any
/// validation error wrapped to the sidebar `width` below it.
///
/// The caret row shows the `+ new:` affordance in the Success (green) role so it
/// stays visually continuous with the static green `+ new session` label,
/// followed by a white block-caret input (`+ new: <name>`, documented in
/// 03-tui.md). No selection `>` chevron is drawn:
/// the row already owns input, so the chevron is redundant here; a blank marker
/// column keeps the affordance aligned with the static label. It stays a single
/// clipped line since the name is the user's own bounded input. Any reducer
/// validation message is wrapped **as plain text** to the display width and each
/// segment is then painted in the danger style — wrapping the styled string
/// directly would miscount ANSI escapes as visible columns. Every line is padded
/// to `width` so CJK, styled, and narrow-width rows keep their columns aligned and
/// nothing is silently truncated. profile / model never appear here.
///
/// The returned line count is authoritative: `home_row_height_at` reports the same
/// length so the viewport's scroll math never diverges from what is drawn.
fn new_session_input_lines(width: usize, draft: &CreateDraft) -> Vec<String> {
    // New-session input deliberately uses the neutral white foreground rather
    // than the generic Accent (cyan) editing role. No `>` selection chevron is
    // drawn (the row owns input, so it is redundant), but a blank marker column
    // keeps the affordance aligned with the static label.
    let input = Style::new().fg(Color::White).bold();
    let affordance = Role::Success.style().bold();
    let caret = widgets::block_caret(&draft.name, draft.name.len(), &input);
    let caret_line = format!("  {} {caret}", affordance.paint("+ new:"));
    let mut lines = vec![widgets::pad_to_width(
        &widgets::clip_to_width(&caret_line, width),
        width,
    )];
    if draft.name.is_empty() && draft.error.is_none() {
        let hint = "  name, pr#<N>, issue#<N>, or URL";
        lines.push(widgets::pad_to_width(
            &Style::new()
                .dim()
                .paint(&widgets::clip_to_width(hint, width)),
            width,
        ));
    }
    if let Some(error) = &draft.error {
        let danger = Role::Danger.style().bold();
        for segment in widgets::wrap_to_width(error, width) {
            lines.push(widgets::pad_to_width(&danger.paint(&segment), width));
        }
    }
    lines
}

fn create_session_input_lines(
    width: usize,
    draft: &CreateDraft,
    role: Option<&str>,
) -> Vec<String> {
    let mut lines = new_session_input_lines(width, draft);
    let is_pr_ref = matches!(
        usagi_core::domain::github_source::GitHubSourceRef::parse_inline(&draft.name),
        Some(Ok(source))
            if source.kind == usagi_core::domain::github_source::GitHubSourceKind::PullRequest
    );
    let show_branch = draft.branch.is_some() && !is_pr_ref;
    if show_branch && let Some(branch) = &draft.branch {
        let branch_line = format!("  base: {branch}  (↑/↓)");
        lines.insert(
            1,
            widgets::pad_to_width(
                &Style::new()
                    .dim()
                    .paint(&widgets::clip_to_width(&branch_line, width)),
                width,
            ),
        );
    }
    if let Some(role) = role {
        let role_line = format!("  role: {role}  (Tab)");
        lines.insert(
            1 + usize::from(show_branch),
            widgets::pad_to_width(
                &Style::new()
                    .dim()
                    .paint(&widgets::clip_to_width(&role_line, width)),
                width,
            ),
        );
    }
    lines
}

/// Sidebar marker with explicit precedence.
///
/// A selected session starts with the usagi glyph and uses a red `|` continuation;
/// in Closeup its active three-line stack is green. Switch does not retain a rail
/// for the previous target because its cursor is the sole selection indicator.
/// The action row remains chevron-free even while it owns the Switch cursor.
fn home_row_marker(row: Selection, selected: bool, current: bool, icon_mode: IconMode) -> String {
    if selected {
        return match row {
            Selection::Target(Target::Session(_)) => Role::Danger
                .style()
                .bold()
                .paint(icon_set(icon_mode).session_cursor),
            Selection::Idle | Selection::Target(Target::Root(_)) | Selection::NewSession => {
                " ".to_string()
            }
        };
    }
    if current {
        return Role::Success.style().bold().paint("|");
    }
    " ".to_string()
}

/// The second row of a session carries the same coloured rail as its identity row.
fn home_session_continuation_marker(selected: bool, current: bool) -> String {
    if selected {
        Role::Danger.style().bold().paint("|")
    } else if current {
        Role::Success.style().bold().paint("|")
    } else {
        " ".to_string()
    }
}

fn home_right_pane(height: usize, width: usize, home: &HomeProjection) -> Vec<String> {
    let mut rows = dim_inactive_right_pane(
        !home.right_pane_focused(),
        home_right_pane_content(height, width, home),
    );
    if home.mode != HomeMode::Switch {
        return rows;
    }
    let Selection::Target(Target::Session(id)) = home.selected else {
        return rows;
    };
    let Some(session) = home
        .sessions
        .iter()
        .find(|session| session.id == id && session.lifecycle == SessionLifecycle::Available)
    else {
        return rows;
    };
    let memo = session.memo.as_deref().filter(|memo| !memo.is_empty());
    let live_terminal = home.content_loading.is_none()
        && !home.pane_tabs.is_empty()
        && home.terminal_view.is_some();
    let content_top = if home.content_loading.is_some() || home.pane_tabs.is_empty() {
        1
    } else {
        2
    };
    let start = if memo.is_some() {
        widgets::live_terminal::RIGHT_PANE_CONTENT_TOP
    } else {
        widgets::live_terminal::RIGHT_PANE_CONTENT_TOP - 1
    };
    let gap = start.saturating_sub(content_top);
    let budget = if live_terminal {
        height.saturating_sub(
            widgets::live_terminal::RIGHT_PANE_CONTENT_TOP + widgets::live_terminal::FOOTER_ROWS,
        )
    } else {
        // Keep room for the tab chrome, agent/detail and feedback rows, and
        // footer. Empty and loading views also retain their status.
        height.saturating_sub(7 + gap)
    };
    let preview = home_memo_preview(memo, width, home.icon_mode, budget);
    if preview.is_empty() {
        return rows;
    }
    if live_terminal {
        // Overlay only the terminal body; its viewport and PTY geometry stay
        // unchanged. The empty-memo hint uses the blank chrome row instead.
        for (row, line) in rows.iter_mut().skip(start).zip(preview) {
            *row = line;
        }
    } else {
        // Other layouts carry status rather than disposable terminal output.
        // Compose them below the memo, letting their own renderer fit the body.
        rows = dim_inactive_right_pane(
            !home.right_pane_focused(),
            home_right_pane_content(height - gap - preview.len(), width, home),
        );
        drop(rows.splice(
            content_top..content_top,
            std::iter::repeat_n(String::new(), gap).chain(preview),
        ));
    }
    rows
}

/// Replace the Switch memo preview in place while preserving sidebar and tab chrome.
#[must_use]
pub fn render_memo_editor_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    editor: &crate::usecase::application::controller::NoteEditor,
    label: &str,
) -> Vec<String> {
    let (height, width) = widgets::normalize_size(raw_height, raw_width);
    let split = panes::split(width, LEFT_WIDTH);
    let top = CHROME_ROWS + widgets::live_terminal::RIGHT_PANE_CONTENT_TOP;
    let available = height.saturating_sub(top + widgets::live_terminal::FOOTER_ROWS);
    if split.right < 40 || available < 8 {
        return super::scratchpad_modal::render_notes_for_over(height, width, base, editor, label);
    }
    let card = super::scratchpad_modal::memo_card(editor, split.right, available, label);
    let mut frame = base.to_vec();
    for (row, line) in frame.iter_mut().skip(top).zip(card) {
        *row = format!(
            "{}\x1b[0m{line}\x1b[0m",
            widgets::modal::columns(row, 0, split.left + 1)
        );
    }
    frame
}

fn home_memo_preview(
    memo: Option<&str>,
    width: usize,
    icon_mode: IconMode,
    budget: usize,
) -> Vec<String> {
    if width < 4 || budget < if memo.is_some() { 3 } else { 1 } {
        return Vec::new();
    }
    let Some(memo) = memo else {
        return vec![
            Style::new()
                .fg(Color::White)
                .dim()
                .paint(&widgets::clip_to_width(
                    &format!(" {} n: add memo", icon_set(icon_mode).note),
                    width,
                )),
        ];
    };
    let inner_width = width - 4;
    let body_limit = budget.saturating_sub(2).min(3);
    let title = Role::Accent.style().bold().paint(&format!(
        "{} Memo · n: edit · shared with agent",
        icon_set(icon_mode).note
    ));
    let mut body = Vec::new();
    let lines = memo
        .lines()
        .flat_map(|line| {
            let line = usagi_core::domain::presentation_text::sanitize_presentation_line(line);
            if line.is_empty() {
                vec![String::new()]
            } else {
                widgets::wrap_to_width(&line, inner_width)
            }
        })
        .take(body_limit + 1)
        .collect::<Vec<_>>();
    for (index, line) in lines.iter().take(body_limit).enumerate() {
        let line = usagi_core::domain::presentation_text::sanitize_presentation_line(line);
        let suffix = if index + 1 == body_limit && lines.len() > body_limit {
            " …"
        } else {
            ""
        };
        body.push(Style::new().fg(Color::White).paint(&widgets::clip_to_width(
            &format!("{line}{suffix}"),
            inner_width,
        )));
    }
    widgets::modal::compact_boxed(&title, inner_width, &body)
        .into_iter()
        .map(|line| format!("\u{1b}[0m{line}\u{1b}[0m"))
        .collect()
}

fn home_right_pane_content(height: usize, width: usize, home: &HomeProjection) -> Vec<String> {
    let mode = match home.mode {
        HomeMode::Switch => "Switch",
        HomeMode::Closeup => "Closeup",
    };
    let header = format!(
        " {}",
        Role::Accent.style().bold().paint(home.preview_label())
    );
    // Switch's pane is a read-only preview of the hovered row, so it says so:
    // the pane the user is looking at is not yet the one commands act on.
    let footer_hint = match home.mode {
        HomeMode::Switch => format!("[{mode}] preview pane"),
        HomeMode::Closeup => format!("[{mode}] active pane"),
    };
    let footer = Style::new()
        .dim()
        .paint(&widgets::clip_to_width(&footer_hint, width));
    if let Some(loading) = &home.content_loading {
        let progress = match loading {
            ContentLoading::Pending => None,
            ContentLoading::Visible { label, frame } => Some((label.as_str(), *frame)),
        };
        return workspace_content_loading(height, width, header, footer, progress);
    }
    if home.pane_tabs.is_empty() {
        let feedback = home
            .pane_error
            .as_deref()
            .map(str::to_owned)
            .or_else(|| {
                home.feedback
                    .as_ref()
                    .map(|feedback| feedback_label(Some(feedback)))
            })
            .map(|message| format!("feedback: {message}"));
        let mut rows = vec![header];
        rows.extend(widgets::session_tab::empty_pane_with_detail(
            width,
            height.saturating_sub(3),
            "a: agent / t: terminal / Enter: actions",
            feedback.as_deref(),
        ));
        return with_footer_gap(rows, height, footer);
    }

    let tabs = home
        .pane_tabs
        .iter()
        .map(|tab| widgets::session_tab::Tab {
            label: &tab.label,
            selected: tab.selected,
            pending_frame: tab.pending.then_some(home.mascot_tick),
        })
        .collect::<Vec<_>>();
    let chrome = widgets::session_tab::render_with_prefix(width, &header, &tabs);

    if let Some(view) = &home.terminal_view {
        // A focused live terminal renders daemon PTY output below the tab strip,
        // sharing the legacy viewport window and surfacing terminal feedback in
        // the footer.
        let mut rows = vec![chrome[0].clone(), chrome[1].clone(), String::new()];
        rows.extend(widgets::live_terminal::render(
            view,
            width,
            height.saturating_sub(rows.len()),
            height.saturating_sub(
                widgets::live_terminal::RIGHT_PANE_CONTENT_TOP
                    + widgets::live_terminal::FOOTER_ROWS,
            ),
            &footer_hint,
        ));
        return rows;
    }
    if let Some(history) = &home.interrupted_history {
        return render_interrupted_history_pane(height, width, home, history, &chrome, footer);
    }
    with_footer_gap(
        vec![
            chrome[0].clone(),
            chrome[1].clone(),
            String::new(),
            Style::new().dim().paint(&widgets::pad_to_width(
                &home.pane_detail.as_ref().map_or_else(
                    || format!("  agent: {}", phase_label(home.preview_phase)),
                    |detail| format!("  agent: {detail}"),
                ),
                width,
            )),
            Style::new().dim().paint(&widgets::pad_to_width(
                &format!(
                    "  feedback: {}",
                    home.pane_error
                        .as_deref()
                        .map_or_else(|| feedback_label(home.feedback.as_ref()), str::to_owned)
                ),
                width,
            )),
        ],
        height,
        footer,
    )
}

fn render_interrupted_history_pane(
    height: usize,
    width: usize,
    home: &HomeProjection,
    history: &crate::usecase::application::interrupted_tab::InterruptedScreenHistory,
    chrome: &[String],
    footer: String,
) -> Vec<String> {
    let mut rows = vec![
        chrome[0].clone(),
        chrome[1].clone(),
        Role::Warning.style().bold().paint(&widgets::pad_to_width(
            &format!("  {}", history.banner()),
            width,
        )),
        Style::new().dim().paint(&widgets::pad_to_width(
            &home.pane_detail.as_ref().map_or_else(
                || format!("  agent: {}", phase_label(home.preview_phase)),
                |detail| format!("  {detail}"),
            ),
            width,
        )),
    ];
    if let Some(error) = home.pane_error.as_deref() {
        rows.push(Role::Danger.style().bold().paint(&widgets::pad_to_width(
            &widgets::clip_to_width(&format!("  error: {error}"), width),
            width,
        )));
    }
    let body_capacity = height.saturating_sub(rows.len() + 1);
    let start = history.rows.len().saturating_sub(body_capacity);
    for line in &history.rows[start..] {
        rows.push(Style::new().dim().paint(&widgets::pad_to_width(
            &widgets::clip_to_width(line, width),
            width,
        )));
    }
    with_footer_gap(rows, height, footer)
}

fn workspace_content_loading(
    height: usize,
    width: usize,
    header: String,
    footer: String,
    progress: Option<(&str, usize)>,
) -> Vec<String> {
    let block = progress.map_or_else(Vec::new, |(label, frame)| {
        widgets::loading::hopping_rabbit(frame, frame / 3, label)
    });
    let top = height.saturating_sub(2 + block.len()) / 2;
    let mut rows = vec![header];
    rows.resize(1 + top, String::new());
    rows.extend(block.into_iter().map(|row| {
        let row = widgets::clip_to_width(&row, width);
        format!(
            "{}{}",
            " ".repeat(widgets::centered_padding(
                width,
                widgets::display_width(&row)
            )),
            row
        )
    }));
    with_footer_gap(rows, height, footer)
}

/// The selected interrupted tab's body line. It states what an explicit Resume
/// does, or why the conversation cannot be resumed, using only the closed
/// display vocabulary of [`InterruptedTab`].
fn interrupted_detail(pane: &crate::usecase::application::pane::InterruptedPane) -> String {
    match pane.resuming {
        Some(_) => "resuming this conversation".to_owned(),
        // The body is one line, so the resumable case states the action and
        // leaves the longer explanation to the unresumable reasons.
        None if pane.tab.resumable() => "interrupted — Ctrl-O r resumes it".to_owned(),
        None => pane.tab.safe_detail().to_owned(),
    }
}

fn interrupted_terminal_detail(
    pane: &crate::usecase::application::pane::InterruptedTerminalPane,
) -> String {
    match pane.resuming {
        Some(_) => "reopening replacement shell".to_owned(),
        None if pane.tab.resumable() => {
            "interrupted — Ctrl-O r opens a replacement shell".to_owned()
        }
        None => pane.tab.safe_detail(),
    }
}

fn phase_label(phase: TargetPhase) -> &'static str {
    match phase {
        TargetPhase::Absent => "absent",
        TargetPhase::Ready => "ready",
        TargetPhase::Running => "running",
        TargetPhase::Waiting => "waiting",
        TargetPhase::Done => "done",
    }
}

/// 正常系以外の daemon 状態を、左 sidebar のうさぎ吹き出しに出す message へ写す。
///
/// 健全に接続され待機・進行しているだけの状態（`None` / `Progress` / `Reconnected`）は
/// 正常系として `None` を返し、うさぎを無言に保つ。切断・再同期要求・操作/端末エラーだけを
/// 注意色（bubble の黄色太字）付きの短い 2 行 message にする。footer の詳細 feedback とは別に、
/// bottom-left のうさぎで一目で異常に気づけるようにするための投影である。
fn abnormal_daemon_speech(feedback: Option<&Feedback>) -> Option<widgets::mascot::MascotSpeech> {
    let lines = match feedback? {
        Feedback::Disconnected => vec![
            "⚠ daemon offline".to_owned(),
            "waiting to reconnect".to_owned(),
        ],
        Feedback::ResyncRequired => {
            vec!["⚠ resync required".to_owned(), "syncing state".to_owned()]
        }
        Feedback::OperationError(error) => {
            vec![
                "⚠ operation error".to_owned(),
                error.message.as_str().to_owned(),
            ]
        }
        Feedback::TerminalError(error) => {
            vec![
                "⚠ terminal error".to_owned(),
                error.message.as_str().to_owned(),
            ]
        }
        // 正常系: 待機・進行中・再接続完了はうさぎを無言に保つ。
        Feedback::Progress(_) | Feedback::Reconnected => return None,
    };
    widgets::mascot::MascotSpeech::new(lines)
}

fn feedback_label(feedback: Option<&Feedback>) -> String {
    match feedback {
        None => "none".to_string(),
        Some(Feedback::Progress(message)) => format!("progress: {}", message.as_str()),
        Some(Feedback::OperationError(error)) => {
            format!(
                "operation error: {} ({})",
                error.message.as_str(),
                error.error_id
            )
        }
        Some(Feedback::TerminalError(error)) => {
            format!(
                "terminal error: {} ({})",
                error.message.as_str(),
                error.error_id
            )
        }
        Some(Feedback::Disconnected) => "disconnected; reconnect to continue".to_string(),
        Some(Feedback::Reconnected) => "reconnected; synchronizing state".to_string(),
        Some(Feedback::ResyncRequired) => "resync required; synchronizing state".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::{home_right_pane, home_right_pane_content, with_artifacts_action};
    use crate::usecase::application::metrics::ArtifactCount;
    #[test]
    fn memo_preview_wraps_long_lines_and_editor_keeps_preview_geometry() {
        use super::{home_memo_preview, render_memo_editor_over};
        use crate::usecase::application::controller::{
            AppEvent, AppKey, AppState, BackendEvent, update,
        };
        let preview = home_memo_preview(Some("日本語の長文です\n\n次"), 16, IconMode::Text, 10);
        let plain = preview
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plain.contains("日本語の長文"));
        assert!(plain.contains("です"));
        let id = SessionId::new();
        let mut state = AppState::home(WorkspaceId::new(), vec![id]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenNotes));
        let request_id = state.note_editor().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::NotesLoaded {
                target: Target::Session(id),
                request_id,
                scratchpad: Scratchpad {
                    note: Some("original".into()),
                    ..Default::default()
                },
            }),
        );
        for (height, width) in [(24, 100), (10, 40), (24, 50)] {
            let base = vec![".".repeat(width); height];
            let rendered = render_memo_editor_over(
                height,
                width,
                &base,
                state.note_editor().unwrap(),
                "alpha",
            );
            assert_eq!(rendered.len(), height);
            assert!(rendered.iter().all(|line| display_width(line) <= width));
            assert!(rendered.join("\n").contains("Memo"));
            if width == 100 {
                assert_eq!(&rendered[..5], &base[..5]);
                assert_eq!(rendered.last(), base.last());
                assert!(rendered[5].starts_with(&".".repeat(37)));
                assert!(rendered[5].contains("Memo · alpha"));
            }
        }
    }

    #[test]
    fn organization_order_preserves_siblings_orphans_and_cycles() {
        use super::{SessionRoleProjection, organization_order};
        let ids = (0..8).map(|_| SessionId::new()).collect::<Vec<_>>();
        let missing = SessionId::new();
        let roles = BTreeMap::from(
            [
                (ids[0], ids[3]),
                (ids[2], ids[3]),
                (ids[4], missing),
                (ids[5], ids[5]),
                (ids[6], ids[7]),
                (ids[7], ids[6]),
            ]
            .map(|(id, parent)| {
                (
                    id,
                    SessionRoleProjection {
                        director_continuation: None,
                        creator_continuation: None,
                        role_id: None,
                        role_summary: None,
                        parent_session_id: Some(parent),
                        agent_status: None,
                        agent_phase: None,
                    },
                )
            }),
        );
        assert_eq!(organization_order(&[], &roles), vec![]);
        assert_eq!(organization_order(&ids, &BTreeMap::new()), ids);
        assert_eq!(
            organization_order(&ids, &roles),
            vec![
                ids[1], ids[3], ids[0], ids[2], ids[4], ids[5], ids[6], ids[7]
            ]
        );
    }

    use super::{
        AGENT_ICON, AgentConcurrency, CHROME_ROWS, CPU_ICON, CREATE_SKELETON_ROWS, CreateDraft,
        DECISION_NOTICE_ICON, DaemonMetrics, GIBIBYTE, GitDiff, HEALTH_GLYPH, HomeHeaderAction,
        HomeProjection, IconMode, LEFT_WIDTH, MEBIBYTE, PR_ICON, PR_RESERVE_WIDTH,
        ProjectedSession, SESSION_CURSOR_ICON, SESSION_ROW_LINES, SIDECAR_GUTTER,
        SidebarDiffColumns, TerminalViewProjection, UNREPORTED, Workspace, abnormal_daemon_speech,
        create_skeleton_lines, feedback_label, format_memory, garden_click_at, garden_fits,
        garden_frame, garden_tick, health_badge, health_reason_label, home_header_action_at,
        home_header_layout, home_left_pane, home_notice_banner, home_row_height, home_row_lines_at,
        home_viewport_start, load_style, new_session_input_lines, pane_tab_label,
        pane_tab_selected, phase_label, render_home, render_home_at, resume_label,
        right_pane_tab_at, role_identity, root_terminal_available_width, short_id,
        sidebar_agent_line, sidebar_metadata, sidecar_labels, terminal_point_at, with_footer_gap,
    };
    use crate::presentation::theme::{Color, Role, Style};
    use crate::presentation::views::director_drawer::{
        self, DIRECTOR_ICON, DirectorConversation, DirectorDrawerProjection, DirectorNewProjection,
    };
    use crate::presentation::views::root_terminal_drawer::{
        self, ROOT_TERMINAL_ICON, RootTerminalDrawerProjection,
    };
    use crate::presentation::widgets::{self, display_width, modal, wrap_to_width};
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, BranchChoice, Feedback, GARDEN_IDLE_THRESHOLD,
        GardenClick, HomeMode, Overlay, PreviewFileFilter, RoleChoice, Route, SafeError,
        SafeMessage, Selection, SessionBranchCatalog, SessionRoleCatalog, SessionRoleProjection,
        Target, TargetPhase, update,
    };
    use crate::usecase::application::pane::{
        PaneEvent, PaneKind, PaneRegistry, PaneSelection, PaneState, PaneTab, TabSelection, reduce,
    };
    use crate::usecase::application::terminal_selection::TerminalPoint;

    use chrono::{DateTime, Utc};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::PathBuf;
    use std::sync::Arc;
    use usagi_core::domain::agent::{
        AgentInventory, AgentRuntimeInventoryItem, AgentRuntimeInventoryState,
        AgentStatus as DispatchAgentStatus, ProviderResumeProjection, ProviderResumeReason,
    };
    use usagi_core::domain::id::{
        AgentContinuationRef, AgentRuntimeId, AgentRuntimeRef, DaemonGeneration, OperationId,
        SessionId, TerminalId, TerminalRef, UserDecisionId, WorkspaceId, WorktreeId,
    };
    use usagi_core::domain::note::Scratchpad;
    use usagi_core::domain::pr_inventory::PrEntry;
    use usagi_core::domain::pullrequest::{PrLink, PrState};
    use usagi_core::domain::role::RoleId;
    use usagi_core::domain::session_lifecycle::{AgentPhase, FailureStage, SessionLifecycle};

    use usagi_core::domain::session::{SessionOrigin, SessionRecord};

    use crate::usecase::application::daemon_health::{
        DaemonHealth, DaemonHealthTracker, HealthReason,
    };
    use usagi_core::domain::workspace::Workspace as WorkspaceRecord;
    use usagi_core::domain::workspace_state::WorkspaceState;
    use usagi_core::usecase::session_state::SessionStateCounts;

    #[test]
    fn ordered_frame_projection_reuses_owned_session_git_and_terminal_components() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let record = SessionRecord {
            name: "alpha".to_owned(),
            display_name: None,
            origin: SessionOrigin::Human,
            started_from: None,
            root: PathBuf::from("/work/alpha"),
            created_at: Utc::now(),
            last_active: None,
            notes: Scratchpad::default(),
            prs: Vec::new(),
        };
        let sessions: Arc<[ProjectedSession]> =
            Arc::from([ProjectedSession::from_record(session, &record)]);
        let git = Arc::new(BTreeMap::from([(
            session,
            GitDiff {
                base: "main".to_owned(),
                ahead: 1,
                behind: 0,
                added: 2,
                removed: 0,
            },
        )]));
        let terminal = Arc::new(TerminalViewProjection {
            rows: vec!["https://example.com".to_owned()],
            row_offset: 0,
            total_rows: 1,
            scroll: 0,
            feedback: None,
        });

        let projection = HomeProjection::from_ordered_state(&state, "work", Arc::clone(&sessions))
            .with_shared_git_diffs(Arc::clone(&git))
            .with_shared_terminal_view(Some(Arc::clone(&terminal)));

        assert!(Arc::ptr_eq(&projection.sessions, &sessions));
        assert!(Arc::ptr_eq(&projection.git_diffs, &git));
        assert!(Arc::ptr_eq(
            projection.terminal_view.as_ref().unwrap(),
            &terminal
        ));
    }

    #[test]
    fn cleanup_queue_projection_joins_stable_sessions_and_renders_modal() {
        let workspace = WorkspaceId::new();
        let ready = SessionId::new();
        let omitted = SessionId::new();
        let mut state = AppState::home(workspace, vec![ready, omitted]);
        for (session, number) in [(ready, 1), (omitted, 2)] {
            let identity = usagi_core::domain::pr_inventory::canonicalize(&format!(
                "https://github.com/o/r/pull/{number}"
            ))
            .unwrap();
            let mut pr = PrEntry::new(identity);
            pr.state = PrState::Merged;
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                    target: Target::Session(session),
                    revision: 1,
                    prs: vec![pr],
                }),
            );
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("session cleanup".to_owned())),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(' ')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));

        let record = session("ready", None, SessionOrigin::Human);
        let sessions: Arc<[ProjectedSession]> =
            Arc::from([ProjectedSession::from_record(ready, &record)]);
        let home = HomeProjection::from_ordered_state(&state, "work", sessions);
        let queue = home.cleanup_queue.as_ref().unwrap();
        assert_eq!(queue.cursor, 0);
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.entries[0].label, "ready");
        assert_eq!(queue.entries[0].merged_prs, 1);
        assert!(queue.entries[0].selected);
        assert!(queue.entries[0].removing);
        assert_eq!(
            queue.feedback.as_deref(),
            Some("waiting for the current removal")
        );

        let text = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        assert!(text.contains("Merged session cleanup"));
        assert!(text.contains("ready"));
        assert!(text.contains("waiting for the current removal"));
    }

    #[test]
    fn remove_queue_projection_joins_stable_sessions_and_renders_force_warning() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut state = AppState::home(workspace, vec![first, second]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview(
                "session remove -s --force".to_owned(),
            )),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(' ')));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));

        let sessions: Arc<[ProjectedSession]> = Arc::from([
            projected_session(first, "first", "/work/first"),
            projected_session(second, "second", "/work/second"),
        ]);
        let home = HomeProjection::from_ordered_state(&state, "work", sessions);
        let queue = home.remove_queue.as_ref().unwrap();
        assert_eq!(queue.cursor, 1);
        assert_eq!(queue.entries.len(), 2);
        assert!(!queue.entries[0].selected);
        assert_eq!(queue.entries[1].label, "second");
        assert!(queue.entries[1].selected);
        assert!(queue.entries[1].removing);
        assert!(queue.force);

        let text = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        assert!(text.contains("Remove sessions"));
        assert!(text.contains("second"));
        assert!(text.contains("force removes dirty worktrees"));
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-06-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn terminal_point_at_maps_the_bottom_anchored_content_window() {
        // 20x80: split.left = 36, right pane starts at column 37 (after the
        // divider); the content window is 13 rows tall starting at frame row 5.
        // With 30 rows and no scroll it is anchored at retained row 17.
        assert_eq!(
            terminal_point_at(20, 80, 30, 0, 41, 5),
            Some(TerminalPoint { row: 17, column: 4 })
        );
        // Scrolling up shifts the anchored window toward older output.
        assert_eq!(
            terminal_point_at(20, 80, 30, 3, 37, 5),
            Some(TerminalPoint { row: 14, column: 0 })
        );
        // The last visible content row is selectable.
        assert_eq!(
            terminal_point_at(20, 80, 30, 0, 37, 17),
            Some(TerminalPoint { row: 29, column: 0 })
        );
    }

    #[test]
    fn terminal_point_at_rejects_pointers_outside_the_content_window() {
        // Left of the right pane, in the header chrome, just above the content,
        // and below the content window.
        assert_eq!(terminal_point_at(20, 80, 30, 0, 36, 5), None);
        assert_eq!(terminal_point_at(20, 80, 30, 0, 41, 1), None);
        assert_eq!(terminal_point_at(20, 80, 30, 0, 41, 4), None);
        assert_eq!(terminal_point_at(20, 80, 30, 0, 41, 18), None);
    }

    #[test]
    fn artifacts_action_is_flush_right_and_keeps_narrow_rows_unchanged() {
        for mode in [IconMode::NerdFont, IconMode::Text] {
            for count in [ArtifactCount::Ready(2), ArtifactCount::Unavailable] {
                let label = super::artifacts_summary(count, mode).unwrap();
                let expected_width = match mode {
                    IconMode::NerdFont => 3,
                    IconMode::Text => 11,
                };
                assert_eq!(widgets::display_width(&label), expected_width);
                for width in [16, 36] {
                    let line = with_artifacts_action("  Agents: running", width, &label);
                    assert_eq!(widgets::display_width(&line), width);
                    assert!(widgets::strip_ansi(&line).ends_with(&label));
                }
                let padded = widgets::pad_to_width("  —", 36);
                assert!(!with_artifacts_action(&padded, 36, &label).contains('…'));
            }
        }
        assert_eq!(
            super::artifacts_summary(ArtifactCount::Ready(2), IconMode::NerdFont),
            Some(format!("{} 2", super::ARTIFACT_ICON))
        );
        assert_eq!(
            super::artifacts_summary(ArtifactCount::Ready(2), IconMode::Text).as_deref(),
            Some("Artifacts 2")
        );
        assert_eq!(
            super::artifacts_summary(ArtifactCount::Unavailable, IconMode::NerdFont),
            Some(format!("{} !", super::ARTIFACT_ICON))
        );
        assert_eq!(
            super::artifacts_summary(ArtifactCount::Unavailable, IconMode::Text).as_deref(),
            Some("Artifacts !")
        );
        assert_eq!(
            super::artifacts_summary(ArtifactCount::Ready(0), IconMode::NerdFont),
            None
        );
    }

    #[test]
    fn session_artifacts_action_matches_lifecycle_and_available_width() {
        for lifecycle in [
            SessionLifecycle::Creating,
            SessionLifecycle::Initializing,
            SessionLifecycle::Available,
            SessionLifecycle::Deleting,
            SessionLifecycle::Failed,
        ] {
            for icon_mode in [IconMode::NerdFont, IconMode::Text] {
                let home = home_with_session_states(&[(lifecycle, None)]).with_icon_mode(icon_mode);
                let selection = Selection::Target(Target::Session(home.sessions[0].id));
                for count in [
                    None,
                    Some(ArtifactCount::Ready(0)),
                    Some(ArtifactCount::Ready(1)),
                    Some(ArtifactCount::Ready(12)),
                    Some(ArtifactCount::Ready(usize::MAX)),
                    Some(ArtifactCount::Unavailable),
                ] {
                    let counts = count.map(|count| (home.sessions[0].id, count));
                    let home = home
                        .clone()
                        .with_artifact_counts(Arc::new(counts.into_iter().collect()));
                    for width in [15, 16, LEFT_WIDTH] {
                        let lines = home_row_lines_at(
                            width,
                            &home,
                            selection,
                            SidebarDiffColumns::default(),
                            0,
                            now(),
                        );
                        let label =
                            count.and_then(|count| super::artifacts_summary(count, icon_mode));
                        let visible = lifecycle.capabilities().can_use
                            && width >= super::SIDEBAR_ARTIFACTS_MIN_WIDTH
                            && label
                                .as_ref()
                                .is_some_and(|label| widgets::display_width(label) < width);
                        let rendered = strip(&lines[2]);
                        assert_eq!(
                            rendered.contains(super::icon_set(icon_mode).artifacts),
                            visible,
                            "{lifecycle:?}, {icon_mode:?}, count {count:?}, width {width}"
                        );
                        if visible {
                            assert!(rendered.ends_with(label.as_ref().unwrap()));
                        }
                        assert_eq!(widgets::display_width(&lines[2]), width);
                    }
                }
            }
        }
    }

    fn session(name: &str, display_name: Option<&str>, origin: SessionOrigin) -> SessionRecord {
        SessionRecord {
            name: name.to_string(),
            display_name: display_name.map(str::to_string),
            origin,
            started_from: None,
            root: PathBuf::from(format!("/tmp/actual/.usagi/sessions/{name}")),
            created_at: now(),
            last_active: None,
            notes: Scratchpad::default(),
            prs: Vec::new(),
        }
    }

    fn workspace() -> Workspace {
        let record = WorkspaceRecord::new("actual", "/tmp/actual");
        let state = WorkspaceState {
            sessions: vec![
                session("tui", Some("UI work"), SessionOrigin::Human),
                session("daemon", None, SessionOrigin::Mcp),
            ],
            session_notes: std::collections::BTreeMap::new(),
            session_display_names: std::collections::BTreeMap::new(),
            root_notes: Scratchpad::default(),
            updated_at: now(),
        };
        Workspace::with_runtime_ids(record, state, vec![SessionId::new(), SessionId::new()])
    }

    #[test]
    fn right_pane_footer_keeps_a_blank_breathing_row() {
        let rows = with_footer_gap(vec!["body".to_string()], 4, "footer".to_string());
        assert_eq!(rows, vec!["body", "", "", "footer"]);
        assert_eq!(
            with_footer_gap(Vec::new(), 1, "footer".to_string()),
            vec!["footer"]
        );
    }

    #[test]
    fn switch_memo_preview_follows_cursor_and_preserves_pane_dimensions() {
        let [first, second] = std::array::from_fn(|_| SessionId::new());
        let mut state = AppState::home(WorkspaceId::new(), vec![first, second]);
        let mut rows = vec![
            projected_session(first, "first", "/work/first"),
            projected_session(second, "second", "/work/second"),
        ];
        rows[0].memo =
            Some("一行目\u{1b}[2J\u{1b}]52;c;payload\u{7}\n二行目\n三行目\n隠れた四行目".into());
        let home = HomeProjection::from_state(&state, "work", &rows);
        let preview = home_right_pane(20, 50, &home);
        let content = home_right_pane_content(20, 50, &home);
        let start = widgets::live_terminal::RIGHT_PANE_CONTENT_TOP;
        assert!(strip(&preview[start]).starts_with("┌─ "));
        assert!(preview[start].contains("Memo · n: edit"));
        assert!(preview[start + 1].contains("\u{1b}[37m一行目"));
        assert!(!preview[start + 1].contains("\u{1b}[2m"));
        assert_eq!(strip(&preview[0]), strip(&content[0]));
        assert_eq!(strip(&preview[18]), strip(&content[18]));
        assert_eq!(strip(&preview[19]), strip(&content[19]));
        let raw = preview.join("\n");
        assert!(!raw.contains("\u{1b}[2J") && !raw.contains("\u{1b}]52") && !raw.contains('\u{7}'));
        let text = home_right_pane(20, 50, &home)
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("一行目") && text.contains("三行目 …"));
        assert!(!text.contains("隠れた四行目"));
        for height in [0, 1, 5, 7, 8, 20] {
            for width in [0, 1, 3, 4, 8, 50] {
                let content = home_right_pane_content(height, width, &home);
                let preview = home_right_pane(height, width, &home);
                assert_eq!(preview.len(), content.len());
                assert!(preview.iter().zip(&content).all(|(line, original)| {
                    widgets::display_width(line) <= width.max(widgets::display_width(original))
                }));
            }
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let home = HomeProjection::from_state(&state, "work", &rows);
        let text = home_right_pane(20, 50, &home).join("\n");
        assert!(text.contains("n: add memo"));
        assert!(!text.contains("一行目"));
        assert_eq!(state.active(), Some(first));
        rows[1].memo = Some(String::new());
        let home = HomeProjection::from_state(&state, "work", &rows);
        assert!(
            home_right_pane(20, 50, &home)
                .join("\n")
                .contains("n: add memo")
        );
        rows[1].lifecycle = SessionLifecycle::Failed;
        let home = HomeProjection::from_state(&state, "work", &rows);
        assert!(
            !home_right_pane(20, 50, &home)
                .join("\n")
                .contains("n: add memo")
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let home = HomeProjection::from_state(&state, "work", &rows);
        assert!(
            !home_right_pane(20, 50, &home)
                .join("\n")
                .contains("n: add memo")
        );
        let mut closeup = home;
        closeup.mode = HomeMode::Closeup;
        closeup.selected = Selection::Target(Target::Session(first));
        assert!(
            !home_right_pane(20, 50, &closeup)
                .join("\n")
                .contains("一行目")
        );
    }

    fn strip(line: &str) -> String {
        let mut out = String::new();
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                        break;
                    }
                }
                continue;
            }
            out.push(ch);
        }
        out
    }

    fn sidebar_session_ids(frame: &widgets::garden::sidebar::GardenView) -> BTreeSet<SessionId> {
        let sidebar = frame.sidebar.expect("the Garden has a sidebar");
        frame
            .hitboxes
            .iter()
            .map(|hitbox| {
                assert!(hitbox.column >= sidebar.column && hitbox.agent.is_none());
                hitbox.session_id
            })
            .collect()
    }

    fn projected_session(id: SessionId, label: &str, cwd: &str) -> ProjectedSession {
        ProjectedSession {
            branch: format!("usagi/{label}"),
            id,
            label: label.to_string(),
            detail: "snapshot".to_string(),
            cwd: PathBuf::from(cwd),
            last_modified: now(),
            has_notes: false,
            memo: None,
            pr_count: 0,
            removing: false,
            agent_resume: None,
            lifecycle: usagi_core::domain::session_lifecycle::SessionLifecycle::Available,
            failure_stage: None,
            failure_summary: None,
            role_id: None,
            parent_session_id: None,
            organization_depth: 0,
            favorite: false,
            keep_alive: false,
        }
    }

    fn runtime_ref(workspace: WorkspaceId, session: SessionId) -> AgentRuntimeRef {
        AgentRuntimeRef::new(
            AgentRuntimeId::new(),
            TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id: WorktreeId::new(),
            },
            Some(session),
        )
        .expect("a session owns its own terminal")
    }

    #[test]
    fn agent_tabs_show_their_creator_using_exact_runtime_fences() {
        use crate::usecase::application::pane::LivePane;
        use usagi_core::domain::agent::{
            AgentLaunchEntry, AgentLaunchOrigin, AgentLaunchProvenance, AgentLaunchSource,
        };

        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mcp = runtime_ref(workspace, session);
        let manual = runtime_ref(workspace, session);
        let missing = runtime_ref(workspace, session);
        let shell = runtime_ref(workspace, session);
        let mut foreign = missing.clone();
        foreign.terminal.daemon_generation = DaemonGeneration::new();
        let pane = PaneState::with_live(
            PaneSelection::None,
            vec![
                LivePane {
                    terminal: mcp.terminal.clone(),
                    kind: PaneKind::Agent,
                },
                LivePane {
                    terminal: manual.terminal.clone(),
                    kind: PaneKind::Agent,
                },
                LivePane {
                    terminal: missing.terminal.clone(),
                    kind: PaneKind::Agent,
                },
                LivePane {
                    terminal: shell.terminal,
                    kind: PaneKind::Terminal,
                },
            ],
        );
        let item = |runtime, source| {
            let origin = AgentLaunchOrigin {
                source,
                entrypoint: AgentLaunchEntry::Agent,
                caller: None,
                caller_operation_id: None,
                client: None,
                operation_id: OperationId::new(),
                at: now(),
            };
            AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                runtime,
                operation_id: None,
                agent_id: None,
                continuation: AgentContinuationRef::new(),
                state: AgentRuntimeInventoryState::Live,
                resumed_from: None,
                launch_provenance: Some(AgentLaunchProvenance {
                    agent_id: None,
                    created: Some(origin.clone()),
                    launched: origin,
                }),
            }
        };
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                item(mcp, AgentLaunchSource::Mcp),
                item(manual, AgentLaunchSource::Manual),
                item(foreign, AgentLaunchSource::Mcp),
            ],
            resumable: Vec::new(),
        };
        let state = AppState::home(workspace, vec![session]);
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "worker", "/work")],
        )
        .with_pane(&pane);
        assert_eq!(home.pane_tabs[0].label, "Agent");
        let mut home = home.with_agent_inventory(Some(&inventory));
        assert_eq!(home.pane_tabs[0].label, "Agent [MCP]");
        assert_eq!(home.pane_tabs[1].label, "Agent [Manual]");
        assert_eq!(home.pane_tabs[2].label, "Agent [Unknown]");
        assert_eq!(home.pane_tabs[3].label, "Terminal");
        home.apply_agent_inventory(Some(&inventory), None);
        assert_eq!(home.pane_tabs[0].label, "Agent [MCP]");
    }

    #[test]
    fn session_favorites_project_a_star_without_changing_labels_or_hierarchy() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let row = projected_session(session, "builder", "/work/builder");
        let _ = crate::usecase::application::controller::update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionFavorites(BTreeSet::from([session]))),
        );
        let mut home = HomeProjection::from_state(&state, "work", &[row]);
        assert_eq!(home.sessions[0].label, "builder");
        assert_eq!(super::organization_label(&home.sessions[0]), "★ builder");
        let mut nested = home.sessions[0].clone();
        nested.organization_depth = 2;
        assert_eq!(super::organization_label(&nested), "  └─ ★ builder");
        let rendered = render_home_at(30, 100, &home, Utc::now()).join("\n");
        assert!(widgets::strip_ansi(&rendered).contains("★ builder"));
        home.sessions = Arc::from([nested]);
        let row = Selection::Target(Target::Session(session));
        for (mode, selected, current, style) in [
            (HomeMode::Switch, true, false, Role::Accent.style().bold()),
            (HomeMode::Switch, false, true, Style::new().dim()),
            (HomeMode::Closeup, false, true, Role::Accent.style().bold()),
            (HomeMode::Closeup, false, false, Role::Accent.style()),
        ] {
            home.mode = mode;
            home.selected = if selected { row } else { Selection::NewSession };
            home.active = current.then_some(session);
            let lines = home_row_lines_at(30, &home, row, SidebarDiffColumns::default(), 0, now());
            assert!(lines[0].contains(&style.fg(Color::Yellow).paint("★")));
            assert!(lines[0].contains(&style.paint("  └─ ")));
            assert!(lines[0].contains(&style.paint(" builder")));
            assert!(widgets::strip_ansi(&lines[0]).contains("  └─ ★ builder"));
            assert_eq!(display_width(&lines[0]), 30);
        }
        Arc::make_mut(&mut home.sessions)[0].lifecycle = SessionLifecycle::Failed;
        home.mode = HomeMode::Switch;
        home.selected = row;
        let failed = home_row_lines_at(30, &home, row, SidebarDiffColumns::default(), 0, now());
        assert!(failed[0].contains(&Style::new().fg(Color::Yellow).bold().paint("★")));
        assert!(failed[0].contains(&Role::Danger.style().bold().paint(" builder")));

        Arc::make_mut(&mut home.sessions)[0].removing = true;
        for frame in 0..8 {
            home.mascot_tick = frame * 4;
            let removing =
                home_row_lines_at(30, &home, row, SidebarDiffColumns::default(), 0, now());
            assert!(removing[0].contains(&Style::new().fg(Color::Yellow).paint("★")));
            assert!(widgets::strip_ansi(&removing[0]).contains("  └─ ★ builder"));
        }
        let session = &mut Arc::make_mut(&mut home.sessions)[0];
        session.removing = false;
        session.lifecycle = SessionLifecycle::Available;
        let clipped = home_row_lines_at(7, &home, row, SidebarDiffColumns::default(), 0, now());
        assert!(!clipped[0].contains('★'));
        assert!(!clipped[0].contains(";33m"));
        assert_eq!(display_width(&clipped[0]), 7);
    }

    /// Build a Home projection with the given lifecycle and Agent phase.
    fn home_with_session_states(rows: &[(SessionLifecycle, Option<AgentPhase>)]) -> HomeProjection {
        let workspace = WorkspaceId::new();
        let ids = rows.iter().map(|_| SessionId::new()).collect::<Vec<_>>();
        let mut state = AppState::home(workspace, ids.clone());
        let mut projected = Vec::new();
        for (index, (lifecycle, phase)) in rows.iter().enumerate() {
            let id = ids[index];
            if let Some(phase) = *phase {
                let _ = update(
                    &mut state,
                    AppEvent::Backend(BackendEvent::RuntimePhase {
                        runtime: runtime_ref(workspace, id),
                        phase,
                    }),
                );
            }
            let mut session = projected_session(id, &format!("s{index}"), "/work");
            session.lifecycle = *lifecycle;
            projected.push(session);
        }
        HomeProjection::from_state(&state, "atlas", &projected)
    }

    fn daemon_metrics() -> DaemonMetrics {
        DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: 42,
            cpu_percent_hundredths: 123,
            resident_memory_bytes: 45 * MEBIBYTE,
            active_subscribers: 1,
            dropped_updates: 0,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency {
                in_use: 1,
                limit: 16,
            }),
            failed_background_workers: 0,
            build: None,
        }
    }

    /// The summary counts each session exactly once under the documented
    /// session 行は「まとめ / 変更履歴 / Agent」の 3 行で、3 行目がその session に
    /// 属する Agent の状態を述べる。Agent の数で行数を変えないので、`+ new session`
    /// の位置も pointer の hit-test も Agent の有無に左右されない。
    #[test]
    fn a_session_row_states_its_agents_on_a_third_line() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        for phase in [
            AgentPhase::Waiting,
            AgentPhase::Running,
            AgentPhase::Running,
        ] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase {
                    runtime: runtime_ref(workspace, session),
                    phase,
                }),
            );
        }
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );

        let rows = home_row_lines_at(
            LEFT_WIDTH,
            &home,
            Selection::Target(Target::Session(session)),
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        assert_eq!(rows.len(), SESSION_ROW_LINES);
        assert!(strip(&rows[0]).contains("builder"), "{:?}", strip(&rows[0]));
        assert!(strip(&rows[1]).contains("now"), "{:?}", strip(&rows[1]));
        // Agent 1 体につき記号 1 つ。waiting が先頭に来る（注意順）。
        let agents = strip(&rows[2]);
        assert!(agents.contains(AGENT_ICON), "{agents:?}");
        assert!(agents.contains("◆ ● ●"), "{agents:?}");
        assert!(agents.contains("1 wait · 2 run"), "{agents:?}");
        assert!(
            rows.iter()
                .all(|line| widgets::display_width(line) == LEFT_WIDTH)
        );
    }

    /// session 行に属さない runtime は Agent 行に混ぜない。workspace root の Agent と、
    /// 表示中でない session の Agent が他の session の行数に足されると、その行の記号列も
    /// pointer の hit-test も嘘になる。
    #[test]
    fn runtimes_outside_the_visible_session_rows_join_no_agent_line() {
        let workspace = WorkspaceId::new();
        let shown = SessionId::new();
        let hidden = SessionId::new();
        let mut state = AppState::home(workspace, vec![shown, hidden]);
        let root = AgentRuntimeRef::new(
            AgentRuntimeId::new(),
            TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: workspace,
                session_id: None,
                worktree_id: WorktreeId::new(),
            },
            None,
        )
        .expect("a root runtime owns a root terminal");
        for runtime in [root, runtime_ref(workspace, hidden)] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase {
                    runtime,
                    phase: AgentPhase::Running,
                }),
            );
        }
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: runtime_ref(workspace, shown),
                phase: AgentPhase::Running,
            }),
        );
        // 投影する row は 1 件だけ。root runtime と、行を持たない session の runtime は
        // どの束にも入らない。
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(shown, "builder", "/work/builder")],
        );
        assert_eq!(home.session_agents.len(), 1);
        assert_eq!(home.session_agents[&shown].len(), 1);
    }

    /// Agent を 1 体も持たない session でも行は残り、`—` で「いない」と言う。空行に
    /// 潰すと、Agent がいないのか描き損ねたのかを読者が区別できない。
    #[test]
    fn a_session_without_agents_says_so_instead_of_leaving_a_blank_line() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "quiet", "/work/quiet")],
        );
        let rows = home_row_lines_at(
            LEFT_WIDTH,
            &home,
            Selection::Target(Target::Session(session)),
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        assert_eq!(rows.len(), SESSION_ROW_LINES);
        let agents = strip(&rows[2]);
        assert!(
            agents.contains(&format!("{AGENT_ICON} {UNREPORTED}")),
            "{agents:?}"
        );
    }

    /// 使用できない session（`failed` / 削除中）も同じ 3 行を占める。行数を row 種別
    /// だけで決める controller の hit-test と食い違わせないため。
    #[test]
    fn unusable_session_rows_keep_the_three_line_footprint() {
        let workspace = WorkspaceId::new();
        let failed = SessionId::new();
        let removing = SessionId::new();
        let state = AppState::home(workspace, vec![failed, removing]);
        let mut failed_row = projected_session(failed, "broken", "/work/broken");
        failed_row.lifecycle = usagi_core::domain::session_lifecycle::SessionLifecycle::Failed;
        failed_row.failure_summary = Some("worktree missing".to_owned());
        let mut removing_row = projected_session(removing, "going", "/work/going");
        removing_row.removing = true;
        let home = HomeProjection::from_state(&state, "atlas", &[failed_row, removing_row]);
        for session in [failed, removing] {
            let rows = home_row_lines_at(
                LEFT_WIDTH,
                &home,
                Selection::Target(Target::Session(session)),
                SidebarDiffColumns::default(),
                PR_RESERVE_WIDTH,
                now(),
            );
            assert_eq!(rows.len(), SESSION_ROW_LINES);
            assert_eq!(
                rows.len(),
                home_row_height(Selection::Target(Target::Session(session)))
            );
        }
    }

    #[test]
    fn removing_session_row_keeps_the_switch_cursor_visible() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut removing = projected_session(session, "going", "/work/going");
        removing.removing = true;
        let state = AppState::home(workspace, vec![session]);
        let selected = HomeProjection::from_state(&state, "atlas", std::slice::from_ref(&removing));
        let row = Selection::Target(Target::Session(session));
        let selected_lines = home_row_lines_at(
            LEFT_WIDTH,
            &selected,
            row,
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        assert!(strip(&selected_lines[0]).starts_with(SESSION_CURSOR_ICON));

        let mut unselected_state = state;
        let _ = update(&mut unselected_state, AppEvent::Key(AppKey::Down));
        let unselected =
            HomeProjection::from_state(&unselected_state, "atlas", std::slice::from_ref(&removing));
        let unselected_lines = home_row_lines_at(
            LEFT_WIDTH,
            &unselected,
            row,
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        assert!(!strip(&unselected_lines[0]).starts_with('>'));
    }

    #[test]
    fn sidebar_and_garden_show_the_same_company_hierarchy_and_roles() {
        assert_eq!(role_identity("director"), "♛ Director");
        assert_eq!(role_identity("reviewer"), "◇ Reviewer");
        assert_eq!(role_identity("qa-custom"), "• qa-custom");
        let workspace = WorkspaceId::new();
        let manager = SessionId::new();
        let worker = SessionId::new();
        let mut state = AppState::home(workspace, vec![manager, worker]);
        let mut manager_row = projected_session(manager, "planning", "/work/planning");
        manager_row.role_id = Some("manager".to_owned());
        manager_row.organization_depth = 0;
        let mut worker_row = projected_session(worker, "api", "/work/api");
        worker_row.role_id = Some("worker".to_owned());
        worker_row.parent_session_id = Some(manager);
        worker_row.organization_depth = 1;
        let rows = [manager_row, worker_row];

        let sidebar = HomeProjection::from_ordered_state(&state, "atlas", Arc::from(rows.to_vec()));
        let manager_lines = home_row_lines_at(
            LEFT_WIDTH,
            &sidebar,
            Selection::Target(Target::Session(manager)),
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        let worker_lines = home_row_lines_at(
            LEFT_WIDTH,
            &sidebar,
            Selection::Target(Target::Session(worker)),
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        let manager_line = strip(&manager_lines[0]);
        let worker_line = strip(&worker_lines[0]);
        assert!(
            manager_line.contains("planning  ◆ Manager"),
            "{manager_line:?}"
        );
        assert!(worker_line.contains("└─ api  ● Worker"), "{worker_line:?}");

        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let garden = HomeProjection::from_ordered_state(&state, "atlas", Arc::from(rows));
        let garden = garden.garden_sessions.as_ref().expect("garden projection");
        assert_eq!(garden[0].label, "◆ Manager · planning");
        assert_eq!(garden[1].label, "● Worker · planning › api");
    }

    /// sidebar の agent 行と Garden の plot は同じ束を読む。片方だけが inventory を
    /// 重ねると、同じ session の Agent 数が画面の 2 か所で食い違う。
    #[test]
    fn the_sidebar_and_the_garden_report_the_same_agents() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let waiting = runtime_ref(workspace, session);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: waiting.clone(),
                phase: AgentPhase::Waiting,
            }),
        );
        let live = runtime_ref(workspace, session);
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: waiting,
                    continuation: AgentContinuationRef::new(),
                    state: AgentRuntimeInventoryState::Live,
                    resumed_from: None,
                },
                AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: live,
                    continuation: AgentContinuationRef::new(),
                    state: AgentRuntimeInventoryState::Live,
                    resumed_from: None,
                },
            ],
            resumable: Vec::new(),
        };
        let rows = &[projected_session(session, "builder", "/work/builder")];
        let sidebar = HomeProjection::from_state(&state, "atlas", rows)
            .with_agent_inventory(Some(&inventory));
        // inventory は runtime-local な Waiting を Live へ潰さず、未知の 1 体だけ足す。
        assert_eq!(sidebar.session_agents[&session].len(), 2);
        let agents = strip(&sidebar_agent_line(
            &sidebar.session_agents[&session],
            LEFT_WIDTH,
            false,
            false,
            false,
        ));
        assert!(agents.contains("1 wait · 1 run"), "{agents:?}");

        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let garden = HomeProjection::from_state(&state, "atlas", rows)
            .with_agent_inventory(Some(&inventory));
        assert_eq!(
            garden.garden_sessions.as_ref().expect("garden")[0].agents,
            garden.session_agents[&session]
        );
        assert_eq!(garden.session_agents, sidebar.session_agents);
    }

    #[test]
    fn interrupted_inventory_without_a_tab_creates_no_sidebar_or_garden_agent() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let runtime = runtime_ref(workspace, session);
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime,
                continuation: AgentContinuationRef::new(),
                state: AgentRuntimeInventoryState::Interrupted,
                resumed_from: None,
            }],
            resumable: Vec::new(),
        };
        let panes = PaneRegistry::new(Some(Target::Session(session)));
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        )
        .with_agent_inventory_and_panes(Some(&inventory), &panes);

        assert!(home.session_agents.is_empty());
        assert_eq!(
            home.daemon_runtimes.as_ref().map(Vec::len),
            Some(1),
            "diagnostic inventory remains visible without inventing an actionable tab"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // Exercise both surfaces, observation states, and exact fences.
    fn loading_inventory_keeps_only_exact_visible_tabs_in_sidebar_and_garden() {
        use crate::usecase::application::pane::{
            LivePane, PaneEvent, PaneRegistryEvent, reduce_registry,
        };
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let live = runtime_ref(workspace, session);
        let history = runtime_ref(workspace, session);
        let dismissed = runtime_ref(workspace, session);
        let superseded = runtime_ref(workspace, session);
        for (runtime, phase) in [
            (live.clone(), AgentPhase::Waiting),
            (history.clone(), AgentPhase::Interrupted),
            (dismissed.clone(), AgentPhase::Running),
            (superseded.clone(), AgentPhase::Interrupted),
        ] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase { runtime, phase }),
            );
        }
        let mut inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: [live.clone(), history.clone(), dismissed, superseded.clone()]
                .into_iter()
                .map(|runtime| AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    state: if runtime == live {
                        AgentRuntimeInventoryState::Live
                    } else {
                        AgentRuntimeInventoryState::Interrupted
                    },
                    runtime,
                    continuation: AgentContinuationRef::new(),
                    resumed_from: None,
                })
                .collect(),
            resumable: Vec::new(),
        };
        let mut panes = PaneRegistry::new(Target::Session(session));
        let _ = reduce_registry(
            &mut panes,
            PaneRegistryEvent::Pane {
                target: Target::Session(session),
                event: PaneEvent::Restore(LivePane {
                    terminal: live.terminal.clone(),
                    kind: PaneKind::Agent,
                }),
            },
        );
        // A matching lineage with a different exact terminal must not admit
        // the old runtime's cached phase during loading or with an inventory.
        inventory.runtimes[3].runtime.terminal.terminal_id = TerminalId::new();
        let tabs = crate::usecase::application::interrupted_tab::project(
            &inventory,
            workspace,
            &std::collections::BTreeSet::from([session]),
            &[],
            &std::collections::BTreeSet::from([inventory.runtimes[2].continuation]),
            &std::collections::BTreeSet::new(),
        )
        .tabs;
        let _ = reduce_registry(
            &mut panes,
            PaneRegistryEvent::Pane {
                target: Target::Session(session),
                event: PaneEvent::RestoreInterrupted { tabs },
            },
        );
        inventory.runtimes[3].runtime.terminal = superseded.terminal;
        for garden in [false, true] {
            if garden {
                let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
                let _ = update(
                    &mut state,
                    AppEvent::Key(AppKey::SubmitOverview("garden".into())),
                );
            }
            for observation in [None, Some(&inventory)] {
                let home = HomeProjection::from_state(
                    &state,
                    "atlas",
                    &[projected_session(session, "builder", "/work/builder")],
                )
                .with_agent_inventory_and_panes(observation, &panes);
                let agents = &home.session_agents[&session];
                assert_eq!(agents.len(), 2);
                assert!(agents.iter().any(|agent| {
                    agent.runtime_id == live.agent_runtime_id && agent.phase == AgentPhase::Waiting
                }));
                assert!(agents.iter().any(|agent| {
                    agent.runtime_id == history.agent_runtime_id
                        && agent.phase == AgentPhase::Interrupted
                }));
                if garden {
                    assert_eq!(&home.garden_sessions.as_ref().unwrap()[0].agents, agents);
                }
            }
        }
        let empty = PaneRegistry::new(Target::Session(session));
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        )
        .with_agent_inventory_and_panes(None, &empty);
        assert!(home.session_agents.is_empty());
        assert_eq!(
            home.garden_sessions.as_ref().unwrap()[0].agents,
            [] as [crate::presentation::widgets::agent_status::AgentStatus; 0]
        );
    }

    #[test]
    fn garden_branch_uses_the_canonical_name_after_a_display_rename() {
        let record = session(
            "checkout-flow-v2",
            Some("New checkout"),
            SessionOrigin::Human,
        );
        let projected = ProjectedSession::from_record(SessionId::new(), &record);
        assert_eq!(projected.label, "New checkout");
        assert_eq!(projected.branch, "usagi/checkout-flow-v2");
    }

    #[test]
    fn garden_projects_the_daemon_session_dispatch_status() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionRoles(BTreeMap::from([(
                session,
                SessionRoleProjection {
                    director_continuation: None,
                    creator_continuation: None,
                    role_id: None,
                    role_summary: None,
                    parent_session_id: None,
                    agent_status: Some(DispatchAgentStatus::Idle),
                    agent_phase: None,
                },
            )]))),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );

        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );
        assert_eq!(
            home.garden_sessions.as_ref().expect("garden")[0].agent_status,
            Some(DispatchAgentStatus::Idle)
        );
    }

    /// runtime-local push の `Interrupted` は、session 単位の fold を通さずに
    /// Agent 行と Garden へ届く。中断した Agent（＝resume 待ち）が完了した Agent と
    /// 同じ記号・同じ件数へ潰れると、sidebar からは「手が止まっている」ことが読めない。
    #[test]
    fn a_runtime_local_interrupt_is_not_folded_into_done() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let interrupted = runtime_ref(workspace, session);
        let ended = runtime_ref(workspace, session);
        for (runtime, phase) in [
            (interrupted, AgentPhase::Interrupted),
            (ended, AgentPhase::Ended),
        ] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase { runtime, phase }),
            );
        }
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );
        let agents = home.session_agents[&session].clone();
        // 注目順で中断が先。fold が残っていると両方 `Ended` になり、この順序も消える。
        assert_eq!(
            widgets::agent_status::ordered(&agents)
                .into_iter()
                .map(|agent| agent.phase)
                .collect::<Vec<_>>(),
            vec![AgentPhase::Interrupted, AgentPhase::Ended]
        );
        let line = strip(&sidebar_agent_line(
            &agents, LEFT_WIDTH, false, false, false,
        ));
        assert!(line.contains("1 int · 1 done"), "{line:?}");
        assert!(
            line.contains(widgets::agent_status::glyph(AgentPhase::Interrupted)),
            "{line:?}"
        );
        // session 単位の fold は変えない。中断も完了も、target としては `Done` である。
        assert_eq!(
            state.phase_for(Target::Session(session)),
            crate::usecase::application::controller::TargetPhase::Done
        );
    }

    /// cursor でない Switch 行は 2 行目の Git 列と同じ規則で行ごと沈め、cursor 行の
    /// phase 色は落とさない（色そのものが「待っている」という情報である）。
    #[test]
    fn only_the_uncursored_switch_row_dims_its_agent_line() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: runtime_ref(workspace, session),
                phase: AgentPhase::Waiting,
            }),
        );
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );
        let agents = home.session_agents[&session].clone();
        // cursor 行（selected）は phase 色をそのまま保つ。
        let cursor = sidebar_agent_line(&agents, LEFT_WIDTH, true, false, false);
        assert!(cursor.contains(&Role::Warning.style().bold().paint("◆")));
        // 同じ内容でも、cursor でない Switch 行は行ごと沈める。
        let bright = sidebar_agent_line(&agents, LEFT_WIDTH, false, false, false);
        let inactive = sidebar_agent_line(&agents, LEFT_WIDTH, false, false, true);
        assert_ne!(bright, inactive);
        assert_eq!(strip(&bright), strip(&inactive));
        assert!(!bright.starts_with("\u{1b}[2m"));
        assert!(inactive.starts_with("\u{1b}[2m"));
    }

    /// 狭い sidebar でも桁を溢れさせず、記号列（何体がどの phase か）を要約より
    /// 優先して残す。
    #[test]
    fn a_narrow_sidebar_keeps_the_agent_glyphs_and_drops_their_summary() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        for phase in [AgentPhase::Waiting, AgentPhase::Running] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase {
                    runtime: runtime_ref(workspace, session),
                    phase,
                }),
            );
        }
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );
        let agents = home.session_agents[&session].clone();
        for width in 0..=LEFT_WIDTH {
            let line = sidebar_agent_line(&agents, width, false, false, false);
            assert_eq!(widgets::display_width(&line), width, "width {width}");
        }
        let narrow = strip(&sidebar_agent_line(&agents, 10, false, false, false));
        assert!(narrow.contains("◆ ●"), "{narrow:?}");
        assert!(!narrow.contains("wait"), "{narrow:?}");
    }

    /// precedence, and never reports a finished or interrupted runtime as a
    /// failure — only a `Failed` lifecycle is a failure.
    #[test]
    fn home_sidebar_summarises_running_waiting_and_failed_sessions() {
        let home = home_with_session_states(&[
            (SessionLifecycle::Available, Some(AgentPhase::Running)),
            (SessionLifecycle::Available, Some(AgentPhase::Running)),
            (SessionLifecycle::Available, Some(AgentPhase::Waiting)),
            (SessionLifecycle::Failed, None),
            (SessionLifecycle::Available, Some(AgentPhase::Interrupted)),
            (SessionLifecycle::Available, Some(AgentPhase::Exited)),
            (SessionLifecycle::Available, Some(AgentPhase::Ended)),
            (SessionLifecycle::Initializing, None),
        ]);

        let frame = joined_home(&home);
        assert!(frame.contains("run 2 wait 1 fail 1"), "{frame}");
    }

    /// A failed row and a still-live phase report can overlap for a frame while
    /// the snapshot catches up. `Failed` wins, so the session is not counted twice.
    #[test]
    fn a_failed_session_outranks_a_runtime_that_still_reports_running() {
        let home =
            home_with_session_states(&[(SessionLifecycle::Failed, Some(AgentPhase::Running))]);
        let frame = joined_home(&home);
        assert!(frame.contains("fail 1"), "{frame}");
        assert!(!frame.contains("run "), "{frame}");
    }

    #[test]
    fn the_session_state_summary_omits_the_classes_with_no_session() {
        let home =
            home_with_session_states(&[(SessionLifecycle::Available, Some(AgentPhase::Waiting))]);
        let frame = joined_home(&home);
        assert!(frame.contains("wait 1"), "{frame}");
        assert!(!frame.contains("run "), "{frame}");
        assert!(!frame.contains("fail "), "{frame}");
    }

    /// An empty workspace and a workspace with nothing to report both leave the
    /// sidecar as it was before the summary existed, rather than drawing zeros.
    #[test]
    fn a_quiet_workspace_draws_no_session_state_row() {
        let baseline = joined_home(&home_with_session_states(&[]));
        let quiet = joined_home(&home_with_session_states(&[
            (SessionLifecycle::Available, Some(AgentPhase::Ready)),
            (SessionLifecycle::Deleting, None),
        ]));
        for frame in [&baseline, &quiet] {
            for label in ["run ", "wait ", "fail "] {
                assert!(!frame.contains(label), "{label} in {frame}");
            }
        }
    }

    /// The counts are derived from the lifecycle / phase projection, not from the
    /// daemon metrics schema, so they are drawn even while no observation has
    /// arrived — and they never displace the metrics row.
    #[test]
    fn the_state_row_needs_no_metrics_and_sits_above_the_metrics_row() {
        let home =
            home_with_session_states(&[(SessionLifecycle::Available, Some(AgentPhase::Running))]);

        let without = home_left_pane(30, LEFT_WIDTH, &home, now());
        assert!(without.iter().any(|line| strip(line).contains("run 1")));
        assert!(without.iter().all(|line| !strip(line).contains(CPU_ICON)));

        let with_metrics = home_left_pane(
            30,
            LEFT_WIDTH,
            &home.with_metrics(Some(daemon_metrics())),
            now(),
        );
        let state_row = with_metrics
            .iter()
            .position(|line| strip(line).contains("run 1"))
            .expect("session state row");
        // session 行の Agent 行も同じ Agent glyph を使うため、mascot sidecar の
        // concurrency 行は state 行より下だけを探す。
        let concurrency_row = with_metrics
            .iter()
            .skip(state_row)
            .position(|line| strip(line).contains(AGENT_ICON))
            .map(|offset| state_row + offset)
            .expect("agent concurrency row");
        let metrics_row = with_metrics
            .iter()
            .position(|line| strip(line).contains(CPU_ICON))
            .expect("daemon metrics row");
        // The state row stays topmost and the process row stays bottom-most; the
        // Agent concurrency projection occupies the row between them.
        assert_eq!(concurrency_row, state_row + 1);
        assert_eq!(metrics_row, state_row + 2);
        // Every status begins in the same column beside the rabbit.
        assert_eq!(
            strip(&with_metrics[state_row]).find("run 1"),
            strip(&with_metrics[metrics_row]).find(CPU_ICON)
        );
        assert_eq!(
            strip(&with_metrics[state_row]).find("run 1"),
            strip(&with_metrics[concurrency_row]).find(AGENT_ICON)
        );
    }

    /// Narrow sidebars keep the existing degradation: too narrow for the rabbit
    /// drops the whole mascot block, and a middling width clips the status text
    /// instead of overflowing the pane.
    #[test]
    fn a_narrow_sidebar_drops_or_clips_the_state_row_without_overflowing() {
        let home = home_with_session_states(&[(SessionLifecycle::Failed, None)]);

        let dropped = home_left_pane(20, 8, &home, now());
        assert!(dropped.iter().all(|line| !strip(line).contains("fail 1")));
        assert!(dropped.iter().all(|line| display_width(line) <= 8));

        let clipped = home_left_pane(20, 14, &home, now());
        assert!(clipped.iter().all(|line| display_width(line) <= 14));
    }

    fn joined_home(home: &HomeProjection) -> String {
        render_home(30, 100, home)
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn home_header_director_button_is_dim_until_its_drawer_is_frontmost() {
        // The accent in the right-hand strip marks what is in front. A closed
        // drawer must read like an unselected mode chip (dim) in both Home
        // modes, so it cannot compete with the active mode for attention.
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let dim_button = Style::new()
            .dim()
            .paint(&format!("[ {DIRECTOR_ICON} Director ]"));
        let accent_button = Role::Accent
            .style()
            .bold()
            .reverse()
            .paint(&format!("[ {DIRECTOR_ICON} Director ]"));

        let mut closed = HomeProjection::from_state(&state, "atlas", &[]);
        assert!(home_header_layout(80, &closed).line.ends_with(&dim_button));
        closed.mode = HomeMode::Closeup;
        assert!(home_header_layout(80, &closed).line.ends_with(&dim_button));

        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let mut open = HomeProjection::from_state(&state, "atlas", &[]);
        assert!(home_header_layout(80, &open).line.ends_with(&accent_button));
        open.mode = HomeMode::Closeup;
        assert!(home_header_layout(80, &open).line.ends_with(&accent_button));

        // The clipped narrow-width fallback drops the mode toggle but keeps the
        // same closed-state dimming, so the button never brightens as it shrinks.
        let clipped = home_header_layout(10, &closed).line;
        assert!(clipped.starts_with("\u{1b}[2m"));
        assert!(!clipped.contains("36"));
    }

    #[test]
    fn home_header_director_button_surfaces_running_and_attention_counts_and_keeps_hit_testing() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());

        // Active running count -> Accent styling + `·N` suffix while closed.
        let running = super::DirectorHeaderStatus {
            running: 2,
            waiting: 0,
            failed: 0,
        };
        let running_closed =
            HomeProjection::from_state(&state, "atlas", &[]).with_director_header_status(running);
        let running_button = Role::Accent
            .style()
            .paint(&format!("[ {DIRECTOR_ICON} Director ·2 ]"));
        let running_layout = home_header_layout(80, &running_closed);
        assert!(running_layout.line.ends_with(&running_button));

        // Waiting + failed -> Warning+bold styling + `!N` suffix, taking priority over running.
        let attention = super::DirectorHeaderStatus {
            running: 3,
            waiting: 1,
            failed: 2,
        };
        assert_eq!(attention.attention(), 3);
        let attention_closed =
            HomeProjection::from_state(&state, "atlas", &[]).with_director_header_status(attention);
        let warning_button = Role::Warning
            .style()
            .bold()
            .paint(&format!("[ {DIRECTOR_ICON} Director !3 ]"));
        let attention_layout = home_header_layout(80, &attention_closed);
        assert!(attention_layout.line.ends_with(&warning_button));

        // Wider `[ ♛ Director !3 ]` button remains fully hit-testable at row 0.
        let director_cols: Vec<u16> = (0u16..80)
            .filter(|col| {
                home_header_action_at(80, &attention_closed, *col, 0)
                    == Some(HomeHeaderAction::Director)
            })
            .collect();
        assert_eq!(
            director_cols.len(),
            display_width(&format!("[ {DIRECTOR_ICON} Director !3 ]"))
        );

        // Focused drawer keeps Accent+bold+reverse styling with the compact badge text.
        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let attention_open =
            HomeProjection::from_state(&state, "atlas", &[]).with_director_header_status(attention);
        let focused_button = Role::Accent
            .style()
            .bold()
            .reverse()
            .paint(&format!("[ {DIRECTOR_ICON} Director !3 ]"));
        assert!(
            home_header_layout(80, &attention_open)
                .line
                .ends_with(&focused_button)
        );
    }

    fn pending_confirm_decision(
        workspace: WorkspaceId,
    ) -> usagi_core::domain::user_decision::UserDecision {
        usagi_core::domain::user_decision::UserDecision {
            decision_id: UserDecisionId::new(),
            owner: usagi_core::domain::user_decision::UserDecisionOwner {
                workspace_id: workspace,
                session_id: None,
                caller: usagi_core::domain::agent::CallerRef {
                    session_id: None,
                    agent_id: usagi_core::domain::id::AgentId::new(),
                },
                run_id: OperationId::new(),
            },
            title: "confirm".to_owned(),
            prompt: String::new(),
            options: vec![usagi_core::domain::user_decision::UserDecisionOption {
                pros: Vec::new(),
                cons: Vec::new(),
                id: "ok".to_owned(),
                label: "ok".to_owned(),
                description: None,
            }],
            allow_freeform: false,
            allow_comment: false,
            require_confirmation: false,
            recommendation: None,
            selection_limits: None,
            selection_mode: usagi_core::domain::user_decision::UserDecisionSelectionMode::Single,
            context: Vec::new(),
            expires_at: None,
            idempotency_key: None,
            status: usagi_core::domain::user_decision::UserDecisionStatus::Pending,
            answer: None,
            created_at: now(),
            resolved_at: None,
        }
    }

    #[test]
    fn home_header_layout_and_hit_test_share_notice_and_drawer_geometry() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        // A pending decision makes the notice badge unread; closing its
        // auto-opened overlay leaves the badge on the header without an overlay.
        let decision = pending_confirm_decision(workspace);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![decision],
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        assert_eq!(state.overlay(), None);
        let mut home = HomeProjection::from_state(&state, "日本語 workspace", &[]);
        for width in [1, 16] {
            let layout = home_header_layout(width, &home);
            assert_eq!(display_width(&layout.line), width);
            assert!(
                (0..width)
                    .all(|column| layout.action_at(column) != Some(HomeHeaderAction::Decisions))
            );
        }

        let text_banner = strip(&home_notice_banner(
            100,
            &home.clone().with_icon_mode(IconMode::Text),
        ));
        assert!(text_banner.contains("click Reply needed"));
        // The decision notice is highlighted in the warning color (yellow).
        assert!(home_notice_banner(100, &home).contains("\u{1b}[33m"));

        // When no unread decision occupies the row, a safe controller notice is surfaced.
        let mut noticed_state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut noticed_state,
            AppEvent::Backend(BackendEvent::Notice(
                crate::usecase::application::controller::Notice::new("Session cache: idle"),
            )),
        );
        let noticed_home = HomeProjection::from_state(&noticed_state, "work", &[]);
        let noticed_banner = strip(&home_notice_banner(100, &noticed_home));
        assert!(
            noticed_banner.contains("Session cache: idle"),
            "{noticed_banner}"
        );
        assert_eq!(display_width(&noticed_banner), 100);

        let layout = home_header_layout(100, &home);
        assert_eq!(display_width(&layout.line), 100);
        assert!(!strip(&layout.line).contains("USAGI"));
        assert!(!strip(&layout.line).contains("日本語 workspace"));
        assert!(strip(&layout.line).contains(&format!("{DIRECTOR_ICON} Director")));
        assert!(strip(&layout.line).contains(DECISION_NOTICE_ICON));
        assert!(!strip(&layout.line).contains('🔔'));
        assert!(strip(&layout.line).contains(&format!("{ROOT_TERMINAL_ICON} Shell")));
        assert!(strip(&layout.line).contains("Reply needed"));

        // On narrow widths where Director + Reply needed fit but Shell + mode do
        // not, Reply needed stays visible and clickable instead of disappearing.
        let narrow = home_header_layout(36, &home);
        let narrow_plain = strip(&narrow.line);
        assert_eq!(display_width(&narrow.line), 36);
        assert!(narrow_plain.contains("Reply needed (1)"), "{narrow_plain}");
        assert!(narrow_plain.contains("Director"), "{narrow_plain}");
        assert!(!narrow_plain.contains("Shell"), "{narrow_plain}");
        assert!(
            (0..36).any(|column| narrow.action_at(column) == Some(HomeHeaderAction::Decisions))
        );
        assert!(layout.line.contains("\u{1b}[1;33m"));
        let workspace_columns = (0..100)
            .filter(|column| layout.action_at(*column) == Some(HomeHeaderAction::Director))
            .collect::<Vec<_>>();
        let notice_columns = (0..100)
            .filter(|column| layout.action_at(*column) == Some(HomeHeaderAction::Decisions))
            .collect::<Vec<_>>();
        let terminal_columns = (0..100)
            .filter(|column| layout.action_at(*column) == Some(HomeHeaderAction::RootTerminal))
            .collect::<Vec<_>>();
        assert_ne!(workspace_columns, [] as [usize; 0]);
        assert_ne!(notice_columns, [] as [usize; 0]);
        assert_ne!(terminal_columns, [] as [usize; 0]);
        for column in workspace_columns {
            assert_eq!(
                home_header_action_at(100, &home, u16::try_from(column).unwrap(), 0),
                Some(HomeHeaderAction::Director)
            );
        }
        for column in notice_columns {
            assert_eq!(
                home_header_action_at(100, &home, u16::try_from(column).unwrap(), 0),
                Some(HomeHeaderAction::Decisions)
            );
        }
        for column in terminal_columns {
            assert_eq!(
                home_header_action_at(100, &home, u16::try_from(column).unwrap(), 0),
                Some(HomeHeaderAction::RootTerminal)
            );
        }
        assert_eq!(home_header_action_at(100, &home, 99, 1), None);
        let closed_line = home_header_layout(100, &home).line;

        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        home = HomeProjection::from_state(&state, "日本語 workspace", &[]);
        // The open drawer highlights the header button (adds the reverse SGR
        // attribute), so its rendered header differs from the closed one.
        let open_line = home_header_layout(100, &home).line;
        assert_ne!(open_line, closed_line);
        assert!(open_line.contains("1;7"));
    }

    #[test]
    fn read_pending_decisions_keep_a_plain_warning_badge() {
        // Reading the list clears the unread emphasis but keeps the pending
        // badge, so an unanswered decision stays discoverable.
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![pending_confirm_decision(workspace)],
            }),
        );
        // Dismiss the auto-opened editor and list, then read the list.
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        assert_eq!(state.unread_decision_ids().len(), 1);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDecisions));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        assert_eq!(state.overlay(), None);
        assert!(state.unread_decision_ids().is_empty());
        let home = HomeProjection::from_state(&state, "日本語 workspace", &[]);
        let read_line = home_header_layout(100, &home).line;
        assert!(strip(&read_line).contains("Reply needed (1)"));
        assert!(read_line.contains("\u{1b}[33m"));
        assert!(!read_line.contains("\u{1b}[1;33m"));
    }

    #[test]
    fn saved_decision_answers_remain_accessible_without_pending_questions() {
        let workspace = WorkspaceId::new();
        let mut saved = pending_confirm_decision(workspace);
        saved.status = usagi_core::domain::user_decision::UserDecisionStatus::Resolved;
        saved.answer = Some(
            usagi_core::domain::user_decision::UserDecisionAnswer::Option {
                option_id: saved.options[0].id.clone(),
                comment: None,
            },
        );
        let mut state = AppState::home(workspace, vec![]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![saved],
            }),
        );
        let home = HomeProjection::from_state(&state, "work", &[]);
        let layout = home_header_layout(120, &home);
        assert!(strip(&layout.line).contains("Saved answers (1)"));
        assert!(!strip(&layout.line).contains("Reply needed"));
        assert!((0..120).any(|col| layout.action_at(col) == Some(HomeHeaderAction::Decisions)));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDecisions));
        let home = HomeProjection::from_state(&state, "work", &[]);
        assert!(joined_home(&home).contains("Answers awaiting receipt"));
    }

    #[test]
    fn garden_projects_pending_decisions_to_their_owned_session() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let decision = usagi_core::domain::user_decision::UserDecision {
            decision_id: UserDecisionId::new(),
            owner: usagi_core::domain::user_decision::UserDecisionOwner {
                workspace_id: workspace,
                session_id: Some(session),
                caller: usagi_core::domain::agent::CallerRef {
                    session_id: Some(session),
                    agent_id: usagi_core::domain::id::AgentId::new(),
                },
                run_id: OperationId::new(),
            },
            title: "confirm".to_owned(),
            prompt: "continue?".to_owned(),
            options: vec![usagi_core::domain::user_decision::UserDecisionOption {
                pros: Vec::new(),
                cons: Vec::new(),
                id: "ok".to_owned(),
                label: "OK".to_owned(),
                description: None,
            }],
            allow_freeform: false,
            allow_comment: false,
            require_confirmation: false,
            recommendation: None,
            selection_limits: None,
            selection_mode: usagi_core::domain::user_decision::UserDecisionSelectionMode::Single,
            context: Vec::new(),
            expires_at: None,
            idempotency_key: None,
            status: usagi_core::domain::user_decision::UserDecisionStatus::Pending,
            answer: None,
            created_at: now(),
            resolved_at: None,
        };
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![decision],
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenGarden));

        let projected = projected_session(session, "review", "/work/review");
        let home = HomeProjection::from_state(&state, "atlas", &[projected]);
        let sessions = home.garden_sessions().expect("Garden is open");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].pending_decisions, 1);
    }

    #[test]
    fn home_header_narrow_width_clips_button_and_never_exposes_phantom_hits() {
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        let home = HomeProjection::from_state(&state, "非常に長い workspace 名", &[]);
        for width in [0usize, 1, 8, 18, 56, 80] {
            let normalized = if width == 0 { 80 } else { width };
            let layout = home_header_layout(normalized, &home);
            assert_eq!(display_width(&layout.line), normalized);
            for column in 0..normalized {
                assert_eq!(
                    home_header_action_at(normalized, &home, u16::try_from(column).unwrap(), 0),
                    layout.action_at(column)
                );
            }
            assert_eq!(
                home_header_action_at(normalized, &home, u16::try_from(normalized).unwrap(), 0),
                None
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One projection seam covers closed, independent, and concurrent drawer frames.
    fn drawer_projection_seam_only_replaces_material_while_the_drawer_is_open() {
        let workspace = WorkspaceId::new();
        let material = DirectorDrawerProjection {
            organization_cursor: 0,
            focused: true,
            route: crate::usecase::application::controller::DirectorRoute::Console,
            conversations: vec![DirectorConversation {
                label: "root conversation".to_owned(),
                selected: true,
            }],
            organization: Vec::new(),
            terminal_view: Some(TerminalViewProjection {
                rows: vec!["director agent output".to_owned()],
                row_offset: 0,
                total_rows: 1,
                scroll: 0,
                feedback: None,
            }),
            interrupted_detail: None,
            interrupted_resumable: false,
            feedback: None,
            new: DirectorNewProjection::default(),
        };

        let closed_state = AppState::home(workspace, Vec::new());
        let closed = HomeProjection::from_state(&closed_state, "atlas", &[])
            .with_director_drawer(material.clone());
        let closed_text = render_home(20, 100, &closed).join("\n");
        assert!(!closed_text.contains("root conversation"));
        assert!(!closed_text.contains("director agent output"));

        let mut open_state = AppState::home(workspace, Vec::new());
        let _ = update(&mut open_state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let open = HomeProjection::from_state(&open_state, "atlas", &[])
            .with_director_drawer(material.clone());
        let open_text = render_home(20, 100, &open).join("\n");
        assert!(open_text.contains("Organization / Console"));
        assert!(!open_text.contains("root conversation"));
        assert!(open_text.contains("director agent output"));

        let terminal_material = RootTerminalDrawerProjection {
            focused: false,
            terminal_view: Some(TerminalViewProjection {
                rows: vec!["workspace shell output".to_owned()],
                row_offset: 0,
                total_rows: 1,
                scroll: 0,
                feedback: None,
            }),
            interrupted_history: None,
            tabs: Vec::new(),
            pending: false,
            feedback: None,
            full_height: false,
        };
        let closed_terminal = HomeProjection::from_state(&closed_state, "atlas", &[])
            .with_root_terminal_drawer(terminal_material.clone());
        assert!(
            !render_home(20, 100, &closed_terminal)
                .join("\n")
                .contains("workspace shell output")
        );

        let mut terminal_state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut terminal_state,
            AppEvent::Key(AppKey::ToggleRootTerminalDrawer),
        );
        let open_terminal = HomeProjection::from_state(&terminal_state, "atlas", &[])
            .with_root_terminal_drawer(terminal_material.clone());
        let terminal_text = render_home(20, 100, &open_terminal).join("\n");
        assert!(terminal_text.contains("workspace shell output"));
        assert!(terminal_text.contains("1;7"));

        let _ = update(
            &mut terminal_state,
            AppEvent::Key(AppKey::ToggleDirectorDrawer),
        );
        let session = SessionId::new();
        let target = Target::Session(session);
        let operation = OperationId::new();
        let terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: WorktreeId::new(),
        };
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Succeeded {
                operation,
                terminal,
            },
        );
        let sessions = [projected_session(
            session,
            "selected-session",
            "/work/session",
        )];
        let mut concurrent_state = AppState::home(workspace, vec![session]);
        let _ = update(
            &mut concurrent_state,
            AppEvent::Key(AppKey::ToggleRootTerminalDrawer),
        );
        let _ = update(
            &mut concurrent_state,
            AppEvent::Key(AppKey::ToggleDirectorDrawer),
        );
        let concurrent = HomeProjection::from_state(&concurrent_state, "atlas", &sessions)
            .with_pane(&pane)
            .with_terminal_view(Some(TerminalViewProjection {
                rows: vec!["session output".to_owned()],
                row_offset: 0,
                total_rows: 1,
                scroll: 0,
                feedback: None,
            }))
            .with_director_drawer(material)
            .with_root_terminal_drawer(terminal_material);
        let concurrent_text = render_home(30, 160, &concurrent).join("\n");
        assert!(concurrent_text.contains("director agent output"));
        assert!(concurrent_text.contains("workspace shell output"));
        assert!(concurrent_text.contains("session output"));
        let director = director_drawer::geometry(30, 160);
        assert!(!director.full_width);
        assert_eq!(root_terminal_available_width(30, 160, true), director.left);
        assert_eq!(
            root_terminal_drawer::geometry_for(
                30,
                160,
                root_terminal_available_width(30, 160, true),
            )
            .width,
            director.left,
            "the concurrent Shell must end where Director begins"
        );

        let narrow_text = render_home(30, 79, &concurrent).join("\n");
        assert!(narrow_text.contains("director agent output"));
        assert!(
            !narrow_text.contains("workspace shell output"),
            "a full-width focused Director overlay occludes the Shell at the narrow breakpoint"
        );
        // Header button accent belongs exclusively to the focused drawer.
        let director_active = Role::Accent
            .style()
            .bold()
            .reverse()
            .paint(&format!("[ {DIRECTOR_ICON} Director ]"));
        let director_dim = Style::new()
            .dim()
            .paint(&format!("[ {DIRECTOR_ICON} Director ]"));
        let shell_active = Role::Accent
            .style()
            .bold()
            .reverse()
            .paint(&format!("[ {ROOT_TERMINAL_ICON} Shell ]"));
        let shell_dim = Style::new()
            .dim()
            .paint(&format!("[ {ROOT_TERMINAL_ICON} Shell ]"));
        let director_focused_header = &render_home(30, 160, &concurrent)[0];
        assert!(director_focused_header.contains(&director_active));
        assert!(director_focused_header.contains(&shell_dim));

        // Focusing Shell while Director remains open moves header accent to
        // Shell and brings Shell in front at the narrow full-width breakpoint.
        let mut shell_focused_state = concurrent_state;
        let _ = update(
            &mut shell_focused_state,
            AppEvent::WorkspaceDrawerFocused(
                crate::usecase::application::controller::WorkspaceDrawerFocus::Terminal,
            ),
        );
        let shell_focused = HomeProjection::from_state(&shell_focused_state, "atlas", &sessions)
            .with_director_drawer(DirectorDrawerProjection {
                focused: false,
                route: crate::usecase::application::controller::DirectorRoute::Console,
                terminal_view: Some(TerminalViewProjection {
                    rows: vec!["director agent output".to_owned()],
                    row_offset: 0,
                    total_rows: 1,
                    scroll: 0,
                    feedback: None,
                }),
                ..DirectorDrawerProjection::default()
            })
            .with_root_terminal_drawer(RootTerminalDrawerProjection {
                focused: true,
                terminal_view: Some(TerminalViewProjection {
                    rows: vec!["workspace shell output".to_owned()],
                    row_offset: 0,
                    total_rows: 1,
                    scroll: 0,
                    feedback: None,
                }),
                ..RootTerminalDrawerProjection::default()
            });
        let shell_focused_header = &render_home(30, 160, &shell_focused)[0];
        assert!(shell_focused_header.contains(&shell_active));
        assert!(shell_focused_header.contains(&director_dim));
        let narrow_shell_focused = render_home(30, 79, &shell_focused).join("\n");
        assert!(
            narrow_shell_focused.contains("workspace shell output"),
            "a focused Shell must remain visible above full-width Director at narrow widths"
        );
        assert!(narrow_shell_focused.contains("Director · click to focus"));
    }

    #[test]
    fn shell_drawer_overlays_home_without_reflowing_the_sidebar() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let sessions = [projected_session(
            session,
            "visible-session",
            "/work/session",
        )];
        let closed_state = AppState::home(workspace, vec![session]);
        let closed = HomeProjection::from_state(&closed_state, "atlas", &sessions);

        let mut open_state = closed_state;
        let _ = update(
            &mut open_state,
            AppEvent::Key(AppKey::ToggleRootTerminalDrawer),
        );
        let open = HomeProjection::from_state(&open_state, "atlas", &sessions)
            .with_root_terminal_drawer(RootTerminalDrawerProjection::default());

        let (height, width) = (30, 100);
        let closed_frame = render_home(height, width, &closed);
        let open_frame = render_home(height, width, &open);
        let drawer_top = root_terminal_drawer::geometry_for(
            height,
            width,
            root_terminal_available_width(height, width, false),
        )
        .top;
        assert!(drawer_top > CHROME_ROWS);
        // Row 0 is the header whose Shell button highlights; every Home row the
        // drawer leaves visible must be the unchanged full-height layout.
        for row in 1..drawer_top {
            assert_eq!(
                strip(&open_frame[row]),
                strip(&closed_frame[row]),
                "Home row {row} moved when the Shell drawer opened"
            );
        }
    }

    #[test]
    fn director_drawer_preserves_the_normal_home_background() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let sessions = [projected_session(
            session,
            "visible-session",
            "/work/session",
        )];
        let closed_state = AppState::home(workspace, vec![session]);
        let closed = HomeProjection::from_state(&closed_state, "atlas", &sessions);

        let mut open_state = closed_state;
        let _ = update(&mut open_state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let open = HomeProjection::from_state(&open_state, "atlas", &sessions)
            .with_director_drawer(DirectorDrawerProjection::default());

        let width = 100;
        let closed_frame = render_home(20, width, &closed);
        let open_frame = render_home(20, width, &open);
        let background_width = director_drawer::geometry(20, width).left;
        for (closed_row, open_row) in closed_frame.iter().zip(&open_frame) {
            assert_eq!(
                strip(&modal::columns(open_row, 0, background_width)),
                strip(&modal::columns(closed_row, 0, background_width)),
            );
        }
        assert!(strip(&open_frame.join("\n")).contains("+ new session"));
    }

    #[test]
    fn create_skeleton_draws_three_padded_lines_that_wave_with_the_tick() {
        let first = create_skeleton_lines(30, "atlas", 0, IconMode::NerdFont);
        assert_eq!(CREATE_SKELETON_ROWS, SESSION_ROW_LINES);
        assert_eq!(first.len(), CREATE_SKELETON_ROWS);
        // All lines are padded to the sidebar width and carry the typed name,
        // loading caption, and Agent placeholder, so the skeleton reads as a
        // session-height row.
        assert!(first.iter().all(|line| display_width(line) == 30));
        assert!(strip(&first[0]).contains("atlas"));
        assert!(strip(&first[1]).contains("creating"));
        assert!(strip(&first[2]).contains(AGENT_ICON));
        // The sweep is animated, not a static blink: a later tick paints a
        // different frame while keeping the same display width and text.
        let later = create_skeleton_lines(30, "atlas", 12, IconMode::NerdFont);
        assert_ne!(first[0], later[0]);
        assert!(strip(&later[0]).contains("atlas"));

        let text = create_skeleton_lines(30, "atlas", 0, IconMode::Text);
        assert!(strip(&text[2]).contains("Agents …"));
        assert!(!strip(&text[2]).contains(AGENT_ICON));
        assert_eq!(display_width(&later[0]), 30);
    }

    #[test]
    fn home_pending_create_waves_a_skeleton_above_new_session() {
        let workspace = WorkspaceId::new();
        let state = AppState::home(workspace, Vec::new());
        let home = HomeProjection::from_state(&state, "work", &[])
            .with_create_pending(Some("atlas".to_owned()));
        let lines = render_home(30, 100, &home)
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>();

        let skeleton = lines
            .iter()
            .position(|line| line.contains("atlas"))
            .expect("pending create name is drawn as a skeleton row");
        let new_session = lines
            .iter()
            .position(|line| line.contains("+ new session"))
            .expect("the new-session affordance is still drawn");
        // The skeleton sits just above `+ new session` and never replaces it.
        assert_eq!(new_session - skeleton, SESSION_ROW_LINES);
        assert!(lines[skeleton].contains("creating") || lines[skeleton + 1].contains("creating"));

        // Absent a pending create, no skeleton or loading caption is drawn.
        let quiet = render_home(30, 100, &HomeProjection::from_state(&state, "work", &[]))
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!quiet.contains("atlas"));
        assert!(!quiet.contains("creating"));
    }

    #[test]
    fn interrupted_provider_resume_status_is_visible_without_exposing_an_id() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let mut projected = projected_session(session, "agent-work", "/work/agent");
        projected.agent_resume = Some(ProviderResumeProjection {
            interrupted: true,
            resumable: true,
            reason: ProviderResumeReason::ExplicitResumeAvailable,
        });
        let home = HomeProjection::from_state(&state, "work", &[projected]);

        let frame = joined_home(&home);
        assert!(frame.contains("interrupted · resume available"));
        assert!(!frame.contains("provider-session-id"));
    }

    #[test]
    fn failed_session_row_shows_the_failed_state_and_its_failure_reason() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let mut failed = projected_session(session, "stale", "/work/stale");
        failed.lifecycle = usagi_core::domain::session_lifecycle::SessionLifecycle::Failed;
        // Keep the reason short enough to survive the fixed sidebar-width clip so
        // the test asserts the reason is rendered, not the exact wrap width.
        failed.failure_summary = Some("branch exists".to_owned());
        let home = HomeProjection::from_state(&state, "work", std::slice::from_ref(&failed));

        let frame = joined_home(&home);
        // The row is tagged as failed and shows its safe failure reason so the
        // operator can see why the name is stuck and remove it.
        assert!(frame.contains("stale"));
        assert!(frame.contains("failed"));
        assert!(frame.contains("branch exists"));

        // Selecting the failed row keeps the failed treatment (the emphasised
        // cursor variant of the danger label).
        let mut selected_state = AppState::home(workspace, vec![session]);
        let _ = update(&mut selected_state, AppEvent::Key(AppKey::Down));
        let selected = joined_home(&HomeProjection::from_state(
            &selected_state,
            "work",
            std::slice::from_ref(&failed),
        ));
        assert!(selected.contains("failed"));
        assert!(selected.contains("branch exists"));

        // An Available row shows neither the failed tag nor a failure reason.
        let available = projected_session(session, "healthy", "/work/healthy");
        let quiet = joined_home(&HomeProjection::from_state(
            &state,
            "work",
            std::slice::from_ref(&available),
        ));
        assert!(quiet.contains("healthy"));
        assert!(!quiet.contains("failed"));
    }

    #[test]
    fn provider_resume_labels_cover_each_safe_projection_state() {
        let projection = |interrupted, resumable, reason| ProviderResumeProjection {
            interrupted,
            resumable,
            reason,
        };
        assert_eq!(
            resume_label(projection(
                false,
                true,
                ProviderResumeReason::ExplicitResumeAvailable,
            )),
            None
        );
        let unavailable = [
            (
                ProviderResumeReason::ProviderMetadataUnavailable,
                "interrupted · resume unavailable",
            ),
            (
                ProviderResumeReason::AmbiguousProviderMetadata,
                "interrupted · resume metadata ambiguous",
            ),
            (
                ProviderResumeReason::IncompatibleProviderMetadata,
                "interrupted · resume metadata incompatible",
            ),
            (
                ProviderResumeReason::LiveOrOwnershipUnknown,
                "interrupted · resume ownership unknown",
            ),
            (
                ProviderResumeReason::SourceAlreadySuperseded,
                "interrupted · already resumed",
            ),
            (
                ProviderResumeReason::ExplicitResumeAvailable,
                "interrupted · resume unavailable",
            ),
        ];
        for (reason, expected) in unavailable {
            assert_eq!(
                resume_label(projection(true, false, reason)),
                Some(expected)
            );
        }
    }

    #[test]
    fn home_projection_keeps_sessions_and_new_in_identity_order() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let state = AppState::home(workspace, vec![second, first]);
        let snapshot = vec![
            projected_session(first, "same label", "/work/first"),
            projected_session(second, "same label", "/work/second"),
        ];
        let home = HomeProjection::from_state(&state, "work", &snapshot);

        assert_eq!(
            home.rows(),
            vec![
                Selection::Target(Target::Session(second)),
                Selection::Target(Target::Session(first)),
                Selection::NewSession,
            ]
        );
        let text = joined_home(&home);
        assert!(!text.contains("workspace main"));
        assert!(!text.contains("main  workspace"));
        // Two sidebar rows plus the active-session right-pane header.
        assert_eq!(text.matches("same label").count(), 3);
        assert!(text.contains("+ new session"));
        assert!(!text.contains("+ new session  action"));
        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
    }

    #[test]
    fn render_home_draws_the_new_session_row_as_an_inline_name_input() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        // Reach `+ new session` and open its inline create form, then type a name.
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        for character in "feature-x".chars() {
            let _ = update(&mut state, AppEvent::Key(AppKey::Char(character)));
        }
        let text = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        // The row renders the typed name inline while the form owns input; the
        // static label and the former centered "New session" modal are both gone.
        assert!(text.contains("feature-x"));
        assert!(!text.contains("+ new session"));
        assert!(!text.contains("New session"));
    }

    #[test]
    fn render_home_paints_the_inline_new_affordance_success_with_white_input() {
        // The runtime path that actually draws the inline create form must keep the
        // `+ new:` affordance in the Success (green) role and typed input in the
        // neutral white role, never Accent (cyan).
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        for character in "feature-x".chars() {
            let _ = update(&mut state, AppEvent::Key(AppKey::Char(character)));
        }
        let home = HomeProjection::from_state(&state, "work", &[]);
        // Render with styles preserved (joined_home strips them).
        let rendered = render_home(30, 100, &home).join("\n");
        assert!(rendered.contains("\u{1b}[1;32m+ new:\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[1;36m+ new:"));
        assert!(!rendered.contains("\u{1b}[36m+ new:"));
        assert!(rendered.contains("\u{1b}[1;37mfeature-x"));
        assert!(!rendered.contains("\u{1b}[1;36mfeature-x"));
    }

    #[test]
    fn render_home_draws_a_create_validation_error_inline_on_the_new_session_row() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        // Submitting an empty name keeps the form open and attaches a reducer error,
        // which the inline row surfaces without a modal.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let text = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(text.contains("session name is required"));
        assert!(!text.contains("New session"));
    }

    #[test]
    fn render_home_draws_a_live_invalid_character_error_inline() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        // A disallowed character surfaces the safe rule reminder inline as the user
        // types, without a modal and without discarding the draft name.
        for character in "ok/".chars() {
            let _ = update(&mut state, AppEvent::Key(AppKey::Char(character)));
        }
        let text = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(text.contains("invalid character"));
        assert!(text.contains("ok/"));
    }

    #[test]
    fn new_session_input_lines_draws_only_the_caret_row_without_an_error() {
        let draft = CreateDraft {
            name: "feature-x".into(),
            error: None,
            branch: None,
        };
        let lines = new_session_input_lines(30, &draft);
        assert_eq!(lines.len(), 1);
        assert!(strip(&lines[0]).contains("+ new: feature-x"));
        assert_eq!(display_width(&lines[0]), 30);
    }

    #[test]
    fn create_session_projection_renders_the_default_role_picker_line() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionRoleCatalog(SessionRoleCatalog {
                roles: vec![RoleChoice {
                    id: RoleId::new("coder").unwrap(),
                    summary: "Code".to_owned(),
                }],
                default: Some(RoleId::new("coder").unwrap()),
            })),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
        let frame = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(frame.contains("role: coder"));
        assert!(frame.contains("Tab"));
    }

    #[test]
    fn create_session_projection_keeps_the_role_hint_visible_when_unassigned() {
        let mut state = AppState::home(WorkspaceId::new(), Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
        assert!(!joined_home(&HomeProjection::from_state(&state, "work", &[])).contains("role:"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionRoleCatalog(SessionRoleCatalog {
                roles: vec![RoleChoice {
                    id: RoleId::new("worker").unwrap(),
                    summary: "Worker".into(),
                }],
                default: None,
            })),
        );
        for (key, label) in [
            (AppKey::CtrlA, "(none)"),
            (AppKey::Tab, "worker"),
            (AppKey::BackTab, "(none)"),
        ] {
            let _ = update(&mut state, AppEvent::Key(key));
            let frame = joined_home(&HomeProjection::from_state(&state, "work", &[]));
            assert!(frame.contains(&format!("role: {label}  (Tab)")), "{frame}");
        }
    }

    #[test]
    fn create_session_projection_renders_local_and_remote_base_labels() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionBranchCatalog(SessionBranchCatalog {
                branches: vec![
                    BranchChoice {
                        label: "local:main".into(),
                        refname: "refs/heads/main".into(),
                    },
                    BranchChoice {
                        label: "remote:origin/(default)".into(),
                        refname: "refs/remotes/origin/HEAD".into(),
                    },
                    BranchChoice {
                        label: "remote:origin/main".into(),
                        refname: "refs/remotes/origin/main".into(),
                    },
                ],
                default: Some("refs/heads/main".into()),
            })),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlA));
        let local = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(local.contains("base: local:main"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let remote_default = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(remote_default.contains("base: remote:origin/(default)"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let remote = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(remote.contains("base: remote:origin/main"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Up));
        let remote_default = joined_home(&HomeProjection::from_state(&state, "work", &[]));
        assert!(remote_default.contains("base: remote:origin/(default)"));
    }

    #[test]
    fn sidebar_role_badge_uses_safe_id_without_replacing_lifecycle_state() {
        let workspace = WorkspaceId::new();
        let session_id = SessionId::new();
        let mut session = projected_session(session_id, "alpha", "/work/alpha");
        session.role_id = Some("reviewer".to_owned());
        session.lifecycle = SessionLifecycle::Failed;
        session.failure_summary = Some("setup failed".to_owned());
        let state = AppState::home(workspace, vec![session_id]);
        let frame = joined_home(&HomeProjection::from_state(&state, "work", &[session]));
        assert!(frame.contains("failed"));
        // Failed rows deliberately keep their lifecycle-specific rendering;
        // badges never turn them into an attachable ordinary row.
        assert!(!frame.contains("◇ Reviewer"));

        let child_id = SessionId::new();
        let mut available = projected_session(session_id, "alpha", "/work/alpha");
        available.role_id = Some("reviewer".to_owned());
        let child = projected_session(child_id, "beta", "/work/beta");
        let mut state = AppState::home(workspace, vec![session_id, child_id]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::SessionRoles(BTreeMap::from([
                (
                    session_id,
                    SessionRoleProjection {
                        director_continuation: None,
                        creator_continuation: None,
                        role_id: Some(RoleId::new("reviewer").unwrap()),
                        role_summary: None,
                        parent_session_id: None,
                        agent_status: None,
                        agent_phase: None,
                    },
                ),
                (
                    child_id,
                    SessionRoleProjection {
                        director_continuation: None,
                        creator_continuation: None,
                        role_id: Some(RoleId::new("worker").unwrap()),
                        role_summary: None,
                        parent_session_id: Some(session_id),
                        agent_status: None,
                        agent_phase: None,
                    },
                ),
            ]))),
        );
        let frame = joined_home(&HomeProjection::from_state(
            &state,
            "work",
            &[available, child],
        ));
        assert!(frame.contains("alpha  ◇ Reviewer"));
        assert!(!frame.contains("└─ alpha"));
        assert!(frame.contains("└─ beta  ● Worker"));
    }

    #[test]
    fn sidebar_only_shows_the_note_icon_when_notes_exist() {
        let workspace = WorkspaceId::new();
        let session_id = SessionId::new();
        let state = AppState::home(workspace, vec![session_id]);
        let session = projected_session(session_id, "alpha", "/work/alpha");
        let home = HomeProjection::from_state(&state, "work", std::slice::from_ref(&session));
        let first = strip(
            &home_row_lines_at(
                LEFT_WIDTH,
                &home,
                Selection::Target(Target::Session(session_id)),
                SidebarDiffColumns::default(),
                PR_RESERVE_WIDTH,
                now(),
            )[0],
        );
        assert!(!first.contains('·'));
        assert!(!first.contains(super::icon_set(home.icon_mode).note));

        let mut noted = session;
        noted.has_notes = true;
        let home = HomeProjection::from_state(&state, "work", &[noted]);
        let first = strip(
            &home_row_lines_at(
                LEFT_WIDTH,
                &home,
                Selection::Target(Target::Session(session_id)),
                SidebarDiffColumns::default(),
                PR_RESERVE_WIDTH,
                now(),
            )[0],
        );
        assert!(first.contains(super::icon_set(home.icon_mode).note));
        let mut text_home = home;
        text_home.icon_mode = IconMode::Text;
        let first = strip(
            &home_row_lines_at(
                LEFT_WIDTH,
                &text_home,
                Selection::Target(Target::Session(session_id)),
                SidebarDiffColumns::default(),
                PR_RESERVE_WIDTH,
                now(),
            )[0],
        );
        assert!(first.contains('▤'));
        assert!(!first.contains(super::NOTE_ICON));
    }

    #[test]
    fn new_session_input_lines_paint_the_affordance_success_and_name_white() {
        // The `+ new:` affordance is Success (green) so it stays continuous with the
        // static green `+ new session` label; the typed name is white. No `>`
        // selection chevron is drawn on the input row.
        let draft = CreateDraft {
            name: "feature-x".into(),
            error: None,
            branch: None,
        };
        let caret = new_session_input_lines(30, &draft).remove(0);
        // Affordance carries the Success SGR and never the accent one.
        assert!(caret.contains("\u{1b}[1;32m+ new:\u{1b}[0m"));
        assert!(!caret.contains("\u{1b}[1;36m+ new:"));
        // The name span is neutral white, never Accent (cyan).
        assert!(caret.contains("\u{1b}[1;37mfeature-x"));
        assert!(!caret.contains("\u{1b}[1;36mfeature-x"));
        // No selection chevron: the caret text starts at `+ new:` after a blank
        // marker column, never with a `>`.
        let stripped = strip(&caret);
        assert!(stripped.starts_with("  + new: feature-x"));
        assert!(!stripped.trim_start().starts_with('>'));
    }

    #[test]
    fn new_session_input_lines_keep_the_affordance_green_while_an_error_shows_danger() {
        // A live validation error paints Danger below the caret, but the affordance
        // above it stays Success (green) — the two roles coexist.
        let draft = CreateDraft {
            name: "ok".into(),
            error: Some("invalid character".to_string()),
            branch: None,
        };
        let lines = new_session_input_lines(24, &draft);
        assert!(lines[0].contains("\u{1b}[1;32m+ new:\u{1b}[0m"));
        assert!(!lines[0].contains("\u{1b}[1;36m+ new:"));
        assert!(lines[1..].iter().any(|line| line.contains("\u{1b}[1;31m")));
    }

    #[test]
    fn new_session_input_lines_wraps_a_long_error_below_the_caret_without_dropping_text() {
        // A safe message wider than the sidebar must wrap across rows rather than
        // being clipped with an ellipsis on the caret line.
        let error = "session name is required and must be unique within the workspace";
        let draft = CreateDraft {
            name: "dup".into(),
            error: Some(error.to_string()),
            branch: None,
        };
        let width = 20;
        let lines = new_session_input_lines(width, &draft);
        // Caret row plus one row per wrapped error segment.
        let wrapped = wrap_to_width(error, width);
        assert!(wrapped.len() >= 2, "expected the error to wrap");
        assert_eq!(lines.len(), 1 + wrapped.len());
        // Every row keeps the sidebar column width; nothing overflows.
        assert!(lines.iter().all(|line| display_width(line) == width));
        // The wrap is lossless (no ellipsis / dropped text): the segments rebuild
        // the original message and each rendered error row carries its segment.
        assert_eq!(wrapped.concat(), error);
        assert!(!strip(&lines[0]).contains('…'));
        for (row, segment) in lines[1..].iter().zip(&wrapped) {
            assert!(strip(row).starts_with(segment.as_str()));
        }
    }

    #[test]
    fn new_session_input_lines_wraps_cjk_errors_within_the_display_width() {
        // Full-width glyphs count as two columns; wrapping must not overflow.
        let error = "セッション名が重複しています";
        let draft = CreateDraft {
            name: "重複".into(),
            error: Some(error.to_string()),
            branch: None,
        };
        let width = 12;
        let lines = new_session_input_lines(width, &draft);
        let wrapped = wrap_to_width(error, width);
        assert!(wrapped.len() >= 2, "expected the CJK error to wrap");
        assert_eq!(lines.len(), 1 + wrapped.len());
        // Full-width glyphs never push a row past the sidebar width.
        assert!(lines.iter().all(|line| display_width(line) == width));
        // Lossless: the wrapped segments rebuild the original CJK message.
        assert_eq!(wrapped.concat(), error);
    }

    #[test]
    fn new_session_input_lines_keeps_error_rows_styled_without_miscounting_ansi() {
        // The error is wrapped as plain text and painted per row, so each row
        // carries an SGR escape yet still measures at exactly the sidebar width.
        let draft = CreateDraft {
            name: String::new(),
            error: Some("invalid character; use a-z0-9-_".to_string()),
            branch: None,
        };
        let width = 16;
        let lines = new_session_input_lines(width, &draft);
        assert!(lines.len() >= 2);
        for line in &lines[1..] {
            assert!(line.contains('\u{1b}'), "error row should carry style");
            assert!(display_width(line) <= width);
        }
    }

    #[test]
    fn new_session_input_lines_survive_a_tiny_width_without_panicking() {
        let draft = CreateDraft {
            name: "name".into(),
            error: Some("too long".to_string()),
            branch: None,
        };
        for width in [0usize, 1, 2, 3] {
            let lines = new_session_input_lines(width, &draft);
            assert_ne!(lines, [] as [String; 0]);
            assert!(lines.iter().all(|line| display_width(line) <= width));
        }
    }

    #[test]
    fn render_home_keeps_one_footer_and_fits_height_when_a_create_error_wraps() {
        // Reproduce a wrapped inline create error, then confirm the sidebar still
        // renders exactly `height` rows with a single footer — i.e. the row-height
        // accounting matches the lines actually drawn.
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        for character in "bad/name/with/slashes".chars() {
            let _ = update(&mut state, AppEvent::Key(AppKey::Char(character)));
        }
        let home = HomeProjection::from_state(&state, "work", &[]);
        for height in [6usize, 10, 30] {
            let rows = render_home(height, 20, &home);
            assert_eq!(rows.len(), height);
            let footers = rows
                .iter()
                .filter(|line| strip(line).contains("[switch]"))
                .count();
            assert_eq!(footers, 1, "expected exactly one footer at height {height}");
        }
    }

    fn pr_error() -> SafeError {
        SafeError {
            message: SafeMessage::new("gh unavailable"),
            error_id: "pr".into(),
        }
    }

    #[test]
    fn render_home_replaces_the_frame_with_the_garden_opened_from_overview() {
        let workspace = WorkspaceId::new();
        // controller が集約する phase をすべて踏みつつ、Garden は runtime ごとの
        // phase を失わず投影することを固定する。
        let phases = [
            AgentPhase::Absent,
            AgentPhase::Ready,
            AgentPhase::Running,
            AgentPhase::Waiting,
            AgentPhase::Ended,
        ];
        let ids = phases.iter().map(|_| SessionId::new()).collect::<Vec<_>>();
        let mut state = AppState::home(workspace, ids.clone());
        let mut projected = Vec::new();
        for (index, phase) in phases.iter().enumerate() {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase {
                    runtime: runtime_ref(workspace, ids[index]),
                    phase: *phase,
                }),
            );
            projected.push(projected_session(ids[index], &format!("s{index}"), "/work"));
        }
        projected[4].lifecycle = SessionLifecycle::Failed;
        projected[4].failure_summary = Some("worktree missing".to_owned());
        // 同じ session に終了済み runtime があっても、実行中 runtime を Garden から
        // 消さない。sidebar 用の集約は従来どおり Done のままでよい。
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: runtime_ref(workspace, ids[2]),
                phase: AgentPhase::Ended,
            }),
        );
        assert_eq!(state.phase_for(Target::Session(ids[2])), TargetPhase::Done);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let home = HomeProjection::from_state(&state, "atlas", &projected);
        let garden = home.garden_sessions.as_ref().expect("garden projection");
        assert_eq!(
            garden[4].failure_summary.as_deref(),
            Some("worktree missing")
        );
        assert_eq!(garden[2].agents.len(), 2);
        assert!(
            garden[2]
                .agents
                .iter()
                .any(|agent| agent.phase == AgentPhase::Running)
        );

        // A wide viewport keeps every Agent in the meadow and puts session detail
        // exclusively in the right list; narrower terminals retain the old plots.
        let frame = render_home_at(24, 540, &home, now());
        let text = frame
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(frame.len(), 24);
        // Garden が Home を置き換えている（sidebar ではなく庭の footer が出る）。
        assert!(text.contains("Garden Action Center"));
        assert!(text.contains("click"));
        assert!(text.contains("↑/↓ list · Esc wake"));
        assert!(!text.contains("Agents"));
        assert!(!text.contains(AGENT_ICON));
        assert!(text.contains("waiting"));
        assert!(text.contains("2 agents"));
        assert!(text.contains("completed"));
        assert!(!text.contains("> s0"));
        assert!(text.contains("s0"));

        let fallback = render_home_at(24, 540, &home.clone().with_icon_mode(IconMode::Text), now());
        assert!(
            fallback
                .iter()
                .map(|line| strip(line))
                .all(|line| !line.contains("Agents"))
        );

        // 最小サイズに満たない端末では Garden を開かず Home を保つ。操作できる一覧を
        // screen saver で覆わない。
        let small = render_home_at(13, 100, &home, now());
        let small_text = small
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!small_text.contains("any key to return"));
    }

    #[test]
    fn garden_joins_agents_from_inventory_without_overwriting_precise_phases() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let missing_session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let waiting = runtime_ref(workspace, session);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: waiting.clone(),
                phase: AgentPhase::Waiting,
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );

        let live = runtime_ref(workspace, session);
        let missing = runtime_ref(workspace, missing_session);
        let root_terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let root = AgentRuntimeRef::new(AgentRuntimeId::new(), root_terminal, None)
            .expect("a root runtime owns a root terminal");
        let item = |runtime, state| AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            operation_id: None,
            agent_id: None,
            launch_provenance: None,
            runtime,
            continuation: AgentContinuationRef::new(),
            state,
            resumed_from: None,
        };
        let mut inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                // The duplicate inventory row must not flatten Waiting to Live.
                item(waiting.clone(), AgentRuntimeInventoryState::Live),
                item(live.clone(), AgentRuntimeInventoryState::Live),
                // Inventory cannot create a plot for a session absent from Home.
                item(missing, AgentRuntimeInventoryState::Live),
                // Workspace-root Agents have no session plot.
                item(root, AgentRuntimeInventoryState::Live),
            ],
            resumable: Vec::new(),
        };
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "garden", "/work/garden")],
        )
        .with_agent_inventory(Some(&inventory));

        let garden = home.garden_sessions.as_ref().expect("garden projection");
        assert_eq!(garden.len(), 1);
        assert_eq!(garden[0].agents.len(), 2);
        assert!(garden[0].agents.contains(&widgets::garden::GardenAgent {
            runtime_id: waiting.agent_runtime_id,
            phase: AgentPhase::Waiting,
        }));
        assert!(garden[0].agents.contains(&widgets::garden::GardenAgent {
            runtime_id: live.agent_runtime_id,
            phase: AgentPhase::Running,
        }));
        let text = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        // 右一覧は注意順（waiting が先）で各 Agent の状態を示す。
        assert!(text.contains("◆ waiting"), "{text}");
        assert!(text.contains("● running"), "{text}");
        assert!(!text.contains("no agents"));

        // A second active runtime can fail without changing the first one's phase.
        inventory.runtimes[1].reported_phase = Some(AgentPhase::AuthFailed);
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "garden", "/work/garden")],
        )
        .with_agent_inventory(Some(&inventory));
        let text = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        assert!(
            text.contains("◆ waiting") && text.contains("! auth failed"),
            "{text}"
        );
    }

    /// 区画に居るのは tab を持つ Agent だけである。exited / reclaimed / unavailable は
    /// Closeup の tab を持たないので、うさぎにも sidebar の記号にもならない。
    #[test]
    fn only_a_runtime_that_still_owns_a_tab_becomes_a_rabbit() {
        let cases = [
            (
                AgentRuntimeInventoryState::Reserved,
                Some(AgentPhase::Ready),
            ),
            (AgentRuntimeInventoryState::Live, Some(AgentPhase::Running)),
            (
                AgentRuntimeInventoryState::Interrupted,
                Some(AgentPhase::Interrupted),
            ),
            (AgentRuntimeInventoryState::Unavailable, None),
            (AgentRuntimeInventoryState::Exited, None),
            (AgentRuntimeInventoryState::Reclaimed, None),
        ];
        for (state, expected) in cases {
            assert_eq!(
                super::present_agent_phase(state, None),
                expected,
                "{state:?}"
            );
        }
    }

    /// controller の runtime-local phase は session が生きている限り積み上がるので、
    /// 利用者が閉じた Agent の `done` うさぎが庭に残っていた。membership は tab strip と
    /// 同じ observation（最新 coherent inventory）で決める。
    #[test]
    fn a_closed_agent_leaves_no_rabbit_and_no_sidebar_glyph() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let closed = runtime_ref(workspace, session);
        let live = runtime_ref(workspace, session);
        for (runtime, phase) in [
            (closed.clone(), AgentPhase::Exited),
            (live.clone(), AgentPhase::Running),
        ] {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase { runtime, phase }),
            );
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let rows = &[projected_session(session, "builder", "/work/builder")];
        // inventory を観測する前は、TUI が持っている runtime-local phase がすべてである。
        let unobserved = HomeProjection::from_state(&state, "atlas", rows);
        assert_eq!(unobserved.session_agents[&session].len(), 2);

        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: closed,
                    continuation: AgentContinuationRef::new(),
                    state: AgentRuntimeInventoryState::Exited,
                    resumed_from: None,
                },
                AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: live.clone(),
                    continuation: AgentContinuationRef::new(),
                    state: AgentRuntimeInventoryState::Live,
                    resumed_from: None,
                },
            ],
            resumable: Vec::new(),
        };
        let home = HomeProjection::from_state(&state, "atlas", rows)
            .with_agent_inventory(Some(&inventory));
        assert_eq!(
            home.session_agents[&session],
            vec![widgets::agent_status::AgentStatus {
                runtime_id: live.agent_runtime_id,
                phase: AgentPhase::Running,
            }]
        );
        let garden = home.garden_sessions.as_ref().expect("garden projection");
        assert_eq!(garden[0].agents, home.session_agents[&session]);
        let text = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        assert!(text.contains("1 session"), "{text}");
        assert!(text.contains("1 usagi"), "{text}");
        let frame = garden_frame(24, 100, &home, now()).expect("Garden fits");
        let rabbits = frame
            .hitboxes
            .iter()
            .filter(|hitbox| hitbox.column < frame.sidebar.unwrap().column)
            .filter_map(|hitbox| hitbox.agent)
            .collect::<Vec<_>>();
        assert_eq!(rabbits, vec![live.agent_runtime_id]);
        assert!(!text.contains("1 run"), "{text}");
        assert!(!text.contains("done"), "{text}");
    }

    /// inventory が 1 体も残していない session は、記号のある 3 行目を
    /// `—`（Agent 無し）へ戻す。空の束を残して「観測していない」と混ぜない。
    #[test]
    fn a_session_whose_agents_all_closed_reports_no_agents() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let closed = runtime_ref(workspace, session);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: closed.clone(),
                phase: AgentPhase::Exited,
            }),
        );
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime: closed,
                continuation: AgentContinuationRef::new(),
                state: AgentRuntimeInventoryState::Reclaimed,
                resumed_from: None,
            }],
            resumable: Vec::new(),
        };
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        )
        .with_agent_inventory(Some(&inventory));
        assert!(home.session_agents.is_empty());
    }

    /// 自動表示は renderer が庭を描ける端末サイズでだけ許す。判定は
    /// [`render_home_at`] の縮退（0 は fallback サイズ）と同じ正規化で行う。
    #[test]
    fn garden_fits_matches_the_size_the_renderer_accepts() {
        assert!(garden_fits(24, 100));
        assert!(garden_fits(
            widgets::garden::MIN_HEIGHT,
            widgets::garden::MIN_WIDTH
        ));
        assert!(!garden_fits(widgets::garden::MIN_HEIGHT - 1, 100));
        assert!(!garden_fits(24, widgets::garden::MIN_WIDTH - 1));
        // 0 は「未知」であって「狭い」ではない。frame と同じ fallback (24x80) で判定する。
        assert!(garden_fits(0, 0));
    }

    #[test]
    fn a_closed_garden_ignores_process_deck_plot_material() {
        let workspace = WorkspaceId::new();
        let home = HomeProjection::from_state(&AppState::home(workspace, Vec::new()), "atlas", &[]);
        let unchanged = home.clone().with_deck_garden(
            "2 open projects".to_owned(),
            vec![(
                WorkspaceId::new(),
                widgets::garden::GardenSession {
                    sidebar: crate::presentation::widgets::garden::sidebar::SessionDetails::default(
                    ),
                    id: SessionId::new(),
                    label: "other / review".to_owned(),
                    lifecycle: SessionLifecycle::Available,
                    failure_summary: None,
                    agents_observed: false,
                    agents: Vec::new(),
                    agent_status: None,
                    pending_decisions: 0,
                    pr_merged: false,
                },
            )],
        );
        assert_eq!(unchanged, home);
    }

    /// click 解決は frame と同じ layout 呼び出しの hitbox に当てる。右一覧の session
    /// 行に当たれば stable `SessionId`、外れれば wake-up。
    #[test]
    fn a_garden_click_resolves_against_the_drawn_plots() {
        let workspace = WorkspaceId::new();
        let ids = (0..3).map(|_| SessionId::new()).collect::<Vec<_>>();
        let mut state = AppState::home(workspace, ids.clone());
        let projected = ids
            .iter()
            .enumerate()
            .map(|(index, id)| projected_session(*id, &format!("s{index}"), "/work"))
            .collect::<Vec<_>>();
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let home = HomeProjection::from_state(&state, "atlas", &projected);

        let frame = garden_frame(24, 100, &home, now()).expect("the garden owns this frame");
        // The list is the only session-level target when it is visible.
        assert_eq!(
            sidebar_session_ids(&frame),
            ids.iter().copied().collect::<BTreeSet<_>>()
        );
        for hitbox in &frame.hitboxes {
            let column = u16::try_from(hitbox.column + hitbox.width / 2).expect("fits a u16");
            let row = u16::try_from(hitbox.row + hitbox.height / 2).expect("fits a u16");
            assert_eq!(
                garden_click_at(24, 100, &home, now(), column, row),
                Some(GardenClick::Visit {
                    workspace,
                    session: hitbox.session_id,
                    agent: None,
                }),
                "the centre of a session row visits that session"
            );
        }

        // inactive project の Agent も同じ庭へうさぎとして置き、runtime identity を
        // 失わず click target にする。
        let foreign_workspace = WorkspaceId::new();
        let foreign_session = SessionId::new();
        let foreign_agent = AgentRuntimeId::new();
        let deck_home = home.clone().with_deck_garden(
            "2 open projects".to_owned(),
            vec![(
                foreign_workspace,
                widgets::garden::GardenSession {
                    sidebar: crate::presentation::widgets::garden::sidebar::SessionDetails::default(
                    ),
                    id: foreign_session,
                    label: "other / review".to_owned(),
                    lifecycle: SessionLifecycle::Available,
                    failure_summary: None,
                    agents_observed: true,
                    agents: vec![widgets::garden::GardenAgent {
                        runtime_id: foreign_agent,
                        phase: AgentPhase::Waiting,
                    }],
                    agent_status: Some(DispatchAgentStatus::Running),
                    pending_decisions: 0,
                    pr_merged: false,
                },
            )],
        );
        let frame = garden_frame(24, 100, &deck_home, now()).expect("Garden frame");
        let agent_row = frame
            .hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.agent == Some(foreign_agent)
                    && hitbox.column >= widgets::garden::sidebar::scene_width(100)
            })
            .expect("the inactive project's Agent is drawn as a usagi");
        assert_eq!(
            garden_click_at(
                24,
                100,
                &deck_home,
                now(),
                u16::try_from(agent_row.column).expect("fits a u16"),
                u16::try_from(agent_row.row).expect("fits a u16"),
            ),
            Some(GardenClick::Visit {
                workspace: foreign_workspace,
                session: foreign_session,
                agent: Some(foreign_agent),
            })
        );

        // 庭の余白（footer 行）はうさぎではないので wake-up になる。
        assert_eq!(
            garden_click_at(24, 100, &home, now(), 0, 23),
            Some(GardenClick::Dismiss)
        );

        // Garden が frame でない場合は `None` を返し、呼び出し側は通常の Home の
        // hit test を続ける（overlay が閉じている場合と、庭が収まらない端末）。
        let plain =
            HomeProjection::from_state(&AppState::home(workspace, ids), "atlas", &projected);
        assert_eq!(garden_click_at(24, 100, &plain, now(), 10, 10), None);
        assert_eq!(garden_click_at(12, 100, &home, now(), 10, 10), None);
    }

    #[test]
    fn garden_sidebar_scroll_buttons_and_wheel_use_the_drawn_viewport() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, vec![]);
        let _ = crate::usecase::application::controller::update(
            &mut state,
            AppEvent::IdleElapsed(GARDEN_IDLE_THRESHOLD),
        );
        let home = HomeProjection::from_state(&state, "repo", &[])
            .with_deck_garden("projects".into(), garden_project_rows());
        let frame = garden_frame(13, 120, &home, now()).unwrap();
        let sidebar = frame.sidebar.unwrap();
        assert!(sidebar.max_scroll > 0);
        let right = u16::try_from(sidebar.column + sidebar.width - 1).unwrap();
        assert_eq!(
            garden_click_at(13, 120, &home, now(), right, 12),
            Some(GardenClick::Scroll {
                offset: sidebar.page_size.min(sidebar.max_scroll)
            })
        );
        assert_eq!(
            garden_click_at(13, 120, &home, now(), right, 1),
            Some(GardenClick::Scroll { offset: 0 })
        );
        assert_eq!(
            super::garden_scroll_at(13, 120, &home, now(), isize::MAX, None),
            Some(GardenClick::Scroll {
                offset: sidebar.max_scroll
            })
        );
        assert_eq!(
            super::garden_scroll_at(13, 120, &home, now(), -1, Some((right, 2))),
            Some(GardenClick::Scroll { offset: 0 })
        );
        for position in [(0, 2), (120, 2), (right, 0), (right, 13)] {
            assert_eq!(
                super::garden_scroll_at(13, 120, &home, now(), 1, Some(position)),
                None
            );
        }
        assert_eq!(super::garden_scroll_at(13, 80, &home, now(), 1, None), None);
    }

    fn garden_project_rows() -> Vec<(WorkspaceId, widgets::garden::GardenSession)> {
        (0..5)
            .map(|index| {
                let workspace = WorkspaceId::new();
                let session = SessionId::new();
                (
                    workspace,
                    widgets::garden::GardenSession {
                        sidebar: crate::presentation::widgets::garden::sidebar::SessionDetails::default(),
                        id: session,
                        label: format!("project-{index} / session-{index}"),
                        lifecycle: SessionLifecycle::Available,
                        failure_summary: None,
                        agents_observed: false,
                        agents: Vec::new(),
                        agent_status: None,
                        pending_decisions: 0,
                        pr_merged: false,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn garden_fits_every_open_project_without_a_hidden_viewport() {
        let active_workspace = WorkspaceId::new();
        let mut state = AppState::home(active_workspace, Vec::new());
        let _ = update(&mut state, AppEvent::IdleElapsed(GARDEN_IDLE_THRESHOLD));
        let rows = garden_project_rows();
        let (later_workspace, later_session) = (rows[4].0, rows[4].1.id);
        let project = |state: &AppState| {
            HomeProjection::from_state(state, "active", &[])
                .with_deck_garden("5 open projects".to_owned(), rows.clone())
        };
        let garden = project(&state);
        let frame = garden_frame(23, 80, &garden, now()).expect("Garden fits");
        assert_eq!(frame.hitboxes.len(), rows.len());
        assert_eq!(
            frame
                .hitboxes
                .iter()
                .map(|hitbox| hitbox.session_id)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            rows.len()
        );
        let plot = *frame
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.session_id == later_session)
            .expect("the last project remains visible in the same frame");
        assert_eq!(
            garden_click_at(
                23,
                80,
                &garden,
                now(),
                u16::try_from(plot.column).expect("fits u16"),
                u16::try_from(plot.row).expect("fits u16"),
            ),
            Some(GardenClick::Visit {
                workspace: later_workspace,
                session: later_session,
                agent: None,
            })
        );
    }

    /// うさぎ 1 羽は 1 Agent である。押されたうさぎの stable `AgentRuntimeId` を
    /// click に載せ、nameplate や余白は session だけの訪問に留める。
    #[test]
    fn a_click_on_a_usagi_names_the_agent_it_drew() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let runtimes = (0..2)
            .map(|_| runtime_ref(workspace, session))
            .collect::<Vec<_>>();
        for runtime in &runtimes {
            let _ = update(
                &mut state,
                AppEvent::Backend(BackendEvent::RuntimePhase {
                    runtime: runtime.clone(),
                    phase: AgentPhase::Running,
                }),
            );
        }
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "builder", "/work/builder")],
        );
        let frame = garden_frame(24, 100, &home, now()).expect("the garden owns this frame");
        let rabbits = frame
            .hitboxes
            .iter()
            .filter(|hitbox| {
                hitbox.agent.is_some() && hitbox.column < frame.sidebar.unwrap().column
            })
            .collect::<Vec<_>>();
        assert_eq!(rabbits.len(), 2);
        // うさぎは右一覧の session 行より先に並ぶ。複数の動く sprite が重なった cell では、
        // 実際に後から描かれた（hitbox 上は先頭の）うさぎを click 対象にする。
        let session_row_hitbox = frame
            .hitboxes
            .iter()
            .position(|hitbox| hitbox.agent.is_none())
            .expect("the sidebar session row is a target");
        assert_eq!(session_row_hitbox, 2);
        for rabbit in rabbits {
            let column = u16::try_from(rabbit.column + rabbit.width / 2).expect("fits a u16");
            let row = u16::try_from(rabbit.row + rabbit.height / 2).expect("fits a u16");
            let topmost_agent = frame
                .hitboxes
                .iter()
                .find(|hitbox| hitbox.contains(usize::from(column), usize::from(row)))
                .and_then(|hitbox| hitbox.agent);
            assert_eq!(
                garden_click_at(24, 100, &home, now(), column, row),
                Some(GardenClick::Visit {
                    workspace,
                    session,
                    agent: topmost_agent,
                }),
            );
            assert!(
                runtimes
                    .iter()
                    .any(|runtime| Some(runtime.agent_runtime_id) == rabbit.agent)
            );
        }
        // 右一覧の session 行は Agent を名指さない。
        let session_row = frame.hitboxes[session_row_hitbox];
        assert_eq!(
            garden_click_at(
                24,
                100,
                &home,
                now(),
                u16::try_from(session_row.column).expect("fits a u16"),
                u16::try_from(session_row.row).expect("fits a u16"),
            ),
            Some(GardenClick::Visit {
                workspace,
                session,
                agent: None,
            }),
        );
    }

    #[test]
    fn the_renderer_fixture_fallback_tick_advances_with_wall_seconds() {
        let base = now();
        assert_eq!(garden_tick(base), garden_tick(base));
        // Pure renderer fixtures can still inject a wall clock when no
        // composition-owned logical tick is attached.
        assert_ne!(
            garden_tick(base),
            garden_tick(base + chrono::Duration::seconds(1))
        );
        assert_eq!(
            garden_tick(base),
            garden_tick(
                base + chrono::Duration::seconds(
                    i64::try_from(widgets::garden::ANIMATION_CYCLE_TICKS)
                        .expect("Garden cycle fits i64"),
                )
            )
        );
        // 秒未満は同じ frame（間引きと同じ解像度）。
        assert_eq!(
            garden_tick(base),
            garden_tick(base + chrono::Duration::milliseconds(400))
        );
    }

    #[test]
    fn garden_material_clock_collapses_held_poses_and_all_reduced_motion_ticks() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: runtime_ref(workspace, session),
                phase: AgentPhase::Running,
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("garden".into())),
        );
        let home = HomeProjection::from_state(
            &state,
            "atlas",
            &[projected_session(session, "running", "/work")],
        );
        let canonical = (0..widgets::garden::ANIMATION_CYCLE_TICKS)
            .map(|tick| home.clone().with_garden_tick(24, 100, tick).garden_tick)
            .collect::<Vec<_>>();
        assert!(
            canonical.windows(2).any(|ticks| ticks[0] != ticks[1]),
            "visible motion must advance the material clock"
        );
        assert!(
            canonical.windows(2).any(|ticks| ticks[0] == ticks[1]),
            "held poses should collapse to the same material clock"
        );

        let reduced = home.with_garden_reduced_motion(true);
        assert_eq!(
            reduced.clone().with_garden_tick(24, 100, 0).garden_tick,
            reduced.clone().with_garden_tick(24, 100, 5).garden_tick
        );

        assert_eq!(
            reduced.with_garden_tick(13, 63, 5).garden_tick,
            None,
            "a Garden that does not fit must not attach an animation clock"
        );
    }

    #[test]
    fn render_home_composes_the_daemon_status_opened_from_overview() {
        let workspace = WorkspaceId::new();
        let known_session = SessionId::new();
        let missing_session = SessionId::new();
        let mut state = AppState::home(workspace, vec![known_session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("daemon".into())),
        );
        let metrics = DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: u64::try_from(now().timestamp_millis()).unwrap(),
            cpu_percent_hundredths: 100,
            resident_memory_bytes: 32 * MEBIBYTE,
            active_subscribers: 1,
            dropped_updates: 0,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency {
                in_use: 16,
                limit: 16,
            }),
            failed_background_workers: 0,
            build: None,
        };
        let runtime_item = |session_id| {
            let runtime_id = AgentRuntimeId::new();
            let terminal = TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: workspace,
                session_id,
                worktree_id: WorktreeId::new(),
            };
            (
                runtime_id,
                AgentRuntimeInventoryItem {
                    integration: None,
                    reported_phase: None,
                    operation_id: None,
                    agent_id: None,
                    launch_provenance: None,
                    runtime: AgentRuntimeRef::new(runtime_id, terminal, session_id).unwrap(),
                    continuation: AgentContinuationRef::new(),
                    state: AgentRuntimeInventoryState::Live,
                    resumed_from: None,
                },
            )
        };
        let (runtime_id, root_runtime) = runtime_item(None);
        let (_, known_runtime) = runtime_item(Some(known_session));
        let (_, missing_runtime) = runtime_item(Some(missing_session));
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![root_runtime, known_runtime, missing_runtime],
            resumable: Vec::new(),
        };
        let sessions = [projected_session(
            known_session,
            "known-session",
            "/work/known-session",
        )];
        let home = HomeProjection::from_state(&state, "work", &sessions)
            .with_metrics(Some(metrics))
            .with_agent_inventory(Some(&inventory));
        // 25 rows: the fixed body (status, build, metrics, sessions, actions,
        // capacity) leaves exactly three runtime rows.
        let frame = strip(&render_home_at(25, 100, &home, now()).join("\n"));
        assert!(frame.contains("Daemon"));
        assert!(frame.contains("daemon build —"));
        assert!(frame.contains("16/16  saturated"));
        assert!(frame.contains(&format!(
            "root  [Unknown]  live  #{}",
            short_id(&runtime_id.to_string())
        )));
        assert!(frame.contains("known-session  [Unknown]  live"));
        assert!(frame.contains(&format!(
            "session #{}  [Unknown]  live",
            short_id(&missing_session.to_string())
        )));
        assert!(frame.contains("Lifecycle actions (non-force)"));
        assert!(frame.contains("Restart"));
    }

    #[test]
    fn a_pending_pane_does_not_dismiss_the_decision_the_user_is_reading() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let decision = usagi_core::domain::user_decision::UserDecision {
            decision_id: UserDecisionId::new(),
            owner: usagi_core::domain::user_decision::UserDecisionOwner {
                workspace_id: workspace,
                session_id: Some(session),
                caller: usagi_core::domain::agent::CallerRef {
                    session_id: Some(session),
                    agent_id: usagi_core::domain::id::AgentId::new(),
                },
                run_id: OperationId::new(),
            },
            title: "confirm".to_owned(),
            prompt: "continue the deploy?".to_owned(),
            options: vec![usagi_core::domain::user_decision::UserDecisionOption {
                pros: Vec::new(),
                cons: Vec::new(),
                id: "ok".to_owned(),
                label: "OK".to_owned(),
                description: None,
            }],
            allow_freeform: false,
            allow_comment: false,
            require_confirmation: false,
            recommendation: None,
            selection_limits: None,
            selection_mode: usagi_core::domain::user_decision::UserDecisionSelectionMode::Single,
            context: Vec::new(),
            expires_at: None,
            idempotency_key: None,
            status: usagi_core::domain::user_decision::UserDecisionStatus::Pending,
            answer: None,
            created_at: now(),
            resolved_at: None,
        };
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![decision],
            }),
        );
        assert_eq!(state.overlay(), None);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDecisions));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.overlay(), Some(Overlay::Decisions));
        let rows = [projected_session(session, "session", "/work/session")];
        assert!(
            joined_home(&HomeProjection::from_state(&state, "work", &rows))
                .contains("continue the deploy?")
        );

        // A background pane completion cannot take an explicitly opened
        // decision off the screen or redirect its input to the terminal.
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        assert_eq!(state.overlay(), Some(Overlay::Decisions));
        assert!(state.decision_overlay().is_some());
        assert!(
            joined_home(&HomeProjection::from_state(&state, "work", &rows))
                .contains("continue the deploy?")
        );
    }

    #[test]
    fn a_pending_pr_request_draws_no_modal_until_its_inventory_arrives() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut state = AppState::home(workspace, vec![session]);
        let rows = [projected_session(session, "session", "/work/session")];

        // `p` on a cold inventory only asks the daemon. Drawing the modal here
        // would put an empty box on screen that answers no key, because the
        // foreground overlay — and with it the input routing — is still Home.
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenPrs));
        let pending = joined_home(&HomeProjection::from_state(&state, "work", &rows));
        assert!(!pending.contains("Pull Request"));
        assert!(!pending.contains("no pull requests"));

        let mut pr = PrEntry::new(
            usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/7")
                .unwrap(),
        );
        pr.title = Some("add feature".into());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target,
                revision: 1,
                prs: vec![pr],
            }),
        );
        let answered = joined_home(&HomeProjection::from_state(&state, "work", &rows));
        assert!(answered.contains("Pull Request"));
        assert!(answered.contains("add feature"));
    }

    #[test]
    fn render_home_draws_the_pr_overlay_at_its_selection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenPrs));
        let mut first = PrEntry::new(
            usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/7")
                .unwrap(),
        );
        first.title = Some("add feature".into());
        let mut second = PrEntry::new(
            usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/8")
                .unwrap(),
        );
        second.title = Some("fix bug".into());
        second.state = PrState::Merged;
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PullRequestsLoaded {
                target,
                revision: 1,
                prs: vec![first, second],
            }),
        );
        // Move the cursor to the second PR; selection stays in the list instead
        // of creating a duplicate detail block below it.
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );
        let text = joined_home(&home);
        assert!(text.contains("Pull Request"));
        assert!(text.contains("#7"));
        assert!(text.contains("add feature"));
        assert!(text.contains("merged"));
        assert_eq!(text.matches("#8").count(), 1);
        assert!(!text.contains("github.com/o/r/pull/8"));

        // Closing the modal leaves the same daemon projection visible as the
        // sidebar badge; no legacy SessionRecord PR data is required.
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );
        assert!(strip(&render_home(30, 100, &home).join("\n")).contains(&format!("{PR_ICON} 2")));
    }

    #[test]
    fn render_home_draws_a_pr_fetch_error_as_a_safe_notice() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenPrs));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PullRequestsError {
                target,
                error: pr_error(),
            }),
        );
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );
        let text = joined_home(&home);
        assert!(text.contains("Pull Request"));
        assert!(text.contains("gh unavailable"));
    }

    #[test]
    fn icon_mode_switches_home_chrome_between_nerd_font_and_text() {
        let session = SessionId::new();
        let nerd = super::icon_set(IconMode::NerdFont);
        let text = super::icon_set(IconMode::Text);

        assert_eq!(
            super::pr_summary(2, IconMode::NerdFont),
            Some(format!("{PR_ICON} 2"))
        );
        assert_eq!(super::pr_summary(2, IconMode::Text).as_deref(), Some("PR2"));
        assert_eq!(text.agents, "Agents");
        assert_eq!(text.cpu, "CPU");
        assert_eq!(text.memory, "peak RSS");
        assert_eq!(text.decision, "!");
        assert_eq!(text.session_cursor, ">");
        assert_eq!(nerd.session_cursor, super::SESSION_CURSOR_ICON);
        assert_eq!(nerd.note, super::NOTE_ICON);
        assert_eq!(text.note, "▤");

        let nerd_marker = strip(&super::home_row_marker(
            Selection::Target(Target::Session(session)),
            true,
            false,
            IconMode::NerdFont,
        ));
        let text_marker = strip(&super::home_row_marker(
            Selection::Target(Target::Session(session)),
            true,
            false,
            IconMode::Text,
        ));
        assert_eq!(nerd_marker, super::SESSION_CURSOR_ICON);
        assert_eq!(text_marker, ">");

        let nerd_modes = strip(&super::mode_toggle(super::Mode::Switch, IconMode::NerdFont));
        let text_modes = strip(&super::mode_toggle(super::Mode::Switch, IconMode::Text));
        assert!(nerd_modes.contains(super::SWITCH_ICON));
        assert!(nerd_modes.contains(super::CLOSEUP_ICON));
        assert_eq!(text_modes, "switch  closeup");

        let concurrency = Some(AgentConcurrency {
            in_use: 3,
            limit: 16,
        });
        assert_eq!(
            strip(&super::agent_concurrency_row_with_icon_mode(
                concurrency,
                IconMode::Text,
            )),
            "Agents 3/16"
        );
        assert!(
            strip(&super::sidebar_agent_line_with_icon_mode(
                &[],
                10,
                false,
                false,
                false,
                IconMode::Text,
            ))
            .contains("A —")
        );
    }

    #[test]
    fn render_home_draws_the_preview_overlay_and_its_error() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenPreview));
        let request_id = state.preview_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewLoaded {
                purposes: std::collections::BTreeMap::new(),
                target,
                request_id,
                path: None,
                filter: PreviewFileFilter::All,
                files: vec!["README.md".into()],
                // 空 query の finder は changed と recent だけを出す。
                changed: vec!["README.md".into()],
                lines: vec![],
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let request_id = state.preview_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewLoaded {
                purposes: std::collections::BTreeMap::new(),
                target,
                request_id,
                path: Some("README.md".into()),
                filter: PreviewFileFilter::All,
                files: vec![],
                changed: Vec::new(),
                lines: vec!["# Heading".into(), "content line".into()],
            }),
        );
        let ready = joined_home(&HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        ));
        assert!(ready.contains("Preview"));
        assert!(ready.contains("Heading"));
        assert!(ready.contains("content line"));

        let mut diff_state = AppState::home(WorkspaceId::new(), vec![session]);
        let _ = update(&mut diff_state, AppEvent::Key(AppKey::OpenDiff));
        let diff_frame = joined_home(&HomeProjection::from_state(
            &diff_state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        ));
        assert!(diff_frame.contains("Git diff"));

        let request_id = state.preview_overlay().unwrap().request_id();
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::PreviewError {
                target,
                request_id,
                path: Some("README.md".into()),
                filter: PreviewFileFilter::All,
                error: SafeError {
                    message: SafeMessage::new("no preview available"),
                    error_id: "preview".into(),
                },
            }),
        );
        let errored = joined_home(&HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        ));
        assert!(errored.contains("Preview"));
        assert!(errored.contains("no preview available"));
    }

    #[test]
    fn silent_mascot_footprint_is_independent_of_its_sidecar() {
        // A silent rabbit has a fixed footprint. Speech height is resolved by
        // SidebarLayout and covered by the rendered-cell pointer tests.
        use crate::presentation::widgets::mascot::sidebar_block_with_sidecar;
        const SIDEBAR_MASCOT_MIN_LEFT: usize = 10;
        const SIDEBAR_MASCOT_ROWS: usize = 4;
        let block = sidebar_block_with_sidecar(LEFT_WIDTH, 0, None, &[])
            .expect("the rabbit fits the sidebar width");
        assert_eq!(block.reserved_rows(), SIDEBAR_MASCOT_ROWS);
        // Daemon metrics feed the sidecar beside the rabbit without adding rows, so
        // the reservation the hit-test assumes stays constant — including the
        // second row the Agent concurrency projection occupies.
        let metrics = usagi_core::infrastructure::ipc::DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: 42,
            cpu_percent_hundredths: 123,
            resident_memory_bytes: 45 * 1_048_576,
            active_subscribers: 3,
            dropped_updates: 5,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency {
                in_use: 1,
                limit: 16,
            }),
            failed_background_workers: 0,
            build: None,
        };
        let sidecar = super::mascot_metrics(Some(&metrics), 0);
        let with_metrics = sidebar_block_with_sidecar(LEFT_WIDTH, 0, None, &sidecar)
            .expect("the rabbit fits the sidebar width");
        assert_eq!(with_metrics.reserved_rows(), SIDEBAR_MASCOT_ROWS);
        // Just under the rabbit's footprint the mascot drops out entirely.
        assert!(sidebar_block_with_sidecar(SIDEBAR_MASCOT_MIN_LEFT - 1, 0, None, &[]).is_none());
        assert!(sidebar_block_with_sidecar(SIDEBAR_MASCOT_MIN_LEFT, 0, None, &[]).is_some());
    }

    #[test]
    fn switch_draws_only_the_selected_cursor_and_not_the_previous_target_rail() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut state = AppState::home(workspace, vec![first, second]);
        // The first session is active; move only the Switch cursor to second.
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[
                projected_session(first, "first", "/work/first"),
                projected_session(second, "second", "/work/second"),
            ],
        );

        let lines = render_home(30, 100, &home)
            .iter()
            .map(|line| strip(line))
            .collect::<Vec<_>>();
        assert!(lines.iter().all(|line| !line.contains("| first")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains(&format!("{SESSION_CURSOR_ICON} second")))
        );
        let text = joined_home(&home);
        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
    }

    #[test]
    fn home_projection_never_marks_new_as_active_and_refresh_falls_back_to_root_cwd() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let mut projected = projected_session(session, "session", "/work/session");
        projected.has_notes = true;
        let home = HomeProjection::from_state(&state, "work", &[projected]);
        let text = joined_home(&home);
        assert!(!text.contains("> + new session"));
        assert!(!text.contains("| + new session"));

        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Sessions(Vec::new())),
        );
        let refreshed = HomeProjection::from_state(&state, "work", &[]);
        // `+ new` は常設 action row のため refresh で消えない。一方、消えた active
        // session は typed identity で検出され active なしへ縮退する。
        assert_eq!(state.selected(), Selection::NewSession);
        assert_eq!(state.active(), None);
        assert!(joined_home(&refreshed).contains("a: agent / t: terminal / Enter: actions"));
    }

    #[test]
    fn home_projection_uses_marker_precedence_and_hides_cursor_in_closeup() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut state = AppState::home(workspace, vec![first, second]);
        // Activate first, then move the cursor to second without changing the current target.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let snapshot = [
            projected_session(first, "同じ名前", "/work/first"),
            projected_session(second, "同じ名前", "/work/second"),
        ];

        let closeup = HomeProjection::from_state(&state, "work", &snapshot);
        let closeup_text = joined_home(&closeup);
        assert!(closeup_text.contains("| 同じ名前"));
        assert!(!closeup_text.contains("> 同じ名前"));
        assert!(closeup_text.contains("[closeup] a agent / t terminal"));
        let closeup_rendered = render_home(30, 100, &closeup).join("\n");
        assert!(closeup_rendered.contains("\u{1b}[1;36m同じ名前\u{1b}[0m"));
        assert!(closeup_rendered.contains("\u{1b}[36m同じ名前\u{1b}[0m"));

        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlO));
        assert_eq!(state.route(), Route::Home(HomeMode::Switch));
        let switch = HomeProjection::from_state(&state, "work", &snapshot);
        let switch_text = joined_home(&switch);
        assert!(!switch_text.contains("| 同じ名前"));
        assert!(switch_text.contains(&format!("{SESSION_CURSOR_ICON} 同じ名前")));
        assert!(switch_text.contains("[switch] ←→ project / ↑↓ select"));

        for line in render_home(8, 7, &switch) {
            assert!(display_width(&line) <= 7);
        }
    }

    #[test]
    fn switch_dims_every_inactive_target_without_changing_selected_session_colour() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut state = AppState::home(workspace, vec![first, second]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlO));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[
                projected_session(first, "first", "/work/first"),
                projected_session(second, "second", "/work/second"),
            ],
        );

        let rendered = render_home(30, 100, &home).join("\n");
        assert!(rendered.contains("\u{1b}[2mfirst\u{1b}[0m"));
        assert!(rendered.contains("\u{1b}[1;36msecond\u{1b}[0m"));
        assert!(rendered.contains("\u{1b}[2m+ new session\u{1b}[0m"));
    }

    #[test]
    fn switch_dims_nonselected_session_metadata_after_ansi_role_resets() {
        let workspace = WorkspaceId::new();
        let active = SessionId::new();
        let selected = SessionId::new();
        let mut state = AppState::home(workspace, vec![active, selected]);
        // Make `active` the current target, move the cursor to `selected`, then
        // return to Switch. The previous target no longer keeps a green rail,
        // and its whole metadata row remains inactive.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlO));
        let mut active_session = projected_session(active, "active", "/work/active");
        active_session.last_modified = Utc::now();
        active_session.pr_count = 2;
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[
                active_session,
                projected_session(selected, "selected", "/work/selected"),
            ],
        )
        .with_git_diffs(&BTreeMap::from([(
            active,
            GitDiff {
                base: "origin/main".to_owned(),
                ahead: 1,
                behind: 2,
                added: 3,
                removed: 4,
            },
        )]));

        let metadata = render_home(30, 100, &home)
            .into_iter()
            .find(|line| line.contains("now"))
            .expect("active session metadata row");

        assert!(metadata.contains("\u{1b}[2m  now"));
        assert!(!metadata.contains("\u{1b}[1;32m|"));
        assert!(metadata.contains("\u{1b}[2;36m↑1"));
        assert!(metadata.contains("\u{1b}[2;35m↓2"));
        assert!(metadata.contains(&format!("{PR_ICON} 2")));
        assert!(metadata.contains("\u{1b}[2;32m+ 3"));
        assert!(metadata.contains("\u{1b}[2;31m- 4"));
        assert!(!metadata.contains("\u{1b}[0m now"));
    }

    #[test]
    fn switch_keeps_selected_session_git_status_bright() {
        let workspace = WorkspaceId::new();
        let selected = SessionId::new();
        let state = AppState::home(workspace, vec![selected]);
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(selected, "selected", "/work/selected")],
        )
        .with_git_diffs(&BTreeMap::from([(
            selected,
            GitDiff {
                base: "origin/main".to_owned(),
                ahead: 1,
                behind: 2,
                added: 3,
                removed: 4,
            },
        )]));

        let metadata = render_home(30, 100, &home)
            .into_iter()
            .find(|line| line.contains("↑1"))
            .expect("selected session metadata row");

        assert!(metadata.contains("\u{1b}[36m↑1"));
        assert!(metadata.contains("\u{1b}[35m↓2"));
        assert!(metadata.contains("\u{1b}[32m+ 3"));
        assert!(metadata.contains("\u{1b}[31m- 4"));
        assert!(!metadata.contains("\u{1b}[2;36m↑1"));
        assert!(!metadata.contains("\u{1b}[2;35m↓2"));
        assert!(!metadata.contains("\u{1b}[2;32m+ 3"));
        assert!(!metadata.contains("\u{1b}[2;31m- 4"));
    }

    #[test]
    fn closeup_keeps_elapsed_time_at_normal_intensity() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_git_diffs(&BTreeMap::from([(
            session,
            GitDiff {
                base: "origin/main".to_owned(),
                ahead: 1,
                behind: 0,
                added: 2,
                removed: 0,
            },
        )]));

        let metadata = render_home_at(30, 100, &home, now())
            .into_iter()
            .find(|line| line.contains("now"))
            .expect("closeup session metadata row");

        assert!(metadata.contains("\u{1b}[0m now"));
        assert!(!metadata.contains("\u{1b}[2m now"));
        assert!(!metadata.contains("\u{1b}[2;37mnow"));
    }

    #[test]
    fn delete_failure_row_is_compact_and_does_not_expose_the_backend_summary() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let mut failed = projected_session(session, "feature", "/work/feature");
        failed.lifecycle = SessionLifecycle::Failed;
        failed.failure_stage = Some(FailureStage::Delete);
        failed.failure_summary = Some("git worktree remove failed: private detail".to_owned());
        let home = HomeProjection::from_state(&state, "work", &[failed]);

        let frame = render_home_at(30, 100, &home, now()).join("\n");

        assert!(frame.contains("\u{1b}[1;31mfeature\u{1b}[0m"));
        assert!(strip(&frame).contains("remove failed"));
        assert!(!frame.contains("private detail"));
        assert!(!strip(&frame).contains("feature  failed"));
    }

    #[test]
    fn delete_failure_row_uses_the_space_freed_by_the_removed_failed_tag() {
        let session = SessionId::new();
        let mut failed = projected_session(session, "abcdefghijklmnop", "/work/abcdefghijklmnop");
        failed.lifecycle = SessionLifecycle::Failed;
        failed.failure_stage = Some(FailureStage::Delete);

        let lines = super::home_failed_row_lines(
            &failed,
            Selection::Target(Target::Session(session)),
            12,
            true,
            false,
            IconMode::default(),
        );

        assert!(strip(&lines[0]).contains("abcdefghi…"));
        assert_eq!(widgets::display_width(&lines[0]), 12);
    }

    #[test]
    fn switch_paints_the_selected_new_session_row_success_not_accent() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        // An empty Home leaves the action unfocused until navigation selects it.
        assert_eq!(state.selected(), Selection::Idle);
        let idle = HomeProjection::from_state(&state, "work", &[]);
        let idle_rendered = render_home(30, 100, &idle).join("\n");
        assert!(!idle_rendered.contains("\u{1b}[1;32m+ new session\u{1b}[0m"));

        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        assert_eq!(state.selected(), Selection::NewSession);
        assert_eq!(state.route(), Route::Home(HomeMode::Switch));
        let home = HomeProjection::from_state(&state, "work", &[]);

        // The Switch cursor on `+ new session` must keep the
        // Success (green) role and only add bold — never fall through to the
        // accent (cyan) `selected` branch used by real targets.
        let rendered = render_home(30, 100, &home).join("\n");
        assert!(rendered.contains("\u{1b}[1;32m+ new session\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[1;36m+ new session\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[36m+ new session\u{1b}[0m"));
        // Unlike other Switch rows, the new-session action stays chevron-free
        // while it is focused.
        assert!(
            render_home(30, 100, &home)
                .iter()
                .map(|line| strip(line))
                .any(|line| line.contains("  + new session"))
        );
        assert!(
            render_home(30, 100, &home)
                .iter()
                .map(|line| strip(line))
                .all(|line| !line.contains("> + new session"))
        );
    }

    #[test]
    fn closeup_paints_the_new_session_row_success_without_bold() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        // Activate the session to enter Closeup; the persistent `+ new session`
        // row still renders and, outside Switch, carries no cursor.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        assert_eq!(state.route(), Route::Home(HomeMode::Closeup));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );

        // Bold is reserved for the Switch cursor, so Closeup
        // keeps `+ new session` Success (green) but unbolded, and never accent.
        let rendered = render_home(30, 100, &home).join("\n");
        assert!(rendered.contains("\u{1b}[32m+ new session\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[1;32m+ new session\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[1;36m+ new session\u{1b}[0m"));
        assert!(!rendered.contains("\u{1b}[36m+ new session\u{1b}[0m"));
    }

    #[test]
    fn home_projection_handles_tiny_geometry_without_an_active_session() {
        let workspace = WorkspaceId::new();
        let state = AppState::home(workspace, Vec::new());
        let home = HomeProjection::from_state(&state, "work", &[]);

        let zero_body = render_home(2, 20, &home);
        let one_row_body = render_home(3, 20, &home);
        assert_eq!(zero_body.len(), 2);
        assert_eq!(one_row_body.len(), 3);
        assert!(joined_home(&home).contains("a: agent / t: terminal / Enter: actions"));

        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );
        assert_eq!(render_home(6, 20, &home).len(), 6);
    }

    #[test]
    fn home_sidebar_mascot_animates_only_on_tick_and_stays_in_the_background() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let initial = HomeProjection::from_state(&state, "work", &[]);
        let first = render_home(20, 80, &initial).join("\n");
        assert!(strip(&first).contains("(o.o)?"));

        for _ in 0..4 {
            let _ = update(&mut state, AppEvent::Tick);
        }
        let blink = HomeProjection::from_state(&state, "work", &[]);
        let blink_frame = render_home(20, 80, &blink).join("\n");
        assert_eq!(state.mascot_tick(), 4);
        assert!(strip(&blink_frame).contains("(-.-)?"));

        let narrow = render_home(8, 8, &blink);
        assert!(narrow.iter().all(|line| display_width(line) == 8));
    }

    #[test]
    fn home_speech_reserves_a_blank_row_and_does_not_change_home_state() {
        let mut state = AppState::home(WorkspaceId::new(), Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Feedback(Feedback::Disconnected)),
        );
        let home = HomeProjection::from_state(&state, "work", &[]);
        let frame = render_home(30, 80, &home);
        let left_rows = frame[CHROME_ROWS..]
            .iter()
            .map(|line| strip(line).chars().take(LEFT_WIDTH).collect::<String>())
            .collect::<Vec<_>>();
        let bottom = left_rows
            .iter()
            .position(|line| line.contains("╰──┬"))
            .expect("bubble tail");
        assert!(left_rows[bottom + 2].contains("(o.o)?"));
        assert!(
            left_rows[bottom + 4].trim().is_empty(),
            "reserved blank row"
        );
        assert!(left_rows[bottom + 5].contains("[switch]"));
        assert_eq!(home.selected, state.selected());
        assert_eq!(home.active, state.active());
    }

    #[test]
    fn home_metrics_sidecar_renders_the_daemon_metrics_row() {
        let metrics = usagi_core::infrastructure::ipc::DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: 42,
            cpu_percent_hundredths: 123,
            resident_memory_bytes: 45 * 1_048_576,
            active_subscribers: 3,
            dropped_updates: 5,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency {
                in_use: 3,
                limit: 16,
            }),
            failed_background_workers: 0,
            build: None,
        };

        // The daemon observation flows through `with_metrics` into the sidecar row
        // beside usagi.
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        let home = HomeProjection::from_state(&state, "actual", &[]).with_metrics(Some(metrics));
        let controller = render_home(30, 100, &home);

        let controller_row = controller
            .iter()
            .find(|line| line.contains(CPU_ICON))
            .expect("daemon metric row beside usagi");

        // The row carries both glyphs and the CPU/memory summary text.
        assert!(strip(controller_row).contains(&format!("{CPU_ICON} 1% \u{f233} peak RSS 45MiB")));

        // The Agent concurrency the daemon admits from sits on its own row below,
        // as `in use / limit`.
        let concurrency_row = controller
            .iter()
            .find(|line| line.contains(AGENT_ICON))
            .expect("agent concurrency row beside usagi");
        assert!(strip(concurrency_row).contains(&format!("{AGENT_ICON} 3/16")));
    }

    #[test]
    fn peak_rss_and_cpu_fit_the_sidebar_in_both_icon_modes() {
        let mut metrics = daemon_metrics();
        metrics.cpu_percent_hundredths = 12_345;
        metrics.resident_memory_bytes = 1023 * MEBIBYTE;
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        for mode in [IconMode::Text, IconMode::NerdFont] {
            let home = HomeProjection::from_state(&state, "work", &[])
                .with_icon_mode(mode)
                .with_metrics(Some(metrics.clone()));
            let rows = home_left_pane(30, LEFT_WIDTH, &home, now());
            let row = rows
                .iter()
                .find(|line| strip(line).contains("123%"))
                .unwrap();
            assert_eq!(widgets::display_width(row), LEFT_WIDTH);
            assert!(strip(row).contains("peak RSS 1023MiB"), "{row:?}");
        }
    }

    /// The concurrency row reports the daemon's own admission level, so the three
    /// things a viewer must be able to tell apart — idle, saturated, and "the
    /// daemon did not say" — are visibly different.
    #[test]
    fn agent_concurrency_row_separates_idle_saturated_and_unreported() {
        let row = |concurrency| strip(&super::agent_concurrency_row(concurrency));

        // Zero is a reported level, not an absence.
        assert_eq!(
            row(Some(AgentConcurrency {
                in_use: 0,
                limit: 16
            })),
            format!("{AGENT_ICON} 0/16")
        );
        // A daemon that reports nothing is a dash, which cannot be read as zero.
        assert_eq!(row(None), format!("{AGENT_ICON} —"));

        // Colour escalates with the level and is strongest once the next launch
        // would be refused.
        let calm = super::agent_concurrency_row(Some(AgentConcurrency {
            in_use: 1,
            limit: 16,
        }));
        let busy = super::agent_concurrency_row(Some(AgentConcurrency {
            in_use: 12,
            limit: 16,
        }));
        let full = super::agent_concurrency_row(Some(AgentConcurrency {
            in_use: 16,
            limit: 16,
        }));
        assert_eq!(strip(&full), format!("{AGENT_ICON} 16/16"));
        assert_ne!(calm, busy);
        assert_ne!(busy, full);
        assert!(full.contains(&Role::Danger.style().paint(&format!("{AGENT_ICON} 16/16"))));
        assert!(busy.contains(&Role::Warning.style().paint(&format!("{AGENT_ICON} 12/16"))));
        // The unreported dash stays as quiet as a calm level.
        assert_eq!(
            super::agent_concurrency_row(None).contains("\u{1b}[2m"),
            calm.contains("\u{1b}[2m")
        );
    }

    /// A daemon older than the projection keeps the frame it drew before: the
    /// concurrency row degrades to a dash instead of blanking the sidecar or
    /// inventing a count.
    #[test]
    fn home_sidecar_degrades_when_the_daemon_omits_agent_concurrency() {
        let mut metrics = usagi_core::infrastructure::ipc::DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: 42,
            cpu_percent_hundredths: 123,
            resident_memory_bytes: 45 * 1_048_576,
            active_subscribers: 3,
            dropped_updates: 5,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: None,
            failed_background_workers: 0,
            build: None,
        };
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        let render = |metrics: &usagi_core::infrastructure::ipc::DaemonMetrics| {
            render_home(
                30,
                100,
                &HomeProjection::from_state(&state, "actual", &[])
                    .with_metrics(Some(metrics.clone())),
            )
        };
        let unreported = render(&metrics);
        let row = unreported
            .iter()
            .find(|line| line.contains(AGENT_ICON))
            .expect("agent concurrency row is still drawn");
        assert!(strip(row).contains(&format!("{AGENT_ICON} —")));
        // The CPU/memory row is unaffected by the missing projection.
        assert!(
            unreported
                .iter()
                .any(|line| strip(line).contains(&format!("{CPU_ICON} 1% \u{f233} peak RSS 45MiB")))
        );

        // Reporting a level changes only that row's content, not the frame's shape.
        metrics.agent_concurrency = Some(AgentConcurrency {
            in_use: 2,
            limit: 16,
        });
        let reported = render(&metrics);
        assert_eq!(reported.len(), unreported.len());
        assert!(
            reported
                .iter()
                .any(|line| strip(line).contains(&format!("{AGENT_ICON} 2/16")))
        );
    }

    /// A sidebar too narrow for the numbers clips them with the rest of the row
    /// rather than overflowing into the right pane.
    #[test]
    fn narrow_sidebar_clips_the_agent_concurrency_row() {
        use crate::presentation::widgets::mascot::sidebar_block_with_sidecar;
        const SIDEBAR_MASCOT_MIN_LEFT: usize = 10;
        const SIDEBAR_MASCOT_ROWS: usize = 4;
        let sidecar = vec![
            super::agent_concurrency_row(Some(AgentConcurrency {
                in_use: 16,
                limit: 16,
            })),
            format!("{CPU_ICON} 1% \u{f233} peak RSS 45MiB"),
        ];
        let block = sidebar_block_with_sidecar(SIDEBAR_MASCOT_MIN_LEFT, 0, None, &sidecar)
            .expect("the rabbit fits its minimum width");
        for row in block.rows() {
            assert_eq!(
                crate::presentation::widgets::display_width(&strip(row)),
                SIDEBAR_MASCOT_MIN_LEFT,
                "every mascot row is clipped to the sidebar width"
            );
        }
        // At the minimum width the numbers do not fit beside the rabbit at all,
        // so the row is clipped rather than wrapped into an extra line.
        assert_eq!(block.reserved_rows(), SIDEBAR_MASCOT_ROWS);
        assert!(!strip(&block.rows().join("\n")).contains("16/16"));
    }

    #[test]
    fn home_without_metrics_keeps_the_pre_metrics_frame() {
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        let home = HomeProjection::from_state(&state, "work", &[]);
        let baseline = render_home(30, 100, &home);

        // Attaching an absent observation is a no-op on the rendered frame.
        let with_none = home.with_metrics(None);
        assert_eq!(render_home(30, 100, &with_none), baseline);
        assert!(
            !baseline.iter().any(|line| line.contains(CPU_ICON)),
            "no daemon metric row without an observation"
        );
        assert!(strip(&baseline.join("\n")).contains("(o.o)?"));
    }

    // ── daemon health indicator ─────────────────────────────────────────────
    //
    // 判定そのものは `crate::usecase::application::daemon_health` の単体テストが固定する。
    // ここで固定するのは「正常時は何も足さない」「異常時は短い安全な理由を出す」
    // 「狭幅で溢れない」という描画側の契約である。

    fn epoch_ms(clock: DateTime<Utc>) -> u64 {
        u64::try_from(clock.timestamp_millis()).expect("test clock is after the epoch")
    }

    fn health_metrics(sampled_at_ms: u64) -> usagi_core::infrastructure::ipc::DaemonMetrics {
        usagi_core::infrastructure::ipc::DaemonMetrics {
            schema_version: 3,
            sampled_at_ms,
            cpu_percent_hundredths: 120,
            resident_memory_bytes: 45 * MEBIBYTE,
            active_subscribers: 1,
            dropped_updates: 0,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency {
                in_use: 2,
                limit: 16,
            }),
            failed_background_workers: 0,
            build: None,
        }
    }

    fn observed_at(sampled_at_ms: u64) -> DaemonHealthTracker {
        let mut tracker = DaemonHealthTracker::default();
        tracker.observe(&health_metrics(sampled_at_ms));
        tracker
    }

    fn health_home(clock: DateTime<Utc>) -> HomeProjection {
        let state = AppState::home(WorkspaceId::new(), Vec::new());
        HomeProjection::from_state(&state, "work", &[])
            .with_metrics(Some(health_metrics(epoch_ms(clock))))
    }

    #[test]
    fn a_healthy_daemon_leaves_the_home_frame_untouched() {
        let clock = now();
        let home = health_home(clock);
        let baseline = render_home_at(30, 100, &home, clock);

        // 観測はあるが劣化していない = indicator を出さない。
        let healthy = home.clone().with_health(observed_at(epoch_ms(clock)));
        assert_eq!(render_home_at(30, 100, &healthy, clock), baseline);
        // 一度も観測していない既定値も同じ（daemon 不在の workspace は正常）。
        assert_eq!(
            render_home_at(
                30,
                100,
                &home.with_health(DaemonHealthTracker::default()),
                clock
            ),
            baseline
        );
        assert!(
            !baseline.iter().any(|line| line.contains(HEALTH_GLYPH)),
            "healthy home shows no health indicator"
        );
    }

    #[test]
    fn a_stalled_lane_warns_and_a_silent_daemon_is_danger() {
        let clock = now();
        let home = health_home(clock);
        let baseline = render_home_at(30, 100, &home, clock);

        let stalled = render_home_at(
            30,
            100,
            &home
                .clone()
                .with_health(observed_at(epoch_ms(clock) - 10_000)),
            clock,
        );
        let warned = stalled
            .iter()
            .find(|line| line.contains(HEALTH_GLYPH))
            .expect("stalled metrics draw the indicator");
        assert!(strip(warned).contains("metrics lag"));
        assert!(warned.contains(&Role::Warning.style().bold().paint("⚠ metrics lag")));

        // 30s 以上無音なら danger。理由も style も入れ替わる。
        let silent = render_home_at(
            30,
            100,
            &home.with_health(observed_at(epoch_ms(clock) - 40_000)),
            clock,
        );
        let danger = silent
            .iter()
            .find(|line| line.contains(HEALTH_GLYPH))
            .expect("an unresponsive daemon draws the indicator");
        assert!(strip(danger).contains("daemon unresponsive"));
        assert!(danger.contains(&Role::Danger.style().bold().paint("⚠ daemon unresponsive")));

        // sidecar は mascot の予約行を増やさないため、書き換わる行は 1 行だけである
        // （session 行・viewport・footer は動かない）。
        let rewritten = baseline
            .iter()
            .zip(&stalled)
            .filter(|(quiet, warned)| quiet != warned)
            .count();
        assert_eq!(
            rewritten, 1,
            "the indicator rewrote more than the sidecar row"
        );
        assert_eq!(baseline.len(), stalled.len());
    }

    #[test]
    fn the_indicator_degrades_on_a_narrow_sidebar() {
        let health = DaemonHealth::Warning(HealthReason::MetricsStalled);
        let full = health_badge(health, LEFT_WIDTH).expect("the label fits the sidebar");
        assert!(strip(&full).contains("metrics lag"));

        // 文言が入らない幅では記号だけに縮退する。
        let narrow = health_badge(health, SIDECAR_GUTTER + 3).expect("the glyph still fits");
        assert_eq!(strip(&narrow), HEALTH_GLYPH.to_string());
        // 記号すら置けない幅では行を出さない（溢れさせない）。
        assert_eq!(health_badge(health, SIDECAR_GUTTER), None);
        assert_eq!(health_badge(health, 0), None);
        // 正常時は行そのものが無い。
        assert_eq!(health_badge(DaemonHealth::Ok, LEFT_WIDTH), None);
    }

    #[test]
    fn the_indicator_appears_without_a_metrics_observation() {
        let unresponsive = DaemonHealth::Danger(HealthReason::DaemonUnresponsive);
        // metrics unavailable でも indicator だけは出す。
        let alone = sidecar_labels(
            LEFT_WIDTH,
            None,
            unresponsive,
            SessionStateCounts::default(),
        );
        assert_eq!(alone.len(), 1);
        assert!(strip(&alone[0]).contains("daemon unresponsive"));

        // 観測があれば badge の下に Agent concurrency 行と CPU / メモリ行が続く。
        let metrics = health_metrics(1);
        let both = sidecar_labels(
            LEFT_WIDTH,
            Some(&metrics),
            DaemonHealth::Warning(HealthReason::PrScanIncomplete),
            SessionStateCounts::default(),
        );
        assert_eq!(both.len(), 3);
        assert!(strip(&both[0]).contains("PR scan partial"));
        assert!(strip(&both[1]).contains("2/16"));
        assert!(strip(&both[2]).contains("45MiB"));

        // 供給元が 4 つとも語るときは Agent concurrency 行が譲り、sidecar の上限
        // （うさぎの 3 行）に収まる。順序は health → session 件数 → metrics であり、
        // 異常時の frame は indicator 導入時と同じ 3 行のままになる。
        let full = sidecar_labels(
            LEFT_WIDTH,
            Some(&metrics),
            DaemonHealth::Warning(HealthReason::TerminalBackpressure),
            SessionStateCounts {
                running: 2,
                waiting: 1,
                failed: 0,
            },
        );
        assert_eq!(full.len(), 3);
        assert!(strip(&full[0]).contains("output backed up"));
        assert!(strip(&full[1]).contains("run 2"));
        assert!(strip(&full[2]).contains("45MiB"));
        // 落ちるのは concurrency 行だけで、widget の `take(3)` に最下段を捨てさせない。
        assert!(full.iter().all(|row| !strip(row).contains(AGENT_ICON)));

        // health が静かなら 4 つ目の枠が空くので concurrency 行は残る。
        let calm = sidecar_labels(
            LEFT_WIDTH,
            Some(&metrics),
            DaemonHealth::Ok,
            SessionStateCounts {
                running: 2,
                waiting: 1,
                failed: 0,
            },
        );
        assert_eq!(calm.len(), 3);
        assert!(strip(&calm[0]).contains("run 2"));
        assert!(strip(&calm[1]).contains("2/16"));
        assert!(strip(&calm[2]).contains("45MiB"));

        // 正常時の sidecar は health 導入前とバイト単位で同じ 1 行である。
        assert_eq!(
            sidecar_labels(
                LEFT_WIDTH,
                Some(&metrics),
                DaemonHealth::Ok,
                SessionStateCounts::default()
            ),
            super::mascot_metrics(Some(&metrics), 0)
        );
        assert_eq!(
            sidecar_labels(
                LEFT_WIDTH,
                None,
                DaemonHealth::Ok,
                SessionStateCounts::default()
            ),
            [] as [String; 0]
        );
    }

    #[test]
    fn every_health_reason_has_a_short_label_without_raw_detail() {
        for reason in [
            HealthReason::DaemonUnresponsive,
            HealthReason::MetricsStalled,
            HealthReason::TerminalOutputDropped,
            HealthReason::TerminalBackpressure,
            HealthReason::PrScanIncomplete,
            HealthReason::MetricsUpdatesDropped,
            HealthReason::BackgroundWorkerStopped,
        ] {
            let label = health_reason_label(reason);
            let badge = health_badge(DaemonHealth::Warning(reason), LEFT_WIDTH)
                .expect("every reason fits the sidebar at its intended width");
            assert!(strip(&badge).contains(label));
            // 既定幅では縮退しない（= 予算に収まる）。
            assert!(
                display_width(&format!("{HEALTH_GLYPH} {label}")) <= LEFT_WIDTH - SIDECAR_GUTTER,
                "{label} does not fit the sidecar budget"
            );
            // path・改行・ANSI・生の出力を含まない短い語である。
            assert!(!label.contains('/'));
            assert!(!label.contains('\u{1b}'));
            assert!(!label.contains('\n'));
        }
    }

    #[test]
    fn home_feedback_area_renders_safe_error_and_disconnect_without_raw_detail() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Feedback(Feedback::OperationError(
                SafeError {
                    message: SafeMessage::new("Session creation failed"),
                    error_id: "err-safe-7".to_string(),
                },
            ))),
        );
        let home = HomeProjection::from_state(&state, "work", &[]);
        let text = joined_home(&home);
        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
        assert!(text.contains("feedback: operation error: Session creation failed (err-safe-7)"));
        assert!(!text.contains("daemon internal detail: token=secret"));

        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Feedback(Feedback::Disconnected)),
        );
        let home = HomeProjection::from_state(&state, "work", &[]);
        let text = joined_home(&home);
        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
        assert!(text.contains("feedback: disconnected; reconnect to continue"));
    }

    #[test]
    fn abnormal_daemon_speech_projects_only_non_healthy_states() {
        // MascotSpeech は内容を公開しないため、bubble を描画して stripped text を検査する。
        let bubble = |feedback: &Feedback| {
            let speech = abnormal_daemon_speech(Some(feedback)).expect("abnormal state speaks");
            strip(
                &crate::presentation::widgets::mascot::sidebar_block_with_sidecar(
                    40,
                    0,
                    Some(&speech),
                    &[],
                )
                .expect("mascot fits")
                .rows()
                .join("\n"),
            )
        };

        // 正常系（無 feedback・進行中・再接続完了）はうさぎを無言に保つ。
        assert!(abnormal_daemon_speech(None).is_none());
        assert!(
            abnormal_daemon_speech(Some(&Feedback::Progress(SafeMessage::new("creating"))))
                .is_none()
        );
        assert!(abnormal_daemon_speech(Some(&Feedback::Reconnected)).is_none());

        // 切断・再同期は接続状態の異常として吹き出しに出す。
        assert!(bubble(&Feedback::Disconnected).contains("daemon offline"));
        assert!(bubble(&Feedback::ResyncRequired).contains("resync required"));

        // 操作/端末エラーは安全な message を 2 行目に載せ、error ID は載せない。
        let op = bubble(&Feedback::OperationError(SafeError {
            message: SafeMessage::new("Session creation failed"),
            error_id: "err-safe-7".to_owned(),
        }));
        assert!(op.contains("operation error"));
        assert!(op.contains("Session creation failed"));
        assert!(!op.contains("err-safe-7"));

        let term = bubble(&Feedback::TerminalError(SafeError {
            message: SafeMessage::new("Could not attach terminal"),
            error_id: "err-safe-9".to_owned(),
        }));
        assert!(term.contains("terminal error"));
        assert!(term.contains("Could not attach terminal"));
    }

    #[test]
    fn home_bubble_surfaces_a_disconnected_daemon_and_stays_silent_when_healthy() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Feedback(Feedback::Disconnected)),
        );
        let home = HomeProjection::from_state(&state, "work", &[]);
        let text = strip(&render_home(30, 80, &home).join("\n"));
        // 切断はうさぎの上に tail 付きの吹き出しとして現れる。
        assert!(text.contains("╰──┬"), "abnormal state opens a bubble");
        assert!(text.contains("daemon offline"));

        // 進行中は正常系なので吹き出しを出さず、無言のうさぎだけが残る。
        let mut healthy = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut healthy,
            AppEvent::Backend(BackendEvent::Feedback(Feedback::Progress(
                SafeMessage::new("creating"),
            ))),
        );
        let home = HomeProjection::from_state(&healthy, "work", &[]);
        let text = strip(&render_home(30, 80, &home).join("\n"));
        assert!(!text.contains("╰──┬"), "healthy state stays silent");
        assert!(text.contains("(o.o)?"));
    }

    #[test]
    fn home_projection_renders_the_pane_reducer_tab_strip_and_selection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let operation = OperationId::new();
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Pending(operation))),
        );
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_pane(&pane);

        let text = joined_home(&home);
        assert!(text.contains("Agent"));
        assert!(text.contains('▔'));
        assert!(!text.contains("No tabs stirring yet"));
        assert!(!text.contains("/work/session"));

        let frame = render_home(30, 100, &home);
        let right_header = strip(&frame[CHROME_ROWS]);
        let name = right_header.find("session").expect("session name");
        let tab = right_header.find("Agent").expect("agent tab");
        assert!(name < tab);

        // The exact rendered chip cells resolve to the stable display index;
        // its marker row, prefix, divider, and surrounding frame remain inert.
        let tab_column = u16::try_from(tab).expect("frame column fits u16");
        let chrome_row = u16::try_from(CHROME_ROWS).expect("chrome row fits u16");
        let divider_column = u16::try_from(LEFT_WIDTH).expect("divider column fits u16");
        assert_eq!(
            right_pane_tab_at(30, 100, &home, tab_column, chrome_row),
            Some(0)
        );
        assert_eq!(
            right_pane_tab_at(30, 100, &home, tab_column, chrome_row + 1),
            None
        );
        assert_eq!(
            right_pane_tab_at(30, 100, &home, divider_column, chrome_row),
            None
        );
    }

    #[test]
    fn switch_names_the_hovered_session_in_the_right_pane_and_closeup_names_the_target() {
        let workspace = WorkspaceId::new();
        let first = SessionId::new();
        let second = SessionId::new();
        let sessions = [
            projected_session(first, "first", "/work/first"),
            projected_session(second, "second", "/work/second"),
        ];
        let mut state = AppState::home(workspace, vec![first, second]);
        // Activate the first session, then return to Switch and hover the second.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::Key(AppKey::CtrlO));
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        assert_eq!(state.active(), Some(first));

        let switch = HomeProjection::from_state(&state, "work", &sessions);
        let frame = render_home(18, 100, &switch);
        let right = |frame: &[String], row: usize| {
            strip(&frame[row])
                .split_once('│')
                .expect("pane divider")
                .1
                .to_owned()
        };
        // The right pane follows the cursor, not the target Closeup would act on.
        assert!(right(&frame, CHROME_ROWS).contains("second"));
        assert!(!right(&frame, CHROME_ROWS).contains("first"));
        // …and says so, because the hovered pane is not yet the command target.
        assert!(
            frame
                .iter()
                .any(|line| strip(line).contains("preview pane"))
        );
        assert!(!frame.iter().any(|line| strip(line).contains("active pane")));

        // Director is a foreground drawer, not a change of the Switch preview
        // target. The pane behind it must keep the hovered session's identity
        // and phase instead of falling back to the active session (or absent).
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RuntimePhase {
                runtime: runtime_ref(workspace, second),
                phase: AgentPhase::Running,
            }),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let director = HomeProjection::from_state(&state, "work", &sessions);
        assert_eq!(director.preview, Some(second));
        assert_eq!(director.preview_phase, TargetPhase::Running);
        assert_eq!(director.preview_label(), "second");
        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));

        // Entering Closeup makes the hovered session the target; the pane header
        // is unchanged, and the footer now names an active pane.
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(state.active(), Some(second));
        let closeup = HomeProjection::from_state(&state, "work", &sessions);
        let frame = render_home(26, 100, &closeup);
        assert!(right(&frame, CHROME_ROWS).contains("second"));
        assert!(frame.iter().any(|line| strip(line).contains("active pane")));
    }

    /// The right pane is bright only while it owns input: a Closeup route whose
    /// selected tab is a live terminal, with nothing in front of it. Switch, a
    /// pending tab, and an open Director drawer all leave its controls inert, so
    /// each keeps the pane dim.
    #[test]
    fn home_right_pane_is_bright_only_while_a_live_tab_owns_input() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let operation = OperationId::new();
        let target = Target::Session(session);
        let terminal = terminal_ref(workspace, session);
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let state = AppState::home(workspace, vec![session]);
        let sessions = [projected_session(session, "session", "/work/session")];
        let right_pane_of = |home: &HomeProjection| {
            render_home(18, 100, home)[CHROME_ROWS]
                .split_once('│')
                .expect("pane divider")
                .1
                .to_owned()
        };
        let live_view = || {
            Some(TerminalViewProjection {
                total_rows: 1,
                rows: vec!["live row".to_owned()],
                row_offset: 0,
                scroll: 0,
                feedback: None,
            })
        };

        let switch = HomeProjection::from_state(&state, "work", &sessions).with_pane(&pane);
        let switch_right = right_pane_of(&switch);
        assert!(switch_right.contains("\u{1b}[2m"));
        assert!(switch_right.contains("\u{1b}[2;36msession"));
        assert!(!switch_right.contains("\u{1b}[1;36m"));

        let mut state = state;
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        // The pending tab owns the pane surface without an action modal.
        let _ = update(
            &mut state,
            AppEvent::PaneTabAvailability {
                available: true,
                error: None,
            },
        );
        // Closeup without a live viewport (the pending Agent tab) stays dim: the
        // tab owns no PTY input yet.
        let pending = HomeProjection::from_state(&state, "work", &sessions).with_pane(&pane);
        assert!(right_pane_of(&pending).contains("\u{1b}[2;36msession"));

        let _ = reduce(
            &mut pane,
            PaneEvent::Succeeded {
                operation,
                terminal: terminal.clone(),
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(terminal))),
        );
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let closeup = HomeProjection::from_state(&state, "work", &sessions)
            .with_pane(&pane)
            .with_terminal_view(live_view());
        let closeup_right = right_pane_of(&closeup);
        assert!(closeup_right.contains("\u{1b}[1;36msession"));
        assert!(!closeup_right.starts_with("\u{1b}[2m"));

        // The Director drawer owns input while it is open, so the managed pane
        // behind it is dim in its own right — not only through the drawer's
        // background dimming.
        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let drawer = HomeProjection::from_state(&state, "work", &sessions)
            .with_pane(&pane)
            .with_terminal_view(live_view());
        assert!(!drawer.right_pane_focused());

        // The Git diff modal also owns input and unfocuses the live Closeup pane behind it.
        let _ = update(&mut state, AppEvent::Key(AppKey::ToggleDirectorDrawer));
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenDiff));
        let diff_open = HomeProjection::from_state(&state, "work", &sessions)
            .with_pane(&pane)
            .with_terminal_view(live_view());
        assert!(!diff_open.right_pane_focused());
    }

    #[test]
    fn inactive_right_pane_removes_terminal_focus_emphasis_and_cursor() {
        use crate::presentation::frame::TERMINAL_CURSOR_MARKER;

        let focused = format!("\u{1b}[7;48;5;240m{TERMINAL_CURSOR_MARKER}focused\u{1b}[22m tail");
        let dimmed = super::dim_inactive_right_pane(true, vec![focused]);

        assert_eq!(strip(&dimmed[0]), "focused tail");
        assert!(!dimmed[0].contains(TERMINAL_CURSOR_MARKER));
        assert!(!dimmed[0].contains("[7"));
        assert!(!dimmed[0].contains("48;5;240"));
        assert!(!dimmed[0].contains("[2;22m"));
        assert!(dimmed[0].contains("\u{1b}[2m"));
    }

    #[test]
    fn pending_tab_chip_animates_on_home_tick_without_changing_the_pending_transition() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let operation = OperationId::new();
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let mut state = AppState::home(workspace, vec![session]);
        let before = render_home(
            18,
            100,
            &HomeProjection::from_state(
                &state,
                "work",
                &[projected_session(session, "session", "/work/session")],
            )
            .with_pane(&pane),
        )
        .join("\n");
        for _ in 0..12 {
            let _ = update(&mut state, AppEvent::Tick);
        }
        let after = render_home(
            18,
            100,
            &HomeProjection::from_state(
                &state,
                "work",
                &[projected_session(session, "session", "/work/session")],
            )
            .with_pane(&pane),
        )
        .join("\n");
        assert_ne!(before, after);
        assert!(matches!(pane.tabs(), [PaneTab::Pending(_)]));
    }

    #[test]
    fn home_projection_renders_safe_agent_launch_failure_from_the_pane() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let operation = OperationId::new();
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Failed {
                operation,
                message: "agent launch is unavailable".to_owned(),
            },
        );
        let state = AppState::home(workspace, vec![session]);
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_pane(&pane);

        let text = joined_home(&home);
        assert!(text.contains("feedback: agent launch is unavailable"));
        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
    }

    #[test]
    fn modal_composition_keeps_the_home_session_tab_as_its_background() {
        let workspace = WorkspaceId::new();
        let operation = OperationId::new();
        let target = Target::Root(workspace);
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Pending(operation))),
        );
        let state = AppState::home(workspace, Vec::new());
        let home = HomeProjection::from_state(&state, "work", &[]).with_pane(&pane);
        let base = render_home(18, 100, &home);
        let over = modal::render_over(18, 100, &base, "Action", 20, &["modal".to_string()]);

        let plain = over.iter().map(|line| strip(line)).collect::<Vec<_>>();
        assert!(plain[2].contains("Agent"));
        assert!(plain[3].contains('▔'));
        assert!(plain.iter().any(|line| line.contains("┌─ Action")));
        assert!(over.iter().all(|line| display_width(line) == 100));
    }

    #[test]
    fn git_summary_supports_every_commit_column_shape() {
        let diff = GitDiff {
            base: "origin/main".to_owned(),
            ahead: 12,
            behind: 3,
            added: 1,
            removed: 2,
        };
        assert_eq!(super::decimal_digits(1_234), 4);

        let ahead_only = super::git_diff_text(
            &diff,
            super::SidebarDiffColumns {
                ahead: 2,
                behind: 0,
                added: 1,
                removed: 1,
            },
            false,
        );
        assert_eq!(strip(&ahead_only), "↑12 + 1 - 2");

        let behind_only = super::git_diff_text(
            &diff,
            super::SidebarDiffColumns {
                ahead: 0,
                behind: 1,
                added: 1,
                removed: 1,
            },
            false,
        );
        assert_eq!(strip(&behind_only), "↓3 + 1 - 2");

        let no_commits = super::git_diff_text(
            &diff,
            super::SidebarDiffColumns {
                ahead: 0,
                behind: 0,
                added: 1,
                removed: 1,
            },
            false,
        );
        assert_eq!(strip(&no_commits), "+ 1 - 2");
    }

    #[test]
    fn sidebar_metadata_keeps_the_pr_count_at_the_right_edge() {
        let diff = GitDiff {
            base: "origin/main".to_owned(),
            ahead: 1,
            behind: 2,
            added: 188,
            removed: 5,
        };
        let columns = SidebarDiffColumns {
            ahead: 1,
            behind: 1,
            added: 3,
            removed: 1,
        };
        let badge = format!("{PR_ICON} 2");
        let rendered = sidebar_metadata(
            "| 2h ago",
            Some(&diff),
            columns,
            Some(&badge),
            PR_RESERVE_WIDTH,
            32,
            false,
        );
        let plain = strip(&rendered);

        assert_eq!(display_width(&rendered), 32);
        assert!(plain.contains("↑1 ↓2 + 188 - 5"));
        assert!(plain.ends_with(&badge));
        assert!(!plain.contains("PR #"));
    }

    #[test]
    fn sidebar_metadata_prioritizes_the_pr_badge_when_too_narrow() {
        let badge = format!("{PR_ICON} 2");
        let rendered = sidebar_metadata(
            "| 2h ago",
            Some(&GitDiff {
                base: "origin/main".to_owned(),
                ahead: 1,
                behind: 2,
                added: 188,
                removed: 5,
            }),
            SidebarDiffColumns {
                ahead: 1,
                behind: 1,
                added: 3,
                removed: 1,
            },
            Some(&badge),
            PR_RESERVE_WIDTH,
            PR_RESERVE_WIDTH,
            false,
        );

        assert_eq!(display_width(&rendered), PR_RESERVE_WIDTH);
        assert_eq!(strip(&rendered), badge);
    }

    fn terminal_ref(workspace: WorkspaceId, session: SessionId) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: WorktreeId::new(),
        }
    }

    #[test]
    fn home_sidebar_git_columns_render_the_diff_row() {
        let diff = GitDiff {
            base: "origin/main".to_owned(),
            ahead: 3,
            behind: 2,
            added: 8,
            removed: 1,
        };

        // The observation flows through `with_git_diffs`, keyed by the stable
        // session id, into the sidebar commit-summary column.
        let workspace_id = WorkspaceId::new();
        let tui = SessionId::new();
        let daemon = SessionId::new();
        let state = AppState::home(workspace_id, vec![tui, daemon]);
        let home = HomeProjection::from_state(
            &state,
            "actual",
            &[
                projected_session(tui, "UI work", "/work/tui"),
                projected_session(daemon, "daemon", "/work/daemon"),
            ],
        )
        .with_git_diffs(&BTreeMap::from([(daemon, diff)]));
        let controller = render_home(30, 100, &home);

        let diff_row = controller
            .iter()
            .map(|line| strip(line))
            .find(|line| line.contains("↑3 ↓2"))
            .expect("git diff row");
        assert!(diff_row.contains("↑3 ↓2 + 8 - 1"));
    }

    #[test]
    fn home_without_git_diffs_keeps_the_pre_diff_frame() {
        let workspace_id = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace_id, vec![session]);
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        );
        let baseline = render_home(30, 100, &home);

        // Attaching an empty map is a no-op on the rendered frame.
        let with_empty = home.with_git_diffs(&BTreeMap::new());
        assert_eq!(render_home(30, 100, &with_empty), baseline);
        // No commit summary column is drawn without an observation.
        assert!(!baseline.iter().any(|line| strip(line).contains("↑0")));
    }

    #[test]
    fn home_right_pane_renders_live_terminal_viewport_and_feedback() {
        let workspace_id = WorkspaceId::new();
        let session = SessionId::new();
        let view_rows = vec![
            "old row".to_owned(),
            "middle row".to_owned(),
            "live row".to_owned(),
        ];

        // A focused live terminal's rows and feedback flow through
        // `with_terminal_view` into the right pane.
        let target = Target::Session(session);
        let terminal = terminal_ref(workspace_id, session);
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let operation = OperationId::new();
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Terminal,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Succeeded {
                operation,
                terminal: terminal.clone(),
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(terminal))),
        );
        let mut state = AppState::home(workspace_id, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let home = HomeProjection::from_state(
            &state,
            "actual",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_pane(&pane)
        .with_terminal_view(Some(TerminalViewProjection {
            total_rows: view_rows.len(),
            rows: view_rows,
            row_offset: 0,
            scroll: 0,
            feedback: Some("copied 3 lines".to_owned()),
        }));
        let controller = render_home(30, 100, &home);

        // Each frame line joins both panes; isolate the right pane past the
        // divider so the differing sidebar rows do not enter the comparison.
        let right_pane = |frame: &[String]| {
            frame
                .iter()
                .filter_map(|line| {
                    strip(line)
                        .split_once('│')
                        .map(|(_, right)| right.trim_end().to_owned())
                })
                .collect::<Vec<_>>()
        };
        let controller_right = right_pane(&controller);
        // The live viewport rows and the terminal feedback both appear in the pane.
        assert!(controller_right.iter().any(|line| line == "live row"));
        assert!(controller_right.iter().any(|line| line == "old row"));
        // The terminal feedback surfaces in the right-pane footer.
        assert!(
            controller
                .iter()
                .any(|line| strip(line).contains("copied 3 lines"))
        );
        // The viewport window keeps the newest row anchored to the bottom of the
        // content area.
        let bottom_output = controller_right
            .iter()
            .rfind(|line| line.ends_with(" row"))
            .cloned()
            .expect("a rendered output row");
        assert_eq!(bottom_output, "live row");
    }

    #[test]
    fn switch_memo_card_preserves_terminal_chrome_output_and_feedback() {
        let session = SessionId::new();
        let state = AppState::home(WorkspaceId::new(), vec![session]);
        let mut projected = projected_session(session, "session", "/work/session");
        projected.memo = Some("次の作業\nテストを確認する".into());
        let mut switch = HomeProjection::from_state(&state, "actual", &[projected]);
        switch.pane_tabs.push(super::HomePaneTab {
            label: "terminal".into(),
            base_label: "terminal".into(),
            selected: true,
            pending: false,
            agent_terminal: None,
        });
        switch = switch.with_terminal_view(Some(TerminalViewProjection {
            total_rows: 40,
            rows: (0..40).map(|row| format!("terminal row {row}")).collect(),
            row_offset: 0,
            scroll: 0,
            feedback: Some("copied 3 lines".to_owned()),
        }));
        let content = home_right_pane_content(28, 69, &switch);
        let preview = home_right_pane(28, 69, &switch);
        let start = widgets::live_terminal::RIGHT_PANE_CONTENT_TOP;
        assert_eq!(preview.len(), content.len());
        for row in (0..start).chain(start + 4..content.len()) {
            assert_eq!(strip(&preview[row]), strip(&content[row]));
        }
        assert!(preview[start + 1].contains("次の作業"));
        assert!(preview[25].contains("terminal row 39"));
        assert!(preview[27].contains("copied 3 lines"));
        let frame = render_home(30, 100, &switch);
        let memo_row = frame[CHROME_ROWS + start + 1]
            .split_once('│')
            .expect("pane divider")
            .1;
        assert!(memo_row.contains("\u{1b}[37m次の作業"));
        assert!(!memo_row.contains("\u{1b}[2m"));
    }

    #[test]
    fn switch_memo_preserves_agent_phase_resume_detail_and_errors_without_terminal() {
        let session = SessionId::new();
        let state = AppState::home(WorkspaceId::new(), vec![session]);
        for memo in [None, Some(""), Some("次の作業\nテストを確認する")] {
            let mut projected = projected_session(session, "session", "/work/session");
            projected.memo = memo.map(str::to_owned);
            let mut home = HomeProjection::from_state(&state, "actual", &[projected]);
            home.pane_tabs.push(super::HomePaneTab {
                label: "agent".into(),
                base_label: "agent".into(),
                selected: true,
                pending: true,
                agent_terminal: None,
            });
            home.preview_phase = TargetPhase::Waiting;
            home.pane_error = Some("agent launch failed".into());
            for detail in [None, Some("interrupted — Ctrl-O r resumes it")] {
                home.pane_detail = detail.map(str::to_owned);
                for height in [7, 8, 10, 11, 12, 20] {
                    let rows = home_right_pane(height, 80, &home);
                    let text = strip(&rows.join("\n"));
                    assert_eq!(rows.len(), height);
                    assert!(text.contains(&format!("agent: {}", detail.unwrap_or("waiting"))));
                    assert!(text.contains("feedback: agent launch failed"));
                    assert!(text.ends_with("[Switch] preview pane"));
                    if height == 20 {
                        assert!(text.contains(if memo.is_some_and(|memo| !memo.is_empty()) {
                            "次の作業"
                        } else {
                            "n: add memo"
                        }));
                    }
                }
            }
        }
    }

    #[test]
    fn switch_memo_preserves_empty_pane_captions_and_loading_label() {
        let session = SessionId::new();
        let state = AppState::home(WorkspaceId::new(), vec![session]);
        for memo in [None, Some(""), Some("次の作業")] {
            let mut projected = projected_session(session, "session", "/work/session");
            projected.memo = memo.map(str::to_owned);
            let mut home = HomeProjection::from_state(&state, "actual", &[projected]);
            home.pane_error = Some("session unavailable".into());
            for loading in [None, Some(super::ContentLoading::Pending)] {
                home.content_loading = loading;
                for height in [7, 8, 10, 11, 12, 20] {
                    let rows = home_right_pane(height, 80, &home);
                    let text = strip(&rows.join("\n"));
                    assert_eq!(rows.len(), height);
                    assert!(text.ends_with("[Switch] preview pane"));
                    if home.content_loading.is_none() {
                        assert!(text.contains("a: agent / t: terminal / Enter: actions"));
                        assert!(text.contains("feedback: session unavailable"));
                    }
                }
            }
            home = home.with_content_loading("Opening session", 3);
            for height in [7, 8, 10, 11, 12, 20] {
                let rows = home_right_pane(height, 80, &home);
                let text = strip(&rows.join("\n"));
                assert_eq!(rows.len(), height);
                assert!(text.contains("Opening session"));
                assert!(text.ends_with("[Switch] preview pane"));
                if height == 20 {
                    assert!(text.contains(if memo.is_some_and(|memo| !memo.is_empty()) {
                        "次の作業"
                    } else {
                        "n: add memo"
                    }));
                }
            }
        }
    }

    #[test]
    fn home_terminal_scroll_offset_matches_the_viewport_window() {
        let workspace_id = WorkspaceId::new();
        let session = SessionId::new();
        let rows = (0..20).map(|row| format!("row {row}")).collect::<Vec<_>>();

        let target = Target::Session(session);
        let terminal = terminal_ref(workspace_id, session);
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let op = OperationId::new();
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation: op,
                target,
                kind: PaneKind::Terminal,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Succeeded {
                operation: op,
                terminal: terminal.clone(),
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Live(terminal))),
        );
        let mut state = AppState::home(workspace_id, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let _ = update(&mut state, AppEvent::LivePaneAvailability(true));
        let home = HomeProjection::from_state(
            &state,
            "actual",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_pane(&pane)
        .with_terminal_view(Some(TerminalViewProjection {
            total_rows: rows.len(),
            rows,
            row_offset: 0,
            scroll: 2,
            feedback: None,
        }));
        let controller = render_home(24, 80, &home);

        let output_rows = |frame: &[String]| {
            frame
                .iter()
                .filter_map(|line| {
                    strip(line)
                        .split_once('│')
                        .map(|(_, right)| right.trim_end().to_owned())
                })
                .filter(|line| line.starts_with("row "))
                .collect::<Vec<_>>()
        };
        assert_ne!(output_rows(&controller), [] as [String; 0]);
        // A two-row scrollback offset keeps the live tail hidden.
        assert!(!output_rows(&controller).iter().any(|line| line == "row 19"));
    }

    #[test]
    fn home_without_terminal_view_keeps_the_pane_strip() {
        let workspace_id = WorkspaceId::new();
        let session = SessionId::new();
        let target = Target::Session(session);
        let operation = OperationId::new();
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::Request {
                operation,
                target,
                kind: PaneKind::Agent,
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Pending(operation))),
        );
        let mut state = AppState::home(workspace_id, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let home = HomeProjection::from_state(
            &state,
            "work",
            &[projected_session(session, "session", "/work/session")],
        )
        .with_pane(&pane);
        let baseline = render_home(30, 100, &home);

        // Attaching an absent terminal view leaves the agent tab strip untouched.
        let with_none = home.with_terminal_view(None);
        assert_eq!(render_home(30, 100, &with_none), baseline);
        assert!(
            strip(&baseline.join("\n")).contains("agent:"),
            "the pane strip stays without a live terminal view"
        );
    }

    #[test]
    fn waiting_daemon_sweep_advances_every_five_frames() {
        let rendered = super::mascot_metrics(None, 0).concat();
        let first = strip(&rendered);
        let held_rendered = super::mascot_metrics(None, 4).concat();
        let advanced_rendered = super::mascot_metrics(None, 5).concat();

        assert!(rendered.contains("\u{1b}[1;37mw\u{1b}[0m"));
        assert!(rendered.contains("\u{1b}[2;37ma\u{1b}[0m"));
        assert_eq!(rendered, held_rendered);
        assert_ne!(rendered, advanced_rendered);
        assert_eq!(first, strip(&advanced_rendered));
    }

    #[test]
    fn load_style_escalates_colour_at_the_busy_and_hot_thresholds() {
        // Below `busy` the metric stays calm: an explicit dim white so it does not
        // inherit the pink mascot foreground.
        assert_eq!(
            load_style(2_999, 3_000, 12_000),
            Style::new().fg(Color::White).dim()
        );
        // At (and above) `busy` but below `hot` it warns in yellow.
        assert_eq!(load_style(3_000, 3_000, 12_000), Role::Warning.style());
        assert_eq!(load_style(11_999, 3_000, 12_000), Role::Warning.style());
        // At (and above) `hot` it turns red.
        assert_eq!(load_style(12_000, 3_000, 12_000), Role::Danger.style());
    }

    #[test]
    fn format_memory_switches_from_mebibytes_to_gibibytes() {
        // Below one gibibyte the footprint reads in whole mebibytes.
        assert_eq!(format_memory(45 * MEBIBYTE), "45MiB");
        // At a whole gibibyte the tenths digit is zero.
        assert_eq!(format_memory(2 * GIBIBYTE), "2.0GiB");
        assert_eq!(format_memory(2 * GIBIBYTE - 1), "1.9GiB");
        // A fractional gibibyte renders a single tenths digit.
        assert_eq!(format_memory(GIBIBYTE + 5 * 107_374_183), "1.5GiB");
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One projection fixture keeps tab, notice, and removal state consistent.
    fn production_projection_contract_covers_tabs_notices_removal_and_accessors() {
        use usagi_core::domain::agent::CallerRef;
        use usagi_core::domain::id::{AgentId, UserDecisionId};
        use usagi_core::domain::user_decision::{
            UserDecision, UserDecisionOwner, UserDecisionStatus,
        };

        let mut view = workspace();
        assert_eq!(view.name(), "actual");
        assert_eq!(view.path(), std::path::Path::new("/tmp/actual"));
        let replacement = vec![session("only", None, SessionOrigin::Human)];
        view.replace_sessions_with_runtime_ids(replacement.clone(), vec![SessionId::new()]);
        assert_eq!(view.sessions(), replacement);

        let mut one = session("one", None, SessionOrigin::Human);
        one.prs.push(PrLink::new(1, "https://example.test/pull/1"));
        assert_eq!(
            ProjectedSession::from_record(SessionId::new(), &one).pr_count,
            1
        );
        one.prs.push(PrLink::new(2, "https://example.test/pull/2"));
        assert_eq!(
            ProjectedSession::from_record(SessionId::new(), &one).pr_count,
            2
        );
        one.prs[0].state = PrState::Dismissed;
        assert_eq!(
            ProjectedSession::from_record(SessionId::new(), &one).pr_count,
            1
        );

        let target = Target::Root(WorkspaceId::new());
        let operation = OperationId::new();
        let pending = crate::usecase::application::pane::PendingPane {
            operation,
            target,
            kind: PaneKind::Terminal,
        };
        for kind in [PaneKind::Terminal, PaneKind::Agent, PaneKind::Diff] {
            let mut item = pending;
            item.kind = kind;
            let tab = PaneTab::Pending(item);
            assert_ne!(pane_tab_label(&tab), "");
            let ready = PaneTab::Ready(item);
            assert_ne!(pane_tab_label(&ready), "");
            assert!(pane_tab_selected(
                &ready,
                &PaneSelection::Tab(TabSelection::Ready(operation))
            ));
        }
        let terminal = TerminalRef {
            workspace_id: WorkspaceId::new(),
            worktree_id: WorktreeId::new(),
            session_id: None,
            terminal_id: TerminalId::new(),
            daemon_generation: DaemonGeneration::new(),
        };
        for kind in [PaneKind::Terminal, PaneKind::Agent, PaneKind::Diff] {
            assert_ne!(
                pane_tab_label(&PaneTab::Live(
                    crate::usecase::application::pane::LivePane {
                        terminal: terminal.clone(),
                        kind,
                    }
                )),
                ""
            );
        }

        for phase in [
            TargetPhase::Absent,
            TargetPhase::Ready,
            TargetPhase::Running,
            TargetPhase::Waiting,
            TargetPhase::Done,
        ] {
            assert_ne!(phase_label(phase), "");
        }
        for feedback in [
            Feedback::Progress(SafeMessage::new("working")),
            Feedback::OperationError(SafeError {
                message: SafeMessage::new("operation failed"),
                error_id: "err-operation".to_owned(),
            }),
            Feedback::TerminalError(SafeError {
                message: SafeMessage::new("terminal failed"),
                error_id: "err-terminal".to_owned(),
            }),
            Feedback::Disconnected,
            Feedback::Reconnected,
            Feedback::ResyncRequired,
        ] {
            assert_ne!(feedback_label(Some(&feedback)), "");
        }

        let workspace_id = WorkspaceId::new();
        let decision_id = UserDecisionId::new();
        let decision = UserDecision {
            decision_id,
            owner: UserDecisionOwner {
                workspace_id,
                session_id: None,
                caller: CallerRef {
                    session_id: None,
                    agent_id: AgentId::new(),
                },
                run_id: OperationId::new(),
            },
            title: "Deploy?".into(),
            prompt: "Proceed?".into(),
            options: Vec::new(),
            allow_freeform: true,
            allow_comment: false,
            require_confirmation: false,
            recommendation: None,
            selection_limits: None,
            selection_mode: usagi_core::domain::user_decision::UserDecisionSelectionMode::Single,
            context: Vec::new(),
            expires_at: None,
            idempotency_key: None,
            status: UserDecisionStatus::Pending,
            answer: None,
            created_at: now(),
            resolved_at: None,
        };
        let mut state = AppState::home(workspace_id, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace: workspace_id,
                decisions: vec![decision],
            }),
        );
        let home = HomeProjection::from_state(&state, "actual", &[]);
        let frame = super::render_home(20, 80, &home).join("\n");
        assert!(strip(&frame).contains("Deploy?"));

        let session_id = SessionId::new();
        let mut removing = projected_session(session_id, "removing", "/tmp/removing");
        removing.removing = true;
        let mut state = AppState::home(workspace_id, vec![session_id]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let home = HomeProjection::from_state(&state, "actual", &[removing]);
        assert!(strip(&super::render_home(20, 80, &home).join("\n")).contains("removing"));
    }

    #[test]
    fn workspace_runtime_identity_boundaries_reject_unpaired_or_duplicate_ids() {
        let record = WorkspaceRecord::new("actual", "/tmp/actual");
        let sessions = vec![
            session("one", None, SessionOrigin::Human),
            session("two", None, SessionOrigin::Human),
        ];
        let state = WorkspaceState {
            sessions: sessions.clone(),
            ..WorkspaceState::default()
        };
        let first = SessionId::new();
        let second = SessionId::new();

        assert!(
            std::panic::catch_unwind(|| {
                Workspace::with_runtime_ids(record.clone(), state.clone(), vec![first])
            })
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(|| {
                Workspace::with_runtime_ids(record.clone(), state.clone(), vec![first, first])
            })
            .is_err()
        );

        let mut view = Workspace::with_runtime_ids(record, state, vec![first, second]);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                view.replace_sessions_with_runtime_ids(sessions.clone(), vec![first]);
            }))
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                view.replace_sessions_with_runtime_ids(sessions, vec![first, first]);
            }))
            .is_err()
        );
    }

    /// #510: an interrupted history tab is labelled and explained only from the
    /// closed provider/reason vocabulary, and its body replaces the phase line.
    #[test]
    #[allow(clippy::too_many_lines)] // Label, selection, and every body variant.
    fn interrupted_history_tabs_render_safe_labels_and_a_resume_hint() {
        use crate::usecase::application::interrupted_tab::InterruptedTab;
        use crate::usecase::application::pane::{InterruptedPane, PaneEvent, PaneState, reduce};
        use usagi_core::domain::agent::{
            AgentResumeTarget, ProviderKind, ProviderResumePhase, ProviderResumeReason,
        };
        use usagi_core::domain::id::{AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId};

        let workspace = WorkspaceId::new();
        let target = Target::Root(workspace);
        let terminal = TerminalRef {
            workspace_id: workspace,
            worktree_id: WorktreeId::new(),
            session_id: None,
            terminal_id: TerminalId::new(),
            daemon_generation: DaemonGeneration::new(),
        };
        let continuation = AgentContinuationRef::new();
        let resumable = InterruptedTab {
            continuation,
            session_id: None,
            last_terminal: terminal.clone(),
            provider: Some(ProviderKind::Claude),
            last_known_phase: Some(ProviderResumePhase::Interrupted),
            reason: ProviderResumeReason::ExplicitResumeAvailable,
            target: Some(AgentResumeTarget {
                continuation,
                source: AgentResumeSourceId::new(),
                workspace_id: workspace,
                session_id: None,
                worktree_id: terminal.worktree_id,
                runtime_id: AgentRuntimeId::new(),
                adapter_revision: 3,
            }),
        };
        let unresumable = InterruptedTab {
            continuation: AgentContinuationRef::new(),
            provider: None,
            reason: ProviderResumeReason::ProviderMetadataUnavailable,
            target: None,
            ..resumable.clone()
        };

        assert_eq!(
            pane_tab_label(&PaneTab::Interrupted(InterruptedPane {
                tab: resumable.clone(),
                resuming: None,
            })),
            "Claude (interrupted)"
        );
        assert_eq!(
            pane_tab_label(&PaneTab::Interrupted(InterruptedPane {
                tab: resumable.clone(),
                resuming: Some(OperationId::new()),
            })),
            "Claude (resuming)"
        );
        // A lineage that kept no provider metadata stays neutral.
        assert_eq!(
            pane_tab_label(&PaneTab::Interrupted(InterruptedPane {
                tab: unresumable.clone(),
                resuming: None,
            })),
            "Agent (interrupted)"
        );
        assert!(pane_tab_selected(
            &PaneTab::Interrupted(InterruptedPane {
                tab: resumable.clone(),
                resuming: None,
            }),
            &PaneSelection::Tab(TabSelection::Interrupted(continuation)),
        ));
        assert!(!pane_tab_selected(
            &PaneTab::Interrupted(InterruptedPane {
                tab: resumable.clone(),
                resuming: None,
            }),
            &PaneSelection::Target(target),
        ));

        // The selected tab's body states the explicit action; the unresumable
        // one states only its safe reason.
        let mut pane = PaneState::new(PaneSelection::Target(target));
        let _ = reduce(
            &mut pane,
            PaneEvent::RestoreInterrupted {
                tabs: vec![resumable.clone(), unresumable.clone()],
            },
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Interrupted(continuation))),
        );
        // Render on the Closeup surface, where the tab strip lives.
        let session = SessionId::new();
        let mut state = AppState::home(workspace, vec![session]);
        let _ = update(&mut state, AppEvent::Key(AppKey::Down));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter));
        let sessions = [projected_session(session, "session", "/work/session")];
        let home = HomeProjection::from_state(&state, "repo", &sessions).with_pane(&pane);
        let detail = home.pane_detail.clone().unwrap();
        assert!(detail.contains("Ctrl-O r"), "{detail}");
        let frame = render_home(24, 160, &home).join("\n");
        assert!(frame.contains("Claude (interrupted)"), "{frame}");
        assert!(frame.contains("Ctrl-O r"), "{frame}");
        assert!(
            !frame.contains(&resumable.continuation.as_str()),
            "a raw lineage identifier must never reach the frame"
        );

        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Interrupted(
                unresumable.continuation,
            ))),
        );
        let detail = HomeProjection::from_state(&state, "repo", &sessions)
            .with_pane(&pane)
            .pane_detail
            .unwrap();
        assert_eq!(detail, unresumable.safe_detail());

        // While the resume is in flight the body says so.
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::Interrupted(continuation))),
        );
        let _ = reduce(
            &mut pane,
            PaneEvent::ResumeStarted {
                continuation,
                operation: OperationId::new(),
            },
        );
        let detail = HomeProjection::from_state(&state, "repo", &sessions)
            .with_pane(&pane)
            .pane_detail
            .unwrap();
        assert!(detail.contains("resuming"), "{detail}");
    }

    #[test]
    fn rootless_sidebar_handles_rows_that_do_not_fit_and_stale_root_projection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let state = AppState::home(workspace, vec![session]);
        let sessions = [projected_session(session, "session", "/work/session")];
        let home = HomeProjection::from_state(&state, "repo", &sessions);

        // One content line cannot fit the first three-line session row; the footer
        // still occupies the final line without partial-row rendering.
        let pane = home_left_pane(2, LEFT_WIDTH, &home, now());
        assert_eq!(pane.len(), 2);
        assert!(!pane.iter().any(|line| strip(line).contains("session")));

        let rows = home.rows();
        assert_eq!(home_viewport_start(LEFT_WIDTH, &home, &rows, 1, 1), 1);

        // Root is no longer a row, but a stale synthetic projection stays total
        // and cannot reveal a hidden `main` action.
        let stale_lines = home_row_lines_at(
            LEFT_WIDTH,
            &home,
            Selection::Target(Target::Root(workspace)),
            SidebarDiffColumns::default(),
            PR_RESERVE_WIDTH,
            now(),
        );
        assert_eq!(stale_lines.len(), 1);
        assert!(!strip(&stale_lines[0]).contains("main"));
    }

    // End-to-end Home rendering test covering restore modal states and interrupted terminal screen history on one workspace fixture.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn home_renders_restore_plan_modal_and_interrupted_terminal_screen_history() {
        use crate::usecase::application::controller::{AppEvent, BackendEvent, update};
        use crate::usecase::application::interrupted_tab::{
            InterruptedScreenHistory, InterruptedTerminalTab,
        };
        use crate::usecase::application::pane::{PaneEvent, PaneSelection, PaneState, reduce};
        use chrono::{TimeZone, Utc};
        use usagi_core::domain::id::{
            AgentContinuationRef, DaemonGeneration, OperationId, TerminalContinuationRef,
            TerminalId, TerminalRef, TerminalResumeSourceId, WorktreeId,
        };
        use usagi_core::domain::restore_plan::{
            RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
            WorkspaceRestorePlan,
        };
        use usagi_core::domain::terminal_launch::{
            ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
        };

        fn extract_restore_op(
            effect: &crate::usecase::application::controller::Effect,
        ) -> Option<(RestoreContinuationRef, OperationId)> {
            match effect {
                crate::usecase::application::controller::Effect::ExecuteRestoreItem {
                    continuation,
                    operation_id,
                    ..
                } => Some((*continuation, *operation_id)),
                _ => None,
            }
        }

        let workspace = WorkspaceId::new();
        let sess_id = SessionId::new();
        let wt = WorktreeId::new();
        let mut state = AppState::home(workspace, vec![sess_id]);
        let rec = session("feat-restore", None, SessionOrigin::Human);
        let sessions = vec![ProjectedSession::from_record(sess_id, &rec)];

        // Open RestorePlan via Overview command and populate with all row kinds + statuses.
        let _ = update(&mut state, AppEvent::Key(AppKey::Char(':')));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("restore".to_owned())),
        );
        let term_root = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: None,
            worktree_id: wt,
        };
        let term_sess = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: Some(sess_id),
            worktree_id: wt,
        };
        let cont_agent_0 = AgentContinuationRef::new();
        let cont_term = TerminalContinuationRef::new();
        let cont_term_fail = TerminalContinuationRef::new();
        let resume_target = TerminalResumeTarget {
            workspace_id: workspace,
            session_id: Some(sess_id),
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: cont_term,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: term_sess.clone(),
        };
        let resume_target_fail = TerminalResumeTarget {
            continuation: cont_term_fail,
            source_id: TerminalResumeSourceId::new(),
            ..resume_target.clone()
        };
        let agent_target = usagi_core::domain::agent::AgentResumeTarget {
            workspace_id: workspace,
            session_id: None,
            worktree_id: wt,
            continuation: cont_agent_0,
            source: usagi_core::domain::id::AgentResumeSourceId::new(),
            runtime_id: usagi_core::domain::id::AgentRuntimeId::new(),
            adapter_revision: 1,
        };
        let plan = WorkspaceRestorePlan {
            workspace_id: workspace,
            items: vec![
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id: workspace,
                    session_id: None,
                    continuation: RestoreContinuationRef::Agent(cont_agent_0),
                    source_terminal: term_root.clone(),
                    label: "claude".to_owned(),
                    resumable: true,
                    reason: Some("ready".to_owned()),
                    target: Some(RestoreResumeTarget::Agent(agent_target)),
                    screen_checkpoint: Some(
                        ScreenCheckpointRef::new("a".repeat(64), 1, Utc::now()).unwrap(),
                    ),
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: Some(sess_id),
                    continuation: RestoreContinuationRef::Terminal(cont_term),
                    source_terminal: term_sess.clone(),
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: None,
                    target: Some(RestoreResumeTarget::Terminal(resume_target.clone())),
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: workspace,
                    session_id: Some(SessionId::new()),
                    continuation: RestoreContinuationRef::Terminal(cont_term_fail),
                    source_terminal: term_sess.clone(),
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: Some("will fail".to_owned()),
                    target: Some(RestoreResumeTarget::Terminal(resume_target_fail)),
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id: workspace,
                    session_id: Some(sess_id),
                    continuation: RestoreContinuationRef::Agent(AgentContinuationRef::new()),
                    source_terminal: term_root,
                    label: "codex".to_owned(),
                    resumable: false,
                    reason: Some("gone".to_owned()),
                    target: None,
                    screen_checkpoint: None,
                },
            ],
        };
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RestorePlanLoaded { workspace, plan }),
        );
        // Dispatch all 3 resumable items -> item 0 stays InFlight, item 1 Succeeded, item 2 Failed.
        let dispatched = update(&mut state, AppEvent::Key(AppKey::Enter));
        assert_eq!(
            extract_restore_op(
                &crate::usecase::application::controller::Effect::RefreshSessions { workspace }
            ),
            None
        );
        let dispatched_ops: Vec<_> = dispatched.iter().filter_map(extract_restore_op).collect();
        assert_eq!(dispatched_ops.len(), 3);
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RestoreItemCompleted {
                workspace,
                continuation: dispatched_ops[1].0,
                operation_id: dispatched_ops[1].1,
                result: Ok(()),
            }),
        );
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::RestoreItemCompleted {
                workspace,
                continuation: dispatched_ops[2].0,
                operation_id: dispatched_ops[2].1,
                result: Err("denied".to_owned()),
            }),
        );
        let home_modal = HomeProjection::from_state(&state, "repo", &sessions);
        let rendered_modal = render_home_at(24, 100, &home_modal, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered_modal.contains("Restore workspace"));
        assert!(rendered_modal.contains("feat-restore"));

        // Close overlay and render InterruptedTerminal tab (resumable, unresumable, resuming)
        // with and without read-only InterruptedScreenHistory.
        let _ = update(&mut state, AppEvent::Key(AppKey::Escape));
        let _ = update(&mut state, AppEvent::Key(AppKey::Enter)); // Closeup
        let mut pane = PaneState::new(PaneSelection::Target(Target::Session(sess_id)));
        let tab_ok = InterruptedTerminalTab {
            session_id: Some(sess_id),
            continuation: cont_term,
            last_terminal: term_sess.clone(),
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            target: Some(resume_target),
            reason: None,
        };
        let cont_no = TerminalContinuationRef::new();
        let tab_no = InterruptedTerminalTab {
            session_id: Some(sess_id),
            continuation: cont_no,
            last_terminal: term_sess,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            target: None,
            reason: Some("unresumable shell".to_owned()),
        };
        let _ = reduce(
            &mut pane,
            PaneEvent::RestoreInterruptedTerminals {
                tabs: vec![tab_ok, tab_no],
            },
        );
        // 1) Resumable interrupted terminal WITHOUT history.
        let proj_no_hist = HomeProjection::from_state(&state, "repo", &sessions).with_pane(&pane);
        let out_no_hist = render_home_at(24, 100, &proj_no_hist, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_no_hist.contains("Terminal (interrupted)"));
        assert!(out_no_hist.contains("Ctrl-O r opens a replacement shell"));

        // 2) Resumable interrupted terminal WITH read-only persisted screen history
        // (both with pane_detail and with pane_detail = None fallback).
        let history = InterruptedScreenHistory {
            observed_at: Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap(),
            rows: vec!["PRIOR-LINE-1".to_owned(), "PRIOR-LINE-2".to_owned()],
        };
        let proj_hist = HomeProjection::from_state(&state, "repo", &sessions)
            .with_pane(&pane)
            .with_interrupted_history(Some(history.clone()));
        let out_hist = render_home_at(24, 100, &proj_hist, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_hist.contains("[History · last observed 2026-12-02 12:00:00 UTC · not live]"));
        assert!(out_hist.contains("PRIOR-LINE-1"));

        let mut proj_hist_no_detail = HomeProjection::from_state(&state, "repo", &sessions)
            .with_pane(&pane)
            .with_interrupted_history(Some(history));
        proj_hist_no_detail.pane_detail = None;
        proj_hist_no_detail.pane_error = Some("resume refused by daemon".to_owned());
        let out_hist_no_detail = render_home_at(24, 100, &proj_hist_no_detail, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_hist_no_detail.contains("agent:"));
        assert!(out_hist_no_detail.contains("error: resume refused by daemon"));

        // 3) Resuming interrupted terminal tab.
        let _ = reduce(
            &mut pane,
            PaneEvent::TerminalResumeStarted {
                continuation: cont_term,
                operation: OperationId::new(),
            },
        );
        let proj_resuming = HomeProjection::from_state(&state, "repo", &sessions).with_pane(&pane);
        let out_resuming = render_home_at(24, 100, &proj_resuming, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_resuming.contains("Terminal (resuming)"));
        assert!(out_resuming.contains("reopening replacement shell"));

        // 4) Unresumable interrupted terminal tab.
        let _ = reduce(
            &mut pane,
            PaneEvent::Select(PaneSelection::Tab(TabSelection::InterruptedTerminal(
                cont_no,
            ))),
        );
        let proj_unresumable =
            HomeProjection::from_state(&state, "repo", &sessions).with_pane(&pane);
        let out_unresumable = render_home_at(24, 100, &proj_unresumable, now())
            .into_iter()
            .map(|l| strip(&l))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(out_unresumable.contains("unresumable shell"));
    }

    #[test]
    fn keep_alive_badge_renders_in_organization_label_and_sidebar() {
        let workspace = WorkspaceId::new();
        let id = SessionId::new();
        let mut session = projected_session(id, "alpha", "/work/alpha");
        assert_eq!(super::organization_label(&session), "alpha");
        let literal_plain = super::paint_organization_label(&session, "★ ∞ alpha", Style::new());
        assert_eq!(literal_plain, "★ ∞ alpha");

        session.keep_alive = true;
        let label = super::organization_label(&session);
        assert_eq!(label, "∞ alpha");
        let painted = super::paint_organization_label(&session, &label, Style::new());
        assert_eq!(strip(&painted), "∞ alpha");
        assert_ne!(painted, "∞ alpha");

        session.favorite = true;
        session.organization_depth = 1;
        let nested = super::organization_label(&session);
        assert_eq!(nested, "└─ ★ ∞ alpha");
        let painted_nested = super::paint_organization_label(&session, &nested, Style::new());
        assert_eq!(strip(&painted_nested), "└─ ★ ∞ alpha");
        assert_ne!(painted_nested, "└─ ★ ∞ alpha");

        let mut state = AppState::home(workspace, vec![id]);
        let _ = crate::usecase::application::controller::update(
            &mut state,
            crate::usecase::application::controller::AppEvent::Backend(
                crate::usecase::application::controller::BackendEvent::SessionKeepAlives(
                    BTreeSet::from([id]),
                ),
            ),
        );
        let projection = HomeProjection::from_state(&state, "repo", &[session]);
        let rendered = render_home_at(24, 100, &projection, now())
            .into_iter()
            .map(|line| strip(&line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("∞ alpha"), "{rendered}");
    }

    #[test]
    fn set_root_agent_phase_bumps_material_revision_only_on_change() {
        let record = usagi_core::domain::workspace::Workspace::new("repo", "/work");
        let mut view = Workspace::with_runtime_ids(record, WorkspaceState::default(), Vec::new());
        assert_eq!(view.root_agent_phase(), None);
        let initial = view.material_revision();

        view.set_root_agent_phase(None);
        assert_eq!(view.material_revision(), initial);

        view.set_root_agent_phase(Some(AgentPhase::Waiting));
        assert_eq!(view.root_agent_phase(), Some(AgentPhase::Waiting));
        let after_waiting = view.material_revision();
        assert!(after_waiting > initial);

        view.set_root_agent_phase(Some(AgentPhase::Waiting));
        assert_eq!(view.material_revision(), after_waiting);

        view.set_root_agent_phase(Some(AgentPhase::Running));
        assert_eq!(view.root_agent_phase(), Some(AgentPhase::Running));
        assert!(view.material_revision() > after_waiting);
    }

    #[test]
    fn create_session_input_handles_multibyte_caret_hint_and_pr_branch_hiding() {
        let empty = CreateDraft {
            name: String::new(),
            branch: Some("main".into()),
            error: None,
        };
        let empty_lines =
            strip(&super::create_session_input_lines(40, &empty, Some("worker")).join("\n"));
        assert!(empty_lines.contains("pr#<N>, issue#<N>"));
        assert!(empty_lines.contains("base: main"));
        assert!(empty_lines.contains("role: worker"));

        let japanese = CreateDraft {
            name: "日本語タスク".into(),
            branch: Some("main".into()),
            error: None,
        };
        let jp_lines = strip(&super::create_session_input_lines(40, &japanese, None).join("\n"));
        assert!(jp_lines.contains("日本語タスク"));
        assert!(jp_lines.contains("base: main"));

        let pr = CreateDraft {
            name: "PR#42".into(),
            branch: Some("main".into()),
            error: None,
        };
        let pr_lines =
            strip(&super::create_session_input_lines(40, &pr, Some("reviewer")).join("\n"));
        assert!(!pr_lines.contains("base: main"));
        assert!(pr_lines.contains("role: reviewer"));

        let issue = CreateDraft {
            name: "issue#12".into(),
            branch: Some("main".into()),
            error: None,
        };
        let issue_lines = strip(&super::create_session_input_lines(40, &issue, None).join("\n"));
        assert!(issue_lines.contains("base: main"));
    }

    #[test]
    fn leader_badge_only_repaints_the_mode_label() {
        use crate::presentation::frame::{Frame, FrameRenderer};

        let state = AppState::home(WorkspaceId::new(), Vec::new());
        let mut home = HomeProjection::from_state(&state, "work", &[]);
        for (mode, label) in [
            (HomeMode::Switch, "[switch]"),
            (HomeMode::Closeup, "[closeup]"),
        ] {
            home.mode = mode;
            let mut renderer = FrameRenderer::new();
            for (index, pending) in [false, true, false].into_iter().enumerate() {
                home.leader_pending = pending;
                let rows = render_home_at(24, 100, &home, now());
                let footer = strip(rows.last().unwrap());
                assert!(footer.starts_with(if pending { "Ctrl-O …" } else { label }));
                let diff = renderer.render(Frame::from_lines(100, 24, &rows));
                if index > 0 {
                    assert!(!diff.clear_surface);
                    assert_eq!(diff.spans.len(), 1);
                    for span in diff.spans {
                        assert_eq!(span.row, 23);
                        assert!(
                            span.column + display_width(&span.text) <= display_width(label),
                            "{label} {span:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn home_header_compacts_reply_action_and_footer_shows_leader_pending_badge() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::Decisions {
                workspace,
                decisions: vec![pending_confirm_decision(workspace)],
            }),
        );
        let mut home =
            HomeProjection::from_state(&state, "very-long-workspace-name-for-narrow", &[]);
        home.leader_pending = true;

        // Wide enough for full Reply needed (1) and Ctrl-O … badge.
        let wide = strip(&render_home_at(24, 100, &home, now()).join("\n"));
        assert!(wide.contains("Reply needed (1)"), "{wide}");
        assert!(wide.contains("Ctrl-O …"), "{wide}");

        // Narrow widths trigger compact "Reply (1)" and "!1" header variants without dropping the badge.
        let medium = strip(&home_header_layout(32, &home).line);
        assert!(medium.contains("Reply (1)"), "{medium}");
        let narrow = home_header_layout(18, &home);
        assert!(
            strip(&narrow.line).contains("!1"),
            "{}",
            strip(&narrow.line)
        );
        assert!(
            (0..18).any(|column| narrow.action_at(column) == Some(HomeHeaderAction::Decisions))
        );

        // Ultra-narrow width triggers tight leader_pending footer clip.
        let tiny_footer = strip(&render_home_at(24, 10, &home, now()).last().unwrap().clone());
        assert!(display_width(&tiny_footer) <= 10);
    }
}
