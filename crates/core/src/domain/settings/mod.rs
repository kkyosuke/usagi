//! Application settings.
//!
//! The global, per-user preferences persisted as `settings.json` in the data
//! directory, plus workspace settings persisted beside a project. Theme, icon
//! rendering, modal interaction, and the generic Terminal PTY ceiling stay global; Agent,
//! Team, and Memory values are copied to a workspace when it is
//! registered and may then be changed independently.
//! Environment bindings ([`env`]) exist in both scopes and merge, so a workspace
//! adds to — or overrides — what every workspace inherits.
//!
//! Enum-valued settings degrade an unrecognised stored token to a sensible
//! default rather than failing the whole file, so a value written by a newer
//! usagi — or a hand-edited typo — never blocks loading. [`Theme`] does this with
//! `#[serde(other)]` on [`Theme::System`] (unknown → follow the OS).

mod env;

pub use env::{
    EnvBindings, EnvLimitError, MAX_CONCURRENT_SECRET_READS, MAX_ENV_BINDINGS,
    MAX_SECRET_REFERENCES, SECRET_REFERENCE_PREFIX, format_env_bindings, is_secret_reference,
    is_valid_env_name, parse_env_bindings, valid_bindings, validate_env_limits,
};

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Default number of daemon-owned generic Terminal PTYs admitted at once.
pub const DEFAULT_TERMINAL_MAX_CONCURRENT: u16 = 64;
/// Hard ceiling accepted from settings. This bounds PTYs and their file
/// descriptors even when screen and journal usage remain small.
pub const TERMINAL_MAX_CONCURRENT_MAX: u16 = 256;
/// Values offered by the Config screen. Hand-edited settings may use any value
/// in the supported range.
pub const TERMINAL_CONCURRENCY_PRESETS: [u16; 5] = [16, 32, 64, 128, 256];

/// Global safety ceiling for concurrently owned generic Terminal PTYs.
///
/// This is deliberately not the primary memory budget: terminal screens and
/// journals are bounded from their actual retained usage. It remains as a last
/// line of defence for OS PTYs, processes, threads, and file descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TerminalConcurrencyLimit(u16);

impl TerminalConcurrencyLimit {
    /// Build a supported limit.
    #[must_use]
    pub const fn new(value: u16) -> Option<Self> {
        if value >= 1 && value <= TERMINAL_MAX_CONCURRENT_MAX {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return the configured PTY ceiling.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0 as usize
    }

    /// Move through the Config screen's bounded presets.
    #[must_use]
    pub fn cycle(self, forward: bool) -> Self {
        let current = self.0;
        let next = if forward {
            TERMINAL_CONCURRENCY_PRESETS
                .into_iter()
                .find(|candidate| *candidate > current)
                .unwrap_or(TERMINAL_CONCURRENCY_PRESETS[0])
        } else {
            TERMINAL_CONCURRENCY_PRESETS
                .into_iter()
                .rev()
                .find(|candidate| *candidate < current)
                .unwrap_or(TERMINAL_MAX_CONCURRENT_MAX)
        };
        Self(next)
    }
}

impl Default for TerminalConcurrencyLimit {
    fn default() -> Self {
        Self(DEFAULT_TERMINAL_MAX_CONCURRENT)
    }
}

impl<'de> Deserialize<'de> for TerminalConcurrencyLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u16::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "terminal_max_concurrent must be between 1 and {TERMINAL_MAX_CONCURRENT_MAX}"
            ))
        })
    }
}

/// Default hours an Agent may stay idle before the daemon sleeps it.
pub const DEFAULT_AGENT_IDLE_SLEEP_HOURS: u16 = 24;
/// Longest idle threshold accepted from settings (30 days).
pub const AGENT_IDLE_SLEEP_HOURS_MAX: u16 = 720;
/// Values offered by the Config screen; `0` disables idle sleep. Hand-edited
/// settings may use any value in the supported range.
pub const AGENT_IDLE_SLEEP_HOURS_PRESETS: [u16; 8] = [0, 1, 6, 12, 24, 48, 72, 168];

