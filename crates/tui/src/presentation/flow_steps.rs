//! Welcome / New / Open / Config の起動フロー各 step。

use std::io;

use crate::presentation::views::config;
#[cfg(test)]
use crate::usecase::application::controller::{SafeError, SafeMessage};

#[cfg(test)]
use super::{AppEvent, BackendEvent, Completions, Notice};
use super::{
    AppKey, Config, ConfigStep, Field, Key, MenuAction, New, NewStep, Open, OpenStep, SettingsPort,
    Terminal, Welcome, WorkspaceConfigStep, play_config_save_wave, run_workspace_loading,
    run_workspace_loading_with, step_setup_commands_editor,
};

#[cfg(test)]
pub(super) fn unavailable_completion(completions: &Completions, message: &str) {
    completions.emit(AppEvent::Backend(BackendEvent::Notice(Notice::new(
        message,
    ))));
}

/// welcome 画面のキー処理結果。
pub(super) enum WelcomeStep {
    Stay,
    Quit,
    OpenList,
    /// Recent の単体 workspace を開く。
    Resume,
    /// New（新規 workspace 作成フォーム）へ進む。
    NewForm,
    /// Config（設定画面）へ進む。
    ConfigScreen,
}

pub(super) fn save_config_responsive(
    term: &mut dyn Terminal,
    form: &mut Config,
    settings: &mut dyn SettingsPort,
    base: Option<&[String]>,
) -> io::Result<bool> {
    if !settings.background_operations() {
        play_config_save_wave(term, form, base)?;
        return Ok(form.commit_save(settings));
    }
    let Some((scope, draft)) = form.save_request() else {
        return Ok(false);
    };
    let result = if let Some(base) = base {
        run_config_save_loading(term, form, base, || settings.save(scope, &draft))
    } else {
        run_workspace_loading(term, "Saving settings…", false, || {
            settings.save(scope, &draft)
        })
    };
    Ok(form.finish_save(draft, result))
}

/// Persist a workspace Config draft without replacing its Home-owned modal.
///
/// The generic workspace loading surface clears the complete frame. Using it
/// here made Config disappear during the write, then reappear for `done` before
/// closing. Keep painting the pending Config form over the same Home snapshot
/// so one modal remains visible throughout the save lifecycle.
pub(super) fn run_config_save_loading<T: Send>(
    term: &mut dyn Terminal,
    form: &mut Config,
    base: &[String],
    operation: impl FnOnce() -> io::Result<T> + Send,
) -> io::Result<T> {
    run_workspace_loading_with(
        term,
        "Saving settings…",
        false,
        false,
        operation,
        |height, width, _frame, _status, _show_progress| {
            let lines = config::render_over(height, width, base, form);
            form.advance_save_animation();
            lines
        },
    )
}

pub(super) fn save_environment_responsive(
    term: &mut dyn Terminal,
    form: &mut Config,
    settings: &mut dyn SettingsPort,
) -> bool {
    let Some((scope, bindings)) = form.environment_save_request() else {
        return false;
    };
    let result = if settings.background_operations() {
        run_workspace_loading(term, "Saving environment…", false, || {
            settings.save_environment(scope, &bindings)
        })
    } else {
        settings.save_environment(scope, &bindings)
    };
    form.finish_environment_save(bindings, result)
}

#[cfg(test)]
pub(super) fn unavailable_environment_error() -> SafeError {
    SafeError {
        message: SafeMessage::new("Environment is unavailable."),
        error_id: "environment-unavailable".to_owned(),
    }
}

/// welcome のメニュー操作を画面遷移へ写す。
pub(super) fn welcome_action(action: MenuAction) -> WelcomeStep {
    match action {
        MenuAction::Quit => WelcomeStep::Quit,
        MenuAction::Open => WelcomeStep::OpenList,
        MenuAction::Resume => WelcomeStep::Resume,
        MenuAction::New => WelcomeStep::NewForm,
        MenuAction::Config => WelcomeStep::ConfigScreen,
    }
}

