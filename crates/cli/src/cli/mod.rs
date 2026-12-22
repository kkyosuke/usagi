//! 人間向け CLI サブコマンドの presentation。ここには **コマンド面の枠** だけを置く:
//! clap による引数解析ツリー（どんなコマンド・オプションがあるか）と、`Run`
//! トレイトによる多態 dispatch である。各コマンドの中身は今後ハンドラ（`commands`）に
//! 実装していく。
//!
//! この tree は引数なし TUI、人間向け command、daemon control plane、MCP server を含む
//! process argv 全体を解釈する。エージェント向け memory 操作そのものは MCP 面
//! （`crate::mcp`）が受け持ち、CLI command には置かない。
//!
//! TUI・daemon・MCP を開く command は typed な [`RunOutcome`] を返し、managed session
//! command は [`RunOutcome::DaemonRequest`] を返す。合成ルートは解析済み outcome だけを
//! 各実行面と終了 status へ接続する。

pub mod commands;
pub mod hooks;
pub mod update_progress;

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use usagi_core::infrastructure::ipc::{DaemonRequest, SessionAction};
use usagi_core::usecase::claude_sandbox::SandboxMode;

/// 配布 binary に同梱され、その build identity に束縛された self-update installer。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerRequest {
    script: &'static [u8],
    expected_sha256: [u8; 32],
    select_version: bool,
    restart_agents: bool,
}

impl InstallerRequest {
    /// 同梱 bytes、build 時に固定した digest、起動 mode を一つの要求に束ねる。
    #[must_use]
    pub const fn new(
        script: &'static [u8],
        expected_sha256: [u8; 32],
        select_version: bool,
    ) -> Self {
        Self {
            script,
            expected_sha256,
            select_version,
            restart_agents: false,
        }
    }

    /// Process を起動する前に同梱 installer の identity を検証する。
    #[must_use]
    pub fn verified_script(&self) -> Option<&'static [u8]> {
        use sha2::{Digest, Sha256};

        (<[u8; 32]>::from(Sha256::digest(self.script)) == self.expected_sha256)
            .then_some(self.script)
    }

    /// Installer に対話的な version 選択を要求するか。
    #[must_use]
    pub const fn select_version(&self) -> bool {
        self.select_version
    }

    /// Include the explicitly requested Agent interruption in this update.
    #[must_use]
    pub const fn with_agent_restart(mut self, restart_agents: bool) -> Self {
        self.restart_agents = restart_agents;
        self
    }

    #[must_use]
    pub const fn restart_agents(&self) -> bool {
        self.restart_agents
    }
}

/// CLI が合成ルートへ依頼する TUI の起動画面。
///
/// `usagi-cli` は `usagi-tui` に依存せず、この入口面の要求だけを返す。合成ルートが
/// TUI 面の画面型へ変換することで、面クレート間の依存を作らずに接続する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiRequest {
    /// Welcome 画面を開く。
    Welcome,
    /// workspace 画面を開く。`path` 省略時はカレントディレクトリを使う。
    Workspace {
        /// 開くディレクトリ。
        path: Option<PathBuf>,
    },
    /// Config 画面を開く。
    Config,
    /// Doctor 診断または明示された修復を実行する。
    Doctor { fix: bool },
}

/// CLI の解析・ハンドラ実行結果。
#[derive(Debug, Clone, PartialEq)]
pub enum RunOutcome {
    /// CLI で処理が完了したときのプロセス終了コード。
    Exit(i32),
    /// 合成ルートに TUI の起動を依頼する。
    LaunchTui(TuiRequest),
    /// daemon control plane の起動を依頼する。
    LaunchDaemon(DaemonCommand),
    /// installed binary から managed update の daemon 同期を依頼する。
    SyncDaemonAfterUpdate { restart_agents: bool },
    /// Ask for a coalesced build-artifact replacement trigger and perform the
    /// replacement it keys. `force` gives up the live runtime the running
    /// daemon owns; without it a busy daemon is refused untouched.
    RequestDaemonReplacement { force: bool },
    /// stdio MCP server の起動を依頼する。
    LaunchMcp,
    /// Resolve the current adopted workspace before accessing its history.
    MemoryHistory(commands::MemoryHistory),
    /// 孤立 resource の棚卸しまたは削除を合成ルートへ依頼する。
    Clean {
        /// 候補へ削除効果を適用するか。
        apply: bool,
        /// user changes を含み得る Git resource も削除するか。
        force: bool,
    },
    /// Preview or remove only the usagi data belonging to one project.
    ForgetWorkspace { path: PathBuf, apply: bool },
    /// Codex `SessionStart` hook の structured payload を daemon へ渡す。
    CaptureCodexSession,
    /// エージェントのライフサイクルフックが名乗る phase を daemon へ報告する。
    /// 報告元 runtime は daemon 発行 credential だけで束縛する。
    ReportAgentPhase {
        /// フックが引数で渡した phase token（closed vocabulary は core が持つ）。
        phase: String,
        /// provider payload が event 名を含まない場合に、配線側が固定する event。
        hook_event: Option<String>,
    },
    /// Emit daemon-issued Antigravity system context without starting a daemon.
    EmitAgySystemPrompt,
    /// Claude `PreToolUse` hook の payload を stdin から読み、worktree を出る
    /// ツール呼び出しなら deny 判定を stdout へ書く。判定は純粋（daemon 不要）。
    GuardWorkspace,
    /// OS sandbox の中で Agent CLI を fail-closed 起動する。合成ルートが platform / backend /
    /// 環境を解決して sandbox を組み立て、backend 不在・未対応 platform では起動を拒否する。
    ClaudeSandbox {
        /// session（worktree 隔離）か root（コーディネータ）か。
        mode: SandboxMode,
        /// 起動する agent provider の selector。同じ executable を複数 provider が
        /// 共有するため、`$HOME` 配下の state grant は program 名ではなくこれで決まる。
        agent: Option<String>,
        /// session workspace の保護対象 root。
        protected_root: Option<PathBuf>,
        /// daemon bootstrap が確定した canonical sandbox backend。
        backend: Option<PathBuf>,
        /// daemon bootstrap が確定した temporary directory。
        tmpdir: Option<PathBuf>,
        /// daemon bootstrap が確定した home directory。
        home: Option<PathBuf>,
        /// daemon bootstrap が確定した per-user cache directory（macOS の MDS cache に使う）。
        cache_dir: Option<PathBuf>,
        /// sandbox が書き込みを許す起動固有 root（複数指定可）。
        writable_roots: Vec<PathBuf>,
        /// writable root 内を再度読み取り専用にする carve-out（複数指定可）。
        read_only_roots: Vec<PathBuf>,
        /// sandbox から読み取り・書き込みを隠す directory（複数指定可）。
        deny_read_roots: Vec<PathBuf>,
        /// sandbox の中で exec する program と引数。
        command: Vec<String>,
    },
    /// A managed session mutation to be sent by the composition root through
    /// the daemon client. It deliberately is not executed against local state.
    DaemonRequest {
        request: DaemonRequest,
        format: DaemonOutputFormat,
    },
    /// List root and managed-session Agent resume targets for the current
    /// workspace without requiring a raw workspace UUID argument.
    CurrentWorkspaceResumeInventory { format: DaemonOutputFormat },
    /// 配布 binary に束縛された installer で release binary を更新する。
    SelfUpdate(InstallerRequest),
}

/// Output formatting mode for CLI daemon replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonOutputFormat {
    /// Human-readable summary (default).
    Human,
    /// Human-readable managed session table (`usagi session list`).
    SessionList,
    /// Session activity and overlapping paths in the current workspace.
    SessionOverview,
    /// Machine-readable raw JSON (`--json`).
    Json,
}

