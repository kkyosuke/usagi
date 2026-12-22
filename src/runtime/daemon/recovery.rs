//! Evidence for a cold restart when an incumbent cannot answer IPC.

use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use usagi_core::domain::daemon::DaemonRecord;
use usagi_core::infrastructure::daemon::{InstanceLock, RecordFile};
use usagi_core::infrastructure::paths;

use super::{DEFAULT_GENERATION_LIMIT, FsRecordFile, RegistryDocument, node_identity};

/// A pointer to an entry does not establish its role. Check the same
/// invariants the successor must satisfy before it can claim authority.
pub(super) fn validated_registry(data_dir: &Path) -> io::Result<Option<RegistryDocument>> {
    let registry = super::read_registry_document(data_dir).map_err(io::Error::other)?;
    if let Some(document) = &registry {
        document
            .validate(DEFAULT_GENERATION_LIMIT)
            .map_err(io::Error::other)?;
    }
    Ok(registry)
}

/// Caller serializes lifecycle changes. A verified copy can be restored
/// while the daemon is live, but initialization requires positive exclusion.
pub(super) fn repair_registry(data_dir: &Path) -> io::Result<()> {
    if validated_registry(data_dir).is_ok() {
        return Ok(());
    }
    let absence = super::FileInstanceLock {
        path: data_dir.join("daemon/daemon.lock"),
        held: std::cell::RefCell::new(None),
    };
    let empty_home_locked =
        !data_dir.join("daemon/daemon.json").try_exists()? && absence.acquire()?;
    super::GenerationRegistryFile::new(data_dir)?.repair_corrupt(empty_home_locked)
}

/// Only explicitly forced abandonment or doctor with a proven absent
/// owner may move a truncated plan. Valid JSON still goes through normal
/// schema and operation checks, including plans from a newer release.
pub(super) fn quarantine_broken_plan(data_dir: &Path) -> io::Result<()> {
    let path = super::pending_daemon_agent_restart_path(data_dir);
    if let Err(error) = std::fs::symlink_metadata(&path) {
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(error)
        };
    }
    let _mutation = super::agent::pending_restart_mutation_lock(data_dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&path)?;
    let verify = || {
        super::instance_lock::verify_private_lock_path(&path, &file, "daemon Agent restart plan")
    };
    verify()?;
    let mut bytes = Vec::new();
    (&file)
        .take(super::PENDING_DAEMON_AGENT_RESTART_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > super::PENDING_DAEMON_AGENT_RESTART_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "daemon Agent restart plan exceeds size limit",
        ));
    }
    if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
        verify()?;
        let archive = path.with_file_name(format!(
            "agent-restart.json.corrupt-{}",
            usagi_core::domain::id::OperationId::new()
        ));
        std::fs::rename(&path, archive)?;
        std::fs::File::open(data_dir.join("daemon"))?.sync_all()?;
    }
    Ok(())
}

/// A hint for the launch directory only. Signal authority always comes from
/// exact process observation. In particular this is not a replacement for
/// daemon.json or a reason to skip the successor's workspace lock.
#[derive(Serialize, Deserialize)]
struct StartupWorkspace {
    owner: DaemonRecord,
    root: PathBuf,
    device: u64,
    inode: u64,
}

fn workspace_file(data_dir: &Path) -> FsRecordFile {
    FsRecordFile {
        path: data_dir.join("daemon/initial-workspace.json"),
    }
}

/// The offline caller has already verified the project and excluded writers.
/// This restart hint grants no authority over the recorded path or its fence.
pub(in crate::runtime) fn forget_initial_workspace(data_dir: &Path, root: &Path) -> io::Result<()> {
    let file = workspace_file(data_dir);
    let bytes = match file.read() {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => return Ok(()),
        Err(error) => return Err(error),
    };
    if let Ok(saved) = serde_json::from_str::<StartupWorkspace>(&bytes)
        && saved.root.is_absolute()
        && saved.root.as_os_str() == root.as_os_str()
    {
        file.remove_if(&bytes)?;
    }
    Ok(())
}

pub(super) fn remember_workspace(
    data_dir: &Path,
    owner: &DaemonRecord,
    root: &Path,
) -> io::Result<()> {
    let fence = node_identity(&std::fs::symlink_metadata(paths::workspace_fence_path(
        root,
    ))?);
    let workspace = StartupWorkspace {
        owner: owner.clone(),
        root: root.to_owned(),
        device: fence.dev,
        inode: fence.ino,
    };
    workspace_file(data_dir).write(&serde_json::to_string(&workspace)?)
}

pub(super) fn recorded_workspace(data_dir: &Path, owner: &DaemonRecord) -> io::Result<PathBuf> {
    let Some(bytes) = workspace_file(data_dir).read()? else {
        return Err(unconfirmed_workspace());
    };
    let saved: StartupWorkspace = serde_json::from_str(&bytes)?;
    if &saved.owner != owner
        || !saved.root.is_absolute()
        || saved.root.canonicalize()? != saved.root
    {
        return Err(unconfirmed_workspace());
    }
    let metadata = std::fs::symlink_metadata(paths::workspace_fence_path(&saved.root))?;
    super::instance_lock::verify_private_lock_metadata(&metadata, "restart workspace fence", None)?;
    let fence = node_identity(&metadata);
    if (saved.device, saved.inode) != (fence.dev, fence.ino) {
        return Err(unconfirmed_workspace());
    }
    Ok(saved.root)
}

