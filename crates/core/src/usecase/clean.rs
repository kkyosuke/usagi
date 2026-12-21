//! Pure orphan-resource classification for `usagi clean`.
//!
//! Discovery and deletion are real-IO concerns of the composition root.  This
//! module owns the important decision instead: only resources in usagi's
//! managed namespace which are absent from the daemon lifecycle document are
//! candidates.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::domain::workspace_layout::{SESSIONS_DIR, STATE_DIR};
use crate::usecase::capacity_claim::{
    CapacityClaimFacts, ClaimDisposition, KeepReason, ReleaseReason,
};

/// One registered workspace entry and whether its path still exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredWorkspace {
    pub path: PathBuf,
    pub exists: bool,
}

/// One daemon-owned workspace-state subtree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonWorkspaceData {
    pub root: PathBuf,
    pub dir: PathBuf,
    pub root_exists: bool,
    /// `None` means the lifecycle document is missing or unreadable. Such a
    /// subtree is never used to classify Git resources as orphaned, and its
    /// data is retained for repair rather than treated as disposable.
    pub sessions: Option<BTreeSet<String>>,
    /// The lifecycle document exists but could not be read, so `sessions` is
    /// `None` without saying that nothing is registered. A document that does
    /// not exist registers no session; an unreadable one may register any.
    pub unreadable: bool,
}

impl DaemonWorkspaceData {
    /// Whether this workspace may register sessions nobody can enumerate.
    ///
    /// Only an unreadable document of a workspace that is still there counts. A
    /// missing document registers nothing, and a workspace whose root is gone
    /// has no session tree left for a session to live in.
    const fn registers_unknown_sessions(&self) -> bool {
        self.unreadable && self.root_exists
    }
}

/// One capacity claim observed in the daemon's shared resource allocator.
///
/// A claim holds a slot in a fixed-size pool. The daemon releases one only
/// against evidence — a definite failure, or an exit published by the owning
/// generation — so a claim whose owner is gone before it could publish is
/// unreachable by every normal path and holds its slot forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedCapacityClaim {
    /// Opaque resource id, used to name the claim and to apply the release.
    pub resource_id: String,
    /// The generation that owns the claim.
    pub owner: String,
    /// The pool this claim holds a slot in, for rendering.
    pub pool: String,
    /// The facts the shared release condition judges this claim by. The plan
    /// never decides on its own: it asks
    /// [`CapacityClaimFacts::disposition`], which is the same answer the
    /// daemon's hydrate acts on.
    pub facts: CapacityClaimFacts,
}

/// A capacity claim that holds a slot nothing will release on its own, yet
/// which cannot be proved safe to release. It is reported, never removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptCapacityClaim {
    pub resource_id: String,
    pub owner: String,
    pub pool: String,
    pub reason: KeepReason,
}

/// One worktree reported by Git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub dirty: bool,
}

/// One local branch in a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedBranch {
    pub name: String,
    pub merged: bool,
}

/// What a `usagi` helper process was started to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HelperRole {
    /// `usagi daemon serve`. Owns PTYs and workspace state while it runs, so
    /// reaping one is destructive even when it is residue.
    Daemon,
    /// `usagi daemon bootstrap-broker`. Exists only so a sandboxed client can
    /// cold-start a daemon; it owns nothing a user can lose.
    Broker,
}

/// One `usagi` helper process observed on this host under this user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedProcess {
    pub pid: u32,
    pub role: HelperRole,
    /// The absolute executable path the process runs. The daemon and the broker
    /// are always spawned from a canonical path, so a bare or relative one is
    /// not a process this plan is entitled to judge.
    pub executable: PathBuf,
    /// Whether that executable still exists on disk.
    pub executable_exists: bool,
    /// The process-start identity observed with the pid. Carried through to the
    /// candidate so the removal can re-verify it immediately before signalling
    /// and never act on a pid the OS has since handed to someone else.
    pub start_identity: String,
    /// Whether this data home still accounts for the process: its lifecycle
    /// record, its generation registry, or a broker record names this pid.
    pub accounted: bool,
}

/// Git resources observed for one repository root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryInventory {
    /// The repository the observations were taken in.
    pub root: PathBuf,
    /// The workspace whose lifecycle document owns this repository's sessions.
    /// It equals `root` for an ordinary workspace. A mirror workspace is not a
    /// repository itself, and each repository it contains is observed under it.
    pub workspace: PathBuf,
    /// The enclosing repository's top-level root when `root` is a subdirectory
    /// opened as a workspace inside a larger repository (`None` when `root` is
    /// itself a top-level repository).
    pub enclosing_root: Option<PathBuf>,
    pub worktrees: Vec<ObservedWorktree>,
    pub branches: Vec<ObservedBranch>,
}

impl RepositoryInventory {
    /// The canonical top-level Git repository root that owns this inventory's
    /// branches and worktrees.
    #[must_use]
    pub fn repository_root(&self) -> &Path {
        self.enclosing_root.as_deref().unwrap_or(&self.root)
    }
}

/// All observations needed for one cleanup plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanInventory {
    pub registered: Vec<RegisteredWorkspace>,
    pub daemon_data: Vec<DaemonWorkspaceData>,
    pub repositories: Vec<RepositoryInventory>,
    pub processes: Vec<ObservedProcess>,
    pub claims: Vec<ObservedCapacityClaim>,
}

/// Exact Git resource selected by a cleanup caller within its bound workspace.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CleanTarget {
    Worktree {
        path: PathBuf,
    },
    Branch {
        name: String,
        /// The repository holding the branch, when it is not the workspace root.
        /// A mirror workspace gives every contained repository the same
        /// `usagi/<name>` branch, so the name alone selects several resources.
        /// It is omitted for an ordinary workspace, which keeps that request
        /// byte-identical to the one older daemons already accept.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<PathBuf>,
    },
}

impl CleanTarget {
    #[must_use]
    pub fn matches(&self, candidate: &CleanCandidate) -> bool {
        match (self, candidate) {
            (Self::Worktree { path }, CleanCandidate::Worktree { path: found, .. }) => {
                path == found
            }
            (
                Self::Branch { name, repository },
                CleanCandidate::Branch {
                    name: found, root, ..
                },
            ) => name == found && repository.as_ref().is_none_or(|selected| selected == root),
            _ => false,
        }
    }
}

/// A provably unlinked resource. Ordering is significant: worktrees precede
/// their branches, and registry entries precede state data only for rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanCandidate {
    Workspace {
        path: PathBuf,
    },
    Data {
        root: PathBuf,
        dir: PathBuf,
    },
    Worktree {
        /// The repository that registers the worktree.
        root: PathBuf,
        /// The workspace whose lifecycle proves the worktree unlinked.
        workspace: PathBuf,
        path: PathBuf,
        requires_force: bool,
    },
    Branch {
        /// The repository that holds the branch.
        root: PathBuf,
        /// The workspace whose lifecycle proves the branch unlinked.
        workspace: PathBuf,
        name: String,
        requires_force: bool,
    },
    /// A capacity claim whose owning generation can never act again and which
    /// no owner shard accounts for. Releasing it gives a pool slot back.
    Capacity {
        resource_id: String,
        owner: String,
        pool: String,
        /// What proved the owner can never act again.
        reason: ReleaseReason,
    },
    /// A `usagi` helper process left behind by a build that no longer exists.
    Process {
        pid: u32,
        role: HelperRole,
        executable: PathBuf,
        start_identity: String,
        requires_force: bool,
    },
}

impl CleanCandidate {
    /// Whether applying this candidate may discard user changes.
    #[must_use]
    pub const fn requires_force(&self) -> bool {
        match self {
            Self::Worktree { requires_force, .. }
            | Self::Branch { requires_force, .. }
            | Self::Process { requires_force, .. } => *requires_force,
            Self::Workspace { .. } | Self::Data { .. } | Self::Capacity { .. } => false,
        }
    }

    /// The session a Git candidate was left behind by, which is the name its
    /// removal re-checks against the lifecycle document.
    #[must_use]
    pub fn session_name(&self) -> Option<&str> {
        match self {
            Self::Worktree {
                root,
                workspace,
                path,
                ..
            } => managed_session_name(workspace, root, path),
            Self::Branch { name, .. } => name.strip_prefix("usagi/"),
            _ => None,
        }
    }

    /// The exact selector that names this Git candidate to the daemon owning
    /// its workspace.
    #[must_use]
    pub fn target(&self) -> Option<CleanTarget> {
        match self {
            Self::Worktree { path, .. } => Some(CleanTarget::Worktree { path: path.clone() }),
            Self::Branch {
                root,
                workspace,
                name,
                ..
            } => Some(CleanTarget::Branch {
                name: name.clone(),
                repository: (root != workspace).then(|| root.clone()),
            }),
            _ => None,
        }
    }

    /// Whether removing this worktree removes the session tree itself, and with
    /// it the session's artifacts. A worktree nested in a mirrored session tree
    /// is only one part of that tree; the artifacts beside it stay in place.
    #[must_use]
    pub fn removes_session_tree(&self) -> bool {
        matches!(self, Self::Worktree { root, workspace, .. } if root == workspace)
    }
}

