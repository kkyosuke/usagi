//! TUI の起動画面を選び、対応する画面 runner へ委譲する application 境界。
//!
//! CLI 面は TUI クレートへ依存できないため、CLI が要求した画面への変換は合成ルートが
//! 行う。このモジュールは変換後の [`EntryScreen`] を受け取り、画面の具体的な描画・入力
//! 処理を [`ScreenRunner`] へ委譲する。これにより画面遷移の判断を端末 IO から分離する。

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use usagi_core::domain::agent::ProviderResumeProjection;
use usagi_core::domain::id::{SessionId, WorkspaceId};
use usagi_core::domain::session_lifecycle::SessionLifecycleProjection;
use usagi_core::domain::workspace::Workspace;
use usagi_core::domain::workspace_state::WorkspaceState;

/// Whether daemon-issued session identities form a complete, one-to-one row
/// mapping.
#[must_use]
pub fn runtime_identities_are_valid(session_count: usize, session_ids: &[SessionId]) -> bool {
    session_count == session_ids.len()
        && session_ids.iter().copied().collect::<BTreeSet<_>>().len() == session_ids.len()
}

/// Runtime Agent/terminal launch and stream boundaries.
pub mod agent_runtime_ports;
/// Agent tab の表示 intent を daemon inventory と照合する純粋 reducer と永続化 port。
pub mod agent_tab_intent;
/// Home の application controller。端末や daemon wire 型に依存しない reducer と
/// fake backend seam を提供する。
pub mod controller;
/// controller の [`controller::Effect`] を daemon-owned ポート群へ実行する本番
/// executor。effect → 実行 → `AppEvent` 還流の単方向ループを閉じる。
pub mod daemon_backend;
/// Daemon metrics を診断表示へ畳む純粋な TUI-local health projection。
pub mod daemon_health;
/// Config と Home が共有する複数行 environment source editor。
pub mod environment_source;
/// interrupted Agent runtime を tab へ投影し、tab 単位の明示 resume を検証する
/// 純粋 reducer（#510）。
pub mod interrupted_tab;
/// Human Memory search contracts.
pub mod knowledge_search;
/// Daemon metrics / Git observation ports and application-owned polling flow.
pub mod metrics;
/// Single-flight cadence policy shared by background observation lanes.
pub mod observation_lane;
/// Closeup の terminal / Agent tab と placeholder を扱う純粋 reducer。
pub mod pane;
/// Daemon-backed PR projection and browser effect ports.
pub mod pr;
/// IO-free runtime boundaries used by the controller composition.
pub mod runtime_ports;
/// Pure projection of observed role catalogs and repository refs into
/// create-session choices.
pub mod session_catalog;
/// Prompt snippet catalog port for the human TUI.
pub mod snippets;
/// Pure http(s) URL detection and validation over the ANSI-free terminal grid.
pub mod terminal_link;
/// Rendering wrapper over the shared core VT parser, projecting the screen into
/// styled/selection/cursor rows for the pane.
pub mod terminal_screen;
/// Pure selection and text extraction for daemon-owned terminal output.
pub mod terminal_selection;
/// Polling coordinator mirroring one daemon-owned terminal into a screen grid.
pub mod terminal_session;
/// Unified human search contracts.
pub mod unified_search;

/// Workspace 画面の描画に必要な、workspace identity と永続化済み state の組。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    /// 開く workspace。
    pub workspace: Workspace,
    /// workspace 配下のセッション状態。
    pub state: WorkspaceState,
    /// Daemon-authoritative identity used by the Home controller.  The display
    /// [`Workspace`] remains a registry projection and is never used as an IPC
    /// target.
    pub workspace_id: WorkspaceId,
    /// Session identities in the same order as the display state projection.
    pub session_ids: Vec<SessionId>,
    /// ID-free provider resume state keyed by stable daemon session identity.
    pub agent_resumes: BTreeMap<SessionId, ProviderResumeProjection>,
    /// Per-session lifecycle projection keyed by stable daemon session identity,
    /// so the initial Home sidebar shows `Failed` rows and gates their actions.
    pub session_lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
    /// Sessions pinned against automatic idle sleep / terminal idle close.
    pub session_keep_alives: BTreeSet<SessionId>,
    /// Per-session role and daemon agent-phase projections keyed by session ID.
    pub session_roles: BTreeMap<SessionId, controller::SessionRoleProjection>,
    /// Live root Director agent phase observed in the daemon snapshot.
    pub root_agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
    /// Workspace-configured provider models available for manual Agent launch.
    pub configured_agent_models: crate::usecase::agent_command::ConfiguredAgentModels,
}