/// Global threshold after which the daemon sleeps an idle, exactly resumable
/// Agent. `0` disables the automatic sleep.
///
/// A sleeping Agent keeps its session, worktree, and provider conversation, so
/// this trades a live process, an Agent slot, and terminal screen history for
/// an explicit resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AgentIdleSleepHours(u16);

impl AgentIdleSleepHours {
    /// Build a supported threshold.
    #[must_use]
    pub const fn new(value: u16) -> Option<Self> {
        if value <= AGENT_IDLE_SLEEP_HOURS_MAX {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return the configured hours; `0` means disabled.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }

    /// The idle time that triggers a sleep, or `None` when disabled.
    #[must_use]
    pub fn threshold(self) -> Option<Duration> {
        (self.0 != 0).then(|| Duration::from_hours(u64::from(self.0)))
    }

    /// Move through the Config screen's bounded presets.
    #[must_use]
    pub fn cycle(self, forward: bool) -> Self {
        let current = self.0;
        let next = if forward {
            AGENT_IDLE_SLEEP_HOURS_PRESETS
                .into_iter()
                .find(|candidate| *candidate > current)
                .unwrap_or(AGENT_IDLE_SLEEP_HOURS_PRESETS[0])
        } else {
            AGENT_IDLE_SLEEP_HOURS_PRESETS
                .into_iter()
                .rev()
                .find(|candidate| *candidate < current)
                .unwrap_or(AGENT_IDLE_SLEEP_HOURS_PRESETS[AGENT_IDLE_SLEEP_HOURS_PRESETS.len() - 1])
        };
        Self(next)
    }
}

impl Default for AgentIdleSleepHours {
    fn default() -> Self {
        Self(DEFAULT_AGENT_IDLE_SLEEP_HOURS)
    }
}

impl<'de> Deserialize<'de> for AgentIdleSleepHours {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u16::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "agent_idle_sleep_hours must be between 0 and {AGENT_IDLE_SLEEP_HOURS_MAX}"
            ))
        })
    }
}

/// Default hours a generic Terminal may stay idle before the daemon closes it.
pub const DEFAULT_TERMINAL_IDLE_CLOSE_HOURS: u16 = 24;
/// Longest idle threshold accepted from settings (30 days).
pub const TERMINAL_IDLE_CLOSE_HOURS_MAX: u16 = 720;
/// Values offered by the Config screen; `0` disables idle close. Hand-edited
/// settings may use any value in the supported range.
pub const TERMINAL_IDLE_CLOSE_HOURS_PRESETS: [u16; 8] = [0, 1, 6, 12, 24, 48, 72, 168];

/// Global threshold after which the daemon closes a forgotten generic Terminal.
/// `0` disables the automatic close.
///
/// Unlike a slept Agent, a closed shell cannot be resumed, so this key is
/// separate from [`AgentIdleSleepHours`] and can be disabled on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TerminalIdleCloseHours(u16);

