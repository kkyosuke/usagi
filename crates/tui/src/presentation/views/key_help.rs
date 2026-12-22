//! Contextual keyboard-help overlay.
//!
//! The input classifier owns the physical aliases for Help. This view owns only
//! the currently usable command vocabulary and renders it over an already-built
//! frame, so opening help cannot mutate the surface it describes.

use crate::presentation::theme::{Color, Style};
use crate::presentation::widgets::modal;
use crate::usecase::terminal_input::{PrefixHelpScope, prefix_help_entries};

/// Frontmost interaction surface whose commands should be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    Welcome,
    Open,
    OpenUnregister,
    OpenCleanup,
    New,
    Config,
    EnvironmentEditor,
    WorkspaceEnvironmentEditor,
    SessionSetupEditor,
    CacheCleanupEditor,
    MissingWorkspace,
    Switch,
    Closeup,
    LiveTerminal,
    AddWorkspace,
    WorkspaceFinder,
    CommandPalette,
    Attention,
    KnowledgeSearch,
    Snippets,
    UnifiedSearch,
    OutputSearch,
    Overview,
    SessionOverview,
    CloseupActions,
    CreateSession,
    RenameSession,
    CreateSessionError,
    TerminalLaunchError,
    AgentLaunchError,
    ExitConfirmation,
    ForceRemove,
    CleanupQueue,
    RemoveSessions,
    RestorePlan,
    PullRequests,
    Artifacts,
    Preview,
    Diff,
    Scratchpad,
    RolesEditor,
    Daemon,
    DecisionList,
    DecisionAnswer,
    Organization,
    DirectorConsole,
    DirectorNew,
    RootShell,
    Garden,
}

