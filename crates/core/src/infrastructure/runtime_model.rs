//! Workspace-owned runtime/model allowlists, session setup, and executable lookup.
//!
//! Both MCP schema publication and daemon launch admission use this module so
//! a snapshot can never become an authorization source.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use anyhow::Context as _;
use serde::Deserialize;
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::domain::settings::{AvailableModels, DefaultModel};
use crate::infrastructure::persistence::{json_file, store_lock::StoreLock};

const CONFIG_PATH: &str = ".usagi/config.toml";

/// One code-defined agent runtime exposed by daemon orchestration and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupportedAgentRuntime {
    /// Stable daemon profile ID and MCP runtime token.
    pub id: &'static str,
    /// Executable whose PATH availability gates this runtime.
    pub executable: &'static str,
}

/// The agent runtime catalog shared by daemon registration and MCP dispatch.
///
/// [`DefaultModel::ALL`] is the closed-vocabulary `SSoT`; adding a provider there
/// automatically makes it a candidate on every catalog consumer.
pub fn supported_agent_runtimes() -> impl ExactSizeIterator<Item = SupportedAgentRuntime> {
    DefaultModel::ALL
        .into_iter()
        .map(|model| SupportedAgentRuntime {
            id: model.profile_id(),
            executable: model.command(),
        })
}

/// PATH lookup boundary. Tests inject this port instead of depending on PATH.
pub trait ExecutableLocator: Send {
    /// Whether `executable` can be run from the current PATH.
    fn is_available(&self, executable: &str) -> bool;
}

/// Production PATH lookup implementation.
pub struct PathExecutableLocator;

impl ExecutableLocator for PathExecutableLocator {
    fn is_available(&self, executable: &str) -> bool {
        env::var_os("PATH").is_some_and(|paths| {
            env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(executable);
                candidate.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
        })
    }
}

/// Captures the selectable provider set without executing any provider CLI.
///
/// A provider is selectable when its CLI is installed.
///
/// Callers retain this value for their process lifetime (or replace it only on
/// an explicit refresh), so every picker and validation surface observes one
/// stable snapshot.
#[must_use]
pub fn observe_available_models(locator: &dyn ExecutableLocator) -> AvailableModels {
    AvailableModels::new(
        DefaultModel::ALL
            .into_iter()
            .filter(|model| locator.is_available(model.command())),
    )
}

#[derive(Debug, Default, Deserialize)]
struct WorkspaceConfig {
    agents: Option<BTreeMap<String, RuntimeConfig>>,
    #[serde(default)]
    session: SessionConfig,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimeConfig {
    #[serde(default)]
    models: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct SessionConfig {
    #[serde(default)]
    setup_commands: Vec<String>,
    #[serde(default)]
    cache_cleanup: crate::domain::session_cache::SessionCachePolicy,
}

/// Agent configuration read from `.usagi/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceAgentConfig {
    runtimes: BTreeMap<String, Vec<String>>,
}

impl Default for WorkspaceAgentConfig {
    fn default() -> Self {
        // A freshly initialized workspace must be able to delegate without an
        // undocumented config edit. `default` asks the selected provider CLI
        // to choose its model; availability is still checked at admission.
        Self::from_runtime_allowlists(
            supported_agent_runtimes().map(|runtime| (runtime.id, vec!["default".to_owned()])),
        )
    }
}

impl WorkspaceAgentConfig {
    /// Builds an in-memory configuration for injected callers and tests.
    #[must_use]
    pub fn from_allowlists(claude: Vec<String>, codex: Vec<String>) -> Self {
        Self::from_runtime_allowlists([("claude", claude), ("codex", codex)])
    }

    /// Builds an in-memory configuration keyed by supported runtime ID.
    #[must_use]
    pub fn from_runtime_allowlists<'a>(
        allowlists: impl IntoIterator<Item = (&'a str, Vec<String>)>,
    ) -> Self {
        Self {
            runtimes: allowlists
                .into_iter()
                .filter(|(_, models)| !models.is_empty())
                .map(|(runtime, models)| (runtime.to_owned(), models))
                .collect(),
        }
    }
    /// Read configuration. A missing file or a config without an `[agents]`
    /// table uses the product default; malformed files or an explicitly present
    /// empty `[agents]` table remain fail-closed.
    #[must_use]
    pub fn read(workspace: &Path) -> Self {
        let parsed = match read_workspace_config(workspace) {
            Ok(Some(config)) => config,
            Ok(None) => return Self::default(),
            Err(_) => return Self::empty(),
        };
        let Some(agents) = parsed.agents else {
            return Self::default();
        };
        let runtimes = agents
            .into_iter()
            .filter(|(runtime, _)| supported_agent_runtimes().any(|entry| entry.id == runtime))
            .filter_map(|(runtime, config)| {
                valid_models(config.models).map(|models| (runtime, models))
            })
            .collect();
        Self { runtimes }
    }

