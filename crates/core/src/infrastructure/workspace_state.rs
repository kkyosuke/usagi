//! Where one workspace's daemon state lives, and how a subtree is proven to
//! belong to that workspace.
//!
//! The daemon stays one process per machine while owning several workspaces, so
//! the state a *workspace* owns — the lifecycle document that binds a
//! `repository_root` and its root worktree identity — cannot stay in the single
//! `<data-dir>/daemon/` directory that holds one document per daemon. Each
//! workspace gets a subtree below [`paths::WORKSPACE_STATE_DIR`], named by a
//! shortened digest of its canonical root.
//!
//! A shortened digest can collide, so the name alone never decides ownership.
//! Every subtree carries a [`paths::WORKSPACE_STATE_ROOT_FILE`] naming the
//! canonical root it belongs to, and every reader compares it. A mismatch is a
//! miss — the caller probes the next candidate — so two workspaces can never
//! share one lifecycle document, whatever their digests do.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::infrastructure::git::workspace_repositories::read_linked_git_pointer;
use crate::infrastructure::paths;
use crate::infrastructure::persistence::json_file;

/// The legacy, data-directory-wide lifecycle document this module migrates.
const LEGACY_STATE_FILE: &str = "sessions.json";

/// The name a legacy document keeps after a subtree already holds the
/// authoritative one. The bytes stay for investigation; no build reads them.
const LEGACY_RETIRED_FILE: &str = "sessions.json.migrated";

/// The record left behind by [`migrate_legacy`].
const MIGRATION_RECORD_FILE: &str = "lifecycle-migration.json";

/// How many digest neighbours a resolution may try before giving up. Reaching
/// the end means the digest space around this workspace is genuinely occupied,
/// which is a fail-closed refusal rather than a reason to share a subtree.
const MAX_PROBE_ATTEMPTS: u32 = 16;

/// One workspace's state subtree, together with the root it is proven to hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceState {
    root: PathBuf,
    dir: PathBuf,
    identity: Option<WorkspaceIdentity>,
}

impl WorkspaceState {
    /// The canonical workspace root this subtree belongs to.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory holding this workspace's daemon-owned lifecycle state.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Check a retained registration before using its lifecycle. Path-only
    /// records remain readable until adoption can capture their first identity.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspaceReplaced`] if this root no longer has its recorded
    /// identity, or an error if the directory cannot be inspected.
    pub fn verify(&self) -> Result<()> {
        if let Some(identity) = self.identity {
            identity.verify(WorkspaceIdentity::observe(&self.root)?)?;
        }
        Ok(())
    }

    /// Validate a bound descendant before using a held parent. A nested
    /// workspace can have its own registration even after its tenant idles out.
    ///
    /// # Errors
    ///
    /// Rejects stale or unverified registrations between this root and the path.
    pub fn verify_path(&self, path: &Path) -> Result<()> {
        self.verify()?;
        if self.identity.is_some() && path != self.root {
            let daemon = self
                .dir
                .parent()
                .and_then(Path::parent)
                .context("Invalid workspace state location")?;
            for nested in path.ancestors() {
                if nested == self.root {
                    break;
                }
                if let Some(child) = recorded(daemon, nested)? {
                    child.verify()?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Whether the current project still matches positive, persisted evidence.
    /// A path-only record is never permission to delete project-local files.
    #[must_use]
    pub fn matches_original(&self) -> bool {
        self.identity.is_some()
            && self.identity == WorkspaceIdentity::observe(&self.root).ok().flatten()
    }

    /// Match a pinned directory descriptor before operating relative to it.
    /// Use [`Self::matches_original`] as well to check the Git identity.
    #[must_use]
    pub fn matches_directory(&self, metadata: &Metadata) -> bool {
        metadata.is_dir()
            && self
                .identity
                .is_some_and(|identity| identity.directory == DirectoryIdentity::of(metadata))
    }
}

/// The canonical path no longer denotes the project that owns the saved state.
#[derive(Debug)]
pub struct WorkspaceReplaced;

impl std::fmt::Display for WorkspaceReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The project at this path has changed. Use Open → Ctrl-X or preview `usagi clean --forget <PATH>` and repeat with --apply before reopening.")
    }
}

impl std::error::Error for WorkspaceReplaced {}

/// Directory creation time distinguishes a quickly reused inode where supported.
/// Modification and status-change times also change during ordinary editing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl DirectoryIdentity {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct WorkspaceIdentity {
    directory: DirectoryIdentity,
    git_common: Option<DirectoryIdentity>,
}

impl WorkspaceIdentity {
    fn observe(root: &Path) -> Result<Option<Self>> {
        let metadata = match root.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => metadata,
            Ok(_) => bail!("Invalid workspace directory"),
            // Legacy migration also preserves state for roots that are gone.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Self {
            directory: DirectoryIdentity::of(&metadata),
            git_common: git_common_identity(root),
        }))
    }

    fn verify(self, current: Option<Self>) -> Result<()> {
        // Initializing Git in an existing plain directory is allowed. Once
        // observed, the common directory must survive branch and remote edits.
        if let Some(current) = current
            && self.directory == current.directory
            && (self.git_common.is_none() || self.git_common == current.git_common)
        {
            return Ok(());
        }
        Err(WorkspaceReplaced.into())
    }
}