impl TerminalIdleCloseHours {
    /// Build a supported threshold.
    #[must_use]
    pub const fn new(value: u16) -> Option<Self> {
        if value <= TERMINAL_IDLE_CLOSE_HOURS_MAX {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return the configured hours; `0` means disabled.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }

    /// The idle time that triggers a close, or `None` when disabled.
    #[must_use]
    pub fn threshold(self) -> Option<Duration> {
        (self.0 != 0).then(|| Duration::from_hours(u64::from(self.0)))
    }

    /// Move through the Config screen's bounded presets.
    #[must_use]
    pub fn cycle(self, forward: bool) -> Self {
        let current = self.0;
        let next = if forward {
            TERMINAL_IDLE_CLOSE_HOURS_PRESETS
                .into_iter()
                .find(|candidate| *candidate > current)
                .unwrap_or(TERMINAL_IDLE_CLOSE_HOURS_PRESETS[0])
        } else {
            TERMINAL_IDLE_CLOSE_HOURS_PRESETS
                .into_iter()
                .rev()
                .find(|candidate| *candidate < current)
                .unwrap_or(
                    TERMINAL_IDLE_CLOSE_HOURS_PRESETS[TERMINAL_IDLE_CLOSE_HOURS_PRESETS.len() - 1],
                )
        };
        Self(next)
    }
}

impl Default for TerminalIdleCloseHours {
    fn default() -> Self {
        Self(DEFAULT_TERMINAL_IDLE_CLOSE_HOURS)
    }
}

impl<'de> Deserialize<'de> for TerminalIdleCloseHours {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u16::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "terminal_idle_close_hours must be between 0 and {TERMINAL_IDLE_CLOSE_HOURS_MAX}"
            ))
        })
    }
}

/// UI color theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    /// A light palette.
    Light,
    /// A dark palette.
    Dark,
    /// Follow the OS appearance. The default, and the state an unrecognised
    /// stored token degrades to — so it must stay the last variant for
    /// `#[serde(other)]`.
    #[default]
    #[serde(other)]
    System,
}

/// Whether terminal chrome uses Nerd Font glyphs or readable text labels.
///
/// A terminal cannot report whether its configured font contains private-use
/// glyphs, so this is an explicit global preference. Nerd Font is the default
/// visual language; [`Self::Text`] is the deterministic fallback for terminals
/// without a patched font.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconMode {
    /// Use self-explanatory ASCII labels and markers.
    Text,
    /// Use Nerd Font glyphs for compact terminal chrome. This is also the
    /// fallback for unknown stored tokens.
    #[default]
    #[serde(other)]
    NerdFont,
}

/// How Overview and Closeup accept a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalSelectionMode {
    /// Type the command into a prompt.
    Prompt,
    /// Choose a command from the visible action list. The default, and the
    /// state an unrecognised stored token degrades to.
    #[default]
    #[serde(other)]
    Action,
}

/// How a newly detected PR may interrupt Home.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrAutoOpen {
    /// Open from Switch and Closeup when no other surface owns input.
    Always,
    /// Open only from Switch. This keeps live terminal input stable by default.
    #[default]
    SwitchOnly,
    /// Keep the modal closed and show a quiet notice.
    NotifyOnly,
    /// Update only the sidebar badge.
    #[serde(other)]
    Never,
}

/// Built-in Agent team structure selected from Config.
///
/// `None` preserves the role-less compatibility mode. The other values select
/// a code-defined role catalog; workspace `roles.toml` may layer over that
/// catalog without changing this stable selection token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamTemplate {
    /// Director → Manager → Worker.
    Hierarchical,
    /// Director directly coordinates parallel Workers.
    Flat,
    /// Planner → Implementer → Tester staged delivery.
    Pipeline,
    /// Director → Manager → Workers and a separate Reviewer for each change.
    Reviewed,
    /// Do not inject a built-in role catalog. The default, and the state an
    /// unrecognised stored token degrades to.
    #[default]
    #[serde(other)]
    None,
}