impl Context {
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Open => "Open workspace",
            Self::OpenUnregister => "Unregister workspace",
            Self::OpenCleanup => "Cleanup registrations",
            Self::New => "New workspace",
            Self::Config => "Config",
            Self::EnvironmentEditor | Self::WorkspaceEnvironmentEditor => "Environment editor",
            Self::SessionSetupEditor => "Session setup editor",
            Self::CacheCleanupEditor => "Cache cleanup editor",
            Self::MissingWorkspace => "Missing workspace",
            Self::Switch => "Workspace switch",
            Self::Closeup => "Closeup",
            Self::LiveTerminal => "Live terminal",
            Self::AddWorkspace => "Add workspace",
            Self::WorkspaceFinder => "Project / session finder",
            Self::CommandPalette => "Sessions, tabs and commands",
            Self::Attention => "Attention list",
            Self::KnowledgeSearch => "Memory search",
            Self::Snippets => "Prompt snippets",
            Self::UnifiedSearch => "Unified search",
            Self::OutputSearch => "Terminal output search",
            Self::Overview => "Overview commands",
            Self::SessionOverview => "Session overview",
            Self::CloseupActions => "Closeup actions",
            Self::CreateSession => "Create session",
            Self::RenameSession => "Rename session",
            Self::CreateSessionError => "Create session error",
            Self::TerminalLaunchError => "Terminal launch error",
            Self::AgentLaunchError => "Agent launch error",
            Self::ExitConfirmation => "Exit confirmation",
            Self::ForceRemove => "Force remove",
            Self::CleanupQueue => "Cleanup queue",
            Self::RemoveSessions => "Remove sessions",
            Self::RestorePlan => "Restore workspace",
            Self::PullRequests => "Pull Requests",
            Self::Artifacts => "Artifacts",
            Self::Preview => "File preview",
            Self::Diff => "Git diff",
            Self::Scratchpad => "Scratchpad",
            Self::RolesEditor => "Roles editor",
            Self::Daemon => "Daemon control",
            Self::DecisionList => "Pending decisions",
            Self::DecisionAnswer => "Decision answer",
            Self::Organization => "Organization",
            Self::DirectorConsole => "Director Console",
            Self::DirectorNew => "New Conversation",
            Self::RootShell => "Workspace Shell",
            Self::Garden => "Session Garden",
        }
    }

    #[must_use]
    const fn workspace(self) -> bool {
        !matches!(
            self,
            Self::Welcome
                | Self::Open
                | Self::OpenUnregister
                | Self::OpenCleanup
                | Self::New
                | Self::Config
                | Self::EnvironmentEditor
                | Self::MissingWorkspace
        )
    }

    #[must_use]
    #[allow(clippy::too_many_lines)] // One exhaustive context-to-command catalog is easier to audit intact.
    pub const fn entries(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Welcome => &[
                ("↑/k  ↓/j", "select"),
                ("←/h  →/l", "Config / Quit"),
                ("Enter", "open selected item"),
                ("r / o / e / c", "Last projects / Open / Clone / Config"),
                ("q / Esc", "quit"),
            ],
            Self::Open => &[
                ("↑ / ↓", "select workspace"),
                ("type / paste", "edit filter"),
                ("Tab / Shift-Tab", "Projects / Recent / Directory"),
                ("Space", "mark project"),
                ("Ctrl-X", "review removal of project and usagi data"),
                ("C", "review missing projects (empty filter)"),
                (
                    "Enter",
                    "open project or review removal of a missing project",
                ),
                ("Esc", "back"),
            ],
            Self::OpenUnregister | Self::MissingWorkspace => &[
                ("← → / Tab / Shift-Tab", "choose remove or cancel"),
                ("Enter", "confirm selected choice"),
                ("y / n / Esc", "remove project data / cancel"),
            ],
            Self::OpenCleanup => &[
                ("← → / Tab / Shift-Tab", "choose clean or cancel"),
                ("Enter", "confirm selected choice"),
                ("y / n / Esc", "clear data of missing projects / cancel"),
            ],
            Self::New => &[
                ("↑ / ↓", "select field"),
                ("← / →", "mode or caret"),
                ("type / paste", "edit field"),
                ("Tab / Shift-Tab", "complete directory / previous field"),
                ("Enter / Esc", "create / back"),
            ],
            Self::Config => &[
                ("↑/k  ↓/j", "select setting"),
                ("←/h  →/l", "change value"),
                ("Enter", "open editor or save"),
                ("Esc", "back"),
            ],
            Self::EnvironmentEditor | Self::WorkspaceEnvironmentEditor => &[
                ("type / paste", "edit source"),
                ("arrows / Home / End", "move caret"),
                ("Enter", "newline / save"),
                ("Tab / Shift-Tab", "textarea / Save"),
                ("Ctrl-S", "save"),
                ("Esc", "cancel"),
            ],
            Self::SessionSetupEditor => &[
                ("type / paste", "edit commands"),
                ("arrows / Home / End", "move caret"),
                ("Enter", "newline / save"),
                ("Tab / Shift-Tab", "textarea / Save"),
                ("Ctrl-S", "save"),
                ("Esc", "cancel"),
            ],
            Self::CacheCleanupEditor => &[
                ("type / paste", "edit cache policy"),
                ("arrows / Home / End", "move caret"),
                ("Enter", "newline / save"),
                ("Tab / Shift-Tab", "textarea / Save"),
                ("Ctrl-S", "save"),
                ("Esc", "cancel"),
            ],
            Self::Switch => &[
                ("↑ / ↓", "select session"),
                ("P / N", "move session up / down"),
                ("← / →", "previous / next project"),
                ("Ctrl+Option+↑ / ↓", "previous / next session"),
                ("Ctrl+Option+← / →", "previous / next project"),
                ("Enter / t", "open Closeup"),
                ("f", "toggle session favorite"),
                ("k", "toggle session keep-alive"),
                ("s", "sleep selected session Agents"),
                ("r", "rename selected session"),
                ("Ctrl-A / Home", "new session"),
                ("n", "edit selected session memo"),
                (":", "Overview commands"),
                ("?", "keyboard shortcuts"),
                ("Ctrl-X", "force remove session"),
                ("Ctrl-Q", "leave / quit prompt"),
            ],
            Self::Closeup => &[
                ("a / t", "open Agent / Terminal"),
                ("Enter", "open Action menu"),
                ("Ctrl+Option+↑ / ↓", "previous / next session"),
                ("Ctrl+Option+← / →", "previous / next project"),
                ("Ctrl-O [ / ]", "select pane tab"),
                ("Ctrl-O { / }", "reorder pane tab"),
                ("Ctrl-O x / r", "close / resume tab"),
                ("Ctrl-O o", "back to Switch"),
                ("?", "keyboard shortcuts"),
            ],
            Self::LiveTerminal => &[
                ("type / paste", "send to terminal"),
                ("Ctrl-C / Ctrl-D", "interrupt / EOT"),
                ("Ctrl+Option+↑ / ↓", "previous / next session"),
                ("Ctrl+Option+← / →", "previous / next project"),
                ("Ctrl-O [ / ]", "select pane tab"),
                ("Ctrl-O { / }", "reorder pane tab"),
                ("Ctrl-O x", "close pane tab"),
                ("Ctrl-O ↑ / ↓ / End", "scroll / live bottom"),
                ("Ctrl-O o", "back to Switch"),
                ("Ctrl-O ?", "keyboard shortcuts"),
            ],
            Self::AddWorkspace => &[
                ("Tab / Shift-Tab", "registered / directory"),
                ("↑ / ↓", "select registered project"),
                ("type / paste", "edit filter or path"),
                ("←→ / Home / End / Del", "move caret or delete"),
                ("Space", "mark project"),
                ("Ctrl-X", "detach open project"),
                ("Enter / Esc", "add marked or highlighted / cancel"),
            ],
            Self::CommandPalette => &[
                ("type / paste", "filter by name, project and session"),
                ("↑ / ↓ · PgUp / PgDn", "select result"),
                ("← / → · Home / End", "move query caret"),
                ("Backspace / Delete", "edit query"),
                ("Enter", "open target or prepare command"),
                ("Esc / Ctrl-C", "cancel search"),
            ],
            Self::Attention => &[
                ("Tab / ← →", "Action needed / Updates / Since last check"),
                ("↑ / ↓ · PgUp / PgDn", "select item"),
                ("type / paste", "filter items"),
                ("Enter / Esc", "open target / close"),
            ],
            Self::KnowledgeSearch => &[
                ("type / paste", "search memory"),
                ("↑ / ↓ · PgUp / PgDn", "select result / scroll reader"),
                ("Enter", "open memory"),
                ("Ctrl-N / e", "new / edit (in reader)"),
                ("Ctrl-N (editing)", "keep draft under a new name"),
                ("Ctrl-S", "save memory"),
                ("Ctrl-X", "delete memory"),
                ("Ctrl-O m / Esc", "refresh / back or close"),
            ],
            Self::Snippets => &[
                ("type / paste", "filter snippets"),
                ("↑ / ↓ · PgUp / PgDn", "select snippet"),
                ("Enter", "insert into live terminal"),
                ("Ctrl-N / Ctrl-E", "new / edit snippet"),
                ("Ctrl-X", "delete snippet"),
                ("Ctrl-O e / Esc", "refresh / close"),
            ],
            Self::UnifiedSearch => &[
                ("type / paste", "search sessions, terminals and artifacts"),
                ("Tab / Shift-Tab", "switch search scope"),
                ("↑ / ↓ · PgUp / PgDn", "select result / scroll preview"),
                ("Enter", "open result"),
                ("Ctrl-O f / Esc", "refresh / back or close"),
            ],
            Self::OutputSearch => &[
                ("type / paste", "search retained terminal output"),
                ("↑ / ↓ · PgUp / PgDn", "select match"),
                ("Enter / Tab", "open match / re-search"),
                ("Esc", "close"),
            ],
            Self::WorkspaceFinder => &[
                ("↑ / ↓", "select project or session"),
                ("type / paste", "edit fuzzy filter"),
                ("←→ / Home / End / Del", "move caret or delete"),
                ("1 … 9", "open project directly (empty filter)"),
                ("Ctrl-X", "detach project row"),
                ("Enter / Esc", "open / cancel"),
            ],
            Self::Overview => &[
                ("↑ / ↓", "candidate / history"),
                ("← / →", "move caret"),
                ("type / paste", "edit command"),
                ("Tab / Enter", "complete / run"),
                ("Esc", "close"),
            ],
            Self::CloseupActions => &[
                ("↑ / ↓", "select action"),
                ("← / →", "collapse / expand"),
                ("type / paste", "edit arguments"),
                ("Tab / Enter", "complete / run"),
                ("Esc", "close"),
            ],
            Self::RenameSession => &[
                ("type / paste / Backspace", "edit display name"),
                ("Enter / Esc", "save / cancel"),
            ],
            Self::CreateSession => &[
                ("type / paste", "name, pr#N, issue#N, or GitHub URL"),
                ("↑ / ↓", "select base branch"),
                ("Tab / Shift-Tab", "select role"),
                ("Enter / Esc", "create / cancel"),
            ],
            Self::CreateSessionError | Self::TerminalLaunchError | Self::AgentLaunchError => {
                &[("Enter / Esc / Ctrl-C", "dismiss")]
            }
            Self::ExitConfirmation => &[
                ("← → / Tab", "select choice"),
                ("w", "return to Welcome"),
                ("q / y", "quit"),
                ("n / Esc", "stay"),
                ("Enter", "confirm selected choice"),
            ],
            Self::ForceRemove => &[
                ("← → / Tab / Shift-Tab", "select Yes / No"),
                ("Enter", "confirm selected choice"),
                ("y / n / Esc", "force remove / cancel"),
            ],
            Self::CleanupQueue => &[
                ("↑ / ↓", "select session"),
                ("Space", "mark session"),
                ("a / A", "select all / none"),
                ("Enter / Esc", "remove / close"),
            ],
            Self::RemoveSessions => &[
                ("↑/k  ↓/j", "select session"),
                ("Space", "mark session"),
                ("Enter", "remove selected"),
                ("Esc", "cancel"),
            ],
            Self::SessionOverview => &[
                ("↑/k  ↓/j", "select row"),
                ("PgUp / PgDn", "move ten rows"),
                ("Home / End", "first / last row"),
                ("Esc / q", "close"),
            ],
            Self::RestorePlan => &[
                ("↑/k  ↓/j", "select item"),
                ("Space", "toggle item"),
                ("a", "select all / none"),
                ("Enter", "restore selected"),
                ("r", "refresh plan"),
                ("Esc / q", "close"),
            ],
            Self::PullRequests => &[
                ("← / →", "select status"),
                ("↑ / ↓", "select Pull Request"),
                ("c", "copy URL"),
                ("Ctrl-X", "dismiss selected"),
                ("Enter / Esc", "open in browser / close"),
            ],
            Self::Artifacts => &[
                ("type / paste", "filter artifacts / search after /"),
                ("↑ / ↓", "select artifact / scroll preview"),
                ("Enter", "open selected artifact from list"),
                ("Ctrl-S", "save file to folder, Enter to confirm"),
                ("Ctrl-C", "copy absolute path outside text search"),
                ("Tab", "preview from list / open app from preview"),
                ("Esc", "back / close"),
            ],
            Self::Preview => &[
                ("← / →", "select file scope"),
                ("type / paste", "filter files / search after /"),
                ("↑ / ↓", "select file / scroll"),
                ("Enter", "preview selected file"),
                ("n / N", "next / previous search match"),
                ("l / w", "toggle line numbers / wrapping"),
                ("Esc", "back / close"),
            ],
            Self::Diff => &[
                ("Tab", "switch focus (files / patch)"),
                ("Enter", "focus patch pane"),
                ("↑/k  ↓/j", "select file or scroll patch"),
                ("PgUp / PgDn", "page move"),
                ("g / G", "jump to start / end"),
                ("[ / ]", "previous / next hunk"),
                ("←/h  →/l", "pan patch horizontally"),
                ("b / r", "toggle Working tree vs base / refresh"),
                ("Esc / q", "close"),
            ],
            Self::Scratchpad => &[
                ("type / paste", "edit memo"),
                ("←→↑↓ / Home / End / Del", "move caret or delete"),
                ("Enter", "newline / retry read"),
                ("Ctrl-S", "save and close"),
                ("Esc", "close (prompts if unsaved)"),
            ],
            Self::RolesEditor => &[
                ("Tab / Shift-Tab", "global / workspace scope"),
                ("←→↑↓ / Home / End", "move caret"),
                ("PgUp / PgDn", "scroll page"),
                ("type / paste / Enter", "edit source"),
                ("Ctrl-S", "save"),
                ("Esc", "close (prompts if unsaved)"),
            ],
            Self::Daemon => &[
                ("↑ ↓ / ← → / Tab / Shift-Tab", "select action"),
                ("s / r / x", "start / restart / confirm stop"),
                ("Enter", "run selected action (Stop prompts)"),
                ("Esc", "close"),
            ],
            Self::DecisionList => &[
                ("↑ / ↓", "select decision"),
                ("Enter / Esc", "answer / close"),
            ],
            Self::DecisionAnswer => &[
                ("↑ / ↓", "select option"),
                ("Space", "check / uncheck multiple-choice option"),
                (
                    "Tab / Shift-Tab",
                    "switch choices / comment / freeform (when allowed)",
                ),
                ("PgUp / PgDn", "scroll prompt"),
                ("type / paste", "edit the active comment / freeform field"),
                ("Enter", "review / submit the current answer"),
                ("Esc", "edit from review / back to list"),
            ],
            Self::Organization => &[
                ("↑ / ↓", "select conversation"),
                ("Ctrl-O ↑ / ↓ / End", "select or scroll organization tree"),
                ("Enter", "open Director Console or child session"),
                ("Ctrl-O n", "new conversation"),
                ("Esc", "close Director"),
            ],
            Self::DirectorConsole => &[
                ("type / paste / Enter / Esc", "send directly to Agent PTY"),
                ("Ctrl-O [ / ]", "select conversation"),
                ("Ctrl-O b", "back to Organization"),
                ("Ctrl-O n", "new conversation"),
                ("Ctrl-O x / r", "close / resume"),
                ("Ctrl-O ↑ / ↓ / End", "scroll / live bottom"),
                ("Ctrl-O g", "close Director"),
            ],
            Self::DirectorNew => &[
                ("↑ / ↓", "select provider"),
                ("Enter / Esc / Ctrl-C", "launch / cancel"),
            ],
            Self::RootShell => &[
                ("type / paste", "send to shell"),
                ("Ctrl-O n", "new terminal tab"),
                ("Ctrl-O [ / ]", "select terminal tab"),
                ("Ctrl-O z / x", "resize / close tab"),
                ("Ctrl-O ↑ / ↓ / End", "scroll / live bottom"),
                ("Ctrl-O t", "close Shell"),
            ],
            Self::Garden => &[
                ("↑ / ↓ · PgUp / PgDn", "scroll session list"),
                ("any other key", "wake and close"),
            ],
        }
    }

    #[must_use]
    const fn workspace_base(self) -> bool {
        matches!(self, Self::Switch | Self::Closeup | Self::LiveTerminal)
    }
}

