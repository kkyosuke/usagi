//! Workspace-local Agent and Memory settings persistence.

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::domain::settings::{LocalSettings, validate_env_limits};
use crate::infrastructure::paths::{RuntimeMode, project_data_dir, project_data_dir_for};
use crate::infrastructure::persistence::json_file;
use crate::infrastructure::persistence::store_lock::StoreLock;

const SETTINGS_FILE: &str = "settings.json";

/// File-backed local overrides for one workspace identity.
pub struct WorkspaceSettingsStore {
    workspace_root: PathBuf,
    dir: PathBuf,
}

impl WorkspaceSettingsStore {
    #[must_use]
    pub fn new(workspace_root: impl AsRef<Path>) -> Self {
        let workspace_root = workspace_root.as_ref().to_path_buf();
        Self {
            dir: project_data_dir(&workspace_root),
            workspace_root,
        }
    }

    /// Address a workspace settings store in an explicit runtime mode.
    ///
    /// This keeps callers that already own a channel from re-reading an
    /// unrelated ambient `USAGI_RUNTIME_MODE` value.
    #[must_use]
    pub fn new_for_mode(workspace_root: impl AsRef<Path>, mode: RuntimeMode) -> Self {
        let workspace_root = workspace_root.as_ref().to_path_buf();
        Self {
            dir: project_data_dir_for(&workspace_root, mode),
            workspace_root,
        }
    }

    /// Repository root represented by this workspace-local store.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.dir.join(SETTINGS_FILE)
    }

    /// Acquire the project store lock before a write.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be acquired.
    pub fn lock(&self) -> Result<StoreLock> {
        StoreLock::acquire(&self.dir)
    }

    /// Load local overrides; a missing file is the empty overlay.
    ///
    /// # Errors
    ///
    /// Returns an error when the settings file cannot be read or parsed.
    pub fn load(&self) -> Result<LocalSettings> {
        let settings: LocalSettings = json_file::read_versioned(&self.path())?.unwrap_or_default();
        validate_env_limits(&settings.env)?;
        Ok(settings)
    }

    /// Atomically and durably persist local overrides.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory or settings file cannot be written.
    pub fn save(&self, settings: &LocalSettings) -> Result<()> {
        validate_env_limits(&settings.env)?;
        json_file::write_versioned(&self.dir, &self.path(), settings)
    }

    /// Persist workspace defaults when no local settings file exists yet.
    ///
    /// The project lock makes concurrent initializers converge on the first
    /// complete file. Existing workspace choices are never overwritten.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock, existence check, or write fails.
    pub fn initialize(&self, settings: &LocalSettings) -> Result<()> {
        let _lock = self.lock()?;
        if self.path().try_exists()? {
            return Ok(());
        }
        self.save(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::settings::{DefaultModel, LocalSettings};
    use std::fs;

    #[test]
    fn missing_settings_are_empty_and_save_round_trips_under_lock() {
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        assert_eq!(store.load().unwrap(), LocalSettings::default());

        let settings = LocalSettings {
            default_model: Some(DefaultModel::Claude),
            ..LocalSettings::default()
        };
        let _lock = store.lock().unwrap();
        store.save(&settings).unwrap();
        assert_eq!(store.load().unwrap(), settings);
        assert!(store.path().is_file());
        assert!(store.path().parent().unwrap().join(".lock").is_file());
        assert!(
            fs::read_to_string(store.path())
                .unwrap()
                .contains("\"version\": 1")
        );
    }

    #[test]
    fn obsolete_workflow_and_team_settings_are_ignored_and_omitted_on_save() {
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        let expected = LocalSettings {
            default_model: Some(DefaultModel::Claude),
            default_branch: Some("refs/heads/main".to_owned()),
            env: [("PROJECT".to_owned(), "usagi".to_owned())]
                .into_iter()
                .collect(),
            ..LocalSettings::default()
        };
        for (work_mode, team_template) in [
            ("classic", "flat"),
            ("goal-driven", "hierarchical"),
            ("unknown", "pipeline"),
            ("classic", "reviewed"),
            ("classic", "none"),
            ("unknown", "future"),
        ] {
            let mut legacy = serde_json::to_value(&expected).unwrap();
            legacy["version"] = serde_json::json!(1);
            legacy["work_mode"] = serde_json::json!(work_mode);
            legacy["team_template"] = serde_json::json!(team_template);
            fs::create_dir_all(store.path().parent().unwrap()).unwrap();
            fs::write(store.path(), serde_json::to_vec(&legacy).unwrap()).unwrap();
            let loaded = store.load().unwrap();
            assert_eq!(loaded, expected);
            let _lock = store.lock().unwrap();
            store.save(&loaded).unwrap();
            let saved: serde_json::Value =
                serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
            assert!(saved.get("work_mode").is_none());
            assert!(saved.get("team_template").is_none());
            assert_eq!(store.load().unwrap(), expected);
        }
    }

    #[test]
    fn corrupt_settings_are_reported() {
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(store.path(), "{ broken").unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn initialize_writes_once_without_overwriting_workspace_choices() {
        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        let initial = LocalSettings {
            default_model: Some(DefaultModel::Claude),
            default_branch: Some("refs/heads/main".to_owned()),
            memory_enabled: Some(true),
            env: [("PROJECT".to_owned(), "usagi".to_owned())]
                .into_iter()
                .collect(),
        };
        store.initialize(&initial).unwrap();
        assert_eq!(store.load().unwrap(), initial);

        store.initialize(&LocalSettings::default()).unwrap();
        assert_eq!(store.load().unwrap(), initial);
    }

    #[test]
    fn explicit_mode_does_not_follow_the_ambient_process_channel() {
        let workspace = tempfile::tempdir().unwrap();
        let local = WorkspaceSettingsStore::new_for_mode(workspace.path(), RuntimeMode::Local);
        let production =
            WorkspaceSettingsStore::new_for_mode(workspace.path(), RuntimeMode::Production);

        assert_eq!(
            local.path(),
            workspace.path().join(".usagi/local/settings.json")
        );
        assert_eq!(
            production.path(),
            workspace.path().join(".usagi/settings.json")
        );
    }

    #[test]
    fn load_and_save_refuse_the_domain_env_limit() {
        use crate::domain::settings::{EnvLimitError, MAX_ENV_BINDINGS};

        let workspace = tempfile::tempdir().unwrap();
        let store = WorkspaceSettingsStore::new(workspace.path());
        let oversized = LocalSettings {
            env: (0..=MAX_ENV_BINDINGS)
                .map(|index| (format!("VALUE_{index}"), "literal".to_owned()))
                .collect(),
            ..LocalSettings::default()
        };
        let save_error = store.save(&oversized).unwrap_err();
        assert!(save_error.downcast_ref::<EnvLimitError>().is_some());
        assert!(!store.path().exists());

        fs::create_dir_all(store.path().parent().unwrap()).unwrap();
        fs::write(
            store.path(),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "env": oversized.env,
            }))
            .unwrap(),
        )
        .unwrap();
        let load_error = store.load().unwrap_err();
        assert!(load_error.downcast_ref::<EnvLimitError>().is_some());
    }
}
