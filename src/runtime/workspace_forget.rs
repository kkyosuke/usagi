//! Forget a registration and the state owned by its exact daemon identity.
//!
//! This is an offline operation. Tenant retirement alone loses neither the
//! lifecycle nor the retained runtime shards. A live daemon could write either
//! back from memory, even if the workspace is no longer open in the TUI.

mod files;
mod ledgers;

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use usagi_core::domain::id::{SessionId, WorkspaceId};
use usagi_core::domain::session_lifecycle::WorkspaceLifecycleState;
use usagi_core::domain::workspace::Workspace;
use usagi_core::infrastructure::paths::WORKSPACE_STATE_DIR;
use usagi_core::infrastructure::store::dispatch::DispatchStore;
use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_core::infrastructure::workspace_state::{self, WorkspaceState};
use usagi_core::usecase::workspace::forget_with;
use usagi_daemon::infrastructure::generation_registry::read_registry_document;
use usagi_daemon::usecase::authority::registry::DEFAULT_GENERATION_LIMIT;
use usagi_daemon::usecase::generation::{GenerationRole, ProcessObservation};

use super::{clean, daemon::observe_generation_process};

pub(super) const BUSY: &str = "Daemon is in use. Run usagi daemon stop, then retry.";
const CHANGED: &str = "Project changed. Refresh the list and retry.";

/// A confirmation opened before another client removed and re-registered
/// this path must not authorize removing the new registration.
pub(super) fn forget_registered(
    storage: &Storage,
    expected: &[Workspace],
    missing_only: bool,
) -> io::Result<Vec<PathBuf>> {
    let paths = expected.iter().map(|w| w.path.clone()).collect::<Vec<_>>();
    forget_matching(storage, &paths, missing_only, |workspace, _| {
        expected
            .iter()
            .any(|old| old.path == workspace.path && old.created_at == workspace.created_at)
    })
}

/// CLI discovery and apply are separate. Fence the original registration and
/// the lifecycle, even when discovery found only a registration.
pub(super) fn clean_registered(
    storage: &Storage,
    expected: &Workspace,
    workspace_id: Option<WorkspaceId>,
) -> io::Result<()> {
    let removed = forget_matching(
        storage,
        std::slice::from_ref(&expected.path),
        true,
        |workspace, id| workspace.created_at == expected.created_at && id == workspace_id,
    )?;
    if removed.is_empty() {
        return Err(io::Error::other(CHANGED));
    }
    Ok(())
}

fn forget_matching(
    storage: &Storage,
    paths: &[PathBuf],
    missing_only: bool,
    matches: impl Fn(&Workspace, Option<WorkspaceId>) -> bool,
) -> io::Result<Vec<PathBuf>> {
    let data = storage.dir();
    verify_data_home(data)?;
    // Keep custody until the registry commit. Acquire it lazily so a missing
    // project which has reappeared is a no-op, even while the daemon runs.
    let mut custody = None;
    forget_with(
        storage,
        Some(paths),
        |path| Ok(!missing_only || absent(path)?),
        |registered| {
            if custody.is_none() {
                custody = Some(exclude_writers(data)?);
            }
            let root = &registered.path;
            let target = Target::read(data, root)?;
            let id = target.as_ref().and_then(Target::id);
            if !matches(registered, id) || (missing_only && !absent(root)?) {
                return Err(io::Error::other(CHANGED).into());
            }
            if let Some(target) = target {
                target.purge(data, missing_only)?;
            }
            Ok(())
        },
    )
    .map_err(io::Error::other)
}

/// A missing, previously adopted workspace may have no TUI registration.
/// Recheck both facts while holding the same locks as the registered path.
pub(super) fn clean_unregistered(
    storage: &Storage,
    root: &Path,
    dir: &Path,
    workspace_id: WorkspaceId,
) -> io::Result<()> {
    verify_data_home(storage.dir())?;
    let _registry = storage.lock().map_err(io::Error::other)?;
    let _custody = exclude_writers(storage.dir())?;
    if storage
        .load_workspaces()
        .map_err(io::Error::other)?
        .iter()
        .any(|w| w.path == root)
    {
        return Err(io::Error::other(CHANGED));
    }
    let Some(target) = Target::read(storage.dir(), root)? else {
        return Err(io::Error::other(CHANGED));
    };
    if target.state.dir() != dir || target.id() != Some(workspace_id) {
        return Err(io::Error::other(CHANGED));
    }
    clean::ensure_data_unlinked(&storage.dir().join("daemon"), root, dir)?;
    target.purge(storage.dir(), true)
}

/// Do not follow dangling symlinks or treat an unreadable ancestor as proof
/// that a directory has disappeared.
fn absent(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn verify_data_home(data: &Path) -> io::Result<()> {
    let daemon = data.join("daemon");
    if data.canonicalize()? != data || (!absent(&daemon)? && !daemon.symlink_metadata()?.is_dir()) {
        return Err(io::Error::other("Cannot verify project data directory."));
    }
    Ok(())
}

/// The singleton excludes the serving daemon. Bootstrap and lifecycle custody
/// also keep a replacement out of the window before it takes the singleton.
/// A draining predecessor can outlive that lock, so check retained owners too.
fn exclude_writers(data: &Path) -> io::Result<[File; 3]> {
    let daemon = data.join("daemon");
    let locks = [
        clean::acquire_exclusive_fence(&daemon.join("bootstrap.lock"), BUSY)?,
        clean::acquire_exclusive_fence(&daemon.join("lifecycle.lock"), BUSY)?,
        clean::acquire_daemon_fence(&daemon)?,
    ];
    if let Some(registry) = read_registry_document(data).map_err(io::Error::other)? {
        registry
            .validate(DEFAULT_GENERATION_LIMIT)
            .map_err(io::Error::other)?;
        if registry.handoff.is_some()
            || registry.generations.iter().any(|owner| {
                owner.role != GenerationRole::Retired
                    && observe_generation_process(&owner.process) != ProcessObservation::Gone
            })
        {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, BUSY));
        }
    }
    if !absent(&daemon.join("agent-restart.json"))?
        || !absent(&daemon.join("agent-restart-intent.json"))?
    {
        return Err(io::Error::other(
            "Daemon restart is pending. Finish recovery and retry.",
        ));
    }
    Ok(locks)
}

