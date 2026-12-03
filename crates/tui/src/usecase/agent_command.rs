//! Closeup `agent` command grammar and manual model selection vocabulary.
//!
//! The parser resolves a typed token (`<cli>` or `<cli>:<model>`) to the closed
//! [`DefaultModel`] vocabulary plus an optional workspace-configured
//! [`ModelSelector`], refusing CLIs that are not installed and models that are
//! not configured for that CLI. Adapter argv and secrets remain daemon concerns;
//! this module produces only a product-neutral selection.

use std::collections::BTreeMap;

use usagi_core::domain::agent::ModelSelector;
use usagi_core::domain::settings::{AvailableModels, DefaultModel};

/// The `-m` short flag and its long form, in completion order.
const MODEL_FLAGS: [&str; 2] = ["-m", "--model"];

/// Pure workspace-configured model slugs per installed Agent CLI.
///
/// Populated by the composition root from `.usagi/config.toml` so `usagi-tui`
/// never performs filesystem I/O or depends on infrastructure config readers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfiguredAgentModels {
    models: BTreeMap<&'static str, Vec<ModelSelector>>,
}

impl ConfiguredAgentModels {
    /// Construct from explicit `(cli, models)` entries, discarding `"default"`
    /// placeholders and duplicates while preserving configured order.
    #[must_use]
    pub fn new(entries: impl IntoIterator<Item = (DefaultModel, Vec<ModelSelector>)>) -> Self {
        let mut models = BTreeMap::new();
        for (cli, list) in entries {
            let mut deduped = Vec::new();
            for selector in list {
                if selector.as_str() != "default" && !deduped.contains(&selector) {
                    deduped.push(selector);
                }
            }
            if !deduped.is_empty() {
                models.insert(cli.selector(), deduped);
            }
        }
        Self { models }
    }

    /// Configured non-default models for `cli` in declaration order.
    #[must_use]
    pub fn models_for(&self, cli: DefaultModel) -> &[ModelSelector] {
        self.models.get(cli.selector()).map_or(&[], Vec::as_slice)
    }

    /// Whether `selector` is explicitly configured for `cli`.
    #[must_use]
    pub fn allows(&self, cli: DefaultModel, selector: &ModelSelector) -> bool {
        self.models_for(cli).contains(selector)
    }
}

/// One selectable manual launch target (CLI plus optional explicit model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchTarget {
    pub cli: DefaultModel,
    pub model: Option<ModelSelector>,
}

impl LaunchTarget {
    /// Render the canonical `<cli>` or `<cli>:<model>` token.
    #[must_use]
    pub fn token(&self) -> String {
        match &self.model {
            Some(model) => format!("{}:{}", self.cli.selector(), model.as_str()),
            None => self.cli.selector().to_owned(),
        }
    }
}

/// A validated `agent` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRequest {
    /// The selected CLI. An omitted `-m` resolves to the configured default.
    pub model: DefaultModel,
    /// Optional workspace-configured provider model (`<cli>:<model>`).
    pub runtime_model: Option<ModelSelector>,
    /// Whether the selection came from the configured default rather than the
    /// typed arguments. The Closeup notice uses it to name what will launch.
    pub from_default: bool,
}

impl AgentRequest {
    /// User-facing label describing the chosen launch target for Closeup notices.
    #[must_use]
    pub fn notice_label(&self) -> String {
        if self.from_default {
            format!("{} (default)", self.model.selector())
        } else if let Some(model) = &self.runtime_model {
            format!("{}:{}", self.model.selector(), model.as_str())
        } else {
            self.model.selector().to_owned()
        }
    }
}

/// Parse `[-m|--model <cli>[:<model>]]` using no extra workspace model list.
///
/// # Errors
///
/// See [`parse_with_models`].
pub fn parse(
    arguments: &str,
    default: DefaultModel,
    available: AvailableModels,
) -> Result<AgentRequest, &'static str> {
    parse_with_models(
        arguments,
        default,
        available,
        &ConfiguredAgentModels::default(),
    )
}

