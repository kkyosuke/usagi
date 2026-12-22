//! Explicit recovery of a single workspace, including CLI-only daemon state.

use std::io;
use std::path::{Path, PathBuf};

use usagi_core::usecase::workspace::forget_unregistered_with;

use super::{
    Storage, Target, Workspace, absent, exclude_writers, forget_matching, verify_data_home,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) registered: bool,
    pub(crate) sessions: usize,
    /// Whether managed files in this project are eligible for cleanup.
    pub(crate) local_files: bool,
}

fn not_found() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "No saved workspace matches this exact path. Check the project path and USAGI_HOME.",
    )
}

fn changed() -> io::Error {
    io::Error::other("Project changed. Preview again before applying.")
}

fn local_files(target: Option<&Target>) -> bool {
    target.is_some_and(|t| t.lifecycle.is_some() && t.state.matches_original())
}

struct Plan {
    root: PathBuf,
    entry: Option<Workspace>,
    target: Option<Target>,
    summary: Summary,
}

impl Plan {
    fn read(storage: &Storage, root: &Path) -> io::Result<Self> {
        // Strip redundant separators and dots without following symlinks or
        // resolving parent components. Target::read rejects either ambiguity.
        let root: PathBuf = root.components().collect();
        let target = Target::read(storage.dir(), &root)?;
        let mut entries = storage
            .load_workspaces()
            .map_err(io::Error::other)?
            .into_iter()
            .filter(|entry| entry.path == root);
        let entry = entries.next();
        if entries.next().is_some() {
            return Err(io::Error::other("Ambiguous project registration."));
        }
        if entry.is_none() && target.is_none() {
            return Err(not_found());
        }
        let summary = Summary {
            registered: entry.is_some(),
            sessions: target
                .as_ref()
                .and_then(|t| t.lifecycle.as_ref())
                .map_or(0, |state| state.sessions.len()),
            local_files: local_files(target.as_ref()),
        };
        Ok(Self {
            root,
            entry,
            target,
            summary,
        })
    }

    fn matches(&self, current: Option<&Target>) -> bool {
        self.target.as_ref() == current && self.summary.local_files == local_files(current)
    }

    fn apply(&self, storage: &Storage) -> io::Result<()> {
        if let Some(expected) = &self.entry {
            let removed = forget_matching(
                storage,
                std::slice::from_ref(&self.root),
                false,
                |entry, current| entry == expected && self.matches(current),
            )?;
            if removed.is_empty() {
                return Err(changed());
            }
            return Ok(());
        }

        let data = storage.dir();
        forget_unregistered_with(
            storage,
            &self.root,
            || {
                let mut custody = exclude_writers(data)?;
                let current = Target::read(data, &self.root)?.ok_or_else(changed)?;
                if !self.matches(Some(&current)) {
                    return Err(changed().into());
                }
                current.purge_contents(data, false, &mut custody)?;
                Ok((current, custody))
            },
            |(current, _custody)| {
                current.finish(data)?;
                Ok(())
            },
        )
        .map_err(io::Error::other)
    }
}