/// Stable state for a keyboard-help overlay. The context is
/// captured when Help opens so background updates cannot change its contents;
/// only the reader-controlled viewport offset changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    context: Context,
    offset: usize,
}

impl State {
    #[must_use]
    pub const fn new(context: Context) -> Self {
        Self { context, offset: 0 }
    }

    #[must_use]
    pub const fn context(self) -> Context {
        self.context
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.offset = self.offset.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.offset = self.offset.saturating_add(lines);
    }

    pub fn scroll_home(&mut self) {
        self.offset = 0;
    }

    pub fn scroll_end(&mut self) {
        self.offset = usize::MAX;
    }
}

/// Render contextual commands over `base` without changing the described
/// surface. ANSI-safe compositing and narrow-terminal clipping are delegated to
/// the shared modal widget.
#[must_use]
pub fn render_over(height: usize, width: usize, base: &[String], state: State) -> Vec<String> {
    let context = state.context;
    let mut commands = context.entries().to_vec();
    if context.workspace() {
        commands.extend(
            prefix_help_entries(PrefixHelpScope::Workspace).map(|entry| (entry.keys, entry.action)),
        );
    }
    if context.workspace_base() {
        commands.extend(
            prefix_help_entries(PrefixHelpScope::WorkspaceBase)
                .map(|entry| (entry.keys, entry.action)),
        );
    }
    let key_width = commands
        .iter()
        .map(|(keys, _)| keys.chars().count())
        .max()
        .unwrap_or(0)
        .min(22);
    let command_rows = commands
        .into_iter()
        .map(|(keys, action)| {
            format!(
                "{}  {}",
                Style::new()
                    .fg(Color::Cyan)
                    .bold()
                    .paint(&format!("{keys:key_width$}")),
                Style::new().fg(Color::White).paint(action),
            )
        })
        .collect::<Vec<_>>();
    let body_capacity = modal::reserved_body_height(height, width, command_rows.len() + 2);
    let command_capacity = body_capacity.saturating_sub(2);
    let mut body = bounded_command_rows(&command_rows, state.offset, command_capacity);
    if body_capacity > 1 {
        body.push(String::new());
    }
    let close_hint = match context {
        Context::Switch | Context::Closeup => "? / Ctrl-? / Ctrl-/ or Esc: close help",
        Context::LiveTerminal => "Ctrl-O ? / Ctrl-? / Ctrl-/ or Esc: close help",
        _ => "Ctrl-? / Ctrl-/ or Esc: close help",
    };
    if body_capacity > 0 {
        let close_hint = if command_rows.len() > command_capacity {
            format!("↑/↓ PgUp/PgDn: scroll · {close_hint}")
        } else {
            close_hint.to_owned()
        };
        body.push(Style::new().fg(Color::White).dim().paint(&close_hint));
    }
    modal::render_over(
        height,
        width,
        base,
        &format!("Keyboard help · {}", context.title()),
        84,
        &body,
    )
}

