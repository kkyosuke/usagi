//! Config screen state and rendering.

use std::time::Duration;

use usagi_core::domain::session_cache::SessionCachePolicy;
use usagi_core::domain::settings::{
    AgentIdleSleepHours, DefaultModel, EnvBindings, IconMode, ModalSelectionMode, PrAutoOpen,
    Settings, TeamTemplate, TerminalIdleCloseHours, Theme, format_env_bindings,
};
use usagi_core::usecase::settings::{SettingsPort, SettingsScope};

use crate::presentation::layouts::mascot_screen;
use crate::presentation::theme::{Role, Style, editor_surface_style};
use crate::presentation::widgets::{self, modal, select};
use crate::usecase::application::{
    Key, controller::BranchChoice, environment_source::EnvironmentSourceEditor,
};

const TITLE: &str = "Config";
const FOOTER: &str = "↑↓: select  ←→: change  ●: unsaved  Enter: save  Esc: back";
const MODAL_INNER_WIDTH: usize = 64;
const MODAL_BODY_HEIGHT: usize = 12;
const MODAL_FOOTER: &str = "↑↓: select  ←→: change  Enter: save  Esc: back";
const SECTION_HEADING_WIDTH: usize = 41;
const ENVIRONMENT_INNER_WIDTH: usize = 64;
const ENVIRONMENT_MAX_ROWS: usize = 10;
const ENVIRONMENT_TEXTAREA_WIDTH: usize = ENVIRONMENT_INNER_WIDTH - 4;
const TEAM_PICKER_INNER_WIDTH: usize = 76;
const TEAM_PICKER_FOOTER: &str = "←→: card   ↑↓: template/none   Enter: apply   Esc: cancel";
const TEAM_PICKER_COMPACT_FOOTER: &str = "↑↓: select  Enter: apply  Esc: cancel";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeamCard {
    Hierarchical,
    Flat,
    Pipeline,
    Reviewed,
}

impl TeamCard {
    const ALL: [Self; 4] = [
        Self::Hierarchical,
        Self::Flat,
        Self::Pipeline,
        Self::Reviewed,
    ];

    const fn template(self) -> TeamTemplate {
        match self {
            Self::Hierarchical => TeamTemplate::Hierarchical,
            Self::Flat => TeamTemplate::Flat,
            Self::Pipeline => TeamTemplate::Pipeline,
            Self::Reviewed => TeamTemplate::Reviewed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TeamPicker {
    card: TeamCard,
    none_focused: bool,
}

impl TeamPicker {
    const fn new(template: TeamTemplate) -> Self {
        match template {
            TeamTemplate::None => Self {
                card: TeamCard::Hierarchical,
                none_focused: true,
            },
            TeamTemplate::Hierarchical => Self {
                card: TeamCard::Hierarchical,
                none_focused: false,
            },
            TeamTemplate::Flat => Self {
                card: TeamCard::Flat,
                none_focused: false,
            },
            TeamTemplate::Pipeline => Self {
                card: TeamCard::Pipeline,
                none_focused: false,
            },
            TeamTemplate::Reviewed => Self {
                card: TeamCard::Reviewed,
                none_focused: false,
            },
        }
    }

    const fn selected(self) -> TeamTemplate {
        if self.none_focused {
            TeamTemplate::None
        } else {
            self.card.template()
        }
    }
}

/// Time between frames while the Save button's highlight wave is moving.
pub const SAVE_WAVE_TICK: Duration = Duration::from_millis(60);
/// A full sweep across the four-letter Save caption, including its fade-out.
pub const SAVE_WAVE_FRAMES: usize = 6;

/// How long the `done` confirmation stays on screen before the Config screen
/// returns home on its own, with no key press. Short enough to feel immediate,
/// long enough to read — a peer of the other screen-timing constants
/// (`splash::ANIM_TICK`, `SIDEBAR_DOUBLE_CLICK`). This constant is the single
/// source of truth for the Config save confirmation dwell.
pub const DONE_DISPLAY: Duration = Duration::from_millis(600);

/// The Save action's lifecycle across a single save. The screen graph draws the
/// `Saving` wave before the blocking write and holds the `Done` frame for
/// [`DONE_DISPLAY`] before returning home; a failed write drops back to `Idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SavePhase {
    /// No save in flight; the button reads `Save`.
    #[default]
    Idle,
    /// A save has begun and the blocking write is about to run (loading).
    Saving,
    /// The write succeeded; the confirmation is on screen until the dwell ends.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Field {
    #[default]
    Theme,
    Icons,
    ModalSelectionMode,
    TerminalLimit,
    AgentIdleSleep,
    TerminalIdleClose,
    PrAutoOpen,
    Environment,
    SessionSetup,
    CacheCleanup,
    DefaultModel,
    DefaultBranch,
    TeamTemplate,
    Memory,
    Save,
}

/// Agent-model CLIs available to the Config screen.
///
/// The availability vocabulary is shared with the Closeup `agent -m` picker, so
/// both surfaces offer exactly the installed CLIs
/// ([`AvailableModels`](usagi_core::domain::settings::AvailableModels) is the
/// single source of truth).
pub type AvailableAgentModels = usagi_core::domain::settings::AvailableModels;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopeSettings {
    saved: Settings,
    draft: Settings,
}

impl ScopeSettings {
    fn is_dirty(&self) -> bool {
        self.draft != self.saved
    }
}

/// Editable Config screen state. Global Config edits application preferences
/// and workspace defaults; the Overview modal edits only the current
/// workspace's Agent, Team, and Memory choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    scope: SettingsScope,
    field: Field,
    settings: ScopeSettings,
    available_models: AvailableAgentModels,
    branches: Vec<BranchChoice>,
    notice: Option<String>,
    save_phase: SavePhase,
    save_animation_frame: usize,
    environment_editor: Option<EnvironmentSourceEditor>,
    environment_initial: String,
    environment_error: Option<String>,
    setup_commands: Vec<String>,
    setup_commands_editor: Option<EnvironmentSourceEditor>,
    setup_commands_initial: String,
    setup_commands_error: Option<String>,
    cache_cleanup: SessionCachePolicy,
    cache_cleanup_editor: Option<EnvironmentSourceEditor>,
    cache_cleanup_initial: String,
    cache_cleanup_error: Option<String>,
    team_picker: Option<TeamPicker>,
    team_picker_compact: bool,
    close_confirm: Option<crate::usecase::application::controller::NoteCloseChoice>,
}

impl Config {
    /// Read Global settings from `port` and initialize its draft. A failed read
    /// falls back to defaults while surfacing a safe error.
    #[must_use]
    pub fn load(port: &mut dyn SettingsPort) -> Self {
        Self::load_with_available_models(port, AvailableAgentModels::all())
    }

    /// Read Global settings and constrain Agent choices to installed CLIs.
    #[must_use]
    pub fn load_with_available_models(
        port: &mut dyn SettingsPort,
        available_models: AvailableAgentModels,
    ) -> Self {
        Self::load_scope(port, SettingsScope::Global, available_models)
    }

