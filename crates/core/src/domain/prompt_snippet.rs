//! Domain vocabulary for reusable prompt snippets stored in layered
//! global and workspace catalogs (`snippets.toml`).

use std::fmt;

use serde::{Deserialize, Serialize};

use super::presentation_text::{presentation_character_is_safe, presentation_text_is_safe};

/// Maximum UTF-8 byte length of a snippet identifier.
pub const MAX_SNIPPET_ID_BYTES: usize = 64;
/// Maximum Unicode scalar count of a snippet title.
pub const MAX_SNIPPET_TITLE_CHARS: usize = 128;
/// Maximum UTF-8 byte length of a snippet body (64 KiB).
pub const MAX_SNIPPET_BODY_BYTES: usize = 65_536;

/// Stable, human-readable snippet identity (lowercase ASCII kebab-case, 1–64 bytes).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SnippetId(String);

impl fmt::Debug for SnippetId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("SnippetId").field(&self.0).finish()
    }
}

impl fmt::Display for SnippetId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SnippetId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl SnippetId {
    /// Parses lowercase ASCII kebab-case in the 1..=64 byte range.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidSnippetId`] when empty, too long, or not canonical
    /// lowercase ASCII kebab-case.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidSnippetId> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_SNIPPET_ID_BYTES
            && value
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && !value.starts_with('-')
            && !value.ends_with('-')
            && !value.contains("--");
        valid.then_some(Self(value)).ok_or(InvalidSnippetId)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Error returned when a snippet identifier is not canonical lowercase ASCII kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSnippetId;

impl fmt::Display for InvalidSnippetId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("snippet id must be lowercase ASCII kebab-case and 1-64 bytes")
    }
}

impl std::error::Error for InvalidSnippetId {}

/// Storage layer where a prompt snippet lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnippetScope {
    Global,
    Workspace,
}

impl SnippetScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Global => Self::Workspace,
            Self::Workspace => Self::Global,
        }
    }
}

/// One stored snippet entry in a `snippets.toml` layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnippetDefinition {
    pub title: String,
    pub body: String,
}

impl SnippetDefinition {
    /// Validate title and body invariants.
    ///
    /// # Errors
    ///
    /// Returns a static user-safe reason when the title or body violates length,
    /// non-empty, or control-character bounds.
    pub fn validate(&self) -> Result<(), &'static str> {
        let title = self.title.trim();
        if title.is_empty() {
            return Err("snippet title is required");
        }
        if title.chars().count() > MAX_SNIPPET_TITLE_CHARS {
            return Err("snippet title exceeds 128 characters");
        }
        if !presentation_text_is_safe(title) {
            return Err("snippet title must not contain control characters");
        }
        if self.body.trim().is_empty() {
            return Err("snippet body is required");
        }
        if self.body.len() > MAX_SNIPPET_BODY_BYTES {
            return Err("snippet body exceeds 64 KiB");
        }
        if !self
            .body
            .chars()
            .all(|ch| matches!(ch, '\n' | '\r' | '\t') || presentation_character_is_safe(ch))
        {
            return Err("snippet body must not contain unsafe control characters");
        }
        Ok(())
    }
}

/// One effective snippet after merging global and workspace layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveSnippet {
    pub id: SnippetId,
    pub title: String,
    pub body: String,
    pub scope: SnippetScope,
    /// Whether this workspace snippet overrides a global snippet with the same ID.
    pub shadows_global: bool,
}