fn bounded_command_rows(rows: &[String], offset: usize, capacity: usize) -> Vec<String> {
    if capacity == 0 || rows.is_empty() {
        return Vec::new();
    }
    // End/PageDown must land on a full final page. Reserving one row for the
    // "above" indicator leaves `capacity - 1` data rows at the bottom.
    let max_start = if rows.len() > capacity {
        rows.len().saturating_sub(capacity.saturating_sub(1))
    } else {
        0
    };
    let start = offset.min(max_start);
    let above = usize::from(start > 0);
    let available_after_above = capacity.saturating_sub(above);
    let below = usize::from(rows.len().saturating_sub(start) > available_after_above);
    let data_capacity = capacity.saturating_sub(above + below);
    let end = start.saturating_add(data_capacity).min(rows.len());
    let mut visible = Vec::with_capacity(capacity);
    if above > 0 {
        visible.push(modal::scroll_above(start));
    }
    visible.extend(rows[start..end].iter().cloned());
    if end < rows.len() {
        visible.push(modal::scroll_below(rows.len() - end));
    }
    visible
}

#[cfg(test)]
mod tests {
    use super::{Context, State, bounded_command_rows, render_over};

    fn help(context: Context) -> State {
        State::new(context)
    }

    #[test]
    fn every_context_has_a_renderable_title_and_command_catalog() {
        for context in [
            Context::Welcome,
            Context::Open,
            Context::OpenUnregister,
            Context::OpenCleanup,
            Context::New,
            Context::Config,
            Context::EnvironmentEditor,
            Context::WorkspaceEnvironmentEditor,
            Context::SessionSetupEditor,
            Context::CacheCleanupEditor,
            Context::MissingWorkspace,
            Context::Switch,
            Context::Closeup,
            Context::LiveTerminal,
            Context::AddWorkspace,
            Context::WorkspaceFinder,
            Context::CommandPalette,
            Context::Attention,
            Context::KnowledgeSearch,
            Context::Snippets,
            Context::UnifiedSearch,
            Context::OutputSearch,
            Context::Overview,
            Context::SessionOverview,
            Context::CloseupActions,
            Context::CreateSession,
            Context::RenameSession,
            Context::CreateSessionError,
            Context::TerminalLaunchError,
            Context::AgentLaunchError,
            Context::ExitConfirmation,
            Context::ForceRemove,
            Context::CleanupQueue,
            Context::RemoveSessions,
            Context::RestorePlan,
            Context::PullRequests,
            Context::Artifacts,
            Context::Preview,
            Context::Diff,
            Context::Scratchpad,
            Context::RolesEditor,
            Context::Daemon,
            Context::DecisionList,
            Context::DecisionAnswer,
            Context::Organization,
            Context::DirectorConsole,
            Context::DirectorNew,
            Context::RootShell,
            Context::Garden,
        ] {
            assert!(!context.title().is_empty(), "{context:?}");
            assert!(!context.entries().is_empty(), "{context:?}");

            let rendered = render_over(96, 120, &vec![String::new(); 96], help(context)).join("\n");
            assert!(rendered.contains(context.title()), "{context:?}");
        }
    }

