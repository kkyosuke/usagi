//! Terminal-independent live-pane input handling.
//!
//! [`LiveInput`] retains the distinction between semantic key events, UTF-8 text,
//! paste, and already-decoded terminal bytes. [`LiveInputClassifier`] is the only
//! place that reserves live-pane shortcuts; application-controller [`AppKey`]
//! values remain the vocabulary for management screens.

use std::time::Duration;

use usagi_core::usecase::vt_screen::MouseProtocolEncoding;

/// The longest interval in which a `Ctrl-O` leader accepts its follow-up.
pub const LEADER_TIMEOUT: Duration = Duration::from_secs(1);
/// Arrow presses emitted for one alternate-screen wheel notch.
pub const WHEEL_LINES: usize = 3;

/// A terminal key code, independent of any terminal-event library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    /// A Unicode scalar value.
    Char(char),
    /// Return / Enter.
    Enter,
    /// Backspace.
    Backspace,
    /// Tab and reverse Tab.
    Tab,
    /// Shift-Tab.
    BackTab,
    /// Escape.
    Escape,
    /// Cursor keys.
    Up,
    /// Cursor keys.
    Down,
    /// Cursor keys.
    Left,
    /// Cursor keys.
    Right,
    /// Navigation keys.
    Home,
    /// Navigation keys.
    End,
    /// Navigation keys.
    PageUp,
    /// Navigation keys.
    PageDown,
    /// Editing keys.
    Insert,
    /// Editing keys.
    Delete,
    /// A function key.
    Function(u8),
    /// A terminal-specific key that has no portable encoding.
    Unknown,
}

/// Modifier state reported with a key event.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Modifier bits are independently reported by terminals.
pub struct Modifiers {
    /// Shift modifier.
    pub shift: bool,
    /// Control modifier.
    pub control: bool,
    /// Alt / Meta modifier.
    pub alt: bool,
    /// Super / Command modifier.
    pub super_: bool,
    /// Hyper modifier.
    pub hyper: bool,
    /// Meta modifier.
    pub meta: bool,
}

/// The phase of a physical key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventKind {
    /// A key was pressed.
    Press,
    /// An auto-repeat was reported.
    Repeat,
    /// A key was released.
    Release,
}

/// A semantic key event and its optional original terminal encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    /// Terminal-independent key identity.
    pub code: KeyCode,
    /// Modifier state at the event.
    pub modifiers: Modifiers,
    /// Press, repeat, or release.
    pub kind: KeyEventKind,
    /// Original bytes when the terminal backend exposes them, or bytes the
    /// composition adapter can reconstruct without ambiguity. They take
    /// priority over the portable encoder so no terminal-specific sequence is
    /// lost.
    pub raw_bytes: Vec<u8>,
}

impl KeyEvent {
    /// Creates a key event that uses the portable encoder.
    #[must_use]
    pub fn new(code: KeyCode, modifiers: Modifiers, kind: KeyEventKind) -> Self {
        Self {
            code,
            modifiers,
            kind,
            raw_bytes: Vec::new(),
        }
    }
}

/// Input received while a daemon-owned terminal pane is live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveInput {
    /// A semantic keyboard event.
    Key(KeyEvent),
    /// UTF-8 text delivered independently of a physical key.
    Text(String),
    /// Paste payload; it must remain one ordered payload.
    Paste(Vec<u8>),
    /// Bytes supplied by a terminal backend without a semantic key event.
    Raw(Vec<u8>),
    /// A left-button press at a 0-based terminal cell. Mouse input is not
    /// forwarded to a daemon-owned terminal; the presentation layer owns its
    /// sidebar hit testing.
    Mouse { column: u16, row: u16 },
    /// Pointer wheel moved toward older terminal output.
    WheelUp {
        column: u16,
        row: u16,
        /// Physical notches coalesced before the next frame is drawn.
        notches: usize,
    },
    /// Pointer wheel moved toward newer terminal output.
    WheelDown {
        column: u16,
        row: u16,
        /// Physical notches coalesced before the next frame is drawn.
        notches: usize,
    },
    /// Pointer lifecycle for terminal-output click/selection. It never reaches
    /// the PTY.
    Pointer(PointerEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerEvent {
    pub kind: PointerKind,
    pub column: u16,
    pub row: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerKind {
    /// Motion without a pressed button; never changes terminal selection.
    Move,
    Down,
    Drag,
    Up,
}

/// terminal、backend、timer を controller へ渡す統一 runtime stream。
///
/// `B` は daemon wire 型ではなく、adapter が投影した TUI-local backend event にする。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent<B> {
    /// semantic key、text、または paste payload。
    Input(LiveInput),
    /// terminal geometry。width（columns）を先に持つ。
    Resize { width: u16, height: u16 },
    /// 定期的な runtime tick。
    Tick,
    /// backend receiver から届いた TUI-local event。
    Backend(B),
}

/// A TUI-local action reserved by the process-wide terminal leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTerminalAction {
    /// Open contextual keyboard help (`Ctrl-O ?`).
    KeyboardHelp,
    /// Open the process-level workspace add overlay (`Ctrl-O +`).
    OpenWorkspace,
    /// Open the process-level project/session fuzzy finder (`Ctrl-O 0`).
    OpenWorkspaceSwitcher,
    /// Find open sessions, observed tabs, and existing commands (`Ctrl-O k`).
    OpenCommandPalette,
    /// Search the active workspace Memory store.
    OpenKnowledgeSearch,
    /// Open the prompt snippet picker and editor (`Ctrl-O e`).
    OpenSnippets,
    /// Search all sources with switchable scope.
    OpenUnifiedSearch,
    /// Search retained terminal output across open projects.
    OpenOutputSearch,
    /// Open attention across all open projects (`Ctrl-O i`).
    OpenAttention,
    /// Activate project tab 1 through 9 (`Ctrl-O 1` … `Ctrl-O 9`).
    ActivateWorkspace(u8),
    /// Select the previous managed session (`Ctrl-Option-Up`).
    PreviousSession,
    /// Select the next managed session (`Ctrl-Option-Down`).
    NextSession,
    /// Activate the previous open workspace (`Ctrl-Option-Left`).
    PreviousWorkspace,
    /// Activate the next open workspace (`Ctrl-Option-Right`).
    NextWorkspace,
    /// Return to Switch mode.
    Switch,
    /// Open the active target's Closeup modal.
    OpenCloseupModal,
    /// Select the next tab (`Ctrl-O ]`).
    NextTab,
    /// Select the previous tab (`Ctrl-O [`).
    PreviousTab,
    /// Open the active Closeup target's Pull Request modal (`Ctrl-O p`).
    OpenPullRequests,
    /// Open the active target's file preview (`Ctrl-O v`).
    OpenPreview,
    /// Open the active target's Git diff viewer (`Ctrl-O u`).
    OpenDiff,
    /// Open the daemon's pending decisions (`Ctrl-O d`).
    OpenDecisions,
    /// Open the active target's scratchpad (`Ctrl-O s`).
    OpenNotes,
    /// Open the workspace Garden (`Ctrl-O ,`).
    OpenGarden,
    /// Move the selected tab one slot toward the next tab (`Ctrl-O }`).
    MoveTabNext,
    /// Move the selected tab one slot toward the previous tab (`Ctrl-O {`).
    MoveTabPrevious,
    /// Open or reattach the agent pane.
    Agent,
    /// Toggle the Home Director mode drawer (`Ctrl-O Ctrl-G`). It is the frontmost
    /// Home surface: opening it never mutates the background route, selection, or
    /// active managed session, and re-issuing it closes the drawer.
    Director,
    /// Move one level up inside the Director hierarchy (`Ctrl-O b`).
    DirectorBack,
    /// Open the Home Director mode drawer and its explicit New CLI picker
    /// (`Ctrl-O n`). Plain `n` remains terminal input without the leader.
    DirectorNew,
    /// Toggle the bottom workspace-root generic terminal drawer (`Ctrl-O Ctrl-T`,
    /// with `Ctrl-O t` retained for compatibility).
    RootTerminal,
    /// Toggle the workspace-root terminal between its drawer height and the
    /// full available screen height (`Ctrl-O z`).
    RootTerminalFullHeight,
    /// Open a new terminal tab in the workspace-root drawer (`Ctrl-O n`).
    NewRootTerminal,
    /// Close the active tab.
    CloseTab,
    /// Explicitly resume the selected interrupted Agent tab (#510). Nothing else
    /// starts a provider resume.
    ResumeTab,
    /// Open quit confirmation.
    QuitConfirmation,
    /// Scroll the focused terminal pane one line toward older output.
    ScrollUp,
    /// Scroll the focused terminal pane one line toward the live bottom.
    ScrollDown,
    /// Return the focused terminal pane to the live bottom in one step, so it
    /// follows new output again. A scrolled viewport holds its rows against
    /// everything a live Agent appends, which is what makes reading history
    /// possible and what would otherwise leave the reader thousands of rows of
    /// `ScrollDown` away from the newest output.
    ScrollBottom,
    /// A physical wheel notch, routed after consulting the program's DEC modes.
    Wheel {
        up: bool,
        column: u16,
        row: u16,
        /// Physical notches represented by this action.
        notches: usize,
    },
}