impl TeamTemplate {
    /// Every selectable Config value in display order.
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Hierarchical,
        Self::Flat,
        Self::Pipeline,
        Self::Reviewed,
    ];

    /// Select the adjacent value, wrapping at either edge.
    #[must_use]
    pub fn cycle(self, forward: bool) -> Self {
        let index = Self::ALL
            .iter()
            .position(|candidate| *candidate == self)
            .unwrap_or_default();
        let next = if forward {
            (index + 1) % Self::ALL.len()
        } else {
            (index + Self::ALL.len() - 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

/// Budget of a status probe whose CLI answers from local credentials alone.
/// Claude and the Codex-compatible CLIs read a token file and exit, but the
/// process start-up is not free: `claude auth status` boots a ~230 MB bundled
/// runtime and measured 0.8–0.9 s on an idle host and 1.3–1.5 s under CPU
/// contention, and the first run of a freshly auto-updated binary also pays
/// the OS code-signature scan. A two-second budget left less than 2x headroom,
/// so a busy host reported an installed, authenticated CLI as unavailable and
/// refused every launch. The budget only bounds a hung CLI, so it stays well
/// above the slowest healthy start-up instead of near the typical one.
const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget of Antigravity's probe. `agy models` is not a local credential read:
/// it starts the product's language server and lists the models the signed-in
/// account may use, which costs seconds of process start-up plus one network
/// round trip. Measured warm runs land between two and three seconds, so the
/// default budget classifies an installed, authenticated CLI as unavailable.
const ANTIGRAVITY_READINESS_TIMEOUT: Duration = Duration::from_secs(15);

/// Bytes retained per captured stream for a quiet status probe.
const DEFAULT_READINESS_OUTPUT_LIMIT: usize = 16 * 1024;

/// Antigravity's language server logs to stderr for the whole probe whenever it
/// cannot open its own log file, and readiness is decided by the first line of
/// output rather than its volume. A budget of seconds therefore needs a capture
/// bound that a chatty-but-successful probe cannot exhaust.
const ANTIGRAVITY_READINESS_OUTPUT_LIMIT: usize = 256 * 1024;

/// The public, non-secret status invocation that decides whether an agent CLI is
/// ready to launch.
///
/// It travels with the rest of the agent CLI vocabulary
/// ([`DefaultModel::readiness_command`]) so a provider cannot be added to the
/// picker without also declaring how a launcher proves that CLI is usable. The
/// arguments are literal, product-documented status subcommands: they carry no
/// credential, configuration path, or user input.
///
/// The bounds travel with the invocation for the same reason: how long a status
/// command may take, and how much it may print while taking it, is a property of
/// the product being probed, not of the launcher running it. A launcher that
/// applied one budget to every provider would report a healthy CLI as
/// unavailable purely because that product's status command is slower or
/// noisier than another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentReadinessCommand {
    program: &'static str,
    arguments: &'static [&'static str],
    timeout: Duration,
    output_limit: usize,
}

impl AgentReadinessCommand {
    /// The executable to run, identical to [`DefaultModel::command`].
    #[must_use]
    pub const fn program(self) -> &'static str {
        self.program
    }

    /// The status subcommand arguments passed to [`program`](Self::program).
    #[must_use]
    pub const fn arguments(self) -> &'static [&'static str] {
        self.arguments
    }

    /// How long this product's status command may run before a launcher
    /// terminates it and reports the CLI unavailable.
    #[must_use]
    pub const fn timeout(self) -> Duration {
        self.timeout
    }

    /// Bytes a launcher retains from each captured stream while the probe runs.
    #[must_use]
    pub const fn output_limit(self) -> usize {
        self.output_limit
    }
}

/// The cloud model provider used when a new Agent pane has no explicit profile.
///
/// This is also the closed vocabulary a user selects from with the Closeup
/// `agent -m <model>` command, so [`selector`](Self::selector),
/// [`profile_id`](Self::profile_id), [`command`](Self::command), and
/// [`readiness_command`](Self::readiness_command) are the single source of truth
/// for the typed token, the daemon profile it launches, the executable whose
/// presence makes it usable, and the status probe that proves it usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultModel {
    /// Anthropic Claude, launched through the `claude` profile.
    Claude,
    /// Google Antigravity CLI, launched through the `agy` profile.
    Agy,
    /// `OpenAI`, launched through the Codex `codex` profile.
    #[default]
    #[serde(rename = "openai", other)]
    OpenAi,
}