    fn load_scope(
        port: &mut dyn SettingsPort,
        scope: SettingsScope,
        available_models: AvailableAgentModels,
    ) -> Self {
        let (saved, mut error) = read_scope(port, scope);
        let setup_commands = if scope == SettingsScope::Workspace {
            match port.read_workspace_setup_commands() {
                Ok(commands) => commands,
                Err(setup_error) => {
                    error = Some(safe_error_notice("Load failed", &setup_error));
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let cache_cleanup = if scope == SettingsScope::Workspace {
            match port.read_workspace_cache_cleanup() {
                Ok(policy) => policy,
                Err(cache_error) => {
                    error = Some(safe_error_notice("Load failed", &cache_error));
                    SessionCachePolicy::default()
                }
            }
        } else {
            SessionCachePolicy::default()
        };
        let draft = available_models
            .first()
            .filter(|_| !available_models.contains(saved.default_model))
            .map_or(saved.clone(), |model| Settings {
                default_model: model,
                ..saved.clone()
            });
        let field = match scope {
            SettingsScope::Global => Field::Theme,
            SettingsScope::Workspace if available_models.is_empty() => Field::Environment,
            SettingsScope::Workspace => Field::DefaultModel,
        };
        Self {
            scope,
            field,
            settings: ScopeSettings { saved, draft },
            available_models,
            branches: Vec::new(),
            notice: error,
            save_phase: SavePhase::Idle,
            save_animation_frame: 0,
            environment_editor: None,
            environment_initial: String::new(),
            environment_error: None,
            setup_commands,
            setup_commands_editor: None,
            setup_commands_initial: String::new(),
            setup_commands_error: None,
            cache_cleanup,
            cache_cleanup_editor: None,
            cache_cleanup_initial: String::new(),
            cache_cleanup_error: None,
            team_picker: None,
            team_picker_compact: false,
            close_confirm: None,
        }
    }

    /// Open workspace settings without Git-ref candidates in controller/view tests.
    #[must_use]
    #[cfg(test)]
    pub fn load_workspace_with_available_models(
        port: &mut dyn SettingsPort,
        available_models: AvailableAgentModels,
    ) -> Self {
        Self::load_scope(port, SettingsScope::Workspace, available_models)
    }

    /// Read workspace settings with the Git refs offered by the session-create
    /// picker. Config stores the selected fully-qualified ref, while rendering
    /// the same safe local/remote labels as the create form.
    #[must_use]
    pub fn load_workspace_with_available_models_and_branches(
        port: &mut dyn SettingsPort,
        available_models: AvailableAgentModels,
        branches: &[BranchChoice],
    ) -> Self {
        let mut config = Self::load_scope(port, SettingsScope::Workspace, available_models);
        config.branches = branches.to_vec();
        config
    }

    /// Returns the selected persistence scope.
    #[must_use]
    pub fn scope(&self) -> SettingsScope {
        self.scope
    }

    /// Returns the selected editable setting.
    #[must_use]
    pub fn field(&self) -> Field {
        self.field
    }

    /// Move to the next setting or Save action.
    pub fn next_field(&mut self) {
        self.field = match self.scope {
            SettingsScope::Global => match self.field {
                Field::Theme => Field::Icons,
                Field::Icons => Field::ModalSelectionMode,
                Field::ModalSelectionMode => Field::TerminalLimit,
                Field::TerminalLimit => Field::AgentIdleSleep,
                Field::AgentIdleSleep => Field::TerminalIdleClose,
                Field::TerminalIdleClose => Field::Environment,
                Field::Environment => Field::DefaultModel,
                Field::DefaultModel
                | Field::DefaultBranch
                | Field::SessionSetup
                | Field::CacheCleanup => Field::TeamTemplate,
                Field::TeamTemplate => Field::Memory,
                Field::Memory => Field::PrAutoOpen,
                Field::PrAutoOpen => Field::Save,
                Field::Save => Field::Theme,
            },
            SettingsScope::Workspace => match self.field {
                Field::DefaultModel => Field::Environment,
                Field::Environment => Field::DefaultBranch,
                Field::DefaultBranch => Field::SessionSetup,
                Field::SessionSetup => Field::CacheCleanup,
                Field::CacheCleanup => Field::TeamTemplate,
                Field::TeamTemplate => Field::Memory,
                Field::Memory => Field::Save,
                Field::Save
                | Field::Theme
                | Field::Icons
                | Field::ModalSelectionMode
                | Field::TerminalLimit
                | Field::AgentIdleSleep
                | Field::TerminalIdleClose
                | Field::PrAutoOpen => Field::DefaultModel,
            },
        };
        if self.field == Field::DefaultModel && self.available_models.is_empty() {
            self.field = match self.scope {
                SettingsScope::Global => Field::TeamTemplate,
                SettingsScope::Workspace => Field::Environment,
            };
        }
        self.notice = None;
    }

    /// Move to the previous editable setting.
    pub fn previous_field(&mut self) {
        self.field = match self.scope {
            SettingsScope::Global => match self.field {
                Field::Theme => Field::Save,
                Field::Icons => Field::Theme,
                Field::ModalSelectionMode => Field::Icons,
                Field::TerminalLimit => Field::ModalSelectionMode,
                Field::AgentIdleSleep => Field::TerminalLimit,
                Field::TerminalIdleClose => Field::AgentIdleSleep,
                Field::Environment => Field::TerminalIdleClose,
                Field::DefaultModel
                | Field::DefaultBranch
                | Field::SessionSetup
                | Field::CacheCleanup => Field::Environment,
                Field::TeamTemplate => Field::DefaultModel,
                Field::Memory => Field::TeamTemplate,
                Field::PrAutoOpen => Field::Memory,
                Field::Save => Field::PrAutoOpen,
            },
            SettingsScope::Workspace => match self.field {
                Field::Environment => Field::DefaultModel,
                Field::TeamTemplate => Field::CacheCleanup,
                Field::CacheCleanup => Field::SessionSetup,
                Field::SessionSetup => Field::DefaultBranch,
                Field::DefaultBranch => Field::Environment,
                Field::Memory => Field::TeamTemplate,
                Field::Save => Field::Memory,
                Field::DefaultModel
                | Field::Theme
                | Field::Icons
                | Field::ModalSelectionMode
                | Field::TerminalLimit
                | Field::AgentIdleSleep
                | Field::TerminalIdleClose
                | Field::PrAutoOpen => Field::Save,
            },
        };
        if self.field == Field::DefaultModel && self.available_models.is_empty() {
            self.field = match self.scope {
                SettingsScope::Global => Field::Environment,
                SettingsScope::Workspace => Field::Save,
            };
        }
        self.notice = None;
    }

    /// Returns whether the selected scope has an unsaved draft.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.current().is_dirty()
    }

    /// Returns the selected scope's editable settings.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.current().draft
    }

    /// Returns the latest save or load feedback, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Cycle the selected scope's theme. Either arrow direction uses the same
    /// two non-system alternatives before returning to system.
    pub fn cycle_theme(&mut self, forward: bool) {
        let theme = &mut self.current_mut().draft.theme;
        *theme = match (*theme, forward) {
            (Theme::System, true) | (Theme::Light, false) => Theme::Dark,
            (Theme::Dark, true) | (Theme::System, false) => Theme::Light,
            (Theme::Light, true) | (Theme::Dark, false) => Theme::System,
        };
        self.notice = None;
    }

    /// Toggle between Nerd Font glyphs and readable text fallbacks.
    pub fn cycle_icon_mode(&mut self) {
        let mode = &mut self.current_mut().draft.icon_mode;
        *mode = match *mode {
            IconMode::NerdFont => IconMode::Text,
            IconMode::Text => IconMode::NerdFont,
        };
        self.notice = None;
    }

    /// Toggle how Overview and Closeup accept a command.
    pub fn cycle_modal_selection_mode(&mut self) {
        let mode = &mut self.current_mut().draft.modal_selection_mode;
        *mode = match *mode {
            ModalSelectionMode::Action => ModalSelectionMode::Prompt,
            ModalSelectionMode::Prompt => ModalSelectionMode::Action,
        };
        self.notice = None;
    }

    /// Cycle the global generic Terminal PTY safety ceiling.
    pub fn cycle_terminal_limit(&mut self, forward: bool) {
        let limit = &mut self.current_mut().draft.terminal_max_concurrent;
        *limit = limit.cycle(forward);
        self.notice = None;
    }

    /// Cycle how long an Agent may stay idle before the daemon sleeps it.
    pub fn cycle_agent_idle_sleep(&mut self, forward: bool) {
        let hours = &mut self.current_mut().draft.agent_idle_sleep_hours;
        *hours = hours.cycle(forward);
        self.notice = None;
    }

    /// Cycle how long a generic Terminal may stay idle before the daemon closes it.
    pub fn cycle_terminal_idle_close(&mut self, forward: bool) {
        let hours = &mut self.current_mut().draft.terminal_idle_close_hours;
        *hours = hours.cycle(forward);
        self.notice = None;
    }

    pub fn cycle_pr_auto_open(&mut self, forward: bool) {
        let mode = &mut self.current_mut().draft.pr_auto_open;
        *mode = match (*mode, forward) {
            (PrAutoOpen::Always, true) | (PrAutoOpen::SwitchOnly, false) => PrAutoOpen::SwitchOnly,
            (PrAutoOpen::SwitchOnly, true) | (PrAutoOpen::NotifyOnly, false) => {
                PrAutoOpen::NotifyOnly
            }
            (PrAutoOpen::NotifyOnly, true) | (PrAutoOpen::Never, false) => PrAutoOpen::Never,
            (PrAutoOpen::Never, true) | (PrAutoOpen::Always, false) => PrAutoOpen::Always,
        };
        self.notice = None;
    }

    /// Switch the default cloud model between Claude and `OpenAI`.
    pub fn cycle_default_model(&mut self) {
        let model = self.current().draft.default_model;
        if let Some(next) = self.available_models.next(model) {
            self.current_mut().draft.default_model = next;
        }
        self.notice = None;
    }

    /// Cycle the session base between the current checkout and every concrete
    /// local or remote-tracking branch in the workspace catalog.
    pub fn cycle_default_branch(&mut self, forward: bool) {
        let current = self.current().draft.default_branch.as_deref();
        let current_index = current
            .and_then(|refname| {
                self.branches
                    .iter()
                    .position(|branch| branch.refname == refname)
                    .map(|index| index + 1)
            })
            .unwrap_or(0);
        let choice_count = self.branches.len() + 1;
        let next_index = if forward {
            (current_index + 1) % choice_count
        } else {
            (current_index + choice_count - 1) % choice_count
        };
        self.current_mut().draft.default_branch = next_index
            .checked_sub(1)
            .and_then(|index| self.branches.get(index))
            .map(|branch| branch.refname.clone());
        self.notice = None;
    }

    /// Whether the visual Team picker currently owns Config input.
    #[must_use]
    pub fn is_selecting_team(&self) -> bool {
        self.team_picker.is_some()
    }

    /// Open the Team picker from its Config row without changing the draft.
    pub fn open_team_picker(&mut self) -> bool {
        if self.field != Field::TeamTemplate {
            return false;
        }
        self.team_picker = Some(TeamPicker::new(self.current().draft.team_template));
        self.notice = None;
        true
    }

    /// Update whether narrow-viewport layouts (such as the stacked `<80`-col
    /// Team picker) are active so arrow keys match the rendered axis.
    pub fn set_viewport_width(&mut self, width: usize) {
        let (_, normalized_width) = widgets::normalize_size(24, width);
        self.team_picker_compact =
            modal::modal_inner_width(normalized_width, TEAM_PICKER_INNER_WIDTH)
                < TEAM_PICKER_INNER_WIDTH;
    }

    /// Move focus horizontally across the cards, skipping the separate None action.
    pub fn cycle_team_card(&mut self, forward: bool) {
        let Some(picker) = self.team_picker.as_mut() else {
            return;
        };
        if !picker.none_focused {
            let mut next = picker.selected().cycle(forward);
            if next == TeamTemplate::None {
                next = next.cycle(forward);
            }
            *picker = TeamPicker::new(next);
        }
    }

    /// Move vertically between the card row and the no-template action, or step
    /// sequentially across all stacked rows when the narrow list layout is active.
    pub fn move_team_picker_vertical(&mut self, down: bool) {
        let Some(picker) = self.team_picker.as_mut() else {
            return;
        };
        if !self.team_picker_compact {
            picker.none_focused = down;
            return;
        }
        *picker = TeamPicker::new(picker.selected().cycle(down));
    }

    /// Apply the focused Team choice to the Config draft and close the picker.
    pub fn apply_team_picker(&mut self) {
        if let Some(picker) = self.team_picker.take() {
            self.current_mut().draft.team_template = picker.selected();
        }
    }

    /// Close the Team picker without changing the Config draft.
    pub fn cancel_team_picker(&mut self) {
        self.team_picker = None;
    }

    /// Toggle availability of the memory MCP tool family.
    pub fn cycle_memory_enabled(&mut self) {
        let enabled = &mut self.current_mut().draft.memory_enabled;
        *enabled = !*enabled;
        self.notice = None;
    }

    /// Change the focused select value. Returns false for the Save action.
    pub fn cycle_selected(&mut self, forward: bool) -> bool {
        match self.field {
            Field::Theme => self.cycle_theme(forward),
            Field::Icons => self.cycle_icon_mode(),
            Field::ModalSelectionMode => self.cycle_modal_selection_mode(),
            Field::TerminalLimit => self.cycle_terminal_limit(forward),
            Field::AgentIdleSleep => self.cycle_agent_idle_sleep(forward),
            Field::TerminalIdleClose => self.cycle_terminal_idle_close(forward),
            Field::PrAutoOpen => self.cycle_pr_auto_open(forward),
            Field::DefaultModel => self.cycle_default_model(),
            Field::DefaultBranch => self.cycle_default_branch(forward),
            Field::Memory => self.cycle_memory_enabled(),
            Field::TeamTemplate
            | Field::Environment
            | Field::SessionSetup
            | Field::CacheCleanup
            | Field::Save => {
                return false;
            }
        }
        true
    }

    /// Whether the environment modal currently owns Config input.
    #[must_use]
    pub fn is_editing_environment(&self) -> bool {
        self.environment_editor.is_some()
    }

    /// Read the latest environment for this Config's scope and open its textarea.
    pub fn open_environment(&mut self, port: &mut dyn SettingsPort) -> bool {
        if self.field != Field::Environment {
            return false;
        }
        match port.read(self.scope) {
            Ok(settings) => {
                let editor = EnvironmentSourceEditor::new(format_env_bindings(&settings.env));
                editor.value().clone_into(&mut self.environment_initial);
                self.environment_editor = Some(editor);
                self.environment_error = None;
                self.close_confirm = None;
                self.notice = None;
            }
            Err(error) => self.notice = Some(safe_error_notice("Load failed", &error)),
        }
        true
    }

    /// Edit the environment draft, clearing validation feedback only for editing keys.
    pub(in crate::presentation) fn edit_environment(&mut self, key: Key) {
        let Some(editor) = self.environment_editor.as_mut() else {
            return;
        };
        edit_source(editor, &mut self.environment_error, key);
    }

    /// Whether the open environment editor has unsaved edits.
    #[must_use]
    pub fn is_environment_dirty(&self) -> bool {
        self.environment_editor
            .as_ref()
            .is_some_and(|editor| editor.value() != self.environment_initial)
    }

    /// Whether Enter should save instead of inserting a newline.
    #[must_use]
    pub fn is_environment_save_focused(&self) -> bool {
        self.environment_editor
            .as_ref()
            .is_some_and(EnvironmentSourceEditor::is_save_focused)
    }

    /// Persist only the environment owned by the modal's scope.
    pub fn save_environment(&mut self, port: &mut dyn SettingsPort) -> bool {
        let Some((scope, bindings)) = self.environment_save_request() else {
            return false;
        };
        let result = port.save_environment(scope, &bindings);
        self.finish_environment_save(bindings, result)
    }

    /// Validate and snapshot the environment draft for an off-thread write.
    pub fn environment_save_request(&mut self) -> Option<(SettingsScope, EnvBindings)> {
        let editor = self.environment_editor.as_ref()?;
        let scope = self.scope;
        let bindings = match editor.parse() {
            Ok(bindings) => bindings,
            Err(error) => {
                self.environment_error =
                    Some(usagi_core::domain::presentation_text::sanitize_presentation_line(&error));
                return None;
            }
        };
        Some((scope, bindings))
    }

    /// Settle an environment write performed by the caller.
    pub fn finish_environment_save(
        &mut self,
        bindings: EnvBindings,
        result: std::io::Result<()>,
    ) -> bool {
        match result {
            Ok(()) => {
                self.settings.saved.env.clone_from(&bindings);
                self.settings.draft.env = bindings;
                self.environment_editor = None;
                self.environment_initial.clear();
                self.close_confirm = None;
                self.notice = Some("Environment saved".to_owned());
                true
            }
            Err(error) => {
                self.environment_error = Some(safe_error_notice("Save failed", &error));
                false
            }
        }
    }

    /// Discard the environment modal's unsaved draft.
    pub fn cancel_environment(&mut self) {
        self.environment_editor = None;
        self.environment_initial.clear();
        self.environment_error = None;
        self.close_confirm = None;
    }

    /// Whether the session setup command editor currently owns Config input.
    #[must_use]
    pub fn is_editing_setup_commands(&self) -> bool {
        self.setup_commands_editor.is_some()
    }

    /// Whether the open setup commands editor has unsaved edits.
    #[must_use]
    pub fn is_setup_commands_dirty(&self) -> bool {
        self.setup_commands_editor
            .as_ref()
            .is_some_and(|editor| editor.value() != self.setup_commands_initial)
    }

    /// Read the latest workspace setup commands and open their multiline editor.
    pub fn open_setup_commands(&mut self, port: &mut dyn SettingsPort) -> bool {
        if self.scope != SettingsScope::Workspace || self.field != Field::SessionSetup {
            return false;
        }
        match port.read_workspace_setup_commands() {
            Ok(commands)
                if commands
                    .iter()
                    .all(|command| !command.contains(['\r', '\n'])) =>
            {
                let editor = EnvironmentSourceEditor::new(commands.join("\n"));
                editor.value().clone_into(&mut self.setup_commands_initial);
                self.setup_commands_editor = Some(editor);
                self.setup_commands = commands;
                self.setup_commands_error = None;
                self.close_confirm = None;
                self.notice = None;
            }
            Ok(_) => {
                self.notice = Some(
                    "Load failed: multiline setup commands must be edited in .usagi/config.toml"
                        .to_owned(),
                );
            }
            Err(error) => self.notice = Some(safe_error_notice("Load failed", &error)),
        }
        true
    }

    /// Edit the setup source while its modal owns Config input.
    /// Only editing keys clear stale validation feedback.
    pub(in crate::presentation) fn edit_setup_commands(&mut self, key: Key) {
        let editor = self
            .setup_commands_editor
            .as_mut()
            .expect("the setup editor owns Config input");
        edit_source(editor, &mut self.setup_commands_error, key);
    }

    /// Whether Enter should save the setup source instead of inserting a newline.
    #[must_use]
    pub fn is_setup_commands_save_focused(&self) -> bool {
        self.setup_commands_editor
            .as_ref()
            .is_some_and(EnvironmentSourceEditor::is_save_focused)
    }

    /// Persist the current setup command source synchronously.
    pub fn save_setup_commands(&mut self, port: &mut dyn SettingsPort) -> bool {
        let Some(commands) = self.setup_commands_save_request() else {
            return false;
        };
        let result = port.save_workspace_setup_commands(&commands);
        self.finish_setup_commands_save(commands, result)
    }

    /// Validate and snapshot setup commands for an off-thread write.
    pub fn setup_commands_save_request(&mut self) -> Option<Vec<String>> {
        let editor = self.setup_commands_editor.as_ref()?;
        match parse_setup_commands_source(editor.value()) {
            Ok(commands) => Some(commands),
            Err(error) => {
                self.setup_commands_error = Some(error);
                None
            }
        }
    }

    /// Settle a setup command write performed by the caller.
    pub fn finish_setup_commands_save(
        &mut self,
        commands: Vec<String>,
        result: std::io::Result<()>,
    ) -> bool {
        match result {
            Ok(()) => {
                self.setup_commands = commands;
                self.setup_commands_editor = None;
                self.setup_commands_initial.clear();
                self.close_confirm = None;
                self.notice = Some("Session setup saved".to_owned());
                true
            }
            Err(error) => {
                self.setup_commands_error = Some(safe_error_notice("Save failed", &error));
                false
            }
        }
    }

    /// Discard the setup command modal's unsaved draft.
    pub fn cancel_setup_commands(&mut self) {
        self.setup_commands_editor = None;
        self.setup_commands_initial.clear();
        self.setup_commands_error = None;
        self.close_confirm = None;
    }

    /// Whether the session cache cleanup editor currently owns Config input.
    #[must_use]
    pub fn is_editing_cache_cleanup(&self) -> bool {
        self.cache_cleanup_editor.is_some()
    }

    /// Whether the open cache cleanup editor has unsaved edits.
    #[must_use]
    pub fn is_cache_cleanup_dirty(&self) -> bool {
        self.cache_cleanup_editor
            .as_ref()
            .is_some_and(|editor| editor.value() != self.cache_cleanup_initial)
    }

    /// Read the latest workspace cache cleanup policy and open its multiline editor.
    pub fn open_cache_cleanup(&mut self, port: &mut dyn SettingsPort) -> bool {
        if self.scope != SettingsScope::Workspace || self.field != Field::CacheCleanup {
            return false;
        }
        match port.read_workspace_cache_cleanup() {
            Ok(policy) => {
                let editor = EnvironmentSourceEditor::new(format_cache_cleanup_source(&policy));
                editor.value().clone_into(&mut self.cache_cleanup_initial);
                self.cache_cleanup_editor = Some(editor);
                self.cache_cleanup = policy;
                self.cache_cleanup_error = None;
                self.close_confirm = None;
                self.notice = None;
            }
            Err(error) => self.notice = Some(safe_error_notice("Load failed", &error)),
        }
        true
    }

    /// Edit the cache cleanup source while its modal owns Config input.
    pub(in crate::presentation) fn edit_cache_cleanup(&mut self, key: Key) {
        let editor = self
            .cache_cleanup_editor
            .as_mut()
            .expect("the cache cleanup editor owns Config input");
        edit_source(editor, &mut self.cache_cleanup_error, key);
    }

    /// Whether Enter should save the cache cleanup policy instead of inserting a newline.
    #[must_use]
    pub fn is_cache_cleanup_save_focused(&self) -> bool {
        self.cache_cleanup_editor
            .as_ref()
            .is_some_and(EnvironmentSourceEditor::is_save_focused)
    }

    /// Persist the current cache cleanup policy synchronously.
    pub fn save_cache_cleanup(&mut self, port: &mut dyn SettingsPort) -> bool {
        let Some(policy) = self.cache_cleanup_save_request() else {
            return false;
        };
        let result = port.save_workspace_cache_cleanup(&policy);
        self.finish_cache_cleanup_save(policy, result)
    }

    /// Validate and snapshot the cache cleanup policy for an off-thread write.
    pub fn cache_cleanup_save_request(&mut self) -> Option<SessionCachePolicy> {
        let editor = self.cache_cleanup_editor.as_ref()?;
        match parse_cache_cleanup_source(editor.value()) {
            Ok(policy) => Some(policy),
            Err(error) => {
                self.cache_cleanup_error = Some(error);
                None
            }
        }
    }

    /// Settle a cache cleanup write performed by the caller.
    pub fn finish_cache_cleanup_save(
        &mut self,
        policy: SessionCachePolicy,
        result: std::io::Result<()>,
    ) -> bool {
        match result {
            Ok(()) => {
                self.cache_cleanup = policy;
                self.cache_cleanup_editor = None;
                self.cache_cleanup_initial.clear();
                self.close_confirm = None;
                self.notice = Some("Cache cleanup saved".to_owned());
                true
            }
            Err(error) => {
                self.cache_cleanup_error = Some(safe_error_notice("Save failed", &error));
                false
            }
        }
    }

    /// Discard the cache cleanup modal's unsaved draft.
    pub fn cancel_cache_cleanup(&mut self) {
        self.cache_cleanup_editor = None;
        self.cache_cleanup_initial.clear();
        self.cache_cleanup_error = None;
        self.close_confirm = None;
    }

    /// Active unsaved-draft close confirmation choice, if open.
    #[must_use]
    pub const fn close_confirm(
        &self,
    ) -> Option<crate::usecase::application::controller::NoteCloseChoice> {
        self.close_confirm
    }

    /// Open the Save / Discard / Keep editing confirmation prompt.
    pub fn open_close_confirm(&mut self) {
        self.close_confirm =
            Some(crate::usecase::application::controller::NoteCloseChoice::KeepEditing);
    }

    /// Dismiss the unsaved-draft confirmation prompt without discarding changes.
    pub fn dismiss_close_confirm(&mut self) {
        self.close_confirm = None;
    }

    /// Shift the active unsaved-draft confirmation choice.
    pub fn shift_close_confirm(&mut self, forward: bool) {
        self.close_confirm = self.close_confirm.map(|choice| choice.shifted(forward));
    }

    /// Returns whether the focused row is the enabled Save action.
    #[must_use]
    pub fn can_save(&self) -> bool {
        self.field == Field::Save && self.is_dirty()
    }

    /// Begin a save: enter the loading phase so the caller can draw a `Saving`
    /// frame before the blocking write. Returns false — a no-op — unless the
    /// focused Save row is dirty and no save is already in flight, which makes a
    /// second Enter during a save (double press) safe.
    pub fn begin_save(&mut self) -> bool {
        if self.save_phase != SavePhase::Idle || !self.can_save() {
            return false;
        }
        self.save_phase = SavePhase::Saving;
        self.save_animation_frame = 0;
        self.close_confirm = None;
        self.notice = None;
        true
    }

    /// Begin a save from the unsaved-draft close confirmation even when focus
    /// is not currently on the Save row.
    pub fn begin_save_dirty(&mut self) -> bool {
        if self.save_phase != SavePhase::Idle || !self.is_dirty() {
            return false;
        }
        self.field = Field::Save;
        self.begin_save()
    }

    /// Advance the highlight wave drawn across the Save button while its write
    /// is pending. The screen graph calls this between animation frames.
    pub fn advance_save_animation(&mut self) {
        self.save_animation_frame = self.save_animation_frame.wrapping_add(1);
    }

    /// Persist the selected scope's dirty draft. On success it records the saved
    /// value, enters the `Done` phase, and returns true; on failure it drops
    /// back to `Idle`, keeps the draft dirty, and surfaces a safe error so the
    /// user can retry. Returns false without touching the port when not dirty.
    pub fn commit_save(&mut self, port: &mut dyn SettingsPort) -> bool {
        let Some((scope, draft)) = self.save_request() else {
            self.save_phase = SavePhase::Idle;
            return false;
        };
        let result = port.save(scope, &draft);
        self.finish_save(draft, result)
    }

    /// Snapshot the pending settings write so the caller may persist it on a
    /// worker without borrowing this render model.
    #[must_use]
    pub fn save_request(&self) -> Option<(SettingsScope, Settings)> {
        self.is_dirty()
            .then(|| (self.scope, self.current().draft.clone()))
    }

    /// Settle a settings write performed by the caller.
    pub fn finish_save(&mut self, draft: Settings, result: std::io::Result<()>) -> bool {
        match result {
            Ok(()) => {
                self.current_mut().saved = draft;
                self.save_phase = SavePhase::Done;
                self.close_confirm = None;
                self.notice = None;
                true
            }
            Err(error) => {
                self.save_phase = SavePhase::Idle;
                self.notice = Some(safe_error_notice("Save failed", &error));
                false
            }
        }
    }

    /// Clear the confirmation once the dwell ends and the screen returns home,
    /// so a later visit to Config starts from a clean Save row.
    pub fn reset_save(&mut self) {
        self.save_phase = SavePhase::Idle;
        self.save_animation_frame = 0;
        self.close_confirm = None;
        self.notice = None;
    }

    /// The Save button's current label, driven by the save phase.
    fn save_label(&self) -> &'static str {
        match self.save_phase {
            SavePhase::Idle | SavePhase::Saving => "Save",
            SavePhase::Done => "done",
        }
    }