/// The session whose tree holds `path` as its checkout of `repository`.
///
/// A session tree mirrors its workspace, so the checkout of the repository at
/// `<workspace>/<relative>` belongs at `<workspace>/.usagi/sessions/<name>/<relative>`.
/// For an ordinary workspace the relative part is empty and the checkout is the
/// session tree itself. Any other location is not usagi's to manage.
#[must_use]
pub fn managed_session_name<'a>(
    workspace: &Path,
    repository: &Path,
    path: &'a Path,
) -> Option<&'a str> {
    let relative = repository.strip_prefix(workspace).ok()?;
    let inside = path
        .strip_prefix(workspace.join(STATE_DIR).join(SESSIONS_DIR))
        .ok()?;
    let mut components = inside.components();
    let std::path::Component::Normal(name) = components.next()? else {
        return None;
    };
    (components.as_path() == relative)
        .then(|| name.to_str())
        .flatten()
}

/// Every observed claim in the plan's stable order: by owner, then resource id.
fn ordered_claims(inventory: &CleanInventory) -> Vec<&ObservedCapacityClaim> {
    let mut claims = inventory.claims.iter().collect::<Vec<_>>();
    claims.sort_by(|left, right| {
        left.owner
            .cmp(&right.owner)
            .then_with(|| left.resource_id.cmp(&right.resource_id))
    });
    claims
}

/// The capacity claims the plan deliberately leaves alone although nothing will
/// ever release them on its own.
///
/// A claim explained by ordinary state — an owner shard, a registered owner, an
/// unreadable registry — is not listed: it has a live release path. What is
/// listed is the residue the shared condition refuses to guess about, so an
/// operator can see why a pool slot stays held.
#[must_use]
pub fn kept_claims(inventory: &CleanInventory) -> Vec<KeptCapacityClaim> {
    ordered_claims(inventory)
        .into_iter()
        .filter_map(|claim| match claim.facts.disposition() {
            ClaimDisposition::Keep(reason) if reason.is_unresolved_leftover() => {
                Some(KeptCapacityClaim {
                    resource_id: claim.resource_id.clone(),
                    owner: claim.owner.clone(),
                    pool: claim.pool.clone(),
                    reason,
                })
            }
            ClaimDisposition::Keep(_) | ClaimDisposition::Release(_) => None,
        })
        .collect()
}

/// A cleanup plan together with what it deliberately held back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanPlan {
    pub candidates: Vec<CleanCandidate>,
    /// Branches that look unlinked but stay because a workspace reaching their
    /// repository could not say which sessions it registers.
    pub withheld: Vec<WithheldBranch>,
}

/// A branch kept because the evidence that would prove it unlinked is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldBranch {
    /// The repository that holds the branch.
    pub root: PathBuf,
    pub name: String,
    /// The workspace whose lifecycle document is unreadable.
    pub unreadable: PathBuf,
    /// The state subtree that holds that document.
    pub state_dir: PathBuf,
}

/// Build a stable cleanup plan from observations.
#[must_use]
pub fn plan(inventory: &CleanInventory) -> Vec<CleanCandidate> {
    plan_with_withheld(inventory).candidates
}

/// Build the plan of [`plan`], and also say which branches it kept only because
/// a workspace sharing their repository has no readable lifecycle document.
#[must_use]
pub fn plan_with_withheld(inventory: &CleanInventory) -> CleanPlan {
    let mut plan = CleanPlan::default();
    let candidates = &mut plan.candidates;

    // Processes come first. A leaked daemon holds the worktree it was started
    // in, so reaping it is what lets the Git steps below succeed rather than
    // fail against a busy checkout.
    let mut processes = inventory.processes.iter().collect::<Vec<_>>();
    processes.sort_by_key(|process| process.pid);
    candidates.extend(
        processes
            .into_iter()
            .filter(|process| residue(process))
            .map(|process| CleanCandidate::Process {
                pid: process.pid,
                role: process.role,
                executable: process.executable.clone(),
                start_identity: process.start_identity.clone(),
                // A daemon may still own PTYs whose output nobody has read yet, so
                // ending one is a deliberate act. A broker owns nothing.
                requires_force: process.role == HelperRole::Daemon,
            }),
    );

    // Capacity comes right after processes and before any Git work: releasing a
    // leaked pool slot is what lets the next launch succeed, and it touches only
    // the allocator document.
    candidates.extend(ordered_claims(inventory).into_iter().filter_map(|claim| {
        claim
            .facts
            .release_reason()
            .map(|reason| CleanCandidate::Capacity {
                resource_id: claim.resource_id.clone(),
                owner: claim.owner.clone(),
                pool: claim.pool.clone(),
                reason,
            })
    }));

    let lifecycle = inventory
        .daemon_data
        .iter()
        .filter_map(|data| {
            data.sessions
                .as_ref()
                .map(|sessions| (&data.root, sessions))
        })
        .collect::<BTreeMap<_, _>>();

    let mut registered = inventory.registered.iter().collect::<Vec<_>>();
    registered.sort_by(|left, right| left.path.cmp(&right.path));
    candidates.extend(
        registered
            .into_iter()
            .filter(|workspace| !workspace.exists)
            .map(|workspace| CleanCandidate::Workspace {
                path: workspace.path.clone(),
            }),
    );

    let mut data = inventory.daemon_data.iter().collect::<Vec<_>>();
    data.sort_by(|left, right| left.root.cmp(&right.root));
    candidates.extend(
        data.into_iter()
            .filter(|data| !data.root_exists && data.sessions.is_some())
            .map(|data| CleanCandidate::Data {
                root: data.root.clone(),
                dir: data.dir.clone(),
            }),
    );

    let mut groups = BTreeMap::<&Path, Vec<&RepositoryInventory>>::new();
    for repository in &inventory.repositories {
        if lifecycle.contains_key(&repository.workspace) {
            groups
                .entry(repository.repository_root())
                .or_default()
                .push(repository);
        }
    }
    for (git_root, mut entries) in groups {
        entries.sort_by(|left, right| {
            left.root
                .cmp(&right.root)
                .then_with(|| left.workspace.cmp(&right.workspace))
        });
        plan_repository_group(
            &inventory.daemon_data,
            &lifecycle,
            git_root,
            &entries,
            &mut plan,
        );
    }
    plan
}

/// Plan the managed worktrees and shared branches of one Git repository
/// (`git_root`), combining every workspace observation that points at it.
fn plan_repository_group(
    daemon_data: &[DaemonWorkspaceData],
    lifecycle: &BTreeMap<&PathBuf, &BTreeSet<String>>,
    git_root: &Path,
    entries: &[&RepositoryInventory],
    plan: &mut CleanPlan,
) {
    let CleanPlan {
        candidates,
        withheld,
    } = plan;
    let group_start = candidates.len();

    // Plan every workspace's managed worktrees first so branch evaluation sees
    // the complete set of removable checkouts regardless of observation order.
    for repository in entries {
        let sessions = lifecycle[&repository.workspace];
        // An empty session list is absence of evidence, not evidence of absence.
        // It makes *every* managed worktree and branch of the workspace look
        // unlinked at once, which is the one shape of this plan that can remove
        // a whole workspace's work in a single run — and the states that produce
        // it (a workspace the daemon released, a document written before its
        // sessions were recorded) say nothing about the worktrees on disk. It
        // still authorises removal, because a workspace whose sessions really
        // are all gone can leak worktrees, but only as a deliberate act.
        let unproven = sessions.is_empty();
        let mut worktrees = repository.worktrees.iter().collect::<Vec<_>>();
        worktrees.sort_by(|left, right| left.path.cmp(&right.path));
        for worktree in worktrees {
            let Some(name) = managed_worktree_name(repository, worktree) else {
                continue;
            };
            if !sessions.contains(name) {
                candidates.push(CleanCandidate::Worktree {
                    root: repository.root.clone(),
                    workspace: repository.workspace.clone(),
                    path: worktree.path.clone(),
                    requires_force: worktree.dirty || unproven,
                });
            }
        }
    }

    let registered = registered_for_repository(lifecycle, git_root);
    let unreadable = unreadable_for_repository(daemon_data, git_root);
    let unproven = daemon_data.iter().any(|data| {
        data.root_exists
            && reaches(&data.root, git_root)
            && data.sessions.as_ref().is_some_and(BTreeSet::is_empty)
    });
    let representative = entries
        .iter()
        .copied()
        .find(|entry| entry.workspace == entry.root)
        .unwrap_or(entries[0]);

    let mut branches = BTreeMap::<&str, bool>::new();
    for repository in entries {
        for branch in &repository.branches {
            branches
                .entry(branch.name.as_str())
                .and_modify(|merged| *merged &= branch.merged)
                .or_insert(branch.merged);
        }
    }

    for (branch_name, merged) in branches {
        let Some(name) = branch_name.strip_prefix("usagi/") else {
            continue;
        };
        if registered.contains(name) {
            continue;
        }
        let Some(candidate) = branch_candidate(
            representative,
            entries,
            branch_name,
            merged,
            &candidates[group_start..],
            unproven,
        ) else {
            continue;
        };
        match unreadable {
            // Another workspace keeps its sessions' branches in this
            // repository, and nothing says which names those are. The
            // branch may belong to one of them, so it stays. Report the
            // enclosing `git_root` here for clarity, whereas an actionable
            // `CleanCandidate::Branch` keeps `representative.root` so its
            // wire `CleanTarget` matches the bound workspace daemon.
            Some(workspace) => withheld.push(WithheldBranch {
                root: git_root.to_path_buf(),
                name: branch_name.to_owned(),
                unreadable: workspace.root.clone(),
                state_dir: workspace.dir.clone(),
            }),
            None => candidates.push(candidate),
        }
    }
}