/// A control chord reserved globally when no live-terminal leader is pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalControlChord {
    /// Interrupt / quit (`Ctrl-C`).
    CtrlC,
    /// Open workspace quit confirmation (`Ctrl-Q`).
    CtrlQ,
    /// Send terminal end-of-input (`Ctrl-D`) when a live pane owns input.
    CtrlD,
    /// Remove or dismiss the selected management object (`Ctrl-X`).
    CtrlX,
    /// Open contextual keyboard help (`Ctrl-?` / `Ctrl-/`).
    Help,
}

/// A classifier result that an adapter can dispatch without daemon wire types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveInputOutput {
    /// Send these bytes to the daemon-owned terminal, exactly once.
    Passthrough(Vec<u8>),
    /// Perform a TUI-local management operation.
    Action(LiveTerminalAction),
    /// Dispatch a global control chord after leader precedence has been resolved.
    GlobalControl(GlobalControlChord),
    /// Consume input without forwarding it (leader, unknown follow-up, release).
    Swallowed,
}

/// Pure state machine for the process-wide `Ctrl-O` prefix scheme.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LiveInputClassifier {
    leader_at: Option<Duration>,
}

impl LiveInputClassifier {
    /// Classifies one input at an injected monotonic timestamp.
    ///
    /// `now` is deliberately supplied by the caller: tests and future event
    /// loops can drive timeout behaviour without reading a clock here.
    #[must_use]
    pub fn classify(&mut self, now: Duration, input: LiveInput) -> LiveInputOutput {
        let leader_alive = self
            .leader_at
            .is_some_and(|started| now.saturating_sub(started) < LEADER_TIMEOUT);
        if !leader_alive {
            self.leader_at = None;
        }

        match input {
            LiveInput::Key(key) => self.classify_key(now, leader_alive, &key),
            LiveInput::WheelUp {
                column,
                row,
                notches,
            } => {
                self.leader_at = None;
                LiveInputOutput::Action(LiveTerminalAction::Wheel {
                    up: true,
                    column,
                    row,
                    notches,
                })
            }
            LiveInput::WheelDown {
                column,
                row,
                notches,
            } => {
                self.leader_at = None;
                LiveInputOutput::Action(LiveTerminalAction::Wheel {
                    up: false,
                    column,
                    row,
                    notches,
                })
            }
            LiveInput::Text(text) => self.classify_bytes(leader_alive, text.into_bytes()),
            LiveInput::Raw(bytes) => self.classify_bytes(leader_alive, bytes),
            LiveInput::Paste(bytes) => self.forward_non_key(bytes),
            LiveInput::Pointer(PointerEvent {
                kind: PointerKind::Move,
                ..
            }) => LiveInputOutput::Passthrough(Vec::new()),
            LiveInput::Mouse { .. } | LiveInput::Pointer(_) => {
                self.leader_at = None;
                if leader_alive {
                    LiveInputOutput::Swallowed
                } else {
                    LiveInputOutput::Passthrough(Vec::new())
                }
            }
        }
    }

    /// Returns whether a leader is still waiting at `now`.
    #[must_use]
    pub fn leader_pending(&self, now: Duration) -> bool {
        self.leader_at
            .is_some_and(|started| now.saturating_sub(started) < LEADER_TIMEOUT)
    }

    fn forward_non_key(&mut self, bytes: Vec<u8>) -> LiveInputOutput {
        self.leader_at = None;
        LiveInputOutput::Passthrough(bytes)
    }

    fn classify_bytes(&mut self, leader_alive: bool, bytes: Vec<u8>) -> LiveInputOutput {
        self.leader_at = None;
        if leader_alive {
            return prefix_bytes_action(&bytes)
                .map_or(LiveInputOutput::Swallowed, LiveInputOutput::Action);
        }
        global_control_bytes(&bytes).map_or(
            LiveInputOutput::Passthrough(bytes),
            LiveInputOutput::GlobalControl,
        )
    }

    fn classify_key(
        &mut self,
        now: Duration,
        leader_alive: bool,
        key: &KeyEvent,
    ) -> LiveInputOutput {
        if key.kind == KeyEventKind::Release {
            self.leader_at = None;
            return LiveInputOutput::Swallowed;
        }
        if leader_alive {
            self.leader_at = None;
            return prefix_action(key).map_or(LiveInputOutput::Swallowed, LiveInputOutput::Action);
        }
        if is_ctrl_o(key) {
            self.leader_at = Some(now);
            return LiveInputOutput::Swallowed;
        }
        if let Some(action) = session_workspace_navigation_action(key) {
            return LiveInputOutput::Action(action);
        }
        if let Some(control) = global_control_key(key) {
            return LiveInputOutput::GlobalControl(control);
        }
        LiveInputOutput::Passthrough(encode_key(key))
    }
}

/// Resolve the exact modifier chord used to cross session/workspace boundaries.
///
/// Raw terminal bytes cannot reliably distinguish this chord, so only semantic
/// key events whose backend preserves both Control and Alt (Option on macOS)
/// claim the navigation action. Every other modified arrow remains PTY input.
fn session_workspace_navigation_action(key: &KeyEvent) -> Option<LiveTerminalAction> {
    if !is_control_and_alt(key.modifiers) {
        return None;
    }
    match key.code {
        KeyCode::Up => Some(LiveTerminalAction::PreviousSession),
        KeyCode::Down => Some(LiveTerminalAction::NextSession),
        KeyCode::Left => Some(LiveTerminalAction::PreviousWorkspace),
        KeyCode::Right => Some(LiveTerminalAction::NextWorkspace),
        _ => None,
    }
}

fn global_control_key(key: &KeyEvent) -> Option<GlobalControlChord> {
    match key.code {
        KeyCode::Char('\u{3}') => Some(GlobalControlChord::CtrlC),
        KeyCode::Char('\u{11}') => Some(GlobalControlChord::CtrlQ),
        KeyCode::Char('\u{4}') => Some(GlobalControlChord::CtrlD),
        KeyCode::Char('\u{18}') => Some(GlobalControlChord::CtrlX),
        // Traditional terminals encode Ctrl-/ (and often Ctrl-Shift-/) as US
        // (`0x1f`). Modern keyboard protocols can retain the semantic `/` or
        // `?`, so accept all distinguishable forms without claiming DEL, which
        // many terminals use for Backspace.
        KeyCode::Char('\u{1f}') => Some(GlobalControlChord::Help),
        KeyCode::Char('c') if is_only_control(key.modifiers) => Some(GlobalControlChord::CtrlC),
        KeyCode::Char('q') if is_only_control(key.modifiers) => Some(GlobalControlChord::CtrlQ),
        KeyCode::Char('d') if is_only_control(key.modifiers) => Some(GlobalControlChord::CtrlD),
        KeyCode::Char('x' | 'X') if is_control_and_shift(key.modifiers) => {
            Some(GlobalControlChord::CtrlX)
        }
        KeyCode::Char('x') if is_only_control(key.modifiers) => Some(GlobalControlChord::CtrlX),
        KeyCode::Char('/' | '7') if is_only_control(key.modifiers) => {
            Some(GlobalControlChord::Help)
        }
        KeyCode::Char('?' | '_') if is_control_without_alt_or_meta(key.modifiers) => {
            Some(GlobalControlChord::Help)
        }
        _ => None,
    }
}

fn global_control_bytes(bytes: &[u8]) -> Option<GlobalControlChord> {
    match bytes {
        [3] => Some(GlobalControlChord::CtrlC),
        [17] => Some(GlobalControlChord::CtrlQ),
        [4] => Some(GlobalControlChord::CtrlD),
        [24] => Some(GlobalControlChord::CtrlX),
        [31] => Some(GlobalControlChord::Help),
        _ => None,
    }
}

fn is_control_without_alt_or_meta(modifiers: Modifiers) -> bool {
    modifiers.control && !modifiers.alt && !modifiers.super_ && !modifiers.hyper && !modifiers.meta
}

fn is_only_control(modifiers: Modifiers) -> bool {
    modifiers.control
        && !modifiers.shift
        && !modifiers.alt
        && !modifiers.super_
        && !modifiers.hyper
        && !modifiers.meta
}

fn is_control_and_alt(modifiers: Modifiers) -> bool {
    modifiers.control
        && modifiers.alt
        && !modifiers.shift
        && !modifiers.super_
        && !modifiers.hyper
        && !modifiers.meta
}

/// Returns whether the modifiers contain exactly Control and Shift.
#[must_use]
pub(crate) fn is_control_and_shift(modifiers: Modifiers) -> bool {
    modifiers.control
        && modifiers.shift
        && !modifiers.alt
        && !modifiers.super_
        && !modifiers.hyper
        && !modifiers.meta
}

fn is_ctrl_o(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('\u{0f}'))
        || (matches!(key.code, KeyCode::Char('o')) && is_only_control(key.modifiers))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrefixShortcut {
    code: KeyCode,
    control_byte: Option<u8>,
    allow_shift: bool,
    action: LiveTerminalAction,
    help: Option<PrefixHelpEntry>,
}

/// Where a leader shortcut is relevant in contextual help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefixHelpScope {
    /// Available throughout the multi-workspace shell.
    Workspace,
    /// Available on an unobscured Switch, Closeup, or live terminal surface.
    WorkspaceBase,
}