/// 実行可能な CLI サブコマンドの共通インターフェース。
///
/// clap が解釈した各コマンドは、自分の実行方法を知る型（`commands` のハンドラ）に
/// 変換され、dispatch は「型ごとに分岐する巨大な match」ではなく一様な `run` 呼び出しに
/// なる。出力先（`out`）は注入されるため、ハンドラは実 IO なしでユニットテストできる。
pub trait Run {
    /// サブコマンドを実行し、CLI 完了または TUI 起動要求を返す。
    ///
    /// # Errors
    ///
    /// `out` への書き込みに失敗した場合、そのエラーを返す。
    fn run(&self, out: &mut dyn Write) -> io::Result<RunOutcome>;
}

/// `usagi` の CLI コマンドツリー（`clap` による引数解析の入口）。
///
/// 引数なしの TUI、人間向け CLI、daemon control plane、MCP server を含む完全な argv を
/// 副作用より前にこの tree で解析する。合成ルートは解析済みの [`RunOutcome`] だけを実 IO
/// へ接続するため、特殊な実行面も未知 verb や余分な引数を黙殺しない。
#[derive(Debug, Parser)]
#[command(
    name = "usagi",
    about = "TUI and CLI for managing AI Agent workflows",
    // 構造説明の doc コメントを `--help` の long_about に流用しない（開発者向けのまま残す）。
    long_about = None
)]
// version は derive で固定しない。配布 version はルートパッケージだけが持つ
// （document/02-architecture.md）ため、`--version` の値は合成ルートから run() に注入し、
// clap コマンドに `.version()` で載せる（cli クレートの 0.0.0 を出さない）。
pub struct Cli {
    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// CLI サブコマンドの一覧。各バリアントがそのコマンドの受け付けるオプションを型として表す。
/// `help` は clap が自動で用意する。
///
/// 大半は人間向けだが、MCP と末尾の hook command は usagi が agent integration へ
/// 配線する内部入口で、`--help` には出さない（`hide = true`）。
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open the Welcome TUI (compatibility alias for running with no arguments)
    #[command(hide = true)]
    Hop,
    /// Register a directory as a project and open it in the TUI
    Open {
        /// Directory to open (defaults to the current directory)
        path: Option<PathBuf>,
    },
    /// Open the interactive TUI Config screen
    Config,
    /// Manage opt-in previous versions of workspace Memory
    MemoryHistory {
        #[command(subcommand)]
        action: commands::MemoryHistory,
    },
    /// Diagnose required tools, daemon health, and Agent integrations
    Doctor {
        /// Repair fixable issues and re-run diagnostics
        #[arg(long)]
        fix: bool,
    },
    /// Clean up orphans or forget the usagi data of one project
    Clean {
        /// Preview removing one project's usagi data even without a TUI registration
        ///
        /// Includes all sessions, Memory, history and verified workspace settings.
        /// Keeps source files, Git branches and worktrees. Use --apply to delete.
        /// Cannot be combined with --force.
        #[arg(long, value_name = "PATH", conflicts_with = "force")]
        forget: Option<PathBuf>,
        /// List candidates without deleting anything (default)
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Delete the selected project's usagi data or the safe orphan candidates
        #[arg(long)]
        apply: bool,
        /// Also discard dirty worktrees, unmerged branches, and unarchivable artifacts (requires --apply)
        #[arg(long, requires = "apply")]
        force: bool,
    },
    /// Update the usagi binary from GitHub Releases
    Update {
        /// Choose a release version interactively
        #[arg(short = 'v', long = "select-version")]
        select_version: bool,
        /// Interrupt live Agents and resume them in the same conversation after daemon rollover
        #[arg(long)]
        restart_agents: bool,
    },
    /// Print a shell completion script to stdout
    Completion {
        /// Target shell for completion generation
        shell: Shell,
    },
    /// Summarize explicit Codex or Claude JSONL exports as JSON
    Usage {
        #[command(flatten)]
        options: commands::Usage,
    },
    /// Plan and explicitly advance an approved session workflow
    SessionWorkflow {
        #[command(flatten)]
        options: commands::Workflow,
    },
    /// Check for an approved CI failure and optionally request a fix
    CiFollowup {
        #[command(flatten)]
        options: commands::CiFollowup,
    },
    /// Manage session checkpoints
    SessionCheckpoint {
        #[command(flatten)]
        options: commands::Checkpoint,
    },
    /// Print the installed usagi version
    Version,
    /// Manage the usagi daemon lifecycle (defaults to start)
    Daemon {
        /// Lifecycle subcommand (defaults to idempotent detached start)
        #[command(subcommand)]
        command: Option<DaemonCommand>,
    },
    /// (Hidden internal) Start the stdio MCP server
    #[command(hide = true)]
    Mcp,
    /// Manage daemon-owned sessions in the current workspace
    Session {
        /// Print raw JSON daemon replies
        #[arg(long, global = true)]
        json: bool,
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// （ヘルプ非表示・内部）エージェントのライフサイクル phase を daemon へ報告する（ライフサイクルフックが呼ぶ）
    #[command(hide = true)]
    AgentPhase {
        /// フックが報告する phase（例: `ended`）
        phase: String,
        /// payload が event 名を含まない provider 用の配線時 event。
        #[arg(long)]
        hook_event: Option<String>,
    },
    /// （ヘルプ非表示・内部）AGY のモデル呼び出し前に system context を注入する。
    #[command(hide = true)]
    AgySystemPrompt,
    /// （ヘルプ非表示・内部）Codex `SessionStart` の session ID を daemon へ渡す。
    #[command(hide = true)]
    CodexSessionCapture,
    /// （ヘルプ非表示・内部）worktree の外へ出るツール呼び出しを拒否する（`PreToolUse` フックが呼ぶ）
    #[command(hide = true)]
    GuardWorkspace,
    /// （ヘルプ非表示・内部）OS sandbox の中で Agent CLI を fail-closed 起動する
    #[command(hide = true)]
    ClaudeSandbox {
        /// 起動モード（session / root）
        #[arg(long)]
        mode: SandboxModeArg,
        /// 起動する agent provider の selector（state grant の決定に使う）
        #[arg(long)]
        agent: Option<String>,
        /// session workspace の保護対象 root
        #[arg(long)]
        protected_root: Option<PathBuf>,
        /// daemon bootstrap が確定した canonical sandbox backend
        #[arg(long)]
        backend: Option<PathBuf>,
        /// daemon bootstrap が確定した temporary directory
        #[arg(long)]
        tmpdir: Option<PathBuf>,
        /// daemon bootstrap が確定した home directory
        #[arg(long)]
        home: Option<PathBuf>,
        /// daemon bootstrap が確定した per-user cache directory（macOS の MDS cache）
        #[arg(long = "cache-dir")]
        cache_dir: Option<PathBuf>,
        /// sandbox が書き込みを許す起動固有 root（複数指定可）
        #[arg(long = "writable-root")]
        writable_root: Vec<PathBuf>,
        /// writable root 内を再度読み取り専用にする carve-out（複数指定可）
        #[arg(long = "read-only-root")]
        read_only_root: Vec<PathBuf>,
        /// sandbox から読み取り・書き込みを隠す directory（複数指定可）
        #[arg(long = "deny-read-root")]
        deny_read_root: Vec<PathBuf>,
        /// sandbox の中で exec する program と引数（`-- <program> …`）
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

/// `usagi claude-sandbox --mode` が受け付ける起動モード。core の [`SandboxMode`] に写す
/// （core は clap に依存しないため、CLI 面がこの薄い写像を持つ）。`Debug` は `Command` の
/// derive、`Clone` は clap の値解析が使う。
#[derive(Debug, Clone, ValueEnum)]
pub enum SandboxModeArg {
    /// session worktree に隔離されたエージェント。
    Session,
    /// workspace root で動くコーディネータ。
    Root,
}

impl From<SandboxModeArg> for SandboxMode {
    fn from(mode: SandboxModeArg) -> Self {
        match mode {
            SandboxModeArg::Session => SandboxMode::Session,
            SandboxModeArg::Root => SandboxMode::Root,
        }
    }
}

/// Delivery mode for `usagi session prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PromptModeArg {
    /// Deliver immediately to a live Agent, or fail if none is active.
    Live,
    /// Queue the prompt for delivery when the session Agent is ready.
    Queue,
}

impl PromptModeArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Queue => "queue",
        }
    }
}