fn step_config_close_confirm(
    config: &mut Config,
    choice: crate::usecase::application::controller::NoteCloseChoice,
    key: &Key,
    settings: &mut dyn SettingsPort,
) -> ConfigStep {
    use crate::usecase::application::controller::NoteCloseChoice;
    match key {
        Key::Left | Key::BackTab => {
            config.shift_close_confirm(false);
            ConfigStep::Stay
        }
        Key::Right | Key::Tab => {
            config.shift_close_confirm(true);
            ConfigStep::Stay
        }
        Key::Escape | Key::Char('k' | 'K') => {
            config.dismiss_close_confirm();
            ConfigStep::Stay
        }
        Key::Char('d' | 'D') => discard_config_draft(config),
        Key::Char('s' | 'S') => save_config_draft(config, settings),
        Key::Enter => match choice {
            NoteCloseChoice::Save => save_config_draft(config, settings),
            NoteCloseChoice::Discard => discard_config_draft(config),
            NoteCloseChoice::KeepEditing => {
                config.dismiss_close_confirm();
                ConfigStep::Stay
            }
        },
        Key::Quit | Key::CtrlQ => ConfigStep::Quit,
        _ => ConfigStep::Stay,
    }
}

fn discard_config_draft(config: &mut Config) -> ConfigStep {
    if config.is_editing_environment() {
        config.cancel_environment();
        ConfigStep::Stay
    } else if config.is_editing_setup_commands() {
        config.cancel_setup_commands();
        ConfigStep::Stay
    } else if config.is_editing_cache_cleanup() {
        config.cancel_cache_cleanup();
        ConfigStep::Stay
    } else {
        config.dismiss_close_confirm();
        ConfigStep::Back
    }
}

fn save_config_draft(config: &mut Config, settings: &mut dyn SettingsPort) -> ConfigStep {
    config.dismiss_close_confirm();
    if config.is_editing_environment() {
        if settings.background_operations() {
            return ConfigStep::SaveSource;
        }
        config.save_environment(settings);
        ConfigStep::Stay
    } else if config.is_editing_setup_commands() {
        if settings.background_operations() {
            return ConfigStep::SaveSource;
        }
        config.save_setup_commands(settings);
        ConfigStep::Stay
    } else if config.is_editing_cache_cleanup() {
        if settings.background_operations() {
            return ConfigStep::SaveSource;
        }
        config.save_cache_cleanup(settings);
        ConfigStep::Stay
    } else if config.begin_save_dirty() {
        ConfigStep::Save
    } else {
        ConfigStep::Stay
    }
}

/// Config 画面のキー処理。Save は dirty な Save 行でのみ有効で、Enter は save フローを
/// 開始（loading）する。保存中の再入力は `begin_save` が弾く。
pub(super) fn step_config(
    config: &mut Config,
    key: Key,
    settings: &mut dyn SettingsPort,
) -> ConfigStep {
    if let Some(choice) = config.close_confirm() {
        return step_config_close_confirm(config, choice, &key, settings);
    }
    if config.is_selecting_team() {
        match key {
            Key::Left | Key::Char('h') => config.cycle_team_card(false),
            Key::Right | Key::Char('l') => config.cycle_team_card(true),
            Key::Up | Key::Char('k') => config.move_team_picker_vertical(false),
            Key::Down | Key::Char('j') => config.move_team_picker_vertical(true),
            Key::Enter => config.apply_team_picker(),
            Key::Escape => config.cancel_team_picker(),
            _ => {}
        }
        return ConfigStep::Stay;
    }
    if config.is_editing_environment() {
        match key {
            Key::Management {
                action: AppKey::SaveRoles,
                ..
            }
            | Key::Char('\u{13}') => {
                if settings.background_operations() {
                    return ConfigStep::SaveSource;
                }
                config.save_environment(settings);
            }
            Key::Enter if config.is_environment_save_focused() => {
                if settings.background_operations() {
                    return ConfigStep::SaveSource;
                }
                config.save_environment(settings);
            }
            Key::Escape => {
                if config.is_environment_dirty() {
                    config.open_close_confirm();
                } else {
                    config.cancel_environment();
                }
            }
            _ => config.edit_environment(key),
        }
        return ConfigStep::Stay;
    }
    if config.is_editing_setup_commands() {
        return step_setup_commands_editor(config, key, settings);
    }
    if config.is_editing_cache_cleanup() {
        return super::config_setup::step_cache_cleanup_editor(config, key, settings);
    }
    match key {
        Key::Up | Key::Char('k') => {
            config.previous_field();
            ConfigStep::Stay
        }
        Key::Down | Key::Char('j') => {
            config.next_field();
            ConfigStep::Stay
        }
        Key::Left | Key::Char('h') => {
            config.cycle_selected(false);
            ConfigStep::Stay
        }
        Key::Right | Key::Char('l') => {
            config.cycle_selected(true);
            ConfigStep::Stay
        }
        // Enter begins the save flow (loading). `begin_save` is a no-op unless a
        // dirty Save row is focused with no save already in flight, so a rapid
        // second Enter cannot start a second save.
        Key::Enter if config.open_environment(settings) => ConfigStep::Stay,
        Key::Enter if config.open_setup_commands(settings) => ConfigStep::Stay,
        Key::Enter if config.open_cache_cleanup(settings) => ConfigStep::Stay,
        Key::Enter if config.open_team_picker() => ConfigStep::Stay,
        Key::Enter if config.begin_save() => ConfigStep::Save,
        Key::Escape => {
            if config.is_dirty() {
                config.open_close_confirm();
                ConfigStep::Stay
            } else {
                ConfigStep::Back
            }
        }
        Key::Quit | Key::CtrlQ => ConfigStep::Quit,
        _ => ConfigStep::Stay,
    }
}

