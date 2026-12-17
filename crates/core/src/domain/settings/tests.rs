use super::{
    AgentIdleSleepHours, AgentReadinessCommand, AvailableModels, DefaultModel, EnvBindings,
    IconMode, LocalSettings, ModalSelectionMode, PrAutoOpen, Settings, TeamTemplate,
    TerminalConcurrencyLimit, TerminalIdleCloseHours, Theme,
};
use std::time::Duration;

fn bindings(pairs: &[(&str, &str)]) -> EnvBindings {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn theme_default_is_system() {
    assert_eq!(Theme::default(), Theme::System);
}

#[test]
fn theme_tokens_round_trip_snake_case() {
    for (theme, token) in [
        (Theme::Light, "light"),
        (Theme::Dark, "dark"),
        (Theme::System, "system"),
    ] {
        assert_eq!(serde_json::to_value(theme).unwrap(), token);
        assert_eq!(
            serde_json::from_str::<Theme>(&format!("\"{token}\"")).unwrap(),
            theme
        );
    }
}

#[test]
fn theme_degrades_an_unrecognised_token_to_system() {
    // A value a newer usagi might write degrades to the default rather than
    // failing the parse.
    assert_eq!(
        serde_json::from_str::<Theme>("\"midnight\"").unwrap(),
        Theme::System
    );
}

#[test]
fn icon_mode_defaults_to_nerd_font_and_round_trips_text_fallback() {
    assert_eq!(IconMode::default(), IconMode::NerdFont);
    assert_eq!(
        serde_json::to_value(IconMode::NerdFont).unwrap(),
        "nerd_font"
    );
    assert_eq!(serde_json::to_value(IconMode::Text).unwrap(), "text");
    assert_eq!(
        serde_json::from_str::<IconMode>("\"text\"").unwrap(),
        IconMode::Text
    );
    assert_eq!(
        serde_json::from_str::<IconMode>("\"future\"").unwrap(),
        IconMode::NerdFont
    );
}

#[test]
fn settings_default_uses_the_system_theme() {
    let settings = Settings::default();
    assert_eq!(settings.theme, Theme::System);
    assert_eq!(settings.icon_mode, IconMode::NerdFont);
    assert_eq!(settings.modal_selection_mode, ModalSelectionMode::Action);
    assert_eq!(settings.default_model, DefaultModel::OpenAi);
    assert_eq!(settings.terminal_max_concurrent.get(), 64);
    assert!(settings.memory_enabled);
    assert!(settings.env.is_empty());
}

#[test]
fn settings_ignore_the_removed_local_llm_field() {
    let settings: Settings = serde_json::from_str(
        r#"{"theme":"dark","local_llm":{"enabled":true,"model":"qwen2.5-coder:7b"}}"#,
    )
    .unwrap();
    assert_eq!(settings.theme, Theme::Dark);
    assert!(
        !serde_json::to_string(&settings)
            .unwrap()
            .contains("local_llm")
    );
}

#[test]
fn settings_ignore_the_removed_garden_size_field() {
    let settings: Settings =
        serde_json::from_str(r#"{"theme":"dark","garden_size":"large"}"#).unwrap();
    assert_eq!(settings.theme, Theme::Dark);
    assert!(
        !serde_json::to_string(&settings)
            .unwrap()
            .contains("garden_size")
    );
}

#[test]
fn settings_round_trip_through_json() {
    let settings = Settings {
        theme: Theme::Dark,
        icon_mode: IconMode::Text,
        modal_selection_mode: ModalSelectionMode::Prompt,
        pr_auto_open: PrAutoOpen::Always,
        terminal_max_concurrent: TerminalConcurrencyLimit::new(128).unwrap(),
        agent_idle_sleep_hours: AgentIdleSleepHours::default(),
        terminal_idle_close_hours: TerminalIdleCloseHours::default(),
        default_model: DefaultModel::Claude,
        default_branch: Some("refs/heads/main".to_owned()),
        memory_enabled: false,
        team_template: TeamTemplate::Pipeline,
        env: bindings(&[("GH_TOKEN", "op://Private/GitHub/token")]),
    };
    let json = serde_json::to_string(&settings).unwrap();
    assert!(json.contains("\"env\":{\"GH_TOKEN\":\"op://Private/GitHub/token\"}"));
    assert!(json.contains("\"theme\":\"dark\""));
    assert!(json.contains("\"icon_mode\":\"text\""));
    assert!(json.contains("\"modal_selection_mode\":\"prompt\""));
    assert!(json.contains("\"terminal_max_concurrent\":128"));
    assert!(json.contains("\"default_model\":\"claude\""));
    assert!(json.contains("\"default_branch\":\"refs/heads/main\""));
    assert!(!json.contains("issue_enabled"));
    assert!(json.contains("\"memory_enabled\":false"));
    let back: Settings = serde_json::from_str(&json).unwrap();
    assert_eq!(back, settings);
    // Exercise the derived Clone / Debug.
    assert_eq!(settings.clone(), settings);
    assert!(format!("{settings:?}").contains("Dark"));
}

#[test]
fn terminal_concurrency_limit_is_bounded_and_cycles_config_presets() {
    assert!(TerminalConcurrencyLimit::new(0).is_none());
    assert!(TerminalConcurrencyLimit::new(257).is_none());
    assert_eq!(TerminalConcurrencyLimit::new(1).unwrap().get(), 1);
    assert_eq!(TerminalConcurrencyLimit::new(256).unwrap().get(), 256);

    let custom = TerminalConcurrencyLimit::new(100).unwrap();
    assert_eq!(custom.cycle(true).get(), 128);
    assert_eq!(custom.cycle(false).get(), 64);
    assert_eq!(TerminalConcurrencyLimit::default().cycle(true).get(), 128);
    assert_eq!(TerminalConcurrencyLimit::default().cycle(false).get(), 32);
    assert_eq!(
        TerminalConcurrencyLimit::new(256)
            .unwrap()
            .cycle(true)
            .get(),
        16
    );
    assert_eq!(
        TerminalConcurrencyLimit::new(16)
            .unwrap()
            .cycle(false)
            .get(),
        256
    );
}

#[test]
fn agent_idle_sleep_hours_default_to_a_day_and_zero_disables() {
    assert_eq!(Settings::default().agent_idle_sleep_hours.get(), 24);
    assert_eq!(
        AgentIdleSleepHours::default().threshold(),
        Some(Duration::from_hours(24))
    );
    assert_eq!(AgentIdleSleepHours::new(0).unwrap().threshold(), None);
    assert!(AgentIdleSleepHours::new(721).is_none());
    assert_eq!(AgentIdleSleepHours::new(720).unwrap().get(), 720);

    let custom = AgentIdleSleepHours::new(30).unwrap();
    assert_eq!(custom.cycle(true).get(), 48);
    assert_eq!(custom.cycle(false).get(), 24);
    assert_eq!(AgentIdleSleepHours::new(0).unwrap().cycle(false).get(), 168);
    assert_eq!(AgentIdleSleepHours::new(168).unwrap().cycle(true).get(), 0);
    assert_eq!(AgentIdleSleepHours::new(720).unwrap().cycle(true).get(), 0);

    let stored: Settings = serde_json::from_str("{\"agent_idle_sleep_hours\":0}").unwrap();
    assert_eq!(stored.agent_idle_sleep_hours.threshold(), None);
    assert!(
        serde_json::to_string(&stored)
            .unwrap()
            .contains("\"agent_idle_sleep_hours\":0")
    );
    let error = serde_json::from_str::<Settings>("{\"agent_idle_sleep_hours\":721}").unwrap_err();
    assert!(error.to_string().contains("agent_idle_sleep_hours"));

    let draft = Settings {
        agent_idle_sleep_hours: AgentIdleSleepHours::new(6).unwrap(),
        ..Settings::default()
    };
    assert_eq!(
        Settings::default()
            .with_config(&draft)
            .agent_idle_sleep_hours
            .get(),
        6
    );
}

#[test]
fn terminal_idle_close_hours_default_to_a_day_and_zero_disables() {
    assert_eq!(Settings::default().terminal_idle_close_hours.get(), 24);
    assert_eq!(
        TerminalIdleCloseHours::default().threshold(),
        Some(Duration::from_hours(24))
    );
    assert_eq!(TerminalIdleCloseHours::new(0).unwrap().threshold(), None);
    assert!(TerminalIdleCloseHours::new(721).is_none());
    assert_eq!(TerminalIdleCloseHours::new(720).unwrap().get(), 720);

    let custom = TerminalIdleCloseHours::new(30).unwrap();
    assert_eq!(custom.cycle(true).get(), 48);
    assert_eq!(custom.cycle(false).get(), 24);
    assert_eq!(
        TerminalIdleCloseHours::new(0).unwrap().cycle(false).get(),
        168
    );
    assert_eq!(
        TerminalIdleCloseHours::new(168).unwrap().cycle(true).get(),
        0
    );
    assert_eq!(
        TerminalIdleCloseHours::new(720).unwrap().cycle(true).get(),
        0
    );

    // The key is independent of the Agent threshold.
    let stored: Settings = serde_json::from_str("{\"terminal_idle_close_hours\":0}").unwrap();
    assert_eq!(stored.terminal_idle_close_hours.threshold(), None);
    assert_eq!(stored.agent_idle_sleep_hours.get(), 24);
    assert!(
        serde_json::to_string(&stored)
            .unwrap()
            .contains("\"terminal_idle_close_hours\":0")
    );
    let error =
        serde_json::from_str::<Settings>("{\"terminal_idle_close_hours\":721}").unwrap_err();
    assert!(error.to_string().contains("terminal_idle_close_hours"));

    let draft = Settings {
        terminal_idle_close_hours: TerminalIdleCloseHours::new(6).unwrap(),
        ..Settings::default()
    };
    assert_eq!(
        Settings::default()
            .with_config(&draft)
            .terminal_idle_close_hours
            .get(),
        6
    );
}

#[test]
fn terminal_concurrency_limit_rejects_out_of_range_persisted_values() {
    for value in [0, 257] {
        let error =
            serde_json::from_str::<Settings>(&format!("{{\"terminal_max_concurrent\":{value}}}"))
                .unwrap_err();
        assert!(error.to_string().contains("terminal_max_concurrent"));
    }
}

#[test]
fn default_model_tokens_select_the_expected_agent_profile() {
    assert_eq!(DefaultModel::Claude.profile_id(), "claude");
    assert_eq!(DefaultModel::Agy.profile_id(), "agy");
    assert_eq!(DefaultModel::OpenAi.profile_id(), "codex");
    assert_eq!(
        serde_json::to_value(DefaultModel::OpenAi).unwrap(),
        "openai"
    );
    assert_eq!(
        serde_json::from_str::<DefaultModel>("\"future_provider\"").unwrap(),
        DefaultModel::OpenAi
    );
}

#[test]
fn every_model_provider_maps_a_selector_profile_and_executable() {
    assert_eq!(
        DefaultModel::ALL.map(DefaultModel::selector),
        ["claude", "codex", "agy"]
    );
    assert_eq!(
        DefaultModel::ALL.map(DefaultModel::command),
        ["claude", "codex", "agy"]
    );
    // Each provider declares the narrow state directory a write-confining
    // launcher grants. AGY persists conversation DBs without making its
    // executable global customizations writable.
    assert_eq!(
        DefaultModel::ALL.map(DefaultModel::state_directory),
        [".claude", ".codex", ".gemini/antigravity-cli/conversations"]
    );
    // Claude keeps its global config (onboarding, folder trust, MCP approvals)
    // beside that directory in `~/.claude.json`, and saves it through sibling
    // lock / temp files, so the launcher grants a prefix rather than one file.
    // Codex keeps its config inside the state directory.
    assert_eq!(
        DefaultModel::ALL.map(DefaultModel::global_config_prefix),
        [Some(".claude.json"), None, None]
    );
}

#[test]
fn every_provider_declares_the_status_probe_that_proves_its_cli_usable() {
    // Codex proves readiness with `login status`; Claude uses `auth status`.
    // The probe must name the
    // executable a launch spawns, without which an installed provider stays
    // permanently unavailable (#609).
    for (model, program, arguments) in [
        (DefaultModel::Claude, "claude", ["auth", "status"]),
        (DefaultModel::OpenAi, "codex", ["login", "status"]),
    ] {
        let probe = model.readiness_command();
        assert_eq!(probe.program(), program, "{model:?}");
        assert_eq!(probe.arguments(), arguments, "{model:?}");
        // The probe cannot drift away from the executable a launch spawns.
        assert_eq!(probe.program(), model.command(), "{model:?}");
    }
    let agy = DefaultModel::Agy.readiness_command();
    assert_eq!(agy.program(), "agy");
    assert_eq!(agy.arguments(), ["models"]);
    // Exercise the derived traits the launcher relies on to copy and log a probe.
    let probe: AgentReadinessCommand = DefaultModel::Claude.readiness_command();
    assert_eq!(probe, DefaultModel::Claude.readiness_command());
    assert_ne!(probe, DefaultModel::OpenAi.readiness_command());
    assert!(format!("{probe:?}").contains("claude"));
}

#[test]
fn each_probe_carries_the_bounds_its_own_product_needs() {
    // A credential read prints almost nothing, so the providers that only read
    // a token share one small capture bound. Their budget still covers a slow
    // process start-up: `claude auth status` alone takes over a second on a
    // busy host, and a two-second budget refused healthy launches.
    for model in [DefaultModel::Claude, DefaultModel::OpenAi] {
        let probe = model.readiness_command();
        assert_eq!(probe.timeout(), Duration::from_secs(10), "{model:?}");
        assert_eq!(probe.output_limit(), 16 * 1024, "{model:?}");
    }
    // `agy models` starts Antigravity's language server and lists the models of
    // the signed-in account, which takes seconds and logs to stderr throughout.
    // Under the shared budget above, an installed and authenticated CLI was
    // terminated mid-probe and reported unavailable.
    let agy = DefaultModel::Agy.readiness_command();
    assert!(
        agy.timeout() >= Duration::from_secs(10),
        "{:?}",
        agy.timeout()
    );
    assert!(agy.timeout() > DefaultModel::Claude.readiness_command().timeout());
    assert!(agy.output_limit() > DefaultModel::Claude.readiness_command().output_limit());
    // The bounds are part of the probe's identity, so a launcher that copies a
    // probe cannot drop them.
    assert_ne!(agy, DefaultModel::Claude.readiness_command());
    assert_eq!(agy, DefaultModel::readiness_command_for("agy").unwrap());
}

#[test]
fn readiness_resolution_accepts_product_tokens_and_otherwise_fails_closed() {
    // A launcher may hold the executable, the daemon profile ID, or the typed
    // selector; all three reach the same probe.
    for token in ["agy", "AGY", " agy "] {
        assert_eq!(
            DefaultModel::readiness_command_for(token),
            Some(DefaultModel::Agy.readiness_command()),
            "{token}"
        );
    }
    assert_eq!(
        DefaultModel::readiness_command_for("codex"),
        Some(DefaultModel::OpenAi.readiness_command())
    );
    assert_eq!(
        DefaultModel::readiness_command_for("claude"),
        Some(DefaultModel::Claude.readiness_command())
    );
    assert_eq!(
        DefaultModel::readiness_command_for("agy"),
        Some(DefaultModel::Agy.readiness_command())
    );
    // An unmodelled product yields no probe, so a launcher refuses it rather
    // than spawning an unknown executable.
    for token in ["gemini", "openai", ""] {
        assert_eq!(DefaultModel::readiness_command_for(token), None, "{token}");
    }
}

#[test]
fn selector_resolution_accepts_every_spelling_of_a_provider() {
    for (token, expected) in [
        ("claude", DefaultModel::Claude),
        ("Claude", DefaultModel::Claude),
        ("codex", DefaultModel::OpenAi),
        ("agy", DefaultModel::Agy),
        ("AGY", DefaultModel::Agy),
        ("  Codex  ", DefaultModel::OpenAi),
    ] {
        assert_eq!(
            DefaultModel::from_selector(token),
            Some(expected),
            "{token}"
        );
    }
    // `openai` is the persisted token, not a launchable CLI name, so the typed
    // vocabulary rejects it alongside unknown and empty input.
    for token in ["openai", "gemini", "", "   "] {
        assert_eq!(DefaultModel::from_selector(token), None, "{token}");
    }
}

#[test]
fn agy_persists_as_its_stable_profile_token() {
    assert_eq!(serde_json::to_value(DefaultModel::Agy).unwrap(), "agy");
    assert_eq!(
        serde_json::from_str::<DefaultModel>("\"agy\"").unwrap(),
        DefaultModel::Agy
    );
}

#[test]
fn availability_offers_only_installed_providers() {
    let all = AvailableModels::all();
    assert!(!all.is_empty());
    assert_eq!(all.iter().collect::<Vec<_>>(), DefaultModel::ALL);
    assert!(
        DefaultModel::ALL
            .into_iter()
            .all(|model| all.contains(model))
    );

    let none = AvailableModels::default();
    assert!(none.is_empty());
    assert_eq!(none.first(), None);
    assert_eq!(none.next(DefaultModel::Claude), None);
    assert!(none.iter().next().is_none());

    // `codex` remains the first offer whenever it is installed, matching the
    // stored default; otherwise the first installed provider is offered.
    assert_eq!(all.first(), Some(DefaultModel::OpenAi));
    assert_eq!(
        AvailableModels::new([DefaultModel::Claude, DefaultModel::Agy]).first(),
        Some(DefaultModel::Claude)
    );
    assert_eq!(
        AvailableModels::new([DefaultModel::Agy]).first(),
        Some(DefaultModel::Agy)
    );

    // `next` wraps through the installed providers and recovers from a stored
    // choice that is no longer installed.
    assert_eq!(all.next(DefaultModel::Claude), Some(DefaultModel::OpenAi));
    assert_eq!(all.next(DefaultModel::OpenAi), Some(DefaultModel::Agy));
    assert_eq!(all.next(DefaultModel::Agy), Some(DefaultModel::Claude));
    let only_agy = AvailableModels::new([DefaultModel::Agy]);
    assert_eq!(only_agy.next(DefaultModel::Claude), Some(DefaultModel::Agy));
    assert_eq!(only_agy.next(DefaultModel::Agy), Some(DefaultModel::Agy));
    // Exercise the derived vocabulary the Config screen and Closeup share.
    assert_eq!(all.clone(), all);
    assert!(format!("{all:?}").contains("claude"));
}

#[test]
fn settings_tolerate_a_missing_field_and_an_unknown_theme() {
    // An empty object falls back to the default theme.
    assert_eq!(
        serde_json::from_str::<Settings>("{}").unwrap(),
        Settings::default()
    );
    // A hand-edited unknown theme degrades to System while the file still loads.
    let loaded: Settings = serde_json::from_str(r#"{"theme":"neon"}"#).unwrap();
    assert_eq!(loaded.theme, Theme::System);
}

#[test]
fn modal_selection_mode_tokens_round_trip_and_unknown_values_use_action() {
    for (mode, token) in [
        (ModalSelectionMode::Action, "action"),
        (ModalSelectionMode::Prompt, "prompt"),
    ] {
        assert_eq!(serde_json::to_value(mode).unwrap(), token);
        assert_eq!(
            serde_json::from_str::<ModalSelectionMode>(&format!("\"{token}\"")).unwrap(),
            mode
        );
    }
    assert_eq!(
        serde_json::from_str::<ModalSelectionMode>("\"future_mode\"").unwrap(),
        ModalSelectionMode::Action
    );
}

#[test]
fn pr_auto_open_defaults_to_switch_only_and_unknown_values_disable_it() {
    assert_eq!(PrAutoOpen::default(), PrAutoOpen::SwitchOnly);
    assert_eq!(
        serde_json::from_str::<PrAutoOpen>("\"notify_only\"").unwrap(),
        PrAutoOpen::NotifyOnly
    );
    assert_eq!(
        serde_json::from_str::<PrAutoOpen>("\"future\"").unwrap(),
        PrAutoOpen::Never
    );
}

#[test]
fn team_templates_round_trip_and_cycle_in_both_directions() {
    assert_eq!(TeamTemplate::default(), TeamTemplate::None);
    assert_eq!(
        serde_json::from_str::<TeamTemplate>("\"hierarchical\"").unwrap(),
        TeamTemplate::Hierarchical
    );
    assert_eq!(
        serde_json::to_string(&TeamTemplate::Pipeline).unwrap(),
        "\"pipeline\""
    );
    assert_eq!(
        serde_json::from_str::<TeamTemplate>("\"future-template\"").unwrap(),
        TeamTemplate::None
    );
    assert_eq!(TeamTemplate::None.cycle(true), TeamTemplate::Hierarchical);
    assert_eq!(TeamTemplate::None.cycle(false), TeamTemplate::Reviewed);
    assert_eq!(TeamTemplate::Reviewed.cycle(true), TeamTemplate::None);
    assert_eq!(TeamTemplate::Pipeline.cycle(true), TeamTemplate::Reviewed);
    assert_eq!(TeamTemplate::Reviewed.cycle(false), TeamTemplate::Pipeline);
    assert_eq!(
        serde_json::to_string(&TeamTemplate::Reviewed).unwrap(),
        "\"reviewed\""
    );
    assert_eq!(
        serde_json::from_str::<TeamTemplate>("\"reviewed\"").unwrap(),
        TeamTemplate::Reviewed
    );
    assert_eq!(TeamTemplate::Flat.cycle(true), TeamTemplate::Pipeline);
    assert_eq!(TeamTemplate::Flat.cycle(false), TeamTemplate::Hierarchical);
}

#[test]
fn local_settings_overlay_only_workspace_owned_fields() {
    let global = Settings {
        theme: Theme::Dark,
        icon_mode: IconMode::Text,
        modal_selection_mode: ModalSelectionMode::Action,
        pr_auto_open: PrAutoOpen::SwitchOnly,
        terminal_max_concurrent: TerminalConcurrencyLimit::default(),
        agent_idle_sleep_hours: AgentIdleSleepHours::default(),
        terminal_idle_close_hours: TerminalIdleCloseHours::default(),
        default_model: DefaultModel::Claude,
        default_branch: None,
        memory_enabled: false,
        team_template: TeamTemplate::Hierarchical,
        env: EnvBindings::new(),
    };
    let local = LocalSettings {
        default_model: Some(DefaultModel::OpenAi),
        default_branch: Some("refs/remotes/origin/main".to_owned()),
        team_template: Some(TeamTemplate::Flat),
        ..LocalSettings::default()
    };

    let json = serde_json::to_string(&local).unwrap();
    assert_eq!(serde_json::from_str::<LocalSettings>(&json).unwrap(), local);

    assert_eq!(
        global.with_local(&local),
        Settings {
            theme: Theme::Dark,
            icon_mode: IconMode::Text,
            modal_selection_mode: ModalSelectionMode::Action,
            pr_auto_open: PrAutoOpen::SwitchOnly,
            terminal_max_concurrent: TerminalConcurrencyLimit::default(),
            agent_idle_sleep_hours: AgentIdleSleepHours::default(),
            terminal_idle_close_hours: TerminalIdleCloseHours::default(),
            default_model: DefaultModel::OpenAi,
            default_branch: Some("refs/remotes/origin/main".to_owned()),
            memory_enabled: false,
            team_template: TeamTemplate::Flat,
            env: EnvBindings::new(),
        }
    );
}

#[test]
fn workspace_env_adds_to_and_overrides_the_global_bindings() {
    let global = Settings {
        env: bindings(&[
            ("GH_TOKEN", "op://Private/GitHub/token"),
            ("RUST_LOG", "info"),
        ]),
        ..Settings::default()
    };
    let local = LocalSettings {
        env: bindings(&[
            ("RUST_LOG", "debug"),
            ("PROJECT", "usagi"),
            // Unusable bindings never reach the effective environment.
            ("1BAD", "value"),
            ("BLANK", "  "),
        ]),
        ..LocalSettings::default()
    };

    let effective = global.with_local(&local);
    assert_eq!(
        super::valid_bindings(&effective.env).collect::<Vec<_>>(),
        [
            ("GH_TOKEN", "op://Private/GitHub/token"),
            ("PROJECT", "usagi"),
            ("RUST_LOG", "debug"),
        ]
    );
    assert_eq!(
        super::valid_bindings(&local.env).collect::<Vec<_>>(),
        [("PROJECT", "usagi"), ("RUST_LOG", "debug")]
    );
}

#[test]
fn a_config_save_keeps_the_workspace_owned_env() {
    // The Config surface edits the merged view; saving it must not copy the
    // inherited global bindings into the workspace file.
    let local = LocalSettings {
        env: bindings(&[("PROJECT", "usagi")]),
        ..LocalSettings::default()
    };
    let merged = Settings {
        env: bindings(&[("GH_TOKEN", "op://Private/GitHub/token")]),
        default_model: DefaultModel::Claude,
        ..Settings::default()
    }
    .with_local(&local);

    let saved = local.clone().with_config(&merged);
    assert_eq!(saved.env, local.env);
    assert_eq!(saved.default_model, Some(DefaultModel::Claude));
    // A workspace initialized from global defaults starts with no bindings.
    assert!(LocalSettings::from(&merged).env.is_empty());
}

#[test]
fn a_global_config_save_keeps_fields_owned_by_other_settings_surfaces() {
    let latest = Settings {
        theme: Theme::Light,
        default_model: DefaultModel::Agy,
        env: bindings(&[("GH_TOKEN", "op://Private/GitHub/token")]),
        ..Settings::default()
    };
    let config_draft = Settings {
        theme: Theme::Dark,
        modal_selection_mode: ModalSelectionMode::Prompt,
        pr_auto_open: PrAutoOpen::NotifyOnly,
        terminal_max_concurrent: TerminalConcurrencyLimit::new(128).unwrap(),
        default_model: DefaultModel::Claude,
        default_branch: Some("refs/heads/main".to_owned()),
        memory_enabled: false,
        ..Settings::default()
    };

    let saved = latest.clone().with_config(&config_draft);
    assert_eq!(saved.theme, Theme::Dark);
    assert_eq!(saved.modal_selection_mode, ModalSelectionMode::Prompt);
    assert_eq!(saved.terminal_max_concurrent.get(), 128);
    assert_eq!(saved.default_model, DefaultModel::Claude);
    assert_eq!(saved.default_branch, None);
    assert!(!saved.memory_enabled);
    assert_eq!(saved.env, latest.env);
}

#[test]
fn local_settings_ignore_global_only_and_unknown_workspace_values() {
    let local: LocalSettings = serde_json::from_str(
        r#"{"theme":"future","modal_selection_mode":"future","default_model":"future","team_template":"future"}"#,
    )
    .unwrap();
    assert_eq!(
        local,
        LocalSettings {
            team_template: Some(TeamTemplate::None),
            ..LocalSettings::default()
        }
    );
    assert_eq!(
        serde_json::from_str::<LocalSettings>("{}").unwrap(),
        LocalSettings::default()
    );
}

#[test]
fn local_default_models_preserve_explicit_overrides_and_absence() {
    for model in [
        None,
        Some(DefaultModel::Claude),
        Some(DefaultModel::Agy),
        Some(DefaultModel::OpenAi),
    ] {
        let local = LocalSettings {
            default_model: model,
            ..LocalSettings::default()
        };
        let json = serde_json::to_string(&local).unwrap();
        let decoded: LocalSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, local);
        let global = Settings {
            default_model: DefaultModel::Claude,
            ..Settings::default()
        };
        assert_eq!(
            global.with_local(&decoded).default_model,
            model.unwrap_or(DefaultModel::Claude),
            "only an absent override inherits the global default model"
        );
    }
}

#[test]
fn local_team_templates_preserve_explicit_overrides_and_absence() {
    for template in [
        None,
        Some(TeamTemplate::None),
        Some(TeamTemplate::Hierarchical),
        Some(TeamTemplate::Flat),
        Some(TeamTemplate::Pipeline),
        Some(TeamTemplate::Reviewed),
    ] {
        let local = LocalSettings {
            team_template: template,
            ..LocalSettings::default()
        };
        let json = serde_json::to_string(&local).unwrap();
        let decoded: LocalSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, local);
        let global = Settings {
            team_template: TeamTemplate::Hierarchical,
            ..Settings::default()
        };
        assert_eq!(
            global.with_local(&decoded).team_template,
            template.unwrap_or(TeamTemplate::Hierarchical),
            "only an absent override inherits the global template"
        );
    }
}

#[test]
fn full_settings_convert_to_workspace_owned_values_only() {
    let settings = Settings {
        theme: Theme::Light,
        icon_mode: IconMode::Text,
        modal_selection_mode: ModalSelectionMode::Prompt,
        pr_auto_open: PrAutoOpen::NotifyOnly,
        terminal_max_concurrent: TerminalConcurrencyLimit::new(128).unwrap(),
        agent_idle_sleep_hours: AgentIdleSleepHours::default(),
        terminal_idle_close_hours: TerminalIdleCloseHours::default(),
        default_model: DefaultModel::Claude,
        default_branch: Some("refs/heads/main".to_owned()),
        memory_enabled: true,
        team_template: TeamTemplate::Pipeline,
        env: EnvBindings::new(),
    };
    let local = LocalSettings::from(&settings);
    assert_eq!(
        Settings::default().with_local(&local),
        Settings {
            theme: Theme::System,
            icon_mode: IconMode::NerdFont,
            modal_selection_mode: ModalSelectionMode::Action,
            pr_auto_open: PrAutoOpen::SwitchOnly,
            terminal_max_concurrent: TerminalConcurrencyLimit::default(),
            agent_idle_sleep_hours: AgentIdleSleepHours::default(),
            terminal_idle_close_hours: TerminalIdleCloseHours::default(),
            default_model: DefaultModel::Claude,
            default_branch: Some("refs/heads/main".to_owned()),
            memory_enabled: true,
            team_template: TeamTemplate::Pipeline,
            env: EnvBindings::new(),
        }
    );
    let json = serde_json::to_string(&local).unwrap();
    assert_eq!(serde_json::from_str::<LocalSettings>(&json).unwrap(), local);
    assert!(!json.contains("theme"));
    assert!(!json.contains("modal_selection_mode"));
    assert!(format!("{local:?}").contains("Claude"));
    assert_eq!(local.clone(), local);
}

#[test]
fn retired_issue_enabled_keys_are_ignored_on_load_and_dropped_on_save() {
    let settings: Settings =
        serde_json::from_str(r#"{"theme":"dark","issue_enabled":false,"memory_enabled":false}"#)
            .unwrap();
    assert_eq!(settings.theme, Theme::Dark);
    assert!(!settings.memory_enabled);
    assert!(
        !serde_json::to_string(&settings)
            .unwrap()
            .contains("issue_enabled")
    );

    let local: LocalSettings =
        serde_json::from_str(r#"{"issue_enabled":true,"memory_enabled":false}"#).unwrap();
    assert_eq!(local.memory_enabled, Some(false));
    assert!(
        !serde_json::to_string(&local)
            .unwrap()
            .contains("issue_enabled")
    );
}