    #[test]
    fn renders_only_the_frontmost_context_with_portable_close_hint() {
        let frame = render_over(
            24,
            100,
            &vec!["base".to_owned(); 24],
            help(Context::PullRequests),
        );
        let rendered = frame.join("\n");

        assert!(rendered.contains("Keyboard help · Pull Requests"));
        assert!(rendered.contains("Ctrl-X"));
        assert!(rendered.contains("dismiss selected"));
        assert!(rendered.contains("Ctrl-? / Ctrl-/ or Esc"));
        assert!(!rendered.contains("force remove session"));
    }

    #[test]
    fn entry_help_omits_workspace_only_commands() {
        let frame = render_over(18, 80, &vec![String::new(); 18], help(Context::Welcome));
        let rendered = frame.join("\n");

        assert!(rendered.contains("Last projects / Open"));
        assert!(!rendered.contains("add workspace"));
    }

    #[test]
    fn workspace_base_help_includes_launchers_but_modal_help_does_not() {
        let mut state = help(Context::Switch);
        let first = render_over(30, 100, &vec![String::new(); 30], state).join("\n");
        // Workspace launchers remain reachable when search shortcuts fill the first page.
        state.scroll_end();
        let last = render_over(30, 100, &vec![String::new(); 30], state).join("\n");
        let modal = render_over(
            30,
            100,
            &vec![String::new(); 30],
            help(Context::PullRequests),
        )
        .join("\n");

        assert!(first.contains("search Memory"));
        assert!(first.contains("search retained terminal output"));
        assert!(last.contains("Pull Requests / Preview"));
        assert!(modal.contains("activate project"));
        assert!(!modal.contains("Pull Requests / Preview"));
    }