fn git_common_identity(root: &Path) -> Option<DirectoryIdentity> {
    let marker = root.join(".git");
    let metadata = marker.symlink_metadata().ok()?;
    if metadata.is_dir() {
        return Some(DirectoryIdentity::of(&metadata));
    }
    // Linked worktree pointer files can be rewritten without changing the
    // repository. Persist neither the pointer text nor the external path.
    let git = read_linked_git_pointer(&marker, Some("gitdir:"), root)?;
    let common = read_linked_git_pointer(&git.join("commondir"), None, &git).unwrap_or(git);
    let metadata = common.symlink_metadata().ok()?;
    metadata
        .is_dir()
        .then_some(DirectoryIdentity::of(&metadata))
}

#[derive(Debug, Serialize, Deserialize)]
struct RecordedRoot {
    root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<WorkspaceIdentity>,
    // Adding a first observation to an old record must retain other metadata.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl RecordedRoot {
    fn into_state(self, dir: PathBuf) -> WorkspaceState {
        WorkspaceState {
            root: self.root,
            dir,
            identity: self.identity,
        }
    }
}

/// The `lifecycle-migration.json` payload, written once when a legacy document
/// moves into a subtree.
#[derive(Debug, Serialize, Deserialize)]
struct MigrationRecord {
    schema: String,
    root: PathBuf,
    moved_to: PathBuf,
    /// Whether the legacy document was retired instead of moved, because the
    /// subtree already held an authoritative one.
    retired: bool,
}

/// The field a migration keys on and rewrites. The rest of the document is
/// carried across as it stands.
const LEGACY_ROOT_FIELD: &str = "repository_root";

/// Resolve — creating it when absent — the state subtree of `workspace_root`.
///
/// `workspace_root` must already be canonical: the digest is taken over the
/// bytes of the path, so two spellings of one workspace would otherwise land on
/// two subtrees.
///
/// # Errors
///
/// Returns an error when a candidate subtree cannot be read or created, or when
/// [`MAX_PROBE_ATTEMPTS`] neighbours all belong to other workspaces.
pub fn resolve(daemon_dir: &Path, workspace_root: &Path) -> Result<WorkspaceState> {
    for attempt in 0..MAX_PROBE_ATTEMPTS {
        let dir = paths::workspace_state_dir(daemon_dir, workspace_root, attempt);
        let (mut record, creating) = match recorded_root(&dir)? {
            Some(record) if record.root != workspace_root => continue,
            Some(record) => (record, false),
            None => (
                RecordedRoot {
                    root: workspace_root.to_path_buf(),
                    identity: None,
                    extra: serde_json::Map::new(),
                },
                true,
            ),
        };
        let current = WorkspaceIdentity::observe(workspace_root)?;
        if let Some(identity) = record.identity {
            identity.verify(current)?;
        }
        if creating || record.identity != current {
            record.identity = current;
            create_private_dir(&dir)?;
            let path = dir.join(paths::WORKSPACE_STATE_ROOT_FILE);
            let failure = format!("could not record the root in {}", dir.display());
            json_file::write_atomic(&dir, &path, &record).context(failure)?;
        }
        return Ok(record.into_state(dir));
    }
    bail!(
        "no free daemon state subtree for the workspace {}",
        workspace_root.display()
    )
}

/// Every workspace that already has a state subtree below `daemon_dir`.
///
/// The listing is ordered by root so callers render a stable inventory. A
/// subtree that cannot be read is an error rather than a skipped entry: silently
/// ignoring it would let a second subtree be created for a workspace that
/// already owns one.
///
/// # Errors
///
/// Returns an error when the container or one of its subtrees cannot be read.
pub fn adopted(daemon_dir: &Path) -> Result<Vec<WorkspaceState>> {
    adopted_in(&daemon_dir.join(paths::WORKSPACE_STATE_DIR))
}

/// Every other workspace adopted beside the one whose state subtree is
/// `state_dir`, ordered by root.
///
/// A daemon serving one workspace uses this to learn which other workspaces
/// exist on the machine, whether or not it holds them itself: their state
/// subtrees share one container with its own.
///
/// # Errors
///
/// Returns an error when `state_dir` has no containing directory, or when the
/// container or one of its subtrees cannot be read.
pub fn siblings(state_dir: &Path) -> Result<Vec<WorkspaceState>> {
    let container = state_dir
        .parent()
        .with_context(|| format!("{} has no containing directory", state_dir.display()))?;
    let mut siblings = adopted_in(container)?;
    siblings.retain(|state| state.dir != state_dir);
    Ok(siblings)
}

fn adopted_in(container: &Path) -> Result<Vec<WorkspaceState>> {
    let entries = match std::fs::read_dir(container) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).context(format!("could not read {}", container.display()));
        }
    };
    let entries = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()
        .context(format!("could not read {}", container.display()))?;
    let mut adopted = Vec::new();
    for dir in entries {
        // Only a real directory can be a subtree. A plain file or a symlink is
        // not something this build wrote, and reading through it would report a
        // filesystem error instead of the miss it actually is.
        if !std::fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            continue;
        }
        // A directory without a recorded root has no authority yet: a partially
        // created subtree must not be mistaken for an adopted workspace.
        if let Some(record) = recorded_root(&dir)? {
            adopted.push(record.into_state(dir));
        }
    }
    adopted.sort_by(|left, right| left.root.cmp(&right.root));
    Ok(adopted)
}

