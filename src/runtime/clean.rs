//! Production IO adapter for `usagi clean`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fs2::FileExt;
use serde::Deserialize;
use usagi_core::domain::daemon::DaemonRecord;
use usagi_core::domain::id::{DaemonGeneration, WorkspaceId};
use usagi_core::domain::workspace::Workspace;
use usagi_core::infrastructure::error_log::ErrorLog;
use usagi_core::infrastructure::git::{
    GitOutput, GitRunner, confined_git_command, delete_branch, list_worktrees,
    remove_orphan_worktree,
};
use usagi_core::infrastructure::paths;
use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_core::infrastructure::workspace_state;
use usagi_core::usecase::capacity_claim::{KeepReason, ReleaseReason};
use usagi_core::usecase::clean::{
    CleanCandidate, CleanInventory, DaemonWorkspaceData, HelperRole, KeptCapacityClaim,
    ObservedCapacityClaim, ObservedProcess, RegisteredWorkspace,
};
use usagi_daemon::infrastructure::resource_store::AllocatorFile;
use usagi_daemon::infrastructure::unix_transport::ensure_private_dir;
use usagi_daemon::usecase::authority::registry::RegistryDocument;
use usagi_daemon::usecase::generation::{GenerationRole, ProcessIdentity, ProcessObservation};
use usagi_daemon::usecase::resources::CasDocument;
use usagi_daemon::usecase::resources::allocator::{
    AllocatorDocument, CapacityPolicy, ResourceAllocator,
};
use usagi_daemon::usecase::resources::durable::assess_claims;
use usagi_daemon::usecase::resources::shard::ShardDocument;

use crate::runtime::daemon::observe_generation_process;
use crate::runtime::workspace_forget;