/// daemon control plane が受理する閉じた lifecycle verb。
///
/// 引数なしの `usagi daemon` は冪等な [`DaemonCommand::Start`] と同じである。各 variant は
/// 追加の positional を持たないため、clap が余分な argv を runtime 起動前に拒否する。
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum DaemonCommand {
    /// Serve the daemon in the foreground (internal)
    #[command(hide = true)]
    Serve {
        /// Run alongside the active daemon as a standby generation (internal).
        #[arg(long)]
        standby: bool,
    },
    /// Broker cold daemon startup outside the OS sandbox (internal)
    #[command(hide = true)]
    BootstrapBroker,
    /// Start the detached daemon
    Start,
    /// Show daemon health, version, and bound workspaces
    Status,
    /// Release a workspace bound by the running daemon
    Retire {
        /// Workspace directory path to release
        path: PathBuf,
        /// Terminate live Agents and generic terminals before retiring
        #[arg(long)]
        force: bool,
    },
    /// Stop the running daemon
    Stop {
        /// Terminate live Agents and generic terminals when stopping
        #[arg(long)]
        force: bool,
    },
    /// Restart the running daemon
    Restart {
        /// Interrupt live Agents and resume them in the same conversation after rollover
        #[arg(long)]
        restart_agents: bool,
        /// Abandon unfinished resumes (or discard live runtimes without --restart-agents)
        #[arg(long)]
        force: bool,
    },
    /// Synchronize the daemon under the installer update lock (internal)
    #[command(hide = true)]
    SyncAfterUpdate {
        #[arg(long)]
        restart_agents: bool,
    },
    /// Retry a queued managed update independently of the invoking TUI.
    #[command(hide = true)]
    ContinueUpdate,
    /// Trigger an explicit daemon binary rollover
    Replace {
        /// Terminate live Agents and generic terminals when replacing
        #[arg(long)]
        force: bool,
    },
    /// Install the macOS `LaunchAgent` / Linux systemd user service
    InstallService,
    /// Uninstall the macOS `LaunchAgent` / Linux systemd user service
    UninstallService,
}

/// The session operations exposed by the human CLI.
#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// List managed sessions in the current workspace.
    List,
    /// Summarize session activity and show changed paths shared by worktrees.
    Overview,
    /// Inspect Agent creation and launch origins in the current workspace.
    Agents,
    /// Create a managed session worktree.
    Create {
        /// Session name. Optional when `--pr` or `--issue` is provided.
        name: Option<String>,
        /// Stable session role selected from the effective role catalog.
        #[arg(long)]
        role: Option<String>,
        /// Fully-qualified local or remote-tracking ref used as the base.
        #[arg(long = "base", conflicts_with = "pr")]
        base_ref: Option<String>,
        /// GitHub Pull Request number or URL used to seed the session branch and memo.
        #[arg(long, conflicts_with = "issue")]
        pr: Option<String>,
        /// GitHub Issue number or URL used to seed the session name and memo.
        #[arg(long, conflicts_with = "pr")]
        issue: Option<String>,
    },
    /// Remove a managed session and its worktree.
    Remove {
        /// Target session name.
        name: String,
        /// Force removal of a dirty worktree, discarding artifacts if archiving fails.
        #[arg(long)]
        force: bool,
        /// Discard a daemon-diagnosed integrity orphan, including unregistered
        /// files and unmerged session commits.
        #[arg(long, requires = "force")]
        purge_orphan: bool,
    },
    /// Stop resumable idle Agents without removing the session worktree.
    Sleep {
        /// Target session name (required unless --all is specified).
        #[arg(conflicts_with = "all")]
        name: Option<String>,
        /// Sleep every eligible session that is not marked keep-alive.
        #[arg(long)]
        all: bool,
    },
    /// Exempt a session from automatic idle Agent sleep and idle Terminal close.
    KeepAlive {
        /// Target session name.
        name: String,
        /// Turn keep-alive off so automatic idle sleep/close apply again.
        #[arg(long)]
        off: bool,
    },
    /// Queue a cache scan or cleanup; --status observes its progress and result.
    Cache {
        /// Delete eligible cached paths instead of running a dry scan.
        #[arg(long)]
        apply: bool,
        /// Inspect cache cleanup job progress and latest results.
        #[arg(long, conflicts_with = "apply")]
        status: bool,
    },
    /// Resume one exact target returned by `resume-inventory`. The target is a
    /// secret-free JSON object; provider-native IDs are never accepted.
    ResumeExact {
        /// Secret-free exact-target JSON object from `resume-inventory`.
        target: String,
        /// Run one turn in the exact conversation using AGY or Codex 0.178.0+.
        #[arg(long, allow_hyphen_values = true)]
        headless_prompt: Option<String>,
    },
    /// List root and managed-session Agent resume targets.
    ResumeInventory {
        /// Workspace ID (defaults to the current workspace when omitted).
        workspace_id: Option<String>,
    },
    /// Deliver a prompt to a managed session Agent.
    Prompt {
        /// Target session name.
        name: String,
        /// Prompt text to deliver.
        prompt: String,
        /// Delivery mode (`live` sends immediately; `queue` enqueues for later delivery).
        #[arg(long, value_enum, default_value_t = PromptModeArg::Live)]
        mode: PromptModeArg,
    },
}

impl Command {
    /// 解釈済みのコマンドを、その実行方法を知るハンドラ（`Run`）に変換する。
    ///
    /// dispatch はこの 1 か所の対応付けに集約し、実行自体は `Run::run` の一様な
    /// 呼び出しになる。`version` は `version` に合成ルートが注入する。
    #[must_use]
    pub fn into_handler(self, version: &str) -> Box<dyn Run> {
        use commands as h;
        match self {
            Command::Usage { options } => Box::new(options),
            Command::SessionWorkflow { options } => Box::new(options),
            Command::CiFollowup { options } => Box::new(options),
            Command::SessionCheckpoint { options } => Box::new(options),
            Command::Hop => Box::new(h::Hop),
            Command::Open { path } => Box::new(h::Open { path }),
            Command::Config => Box::new(h::Config),
            Command::Doctor { fix } => Box::new(h::Doctor { fix }),
            Command::Clean {
                forget,
                dry_run: _,
                apply,
                force,
            } => Box::new(Clean {
                forget,
                apply,
                force,
            }),
            Command::Update {
                select_version,
                restart_agents,
            } => Box::new(h::Update {
                select_version,
                restart_agents,
            }),
            Command::Completion { shell } => Box::new(h::Completion { shell }),
            Command::Version => Box::new(h::Version {
                version: version.to_owned(),
            }),
            Command::Daemon { command } => Box::new(DaemonEntry {
                command: command.unwrap_or(DaemonCommand::Start),
            }),
            Command::Mcp => Box::new(McpEntry),
            Command::MemoryHistory { action } => Box::new(action),
            Command::Session { json, command } => Box::new(Session { json, command }),
            // エージェント統合フックは commands/ ではなく hooks/ に置く。
            Command::AgentPhase { phase, hook_event } => {
                Box::new(hooks::AgentPhase { phase, hook_event })
            }
            Command::AgySystemPrompt => Box::new(hooks::AgySystemPrompt),
            Command::CodexSessionCapture => Box::new(hooks::CodexSessionCapture),
            Command::GuardWorkspace => Box::new(hooks::GuardWorkspace),
            Command::ClaudeSandbox {
                mode,
                agent,
                protected_root,
                backend,
                tmpdir,
                home,
                cache_dir,
                writable_root,
                read_only_root,
                deny_read_root,
                command,
            } => Box::new(hooks::ClaudeSandbox {
                mode: mode.into(),
                agent,
                protected_root,
                backend,
                tmpdir,
                home,
                cache_dir,
                writable_roots: writable_root,
                read_only_roots: read_only_root,
                deny_read_roots: deny_read_root,
                command,
            }),
        }
    }
}