/// User-facing projection attached to the same record that drives input
/// classification. Grouped labels may describe adjacent aliases from the same
/// catalog (for example `1 … 9`) without creating a second key map in the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrefixHelpEntry {
    pub keys: &'static str,
    pub action: &'static str,
    scope: PrefixHelpScope,
}

const fn with_help(
    mut shortcut: PrefixShortcut,
    scope: PrefixHelpScope,
    keys: &'static str,
    action: &'static str,
) -> PrefixShortcut {
    shortcut.help = Some(PrefixHelpEntry {
        keys,
        action,
        scope,
    });
    shortcut
}

macro_rules! prefix_shortcut {
    ($code:expr => $action:expr) => {
        PrefixShortcut {
            code: $code,
            control_byte: None,
            allow_shift: false,
            action: $action,
            help: None,
        }
    };
    ($code:expr, shifted => $action:expr) => {
        PrefixShortcut {
            code: $code,
            control_byte: None,
            allow_shift: true,
            action: $action,
            help: None,
        }
    };
    ($code:expr, legacy = $control:expr => $action:expr) => {
        PrefixShortcut {
            code: $code,
            control_byte: Some($control),
            allow_shift: false,
            action: $action,
            help: None,
        }
    };
    ($code:expr, shifted, legacy = $control:expr => $action:expr) => {
        PrefixShortcut {
            code: $code,
            control_byte: Some($control),
            allow_shift: true,
            action: $action,
            help: None,
        }
    };
}

/// Every action reserved by the process-wide terminal leader.
///
/// `control_byte` records the legacy terminal encoding of a control-modified
/// follow-up. Printable and semantic key events use `code`; their Control bit
/// is optional for every entry so users may keep holding Control after
/// pressing the leader on any workspace surface.
const PREFIX_SHORTCUTS: &[PrefixShortcut] = &[
    with_help(
        prefix_shortcut!(KeyCode::Char('m'), legacy = 13 => LiveTerminalAction::OpenKnowledgeSearch),
        PrefixHelpScope::Workspace,
        "Ctrl-O m",
        "search Memory",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('e'), legacy = 5 => LiveTerminalAction::OpenSnippets),
        PrefixHelpScope::Workspace,
        "Ctrl-O e",
        "prompt snippets",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('/') => LiveTerminalAction::OpenOutputSearch),
        PrefixHelpScope::Workspace,
        "Ctrl-O /",
        "search retained terminal output",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('k'), legacy = 11 => LiveTerminalAction::OpenCommandPalette),
        PrefixHelpScope::Workspace,
        "Ctrl-O k",
        "find sessions, tabs and commands",
    ),
    prefix_shortcut!(KeyCode::Char('?'), shifted, legacy = 31 => LiveTerminalAction::KeyboardHelp),
    with_help(
        prefix_shortcut!(KeyCode::Char('+'), shifted => LiveTerminalAction::OpenWorkspace),
        PrefixHelpScope::Workspace,
        "Ctrl-O +",
        "add workspace",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('i'), legacy = 9 => LiveTerminalAction::OpenAttention),
        PrefixHelpScope::Workspace,
        "Ctrl-O i",
        "all projects attention",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('0') => LiveTerminalAction::OpenWorkspaceSwitcher),
        PrefixHelpScope::Workspace,
        "Ctrl-O 0",
        "project / session finder",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('1') => LiveTerminalAction::ActivateWorkspace(1)),
        PrefixHelpScope::Workspace,
        "Ctrl-O 1 … 9",
        "activate project",
    ),
    prefix_shortcut!(KeyCode::Char('2') => LiveTerminalAction::ActivateWorkspace(2)),
    prefix_shortcut!(KeyCode::Char('3') => LiveTerminalAction::ActivateWorkspace(3)),
    prefix_shortcut!(KeyCode::Char('4') => LiveTerminalAction::ActivateWorkspace(4)),
    prefix_shortcut!(KeyCode::Char('5') => LiveTerminalAction::ActivateWorkspace(5)),
    prefix_shortcut!(KeyCode::Char('6') => LiveTerminalAction::ActivateWorkspace(6)),
    prefix_shortcut!(KeyCode::Char('7') => LiveTerminalAction::ActivateWorkspace(7)),
    prefix_shortcut!(KeyCode::Char('8') => LiveTerminalAction::ActivateWorkspace(8)),
    prefix_shortcut!(KeyCode::Char('9') => LiveTerminalAction::ActivateWorkspace(9)),
    prefix_shortcut!(KeyCode::Char('o'), legacy = 15 => LiveTerminalAction::Switch),
    with_help(
        prefix_shortcut!(KeyCode::Char('a'), legacy = 1 => LiveTerminalAction::OpenCloseupModal),
        PrefixHelpScope::WorkspaceBase,
        "Ctrl-O a / n",
        "actions / Director start",
    ),
    prefix_shortcut!(KeyCode::Char('b'), legacy = 2 => LiveTerminalAction::DirectorBack),
    prefix_shortcut!(KeyCode::Char('['), legacy = 27 => LiveTerminalAction::PreviousTab),
    prefix_shortcut!(KeyCode::Char(']'), legacy = 29 => LiveTerminalAction::NextTab),
    prefix_shortcut!(KeyCode::Char('{'), shifted => LiveTerminalAction::MoveTabPrevious),
    prefix_shortcut!(KeyCode::Char('}'), shifted => LiveTerminalAction::MoveTabNext),
    with_help(
        prefix_shortcut!(KeyCode::Char('p'), legacy = 16 => LiveTerminalAction::OpenPullRequests),
        PrefixHelpScope::WorkspaceBase,
        "Ctrl-O p / v / u",
        "Pull Requests / Preview / Diff",
    ),
    prefix_shortcut!(KeyCode::Char('v'), legacy = 22 => LiveTerminalAction::OpenPreview),
    prefix_shortcut!(KeyCode::Char('u'), legacy = 21 => LiveTerminalAction::OpenDiff),
    with_help(
        prefix_shortcut!(KeyCode::Char('f'), legacy = 6 => LiveTerminalAction::OpenUnifiedSearch),
        PrefixHelpScope::Workspace,
        "Ctrl-O f / Ctrl-F",
        "search all sources (Tab changes scope)",
    ),
    with_help(
        prefix_shortcut!(KeyCode::Char('d'), legacy = 4 => LiveTerminalAction::OpenDecisions),
        PrefixHelpScope::WorkspaceBase,
        "Ctrl-O d / s",
        "Decisions / Scratchpad",
    ),
    prefix_shortcut!(KeyCode::Char('s'), legacy = 19 => LiveTerminalAction::OpenNotes),
    with_help(
        prefix_shortcut!(KeyCode::Char(',') => LiveTerminalAction::OpenGarden),
        PrefixHelpScope::WorkspaceBase,
        "Ctrl-O , / g / t",
        "Garden / Director / Shell",
    ),
    prefix_shortcut!(KeyCode::Char('g'), legacy = 7 => LiveTerminalAction::Director),
    prefix_shortcut!(KeyCode::Char('t'), legacy = 20 => LiveTerminalAction::RootTerminal),
    prefix_shortcut!(KeyCode::Char('z'), legacy = 26 => LiveTerminalAction::RootTerminalFullHeight),
    prefix_shortcut!(KeyCode::Char('n'), legacy = 14 => LiveTerminalAction::DirectorNew),
    prefix_shortcut!(KeyCode::Char('x'), legacy = 24 => LiveTerminalAction::CloseTab),
    prefix_shortcut!(KeyCode::Char('r'), legacy = 18 => LiveTerminalAction::ResumeTab),
    prefix_shortcut!(KeyCode::Up => LiveTerminalAction::ScrollUp),
    prefix_shortcut!(KeyCode::Down => LiveTerminalAction::ScrollDown),
    prefix_shortcut!(KeyCode::End => LiveTerminalAction::ScrollBottom),
];

/// Help rows projected from the executable leader-shortcut catalog.
pub(crate) fn prefix_help_entries(scope: PrefixHelpScope) -> impl Iterator<Item = PrefixHelpEntry> {
    PREFIX_SHORTCUTS
        .iter()
        .filter_map(|shortcut| shortcut.help)
        .filter(move |entry| entry.scope == scope)
}

fn prefix_action(key: &KeyEvent) -> Option<LiveTerminalAction> {
    if !key.raw_bytes.is_empty()
        && let Some(action) = prefix_bytes_action(&key.raw_bytes)
    {
        return Some(action);
    }
    if let Some(byte) = control_byte_from_key_code(key.code) {
        return prefix_control_byte_action(byte);
    }
    PREFIX_SHORTCUTS
        .iter()
        .find(|shortcut| {
            shortcut.code == key.code
                && prefix_modifiers_allowed(key.modifiers, shortcut.allow_shift)
        })
        .map(|shortcut| shortcut.action)
}

fn prefix_modifiers_allowed(modifiers: Modifiers, allow_shift: bool) -> bool {
    (!modifiers.shift || allow_shift)
        && !modifiers.alt
        && !modifiers.super_
        && !modifiers.hyper
        && !modifiers.meta
}