/// Workspace Config is an overlay owned by Home, so global quit chords must not
/// escape to the enclosing workspace loop while it has input focus. The full
/// screen Config keeps its existing quit contract through [`step_config`].
pub(super) fn step_workspace_config(
    config: &mut Config,
    key: Key,
    settings: &mut dyn SettingsPort,
) -> WorkspaceConfigStep {
    match step_config(config, key, settings) {
        ConfigStep::Stay | ConfigStep::Quit => WorkspaceConfigStep::Stay,
        ConfigStep::Back => WorkspaceConfigStep::Back,
        ConfigStep::Save => WorkspaceConfigStep::Save,
        ConfigStep::SaveSource => WorkspaceConfigStep::SaveSource,
    }
}

// 呼び手が所有権を手放す前提の API で、参照にすると呼び手側で clone が要る。
#[allow(clippy::needless_pass_by_value)]
/// welcome 画面のキー処理。最上位画面なので Esc も終了として扱う。
pub(super) fn step_welcome(welcome: &mut Welcome, key: Key) -> WelcomeStep {
    match key {
        Key::Up | Key::Char('k') => {
            welcome.select_prev();
            WelcomeStep::Stay
        }
        Key::Down | Key::Char('j') => {
            welcome.select_next();
            WelcomeStep::Stay
        }
        Key::Left | Key::Char('h') => {
            welcome.select_utility_horizontal(false);
            WelcomeStep::Stay
        }
        Key::Right | Key::Char('l') => {
            welcome.select_utility_horizontal(true);
            WelcomeStep::Stay
        }
        Key::Escape | Key::Quit | Key::CtrlQ => WelcomeStep::Quit,
        Key::Enter => welcome_action(welcome.selected_action()),
        Key::Char(ch) => welcome
            .action_for(ch)
            .map_or(WelcomeStep::Stay, welcome_action),
        Key::PageUp
        | Key::PageDown
        | Key::Home
        | Key::End
        | Key::Delete
        | Key::LineStart
        | Key::LineEnd
        | Key::SelectLeft
        | Key::SelectRight
        | Key::SelectHome
        | Key::SelectEnd
        | Key::Backspace
        | Key::Tab
        | Key::BackTab
        | Key::CtrlD
        | Key::CtrlX
        | Key::Help
        | Key::Live(_)
        | Key::Click { .. }
        | Key::Pointer(_)
        | Key::Passthrough(_)
        | Key::Management { .. }
        | Key::Paste(_)
        | Key::TerminalCopy { .. }
        | Key::Resize
        | Key::Other => WelcomeStep::Stay,
    }
}

fn step_new_close_confirm(
    form: &mut New,
    choice: crate::usecase::application::controller::NoteCloseChoice,
    key: &Key,
) -> NewStep {
    use crate::usecase::application::controller::NoteCloseChoice;
    match key {
        Key::Left | Key::BackTab => {
            form.shift_close_confirm(false);
            NewStep::Stay
        }
        Key::Right | Key::Tab => {
            form.shift_close_confirm(true);
            NewStep::Stay
        }
        Key::Escape | Key::Char('k' | 'K') => {
            form.dismiss_close_confirm();
            NewStep::Stay
        }
        Key::Char('d' | 'D') => {
            form.dismiss_close_confirm();
            NewStep::Back
        }
        Key::Char('s' | 'S') => submit_new_from_confirm(form),
        Key::Enter => match choice {
            NoteCloseChoice::Save => submit_new_from_confirm(form),
            NoteCloseChoice::Discard => {
                form.dismiss_close_confirm();
                NewStep::Back
            }
            NoteCloseChoice::KeepEditing => {
                form.dismiss_close_confirm();
                NewStep::Stay
            }
        },
        Key::Quit | Key::CtrlQ => NewStep::Quit,
        _ => NewStep::Stay,
    }
}