#[cfg(test)]
mod agent_inventory_tests {
    use super::*;

    #[test]
    fn agents_command_requests_read_only_workspace_inventory() {
        let parsed = Cli::try_parse_from(["usagi", "session", "agents"]).unwrap();
        let command = parsed.command.unwrap();
        assert!(matches!(
            command,
            Command::Session {
                json: false,
                command: SessionCommand::Agents
            }
        ));
        let (outcome, _) = execute(command);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::Agents,
                    ..
                },
                format: DaemonOutputFormat::Human,
            }
        ));
    }
}

struct Clean {
    forget: Option<PathBuf>,
    apply: bool,
    force: bool,
}

impl Run for Clean {
    fn run(&self, _out: &mut dyn Write) -> io::Result<RunOutcome> {
        if let Some(path) = &self.forget {
            return Ok(RunOutcome::ForgetWorkspace {
                path: path.clone(),
                apply: self.apply,
            });
        }
        Ok(RunOutcome::Clean {
            apply: self.apply,
            force: self.force,
        })
    }
}

struct DaemonEntry {
    command: DaemonCommand,
}

impl Run for DaemonEntry {
    fn run(&self, _out: &mut dyn Write) -> io::Result<RunOutcome> {
        Ok(match self.command.clone() {
            DaemonCommand::Replace { force } => RunOutcome::RequestDaemonReplacement { force },
            DaemonCommand::SyncAfterUpdate { restart_agents } => {
                RunOutcome::SyncDaemonAfterUpdate { restart_agents }
            }
            command => RunOutcome::LaunchDaemon(command),
        })
    }
}

struct McpEntry;

impl Run for McpEntry {
    fn run(&self, _out: &mut dyn Write) -> io::Result<RunOutcome> {
        Ok(RunOutcome::LaunchMcp)
    }
}

struct Session {
    json: bool,
    command: SessionCommand,
}

fn build_session_create_payload(
    name: Option<&str>,
    role: Option<&str>,
    base_ref: Option<&str>,
    pr: Option<&str>,
    issue: Option<&str>,
) -> io::Result<serde_json::Value> {
    use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};

    if name.is_none() && pr.is_none() && issue.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session name is required unless --pr or --issue is specified",
        ));
    }
    let mut payload = serde_json::json!({"role": role});
    if let Some(name) = name {
        payload["name"] = serde_json::json!(name);
    }
    if let Some(base_ref) = base_ref {
        payload["base_ref"] = serde_json::json!(base_ref);
    }
    if let Some(pr) = pr {
        let parsed = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, pr)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        payload["pr"] = serde_json::json!(parsed.wire_value());
    }
    if let Some(issue) = issue {
        let parsed = GitHubSourceRef::parse(GitHubSourceKind::Issue, issue)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        payload["issue"] = serde_json::json!(parsed.wire_value());
    }
    Ok(payload)
}

fn build_session_sleep_payload(name: Option<&str>, all: bool) -> io::Result<serde_json::Value> {
    if all {
        return Ok(serde_json::json!({"all": true}));
    }
    let Some(name) = name else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "session name is required unless --all is specified",
        ));
    };
    Ok(serde_json::json!({"name": name}))
}

fn build_resume_exact_outcome(
    target: &str,
    headless_prompt: Option<&str>,
    format: DaemonOutputFormat,
) -> io::Result<RunOutcome> {
    let target = serde_json::from_str(target).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "resume target must be a valid exact-target JSON object",
        )
    })?;
    if let Some(prompt) = headless_prompt {
        if prompt.trim().is_empty() || prompt.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "headless resume prompt must not be empty or contain NUL",
            ));
        }
        return Ok(RunOutcome::DaemonRequest {
            request: DaemonRequest::ResumeAgentHeadless {
                operation_id: usagi_core::domain::id::OperationId::new().as_str(),
                target,
                prompt: prompt.to_owned(),
                caller_context: None,
            },
            format,
        });
    }
    Ok(RunOutcome::DaemonRequest {
        request: DaemonRequest::ResumeAgent {
            operation_id: usagi_core::domain::id::OperationId::new().as_str(),
            target,
            caller_context: None,
        },
        format,
    })
}

fn build_resume_inventory_outcome(
    workspace_id: Option<&str>,
    format: DaemonOutputFormat,
) -> io::Result<RunOutcome> {
    let Some(workspace_id) = workspace_id else {
        return Ok(RunOutcome::CurrentWorkspaceResumeInventory { format });
    };
    let workspace = usagi_core::domain::id::WorkspaceId::parse(workspace_id).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace_id must be a canonical resource ID",
        )
    })?;
    Ok(RunOutcome::DaemonRequest {
        request: DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        },
        format,
    })
}

impl Run for Session {
    fn run(&self, _out: &mut dyn Write) -> io::Result<RunOutcome> {
        let default_format = if self.json {
            DaemonOutputFormat::Json
        } else {
            DaemonOutputFormat::Human
        };
        let (action, payload, format) = match &self.command {
            SessionCommand::List => (
                SessionAction::List,
                serde_json::json!({}),
                if self.json {
                    DaemonOutputFormat::Json
                } else {
                    DaemonOutputFormat::SessionList
                },
            ),
            SessionCommand::Overview => (
                SessionAction::Overview,
                serde_json::json!({"change_summary": true}),
                if self.json {
                    DaemonOutputFormat::Json
                } else {
                    DaemonOutputFormat::SessionOverview
                },
            ),
            SessionCommand::Agents => {
                (SessionAction::Agents, serde_json::json!({}), default_format)
            }
            SessionCommand::Create {
                name,
                role,
                base_ref,
                pr,
                issue,
            } => (
                SessionAction::Create,
                build_session_create_payload(
                    name.as_deref(),
                    role.as_deref(),
                    base_ref.as_deref(),
                    pr.as_deref(),
                    issue.as_deref(),
                )?,
                default_format,
            ),
            SessionCommand::Remove {
                name,
                force,
                purge_orphan,
            } => (
                SessionAction::Remove,
                serde_json::json!({
                    "name": name,
                    "force": force,
                    "purge_orphan": purge_orphan,
                }),
                default_format,
            ),
            SessionCommand::Sleep { name, all } => (
                SessionAction::Sleep,
                build_session_sleep_payload(name.as_deref(), *all)?,
                default_format,
            ),
            SessionCommand::KeepAlive { name, off } => (
                SessionAction::KeepAlive,
                serde_json::json!({"name": name, "keep_alive": !off}),
                default_format,
            ),
            SessionCommand::Cache { apply, status } => (
                SessionAction::Cache,
                serde_json::json!({"apply": apply, "status": status}),
                default_format,
            ),
            SessionCommand::ResumeExact {
                target,
                headless_prompt,
            } => {
                return build_resume_exact_outcome(
                    target,
                    headless_prompt.as_deref(),
                    default_format,
                );
            }
            SessionCommand::ResumeInventory { workspace_id } => {
                return build_resume_inventory_outcome(workspace_id.as_deref(), default_format);
            }
            SessionCommand::Prompt { name, prompt, mode } => (
                SessionAction::Prompt,
                serde_json::json!({"name": name, "prompt": prompt, "mode": mode.as_str()}),
                default_format,
            ),
        };
        Ok(RunOutcome::DaemonRequest {
            request: DaemonRequest::Session {
                action,
                operation_id: usagi_core::domain::id::OperationId::new().as_str(),
                payload,
            },
            format,
        })
    }
}