impl WorkspaceSnapshot {
    /// Build a snapshot whose identities came from the daemon lifecycle
    /// snapshot.  No name/path-to-ID inference is performed by the TUI.
    ///
    /// # Panics
    ///
    /// Panics when the daemon session records and identities are not aligned or
    /// an identity occurs more than once.
    #[must_use]
    pub fn with_runtime_ids(
        workspace: Workspace,
        state: WorkspaceState,
        workspace_id: WorkspaceId,
        session_ids: Vec<SessionId>,
    ) -> Self {
        assert!(
            runtime_identities_are_valid(state.sessions.len(), &session_ids),
            "daemon session records and identities must be aligned and unique"
        );
        Self {
            workspace,
            state,
            workspace_id,
            session_ids,
            agent_resumes: BTreeMap::new(),
            session_lifecycles: BTreeMap::new(),
            session_keep_alives: BTreeSet::new(),
            session_roles: BTreeMap::new(),
            root_agent_phase: None,
            configured_agent_models: crate::usecase::agent_command::ConfiguredAgentModels::default(
            ),
        }
    }

    /// Build a daemon-authoritative snapshot including the safe provider resume
    /// projection and per-session lifecycle used by the Home sidebar.
    ///
    /// # Panics
    ///
    /// Panics when the daemon session records and identities are not aligned or
    /// an identity occurs more than once.
    #[must_use]
    pub fn with_runtime_projection(
        workspace: Workspace,
        state: WorkspaceState,
        workspace_id: WorkspaceId,
        session_ids: Vec<SessionId>,
        agent_resumes: BTreeMap<SessionId, ProviderResumeProjection>,
        session_lifecycles: BTreeMap<SessionId, SessionLifecycleProjection>,
    ) -> Self {
        assert!(
            runtime_identities_are_valid(state.sessions.len(), &session_ids),
            "daemon session records and identities must be aligned and unique"
        );
        Self {
            workspace,
            state,
            workspace_id,
            session_ids,
            agent_resumes,
            session_lifecycles,
            session_keep_alives: BTreeSet::new(),
            session_roles: BTreeMap::new(),
            root_agent_phase: None,
            configured_agent_models: crate::usecase::agent_command::ConfiguredAgentModels::default(
            ),
        }
    }

    /// Attach the initial keep-alive session set observed in the daemon snapshot.
    #[must_use]
    pub fn with_session_keep_alives(mut self, session_keep_alives: BTreeSet<SessionId>) -> Self {
        self.session_keep_alives = session_keep_alives;
        self
    }

    /// Attach initial per-session role and daemon agent-phase projections.
    #[must_use]
    pub fn with_session_roles(
        mut self,
        session_roles: BTreeMap<SessionId, controller::SessionRoleProjection>,
    ) -> Self {
        self.session_roles = session_roles;
        self
    }

    /// Attach the live root Director agent phase observed in the daemon snapshot.
    #[must_use]
    pub fn with_root_agent_phase(
        mut self,
        root_agent_phase: Option<usagi_core::domain::session_lifecycle::AgentPhase>,
    ) -> Self {
        self.root_agent_phase = root_agent_phase;
        self
    }

    /// Attach workspace-configured provider models for manual Agent launch pickers.
    #[must_use]
    pub fn with_configured_agent_models(
        mut self,
        configured_agent_models: crate::usecase::agent_command::ConfiguredAgentModels,
    ) -> Self {
        self.configured_agent_models = configured_agent_models;
        self
    }
}

/// One registry read for the entry screens. Missing folders remain manageable in Projects.
#[derive(Default)]
pub struct EntryProjects {
    pub available: Vec<Workspace>,
    pub missing: Vec<Workspace>,
    pub recent: Vec<usagi_core::domain::recent::Recent>,
}

/// Workspace を開く application port。
///
/// path の検証・登録・最終利用時刻の更新・state 読み込みは実 IO を持つ合成側が実装する。
/// Open 一覧と Recent はともにこの 1 つの port を経由する。
pub trait WorkspaceLoader: Send {
    /// Whether potentially slow open/refresh calls should be moved to a worker
    /// while the terminal keeps painting.
    fn background_operations(&self) -> bool;

    /// `path` の workspace を開き、画面描画用 snapshot を返す。
    ///
    /// # Errors
    ///
    /// workspace の解決・登録・更新・state 読み込みに失敗した場合、そのエラーを返す。
    ///
    /// [`io::ErrorKind::PermissionDenied`] は「daemon がこの workspace tenant を
    /// adopt / serve できない」、[`io::ErrorKind::NotConnected`] は「daemon へ到達できない」
    /// という 1 つずつの意味に固定する。別 workspace の snapshot を返す代わりにこれらを返す。
    /// entry 画面はこの 2 つだけは画面を保ったまま理由を表示し
    /// （[`open_failure_notice`]）、他のエラーは従来どおり呼び出し元へ伝播する。
    fn open(&mut self, path: &Path) -> io::Result<WorkspaceSnapshot>;