fn unconfirmed_workspace() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "cannot confirm the running daemon's startup workspace. Retry when it responds, or stop it explicitly before starting in the intended workspace",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_only_retires_the_exact_startup_hint_even_after_the_project_disappears() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        let root = data.join("project");
        let file = workspace_file(&data);
        let bytes = serde_json::to_string_pretty(&StartupWorkspace {
            owner: DaemonRecord::identified(100, "a"),
            root: root.clone(),
            device: 1,
            inode: 2,
        })
        .unwrap();
        file.write(&bytes).unwrap();
        forget_initial_workspace(&data, &root.with_file_name("other")).unwrap();
        forget_initial_workspace(&data, &root.join(".")).unwrap();
        assert_eq!(file.read().unwrap().as_deref(), Some(bytes.as_str()));
        forget_initial_workspace(&data, &root).unwrap();
        assert!(file.read().unwrap().is_none());
        forget_initial_workspace(&data, &root).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn forgetting_preserves_unrecognized_startup_data_and_refuses_links() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().canonicalize().unwrap();
        let root = data.join("project");
        let file = workspace_file(&data);
        file.write("{").unwrap();
        forget_initial_workspace(&data, &root).unwrap();
        assert_eq!(file.read().unwrap().as_deref(), Some("{"));
        std::fs::write(&file.path, [0xff]).unwrap();
        forget_initial_workspace(&data, &root).unwrap();
        assert_eq!(std::fs::read(&file.path).unwrap(), [0xff]);
        let other = data.join("other");
        std::fs::rename(&file.path, &other).unwrap();
        std::os::unix::fs::symlink(&other, &file.path).unwrap();
        assert!(forget_initial_workspace(&data, &root).is_err());
        assert!(file.path.is_symlink());
        assert_eq!(std::fs::read(other).unwrap(), [0xff]);
    }

    #[test]
    fn restart_requires_the_same_registration_and_the_original_fence() {
        let data = tempfile::tempdir_in("/tmp").unwrap();
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let root = home.path().canonicalize().unwrap();
        let owner = DaemonRecord::identified(100, "a");
        assert!(recorded_workspace(data.path(), &owner).is_err());
        let path = paths::workspace_fence_path(&root);
        std::fs::create_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
        let lock = super::super::instance_lock::open_private_lock(
            &path,
            "workspace",
            super::super::PrivateLockModePolicy::CrashResidue,
        )
        .unwrap();
        remember_workspace(data.path(), &owner, &root).unwrap();
        assert_eq!(recorded_workspace(data.path(), &owner).unwrap(), root);
        let other = DaemonRecord::identified(owner.pid, "b");
        assert!(recorded_workspace(data.path(), &other).is_err());
        std::fs::rename(&path, path.with_extension("old")).unwrap();
        std::fs::copy(path.with_extension("old"), path).unwrap();
        assert!(recorded_workspace(data.path(), &owner).is_err());
        drop(lock);
    }

    #[test]
    fn repair_only_archives_bounded_private_malformed_plans() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let data = home.path();
        let path = super::super::pending_daemon_agent_restart_path(data);
        quarantine_broken_plan(data).unwrap();
        let daemon = data.join("daemon");
        std::fs::create_dir(&daemon).unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&path, "{}").unwrap();
        assert!(quarantine_broken_plan(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        quarantine_broken_plan(data).unwrap();
        assert!(path.exists());
        std::fs::write(
            &path,
            vec![0; super::super::PENDING_DAEMON_AGENT_RESTART_MAX_BYTES + 1],
        )
        .unwrap();
        assert!(quarantine_broken_plan(data).is_err());
        std::fs::write(&path, "{").unwrap();
        super::super::client::repair_non_lifecycle_doctor_state(data);
        assert!(!path.exists());
        let saved = std::fs::read_dir(&daemon)
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("agent-restart.json.corrupt-")
            })
            .unwrap()
            .path();
        symlink(&saved, &path).unwrap();
        assert!(quarantine_broken_plan(data).is_err());
        assert_eq!(std::fs::read(&saved).unwrap(), b"{");
        std::fs::remove_file(&path).unwrap();
        let registry = daemon.join("generations.json");
        std::fs::write(&registry, "{").unwrap();
        std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o600)).unwrap();
        super::super::client::repair_non_lifecycle_doctor_state(data);
        let mut document = validated_registry(data).unwrap().unwrap();
        document.schema.push_str("-future");
        let future = serde_json::to_vec(&document).unwrap();
        std::fs::write(&registry, &future).unwrap();
        assert!(repair_registry(data).is_err());
        assert_eq!(std::fs::read(&registry).unwrap(), future);
        std::fs::write(&registry, "{").unwrap();
        std::fs::write(daemon.join("generations.recovery"), "invalid").unwrap();
        super::super::client::repair_non_lifecycle_doctor_state(data);
        assert_eq!(std::fs::read(&registry).unwrap(), b"{");
    }
}