/// The adopted workspace that owns `candidate`: the one whose root is
/// `candidate` itself or its closest adopted ancestor.
///
/// Comparison is by path component, so `<root>-2` is never mistaken for a child
/// of `<root>`. The longest match wins, which is what lets a session worktree
/// (`<root>/.usagi/sessions/<name>`) resolve to its workspace even though the
/// worktree carries a `.usagi` directory of its own.
///
/// # Errors
///
/// Returns an error when the adopted subtrees cannot be read.
pub fn owner(daemon_dir: &Path, candidate: &Path) -> Result<Option<WorkspaceState>> {
    Ok(adopted(daemon_dir)?
        .into_iter()
        .filter(|state| candidate.starts_with(&state.root))
        .max_by_key(|state| state.root.components().count()))
}

/// Resolve the closest owner of a canonical path before a shared-store operation.
///
/// Unlike inventory lookup, a missing root record in an existing subtree must
/// not silently transfer authority to a parent workspace. Probe only the
/// candidate's ancestors so unrelated damaged workspaces cannot block access.
///
/// # Errors
///
/// Rejects incomplete, misplaced or ambiguous registrations.
pub fn verified_owner(daemon_dir: &Path, candidate: &Path) -> Result<Option<WorkspaceState>> {
    for root in candidate.ancestors() {
        if let Some(state) = recorded(daemon_dir, root)? {
            state.verify()?;
            return Ok(Some(state));
        }
    }
    Ok(None)
}

/// Read the registration for exactly this root, including a stale registration
/// awaiting removal. Never opens a lifecycle, creates a subtree or adopts a root.
///
/// # Errors
///
/// Rejects incomplete, misplaced, linked or ambiguous registrations.
pub fn recorded(daemon_dir: &Path, root: &Path) -> Result<Option<WorkspaceState>> {
    if !state_directory_exists(daemon_dir)?
        || !state_directory_exists(&daemon_dir.join(paths::WORKSPACE_STATE_DIR))?
    {
        return Ok(None);
    }
    recorded_in_slots(root, |owner, attempt| {
        paths::workspace_state_dir(daemon_dir, owner, attempt)
    })
}

/// Use the same slot function for lookup and validation. A shared slot is
/// legitimate only when each recorded owner maps back to that exact location.
fn recorded_in_slots(
    root: &Path,
    slot: impl Fn(&Path, u32) -> PathBuf,
) -> Result<Option<WorkspaceState>> {
    let mut matched = None;
    for attempt in 0..MAX_PROBE_ATTEMPTS {
        let dir = slot(root, attempt);
        if !state_directory_exists(&dir)? {
            continue;
        }
        let marker = dir.join(paths::WORKSPACE_STATE_ROOT_FILE);
        if !marker.symlink_metadata()?.is_file() {
            bail!("Invalid workspace root.json");
        }
        let record = recorded_root(&dir)?.context("Missing workspace root.json")?;
        // A genuine digest collision maps both roots to the same candidate.
        if slot(&record.root, attempt) != dir {
            bail!("Misplaced workspace root.json");
        }
        if record.root == root {
            if matched.is_some() {
                bail!("Ambiguous workspace registration");
            }
            matched = Some(record.into_state(dir));
        }
    }
    Ok(matched)
}

fn state_directory_exists(dir: &Path) -> Result<bool> {
    match dir.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
        Ok(meta) if !meta.is_dir() => bail!("Invalid workspace state directory"),
        Ok(_) => Ok(true),
    }
}

