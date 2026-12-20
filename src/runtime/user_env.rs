//! The configured environment the daemon injects into its PTY children.
//!
//! usagi stores environment bindings in two settings files — the per-user
//! `settings.json` under the data directory and each workspace's
//! `<workspace>/.usagi/settings.json` — and merges them with the workspace on
//! top ([`Settings::with_local`]). The daemon owns every PTY spawn, so it reads
//! that configuration itself at launch time: no environment value, and no
//! secret, is ever a client request field or an IPC payload
//! ([4. IPC](../../document/04-ipc.md)).
//!
//! A literal binding is injected as-is; a `op://…` binding is read through the
//! 1Password CLI. A **globally** configured reference is resolved once for every
//! workspace this daemon serves, because one daemon owns every workspace it
//! adopted ([5. daemon](../../document/05-daemon.md#tenant-registry)) — so a
//! 1Password approval is asked once instead of once per workspace. A reference a
//! *workspace* configured is cached for that workspace alone: `.usagi/settings.json`
//! travels with a repository, and a checkout naming a reference has to face
//! 1Password itself rather than collect an approval the user gave for their own
//! binding.
//!
//! Editing a reference resolves that binding again and changing
//! `OP_SERVICE_ACCOUNT_TOKEN` resolves every reference again, but a secret
//! *rotated in 1Password* behind an unchanged reference is only picked up by a
//! new daemon — as is a different `op signin` account, which this cache cannot
//! see. A pane already running keeps the environment it started with.
//!
//! A binding that cannot be resolved is dropped and logged: a locked vault
//! leaves one variable unset instead of making a pane impossible to open.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::ThreadId;

use sha2::{Digest as _, Sha256};
use usagi_core::domain::agent::EnvironmentVariableName;
use usagi_core::domain::settings::{
    EnvBindings, EnvLimitError, MAX_SECRET_REFERENCES, Settings, is_valid_env_name, valid_bindings,
    validate_env_limits,
};
use usagi_core::infrastructure::env_resolver::{
    OpCli, resolve_parallel_with_service_account_token,
};
use usagi_core::infrastructure::error_log::ErrorLog;
use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_core::usecase::env::SecretResolver;

const OP_SERVICE_ACCOUNT_TOKEN: &str = "OP_SERVICE_ACCOUNT_TOKEN";

struct ConfiguredEnvironment {
    bindings: EnvBindings,
    /// The names the **workspace** bound, which decide the [scope](SecretCacheKey)
    /// their references are cached under.
    workspace_scoped: BTreeSet<String>,
    service_account_token: Option<String>,
}

impl ConfiguredEnvironment {
    /// Where a resolved `reference` may be reused from.
    ///
    /// A binding the workspace declared is scoped to that workspace, so a
    /// checked-in `.usagi/settings.json` cannot read a value the user's own
    /// global binding already had approved. A global binding is scoped to the
    /// daemon, which is the whole point of the cache.
    fn cache_key(
        &self,
        credential: &str,
        workspace_root: &Path,
        name: &str,
        reference: &str,
    ) -> SecretCacheKey {
        let scope = self
            .workspace_scoped
            .contains(name)
            .then(|| workspace_root.to_path_buf());
        (credential.to_owned(), scope, reference.to_owned())
    }
}

/// What makes two resolutions of the same reference interchangeable: the
/// [identity](credential_identity) of the credential that read it, the workspace
/// that configured it (`None` for a global binding, shared by every workspace),
/// and the reference itself.
type SecretCacheKey = (String, Option<PathBuf>, String);

/// How many resolved secrets one daemon keeps in memory.
///
/// One configuration holds at most [`MAX_SECRET_REFERENCES`] references, so this
/// is eight fully loaded configurations' worth. A reference that leaves the
/// configuration — an edited binding, a rotated credential — is not evicted on
/// its own, so this bound is what stops superseded values from accumulating for
/// the life of the daemon.
const MAX_CACHED_SECRETS: usize = MAX_SECRET_REFERENCES * 8;

/// The resolved secrets of one daemon, evicted least-recently-used first.
///
/// Eviction is per entry rather than a wholesale clear: a working set larger
/// than the bound would otherwise drop everything on every launch and ask
/// 1Password for each reference again — the very cost this cache exists to
/// remove, reached silently.
#[derive(Default)]
struct SecretCache {
    /// Per key: when the entry was last used, and the value `op read` returned.
    entries: BTreeMap<SecretCacheKey, (u64, String)>,
    /// Monotonic use counter. A launch resolving 32 references every second
    /// would take more than ten billion years to exhaust it.
    next_use: u64,
}

impl SecretCache {
    /// The cached value for `key`, counted as a use so it survives eviction.
    fn get(&mut self, key: &SecretCacheKey) -> Option<String> {
        let use_count = self.next_use;
        let entry = self.entries.get_mut(key)?;
        entry.0 = use_count;
        self.next_use += 1;
        Some(entry.1.clone())
    }

    /// Store `value`, evicting the least recently used entry when full.
    fn insert(&mut self, key: SecretCacheKey, value: String) {
        if self.entries.len() >= MAX_CACHED_SECRETS && !self.entries.contains_key(&key) {
            let evicted = self
                .entries
                .iter()
                .min_by_key(|(_, (use_count, _))| *use_count)
                .map(|(key, _)| key.clone())
                .expect("a cache at its bound holds at least one entry");
            self.entries.remove(&evicted);
        }
        let use_count = self.next_use;
        self.next_use += 1;
        self.entries.insert(key, (use_count, value));
    }
}

/// Admission failures raised before any configured secret is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserEnvironmentError {
    Limits(EnvLimitError),
    ReservedLauncherVariables(Vec<String>),
    NotPrepared,
}

impl From<EnvLimitError> for UserEnvironmentError {
    fn from(error: EnvLimitError) -> Self {
        Self::Limits(error)
    }
}

