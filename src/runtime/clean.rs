//! Production IO adapter for `usagi clean`.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fs2::FileExt;
use serde::Deserialize;
use usagi_core::domain::daemon::DaemonRecord;
use usagi_core::domain::id::DaemonGeneration;
use usagi_core::infrastructure::error_log::ErrorLog;
use usagi_core::infrastructure::git::{
    GitOutput, GitRunner, confined_git_command, delete_branch, list_worktrees, remove_worktree,
};
use usagi_core::infrastructure::paths;
use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_core::infrastructure::workspace_state;
use usagi_core::usecase::clean::{
    CleanCandidate, CleanInventory, DaemonWorkspaceData, HelperRole, ObservedCapacityClaim,
    ObservedProcess, RegisteredWorkspace,
};
use usagi_daemon::infrastructure::resource_store::AllocatorFile;
use usagi_daemon::infrastructure::unix_transport::ensure_private_dir;
use usagi_daemon::usecase::authority::registry::RegistryDocument;
use usagi_daemon::usecase::generation::GenerationRole;
use usagi_daemon::usecase::resources::allocator::{
    AllocatorDocument, CapacityPolicy, ClaimState, ResourceAllocator,
};
use usagi_daemon::usecase::resources::shard::ShardDocument;

/// Discover and optionally remove orphan resources. Discovery is always done
/// first, so an apply run prints the exact same plan it is about to execute.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
pub(crate) fn run(
    out: &mut dyn Write,
    err: &mut dyn Write,
    apply: bool,
    force: bool,
) -> io::Result<ExitCode> {
    let discovery = discover()?;
    for warning in &discovery.warnings {
        writeln!(err, "clean: incomplete inventory: {warning}")?;
    }
    let candidates = usagi_core::usecase::clean::plan(&discovery.inventory);
    if candidates.is_empty() {
        if discovery.warnings.is_empty() {
            writeln!(out, "clean: no unlinked resources found")?;
        } else {
            writeln!(
                out,
                "clean: no removable resources found; inventory was incomplete"
            )?;
        }
        return Ok(clean_exit_code(discovery.warnings.len()));
    }

    writeln!(
        out,
        "clean: {} unlinked resource(s){}",
        candidates.len(),
        if apply { "" } else { " (dry-run)" }
    )?;
    for candidate in &candidates {
        writeln!(out, "  {}", describe(candidate))?;
    }
    if !apply {
        writeln!(out, "run `usagi clean --apply` to remove safe candidates")?;
        if candidates.iter().any(CleanCandidate::requires_force) {
            writeln!(
                out,
                "run `usagi clean --apply --force` to also remove protected Git candidates"
            )?;
        }
        return Ok(clean_exit_code(discovery.warnings.len()));
    }

    let storage = Storage::open_default().map_err(io::Error::other)?;
    let mut removed = 0usize;
    let mut protected = 0usize;
    let mut failed = discovery.warnings.len();
    for candidate in &candidates {
        if candidate.requires_force() && !force {
            writeln!(err, "clean: skipped protected {}", describe(candidate))?;
            protected += 1;
            continue;
        }
        match apply_candidate(candidate, &storage, force) {
            Ok(()) => removed += 1,
            Err(error) => {
                writeln!(err, "clean: failed {}: {error}", describe(candidate))?;
                failed += 1;
            }
        }
    }
    writeln!(
        out,
        "clean: removed {removed}, protected {protected}, failed {failed}"
    )?;
    Ok(clean_exit_code(failed))
}