/// Move a legacy `<daemon-dir>/sessions.json` into the subtree of the workspace
/// it names, once.
///
/// The document is carried across whole; the only field it changes is the
/// recorded `repository_root`, which is canonicalized (see below). The locator,
/// record, and locks it sat beside belong to the daemon rather than to the
/// workspace, so they stay where they are. Returns the subtree the document
/// landed in, or `None` when there is no legacy document left to move.
///
/// The document is written to its new home *before* the legacy copy is removed,
/// so an interrupted migration retries from the legacy position instead of
/// losing state. Two processes that reach an unmigrated data directory at the
/// same moment therefore converge: the second finds an authoritative document in
/// the subtree and retires the legacy bytes instead of overwriting them.
///
/// # Errors
///
/// Returns an error when the legacy document cannot be read, when its subtree
/// cannot be resolved, or when the move itself fails. A legacy document that
/// cannot be parsed fails closed here rather than being ignored: it names the
/// workspace this daemon would otherwise adopt.
pub fn migrate_legacy(daemon_dir: &Path) -> Result<Option<WorkspaceState>> {
    let legacy = daemon_dir.join(LEGACY_STATE_FILE);
    let Some(mut document) = json_file::read::<serde_json::Value>(&legacy)
        .with_context(|| format!("could not read {}", legacy.display()))?
    else {
        return Ok(None);
    };
    let recorded = document
        .get(LEGACY_ROOT_FIELD)
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .with_context(|| format!("{} records no workspace", legacy.display()))?;
    // The daemon keys everything — the subtree, the fence, the worktree paths —
    // on the *canonical* workspace root. A legacy document may record another
    // spelling of the same workspace: a symlinked ancestor, or the `/tmp` →
    // `/private/tmp` firmlink on macOS. Both the destination *and the recorded
    // field* are canonicalized, because either one left in the old spelling
    // splits the workspace in two: the daemon fences and opens one spelling while
    // the migrated document describes the other, and every session the document
    // held is orphaned beside it.
    //
    // A root that no longer resolves keeps its recorded spelling: the workspace
    // is gone, so there is no canonical form to prefer, and the bytes are still
    // worth moving out of the legacy position.
    let root = paths::canonical_workspace_root(&recorded).unwrap_or(recorded);
    if let Some(canonical) = root.to_str() {
        document[LEGACY_ROOT_FIELD] = serde_json::Value::String(canonical.to_owned());
    }
    let state = resolve(daemon_dir, &root)?;
    let target = state.dir.join(LEGACY_STATE_FILE);
    // A subtree that already holds a lifecycle document is authoritative: this
    // process must not overwrite it with an older whole-document snapshot. The
    // legacy bytes are retired beside the daemon instead, the way the runtime
    // migration retires the stores it replaced.
    let retired = target.exists();
    if retired {
        // The subtree already holds an authoritative document; the legacy bytes
        // are retired rather than written over it.
        let destination = daemon_dir.join(LEGACY_RETIRED_FILE);
        let failure = format!(
            "could not move {} to {}",
            legacy.display(),
            destination.display()
        );
        std::fs::rename(&legacy, &destination).context(failure)?;
    } else {
        // Written before the legacy copy is removed, so an interrupted migration
        // is retried from the legacy position rather than losing the document.
        let failure = format!("could not write {}", target.display());
        json_file::write_atomic(state.dir(), &target, &document).context(failure)?;
        let failure = format!("could not remove {}", legacy.display());
        std::fs::remove_file(&legacy).context(failure)?;
    }
    let record = MigrationRecord {
        schema: "usagi-lifecycle-migration-v1".into(),
        root: state.root.clone(),
        moved_to: state.dir.clone(),
        retired,
    };
    let path = daemon_dir.join(MIGRATION_RECORD_FILE);
    let failure = format!("could not record the migration in {}", daemon_dir.display());
    json_file::write_atomic(daemon_dir, &path, &record).context(failure)?;
    Ok(Some(state))
}

/// The canonical root a subtree records, or `None` when the subtree does not
/// exist or has no recorded root yet.
fn recorded_root(dir: &Path) -> Result<Option<RecordedRoot>> {
    let path = dir.join(paths::WORKSPACE_STATE_ROOT_FILE);
    json_file::read_bounded(&path, 64 * 1024)
        .with_context(|| format!("could not read {}", path.display()))
}