    /// Refresh an already-open workspace without changing registry/Recent
    /// ordering. Garden uses this to replace the read-only cache of inactive
    /// project tabs before it is shown.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace snapshot cannot be refreshed.
    fn refresh(&mut self, path: &Path) -> io::Result<WorkspaceSnapshot>;

    /// Make an already prepared workspace the declaration used by subsequently
    /// created daemon ports. Batch preparation may have inspected another
    /// member last, so activation reasserts the chosen target without loading
    /// it twice.
    ///
    /// # Errors
    ///
    /// Returns an error when the workspace declaration cannot be installed.
    fn activate_prepared(&mut self, path: &Path) -> io::Result<()>;

    /// Names of immediate child directories used by the New screen's path
    /// completion. The view owns filtering and cycling; adapters own filesystem
    /// enumeration.
    ///
    /// # Errors
    ///
    /// Returns an error when `parent` cannot be enumerated.
    fn directory_names(&mut self, parent: &Path) -> io::Result<Vec<String>>;

    /// Persist the ordered set of project tabs as one Unite recent.
    ///
    /// # Errors
    ///
    /// Returns an error when the user-data store cannot be updated.
    fn record_unite(&mut self, paths: &[PathBuf]) -> io::Result<()>;

    /// Load the last committed deck, separately from workspace recency.
    ///
    /// # Errors
    /// Returns an error if the optional resume store cannot be read.
    fn last_projects(&mut self) -> io::Result<Option<usagi_core::domain::recent::LastProjectSet>>;

    /// Reload selectable registrations and their single-project and group history together.
    ///
    /// # Errors
    /// Returns an error if the history projection cannot be read.
    fn entry_projects(&mut self) -> io::Result<EntryProjects>;

    /// Save tab order and the active project after a successful deck change.
    ///
    /// # Errors
    /// Returns an error if the resume store cannot be written.
    fn record_last_projects(
        &mut self,
        projects: &usagi_core::domain::recent::LastProjectSet,
    ) -> io::Result<()>;

    /// Start a non-blocking read of the global workspace registry.
    ///
    /// Home uses this only while its `+ Open` overlay is visible so workspace
    /// additions from another usagi process become selectable without putting
    /// file IO on the frame thread. `Ok(true)` means a refresh was admitted.
    ///
    /// # Errors
    ///
    /// Returns an error when the refresh worker cannot be started.
    fn dispatch_registry_refresh(&mut self) -> io::Result<bool>;

    /// Take a completed global workspace-registry read without waiting.
    fn take_registry_refresh(&mut self) -> Option<io::Result<Vec<Workspace>>>;

    /// Return the selected paths whose workspace directories no longer exist.
    /// A caller uses this read-only preflight before attempting to open an
    /// entry, so a missing workspace can be handled in the entry UI instead of
    /// escaping as a process-level IO error.
    ///
    /// # Errors
    ///
    /// Returns an error when a path cannot be classified safely. In
    /// particular, permission failures are not treated as evidence that a
    /// directory is missing.
    fn missing_paths(&mut self, paths: &[PathBuf]) -> io::Result<Vec<PathBuf>>;

    /// Remove entries that no longer point at directories and return the paths
    /// removed from the core-owned workspace registry. The caller has already
    /// obtained explicit user confirmation for the selected paths or, for
    /// bulk cleanup (`None`), all registrations including hidden ones.
    ///
    /// # Errors
    ///
    /// Returns an error when checking or mutating the registry fails.
    fn cleanup_missing(&mut self, paths: Option<&[PathBuf]>) -> io::Result<Vec<PathBuf>>;

    /// Remove exactly the confirmed paths from the global workspace registry.
    /// This never removes directories or workspace-local data.
    ///
    /// # Errors
    ///
    /// Returns an error when the registry cannot be mutated.
    fn unregister(&mut self, paths: &[PathBuf]) -> io::Result<Vec<PathBuf>>;

    /// Dispatch one validated New-project operation without blocking the entry
    /// loop. Implementations admit at most one operation at a time.
    ///
    /// A [`Clone`](controller::NewRequest::Clone) request fetches the repository
    /// into the destination directory; an
    /// [`Existing`](controller::NewRequest::Existing) request registers the
    /// chosen directory under its name. Either way the resulting path is then
    /// opened like any other workspace, so success lands on the same Home
    /// snapshot as [`open`](Self::open).
    ///
    /// # Errors
    ///
    /// Returns an error only when the operation cannot be dispatched. Clone,
    /// registration, and open failures arrive through
    /// [`take_create_completion`](Self::take_create_completion), correlated by
    /// both token and request identity.
    fn dispatch_create(&mut self, effect: WorkspaceCreateEffect) -> io::Result<()>;

