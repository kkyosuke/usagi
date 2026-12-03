//! Prompt snippet catalog port for the human TUI.

use usagi_core::domain::prompt_snippet::{
    EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};

/// Moved into a worker; none of these methods run on the frame thread.
pub trait PromptSnippetPort: Send {
    /// Load and merge the global and workspace snippet catalogs.
    ///
    /// # Errors
    ///
    /// Returns safe user-facing feedback if a catalog cannot be read or validated.
    fn load(&mut self) -> Result<EffectiveSnippetCatalog, String>;

    /// Create (`overwrite == false`) or update (`overwrite == true`) one snippet
    /// in the chosen scope.
    ///
    /// # Errors
    ///
    /// Returns safe user-facing feedback on validation, duplicate create, or persistence errors.
    fn save(
        &mut self,
        scope: SnippetScope,
        id: &SnippetId,
        definition: &SnippetDefinition,
        overwrite: bool,
    ) -> Result<(), String>;

    /// Delete one snippet from the chosen scope. Returns `Ok(true)` if removed.
    ///
    /// # Errors
    ///
    /// Returns safe user-facing feedback when persistence fails.
    fn delete(&mut self, scope: SnippetScope, id: &SnippetId) -> Result<bool, String>;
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
        _: bool,
    ) -> Result<(), String> {
        Err("Prompt snippets are unavailable".to_owned())
    }

    fn delete(&mut self, _: SnippetScope, _: &SnippetId) -> Result<bool, String> {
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
            port.save(SnippetScope::Workspace, &id, &def, false),
            Err("Prompt snippets are unavailable".into())
        );
        assert_eq!(
            port.delete(SnippetScope::Global, &id),
            Err("Prompt snippets are unavailable".into())
        );
    }
}