/// Whether the workspace at `workspace` keeps session branches in the
/// repository at `repository`.
///
/// It does when it contains the repository — a mirror workspace, or the
/// repository opened as a workspace itself — and also when it lies inside it: a
/// workspace root that is not a repository of its own makes Git answer for the
/// repository that encloses it. A recorded root that is not absolute names no
/// place on disk and reaches nothing.
fn reaches(workspace: &Path, repository: &Path) -> bool {
    workspace.is_absolute()
        && (repository.starts_with(workspace) || workspace.starts_with(repository))
}

/// Whether a workspace other than `workspace` may own the `usagi/<session>`
/// branch in `repository`: it reaches the repository and either registers the
/// session or cannot say which sessions it registers
/// ([`DaemonWorkspaceData::unreadable`]).
///
/// This is the plan's own rule, for a caller that re-reads the lifecycle
/// documents immediately before deleting a planned branch.
#[must_use]
pub fn claimed_elsewhere(
    daemon_data: &[DaemonWorkspaceData],
    workspace: &Path,
    repository: &Path,
    session: &str,
) -> bool {
    daemon_data
        .iter()
        .filter(|data| data.root != workspace && reaches(&data.root, repository))
        .any(|data| match &data.sessions {
            Some(sessions) => sessions.contains(session),
            None => data.registers_unknown_sessions(),
        })
}

/// One line per repository and unreadable workspace, naming the branches the
/// plan kept for want of that workspace's lifecycle document and the state
/// subtree an operator has to repair or remove to release them.
#[must_use]
pub fn describe_withheld(withheld: &[WithheldBranch]) -> Vec<String> {
    let mut kept = BTreeMap::<(&Path, &Path, &Path), Vec<&str>>::new();
    for branch in withheld {
        kept.entry((&branch.root, &branch.unreadable, &branch.state_dir))
            .or_default()
            .push(&branch.name);
    }
    kept.into_iter()
        .map(|((root, unreadable, state_dir), names)| {
            format!(
                "orphan cleanup keeps {} usagi/* branch(es) in {} ({}): workspace {} shares \
                 the repository and its lifecycle document in {} could not be read; repair \
                 that document, or remove the directory if the workspace is no longer used",
                names.len(),
                root.display(),
                names.join(", "),
                unreadable.display(),
                state_dir.display()
            )
        })
        .collect()
}

/// Remembers what a periodic pass last reported for each workspace, so an
/// unchanged condition is logged once instead of on every pass.
#[derive(Debug, Default)]
pub struct ReportedOnce {
    last: BTreeMap<PathBuf, Vec<String>>,
}

impl ReportedOnce {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last: BTreeMap::new(),
        }
    }

    /// Returns `lines` when they differ from what was last reported for
    /// `workspace`, and nothing when they repeat it. A condition that clears
    /// and comes back is reported again.
    pub fn changed(&mut self, workspace: &Path, lines: Vec<String>) -> Vec<String> {
        if self.last.get(workspace).map_or(&[][..], Vec::as_slice) == lines.as_slice() {
            return Vec::new();
        }
        if lines.is_empty() {
            self.last.remove(workspace);
        } else {
            self.last.insert(workspace.to_path_buf(), lines.clone());
        }
        lines
    }
}

/// The first workspace that reaches `git_root` and may register sessions nobody
/// can enumerate.
///
/// Such a workspace may register any session name, so its presence withholds
/// every branch of the repository rather than contributing no protection.
fn unreadable_for_repository<'a>(
    daemon_data: &'a [DaemonWorkspaceData],
    git_root: &Path,
) -> Option<&'a DaemonWorkspaceData> {
    daemon_data
        .iter()
        .filter(|data| data.registers_unknown_sessions() && reaches(&data.root, git_root))
        .min_by(|left, right| left.root.cmp(&right.root))
}

/// Every session registered by any workspace that reaches `git_root`.
///
/// A repository can be shared: a mirror workspace, a workspace opened on one of
/// the repositories it contains, and sibling subdirectories inside an enclosing
/// repository all keep their sessions' `usagi/<name>` branches in the same
/// repository. A branch is only an orphan when none of those workspaces
/// registers it.
fn registered_for_repository<'a>(
    lifecycle: &BTreeMap<&PathBuf, &'a BTreeSet<String>>,
    git_root: &Path,
) -> BTreeSet<&'a str> {
    lifecycle
        .iter()
        .filter(|(root, _)| reaches(root, git_root))
        .flat_map(|(_, sessions)| sessions.iter().map(String::as_str))
        .collect()
}

fn branch_candidate(
    representative: &RepositoryInventory,
    entries: &[&RepositoryInventory],
    branch_name: &str,
    merged: bool,
    group_candidates: &[CleanCandidate],
    unproven: bool,
) -> Option<CleanCandidate> {
    let mut requires_force = !merged || unproven;
    for owner in entries.iter().flat_map(|entry| {
        entry
            .worktrees
            .iter()
            .filter(|worktree| worktree.branch.as_deref() == Some(branch_name))
    }) {
        let worktree_requires_force =
            group_candidates
                .iter()
                .find_map(|candidate| match candidate {
                    CleanCandidate::Worktree {
                        path,
                        requires_force,
                        ..
                    } if path == &owner.path => Some(*requires_force),
                    _ => None,
                })?;
        requires_force |= worktree_requires_force;
    }
    Some(CleanCandidate::Branch {
        root: representative.root.clone(),
        workspace: representative.workspace.clone(),
        name: branch_name.to_owned(),
        requires_force,
    })
}

/// Whether a helper process is residue this plan may end.
///
/// Both conditions are required. A missing executable proves the process cannot
/// belong to any current installation — it can neither be restarted nor
/// upgraded, and nothing will ever address it again. Being unaccounted for
/// proves this data home is not relying on it. Either one alone is ordinary: a
/// live daemon's executable exists, and a healthy daemon started from another
/// data home is simply not ours to judge.
fn residue(process: &ObservedProcess) -> bool {
    !process.executable_exists
        && !process.accounted
        && process.executable.is_absolute()
        && !process.start_identity.is_empty()
}

