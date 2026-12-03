//! Filesystem-backed `PromptSnippetPort` adapter over `snippets.toml`.

use std::path::{Path, PathBuf};

use usagi_core::domain::prompt_snippet::{
    EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};
use usagi_core::infrastructure::snippet_catalog::{
    SnippetCatalogError, delete_snippet, load_effective, save_snippet,
};
use usagi_tui::usecase::application::snippets::PromptSnippetPort;

pub(crate) struct FsPromptSnippets {
    data_home: PathBuf,
    workspace_root: PathBuf,
}

impl FsPromptSnippets {
    pub(crate) fn new(data_home: &Path, workspace_root: &Path) -> Self {
        Self {
            data_home: data_home.to_owned(),
            workspace_root: workspace_root.to_owned(),
        }
    }
}

fn safe_error(error: &SnippetCatalogError) -> String {
    match error {
        SnippetCatalogError::AlreadyExists { scope, id } => {
            format!(
                "Snippet '{id}' already exists in {} catalog",
                scope.as_str()
            )
        }
        SnippetCatalogError::InvalidSnippet { reason, .. } => format!("Invalid snippet: {reason}"),
        SnippetCatalogError::UnsupportedVersion { version, .. } => {
            format!("Unsupported snippets.toml version ({version})")
        }
        SnippetCatalogError::TooLarge(_) => "snippets.toml exceeds 1 MiB limit".to_owned(),
        SnippetCatalogError::Symlink(_) => "Refusing symlink snippets.toml".to_owned(),
        SnippetCatalogError::Malformed { .. } => "Malformed snippets.toml".to_owned(),
        SnippetCatalogError::Lock(_) => "Snippets catalog is busy; retry".to_owned(),
        SnippetCatalogError::Io { .. } => "Failed to access snippets catalog".to_owned(),
    }
}

impl PromptSnippetPort for FsPromptSnippets {
    fn load(&mut self) -> Result<EffectiveSnippetCatalog, String> {
        load_effective(&self.data_home, &self.workspace_root).map_err(|error| safe_error(&error))
    }

    fn save(
        &mut self,
        scope: SnippetScope,
        id: &SnippetId,
        definition: &SnippetDefinition,
        overwrite: bool,
    ) -> Result<(), String> {
        save_snippet(
            &self.data_home,
            &self.workspace_root,
            scope,
            id,
            definition,
            overwrite,
        )
        .map_err(|error| safe_error(&error))
    }

    fn delete(&mut self, scope: SnippetScope, id: &SnippetId) -> Result<bool, String> {
        delete_snippet(&self.data_home, &self.workspace_root, scope, id)
            .map_err(|error| safe_error(&error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use usagi_core::infrastructure::snippet_catalog::global_catalog_path;

    fn id(raw: &str) -> SnippetId {
        SnippetId::new(raw).expect("valid id")
    }

    fn def(title: &str, body: &str) -> SnippetDefinition {
        SnippetDefinition {
            title: title.into(),
            body: body.into(),
        }
    }

    #[test]
    fn fs_prompt_snippets_crud_and_safe_error_mapping() {
        let home = tempdir().expect("home");
        let workspace = tempdir().expect("workspace");
        let mut port = FsPromptSnippets::new(home.path(), workspace.path());

        assert_eq!(port.load().expect("empty").snippets, Vec::new());
        port.save(
            SnippetScope::Workspace,
            &id("review"),
            &def("Code Review", "Review this diff"),
            false,
        )
        .expect("save");
        let loaded = port.load().expect("loaded");
        assert_eq!(loaded.snippets.len(), 1);
        assert_eq!(loaded.snippets[0].title, "Code Review");

        let dup = port
            .save(
                SnippetScope::Workspace,
                &id("review"),
                &def("Dup", "Dup"),
                false,
            )
            .expect_err("dup");
        assert!(dup.contains("already exists"));
        assert!(!dup.contains(workspace.path().to_str().unwrap_or("")));

        assert!(
            port.delete(SnippetScope::Workspace, &id("review"))
                .expect("delete")
        );
        assert!(
            !port
                .delete(SnippetScope::Workspace, &id("review"))
                .expect("absent")
        );

        // Verify all safe_error variants omit raw host paths.
        let path = global_catalog_path(home.path());
        fs::write(&path, "version = 9\n").expect("v9");
        assert_eq!(
            port.load().expect_err("version"),
            "Unsupported snippets.toml version (9)"
        );
        fs::write(&path, "not toml = =").expect("malformed");
        assert_eq!(
            port.load().expect_err("malformed"),
            "Malformed snippets.toml"
        );
        assert_eq!(
            port.delete(SnippetScope::Global, &id("review"))
                .expect_err("malformed delete"),
            "Malformed snippets.toml"
        );

        assert_eq!(
            safe_error(&SnippetCatalogError::InvalidSnippet {
                path: path.clone(),
                id: id("a"),
                reason: "snippet title is required",
            }),
            "Invalid snippet: snippet title is required"
        );
        assert_eq!(
            safe_error(&SnippetCatalogError::TooLarge(path.clone())),
            "snippets.toml exceeds 1 MiB limit"
        );
        assert_eq!(
            safe_error(&SnippetCatalogError::Symlink(path.clone())),
            "Refusing symlink snippets.toml"
        );
        assert_eq!(
            safe_error(&SnippetCatalogError::Lock("timeout".into())),
            "Snippets catalog is busy; retry"
        );
        assert_eq!(
            safe_error(&SnippetCatalogError::Io {
                path,
                source: std::io::Error::other("disk"),
            }),
            "Failed to access snippets catalog"
        );
    }
}