fn submit_new_from_confirm(form: &mut New) -> NewStep {
    form.dismiss_close_confirm();
    match form.to_request() {
        Ok(request) => NewStep::Create(request),
        Err(error) => {
            form.set_notice(Some(error.message().to_owned()));
            NewStep::Stay
        }
    }
}

fn step_new_creating(form: &mut New, key: &Key) -> NewStep {
    match key {
        Key::Escape => NewStep::Back,
        Key::Quit | Key::CtrlQ => NewStep::Quit,
        Key::Other | Key::Resize => {
            form.advance_create_animation();
            NewStep::Stay
        }
        _ => NewStep::Stay,
    }
}

/// New 画面のキー処理（純粋）。矢印キーでフィールドを移り、←→ でモード切替（モード選択時）または
/// キャレット移動、文字入力・Backspace で編集、Esc で welcome へ戻り、`Ctrl-C` で終了する。
/// フォームの確定（作成）は作成処理が入るまで留まる。
pub(super) fn step_new(form: &mut New, key: Key) -> NewStep {
    if form.is_creating() {
        return step_new_creating(form, &key);
    }
    if let Some(choice) = form.close_confirm() {
        return step_new_close_confirm(form, choice, &key);
    }
    match key {
        Key::Up | Key::BackTab => {
            form.focus_prev();
            NewStep::Stay
        }
        Key::Down => {
            form.focus_next();
            NewStep::Stay
        }
        Key::Left => {
            step_new_horizontal(form, false);
            NewStep::Stay
        }
        Key::Right => {
            step_new_horizontal(form, true);
            NewStep::Stay
        }
        // Home/End と emacs 行頭/行末（Ctrl-A/Ctrl-E）はフォーカス中フィールドの
        // キャレット移動。テキスト入力にフォーカスがあるので new-session ではなく caret。
        Key::Home | Key::LineStart => {
            form.cursor_home();
            NewStep::Stay
        }
        Key::End | Key::LineEnd => {
            form.cursor_end();
            NewStep::Stay
        }
        Key::SelectLeft => {
            form.select_left();
            NewStep::Stay
        }
        Key::SelectRight => {
            form.select_right();
            NewStep::Stay
        }
        Key::SelectHome => {
            form.select_home();
            NewStep::Stay
        }
        Key::SelectEnd => {
            form.select_end();
            NewStep::Stay
        }
        Key::Backspace => {
            form.backspace();
            NewStep::Stay
        }
        Key::Delete => {
            form.delete_forward();
            NewStep::Stay
        }
        Key::Char(ch) => {
            form.insert_char(ch);
            NewStep::Stay
        }
        // A bracketed paste inserts its text into the focused field verbatim, so
        // a repository URL or path pastes as one block.
        Key::Paste(text) => {
            for ch in text.chars() {
                form.insert_char(ch);
            }
            NewStep::Stay
        }
        Key::Escape => {
            if form.is_dirty() {
                form.open_close_confirm();
                NewStep::Stay
            } else {
                NewStep::Back
            }
        }
        Key::Quit | Key::CtrlQ => NewStep::Quit,
        Key::Tab => form
            .begin_directory_completion()
            .map_or(NewStep::Stay, NewStep::CompleteDirectory),
        // Enter は入力を検証して作成へ進む。必須項目が欠けていれば安全なメッセージを
        // notice に出し、同画面に留まって draft を保つ。
        Key::Enter => submit_new_from_confirm(form),
        Key::CtrlD
        | Key::CtrlX
        | Key::Help
        | Key::PageUp
        | Key::PageDown
        | Key::Live(_)
        | Key::Click { .. }
        | Key::Pointer(_)
        | Key::Passthrough(_)
        | Key::Management { .. }
        | Key::TerminalCopy { .. }
        | Key::Resize
        | Key::Other => NewStep::Stay,
    }
}

/// 作成失敗の io error を、New フォームの 1 行 notice slot に収まる安全なメッセージへ縮める。
/// git の stderr は複数行になりうるので先頭行だけを取り、長すぎる場合は切り詰める。
pub(super) fn new_project_notice(error: &io::Error) -> String {
    const MAX: usize = 72;
    let message = error.to_string();
    let first = message.lines().next().unwrap_or("").trim();
    let detail = if first.is_empty() {
        "could not create the project"
    } else {
        first
    };
    if detail.chars().count() > MAX {
        let truncated: String = detail.chars().take(MAX - 1).collect();
        format!("{truncated}…")
    } else {
        detail.to_owned()
    }
}

