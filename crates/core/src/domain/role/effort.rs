//! Role-specific, opt-in reasoning settings. Only closed values cross into argv.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::{agent::ModelSelector, settings::DefaultModel};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Level {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Level {
    const fn token(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    fn allowed(self, cli: DefaultModel, model: &str) -> bool {
        match (cli, model) {
            (DefaultModel::Claude, "claude-opus-4-6" | "claude-sonnet-4-6") => self != Self::Xhigh,
            (
                DefaultModel::Claude,
                "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5" | "claude-opus-5-5"
                | "claude-sonnet-5" | "claude-sonnet-5-5" | "claude-haiku-5-5" | "claude-fable-5"
                | "claude-fable-5-2",
            ) => true,
            (DefaultModel::OpenAi, "gpt-5.4" | "gpt-5.5") => self != Self::Max,
            // Unpinned models and AGY's server-selected variants get only
            // the conservative set. The provider retains the final say.
            _ => matches!(self, Self::Low | Self::Medium | Self::High),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Selection {
    Shared(Level),
    Models(BTreeMap<String, Level>),
}

type Rules = BTreeMap<String, Selection>;

/// An omitted provider or unmatched model leaves the CLI default intact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Rules")]
pub struct RoleEffort(Rules);

impl TryFrom<Rules> for RoleEffort {
    type Error = &'static str;

    fn try_from(rules: Rules) -> Result<Self, Self::Error> {
        for (provider, rule) in &rules {
            let provider = DefaultModel::ALL
                .into_iter()
                .find(|cli| cli.profile_id() == provider)
                .ok_or("role effort provider must be claude, codex or agy")?;
            let allowed = match rule {
                Selection::Shared(level) => level.allowed(provider, "default"),
                Selection::Models(models) => models.iter().all(|(model, level)| {
                    ModelSelector::new(model).is_ok() && level.allowed(provider, model)
                }),
            };
            if !allowed {
                return Err("unsupported role effort for the selected provider and model");
            }
        }
        Ok(Self(rules))
    }
}

impl RoleEffort {
    /// A model table uses exact selector matching. Its default entry only
    /// applies when the operator left the model unspecified.
    #[must_use]
    pub fn level(&self, provider: DefaultModel, model: Option<&str>) -> Option<&'static str> {
        let level = match self.0.get(provider.profile_id())? {
            Selection::Shared(level) => level,
            Selection::Models(models) => models.get(model.unwrap_or("default"))?,
        };
        Some(level.token())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_support_and_exact_selector_are_checked_before_launch() {
        let rules: RoleEffort = toml::from_str(
            r#"
claude = { default = "medium", claude-opus-4-6 = "max", claude-opus-4-7 = "xhigh" }
codex = { "gpt-5.5" = "xhigh", "gpt-5.4" = "high", "local review" = "low" }
agy = "low"
"#,
        )
        .unwrap();
        let claude = DefaultModel::Claude;
        assert_eq!(rules.level(claude, None), Some("medium"));
        assert_eq!(rules.level(claude, Some("claude-opus-4-6")), Some("max"));
        assert_eq!(rules.level(claude, Some("claude-opus-4-7")), Some("xhigh"));
        assert_eq!(rules.level(claude, Some("other")), None);
        assert_eq!(
            rules.level(DefaultModel::OpenAi, Some("gpt-5.4")),
            Some("high")
        );
        assert_eq!(
            rules.level(DefaultModel::OpenAi, Some("local review")),
            Some("low")
        );
        assert_eq!(rules.level(DefaultModel::OpenAi, None), None);
        assert_eq!(rules.level(DefaultModel::Agy, Some("flash")), Some("low"));
        assert_eq!(RoleEffort::default().level(claude, None), None);
        assert_eq!(
            toml::from_str::<RoleEffort>(&toml::to_string(&rules).unwrap()).unwrap(),
            rules
        );
        for bad in [
            "unknown = 'high'",
            "codex = 'turbo'",
            "agy = 'max'",
            "claude = { claude-opus-4-6 = 'xhigh' }",
            "codex = { 'gpt-5.5' = 'max' }",
            "codex = { ' ' = 'low' }",
            "claude = { '--model' = 'medium' }",
            r#"agy = { "control\u0007char" = 'high' }"#,
            &format!("agy = {{ '{}' = 'high' }}", "a".repeat(129)),
            "claude = { '' = 'low' }",
        ] {
            assert!(toml::from_str::<RoleEffort>(bad).is_err(), "{bad}");
        }
    }
}