    /// Take the next completed New-project operation without waiting.
    fn take_create_completion(&mut self) -> Option<WorkspaceCreateCompletion>;
}

/// Identity assigned by the entry loop to one workspace creation attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkspaceCreateToken(u64);

impl WorkspaceCreateToken {
    /// Build the next token owned by the entry loop.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the raw token for adapters and diagnostics.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Typed request sent from the New screen to its single background worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCreateEffect {
    pub token: WorkspaceCreateToken,
    pub request: controller::NewRequest,
}

/// Background result refluxed to the entry loop.
#[derive(Debug)]
pub struct WorkspaceCreateCompletion {
    pub token: WorkspaceCreateToken,
    pub request: controller::NewRequest,
    pub result: io::Result<WorkspaceSnapshot>,
}

/// entry 画面が [`WorkspaceLoader::open`] の失敗をその場で提示できるか判定する。
///
/// 提示できるのは次の 2 つで、どちらも「この workspace は今開けないが、画面に留まれば
/// 利用者が次の手を打てる」失敗である。
///
/// | kind | 意味 | 利用者の次の手 |
/// |---|---|---|
/// | [`io::ErrorKind::PermissionDenied`] | daemon がその workspace を serve していない | serve されている別の workspace を選び直す |
/// | [`io::ErrorKind::NotConnected`] | daemon へ到達できない | 復帰を待って同じ workspace を開き直す |
///
/// 開けない workspace のために TUI 全体を畳む必要はない。とくに daemon 不達で畳むと、
/// wedge した daemon が利用者を shell へ締め出すことになる。ほかの失敗は画面を保っても
/// 解決しないため、呼び出し元へ伝播させる。
#[must_use]
pub fn open_failure_notice(error: &io::Error) -> Option<String> {
    matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotConnected
    )
    .then(|| error.to_string())
}

/// TUI をどの画面から開始するかを表す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryScreen {
    /// トップメニューから開始する。
    Welcome,
    /// 指定された workspace の画面から開始する。
    Workspace {
        /// 開く workspace のパス。合成ルートで解決済みの値を受け取る。
        path: PathBuf,
    },
    /// グローバル設定画面から開始する。
    Config,
    /// 必要ツールの診断画面から開始する。
    Doctor,
}

/// 各起動画面を実行する presentation 側の境界。
///
/// 実端末の制御やキー入力は実装側へ注入し、application 層は具体的な IO を持たない。
pub trait ScreenRunner {
    /// Welcome 画面を実行する。
    ///
    /// # Errors
    ///
    /// 画面の描画または入力処理に失敗した場合、そのエラーを返す。
    fn welcome(&mut self) -> io::Result<()>;

    /// `path` の workspace 画面を実行する。
    ///
    /// # Errors
    ///
    /// 画面の描画または入力処理に失敗した場合、そのエラーを返す。
    fn workspace(&mut self, path: &Path) -> io::Result<()>;

    /// Config 画面を実行する。
    ///
    /// # Errors
    ///
    /// 画面の描画または入力処理に失敗した場合、そのエラーを返す。
    fn config(&mut self) -> io::Result<()>;

    /// Doctor 画面を実行する。
    ///
    /// # Errors
    ///
    /// 画面の描画または入力処理に失敗した場合、そのエラーを返す。
    fn doctor(&mut self) -> io::Result<()>;
}