/// Parse the public version without retaining paths or arbitrary probe text.
#[must_use]
pub fn cli_version(line: &str) -> Option<[u32; 3]> {
    let line = line.strip_prefix("codex-cli ").unwrap_or(line);
    let mut parts = line.split_whitespace().next()?.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

#[test]
fn parses_only_stable_agent_cli_versions() {
    assert_eq!(cli_version("codex-cli 0.178.0"), Some([0, 178, 0]));
    assert_eq!(cli_version("2.1.348 (Claude Code)"), Some([2, 1, 348]));
    assert_eq!(cli_version("1.5.31"), Some([1, 5, 31]));
    for text in ["", "2", "2.1", "2.1.257.0", "2.1.257-dev", "unknown"] {
        assert_eq!(cli_version(text), None);
    }
}

impl DefaultModel {
    /// Every selectable model provider, in the order menus and completion list
    /// them.
    pub const ALL: [Self; 3] = [Self::Claude, Self::OpenAi, Self::Agy];

    /// Stable daemon profile ID selected by this model provider.
    #[must_use]
    pub const fn profile_id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::OpenAi => "codex",
        }
    }

    /// The executable this provider runs. Its presence on `PATH` is what makes
    /// the provider selectable (see [`AvailableModels`]). It is deliberately
    /// distinct from [`profile_id`](Self::profile_id): the writable state grant
    /// is keyed by the provider, never by the program it execs.
    #[must_use]
    pub const fn command(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::OpenAi => "codex",
        }
    }

    /// The `$HOME`-relative directory this provider's CLI must be allowed to
    /// write while it is managed by usagi.
    ///
    /// It belongs next to [`command`](Self::command) because the executable and
    /// the writable state directory are one fact: a launcher that confines
    /// writes has to grant the state of the CLI it actually spawns, and a renamed
    /// executable must not leave that grant pointing at another provider's
    /// state. AGY is deliberately narrower: auth is
    /// held by the OS keyring and only conversation databases need persistent
    /// writes. Keeping the rest of `~/.gemini` outside the grant prevents a
    /// managed tool from replacing global rules, skills, plugins, or scripts
    /// that AGY automatically executes on a later launch.
    #[must_use]
    pub const fn state_directory(self) -> &'static str {
        match self {
            Self::Claude => ".claude",
            Self::Agy => ".gemini/antigravity-cli/conversations",
            Self::OpenAi => ".codex",
        }
    }

    /// The `$HOME`-relative path prefix of the global config this provider's CLI
    /// writes next to its state directory, when it keeps that config outside the
    /// directory itself (Claude writes `~/.claude.json`). Codex keeps its config
    /// inside [`state_directory`](Self::state_directory), so it has no separate
    /// prefix.
    ///
    /// It is a **prefix**, not one file: Claude saves the config by writing
    /// `~/.claude.json.tmp.<pid>.<random>` under the `~/.claude.json.lock` lock and
    /// renaming it over `~/.claude.json`, and keeps `~/.claude.json.backup.<ms>`
    /// snapshots beside it. A launcher that grants only the exact file leaves every
    /// save failing, so onboarding, folder trust and MCP approvals never persist.
    #[must_use]
    pub const fn global_config_prefix(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some(".claude.json"),
            Self::Agy | Self::OpenAi => None,
        }
    }

    /// The user-facing token typed after `agent -m` and shown in the picker.
    #[must_use]
    pub const fn selector(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::OpenAi => "codex",
        }
    }

    /// The non-secret status probe a launcher runs before spawning this
    /// provider's CLI.
    ///
    /// Codex proves readiness with `login status`, Claude with `auth status`,
    /// and Antigravity with its authenticated model listing. The probe
    /// deliberately reuses [`command`](Self::command) rather than naming an
    /// executable again, so a renamed executable cannot leave the probe pointing
    /// at the old one.
    #[must_use]
    pub const fn readiness_command(self) -> AgentReadinessCommand {
        AgentReadinessCommand {
            program: self.command(),
            arguments: match self {
                Self::Claude => &["auth", "status"],
                Self::Agy => &["models"],
                Self::OpenAi => &["login", "status"],
            },
            timeout: match self {
                Self::Agy => ANTIGRAVITY_READINESS_TIMEOUT,
                Self::Claude | Self::OpenAi => DEFAULT_READINESS_TIMEOUT,
            },
            output_limit: match self {
                Self::Agy => ANTIGRAVITY_READINESS_OUTPUT_LIMIT,
                Self::Claude | Self::OpenAi => DEFAULT_READINESS_OUTPUT_LIMIT,
            },
        }
    }

    /// The single decision a launcher makes about readiness: resolve a product
    /// token to the status probe that proves that CLI usable, or refuse.
    ///
    /// The token is resolved with [`from_selector`](Self::from_selector), so a
    /// profile ID and a selector both reach the same probe, and an unknown token
    /// yields `None`, which keeps a launcher fail-closed on a product it does
    /// not model.
    #[must_use]
    pub fn readiness_command_for(token: &str) -> Option<AgentReadinessCommand> {
        Self::from_selector(token).map(Self::readiness_command)
    }

    /// Resolve a user-typed token to its provider, accepting the
    /// [`selector`](Self::selector), the [`profile_id`](Self::profile_id), and
    /// the [`command`](Self::command) case-insensitively. `-`, `_`, and `.` are
    /// treated as the same separator.
    #[must_use]
    pub fn from_selector(token: &str) -> Option<Self> {
        let normalize = |value: &str| value.trim().to_ascii_lowercase().replace(['_', '.'], "-");
        let token = normalize(token);
        (!token.is_empty()).then_some(())?;
        Self::ALL.into_iter().find(|model| {
            [model.selector(), model.profile_id(), model.command()]
                .into_iter()
                .any(|candidate| normalize(candidate) == token)
        })
    }
}