/// Parse `[-m|--model <cli>[:<model>]]`, resolving an omitted flag to `default`.
///
/// A positional CLI name (`agent codex` or `agent claude:claude-opus-4-6`) is
/// accepted as the flagless form the command has always taken. Both forms go
/// through the same vocabulary, `available` gate, and workspace model check.
///
/// # Errors
///
/// Returns a stable, user-safe message for an unknown flag, a repeated `-m`, a
/// missing or unknown CLI name, an invalid or unconfigured model slug, more than
/// one selection, or a CLI whose executable is not installed.
pub fn parse_with_models(
    arguments: &str,
    default: DefaultModel,
    available: AvailableModels,
    configured: &ConfiguredAgentModels,
) -> Result<AgentRequest, &'static str> {
    let mut selected: Option<LaunchTarget> = None;
    let mut expects_model = false;
    for token in arguments.split_whitespace() {
        if expects_model {
            selected = Some(resolve(token, configured)?);
            expects_model = false;
            continue;
        }
        match token {
            flag if MODEL_FLAGS.contains(&flag) && selected.is_some() => {
                return Err("agent accepts one -m selection");
            }
            flag if MODEL_FLAGS.contains(&flag) => expects_model = true,
            flag if flag.starts_with('-') => return Err("unknown agent flag"),
            _ if selected.is_some() => return Err("agent accepts one -m selection"),
            positional => selected = Some(resolve(positional, configured)?),
        }
    }
    if expects_model {
        return Err("-m requires an agent CLI name");
    }
    let from_default = selected.is_none();
    let target = selected.unwrap_or(LaunchTarget {
        cli: default,
        model: None,
    });
    if !available.contains(target.cli) {
        return Err(if from_default {
            "the configured agent CLI is not installed"
        } else {
            "that agent CLI is not installed"
        });
    }
    Ok(AgentRequest {
        model: target.cli,
        runtime_model: target.model,
        from_default,
    })
}

fn resolve(token: &str, configured: &ConfiguredAgentModels) -> Result<LaunchTarget, &'static str> {
    let Some((cli_raw, model_raw)) = token.split_once(':') else {
        let cli = DefaultModel::from_selector(token).ok_or("unknown agent CLI")?;
        return Ok(LaunchTarget { cli, model: None });
    };
    let cli = DefaultModel::from_selector(cli_raw).ok_or("unknown agent CLI")?;
    let selector = ModelSelector::new(model_raw).map_err(|_| "invalid agent model name")?;
    if selector.as_str() == "default" {
        return Ok(LaunchTarget { cli, model: None });
    }
    if !configured.allows(cli, &selector) {
        return Err("that model is not configured for this agent CLI");
    }
    Ok(LaunchTarget {
        cli,
        model: Some(selector),
    })
}

/// Ordered manual launch targets for installed CLIs and their workspace-configured
/// models (used by both the Closeup picker and Director `New` chooser).
#[must_use]
pub fn launch_targets(
    available: AvailableModels,
    configured: &ConfiguredAgentModels,
) -> Vec<LaunchTarget> {
    let mut targets = Vec::new();
    for cli in available.iter() {
        targets.push(LaunchTarget { cli, model: None });
        for model in configured.models_for(cli) {
            targets.push(LaunchTarget {
                cli,
                model: Some(model.clone()),
            });
        }
    }
    targets
}

/// Completion candidates for the argument text typed after `agent` without
/// workspace-configured model overrides.
#[must_use]
pub fn completions(arguments: &str, available: AvailableModels) -> Vec<String> {
    completions_with_models(arguments, available, &ConfiguredAgentModels::default())
}