/// 対話画面が端末から受け取る 1 つのキー入力。実端末のイベント（crossterm など）は
/// 合成ルートがこの語彙へ翻訳して渡すため、TUI 面は特定の端末ライブラリに依存しない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// live terminal prefix（`Ctrl-O` leader）から [`LiveInputClassifier`] が解決した
    /// 予約アクション。合成ルートが classifier を保持し、leader の follow-up を
    /// このバリアントへ翻訳して渡す。非 prefix キーは従来どおり具体的な `Key` になる。
    ///
    /// [`LiveInputClassifier`]: crate::usecase::terminal_input::LiveInputClassifier
    Live(crate::usecase::terminal_input::LiveTerminalAction),
    /// Exact bytes classified as ordinary live-pane input.  This preserves
    /// backend-native key encodings for the focused daemon terminal.
    Passthrough(Vec<u8>),
    /// A management chord with the exact bytes needed when a focused live pane
    /// owns the same input. Home overlays reduce `action`; Closeup forwards
    /// `passthrough` unchanged to the daemon terminal.
    Management {
        action: controller::AppKey,
        passthrough: Vec<u8>,
    },
    /// A bracketed paste delivered as one block. A focused live pane wraps it in
    /// bracketed-paste markers before forwarding it to the PTY so a multi-line
    /// paste is inserted as one block instead of submitting on every embedded
    /// newline; a management text input inserts the text verbatim.
    Paste(String),
    /// An OS-native terminal copy shortcut. A focused live pane copies its
    /// selection; `fallback` reaches the PTY when there is no selection.
    TerminalCopy { fallback: Vec<u8> },
    /// Pointer input intended for the terminal output viewport.
    Pointer(crate::usecase::terminal_input::PointerEvent),
    /// 選択を 1 つ上へ移す。
    Up,
    /// 選択を 1 つ下へ移す。
    Down,
    /// 長いpromptやeditorを1 page上へ移す（Page Up）。
    PageUp,
    /// 長いpromptやeditorを1 page下へ移す（Page Down）。
    PageDown,
    /// キャレットやタブを 1 つ左へ／モード選択では前の選択へ（←）。
    Left,
    /// キャレットやタブを 1 つ右へ／モード選択では次の選択へ（→）。
    Right,
    /// キャレットを行頭へ（Home）。テキスト入力にフォーカスがある間はキャレット移動、
    /// navigation 文脈では `+ new session`（`Ctrl-A` と同義）。
    Home,
    /// キャレットを行末へ（End）。navigation 文脈では効果を持たない。
    End,
    /// キャレット位置の 1 文字を前方削除する（Del）。
    Delete,
    /// キャレットを入力の先頭へ（`Ctrl-A`）。テキスト入力にフォーカスがある間だけ
    /// 行頭キャレットで、navigation 文脈では `+ new session` に予約されたまま。
    LineStart,
    /// キャレットを入力の末尾へ（`Ctrl-E`。`End` と等価）。
    LineEnd,
    /// 選択をキャレットから 1 文字左へ広げる（`Shift`+`←`）。
    SelectLeft,
    /// 選択をキャレットから 1 文字右へ広げる（`Shift`+`→`）。
    SelectRight,
    /// 選択を行頭まで広げる（`Shift`+`Home`）。
    SelectHome,
    /// 選択を行末まで広げる（`Shift`+`End`）。
    SelectEnd,
    /// 選択中の項目を確定する。
    Enter,
    /// キャレット手前の 1 文字を削除する（Backspace）。
    Backspace,
    /// Overview などの入力欄で候補を補完する（Tab）。
    Tab,
    /// フォーカスを前のフィールドや選択肢へ戻す（Shift-Tab）。
    BackTab,
    /// 一段戻る・取り消す（Esc）。最上位の画面では終了として扱う。
    Escape,
    /// 画面を終了する（Ctrl-C など）。
    Quit,
    /// Ctrl-Q ends the workspace, including its live sessions.
    CtrlQ,
    /// Ctrl-D is terminal end-of-input; management surfaces leave it inert.
    CtrlD,
    /// Ctrl-X removes or dismisses the selected management object. A focused
    /// live terminal receives the original control byte instead.
    CtrlX,
    /// Open contextual keyboard help (`Ctrl-?`, with `Ctrl-/` as the portable
    /// terminal alias). The presentation shell owns this globally so the chord
    /// never reaches a focused live terminal or a covered surface.
    Help,
    /// 文字キー。メニューのショートカット文字や recent の番号キーに使う。
    Char(char),
    /// 左ボタンのクリック位置（0-based terminal cell）。画面ごとの hit test は
    /// presentation が担い、座標を reducer や domain へは渡さない。
    Click { column: u16, row: u16 },
    /// 端末サイズが変わったという通知。frame loop は毎フレーム先頭で実サイズを
    /// 読み直して `AppEvent::Resize` を適用するため、このキー自体は再描画を促す
    /// だけで画面状態を変えない。[`Key::Other`] と分けているのは、ドラッグ
    /// リサイズ中に流れ込む大量のイベントが tick と区別できず daemon への
    /// inventory RPC を誘発していたためである（#551）。
    Resize,
    /// 上記のいずれでもないキー（無視して再描画だけする。tick 通知など）。
    Other,
}

/// 対話画面が使う端末の最小インターフェース。実端末の制御（raw mode・画面描画・
/// キー読み取り）は合成ルートが実装して注入し、この層は注入された `Terminal` に対して
/// 純粋に振る舞う（描くフレームの構築とキーの解釈だけを担う）。
pub trait Terminal {
    /// 現在の端末サイズ `(height, width)`（行数・桁数）を返す。
    ///
    /// # Errors
    ///
    /// 端末サイズの取得に失敗した場合、そのエラーを返す。
    fn size(&mut self) -> io::Result<(usize, usize)>;