struct Target {
    state: WorkspaceState,
    lifecycle: Option<WorkspaceLifecycleState>,
}

impl Target {
    fn id(&self) -> Option<WorkspaceId> {
        self.lifecycle.as_ref().map(|state| state.workspace_id)
    }

    fn read(data: &Path, root: &Path) -> io::Result<Option<Self>> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(io::Error::other(
                "Expected an absolute canonical project directory.",
            ));
        }
        // A dangling or redirected parent can make its child look missing.
        // Check the nearest existing ancestor even for a missing root.
        for ancestor in root.ancestors() {
            if !absent(ancestor)? {
                if !ancestor.is_dir() || ancestor.canonicalize()? != ancestor {
                    return Err(io::Error::other("Cannot verify project location."));
                }
                break;
            }
        }
        let daemon = data.join("daemon");
        let state = workspace_state::recorded(&daemon, root).map_err(io::Error::other)?;
        let legacy = read_lifecycle(&daemon)?;
        if legacy.as_ref().is_some_and(|(path, _)| path == root) {
            return Err(io::Error::other(
                "Legacy project state must be migrated before removal.",
            ));
        }
        let adopted = workspace_state::adopted(&daemon).map_err(io::Error::other)?;
        if adopted.iter().any(|entry| {
            entry.root() == root && state.as_ref().is_none_or(|s| s.dir() != entry.dir())
        }) {
            return Err(io::Error::other("Ambiguous project state directory."));
        }
        let Some(state) = state else {
            return Ok(None);
        };
        // The canonical directory contains only daemon lifecycle files. A
        // failed first adoption may have written just the marker.
        for entry in fs::read_dir(state.dir())? {
            let entry = entry?;
            let meta = entry.path().symlink_metadata()?;
            if !meta.is_file()
                || meta.nlink() != 1
                || !matches!(
                    entry.file_name().to_str(),
                    Some("root.json" | "sessions.json" | ".lock")
                )
            {
                return Err(io::Error::other("Unrecognized project lifecycle file."));
            }
        }
        files::check_private_dir(state.dir())?;
        let lifecycle = match read_lifecycle(state.dir())? {
            Some((path, lifecycle)) => {
                if path != root {
                    return Err(io::Error::other(
                        "Project root and session ownership disagree.",
                    ));
                }
                let sessions = session_ids(&lifecycle);
                if let Some((_, other)) = legacy {
                    check_distinct(lifecycle.workspace_id, &sessions, &other)?;
                }
                for sibling in adopted {
                    if sibling.dir() != state.dir()
                        && let Some((_, other)) = read_lifecycle(sibling.dir())?
                    {
                        check_distinct(lifecycle.workspace_id, &sessions, &other)?;
                    }
                }
                Some(lifecycle)
            }
            None => None,
        };
        Ok(Some(Self { state, lifecycle }))
    }

    fn purge(self, data: &Path, missing_only: bool) -> io::Result<()> {
        let root = self.state.root();
        let daemon = data.join("daemon");
        // An interrupted session teardown is durable history when all writers
        // are gone. Check actual process ownership in the ledgers before any
        // mutation. Never resume that teardown or touch its Git worktree.
        if let Some(lifecycle) = self.lifecycle {
            let id = lifecycle.workspace_id;
            ledgers::purge(data, &lifecycle)?;
            DispatchStore::new(&daemon)
                .forget_workspace(id, &session_ids(&lifecycle))
                .map_err(io::Error::other)?;
            files::purge(data, root, id, (!missing_only).then_some(&self.state))?;
        }
        // Leave the ownership proof in place until every dependent store has
        // succeeded. The registry is committed after this callback returns.
        remove_daemon_data(&daemon.join(WORKSPACE_STATE_DIR), self.state.dir())
    }
}

pub(super) fn remove_daemon_data(container: &Path, dir: &Path) -> io::Result<()> {
    if dir.parent() != Some(container) {
        return Err(io::Error::other(
            "daemon data target is outside the workspace-state container",
        ));
    }
    let metadata = fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other(
            "daemon data target is not a real directory",
        ));
    }
    files::remove_private_dir(dir)
}

fn session_ids(lifecycle: &WorkspaceLifecycleState) -> BTreeSet<SessionId> {
    lifecycle.sessions.iter().map(|s| s.session_id).collect()
}

fn check_distinct(
    id: WorkspaceId,
    sessions: &BTreeSet<SessionId>,
    other: &WorkspaceLifecycleState,
) -> io::Result<()> {
    if id == other.workspace_id
        || other
            .sessions
            .iter()
            .any(|session| sessions.contains(&session.session_id))
    {
        return Err(io::Error::other(
            "Multiple projects claim the same workspace or session ID.",
        ));
    }
    Ok(())
}

fn read_lifecycle(dir: &Path) -> io::Result<Option<(PathBuf, WorkspaceLifecycleState)>> {
    let store = DaemonLifecycleStore::new(dir);
    let path = store.state_path();
    if absent(&path)? {
        return Ok(None);
    }
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "Project lifecycle must be a regular file.",
        ));
    }
    store.load_with_workspace().map_err(io::Error::other)
}

#[cfg(test)]
mod tests;