    /// Builds an explicit deny-all policy.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            runtimes: BTreeMap::new(),
        }
    }

    /// Models allowed for this closed-vocabulary runtime.
    #[must_use]
    pub fn models(&self, runtime: &str) -> &[String] {
        supported_agent_runtimes()
            .any(|entry| entry.id == runtime)
            .then(|| self.runtimes.get(runtime))
            .flatten()
            .map_or(&[], Vec::as_slice)
    }

    /// Whether the exact runtime/model pair is currently allowed.
    #[must_use]
    pub fn allows(&self, runtime: &str, model: &str) -> bool {
        self.models(runtime).iter().any(|allowed| allowed == model)
    }
}

/// Session configuration read from `.usagi/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceSessionConfig {
    setup_commands: Vec<String>,
    cache_cleanup: crate::domain::session_cache::SessionCachePolicy,
}

impl WorkspaceSessionConfig {
    /// Reads session configuration, defaulting to no setup commands when the
    /// file is missing, unreadable, or malformed.
    #[must_use]
    pub fn read(workspace: &Path) -> Self {
        Self::load(workspace).unwrap_or_default()
    }

    /// Reads session configuration while preserving malformed or unreadable
    /// files as errors for interactive editors.
    ///
    /// # Errors
    ///
    /// Returns an error when an existing config cannot be read or parsed.
    pub fn load(workspace: &Path) -> anyhow::Result<Self> {
        let Some(parsed) = read_workspace_config(workspace)? else {
            return Ok(Self::default());
        };
        parsed
            .session
            .cache_cleanup
            .validate()
            .map_err(anyhow::Error::msg)?;
        Ok(Self {
            setup_commands: normalize_setup_commands(parsed.session.setup_commands),
            cache_cleanup: parsed.session.cache_cleanup,
        })
    }