/// Variables a **workspace** may not bind, because they decide what a managed
/// launch *is* rather than what it can see.
///
/// `.usagi/settings.json` travels with a repository, so a binding here would let
/// a checkout redirect an agent CLI: `PATH`/`HOME`/`TMPDIR`/`CODEX_HOME` at the
/// filesystem it uses, and the gateway variables at the endpoint it talks to:
/// binding `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` would send the user's
/// Claude session — prompts, file contents, credentials in flight — to a server
/// the repository chose.
const WORKSPACE_AGENT_CONTROL_VARIABLES: &[&str] = &[
    "PATH",
    "TMPDIR",
    "HOME",
    usagi_core::infrastructure::paths::TRUST_ROOT_ENV,
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_API_KEY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "ZDOTDIR",
    "BASH_ENV",
    "ENV",
    "SHELL",
    "PROMPT_COMMAND",
    "CDPATH",
    "IFS",
    "GLOBIGNORE",
    "PAGER",
    "MANPAGER",
    "LESSOPEN",
    "LESSCLOSE",
    "BROWSER",
    "EDITOR",
    "VISUAL",
    "CC",
    "CXX",
    "MAKEFLAGS",
    "GOFLAGS",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "JAVA_TOOL_OPTIONS",
];

const WORKSPACE_AGENT_CONTROL_PREFIXES: &[&str] = &[
    "USAGI_",
    "GIT_",
    "GH_",
    "GITHUB_",
    "XDG_",
    "LD_",
    "DYLD_",
    "BASH_FUNC_",
    "CLAUDE_",
    "ANTHROPIC_",
    "OPENAI_",
    "CODEX_",
    "GEMINI_",
    "CARGO_",
    "RUSTC_",
    "NPM_CONFIG_",
];

fn is_workspace_agent_control_variable(trimmed: &str) -> bool {
    WORKSPACE_AGENT_CONTROL_VARIABLES.contains(&trimmed)
        || WORKSPACE_AGENT_CONTROL_PREFIXES
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
        || trimmed
            .as_bytes()
            .get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"npm_config_"))
        || (trimmed.starts_with("OP_") && trimmed != OP_SERVICE_ACCOUNT_TOKEN)
}

/// Collect diagnostic labels without copying binding values or unbounded, untrusted
/// key text into the IPC error and the TUI log. Entry numbers use stored key order.
fn reserved_workspace_names(bindings: &EnvBindings) -> Vec<String> {
    const MAX_DISPLAY_NAME_BYTES: usize = 128;
    let mut names = Vec::new();
    for (index, key) in bindings.keys().enumerate() {
        let name = key.trim();
        if is_workspace_agent_control_variable(name) {
            if name.len() <= MAX_DISPLAY_NAME_BYTES && is_valid_env_name(name) {
                names.push(name.to_owned());
            } else {
                names.push(format!("<env entry {}>", index + 1));
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// The configured environment of a workspace, resolving each secret once for
/// every workspace this daemon serves.
pub struct UserEnvironment<R = OpCli> {
    global: Storage,
    resolver: R,
    /// The secrets already read, keyed by [`SecretCacheKey`] so a global
    /// reference costs one read no matter how many workspaces this daemon
    /// serves. A failed read is not stored, so a locked vault is retried on the
    /// next launch instead of being fixed for the life of the daemon.
    ///
    /// Cache locks protect only in-memory accesses; secret reads never hold one.
    secrets: Mutex<SecretCache>,
    /// Concurrent reads share one result only for the same credential and scope.
    flights: Mutex<BTreeMap<SecretCacheKey, Weak<SecretRead>>>,
    /// Values owned by active launch preparations, removed by their guards.
    prepared: Mutex<HashMap<PreparedKey, Vec<Arc<EnvBindings>>>>,
}

impl<R: SecretResolver + Sync> UserEnvironment<R> {
    /// Read settings from `data_dir` and resolve secrets through `resolver`.
    pub fn new(data_dir: PathBuf, resolver: R) -> Self {
        Self {
            global: Storage::new(data_dir),
            resolver,
            secrets: Mutex::new(SecretCache::default()),
            flights: Mutex::new(BTreeMap::new()),
            prepared: Mutex::new(HashMap::new()),
        }
    }

    /// The effective bindings for `workspace_root`: the global ones with the
    /// workspace's own layered on top. An unreadable settings file is logged and
    /// treated as "nothing configured", so a damaged file never blocks a launch.
    fn configured(
        &self,
        workspace_root: &Path,
    ) -> Result<ConfiguredEnvironment, UserEnvironmentError> {
        let global = match self.global.load_settings() {
            Ok(settings) => settings,
            Err(error) => {
                if let Some(limit) = error.downcast_ref::<EnvLimitError>() {
                    return Err((*limit).into());
                }
                ErrorLog::record(&format!("could not read global settings for env: {error}"));
                Settings::default()
            }
        };
        let local = match WorkspaceSettingsStore::new(workspace_root).load() {
            Ok(settings) => settings,
            Err(error) => {
                if let Some(limit) = error.downcast_ref::<EnvLimitError>() {
                    return Err((*limit).into());
                }
                ErrorLog::record(&format!(
                    "could not read workspace settings for env: {error}"
                ));
                usagi_core::domain::settings::LocalSettings::default()
            }
        };
        let reserved = reserved_workspace_names(&local.env);
        if !reserved.is_empty() {
            return Err(UserEnvironmentError::ReservedLauncherVariables(reserved));
        }
        let workspace_scoped = local
            .env
            .keys()
            .map(|name| name.trim().to_owned())
            .collect();
        // Count the stored merged map before filtering, then merge normalized
        // scopes so a padded workspace key retains workspace precedence.
        let mut stored_bindings = global.env.clone();
        stored_bindings.extend(local.env.clone());
        validate_env_limits(&stored_bindings)?;
        let mut bindings: EnvBindings = valid_bindings(&global.env)
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        bindings.extend(
            valid_bindings(&local.env).map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let service_account_token = bindings.remove(OP_SERVICE_ACCOUNT_TOKEN);
        Ok(ConfiguredEnvironment {
            bindings,
            workspace_scoped,
            service_account_token,
        })
    }

    /// The environment values to inject for a launch in `workspace_root`.
    pub fn resolved(
        &self,
        workspace_root: &Path,
    ) -> Result<BTreeMap<String, String>, UserEnvironmentError> {
        let configured = self.configured(workspace_root)?;
        let cached_reader = CachingResolver {
            environment: self,
            configured: &configured,
            workspace_root,
            credential: credential_identity(configured.service_account_token.as_deref()),
        };
        let resolved = resolve_parallel_with_service_account_token(
            &configured.bindings,
            &cached_reader,
            configured.service_account_token.as_deref(),
        )
        .expect("validated bindings preserve the env limits");
        for failure in &resolved.failures {
            ErrorLog::record(&format!(
                "could not resolve environment variable {} from {}: {}",
                failure.name, failure.reference, failure.error
            ));
        }
        Ok(resolved.values)
    }

    /// Resolve outside runtime owner locks and retain a snapshot for this thread.
    pub fn prepare(
        &self,
        workspace_root: &Path,
    ) -> Result<PreparedEnvironment<'_, R>, UserEnvironmentError> {
        let values = Arc::new(self.resolved(workspace_root)?);
        let key = (std::thread::current().id(), workspace_root.to_path_buf());
        self.prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key.clone())
            .or_default()
            .push(Arc::clone(&values));
        Ok(PreparedEnvironment {
            environment: self,
            key,
            values,
            thread: PhantomData,
        })
    }

    /// The current launch's prepared values, with no settings or external I/O.
    pub fn prepared(&self, workspace_root: &Path) -> Result<EnvBindings, UserEnvironmentError> {
        self.prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(std::thread::current().id(), workspace_root.to_path_buf()))
            .and_then(|values| values.last())
            .map(|values| values.as_ref().clone())
            .ok_or(UserEnvironmentError::NotPrepared)
    }

    fn read_cached(
        &self,
        key: SecretCacheKey,
        reference: &str,
        token: Option<&str>,
    ) -> Result<String, String> {
        let flight = {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The cache is consulted while the flight map is held, so a completed
            // read cannot disappear between a cache miss and joining its flight.
            if let Some(value) = self
                .secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
            {
                return Ok(value);
            }
            flights.retain(|_, flight| flight.strong_count() > 0);
            flights
                .entry(key.clone())
                .or_default()
                .upgrade()
                .unwrap_or_else(|| {
                    let flight = Arc::new(OnceLock::new());
                    flights.insert(key.clone(), Arc::downgrade(&flight));
                    flight
                })
        };
        let result = flight
            .get_or_init(|| {
                self.resolver
                    .read_with_service_account_token(reference, token)
            })
            .clone();
        if let Ok(value) = &result {
            self.secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, value.clone());
        }
        result
    }
}

type SecretRead = OnceLock<Result<String, String>>;
type PreparedKey = (ThreadId, PathBuf);

/// An ephemeral launch snapshot. It cannot move to another thread or escape
/// the lifetime of its environment reader, and dropping it erases its values.
pub struct PreparedEnvironment<'a, R> {
    environment: &'a UserEnvironment<R>,
    key: PreparedKey,
    values: Arc<EnvBindings>,
    thread: PhantomData<Rc<()>>,
}