fn control_byte_from_key_code(code: KeyCode) -> Option<u8> {
    match code {
        KeyCode::Char(character) if character.is_ascii_control() => {
            u8::try_from(u32::from(character)).ok()
        }
        // Legacy terminals cannot distinguish the Escape key from Ctrl-[.
        // A pending leader owns either form, so both select the previous tab.
        KeyCode::Escape => Some(27),
        _ => None,
    }
}

fn prefix_control_byte_action(byte: u8) -> Option<LiveTerminalAction> {
    PREFIX_SHORTCUTS
        .iter()
        .find(|shortcut| shortcut.control_byte == Some(byte))
        .map(|shortcut| shortcut.action)
}

fn prefix_bytes_action(bytes: &[u8]) -> Option<LiveTerminalAction> {
    let [byte] = bytes else {
        return None;
    };
    prefix_control_byte_action(*byte).or_else(|| {
        let character = char::from(*byte);
        PREFIX_SHORTCUTS
            .iter()
            .find(|shortcut| shortcut.code == KeyCode::Char(character))
            .map(|shortcut| shortcut.action)
    })
}

/// Encodes a press or repeat in the portable terminal form.
///
/// Original bytes attached to [`KeyEvent`] are returned unchanged. Releases and
/// unknown semantic keys without original bytes have no terminal encoding.
#[must_use]
pub fn encode_key(key: &KeyEvent) -> Vec<u8> {
    if key.kind == KeyEventKind::Release {
        return Vec::new();
    }
    if !key.raw_bytes.is_empty() {
        return key.raw_bytes.clone();
    }
    let modifier_param = xterm_modifier_parameter(key.modifiers);
    match key.code {
        KeyCode::Char(character) if key.modifiers.control && character.is_ascii() => {
            if let Some(control_byte) = ascii_control_byte(character) {
                let mut bytes = vec![control_byte];
                if key.modifiers.alt {
                    bytes.insert(0, 0x1b);
                }
                bytes
            } else {
                format!(
                    "\x1b[{};{}u",
                    u32::from(character.to_ascii_lowercase()),
                    modifier_param.unwrap_or(5)
                )
                .into_bytes()
            }
        }
        KeyCode::Char(character) => {
            let mut bytes = character.to_string().into_bytes();
            if key.modifiers.alt {
                bytes.insert(0, 0x1b);
            }
            bytes
        }
        KeyCode::Enter => match modifier_param {
            None => vec![b'\r'],
            Some(3) => b"\x1b\r".to_vec(),
            Some(param) => format!("\x1b[13;{param}u").into_bytes(),
        },
        KeyCode::Backspace => {
            let mut bytes = vec![0x7f];
            if key.modifiers.alt {
                bytes.insert(0, 0x1b);
            }
            bytes
        }
        KeyCode::Tab => {
            if let Some(param) = modifier_param.filter(|_| key.modifiers.control) {
                format!("\x1b[9;{param}u").into_bytes()
            } else {
                let mut bytes = if key.modifiers.shift {
                    b"\x1b[Z".to_vec()
                } else {
                    vec![b'\t']
                };
                if key.modifiers.alt {
                    bytes.insert(0, 0x1b);
                }
                bytes
            }
        }
        KeyCode::BackTab => {
            let mut bytes = b"\x1b[Z".to_vec();
            if key.modifiers.alt {
                bytes.insert(0, 0x1b);
            }
            bytes
        }
        KeyCode::Escape => {
            let mut bytes = vec![0x1b];
            if key.modifiers.alt {
                bytes.insert(0, 0x1b);
            }
            bytes
        }
        KeyCode::Up => encode_csi_cursor_key('A', modifier_param),
        KeyCode::Down => encode_csi_cursor_key('B', modifier_param),
        KeyCode::Right => encode_csi_cursor_key('C', modifier_param),
        KeyCode::Left => encode_csi_cursor_key('D', modifier_param),
        KeyCode::Home => encode_csi_cursor_key('H', modifier_param),
        KeyCode::End => encode_csi_cursor_key('F', modifier_param),
        KeyCode::Insert => encode_csi_tilde_key(2, modifier_param),
        KeyCode::Delete => encode_csi_tilde_key(3, modifier_param),
        KeyCode::PageUp => encode_csi_tilde_key(5, modifier_param),
        KeyCode::PageDown => encode_csi_tilde_key(6, modifier_param),
        KeyCode::Function(number) => function_key_bytes(number, modifier_param),
        KeyCode::Unknown => Vec::new(),
    }
}

fn xterm_modifier_parameter(modifiers: Modifiers) -> Option<u8> {
    let mask = u8::from(modifiers.shift)
        | (u8::from(modifiers.alt) << 1)
        | (u8::from(modifiers.control) << 2);
    (mask != 0).then_some(1 + mask)
}

fn ascii_control_byte(character: char) -> Option<u8> {
    match character {
        ' ' | '@' | '2' => Some(0x00),
        'a'..='z' | 'A'..='Z' => Some((character.to_ascii_uppercase() as u8) & 0x1f),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '~' | '6' => Some(0x1e),
        '_' | '/' | '?' | '7' => Some(0x1f),
        '8' => Some(0x7f),
        _ => None,
    }
}

fn encode_csi_cursor_key(final_char: char, modifier_param: Option<u8>) -> Vec<u8> {
    match modifier_param {
        Some(param) => format!("\x1b[1;{param}{final_char}").into_bytes(),
        None => format!("\x1b[{final_char}").into_bytes(),
    }
}

fn encode_csi_tilde_key(code: u8, modifier_param: Option<u8>) -> Vec<u8> {
    match modifier_param {
        Some(param) => format!("\x1b[{code};{param}~").into_bytes(),
        None => format!("\x1b[{code}~").into_bytes(),
    }
}

fn function_key_bytes(number: u8, modifier_param: Option<u8>) -> Vec<u8> {
    match number {
        1..=4 => {
            let final_char = char::from(b'P' + (number - 1));
            match modifier_param {
                Some(param) => format!("\x1b[1;{param}{final_char}").into_bytes(),
                None => format!("\x1bO{final_char}").into_bytes(),
            }
        }
        5 => encode_csi_tilde_key(15, modifier_param),
        6 => encode_csi_tilde_key(17, modifier_param),
        7 => encode_csi_tilde_key(18, modifier_param),
        8 => encode_csi_tilde_key(19, modifier_param),
        9 => encode_csi_tilde_key(20, modifier_param),
        10 => encode_csi_tilde_key(21, modifier_param),
        11 => encode_csi_tilde_key(23, modifier_param),
        12 => encode_csi_tilde_key(24, modifier_param),
        _ => Vec::new(),
    }
}

/// Encodes one wheel notch for a program that enabled DEC mouse reporting.
/// `column` and `row` are zero-based terminal-viewport cells.
#[must_use]
pub fn encode_mouse_wheel(
    up: bool,
    column: usize,
    row: usize,
    encoding: MouseProtocolEncoding,
) -> Vec<u8> {
    let button = if up { 64_u32 } else { 65_u32 };
    let column = u32::try_from(column).unwrap_or(u32::MAX).saturating_add(1);
    let row = u32::try_from(row).unwrap_or(u32::MAX).saturating_add(1);
    match encoding {
        MouseProtocolEncoding::Sgr => format!("\x1b[<{button};{column};{row}M").into_bytes(),
        MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => {
            let mut bytes = b"\x1b[M".to_vec();
            for field in [button, column, row] {
                let value = field.saturating_add(32);
                if let (MouseProtocolEncoding::Utf8, Some(character)) =
                    (encoding, char::from_u32(value))
                {
                    let mut encoded = [0_u8; 4];
                    bytes.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
                    continue;
                }
                bytes.push(u8::try_from(value).unwrap_or(u8::MAX));
            }
            bytes
        }
    }
}

/// Unmodified cursor keys use SS3 in application mode and CSI otherwise.
pub(crate) const fn cursor_key_bytes(final_byte: u8, application_cursor: bool) -> [u8; 3] {
    [
        0x1b,
        if application_cursor { b'O' } else { b'[' },
        final_byte,
    ]
}

/// Emulates a terminal's alternate-scroll mode for a full-screen program that
/// did not enable mouse reporting.
#[must_use]
pub fn encode_wheel_arrows(up: bool, application_cursor: bool) -> Vec<u8> {
    cursor_key_bytes(if up { b'A' } else { b'B' }, application_cursor).repeat(WHEEL_LINES)
}

/// Bracketed-paste start marker (DECSET 2004). A program that requested the mode
/// treats everything up to [`PASTE_END`] as one paste.
const PASTE_START: &str = "\x1b[200~";
/// Bracketed-paste end marker (DECSET 2004).
const PASTE_END: &str = "\x1b[201~";
/// 8-bit C1 CSI equivalent of [`PASTE_END`].
const C1_PASTE_END: &str = "\u{9b}201~";