    fn current(&self) -> &ScopeSettings {
        &self.settings
    }

    fn current_mut(&mut self) -> &mut ScopeSettings {
        &mut self.settings
    }
}

/// Both Config source editors share caret, paste, and validation-feedback policy.
fn edit_source(editor: &mut EnvironmentSourceEditor, error: &mut Option<String>, key: Key) {
    match key {
        Key::Enter => editor.newline(),
        Key::Tab | Key::BackTab => editor.toggle_save_focus(),
        Key::Backspace => editor.backspace(),
        Key::Delete => editor.delete_forward(),
        Key::Left => editor.move_cursor(false),
        Key::Right => editor.move_cursor(true),
        Key::Up => editor.move_vertical(false),
        Key::Down => editor.move_vertical(true),
        Key::Home | Key::LineStart => editor.move_edge(false),
        Key::End | Key::LineEnd => editor.move_edge(true),
        Key::Char(character) if !character.is_control() => {
            editor.insert(&character.to_string());
        }
        Key::Paste(text) => editor.paste(&text),
        _ => return,
    }
    *error = None;
}

fn parse_setup_commands_source(source: &str) -> Result<Vec<String>, String> {
    let mut commands = Vec::new();
    for (index, raw_line) in source.lines().enumerate() {
        let command = raw_line.trim();
        if command.is_empty() {
            continue;
        }
        if command.contains('\0') {
            return Err(format!("line {}: commands cannot contain NUL", index + 1));
        }
        if !command.chars().all(|character| {
            character == '\t'
                || usagi_core::domain::presentation_text::presentation_character_is_safe(character)
        }) {
            return Err(format!(
                "line {}: commands cannot contain control characters",
                index + 1
            ));
        }
        commands.push(command.to_owned());
    }
    Ok(commands)
}

fn format_cache_cleanup_source(policy: &SessionCachePolicy) -> String {
    let mut lines = Vec::new();
    if !policy.paths.is_empty() {
        let joined = policy
            .paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("paths = {joined}"));
    }
    if let Some(hours) = policy.max_age_hours {
        lines.push(format!("max_age_hours = {hours}"));
    }
    if let Some(bytes) = policy.max_bytes {
        lines.push(format!("max_bytes = {bytes}"));
    }
    lines.join("\n")
}

fn parse_cache_cleanup_source(source: &str) -> Result<SessionCachePolicy, String> {
    let mut policy = SessionCachePolicy::default();
    for (index, raw_line) in source.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err(format!("line {}: expected key = value", index + 1));
        };
        let key = raw_key.trim();
        let value = raw_value.trim();
        match key {
            "paths" => {
                policy.paths = value
                    .split(',')
                    .map(str::trim)
                    .filter(|segment| !segment.is_empty())
                    .map(std::path::PathBuf::from)
                    .collect();
            }
            "max_age_hours" => {
                policy.max_age_hours = if value.is_empty() {
                    None
                } else {
                    Some(value.parse::<u64>().map_err(|_| {
                        format!(
                            "line {}: max_age_hours must be a non-negative integer",
                            index + 1
                        )
                    })?)
                };
            }
            "max_bytes" => {
                policy.max_bytes = if value.is_empty() {
                    None
                } else {
                    Some(value.parse::<u64>().map_err(|_| {
                        format!(
                            "line {}: max_bytes must be a non-negative integer",
                            index + 1
                        )
                    })?)
                };
            }
            other => {
                let safe_key =
                    usagi_core::domain::presentation_text::sanitize_presentation_line(other);
                return Err(format!("line {}: unknown key `{safe_key}`", index + 1));
            }
        }
    }
    policy.validate().map_err(str::to_owned)?;
    Ok(policy)
}

fn safe_error_notice(prefix: &str, error: &impl std::fmt::Display) -> String {
    usagi_core::domain::presentation_text::sanitize_presentation_line(&format!("{prefix}: {error}"))
}

fn read_scope(port: &mut dyn SettingsPort, scope: SettingsScope) -> (Settings, Option<String>) {
    match port.read(scope) {
        Ok(settings) => (settings, None),
        Err(error) => (
            Settings::default(),
            Some(safe_error_notice("Load failed", &error)),
        ),
    }
}

/// Render a Config frame using its current scope, draft, and feedback.
#[must_use]
pub fn render(raw_height: usize, raw_width: usize, config: &Config) -> Vec<String> {
    let base = mascot_screen::render(raw_height, raw_width, TITLE, FOOTER, |width| {
        form_rows(config)
            .into_iter()
            .map(|line| mascot_screen::centered_line(width, &line, Style::new()))
            .collect()
    });
    let frame = if let Some(editor) = config.environment_editor.as_ref() {
        render_environment_over(raw_height, raw_width, &base, config, editor)
    } else if let Some(editor) = config.setup_commands_editor.as_ref() {
        render_setup_commands_over(raw_height, raw_width, &base, config, editor)
    } else if let Some(editor) = config.cache_cleanup_editor.as_ref() {
        render_cache_cleanup_over(raw_height, raw_width, &base, config, editor)
    } else if let Some(picker) = config.team_picker {
        render_team_picker_over(raw_height, raw_width, &base, picker)
    } else {
        base
    };
    if let Some(choice) = config.close_confirm {
        let body = modal::draft_close_prompt_lines(choice, MODAL_INNER_WIDTH);
        modal::render_over(
            raw_height,
            raw_width,
            &frame,
            TITLE,
            MODAL_INNER_WIDTH,
            &body,
        )
    } else {
        frame
    }
}

/// Render Workspace Config as a modal over the live Home frame.
#[must_use]
pub fn render_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    config: &Config,
) -> Vec<String> {
    let mut lines = vec![String::new()];
    lines.extend(form_rows(config).into_iter().map(|line| {
        if line.is_empty() {
            line
        } else {
            modal::content_line(&line, MODAL_INNER_WIDTH)
        }
    }));
    lines.push(modal::footer(MODAL_FOOTER));
    let desired = lines.len().max(MODAL_BODY_HEIGHT);
    let reserved = modal::reserved_body_height(raw_height, raw_width, desired);
    let (body_height, lines) = if lines.len() <= reserved {
        (desired, lines)
    } else {
        compact_config_modal_body(config, reserved)
    };
    let config_base = modal::render_body_over(
        raw_height,
        raw_width,
        base,
        TITLE,
        MODAL_INNER_WIDTH,
        body_height,
        lines,
    );
    let frame = if let Some(editor) = config.environment_editor.as_ref() {
        render_environment_over(raw_height, raw_width, &config_base, config, editor)
    } else if let Some(editor) = config.setup_commands_editor.as_ref() {
        render_setup_commands_over(raw_height, raw_width, &config_base, config, editor)
    } else if let Some(editor) = config.cache_cleanup_editor.as_ref() {
        render_cache_cleanup_over(raw_height, raw_width, &config_base, config, editor)
    } else if let Some(picker) = config.team_picker {
        render_team_picker_over(raw_height, raw_width, &config_base, picker)
    } else {
        config_base
    };
    if let Some(choice) = config.close_confirm {
        let body = modal::draft_close_prompt_lines(choice, MODAL_INNER_WIDTH);
        modal::render_over(
            raw_height,
            raw_width,
            &frame,
            TITLE,
            MODAL_INNER_WIDTH,
            &body,
        )
    } else {
        frame
    }
}