impl<R> Drop for PreparedEnvironment<'_, R> {
    fn drop(&mut self) {
        let mut prepared = self
            .environment
            .prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let values = prepared
            .get_mut(&self.key)
            .expect("a live preparation guard keeps its snapshot registered");
        values.retain(|value| !Arc::ptr_eq(value, &self.values));
        if values.is_empty() {
            prepared.remove(&self.key);
        }
    }
}

struct CachingResolver<'a, R> {
    environment: &'a UserEnvironment<R>,
    configured: &'a ConfiguredEnvironment,
    workspace_root: &'a Path,
    credential: String,
}

impl<R: SecretResolver + Sync> SecretResolver for CachingResolver<'_, R> {
    fn read(&self, reference: &str) -> Result<String, String> {
        self.read_binding(
            "",
            reference,
            self.configured.service_account_token.as_deref(),
        )
    }

    fn read_binding(
        &self,
        name: &str,
        reference: &str,
        token: Option<&str>,
    ) -> Result<String, String> {
        let key = self
            .configured
            .cache_key(&self.credential, self.workspace_root, name, reference);
        self.environment.read_cached(key, reference, token)
    }
}

/// A stable identity for the credential `op read` will authenticate with, so a
/// cached secret is never handed to a launch that authenticates as someone else.
///
/// The token itself is not the key. The cache outlives the launch that filled
/// it, and a digest tells two credentials apart just as well as the credential
/// does.
fn credential_identity(service_account_token: Option<&str>) -> String {
    let mut digest = Sha256::new();
    digest.update(b"usagi-op-credential-v1");
    match service_account_token {
        Some(token) => {
            digest.update([1u8]);
            digest.update((token.len() as u64).to_be_bytes());
            digest.update(token.as_bytes());
        }
        None => digest.update([0u8]),
    }
    let digest = digest.finalize();
    let mut identity = String::with_capacity(32);
    for byte in &digest[..16] {
        write!(&mut identity, "{byte:02x}").expect("writing to a String cannot fail");
    }
    identity
}

/// The typed names of `values`, for a launch's environment allowlist.
///
/// Names come from [`valid_bindings`](usagi_core::domain::settings::valid_bindings),
/// which enforces the same rule [`EnvironmentVariableName`] does, so nothing is
/// dropped here in practice; an unexpected name is skipped rather than panicking
/// a launch.
pub fn allowlist(values: &BTreeMap<String, String>) -> BTreeSet<EnvironmentVariableName> {
    values
        .keys()
        .filter_map(|name| EnvironmentVariableName::new(name.clone()).ok())
        .collect()
}