/// Encode a paste payload for the input mode requested by the focused program.
/// A bracketed-paste consumer (agent CLIs such as `claude` / `codex`) receives
/// one marked block; a program that did not opt in receives the original bytes,
/// without visible `ESC[200~` / `ESC[201~` text being added.
///
/// In bracketed mode, any [`PASTE_END`] or 8-bit C1 [`C1_PASTE_END`] marker
/// inside `text` is stripped to a fixed point first: leaving one in — or
/// stripping in a single pass where nested sequences recombine into a terminator
/// — would let pasted content close the paste early and have its tail run as
/// live keystrokes (paste injection).
#[must_use]
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text.as_bytes().to_vec();
    }
    let paste_end = PASTE_END.as_bytes();
    let c1_paste_end = C1_PASTE_END.as_bytes();
    let mut out = Vec::with_capacity(PASTE_START.len() + text.len() + paste_end.len());
    out.extend_from_slice(PASTE_START.as_bytes());
    let prefix_len = out.len();
    for &byte in text.as_bytes() {
        out.push(byte);
        let body = &out[prefix_len..];
        if body.ends_with(paste_end) {
            out.truncate(out.len() - paste_end.len());
        } else if body.ends_with(c1_paste_end) {
            out.truncate(out.len() - c1_paste_end.len());
        }
    }
    out.extend_from_slice(paste_end);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: Duration = Duration::ZERO;

    #[test]
    fn paste_without_program_opt_in_preserves_the_payload() {
        assert_eq!(
            encode_paste("line1\nline2\x1b[201~tail", false),
            b"line1\nline2\x1b[201~tail".to_vec()
        );
    }

    #[test]
    fn bracketed_paste_wraps_a_multi_line_payload_in_markers() {
        assert_eq!(
            encode_paste("line1\nline2", true),
            b"\x1b[200~line1\nline2\x1b[201~".to_vec()
        );
    }

    #[test]
    fn bracketed_paste_strips_embedded_end_markers_to_block_injection() {
        assert_eq!(
            encode_paste("safe\x1b[201~rm -rf /\r", true),
            b"\x1b[200~saferm -rf /\r\x1b[201~".to_vec()
        );
        // Nested terminators that would recombine after a single pass and
        // 8-bit C1 CSI terminators must also be stripped completely.
        assert_eq!(
            encode_paste("safe\x1b[2\x1b[201~01~rm -rf /\r", true),
            b"\x1b[200~saferm -rf /\r\x1b[201~".to_vec()
        );
        assert_eq!(
            encode_paste("safe\u{9b}201~cmd\r", true),
            b"\x1b[200~safecmd\r\x1b[201~".to_vec()
        );
        assert_eq!(
            encode_paste("safe\x1b[2\u{9b}201~01~cmd", true),
            b"\x1b[200~safecmd\x1b[201~".to_vec()
        );
    }

    fn key(code: KeyCode) -> LiveInput {
        LiveInput::Key(KeyEvent::new(
            code,
            Modifiers::default(),
            KeyEventKind::Press,
        ))
    }

    fn ctrl(character: char) -> LiveInput {
        LiveInput::Key(KeyEvent::new(
            KeyCode::Char(character),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ))
    }

    fn ctrl_shift(character: char) -> LiveInput {
        LiveInput::Key(KeyEvent::new(
            KeyCode::Char(character),
            Modifiers {
                control: true,
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ))
    }

    fn ctrl_alt(code: KeyCode) -> LiveInput {
        LiveInput::Key(KeyEvent::new(
            code,
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ))
    }

    fn key_with_raw(code: KeyCode, modifiers: Modifiers, raw_bytes: Vec<u8>) -> LiveInput {
        let mut key = KeyEvent::new(code, modifiers, KeyEventKind::Press);
        key.raw_bytes = raw_bytes;
        LiveInput::Key(key)
    }

    #[test]
    fn ctrl_option_arrows_resolve_session_and_workspace_navigation() {
        for (code, expected) in [
            (KeyCode::Up, LiveTerminalAction::PreviousSession),
            (KeyCode::Down, LiveTerminalAction::NextSession),
            (KeyCode::Left, LiveTerminalAction::PreviousWorkspace),
            (KeyCode::Right, LiveTerminalAction::NextWorkspace),
        ] {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, ctrl_alt(code)),
                LiveInputOutput::Action(expected)
            );
        }
    }

    #[test]
    fn navigation_requires_exact_semantic_ctrl_option_arrows() {
        for code in [KeyCode::Up, KeyCode::Down, KeyCode::Left, KeyCode::Right] {
            let shifted = LiveInput::Key(KeyEvent::new(
                code,
                Modifiers {
                    control: true,
                    alt: true,
                    shift: true,
                    ..Modifiers::default()
                },
                KeyEventKind::Press,
            ));
            assert!(matches!(
                LiveInputClassifier::default().classify(T0, shifted),
                LiveInputOutput::Passthrough(bytes) if !bytes.is_empty()
            ));
        }

        assert!(matches!(
            LiveInputClassifier::default().classify(T0, ctrl_alt(KeyCode::Char('x'))),
            LiveInputOutput::Passthrough(bytes) if !bytes.is_empty()
        ));

        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), ctrl_alt(KeyCode::Down)),
            LiveInputOutput::Swallowed,
            "a pending leader keeps ownership of its modified follow-up"
        );
    }

    #[test]
    fn platform_copy_shortcuts_reach_the_terminal() {
        let command_c = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('c'),
            Modifiers {
                super_: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            LiveInputClassifier::default().classify(T0, command_c),
            LiveInputOutput::Passthrough(b"c".to_vec())
        );
    }

    #[test]
    fn input_one_acceptance_table_preserves_live_terminal_bytes() {
        struct Case {
            name: &'static str,
            input: LiveInput,
            expected: Vec<u8>,
        }
        let cases = [
            Case {
                name: "plain q",
                input: key(KeyCode::Char('q')),
                expected: b"q".to_vec(),
            },
            Case {
                name: "bare n",
                input: key(KeyCode::Char('n')),
                expected: b"n".to_vec(),
            },
            Case {
                name: "escape",
                input: key(KeyCode::Escape),
                expected: vec![0x1b],
            },
            Case {
                name: "cjk utf8",
                input: LiveInput::Text("うさぎ".into()),
                expected: "うさぎ".as_bytes().to_vec(),
            },
            Case {
                name: "up",
                input: key(KeyCode::Up),
                expected: b"\x1b[A".to_vec(),
            },
            Case {
                name: "home",
                input: key(KeyCode::Home),
                expected: b"\x1b[H".to_vec(),
            },
            Case {
                name: "end",
                input: key(KeyCode::End),
                expected: b"\x1b[F".to_vec(),
            },
            Case {
                name: "page up",
                input: key(KeyCode::PageUp),
                expected: b"\x1b[5~".to_vec(),
            },
            Case {
                name: "page down",
                input: key(KeyCode::PageDown),
                expected: b"\x1b[6~".to_vec(),
            },
            Case {
                name: "alt chord",
                input: LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('f'),
                    Modifiers {
                        alt: true,
                        ..Modifiers::default()
                    },
                    KeyEventKind::Press,
                )),
                expected: b"\x1bf".to_vec(),
            },
            Case {
                name: "paste",
                input: LiveInput::Paste(vec![0xe3, 0x81, 0x86, b'\n']),
                expected: vec![0xe3, 0x81, 0x86, b'\n'],
            },
            Case {
                name: "raw",
                input: LiveInput::Raw(vec![0x1b, b'[', b'9', b'9', b'~']),
                expected: vec![0x1b, b'[', b'9', b'9', b'~'],
            },
        ];
        for case in cases {
            let output = LiveInputClassifier::default().classify(T0, case.input);
            assert_eq!(
                output,
                LiveInputOutput::Passthrough(case.expected),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn press_and_repeat_forward_once_but_release_is_swallowed() {
        for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
            let output = LiveInputClassifier::default().classify(
                T0,
                LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('z'),
                    Modifiers::default(),
                    kind,
                )),
            );
            assert_eq!(output, LiveInputOutput::Passthrough(b"z".to_vec()));
        }
        let output = LiveInputClassifier::default().classify(
            T0,
            LiveInput::Key(KeyEvent::new(
                KeyCode::Char('z'),
                Modifiers::default(),
                KeyEventKind::Release,
            )),
        );
        assert_eq!(output, LiveInputOutput::Swallowed);
    }

    #[test]
    fn raw_key_bytes_win_over_portable_encoding() {
        let key = KeyEvent {
            code: KeyCode::Up,
            modifiers: Modifiers::default(),
            kind: KeyEventKind::Press,
            raw_bytes: vec![1, 2, 3],
        };
        assert_eq!(encode_key(&key), vec![1, 2, 3]);
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One table audits every reserved prefix action.
    fn input_two_acceptance_table_reserves_only_documented_prefix_actions() {
        struct Case {
            follow_up: LiveInput,
            action: LiveTerminalAction,
        }
        let cases = [
            Case {
                follow_up: ctrl('o'),
                action: LiveTerminalAction::Switch,
            },
            Case {
                follow_up: key(KeyCode::Char('o')),
                action: LiveTerminalAction::Switch,
            },
            Case {
                follow_up: ctrl('a'),
                action: LiveTerminalAction::OpenCloseupModal,
            },
            Case {
                follow_up: key(KeyCode::Char('a')),
                action: LiveTerminalAction::OpenCloseupModal,
            },
            Case {
                follow_up: ctrl('n'),
                action: LiveTerminalAction::DirectorNew,
            },
            Case {
                follow_up: key(KeyCode::Char('n')),
                action: LiveTerminalAction::DirectorNew,
            },
            Case {
                follow_up: key(KeyCode::Char('t')),
                action: LiveTerminalAction::RootTerminal,
            },
            Case {
                follow_up: ctrl('t'),
                action: LiveTerminalAction::RootTerminal,
            },
            Case {
                follow_up: key(KeyCode::Char('\u{14}')),
                action: LiveTerminalAction::RootTerminal,
            },
            Case {
                follow_up: LiveInput::Raw(vec![20]),
                action: LiveTerminalAction::RootTerminal,
            },
            Case {
                follow_up: ctrl('p'),
                action: LiveTerminalAction::OpenPullRequests,
            },
            Case {
                follow_up: key(KeyCode::Char('p')),
                action: LiveTerminalAction::OpenPullRequests,
            },
            Case {
                follow_up: ctrl('v'),
                action: LiveTerminalAction::OpenPreview,
            },
            Case {
                follow_up: key(KeyCode::Char('v')),
                action: LiveTerminalAction::OpenPreview,
            },
            Case {
                follow_up: ctrl('u'),
                action: LiveTerminalAction::OpenDiff,
            },
            Case {
                follow_up: key(KeyCode::Char('u')),
                action: LiveTerminalAction::OpenDiff,
            },
            Case {
                follow_up: key(KeyCode::Char('f')),
                action: LiveTerminalAction::OpenUnifiedSearch,
            },
            Case {
                follow_up: ctrl('f'),
                action: LiveTerminalAction::OpenUnifiedSearch,
            },
            Case {
                follow_up: LiveInput::Raw(vec![6]),
                action: LiveTerminalAction::OpenUnifiedSearch,
            },
            Case {
                follow_up: ctrl('d'),
                action: LiveTerminalAction::OpenDecisions,
            },
            Case {
                follow_up: key(KeyCode::Char('d')),
                action: LiveTerminalAction::OpenDecisions,
            },
            Case {
                follow_up: ctrl('s'),
                action: LiveTerminalAction::OpenNotes,
            },
            Case {
                follow_up: key(KeyCode::Char('s')),
                action: LiveTerminalAction::OpenNotes,
            },
            Case {
                follow_up: ctrl('g'),
                action: LiveTerminalAction::Director,
            },
            Case {
                follow_up: key(KeyCode::Char('g')),
                action: LiveTerminalAction::Director,
            },
            Case {
                follow_up: key(KeyCode::Char('\u{7}')),
                action: LiveTerminalAction::Director,
            },
            // View controls the reducer does not own: tab close and scroll.
            Case {
                follow_up: key(KeyCode::Char('x')),
                action: LiveTerminalAction::CloseTab,
            },
            Case {
                follow_up: ctrl('x'),
                action: LiveTerminalAction::CloseTab,
            },
            Case {
                follow_up: key(KeyCode::Char('\u{18}')),
                action: LiveTerminalAction::CloseTab,
            },
            // The only explicit per-tab provider resume (#510).
            Case {
                follow_up: key(KeyCode::Char('r')),
                action: LiveTerminalAction::ResumeTab,
            },
            Case {
                follow_up: ctrl('r'),
                action: LiveTerminalAction::ResumeTab,
            },
            Case {
                follow_up: key(KeyCode::Char(']')),
                action: LiveTerminalAction::NextTab,
            },
            Case {
                follow_up: key(KeyCode::Char('[')),
                action: LiveTerminalAction::PreviousTab,
            },
            Case {
                follow_up: key(KeyCode::Char('}')),
                action: LiveTerminalAction::MoveTabNext,
            },
            Case {
                follow_up: key(KeyCode::Char('{')),
                action: LiveTerminalAction::MoveTabPrevious,
            },
            Case {
                follow_up: key(KeyCode::Up),
                action: LiveTerminalAction::ScrollUp,
            },
            Case {
                follow_up: key(KeyCode::Down),
                action: LiveTerminalAction::ScrollDown,
            },
            Case {
                follow_up: key(KeyCode::Char('z')),
                action: LiveTerminalAction::RootTerminalFullHeight,
            },
            Case {
                follow_up: ctrl('z'),
                action: LiveTerminalAction::RootTerminalFullHeight,
            },
            Case {
                follow_up: key(KeyCode::End),
                action: LiveTerminalAction::ScrollBottom,
            },
        ];
        for case in cases {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), case.follow_up),
                LiveInputOutput::Action(case.action)
            );
        }
    }

    #[test]
    fn prefix_shortcut_table_has_unique_keys_control_bytes_and_actions() {
        let mut keys = std::collections::BTreeSet::new();
        let mut controls = std::collections::BTreeSet::new();
        let mut actions = std::collections::BTreeSet::new();
        for shortcut in PREFIX_SHORTCUTS {
            assert!(
                keys.insert(format!("{:?}", shortcut.code)),
                "duplicate semantic prefix: {:?}",
                shortcut.code
            );
            if let Some(control) = shortcut.control_byte {
                assert!(
                    controls.insert(control),
                    "duplicate control-byte prefix: {control:?}"
                );
            }
            assert!(
                actions.insert(format!("{:?}", shortcut.action)),
                "duplicate action alias: {:?}",
                shortcut.action
            );
        }
    }

    #[test]
    fn help_metadata_builder_enriches_the_executable_shortcut() {
        let shortcut = with_help(
            std::hint::black_box(prefix_shortcut!(
                KeyCode::Char('q') => LiveTerminalAction::CloseTab
            )),
            PrefixHelpScope::WorkspaceBase,
            "Ctrl-O q",
            "example action",
        );

        assert_eq!(shortcut.action, LiveTerminalAction::CloseTab);
        assert_eq!(
            shortcut.help,
            Some(PrefixHelpEntry {
                keys: "Ctrl-O q",
                action: "example action",
                scope: PrefixHelpScope::WorkspaceBase,
            })
        );
    }

    #[test]
    fn every_semantic_prefix_shortcut_accepts_control_on_the_follow_up() {
        for shortcut in PREFIX_SHORTCUTS {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(
                    Duration::from_millis(1),
                    LiveInput::Key(KeyEvent::new(
                        shortcut.code,
                        Modifiers {
                            shift: shortcut.allow_shift,
                            control: true,
                            ..Modifiers::default()
                        },
                        KeyEventKind::Press,
                    )),
                ),
                LiveInputOutput::Action(shortcut.action),
                "control-modified follow-up {:?}",
                shortcut.code
            );
        }
    }

    #[test]
    fn control_brackets_select_tabs_in_semantic_and_legacy_forms() {
        let cases = [
            (ctrl('['), LiveTerminalAction::PreviousTab),
            (
                key(KeyCode::Char('\u{1b}')),
                LiveTerminalAction::PreviousTab,
            ),
            (key(KeyCode::Escape), LiveTerminalAction::PreviousTab),
            (LiveInput::Raw(vec![27]), LiveTerminalAction::PreviousTab),
            (ctrl(']'), LiveTerminalAction::NextTab),
            (key(KeyCode::Char('\u{1d}')), LiveTerminalAction::NextTab),
            (
                key_with_raw(
                    KeyCode::Char('5'),
                    Modifiers {
                        control: true,
                        ..Modifiers::default()
                    },
                    vec![29],
                ),
                LiveTerminalAction::NextTab,
            ),
            (LiveInput::Raw(vec![29]), LiveTerminalAction::NextTab),
        ];
        for (follow_up, action) in cases {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), follow_up),
                LiveInputOutput::Action(action)
            );
        }
    }

    #[test]
    fn directional_tab_punctuation_accepts_shifted_braces_without_aliases() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        for (character, action) in [
            ('{', LiveTerminalAction::MoveTabPrevious),
            ('}', LiveTerminalAction::MoveTabNext),
        ] {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(
                    Duration::from_millis(1),
                    LiveInput::Key(KeyEvent::new(
                        KeyCode::Char(character),
                        shift,
                        KeyEventKind::Press,
                    )),
                ),
                LiveInputOutput::Action(action)
            );
        }

        for (character, expected) in [
            (
                'f',
                LiveInputOutput::Action(LiveTerminalAction::OpenUnifiedSearch),
            ),
            ('u', LiveInputOutput::Action(LiveTerminalAction::OpenDiff)),
            ('h', LiveInputOutput::Swallowed),
        ] {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), key(KeyCode::Char(character)),),
                expected,
                "prefix must not alias tab movement: {character}"
            );
        }
    }

    #[test]
    fn raw_control_bytes_after_leader_match_their_shortcut_actions() {
        for shortcut in PREFIX_SHORTCUTS
            .iter()
            .filter(|shortcut| shortcut.control_byte.is_some())
        {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(
                    Duration::from_millis(1),
                    LiveInput::Raw(vec![shortcut.control_byte.unwrap()]),
                ),
                LiveInputOutput::Action(shortcut.action)
            );
        }

        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), LiveInput::Raw(b"[".to_vec())),
            LiveInputOutput::Action(LiveTerminalAction::PreviousTab)
        );

        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), LiveInput::Raw(vec![b'x', b'y']),),
            LiveInputOutput::Swallowed
        );
    }

    #[test]
    fn project_deck_prefix_reserves_plus_switcher_and_digits() {
        for plain in ['+', '0', '1', '2'] {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, key(KeyCode::Char(plain))),
                LiveInputOutput::Passthrough(vec![plain as u8])
            );
        }
        let cases = [
            ('+', LiveTerminalAction::OpenWorkspace),
            ('0', LiveTerminalAction::OpenWorkspaceSwitcher),
            ('1', LiveTerminalAction::ActivateWorkspace(1)),
            ('9', LiveTerminalAction::ActivateWorkspace(9)),
        ];
        for (follow_up, action) in cases {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), key(KeyCode::Char(follow_up))),
                LiveInputOutput::Action(action)
            );
        }
        let mut classifier = LiveInputClassifier::default();
        let shifted_plus = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('+'),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), shifted_plus),
            LiveInputOutput::Action(LiveTerminalAction::OpenWorkspace)
        );
    }

    #[test]
    fn garden_is_reserved_only_after_the_leader() {
        let comma = || key(KeyCode::Char(','));
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), comma()),
            LiveInputOutput::Action(LiveTerminalAction::OpenGarden)
        );
        assert_eq!(
            LiveInputClassifier::default().classify(T0, comma()),
            LiveInputOutput::Passthrough(b",".to_vec())
        );
    }

    #[test]
    fn keyboard_help_is_reserved_only_after_the_leader() {
        for modifiers in [
            Modifiers::default(),
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        ] {
            let question = || {
                LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('?'),
                    modifiers,
                    KeyEventKind::Press,
                ))
            };
            assert_eq!(
                LiveInputClassifier::default().classify(T0, question()),
                LiveInputOutput::Passthrough(b"?".to_vec())
            );

            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), question()),
                LiveInputOutput::Action(LiveTerminalAction::KeyboardHelp)
            );
        }
    }

    #[test]
    fn director_chord_accepts_ctrl_g_and_plain_g() {
        for follow_up in [
            ctrl('g'),
            key(KeyCode::Char('\u{7}')),
            LiveInput::Raw(vec![7]),
        ] {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), follow_up),
                LiveInputOutput::Action(LiveTerminalAction::Director)
            );
        }

        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), key(KeyCode::Char('g'))),
            LiveInputOutput::Action(LiveTerminalAction::Director)
        );
    }

    #[test]
    fn plain_view_control_keys_reach_the_pty_without_a_leader() {
        // The restored follow-ups are reserved only after a Ctrl-O leader; a bare
        // press still types into the terminal.
        for character in ['?', ',', 'c', 'x', 'u', 'd', 'w'] {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, key(KeyCode::Char(character))),
                LiveInputOutput::Passthrough(character.to_string().into_bytes())
            );
        }
        // Ctrl-X has one management meaning, while a focused live pane still
        // receives the same byte through the Key adapter.
        for input in [ctrl('x'), key(KeyCode::Char('\u{18}'))] {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, input),
                LiveInputOutput::GlobalControl(GlobalControlChord::CtrlX)
            );
        }
    }

    #[test]
    fn global_control_table_matches_semantic_and_raw_forms_without_a_leader() {
        let cases = [
            (ctrl('c'), GlobalControlChord::CtrlC),
            (key(KeyCode::Char('\u{3}')), GlobalControlChord::CtrlC),
            (LiveInput::Raw(vec![3]), GlobalControlChord::CtrlC),
            (ctrl('q'), GlobalControlChord::CtrlQ),
            (key(KeyCode::Char('\u{11}')), GlobalControlChord::CtrlQ),
            (LiveInput::Raw(vec![17]), GlobalControlChord::CtrlQ),
            (ctrl('d'), GlobalControlChord::CtrlD),
            (key(KeyCode::Char('\u{4}')), GlobalControlChord::CtrlD),
            (LiveInput::Raw(vec![4]), GlobalControlChord::CtrlD),
            (ctrl('x'), GlobalControlChord::CtrlX),
            (ctrl_shift('X'), GlobalControlChord::CtrlX),
            (key(KeyCode::Char('\u{18}')), GlobalControlChord::CtrlX),
            (LiveInput::Raw(vec![24]), GlobalControlChord::CtrlX),
            (ctrl('/'), GlobalControlChord::Help),
            // Crossterm's legacy control-byte decoder may expose US (`0x1f`)
            // through the equivalent Ctrl-7 chord.
            (ctrl('7'), GlobalControlChord::Help),
            (key(KeyCode::Char('\u{1f}')), GlobalControlChord::Help),
            (LiveInput::Raw(vec![31]), GlobalControlChord::Help),
            (
                LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('_'),
                    Modifiers {
                        control: true,
                        shift: true,
                        ..Modifiers::default()
                    },
                    KeyEventKind::Press,
                )),
                GlobalControlChord::Help,
            ),
            (
                LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('?'),
                    Modifiers {
                        control: true,
                        shift: true,
                        ..Modifiers::default()
                    },
                    KeyEventKind::Press,
                )),
                GlobalControlChord::Help,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, input),
                LiveInputOutput::GlobalControl(expected)
            );
        }
    }

    #[test]
    fn pending_leader_consumes_unassigned_global_control_forms_and_resets() {
        let follow_ups = [
            ctrl('c'),
            key(KeyCode::Char('\u{3}')),
            LiveInput::Raw(vec![3]),
            ctrl('q'),
            key(KeyCode::Char('\u{11}')),
            LiveInput::Raw(vec![17]),
        ];
        for follow_up in follow_ups {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(1), follow_up),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(2), key(KeyCode::Char('z'))),
                LiveInputOutput::Passthrough(b"z".to_vec())
            );
        }
    }

    #[test]
    fn every_non_leader_key_is_forwarded_to_the_pane() {
        let cases = [
            (ctrl('r'), vec![0x12]),
            (ctrl('w'), vec![0x17]),
            (ctrl('^'), vec![0x1e]),
            (
                LiveInput::Key(KeyEvent::new(
                    KeyCode::Char('f'),
                    Modifiers {
                        alt: true,
                        ..Modifiers::default()
                    },
                    KeyEventKind::Press,
                )),
                b"\x1bf".to_vec(),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, input),
                LiveInputOutput::Passthrough(expected)
            );
        }
    }

    #[test]
    fn timeout_makes_the_next_input_fresh_passthrough() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert!(classifier.leader_pending(Duration::from_millis(999)));
        assert_eq!(
            classifier.classify(LEADER_TIMEOUT, key(KeyCode::Char('q'))),
            LiveInputOutput::Passthrough(b"q".to_vec())
        );
        assert!(!classifier.leader_pending(LEADER_TIMEOUT));
    }

    #[test]
    fn director_follow_up_is_plain_terminal_input_after_leader_timeout() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(LEADER_TIMEOUT, key(KeyCode::Char('g'))),
            LiveInputOutput::Passthrough(b"g".to_vec())
        );
    }

    #[test]
    fn timeout_boundary_restores_global_control_semantics() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(LEADER_TIMEOUT, LiveInput::Raw(vec![3])),
            LiveInputOutput::GlobalControl(GlobalControlChord::CtrlC)
        );
        assert!(!classifier.leader_pending(LEADER_TIMEOUT));
    }

    #[test]
    fn release_and_repeat_follow_ups_consume_and_reset_a_pending_leader() {
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            let mut classifier = LiveInputClassifier::default();
            assert_eq!(
                classifier.classify(T0, ctrl('o')),
                LiveInputOutput::Swallowed
            );
            let follow_up = LiveInput::Key(KeyEvent::new(
                KeyCode::Char('c'),
                Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                kind,
            ));
            assert_eq!(
                classifier.classify(Duration::from_millis(1), follow_up),
                LiveInputOutput::Swallowed
            );
            assert_eq!(
                classifier.classify(Duration::from_millis(2), ctrl('q')),
                LiveInputOutput::GlobalControl(GlobalControlChord::CtrlQ)
            );
        }
    }

    #[test]
    fn wheel_events_keep_the_pointer_cell_for_mode_aware_routing() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(
                T0,
                LiveInput::WheelUp {
                    column: 4,
                    row: 9,
                    notches: 3,
                },
            ),
            LiveInputOutput::Action(LiveTerminalAction::Wheel {
                up: true,
                column: 4,
                row: 9,
                notches: 3,
            })
        );
        assert_eq!(
            classifier.classify(
                T0,
                LiveInput::WheelDown {
                    column: 2,
                    row: 7,
                    notches: 2,
                },
            ),
            LiveInputOutput::Action(LiveTerminalAction::Wheel {
                up: false,
                column: 2,
                row: 7,
                notches: 2,
            })
        );
    }

    #[test]
    fn unknown_leader_follow_up_is_swallowed_once() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), key(KeyCode::Char('y'))),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(2), key(KeyCode::Char('y'))),
            LiveInputOutput::Passthrough(b"y".to_vec())
        );
    }

    #[test]
    fn paste_clears_a_pending_leader_without_losing_order() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), LiveInput::Paste(b"abc".to_vec())),
            LiveInputOutput::Passthrough(b"abc".to_vec())
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(2), key(KeyCode::Char('x'))),
            LiveInputOutput::Passthrough(b"x".to_vec())
        );
    }

    #[test]
    fn mouse_input_clears_a_pending_leader_without_reaching_the_terminal() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(
                Duration::from_millis(1),
                LiveInput::Mouse { column: 4, row: 9 },
            ),
            LiveInputOutput::Swallowed
        );
        assert!(!classifier.leader_pending(Duration::from_millis(1)));
    }

    #[test]
    fn garden_hover_preserves_the_pending_keyboard_leader() {
        let mut classifier = LiveInputClassifier::default();
        assert_eq!(
            classifier.classify(T0, ctrl('o')),
            LiveInputOutput::Swallowed
        );
        let now = Duration::from_millis(1);
        assert_eq!(
            classifier.classify(
                now,
                LiveInput::Pointer(PointerEvent {
                    kind: PointerKind::Move,
                    column: 7,
                    row: 3,
                })
            ),
            LiveInputOutput::Passthrough(Vec::new())
        );
        assert!(classifier.leader_pending(now));
    }

    #[test]
    fn pointer_inputs_without_a_leader_are_left_for_the_terminal_adapter() {
        for input in [
            LiveInput::Mouse { column: 4, row: 9 },
            LiveInput::Pointer(PointerEvent {
                kind: PointerKind::Drag,
                column: 4,
                row: 9,
            }),
        ] {
            assert_eq!(
                LiveInputClassifier::default().classify(T0, input),
                LiveInputOutput::Passthrough(Vec::new())
            );
        }
    }

    #[test]
    fn encoder_covers_remaining_portable_key_variants() {
        let cases = [
            (KeyCode::Enter, vec![b'\r']),
            (KeyCode::Backspace, vec![0x7f]),
            (KeyCode::Tab, vec![b'\t']),
            (KeyCode::BackTab, b"\x1b[Z".to_vec()),
            (KeyCode::Down, b"\x1b[B".to_vec()),
            (KeyCode::Left, b"\x1b[D".to_vec()),
            (KeyCode::Right, b"\x1b[C".to_vec()),
            (KeyCode::Insert, b"\x1b[2~".to_vec()),
            (KeyCode::Delete, b"\x1b[3~".to_vec()),
            (KeyCode::Function(1), b"\x1bOP".to_vec()),
            (KeyCode::Function(2), b"\x1bOQ".to_vec()),
            (KeyCode::Function(3), b"\x1bOR".to_vec()),
            (KeyCode::Function(4), b"\x1bOS".to_vec()),
            (KeyCode::Function(5), b"\x1b[15~".to_vec()),
            (KeyCode::Function(6), b"\x1b[17~".to_vec()),
            (KeyCode::Function(7), b"\x1b[18~".to_vec()),
            (KeyCode::Function(8), b"\x1b[19~".to_vec()),
            (KeyCode::Function(9), b"\x1b[20~".to_vec()),
            (KeyCode::Function(10), b"\x1b[21~".to_vec()),
            (KeyCode::Function(11), b"\x1b[23~".to_vec()),
            (KeyCode::Function(12), b"\x1b[24~".to_vec()),
            (KeyCode::Function(13), Vec::new()),
            (KeyCode::Unknown, Vec::new()),
        ];
        for (code, expected) in cases {
            assert_eq!(
                encode_key(&KeyEvent::new(
                    code,
                    Modifiers::default(),
                    KeyEventKind::Press
                )),
                expected
            );
        }
    }

    #[test]
    fn encoder_covers_modified_navigation_and_function_keys() {
        let alt_enter = KeyEvent::new(
            KeyCode::Enter,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_enter), b"\x1b\r".to_vec());
        let shift_enter = KeyEvent::new(
            KeyCode::Enter,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&shift_enter), b"\x1b[13;2u".to_vec());
        let ctrl_left = KeyEvent::new(
            KeyCode::Left,
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&ctrl_left), b"\x1b[1;5D".to_vec());
        let shift_delete = KeyEvent::new(
            KeyCode::Delete,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&shift_delete), b"\x1b[3;2~".to_vec());
        let ctrl_f1 = KeyEvent::new(
            KeyCode::Function(1),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&ctrl_f1), b"\x1b[1;5P".to_vec());
        let shift_tab = KeyEvent::new(
            KeyCode::Tab,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&shift_tab), b"\x1b[Z".to_vec());
        let alt_tab = KeyEvent::new(
            KeyCode::Tab,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_tab), b"\x1b\t".to_vec());
        let alt_backspace = KeyEvent::new(
            KeyCode::Backspace,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_backspace), b"\x1b\x7f".to_vec());
        let alt_escape = KeyEvent::new(
            KeyCode::Escape,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_escape), b"\x1b\x1b".to_vec());
    }

    #[test]
    fn encoder_covers_modified_control_and_fallback_keys() {
        for (ch, expected) in [
            (' ', vec![0x00]),
            ('[', vec![0x1b]),
            ('\\', vec![0x1c]),
            (']', vec![0x1d]),
            ('^', vec![0x1e]),
            ('_', vec![0x1f]),
            ('8', vec![0x7f]),
            ('-', b"\x1b[45;5u".to_vec()),
            (';', b"\x1b[59;5u".to_vec()),
        ] {
            let key = KeyEvent::new(
                KeyCode::Char(ch),
                Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                KeyEventKind::Press,
            );
            assert_eq!(encode_key(&key), expected);
        }
        let ctrl_tab = KeyEvent::new(
            KeyCode::Tab,
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&ctrl_tab), b"\x1b[9;5u".to_vec());
        let shift_alt_tab = KeyEvent::new(
            KeyCode::Tab,
            Modifiers {
                shift: true,
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&shift_alt_tab), b"\x1b\x1b[Z".to_vec());
        let alt_backtab = KeyEvent::new(
            KeyCode::BackTab,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_backtab), b"\x1b\x1b[Z".to_vec());
        let alt_a = KeyEvent::new(
            KeyCode::Char('a'),
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_a), b"\x1ba".to_vec());
        let ctrl_alt_a = KeyEvent::new(
            KeyCode::Char('a'),
            Modifiers {
                control: true,
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&ctrl_alt_a), vec![0x1b, 0x01]);
        let alt_unknown = KeyEvent::new(
            KeyCode::Unknown,
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&alt_unknown), [] as [u8; 0]);
        let ctrl_non_ascii = KeyEvent::new(
            KeyCode::Char('あ'),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        );
        assert_eq!(encode_key(&ctrl_non_ascii), "あ".as_bytes());
        let release = KeyEvent::new(
            KeyCode::Function(2),
            Modifiers::default(),
            KeyEventKind::Release,
        );
        assert_eq!(encode_key(&release), [] as [u8; 0]);
    }

    #[test]
    fn modifier_distinctions_do_not_steal_non_default_chords() {
        let mut classifier = LiveInputClassifier::default();
        let shifted = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('O'),
            Modifiers {
                control: true,
                shift: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            classifier.classify(T0, shifted),
            LiveInputOutput::Passthrough(vec![15])
        );
        assert_eq!(
            classifier.classify(Duration::from_millis(1), ctrl('o')),
            LiveInputOutput::Swallowed
        );
        let alt_follow_up = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('q'),
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            classifier.classify(Duration::from_millis(2), alt_follow_up),
            LiveInputOutput::Swallowed
        );
    }

    #[test]
    fn mouse_wheel_encoding_matches_sgr_and_legacy_terminal_protocols() {
        assert_eq!(
            encode_mouse_wheel(true, 4, 9, MouseProtocolEncoding::Sgr),
            b"\x1b[<64;5;10M"
        );
        assert_eq!(
            encode_mouse_wheel(false, 0, 0, MouseProtocolEncoding::Default),
            vec![0x1b, b'[', b'M', 97, 33, 33]
        );
        assert_eq!(
            encode_mouse_wheel(true, 200, 0, MouseProtocolEncoding::Utf8),
            vec![0x1b, b'[', b'M', 96, 0xc3, 0xa9, 33]
        );
        assert_eq!(
            encode_mouse_wheel(true, usize::MAX, usize::MAX, MouseProtocolEncoding::Default),
            vec![0x1b, b'[', b'M', 96, u8::MAX, u8::MAX]
        );
    }

    #[test]
    fn alternate_wheel_uses_the_program_cursor_key_mode() {
        assert_eq!(encode_wheel_arrows(true, true), b"\x1bOA".repeat(3));
        assert_eq!(encode_wheel_arrows(true, false), b"\x1b[A".repeat(3));
        assert_eq!(encode_wheel_arrows(false, true), b"\x1bOB".repeat(3));
        assert_eq!(encode_wheel_arrows(false, false), b"\x1b[B".repeat(3));
    }

    #[test]
    fn ctrl_o_e_opens_prompt_snippets() {
        let mut classifier = LiveInputClassifier::default();
        let ctrl_o = LiveInput::Key(KeyEvent::new(
            KeyCode::Char('o'),
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
            KeyEventKind::Press,
        ));
        assert_eq!(
            classifier.classify(T0, ctrl_o.clone()),
            LiveInputOutput::Swallowed
        );
        assert_eq!(
            classifier.classify(T0, key(KeyCode::Char('e'))),
            LiveInputOutput::Action(LiveTerminalAction::OpenSnippets)
        );
        assert_eq!(classifier.classify(T0, ctrl_o), LiveInputOutput::Swallowed);
        assert_eq!(
            classifier.classify(T0, LiveInput::Raw(vec![5])),
            LiveInputOutput::Action(LiveTerminalAction::OpenSnippets)
        );
    }
}