/// The model providers this machine can actually launch.
///
/// Availability is observed by the composition root as one snapshot (without
/// executing provider CLIs) and injected, so every surface that offers a
/// provider — the Config screen, the Closeup `agent -m` picker and completion,
/// and the Director launch picker —
/// offers exactly the same set. A provider qualifies when its
/// [`command`](DefaultModel::command) is on `PATH`; `usagi_core::infrastructure::runtime_model::observe_available_models`
/// is the one place that decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AvailableModels {
    claude: bool,
    agy: bool,
    open_ai: bool,
}

impl AvailableModels {
    /// Construct availability from an observed set of providers.
    #[must_use]
    pub fn new(models: impl IntoIterator<Item = DefaultModel>) -> Self {
        let mut available = Self::default();
        for model in models {
            match model {
                DefaultModel::Claude => available.claude = true,
                DefaultModel::Agy => available.agy = true,
                DefaultModel::OpenAi => available.open_ai = true,
            }
        }
        available
    }

    /// Availability used by callers that do not supply a system probe.
    #[must_use]
    pub fn all() -> Self {
        Self::new(DefaultModel::ALL)
    }

    /// Whether no provider is installed.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.claude && !self.agy && !self.open_ai
    }

    /// Whether this exact provider can be selected.
    #[must_use]
    pub const fn contains(self, model: DefaultModel) -> bool {
        match model {
            DefaultModel::Claude => self.claude,
            DefaultModel::Agy => self.agy,
            DefaultModel::OpenAi => self.open_ai,
        }
    }

    /// Every selectable provider in [`DefaultModel::ALL`] order.
    pub fn iter(self) -> impl Iterator<Item = DefaultModel> {
        DefaultModel::ALL
            .into_iter()
            .filter(move |model| self.contains(*model))
    }

    /// The first selectable provider, used when a stored choice is not
    /// installed.
    #[must_use]
    pub fn first(self) -> Option<DefaultModel> {
        // `OpenAi` is the stored default, so it stays the first offer whenever
        // it is installed.
        [
            DefaultModel::OpenAi,
            DefaultModel::Claude,
            DefaultModel::Agy,
        ]
        .into_iter()
        .find(|model| self.contains(*model))
    }

    /// The next selectable provider after `model`, wrapping in
    /// [`DefaultModel::ALL`] order.
    #[must_use]
    pub fn next(self, model: DefaultModel) -> Option<DefaultModel> {
        let ordered: Vec<_> = self.iter().collect();
        let position = ordered.iter().position(|candidate| *candidate == model);
        match position {
            Some(index) => ordered.get((index + 1) % ordered.len()).copied(),
            None => self.first(),
        }
    }
}