/// Preview is read-only, including for an unknown path. Apply takes a fresh
/// snapshot and compares it again under the registry and daemon writer locks.
pub(crate) fn forget(data_dir: &Path, root: &Path, apply: bool) -> io::Result<Summary> {
    if absent(data_dir)? {
        return Err(not_found());
    }
    let storage = verify_data_home(data_dir)?;
    let plan = Plan::read(&storage, root)?;
    if apply {
        plan.apply(&storage)?;
    } else {
        storage.load_unites().map_err(io::Error::other)?;
        storage.load_last_projects().map_err(io::Error::other)?;
    }
    Ok(plan.summary)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use chrono::Utc;
    use usagi_core::domain::{
        id::WorkspaceId,
        recent::{LastProjectSet, Unite},
        session_lifecycle::{ManagedSession, WorkspaceLifecycleState},
    };
    use usagi_core::infrastructure::{
        store::lifecycle::DaemonLifecycleStore,
        workspace_state::{self, WorkspaceState},
    };
    use usagi_core::usecase::workspace::open;
    use usagi_daemon::infrastructure::unix_transport::ensure_private_dir;

    use super::*;

    fn fixture() -> (tempfile::TempDir, Storage, WorkspaceState) {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let data = base.join("data");
        let root = base.join("project");
        ensure_private_dir(&data).unwrap();
        ensure_private_dir(&data.join("daemon")).unwrap();
        fs::create_dir(&root).unwrap();
        let state = workspace_state::resolve(&data.join("daemon"), &root).unwrap();
        let mut lifecycle = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
        lifecycle
            .sessions
            .push(ManagedSession::adopt_available("push".into(), Utc::now()));
        DaemonLifecycleStore::new(state.dir())
            .initialize(&lifecycle, &root)
            .unwrap();
        (temp, Storage::new(data), state)
    }

    #[test]
    fn cli_only_replacement_keeps_new_files_and_forgets_only_exact_history_on_apply() {
        let (_temp, storage, state) = fixture();
        let data = storage.dir();
        let root = state.root();
        let other = open(&storage, &root.with_file_name("other"), Utc::now()).unwrap();
        let last = LastProjectSet {
            paths: vec![root.to_owned(), other.path.clone()],
            active: root.to_owned(),
        };
        let group = Unite::new(last.paths.clone(), Utc::now());
        storage.save_unites(std::slice::from_ref(&group)).unwrap();
        storage.save_last_projects(&last).unwrap();
        fs::rename(root, root.with_file_name("moved")).unwrap();
        fs::create_dir_all(root.join(".usagi/sessions/push")).unwrap();
        let keep = root.join(".usagi/sessions/push/work");
        fs::write(&keep, "untouched").unwrap();
        let marker = state.dir().join("root.json");
        let before = fs::read(&marker).unwrap();
        let summary = Summary {
            registered: false,
            sessions: 1,
            local_files: false,
        };

        assert_eq!(forget(data, &root.join("."), false).unwrap(), summary);
        assert_eq!(fs::read(&marker).unwrap(), before);
        assert_eq!(storage.load_unites().unwrap(), [group]);
        assert_eq!(storage.load_last_projects().unwrap(), Some(last));
        assert!(!data.join("daemon/daemon.lock").exists());
        assert_eq!(forget(data, root, true).unwrap(), summary);
        assert!(!state.dir().exists());
        assert_eq!(fs::read_to_string(keep).unwrap(), "untouched");
        assert_eq!(fs::read_dir(root.join(".usagi")).unwrap().count(), 1);
        assert_eq!(
            storage.load_unites().unwrap()[0].paths,
            std::slice::from_ref(&other.path)
        );
        assert_eq!(
            storage.load_last_projects().unwrap(),
            Some(LastProjectSet {
                paths: vec![other.path.clone()],
                active: other.path.clone(),
            })
        );
        assert_eq!(storage.load_workspaces().unwrap(), [other]);
        assert_eq!(
            forget(data, root, true).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn path_only_marker_is_never_adopted_by_preview_or_apply() {
        let (_temp, storage, state) = fixture();
        let marker = state.dir().join("root.json");
        let legacy = serde_json::json!({"root": state.root()}).to_string();
        fs::write(&marker, &legacy).unwrap();
        fs::create_dir(state.root().join(".usagi")).unwrap();
        let summary = forget(storage.dir(), state.root(), false).unwrap();
        assert!(!summary.local_files);
        assert_eq!(fs::read_to_string(marker).unwrap(), legacy);
        assert!(!storage.dir().join(".lock").exists());
        assert_eq!(forget(storage.dir(), state.root(), true).unwrap(), summary);
        assert!(!state.dir().exists());
        assert_eq!(
            fs::read_dir(state.root().join(".usagi")).unwrap().count(),
            0
        );
    }

    #[test]
    fn marker_only_cleanup_does_not_create_project_locks() {
        let (_temp, storage, state) = fixture();
        let local = state.root().join(".usagi");
        fs::create_dir(&local).unwrap();
        fs::remove_file(DaemonLifecycleStore::new(state.dir()).state_path()).unwrap();
        let summary = Summary {
            registered: false,
            sessions: 0,
            local_files: false,
        };
        assert_eq!(forget(storage.dir(), state.root(), false).unwrap(), summary);
        assert_eq!(forget(storage.dir(), state.root(), true).unwrap(), summary);
        assert!(!state.dir().exists());
        assert_eq!(fs::read_dir(&local).unwrap().count(), 0);
    }

    #[test]
    fn rechecks_registration_and_lifecycle_before_either_removal() {
        let (_temp, storage, state) = fixture();
        let root = state.root();
        let initial = Plan::read(&storage, root).unwrap();
        let entry = open(&storage, root, Utc::now()).unwrap();
        assert!(initial.apply(&storage).is_err());
        let registered = Plan::read(&storage, root).unwrap();
        storage.save_workspaces(&[]).unwrap();
        assert!(registered.apply(&storage).is_err());
        assert!(state.dir().exists());

        let replacement = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
        let store = DaemonLifecycleStore::new(state.dir());
        store.initialize(&replacement, root).unwrap();
        assert!(initial.apply(&storage).is_err());
        storage.save_workspaces(&[entry]).unwrap();
        assert!(registered.apply(&storage).is_err());
        assert_eq!(
            store.load_with_workspace().unwrap(),
            Some((root.to_owned(), replacement))
        );
        let summary = Summary {
            registered: true,
            sessions: 0,
            local_files: true,
        };
        assert_eq!(forget(storage.dir(), root, true).unwrap(), summary);
        assert!(!state.dir().exists());
        assert_eq!(storage.load_workspaces().unwrap(), [] as [Workspace; 0]);
    }

    #[test]
    fn refuses_aliases_ambiguous_registrations_and_missing_targets() {
        let (_temp, storage, state) = fixture();
        let root = state.root();
        let data = storage.dir();
        let unknown = data.with_file_name("unknown");
        assert_eq!(
            forget(&unknown, root, false).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!unknown.exists());
        let alias = root.with_file_name("alias");
        symlink(root, &alias).unwrap();
        for path in [alias, root.join("../project"), root.join("nested")] {
            assert!(forget(data, &path, true).is_err());
        }
        let plan = Plan::read(&storage, root).unwrap();
        fs::rename(root, root.with_file_name("original")).unwrap();
        fs::create_dir(root).unwrap();
        assert!(plan.apply(&storage).is_err());
        assert!(state.dir().exists());
        let entry = open(&storage, root, Utc::now()).unwrap();
        let unique = Plan::read(&storage, root).unwrap();
        storage.save_workspaces(&[entry.clone(), entry]).unwrap();
        assert!(unique.apply(&storage).is_err());
        assert!(forget(data, root, true).is_err());
        assert!(state.dir().exists());
    }
}
