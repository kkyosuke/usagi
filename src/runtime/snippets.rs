//! Filesystem-backed `PromptSnippetPort` adapter over `snippets.toml`.

use std::path::{Path, PathBuf};

use usagi_core::domain::prompt_snippet::{
    EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};
use usagi_core::infrastructure::snippet_catalog::{
    SnippetCatalogError, delete_snippet, load_effective, save_snippet,
};
use usagi_tui::usecase::application::snippets::{PromptSnippetPort, SnippetSaveError};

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
        SnippetCatalogError::Conflict => {
            "Snippet changed. Esc then Ctrl-O e to refresh.".to_owned()
        }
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
        expected: Option<&SnippetDefinition>,
    ) -> Result<(), SnippetSaveError> {
        save_snippet(
            &self.data_home,
            &self.workspace_root,
            scope,
            id,
            definition,
            expected,
        )
        .map_err(|error| match error {
            SnippetCatalogError::Conflict => SnippetSaveError::Conflict,
            other => SnippetSaveError::Failed(safe_error(&other)),
        })
    }

    fn delete(
        &mut self,
        scope: SnippetScope,
        id: &SnippetId,
        expected: &SnippetDefinition,
    ) -> Result<bool, String> {
        delete_snippet(&self.data_home, &self.workspace_root, scope, id, expected)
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
    fn stale_global_edits_cannot_replace_or_delete_another_workspaces_update() {
        let home = tempdir().unwrap();
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let mut a = FsPromptSnippets::new(home.path(), first.path());
        let mut b = FsPromptSnippets::new(home.path(), second.path());
        let scope = SnippetScope::Global;
        let id = id("review");
        a.save(scope, &id, &def("Review", "original"), None)
            .unwrap();
        let loaded = a.load().unwrap().snippets.pop().unwrap();
        let original = def(&loaded.title, &loaded.body);
        let newer = def("Review", "newer");
        let draft = def("My review", "draft");
        b.save(scope, &id, &newer, Some(&original)).unwrap();
        assert_eq!(
            a.save(scope, &id, &draft, Some(&original)),
            Err(SnippetSaveError::Conflict)
        );
        assert_eq!(
            a.delete(scope, &id, &original).unwrap_err(),
            "Snippet changed. Esc then Ctrl-O e to refresh."
        );
        assert_eq!(b.load().unwrap().snippets[0].body, "newer");
        assert!(b.delete(scope, &id, &newer).unwrap());
        assert_eq!(
            a.save(scope, &id, &draft, Some(&original)),
            Err(SnippetSaveError::Conflict)
        );
        assert_eq!(a.load().unwrap().snippets, Vec::new());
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
            None,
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
                None,
            )
            .expect_err("dup");
        assert_eq!(
            dup,
            SnippetSaveError::Failed("Snippet 'review' already exists in workspace catalog".into())
        );

        let expected = def("Code Review", "Review this diff");
        assert!(
            port.delete(SnippetScope::Workspace, &id("review"), &expected)
                .expect("delete")
        );
        assert!(
            !port
                .delete(SnippetScope::Workspace, &id("review"), &expected)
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
            port.delete(SnippetScope::Global, &id("review"), &expected)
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