    /// 1 フレーム分の行を端末へ描く。
    ///
    /// # Errors
    ///
    /// 端末への書き込みに失敗した場合、そのエラーを返す。
    fn draw(&mut self, frame: &[String]) -> io::Result<()>;

    /// 装飾的なアニメーションの次フレームまで待機する。実時間を直接読む代わりに
    /// 合成側へ委譲するので、presentation のテストは待機なしで検証できる。
    ///
    /// # Errors
    ///
    /// 端末ランタイムが待機に失敗した場合、そのエラーを返す。
    fn wait(&mut self, duration: Duration) -> io::Result<()>;

    /// `duration` を上限に待機し、その間に届いた入力を 1 つ返す。入力が無ければ
    /// `None` を返す。中断できるアニメーション（起動スプラッシュ）が「待つあいだ
    /// 打鍵を取りこぼさない」ためだけの契約であり、[`Self::read_key`] のように
    /// 入力があるまでブロックしない。
    ///
    /// 既定実装は [`Self::wait`] で待ち切って「入力なし」を返すため、待機と入力を
    /// 分けて持たない埋め込み側は従来どおりのアニメーション速度を保つ。
    ///
    /// # Errors
    ///
    /// 待機または入力の読み取りに失敗した場合、そのエラーを返す。
    fn wait_for_key(&mut self, duration: Duration) -> io::Result<Option<Key>> {
        self.wait(duration)?;
        Ok(None)
    }

    /// Return an input observed by an interruptible wait to the terminal's
    /// normal input queue. Adapters that can observe input in
    /// [`Self::wait_for_key`] override this so a key which does not interrupt
    /// the current animation is delivered by the next [`Self::read_key`].
    fn defer_key(&mut self, _key: Key) {}

    /// Whether the input classifier is waiting for a follow-up key after `Ctrl-O`.
    fn leader_pending(&self) -> bool {
        false
    }

    /// 次のキー入力を 1 つ読む（入力があるまでブロックする）。
    ///
    /// # Errors
    ///
    /// キー入力の読み取りに失敗した場合、そのエラーを返す。
    fn read_key(&mut self) -> io::Result<Key>;

    /// Writes terminal output to the system clipboard.
    ///
    /// # Errors
    ///
    /// Returns an adapter-safe message when the clipboard is unavailable.
    fn copy_text(&mut self, _text: &str) -> Result<(), String> {
        Err("clipboard is unavailable".to_owned())
    }
}

/// `entry` に対応する画面を `runner` で実行する。
///
/// # Errors
///
/// 選ばれた画面の runner が失敗した場合、そのエラーをそのまま返す。
pub fn run(entry: &EntryScreen, runner: &mut dyn ScreenRunner) -> io::Result<()> {
    match entry {
        EntryScreen::Welcome => runner.welcome(),
        EntryScreen::Workspace { path } => runner.workspace(path),
        EntryScreen::Config => runner.config(),
        EntryScreen::Doctor => runner.doctor(),
    }
}

#[cfg(test)]
mod tests {
    #![coverage(off)] // coverage: reason=composition owner=tui expires=2027-01-31 tests=module_unit_contract
    use super::{
        EntryScreen, Key, ScreenRunner, Terminal, WorkspaceSnapshot, open_failure_notice, run,
    };
    use chrono::Utc;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use usagi_core::domain::agent::{ProviderResumeProjection, ProviderResumeReason};
    use usagi_core::domain::id::{SessionId, WorkspaceId};
    use usagi_core::domain::note::Scratchpad;
    use usagi_core::domain::session::{SessionOrigin, SessionRecord};
    use usagi_core::domain::workspace::Workspace;
    use usagi_core::domain::workspace_state::WorkspaceState;