fn render_team_picker_over(
    height: usize,
    width: usize,
    base: &[String],
    picker: TeamPicker,
) -> Vec<String> {
    let inner_width = modal::modal_inner_width(width, TEAM_PICKER_INNER_WIDTH);
    let caption = if picker.selected() == TeamTemplate::Reviewed {
        "AI chooses roles and when to seek review"
    } else {
        "Choose a team template"
    };
    let mut lines = vec![modal::caption(caption), String::new()];
    if inner_width >= TEAM_PICKER_INNER_WIDTH {
        let cards = TeamCard::ALL.map(|card| team_card(card, picker.selected()));
        for row in 0..cards[0].len() {
            lines.push(
                cards
                    .iter()
                    .map(|card| card[row].as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    } else {
        lines.extend([
            team_picker_row(
                TeamTemplate::Hierarchical,
                picker.selected(),
                "Director → Manager → Workers",
            ),
            team_picker_row(TeamTemplate::Flat, picker.selected(), "Director → Workers"),
            team_picker_row(
                TeamTemplate::Pipeline,
                picker.selected(),
                "Planner → Implementer → Tester",
            ),
            team_picker_row(
                TeamTemplate::Reviewed,
                picker.selected(),
                "e.g. Workers + Reviewer",
            ),
        ]);
    }
    lines.push(String::new());
    let marker = modal::selection_marker(picker.none_focused);
    lines.push(modal::content_line(
        &format!("{marker} [ Use no template ]"),
        inner_width,
    ));
    lines.push(String::new());
    let footer = if inner_width >= TEAM_PICKER_INNER_WIDTH {
        TEAM_PICKER_FOOTER
    } else {
        TEAM_PICKER_COMPACT_FOOTER
    };
    lines.push(modal::footer(footer));
    modal::render_over(height, width, base, "Select a team", inner_width, &lines)
}

fn team_card(card: TeamCard, selected: TeamTemplate) -> Vec<String> {
    // At 80 columns the four cards share 76 cells, including borders and gaps.
    let (title, width) = match card {
        TeamCard::Hierarchical => ("Hierarchical", 16),
        TeamCard::Flat => ("Flat", 13),
        TeamCard::Pipeline => ("Pipeline", 13),
        TeamCard::Reviewed => ("Reviewed", 15),
    };
    let marker = if card.template() == selected {
        "› "
    } else {
        "  "
    };
    let title = if card.template() == selected {
        Role::Accent
            .style()
            .bold()
            .paint(&format!("{marker}{title}"))
    } else {
        Style::new().dim().paint(&format!("{marker}{title}"))
    };
    let body = match card {
        TeamCard::Hierarchical => [
            "♛ Director",
            "└ ◆ Manager",
            "  ├ ● Worker",
            "  └ ● Worker",
            "Ask the Director",
        ],
        TeamCard::Flat => [
            "♛ Director",
            "├ ● Worker",
            "├ ● Worker",
            "└ ◇ Reviewer",
            "parallel work",
        ],
        TeamCard::Pipeline => [
            "♛ Director",
            "↓ Planner",
            "↓ Implementer",
            "↓ Tester",
            "staged work",
        ],
        TeamCard::Reviewed => [
            "♛ Director",
            "└ ◆ Manager",
            "  ├ ● Workers",
            "  └ ◇ Reviewer",
            "optional review",
        ],
    };
    modal::compact_boxed(&title, width, &body.map(str::to_owned))
}

fn team_picker_row(template: TeamTemplate, selected: TeamTemplate, description: &str) -> String {
    let marker = modal::selection_marker(template == selected);
    modal::content_line(
        &format!(
            "{marker} {:<12} {description}",
            team_template_name(template)
        ),
        TEAM_PICKER_INNER_WIDTH,
    )
}

fn form_rows(config: &Config) -> Vec<String> {
    let mut lines = match config.scope() {
        SettingsScope::Global => global_rows(config),
        SettingsScope::Workspace => workspace_rows(config),
    };
    lines.push(String::new());
    lines.push(save_action(config));
    if let Some(notice) = config.notice() {
        lines.push(Style::new().dim().paint(notice));
    }
    lines
}

fn save_action(config: &Config) -> String {
    if config.save_phase == SavePhase::Saving {
        let caption = widgets::shimmer_text("Save", config.save_animation_frame);
        select::action_with_styled_label(&caption, config.field() == Field::Save)
    } else {
        select::action(
            config.save_label(),
            config.field() == Field::Save,
            config.is_dirty() || config.save_phase == SavePhase::Done,
        )
    }
}

/// `off` for the disabled threshold, otherwise the idle hours before a sleep.
fn agent_idle_sleep_name(hours: AgentIdleSleepHours) -> String {
    match hours.get() {
        0 => "off".to_owned(),
        hours => format!("{hours}h"),
    }
}

/// `off` for the disabled threshold, otherwise the idle hours before a close.
fn terminal_idle_close_name(hours: TerminalIdleCloseHours) -> String {
    match hours.get() {
        0 => "off".to_owned(),
        hours => format!("{hours}h"),
    }
}

fn global_rows(config: &Config) -> Vec<String> {
    let mut lines = vec![
        section_heading("Global"),
        select::render(
            "Theme",
            theme_name(config.settings().theme),
            config.field() == Field::Theme,
            config.settings().theme != config.current().saved.theme,
        ),
        select::render(
            "Icons",
            icon_mode_name(config.settings().icon_mode),
            config.field() == Field::Icons,
            config.settings().icon_mode != config.current().saved.icon_mode,
        ),
        select::render(
            "Modal mode",
            modal_selection_mode_name(config.settings().modal_selection_mode),
            config.field() == Field::ModalSelectionMode,
            config.settings().modal_selection_mode != config.current().saved.modal_selection_mode,
        ),
        select::render(
            "Terminal PTYs",
            &config.settings().terminal_max_concurrent.get().to_string(),
            config.field() == Field::TerminalLimit,
            config.settings().terminal_max_concurrent
                != config.current().saved.terminal_max_concurrent,
        ),
        select::render(
            "Agent idle sleep",
            &agent_idle_sleep_name(config.settings().agent_idle_sleep_hours),
            config.field() == Field::AgentIdleSleep,
            config.settings().agent_idle_sleep_hours
                != config.current().saved.agent_idle_sleep_hours,
        ),
        select::render(
            "Terminal idle close",
            &terminal_idle_close_name(config.settings().terminal_idle_close_hours),
            config.field() == Field::TerminalIdleClose,
            config.settings().terminal_idle_close_hours
                != config.current().saved.terminal_idle_close_hours,
        ),
    ];
    lines.push(environment_row(config));
    lines.push(String::new());
    lines.push(section_heading("Workspace init"));
    lines.extend(workspace_setting_rows(config));
    lines.push(String::new());
    lines.push(section_heading("Pull requests"));
    lines.push(select::render(
        "Auto-open",
        pr_auto_open_name(config.settings().pr_auto_open),
        config.field() == Field::PrAutoOpen,
        config.settings().pr_auto_open != config.current().saved.pr_auto_open,
    ));
    lines
}

fn render_environment_over(
    height: usize,
    width: usize,
    base: &[String],
    config: &Config,
    editor: &EnvironmentSourceEditor,
) -> Vec<String> {
    render_environment_source_over(
        height,
        width,
        base,
        EnvironmentSource {
            scope: config.scope,
            value: editor.value(),
            cursor: editor.cursor(),
            error: config.environment_error.as_deref(),
            save_focused: editor.is_save_focused(),
        },
    )
}

fn render_setup_commands_over(
    height: usize,
    width: usize,
    base: &[String],
    config: &Config,
    editor: &EnvironmentSourceEditor,
) -> Vec<String> {
    render_workspace_source_over(
        height,
        width,
        base,
        "Session setup",
        ("workspace session setup", "one shell command per line"),
        config.setup_commands_error.as_deref(),
        editor,
    )
}

fn render_cache_cleanup_over(
    height: usize,
    width: usize,
    base: &[String],
    config: &Config,
    editor: &EnvironmentSourceEditor,
) -> Vec<String> {
    render_workspace_source_over(
        height,
        width,
        base,
        "Cache cleanup",
        (
            "workspace session cache cleanup policy",
            "paths = target, node_modules | max_age_hours / max_bytes",
        ),
        config.cache_cleanup_error.as_deref(),
        editor,
    )
}

fn compact_config_modal_body(config: &Config, reserved: usize) -> (usize, Vec<String>) {
    let setting_rows = match config.scope() {
        SettingsScope::Global => global_rows(config),
        SettingsScope::Workspace => workspace_rows(config),
    }
    .into_iter()
    .map(|line| {
        if line.is_empty() {
            line
        } else {
            modal::content_line(&line, MODAL_INNER_WIDTH)
        }
    })
    .collect::<Vec<_>>();
    let focused = setting_rows
        .iter()
        .position(|line| line.contains('›'))
        .unwrap_or(0);
    let save_line = modal::content_line(&save_action(config), MODAL_INNER_WIDTH);
    let notice_line = config
        .notice()
        .map(|notice| modal::content_line(&Style::new().dim().paint(notice), MODAL_INNER_WIDTH));
    let pinned = 2 + usize::from(notice_line.is_some());
    let mut compact =
        modal::bounded_list_rows(&setting_rows, focused, reserved.saturating_sub(pinned));
    compact.push(save_line);
    if let Some(notice) = notice_line {
        compact.push(notice);
    }
    compact.push(modal::footer(MODAL_FOOTER));
    (compact.len(), compact)
}

#[derive(Clone, Copy)]
struct SourceEditorView<'a> {
    title: &'a str,
    captions: (&'a str, &'a str),
    value: &'a str,
    cursor: usize,
    error: Option<&'a str>,
    save_focused: bool,
}

fn render_source_editor_over(
    height: usize,
    width: usize,
    base: &[String],
    view: SourceEditorView<'_>,
) -> Vec<String> {
    let (normalized_height, _) = widgets::normalize_size(height, width);
    let compact = normalized_height < 16;
    let max_rows = if compact {
        normalized_height
            .saturating_sub(9)
            .clamp(1, ENVIRONMENT_MAX_ROWS)
    } else {
        normalized_height
            .saturating_sub(14)
            .clamp(1, ENVIRONMENT_MAX_ROWS)
    };
    let mut lines = vec![modal::caption(view.captions.0)];
    if !compact {
        lines.push(modal::caption(view.captions.1));
        lines.push(String::new());
    }
    lines.extend(environment_textarea_with_rows(
        view.value,
        view.cursor,
        view.save_focused,
        max_rows,
    ));
    if !compact {
        // Reserve the error area even before validation fails so Ctrl-S
        // does not grow the modal and shift the editor upward.
        lines.push(String::new());
        lines.push(view.error.map_or_else(String::new, |error| {
            Role::Danger
                .style()
                .paint(&modal::content_line(error, ENVIRONMENT_INNER_WIDTH))
        }));
        lines.push(String::new());
    } else if let Some(error) = view.error {
        lines.push(
            Role::Danger
                .style()
                .paint(&modal::content_line(error, ENVIRONMENT_INNER_WIDTH)),
        );
    }
    let marker = modal::selection_marker(view.save_focused);
    let button = Role::Success.style().bold().paint("[ Save ]");
    let padding =
        widgets::centered_padding(ENVIRONMENT_INNER_WIDTH, widgets::display_width(&button));
    lines.push(format!(
        "{}{}{}",
        " ".repeat(padding.saturating_sub(widgets::display_width(&marker))),
        marker,
        button
    ));
    if !compact {
        lines.push(String::new());
    }
    lines.push(modal::footer(
        "Ctrl-S: save   Enter: newline/save   Tab: switch   Esc: cancel",
    ));
    modal::render_over(
        height,
        width,
        base,
        view.title,
        ENVIRONMENT_INNER_WIDTH,
        &lines,
    )
}

fn render_workspace_source_over(
    height: usize,
    width: usize,
    base: &[String],
    title: &str,
    captions: (&str, &str),
    error: Option<&str>,
    editor: &EnvironmentSourceEditor,
) -> Vec<String> {
    render_source_editor_over(
        height,
        width,
        base,
        SourceEditorView {
            title,
            captions,
            value: editor.value(),
            cursor: editor.cursor(),
            error,
            save_focused: editor.is_save_focused(),
        },
    )
}

#[derive(Clone, Copy)]
pub(super) struct EnvironmentSource<'a> {
    pub(super) scope: SettingsScope,
    pub(super) value: &'a str,
    pub(super) cursor: usize,
    pub(super) error: Option<&'a str>,
    pub(super) save_focused: bool,
}

/// Render the shared multiline environment source modal used by Config and Closeup.
#[must_use]
pub(super) fn render_environment_source_over(
    height: usize,
    width: usize,
    base: &[String],
    source: EnvironmentSource<'_>,
) -> Vec<String> {
    let scope_caption = match source.scope {
        SettingsScope::Global => "global env (inherited by every workspace)",
        SettingsScope::Workspace => "workspace env only (global values stay unchanged)",
    };
    render_source_editor_over(
        height,
        width,
        base,
        SourceEditorView {
            title: "Environment",
            captions: (scope_caption, "one NAME=value binding per line"),
            value: source.value,
            cursor: source.cursor,
            error: source.error,
            save_focused: source.save_focused,
        },
    )
}

fn workspace_rows(config: &Config) -> Vec<String> {
    let mut lines = workspace_setting_rows(config);
    let environment_index = usize::from(!config.available_models.is_empty());
    lines.insert(environment_index, environment_row(config));
    lines.insert(environment_index + 1, default_branch_row(config));
    lines.insert(environment_index + 2, setup_commands_row(config));
    lines.insert(environment_index + 3, cache_cleanup_row(config));
    lines
}

fn default_branch_row(config: &Config) -> String {
    let label = match config.settings().default_branch.as_deref() {
        None => "current checkout",
        Some(refname) => config
            .branches
            .iter()
            .find(|branch| branch.refname == refname)
            .map_or("unavailable", |branch| branch.label.as_str()),
    };
    select::render(
        "Base branch",
        label,
        config.field() == Field::DefaultBranch,
        config.settings().default_branch != config.current().saved.default_branch,
    )
}

fn environment_row(config: &Config) -> String {
    select::bracketed(
        "Env",
        &format!("{} variables", config.settings().env.len()),
        config.field() == Field::Environment,
        false,
    )
}

fn setup_commands_row(config: &Config) -> String {
    let count = config.setup_commands.len();
    let noun = if count == 1 { "command" } else { "commands" };
    select::bracketed(
        "Session setup",
        &format!("{count} {noun}"),
        config.field() == Field::SessionSetup,
        false,
    )
}

fn cache_cleanup_row(config: &Config) -> String {
    let label = match config.cache_cleanup.paths.len() {
        0 => "off".to_owned(),
        1 => "1 path".to_owned(),
        count => format!("{count} paths"),
    };
    select::bracketed(
        "Cache cleanup",
        &label,
        config.field() == Field::CacheCleanup,
        false,
    )
}

#[cfg(test)]
fn environment_textarea(value: &str, cursor: usize, save_focused: bool) -> Vec<String> {
    environment_textarea_with_rows(value, cursor, save_focused, ENVIRONMENT_MAX_ROWS)
}

fn environment_textarea_with_rows(
    value: &str,
    cursor: usize,
    save_focused: bool,
    max_rows: usize,
) -> Vec<String> {
    let max_rows = max_rows.max(1);
    let source = value.split('\n').collect::<Vec<_>>();
    let cursor_line = value[..cursor]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let cursor_line_start = value[..cursor]
        .rfind('\n')
        .map_or(0, |position| position + 1);
    let viewport_start = cursor_line.saturating_sub(max_rows - 1);
    let viewport_end = (viewport_start + max_rows).min(source.len());
    let textarea = editor_surface_style();
    let mut lines = Vec::new();
    for (line_index, raw_line) in source[viewport_start..viewport_end].iter().enumerate() {
        let absolute_line = viewport_start + line_index;
        let prefix = format!("{:>2} ", absolute_line + 1);
        let line = usagi_core::domain::presentation_text::sanitize_presentation_line(raw_line);
        let content = if !save_focused && absolute_line == cursor_line {
            let caret_offset = usagi_core::domain::presentation_text::sanitize_presentation_line(
                &raw_line[..(cursor - cursor_line_start).min(raw_line.len())],
            )
            .len();
            let caret = widgets::block_caret(&line, caret_offset, &textarea);
            let padding =
                " ".repeat(ENVIRONMENT_TEXTAREA_WIDTH.saturating_sub(
                    widgets::display_width(&prefix) + widgets::display_width(&caret),
                ));
            format!(
                "{}{}{}",
                textarea.paint(&prefix),
                caret,
                textarea.paint(&padding)
            )
        } else {
            let padding =
                " ".repeat(ENVIRONMENT_TEXTAREA_WIDTH.saturating_sub(
                    widgets::display_width(&prefix) + widgets::display_width(&line),
                ));
            textarea.paint(&format!("{prefix}{line}{padding}"))
        };
        lines.push(modal::content_line(&content, ENVIRONMENT_INNER_WIDTH));
    }
    while lines.len() < max_rows {
        lines.push(modal::content_line(
            &textarea.paint(&" ".repeat(ENVIRONMENT_TEXTAREA_WIDTH)),
            ENVIRONMENT_INNER_WIDTH,
        ));
    }
    if source.len() > viewport_end {
        lines.push(modal::caption(&format!(
            "↓ {} more",
            source.len() - viewport_end
        )));
    } else if viewport_start > 0 {
        lines.push(modal::caption(&format!("↑ {viewport_start} more")));
    }
    lines
}

fn workspace_setting_rows(config: &Config) -> Vec<String> {
    vec![
        if config.available_models.is_empty() {
            select::disabled("Agent", "none")
        } else {
            select::render(
                "Agent",
                default_model_name(config.settings().default_model),
                config.field() == Field::DefaultModel,
                config.settings().default_model != config.current().saved.default_model,
            )
        },
        select::bracketed(
            "Team",
            team_template_name(config.settings().team_template),
            config.field() == Field::TeamTemplate,
            config.settings().team_template != config.current().saved.team_template,
        ),
        select::render(
            "Memory",
            enabled_name(config.settings().memory_enabled),
            config.field() == Field::Memory,
            config.settings().memory_enabled != config.current().saved.memory_enabled,
        ),
    ]
}

fn team_template_name(template: TeamTemplate) -> &'static str {
    match template {
        TeamTemplate::None => "none",
        TeamTemplate::Hierarchical => "hierarchical",
        TeamTemplate::Flat => "flat",
        TeamTemplate::Pipeline => "pipeline",
        TeamTemplate::Reviewed => "reviewed",
    }
}