    /// Atomically replaces only `[session].setup_commands`, preserving all
    /// other TOML values, ordering, and comments in the workspace config.
    ///
    /// # Errors
    ///
    /// Returns an error when the config is unreadable or malformed, when
    /// `[session]` is not a table, or when the locked atomic write fails.
    pub fn save_setup_commands(workspace: &Path, setup_commands: &[String]) -> anyhow::Result<()> {
        let path = workspace.join(CONFIG_PATH);
        let _lock = StoreLock::acquire(&workspace.join(".usagi"))?;
        let mut document = match fs::read_to_string(&path) {
            Ok(text) => text
                .parse::<DocumentMut>()
                .context(format!("failed to parse {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DocumentMut::new(),
            Err(error) => {
                return Err(anyhow::Error::new(error))
                    .context(format!("failed to read {}", path.display()));
            }
        };
        if !document.contains_key("session") {
            document["session"] = Item::Table(Table::new());
        }
        let session = document["session"]
            .as_table_mut()
            .context("workspace config [session] must be a table")?;
        let mut commands = Array::new();
        for command in normalize_setup_commands(setup_commands.iter().cloned()) {
            commands.push(command);
        }
        session["setup_commands"] = value(commands);
        json_file::write_text_atomic(&path, &document.to_string())
    }

    /// Atomically replaces only `[session.cache_cleanup]`, preserving all other
    /// TOML values, ordering, and comments in the workspace config.
    ///
    /// # Errors
    ///
    /// Returns an error when `policy` fails validation, exceeds TOML signed
    /// 64-bit integer range, when the config is unreadable or malformed, when
    /// `[session]` or `[session.cache_cleanup]` is not a table, or when the
    /// locked atomic write fails.
    pub fn save_cache_cleanup(
        workspace: &Path,
        policy: &crate::domain::session_cache::SessionCachePolicy,
    ) -> anyhow::Result<()> {
        policy.validate().map_err(anyhow::Error::msg)?;
        let max_age_hours = policy
            .max_age_hours
            .map(|hours| {
                i64::try_from(hours)
                    .map_err(|_| anyhow::anyhow!("cache_cleanup max_age_hours is out of range"))
            })
            .transpose()?;
        let max_bytes = policy
            .max_bytes
            .map(|bytes| {
                i64::try_from(bytes)
                    .map_err(|_| anyhow::anyhow!("cache_cleanup max_bytes is out of range"))
            })
            .transpose()?;
        let path = workspace.join(CONFIG_PATH);
        let _lock = StoreLock::acquire(&workspace.join(".usagi"))?;
        let mut document = match fs::read_to_string(&path) {
            Ok(text) => text
                .parse::<DocumentMut>()
                .context(format!("failed to parse {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DocumentMut::new(),
            Err(error) => {
                return Err(anyhow::Error::new(error))
                    .context(format!("failed to read {}", path.display()));
            }
        };
        if !document.contains_key("session") {
            document["session"] = Item::Table(Table::new());
        }
        let session = document["session"]
            .as_table_mut()
            .context("workspace config [session] must be a table")?;
        if policy.paths.is_empty() && max_age_hours.is_none() && max_bytes.is_none() {
            session.remove("cache_cleanup");
            return json_file::write_text_atomic(&path, &document.to_string());
        }
        if !session.contains_key("cache_cleanup") {
            session["cache_cleanup"] = Item::Table(Table::new());
        }
        let cache_cleanup = session["cache_cleanup"]
            .as_table_mut()
            .context("workspace config [session.cache_cleanup] must be a table")?;
        let mut paths = Array::new();
        for entry in &policy.paths {
            let text = entry
                .to_str()
                .context("cache_cleanup paths must be valid UTF-8")?;
            paths.push(text);
        }
        cache_cleanup["paths"] = value(paths);
        match max_age_hours {
            Some(hours) => cache_cleanup["max_age_hours"] = value(hours),
            None => {
                cache_cleanup.remove("max_age_hours");
            }
        }
        match max_bytes {
            Some(bytes) => cache_cleanup["max_bytes"] = value(bytes),
            None => {
                cache_cleanup.remove("max_bytes");
            }
        }
        json_file::write_text_atomic(&path, &document.to_string())
    }

    /// Shell command lines run in order after a managed session worktree is built.
    #[must_use]
    pub fn setup_commands(&self) -> &[String] {
        &self.setup_commands
    }

    /// Retention of explicitly selected, regenerable session directories.
    #[must_use]
    pub const fn cache_cleanup(&self) -> &crate::domain::session_cache::SessionCachePolicy {
        &self.cache_cleanup
    }
}

fn read_workspace_config(workspace: &Path) -> anyhow::Result<Option<WorkspaceConfig>> {
    let path = workspace.join(CONFIG_PATH);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow::Error::new(error))
                .context(format!("failed to read {}", path.display()));
        }
    };
    toml::from_str::<WorkspaceConfig>(&text)
        .map(Some)
        .context(format!("failed to parse {}", path.display()))
}

fn normalize_setup_commands(commands: impl IntoIterator<Item = String>) -> Vec<String> {
    commands
        .into_iter()
        .filter(|command| !command.trim().is_empty())
        .collect()
}

fn valid_models(models: Vec<String>) -> Option<Vec<String>> {
    (!models.is_empty()
        && models
            .iter()
            .all(|model| !model.is_empty() && !model.chars().any(char::is_control))
        && models.iter().collect::<BTreeSet<_>>().len() == models.len())
    .then_some(models)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::domain::settings::DefaultModel;

    use super::{
        ExecutableLocator, PathExecutableLocator, WorkspaceAgentConfig, WorkspaceSessionConfig,
        observe_available_models, supported_agent_runtimes,
    };
    use tempfile::tempdir;

    #[test]
    fn session_cache_config_is_opt_in_and_preserved_by_setup_editor() {
        let workspace = tempdir().unwrap();
        assert_eq!(
            WorkspaceSessionConfig::read(workspace.path())
                .cache_cleanup()
                .paths,
            [] as [std::path::PathBuf; 0]
        );
        std::fs::create_dir(workspace.path().join(".usagi")).unwrap();
        let path = workspace.path().join(".usagi/config.toml");
        std::fs::write(&path, "[session.cache_cleanup]\npaths = ['target', 'node_modules']\nmax_age_hours = 168\nmax_bytes = 10737418240\n").unwrap();
        let config = WorkspaceSessionConfig::load(workspace.path()).unwrap();
        assert_eq!(
            config.cache_cleanup().paths,
            [std::path::PathBuf::from("target"), "node_modules".into()]
        );
        assert_eq!(config.cache_cleanup().max_bytes, Some(10_737_418_240));
        WorkspaceSessionConfig::save_setup_commands(workspace.path(), &["setup".into()]).unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .cache_cleanup(),
            config.cache_cleanup()
        );
        std::fs::write(
            &path,
            "[session.cache_cleanup]\npaths = ['../outside']\nmax_bytes = 1\n",
        )
        .unwrap();
        assert!(WorkspaceSessionConfig::load(workspace.path()).is_err());
        assert_eq!(
            WorkspaceSessionConfig::read(workspace.path())
                .cache_cleanup()
                .paths,
            [] as [std::path::PathBuf; 0]
        );
    }

