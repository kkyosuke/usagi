//! Session setup editor input and persistence orchestration.

use usagi_core::usecase::settings::SettingsPort;

use crate::presentation::views::config::Config;
use crate::usecase::application::{Key, Terminal};

use super::flow_steps::save_environment_responsive;
use super::{ConfigStep, run_workspace_loading};

pub(super) fn save_setup_commands_responsive(
    term: &mut dyn Terminal,
    form: &mut Config,
    settings: &mut dyn SettingsPort,
) -> bool {
    let Some(commands) = form.setup_commands_save_request() else {
        return false;
    };
    let result = if settings.background_operations() {
        run_workspace_loading(term, "Saving session setup…", false, || {
            settings.save_workspace_setup_commands(&commands)
        })
    } else {
        settings.save_workspace_setup_commands(&commands)
    };
    form.finish_setup_commands_save(commands, result)
}

pub(super) fn save_cache_cleanup_responsive(
    term: &mut dyn Terminal,
    form: &mut Config,
    settings: &mut dyn SettingsPort,
) -> bool {
    let Some(policy) = form.cache_cleanup_save_request() else {
        return false;
    };
    let result = if settings.background_operations() {
        run_workspace_loading(term, "Saving cache cleanup…", false, || {
            settings.save_workspace_cache_cleanup(&policy)
        })
    } else {
        settings.save_workspace_cache_cleanup(&policy)
    };
    form.finish_cache_cleanup_save(policy, result)
}

pub(super) fn save_config_source_responsive(
    term: &mut dyn Terminal,
    form: &mut Config,
    settings: &mut dyn SettingsPort,
) -> bool {
    if form.is_editing_setup_commands() {
        save_setup_commands_responsive(term, form, settings)
    } else if form.is_editing_cache_cleanup() {
        save_cache_cleanup_responsive(term, form, settings)
    } else {
        save_environment_responsive(term, form, settings)
    }
}

pub(super) fn step_setup_commands_editor(
    config: &mut Config,
    key: Key,
    settings: &mut dyn SettingsPort,
) -> ConfigStep {
    match key {
        Key::Management {
            action: crate::usecase::application::controller::AppKey::SaveRoles,
            ..
        }
        | Key::Char('\u{13}') => {
            if settings.background_operations() {
                return ConfigStep::SaveSource;
            }
            config.save_setup_commands(settings);
        }
        Key::Enter if config.is_setup_commands_save_focused() => {
            if settings.background_operations() {
                return ConfigStep::SaveSource;
            }
            config.save_setup_commands(settings);
        }
        Key::Escape => {
            if config.is_setup_commands_dirty() {
                config.open_close_confirm();
            } else {
                config.cancel_setup_commands();
            }
        }
        _ => config.edit_setup_commands(key),
    }
    ConfigStep::Stay
}

pub(super) fn step_cache_cleanup_editor(
    config: &mut Config,
    key: Key,
    settings: &mut dyn SettingsPort,
) -> ConfigStep {
    match key {
        Key::Management {
            action: crate::usecase::application::controller::AppKey::SaveRoles,
            ..
        }
        | Key::Char('\u{13}') => {
            if settings.background_operations() {
                return ConfigStep::SaveSource;
            }
            config.save_cache_cleanup(settings);
        }
        Key::Enter if config.is_cache_cleanup_save_focused() => {
            if settings.background_operations() {
                return ConfigStep::SaveSource;
            }
            config.save_cache_cleanup(settings);
        }
        Key::Escape => {
            if config.is_cache_cleanup_dirty() {
                config.open_close_confirm();
            } else {
                config.cancel_cache_cleanup();
            }
        }
        _ => config.edit_cache_cleanup(key),
    }
    ConfigStep::Stay
}