/// The global, per-user application settings.
///
/// A missing field (and the whole file) falls back to [`Default`], and each enum
/// field degrades an unrecognised token to its default, so an older or
/// hand-edited `settings.json` still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The UI color theme.
    pub theme: Theme,
    /// Nerd Font glyphs or text fallbacks for terminal chrome.
    pub icon_mode: IconMode,
    /// The command-selection interaction used by Overview and Closeup modals.
    pub modal_selection_mode: ModalSelectionMode,
    /// Whether a newly detected PR opens its modal automatically.
    pub pr_auto_open: PrAutoOpen,
    /// Global generic Terminal PTY safety ceiling. Actual screen and journal
    /// memory are bounded independently by their retained usage.
    pub terminal_max_concurrent: TerminalConcurrencyLimit,
    /// Hours an Agent may stay idle before the daemon sleeps it; `0` disables.
    pub agent_idle_sleep_hours: AgentIdleSleepHours,
    /// Hours a generic Terminal may stay idle before the daemon closes it; `0`
    /// disables.
    pub terminal_idle_close_hours: TerminalIdleCloseHours,
    /// The provider used for Agent panes when no profile is selected explicitly.
    pub default_model: DefaultModel,
    /// Fully-qualified Git ref selected by default when creating a session.
    /// `None` follows the workspace's current checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// Whether durable-memory MCP tools are available to agents.
    pub memory_enabled: bool,
    /// Built-in role catalog used for new and resumed Agent work.
    pub team_template: TeamTemplate,
    /// Environment bindings injected into every workspace's Agent and terminal
    /// children. The key is the variable name, the value a literal or a
    /// `op://…` secret reference; a workspace adds to or overrides them through
    /// [`LocalSettings::env`]. Read the usable ones with [`Self::env_bindings`].
    pub env: EnvBindings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            icon_mode: IconMode::default(),
            modal_selection_mode: ModalSelectionMode::default(),
            pr_auto_open: PrAutoOpen::default(),
            terminal_max_concurrent: TerminalConcurrencyLimit::default(),
            agent_idle_sleep_hours: AgentIdleSleepHours::default(),
            terminal_idle_close_hours: TerminalIdleCloseHours::default(),
            default_model: DefaultModel::default(),
            default_branch: None,
            memory_enabled: true,
            team_template: TeamTemplate::default(),
            // No environment is injected unless it is configured explicitly.
            env: EnvBindings::new(),
        }
    }
}

impl Settings {
    /// Replace the fields owned by the Config surface, keeping settings owned
    /// by dedicated editors and runtime integrations.
    ///
    /// Config saves merge their draft into the latest persisted document. This
    /// prevents a Config modal opened earlier from rolling back a concurrent
    /// environment or local-LLM update. If another Config writer changed the
    /// same owned field, the writer that saves last deliberately wins.
    #[must_use]
    pub fn with_config(mut self, settings: &Self) -> Self {
        self.theme = settings.theme;
        self.icon_mode = settings.icon_mode;
        self.modal_selection_mode = settings.modal_selection_mode;
        self.pr_auto_open = settings.pr_auto_open;
        self.terminal_max_concurrent = settings.terminal_max_concurrent;
        self.agent_idle_sleep_hours = settings.agent_idle_sleep_hours;
        self.terminal_idle_close_hours = settings.terminal_idle_close_hours;
        self.default_model = settings.default_model;
        self.memory_enabled = settings.memory_enabled;
        self.team_template = settings.team_template;
        self
    }

