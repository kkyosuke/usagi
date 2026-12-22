//! Settings read/write boundary shared by settings clients and their backend.

use std::{io, path::Path};

use crate::domain::settings::{EnvBindings, LocalSettings, Settings};

/// The persistence target selected by the Config entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsScope {
    /// Per-user Theme and modal settings plus defaults copied into new
    /// workspaces for Agent and Memory.
    Global,
    /// Agent, Base branch, and Memory settings local to the current workspace.
    Workspace,
}

/// Read and write settings without coupling clients to a storage backend.
///
/// Implementations own scope-to-storage resolution. Callers retain their draft
/// when [`save`](Self::save) fails so an error remains safe to retry.
pub trait SettingsPort: Send {
    /// Whether writes should be moved to a worker while an interactive client
    /// keeps painting. In-memory adapters retain the synchronous default.
    fn background_operations(&self) -> bool {
        false
    }

    /// Select the workspace identity used for subsequent workspace-scope reads
    /// and writes. Stateless embedders may keep the default no-op.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend cannot resolve the workspace scope.
    fn select_workspace(&mut self, _workspace_root: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Load the saved settings for `scope`.
    ///
    /// The environment editor replaces the entire map, so return only the
    /// bindings stored in this scope even when other fields inherit defaults.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend cannot read the selected scope.
    fn read(&mut self, scope: SettingsScope) -> io::Result<Settings>;

    /// Persist `settings` in `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend cannot save the selected scope.
    fn save(&mut self, scope: SettingsScope, settings: &Settings) -> io::Result<()>;

    /// Merge the main Config form's edits and return the resulting view.
    /// Persistent adapters must hold the scope lock across this operation
    /// and apply workspace edits to the raw local overrides.
    ///
    /// # Errors
    ///
    /// Returns an error if the latest settings cannot be read or saved.
    fn save_config(
        &mut self,
        scope: SettingsScope,
        saved: &Settings,
        draft: &Settings,
    ) -> io::Result<Settings> {
        let latest = self.read(scope)?;
        let merged = match scope {
            SettingsScope::Global => latest.with_config_changes(Some(saved), draft),
            SettingsScope::Workspace => {
                // In-memory ports expose one flat snapshot per scope. Clear
                // its old ref before applying a switch to current checkout.
                let local = LocalSettings::from(&latest).with_config_changes(Some(saved), draft);
                Settings {
                    default_branch: None,
                    ..latest
                }
                .with_local(&local)
            }
        };
        self.save(scope, &merged)?;
        Ok(merged)
    }

    /// Persist only the environment bindings owned by `scope`.
    ///
    /// Config uses this narrow operation for its environment editor so saving a
    /// Theme or Agent draft cannot roll back an environment change made after
    /// the Config screen opened. Backends with merge-on-save semantics should
    /// override this method and hold their scope lock across read-modify-write.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected scope cannot be read or saved.
    fn save_environment(
        &mut self,
        scope: SettingsScope,
        environment: &EnvBindings,
    ) -> io::Result<()> {
        let mut settings = self.read(scope)?;
        settings.env.clone_from(environment);
        self.save(scope, &settings)
    }

    /// Load commands run after creating a session worktree in the selected
    /// workspace. Stateless adapters default to an empty workspace config.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected workspace config cannot be read.
    fn read_workspace_setup_commands(&mut self) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Replace the commands run after creating a session worktree in the
    /// selected workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when this adapter cannot persist workspace config.
    fn save_workspace_setup_commands(&mut self, _commands: &[String]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "workspace session setup is unavailable",
        ))
    }

    /// Load the configured regenerable session cache cleanup policy for the
    /// selected workspace. Stateless adapters default to cleanup disabled.
    ///
    /// # Errors
    ///
    /// Returns an error when the selected workspace config cannot be read.
    fn read_workspace_cache_cleanup(
        &mut self,
    ) -> io::Result<crate::domain::session_cache::SessionCachePolicy> {
        Ok(crate::domain::session_cache::SessionCachePolicy::default())
    }

    /// Replace the configured regenerable session cache cleanup policy for the
    /// selected workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when this adapter cannot persist workspace config.
    fn save_workspace_cache_cleanup(
        &mut self,
        _policy: &crate::domain::session_cache::SessionCachePolicy,
    ) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "workspace cache cleanup is unavailable",
        ))
    }
}

/// Resolve settings for a Home entry without allowing a damaged preference
/// file to prevent the workspace from opening. Workspace Agent, Base branch,
/// and Memory values are applied over global Theme and modal settings. Failures
/// fall back to the readable global value, then to domain defaults.
pub fn read_for_workspace_entry(port: &mut dyn SettingsPort) -> Settings {
    port.read(SettingsScope::Workspace)
        .or_else(|_| port.read(SettingsScope::Global))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::settings::{ModalSelectionMode, Theme};

    struct FakePort {
        workspace: io::Result<Settings>,
        global: io::Result<Settings>,
    }

    impl SettingsPort for FakePort {
        fn read(&mut self, scope: SettingsScope) -> io::Result<Settings> {
            let result = match scope {
                SettingsScope::Global => &self.global,
                SettingsScope::Workspace => &self.workspace,
            };
            result
                .as_ref()
                .cloned()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))
        }

        fn save(&mut self, scope: SettingsScope, settings: &Settings) -> io::Result<()> {
            match scope {
                SettingsScope::Global => self.global = Ok(settings.clone()),
                SettingsScope::Workspace => self.workspace = Ok(settings.clone()),
            }
            Ok(())
        }
    }

    #[test]
    fn workspace_entry_prefers_effective_then_global_then_defaults() {
        let effective = Settings {
            modal_selection_mode: ModalSelectionMode::Prompt,
            ..Settings::default()
        };
        let global = Settings {
            theme: Theme::Dark,
            ..Settings::default()
        };
        let mut readable = FakePort {
            workspace: Ok(effective.clone()),
            global: Ok(global.clone()),
        };
        assert_eq!(read_for_workspace_entry(&mut readable), effective);
        let environment = [("RUST_LOG".to_owned(), "debug".to_owned())]
            .into_iter()
            .collect();
        readable
            .save_environment(SettingsScope::Global, &environment)
            .unwrap();
        assert_eq!(readable.global.as_ref().unwrap().env, environment);
        readable
            .save(SettingsScope::Workspace, &Settings::default())
            .unwrap();
        assert_eq!(
            readable.read_workspace_setup_commands().unwrap(),
            [] as [String; 0]
        );
        assert_eq!(
            readable
                .save_workspace_setup_commands(&["cargo test".to_owned()])
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            readable.read_workspace_cache_cleanup().unwrap(),
            crate::domain::session_cache::SessionCachePolicy::default()
        );
        assert_eq!(
            readable
                .save_workspace_cache_cleanup(
                    &crate::domain::session_cache::SessionCachePolicy::default()
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(readable.workspace.as_ref().unwrap(), &Settings::default());
        readable
            .save(SettingsScope::Global, &Settings::default())
            .unwrap();

        let mut broken_local = FakePort {
            workspace: Err(io::Error::other("corrupt local settings")),
            global: Ok(global.clone()),
        };
        assert_eq!(read_for_workspace_entry(&mut broken_local), global);

        let mut broken_both = FakePort {
            workspace: Err(io::Error::other("corrupt local settings")),
            global: Err(io::Error::other("corrupt global settings")),
        };
        assert_eq!(
            read_for_workspace_entry(&mut broken_both),
            Settings::default()
        );
    }
}