fn section_heading(label: &str) -> String {
    let rule_width = SECTION_HEADING_WIDTH - label.len() - 1;
    Style::new()
        .dim()
        .paint(&format!("{label} {}", "─".repeat(rule_width)))
}

fn theme_name(theme: Theme) -> &'static str {
    match theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
        Theme::System => "system",
    }
}

fn icon_mode_name(mode: IconMode) -> &'static str {
    match mode {
        IconMode::NerdFont => "Nerd Font",
        IconMode::Text => "text",
    }
}

fn modal_selection_mode_name(mode: ModalSelectionMode) -> &'static str {
    match mode {
        ModalSelectionMode::Action => "action",
        ModalSelectionMode::Prompt => "prompt",
    }
}

fn pr_auto_open_name(mode: PrAutoOpen) -> &'static str {
    match mode {
        PrAutoOpen::Always => "always",
        PrAutoOpen::SwitchOnly => "switch only",
        PrAutoOpen::NotifyOnly => "notify only",
        PrAutoOpen::Never => "never",
    }
}

fn default_model_name(model: DefaultModel) -> &'static str {
    match model {
        DefaultModel::Claude => "Claude",
        DefaultModel::Agy => "Antigravity",
        DefaultModel::OpenAi => "OpenAI",
    }
}