fn clean_exit_code(failed: usize) -> ExitCode {
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

struct Discovery {
    inventory: CleanInventory,
    warnings: Vec<String>,
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn discover() -> io::Result<Discovery> {
    let storage = Storage::open_default().map_err(io::Error::other)?;
    let registered = storage
        .load_workspaces()
        .map_err(io::Error::other)?
        .into_iter()
        .map(|workspace| RegisteredWorkspace {
            exists: path_node_may_exist(&workspace.path),
            path: workspace.path,
        })
        .collect();
    let daemon_dir = paths::data_dir().map_err(io::Error::other)?.join("daemon");
    let states = workspace_state::adopted(&daemon_dir).map_err(io::Error::other)?;
    let mut daemon_data = Vec::with_capacity(states.len());
    let mut repositories = Vec::new();
    let mut warnings = Vec::new();
    let git = SystemGit;
    for state in states {
        // A broken symlink, file, unreadable node, or non-canonical spelling is
        // not a missing workspace. It may need operator repair, but it does not
        // authorize deleting the state subtree that explains what it was.
        let root_exists = path_node_may_exist(state.root());
        let trusted_repository = state.root().is_absolute()
            && state.root().is_dir()
            && std::fs::canonicalize(state.root()).is_ok_and(|root| root == state.root());
        let mut sessions = match DaemonLifecycleStore::new(state.dir()).load() {
            Ok(Some(lifecycle)) => Some(
                lifecycle
                    .sessions
                    .into_iter()
                    .map(|session| session.name)
                    .collect::<BTreeSet<_>>(),
            ),
            Ok(None) => {
                warnings.push(format!(
                    "{} has no lifecycle document",
                    state.root().display()
                ));
                None
            }
            Err(error) => {
                warnings.push(format!(
                    "{} lifecycle could not be read: {error}",
                    state.root().display()
                ));
                None
            }
        };
        if !state.root().is_absolute() {
            warnings.push(format!(
                "{} records a non-absolute workspace root",
                state.root().display()
            ));
            sessions = None;
        }
        daemon_data.push(DaemonWorkspaceData {
            root: state.root().to_path_buf(),
            dir: state.dir().to_path_buf(),
            root_exists,
            sessions,
        });
        if root_exists && !trusted_repository {
            warnings.push(format!(
                "{} is not a canonical repository directory",
                state.root().display()
            ));
        } else if trusted_repository {
            // A workspace root that is not a repository mirrors the ones it
            // contains, and its sessions leave their branches in each of them.
            match usagi_core::infrastructure::git::observe_workspace(&git, state.root()) {
                Ok(observed) => repositories.extend(observed),
                Err(error) => warnings.push(format!(
                    "{} Git inventory failed: {error}",
                    state.root().display()
                )),
            }
        }
    }
    Ok(Discovery {
        inventory: CleanInventory {
            claims: discover_capacity_claims(&daemon_dir),
            processes: discover_processes(&daemon_dir),
            registered,
            daemon_data,
            repositories,
        },
        warnings,
    })
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn apply_candidate(candidate: &CleanCandidate, storage: &Storage, force: bool) -> io::Result<()> {
    match candidate {
        CleanCandidate::Workspace { path } => {
            if path.exists() {
                return Err(io::Error::other("workspace path exists again"));
            }
            usagi_core::usecase::workspace::remove(storage, std::slice::from_ref(path))
                .map_err(io::Error::other)?;
            Ok(())
        }
        CleanCandidate::Data { root, dir } => {
            let daemon_dir = paths::data_dir().map_err(io::Error::other)?.join("daemon");
            let _daemon_fence = acquire_daemon_fence(&daemon_dir)?;
            ensure_data_unlinked(&daemon_dir, root, dir)?;
            remove_daemon_data(&daemon_dir.join(paths::WORKSPACE_STATE_DIR), dir)
        }
        CleanCandidate::Worktree {
            root,
            workspace,
            path,
            ..
        } => {
            let _fence = match acquire_workspace_fence(workspace) {
                Ok(fence) => fence,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return apply_via_daemon(candidate, workspace, force);
                }
                Err(error) => return Err(error),
            };
            let name = candidate
                .session_name()
                .ok_or_else(|| io::Error::other("worktree has no canonical session name"))?;
            ensure_unlinked(workspace, name)?;
            ensure_managed_worktree(&SystemGit, root, path, name)?;
            // A worktree nested in a mirrored session tree leaves the session's
            // artifacts where they are, so there is nothing to archive.
            if candidate.removes_session_tree() {
                usagi_core::infrastructure::artifacts::archive_before_removal(
                    path,
                    force,
                    &ErrorLog::record,
                )?;
            }
            remove_worktree(&SystemGit, root, path, force).map_err(io::Error::other)
        }
        CleanCandidate::Branch {
            root,
            workspace,
            name,
            ..
        } => {
            let _fence = match acquire_workspace_fence(workspace) {
                Ok(fence) => fence,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return apply_via_daemon(candidate, workspace, force);
                }
                Err(error) => return Err(error),
            };
            let session = candidate
                .session_name()
                .ok_or_else(|| io::Error::other("branch is outside the usagi namespace"))?;
            ensure_unlinked(workspace, session)?;
            delete_branch(&SystemGit, root, name, force).map_err(io::Error::other)
        }
        CleanCandidate::Capacity {
            resource_id, owner, ..
        } => release_capacity_claim(resource_id, owner),
        CleanCandidate::Process {
            pid,
            start_identity,
            ..
        } => reap_helper_process(*pid, start_identity),
    }
}

#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=cli_clean_removes_orphan_branches_while_daemon_is_running
fn apply_via_daemon(candidate: &CleanCandidate, workspace: &Path, force: bool) -> io::Result<()> {
    use usagi_core::infrastructure::ipc::ClientWorkspace;

    let target = candidate
        .target()
        .ok_or_else(|| io::Error::other("only Git cleanup can be delegated"))?;
    let mut client = crate::runtime::daemon::existing_policy_client(
        usagi_core::infrastructure::client::ClientPolicy::cli(),
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(workspace),
        },
    )
    .map_err(|error| io::Error::other(format!("could not attach to cleanup owner: {error}")))?;
    apply_selected_resource(&mut client, &target, force)
}

fn apply_selected_resource(
    client: &mut dyn usagi_core::infrastructure::client::DaemonClient,
    target: &usagi_core::usecase::clean::CleanTarget,
    force: bool,
) -> io::Result<()> {
    use usagi_core::infrastructure::ipc::{DaemonReply, DaemonRequest, SessionAction};
    use usagi_core::usecase::clean::CleanTarget;

    let selected = serde_json::to_value(target).map_err(io::Error::other)?;
    // A daemon that predates nested-repository cleanup rejects the selector's
    // `repository` as an invalid request, which says nothing about the cause.
    let hint = if matches!(
        target,
        CleanTarget::Branch {
            repository: Some(_),
            ..
        }
    ) {
        "; a daemon older than this CLI cannot select a branch in a nested repository, \
         so update/restart it and retry"
    } else {
        ""
    };
    for apply in [false, true] {
        let reply = client.request(DaemonRequest::Session {
            action: SessionAction::Clean,
            operation_id: usagi_core::domain::id::OperationId::new().to_string(),
            payload: serde_json::json!({"apply": apply, "force": apply && force, "target": selected}),
        }).map_err(|error| io::Error::other(format!("daemon cleanup failed: {error}{hint}")))?;
        let body = match reply {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
        };
        // Older daemons ignore unknown payload fields. Require an exact-target
        // acknowledgement on a read-only request before authorizing any deletion.
        if body.get("target") != Some(&selected) {
            return Err(io::Error::other(
                "running daemon does not support targeted cleanup; update/restart it and retry",
            ));
        }
        if apply && body.get("removed").and_then(serde_json::Value::as_u64) != Some(1) {
            return Err(io::Error::other(
                "daemon did not remove the selected resource",
            ));
        }
    }
    Ok(())
}