/// Forget one explicitly named workspace without running orphan discovery.
/// Keep symlinks and parent components visible to the ownership checks, even
/// when the old directory no longer exists.
pub(crate) fn forget(
    out: &mut dyn Write,
    data: &Path,
    path: &Path,
    apply: bool,
) -> io::Result<ExitCode> {
    let root = std::path::absolute(path)?;
    let label = root.to_string_lossy().escape_debug().to_string();
    let summary = workspace_forget::recovery::forget(data, &root, apply).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot forget project \"{label}\". {error}"),
        )
    })?;
    let action = if apply {
        "Removed"
    } else {
        "Dry run. Would remove"
    };
    let scope = if summary.registered {
        "registered"
    } else {
        "CLI-only"
    };
    writeln!(
        out,
        "{action} usagi data for one {scope} project at \"{label}\"."
    )?;
    writeln!(
        out,
        "Includes any registration, all sessions ({}), Memory and history.",
        summary.sessions
    )?;
    if summary.local_files {
        writeln!(out, "Includes verified workspace settings and notes.")?;
    } else {
        writeln!(out, "Leaves project-local data untouched.")?;
    }
    writeln!(out, "Keeps source files, Git branches and worktrees.")?;
    if !apply {
        writeln!(
            out,
            "To confirm, run `usagi clean --forget <PATH> --apply` with this exact project path."
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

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
    let planned = usagi_core::usecase::clean::plan_with_withheld(&discovery.inventory);
    let mut candidates = planned.candidates;
    coalesce_project_data(&mut candidates);
    let withheld = usagi_core::usecase::clean::describe_withheld(&planned.withheld);
    let kept = usagi_core::usecase::clean::kept_claims(&discovery.inventory);
    if candidates.is_empty() {
        if discovery.warnings.is_empty() {
            writeln!(out, "clean: no unlinked resources found")?;
        } else {
            writeln!(
                out,
                "clean: no removable resources found; inventory was incomplete"
            )?;
        }
        report_withheld(out, &withheld)?;
        report_kept_claims(out, &kept)?;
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
    report_withheld(out, &withheld)?;
    report_kept_claims(out, &kept)?;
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
        match apply_candidate(candidate, &storage, &discovery, force) {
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

/// Say which branches the plan held back because a workspace sharing their
/// repository has an unreadable lifecycle document, and what releases them.
///
/// They are not candidates and are never removed, with or without `--force`:
/// printing them in the dry-run is what tells an operator why a branch that
/// looks unlinked stays.
fn report_withheld(out: &mut dyn Write, withheld: &[String]) -> io::Result<()> {
    for line in withheld {
        writeln!(out, "clean: {line}")?;
    }
    Ok(())
}

/// Say which capacity claims the plan left alone, and why.
///
/// These hold a pool slot that nothing will release on its own, so staying
/// silent would leave an operator with an exhausted pool and a plan that claims
/// there is nothing to do. They are never candidates: releasing one could hand
/// its slot to a second child while the first is still alive.
fn report_kept_claims(out: &mut dyn Write, kept: &[KeptCapacityClaim]) -> io::Result<()> {
    if kept.is_empty() {
        return Ok(());
    }
    let count = kept.len();
    let header = format!("clean: {count} capacity claim(s) kept (never released by `usagi clean`)");
    writeln!(out, "{header}")?;
    for claim in kept {
        writeln!(out, "  {}", describe_kept(claim))?;
    }
    Ok(())
}

fn describe_kept(claim: &KeptCapacityClaim) -> String {
    let KeptCapacityClaim {
        resource_id,
        owner,
        pool,
        reason,
    } = claim;
    let why = match reason {
        KeepReason::AmbiguousOutcome => {
            "its launch outcome is ambiguous, so its child may still be running"
        }
        KeepReason::OwnerProcessUnproven => {
            "its retired owner's process is not proved gone, so a launch may still be finishing"
        }
        KeepReason::Backed => "an owner shard still accounts for it",
        KeepReason::OwnerRegistered => "its owner is still registered",
        KeepReason::RegistryUnknown => "the generation registry could not be read",
    };
    format!("{pool} capacity claim {resource_id} held by generation {owner}: {why}")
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
    registrations: BTreeMap<PathBuf, Workspace>,
    identities: BTreeMap<PathBuf, WorkspaceId>,
}

/// A registered path and its lifecycle are one deletion. A failed unregister
/// must never be followed by an independent attempt to erase its state.
fn coalesce_project_data(candidates: &mut Vec<CleanCandidate>) {
    let mut registered = BTreeSet::new();
    for candidate in &*candidates {
        if let CleanCandidate::Workspace { path } = candidate {
            registered.insert(path.clone());
        }
    }
    candidates.retain(|candidate| {
        !matches!(candidate, CleanCandidate::Data { root, .. } if registered.contains(root))
    });
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn discover() -> io::Result<Discovery> {
    let storage = Storage::open_default().map_err(io::Error::other)?;
    let mut registrations = BTreeMap::new();
    let mut identities = BTreeMap::new();
    let mut registered = Vec::new();
    for workspace in storage.load_workspaces().map_err(io::Error::other)? {
        registered.push(RegisteredWorkspace {
            exists: path_node_may_exist(&workspace.path),
            path: workspace.path.clone(),
        });
        registrations.insert(workspace.path.clone(), workspace);
    }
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
            && state.verify().is_ok()
            && std::fs::canonicalize(state.root()).is_ok_and(|root| root == state.root());
        let mut unreadable = false;
        let mut sessions = match DaemonLifecycleStore::new(state.dir()).load() {
            Ok(Some(lifecycle)) => {
                identities.insert(state.root().to_path_buf(), lifecycle.workspace_id);
                let mut names = BTreeSet::new();
                for session in lifecycle.sessions {
                    names.insert(session.name);
                }
                Some(names)
            }
            Ok(None) => {
                // A registered but missing root can still be forgotten after
                // a failed adoption wrote only its registration marker.
                if root_exists || !registrations.contains_key(state.root()) {
                    warnings.push(format!(
                        "{} has no lifecycle document",
                        state.root().display()
                    ));
                }
                None
            }
            Err(error) => {
                warnings.push(format!(
                    "{} lifecycle could not be read: {error}",
                    state.root().display()
                ));
                unreadable = true;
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
            unreadable,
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
    let (claims, unreadable_shards) = discover_capacity_claims(&daemon_dir);
    if let Some(error) = unreadable_shards {
        warnings.push(format!(
            "{error}; no capacity claim can be proved leaked without every owner shard"
        ));
    }
    Ok(Discovery {
        registrations,
        identities,
        inventory: CleanInventory {
            claims,
            processes: discover_processes(&daemon_dir),
            registered,
            daemon_data,
            repositories,
        },
        warnings,
    })
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn apply_candidate(
    candidate: &CleanCandidate,
    storage: &Storage,
    discovery: &Discovery,
    force: bool,
) -> io::Result<()> {
    match candidate {
        CleanCandidate::Workspace { path } => workspace_forget::clean_registered(
            storage,
            discovery
                .registrations
                .get(path)
                .ok_or(io::Error::other("missing registration in cleanup plan"))?,
            discovery.identities.get(path).copied(),
        ),
        CleanCandidate::Data { root, dir } => workspace_forget::clean_unregistered(
            storage,
            root,
            dir,
            *discovery
                .identities
                .get(root)
                .ok_or(io::Error::other("missing workspace ID in cleanup plan"))?,
        ),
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
            ensure_unlinked(workspace, name, None)?;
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
            // Git keeps a locked registration through a single `--force`. Only
            // `--force` overrides it, as a forced session teardown does.
            remove_orphan_worktree(&SystemGit, root, path, force, &ErrorLog::record)
                .map_err(io::Error::other)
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
            let anchor = usagi_core::infrastructure::git::repository_anchor(&SystemGit, root)
                .map_err(io::Error::other)?;
            ensure_unlinked(workspace, session, Some(&anchor))?;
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
/// and describe each capacity claim that still holds a slot.
///
/// The second value is set when the owner shards could not be read in full, in
/// which case no claim is offered for release ([`read_claim_evidence`]).
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=leaked_capacity_claims_are_classified_from_the_three_documents
fn discover_capacity_claims(daemon_dir: &Path) -> (Vec<ObservedCapacityClaim>, Option<String>) {
    let Some(allocator) = read_json::<AllocatorDocument>(&daemon_dir.join("allocations.json"))
    else {
        return (Vec::new(), None);
    };
    let evidence = read_claim_evidence(daemon_dir);
    let claims = classify_capacity_claims(
        &allocator,
        &evidence.shards,
        evidence.registry.as_ref(),
        &mut observe_generation_process,
    );
    (claims, evidence.unreadable_shards)
}

/// The two documents a claim is judged against besides the allocator.
struct ClaimEvidence {
    shards: Vec<ShardDocument>,
    registry: Option<RegistryDocument>,
    /// Why the owner shards could not be read in full, when they could not.
    unreadable_shards: Option<String>,
}

/// Read the owner shards and the generation registry as one piece of evidence.
///
/// A shard that cannot be read hides which claims it backs, and a backed claim
/// may have a live child. The daemon's own hydrate refuses to start on such a
/// shard; this reader has to be just as closed, so it then withholds the
/// registry as well: with no readable registry the shared condition keeps every
/// claim, which is the only safe answer when one of the three documents is
/// missing from the picture.
fn read_claim_evidence(daemon_dir: &Path) -> ClaimEvidence {
    match read_shards(daemon_dir) {
        Ok(shards) => ClaimEvidence {
            shards,
            registry: read_json::<RegistryDocument>(&daemon_dir.join("generations.json")),
            unreadable_shards: None,
        },
        Err(error) => ClaimEvidence {
            shards: Vec::new(),
            registry: None,
            unreadable_shards: Some(error.to_string()),
        },
    }
}

/// Every owner shard this data home retains, or an error when any one of them
/// cannot be read as a shard this build understands.
///
/// A missing directory is a daemon that never launched anything, and a shard
/// that disappears between the listing and the read was collected, which only
/// happens once its claims are released. Anything else — an unreadable node, a
/// document that does not parse, an unknown schema, broken invariants — fails
/// the whole read, exactly as the owner's hydrate does. Shards are written
/// temp+rename under names that do not end in `.json`, so a concurrent write is
/// never seen half done.
fn read_shards(daemon_dir: &Path) -> io::Result<Vec<ShardDocument>> {
    let entries = match std::fs::read_dir(daemon_dir.join("shards")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut shards = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let contents = match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unreadable_shard(&path, &error)),
        };
        let shard = serde_json::from_str::<ShardDocument>(&contents)
            .map_err(|error| unreadable_shard(&path, &error))?;
        shard
            .validate()
            .map_err(|error| unreadable_shard(&path, &error))?;
        shards.push(shard);
    }
    Ok(shards)
}

fn unreadable_shard(path: &Path, error: &dyn std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("owner shard {} could not be read: {error}", path.display()),
    )
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=leaked_capacity_claims_are_classified_from_the_three_documents
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Describe every capacity-holding claim from the three documents alone.
///
/// This adds no condition of its own. The facts come from
/// [`assess_claims`] — the same reading the daemon's hydrate uses — and the
/// verdict is `CapacityClaimFacts::disposition`, so `usagi clean` offers exactly
/// the claims the daemon itself would reclaim and nothing else. A registry that
/// cannot be read proves nothing about any owner, so no claim becomes a
/// candidate.
fn classify_capacity_claims(
    allocator: &AllocatorDocument,
    shards: &[ShardDocument],
    registry: Option<&RegistryDocument>,
    observe: &mut dyn FnMut(&ProcessIdentity) -> ProcessObservation,
) -> Vec<ObservedCapacityClaim> {
    let owners = registry.and_then(|document| document.claim_owners(observe));
    assess_claims(allocator, shards, owners.as_ref())
        .into_iter()
        .map(|claim| ObservedCapacityClaim {
            resource_id: claim.resource.terminal_id.as_str(),
            owner: claim.owner.as_str(),
            pool: claim.kind.pool().to_owned(),
            facts: claim.facts,
        })
        .collect()
}

/// What re-checking a planned release found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReleaseCheck {
    /// Still a provable leak: release exactly this resource.
    Release(usagi_core::domain::id::TerminalRef),
    /// The claim no longer holds capacity — this run's daemon or an earlier
    /// pass already released it. Nothing is left to do.
    AlreadyReleased,
    /// The claim still holds capacity but the shared condition no longer
    /// releases it.
    NoLongerProvable,
}

/// Evaluate the whole shared condition again for one planned release.
///
/// Discovery and application are separate moments: a daemon may have started,
/// written the missing shard entry, or sealed the launch as ambiguous in
/// between. Re-reading only the registry would miss the last two, so the
/// condition is evaluated against the documents as they are under the allocator
/// update, and the release is refused unless the claim is still the exact one
/// that was planned: same resource, same owner, still a leak.
fn recheck_release(
    allocator: &AllocatorDocument,
    shards: &[ShardDocument],
    registry: Option<&RegistryDocument>,
    observe: &mut dyn FnMut(&ProcessIdentity) -> ProcessObservation,
    resource_id: &str,
    owner: &str,
) -> ReleaseCheck {
    let owners = registry.and_then(|document| document.claim_owners(observe));
    let planned = assess_claims(allocator, shards, owners.as_ref())
        .into_iter()
        .find(|claim| {
            claim.resource.terminal_id.as_str() == resource_id && claim.owner.as_str() == owner
        });
    match planned {
        None => ReleaseCheck::AlreadyReleased,
        Some(claim) if claim.facts.release_reason().is_some() => {
            ReleaseCheck::Release(claim.resource)
        }
        Some(_) => ReleaseCheck::NoLongerProvable,
    }
}

/// Release one leaked claim, re-proving it is still a leak under the allocator
/// update ([`recheck_release`]).
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=a_planned_release_is_rechecked_against_the_whole_shared_condition
fn release_capacity_claim(resource_id: &str, owner: &str) -> io::Result<()> {
    let data_dir = paths::data_dir().map_err(io::Error::other)?;
    let daemon_dir = data_dir.join("daemon");
    let allocator = ResourceAllocator::new(
        AllocatorFile::new(&data_dir)?,
        // Releasing never admits, so the limits are never consulted here.
        CapacityPolicy::new(0, 0),
    );
    let (check, _) = allocator
        .update(|document| {
            let evidence = read_claim_evidence(&daemon_dir);
            let check = recheck_release(
                document,
                &evidence.shards,
                evidence.registry.as_ref(),
                &mut observe_generation_process,
                resource_id,
                owner,
            );
            if let ReleaseCheck::Release(resource) = &check {
                document.release_unowned(DaemonGeneration::new(), resource)?;
            }
            Ok(check)
        })
        .map_err(io::Error::other)?;
    if check == ReleaseCheck::NoLongerProvable {
        return Err(io::Error::other(
            "the claim is no longer a provable leak: its owner or its child may be live",
        ));
    }
    Ok(())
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

pub(super) fn ensure_data_unlinked(daemon_dir: &Path, root: &Path, dir: &Path) -> io::Result<()> {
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

/// Re-read the lifecycle documents immediately before a planned removal.
///
/// `branch_repository` is the repository holding a planned branch. A branch is
/// shared by every workspace that reaches its repository, so it is re-checked
/// against all of them; a worktree belongs to its own workspace alone.
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=clean_planner_classifies_all_effects
fn ensure_unlinked(root: &Path, name: &str, branch_repository: Option<&Path>) -> io::Result<()> {
    let daemon_dir = paths::data_dir().map_err(io::Error::other)?.join("daemon");
    let states = workspace_state::adopted(&daemon_dir).map_err(io::Error::other)?;
    if let Some(repository) = branch_repository {
        let lifecycles = states
            .iter()
            .map(usagi_core::infrastructure::git::workspace_lifecycle)
            .collect::<Vec<_>>();
        if usagi_core::usecase::clean::claimed_elsewhere(&lifecycles, root, repository, name) {
            return Err(io::Error::other(
                "another workspace of the repository registers the session, or its \
                 lifecycle document can no longer be read",
            ));
        }
    }
    let state = states
        .into_iter()
        .find(|state| state.root() == root)
        .ok_or_else(|| io::Error::other("workspace lifecycle state is unavailable"))?;
    state.verify().map_err(io::Error::other)?;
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
pub(super) fn acquire_daemon_fence(daemon_dir: &Path) -> io::Result<File> {
    let path = daemon_dir.join("daemon.lock");
    acquire_exclusive_fence(&path, workspace_forget::BUSY)
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=cleanup_fence_rejects_contention_and_insecure_nodes
pub(super) fn acquire_exclusive_fence(path: &Path, contention: &str) -> io::Result<File> {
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
        // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
        let euid = unsafe { libc::geteuid() };
        if held.dev() != named.dev()
            || held.ino() != named.ino()
            || held.uid() != euid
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
            || held.uid() != euid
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
        CleanCandidate::Workspace { path } => {
            format!("workspace {} and its usagi data", path.display())
        }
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
            reason,
        } => {
            let owner_state = match reason {
                ReleaseReason::OwnerUnlisted => "which the generation registry no longer lists",
                ReleaseReason::OwnerRetired => "which is retired and whose process is gone",
            };
            format!("{pool} capacity claim {resource_id} held by generation {owner}, {owner_state}")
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
    let mut observed = Vec::new();
    for (pid, role, executable) in parse_helper_processes(
        &String::from_utf8_lossy(&listing.stdout),
        uid,
        std::process::id(),
    ) {
        #[cfg(target_os = "linux")]
        let verified = match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => parse_proc_cmdline(&bytes),
            Err(_) => None,
        };
        #[cfg(target_os = "macos")]
        let verified = {
            let mut verified = None;
            if let Ok(pid_c) = libc::c_int::try_from(pid) {
                let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid_c];
                let mut size: libc::size_t = 0;
                // SAFETY: querying buffer size with a null output pointer writes
                // only to `size` for a valid 3-element sysctl MIB.
                let probed = unsafe {
                    libc::sysctl(
                        mib.as_mut_ptr(),
                        3,
                        std::ptr::null_mut(),
                        &raw mut size,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if probed == 0 && (1..=4 * 1024 * 1024).contains(&size) {
                    let mut buf = vec![0u8; size];
                    // SAFETY: `buf` has length `size` and is uniquely owned.
                    let read = unsafe {
                        libc::sysctl(
                            mib.as_mut_ptr(),
                            3,
                            buf.as_mut_ptr().cast(),
                            &raw mut size,
                            std::ptr::null_mut(),
                            0,
                        )
                    };
                    if read == 0 {
                        buf.truncate(size);
                        verified = parse_macos_procargs2(&buf);
                    }
                }
            }
            verified
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let verified: Option<(HelperRole, PathBuf)> = None;
        if verified.as_ref() != Some(&(role, executable.clone())) {
            continue;
        }
        let start_identity =
            crate::runtime::daemon::process_start_identity(pid).unwrap_or_default();
        let identity = AccountedProcess {
            pid,
            start_identity: start_identity.clone(),
        };
        observed.push(ObservedProcess {
            executable_exists: path_node_may_exist(&executable),
            accounted: accounted.contains(&identity),
            start_identity,
            pid,
            role,
            executable,
        });
    }
    observed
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
            (owner == uid && pid != own_pid).then(|| (pid, role, PathBuf::from(executable)))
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
            let executable = executable.trim_end();
            if is_direct_usagi_executable(executable) {
                return Some((executable, role));
            }
        }
    }
    None
}

fn is_direct_usagi_executable(executable: &str) -> bool {
    let path = Path::new(executable);
    path.is_absolute()
        && path.file_name() == Some(std::ffi::OsStr::new("usagi"))
        && !executable.contains(" /")
        && !executable.contains('\t')
}

/// Validate exact kernel-provided `argv` so wrapper processes that merely end
/// with `daemon serve` or `daemon bootstrap-broker` (including relative-path
/// wrappers like `/usr/bin/env ./usagi daemon bootstrap-broker`) are never
/// mistaken for a direct `usagi` helper.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn parse_helper_argv(argv: &[&str]) -> Option<(HelperRole, PathBuf)> {
    let [argv0, rest @ ..] = argv else {
        return None;
    };
    let path = Path::new(argv0);
    if !path.is_absolute() || path.file_name() != Some(std::ffi::OsStr::new("usagi")) {
        return None;
    }
    let role = match rest {
        ["daemon", "serve"] | ["daemon", "serve", "--standby"] => HelperRole::Daemon,
        ["daemon", "bootstrap-broker"] => HelperRole::Broker,
        _ => return None,
    };
    Some((role, path.to_path_buf()))
}

/// Parse a Linux `/proc/<pid>/cmdline` NUL-separated `argv` payload.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_cmdline(bytes: &[u8]) -> Option<(HelperRole, PathBuf)> {
    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    let argv = trimmed
        .split(|&byte| byte == 0)
        .map(std::str::from_utf8)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    parse_helper_argv(&argv)
}

/// Parse a macOS `CTL_KERN` / `KERN_PROCARGS2` buffer (`i32 argc`, NUL-terminated
/// `exec_path`, one or more NUL padding bytes, then `argc` NUL-terminated `argv`
/// strings).
#[cfg(any(target_os = "macos", test))]
fn parse_macos_procargs2(bytes: &[u8]) -> Option<(HelperRole, PathBuf)> {
    let (header, rest) = bytes.split_first_chunk::<4>()?;
    let arg_count = usize::try_from(i32::from_ne_bytes(*header)).ok()?;
    if !(3..=4).contains(&arg_count) {
        return None;
    }
    let exec_end = rest.iter().position(|&byte| byte == 0)?;
    let mut tail = &rest[exec_end..];
    while let Some(next) = tail.strip_prefix(&[0]) {
        tail = next;
    }
    let mut values = Vec::with_capacity(arg_count);
    for _ in 0..arg_count {
        let end = tail.iter().position(|&byte| byte == 0)?;
        values.push(std::str::from_utf8(&tail[..end]).ok()?);
        tail = &tail[end + 1..];
    }
    parse_helper_argv(&values)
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
        AccountedProcess, GitOutput, GitRunner, acquire_exclusive_fence, clean_exit_code,
        collect_accounted_processes, describe, ensure_data_unlinked, ensure_managed_worktree,
        parse_helper_argv, parse_helper_processes, parse_macos_procargs2, parse_proc_cmdline,
    };
    use crate::runtime::workspace_forget::remove_daemon_data;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use usagi_core::domain::daemon::DaemonRecord;
    use usagi_core::domain::id::DaemonGeneration;
    use usagi_core::infrastructure::ipc::BuildIdentity;
    use usagi_core::usecase::capacity_claim::ReleaseReason;
    use usagi_core::usecase::clean::{CleanCandidate, HelperRole};
    use usagi_daemon::usecase::authority::registry::{GenerationEntry, RegistryDocument};
    use usagi_daemon::usecase::generation::{GenerationRole, ProcessIdentity};

    #[test]
    fn clean_forget_previews_and_removes_only_the_requested_project() {
        use chrono::Utc;
        use std::fs;
        use usagi_core::domain::{
            id::WorkspaceId,
            session_lifecycle::{ManagedSession, WorkspaceLifecycleState},
            settings::LocalSettings,
            workspace::Workspace,
        };
        use usagi_core::infrastructure::{
            store::{
                lifecycle::DaemonLifecycleStore, settings::WorkspaceSettingsStore,
                workspace::Storage,
            },
            workspace_state,
        };
        for registered in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let data = base.join("data");
            let daemon = data.join("daemon");
            let root = base.join("project with spaces");
            fs::create_dir(&root).unwrap();
            super::ensure_private_dir(&data).unwrap();
            super::ensure_private_dir(&daemon).unwrap();
            let state = workspace_state::resolve(&daemon, &root).unwrap();
            let mut lifecycle = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
            lifecycle
                .sessions
                .push(ManagedSession::adopt_available("push".into(), Utc::now()));
            DaemonLifecycleStore::new(state.dir())
                .initialize(&lifecycle, &root)
                .unwrap();

            let outside = Workspace::new("missing", base.join("unrelated"));
            let mut workspaces = vec![outside.clone()];
            if registered {
                workspaces.push(Workspace::new("project", root.clone()));
            } else {
                fs::rename(&root, base.join("old")).unwrap();
                fs::create_dir(&root).unwrap();
            }
            let storage = Storage::new(&data);
            storage.save_workspaces(&workspaces).unwrap();
            let settings = WorkspaceSettingsStore::new(&root);
            settings.save(&LocalSettings::default()).unwrap();
            fs::write(root.join("source"), "stay").unwrap();
            let mut out = Vec::new();
            assert_eq!(
                super::forget(&mut out, &data, &root, false).unwrap(),
                ExitCode::SUCCESS
            );
            let preview = String::from_utf8(out).unwrap();
            assert!(preview.contains("Dry run"));
            assert!(preview.contains("project with spaces"));
            assert!(preview.contains("all sessions (1), Memory and history"));
            assert!(preview.contains("Keeps source files, Git branches and worktrees"));
            assert!(preview.contains("--apply"));
            assert_eq!(preview.contains("CLI-only"), !registered);
            assert_eq!(preview.contains("verified workspace settings"), registered);
            // Close the output just before each newline. An incomplete preview
            // must propagate the write failure without removing any data.
            for (end, _) in preview.match_indices('\n') {
                let mut buffer = vec![0; end];
                let error =
                    super::forget(&mut buffer.as_mut_slice(), &data, &root, false).unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
                assert_eq!(buffer, &preview.as_bytes()[..end]);
            }
            assert_eq!(storage.load_workspaces().unwrap(), workspaces);
            assert!(settings.path().is_file());
            assert!(state.dir().is_dir());

            let busy = super::acquire_daemon_fence(&daemon).unwrap();
            let mut out = Vec::new();
            let error = super::forget(&mut out, &data, &root, true).unwrap_err();
            assert!(error.to_string().contains("usagi daemon stop"), "{error}");
            assert!(error.to_string().contains("project with spaces"));
            assert_eq!(out, Vec::<u8>::new());
            assert_eq!(storage.load_workspaces().unwrap(), workspaces);
            assert!(state.dir().is_dir());
            drop(busy);

            assert_eq!(
                super::forget(&mut out, &data, &root, true).unwrap(),
                ExitCode::SUCCESS
            );
            let applied = String::from_utf8(out).unwrap();
            assert!(applied.contains("Removed usagi data"));
            assert!(!applied.contains("Dry run"));
            assert_eq!(storage.load_workspaces().unwrap(), [outside]);
            assert_eq!(settings.path().is_file(), !registered);
            assert!(!state.dir().exists());
            assert_eq!(fs::read_to_string(root.join("source")).unwrap(), "stay");
        }
    }

    #[test]
    fn registered_cleanup_coalesces_only_its_own_state() {
        let registered = CleanCandidate::Workspace {
            path: "/missing".into(),
        };
        let owned = CleanCandidate::Data {
            root: "/missing".into(),
            dir: "/data/one".into(),
        };
        let orphan = CleanCandidate::Data {
            root: "/missing-other".into(),
            dir: "/data/two".into(),
        };
        let mut candidates = vec![owned, registered.clone(), orphan.clone()];
        super::coalesce_project_data(&mut candidates);
        assert_eq!(candidates, [registered, orphan]);
    }

    /// A `ps` listing is the first filter before kernel `argv` verification,
    /// so it is read conservatively: another user's process, this process, a
    /// non-absolute executable, obvious wrapper commands, and any verb that is
    /// not one usagi spawns are all excluded while legitimate paths containing
    /// spaces or `" - "` remain eligible for exact `argv` verification.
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
  110 501 /usr/bin/env /opt/usagi/bin/usagi daemon bootstrap-broker
  111 501 /bin/sh -c /opt/usagi/bin/usagi daemon serve
  112 501 /usr/bin/rg foo daemon bootstrap-broker
  113 501 /usr/bin/env\t/opt/usagi/bin/usagi daemon serve
  114 501 /opt/usagi/bin/other daemon serve
  115 501 /Users/alice/Projects - Work/usagi/bin/usagi daemon serve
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
                (
                    115,
                    HelperRole::Daemon,
                    PathBuf::from("/Users/alice/Projects - Work/usagi/bin/usagi")
                ),
            ],
            "only this user's daemon and broker, spawned directly from an absolute usagi path, \
             and never wrapper commands or this process itself"
        );
    }

    #[test]
    fn proc_cmdline_requires_exact_direct_usagi_argv() {
        assert_eq!(parse_helper_argv(&[]), None);
        assert_eq!(
            parse_proc_cmdline(b"/opt/usagi/bin/usagi\0daemon\0serve\0"),
            Some((HelperRole::Daemon, PathBuf::from("/opt/usagi/bin/usagi")))
        );
        assert_eq!(
            parse_proc_cmdline(b"/opt/usagi/bin/usagi\0daemon\0serve\0--standby"),
            Some((HelperRole::Daemon, PathBuf::from("/opt/usagi/bin/usagi")))
        );
        assert_eq!(
            parse_proc_cmdline(b"/opt/usagi/bin/usagi\0daemon\0bootstrap-broker\0"),
            Some((HelperRole::Broker, PathBuf::from("/opt/usagi/bin/usagi")))
        );
        assert_eq!(parse_proc_cmdline(b""), None);
        assert_eq!(parse_proc_cmdline(b"\xff\0daemon\0serve\0"), None);
        assert_eq!(
            parse_proc_cmdline(b"/opt/usagi/bin/usagi\0\xff\0serve\0"),
            None
        );
        assert_eq!(parse_proc_cmdline(b"usagi\0daemon\0serve\0"), None);
        assert_eq!(
            parse_proc_cmdline(b"/usr/bin/env\0/opt/usagi/bin/usagi\0daemon\0serve\0"),
            None
        );
        assert_eq!(
            parse_proc_cmdline(b"/usr/bin/env\0./usagi\0daemon\0bootstrap-broker\0"),
            None
        );
        assert_eq!(
            parse_proc_cmdline(b"/opt/usagi/bin/usagi\0daemon\0stop\0"),
            None
        );
    }

    #[test]
    fn macos_procargs2_requires_exact_direct_usagi_argv() {
        let build = |argc: i32, exec: &[u8], pad: usize, args: &[&[u8]]| {
            let mut buf = Vec::new();
            buf.extend_from_slice(&argc.to_ne_bytes());
            buf.extend_from_slice(exec);
            buf.extend(std::iter::repeat_n(0u8, pad));
            for arg in args {
                buf.extend_from_slice(arg);
                buf.push(0);
            }
            buf.extend_from_slice(b"HOME=/Users/alice\0");
            buf
        };

        assert_eq!(
            parse_macos_procargs2(&build(
                3,
                b"/opt/usagi/bin/usagi",
                3,
                &[b"/opt/usagi/bin/usagi", b"daemon", b"serve"],
            )),
            Some((HelperRole::Daemon, PathBuf::from("/opt/usagi/bin/usagi")))
        );
        assert_eq!(
            parse_macos_procargs2(&build(
                4,
                b"/Users/alice/Projects - Work/usagi/bin/usagi",
                1,
                &[
                    b"/Users/alice/Projects - Work/usagi/bin/usagi",
                    b"daemon",
                    b"serve",
                    b"--standby",
                ],
            )),
            Some((
                HelperRole::Daemon,
                PathBuf::from("/Users/alice/Projects - Work/usagi/bin/usagi"),
            ))
        );
        assert_eq!(
            parse_macos_procargs2(&build(
                3,
                b"/opt/usagi/bin/usagi",
                2,
                &[b"/opt/usagi/bin/usagi", b"daemon", b"bootstrap-broker"],
            )),
            Some((HelperRole::Broker, PathBuf::from("/opt/usagi/bin/usagi")))
        );
        // Wrapper with relative-path `./usagi` must be rejected by exact argv.
        assert_eq!(
            parse_macos_procargs2(&build(
                4,
                b"/usr/bin/env",
                2,
                &[b"/usr/bin/env", b"./usagi", b"daemon", b"bootstrap-broker"],
            )),
            None
        );
        // Malformed / out-of-range payloads fail closed.
        assert_eq!(parse_macos_procargs2(b"\x01\x02"), None);
        assert_eq!(parse_macos_procargs2(&(-1i32).to_ne_bytes()), None);
        assert_eq!(
            parse_macos_procargs2(&build(
                2,
                b"/opt/usagi/bin/usagi",
                1,
                &[b"/opt/usagi/bin/usagi", b"daemon"],
            )),
            None
        );
        assert_eq!(
            parse_macos_procargs2(&build(
                5,
                b"/opt/usagi/bin/usagi",
                1,
                &[
                    b"/opt/usagi/bin/usagi",
                    b"daemon",
                    b"serve",
                    b"--standby",
                    b"extra",
                ],
            )),
            None
        );
        let mut no_exec_nul = 3i32.to_ne_bytes().to_vec();
        no_exec_nul.extend_from_slice(b"/opt/usagi/bin/usagi");
        assert_eq!(parse_macos_procargs2(&no_exec_nul), None);

        let mut truncated_argv = 3i32.to_ne_bytes().to_vec();
        truncated_argv.extend_from_slice(b"/opt/usagi/bin/usagi\0/opt/usagi/bin/usagi\0daemon");
        assert_eq!(parse_macos_procargs2(&truncated_argv), None);

        assert_eq!(
            parse_macos_procargs2(&build(
                3,
                b"/opt/usagi/bin/usagi",
                1,
                &[b"/opt/usagi/bin/usagi", b"\xff", b"serve"],
            )),
            None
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
    /// shard mentions the resource, and the generation registry proves the owner
    /// can never act again. The verdict is the shared release condition's, so
    /// this pins what `usagi clean` feeds it — and that a planned release is
    /// re-proved against the same documents before it is applied.
    mod capacity {
        use usagi_core::domain::id::{
            DaemonGeneration, OperationId, TerminalId, TerminalRef, WorkspaceId, WorktreeId,
        };
        use usagi_core::infrastructure::ipc::BuildIdentity;
        use usagi_core::usecase::capacity_claim::{
            ClaimDisposition, ClaimOwnerStanding, KeepReason, ReleaseReason,
        };
        use usagi_core::usecase::clean::ObservedCapacityClaim;
        use usagi_daemon::usecase::authority::registry::{GenerationEntry, RegistryDocument};
        use usagi_daemon::usecase::generation::{
            GenerationRole, ProcessIdentity, ProcessObservation,
        };
        use usagi_daemon::usecase::resources::allocator::{
            AllocatorDocument, CapacityPolicy, ClaimState, ResourceKind,
        };
        use usagi_daemon::usecase::resources::shard::ShardDocument;

        use super::super::{ReleaseCheck, classify_capacity_claims, recheck_release};

        /// The three documents, with one claim per interesting standing.
        struct Documents {
            allocator: AllocatorDocument,
            shards: Vec<ShardDocument>,
            registry: RegistryDocument,
            unlisted: DaemonGeneration,
            retired: DaemonGeneration,
            leaked: TerminalRef,
            retired_leak: TerminalRef,
            backed: TerminalRef,
            live_owner: TerminalRef,
            ambiguous: TerminalRef,
            released: TerminalRef,
        }

        fn reference(owner: DaemonGeneration) -> TerminalRef {
            TerminalRef {
                daemon_generation: owner,
                terminal_id: TerminalId::new(),
                workspace_id: WorkspaceId::new(),
                session_id: None,
                worktree_id: WorktreeId::new(),
            }
        }

        fn entry(generation: DaemonGeneration, role: GenerationRole, pid: u32) -> GenerationEntry {
            GenerationEntry {
                generation,
                role,
                endpoint: format!("generations/{pid}/daemon.sock"),
                process: ProcessIdentity {
                    pid,
                    start_identity: format!("start-{pid}"),
                    process_group: pid,
                },
                expected_build: BuildIdentity::default(),
                verified_build: None,
                revision: 1,
            }
        }

        fn documents() -> Documents {
            let unlisted = DaemonGeneration::new();
            let retired = DaemonGeneration::new();
            let live = DaemonGeneration::new();
            let leaked = reference(unlisted);
            let retired_leak = reference(retired);
            let backed = reference(unlisted);
            let live_owner = reference(live);
            let ambiguous = reference(unlisted);
            let released = reference(unlisted);
            let mut allocator = AllocatorDocument::default();
            let mut operations = Vec::new();
            for resource in [
                &leaked,
                &retired_leak,
                &backed,
                &live_owner,
                &ambiguous,
                &released,
            ] {
                let operation = OperationId::new();
                allocator
                    .reserve(
                        &operation,
                        "digest",
                        ResourceKind::Agent,
                        resource.daemon_generation,
                        resource,
                        CapacityPolicy::new(8, 8),
                    )
                    .unwrap();
                operations.push(operation);
            }
            allocator.mark_ambiguous(&operations[4], 1).unwrap();
            allocator
                .mark_failed(
                    &operations[5],
                    usagi_daemon::usecase::resources::allocator::LaunchFailure::Spawn,
                    1,
                )
                .unwrap();
            assert_eq!(
                allocator.claim(&released).unwrap().state,
                ClaimState::Released
            );
            let mut shard = ShardDocument::empty(unlisted);
            shard
                .reserve(&operations[2], "digest", ResourceKind::Agent, &backed)
                .unwrap();
            Documents {
                allocator,
                shards: vec![shard],
                registry: RegistryDocument {
                    generations: vec![
                        entry(live, GenerationRole::Active, 7),
                        entry(retired, GenerationRole::Retired, 6),
                    ],
                    ..RegistryDocument::default()
                },
                unlisted,
                retired,
                leaked,
                retired_leak,
                backed,
                live_owner,
                ambiguous,
                released,
            }
        }

        /// An observer that reports every process gone. It is one named
        /// function, not a closure per call site, because several cases below
        /// must never consult the process table at all — and a closure that is
        /// never called is an uncovered function.
        fn gone(_: &ProcessIdentity) -> ProcessObservation {
            ProcessObservation::Gone
        }

        fn disposition(
            observed: &[ObservedCapacityClaim],
            resource: &TerminalRef,
        ) -> Option<ClaimDisposition> {
            observed
                .iter()
                .find(|claim| claim.resource_id == resource.terminal_id.as_str())
                .map(|claim| claim.facts.disposition())
        }

        #[test]
        fn leaked_capacity_claims_are_classified_from_the_three_documents() {
            let world = documents();
            let observed = classify_capacity_claims(
                &world.allocator,
                &world.shards,
                Some(&world.registry),
                &mut gone,
            );
            assert_eq!(
                disposition(&observed, &world.leaked),
                Some(ClaimDisposition::Release(ReleaseReason::OwnerUnlisted))
            );
            // Listed as retired, and its recorded process is proved gone.
            assert_eq!(
                disposition(&observed, &world.retired_leak),
                Some(ClaimDisposition::Release(ReleaseReason::OwnerRetired))
            );
            // Its owner's shard still accounts for it, so an exit can still arrive.
            assert_eq!(
                disposition(&observed, &world.backed),
                Some(ClaimDisposition::Keep(KeepReason::Backed))
            );
            // Its owner is registered, so it may be a launch mid-commit.
            assert_eq!(
                disposition(&observed, &world.live_owner),
                Some(ClaimDisposition::Keep(KeepReason::OwnerRegistered))
            );
            // A child may exist, exactly as the daemon's own reclaim refuses.
            assert_eq!(
                disposition(&observed, &world.ambiguous),
                Some(ClaimDisposition::Keep(KeepReason::AmbiguousOutcome))
            );
            // A released claim holds no slot and is not reported at all.
            assert_eq!(disposition(&observed, &world.released), None);
            assert_eq!(observed.len(), 5);
            assert!(observed.iter().all(|claim| claim.pool == "agent"));
            assert!(
                observed
                    .iter()
                    .filter(|claim| claim.resource_id == world.leaked.terminal_id.as_str())
                    .all(|claim| claim.owner == world.unlisted.as_str())
            );

            // A retired role alone is not proof: until the process is proved
            // gone the owner may still be finishing a launch.
            let unproven = classify_capacity_claims(
                &world.allocator,
                &world.shards,
                Some(&world.registry),
                &mut |_| ProcessObservation::Unknown,
            );
            assert_eq!(
                disposition(&unproven, &world.retired_leak),
                Some(ClaimDisposition::Keep(KeepReason::OwnerProcessUnproven))
            );

            // An unreadable registry proves nothing about any owner, so nothing
            // is swept and the process table is never consulted.
            let blind = classify_capacity_claims(&world.allocator, &world.shards, None, &mut gone);
            assert!(
                blind
                    .iter()
                    .all(|claim| claim.facts.owner == ClaimOwnerStanding::Unknown)
            );
            assert!(
                blind
                    .iter()
                    .all(|claim| claim.facts.release_reason().is_none())
            );

            // A registry written under a schema this build does not know is
            // just as unreadable.
            let future = RegistryDocument {
                schema: "usagi-generation-registry-v9".to_owned(),
                ..world.registry.clone()
            };
            let misread =
                classify_capacity_claims(&world.allocator, &world.shards, Some(&future), &mut gone);
            assert_eq!(misread, blind);
        }

        /// A shard that cannot be read hides which claims it backs. Skipping it
        /// would turn a backed claim — whose child may be alive — into a release
        /// candidate, so one unreadable shard fails the whole read, as it fails
        /// the daemon's own hydrate.
        #[test]
        fn shards_are_read_strictly_from_the_data_home() {
            use super::super::read_shards;

            let home = tempfile::tempdir().unwrap();
            assert_eq!(read_shards(home.path()).unwrap(), Vec::new());

            let shards = home.path().join("shards");
            std::fs::create_dir(&shards).unwrap();
            let owner = DaemonGeneration::new();
            let valid = serde_json::to_string(&ShardDocument::empty(owner)).unwrap();
            std::fs::write(shards.join("owner.json"), &valid).unwrap();
            // Lock nodes and in-flight temp files are not shards, and a shard
            // collected between the listing and the read is simply gone.
            std::fs::write(shards.join("owner.lock"), "").unwrap();
            std::fs::write(shards.join(".owner.json.tmp.1"), "{ half").unwrap();
            std::os::unix::fs::symlink(shards.join("absent"), shards.join("collected.json"))
                .unwrap();
            let read = read_shards(home.path()).unwrap();
            assert_eq!(read.len(), 1);
            assert_eq!(read[0].owner, owner);

            let refused = |name: &str, contents: &str| {
                let path = shards.join(name);
                std::fs::write(&path, contents).unwrap();
                let error = read_shards(home.path()).unwrap_err().to_string();
                std::fs::remove_file(&path).unwrap();
                assert!(error.contains(name), "{error}");
            };
            refused("torn.json", "{ not json");
            refused(
                "future.json",
                &valid.replace("usagi-owner-shard-v1", "usagi-owner-shard-v9"),
            );
            // A node that is not a readable file at all.
            std::fs::create_dir(shards.join("node.json")).unwrap();
            assert!(read_shards(home.path()).is_err());
            std::fs::remove_dir(shards.join("node.json")).unwrap();
            // A shard directory that cannot be listed.
            let blocked = tempfile::tempdir().unwrap();
            std::fs::write(blocked.path().join("shards"), "").unwrap();
            assert!(read_shards(blocked.path()).is_err());
        }

        /// With an unreadable shard the registry is withheld too, so the shared
        /// condition keeps every claim instead of reading the hidden ones as
        /// unbacked.
        #[test]
        fn an_unreadable_shard_withholds_all_claim_evidence() {
            use super::super::read_claim_evidence;

            let world = documents();
            let home = tempfile::tempdir().unwrap();
            let shards = home.path().join("shards");
            std::fs::create_dir(&shards).unwrap();
            std::fs::write(
                shards.join("owner.json"),
                serde_json::to_string(&world.shards[0]).unwrap(),
            )
            .unwrap();
            std::fs::write(
                home.path().join("generations.json"),
                serde_json::to_string(&world.registry).unwrap(),
            )
            .unwrap();

            let evidence = read_claim_evidence(home.path());
            assert_eq!(evidence.shards, world.shards);
            assert_eq!(evidence.registry.as_ref(), Some(&world.registry));
            assert_eq!(evidence.unreadable_shards, None);
            assert_eq!(
                recheck_release(
                    &world.allocator,
                    &evidence.shards,
                    evidence.registry.as_ref(),
                    &mut gone,
                    &world.leaked.terminal_id.as_str(),
                    &world.unlisted.as_str(),
                ),
                ReleaseCheck::Release(world.leaked.clone())
            );

            // The shard that backs `world.backed` stops parsing.
            std::fs::write(shards.join("owner.json"), "{ not json").unwrap();
            let evidence = read_claim_evidence(home.path());
            assert!(
                evidence
                    .unreadable_shards
                    .as_deref()
                    .is_some_and(|error| error.contains("owner.json"))
            );
            assert_eq!(evidence.registry, None);
            for resource in [&world.backed, &world.leaked] {
                assert_eq!(
                    recheck_release(
                        &world.allocator,
                        &evidence.shards,
                        evidence.registry.as_ref(),
                        &mut gone,
                        &resource.terminal_id.as_str(),
                        &world.unlisted.as_str(),
                    ),
                    ReleaseCheck::NoLongerProvable
                );
            }
        }

        #[test]
        fn a_planned_release_is_rechecked_against_the_whole_shared_condition() {
            let world = documents();
            let check = |world: &Documents,
                         resource: &TerminalRef,
                         owner: DaemonGeneration,
                         observation: ProcessObservation| {
                recheck_release(
                    &world.allocator,
                    &world.shards,
                    Some(&world.registry),
                    &mut |_| observation.clone(),
                    &resource.terminal_id.as_str(),
                    &owner.as_str(),
                )
            };
            assert_eq!(
                check(
                    &world,
                    &world.leaked,
                    world.unlisted,
                    ProcessObservation::Gone
                ),
                ReleaseCheck::Release(world.leaked.clone())
            );
            // The retired owner turned out to be running after all.
            assert_eq!(
                check(
                    &world,
                    &world.retired_leak,
                    world.retired,
                    ProcessObservation::Unknown
                ),
                ReleaseCheck::NoLongerProvable
            );
            // Sealed ambiguous, or backed by a shard entry, since the plan.
            for kept in [&world.ambiguous, &world.backed] {
                assert_eq!(
                    check(&world, kept, world.unlisted, ProcessObservation::Gone),
                    ReleaseCheck::NoLongerProvable
                );
            }
            // Released in the meantime, or planned for a different owner.
            assert_eq!(
                check(
                    &world,
                    &world.released,
                    world.unlisted,
                    ProcessObservation::Gone
                ),
                ReleaseCheck::AlreadyReleased
            );
            assert_eq!(
                check(
                    &world,
                    &world.leaked,
                    world.retired,
                    ProcessObservation::Gone
                ),
                ReleaseCheck::AlreadyReleased
            );
            // The registry became unreadable: nothing is provable any more.
            assert_eq!(
                recheck_release(
                    &world.allocator,
                    &world.shards,
                    None,
                    &mut gone,
                    &world.leaked.terminal_id.as_str(),
                    &world.unlisted.as_str(),
                ),
                ReleaseCheck::NoLongerProvable
            );
        }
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
    }

    /// The wording separates an owner the registry forgot from one it still
    /// lists as retired: they are different proofs of the same conclusion.
    #[test]
    fn capacity_candidates_name_the_proof_of_the_leak() {
        let unlisted = CleanCandidate::Capacity {
            resource_id: "terminal-9".into(),
            owner: "generation-3".into(),
            pool: "agent".into(),
            reason: ReleaseReason::OwnerUnlisted,
        };
        assert_eq!(
            describe(&unlisted),
            "agent capacity claim terminal-9 held by generation generation-3, \
             which the generation registry no longer lists"
        );
        let retired = CleanCandidate::Capacity {
            resource_id: "terminal-8".into(),
            owner: "generation-2".into(),
            pool: "terminal".into(),
            reason: ReleaseReason::OwnerRetired,
        };
        assert_eq!(
            describe(&retired),
            "terminal capacity claim terminal-8 held by generation generation-2, \
             which is retired and whose process is gone"
        );
    }

    /// A kept claim holds a slot nothing will release, so the plan has to say
    /// that it saw it and why it will not touch it.
    #[test]
    fn withheld_branches_are_printed_one_line_each() {
        let mut out = Vec::new();
        super::report_withheld(&mut out, &[]).unwrap();
        assert_eq!(out, Vec::<u8>::new());
        super::report_withheld(&mut out, &["keeps one".into(), "keeps two".into()]).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "clean: keeps one\nclean: keeps two\n"
        );
    }

    #[test]
    fn kept_capacity_claims_are_reported_with_their_reason() {
        use usagi_core::usecase::capacity_claim::KeepReason;
        use usagi_core::usecase::clean::KeptCapacityClaim;

        let kept = |reason: KeepReason| KeptCapacityClaim {
            resource_id: "terminal-7".into(),
            owner: "generation-1".into(),
            pool: "agent".into(),
            reason,
        };
        let mut silent = Vec::new();
        super::report_kept_claims(&mut silent, &[]).unwrap();
        assert_eq!(silent, Vec::<u8>::new());

        let mut out = Vec::new();
        super::report_kept_claims(
            &mut out,
            &[
                kept(KeepReason::AmbiguousOutcome),
                kept(KeepReason::OwnerProcessUnproven),
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "clean: 2 capacity claim(s) kept (never released by `usagi clean`)\n  \
             agent capacity claim terminal-7 held by generation generation-1: \
             its launch outcome is ambiguous, so its child may still be running\n  \
             agent capacity claim terminal-7 held by generation generation-1: \
             its retired owner's process is not proved gone, so a launch may still be finishing\n"
        );
        for (reason, why) in [
            (KeepReason::Backed, "an owner shard still accounts for it"),
            (KeepReason::OwnerRegistered, "its owner is still registered"),
            (
                KeepReason::RegistryUnknown,
                "the generation registry could not be read",
            ),
        ] {
            assert!(super::describe_kept(&kept(reason)).ends_with(why));
        }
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
        // Unreadable daemon workspace-state container fails closed (`adopted` error).
        let file_as_daemon = daemon.path().join("not-a-dir");
        std::fs::write(&file_as_daemon, "x").unwrap();
        assert!(ensure_data_unlinked(&file_as_daemon, &missing_root, state.dir()).is_err());
        // Corrupt lifecycle JSON fails closed (`load` error).
        let lifecycle_path = state.dir().join("sessions.json");
        let saved_lifecycle = std::fs::read(&lifecycle_path).unwrap();
        std::fs::write(&lifecycle_path, "{corrupt").unwrap();
        assert!(ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).is_err());
        // Missing lifecycle document fails closed (`Ok(None)` -> `ok_or_else`).
        std::fs::remove_file(&lifecycle_path).unwrap();
        assert!(ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).is_err());
        std::fs::write(&lifecycle_path, saved_lifecycle).unwrap();
        std::fs::create_dir(&missing_root).unwrap();
        assert!(ensure_data_unlinked(daemon.path(), &missing_root, state.dir()).is_err());

        let container = daemon.path().canonicalize().unwrap().join("owned");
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