/// Effective prompt snippet catalog sorted deterministically by [`SnippetId`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveSnippetCatalog {
    pub snippets: Vec<EffectiveSnippet>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippet_id_validates_kebab_case_and_serde_round_trips() {
        #[derive(Deserialize)]
        struct Wrap {
            id: SnippetId,
        }

        let id = SnippetId::new("code-review-1").expect("valid id");
        assert_eq!(id.as_str(), "code-review-1");
        assert_eq!(id.to_string(), "code-review-1");
        assert!(format!("{id:?}").contains("code-review-1"));
        assert_eq!(id.clone(), id);

        let exact_max = "a".repeat(MAX_SNIPPET_ID_BYTES);
        assert!(SnippetId::new(exact_max).is_ok());
        for bad in [
            "",
            "-lead",
            "trail-",
            "double--dash",
            "Upper",
            "with_underscore",
            "with space",
            &"a".repeat(MAX_SNIPPET_ID_BYTES + 1),
        ] {
            let err = SnippetId::new(bad).expect_err(bad);
            assert_eq!(err, InvalidSnippetId);
            assert!(err.to_string().contains("kebab-case"));
            assert!(format!("{err:?}").contains("InvalidSnippetId"));
        }

        let parsed: Wrap = toml::from_str("id = \"review\"\n").expect("toml id");
        assert_eq!(parsed.id.as_str(), "review");
        assert!(toml::from_str::<Wrap>("id = \"BAD\"\n").is_err());
    }

    #[test]
    fn scope_labels_and_toggle_cover_both_layers() {
        assert_eq!(SnippetScope::Global.as_str(), "global");
        assert_eq!(SnippetScope::Workspace.as_str(), "workspace");
        assert_eq!(SnippetScope::Global.toggle(), SnippetScope::Workspace);
        assert_eq!(SnippetScope::Workspace.toggle(), SnippetScope::Global);
    }

    #[test]
    fn snippet_definition_enforces_title_and_body_bounds() {
        let valid = SnippetDefinition {
            title: "Code review 日本語".into(),
            body: "Review the diff carefully.\r\n\tList risks first.".into(),
        };
        assert_eq!(valid.validate(), Ok(()));
        assert_eq!(valid.clone(), valid);
        assert!(format!("{valid:?}").contains("Code review"));

        let max_title = SnippetDefinition {
            title: "あ".repeat(MAX_SNIPPET_TITLE_CHARS),
            body: "x".repeat(MAX_SNIPPET_BODY_BYTES),
        };
        assert_eq!(max_title.validate(), Ok(()));

        for (case, expected) in [
            (
                SnippetDefinition {
                    title: "   ".into(),
                    body: "ok".into(),
                },
                "snippet title is required",
            ),
            (
                SnippetDefinition {
                    title: "a".repeat(MAX_SNIPPET_TITLE_CHARS + 1),
                    body: "ok".into(),
                },
                "snippet title exceeds 128 characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: " \n\t ".into(),
                },
                "snippet body is required",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "x".repeat(MAX_SNIPPET_BODY_BYTES + 1),
                },
                "snippet body exceeds 64 KiB",
            ),
        ] {
            assert_eq!(case.validate(), Err(expected));
        }

        let catalog = EffectiveSnippetCatalog {
            snippets: vec![EffectiveSnippet {
                id: SnippetId::new("review").expect("valid"),
                title: "Review".into(),
                body: "Body".into(),
                scope: SnippetScope::Workspace,
                shadows_global: true,
            }],
        };
        assert_eq!(catalog.clone(), catalog);
        assert!(format!("{catalog:?}").contains("EffectiveSnippet"));
        assert_eq!(EffectiveSnippetCatalog::default().snippets, Vec::new());
    }

    #[test]
    fn snippet_definition_rejects_unsafe_control_and_bidi_characters() {
        for (case, expected) in [
            (
                SnippetDefinition {
                    title: "bad\ntitle".into(),
                    body: "ok".into(),
                },
                "snippet title must not contain control characters",
            ),
            (
                SnippetDefinition {
                    title: "spoof\u{202e}title".into(),
                    body: "ok".into(),
                },
                "snippet title must not contain control characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "bad\0body".into(),
                },
                "snippet body must not contain unsafe control characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "esc\x1b[31mbody".into(),
                },
                "snippet body must not contain unsafe control characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "ctrl\x03c".into(),
                },
                "snippet body must not contain unsafe control characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "csi\u{9b}2J".into(),
                },
                "snippet body must not contain unsafe control characters",
            ),
            (
                SnippetDefinition {
                    title: "ok".into(),
                    body: "bidi\u{202e}text".into(),
                },
                "snippet body must not contain unsafe control characters",
            ),
        ] {
            assert_eq!(case.validate(), Err(expected));
        }
    }
}