/// Completion candidates for the argument text typed after `agent`.
///
/// Only installed CLIs and their workspace-configured models are offered. The
/// result is the full argument text the caller should replace the current
/// arguments with, so a caller can join it to the command name without knowing
/// the grammar.
#[must_use]
pub fn completions_with_models(
    arguments: &str,
    available: AvailableModels,
    configured: &ConfiguredAgentModels,
) -> Vec<String> {
    // A trailing space means the previous token is finished: complete the next
    // position rather than re-completing what was typed.
    let closed = arguments.ends_with(char::is_whitespace);
    let mut tokens = arguments.split_whitespace().collect::<Vec<_>>();
    let prefix = if closed {
        ""
    } else {
        tokens.pop().unwrap_or("")
    };
    match tokens.as_slice() {
        // `agent ` / `agent -<prefix>`: offer the flag, then the bare CLI /
        // CLI:model names so a flagless `agent codex` still completes.
        [] => MODEL_FLAGS
            .into_iter()
            .map(str::to_owned)
            .chain(selectors(available, configured))
            .filter(|candidate| candidate.starts_with(prefix))
            .collect(),
        // `agent -m <prefix>`: only installed CLI / CLI:model names.
        [flag] if MODEL_FLAGS.contains(flag) => selectors(available, configured)
            .into_iter()
            .filter(|candidate| candidate.starts_with(prefix))
            .map(|candidate| format!("{flag} {candidate}"))
            .collect(),
        _ => Vec::new(),
    }
}

fn selectors(available: AvailableModels, configured: &ConfiguredAgentModels) -> Vec<String> {
    launch_targets(available, configured)
        .into_iter()
        .map(|target| target.token())
        .collect()
}

/// The `-m <cli>` choices offered by the Closeup action picker without extra
/// workspace-configured model overrides.
#[must_use]
pub fn model_choices(available: AvailableModels, default: DefaultModel) -> Vec<ModelChoice> {
    model_choices_with_models(available, default, &ConfiguredAgentModels::default())
}

/// The `-m <cli>[:<model>]` choices offered by the Closeup action picker, in
/// [`DefaultModel::ALL`] order and restricted to installed CLIs plus their
/// workspace-configured models.
#[must_use]
pub fn model_choices_with_models(
    available: AvailableModels,
    default: DefaultModel,
    configured: &ConfiguredAgentModels,
) -> Vec<ModelChoice> {
    launch_targets(available, configured)
        .into_iter()
        .map(|target| {
            let token = target.token();
            let label = if target.model.is_none() && target.cli == default {
                format!("-m {token}  (default)")
            } else {
                format!("-m {token}")
            };
            ModelChoice {
                label,
                value: format!("-m {token}"),
            }
        })
        .collect()
}

/// One selectable CLI or CLI:model row in the Closeup action picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// The row shown to the user, marking the configured default.
    pub label: String,
    /// The arguments appended to `agent` when the row is confirmed.
    pub value: String,
}

#[cfg(test)]
mod tests {
    use super::{
        AgentRequest, ConfiguredAgentModels, LaunchTarget, completions, completions_with_models,
        launch_targets, model_choices, model_choices_with_models, parse, parse_with_models,
    };
    use usagi_core::domain::agent::ModelSelector;
    use usagi_core::domain::settings::{AvailableModels, DefaultModel};

    fn all() -> AvailableModels {
        AvailableModels::all()
    }

    fn selector(raw: &str) -> ModelSelector {
        ModelSelector::new(raw).expect("valid selector")
    }

    fn configured() -> ConfiguredAgentModels {
        ConfiguredAgentModels::new([
            (
                DefaultModel::Claude,
                vec![
                    selector("default"),
                    selector("claude-sonnet-4-6"),
                    selector("claude-opus-4-6"),
                    selector("claude-sonnet-4-6"),
                ],
            ),
            (DefaultModel::OpenAi, vec![selector("gpt-5.4")]),
            (DefaultModel::Agy, vec![selector("default")]),
        ])
    }

    #[test]
    fn omitted_flag_resolves_the_configured_default() {
        for default in DefaultModel::ALL {
            assert_eq!(
                parse("", default, all()),
                Ok(AgentRequest {
                    model: default,
                    runtime_model: None,
                    from_default: true,
                })
            );
            assert_eq!(
                parse("   ", default, all()),
                Ok(AgentRequest {
                    model: default,
                    runtime_model: None,
                    from_default: true,
                })
            );
        }
    }