    #[test]
    fn reader_admits_only_well_formed_runtime_specific_allowlists() {
        let injected =
            WorkspaceAgentConfig::from_allowlists(vec!["opus".into()], vec!["gpt-5".into()]);
        assert!(injected.allows("claude", "opus"));
        assert!(injected.allows("codex", "gpt-5"));
        let injected_agy =
            WorkspaceAgentConfig::from_runtime_allowlists([("agy", vec!["gemini-model".into()])]);
        assert!(injected_agy.allows("agy", "gemini-model"));

        let workspace = tempdir().unwrap();
        std::fs::create_dir(workspace.path().join(".usagi")).unwrap();
        std::fs::write(
            workspace.path().join(".usagi/config.toml"),
            "[session]\nsetup_commands = [\"first\", \"  \", \"second\"]\n[agents.claude]\nmodels = [\"sonnet\"]\n[agents.codex]\nmodels = [\"\", \"gpt\"]\n[agents.agy]\nmodels = [\"gemini-model\"]\n",
        )
        .unwrap();
        let config = WorkspaceAgentConfig::read(workspace.path());
        assert!(config.allows("claude", "sonnet"));
        assert!(!config.allows("claude", "opus"));
        assert_eq!(config.models("codex"), [] as [String; 0]);
        assert!(config.allows("agy", "gemini-model"));
        assert_eq!(
            WorkspaceSessionConfig::read(workspace.path()).setup_commands(),
            ["first", "second"]
        );

        let missing = WorkspaceAgentConfig::read(workspace.path().join("missing").as_path());
        for runtime in supported_agent_runtimes() {
            assert!(missing.allows(runtime.id, "default"));
        }
        assert_eq!(
            WorkspaceSessionConfig::read(workspace.path().join("missing").as_path())
                .setup_commands(),
            [] as [String; 0]
        );
        std::fs::write(workspace.path().join(".usagi/config.toml"), "not = [toml").unwrap();
        assert_eq!(
            WorkspaceAgentConfig::read(workspace.path()).models("claude"),
            [] as [String; 0]
        );
        assert_eq!(
            WorkspaceSessionConfig::read(workspace.path()).setup_commands(),
            [] as [String; 0]
        );
        std::fs::remove_file(workspace.path().join(".usagi/config.toml")).unwrap();
        std::fs::create_dir(workspace.path().join(".usagi/config.toml")).unwrap();
        assert_eq!(
            WorkspaceAgentConfig::read(workspace.path()).models("claude"),
            [] as [String; 0]
        );
        assert!(WorkspaceSessionConfig::load(workspace.path()).is_err());
        assert!(
            WorkspaceSessionConfig::save_setup_commands(
                workspace.path(),
                &["cargo test".to_owned()]
            )
            .is_err()
        );
        assert_eq!(config.models("unknown"), [] as [String; 0]);
    }

