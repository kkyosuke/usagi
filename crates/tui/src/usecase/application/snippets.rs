//! Prompt snippet catalog port for the human TUI.

use usagi_core::domain::prompt_snippet::{
    EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};

/// A conflict lets the editor offer to save the draft under another ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnippetSaveError {
    Conflict,
    Failed(String),
}

/// Moved into a worker; none of these methods run on the frame thread.
pub trait PromptSnippetPort: Send {
    /// Load and merge the global and workspace snippet catalogs.
    ///
    /// # Errors
    ///
    /// Returns safe user-facing feedback if a catalog cannot be read or validated.
    fn load(&mut self) -> Result<EffectiveSnippetCatalog, String>;

    /// Create a new snippet or update the unchanged definition from the editor.
    ///
    /// # Errors
    ///
    /// Returns a conflict if the edited entry changed or disappeared, and safe
    /// feedback for validation, duplicate create, or persistence errors.
    fn save(
        &mut self,
        scope: SnippetScope,
        id: &SnippetId,
        definition: &SnippetDefinition,
        expected: Option<&SnippetDefinition>,
    ) -> Result<(), SnippetSaveError>;

    /// Delete the definition shown for confirmation. Returns `Ok(false)` if absent.
    ///
    /// # Errors
    ///
    /// Returns safe user-facing feedback if the snippet changed or persistence fails.
    fn delete(
        &mut self,
        scope: SnippetScope,
        id: &SnippetId,
        expected: &SnippetDefinition,
    ) -> Result<bool, String>;
}

/// Fallback port used when snippet storage is not attached.
pub struct UnavailablePromptSnippets;

impl PromptSnippetPort for UnavailablePromptSnippets {
    fn load(&mut self) -> Result<EffectiveSnippetCatalog, String> {
        Err("Prompt snippets are unavailable".to_owned())
    }

    fn save(
        &mut self,
        _: SnippetScope,
        _: &SnippetId,
        _: &SnippetDefinition,
        _: Option<&SnippetDefinition>,
    ) -> Result<(), SnippetSaveError> {
        Err(SnippetSaveError::Failed(
            "Prompt snippets are unavailable".to_owned(),
        ))
    }

    fn delete(
        &mut self,
        _: SnippetScope,
        _: &SnippetId,
        _: &SnippetDefinition,
    ) -> Result<bool, String> {
        Err("Prompt snippets are unavailable".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_prompt_snippets_reports_safe_errors() {
        let mut port = UnavailablePromptSnippets;
        let id = SnippetId::new("review").expect("id");
        let def = SnippetDefinition {
            title: "Review".into(),
            body: "Check diff".into(),
        };
        assert_eq!(port.load(), Err("Prompt snippets are unavailable".into()));
        assert_eq!(
            port.save(SnippetScope::Workspace, &id, &def, None),
            Err(SnippetSaveError::Failed(
                "Prompt snippets are unavailable".to_owned()
            ))
        );
        assert_eq!(
            port.delete(SnippetScope::Global, &id, &def),
            Err("Prompt snippets are unavailable".into())
        );
    }
}