    #[test]
    fn selects_every_cli_by_flag_long_flag_and_bare_name() {
        for (input, expected) in [
            ("-m claude", DefaultModel::Claude),
            ("--model codex", DefaultModel::OpenAi),
            ("-m agy", DefaultModel::Agy),
            // The vocabulary accepts case-insensitive spellings.
            ("-m AGY", DefaultModel::Agy),
            ("codex", DefaultModel::OpenAi),
            ("  claude  ", DefaultModel::Claude),
        ] {
            let parsed = parse(input, DefaultModel::OpenAi, all()).expect(input);
            assert_eq!(
                parsed,
                AgentRequest {
                    model: expected,
                    runtime_model: None,
                    from_default: false,
                },
                "{input}"
            );
            assert_eq!(parsed.notice_label(), expected.selector());
        }
        let default_req = parse("", DefaultModel::Claude, all()).expect("default");
        assert_eq!(default_req.notice_label(), "claude (default)");
    }

    #[test]
    fn parses_configured_cli_model_pairs_and_rejects_unconfigured_or_malformed_models() {
        let cfg = configured();
        assert_eq!(cfg.models_for(DefaultModel::Agy), &[]);
        assert_eq!(cfg.clone(), cfg);
        assert!(format!("{cfg:?}").contains("claude-opus-4-6"));

        let parsed = parse_with_models(
            "-m claude:claude-opus-4-6",
            DefaultModel::OpenAi,
            all(),
            &cfg,
        )
        .expect("configured model");
        assert_eq!(parsed.model, DefaultModel::Claude);
        assert_eq!(parsed.runtime_model, Some(selector("claude-opus-4-6")));
        assert!(!parsed.from_default);
        assert_eq!(parsed.notice_label(), "claude:claude-opus-4-6");

        let positional =
            parse_with_models("codex:gpt-5.4", DefaultModel::Claude, all(), &cfg).expect("codex");
        assert_eq!(positional.runtime_model, Some(selector("gpt-5.4")));

        let explicit_default =
            parse_with_models("-m claude:default", DefaultModel::OpenAi, all(), &cfg)
                .expect("explicit default");
        assert_eq!(explicit_default.model, DefaultModel::Claude);
        assert_eq!(explicit_default.runtime_model, None);
        assert!(!explicit_default.from_default);

        assert_eq!(
            parse_with_models("-m claude:unlisted", DefaultModel::OpenAi, all(), &cfg),
            Err("that model is not configured for this agent CLI")
        );
        assert_eq!(
            parse_with_models("-m claude:", DefaultModel::OpenAi, all(), &cfg),
            Err("invalid agent model name")
        );
        assert_eq!(
            parse_with_models("-m claude:--bad", DefaultModel::OpenAi, all(), &cfg),
            Err("invalid agent model name")
        );
        assert_eq!(
            parse_with_models("-m unknown:opus", DefaultModel::OpenAi, all(), &cfg),
            Err("unknown agent CLI")
        );
        assert_eq!(
            parse_with_models(
                "-m claude:claude-opus-4-6",
                DefaultModel::OpenAi,
                AvailableModels::new([DefaultModel::OpenAi]),
                &cfg,
            ),
            Err("that agent CLI is not installed")
        );
    }

    #[test]
    fn rejects_unusable_and_ambiguous_arguments() {
        for (input, message) in [
            ("-m", "-m requires an agent CLI name"),
            ("--model", "-m requires an agent CLI name"),
            ("-m gemini", "unknown agent CLI"),
            ("emacs", "unknown agent CLI"),
            ("-x claude", "unknown agent flag"),
            ("-m claude -m codex", "agent accepts one -m selection"),
            ("-m claude codex", "agent accepts one -m selection"),
            ("claude codex", "agent accepts one -m selection"),
        ] {
            assert_eq!(parse(input, DefaultModel::OpenAi, all()), Err(message));
        }
    }