/// コマンドを dispatch してハンドラを実行し、結果と出力文字列を得るテストヘルパ。
/// `commands` / `hooks` 双方のハンドラテストから使い、`Command::into_handler` の各アームを被覆する。
#[cfg(test)]
pub(crate) fn execute(command: Command) -> (RunOutcome, String) {
    let mut out = Vec::new();
    let outcome = command.into_handler("9.9.9").run(&mut out).unwrap();
    (outcome, String::from_utf8(out).unwrap())
}

/// CLI 面のエントリポイント。`args`（プログラム名を含む argv）を解析し、
/// 対応するハンドラを実行して、CLI 完了または TUI 起動要求を返す。
///
/// 出力は注入された `out` / `err` に書く（合成ルートが実 stdout / stderr を束ねる）。
/// clap の `--help` / `--version` は `out` に、使い方エラーは `err` に出す慣習に従う。
///
/// `args` は `OsString` の具体型で受ける（ジェネリックにすると呼び出し側の
/// イテレータ型ごとに単相化が増え、テストで到達しない実体がカバレッジを下げるため）。
/// `version` は `--version` と `version` サブコマンドに載せる配布 version（合成ルートが注入する）。
/// 合成ルートは `std::env::args_os().collect()` と自身の version を渡す。
///
/// # Errors
///
/// `out` / `err` への書き込み、またはハンドラの実行に失敗した場合、そのエラーを返す。
///
/// # Panics
///
/// 解析済み `ArgMatches` を `Cli` に戻す変換に失敗した場合に panic する。matches は
/// 直前に `Cli::command()` から生成したコマンド定義で解析したものなので、実際には起きない。
pub fn run(
    args: Vec<OsString>,
    version: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<RunOutcome> {
    let command = Cli::command().version(version.to_owned());
    let matches = match command.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(e) => {
            // clap の --help / --version は stdout、使い方エラーは stderr に出す慣習に従う。
            let rendered = e.render();
            if e.use_stderr() {
                write!(err, "{rendered}")?;
            } else {
                write!(out, "{rendered}")?;
            }
            return Ok(RunOutcome::Exit(e.exit_code()));
        }
    };
    // matches は Cli::command() から得たものなので、Cli への変換は常に成功する。
    let cli =
        Cli::from_arg_matches(&matches).expect("matches from Cli::command() は Cli に変換できる");
    if let Some(command) = cli.command {
        command.into_handler(version).run(out)
    } else {
        Ok(RunOutcome::LaunchTui(TuiRequest::Welcome))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Cli, Command, DaemonCommand, DaemonOutputFormat, PromptModeArg, Run, RunOutcome, Session,
        SessionCommand, Shell, TuiRequest, run,
    };
    use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

    /// `&str` の並びを `run` が受け取る argv（`Vec<OsString>`）に変換する。
    fn argv(tokens: &[&str]) -> Vec<std::ffi::OsString> {
        tokens.iter().map(std::ffi::OsString::from).collect()
    }

    /// オプションなしのサブコマンドを解析できる。
    #[test]
    fn parses_simple_subcommands() {
        assert!(matches!(
            Cli::try_parse_from(["usagi", "hop"]).unwrap().command,
            Some(Command::Hop)
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "config"]).unwrap().command,
            Some(Command::Config)
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "doctor"]).unwrap().command,
            Some(Command::Doctor { fix: false })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "clean"]).unwrap().command,
            Some(Command::Clean {
                forget: None,
                dry_run: false,
                apply: false,
                force: false
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "update"]).unwrap().command,
            Some(Command::Update {
                select_version: false,
                restart_agents: false,
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "update", "-v"])
                .unwrap()
                .command,
            Some(Command::Update {
                select_version: true,
                restart_agents: false,
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "version"]).unwrap().command,
            Some(Command::Version)
        ));
    }

    #[test]
    fn doctor_and_daemon_restart_keep_diagnosis_and_lifecycle_flags_separate() {
        assert!(matches!(
            Cli::try_parse_from(["usagi", "update", "-v", "--restart-agents"])
                .unwrap()
                .command,
            Some(Command::Update {
                select_version: true,
                restart_agents: true
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "daemon", "sync-after-update", "--restart-agents"])
                .unwrap()
                .command,
            Some(Command::Daemon {
                command: Some(DaemonCommand::SyncAfterUpdate {
                    restart_agents: true
                })
            })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "doctor", "--fix"])
                .unwrap()
                .command,
            Some(Command::Doctor { fix: true })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "daemon", "restart", "--restart-agents", "--force"])
                .unwrap()
                .command,
            Some(Command::Daemon {
                command: Some(DaemonCommand::Restart {
                    restart_agents: true,
                    force: true,
                })
            })
        ));
        assert!(Cli::try_parse_from(["usagi", "doctor", "--restart-agents"]).is_err());
        assert!(Cli::try_parse_from(["usagi", "doctor", "--fix", "--force"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["usagi", "daemon", "sync-after-update"])
                .unwrap()
                .command,
            Some(Command::Daemon {
                command: Some(DaemonCommand::SyncAfterUpdate {
                    restart_agents: false
                })
            })
        ));
        let help = Cli::try_parse_from(["usagi", "daemon", "--help"])
            .unwrap_err()
            .to_string();
        assert!(!help.contains("sync-after-update"));
        assert!(!help.contains("continue-update"));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "daemon", "continue-update"])
                .unwrap()
                .command,
            Some(Command::Daemon {
                command: Some(DaemonCommand::ContinueUpdate)
            })
        ));
    }

    /// 内部フックコマンド（ヘルプ非表示だが実行可能）も解析できる。
    #[test]
    fn parses_hidden_internal_commands() {
        assert!(matches!(
            Cli::try_parse_from(["usagi", "guard-workspace"])
                .unwrap()
                .command,
            Some(Command::GuardWorkspace)
        ));
        let cli = Cli::try_parse_from(["usagi", "agent-phase", "ended"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::AgentPhase { phase, hook_event: None }) if phase == "ended"
        ));
        let cli = Cli::try_parse_from([
            "usagi",
            "agent-phase",
            "running",
            "--hook-event",
            "PreInvocation",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::AgentPhase {
                phase,
                hook_event: Some(event),
            }) if phase == "running" && event == "PreInvocation"
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "codex-session-capture"])
                .unwrap()
                .command,
            Some(Command::CodexSessionCapture)
        ));
    }

    /// daemon/MCP も通常 command と同じ clap tree を通り、typed な起動要求になる。
    #[test]
    fn special_entries_return_typed_launch_requests() {
        for (tokens, expected) in [
            (&["usagi", "daemon"][..], DaemonCommand::Start),
            (
                &["usagi", "daemon", "serve"][..],
                DaemonCommand::Serve { standby: false },
            ),
            (
                &["usagi", "daemon", "serve", "--standby"][..],
                DaemonCommand::Serve { standby: true },
            ),
            (
                &["usagi", "daemon", "bootstrap-broker"][..],
                DaemonCommand::BootstrapBroker,
            ),
            (&["usagi", "daemon", "start"][..], DaemonCommand::Start),
            (&["usagi", "daemon", "status"][..], DaemonCommand::Status),
            (
                &["usagi", "daemon", "stop"][..],
                DaemonCommand::Stop { force: false },
            ),
            (
                &["usagi", "daemon", "stop", "--force"][..],
                DaemonCommand::Stop { force: true },
            ),
            (
                &["usagi", "daemon", "restart"][..],
                DaemonCommand::Restart {
                    restart_agents: false,
                    force: false,
                },
            ),
            (
                &["usagi", "daemon", "restart", "--force"][..],
                DaemonCommand::Restart {
                    restart_agents: false,
                    force: true,
                },
            ),
            (
                &["usagi", "daemon", "restart", "--restart-agents", "--force"][..],
                DaemonCommand::Restart {
                    restart_agents: true,
                    force: true,
                },
            ),
            (
                &["usagi", "daemon", "install-service"][..],
                DaemonCommand::InstallService,
            ),
            (
                &["usagi", "daemon", "uninstall-service"][..],
                DaemonCommand::UninstallService,
            ),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run(argv(tokens), "9.9.9", &mut out, &mut err).unwrap();
            assert_eq!(outcome, RunOutcome::LaunchDaemon(expected));
            assert_eq!(out, [] as [u8; 0]);
            assert_eq!(err, [] as [u8; 0]);
        }
    }

    /// tenant retire も typed な daemon 起動要求になる。
    #[test]
    fn retire_entry_returns_typed_launch_request() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(
            argv(&["usagi", "daemon", "retire", "/tmp/work", "--force"]),
            "9.9.9",
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            outcome,
            RunOutcome::LaunchDaemon(DaemonCommand::Retire {
                path: std::path::PathBuf::from("/tmp/work"),
                force: true,
            })
        );
    }

    /// daemon replacement と MCP もそれぞれの typed な起動要求になる。
    #[test]
    fn replacement_and_mcp_entries_return_typed_launch_requests() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(
            argv(&["usagi", "daemon", "replace"]),
            "9.9.9",
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            outcome,
            RunOutcome::RequestDaemonReplacement { force: false }
        );
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(err, [] as [u8; 0]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(
            argv(&["usagi", "daemon", "replace", "--force"]),
            "9.9.9",
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(
            outcome,
            RunOutcome::RequestDaemonReplacement { force: true }
        );
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(err, [] as [u8; 0]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(argv(&["usagi", "mcp"]), "9.9.9", &mut out, &mut err).unwrap();
        assert_eq!(outcome, RunOutcome::LaunchMcp);
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(err, [] as [u8; 0]);
    }

    /// `open` は任意のパス、`completion` は `value_enum` を受け取る。
    #[test]
    fn parses_options() {
        assert!(matches!(
            Cli::try_parse_from(["usagi", "open"]).unwrap().command,
            Some(Command::Open { path: None })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "open", "/tmp/x"])
                .unwrap()
                .command,
            Some(Command::Open { path: Some(_) })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "completion", "zsh"])
                .unwrap()
                .command,
            Some(Command::Completion { shell: Shell::Zsh })
        ));
        assert!(matches!(
            Cli::try_parse_from(["usagi", "clean", "--apply", "--force"])
                .unwrap()
                .command,
            Some(Command::Clean {
                forget: None,
                dry_run: false,
                apply: true,
                force: true
            })
        ));
        assert!(Cli::try_parse_from(["usagi", "clean", "--force"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["usagi", "clean", "--dry-run"])
                .unwrap()
                .command,
            Some(Command::Clean {
                forget: None,
                dry_run: true,
                apply: false,
                force: false
            })
        ));
        assert!(Cli::try_parse_from(["usagi", "clean", "--dry-run", "--apply"]).is_err());
        assert!(
            Cli::try_parse_from(["usagi", "session", "remove", "orphan", "--purge-orphan"])
                .is_err()
        );
        assert!(matches!(
            Cli::try_parse_from([
                "usagi",
                "session",
                "remove",
                "orphan",
                "--force",
                "--purge-orphan"
            ])
            .unwrap()
            .command,
            Some(Command::Session {
                json: false,
                command: SessionCommand::Remove {
                    name,
                    force: true,
                    purge_orphan: true,
                },
            }) if name == "orphan"
        ));
    }

    #[test]
    fn clean_forget_help_explains_the_scope_before_removal() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let result = run(
            argv(&["usagi", "clean", "--help"]),
            "test",
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(result, RunOutcome::Exit(0));
        assert_eq!(err, Vec::<u8>::new());
        let help = String::from_utf8(out).unwrap();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("--forget <PATH>"));
        assert!(help.contains("all sessions, Memory, history and verified workspace settings"));
        assert!(help.contains("Keeps source files, Git branches and worktrees"));
        assert!(help.contains("Use --apply to delete"));
    }

    #[test]
    fn clean_forget_routes_only_one_explicit_path_and_requires_apply_for_removal() {
        for (flags, apply) in [
            (vec!["--forget", "project name"], false),
            (vec!["--forget", "project name", "--dry-run"], false),
            (vec!["--apply", "--forget", "project name"], true),
        ] {
            let command = Cli::try_parse_from(["usagi", "clean"].into_iter().chain(flags))
                .unwrap()
                .command
                .unwrap();
            let (outcome, output) = super::execute(command);
            assert_eq!(
                outcome,
                RunOutcome::ForgetWorkspace {
                    path: "project name".into(),
                    apply
                }
            );
            assert_eq!(output, "");
        }
        for flags in [
            vec!["--forget"],
            vec!["--forget", ""],
            vec!["--forget", "--apply"],
            vec!["--forget", "one", "two"],
            vec!["--forget", "one", "--forget", "two"],
            vec!["--forget", "one", "--dry-run", "--apply"],
            vec!["--forget", "one", "--apply", "--force"],
            vec!["--apply", "--force", "--forget", "one"],
        ] {
            assert!(Cli::try_parse_from(["usagi", "clean"].into_iter().chain(flags)).is_err());
        }
    }

    #[test]
    fn clean_becomes_a_typed_composition_request() {
        let (dry_run, output) = super::execute(Command::Clean {
            forget: None,
            dry_run: false,
            apply: false,
            force: false,
        });
        assert_eq!(
            dry_run,
            RunOutcome::Clean {
                apply: false,
                force: false
            }
        );
        assert_eq!(output, "");

        let (apply, _) = super::execute(Command::Clean {
            forget: None,
            dry_run: false,
            apply: true,
            force: true,
        });
        assert_eq!(
            apply,
            RunOutcome::Clean {
                apply: true,
                force: true
            }
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One table verifies every session command and both exact-resume wire modes.
    fn session_commands_become_daemon_requests() {
        for (argv, action) in [
            (
                ["usagi", "session", "create", "a"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Create,
            ),
            (
                ["usagi", "session", "remove", "a"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Remove,
            ),
            (
                ["usagi", "session", "sleep", "a"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Sleep,
            ),
            (
                ["usagi", "session", "cache"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Cache,
            ),
            (
                ["usagi", "session", "cache", "--apply"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Cache,
            ),
            (
                ["usagi", "session", "list"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::List,
            ),
            (
                ["usagi", "session", "cache", "--status"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Cache,
            ),
            (
                ["usagi", "session", "prompt", "a", "hi"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Prompt,
            ),
            (
                ["usagi", "session", "prompt", "a", "hi", "--mode", "queue"].as_slice(),
                usagi_core::infrastructure::ipc::SessionAction::Prompt,
            ),
        ] {
            let parsed = Cli::try_parse_from(argv).unwrap().command.unwrap();
            let (request, _) = super::execute(parsed);
            assert!(matches!(
                request,
                RunOutcome::DaemonRequest {
                    request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                        action: actual,
                        ..
                    },
                    ..
                } if actual == action
            ));
        }
        assert!(matches!(
            SessionCommand::Create {
                name: Some("a".into()),
                role: None,
                base_ref: None,
                pr: None,
                issue: None,
            },
            SessionCommand::Create { .. }
        ));

        let target = usagi_core::domain::agent::AgentResumeTarget {
            continuation: usagi_core::domain::id::AgentContinuationRef::new(),
            source: usagi_core::domain::id::AgentResumeSourceId::new(),
            workspace_id: usagi_core::domain::id::WorkspaceId::new(),
            session_id: None,
            worktree_id: usagi_core::domain::id::WorktreeId::new(),
            runtime_id: usagi_core::domain::id::AgentRuntimeId::new(),
            adapter_revision: 1,
        };
        let (exact, _) = super::execute(Command::Session {
            json: false,
            command: SessionCommand::ResumeExact {
                target: serde_json::to_string(&target).unwrap(),
                headless_prompt: None,
            },
        });
        assert!(matches!(
            exact,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::ResumeAgent {
                    target: actual,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if actual == target
        ));
        let target_json = serde_json::to_string(&target).unwrap();
        for literal in [
            "next AGY turn",
            "--version",
            "--version\ncontinue the same thread",
        ] {
            let parsed = Cli::try_parse_from([
                "usagi",
                "session",
                "resume-exact",
                &target_json,
                "--headless-prompt",
                literal,
            ])
            .unwrap()
            .command
            .unwrap();
            let (headless, _) = super::execute(parsed);
            assert!(matches!(
                headless,
                RunOutcome::DaemonRequest {
                    request: usagi_core::infrastructure::ipc::DaemonRequest::ResumeAgentHeadless {
                        prompt,
                        ..
                    },
                    format: DaemonOutputFormat::Human,
                } if prompt == literal
            ));
        }
        let (inventory, _) = super::execute(Command::Session {
            json: false,
            command: SessionCommand::ResumeInventory {
                workspace_id: Some(target.workspace_id.to_string()),
            },
        });
        assert!(matches!(
            inventory,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::AgentInventory {
                    workspace,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if workspace == target.workspace_id
        ));
        let (current_inventory, _) = super::execute(
            Cli::try_parse_from(["usagi", "session", "resume-inventory", "--json"])
                .unwrap()
                .command
                .unwrap(),
        );
        assert_eq!(
            current_inventory,
            RunOutcome::CurrentWorkspaceResumeInventory {
                format: DaemonOutputFormat::Json,
            }
        );

        for command in [
            SessionCommand::ResumeExact {
                target: "not-json".into(),
                headless_prompt: None,
            },
            SessionCommand::ResumeExact {
                target: target_json.clone(),
                headless_prompt: Some("   ".into()),
            },
            SessionCommand::ResumeExact {
                target: target_json,
                headless_prompt: Some("bad\0prompt".into()),
            },
            SessionCommand::ResumeInventory {
                workspace_id: Some("not-a-resource-id".into()),
            },
        ] {
            assert_eq!(
                Session {
                    json: false,
                    command,
                }
                .run(&mut Vec::new())
                .unwrap_err()
                .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn session_overview_requests_changes_in_both_formats() {
        for (flag, expected) in [
            (None, DaemonOutputFormat::SessionOverview),
            (Some("--json"), DaemonOutputFormat::Json),
        ] {
            let args = ["usagi", "session", "overview"].into_iter().chain(flag);
            let (request, _) = super::execute(Cli::try_parse_from(args).unwrap().command.unwrap());
            assert!(matches!(
                request,
                RunOutcome::DaemonRequest {
                    request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                        action: usagi_core::infrastructure::ipc::SessionAction::Overview,
                        payload,
                        ..
                    },
                    format,
                } if format == expected && payload == serde_json::json!({"change_summary":true})
            ));
        }
    }

    #[test]
    fn session_create_role_flag_is_forwarded_as_identity_only() {
        let parsed = Cli::try_parse_from([
            "usagi",
            "session",
            "create",
            "review-auth",
            "--role",
            "reviewer",
        ])
        .unwrap()
        .command
        .unwrap();
        let (outcome, _) = super::execute(parsed);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Create,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({"name":"review-auth", "role":"reviewer"})
        ));

        let parsed = Cli::try_parse_from([
            "usagi",
            "session",
            "create",
            "remote-fix",
            "--base",
            "refs/remotes/origin/main",
            "--json",
        ])
        .unwrap()
        .command
        .unwrap();
        let (outcome, _) = super::execute(parsed);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Create,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Json,
            } if payload == serde_json::json!({
                "name":"remote-fix",
                "role":null,
                "base_ref":"refs/remotes/origin/main"
            })
        ));
    }

    #[test]
    fn session_create_pr_and_issue_flags_validate_and_forward() {
        let parsed_pr = Cli::try_parse_from(["usagi", "session", "create", "--pr", "#42"])
            .unwrap()
            .command
            .unwrap();
        let (outcome, _) = super::execute(parsed_pr);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Create,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({"role": null, "pr": "42"})
        ));

        let parsed_issue = Cli::try_parse_from([
            "usagi",
            "session",
            "create",
            "custom-bug",
            "--issue",
            "https://github.com/kkyosuke/usagi/issues/77",
        ])
        .unwrap()
        .command
        .unwrap();
        let (outcome, _) = super::execute(parsed_issue);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Create,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({
                "name": "custom-bug",
                "role": null,
                "issue": "https://github.com/kkyosuke/usagi/issues/77"
            })
        ));

        let parsed = Cli::try_parse_from(["usagi", "session", "create", "--issue", "77"])
            .unwrap()
            .command
            .unwrap();
        let (outcome, _) = super::execute(parsed);
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Create,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({
                "role": null,
                "issue": "77"
            })
        ));
    }

    #[test]
    fn session_create_pr_and_issue_rejects_invalid_combinations() {
        // Conflicting flag combinations are rejected by clap.
        assert!(
            Cli::try_parse_from(["usagi", "session", "create", "--pr", "1", "--issue", "2"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "usagi",
                "session",
                "create",
                "--pr",
                "1",
                "--base",
                "refs/heads/main"
            ])
            .is_err()
        );

        // Missing name + source, or malformed pr/issue reference fails with InvalidInput.
        for command in [
            SessionCommand::Create {
                name: None,
                role: None,
                base_ref: None,
                pr: None,
                issue: None,
            },
            SessionCommand::Create {
                name: None,
                role: None,
                base_ref: None,
                pr: Some("not-a-pr".into()),
                issue: None,
            },
            SessionCommand::Create {
                name: None,
                role: None,
                base_ref: None,
                pr: None,
                issue: Some("https://github.com/o/r/pull/1".into()),
            },
        ] {
            assert_eq!(
                Session {
                    json: false,
                    command,
                }
                .run(&mut Vec::new())
                .unwrap_err()
                .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn session_remove_forwards_explicit_orphan_purge_intent() {
        let parsed = Cli::try_parse_from([
            "usagi",
            "session",
            "remove",
            "stale",
            "--force",
            "--purge-orphan",
        ])
        .unwrap()
        .command
        .unwrap();
        let (outcome, _) = super::execute(parsed);

        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: usagi_core::infrastructure::ipc::DaemonRequest::Session {
                    action: usagi_core::infrastructure::ipc::SessionAction::Remove,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({
                "name":"stale",
                "force":true,
                "purge_orphan":true
            })
        ));
    }

    /// TUI を開くコマンドは、解析済み引数を保った起動要求を返す。
    #[test]
    fn run_returns_tui_requests_without_output() {
        for (tokens, expected) in [
            (&["usagi", "hop"][..], TuiRequest::Welcome),
            (&["usagi", "open"][..], TuiRequest::Workspace { path: None }),
            (
                &["usagi", "open", "/tmp/x"][..],
                TuiRequest::Workspace {
                    path: Some("/tmp/x".into()),
                },
            ),
            (&["usagi", "config"][..], TuiRequest::Config),
            (&["usagi", "doctor"][..], TuiRequest::Doctor { fix: false }),
            (
                &["usagi", "doctor", "--fix"][..],
                TuiRequest::Doctor { fix: true },
            ),
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run(argv(tokens), "9.9.9", &mut out, &mut err).unwrap();
            assert_eq!(outcome, RunOutcome::LaunchTui(expected));
            assert_eq!(out, [] as [u8; 0]);
            assert_eq!(err, [] as [u8; 0]);
        }
    }

    /// サブコマンドなしは副作用を起こさず Welcome TUI の起動要求を返す。
    #[test]
    fn run_without_subcommand_returns_welcome_request() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(argv(&["usagi"]), "9.9.9", &mut out, &mut err).unwrap();
        assert_eq!(outcome, RunOutcome::LaunchTui(TuiRequest::Welcome));
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(err, [] as [u8; 0]);
    }

    /// `--help` は `out` に出て終了コード 0。
    #[test]
    fn run_help_goes_to_stdout() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(argv(&["usagi", "--help"]), "9.9.9", &mut out, &mut err).unwrap();
        assert_eq!(outcome, RunOutcome::Exit(0));
        assert_eq!(err, [] as [u8; 0]);
        assert_ne!(out, [] as [u8; 0]);
    }

    /// daemon service の help は実装済みの macOS / Linux を両方示す。
    #[test]
    fn daemon_service_help_names_both_supported_platforms() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(
            argv(&["usagi", "daemon", "--help"]),
            "9.9.9",
            &mut out,
            &mut err,
        )
        .unwrap();
        let help = String::from_utf8(out).unwrap();

        assert_eq!(outcome, RunOutcome::Exit(0));
        assert_eq!(err, [] as [u8; 0]);
        assert!(help.contains("Install the macOS `LaunchAgent` / Linux systemd user service"));
        assert!(help.contains("Uninstall the macOS `LaunchAgent` / Linux systemd user service"));
    }

    /// `--version` フラグと `version` サブコマンドはどちらも注入された配布 version を出す。
    #[test]
    fn run_reports_injected_version() {
        for tokens in [&["usagi", "--version"][..], &["usagi", "version"][..]] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run(argv(tokens), "9.9.9", &mut out, &mut err).unwrap();
            assert_eq!(outcome, RunOutcome::Exit(0));
            assert_eq!(err, [] as [u8; 0]);
            assert!(String::from_utf8(out).unwrap().contains("9.9.9"));
        }
    }

    #[test]
    fn run_dispatches_update_and_preserves_its_output() {
        for flag in ["-v", "--select-version"] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run(
                argv(&["usagi", "update", flag]),
                "9.9.9",
                &mut out,
                &mut err,
            )
            .unwrap();
            assert!(matches!(outcome, RunOutcome::SelfUpdate { .. }));
            assert!(String::from_utf8(out).unwrap().contains("リリースを選んで"));
            assert_eq!(err, [] as [u8; 0]);
        }
    }

    /// 不正なコマンドは `err` に出て非 0 終了。
    #[test]
    fn run_reports_unknown_command_on_stderr() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let outcome = run(
            argv(&["usagi", "nope-not-a-command"]),
            "9.9.9",
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(outcome, RunOutcome::Exit(2));
        assert_eq!(out, [] as [u8; 0]);
        assert_ne!(err, [] as [u8; 0]);
    }

    /// 余分な引数と未知 daemon verb は clap の使い方エラーになり、起動要求へ到達しない。
    #[test]
    fn run_rejects_invalid_arguments_without_launching() {
        for tokens in [
            &["usagi", "hop", "extra"][..],
            &["usagi", "open", "one", "two"][..],
            &["usagi", "config", "extra"][..],
            &["usagi", "doctor", "extra"][..],
            &["usagi", "daemon", "bogus"][..],
            &["usagi", "daemon", "status", "extra"][..],
            &["usagi", "mcp", "extra"][..],
        ] {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let outcome = run(argv(tokens), "9.9.9", &mut out, &mut err).unwrap();
            assert_eq!(outcome, RunOutcome::Exit(2));
            assert_eq!(out, [] as [u8; 0]);
            assert!(String::from_utf8(err).unwrap().contains("Usage:"));
        }
    }

    /// clap が派生する update / 補助メタデータ関数も実行して被覆する
    /// （parse だけでは通らない `*_for_update` / `has_subcommand` 系を明示的に叩く）。
    #[test]
    fn exercises_clap_generated_metadata() {
        let _ = Cli::command_for_update();

        assert!(
            Command::augment_subcommands_for_update(clap::Command::new("usagi")).has_subcommands()
        );
        assert!(Command::has_subcommand("hop"));
        assert!(Command::has_subcommand("open"));
        assert!(!Command::has_subcommand("nope"));

        // FromArgMatches の update 経路。
        let matches = Cli::command()
            .try_get_matches_from(["usagi", "config"])
            .unwrap();
        let mut cli = Cli::from_arg_matches(&matches).unwrap();
        cli.update_from_arg_matches(&matches).unwrap();
        assert!(matches!(cli.command, Some(Command::Config)));

        // ValueEnum の派生メタデータ。
        assert_eq!(Shell::value_variants().len(), 5);
        assert!(Shell::Bash.to_possible_value().is_some());
        assert_eq!(PromptModeArg::value_variants().len(), 2);
        assert!(PromptModeArg::Live.to_possible_value().is_some());
        assert!(PromptModeArg::Queue.to_possible_value().is_some());
        assert_eq!(PromptModeArg::Live, PromptModeArg::Live);
        assert!(format!("{:?}", PromptModeArg::Queue).contains("Queue"));
        assert_eq!(DaemonOutputFormat::Human, DaemonOutputFormat::Human);
        assert!(format!("{:?}", DaemonOutputFormat::SessionList).contains("SessionList"));

        // CLI/TUI 境界型の derive された Clone / Debug / PartialEq を実行する。
        let request = TuiRequest::Workspace {
            path: Some("/tmp/x".into()),
        };
        assert_eq!(request.clone(), request);
        assert!(format!("{request:?}").contains("Workspace"));
        let outcome = RunOutcome::LaunchTui(TuiRequest::Doctor { fix: false });
        assert_eq!(outcome.clone(), outcome);
        assert!(format!("{outcome:?}").contains("Doctor"));
    }

    #[test]
    fn session_keep_alive_and_sleep_all_validate_and_forward() {
        use usagi_core::infrastructure::ipc::{DaemonRequest, SessionAction};

        let on = Cli::try_parse_from(["usagi", "session", "keep-alive", "worker"])
            .unwrap()
            .command
            .unwrap();
        let mut out = Vec::new();
        let outcome = on.into_handler("9.9.9").run(&mut out).unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::KeepAlive,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({"name": "worker", "keep_alive": true})
        ));

        let off = Cli::try_parse_from(["usagi", "session", "keep-alive", "worker", "--off"])
            .unwrap()
            .command
            .unwrap();
        let outcome = off.into_handler("9.9.9").run(&mut out).unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::KeepAlive,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({"name": "worker", "keep_alive": false})
        ));

        let sleep_all = Cli::try_parse_from(["usagi", "session", "sleep", "--all"])
            .unwrap()
            .command
            .unwrap();
        let outcome = sleep_all.into_handler("9.9.9").run(&mut out).unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::Sleep,
                    payload,
                    ..
                },
                format: DaemonOutputFormat::Human,
            } if payload == serde_json::json!({"all": true})
        ));

        let list_json = Cli::try_parse_from(["usagi", "session", "list", "--json"])
            .unwrap()
            .command
            .unwrap();
        let outcome = list_json.into_handler("9.9.9").run(&mut out).unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::List,
                    ..
                },
                format: DaemonOutputFormat::Json,
            }
        ));

        let list_human = Cli::try_parse_from(["usagi", "session", "list"])
            .unwrap()
            .command
            .unwrap();
        let outcome = list_human.into_handler("9.9.9").run(&mut out).unwrap();
        assert!(matches!(
            outcome,
            RunOutcome::DaemonRequest {
                request: DaemonRequest::Session {
                    action: SessionAction::List,
                    ..
                },
                format: DaemonOutputFormat::SessionList,
            }
        ));

        // Bare `session sleep` without name or --all fails with InvalidInput.
        let bare = Cli::try_parse_from(["usagi", "session", "sleep"])
            .unwrap()
            .command
            .unwrap();
        let err = bare.into_handler("9.9.9").run(&mut out).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        // `session sleep alpha --all` conflicts at clap parse time.
        assert!(Cli::try_parse_from(["usagi", "session", "sleep", "alpha", "--all"]).is_err());
    }
}