/// Read the shared allocator, every owner shard, and the generation registry,
/// and describe each capacity claim they disagree about.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=leaked_capacity_claims_are_classified_from_the_three_documents
fn discover_capacity_claims(daemon_dir: &Path) -> Vec<ObservedCapacityClaim> {
    let Some(allocator) = read_json::<AllocatorDocument>(&daemon_dir.join("allocations.json"))
    else {
        return Vec::new();
    };
    let shards = std::fs::read_dir(daemon_dir.join("shards"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| read_json::<ShardDocument>(&entry.path()))
        .collect::<Vec<_>>();
    let registry = read_json::<RegistryDocument>(&daemon_dir.join("generations.json"));
    classify_capacity_claims(&allocator, &shards, registry.as_ref())
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=leaked_capacity_claims_are_classified_from_the_three_documents
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Decide, from the three documents alone, which claims are leaks.
///
/// A claim is a leak only when *both* of its release paths are impossible: no
/// owner shard accounts for the resource, so no exit can ever be published for
/// it, and the generation registry does not list the owner, so that generation
/// is not running and can never publish again. Either fact alone is not enough
/// — a claim is written just before its owner's shard entry, so a running owner
/// briefly has an unbacked claim that is about to become ordinary state.
fn classify_capacity_claims(
    allocator: &AllocatorDocument,
    shards: &[ShardDocument],
    registry: Option<&RegistryDocument>,
) -> Vec<ObservedCapacityClaim> {
    let backed = shards
        .iter()
        .flat_map(|shard| &shard.resources)
        .map(|entry| entry.resource.terminal_id.as_str())
        .collect::<BTreeSet<_>>();
    // Without a readable registry nothing is provably retired, so every owner is
    // treated as still listed and no claim becomes a candidate.
    let listed = registry.map(|document| {
        document
            .generations
            .iter()
            .filter(|entry| entry.role != GenerationRole::Retired)
            .map(|entry| entry.generation.as_str())
            .collect::<BTreeSet<_>>()
    });
    allocator
        .claims
        .iter()
        .filter(|claim| claim.state != ClaimState::Released)
        .map(|claim| {
            let owner = claim.owner.as_str();
            ObservedCapacityClaim {
                backed: backed.contains(claim.resource.terminal_id.as_str().as_str()),
                owner_registered: listed.as_ref().is_none_or(|listed| listed.contains(&owner)),
                resource_id: claim.resource.terminal_id.as_str(),
                pool: claim.kind.pool().to_owned(),
                owner,
            }
        })
        .collect()
}

/// Release one leaked claim, re-proving it is still a leak under the allocator
/// lock.
///
/// Discovery and application are separate moments and a daemon may have started
/// in between, so the release is refused unless the claim is still the exact one
/// that was planned: same resource, same owner, still holding capacity.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=leaked_capacity_claims_are_classified_from_the_three_documents
fn release_capacity_claim(resource_id: &str, owner: &str) -> io::Result<()> {
    let data_dir = paths::data_dir().map_err(io::Error::other)?;
    let daemon_dir = data_dir.join("daemon");
    let registry = read_json::<RegistryDocument>(&daemon_dir.join("generations.json"));
    if registry.is_none_or(|document| {
        document
            .generations
            .iter()
            .filter(|entry| entry.role != GenerationRole::Retired)
            .any(|entry| entry.generation.as_str() == owner)
    }) {
        return Err(io::Error::other(
            "the claim's owning generation is registered again",
        ));
    }
    let allocator = ResourceAllocator::new(
        AllocatorFile::new(&data_dir)?,
        // Releasing never admits, so the limits are never consulted here.
        CapacityPolicy::new(0, 0),
    );
    allocator
        .update(|document| {
            let Some(resource) = document
                .claims
                .iter()
                .find(|claim| {
                    claim.resource.terminal_id.as_str() == resource_id
                        && claim.owner.as_str() == owner
                        && claim.state != ClaimState::Released
                })
                .map(|claim| claim.resource.clone())
            else {
                // Already released, by this run's daemon or an earlier pass.
                return Ok(());
            };
            let active = DaemonGeneration::new();
            document.release_unowned(active, &resource)
        })
        .map(|_| ())
        .map_err(io::Error::other)
}

/// End one helper process, fenced on the identity observed when it was
/// discovered.
///
/// SIGTERM first so a daemon still gets to close its PTYs, then SIGKILL for one
/// that does not answer. Both signals re-verify the process-start identity, so a
/// pid the OS has handed to someone else between discovery and now is never the
/// one that receives them.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn reap_helper_process(pid: u32, start_identity: &str) -> io::Result<()> {
    let record = DaemonRecord::identified(pid, start_identity.to_owned());
    if helper_process_gone(pid, start_identity) {
        return Ok(());
    }
    crate::runtime::daemon::signal_exact_process(&record, libc::SIGTERM)?;
    for _ in 0..HELPER_REAP_POLLS {
        if helper_process_gone(pid, start_identity) {
            return Ok(());
        }
        std::thread::sleep(HELPER_REAP_POLL);
    }
    crate::runtime::daemon::signal_exact_process(&record, libc::SIGKILL)?;
    for _ in 0..HELPER_REAP_POLLS {
        if helper_process_gone(pid, start_identity) {
            return Ok(());
        }
        std::thread::sleep(HELPER_REAP_POLL);
    }
    Err(io::Error::other(format!(
        "helper process {pid} survived SIGKILL"
    )))
}

/// Whether the exact process discovered under `pid` is gone. A pid that now
/// carries a different start identity counts as gone: the process this plan
/// meant to end no longer exists.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn helper_process_gone(pid: u32, start_identity: &str) -> bool {
    !crate::runtime::daemon::process_start_identity(pid)
        .is_ok_and(|observed| observed == start_identity)
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=daemon_data_cleanup_revalidates_binding_and_containment
fn ensure_data_unlinked(daemon_dir: &Path, root: &Path, dir: &Path) -> io::Result<()> {
    if !root.is_absolute() || path_node_may_exist(root) {
        return Err(io::Error::other(
            "workspace root exists again or has an untrusted spelling",
        ));
    }
    let bound = workspace_state::adopted(daemon_dir)
        .map_err(io::Error::other)?
        .into_iter()
        .any(|state| state.root() == root && state.dir() == dir);
    if !bound {
        return Err(io::Error::other(
            "daemon data no longer records the discovered workspace root",
        ));
    }
    DaemonLifecycleStore::new(dir)
        .load()
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("workspace lifecycle document is unavailable"))?;
    Ok(())
}