fn enabled_name(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

#[cfg(test)]
mod tests {
    use super::{
        AvailableAgentModels, Config, ENVIRONMENT_MAX_ROWS, ENVIRONMENT_TEXTAREA_WIDTH, Field,
        TEAM_PICKER_COMPACT_FOOTER, TEAM_PICKER_FOOTER, environment_textarea, render, render_over,
        team_template_name,
    };
    use crate::presentation::flow_steps::step_config;
    use crate::presentation::widgets::{display_width, modal, strip_ansi};
    use crate::usecase::application::Key;
    use crate::usecase::application::controller::BranchChoice;
    use crate::usecase::application::environment_source::{
        EnvironmentSourceEditor, parse_environment_source,
    };
    use std::io;
    use usagi_core::domain::session_cache::SessionCachePolicy;
    use usagi_core::domain::settings::{
        DefaultModel, IconMode, ModalSelectionMode, PrAutoOpen, Settings, TeamTemplate, Theme,
    };
    use usagi_core::usecase::settings::{SettingsPort, SettingsScope};

    #[derive(Default)]
    // Test double tracks independent per-operation failure flags across settings and workspace config editors.
    #[allow(clippy::struct_excessive_bools)]
    struct FakeSettingsPort {
        global: Settings,
        workspace: Settings,
        setup_commands: Vec<String>,
        cache_cleanup: SessionCachePolicy,
        fail_read: Option<SettingsScope>,
        fail_save: bool,
        fail_setup_read: bool,
        fail_setup_save: bool,
        fail_cache_read: bool,
        fail_cache_save: bool,
    }

    impl SettingsPort for FakeSettingsPort {
        fn read(&mut self, scope: SettingsScope) -> io::Result<Settings> {
            if self.fail_read == Some(scope) {
                return Err(io::Error::other("settings unavailable"));
            }
            Ok(match scope {
                SettingsScope::Global => self.global.clone(),
                SettingsScope::Workspace => self.workspace.clone(),
            })
        }

        fn save(&mut self, scope: SettingsScope, settings: &Settings) -> io::Result<()> {
            if self.fail_save {
                return Err(io::Error::other("disk unavailable"));
            }
            match scope {
                SettingsScope::Global => self.global = settings.clone(),
                SettingsScope::Workspace => self.workspace = settings.clone(),
            }
            Ok(())
        }

        fn read_workspace_setup_commands(&mut self) -> io::Result<Vec<String>> {
            if self.fail_setup_read {
                return Err(io::Error::other("setup unavailable"));
            }
            Ok(self.setup_commands.clone())
        }

        fn save_workspace_setup_commands(&mut self, commands: &[String]) -> io::Result<()> {
            if self.fail_setup_save {
                return Err(io::Error::other("config unavailable"));
            }
            self.setup_commands = commands.to_vec();
            Ok(())
        }

        fn read_workspace_cache_cleanup(&mut self) -> io::Result<SessionCachePolicy> {
            if self.fail_cache_read {
                return Err(io::Error::other("cache cleanup unavailable"));
            }
            Ok(self.cache_cleanup.clone())
        }

        fn save_workspace_cache_cleanup(&mut self, policy: &SessionCachePolicy) -> io::Result<()> {
            if self.fail_cache_save {
                return Err(io::Error::other("cache save unavailable"));
            }
            self.cache_cleanup = policy.clone();
            Ok(())
        }
    }

    fn move_to_field(config: &mut Config, target: Field) {
        for _ in 0..=14 {
            if config.field() == target {
                break;
            }
            config.next_field();
        }
        assert_eq!(config.field(), target);
    }

    /// Settings port that counts successful saves, used to prove a double press
    /// persists exactly once.
    #[derive(Default)]
    struct CountingSettingsPort {
        settings: Settings,
        saves: usize,
    }

    impl SettingsPort for CountingSettingsPort {
        fn read(&mut self, _scope: SettingsScope) -> io::Result<Settings> {
            Ok(self.settings.clone())
        }

        fn save(&mut self, _scope: SettingsScope, settings: &Settings) -> io::Result<()> {
            self.settings = settings.clone();
            self.saves += 1;
            Ok(())
        }
    }

    #[test]
    fn environment_text_parser_normalizes_blank_and_duplicate_lines() {
        let bindings = parse_environment_source("\n A = first \nA=last\nB=two\n").unwrap();
        assert_eq!(bindings["A"], "last");
        assert_eq!(bindings["B"], "two");

        let over_limit = (0..=usagi_core::domain::settings::MAX_ENV_BINDINGS)
            .map(|index| format!("VALUE_{index}=set"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            parse_environment_source(&over_limit)
                .unwrap_err()
                .contains("binding limit")
        );
    }

    #[test]
    fn global_and_workspace_entries_save_only_their_own_target() {
        let mut port = FakeSettingsPort {
            global: Settings {
                theme: Theme::Light,
                ..Settings::default()
            },
            workspace: Settings::default(),
            ..FakeSettingsPort::default()
        };
        let mut config = Config::load(&mut port);
        let initial = render(24, 80, &config).join("\n");
        assert!(initial.contains("Theme") && initial.contains("light"));
        config.cycle_theme(false);
        assert_eq!(config.settings().theme, Theme::Dark);
        config.cycle_theme(true);
        assert_eq!(config.settings().theme, Theme::Light);
        config.cycle_theme(true);
        config.commit_save(&mut port);
        assert_eq!(port.global.theme, Theme::System);

        let mut workspace =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert_eq!(workspace.scope(), SettingsScope::Workspace);
        assert_eq!(workspace.field(), Field::DefaultModel);
        workspace.next_field();
        workspace.cycle_memory_enabled();
        workspace.next_field();
        workspace.next_field();
        assert!(workspace.commit_save(&mut port));
        assert!(!port.workspace.memory_enabled);
        assert_eq!(port.global.theme, Theme::System);
    }

    #[test]
    fn global_icons_default_to_nerd_font_and_offer_a_text_fallback() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);

        assert_eq!(config.settings().icon_mode, IconMode::NerdFont);
        assert!(render(24, 80, &config).join("\n").contains("Nerd Font"));
        config.next_field();
        assert_eq!(config.field(), Field::Icons);
        assert!(config.cycle_selected(true));
        assert_eq!(config.settings().icon_mode, IconMode::Text);
        assert!(render(24, 80, &config).join("\n").contains("text"));
        while config.field() != Field::Save {
            config.next_field();
        }
        assert!(config.commit_save(&mut port));
        assert_eq!(port.global.icon_mode, IconMode::Text);
    }

    #[test]
    fn global_environment_is_edited_and_saved_from_config() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        assert_eq!(config.field(), Field::Environment);
        assert!(config.open_environment(&mut port));
        assert!(config.is_editing_environment());
        config.edit_environment(Key::Tab);
        assert!(config.is_environment_save_focused());
        config.edit_environment(Key::BackTab);
        assert!(!config.is_environment_save_focused());
        let frame = render(24, 80, &config).join("\n");
        assert!(!frame.contains('·'));
        assert!(frame.contains("\u{1b}[37;48;5;236m"));
        assert!(frame.contains("Ctrl-S: save"));
        let plain = render(24, 80, &config)
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        let save = plain.iter().find(|line| line.contains("[ Save ]")).unwrap();
        assert_eq!(
            display_width(&save[..save.find("[ Save ]").unwrap()]) + 4,
            40
        );
        config.edit_environment(Key::Left);
        config.edit_environment(Key::Home);
        config.edit_environment(Key::Paste("RUST_LOG=debuX".into()));
        config.edit_environment(Key::Backspace);
        config.edit_environment(Key::Paste("g".into()));
        config.edit_environment(Key::Enter);
        config.edit_environment(Key::Enter);
        config.edit_environment(Key::Paste("A=1\r\nB=2".into()));
        assert!(config.save_environment(&mut port));

        assert!(!config.is_editing_environment());
        assert_eq!(port.global.env["RUST_LOG"], "debug");
        assert_eq!(port.global.env["A"], "1");
        assert_eq!(port.global.env["B"], "2");
        let frame = render(24, 80, &config).join("\n");
        assert!(frame.contains("Env") && frame.contains("[ 3 variables ]"));

        assert!(config.open_environment(&mut port));
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("RUST_LOG=debug")
        );
        config.cancel_environment();
        assert!(!config.is_editing_environment());
        config.edit_environment(Key::Paste("ignored".into()));
        config.edit_environment(Key::Backspace);
        assert!(!config.save_environment(&mut port));
    }

    #[test]
    fn focused_environment_rows_keep_the_textarea_background_width() {
        for value in ["", "A=1"] {
            let editor = EnvironmentSourceEditor::new(value.to_owned());
            let rows =
                environment_textarea(editor.value(), editor.cursor(), editor.is_save_focused());
            assert_eq!(
                display_width(&rows[0]),
                ENVIRONMENT_TEXTAREA_WIDTH + modal::BODY_INDENT_WIDTH
            );
        }
    }

    #[test]
    fn workspace_environment_save_cannot_change_global_bindings() {
        let mut port = FakeSettingsPort {
            global: Settings {
                env: [("GLOBAL".to_owned(), "kept".to_owned())]
                    .into_iter()
                    .collect(),
                ..Settings::default()
            },
            ..FakeSettingsPort::default()
        };
        let mut workspace =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        workspace.next_field();
        assert_eq!(workspace.field(), Field::Environment);
        assert!(workspace.open_environment(&mut port));
        workspace.edit_environment(Key::Tab);
        assert!(workspace.is_environment_save_focused());
        workspace.edit_environment(Key::Right);
        workspace.edit_environment(Key::End);
        workspace.edit_environment(Key::Tab);
        let base = vec!["home background".to_owned(); 24];
        let composited = render_over(24, 80, &base, &workspace);
        let frame = composited.join("\n");
        assert!(frame.contains("workspace env only"));
        assert!(!frame.contains("GLOBAL=kept"));
        assert!(composited.iter().all(|line| display_width(line) <= 80));
        workspace.edit_environment(Key::Paste("LOCAL=only".into()));
        assert!(workspace.save_environment(&mut port));

        assert_eq!(port.global.env["GLOBAL"], "kept");
        assert_eq!(port.workspace.env["LOCAL"], "only");
    }

    #[test]
    fn workspace_session_setup_opens_edits_and_saves_one_command_per_line() {
        let mut port = FakeSettingsPort {
            setup_commands: vec!["npm install".to_owned()],
            ..FakeSettingsPort::default()
        };
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(!config.open_setup_commands(&mut port));
        move_to_field(&mut config, Field::SessionSetup);
        assert!(!config.cycle_selected(true));
        assert!(
            render_over(28, 90, &vec![String::new(); 28], &config)
                .join("\n")
                .contains("[ 1 command ]")
        );

        port.setup_commands = vec!["cargo fetch".to_owned()];
        assert!(config.open_setup_commands(&mut port));
        assert!(config.is_editing_setup_commands());
        let frame = render(28, 90, &config).join("\n");
        assert!(frame.contains("Session setup"));
        assert!(frame.contains("cargo fetch"));
        config.edit_setup_commands(Key::End);
        config.edit_setup_commands(Key::Enter);
        config.edit_setup_commands(Key::Paste(" cargo test \r\n\n".into()));
        config.edit_setup_commands(Key::Tab);
        assert!(config.is_setup_commands_save_focused());
        assert!(config.save_setup_commands(&mut port));
        assert_eq!(port.setup_commands, ["cargo fetch", "cargo test"]);
        assert!(!config.is_editing_setup_commands());
        assert_eq!(config.notice(), Some("Session setup saved"));

        assert!(config.open_setup_commands(&mut port));
        config.edit_setup_commands(Key::Paste("\0".into()));
        assert!(!config.save_setup_commands(&mut port));
        assert!(config.is_editing_setup_commands());
        assert!(
            render(28, 90, &config)
                .join("\n")
                .contains("cannot contain NUL")
        );
        config.cancel_setup_commands();
        assert!(!config.is_editing_setup_commands());
        assert!(!config.save_setup_commands(&mut port));
        assert!(
            super::parse_setup_commands_source("cargo test\u{7}")
                .unwrap_err()
                .contains("cannot contain control characters")
        );
    }

    #[test]
    fn setup_validation_feedback_survives_ignored_keys_until_the_draft_is_edited() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        move_to_field(&mut config, Field::SessionSetup);
        let _ = step_config(&mut config, Key::Enter, &mut port);
        let _ = step_config(&mut config, Key::Paste("cargo test\0".into()), &mut port);
        let _ = step_config(&mut config, Key::Tab, &mut port);
        let _ = step_config(&mut config, Key::Enter, &mut port);
        let error = config.setup_commands_error.clone().unwrap();
        assert!(error.contains("cannot contain NUL"));

        for key in [Key::Other, Key::Char('\0')] {
            let _ = step_config(&mut config, key, &mut port);
            assert_eq!(config.setup_commands_error.as_ref(), Some(&error));
        }
        let _ = step_config(&mut config, Key::Tab, &mut port);
        assert!(config.setup_commands_error.is_none());
        let _ = step_config(&mut config, Key::Backspace, &mut port);
        let _ = step_config(&mut config, Key::Tab, &mut port);
        let _ = step_config(&mut config, Key::Enter, &mut port);
        assert!(!config.is_editing_setup_commands());
        assert_eq!(port.setup_commands, ["cargo test"]);
    }

    #[test]
    fn workspace_session_setup_reports_load_and_save_failures_without_losing_input() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        move_to_field(&mut config, Field::SessionSetup);

        port.fail_setup_save = true;
        assert!(config.open_setup_commands(&mut port));
        config.edit_setup_commands(Key::Paste("cargo test".into()));
        assert!(!config.save_setup_commands(&mut port));
        assert!(config.is_editing_setup_commands());
        assert!(render(28, 90, &config).join("\n").contains("Save failed"));
        config.cancel_setup_commands();

        port.fail_setup_read = true;
        assert!(config.open_setup_commands(&mut port));
        assert!(!config.is_editing_setup_commands());
        assert_eq!(config.notice(), Some("Load failed: setup unavailable"));
        port.fail_setup_read = false;
        port.setup_commands = vec!["printf 'first\nsecond'".to_owned()];
        assert!(config.open_setup_commands(&mut port));
        assert_eq!(
            config.notice(),
            Some("Load failed: multiline setup commands must be edited in .usagi/config.toml")
        );

        let mut global = Config::load(&mut port);
        global.field = Field::SessionSetup;
        assert!(!global.open_setup_commands(&mut port));

        let mut unavailable = FakeSettingsPort {
            fail_setup_read: true,
            ..FakeSettingsPort::default()
        };
        let failed = Config::load_workspace_with_available_models(
            &mut unavailable,
            AvailableAgentModels::all(),
        );
        assert_eq!(failed.notice(), Some("Load failed: setup unavailable"));
    }

    #[test]
    fn failed_global_environment_save_keeps_the_editor_open_for_retry() {
        let mut port = FakeSettingsPort {
            fail_save: true,
            ..FakeSettingsPort::default()
        };
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Paste("A=1".into()));
        assert!(!config.save_environment(&mut port));
        assert!(config.is_editing_environment());
        assert!(render(24, 80, &config).join("\n").contains("Save failed"));

        config.cancel_environment();
        port.fail_save = false;
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Paste("NUL=a\0b".into()));
        assert!(!config.save_environment(&mut port));
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("cannot contain NUL")
        );
    }

    #[test]
    fn global_environment_validation_error_does_not_shift_the_modal() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Paste("MISSING_EQUALS".into()));

        let before = render(24, 80, &config);
        assert!(!config.save_environment(&mut port));
        let after = render(24, 80, &config);
        assert!(after.join("\n").contains("expected NAME=value"));

        for marker in ["Environment", "[ Save ]", "Ctrl-S: save"] {
            assert_eq!(
                before.iter().position(|line| line.contains(marker)),
                after.iter().position(|line| line.contains(marker)),
                "{marker} must stay on the same row when the error appears"
            );
        }
    }

    #[test]
    fn global_environment_editor_uses_a_fresh_snapshot_and_reports_load_failure() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        port.global.env = [("FRESH".to_owned(), "value".to_owned())]
            .into_iter()
            .collect();

        assert!(config.open_environment(&mut port));
        assert!(render(24, 80, &config).join("\n").contains("FRESH=value"));
        config.cancel_environment();

        port.fail_read = Some(SettingsScope::Global);
        assert!(config.open_environment(&mut port));
        assert!(!config.is_editing_environment());
        assert_eq!(config.notice(), Some("Load failed: settings unavailable"));
    }

    #[test]
    fn multiline_environment_text_keeps_invalid_input_for_retry() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        assert!(config.open_environment(&mut port));

        config.edit_environment(Key::Paste("A=1\rB=2\nC=3".into()));
        assert!(render(24, 80, &config).join("\n").contains("A=1"));
        assert!(render(24, 80, &config).join("\n").contains("B=2"));
        assert!(render(24, 80, &config).join("\n").contains("C=3"));

        config.edit_environment(Key::Paste("\nD=4\nnot-a-binding\nE=5".into()));
        assert!(!config.save_environment(&mut port));
        let frame = render(24, 80, &config).join("\n");
        assert!(frame.contains("D=4"));
        assert!(frame.contains("expected NAME=value"));
        assert!(frame.contains("E=5"));

        config.cancel_environment();
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Paste("1BAD=value".into()));
        assert!(!config.save_environment(&mut port));
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("invalid variable name")
        );

        config.cancel_environment();
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Paste("EMPTY=".into()));
        assert!(!config.save_environment(&mut port));
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("remove the line")
        );
    }

    #[test]
    fn global_environment_editor_reports_overflow_rows() {
        let mut port = FakeSettingsPort {
            global: Settings {
                env: (0..=ENVIRONMENT_MAX_ROWS)
                    .map(|index| (format!("VALUE_{index}"), index.to_string()))
                    .collect(),
                ..Settings::default()
            },
            ..FakeSettingsPort::default()
        };
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Environment);
        assert!(config.open_environment(&mut port));
        config.edit_environment(Key::Home);
        assert!(render(24, 80, &config).join("\n").contains("↓ 1 more"));
        config.edit_environment(Key::End);
        assert!(render(24, 80, &config).join("\n").contains("↑ 1 more"));
    }

    #[test]
    fn failed_save_keeps_the_draft_dirty_for_retry() {
        let mut port = FakeSettingsPort {
            fail_save: true,
            ..FakeSettingsPort::default()
        };
        let mut config = Config::load(&mut port);
        config.cycle_theme(true);
        config.commit_save(&mut port);

        assert_eq!(config.settings().theme, Theme::Dark);
        assert!(config.is_dirty());
        assert_eq!(config.notice(), Some("Save failed: disk unavailable"));

        port.fail_save = false;
        config.commit_save(&mut port);
        assert!(!config.is_dirty());
        assert_eq!(port.global.theme, Theme::Dark);
    }

    #[test]
    fn global_render_groups_application_settings_and_workspace_defaults() {
        let mut port = FakeSettingsPort::default();
        let config = Config::load(&mut port);
        let plain = render(24, 80, &config)
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        let frame = plain.join("\n");

        assert!(frame.contains("Config"));
        assert!(frame.contains("Global"));
        assert!(frame.contains("Theme") && frame.contains("system"));
        assert!(frame.contains("Modal mode") && frame.contains("action"));
        assert!(frame.contains("Env") && frame.contains("[ 0 variables ]"));
        assert!(frame.contains("Workspace init"));
        assert!(frame.contains("Agent") && frame.contains("OpenAI"));
        assert!(frame.contains("Memory") && frame.contains("on"));
        assert!(!frame.contains("Scope:"));
        assert!(!frame.contains("Tab: scope"));
        assert!(frame.contains("[ Save ]"));
        assert!(frame.contains("Esc: back"));

        let global = plain.iter().find(|line| line.contains("Global")).unwrap();
        let workspace = plain
            .iter()
            .find(|line| line.contains("Workspace init"))
            .unwrap();
        assert_eq!(global.find("Global"), workspace.find("Workspace init"));

        let theme = plain.iter().find(|line| line.contains("Theme")).unwrap();
        let modal = plain
            .iter()
            .find(|line| line.contains("Modal mode"))
            .unwrap();
        let environment = plain.iter().find(|line| line.contains("Env")).unwrap();
        let column = |line: &str, needle: &str| {
            let byte = line.find(needle).unwrap();
            display_width(&line[..byte])
        };
        assert_eq!(column(theme, "Theme"), column(modal, "Modal mode"));
        assert_eq!(column(theme, "Theme"), column(environment, "Env"));
    }

    #[test]
    fn global_chevrons_and_controls_align_with_the_heading() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        let plain = render(24, 80, &config)
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        let heading = plain.iter().find(|line| line.contains("Global")).unwrap();
        let theme = plain.iter().find(|line| line.contains("Theme")).unwrap();
        let heading_column = heading.find("Global").unwrap();
        let chevron_column = heading_column + 1;
        let changed_column = heading_column + 3;
        let label_column = heading_column + 5;
        let column_of = |line: &str, needle: &str| {
            display_width(&line[..line.find(needle).expect("rendered field")])
        };

        assert_eq!(column_of(theme, "›"), chevron_column);
        assert_eq!(column_of(theme, "Theme"), label_column);
        assert_eq!(column_of(theme, "<"), 40);

        config.cycle_theme(true);
        let dirty = render(24, 80, &config)
            .iter()
            .map(|line| strip_ansi(line))
            .find(|line| line.contains("Theme"))
            .unwrap();
        assert_eq!(column_of(&dirty, "●"), changed_column);

        move_to_field(&mut config, Field::Save);
        let save_frame = render(24, 80, &config)
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        let save = save_frame
            .iter()
            .find(|line| line.contains("[ Save ]"))
            .unwrap();
        assert_eq!(column_of(save, "›"), chevron_column);
        assert_eq!(column_of(save, "["), 35);
    }

    #[test]
    fn workspace_entry_starts_on_agent_and_hides_global_only_settings() {
        let mut port = FakeSettingsPort {
            global: Settings {
                memory_enabled: true,
                ..Settings::default()
            },
            workspace: Settings {
                memory_enabled: false,
                ..Settings::default()
            },
            ..FakeSettingsPort::default()
        };

        let config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());

        assert_eq!(config.scope(), SettingsScope::Workspace);
        assert_eq!(config.field(), Field::DefaultModel);
        assert!(!config.settings().memory_enabled);
        let frame = render(24, 80, &config).join("\n");
        assert!(frame.contains("Agent"));
        assert!(!frame.contains("Issue"));
        assert!(frame.contains("Memory"));
        assert!(frame.contains("Env") && frame.contains("[ 0 variables ]"));
        assert!(frame.contains("Session setup") && frame.contains("[ 0 commands ]"));
        assert!(frame.contains("Cache cleanup") && frame.contains("[ off    ]"));
        assert!(!frame.contains("Scope:"));
        assert!(!frame.contains("Theme"));
        assert!(!frame.contains("Modal mode"));
    }

    #[test]
    fn workspace_navigation_wraps_its_settings_and_skips_missing_agents() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        config.previous_field();
        assert_eq!(config.field(), Field::Save);
        config.previous_field();
        assert_eq!(config.field(), Field::Memory);
        config.previous_field();
        assert_eq!(config.field(), Field::TeamTemplate);
        config.previous_field();
        assert_eq!(config.field(), Field::CacheCleanup);
        config.previous_field();
        assert_eq!(config.field(), Field::SessionSetup);
        config.previous_field();
        assert_eq!(config.field(), Field::DefaultBranch);
        config.previous_field();
        assert_eq!(config.field(), Field::Environment);
        config.next_field();
        assert_eq!(config.field(), Field::DefaultBranch);
        config.next_field();
        assert_eq!(config.field(), Field::SessionSetup);
        config.next_field();
        assert_eq!(config.field(), Field::CacheCleanup);
        config.next_field();
        assert_eq!(config.field(), Field::TeamTemplate);
        config.next_field();
        assert_eq!(config.field(), Field::Memory);
        config.next_field();
        assert_eq!(config.field(), Field::Save);
        config.next_field();
        assert_eq!(config.field(), Field::DefaultModel);

        let mut without_agents = Config::load_workspace_with_available_models(
            &mut port,
            AvailableAgentModels::default(),
        );
        assert_eq!(without_agents.field(), Field::Environment);
        without_agents.previous_field();
        assert_eq!(without_agents.field(), Field::Save);
        without_agents.next_field();
        assert_eq!(without_agents.field(), Field::Environment);

        // Defensive normalization keeps an externally restored stale focus
        // inside the rows visible for Workspace Config.
        without_agents.field = Field::Theme;
        without_agents.next_field();
        assert_eq!(without_agents.field(), Field::Environment);
        without_agents.field = Field::ModalSelectionMode;
        without_agents.previous_field();
        assert_eq!(without_agents.field(), Field::Save);
    }

    #[test]
    fn workspace_cache_cleanup_editor_validates_saves_and_renders() {
        let mut port = FakeSettingsPort {
            cache_cleanup: SessionCachePolicy {
                paths: vec!["target".into()],
                max_age_hours: Some(24),
                max_bytes: None,
            },
            ..FakeSettingsPort::default()
        };
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(!config.open_cache_cleanup(&mut port));
        let frame_rows = render(24, 80, &config);
        let cache_unfocused = frame_rows
            .iter()
            .find(|row| row.contains("Cache cleanup"))
            .unwrap();
        assert!(cache_unfocused.contains("[ 1 path ]"));
        assert!(!cache_unfocused.contains("\u{1b}[1;36m"));

        move_to_field(&mut config, Field::CacheCleanup);
        assert!(!config.cycle_selected(true));
        port.cache_cleanup = SessionCachePolicy {
            paths: vec!["target".into(), "node_modules".into()],
            max_age_hours: Some(168),
            max_bytes: Some(1024),
        };
        assert!(config.open_cache_cleanup(&mut port));
        assert!(config.is_editing_cache_cleanup());
        let modal_frame = render(24, 80, &config).join("\n");
        assert!(modal_frame.contains("Cache cleanup"));
        assert!(modal_frame.contains("paths = target, node_modules"));
        let base = vec!["bg".repeat(40); 24];
        let over_frame = render_over(24, 80, &base, &config).join("\n");
        assert!(over_frame.contains("Cache cleanup"));

        config.edit_cache_cleanup(Key::Tab);
        assert!(config.is_cache_cleanup_save_focused());
        assert!(config.save_cache_cleanup(&mut port));
        assert!(!config.is_editing_cache_cleanup());
        assert_eq!(config.notice(), Some("Cache cleanup saved"));
        let updated_rows = render(24, 80, &config);
        let cache_focused = updated_rows
            .iter()
            .find(|row| row.contains("Cache cleanup"))
            .unwrap();
        assert!(cache_focused.contains("[ 2 paths ]"));
        assert!(cache_focused.contains("\u{1b}[1;36m"));

        // Invalid syntax and domain validation surface errors without closing the modal.
        assert!(config.open_cache_cleanup(&mut port));
        config.edit_cache_cleanup(Key::End);
        config.edit_cache_cleanup(Key::Enter);
        config.edit_cache_cleanup(Key::Paste("unknown_key = 1".into()));
        assert!(!config.save_cache_cleanup(&mut port));
        assert!(config.is_editing_cache_cleanup());
        let err_frame = render(24, 80, &config).join("\n");
        assert!(err_frame.contains("unknown key"));

        config.cancel_cache_cleanup();
        assert!(!config.is_editing_cache_cleanup());
        assert!(!config.save_cache_cleanup(&mut port));

        // Direct parser edge cases: comments, empty values, invalid integers, missing `=`, invalid path.
        let parsed = super::parse_cache_cleanup_source(
            "# comment\npaths = target\nmax_age_hours =\nmax_bytes = 512\n",
        )
        .unwrap();
        assert_eq!(parsed.paths, vec![std::path::PathBuf::from("target")]);
        assert_eq!(parsed.max_age_hours, None);
        assert_eq!(parsed.max_bytes, Some(512));
        let cleared =
            super::parse_cache_cleanup_source("paths =\nmax_age_hours =\nmax_bytes =\n").unwrap();
        assert_eq!(cleared, SessionCachePolicy::default());
        assert!(super::parse_cache_cleanup_source("missing_equals").is_err());
        assert!(super::parse_cache_cleanup_source("max_age_hours = abc").is_err());
        assert!(super::parse_cache_cleanup_source("max_bytes = -1").is_err());
        assert!(super::parse_cache_cleanup_source("paths = .git\nmax_bytes = 10").is_err());
        assert!(super::parse_cache_cleanup_source("paths = target").is_err());

        // Read/save IO errors and Global scope refusal.
        port.fail_cache_save = true;
        assert!(config.open_cache_cleanup(&mut port));
        assert!(!config.save_cache_cleanup(&mut port));
        assert!(config.is_editing_cache_cleanup());
        config.cancel_cache_cleanup();
        port.fail_cache_save = false;

        port.fail_cache_read = true;
        assert!(config.open_cache_cleanup(&mut port));
        assert!(!config.is_editing_cache_cleanup());
        assert!(config.notice().unwrap().contains("Load failed"));
        let failed_load =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(failed_load.notice().unwrap().contains("Load failed"));
        port.fail_cache_read = false;

        let mut global = Config::load(&mut port);
        global.field = Field::CacheCleanup;
        assert!(!global.open_cache_cleanup(&mut port));
    }

    #[test]
    fn workspace_config_renders_over_the_home_frame() {
        let mut port = FakeSettingsPort::default();
        let config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        let base = (0..24)
            .map(|row| format!("home background {row}"))
            .collect::<Vec<_>>();

        let frame = render_over(24, 80, &base, &config);
        let plain = frame
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>();
        let joined = plain.join("\n");

        assert_eq!(frame.len(), 24);
        assert!(joined.contains("home background 0"));
        assert!(joined.contains("Config"));
        assert!(joined.contains("Agent"));
        assert!(!joined.contains("Scope:"));
        assert!(!joined.contains("Theme"));
        assert!(joined.contains("Esc: back"));
        assert!(plain.iter().all(|line| display_width(line) <= 80));

        let top = plain
            .iter()
            .position(|line| line.contains("Config"))
            .unwrap();
        let first_body = &plain[top + 1];
        let left_border = first_body.find('│').unwrap();
        let right_border = first_body.rfind('│').unwrap();
        assert_eq!(
            first_body[left_border + '│'.len_utf8()..right_border].trim(),
            ""
        );
    }

    #[test]
    fn load_error_and_workspace_draft_are_rendered_without_losing_the_form() {
        let mut port = FakeSettingsPort {
            fail_read: Some(SettingsScope::Workspace),
            workspace: Settings::default(),
            ..FakeSettingsPort::default()
        };
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());

        assert_eq!(config.notice(), Some("Load failed: settings unavailable"));
        let error_frame = render(24, 80, &config).join("\n");
        assert!(error_frame.contains("Load failed: settings unavailable"));
        config.next_field();
        config.cycle_memory_enabled();
        let frame = render(24, 80, &config).join("\n");

        assert!(!frame.contains("Scope:"));
        assert!(frame.contains("Memory") && frame.contains("off"));
        assert!(frame.contains('●'));
    }

    #[test]
    fn pr_auto_open_cycles_all_safe_modes_from_global_config() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::PrAutoOpen);
        assert_eq!(config.field(), Field::PrAutoOpen);
        assert_eq!(config.settings().pr_auto_open, PrAutoOpen::SwitchOnly);
        for expected in [
            PrAutoOpen::NotifyOnly,
            PrAutoOpen::Never,
            PrAutoOpen::Always,
            PrAutoOpen::SwitchOnly,
        ] {
            assert!(config.cycle_selected(true));
            assert_eq!(config.settings().pr_auto_open, expected);
            assert!(
                render(24, 100, &config)
                    .join("\n")
                    .contains(super::pr_auto_open_name(expected))
            );
        }
        assert!(render(24, 100, &config).join("\n").contains("Auto-open"));
    }

    #[test]
    fn terminal_limit_cycles_and_is_saved_only_by_global_config() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::TerminalLimit);
        assert_eq!(config.field(), Field::TerminalLimit);
        assert_eq!(config.settings().terminal_max_concurrent.get(), 64);
        assert!(render(24, 80, &config).join("\n").contains("Terminal PTYs"));

        assert!(config.cycle_selected(true));
        assert_eq!(config.settings().terminal_max_concurrent.get(), 128);
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.global.terminal_max_concurrent.get(), 128);

        let workspace =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(
            !render(24, 80, &workspace)
                .join("\n")
                .contains("Terminal PTYs")
        );
    }

    #[test]
    fn agent_idle_sleep_cycles_through_off_and_is_saved_only_by_global_config() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::AgentIdleSleep);
        assert_eq!(config.settings().agent_idle_sleep_hours.get(), 24);
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("Agent idle sleep")
        );
        assert_eq!(
            super::agent_idle_sleep_name(config.settings().agent_idle_sleep_hours),
            "24h"
        );

        // The row sits between Terminal PTYs and Terminal idle close in both
        // directions.
        config.next_field();
        assert_eq!(config.field(), Field::TerminalIdleClose);
        config.previous_field();
        assert_eq!(config.field(), Field::AgentIdleSleep);
        config.previous_field();
        assert_eq!(config.field(), Field::TerminalLimit);
        config.next_field();
        assert_eq!(config.field(), Field::AgentIdleSleep);

        assert!(config.cycle_selected(true));
        assert_eq!(config.settings().agent_idle_sleep_hours.get(), 48);
        for _ in 0..5 {
            assert!(config.cycle_selected(false));
        }
        assert_eq!(
            super::agent_idle_sleep_name(config.settings().agent_idle_sleep_hours),
            "off"
        );
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.global.agent_idle_sleep_hours.get(), 0);

        let workspace =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(
            !render(24, 80, &workspace)
                .join("\n")
                .contains("Agent idle sleep")
        );
    }

    #[test]
    fn terminal_idle_close_cycles_through_off_and_is_saved_only_by_global_config() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::TerminalIdleClose);
        assert_eq!(config.settings().terminal_idle_close_hours.get(), 24);
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("Terminal idle close")
        );
        assert_eq!(
            super::terminal_idle_close_name(config.settings().terminal_idle_close_hours),
            "24h"
        );

        // The row sits between Agent idle sleep and Environment in both directions.
        config.next_field();
        assert_eq!(config.field(), Field::Environment);
        config.previous_field();
        assert_eq!(config.field(), Field::TerminalIdleClose);
        config.previous_field();
        assert_eq!(config.field(), Field::AgentIdleSleep);
        config.next_field();
        assert_eq!(config.field(), Field::TerminalIdleClose);

        assert!(config.cycle_selected(true));
        assert_eq!(config.settings().terminal_idle_close_hours.get(), 48);
        for _ in 0..5 {
            assert!(config.cycle_selected(false));
        }
        assert_eq!(
            super::terminal_idle_close_name(config.settings().terminal_idle_close_hours),
            "off"
        );
        // Closing shells is switched off without touching the Agent threshold.
        assert_eq!(config.settings().agent_idle_sleep_hours.get(), 24);
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.global.terminal_idle_close_hours.get(), 0);
        assert_eq!(port.global.agent_idle_sleep_hours.get(), 24);

        let workspace =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(
            !render(24, 80, &workspace)
                .join("\n")
                .contains("Terminal idle close")
        );
    }

    #[test]
    fn save_is_selectable_only_with_an_unsaved_change() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Save);
        assert_eq!(config.field(), Field::Save);
        assert!(!config.can_save());

        move_to_field(&mut config, Field::ModalSelectionMode);
        config.cycle_modal_selection_mode();
        config.cycle_modal_selection_mode();
        config.cycle_selected(true);
        assert_eq!(
            config.settings().modal_selection_mode,
            ModalSelectionMode::Prompt
        );
        move_to_field(&mut config, Field::Save);
        assert!(config.can_save());
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(config.notice(), None);
        assert!(!config.is_dirty());
        assert!(render(24, 80, &config).join("\n").contains("[ done ]"));
    }

    #[test]
    fn field_navigation_wraps_and_save_refuses_a_clean_draft() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        config.previous_field();
        assert_eq!(config.field(), Field::Save);
        assert!(!config.cycle_selected(true));
        assert!(!config.begin_save());

        config.previous_field();
        assert_eq!(config.field(), Field::PrAutoOpen);
        config.previous_field();
        assert_eq!(config.field(), Field::Memory);
        config.previous_field();
        assert_eq!(config.field(), Field::TeamTemplate);
        config.previous_field();
        assert_eq!(config.field(), Field::DefaultModel);
        config.previous_field();
        assert_eq!(config.field(), Field::Environment);
        config.previous_field();
        assert_eq!(config.field(), Field::TerminalIdleClose);
        config.previous_field();
        assert_eq!(config.field(), Field::AgentIdleSleep);
        config.previous_field();
        assert_eq!(config.field(), Field::TerminalLimit);
        config.previous_field();
        assert_eq!(config.field(), Field::ModalSelectionMode);
        config.previous_field();
        assert_eq!(config.field(), Field::Icons);
        config.previous_field();
        assert_eq!(config.field(), Field::Theme);
        for _ in 0..12 {
            config.next_field();
        }
        assert_eq!(config.field(), Field::Theme);
    }

    #[test]
    fn default_model_cycles_and_is_saved_with_the_global_settings() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::DefaultModel);
        assert_eq!(config.field(), Field::DefaultModel);
        // The row cycles through every installed provider and wraps.
        config.cycle_selected(true);
        assert_eq!(config.settings().default_model, DefaultModel::Agy);
        assert!(render(24, 80, &config).join("\n").contains("Antigravity"));
        config.cycle_selected(true);
        assert_eq!(config.settings().default_model, DefaultModel::Claude);
        assert!(render(24, 80, &config).join("\n").contains("Claude"));
        config.cycle_selected(true);
        assert_eq!(config.settings().default_model, DefaultModel::OpenAi);
        config.cycle_selected(true);
        assert_eq!(config.settings().default_model, DefaultModel::Agy);
        config.cycle_selected(true);
        assert_eq!(config.settings().default_model, DefaultModel::Claude);
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.global.default_model, DefaultModel::Claude);
    }

    #[test]
    fn agent_model_uses_only_the_available_cli() {
        let mut port = FakeSettingsPort {
            global: Settings {
                default_model: DefaultModel::OpenAi,
                ..Settings::default()
            },
            workspace: Settings {
                default_model: DefaultModel::Claude,
                ..Settings::default()
            },
            ..FakeSettingsPort::default()
        };
        let mut config = Config::load_with_available_models(
            &mut port,
            AvailableAgentModels::new([DefaultModel::Claude]),
        );

        assert_eq!(config.settings().default_model, DefaultModel::Claude);
        assert!(config.is_dirty());
        assert!(render(24, 80, &config).join("\n").contains("Claude"));
        config.cycle_default_model();
        assert_eq!(config.settings().default_model, DefaultModel::Claude);

        let mut open_ai_only = Config::load_with_available_models(
            &mut port,
            AvailableAgentModels::new([DefaultModel::OpenAi]),
        );
        assert_eq!(open_ai_only.settings().default_model, DefaultModel::OpenAi);
        open_ai_only.cycle_default_model();
        assert_eq!(open_ai_only.settings().default_model, DefaultModel::OpenAi);

        port.global.default_model = DefaultModel::Claude;
        let claude_saved = Config::load_with_available_models(
            &mut port,
            AvailableAgentModels::new([DefaultModel::Claude]),
        );
        assert_eq!(claude_saved.settings().default_model, DefaultModel::Claude);
        assert!(!claude_saved.is_dirty());
    }

    #[test]
    fn agent_model_is_dimmed_and_skipped_when_no_cli_is_available() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_with_available_models(&mut port, AvailableAgentModels::default());

        let frame = render(24, 80, &config).join("\n");
        assert!(frame.contains("Agent") && frame.contains("< none   >"));
        assert!(frame.contains("\u{1b}[2m"));
        config.cycle_default_model();
        assert_eq!(config.settings().default_model, DefaultModel::OpenAi);
        move_to_field(&mut config, Field::TeamTemplate);
        assert_eq!(config.field(), Field::TeamTemplate);
        config.next_field();
        assert_eq!(config.field(), Field::Memory);
        config.previous_field();
        assert_eq!(config.field(), Field::TeamTemplate);
        config.previous_field();
        assert_eq!(config.field(), Field::Environment);
    }

    #[test]
    fn workspace_default_branch_cycles_known_refs_and_is_saved() {
        let mut port = FakeSettingsPort::default();
        let branches = vec![
            BranchChoice {
                label: "local:main".to_owned(),
                refname: "refs/heads/main".to_owned(),
            },
            BranchChoice {
                label: "remote:origin/main".to_owned(),
                refname: "refs/remotes/origin/main".to_owned(),
            },
        ];
        let mut config = Config::load_workspace_with_available_models_and_branches(
            &mut port,
            AvailableAgentModels::all(),
            &branches,
        );
        config.next_field();
        config.next_field();
        assert_eq!(config.field(), Field::DefaultBranch);
        assert!(
            render(24, 80, &config)
                .join("\n")
                .contains("current checkout")
        );

        assert!(config.cycle_selected(true));
        assert_eq!(
            config.settings().default_branch.as_deref(),
            Some("refs/heads/main")
        );
        assert!(render(24, 80, &config).join("\n").contains("local:main"));
        assert!(config.cycle_selected(true));
        assert_eq!(
            config.settings().default_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert!(config.cycle_selected(true));
        assert_eq!(config.settings().default_branch, None);

        assert!(config.cycle_selected(false));
        for _ in 0..5 {
            config.next_field();
        }
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(
            port.workspace.default_branch.as_deref(),
            Some("refs/remotes/origin/main")
        );
    }

    #[test]
    fn memory_availability_toggles_and_is_saved() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        move_to_field(&mut config, Field::Memory);
        assert_eq!(config.field(), Field::Memory);
        assert!(config.settings().memory_enabled);
        assert!(config.cycle_selected(false));
        assert!(!config.settings().memory_enabled);
        let frame = render(24, 80, &config).join("\n");
        assert!(!frame.contains("Issue"));
        assert!(frame.contains("Memory") && frame.contains("off"));

        config.next_field();
        config.next_field();
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert!(!port.global.memory_enabled);
    }

    #[test]
    fn team_picker_renders_applies_cancels_and_saves_for_the_workspace() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        assert!(!config.open_team_picker());
        config.cycle_team_card(true);
        config.move_team_picker_vertical(true);
        move_to_field(&mut config, Field::TeamTemplate);
        assert_eq!(config.field(), Field::TeamTemplate);
        assert_eq!(config.settings().team_template, TeamTemplate::None);
        assert!(!config.cycle_selected(true));

        assert!(config.open_team_picker());
        assert!(config.is_selecting_team());
        let cards = strip_ansi(&render(24, 80, &config).join("\n"));
        assert!(cards.contains("Select a team"));
        assert!(cards.contains("Hierarchical"));
        assert!(cards.contains("Flat"));
        assert!(cards.contains("Pipeline"));
        assert!(cards.contains("♛ Director"));
        assert!(cards.contains("└ ◆ Manager"));
        assert!(cards.contains("  ├ ● Worker"));
        assert!(cards.contains("  └ ● Worker"));
        assert!(cards.contains("Ask the Director"));
        assert!(cards.contains("› [ Use no template ]"));
        assert!(cards.contains(TEAM_PICKER_FOOTER));
        let base = vec!["home background".to_owned(); 24];
        let overlay = strip_ansi(&render_over(24, 80, &base, &config).join("\n"));
        assert!(overlay.contains("Select a team"));
        config.apply_team_picker();
        assert_eq!(config.settings().team_template, TeamTemplate::None);
        config.apply_team_picker();

        assert!(config.open_team_picker());
        config.cycle_team_card(true);
        assert!(strip_ansi(&render(24, 80, &config).join("\n")).contains("Use no template"));
        config.move_team_picker_vertical(false);
        config.cycle_team_card(true);
        config.cycle_team_card(true);
        config.cycle_team_card(true);
        config.cycle_team_card(false);
        config.cycle_team_card(false);
        config.cycle_team_card(false);
        config.cycle_team_card(true);
        config.apply_team_picker();
        assert!(!config.is_selecting_team());
        assert_eq!(config.settings().team_template, TeamTemplate::Flat);

        assert!(config.open_team_picker());
        let selected_card = strip_ansi(&render(24, 80, &config).join("\n"));
        assert!(selected_card.contains("› Flat"));
        config.move_team_picker_vertical(true);
        config.cycle_team_card(true);
        config.cycle_team_card(false);
        let none = strip_ansi(&render(24, 80, &config).join("\n"));
        assert!(none.contains("› [ Use no template ]"));
        config.move_team_picker_vertical(false);
        let restored_card = strip_ansi(&render(24, 80, &config).join("\n"));
        assert!(restored_card.contains("› Flat"));
        config.cancel_team_picker();
        assert_eq!(config.settings().team_template, TeamTemplate::Flat);

        assert!(config.open_team_picker());
        config.cycle_team_card(false);
        let narrow = strip_ansi(&render(18, 48, &config).join("\n"));
        assert!(narrow.contains("hierarchical"));
        assert!(narrow.contains("Director → Manager"));
        assert!(narrow.contains(TEAM_PICKER_COMPACT_FOOTER));
        assert!(!narrow.contains(TEAM_PICKER_FOOTER));
        config.cancel_team_picker();

        assert_eq!(team_template_name(TeamTemplate::Flat), "flat");
        assert_eq!(team_template_name(TeamTemplate::Pipeline), "pipeline");
        config.next_field();
        config.next_field();
        assert_eq!(config.field(), Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.workspace.team_template, TeamTemplate::Flat);

        for (template, marker) in [
            (TeamTemplate::Hierarchical, "› Hierarchical"),
            (TeamTemplate::Pipeline, "› Pipeline"),
        ] {
            port.workspace.team_template = template;
            let mut restored = Config::load_workspace_with_available_models(
                &mut port,
                AvailableAgentModels::all(),
            );
            move_to_field(&mut restored, Field::TeamTemplate);
            assert!(restored.open_team_picker());
            assert!(strip_ansi(&render(24, 80, &restored).join("\n")).contains(marker));
        }
    }

    #[test]
    fn reviewed_team_picker_shows_optional_roles_and_saves_only_on_apply() {
        let mut port = FakeSettingsPort::default();
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        move_to_field(&mut config, Field::TeamTemplate);
        config.set_viewport_width(80);
        assert!(config.open_team_picker());
        config.move_team_picker_vertical(false);
        config.cycle_team_card(false);
        let frame = render(24, 80, &config);
        assert!(frame.iter().all(|line| display_width(line) <= 80));
        let cards = strip_ansi(&frame.join("\n"));
        assert!(cards.contains("› Reviewed"));
        assert!(cards.contains("optional review"));
        assert!(cards.contains("  ├ ● Workers"));
        assert!(cards.contains("  └ ◇ Reviewer"));
        assert!(cards.contains("AI chooses roles and when to seek review"));
        config.cycle_team_card(true);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Hierarchical
        );
        config.cycle_team_card(false);
        config.cancel_team_picker();
        assert_eq!(config.settings().team_template, TeamTemplate::None);

        config.set_viewport_width(48);
        assert!(config.open_team_picker());
        config.move_team_picker_vertical(false);
        let narrow = strip_ansi(&render(18, 48, &config).join("\n"));
        assert!(narrow.contains("› reviewed"));
        assert!(narrow.contains("e.g. Workers + Reviewer"));
        assert!(narrow.contains("AI chooses roles and when to seek review"));
        config.apply_team_picker();
        assert_eq!(config.settings().team_template, TeamTemplate::Reviewed);
        assert_eq!(port.workspace.team_template, TeamTemplate::None);
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(port.workspace.team_template, TeamTemplate::Reviewed);

        let mut restored =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        move_to_field(&mut restored, Field::TeamTemplate);
        assert!(restored.open_team_picker());
        assert_eq!(
            restored.team_picker.unwrap().selected(),
            TeamTemplate::Reviewed
        );
    }

    /// Drive the Save row to the dirty state used by the phase tests.
    fn dirty_on_save_row(port: &mut FakeSettingsPort) -> Config {
        let mut config = Config::load(port);
        config.cycle_theme(true);
        move_to_field(&mut config, Field::Save);
        assert_eq!(config.field(), Field::Save);
        assert!(config.can_save());
        config
    }

    #[test]
    fn save_moves_from_an_animated_wave_to_done() {
        let mut port = FakeSettingsPort::default();
        let mut config = dirty_on_save_row(&mut port);
        let action_column = |frame: Vec<String>, label: &str| {
            let row = frame
                .iter()
                .map(|line| strip_ansi(line))
                .find(|line| line.contains(label))
                .unwrap();
            display_width(&row[..row.find('[').unwrap()])
        };
        let idle_column = action_column(render(24, 80, &config), "[ Save ]");

        // begin_save enters the loading phase and clears any earlier notice.
        assert!(config.begin_save());
        assert!(config.is_dirty());
        assert_eq!(config.notice(), None);
        let first_wave = render(24, 80, &config);
        let first_plain = first_wave
            .iter()
            .map(|line| strip_ansi(line))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(first_plain.contains("[ Save ]"));
        assert_eq!(action_column(first_wave.clone(), "[ Save ]"), idle_column);
        config.advance_save_animation();
        let next_wave = render(24, 80, &config);
        assert_ne!(first_wave, next_wave);
        assert_eq!(action_column(next_wave, "[ Save ]"), idle_column);

        // commit_save persists, settles to Done, and stops being dirty.
        assert!(config.commit_save(&mut port));
        assert_eq!(config.notice(), None);
        assert!(!config.is_dirty());
        let done = render(24, 80, &config);
        assert_eq!(action_column(done, "[ done ]"), idle_column);
        assert_eq!(port.global.theme, Theme::Dark);
    }

    #[test]
    fn begin_save_is_a_no_op_while_saving_so_a_double_press_saves_once() {
        let mut port = CountingSettingsPort::default();
        let mut config = {
            let mut base = Config::load(&mut port);
            base.cycle_theme(true);
            move_to_field(&mut base, Field::Save);
            base
        };
        assert_eq!(config.field(), Field::Save);

        assert!(config.begin_save());
        // A second Enter while Saving is rejected — no re-trigger, no re-write.
        assert!(!config.begin_save());
        assert!(config.commit_save(&mut port));
        // A press after the save settled cannot re-save the clean draft.
        assert!(!config.begin_save());

        assert_eq!(port.saves, 1);
    }

    #[test]
    fn failed_save_stays_idle_and_dirty_for_retry() {
        let mut port = FakeSettingsPort {
            fail_save: true,
            ..FakeSettingsPort::default()
        };
        let mut config = dirty_on_save_row(&mut port);

        assert!(config.begin_save());
        assert!(!config.commit_save(&mut port));
        assert!(config.is_dirty());
        assert_eq!(config.notice(), Some("Save failed: disk unavailable"));
        // Back in Idle, the button reads Save so the user can retry.
        assert!(render(24, 80, &config).join("\n").contains("[ Save ]"));

        port.fail_save = false;
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert!(!config.is_dirty());
        assert!(render(24, 80, &config).join("\n").contains("[ done ]"));
    }

    #[test]
    fn reset_save_clears_the_confirmation_for_the_next_visit() {
        let mut port = FakeSettingsPort::default();
        let mut config = dirty_on_save_row(&mut port);
        assert!(config.begin_save());
        assert!(config.commit_save(&mut port));
        assert_eq!(config.notice(), None);

        config.reset_save();
        assert_eq!(config.notice(), None);
        assert!(render(24, 80, &config).join("\n").contains("[ Save ]"));
    }

    #[test]
    fn commit_save_without_a_dirty_draft_is_a_no_op() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        assert!(!config.commit_save(&mut port));
        assert_eq!(config.notice(), None);
    }

    #[test]
    fn workspace_config_modal_keeps_footer_visible_when_notice_is_present() {
        let mut port = FakeSettingsPort {
            fail_save: true,
            ..FakeSettingsPort::default()
        };
        let mut config =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        config.cycle_default_model();
        move_to_field(&mut config, Field::Save);
        assert!(config.begin_save());
        assert!(!config.commit_save(&mut port));
        assert_eq!(config.notice(), Some("Save failed: disk unavailable"));

        let base = vec![" ".repeat(80); 32];
        let rendered = render_over(32, 80, &base, &config).join("\n");
        assert!(rendered.contains("Save failed: disk unavailable"));
        assert!(rendered.contains("Esc: back"));
    }

    #[test]
    fn compact_team_picker_navigates_stacked_rows_vertically() {
        let mut port = FakeSettingsPort::default();
        let mut config = Config::load(&mut port);
        config.set_viewport_width(60);
        config.move_team_picker_vertical(true);
        move_to_field(&mut config, Field::TeamTemplate);
        assert!(config.open_team_picker());
        assert_eq!(config.team_picker.unwrap().selected(), TeamTemplate::None);

        // Down steps sequentially through all four templates and then None.
        config.move_team_picker_vertical(true);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Hierarchical
        );
        config.move_team_picker_vertical(true);
        assert_eq!(config.team_picker.unwrap().selected(), TeamTemplate::Flat);
        config.move_team_picker_vertical(true);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Pipeline
        );
        config.move_team_picker_vertical(true);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Reviewed
        );
        config.move_team_picker_vertical(true);
        assert!(config.team_picker.unwrap().none_focused);
        config.move_team_picker_vertical(true);
        assert!(!config.team_picker.unwrap().none_focused);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Hierarchical
        );

        // Up steps backward through the same rows.
        config.move_team_picker_vertical(false);
        assert!(config.team_picker.unwrap().none_focused);
        config.move_team_picker_vertical(false);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Reviewed
        );
        config.move_team_picker_vertical(false);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Pipeline
        );
        config.move_team_picker_vertical(false);
        assert_eq!(config.team_picker.unwrap().selected(), TeamTemplate::Flat);
        config.move_team_picker_vertical(false);
        assert_eq!(
            config.team_picker.unwrap().selected(),
            TeamTemplate::Hierarchical
        );

        let frame = render(20, 60, &config).join("\n");
        assert!(frame.contains(TEAM_PICKER_COMPACT_FOOTER));
        assert_ne!(TEAM_PICKER_COMPACT_FOOTER, TEAM_PICKER_FOOTER);
    }

    #[test]
    fn short_height_config_and_source_modals_keep_save_and_footer_visible() {
        let mut port = FakeSettingsPort {
            fail_save: true,
            ..FakeSettingsPort::default()
        };
        let mut ws =
            Config::load_workspace_with_available_models(&mut port, AvailableAgentModels::all());
        let short_ws = render_over(11, 80, &vec![" ".repeat(80); 11], &ws).join("\n");
        assert!(short_ws.contains("[ Save ]"));
        assert!(short_ws.contains("Esc: back"));

        let mut global = Config::load(&mut port);
        global.cycle_theme(true);
        move_to_field(&mut global, Field::Save);
        assert!(global.begin_save());
        assert!(!global.commit_save(&mut port));
        let short_global = render_over(12, 80, &vec![" ".repeat(80); 12], &global).join("\n");
        assert!(short_global.contains("[ Save ]"));
        assert!(short_global.contains("Save failed: disk unavailable"));
        assert!(short_global.contains("Esc: back"));

        // Short-height environment source modal (12 rows, compact=true) with and without error.
        let env_editor = EnvironmentSourceEditor::new("A=1\nB=2\nC=3\nD=4\nE=5");
        ws.environment_editor = Some(env_editor);
        let short_env_clean = render_over(12, 80, &vec![" ".repeat(80); 12], &ws).join("\n");
        assert!(short_env_clean.contains("[ Save ]"));
        assert!(short_env_clean.contains("Ctrl-S: save"));
        ws.environment_error = Some("invalid syntax".to_owned());
        let short_env_err = render_over(12, 80, &vec![" ".repeat(80); 12], &ws).join("\n");
        assert!(short_env_err.contains("invalid syntax"));
        assert!(short_env_err.contains("[ Save ]"));
        assert!(short_env_err.contains("Ctrl-S: save"));
    }
}