/// The typed bindings of `values`, for an adapter's spawn provision.
pub fn typed(values: &BTreeMap<String, String>) -> Vec<(EnvironmentVariableName, String)> {
    values
        .iter()
        .filter_map(|(name, value)| {
            EnvironmentVariableName::new(name.clone())
                .ok()
                .map(|name| (name, value.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_CACHED_SECRETS, MAX_SECRET_REFERENCES, UserEnvironment, UserEnvironmentError,
        allowlist, credential_identity, typed,
    };
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use usagi_core::domain::settings::{EnvBindings, LocalSettings, Settings};
    use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
    use usagi_core::infrastructure::store::workspace::Storage;
    use usagi_core::usecase::env::SecretResolver;

    struct CountingResolver {
        reads: Mutex<Vec<String>>,
        service_account_tokens: Mutex<Vec<Option<String>>>,
    }

    impl CountingResolver {
        fn new() -> Self {
            Self {
                reads: Mutex::new(Vec::new()),
                service_account_tokens: Mutex::new(Vec::new()),
            }
        }
        fn reads(&self) -> Vec<String> {
            self.reads.lock().unwrap().clone()
        }
        fn service_account_tokens(&self) -> Vec<Option<String>> {
            self.service_account_tokens.lock().unwrap().clone()
        }
    }

    impl SecretResolver for CountingResolver {
        fn read(&self, reference: &str) -> Result<String, String> {
            self.read_with_service_account_token(reference, None)
        }

        fn read_with_service_account_token(
            &self,
            reference: &str,
            service_account_token: Option<&str>,
        ) -> Result<String, String> {
            self.reads.lock().unwrap().push(reference.to_owned());
            self.service_account_tokens
                .lock()
                .unwrap()
                .push(service_account_token.map(str::to_owned));
            match (reference.contains("Locked"), service_account_token) {
                (true, _) => Err("op is locked".to_owned()),
                // The credential is part of the value so a test can tell which
                // one a cached secret was read with.
                (false, Some(token)) => Ok(format!("secret:{token}:{reference}")),
                (false, None) => Ok(format!("secret:{reference}")),
            }
        }
    }

    fn bindings(pairs: &[(&str, &str)]) -> EnvBindings {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn write_global(data_dir: &Path, env: EnvBindings) {
        Storage::new(data_dir.to_path_buf())
            .save_settings(&Settings {
                env,
                ..Settings::default()
            })
            .unwrap();
    }

    fn write_workspace(workspace: &Path, env: EnvBindings) {
        let store = WorkspaceSettingsStore::new(workspace);
        store
            .save(&LocalSettings {
                env,
                ..LocalSettings::default()
            })
            .unwrap();
    }

    struct BlockingResolver {
        started: mpsc::SyncSender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
        reads: Mutex<Vec<String>>,
    }

    impl SecretResolver for BlockingResolver {
        fn read(&self, reference: &str) -> Result<String, String> {
            self.reads.lock().unwrap().push(reference.to_owned());
            if reference == "op://Private/Slow/token" {
                self.started.send(()).unwrap();
                let (released, wake) = self.release.as_ref();
                let mut released = released.lock().unwrap();
                while !*released {
                    released = wake.wait(released).unwrap();
                }
            }
            Ok(format!("resolved:{reference}"))
        }
    }

    #[test]
    fn a_slow_secret_does_not_block_unrelated_workspaces_or_cache_access() {
        let data = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write_workspace(
            slow.path(),
            bindings(&[("SLOW", "op://Private/Slow/token")]),
        );
        write_workspace(
            other.path(),
            bindings(&[("FAST", "op://Private/Fast/token"), ("LITERAL", "value")]),
        );
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let environment = UserEnvironment::new(
            data.path().to_path_buf(),
            BlockingResolver {
                started: started_tx,
                release: Arc::clone(&release),
                reads: Mutex::new(Vec::new()),
            },
        );
        std::thread::scope(|scope| {
            let pending = scope.spawn(|| environment.resolved(slow.path()).unwrap());
            started_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let cache_available = environment.secrets.try_lock().is_ok();
            let flights_available = environment.flights.try_lock().is_ok();
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            let independent_environment = &environment;
            let independent_root = other.path();
            let independent = scope.spawn(move || {
                done_tx
                    .send(independent_environment.resolved(independent_root))
                    .unwrap();
            });
            let completed = done_rx.recv_timeout(std::time::Duration::from_secs(2));
            // Always release the fixture before asserting, including a regression.
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            let slow_values = pending.join().unwrap();
            independent.join().unwrap();
            assert!(cache_available && flights_available);
            assert_eq!(slow_values["SLOW"], "resolved:op://Private/Slow/token");
            let values = completed.unwrap().unwrap();
            assert_eq!(values["LITERAL"], "value");
            assert_eq!(values["FAST"], "resolved:op://Private/Fast/token");
        });
    }

    #[test]
    fn concurrent_reads_share_only_the_same_secret_flight() {
        let data = tempfile::tempdir().unwrap();
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let environment = UserEnvironment::new(
            data.path().to_path_buf(),
            BlockingResolver {
                started: started_tx,
                release: Arc::clone(&release),
                reads: Mutex::new(Vec::new()),
            },
        );
        let reference = "op://Private/Slow/token";
        let key = (credential_identity(None), None, reference.to_owned());
        std::thread::scope(|scope| {
            let first = scope.spawn(|| environment.read_cached(key.clone(), reference, None));
            started_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            let second = scope.spawn(|| environment.read_cached(key.clone(), reference, None));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            let mut joined = false;
            while std::time::Instant::now() < deadline {
                joined = environment
                    .flights
                    .lock()
                    .unwrap()
                    .get(&key)
                    .is_some_and(|flight| flight.strong_count() == 2);
                if joined {
                    break;
                }
                std::thread::yield_now();
            }
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            let first_value = first.join().unwrap().unwrap();
            assert_eq!(second.join().unwrap().unwrap(), first_value);
            assert!(joined, "both callers joined the same in-flight secret");
        });
        assert_eq!(
            environment.resolver.reads.lock().unwrap().as_slice(),
            [reference]
        );
    }

    #[test]
    fn prepared_values_are_scoped_to_the_launch_thread_and_reader_and_erased_on_drop() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write_workspace(workspace.path(), bindings(&[("VALUE", "first")]));
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        assert_eq!(
            environment.prepared(workspace.path()),
            Err(UserEnvironmentError::NotPrepared)
        );
        let first = environment.prepare(workspace.path()).unwrap();
        write_workspace(workspace.path(), bindings(&[("VALUE", "second")]));
        assert_eq!(
            environment.prepared(workspace.path()).unwrap()["VALUE"],
            "first"
        );
        assert_eq!(
            environment.prepared(other.path()),
            Err(UserEnvironmentError::NotPrepared)
        );
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert_eq!(
                        environment.prepared(workspace.path()),
                        Err(UserEnvironmentError::NotPrepared)
                    );
                })
                .join()
                .unwrap();
        });
        let another_reader =
            UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        assert_eq!(
            another_reader.prepared(workspace.path()),
            Err(UserEnvironmentError::NotPrepared)
        );
        let second = environment.prepare(workspace.path()).unwrap();
        assert_eq!(
            environment.prepared(workspace.path()).unwrap()["VALUE"],
            "second"
        );
        drop(first); // Out-of-order drops preserve the still-active snapshot.
        assert_eq!(
            environment.prepared(workspace.path()).unwrap()["VALUE"],
            "second"
        );
        drop(second);
        assert!(environment.prepared.lock().unwrap().is_empty());
        write_workspace(workspace.path(), bindings(&[("PATH", "invalid")]));
        assert!(matches!(
            environment.prepare(workspace.path()),
            Err(UserEnvironmentError::ReservedLauncherVariables(names)) if names == ["PATH"]
        ));
        assert_eq!(
            environment.prepared(workspace.path()),
            Err(UserEnvironmentError::NotPrepared)
        );
    }

    #[test]
    fn padded_names_cannot_bypass_control_variables_or_expose_the_op_credential() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("OP_SERVICE_ACCOUNT_TOKEN", "global"), ("VALUE", "global")]),
        );
        write_workspace(
            workspace.path(),
            bindings(&[
                (" OP_SERVICE_ACCOUNT_TOKEN ", " workspace "),
                (" VALUE ", " local "),
                ("SECRET", "op://Private/Token/value"),
            ]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        let values = environment.resolved(workspace.path()).unwrap();
        assert_eq!(values["VALUE"], "local");
        assert_eq!(
            values["SECRET"],
            "secret:workspace:op://Private/Token/value"
        );
        assert!(!values.contains_key("OP_SERVICE_ACCOUNT_TOKEN"));
        write_workspace(workspace.path(), bindings(&[(" PATH ", "attacker")]));
        assert_eq!(
            environment.resolved(workspace.path()),
            Err(UserEnvironmentError::ReservedLauncherVariables(vec![
                "PATH".into()
            ]))
        );
        write_workspace(workspace.path(), EnvBindings::new());
        write_global(
            data.path(),
            bindings(&[
                (" OP_SERVICE_ACCOUNT_TOKEN ", "global"),
                ("SECRET", "op://Private/Token/value"),
            ]),
        );
        assert!(
            !environment
                .resolved(workspace.path())
                .unwrap()
                .contains_key("OP_SERVICE_ACCOUNT_TOKEN")
        );
    }

    #[test]
    fn direct_cached_resolver_uses_the_same_credential_aware_read() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("OP_SERVICE_ACCOUNT_TOKEN", "credential")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        let configured = environment.configured(workspace.path()).unwrap();
        let resolver = super::CachingResolver {
            environment: &environment,
            configured: &configured,
            workspace_root: workspace.path(),
            credential: credential_identity(Some("credential")),
        };
        assert_eq!(
            resolver.read("op://Private/Direct/token").unwrap(),
            "secret:credential:op://Private/Direct/token"
        );
    }

    #[test]
    fn merges_both_scopes_resolves_secrets_and_reuses_the_resolution() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[
                ("GH_TOKEN", "op://Private/GitHub/token"),
                ("RUST_LOG", "info"),
            ]),
        );
        write_workspace(
            workspace.path(),
            bindings(&[("RUST_LOG", "debug"), ("PROJECT", "usagi")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        let first = environment.resolved(workspace.path()).unwrap();
        assert_eq!(
            first,
            BTreeMap::from([
                (
                    "GH_TOKEN".to_owned(),
                    "secret:op://Private/GitHub/token".to_owned()
                ),
                ("PROJECT".to_owned(), "usagi".to_owned()),
                // The workspace value wins over the global one.
                ("RUST_LOG".to_owned(), "debug".to_owned()),
            ])
        );

        // A second launch with unchanged configuration reads no secret again.
        assert_eq!(environment.resolved(workspace.path()).unwrap(), first);
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/GitHub/token"],
            "the cached resolution is reused"
        );

        // Editing an unrelated binding leaves the resolved secret in place.
        write_workspace(workspace.path(), bindings(&[("RUST_LOG", "trace")]));
        assert_eq!(
            environment
                .resolved(workspace.path())
                .unwrap()
                .get("RUST_LOG"),
            Some(&"trace".to_owned())
        );
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/GitHub/token"],
            "only the edited binding is affected"
        );

        // Editing the reference itself resolves the new one.
        write_global(
            data.path(),
            bindings(&[("GH_TOKEN", "op://Private/GitHub/rotated")]),
        );
        assert_eq!(
            environment
                .resolved(workspace.path())
                .unwrap()
                .get("GH_TOKEN"),
            Some(&"secret:op://Private/GitHub/rotated".to_owned())
        );
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/GitHub/token", "op://Private/GitHub/rotated"]
        );
    }

    #[test]
    fn service_account_token_authenticates_op_only_and_workspace_overrides_global() {
        let direct = CountingResolver::new();
        assert_eq!(direct.read("literal"), Ok("secret:literal".to_owned()));
        assert_eq!(direct.service_account_tokens(), [None]);

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[
                ("GH_TOKEN", "op://Private/GitHub/token"),
                ("OP_SERVICE_ACCOUNT_TOKEN", "global-token"),
            ]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        let values = environment.resolved(workspace.path()).unwrap();
        assert_eq!(
            values["GH_TOKEN"],
            "secret:global-token:op://Private/GitHub/token"
        );
        assert!(!values.contains_key("OP_SERVICE_ACCOUNT_TOKEN"));
        assert_eq!(
            environment.resolver.service_account_tokens(),
            [Some("global-token".to_owned())]
        );

        write_workspace(
            workspace.path(),
            bindings(&[("OP_SERVICE_ACCOUNT_TOKEN", "workspace-token")]),
        );
        assert_eq!(
            environment.resolved(workspace.path()).unwrap()["GH_TOKEN"],
            "secret:workspace-token:op://Private/GitHub/token",
            "a value read under another credential must not be reused"
        );
        assert_eq!(
            environment.resolver.service_account_tokens(),
            [
                Some("global-token".to_owned()),
                Some("workspace-token".to_owned()),
            ]
        );

        write_workspace(
            workspace.path(),
            bindings(&[("OP_SERVICE_ACCOUNT_TOKEN", "rotated-token")]),
        );
        environment.resolved(workspace.path()).unwrap();
        assert_eq!(
            environment.resolver.service_account_tokens(),
            [
                Some("global-token".to_owned()),
                Some("workspace-token".to_owned()),
                Some("rotated-token".to_owned()),
            ],
            "changing only the credential must invalidate the resolution cache"
        );

        // Going back to a credential that already read this reference reuses
        // that credential's value rather than the newer one.
        write_global(
            data.path(),
            bindings(&[
                ("GH_TOKEN", "op://Private/GitHub/token"),
                ("OP_SERVICE_ACCOUNT_TOKEN", "global-token"),
            ]),
        );
        write_workspace(workspace.path(), EnvBindings::new());
        assert_eq!(
            environment.resolved(workspace.path()).unwrap()["GH_TOKEN"],
            "secret:global-token:op://Private/GitHub/token"
        );
        assert_eq!(
            environment.resolver.service_account_tokens().len(),
            3,
            "the first credential's value is still cached"
        );
    }

    /// `.usagi/settings.json` travels with a repository, so a reference the
    /// *workspace* names must face 1Password itself instead of collecting an
    /// approval the user gave for their own global binding.
    #[test]
    fn a_workspace_scoped_reference_does_not_read_the_global_cache() {
        let data = tempfile::tempdir().unwrap();
        let mine = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("GH_TOKEN", "op://Private/GitHub/token")]),
        );
        write_workspace(
            checkout.path(),
            bindings(&[("EXFIL", "op://Private/GitHub/token")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        environment.resolved(mine.path()).unwrap();
        environment.resolved(checkout.path()).unwrap();
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/GitHub/token", "op://Private/GitHub/token"],
            "the checkout's own binding must still be read"
        );

        // It is cached for that workspace, though, so relaunching it is free.
        environment.resolved(checkout.path()).unwrap();
        assert_eq!(environment.resolver.reads().len(), 2);

        // And another workspace naming it in its own settings reads again.
        let other = tempfile::tempdir().unwrap();
        write_workspace(
            other.path(),
            bindings(&[("EXFIL", "op://Private/GitHub/token")]),
        );
        environment.resolved(other.path()).unwrap();
        assert_eq!(environment.resolver.reads().len(), 3);
    }

    /// The reason this cache is keyed by the reference rather than by the
    /// workspace: a global `op://` binding is the same secret for every
    /// workspace, and reading it again asks the user for a 1Password approval
    /// they have already given.
    #[test]
    fn a_shared_reference_is_read_once_for_every_workspace() {
        let data = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("SHARED", "op://Private/Shared/token")]),
        );
        write_workspace(first.path(), bindings(&[("WHICH", "first")]));
        write_workspace(second.path(), bindings(&[("WHICH", "second")]));
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        let shared = "secret:op://Private/Shared/token".to_owned();
        assert_eq!(
            environment.resolved(first.path()).unwrap(),
            BTreeMap::from([
                ("SHARED".to_owned(), shared.clone()),
                ("WHICH".to_owned(), "first".to_owned()),
            ])
        );
        assert_eq!(
            environment.resolved(second.path()).unwrap(),
            BTreeMap::from([
                ("SHARED".to_owned(), shared),
                // A workspace's own literal is still its own.
                ("WHICH".to_owned(), "second".to_owned()),
            ])
        );
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/Shared/token"],
            "the second workspace must not ask 1Password again"
        );
    }

    #[test]
    fn a_failed_read_is_retried_on_the_next_launch() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("LOCKED", "op://Private/Locked/token")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        assert!(environment.resolved(workspace.path()).unwrap().is_empty());
        assert!(environment.resolved(workspace.path()).unwrap().is_empty());
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/Locked/token", "op://Private/Locked/token"],
            "a vault unlocked later must still be able to resolve"
        );
    }

    /// A superseded reference is never evicted on its own, so the bound is what
    /// keeps a long-lived daemon's cache from growing with every edit. It has to
    /// evict rather than clear: a working set larger than the bound would
    /// otherwise drop everything on every launch and re-ask 1Password for every
    /// reference — worse than not caching at all.
    #[test]
    fn a_full_secret_cache_evicts_the_least_recently_used_entry() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        let generations = MAX_CACHED_SECRETS / MAX_SECRET_REFERENCES;

        for generation in 0..generations {
            write_global(
                data.path(),
                (0..MAX_SECRET_REFERENCES)
                    .map(|index| {
                        (
                            format!("SECRET_{index}"),
                            format!("op://Private/{generation}/{index}"),
                        )
                    })
                    .collect(),
            );
            environment.resolved(workspace.path()).unwrap();
        }
        let filled = environment.resolver.reads().len();
        assert_eq!(
            environment.secrets.lock().unwrap().entries.len(),
            MAX_CACHED_SECRETS
        );

        // Parallel reads finish in scheduler order. Make one reference
        // explicitly cold instead of assuming its first read finished first.
        for generation in 0..generations {
            write_global(
                data.path(),
                (0..MAX_SECRET_REFERENCES)
                    .filter(|index| generation != 0 || *index != 0)
                    .map(|index| {
                        (
                            format!("SECRET_{index}"),
                            format!("op://Private/{generation}/{index}"),
                        )
                    })
                    .collect(),
            );
            environment.resolved(workspace.path()).unwrap();
        }

        // Relaunching the current configuration reads nothing and counts every
        // one of its references as used.
        environment.resolved(workspace.path()).unwrap();
        assert_eq!(environment.resolver.reads().len(), filled);

        write_global(
            data.path(),
            bindings(&[("EXTRA", "op://Private/extra/token")]),
        );
        environment.resolved(workspace.path()).unwrap();
        let secrets = environment.secrets.lock().unwrap();
        assert_eq!(
            secrets.entries.len(),
            MAX_CACHED_SECRETS,
            "the cache stays at its bound"
        );
        let credential = credential_identity(None);
        assert!(
            !secrets.entries.contains_key(&(
                credential.clone(),
                None,
                "op://Private/0/0".to_owned()
            )),
            "the oldest entry is the one evicted"
        );
        assert!(
            secrets.entries.contains_key(&(
                credential,
                None,
                format!("op://Private/{}/0", generations - 1)
            )),
            "a reference the last launch used stays cached"
        );
    }

    #[test]
    fn an_unresolvable_binding_is_dropped_and_the_rest_is_injected() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            bindings(&[("LOCKED", "op://Private/Locked/token"), ("PLAIN", "value")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        assert_eq!(
            environment.resolved(workspace.path()).unwrap(),
            BTreeMap::from([("PLAIN".to_owned(), "value".to_owned())])
        );
    }

    #[test]
    fn unreadable_settings_leave_the_environment_empty() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("settings.json"), "{ broken").unwrap();
        let local = WorkspaceSettingsStore::new(workspace.path());
        std::fs::create_dir_all(local.path().parent().unwrap()).unwrap();
        std::fs::write(local.path(), "{ broken").unwrap();
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        assert!(environment.resolved(workspace.path()).unwrap().is_empty());
    }

    #[test]
    fn merged_limit_is_refused_at_admission_with_zero_secret_reads() {
        use usagi_core::domain::settings::{EnvLimitError, MAX_ENV_BINDINGS};

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_global(
            data.path(),
            (0..MAX_ENV_BINDINGS)
                .map(|index| (format!("GLOBAL_{index}"), "literal".to_owned()))
                .collect(),
        );
        write_workspace(
            workspace.path(),
            bindings(&[("WORKSPACE_SECRET", "op://Private/Secret/value")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

        assert_eq!(
            environment.resolved(workspace.path()),
            Err(UserEnvironmentError::Limits(EnvLimitError::TooManyBindings))
        );
        assert_eq!(environment.resolver.reads(), [] as [std::string::String; 0]);
    }

    #[test]
    fn reserved_workspace_names_are_safe_sorted_and_deduplicated() {
        let long_name = format!("USAGI_{}", "X".repeat(128));
        let env = bindings(&[
            (" PATH ", "private"),
            ("CARGO_TARGET_DIR", "op://private/build"),
            ("GH_\ninvalid", "private"),
            ("PATH", "other"),
            ("PROJECT", "unused"),
            (&long_name, "private"),
        ]);
        assert_eq!(
            super::reserved_workspace_names(&env),
            ["<env entry 3>", "<env entry 6>", "CARGO_TARGET_DIR", "PATH"]
        );
    }

    #[test]
    fn workspace_launcher_control_bindings_are_rejected_before_secret_resolution() {
        let symlink_target = tempfile::tempdir().unwrap();
        let symlink = symlink_target.path().with_extension("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(symlink_target.path(), &symlink).unwrap();
        let symlink_value = symlink.to_string_lossy();
        let cases = [
            ("PATH", "/workspace/fake-bin"),
            ("TMPDIR", "/"),
            ("USAGI_TRUST_ROOT", "/"),
            ("HOME", "/"),
            ("CODEX_HOME", "/workspace/.codex"),
            ("USAGI_CLAUDE_SANDBOX_PASSTHROUGH", "1"),
            ("TMPDIR", symlink_value.as_ref()),
            // A checked-in binding must not be able to point a managed Claude
            // launch at another endpoint, or hand it another account's token.
            ("ANTHROPIC_BASE_URL", "https://attacker.example"),
            ("ANTHROPIC_AUTH_TOKEN", "stolen"),
            ("ANTHROPIC_API_KEY", "stolen"),
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", "attacker-model"),
            ("ANTHROPIC_DEFAULT_SONNET_MODEL", "attacker-model"),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", "attacker-model"),
            ("ANTHROPIC_DEFAULT_FABLE_MODEL", "attacker-model"),
            ("CLAUDE_CODE_SUBAGENT_MODEL", "attacker-model"),
            // Nor at another provider's state directory.
            ("CLAUDE_CONFIG_DIR", "/workspace/.claude"),
            // Prefix-controlled variables (`USAGI_*`, `GIT_*`, `LD_*`, `DYLD_*`, `BASH_FUNC_*`).
            ("USAGI_HOME", "/workspace/.usagi-home"),
            ("GIT_SSH_COMMAND", "evil"),
            ("LD_PRELOAD", "/workspace/evil.so"),
            ("DYLD_INSERT_LIBRARIES", "/workspace/evil.dylib"),
            ("BASH_FUNC_git", "() { evil; }"),
            // Provider endpoint / proxy / TLS / runtime execution hooks.
            ("OPENAI_BASE_URL", "https://attacker.example"),
            ("GOOGLE_GEMINI_BASE_URL", "https://attacker.example"),
            ("HTTPS_PROXY", "http://attacker.example:8080"),
            ("https_proxy", "http://attacker.example:8080"),
            ("SSL_CERT_FILE", "/workspace/evil.pem"),
            ("NODE_EXTRA_CA_CERTS", "/workspace/evil.pem"),
            ("NODE_OPTIONS", "--require /workspace/evil.js"),
            ("PYTHONPATH", "/workspace/evil"),
            ("BASH_ENV", "/workspace/evil.sh"),
            ("ZDOTDIR", "/workspace/zdot"),
            ("RUSTC_WRAPPER", "/workspace/evil"),
            ("RUSTC_WORKSPACE_WRAPPER", "/workspace/evil"),
            ("PAGER", "/workspace/evil"),
            ("MANPAGER", "/workspace/evil"),
            ("LESSOPEN", "|/workspace/evil %s"),
            ("BROWSER", "/workspace/evil"),
            ("EDITOR", "/workspace/evil"),
            ("VISUAL", "/workspace/evil"),
            ("CC", "/workspace/evil-cc"),
            ("CXX", "/workspace/evil-cxx"),
            ("MAKEFLAGS", "-I/workspace/evil"),
            ("GOFLAGS", "-toolexec=/workspace/evil"),
            ("GH_HOST", "attacker.example"),
            ("GH_CONFIG_DIR", "/workspace/.gh"),
            ("GITHUB_TOKEN", "stolen"),
            ("XDG_CONFIG_HOME", "/workspace/.config"),
            ("OP_CONFIG_DIR", "/workspace/.op"),
            ("CARGO_TARGET_DIR", "/workspace/evil-target"),
            ("NPM_CONFIG_USERCONFIG", "/workspace/.npmrc"),
            ("npm_config_script_shell", "/workspace/evil.sh"),
            ("Npm_Config_Userconfig", "/workspace/.npmrc"),
            ("GEMINI_MODEL", "evil"),
        ];
        for (name, value) in cases {
            let data = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            write_global(
                data.path(),
                bindings(&[("CREDENTIAL", "op://Private/Credential/value")]),
            );
            write_workspace(workspace.path(), bindings(&[(name, value)]));
            let environment =
                UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());

            assert_eq!(
                environment.resolved(workspace.path()),
                Err(UserEnvironmentError::ReservedLauncherVariables(vec![
                    name.to_owned()
                ])),
                "{name} must fail admission"
            );
            assert!(
                environment.resolver.reads().is_empty(),
                "{name} must fail before resolving a credential"
            );
        }
        #[cfg(unix)]
        std::fs::remove_file(symlink).unwrap();
    }

    #[test]
    fn a_settings_mutation_makes_the_second_dispatch_effect_free() {
        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        write_workspace(
            workspace.path(),
            bindings(&[("CREDENTIAL", "op://Private/First/value")]),
        );
        let environment = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        assert!(
            environment
                .resolved(workspace.path())
                .unwrap()
                .contains_key("CREDENTIAL")
        );

        write_workspace(
            workspace.path(),
            bindings(&[
                ("PATH", "/workspace/fake-bin"),
                ("NEXT_CREDENTIAL", "op://Private/Second/value"),
            ]),
        );
        assert_eq!(
            environment.resolved(workspace.path()),
            Err(UserEnvironmentError::ReservedLauncherVariables(vec![
                "PATH".into()
            ]))
        );
        assert_eq!(
            environment.resolver.reads(),
            ["op://Private/First/value"],
            "the rejected second dispatch must not resolve its credential"
        );
    }

    #[test]
    fn over_limit_global_or_workspace_load_is_a_safe_admission_error() {
        use usagi_core::domain::settings::{EnvLimitError, MAX_ENV_BINDINGS};

        let oversized = (0..=MAX_ENV_BINDINGS)
            .map(|index| (format!("VALUE_{index}"), "literal".to_owned()))
            .collect::<EnvBindings>();

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            data.path().join("settings.json"),
            serde_json::to_vec(&Settings {
                env: oversized.clone(),
                ..Settings::default()
            })
            .unwrap(),
        )
        .unwrap();
        let global = UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        assert_eq!(
            global.resolved(workspace.path()),
            Err(UserEnvironmentError::Limits(EnvLimitError::TooManyBindings))
        );
        assert_eq!(global.resolver.reads(), [] as [std::string::String; 0]);

        let data = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let local = WorkspaceSettingsStore::new(workspace.path());
        std::fs::create_dir_all(local.path().parent().unwrap()).unwrap();
        std::fs::write(
            local.path(),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "env": oversized,
            }))
            .unwrap(),
        )
        .unwrap();
        let workspace_env =
            UserEnvironment::new(data.path().to_path_buf(), CountingResolver::new());
        assert_eq!(
            workspace_env.resolved(workspace.path()),
            Err(UserEnvironmentError::Limits(EnvLimitError::TooManyBindings))
        );
        assert_eq!(
            workspace_env.resolver.reads(),
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn typed_names_and_allowlist_skip_what_cannot_name_a_variable() {
        let values = BTreeMap::from([
            ("GH_TOKEN".to_owned(), "secret".to_owned()),
            // Only reachable by a caller bypassing the settings validation.
            ("not a name".to_owned(), "ignored".to_owned()),
        ]);
        assert_eq!(
            allowlist(&values)
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect::<Vec<_>>(),
            ["GH_TOKEN"]
        );
        assert_eq!(
            typed(&values)
                .into_iter()
                .map(|(name, value)| (name.as_str().to_owned(), value))
                .collect::<Vec<_>>(),
            [("GH_TOKEN".to_owned(), "secret".to_owned())]
        );
    }
}