    #[test]
    fn workspace_environment_help_keeps_process_level_project_commands() {
        let frame = render_over(
            30,
            100,
            &vec![String::new(); 30],
            help(Context::WorkspaceEnvironmentEditor),
        )
        .join("\n");

        assert!(frame.contains("edit source"));
        assert!(frame.contains("project / session finder"));
    }

    #[test]
    fn short_help_keeps_close_and_scroll_controls_visible() {
        let mut state = help(Context::Switch);
        let first = render_over(18, 80, &vec![String::new(); 18], state).join("\n");
        assert!(first.contains("close help"));
        assert!(first.contains("↓"));
        assert!(first.contains("PgUp/PgDn"));

        state.scroll_end();
        let last = render_over(18, 80, &vec![String::new(); 18], state).join("\n");
        assert!(last.contains("close help"));
        assert!(last.contains("↑"));
        assert!(last.contains("Garden / Director / Shell"));
    }

    #[test]
    fn zero_capacity_help_omits_body_rows_without_panicking() {
        assert_eq!(
            bounded_command_rows(&["row".to_owned()], 0, 0),
            [] as [String; 0]
        );
        assert_eq!(bounded_command_rows(&[], 0, 3), [] as [String; 0]);

        let rendered = render_over(5, 80, &vec![String::new(); 5], help(Context::Switch));
        assert!(!rendered.join("\n").contains("close help"));
    }

    #[test]
    fn end_scroll_fills_the_last_page_instead_of_showing_only_the_last_row() {
        let rows = (0..8)
            .map(|index| format!("row {index}"))
            .collect::<Vec<_>>();
        let visible = bounded_command_rows(&rows, usize::MAX, 4);

        assert_eq!(visible.len(), 4);
        assert!(visible[0].contains('↑'));
        assert_eq!(&visible[1..], &["row 5", "row 6", "row 7"]);
    }
}