/// New 画面の ←→ 操作。モード選択にフォーカスがあるときはモードを切り替え、テキスト欄では
/// キャレットを左右へ動かす（`right` が右方向）。
pub(super) fn step_new_horizontal(form: &mut New, right: bool) {
    if form.focus() == Field::Mode {
        form.toggle_mode();
    } else if right {
        form.cursor_right();
    } else {
        form.cursor_left();
    }
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
/// Open 画面のキー処理。Enter で選択 path を確定し、Esc で welcome へ戻る。
pub(super) fn step_open(open: &mut Open, key: Key) -> OpenStep {
    if open.unregistering_path().is_some() {
        return match key {
            Key::Left | Key::Right | Key::Tab | Key::BackTab => {
                open.toggle_unregister_choice();
                OpenStep::Stay
            }
            Key::Char('y' | 'Y') => open
                .accept_unregister()
                .map_or(OpenStep::Stay, OpenStep::ConfirmUnregister),
            Key::Enter => open
                .confirm_unregister()
                .map_or(OpenStep::Stay, OpenStep::ConfirmUnregister),
            Key::Char('n' | 'N') | Key::Escape => {
                open.cancel_unregister();
                OpenStep::Stay
            }
            Key::Quit | Key::CtrlQ => OpenStep::Quit,
            _ => OpenStep::Stay,
        };
    }
    if open.cleanup_confirming() {
        return match key {
            Key::Left | Key::Right | Key::Tab | Key::BackTab => {
                open.toggle_cleanup_choice();
                OpenStep::Stay
            }
            Key::Char('y' | 'Y') => OpenStep::ConfirmCleanup,
            Key::Enter => {
                if open.confirm_cleanup() {
                    OpenStep::ConfirmCleanup
                } else {
                    OpenStep::Stay
                }
            }
            Key::Char('n' | 'N') | Key::Escape => {
                open.cancel_cleanup();
                OpenStep::Stay
            }
            Key::Quit | Key::CtrlQ => OpenStep::Quit,
            _ => OpenStep::Stay,
        };
    }
    match key {
        Key::Up => {
            open.select_prev();
            OpenStep::Stay
        }
        Key::Down => {
            open.select_next();
            OpenStep::Stay
        }
        Key::Backspace => {
            open.pop_filter();
            OpenStep::Stay
        }
        Key::Left => {
            open.filter_left();
            OpenStep::Stay
        }
        Key::Right => {
            open.filter_right();
            OpenStep::Stay
        }
        Key::Home | Key::LineStart => {
            open.filter_home();
            OpenStep::Stay
        }
        Key::End | Key::LineEnd => {
            open.filter_end();
            OpenStep::Stay
        }
        Key::Delete => {
            open.filter_delete_forward();
            OpenStep::Stay
        }
        Key::SelectLeft => {
            open.filter_select_left();
            OpenStep::Stay
        }
        Key::SelectRight => {
            open.filter_select_right();
            OpenStep::Stay
        }
        Key::SelectHome => {
            open.filter_select_home();
            OpenStep::Stay
        }
        Key::SelectEnd => {
            open.filter_select_end();
            OpenStep::Stay
        }
        Key::Escape => OpenStep::Back,
        Key::Quit | Key::CtrlQ => OpenStep::Quit,
        Key::Enter => {
            if let Some(path) = open.selected_missing() {
                return OpenStep::RemoveMissing(path.to_owned());
            }
            let paths = open.chosen_paths();
            if paths.is_empty() {
                OpenStep::Stay
            } else {
                OpenStep::Choose(paths)
            }
        }
        Key::Tab | Key::BackTab => {
            open.cycle_view();
            OpenStep::Stay
        }
        Key::Char(' ') if open.view() == super::views::open::OpenView::Projects => {
            open.toggle_unite_member();
            OpenStep::Stay
        }
        Key::Char('C')
            if open.view() == super::views::open::OpenView::Projects
                && open.filter().is_empty() =>
        {
            open.request_cleanup();
            OpenStep::Stay
        }
        Key::CtrlX => {
            open.request_unregister();
            OpenStep::Stay
        }
        Key::Char(ch) => {
            open.push_filter(ch);
            OpenStep::Stay
        }
        // A bracketed paste appends its text to the filter one character at a time.
        Key::Paste(text) => {
            for ch in text.chars() {
                open.push_filter(ch);
            }
            OpenStep::Stay
        }
        Key::Live(_)
        | Key::Click { .. }
        | Key::Pointer(_)
        | Key::Passthrough(_)
        | Key::Management { .. }
        | Key::TerminalCopy { .. }
        | Key::CtrlD
        | Key::Help
        | Key::PageUp
        | Key::PageDown
        | Key::Resize
        | Key::Other => OpenStep::Stay,
    }
}