    #[test]
    fn refuses_a_cli_that_is_not_installed() {
        let only_codex = AvailableModels::new([DefaultModel::OpenAi]);
        assert_eq!(
            parse("-m claude", DefaultModel::OpenAi, only_codex),
            Err("that agent CLI is not installed")
        );
        assert_eq!(
            parse("-m agy", DefaultModel::OpenAi, only_codex),
            Err("that agent CLI is not installed")
        );
        // A configured default that is no longer installed is reported as a
        // configuration problem instead of silently launching another CLI.
        assert_eq!(
            parse("", DefaultModel::Claude, only_codex),
            Err("the configured agent CLI is not installed")
        );
        assert_eq!(
            parse("", DefaultModel::OpenAi, AvailableModels::default()),
            Err("the configured agent CLI is not installed")
        );
    }

    #[test]
    fn completes_the_flag_then_installed_cli_and_configured_models() {
        assert_eq!(
            completions("", all()),
            ["-m", "--model", "claude", "codex", "agy"]
        );
        assert_eq!(completions("-", all()), ["-m", "--model"]);
        assert_eq!(completions("--", all()), ["--model"]);
        assert_eq!(completions("a", all()), ["agy"]);
        assert_eq!(
            completions("-m ", all()),
            ["-m claude", "-m codex", "-m agy"]
        );
        assert_eq!(completions("-m a", all()), ["-m agy"]);
        assert_eq!(
            completions("--model c", all()),
            ["--model claude", "--model codex"]
        );
        // Configured models appear alongside their installed CLI.
        let cfg = configured();
        assert_eq!(
            completions_with_models("-m claude:", all(), &cfg),
            ["-m claude:claude-sonnet-4-6", "-m claude:claude-opus-4-6"]
        );
        assert_eq!(
            completions_with_models("codex:", all(), &cfg),
            ["codex:gpt-5.4"]
        );
        // Absent CLIs are neither offered nor completed.
        let only_agy = AvailableModels::new([DefaultModel::Agy]);
        assert_eq!(completions("-m ", only_agy), ["-m agy"]);
        assert_eq!(completions("-m c", only_agy), Vec::<String>::new());
        assert_eq!(completions("-m codex ", all()), [] as [String; 0]);
        assert_eq!(completions("-m codex extra", all()), [] as [String; 0]);
        assert_eq!(
            completions_with_models("--unknown cl", all(), &cfg),
            [] as [String; 0]
        );
    }

    #[test]
    fn picker_and_director_targets_mark_default_and_include_configured_models() {
        let choices = model_choices(all(), DefaultModel::Agy);
        assert_eq!(
            choices.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(),
            ["-m claude", "-m codex", "-m agy  (default)"]
        );
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            ["-m claude", "-m codex", "-m agy"]
        );
        assert_eq!(
            model_choices(AvailableModels::default(), DefaultModel::OpenAi),
            [] as [super::ModelChoice; 0]
        );
        let choice = choices[0].clone();
        assert_eq!(choice, choices[0]);
        assert!(format!("{choice:?}").contains("claude"));

        let cfg = configured();
        let configured_choices = model_choices_with_models(all(), DefaultModel::Claude, &cfg);
        assert_eq!(
            configured_choices
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>(),
            [
                "-m claude  (default)",
                "-m claude:claude-sonnet-4-6",
                "-m claude:claude-opus-4-6",
                "-m codex",
                "-m codex:gpt-5.4",
                "-m agy",
            ]
        );
        let targets = launch_targets(AvailableModels::new([DefaultModel::OpenAi]), &cfg);
        assert_eq!(
            targets,
            vec![
                LaunchTarget {
                    cli: DefaultModel::OpenAi,
                    model: None,
                },
                LaunchTarget {
                    cli: DefaultModel::OpenAi,
                    model: Some(selector("gpt-5.4")),
                },
            ]
        );
        assert!(format!("{:?}", targets[1]).contains("gpt-5.4"));
    }
}