    /// Apply workspace-owned Agent, Base branch, Team, Memory, and
    /// environment values over this global baseline. Theme, icon rendering, modal interaction,
    /// and the generic Terminal PTY ceiling always remain global.
    ///
    /// Environment bindings accumulate rather than replace: the workspace map is
    /// layered on top of the global one, so a same-named binding takes the
    /// workspace value and everything else stays inherited.
    #[must_use]
    pub fn with_local(mut self, local: &LocalSettings) -> Self {
        if let Some(model) = local.default_model {
            self.default_model = model;
        }
        if let Some(branch) = &local.default_branch {
            self.default_branch = Some(branch.clone());
        }
        if let Some(enabled) = local.memory_enabled {
            self.memory_enabled = enabled;
        }
        if let Some(template) = local.team_template {
            self.team_template = template;
        }
        for (name, value) in valid_bindings(&local.env) {
            self.env.insert(name.to_owned(), value.to_owned());
        }
        self
    }
}

/// Per-workspace Agent, Base branch, Team, and Memory settings stored in
/// `<workspace>/.usagi/settings.json` (or the development-mode-specific `dev`
/// directory).
///
/// These values are initialized from the global workspace defaults when a
/// workspace is registered. An absent or unrecognised field temporarily defers
/// to the global value, which keeps older and hand-edited files safe to load.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    #[serde(deserialize_with = "deserialize_local_default_model")]
    pub default_model: Option<DefaultModel>,
    /// Workspace-specific session base ref. Absence follows the current checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub memory_enabled: Option<bool>,
    /// Workspace override for the built-in team template.
    #[serde(deserialize_with = "deserialize_local_team_template")]
    pub team_template: Option<TeamTemplate>,
    /// Environment bindings this workspace adds to the global ones. An empty map
    /// means the workspace uses exactly what it inherits.
    pub env: EnvBindings,
}

impl LocalSettings {
    /// Replace the Agent, Base branch, Team, and Memory choices with
    /// `settings`, keeping this workspace's own environment bindings.
    ///
    /// The Config surface edits a merged [`Settings`] view, which carries the
    /// *inherited* environment; writing that view back verbatim would copy every
    /// global binding into the workspace file. Config saves therefore go through
    /// here so the workspace keeps owning only what it declared itself.
    #[must_use]
    pub fn with_config(mut self, settings: &Settings) -> Self {
        self.default_model = Some(settings.default_model);
        self.default_branch.clone_from(&settings.default_branch);
        self.memory_enabled = Some(settings.memory_enabled);
        self.team_template = Some(settings.team_template);
        self
    }
}

impl From<&Settings> for LocalSettings {
    fn from(settings: &Settings) -> Self {
        Self::default().with_config(settings)
    }
}

fn deserialize_local_default_model<'de, D>(
    deserializer: D,
) -> Result<Option<DefaultModel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let token = Option::<String>::deserialize(deserializer)?;
    Ok(match token.as_deref() {
        Some("claude") => Some(DefaultModel::Claude),
        Some("agy") => Some(DefaultModel::Agy),
        Some("openai") => Some(DefaultModel::OpenAi),
        _ => None,
    })
}

fn deserialize_local_team_template<'de, D>(
    deserializer: D,
) -> Result<Option<TeamTemplate>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let token = Option::<String>::deserialize(deserializer)?;
    Ok(match token.as_deref() {
        Some("hierarchical") => Some(TeamTemplate::Hierarchical),
        Some("flat") => Some(TeamTemplate::Flat),
        Some("pipeline") => Some(TeamTemplate::Pipeline),
        Some("reviewed") => Some(TeamTemplate::Reviewed),
        // `none` and unknown future values both disable delegation instead of
        // inheriting a potentially more permissive global template.
        Some(_) => Some(TeamTemplate::None),
        None => None,
    })
}

#[cfg(test)]
mod tests;