fn path_node_may_exist(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn ensure_managed_worktree(
    git: &dyn GitRunner,
    root: &Path,
    path: &Path,
    name: &str,
) -> io::Result<()> {
    let current = list_worktrees(git, root).map_err(io::Error::other)?;
    let Some(worktree) = current.into_iter().find(|worktree| worktree.path == path) else {
        return Ok(());
    };
    let expected = format!("usagi/{name}");
    if worktree
        .branch
        .as_deref()
        .is_some_and(|branch| branch != expected)
    {
        return Err(io::Error::other(
            "worktree branch identity changed after discovery",
        ));
    }
    Ok(())
}

fn remove_daemon_data(container: &Path, dir: &Path) -> io::Result<()> {
    if dir.parent() != Some(container) {
        return Err(io::Error::other(
            "daemon data target is outside the workspace-state container",
        ));
    }
    let metadata = std::fs::symlink_metadata(dir)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other(
            "daemon data target is not a real directory",
        ));
    }
    std::fs::remove_dir_all(dir)
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn ensure_unlinked(root: &Path, name: &str) -> io::Result<()> {
    let daemon_dir = paths::data_dir().map_err(io::Error::other)?.join("daemon");
    let state = workspace_state::adopted(&daemon_dir)
        .map_err(io::Error::other)?
        .into_iter()
        .find(|state| state.root() == root)
        .ok_or_else(|| io::Error::other("workspace lifecycle state is unavailable"))?;
    let lifecycle = DaemonLifecycleStore::new(state.dir())
        .load()
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("workspace lifecycle document is unavailable"))?;
    if lifecycle
        .sessions
        .iter()
        .any(|session| session.name == name)
    {
        return Err(io::Error::other("resource became linked to a live session"));
    }
    Ok(())
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
fn acquire_workspace_fence(root: &Path) -> io::Result<File> {
    let path = paths::workspace_fence_path(root);
    acquire_exclusive_fence(
        &path,
        "workspace is owned by a running daemon; stop it and retry",
    )
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
fn acquire_daemon_fence(daemon_dir: &Path) -> io::Result<File> {
    let path = daemon_dir.join("daemon.lock");
    acquire_exclusive_fence(&path, "daemon is running; stop it and retry data cleanup")
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
fn acquire_exclusive_fence(path: &Path, contention: &str) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("cleanup fence has no parent"))?;
    ensure_private_fence_dir(parent)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    verify_fence_node(path, &file)?;
    file.try_lock_exclusive()
        .map_err(|error| io::Error::new(error.kind(), contention))?;
    // A pathname replacement after `open` would put this process and the
    // daemon on different inodes. Verify again after flock, while the held fd
    // still identifies the node whose lock we actually own.
    verify_fence_node(path, &file)?;
    Ok(file)
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
fn ensure_private_fence_dir(dir: &Path) -> io::Result<()> {
    ensure_private_dir(dir)
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
fn verify_fence_node(path: &Path, file: &File) -> io::Result<()> {
    let mut held = file.metadata()?;
    let mut named = std::fs::symlink_metadata(path)?;
    if !held.is_file() || !named.is_file() || named.file_type().is_symlink() {
        return Err(io::Error::other("cleanup fence is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let mode = held.permissions().mode() & 0o777;
        if held.dev() != named.dev()
            || held.ino() != named.ino()
            || held.uid() != unsafe { libc::geteuid() }
            || held.nlink() != 1
            || !(mode & !0o600 == 0 || mode == 0o644)
        {
            return Err(io::Error::other(
                "cleanup fence identity or ownership changed",
            ));
        }
        // Creation mode is still filtered by the caller's umask. Repair only
        // an already-proved owner inode whose mode is a subset of 0600 (or the
        // historical 0644 daemon lock), then require the exact private mode.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        held = file.metadata()?;
        named = std::fs::symlink_metadata(path)?;
        if held.dev() != named.dev()
            || held.ino() != named.ino()
            || held.uid() != unsafe { libc::geteuid() }
            || held.nlink() != 1
            || held.permissions().mode() & 0o777 != 0o600
        {
            return Err(io::Error::other(
                "cleanup fence identity or ownership changed",
            ));
        }
    }
    Ok(())
}

fn describe(candidate: &CleanCandidate) -> String {
    match candidate {
        CleanCandidate::Workspace { path } => format!("workspace {}", path.display()),
        CleanCandidate::Data { root, dir } => {
            format!(
                "data {} (missing workspace {})",
                dir.display(),
                root.display()
            )
        }
        CleanCandidate::Worktree {
            root,
            workspace,
            path,
            requires_force,
        } => format!(
            "worktree {}{}{}",
            path.display(),
            // A mirror workspace has one checkout per contained repository in
            // each session tree, so name the repository this one belongs to.
            if root == workspace {
                String::new()
            } else {
                format!(" in {}", root.display())
            },
            if *requires_force {
                " [force required]"
            } else {
                ""
            }
        ),
        CleanCandidate::Branch {
            name,
            root,
            requires_force,
            ..
        } => format!(
            "branch {name} in {}{}",
            root.display(),
            if *requires_force {
                " [force required]"
            } else {
                ""
            }
        ),
        CleanCandidate::Capacity {
            resource_id,
            owner,
            pool,
        } => {
            format!("{pool} capacity claim {resource_id} held by the retired generation {owner}")
        }
        CleanCandidate::Process {
            pid,
            role,
            executable,
            requires_force,
            ..
        } => format!(
            "{} pid {pid} from the vanished build {}{}",
            match role {
                HelperRole::Daemon => "daemon",
                HelperRole::Broker => "bootstrap broker",
            },
            executable.display(),
            if *requires_force {
                " [force required]"
            } else {
                ""
            }
        ),
    }
}

/// How long a reaped helper is given to answer each signal.
const HELPER_REAP_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// How many polls each signal gets before the next step. A helper owns far less
/// than a daemon generation, so a short window is enough.
const HELPER_REAP_POLLS: usize = 100;

/// Observe the `usagi` helper processes this host is running for this user.
///
/// An enumeration that cannot be taken yields nothing rather than an error: the
/// rest of `clean` is about files, and a host without a usable `ps` must not
/// stop a workspace cleanup.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=helper_process_listing_is_read_conservatively
fn discover_processes(daemon_dir: &Path) -> Vec<ObservedProcess> {
    let mut command = std::process::Command::new("ps");
    command.args(["-A", "-o", PS_FORMAT]);
    let Ok(listing) = usagi_core::infrastructure::bounded_process::execute_command_output(
        command,
        usagi_core::infrastructure::bounded_process::ChildPolicy {
            timeout: std::time::Duration::from_secs(5),
            terminate_grace: std::time::Duration::from_millis(200),
            output_limit: 4 * 1024 * 1024,
        },
    ) else {
        return Vec::new();
    };
    if !listing.success {
        return Vec::new();
    }
    let accounted = accounted_processes(daemon_dir);
    // SAFETY: `geteuid` reads the calling process's own effective uid and has
    // no arguments, no allocation, and no failure mode.
    let uid = unsafe { libc::geteuid() };
    parse_helper_processes(
        &String::from_utf8_lossy(&listing.stdout),
        uid,
        std::process::id(),
    )
    .into_iter()
    .map(|(pid, role, executable)| {
        let start_identity =
            crate::runtime::daemon::process_start_identity(pid).unwrap_or_default();
        let identity = AccountedProcess {
            pid,
            start_identity: start_identity.clone(),
        };
        ObservedProcess {
            executable_exists: path_node_may_exist(&executable),
            accounted: accounted.contains(&identity),
            start_identity,
            pid,
            role,
            executable,
        }
    })
    .collect()
}

/// Exact process identity this data home still relies on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AccountedProcess {
    pid: u32,
    start_identity: String,
}

impl AccountedProcess {
    fn insert(pid: u32, start_identity: Option<&str>, into: &mut BTreeSet<Self>) {
        if let Some(start_identity) = start_identity.filter(|identity| !identity.is_empty()) {
            into.insert(Self {
                pid,
                start_identity: start_identity.to_owned(),
            });
        }
    }
}

/// The persisted shape of one bootstrap broker record.
///
/// The producer lives in the daemon composition root. Keeping this read-only
/// shape local prevents `clean` from depending on that private implementation
/// type while still requiring both parts of its process identity.
#[derive(Deserialize)]
struct RecordedBroker {
    pid: u32,
    process_start_identity: String,
}

/// Every exact process identity this data home still relies on.
///
/// Only authority-bearing records count. A retired generation is historical,
/// and a numeric PID alone is not authority: after PID reuse it can name a
/// completely different orphan process. Parsing each known document shape
/// keeps those distinctions instead of treating every `"pid"` field in every
/// JSON document as a live ownership claim.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=helper_process_listing_is_read_conservatively
fn accounted_processes(daemon_dir: &Path) -> BTreeSet<AccountedProcess> {
    let mut processes = BTreeSet::new();
    let Ok(entries) = std::fs::read_dir(daemon_dir) else {
        return processes;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !accounting_document(name) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        collect_accounted_processes(name, &text, &mut processes);
    }
    processes
}

fn accounting_document(name: &str) -> bool {
    name == "daemon.json"
        || name == "generations.json"
        || name
            .strip_prefix("bootstrap-broker-")
            .is_some_and(|suffix| {
                Path::new(suffix)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            })
}

/// Parse one known authority document into exact identities.
fn collect_accounted_processes(name: &str, text: &str, into: &mut BTreeSet<AccountedProcess>) {
    match name {
        "daemon.json" => {
            if let Ok(record) = serde_json::from_str::<DaemonRecord>(text) {
                AccountedProcess::insert(
                    record.pid,
                    record.process_start_identity.as_deref(),
                    into,
                );
            }
        }
        "generations.json" => {
            if let Ok(document) = serde_json::from_str::<RegistryDocument>(text) {
                for entry in document
                    .generations
                    .into_iter()
                    .filter(|entry| entry.role != GenerationRole::Retired)
                {
                    AccountedProcess::insert(
                        entry.process.pid,
                        Some(&entry.process.start_identity),
                        into,
                    );
                }
            }
        }
        name if accounting_document(name) => {
            if let Ok(record) = serde_json::from_str::<RecordedBroker>(text) {
                AccountedProcess::insert(record.pid, Some(&record.process_start_identity), into);
            }
        }
        _ => {}
    }
}

/// The `ps` fields this plan reads, in this order.
///
/// `args` is last because it is the only field that can contain spaces.
const PS_FORMAT: &str = "pid=,uid=,args=";

/// Turn one `ps` listing into the helper processes this plan may judge.
///
/// Only the daemon and the broker are recognised, and only when they were
/// spawned the way usagi spawns them: an absolute executable path followed by
/// the exact verb. Anything else — another user's process, this process, a
/// `usagi` invoked from `PATH` as a bare name — is not something this plan can
/// identify well enough to end.
fn parse_helper_processes(
    listing: &str,
    uid: u32,
    own_pid: u32,
) -> Vec<(u32, HelperRole, PathBuf)> {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let pid = pid.parse::<u32>().ok()?;
            let (owner, args) = rest.trim_start().split_once(char::is_whitespace)?;
            let owner = owner.parse::<u32>().ok()?;
            let (executable, role) = helper_command(args.trim_start())?;
            (owner == uid && pid != own_pid && Path::new(executable).is_absolute())
                .then(|| (pid, role, PathBuf::from(executable)))
        })
        .collect()
}

/// Which helper an argument tail names, if any.
fn helper_command(args: &str) -> Option<(&str, HelperRole)> {
    for (suffix, role) in [
        (" daemon serve --standby", HelperRole::Daemon),
        (" daemon serve", HelperRole::Daemon),
        (" daemon bootstrap-broker", HelperRole::Broker),
    ] {
        if let Some(executable) = args.strip_suffix(suffix) {
            return Some((executable.trim_end(), role));
        }
    }
    None
}

struct SystemGit;

impl GitRunner for SystemGit {
    #[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
    fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        let output = confined_git_command(repo).args(args).output()?;
        Ok(GitOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AccountedProcess, GitOutput, GitRunner, acquire_exclusive_fence, classify_capacity_claims,
        clean_exit_code, collect_accounted_processes, describe, ensure_data_unlinked,
        ensure_managed_worktree, parse_helper_processes, remove_daemon_data,
    };
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use usagi_core::domain::daemon::DaemonRecord;
    use usagi_core::domain::id::DaemonGeneration;
    use usagi_core::infrastructure::ipc::BuildIdentity;
    use usagi_core::usecase::clean::{CleanCandidate, HelperRole};
    use usagi_daemon::usecase::authority::registry::{GenerationEntry, RegistryDocument};
    use usagi_daemon::usecase::generation::{GenerationRole, ProcessIdentity};

    /// A `ps` listing is the only thing standing between this plan and a signal,
    /// so it is read conservatively: another user's process, this process, a
    /// non-absolute executable, and any verb that is not one usagi spawns are all
    /// outside what the plan can identify well enough to end.
    #[test]
    fn helper_process_listing_is_read_conservatively() {
        let listing = "\
  101 501 /opt/usagi/bin/usagi daemon serve
  102 501 /opt/usagi/bin/usagi daemon bootstrap-broker
  103 501 /opt/usagi/bin/usagi daemon serve --standby
  104 502 /opt/usagi/bin/usagi daemon serve
  105 501 usagi daemon serve
  106 501 /opt/usagi/bin/usagi daemon stop
  107 501 /opt/usagi/bin/usagi mcp
  108 501 /opt/usagi/bin/usagi
  109 501 /Users/alice/Application Support/usagi/bin/usagi daemon serve
  999 501 /opt/usagi/bin/usagi daemon serve
not a process line
";

        assert_eq!(
            parse_helper_processes(listing, 501, 999),
            vec![
                (
                    101,
                    HelperRole::Daemon,
                    PathBuf::from("/opt/usagi/bin/usagi")
                ),
                (
                    102,
                    HelperRole::Broker,
                    PathBuf::from("/opt/usagi/bin/usagi")
                ),
                (
                    103,
                    HelperRole::Daemon,
                    PathBuf::from("/opt/usagi/bin/usagi")
                ),
                (
                    109,
                    HelperRole::Daemon,
                    PathBuf::from("/Users/alice/Application Support/usagi/bin/usagi")
                ),
            ],
            "only this user's daemon and broker, spawned from an absolute path, \
             and never this process itself"
        );
    }

    /// A stale retired PID is not authority over a later process that reused the
    /// number. Every authority-bearing document has to match the exact start
    /// identity, and unrelated JSON fields never become ownership claims.
    #[test]
    fn accounting_requires_exact_identity_and_ignores_retired_generations() {
        let mut accounted = BTreeSet::new();
        let daemon = DaemonRecord::identified(11, "daemon-start".to_owned());
        collect_accounted_processes(
            "daemon.json",
            &serde_json::to_string(&daemon).unwrap(),
            &mut accounted,
        );

        let generation = |pid: u32, start_identity: &str, role: GenerationRole| GenerationEntry {
            generation: DaemonGeneration::new(),
            role,
            endpoint: format!("generations/{pid}/daemon.sock"),
            process: ProcessIdentity {
                pid,
                start_identity: start_identity.to_owned(),
                process_group: pid,
            },
            expected_build: BuildIdentity::default(),
            verified_build: None,
            revision: 1,
        };
        let registry = RegistryDocument {
            generations: vec![
                generation(22, "active-start", GenerationRole::Active),
                generation(33, "retired-start", GenerationRole::Retired),
            ],
            ..RegistryDocument::default()
        };
        collect_accounted_processes(
            "generations.json",
            &serde_json::to_string(&registry).unwrap(),
            &mut accounted,
        );
        collect_accounted_processes("generations.json", "not json", &mut accounted);
        collect_accounted_processes(
            "bootstrap-broker-fixture.json",
            r#"{"pid":44,"process_start_identity":"broker-start"}"#,
            &mut accounted,
        );
        collect_accounted_processes(
            "unrelated.json",
            r#"{"pid":55,"process_start_identity":"unrelated-start"}"#,
            &mut accounted,
        );

        assert_eq!(
            accounted,
            BTreeSet::from([
                AccountedProcess {
                    pid: 11,
                    start_identity: "daemon-start".to_owned(),
                },
                AccountedProcess {
                    pid: 22,
                    start_identity: "active-start".to_owned(),
                },
                AccountedProcess {
                    pid: 44,
                    start_identity: "broker-start".to_owned(),
                },
            ])
        );
        assert!(
            accounted.iter().all(|process| process.pid != 33),
            "a retired generation's stale PID must not account for its successor"
        );
        assert!(!accounted.contains(&AccountedProcess {
            pid: 22,
            start_identity: "different-start".to_owned(),
        }));
    }

    #[test]
    fn malformed_or_unidentified_records_do_not_claim_process_ownership() {
        let mut accounted = BTreeSet::new();
        for name in [
            "daemon.json",
            "generations.json",
            "bootstrap-broker-fixture.json",
        ] {
            collect_accounted_processes(name, "{invalid", &mut accounted);
        }
        for identity in [None, Some("")] {
            AccountedProcess::insert(42, identity, &mut accounted);
        }
        assert_eq!(accounted, BTreeSet::new());
    }

    #[test]
    fn targeted_cleanup_requires_support_before_mutating_and_checks_completion() {
        use std::collections::VecDeque;
        use usagi_core::infrastructure::client::DaemonClient;
        use usagi_core::infrastructure::ipc::{ClientError, DaemonReply, DaemonRequest};
        use usagi_core::usecase::clean::CleanTarget;

        struct Client {
            replies: VecDeque<Result<DaemonReply, ClientError>>,
            requests: Vec<DaemonRequest>,
        }
        impl DaemonClient for Client {
            fn request(&mut self, request: DaemonRequest) -> Result<DaemonReply, ClientError> {
                self.requests.push(request);
                self.replies.pop_front().unwrap()
            }
        }
        let target = CleanTarget::Branch {
            name: "usagi/orphan".into(),
            repository: None,
        };
        let dry = serde_json::json!({"target": target, "removed": 0});
        let applied = serde_json::json!({"target": target, "removed": 1});
        for force in [false, true] {
            let mut client = Client {
                replies: VecDeque::from([
                    Ok(DaemonReply::Ok(dry.clone())),
                    Ok(DaemonReply::Ok(applied.clone())),
                ]),
                requests: Vec::new(),
            };
            super::apply_selected_resource(&mut client, &target, force).unwrap();
            for (index, request) in client.requests.iter().enumerate() {
                assert!(
                    matches!(request, DaemonRequest::Session { payload, .. }
                    if payload["target"] == serde_json::to_value(&target).unwrap()
                        && payload["apply"] == (index == 1)
                        && payload["force"] == (index == 1 && force)),
                    "{request:?}"
                );
            }
        }
        // Only a selector an older daemon cannot parse earns the upgrade hint.
        for (repository, hinted) in [(None, false), (Some("/ws/alpha".into()), true)] {
            let mut client = Client {
                replies: VecDeque::from([Err(ClientError::Unavailable("refused".into()))]),
                requests: Vec::new(),
            };
            let nested = CleanTarget::Branch {
                name: "usagi/orphan".into(),
                repository,
            };
            let error = super::apply_selected_resource(&mut client, &nested, false)
                .unwrap_err()
                .to_string();
            assert!(error.contains("refused"), "{error}");
            assert_eq!(error.contains("older than this CLI"), hinted, "{error}");
        }
        for replies in [
            vec![Ok(DaemonReply::Ok(serde_json::json!({"removed": 0})))],
            vec![Err(ClientError::Unavailable("offline".into()))],
            vec![Ok(DaemonReply::Ok(dry.clone())), Ok(DaemonReply::Ok(dry))],
        ] {
            let expected = replies.len();
            let mut client = Client {
                replies: replies.into(),
                requests: Vec::new(),
            };
            assert!(super::apply_selected_resource(&mut client, &target, true).is_err());
            assert_eq!(client.requests.len(), expected);
        }
    }

    #[derive(Clone)]
    struct FakeCleanGit(GitOutput);

    impl GitRunner for FakeCleanGit {
        fn run(&self, _repo: &Path, _args: &[&str]) -> anyhow::Result<GitOutput> {
            Ok(self.0.clone())
        }
    }

    /// The leak this repairs is an *absence*, so the classifier has to read three
    /// documents that disagree: the allocator still holds the claim, no owner
    /// shard mentions the resource, and the generation registry no longer lists
    /// the owner. Only a claim that fails both release paths is a candidate.
    #[test]
    fn leaked_capacity_claims_are_classified_from_the_three_documents() {
        use usagi_core::domain::id::{
            OperationId, TerminalId, TerminalRef, WorkspaceId, WorktreeId,
        };
        use usagi_daemon::usecase::resources::allocator::{
            AllocatorDocument, ClaimState, ResourceClaim, ResourceKind,
        };
        use usagi_daemon::usecase::resources::shard::{
            ResourceState, ShardDocument, ShardResource,
        };

        let retired = DaemonGeneration::new();
        let live = DaemonGeneration::new();
        let reference = |owner: DaemonGeneration| TerminalRef {
            daemon_generation: owner,
            terminal_id: TerminalId::new(),
            workspace_id: WorkspaceId::new(),
            session_id: None,
            worktree_id: WorktreeId::new(),
        };
        let claim =
            |resource: &TerminalRef, owner: DaemonGeneration, state: ClaimState| ResourceClaim {
                resource: resource.clone(),
                kind: ResourceKind::Agent,
                owner,
                operation: OperationId::new(),
                digest: "digest".to_owned(),
                state,
                revision: 2,
            };

        let leaked = reference(retired);
        let backed = reference(retired);
        let live_owner = reference(live);
        let released = reference(retired);
        let allocator = AllocatorDocument {
            claims: vec![
                claim(&leaked, retired, ClaimState::Live),
                claim(&backed, retired, ClaimState::Live),
                claim(&live_owner, live, ClaimState::Live),
                claim(&released, retired, ClaimState::Released),
            ],
            ..AllocatorDocument::default()
        };
        let mut shard = ShardDocument::empty(retired);
        shard.resources.push(ShardResource {
            resource: backed.clone(),
            kind: ResourceKind::Agent,
            operation: OperationId::new(),
            digest: "digest".to_owned(),
            process: None,
            state: ResourceState::Running,
            payload: None,
            revision: 1,
        });
        let registry = RegistryDocument {
            generations: vec![
                GenerationEntry {
                    generation: live,
                    role: GenerationRole::Active,
                    endpoint: "generations/live/daemon.sock".to_owned(),
                    process: ProcessIdentity {
                        pid: 7,
                        start_identity: "live-start".to_owned(),
                        process_group: 7,
                    },
                    expected_build: BuildIdentity::default(),
                    verified_build: None,
                    revision: 1,
                },
                GenerationEntry {
                    generation: retired,
                    role: GenerationRole::Retired,
                    endpoint: "generations/retired/daemon.sock".to_owned(),
                    process: ProcessIdentity {
                        pid: 6,
                        start_identity: "retired-start".to_owned(),
                        process_group: 6,
                    },
                    expected_build: BuildIdentity::default(),
                    verified_build: None,
                    revision: 1,
                },
            ],
            ..RegistryDocument::default()
        };

        let observed = classify_capacity_claims(&allocator, &[shard.clone()], Some(&registry));
        let candidate = |resource: &TerminalRef| {
            observed
                .iter()
                .find(|claim| claim.resource_id == resource.terminal_id.as_str())
                .map(|claim| !claim.backed && !claim.owner_registered)
        };
        assert_eq!(candidate(&leaked), Some(true));
        // Its owner's shard still accounts for it, so an exit can still arrive.
        assert_eq!(candidate(&backed), Some(false));
        // Its owner is registered, so it may be a launch mid-commit.
        assert_eq!(candidate(&live_owner), Some(false));
        // A released claim holds no slot and is not reported at all.
        assert_eq!(candidate(&released), None);
        assert_eq!(observed.len(), 3);
        assert!(observed.iter().all(|claim| claim.pool == "agent"));

        // An unreadable registry proves nothing retired, so nothing is swept.
        let blind = classify_capacity_claims(&allocator, &[shard], None);
        assert!(blind.iter().all(|claim| claim.owner_registered));
    }

    #[test]
    fn clean_planner_classifies_all_effects() {
        let rendered = [
            CleanCandidate::Workspace {
                path: "/missing".into(),
            },
            CleanCandidate::Data {
                root: "/missing".into(),
                dir: "/data/w/one".into(),
            },
            CleanCandidate::Worktree {
                root: "/repo".into(),
                workspace: "/repo".into(),
                path: "/repo/.usagi/sessions/x".into(),
                requires_force: true,
            },
            CleanCandidate::Branch {
                root: "/repo".into(),
                workspace: "/repo".into(),
                name: "usagi/x".into(),
                requires_force: true,
            },
            CleanCandidate::Worktree {
                root: "/repo".into(),
                workspace: "/repo".into(),
                path: "/repo/.usagi/sessions/safe".into(),
                requires_force: false,
            },
            CleanCandidate::Branch {
                root: "/repo".into(),
                workspace: "/repo".into(),
                name: "usagi/safe".into(),
                requires_force: false,
            },
            CleanCandidate::Process {
                pid: 4242,
                role: HelperRole::Daemon,
                executable: "/gone/target/debug/usagi".into(),
                start_identity: "identity".into(),
                requires_force: true,
            },
            CleanCandidate::Process {
                pid: 4243,
                role: HelperRole::Broker,
                executable: "/gone/target/debug/usagi".into(),
                start_identity: "identity".into(),
                requires_force: false,
            },
            CleanCandidate::Capacity {
                resource_id: "terminal-9".into(),
                owner: "generation-3".into(),
                pool: "agent".into(),
            },
        ]
        .map(|candidate| describe(&candidate));
        assert!(rendered[0].starts_with("workspace "));
        assert!(rendered[1].contains("missing workspace"));
        assert!(rendered[2].contains("force required"));
        assert!(rendered[3].contains("usagi/x"));
        assert_eq!(rendered[4], "worktree /repo/.usagi/sessions/safe");
        assert_eq!(rendered[5], "branch usagi/safe in /repo");
        // In a mirror workspace both kinds name the nested repository.
        assert_eq!(
            describe(&CleanCandidate::Worktree {
                root: "/ws/group/beta".into(),
                workspace: "/ws".into(),
                path: "/ws/.usagi/sessions/x/group/beta".into(),
                requires_force: true,
            }),
            "worktree /ws/.usagi/sessions/x/group/beta in /ws/group/beta [force required]"
        );
        assert_eq!(
            describe(&CleanCandidate::Branch {
                root: "/ws/group/beta".into(),
                workspace: "/ws".into(),
                name: "usagi/x".into(),
                requires_force: false,
            }),
            "branch usagi/x in /ws/group/beta"
        );
        assert_eq!(
            rendered[6],
            "daemon pid 4242 from the vanished build /gone/target/debug/usagi [force required]"
        );
        assert_eq!(
            rendered[7],
            "bootstrap broker pid 4243 from the vanished build /gone/target/debug/usagi"
        );
        assert_eq!(
            rendered[8],
            "agent capacity claim terminal-9 held by the retired generation generation-3"
        );
    }

    #[test]
    fn protected_candidates_are_not_command_failures() {
        assert_eq!(clean_exit_code(0), ExitCode::SUCCESS);
        assert_eq!(clean_exit_code(1), ExitCode::FAILURE);
    }

    #[test]
    fn managed_worktree_revalidation_refuses_branch_replacement() {
        let path = Path::new("/repo/.usagi/sessions/x");
        let output = |branch: Option<&str>| GitOutput {
            success: true,
            stdout: match branch {
                Some(branch) => format!(
                    "worktree {}\nHEAD abc\nbranch refs/heads/{branch}\n\n",
                    path.display()
                ),
                None => format!("worktree {}\nHEAD abc\ndetached\n\n", path.display()),
            },
            stderr: String::new(),
        };
        for branch in [Some("usagi/x"), None] {
            ensure_managed_worktree(&FakeCleanGit(output(branch)), Path::new("/repo"), path, "x")
                .unwrap();
        }
        let error = ensure_managed_worktree(
            &FakeCleanGit(output(Some("feature/reused"))),
            Path::new("/repo"),
            path,
            "x",
        )
        .unwrap_err();
        assert!(error.to_string().contains("identity changed"));
        ensure_managed_worktree(
            &FakeCleanGit(GitOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            }),
            Path::new("/repo"),
            path,
            "x",
        )
        .unwrap();
        assert!(
            ensure_managed_worktree(
                &FakeCleanGit(GitOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "broken".into(),
                }),
                Path::new("/repo"),
                path,
                "x",
            )
            .is_err()
        );
    }

    #[test]
    fn daemon_data_cleanup_revalidates_binding_and_containment() {
        let daemon = tempfile::tempdir().unwrap();
        let missing_root = daemon.path().join("missing-workspace");
        let state =
            usagi_core::infrastructure::workspace_state::resolve(daemon.path(), &missing_root)
                .unwrap();
        assert!(ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).is_err());
        usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(state.dir())
            .initialize(
                &usagi_core::domain::session_lifecycle::WorkspaceLifecycleState::new(
                    usagi_core::domain::id::WorkspaceId::new(),
                    chrono::Utc::now(),
                ),
                &missing_root,
            )
            .unwrap();
        ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).unwrap();
        assert!(ensure_data_unlinked(daemon.path(), Path::new("relative"), state.dir()).is_err());
        assert!(
            ensure_data_unlinked(daemon.path(), &missing_root, &daemon.path().join("other"))
                .is_err()
        );
        std::fs::create_dir(&missing_root).unwrap();
        assert!(ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).is_err());

        let container = daemon.path().join("owned");
        std::fs::create_dir(&container).unwrap();
        let target = container.join("target");
        std::fs::create_dir(&target).unwrap();
        remove_daemon_data(&container, &target).unwrap();
        assert!(!target.exists());
        let outside = daemon.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        assert!(remove_daemon_data(&container, &outside).is_err());
        assert!(remove_daemon_data(&container, &container.join("missing")).is_err());

        #[cfg(unix)]
        {
            let broken_root = daemon.path().join("broken-root");
            std::os::unix::fs::symlink(daemon.path().join("absent"), &broken_root).unwrap();
            assert!(ensure_data_unlinked(daemon.path(), &broken_root, state.dir()).is_err());

            let real = daemon.path().join("real");
            std::fs::create_dir(&real).unwrap();
            let link = container.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(remove_daemon_data(&container, &link).is_err());
            assert!(real.exists());
        }
    }

    #[test]
    fn cleanup_fence_rejects_contention_and_insecure_nodes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private/daemon.lock");
        let held = acquire_exclusive_fence(&path, "busy").unwrap();
        assert_eq!(
            acquire_exclusive_fence(&path, "busy").unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
        );
        drop(held);
        assert!(acquire_exclusive_fence(&path, "busy").is_ok());

        #[cfg(unix)]
        {
            let target = temp.path().join("target");
            std::fs::write(&target, "keep").unwrap();
            let link = temp.path().join("private/link.lock");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(acquire_exclusive_fence(&link, "busy").is_err());
            assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
        }
    }
}