    fn state_with_session() -> WorkspaceState {
        WorkspaceState {
            sessions: vec![SessionRecord {
                name: "session".to_owned(),
                display_name: None,
                origin: SessionOrigin::Human,
                started_from: None,
                root: PathBuf::from("/tmp/work/session"),
                created_at: Utc::now(),
                last_active: None,
                notes: Scratchpad::default(),
                prs: Vec::new(),
            }],
            ..WorkspaceState::default()
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Welcome,
        Workspace(PathBuf),
        Config,
        Doctor,
    }

    #[derive(Default)]
    struct RecordingRunner {
        calls: Vec<Call>,
        fail_doctor: bool,
    }

    struct DefaultClipboardTerminal;

    impl Terminal for DefaultClipboardTerminal {
        fn size(&mut self) -> io::Result<(usize, usize)> {
            Ok((1, 1))
        }

        fn draw(&mut self, _: &[String]) -> io::Result<()> {
            Ok(())
        }

        fn wait(&mut self, _: Duration) -> io::Result<()> {
            Ok(())
        }

        fn read_key(&mut self) -> io::Result<Key> {
            Ok(Key::Quit)
        }
    }

    /// A terminal that implements only the required port methods keeps the
    /// previous animation contract: `wait_for_key` waits the whole duration and
    /// reports that no input arrived (#556).
    #[test]
    fn wait_for_key_defaults_to_waiting_the_whole_duration_without_input() {
        let mut term = DefaultClipboardTerminal;

        assert_eq!(term.wait_for_key(Duration::from_millis(1)).unwrap(), None);
        term.defer_key(Key::Enter);
        assert_eq!(term.read_key().unwrap(), Key::Quit);
    }

    impl ScreenRunner for RecordingRunner {
        fn welcome(&mut self) -> io::Result<()> {
            self.calls.push(Call::Welcome);
            Ok(())
        }

        fn workspace(&mut self, path: &Path) -> io::Result<()> {
            self.calls.push(Call::Workspace(path.to_path_buf()));
            Ok(())
        }

        fn config(&mut self) -> io::Result<()> {
            self.calls.push(Call::Config);
            Ok(())
        }

        fn doctor(&mut self) -> io::Result<()> {
            self.calls.push(Call::Doctor);
            if self.fail_doctor {
                Err(io::Error::other("doctor failed"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn dispatches_every_entry_screen() {
        let entries = [
            EntryScreen::Welcome,
            EntryScreen::Workspace {
                path: PathBuf::from("/tmp/project"),
            },
            EntryScreen::Config,
            EntryScreen::Doctor,
        ];
        let mut runner = RecordingRunner::default();

        for entry in &entries {
            run(entry, &mut runner).unwrap();
        }

        assert_eq!(
            runner.calls,
            vec![
                Call::Welcome,
                Call::Workspace(PathBuf::from("/tmp/project")),
                Call::Config,
                Call::Doctor,
            ]
        );
    }

    #[test]
    fn default_terminal_clipboard_is_an_explicit_error() {
        assert_eq!(
            DefaultClipboardTerminal.copy_text("text"),
            Err("clipboard is unavailable".to_owned())
        );
    }

    #[test]
    fn entry_screen_derives_clone_equality_and_debug() {
        let entries = [
            EntryScreen::Welcome,
            EntryScreen::Workspace {
                path: PathBuf::from("/tmp/project"),
            },
            EntryScreen::Config,
            EntryScreen::Doctor,
        ];

        for entry in entries {
            assert_eq!(entry.clone(), entry);
            assert_ne!(format!("{entry:?}"), "");
        }
    }

    #[test]
    fn key_derives_are_exercised() {
        use super::Key;
        use crate::usecase::terminal_input::LiveTerminalAction;
        // derive された Debug / Clone / PartialEq を全バリアントで実行する。
        let keys = vec![
            Key::Up,
            Key::Down,
            Key::PageUp,
            Key::PageDown,
            Key::Left,
            Key::Right,
            Key::Enter,
            Key::Tab,
            Key::Backspace,
            Key::Escape,
            Key::Quit,
            Key::CtrlD,
            Key::CtrlX,
            Key::Help,
            Key::Char('o'),
            Key::Click { column: 3, row: 4 },
            Key::Live(LiveTerminalAction::Switch),
            Key::Passthrough(b"passthrough".to_vec()),
            Key::Management {
                action: crate::usecase::application::controller::AppKey::SaveRoles,
                passthrough: vec![0x13],
            },
            Key::Paste("multi\nline".to_owned()),
            Key::Other,
        ];
        for key in keys {
            assert_eq!(key.clone(), key);
            assert_ne!(format!("{key:?}"), "");
        }
        assert_ne!(Key::Char('a'), Key::Char('b'));
        assert_ne!(
            Key::Live(LiveTerminalAction::Switch),
            Key::Live(LiveTerminalAction::NextTab)
        );
    }

    #[test]
    fn propagates_screen_runner_errors() {
        let mut runner = RecordingRunner {
            fail_doctor: true,
            ..RecordingRunner::default()
        };

        let error = run(&EntryScreen::Doctor, &mut runner).unwrap_err();

        assert_eq!(error.to_string(), "doctor failed");
        assert_eq!(runner.calls, vec![Call::Doctor]);
    }

    #[test]
    fn runtime_projection_constructor_preserves_daemon_resume_state() {
        let workspace_id = WorkspaceId::new();
        let session_id = SessionId::new();
        let resume = ProviderResumeProjection {
            interrupted: true,
            resumable: true,
            reason: ProviderResumeReason::ExplicitResumeAvailable,
        };
        let lifecycle = usagi_core::domain::session_lifecycle::SessionLifecycleProjection {
            lifecycle: usagi_core::domain::session_lifecycle::SessionLifecycle::Failed,
            failure_stage: Some(usagi_core::domain::session_lifecycle::FailureStage::Create),
            failure_summary: Some("create failed".into()),
        };
        let role = super::controller::SessionRoleProjection {
            director_continuation: None,
            creator_continuation: None,
            role_id: None,
            role_summary: None,
            parent_session_id: None,
            agent_status: None,
            agent_phase: Some(usagi_core::domain::session_lifecycle::AgentPhase::Waiting),
        };
        let snapshot = WorkspaceSnapshot::with_runtime_projection(
            Workspace::new("work", "/tmp/work"),
            state_with_session(),
            workspace_id,
            vec![session_id],
            std::collections::BTreeMap::from([(session_id, resume)]),
            std::collections::BTreeMap::from([(session_id, lifecycle.clone())]),
        )
        .with_session_roles(std::collections::BTreeMap::from([(
            session_id,
            role.clone(),
        )]))
        .with_root_agent_phase(Some(
            usagi_core::domain::session_lifecycle::AgentPhase::Waiting,
        ));

        assert_eq!(snapshot.workspace_id, workspace_id);
        assert_eq!(snapshot.session_ids, vec![session_id]);
        assert_eq!(snapshot.agent_resumes.get(&session_id), Some(&resume));
        assert_eq!(
            snapshot.session_lifecycles.get(&session_id),
            Some(&lifecycle)
        );
        assert_eq!(snapshot.session_roles.get(&session_id), Some(&role));
        assert_eq!(
            snapshot.root_agent_phase,
            Some(usagi_core::domain::session_lifecycle::AgentPhase::Waiting)
        );
    }

    #[test]
    fn only_a_refusal_or_an_unreachable_daemon_is_presentable_on_the_entry_screen() {
        // The refusal an entry screen can act on: this daemon serves another
        // workspace, so the switcher shows the reason and stays open.
        let refusal = io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot open /tmp/other: this daemon serves the workspace /tmp/served.",
        );
        assert_eq!(
            open_failure_notice(&refusal).as_deref(),
            Some("cannot open /tmp/other: this daemon serves the workspace /tmp/served.")
        );

        // An unreachable daemon is the same shape of failure: the workspace is
        // not openable *now*. Tearing the TUI down for it would let a wedged
        // daemon lock the user out to the shell.
        let unreachable = io::Error::new(
            io::ErrorKind::NotConnected,
            "daemon unavailable: the daemon did not answer within this connection's deadline",
        );
        assert_eq!(
            open_failure_notice(&unreachable).as_deref(),
            Some("daemon unavailable: the daemon did not answer within this connection's deadline")
        );

        // Anything else is a failure the screen cannot resolve, so it propagates.
        for other in [
            io::Error::other("open failed"),
            io::Error::new(io::ErrorKind::NotFound, "no such workspace"),
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace path is not a directory",
            ),
        ] {
            assert_eq!(open_failure_notice(&other), None, "{other}");
        }
    }

    #[test]
    fn runtime_identity_constructor_preserves_daemon_ids() {
        let workspace_id = WorkspaceId::new();
        let session_id = SessionId::new();
        let workspace = Workspace::new("demo", "/tmp/demo");
        let snapshot = WorkspaceSnapshot::with_runtime_ids(
            workspace.clone(),
            state_with_session(),
            workspace_id,
            vec![session_id],
        );

        assert_eq!(snapshot.workspace, workspace);
        assert_eq!(snapshot.workspace_id, workspace_id);
        assert_eq!(snapshot.session_ids, vec![session_id]);
        assert!(snapshot.agent_resumes.is_empty());
    }

    #[test]
    #[should_panic(expected = "daemon session records and identities must be aligned and unique")]
    fn runtime_identity_constructor_rejects_unpaired_records() {
        let _ = WorkspaceSnapshot::with_runtime_ids(
            Workspace::new("demo", "/tmp/demo"),
            WorkspaceState::default(),
            WorkspaceId::new(),
            vec![SessionId::new()],
        );
    }

    #[test]
    #[should_panic(expected = "daemon session records and identities must be aligned and unique")]
    fn runtime_identity_constructor_rejects_duplicate_ids() {
        let mut state = state_with_session();
        state.sessions.push(state.sessions[0].clone());
        let duplicated = SessionId::new();
        let _ = WorkspaceSnapshot::with_runtime_ids(
            Workspace::new("demo", "/tmp/demo"),
            state,
            WorkspaceId::new(),
            vec![duplicated, duplicated],
        );
    }
}