/// Create a subtree with the daemon-private mode its parent already uses.
fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).context(format!("could not create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .context(format!("could not restrict {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon_dir() -> tempfile::TempDir {
        tempfile::tempdir_in("/tmp").unwrap()
    }

    #[test]
    fn a_resolved_subtree_records_its_root_and_is_returned_again() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");

        let first = resolve(daemon.path(), &root).unwrap();
        assert_eq!(first.root(), root);
        assert_eq!(
            first.dir(),
            paths::workspace_state_dir(daemon.path(), &root, 0)
        );

        // The recorded root makes the second resolution a lookup, not a second
        // subtree for the same workspace.
        assert_eq!(resolve(daemon.path(), &root).unwrap(), first);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(first.dir()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[test]
    fn a_replaced_directory_cannot_inherit_sessions_or_its_parents_memory() {
        let daemon = daemon_dir();
        let project = tempfile::tempdir().unwrap();
        let parent = project.path().canonicalize().unwrap();
        let root = parent.join("project");
        let old = parent.join("old");
        std::fs::create_dir(&root).unwrap();
        let outer = resolve(daemon.path(), &parent).unwrap();
        assert_eq!(recorded(daemon.path(), &root).unwrap(), None);
        let state = resolve(daemon.path(), &root).unwrap();
        let marker = state.dir().join(paths::WORKSPACE_STATE_ROOT_FILE);
        let lifecycle = state.dir().join(LEGACY_STATE_FILE);
        std::fs::write(&lifecycle, "push").unwrap();
        let before = std::fs::read(&marker).unwrap();
        let pinned = std::fs::File::open(&root).unwrap();

        std::fs::write(root.join("notes"), "an ordinary edit").unwrap();
        assert_eq!(resolve(daemon.path(), &root).unwrap(), state);
        assert!(state.matches_original());
        assert!(state.matches_directory(&pinned.metadata().unwrap()));
        outer.verify_path(&parent).unwrap();
        outer.verify_path(&root.join("src")).unwrap();

        std::fs::rename(&root, &old).unwrap();
        assert!(!state.matches_original());
        std::fs::create_dir_all(root.join("src")).unwrap();
        assert!(!state.matches_directory(&root.metadata().unwrap()));
        assert!(!state.matches_original());
        let error = resolve(daemon.path(), &root).unwrap_err();
        assert!(error.is::<WorkspaceReplaced>());
        assert!(error.to_string().contains("Open → Ctrl-X"));
        assert!(error.to_string().contains("usagi clean --forget <PATH>"));
        assert!(error.to_string().contains("--apply"));
        outer.verify_path(&parent.join("other")).unwrap();
        let error = outer.verify_path(&root.join("src")).unwrap_err();
        assert!(error.is::<WorkspaceReplaced>());
        let child = verified_owner(daemon.path(), &root.join("src")).unwrap_err();
        assert!(child.is::<WorkspaceReplaced>());
        assert_eq!(verified_owner(daemon.path(), &parent).unwrap(), Some(outer));
        assert_eq!(recorded(daemon.path(), &root).unwrap(), Some(state));
        assert_eq!(std::fs::read(marker).unwrap(), before);
        assert_eq!(std::fs::read_to_string(lifecycle).unwrap(), "push");
    }

    #[test]
    fn a_new_creation_time_distinguishes_a_reused_directory_inode() {
        let mut identity = WorkspaceIdentity {
            directory: DirectoryIdentity {
                device: 1,
                inode: 2,
                created: Some(SystemTime::UNIX_EPOCH),
            },
            git_common: None,
        };
        let old = identity;
        identity.directory.created =
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1));
        assert!(
            old.verify(Some(identity))
                .unwrap_err()
                .is::<WorkspaceReplaced>()
        );
    }

    #[test]
    fn git_initialization_and_branch_edits_preserve_a_workspace_but_replacing_git_does_not() {
        let daemon = daemon_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let plain = resolve(daemon.path(), &root).unwrap();
        let git = root.join(".git");
        std::fs::create_dir(&git).unwrap();
        plain.verify().unwrap();
        assert!(!plain.matches_original());
        let initialized = resolve(daemon.path(), &root).unwrap();
        assert_eq!(initialized.dir(), plain.dir());
        std::fs::write(git.join("HEAD"), "ref: refs/heads/next").unwrap();
        std::fs::write(git.join("config"), "private-remote").unwrap();
        assert_eq!(resolve(daemon.path(), &root).unwrap(), initialized);
        assert!(initialized.matches_original());
        let marker = initialized.dir().join(paths::WORKSPACE_STATE_ROOT_FILE);
        assert!(
            !std::fs::read_to_string(marker)
                .unwrap()
                .contains("private-remote")
        );

        std::fs::rename(&git, root.join("prior-git")).unwrap();
        std::fs::create_dir(&git).unwrap();
        assert!(!initialized.matches_original());
        assert!(
            resolve(daemon.path(), &root)
                .unwrap_err()
                .is::<WorkspaceReplaced>()
        );
    }

    #[test]
    fn linked_worktrees_use_the_common_directory_without_storing_its_path() {
        let daemon = daemon_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().join("worktree");
        let common = project.path().join("private-origin");
        let admin = common.join("worktrees/item");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(&admin).unwrap();
        let pointer = root.join(".git");
        std::fs::write(&pointer, "gitdir: ../private-origin/worktrees/item\n").unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let state = resolve(daemon.path(), &root).unwrap();
        let marker = state.dir().join(paths::WORKSPACE_STATE_ROOT_FILE);
        assert!(
            !std::fs::read_to_string(marker)
                .unwrap()
                .contains("private-origin")
        );
        std::fs::write(&pointer, format!("gitdir: {}\n", admin.display())).unwrap();
        state.verify().unwrap();
        std::fs::rename(&common, project.path().join("old")).unwrap();
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        assert!(state.verify().unwrap_err().is::<WorkspaceReplaced>());
    }

    #[test]
    fn path_only_registrations_gain_a_proof_only_on_adoption() {
        let daemon = daemon_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let dir = paths::workspace_state_dir(daemon.path(), &root, 0);
        let marker = dir.join(paths::WORKSPACE_STATE_ROOT_FILE);
        assert_eq!(
            recorded(&daemon.path().join("missing"), &root).unwrap(),
            None
        );
        assert!(!daemon.path().join("missing").exists());
        assert_eq!(recorded(daemon.path(), &root).unwrap(), None);
        assert!(!dir.exists());
        create_private_dir(&dir).unwrap();
        let legacy = serde_json::json!({"root": root, "extra": 7}).to_string();
        std::fs::write(&marker, &legacy).unwrap();
        let original = verified_owner(daemon.path(), &root).unwrap().unwrap();
        assert!(!original.matches_original());
        assert!(!original.matches_directory(&root.metadata().unwrap()));
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), legacy);

        let adopted = resolve(daemon.path(), &root).unwrap();
        assert_eq!(adopted.dir(), dir);
        assert!(adopted.matches_original());
        let persisted = recorded_root(&dir).unwrap().unwrap();
        assert_eq!(persisted.extra["extra"], 7);
        assert_eq!(recorded(daemon.path(), &root).unwrap(), Some(adopted));
    }

    #[test]
    fn registration_inspection_refuses_links_and_unusable_directories() {
        use std::os::unix::fs::symlink;

        let daemon = daemon_dir();
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let link = daemon.path().join("link");
        symlink(daemon.path(), &link).unwrap();
        assert!(recorded(&link, root).is_err());
        let container = daemon.path().join(paths::WORKSPACE_STATE_DIR);
        symlink(root, &container).unwrap();
        assert!(recorded(daemon.path(), root).is_err());
        let invalid = Path::new("invalid\0path");
        assert!(recorded(invalid, root).is_err());
        assert!(WorkspaceIdentity::observe(invalid).is_err());
        assert!(WorkspaceIdentity::observe(&link).is_err());
    }

    #[test]
    fn a_taken_candidate_is_probed_past_rather_than_shared() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");
        let intruder = PathBuf::from("/workspace/other");

        // Simulate a digest collision by recording another workspace under the
        // name this root would take.
        let taken = paths::workspace_state_dir(daemon.path(), &root, 0);
        create_private_dir(&taken).unwrap();
        json_file::write_atomic(
            &taken,
            &taken.join(paths::WORKSPACE_STATE_ROOT_FILE),
            &RecordedRoot {
                root: intruder.clone(),
                identity: None,
                extra: serde_json::Map::new(),
            },
        )
        .unwrap();

        let state = resolve(daemon.path(), &root).unwrap();
        assert_eq!(state.root(), root);
        assert_eq!(
            state.dir(),
            paths::workspace_state_dir(daemon.path(), &root, 1)
        );
        // The intruder keeps its own subtree untouched.
        assert_eq!(recorded_root(&taken).unwrap().unwrap().root, intruder);

        // With the normal mapping this marker is misplaced. When the roots
        // genuinely share candidates, each lookup must find only its own one.
        let misplaced = recorded(daemon.path(), &root).unwrap_err();
        assert!(
            misplaced
                .to_string()
                .contains("Misplaced workspace root.json")
        );
        let shared_slots = |owner: &Path, attempt| {
            let key = if owner == intruder { &root } else { owner };
            paths::workspace_state_dir(daemon.path(), key, attempt)
        };
        assert_eq!(recorded_in_slots(&root, shared_slots).unwrap(), Some(state));
        let lookup = || recorded_in_slots(&intruder, shared_slots);
        let other = lookup().unwrap().unwrap();
        assert_eq!(other.root(), intruder);
        assert_eq!(other.dir(), taken);

        // Even after a valid collision, a later slot must not hide a bad marker.
        let marker = shared_slots(&root, 2).join(paths::WORKSPACE_STATE_ROOT_FILE);
        create_private_dir(&marker).unwrap();
        assert!(
            lookup()
                .unwrap_err()
                .to_string()
                .contains("Invalid workspace root.json")
        );
        std::fs::remove_dir(&marker).unwrap();
        std::fs::write(&marker, r#"{"root":"/unrelated"}"#).unwrap();
        assert!(
            lookup()
                .unwrap_err()
                .to_string()
                .contains("Misplaced workspace root.json")
        );
        std::fs::copy(taken.join(paths::WORKSPACE_STATE_ROOT_FILE), &marker).unwrap();
        assert!(
            lookup()
                .unwrap_err()
                .to_string()
                .contains("Ambiguous workspace registration")
        );
    }

    #[test]
    fn an_exhausted_probe_refuses_instead_of_sharing() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");
        for attempt in 0..MAX_PROBE_ATTEMPTS {
            let dir = paths::workspace_state_dir(daemon.path(), &root, attempt);
            create_private_dir(&dir).unwrap();
            json_file::write_atomic(
                &dir,
                &dir.join(paths::WORKSPACE_STATE_ROOT_FILE),
                &RecordedRoot {
                    root: PathBuf::from(format!("/workspace/other/{attempt}")),
                    identity: None,
                    extra: serde_json::Map::new(),
                },
            )
            .unwrap();
        }

        let error = resolve(daemon.path(), &root).unwrap_err();
        assert!(
            format!("{error:#}").contains("no free daemon state subtree"),
            "{error:#}"
        );
    }

    #[test]
    fn a_corrupt_recorded_root_fails_closed() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");
        let dir = paths::workspace_state_dir(daemon.path(), &root, 0);
        create_private_dir(&dir).unwrap();
        std::fs::write(dir.join(paths::WORKSPACE_STATE_ROOT_FILE), "not json").unwrap();

        let error = resolve(daemon.path(), &root).unwrap_err();
        assert!(format!("{error:#}").contains("root.json"), "{error:#}");
        let error = adopted(daemon.path()).unwrap_err();
        assert!(format!("{error:#}").contains("root.json"), "{error:#}");
    }

    #[test]
    fn verified_owner_never_skips_an_incomplete_nested_registration() {
        let daemon = daemon_dir();
        let parent = Path::new("/workspace");
        let child = parent.join("child");
        let target = child.join("src");
        let lookup = || verified_owner(daemon.path(), &target);
        assert_eq!(lookup().unwrap(), None);
        let outer = resolve(daemon.path(), parent).unwrap();
        assert_eq!(lookup().unwrap(), Some(outer));
        let inner = resolve(daemon.path(), &child).unwrap();
        let unrelated = resolve(daemon.path(), Path::new("/elsewhere")).unwrap();
        let marker = paths::WORKSPACE_STATE_ROOT_FILE;
        std::fs::write(unrelated.dir().join(marker), "invalid").unwrap();
        assert_eq!(lookup().unwrap().as_ref(), Some(&inner));
        let path = inner.dir().join(marker);
        std::fs::write(&path, "invalid").unwrap();
        assert!(lookup().is_err());
        std::fs::write(&path, r#"{"root":"/another"}"#).unwrap();
        assert!(lookup().is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(lookup().is_err());
        std::fs::create_dir(&path).unwrap();
        assert!(lookup().is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_dir(inner.dir()).unwrap();
        std::fs::write(inner.dir(), "invalid").unwrap();
        assert!(lookup().is_err());
    }

    #[test]
    fn verified_owner_checks_probe_slots_and_refuses_duplicate_owners() {
        let daemon = daemon_dir();
        let root = Path::new("/workspace");
        let lookup = || verified_owner(daemon.path(), root);
        let state = resolve(daemon.path(), root).unwrap();
        let slot = paths::workspace_state_dir(daemon.path(), root, 1);
        std::fs::rename(state.dir(), &slot).unwrap();
        assert_eq!(lookup().unwrap().unwrap().dir(), slot);
        resolve(daemon.path(), root).unwrap();
        assert!(lookup().is_err());
        let blocked = daemon.path().join("file");
        std::fs::write(&blocked, "").unwrap();
        assert!(verified_owner(&blocked, root).is_err());
    }

    #[test]
    fn adoption_lists_recorded_subtrees_and_ignores_the_rest() {
        let daemon = daemon_dir();
        assert_eq!(adopted(daemon.path()).unwrap(), [] as [WorkspaceState; 0]);

        let two = resolve(daemon.path(), Path::new("/workspace/two")).unwrap();
        let one = resolve(daemon.path(), Path::new("/workspace/one")).unwrap();
        // A directory without a recorded root has no authority yet, and a plain
        // file or symlink in the container is not a subtree at all.
        let container = daemon.path().join(paths::WORKSPACE_STATE_DIR);
        create_private_dir(&container.join("partial")).unwrap();
        std::fs::write(container.join("stray"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(two.dir(), container.join("link-to-two")).unwrap();

        let roots: Vec<_> = adopted(daemon.path())
            .unwrap()
            .into_iter()
            .map(|state| state.root)
            .collect();
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/workspace/one"),
                PathBuf::from("/workspace/two")
            ]
        );
        assert_eq!(siblings(two.dir()).unwrap(), [one]);
    }

    #[test]
    fn siblings_are_the_other_workspaces_adopted_in_the_same_container() {
        let daemon = daemon_dir();
        let own = resolve(daemon.path(), Path::new("/workspace/own")).unwrap();
        assert_eq!(siblings(own.dir()).unwrap(), [] as [WorkspaceState; 0]);

        let two = resolve(daemon.path(), Path::new("/workspace/two")).unwrap();
        let one = resolve(daemon.path(), Path::new("/workspace/one")).unwrap();
        assert_eq!(siblings(own.dir()).unwrap(), [one, two]);

        // A state directory without a container names no neighbourhood at all.
        let error = siblings(Path::new("/")).unwrap_err();
        assert!(format!("{error:#}").contains("no containing directory"));
    }

    #[test]
    fn an_unreadable_container_is_reported() {
        let daemon = daemon_dir();
        // A file where the container belongs cannot be enumerated, and pretending
        // it is empty would let a second subtree be created for every workspace.
        std::fs::write(daemon.path().join(paths::WORKSPACE_STATE_DIR), "").unwrap();
        let error = adopted(daemon.path()).unwrap_err();
        assert!(format!("{error:#}").contains("could not read"), "{error:#}");
    }

    #[test]
    fn the_owner_of_a_path_is_its_closest_adopted_ancestor() {
        let daemon = daemon_dir();
        resolve(daemon.path(), Path::new("/workspace/one")).unwrap();
        resolve(daemon.path(), Path::new("/workspace/one/nested")).unwrap();

        // Exact match, ancestor match, and longest-match-wins.
        for (candidate, expected) in [
            ("/workspace/one", "/workspace/one"),
            ("/workspace/one/.usagi/sessions/work", "/workspace/one"),
            ("/workspace/one/nested/deep", "/workspace/one/nested"),
        ] {
            let owner = owner(daemon.path(), Path::new(candidate)).unwrap().unwrap();
            assert_eq!(owner.root(), Path::new(expected), "{candidate}");
        }

        // A sibling that merely shares a prefix in spelling is not a child, and
        // an unadopted workspace has no owner at all.
        assert_eq!(
            owner(daemon.path(), Path::new("/workspace/one-2")).unwrap(),
            None
        );
        assert_eq!(owner(daemon.path(), Path::new("/elsewhere")).unwrap(), None);
    }

    #[test]
    fn a_legacy_document_moves_into_its_workspace_subtree_once() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");
        let legacy = daemon.path().join(LEGACY_STATE_FILE);
        std::fs::write(
            &legacy,
            r#"{"repository_root":"/workspace/one","state":{}}"#,
        )
        .unwrap();

        let state = migrate_legacy(daemon.path()).unwrap().unwrap();
        assert_eq!(state.root(), root);
        assert!(!legacy.exists());
        assert!(state.dir().join(LEGACY_STATE_FILE).exists());
        let record: MigrationRecord = json_file::read(&daemon.path().join(MIGRATION_RECORD_FILE))
            .unwrap()
            .unwrap();
        assert_eq!(record.root, root);
        assert!(!record.retired);

        // The migration is one-way: with nothing left to move it is a no-op.
        assert_eq!(migrate_legacy(daemon.path()).unwrap(), None);
    }

    /// A legacy document may record a different spelling of the same workspace:
    /// a symlinked ancestor, or the `/tmp` → `/private/tmp` firmlink on macOS.
    /// The daemon keys the subtree by the canonical root, so the migration must
    /// too — otherwise the daemon opens an empty subtree beside the migrated one
    /// and every session the document held is silently orphaned.
    #[test]
    fn a_legacy_document_moves_to_the_canonical_spelling_of_its_workspace() {
        let daemon = daemon_dir();
        let workspace = tempfile::tempdir_in("/tmp").unwrap();
        let real = workspace.path().join("workspace");
        std::fs::create_dir(&real).unwrap();
        let link = workspace.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = paths::canonical_workspace_root(&real).unwrap();

        // The document records the workspace through the symlink.
        let legacy = daemon.path().join(LEGACY_STATE_FILE);
        std::fs::write(
            &legacy,
            format!(
                r#"{{"repository_root":{:?},"root_worktree_id":"8adf6382-cb49-4446-9323-560cad878712","state":{{"kept":true}}}}"#,
                link.to_str().unwrap()
            ),
        )
        .unwrap();

        let state = migrate_legacy(daemon.path()).unwrap().unwrap();
        assert_eq!(state.root(), canonical);
        assert_eq!(
            state.dir(),
            paths::workspace_state_dir(daemon.path(), &canonical, 0)
        );
        // The recorded root is canonical too. Leaving the old spelling in the
        // document would split the workspace: the daemon keys its fence, subtree,
        // and worktree paths on what the document says, so it would open an empty
        // subtree beside this one and orphan everything the document holds.
        let migrated: serde_json::Value = json_file::read(&state.dir().join(LEGACY_STATE_FILE))
            .unwrap()
            .unwrap();
        assert_eq!(
            migrated["repository_root"].as_str(),
            canonical.to_str(),
            "the migrated document must describe the canonical workspace"
        );
        // And it is the subtree a later resolution of the same workspace finds,
        // which is the whole point: the daemon must open the migrated document.
        assert_eq!(resolve(daemon.path(), &canonical).unwrap(), state);
        // Everything else in the document survives the rewrite.
        assert_eq!(migrated["state"]["kept"], serde_json::json!(true));
        assert_eq!(
            migrated["root_worktree_id"].as_str(),
            Some("8adf6382-cb49-4446-9323-560cad878712")
        );
    }

    #[test]
    fn a_legacy_document_is_retired_when_the_subtree_already_holds_one() {
        let daemon = daemon_dir();
        let root = PathBuf::from("/workspace/one");
        let state = resolve(daemon.path(), &root).unwrap();
        std::fs::write(
            state.dir().join(LEGACY_STATE_FILE),
            r#"{"authoritative":true}"#,
        )
        .unwrap();
        let legacy = daemon.path().join(LEGACY_STATE_FILE);
        std::fs::write(&legacy, r#"{"repository_root":"/workspace/one"}"#).unwrap();

        let migrated = migrate_legacy(daemon.path()).unwrap().unwrap();
        assert_eq!(migrated, state);
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read_to_string(state.dir().join(LEGACY_STATE_FILE)).unwrap(),
            r#"{"authoritative":true}"#
        );
        assert!(daemon.path().join(LEGACY_RETIRED_FILE).exists());
        let record: MigrationRecord = json_file::read(&daemon.path().join(MIGRATION_RECORD_FILE))
            .unwrap()
            .unwrap();
        assert!(record.retired);
    }

    #[test]
    fn a_corrupt_legacy_document_fails_closed() {
        let daemon = daemon_dir();
        std::fs::write(daemon.path().join(LEGACY_STATE_FILE), "not json").unwrap();
        let error = migrate_legacy(daemon.path()).unwrap_err();
        assert!(format!("{error:#}").contains("sessions.json"), "{error:#}");

        // A document that parses but names no workspace is the same kind of
        // failure: it is the only thing that says which workspace this state
        // belongs to, so guessing would attach it to the wrong one.
        std::fs::write(
            daemon.path().join(LEGACY_STATE_FILE),
            r#"{"state":{"sessions":[]}}"#,
        )
        .unwrap();
        let error = migrate_legacy(daemon.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("records no workspace"),
            "{error:#}"
        );
    }

    // Linux permits non-UTF-8 filenames; macOS filesystems reject their creation.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_canonical_root_does_not_consume_the_legacy_document() {
        use std::os::unix::ffi::OsStringExt as _;

        let daemon = tempfile::tempdir().unwrap();
        let real = daemon
            .path()
            .join(std::ffi::OsString::from_vec(b"workspace-\xff".to_vec()));
        std::fs::create_dir(&real).unwrap();
        let link = daemon.path().join("readable-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let legacy = daemon.path().join(LEGACY_STATE_FILE);
        let before = serde_json::to_vec(&serde_json::json!({
            "repository_root": link,
            "state": { "retained": true },
        }))
        .unwrap();
        std::fs::write(&legacy, &before).unwrap();

        assert!(migrate_legacy(daemon.path()).is_err());
        assert_eq!(std::fs::read(legacy).unwrap(), before);
    }

    #[test]
    fn a_subtree_that_cannot_be_resolved_stops_the_migration() {
        let daemon = daemon_dir();
        let root = daemon.path().join("workspace");
        std::fs::write(
            daemon.path().join(LEGACY_STATE_FILE),
            format!(r#"{{"repository_root":{:?}}}"#, root.to_str().unwrap()),
        )
        .unwrap();
        // Replace the resolved subtree with a file so the rename into it fails.
        let subtree = paths::workspace_state_dir(daemon.path(), &root, 0);
        resolve(daemon.path(), &root).unwrap();
        std::fs::remove_dir_all(&subtree).unwrap();
        std::fs::write(&subtree, "").unwrap();

        let error = migrate_legacy(daemon.path()).unwrap_err();
        assert!(format!("{error:#}").contains("could not read"), "{error:#}");
    }
}