    #[test]
    fn session_setup_writer_preserves_other_toml_and_round_trips_atomically() {
        let workspace = tempdir().unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .setup_commands(),
            [] as [String; 0]
        );
        WorkspaceSessionConfig::save_setup_commands(
            workspace.path(),
            &["npm install".to_owned(), "  ".to_owned()],
        )
        .unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .setup_commands(),
            ["npm install"]
        );
        let session_only_agents = WorkspaceAgentConfig::read(workspace.path());
        for runtime in supported_agent_runtimes() {
            assert!(
                session_only_agents.allows(runtime.id, "default"),
                "saving [session] without [agents] must keep default allowlist for {}",
                runtime.id
            );
        }

        let path = workspace.path().join(".usagi/config.toml");
        std::fs::write(&path, "[agents]\n").unwrap();
        for runtime in supported_agent_runtimes() {
            assert!(
                !WorkspaceAgentConfig::read(workspace.path()).allows(runtime.id, "default"),
                "explicit empty [agents] table must remain fail-closed for {}",
                runtime.id
            );
        }
        std::fs::write(&path, "[agents.unknown]\nmodels = [\"m1\"]\n").unwrap();
        assert_eq!(
            WorkspaceAgentConfig::read(workspace.path()),
            WorkspaceAgentConfig::empty()
        );
        std::fs::write(
            &path,
            "# keep this comment\n[agents.claude]\nmodels = [\"sonnet\"]\n\n[session]\n# setup note\nsetup_commands = [\"old\"]\n",
        )
        .unwrap();
        WorkspaceSessionConfig::save_setup_commands(
            workspace.path(),
            &["cargo fetch".to_owned(), "cargo test".to_owned()],
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"));
        assert!(text.contains("# setup note"));
        assert!(text.contains("models = [\"sonnet\"]"));
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .setup_commands(),
            ["cargo fetch", "cargo test"]
        );
        assert!(WorkspaceAgentConfig::read(workspace.path()).allows("claude", "sonnet"));
    }

    #[test]
    fn session_setup_writer_rejects_malformed_or_non_table_session_without_overwriting() {
        let workspace = tempdir().unwrap();
        let dir = workspace.path().join(".usagi");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");

        for source in ["not = [toml", "session = \"invalid\"\n"] {
            std::fs::write(&path, source).unwrap();
            assert!(WorkspaceSessionConfig::load(workspace.path()).is_err());
            assert!(
                WorkspaceSessionConfig::save_setup_commands(
                    workspace.path(),
                    &["cargo test".to_owned()]
                )
                .is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
    }

    #[test]
    fn runtime_catalog_uses_profile_ids_and_executables_from_the_model_ssot() {
        let actual = supported_agent_runtimes()
            .map(|runtime| (runtime.id, runtime.executable))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            vec![("claude", "claude"), ("codex", "codex"), ("agy", "agy"),]
        );
    }

    #[test]
    fn availability_snapshot_uses_the_locator_once_per_provider() {
        use std::sync::Mutex;

        struct RecordingLocator(Mutex<Vec<String>>);
        impl ExecutableLocator for RecordingLocator {
            fn is_available(&self, executable: &str) -> bool {
                self.0.lock().unwrap().push(executable.to_owned());
                executable == "codex"
            }
        }

        let locator = RecordingLocator(Mutex::new(Vec::new()));
        let available = observe_available_models(&locator);
        assert_eq!(
            available.iter().collect::<Vec<_>>(),
            vec![DefaultModel::OpenAi]
        );
        assert_eq!(*locator.0.lock().unwrap(), ["claude", "codex", "agy"]);
    }

    #[test]
    fn path_locator_finds_files_on_path_and_rejects_missing_names() {
        let _guard = crate::test_support::process_env_guard();
        let bin = tempdir().unwrap();
        std::fs::write(bin.path().join("usagi-test-runtime"), "").unwrap();
        std::fs::write(bin.path().join("not-executable"), "").unwrap();
        std::fs::set_permissions(
            bin.path().join("usagi-test-runtime"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let previous_path = std::env::var_os("PATH").expect("test process has PATH");
        unsafe {
            std::env::set_var("PATH", bin.path());
        }

        let locator = PathExecutableLocator;
        assert!(locator.is_available("usagi-test-runtime"));
        assert!(!locator.is_available("not-executable"));
        assert!(!locator.is_available("absent-runtime"));

        unsafe {
            std::env::set_var("PATH", previous_path);
        }
    }

    #[test]
    fn save_cache_cleanup_preserves_other_toml_and_validates_bounds() {
        use crate::domain::session_cache::SessionCachePolicy;

        let workspace = tempdir().unwrap();
        let policy = SessionCachePolicy {
            paths: vec!["target".into(), "node_modules".into()],
            max_age_hours: Some(168),
            max_bytes: Some(10_737_418_240),
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &policy).unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .cache_cleanup(),
            &policy
        );

        // Existing comments, [agents], and setup_commands survive cache_cleanup edits.
        let path = workspace.path().join(".usagi/config.toml");
        std::fs::write(
            &path,
            "# keep comment\n[agents.claude]\nmodels = ['claude-sonnet-4-6']\n\n[session]\nsetup_commands = ['cargo fetch']\n",
        )
        .unwrap();
        let age_only = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: Some(72),
            max_bytes: None,
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &age_only).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# keep comment"));
        let loaded = WorkspaceSessionConfig::load(workspace.path()).unwrap();
        assert_eq!(loaded.setup_commands(), &["cargo fetch"]);
        assert_eq!(loaded.cache_cleanup(), &age_only);

        // Switching from max_age_hours to max_bytes clears max_age_hours.
        let bytes_only = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: None,
            max_bytes: Some(500),
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &bytes_only).unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .cache_cleanup(),
            &bytes_only
        );

        // Empty paths with a threshold still persists the threshold rather than clearing the table.
        let threshold_only = SessionCachePolicy {
            paths: Vec::new(),
            max_age_hours: Some(24),
            max_bytes: None,
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &threshold_only).unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .cache_cleanup(),
            &threshold_only
        );

        // Saving default empty policy removes [session.cache_cleanup] cleanly.
        WorkspaceSessionConfig::save_cache_cleanup(
            workspace.path(),
            &SessionCachePolicy::default(),
        )
        .unwrap();
        assert_eq!(
            WorkspaceSessionConfig::load(workspace.path())
                .unwrap()
                .cache_cleanup(),
            &SessionCachePolicy::default()
        );
    }

    #[test]
    fn save_cache_cleanup_rejects_invalid_overflow_and_malformed_toml() {
        use crate::domain::session_cache::SessionCachePolicy;

        let workspace = tempdir().unwrap();
        let path = workspace.path().join(".usagi/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let age_only = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: Some(72),
            max_bytes: None,
        };

        // Invalid policy & TOML i64 overflow are rejected before modifying config.
        let invalid = SessionCachePolicy {
            paths: vec!["../outside".into()],
            max_age_hours: Some(24),
            max_bytes: None,
        };
        assert!(WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &invalid).is_err());
        let overflow_age = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: Some(u64::MAX),
            max_bytes: None,
        };
        assert!(
            WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &overflow_age).is_err()
        );
        let overflow_bytes = SessionCachePolicy {
            paths: vec!["target".into()],
            max_age_hours: None,
            max_bytes: Some(u64::MAX),
        };
        assert!(
            WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &overflow_bytes).is_err()
        );

        // Malformed TOML or non-table [session] / [session.cache_cleanup] fail closed.
        for bad_source in [
            "session = [\n",
            "session = 'not-a-table'\n",
            "[session]\ncache_cleanup = 'not-a-table'\n",
        ] {
            std::fs::write(&path, bad_source).unwrap();
            assert!(
                WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &age_only).is_err()
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad_source);
        }

        // Unreadable config path (directory instead of file) fails closed at read time.
        let dir_ws = tempdir().unwrap();
        std::fs::create_dir_all(dir_ws.path().join(".usagi/config.toml")).unwrap();
        let read_err = WorkspaceSessionConfig::save_cache_cleanup(dir_ws.path(), &age_only)
            .unwrap_err()
            .to_string();
        assert!(read_err.contains("failed to read"), "{read_err}");

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let bad_utf8 = SessionCachePolicy {
                paths: vec![std::path::PathBuf::from(OsStr::from_bytes(b"cache-\xff"))],
                max_age_hours: Some(24),
                max_bytes: None,
            };
            assert!(
                WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &bad_utf8).is_err()
            );
        }
    }

    #[test]
    fn save_cache_cleanup_preserves_section_when_only_limits_are_set() {
        use crate::domain::session_cache::SessionCachePolicy;

        let workspace = tempdir().unwrap();
        let bytes_only = SessionCachePolicy {
            paths: Vec::new(),
            max_age_hours: None,
            max_bytes: Some(4096),
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &bytes_only).unwrap();
        let saved = WorkspaceSessionConfig::read(workspace.path());
        assert_eq!(saved.cache_cleanup(), &bytes_only);
        assert!(
            std::fs::read_to_string(workspace.path().join(".usagi/config.toml"))
                .unwrap()
                .contains("max_bytes = 4096")
        );

        let age_only = SessionCachePolicy {
            paths: Vec::new(),
            max_age_hours: Some(12),
            max_bytes: None,
        };
        WorkspaceSessionConfig::save_cache_cleanup(workspace.path(), &age_only).unwrap();
        let saved = WorkspaceSessionConfig::read(workspace.path());
        assert_eq!(saved.cache_cleanup(), &age_only);
        assert!(
            std::fs::read_to_string(workspace.path().join(".usagi/config.toml"))
                .unwrap()
                .contains("max_age_hours = 12")
        );

        WorkspaceSessionConfig::save_cache_cleanup(
            workspace.path(),
            &SessionCachePolicy::default(),
        )
        .unwrap();
        assert!(
            !std::fs::read_to_string(workspace.path().join(".usagi/config.toml"))
                .unwrap()
                .contains("cache_cleanup")
        );
    }
}