fn managed_worktree_name<'a>(
    repository: &RepositoryInventory,
    worktree: &'a ObservedWorktree,
) -> Option<&'a str> {
    let name = managed_session_name(&repository.workspace, &repository.root, &worktree.path)?;
    match worktree.branch.as_deref() {
        Some(branch) if branch == format!("usagi/{name}") => Some(name),
        // A detached worktree at the exact managed path is still owned by the
        // namespace, but deleting it always requires force (represented by its
        // dirty observation at discovery time).
        None => Some(name),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::CleanTarget;
    use super::*;
    use crate::infrastructure::git::observe_workspace;
    use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};
    use crate::infrastructure::git::{GitOutput, GitRunner};
    use crate::usecase::capacity_claim::ClaimOwnerStanding;
    use std::cell::Cell;

    struct BrokenBranchInventory {
        calls: Cell<usize>,
    }

    impl GitRunner for BrokenBranchInventory {
        fn run(&self, _repo: &Path, _args: &[&str]) -> anyhow::Result<GitOutput> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            match call {
                0 => Ok(ok("true")),
                1 => Ok(ok("")),
                _ => Err(anyhow::anyhow!("branch inventory transport failed")),
            }
        }
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn process(
        pid: u32,
        role: HelperRole,
        exe: &str,
        exists: bool,
        accounted: bool,
    ) -> ObservedProcess {
        ObservedProcess {
            pid,
            role,
            executable: exe.into(),
            executable_exists: exists,
            start_identity: format!("identity-{pid}"),
            accounted,
        }
    }

    #[test]
    fn repository_observation_classifies_managed_git_resources() {
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tip = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let worktrees = "worktree /repo\nHEAD root\nbranch refs/heads/main\n\
                         \nworktree /elsewhere\nHEAD other\nbranch refs/heads/usagi/elsewhere\n\
                         \nworktree /repo/.usagi/sessions/clean\nHEAD clean\nbranch refs/heads/usagi/clean\n\
                         \nworktree /repo/.usagi/sessions/dirty\nHEAD dirty\nbranch refs/heads/usagi/dirty\n\
                         \nworktree /repo/.usagi/sessions/broken\nHEAD broken\nbranch refs/heads/usagi/broken\n\
                         \nworktree /repo/.usagi/sessions/detached\nHEAD detached\ndetached\n";
        let git = FakeGitRunner::new(vec![
            ok("true\n"),
            ok(worktrees),
            ok(""),
            ok(" M changed.rs\n"),
            fail("status unavailable"),
            ok(""),
            ok(&format!(
                "{head} refs/heads/usagi/clean\n\n{tip} refs/heads/usagi/detached\n"
            )),
            ok(head),
            ok(""),
            fail(""),
        ]);

        assert_eq!(
            observe_workspace(&git, Path::new("/repo")).unwrap(),
            vec![RepositoryInventory {
                root: "/repo".into(),
                workspace: "/repo".into(),
                enclosing_root: None,
                worktrees: vec![
                    ObservedWorktree {
                        path: "/repo".into(),
                        dirty: true,
                        branch: Some("main".into()),
                    },
                    ObservedWorktree {
                        path: "/elsewhere".into(),
                        dirty: true,
                        branch: Some("usagi/elsewhere".into()),
                    },
                    ObservedWorktree {
                        path: "/repo/.usagi/sessions/clean".into(),
                        dirty: false,
                        branch: Some("usagi/clean".into()),
                    },
                    ObservedWorktree {
                        path: "/repo/.usagi/sessions/dirty".into(),
                        dirty: true,
                        branch: Some("usagi/dirty".into()),
                    },
                    ObservedWorktree {
                        path: "/repo/.usagi/sessions/broken".into(),
                        dirty: true,
                        branch: Some("usagi/broken".into()),
                    },
                    ObservedWorktree {
                        path: "/repo/.usagi/sessions/detached".into(),
                        dirty: true,
                        branch: None,
                    },
                ],
                branches: vec![
                    ObservedBranch {
                        name: "usagi/clean".into(),
                        merged: true,
                    },
                    ObservedBranch {
                        name: "usagi/detached".into(),
                        merged: false,
                    },
                ],
            }]
        );
        assert_eq!(
            git.calls.borrow().as_slice(),
            &[
                vec!["rev-parse", "--is-inside-work-tree", "--show-cdup"],
                vec!["worktree", "list", "--porcelain"],
                vec!["status", "--porcelain"],
                vec!["status", "--porcelain"],
                vec!["status", "--porcelain"],
                vec!["status", "--porcelain"],
                vec![
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/heads/usagi/"
                ],
                vec!["show-ref", "--verify", "--hash", "--", "HEAD"],
                vec!["merge-base", "--is-ancestor", head, head],
                vec!["merge-base", "--is-ancestor", tip, head],
            ]
        );
    }

    /// The workspace root holds no repository of its own, so the observation
    /// walks the repositories below it, exactly as session teardown does.
    #[test]
    fn a_mirror_workspace_is_observed_one_nested_repository_at_a_time() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        std::fs::create_dir_all(workspace.join("alpha/.git")).unwrap();
        std::fs::create_dir_all(workspace.join("group/beta/.git")).unwrap();
        let alpha = workspace.join("alpha");
        let session = workspace.join(".usagi/sessions/stale");
        let git = FakeGitRunner::new(vec![
            ok("true\n"),
            ok(&format!(
                "worktree {}\nHEAD root\nbranch refs/heads/main\n\
                 \nworktree {}\nHEAD stale\nbranch refs/heads/usagi/stale\n\
                 \nworktree {}\nHEAD other\nbranch refs/heads/usagi/other\n",
                alpha.display(),
                session.join("alpha").display(),
                session.display(),
            )),
            ok(""),
            ok("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/usagi/stale\n"),
            ok("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ok(""),
            // `group/beta/.git` is not a repository Git accepts, so Git answers
            // for a repository two levels up, outside this workspace.
            ok("true\n../../\n"),
        ]);

        assert_eq!(
            observe_workspace(&git, workspace).unwrap(),
            vec![RepositoryInventory {
                root: alpha.clone(),
                workspace: workspace.to_path_buf(),
                enclosing_root: None,
                worktrees: vec![
                    ObservedWorktree {
                        path: alpha,
                        dirty: true,
                        branch: Some("main".into()),
                    },
                    ObservedWorktree {
                        path: session.join("alpha"),
                        dirty: false,
                        branch: Some("usagi/stale".into()),
                    },
                    // The session tree itself is not this repository's checkout.
                    ObservedWorktree {
                        path: session,
                        dirty: true,
                        branch: Some("usagi/other".into()),
                    },
                ],
                branches: vec![ObservedBranch {
                    name: "usagi/stale".into(),
                    merged: true,
                }],
            }]
        );
        assert_eq!(git.calls.borrow().len(), 7);
    }

    #[test]
    fn repository_observation_fails_closed_when_git_evidence_is_missing() {
        let outside = FakeGitRunner::new(vec![fail("not a repository")]);
        assert_eq!(
            observe_workspace(&outside, Path::new("/repo")).unwrap(),
            Vec::new()
        );

        let worktrees_unavailable = FakeGitRunner::new(vec![ok("true"), fail("broken worktrees")]);
        assert!(observe_workspace(&worktrees_unavailable, Path::new("/repo")).is_err());

        // A branch can disappear after enumeration. It must not become a
        // force-only target that might later name a different branch.
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let vanished = FakeGitRunner::new(vec![
            ok("true"),
            ok(""),
            ok(&format!("{head} refs/heads/usagi/gone\n")),
            ok(head),
            fail("fatal: missing object"),
            ok(""),
        ]);
        let observed = observe_workspace(&vanished, Path::new("/repo")).unwrap();
        assert_eq!(observed[0].branches, [] as [ObservedBranch; 0]);

        for reference in [
            "refs/tags/usagi/x",
            "refs/heads/other",
            "refs/heads/usagi/\u{fffd}",
        ] {
            let invalid = FakeGitRunner::new(vec![
                ok("true"),
                ok(""),
                ok(&format!("{head} {reference}")),
                ok(head),
            ]);
            let error = observe_workspace(&invalid, Path::new("/repo")).unwrap_err();
            assert!(error.to_string().contains("exact session branch"));
        }
        let missing_oid =
            FakeGitRunner::new(vec![ok("true"), ok(""), ok("refs/heads/usagi/x"), ok(head)]);
        assert!(observe_workspace(&missing_oid, Path::new("/repo")).is_err());
        let no_branches = FakeGitRunner::new(vec![ok("true"), ok(""), ok("")]);
        assert_eq!(
            observe_workspace(&no_branches, Path::new("/repo")).unwrap()[0].branches,
            [] as [ObservedBranch; 0]
        );

        let branches_unavailable = FakeGitRunner::new(vec![
            ok("true"),
            ok("worktree /repo\nHEAD root\nbranch refs/heads/main\n"),
            fail("broken refs"),
        ]);
        assert!(
            observe_workspace(&branches_unavailable, Path::new("/repo"))
                .unwrap_err()
                .to_string()
                .contains("broken refs")
        );

        let branch_transport = BrokenBranchInventory {
            calls: Cell::new(0),
        };
        assert!(
            observe_workspace(&branch_transport, Path::new("/repo"))
                .unwrap_err()
                .to_string()
                .contains("branch inventory transport failed")
        );
    }

    /// Only a helper whose build is gone *and* which this data home does not
    /// account for is residue. Either condition alone describes an ordinary
    /// process: a live daemon's executable exists, and a healthy daemon started
    /// from another data home is not ours to end.
    #[test]
    fn only_an_unaccounted_helper_from_a_vanished_build_is_reaped() {
        let inventory = CleanInventory {
            processes: vec![
                // Residue: the worktree that built it was removed, and nothing
                // here refers to it.
                process(
                    31,
                    HelperRole::Broker,
                    "/gone/target/debug/usagi",
                    false,
                    false,
                ),
                process(
                    30,
                    HelperRole::Daemon,
                    "/gone/target/debug/usagi",
                    false,
                    false,
                ),
                // The running daemon of this data home.
                process(40, HelperRole::Daemon, "/usr/local/bin/usagi", true, true),
                // Someone else's daemon: its build exists, so it is current.
                process(41, HelperRole::Daemon, "/opt/usagi/bin/usagi", true, false),
                // Accounted for, even though its build was replaced underneath
                // it — this data home is still relying on it.
                process(
                    42,
                    HelperRole::Broker,
                    "/gone/target/debug/usagi",
                    false,
                    true,
                ),
                // Not spawned the way the daemon and broker are spawned, so its
                // identity cannot be judged from here.
                process(43, HelperRole::Broker, "usagi", false, false),
                // The pid was gone before its start identity could be read, so
                // signalling it later could hit whoever inherits the number.
                ObservedProcess {
                    start_identity: String::new(),
                    ..process(
                        44,
                        HelperRole::Broker,
                        "/gone/target/debug/usagi",
                        false,
                        false,
                    )
                },
            ],
            ..CleanInventory::default()
        };

        assert_eq!(
            plan(&inventory),
            vec![
                // Sorted by pid, and a daemon needs an explicit force because it
                // may still own PTYs; a broker owns nothing.
                CleanCandidate::Process {
                    pid: 30,
                    role: HelperRole::Daemon,
                    executable: "/gone/target/debug/usagi".into(),
                    start_identity: "identity-30".into(),
                    requires_force: true,
                },
                CleanCandidate::Process {
                    pid: 31,
                    role: HelperRole::Broker,
                    executable: "/gone/target/debug/usagi".into(),
                    start_identity: "identity-31".into(),
                    requires_force: false,
                },
            ]
        );
    }

    /// An empty session list is *absence of evidence*, not evidence of absence.
    ///
    /// A lifecycle document that lists no sessions authorises removing every
    /// managed worktree and branch of that workspace at once — including work
    /// that was never pushed. The document is empty in states that have nothing
    /// to do with the worktrees on disk (a workspace the daemon released, a
    /// document written before the sessions were recorded), so it must not be
    /// read as "none of these worktrees is linked".
    /// The plan adds no condition of its own: a claim is a candidate exactly
    /// when the shared release condition says so, and the residue that condition
    /// refuses to guess about is reported instead of removed.
    #[test]
    fn capacity_claims_follow_the_shared_release_condition() {
        let claim =
            |owner: &str, resource: &str, facts: CapacityClaimFacts| ObservedCapacityClaim {
                resource_id: resource.to_owned(),
                owner: owner.to_owned(),
                pool: "agent".to_owned(),
                facts,
            };
        let facts = |backed: bool, ambiguous: bool, owner: ClaimOwnerStanding| CapacityClaimFacts {
            backed,
            ambiguous,
            owner,
        };
        let capacity =
            |owner: &str, resource: &str, reason: ReleaseReason| CleanCandidate::Capacity {
                resource_id: resource.to_owned(),
                owner: owner.to_owned(),
                pool: "agent".to_owned(),
                reason,
            };
        let leaked = facts(false, false, ClaimOwnerStanding::Unlisted);
        // Deliberately out of order, and with two leaks sharing an owner, so the
        // plan has to order by owner first and break the tie on resource id.
        let inventory = CleanInventory {
            claims: vec![
                claim(
                    "gen-2",
                    "leaked-c",
                    facts(false, false, ClaimOwnerStanding::RetiredGone),
                ),
                claim("gen-1", "leaked-b", leaked),
                claim("gen-1", "leaked-a", leaked),
                claim(
                    "gen-1",
                    "backed",
                    facts(true, false, ClaimOwnerStanding::Unlisted),
                ),
                claim(
                    "gen-3",
                    "registered",
                    facts(false, false, ClaimOwnerStanding::Registered),
                ),
                claim(
                    "gen-3",
                    "blind",
                    facts(false, false, ClaimOwnerStanding::Unknown),
                ),
                claim(
                    "gen-4",
                    "still-running",
                    facts(false, false, ClaimOwnerStanding::RetiredUnproven),
                ),
                claim(
                    "gen-1",
                    "ambiguous",
                    facts(false, true, ClaimOwnerStanding::Unlisted),
                ),
            ],
            processes: Vec::new(),
            registered: Vec::new(),
            daemon_data: Vec::new(),
            repositories: Vec::new(),
        };

        assert_eq!(
            plan(&inventory),
            vec![
                capacity("gen-1", "leaked-a", ReleaseReason::OwnerUnlisted),
                capacity("gen-1", "leaked-b", ReleaseReason::OwnerUnlisted),
                capacity("gen-2", "leaked-c", ReleaseReason::OwnerRetired),
            ]
        );
        // Releasing a provably dead claim discards nothing a user can lose.
        assert!(plan(&inventory).iter().all(|c| !c.requires_force()));

        // Ordinary state is not reported; only the residue nothing will release.
        let kept = |owner: &str, resource: &str, reason: KeepReason| KeptCapacityClaim {
            resource_id: resource.to_owned(),
            owner: owner.to_owned(),
            pool: "agent".to_owned(),
            reason,
        };
        assert_eq!(
            kept_claims(&inventory),
            vec![
                kept("gen-1", "ambiguous", KeepReason::AmbiguousOutcome),
                kept("gen-4", "still-running", KeepReason::OwnerProcessUnproven),
            ]
        );
    }

    #[test]
    fn an_empty_session_list_does_not_authorise_removing_every_worktree() {
        let inventory = CleanInventory {
            claims: Vec::new(),
            processes: Vec::new(),
            registered: Vec::new(),
            daemon_data: vec![DaemonWorkspaceData {
                root: "/a".into(),
                dir: "/data/a".into(),
                root_exists: true,
                sessions: Some(BTreeSet::new()),
                unreadable: false,
            }],
            repositories: vec![RepositoryInventory {
                root: "/a".into(),
                workspace: "/a".into(),
                enclosing_root: None,
                worktrees: vec![ObservedWorktree {
                    path: "/a/.usagi/sessions/live".into(),
                    branch: Some("usagi/live".into()),
                    dirty: false,
                }],
                branches: vec![ObservedBranch {
                    name: "usagi/live".into(),
                    merged: true,
                }],
            }],
        };

        assert_eq!(
            plan(&inventory),
            vec![
                CleanCandidate::Worktree {
                    root: "/a".into(),
                    workspace: "/a".into(),
                    path: "/a/.usagi/sessions/live".into(),
                    requires_force: true,
                },
                CleanCandidate::Branch {
                    root: "/a".into(),
                    workspace: "/a".into(),
                    name: "usagi/live".into(),
                    requires_force: true,
                },
            ],
            "an empty session list must not authorise an unforced removal"
        );
    }

    #[test]
    fn plans_only_unlinked_managed_resources_in_stable_order() {
        let inventory = CleanInventory {
            claims: Vec::new(),
            processes: Vec::new(),
            registered: vec![
                RegisteredWorkspace {
                    path: "/z".into(),
                    exists: false,
                },
                RegisteredWorkspace {
                    path: "/a".into(),
                    exists: true,
                },
            ],
            daemon_data: vec![
                DaemonWorkspaceData {
                    root: "/gone".into(),
                    dir: "/data/gone".into(),
                    root_exists: false,
                    sessions: Some(BTreeSet::new()),
                    unreadable: false,
                },
                DaemonWorkspaceData {
                    root: "/a".into(),
                    dir: "/data/a".into(),
                    root_exists: true,
                    sessions: Some(set(&["live"])),
                    unreadable: false,
                },
            ],
            repositories: vec![RepositoryInventory {
                root: "/a".into(),
                workspace: "/a".into(),
                enclosing_root: None,
                worktrees: vec![
                    ObservedWorktree {
                        path: "/a/.usagi/sessions/stale".into(),
                        branch: Some("usagi/stale".into()),
                        dirty: true,
                    },
                    ObservedWorktree {
                        path: "/a/.usagi/sessions/live".into(),
                        branch: Some("usagi/live".into()),
                        dirty: false,
                    },
                    ObservedWorktree {
                        path: "/elsewhere".into(),
                        branch: Some("usagi/other".into()),
                        dirty: false,
                    },
                ],
                branches: vec![
                    ObservedBranch {
                        name: "main".into(),
                        merged: true,
                    },
                    ObservedBranch {
                        name: "usagi/live".into(),
                        merged: true,
                    },
                    ObservedBranch {
                        name: "usagi/stale".into(),
                        merged: false,
                    },
                ],
            }],
        };
        assert_eq!(
            plan(&inventory),
            vec![
                CleanCandidate::Workspace { path: "/z".into() },
                CleanCandidate::Data {
                    root: "/gone".into(),
                    dir: "/data/gone".into()
                },
                CleanCandidate::Worktree {
                    root: "/a".into(),
                    workspace: "/a".into(),
                    path: "/a/.usagi/sessions/stale".into(),
                    requires_force: true
                },
                CleanCandidate::Branch {
                    root: "/a".into(),
                    workspace: "/a".into(),
                    name: "usagi/stale".into(),
                    requires_force: true
                },
            ]
        );
    }

    #[test]
    fn refuses_to_infer_git_orphans_without_readable_lifecycle_state() {
        let inventory = CleanInventory {
            claims: Vec::new(),
            processes: Vec::new(),
            daemon_data: vec![DaemonWorkspaceData {
                root: "/repo".into(),
                dir: "/data/repo".into(),
                root_exists: false,
                sessions: None,
                unreadable: false,
            }],
            repositories: vec![RepositoryInventory {
                root: "/repo".into(),
                workspace: "/repo".into(),
                enclosing_root: None,
                worktrees: vec![ObservedWorktree {
                    path: "/repo/.usagi/sessions/x".into(),
                    branch: Some("usagi/x".into()),
                    dirty: false,
                }],
                branches: vec![ObservedBranch {
                    name: "usagi/x".into(),
                    merged: true,
                }],
            }],
            ..CleanInventory::default()
        };
        assert_eq!(plan(&inventory), [] as [CleanCandidate; 0]);
    }

    #[test]
    fn ignores_branch_mismatches_and_marks_unmerged_unchecked_branches_force_only() {
        let inventory = CleanInventory {
            claims: Vec::new(),
            processes: Vec::new(),
            daemon_data: vec![DaemonWorkspaceData {
                root: "/repo".into(),
                dir: "/data/repo".into(),
                root_exists: true,
                sessions: Some(BTreeSet::new()),
                unreadable: false,
            }],
            repositories: vec![RepositoryInventory {
                root: "/repo".into(),
                workspace: "/repo".into(),
                enclosing_root: None,
                worktrees: vec![ObservedWorktree {
                    path: "/repo/.usagi/sessions/x".into(),
                    branch: Some("feature/x".into()),
                    dirty: false,
                }],
                branches: vec![ObservedBranch {
                    name: "usagi/y".into(),
                    merged: false,
                }],
            }],
            ..CleanInventory::default()
        };
        assert_eq!(
            plan(&inventory),
            vec![CleanCandidate::Branch {
                root: "/repo".into(),
                workspace: "/repo".into(),
                name: "usagi/y".into(),
                requires_force: true
            }]
        );
    }

    #[test]
    fn preserves_branches_checked_out_outside_removable_worktrees() {
        let mut inventory = CleanInventory {
            daemon_data: vec![DaemonWorkspaceData {
                root: "/repo".into(),
                dir: "/data".into(),
                root_exists: true,
                sessions: Some(BTreeSet::from(["active".into()])),
                unreadable: false,
            }],
            repositories: vec![RepositoryInventory {
                root: "/repo".into(),
                workspace: "/repo".into(),
                enclosing_root: None,
                worktrees: vec![ObservedWorktree {
                    path: "/parent/.usagi/sessions/remove/submodule".into(),
                    branch: Some("usagi/remove".into()),
                    dirty: false,
                }],
                branches: vec![ObservedBranch {
                    name: "usagi/remove".into(),
                    merged: true,
                }],
            }],
            ..CleanInventory::default()
        };
        assert_eq!(plan(&inventory), [] as [CleanCandidate; 0]);
        inventory.repositories[0].worktrees[0].path = "/repo/.usagi/sessions/active".into();
        assert!(
            plan(&inventory).is_empty(),
            "active checkout with a different branch name is protected"
        );
        inventory.repositories[0].worktrees[0].path = "/repo/.usagi/sessions/remove".into();
        inventory.repositories[0].worktrees[0].dirty = true;
        let candidates = plan(&inventory);
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(CleanCandidate::requires_force));
        let worktree = CleanTarget::Worktree {
            path: "/repo/.usagi/sessions/remove".into(),
        };
        let branch = CleanTarget::Branch {
            name: "usagi/remove".into(),
            repository: None,
        };
        assert!(worktree.matches(&candidates[0]));
        assert!(!worktree.matches(&candidates[1]));
        assert!(branch.matches(&candidates[1]));
        assert!(!branch.matches(&candidates[0]));
    }

    #[test]
    fn sorts_repositories_and_accepts_detached_managed_worktrees() {
        let inventory = CleanInventory {
            claims: Vec::new(),
            processes: Vec::new(),
            daemon_data: vec![
                DaemonWorkspaceData {
                    root: "/b".into(),
                    dir: "/data/b".into(),
                    root_exists: true,
                    sessions: Some(BTreeSet::new()),
                    unreadable: false,
                },
                DaemonWorkspaceData {
                    root: "/a".into(),
                    dir: "/data/a".into(),
                    root_exists: true,
                    sessions: Some(BTreeSet::new()),
                    unreadable: false,
                },
            ],
            repositories: vec![
                RepositoryInventory {
                    root: "/b".into(),
                    workspace: "/b".into(),
                    enclosing_root: None,
                    worktrees: vec![ObservedWorktree {
                        path: "/b/.usagi/sessions/detached".into(),
                        branch: None,
                        dirty: true,
                    }],
                    branches: Vec::new(),
                },
                RepositoryInventory {
                    root: "/a".into(),
                    workspace: "/a".into(),
                    enclosing_root: None,
                    worktrees: Vec::new(),
                    branches: Vec::new(),
                },
            ],
            ..CleanInventory::default()
        };

        assert_eq!(
            plan(&inventory),
            vec![CleanCandidate::Worktree {
                root: "/b".into(),
                workspace: "/b".into(),
                path: "/b/.usagi/sessions/detached".into(),
                requires_force: true,
            }]
        );
    }

    #[test]
    fn candidate_force_flag_matches_only_destructive_git_cases() {
        assert!(!CleanCandidate::Workspace { path: "/x".into() }.requires_force());
        assert!(
            !CleanCandidate::Data {
                root: "/x".into(),
                dir: "/d".into()
            }
            .requires_force()
        );
        assert!(
            CleanCandidate::Worktree {
                root: "/x".into(),
                workspace: "/x".into(),
                path: "/w".into(),
                requires_force: true
            }
            .requires_force()
        );
        assert!(
            CleanCandidate::Branch {
                root: "/x".into(),
                workspace: "/x".into(),
                name: "usagi/x".into(),
                requires_force: true
            }
            .requires_force()
        );
    }

    /// A mirror workspace is not a repository; its sessions live in the
    /// repositories it contains. Each of those is judged against the one
    /// lifecycle document of the workspace, and a session's checkout of the
    /// repository at `<relative>` is the one at `sessions/<name>/<relative>`.
    fn mirror_inventory() -> CleanInventory {
        let worktree = |path: &str, branch: &str, dirty| ObservedWorktree {
            path: path.into(),
            branch: Some(branch.into()),
            dirty,
        };
        let branch = |name: &str, merged| ObservedBranch {
            name: name.into(),
            merged,
        };
        CleanInventory {
            daemon_data: vec![DaemonWorkspaceData {
                root: "/ws".into(),
                dir: "/data/ws".into(),
                root_exists: true,
                sessions: Some(set(&["live"])),
                unreadable: false,
            }],
            repositories: vec![
                RepositoryInventory {
                    root: "/ws/group/beta".into(),
                    workspace: "/ws".into(),
                    enclosing_root: None,
                    worktrees: vec![
                        worktree("/ws/.usagi/sessions/live/group/beta", "usagi/live", false),
                        worktree("/ws/.usagi/sessions/stale/group/beta", "usagi/stale", false),
                        // The same session name under another repository's
                        // relative path is not this repository's checkout.
                        worktree("/ws/.usagi/sessions/moved/alpha", "usagi/moved", false),
                    ],
                    branches: vec![
                        branch("usagi/leaked", false),
                        branch("usagi/live", true),
                        branch("usagi/moved", true),
                        branch("usagi/stale", true),
                    ],
                },
                RepositoryInventory {
                    root: "/ws/alpha".into(),
                    workspace: "/ws".into(),
                    enclosing_root: None,
                    worktrees: Vec::new(),
                    branches: vec![branch("usagi/leaked", true), branch("usagi/live", true)],
                },
            ],
            ..CleanInventory::default()
        }
    }

    #[test]
    fn nested_repositories_are_planned_against_their_workspace_lifecycle() {
        let candidates = plan(&mirror_inventory());
        assert_eq!(
            candidates,
            vec![
                CleanCandidate::Branch {
                    root: "/ws/alpha".into(),
                    workspace: "/ws".into(),
                    name: "usagi/leaked".into(),
                    requires_force: false,
                },
                CleanCandidate::Worktree {
                    root: "/ws/group/beta".into(),
                    workspace: "/ws".into(),
                    path: "/ws/.usagi/sessions/stale/group/beta".into(),
                    requires_force: false,
                },
                CleanCandidate::Branch {
                    root: "/ws/group/beta".into(),
                    workspace: "/ws".into(),
                    name: "usagi/leaked".into(),
                    requires_force: true,
                },
                CleanCandidate::Branch {
                    root: "/ws/group/beta".into(),
                    workspace: "/ws".into(),
                    name: "usagi/stale".into(),
                    requires_force: false,
                },
            ]
        );
        assert_eq!(
            candidates
                .iter()
                .map(CleanCandidate::session_name)
                .collect::<Vec<_>>(),
            [Some("leaked"), Some("stale"), Some("leaked"), Some("stale")]
        );
        assert!(candidates.iter().all(|item| !item.removes_session_tree()));
    }

    /// A mirror workspace and a workspace opened on one of its repositories
    /// keep their session branches in the same repository. Neither may reclaim
    /// a branch the other still registers, in either direction.
    #[test]
    fn a_branch_registered_by_another_workspace_of_the_repository_is_not_an_orphan() {
        let mut inventory = mirror_inventory();
        inventory.daemon_data.extend([
            DaemonWorkspaceData {
                root: "/ws/alpha".into(),
                dir: "/data/alpha".into(),
                root_exists: true,
                sessions: Some(set(&["leaked", "own"])),
                unreadable: false,
            },
            // Unrelated to either repository: it does not contain them.
            DaemonWorkspaceData {
                root: "/ws/group/other".into(),
                dir: "/data/other".into(),
                root_exists: true,
                sessions: Some(set(&["stale"])),
                unreadable: false,
            },
        ]);
        inventory.repositories.push(RepositoryInventory {
            root: "/ws/alpha".into(),
            workspace: "/ws/alpha".into(),
            enclosing_root: None,
            worktrees: Vec::new(),
            branches: vec![
                ObservedBranch {
                    name: "usagi/gone".into(),
                    merged: true,
                },
                ObservedBranch {
                    name: "usagi/live".into(),
                    merged: true,
                },
            ],
        });
        let branches = plan(&inventory)
            .into_iter()
            .filter_map(|candidate| match candidate {
                CleanCandidate::Branch {
                    root,
                    workspace,
                    name,
                    ..
                } => Some((root, workspace, name)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            branches,
            [
                // `usagi/leaked` in alpha belongs to a session of `/ws/alpha`,
                // and `usagi/live` to a session of the mirror workspace.
                ("/ws/alpha".into(), "/ws/alpha".into(), "usagi/gone".into()),
                ("/ws/group/beta".into(), "/ws".into(), "usagi/leaked".into()),
                ("/ws/group/beta".into(), "/ws".into(), "usagi/stale".into()),
            ] as [(PathBuf, PathBuf, String); 3]
        );
    }

    /// A workspace that reaches the repository but cannot say which sessions it
    /// registers may own any of the repository's branches, so none of them is
    /// planned. Worktrees are judged by their own workspace alone and stay
    /// candidates, and a repository the unreadable workspace does not reach is
    /// planned as before.
    #[test]
    fn an_unreadable_lifecycle_that_reaches_the_repository_withholds_its_branches() {
        let mut inventory = mirror_inventory();
        let unknown = |root: &str, dir: &str| DaemonWorkspaceData {
            root: root.into(),
            dir: dir.into(),
            root_exists: true,
            sessions: None,
            unreadable: true,
        };
        inventory.daemon_data.extend([
            unknown("/ws/group/beta", "/data/beta"),
            // The later of two unreadable workspaces is not the one reported.
            unknown("/ws/group/beta/sub", "/data/beta-sub"),
            // A relative root reaches nothing, and neither does an empty one,
            // which every path would otherwise start with.
            unknown("ws", "/data/relative"),
            unknown("", "/data/empty"),
            // A document that does not exist registers no session at all.
            DaemonWorkspaceData {
                unreadable: false,
                ..unknown("/ws/alpha/absent", "/data/absent")
            },
            // A workspace that is gone has no session tree for a session to
            // live in, whatever its document would have said.
            DaemonWorkspaceData {
                root_exists: false,
                ..unknown("/ws/alpha/gone", "/data/gone")
            },
        ]);
        for session in ["leaked", "anything"] {
            assert!(!claimed_elsewhere(
                &inventory.daemon_data,
                Path::new("/ws"),
                Path::new("/ws/alpha"),
                session
            ));
            assert!(claimed_elsewhere(
                &inventory.daemon_data,
                Path::new("/ws"),
                Path::new("/ws/group/beta"),
                session
            ));
        }
        let plan = plan_with_withheld(&inventory);
        assert_eq!(plan.candidates, super::plan(&inventory));
        assert_eq!(
            plan.candidates,
            [
                CleanCandidate::Branch {
                    root: "/ws/alpha".into(),
                    workspace: "/ws".into(),
                    name: "usagi/leaked".into(),
                    requires_force: false,
                },
                CleanCandidate::Worktree {
                    root: "/ws/group/beta".into(),
                    workspace: "/ws".into(),
                    path: "/ws/.usagi/sessions/stale/group/beta".into(),
                    requires_force: false,
                },
            ]
        );
        assert_eq!(
            plan.withheld,
            ["usagi/leaked", "usagi/stale"].map(|name| WithheldBranch {
                root: "/ws/group/beta".into(),
                name: name.into(),
                unreadable: "/ws/group/beta".into(),
                state_dir: "/data/beta".into(),
            })
        );
        // `usagi/live` is registered and `usagi/moved` is checked out by a
        // worktree that stays: neither was a candidate, so neither is reported.
    }

    /// A workspace root inside a repository, with no repository of its own,
    /// makes Git answer for the enclosing one: its sessions keep their branches
    /// there, so the workspace opened on that repository must not reclaim them.
    #[test]
    fn a_workspace_inside_the_repository_protects_its_session_branches() {
        let repository = RepositoryInventory {
            root: "/repo".into(),
            workspace: "/repo".into(),
            enclosing_root: None,
            worktrees: Vec::new(),
            branches: ["usagi/gone", "usagi/nested"]
                .map(|name| ObservedBranch {
                    name: name.into(),
                    merged: true,
                })
                .into(),
        };
        let data = |root: &str, sessions: Option<&[&str]>| DaemonWorkspaceData {
            root: root.into(),
            dir: PathBuf::new(),
            root_exists: true,
            sessions: sessions.map(set),
            unreadable: false,
        };
        let mut inventory = CleanInventory {
            daemon_data: vec![
                data("/repo", Some(&["live"])),
                data("/repo/sub", Some(&["nested"])),
                // A sibling path is not inside the repository.
                data("/repo-2", Some(&["gone"])),
            ],
            repositories: vec![repository],
            ..CleanInventory::default()
        };
        let names = |inventory: &CleanInventory| {
            plan_with_withheld(inventory)
                .candidates
                .iter()
                .filter_map(CleanCandidate::session_name)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&inventory), ["gone"]);

        let claimed = |inventory: &CleanInventory, session| {
            claimed_elsewhere(
                &inventory.daemon_data,
                Path::new("/repo"),
                Path::new("/repo"),
                session,
            )
        };
        // The repository's own workspace and a sibling path claim nothing.
        assert!(claimed(&inventory, "nested"));
        assert!(!claimed(&inventory, "gone") && !claimed(&inventory, "live"));

        // A missing document registers nothing: the branches stay candidates.
        inventory.daemon_data[1].sessions = None;
        assert_eq!(names(&inventory), ["gone", "nested"]);
        assert!(!claimed(&inventory, "nested"));

        inventory.daemon_data[1].unreadable = true;
        inventory.daemon_data[1].dir = "/data/sub".into();
        let plan = plan_with_withheld(&inventory);
        assert_eq!(plan.candidates, [] as [CleanCandidate; 0]);
        assert_eq!(plan.withheld.len(), 2);
        assert_eq!(plan.withheld[0].unreadable, Path::new("/repo/sub"));
        assert!(claimed(&inventory, "gone"));
        assert_eq!(
            describe_withheld(&plan.withheld),
            [
                "orphan cleanup keeps 2 usagi/* branch(es) in /repo (usagi/gone, usagi/nested): \
                 workspace /repo/sub shares the repository and its lifecycle document in \
                 /data/sub could not be read; repair that document, or remove the directory \
                 if the workspace is no longer used"
            ]
        );
        assert_eq!(describe_withheld(&[]), [] as [String; 0]);
    }

    /// A periodic pass reports a condition when it appears or changes, not on
    /// every pass that still sees it.
    #[test]
    fn an_unchanged_report_is_made_once_per_workspace() {
        let mut reported = ReportedOnce::new();
        let lines = |text: &str| vec![text.to_owned()];
        let none = Vec::<String>::new();
        assert_eq!(reported.changed(Path::new("/ws"), none.clone()), none);
        assert_eq!(reported.changed(Path::new("/ws"), lines("a")), lines("a"));
        assert_eq!(reported.changed(Path::new("/ws"), lines("a")), none);
        // Another workspace has its own memory.
        assert_eq!(
            reported.changed(Path::new("/other"), lines("a")),
            lines("a")
        );
        assert_eq!(reported.changed(Path::new("/ws"), lines("b")), lines("b"));
        // Cleared, then back: reported again.
        assert_eq!(reported.changed(Path::new("/ws"), none.clone()), none);
        assert_eq!(reported.changed(Path::new("/ws"), lines("b")), lines("b"));
        assert!(format!("{:?}", ReportedOnce::default()).contains("ReportedOnce"));
    }

    /// The branch name alone selects every repository that holds it; the
    /// repository narrows it to one, and a worktree is selected by its path.
    #[test]
    fn a_nested_branch_is_selected_together_with_its_repository() {
        let candidates = plan(&mirror_inventory());
        let by_name = CleanTarget::Branch {
            name: "usagi/leaked".into(),
            repository: None,
        };
        assert!(by_name.matches(&candidates[0]) && by_name.matches(&candidates[2]));
        let targets = candidates
            .iter()
            .map(|candidate| candidate.target().unwrap())
            .collect::<Vec<_>>();
        for (index, target) in targets.iter().enumerate() {
            assert_eq!(
                candidates
                    .iter()
                    .map(|candidate| target.matches(candidate))
                    .collect::<Vec<_>>(),
                (0..candidates.len())
                    .map(|other| other == index)
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            serde_json::to_value(&targets[0]).unwrap(),
            serde_json::json!({
                "kind": "branch",
                "name": "usagi/leaked",
                "repository": "/ws/alpha",
            })
        );
    }

    /// An ordinary workspace keeps the wire selector and the artifact handling
    /// it always had: the branch is named without a repository, and the
    /// worktree is the session tree.
    #[test]
    fn a_single_repository_workspace_keeps_its_selectors_and_session_tree() {
        let worktree = CleanCandidate::Worktree {
            root: "/repo".into(),
            workspace: "/repo".into(),
            path: "/repo/.usagi/sessions/x".into(),
            requires_force: false,
        };
        let branch = CleanCandidate::Branch {
            root: "/repo".into(),
            workspace: "/repo".into(),
            name: "usagi/x".into(),
            requires_force: false,
        };
        let workspace = CleanCandidate::Workspace { path: "/x".into() };
        assert!(worktree.removes_session_tree());
        assert!(!branch.removes_session_tree());
        assert_eq!(worktree.session_name(), Some("x"));
        assert_eq!(branch.session_name(), Some("x"));
        assert_eq!(workspace.session_name(), None);
        assert_eq!(workspace.target(), None);
        assert_eq!(
            serde_json::to_value(branch.target().unwrap()).unwrap(),
            serde_json::json!({"kind": "branch", "name": "usagi/x"})
        );
        assert_eq!(
            serde_json::from_value::<CleanTarget>(
                serde_json::json!({"kind": "branch", "name": "usagi/x"})
            )
            .unwrap(),
            branch.target().unwrap()
        );
    }

    #[test]
    fn only_a_checkout_at_the_mirrored_location_names_a_session() {
        let name = |repository: &str, path: &'static str| {
            managed_session_name(Path::new("/ws"), Path::new(repository), Path::new(path))
        };
        assert_eq!(name("/ws", "/ws/.usagi/sessions/x"), Some("x"));
        assert_eq!(name("/ws/a/b", "/ws/.usagi/sessions/x/a/b"), Some("x"));
        assert_eq!(name("/ws/a/b", "/ws/.usagi/sessions/x/a"), None);
        assert_eq!(name("/ws/a", "/ws/.usagi/sessions/x"), None);
        assert_eq!(name("/ws", "/ws/.usagi/sessions/x/a"), None);
        assert_eq!(name("/ws", "/ws/.usagi/sessions"), None);
        assert_eq!(name("/ws", "/ws/.usagi/sessions/../x"), None);
        assert_eq!(name("/ws", "/elsewhere/x"), None);
        assert_eq!(name("/other/repo", "/ws/.usagi/sessions/x"), None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let invalid =
                Path::new("/ws/.usagi/sessions").join(std::ffi::OsStr::from_bytes(&[0xff]));
            assert_eq!(
                managed_session_name(Path::new("/ws"), Path::new("/ws"), &invalid),
                None
            );
        }
    }

    fn workspace_data(
        root: &str,
        sessions: Option<&[&str]>,
        unreadable: bool,
    ) -> DaemonWorkspaceData {
        DaemonWorkspaceData {
            root: root.into(),
            dir: format!("/data{root}").into(),
            root_exists: true,
            sessions: sessions.map(set),
            unreadable,
        }
    }

    fn shared_alpha_repositories() -> (RepositoryInventory, RepositoryInventory) {
        let ws_repo = RepositoryInventory {
            root: "/ws/alpha".into(),
            workspace: "/ws".into(),
            enclosing_root: None,
            worktrees: vec![ObservedWorktree {
                path: "/ws/.usagi/sessions/stale/alpha".into(),
                branch: Some("usagi/stale".into()),
                dirty: false,
            }],
            branches: vec![
                ObservedBranch {
                    name: "usagi/stale".into(),
                    merged: true,
                },
                ObservedBranch {
                    name: "usagi/orphan".into(),
                    merged: true,
                },
            ],
        };
        let alpha_repo = RepositoryInventory {
            root: "/ws/alpha".into(),
            workspace: "/ws/alpha".into(),
            enclosing_root: None,
            worktrees: vec![ObservedWorktree {
                // `/ws/alpha` did not inspect `/ws`'s managed worktree and
                // conservatively marked it dirty.
                path: "/ws/.usagi/sessions/stale/alpha".into(),
                branch: Some("usagi/stale".into()),
                dirty: true,
            }],
            branches: vec![
                ObservedBranch {
                    name: "usagi/stale".into(),
                    merged: true,
                },
                ObservedBranch {
                    name: "usagi/orphan".into(),
                    merged: false,
                },
            ],
        };
        (ws_repo, alpha_repo)
    }

    #[test]
    fn shared_repository_deduplicates_branches_is_order_independent_and_propagates_unproven() {
        let (ws_repo, alpha_repo) = shared_alpha_repositories();

        // Regardless of input order, worktrees are planned first and shared
        // branches appear once with conservative mergedness and no false dirty
        // taint from the non-owning workspace's uninspected observation.
        let forward = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/ws", Some(&["live"]), false),
                workspace_data("/ws/alpha", Some(&["own"]), false),
            ],
            repositories: vec![ws_repo.clone(), alpha_repo.clone()],
            ..CleanInventory::default()
        });
        let reversed = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/ws", Some(&["live"]), false),
                workspace_data("/ws/alpha", Some(&["own"]), false),
            ],
            repositories: vec![alpha_repo.clone(), ws_repo.clone()],
            ..CleanInventory::default()
        });
        assert_eq!(forward, reversed);
        assert_eq!(
            forward.candidates,
            vec![
                CleanCandidate::Worktree {
                    root: "/ws/alpha".into(),
                    workspace: "/ws".into(),
                    path: "/ws/.usagi/sessions/stale/alpha".into(),
                    requires_force: false,
                },
                CleanCandidate::Branch {
                    root: "/ws/alpha".into(),
                    workspace: "/ws/alpha".into(),
                    name: "usagi/orphan".into(),
                    requires_force: true,
                },
                CleanCandidate::Branch {
                    root: "/ws/alpha".into(),
                    workspace: "/ws/alpha".into(),
                    name: "usagi/stale".into(),
                    requires_force: false,
                },
            ]
        );

        // An empty session list on `/ws` makes shared branches require force
        // even though `/ws/alpha` has a non-empty session list.
        let unproven = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/ws", Some(&[]), false),
                workspace_data("/ws/alpha", Some(&["own"]), false),
            ],
            repositories: vec![ws_repo.clone(), alpha_repo.clone()],
            ..CleanInventory::default()
        });
        assert!(
            unproven
                .candidates
                .iter()
                .all(CleanCandidate::requires_force)
        );

        // An unreadable workspace reaching the shared repo withholds each
        // shared branch once, not once per observing workspace.
        let withheld = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/ws", Some(&["live"]), false),
                workspace_data("/ws/alpha", Some(&["own"]), false),
                workspace_data("/ws/alpha/sub", None, true),
            ],
            repositories: vec![ws_repo, alpha_repo],
            ..CleanInventory::default()
        });
        assert_eq!(
            withheld.withheld,
            ["usagi/orphan", "usagi/stale"].map(|name| WithheldBranch {
                root: "/ws/alpha".into(),
                name: name.into(),
                unreadable: "/ws/alpha/sub".into(),
                state_dir: "/data/ws/alpha/sub".into(),
            })
        );
    }

    #[test]
    fn enclosed_sibling_workspaces_share_branch_protection_and_deduplication() {
        let branches = vec![
            ObservedBranch {
                name: "usagi/front".into(),
                merged: true,
            },
            ObservedBranch {
                name: "usagi/back".into(),
                merged: true,
            },
            ObservedBranch {
                name: "usagi/stale".into(),
                merged: true,
            },
        ];
        let frontend = RepositoryInventory {
            root: "/monorepo/frontend".into(),
            workspace: "/monorepo/frontend".into(),
            enclosing_root: Some("/monorepo".into()),
            worktrees: vec![ObservedWorktree {
                path: "/monorepo/backend/.usagi/sessions/stale".into(),
                branch: Some("usagi/stale".into()),
                dirty: true,
            }],
            branches: branches.clone(),
        };
        let backend = RepositoryInventory {
            root: "/monorepo/backend".into(),
            workspace: "/monorepo/backend".into(),
            enclosing_root: Some("/monorepo".into()),
            worktrees: vec![ObservedWorktree {
                path: "/monorepo/backend/.usagi/sessions/stale".into(),
                branch: Some("usagi/stale".into()),
                dirty: false,
            }],
            branches,
        };

        // Both siblings protect each other's branches, deduplicate the orphan,
        // and recognize backend's removable worktree across the shared group.
        let planned = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/monorepo/frontend", Some(&["front"]), false),
                workspace_data("/monorepo/backend", Some(&["back"]), false),
            ],
            repositories: vec![frontend.clone(), backend.clone()],
            ..CleanInventory::default()
        });
        assert_eq!(
            planned.candidates,
            vec![
                CleanCandidate::Worktree {
                    root: "/monorepo/backend".into(),
                    workspace: "/monorepo/backend".into(),
                    path: "/monorepo/backend/.usagi/sessions/stale".into(),
                    requires_force: false,
                },
                CleanCandidate::Branch {
                    root: "/monorepo/backend".into(),
                    workspace: "/monorepo/backend".into(),
                    name: "usagi/stale".into(),
                    requires_force: false,
                },
            ]
        );

        // When one sibling's lifecycle is unreadable, branches in `/monorepo`
        // are withheld rather than deleted.
        let withheld = plan_with_withheld(&CleanInventory {
            daemon_data: vec![
                workspace_data("/monorepo/frontend", Some(&["front"]), false),
                workspace_data("/monorepo/backend", None, true),
            ],
            repositories: vec![RepositoryInventory {
                worktrees: Vec::new(),
                ..frontend
            }],
            ..CleanInventory::default()
        });
        assert_eq!(withheld.candidates, [] as [CleanCandidate; 0]);
        assert_eq!(
            withheld.withheld,
            ["usagi/back", "usagi/stale"].map(|name| WithheldBranch {
                root: "/monorepo".into(),
                name: name.into(),
                unreadable: "/monorepo/backend".into(),
                state_dir: "/data/monorepo/backend".into(),
            })
        );
    }
}
