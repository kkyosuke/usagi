//! Workspace operations shared by the CLI and TUI entry paths.
//!
//! [`open`] resolves a path against the global workspace registry. It reuses and
//! touches an existing entry, or registers a new one under a collision-free
//! display name. The registry lock covers the whole read-modify-write so two
//! processes cannot allocate the same name or overwrite each other's updates.
//! A newly seen non-UTF-8 path is returned as a transient workspace rather than
//! rejected: JSON cannot represent it losslessly, so it is deliberately omitted
//! from the registry (and therefore from [`recent`]).
//!
//! [`recent`] enriches every registered workspace with its session and
//! unique-pull-request counts and sorts the result most-recent-first. A
//! broken repository-local store degrades only that workspace's figures to zero;
//! corruption of the global registry itself is still reported to the caller.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::domain::pullrequest::PrLink;
use crate::domain::recent::{LastProjectSet, Recent, Unite, UniteOverview};
use crate::domain::workspace::{Workspace, WorkspaceOverview, validate_workspace_name};
use crate::usecase::ports::{WorkspaceRegistryTransaction, WorkspaceRepository};

/// Resolve `path` to a registered workspace, registering it when necessary, and
/// stamp its `updated_at` with `now`.
///
/// Path identity is exact [`Path`] equality. The path stays a path throughout
/// the operation (it is never converted to a UTF-8 string); only its final
/// component is converted lossily when deriving the human-facing display name.
/// An existing entry with the same path is reused even if its display name no
/// longer matches the directory name. A new entry uses the final component, or
/// `"workspace"` when none exists, with `-2`, `-3`, and so on appended when a
/// different path already owns that name.
///
/// The registry's JSON representation cannot encode a non-UTF-8 path. When a
/// newly seen `path` is not UTF-8, this returns a transient [`Workspace`] so the
/// caller can still open it, but does not add it to the registry. Consequently
/// that transient workspace does not appear in [`recent`].
///
/// The registry lock is held across load, resolution/touch, and save.
///
/// # Errors
///
/// Returns an error when the registry lock cannot be acquired or the registry
/// cannot be read or written.
pub fn open(
    storage: &impl WorkspaceRepository,
    path: &Path,
    now: DateTime<Utc>,
) -> Result<Workspace> {
    register_resolved(storage, path, None, now)
}

/// Register `path` under an explicit display `name`, stamping `updated_at` with
/// `now`.
///
/// This is the New-project entry point: the caller has just cloned or picked a
/// directory and knows the name the user chose. It behaves like [`open`] but
/// seeds the registry entry's display name from `name` (trimmed) instead of the
/// directory's final component, still appending `-2`, `-3`, and so on when a
/// different path already owns that name. A blank `name` falls back to the
/// directory-derived name. An existing entry for the same path is reused and
/// touched without renaming, exactly as [`open`] does.
///
/// The registry lock is held across load, resolution, and save.
///
/// # Errors
///
/// Returns an error when the registry lock cannot be acquired or the registry
/// cannot be read or written.
pub fn register(
    storage: &impl WorkspaceRepository,
    path: &Path,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Workspace> {
    let name = name.trim();
    let name = (!name.is_empty()).then_some(name);
    register_resolved(storage, path, name, now)
}

fn register_resolved(
    storage: &impl WorkspaceRepository,
    path: &Path,
    name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Workspace> {
    storage.transact(|transaction| {
        let mut workspaces = transaction.load_workspaces()?;
        let (workspace, persist) = resolve_or_register(&mut workspaces, path, name, now)?;
        if persist {
            transaction.save_workspaces(&workspaces)?;
        }
        Ok(workspace)
    })
}

/// Forget selected registrations and all their saved deck memberships.
///
/// Selection, eligibility checks and cleanup run under the registry lock. A
/// caller passing `None` considers every registration. Read all history before
/// any destructive step and write the registry last, so any failure leaves
/// the registrations available for retry. Purging must therefore be idempotent
/// and must not reacquire the registry lock.
///
/// # Errors
///
/// Returns classification, cleanup or registry persistence failures.
pub fn forget_with(
    storage: &impl WorkspaceRepository,
    paths: Option<&[PathBuf]>,
    mut eligible: impl FnMut(&Path) -> Result<bool>,
    purge: impl FnMut(&Workspace) -> Result<()>,
) -> Result<Vec<PathBuf>> {
    if paths.is_some_and(<[PathBuf]>::is_empty) {
        return Ok(Vec::new());
    }
    storage.transact(|tx| {
        let mut registered = tx.load_workspaces()?;
        let mut targets = Vec::new();
        let mut selected = HashSet::new();
        for workspace in &registered {
            if paths.is_none_or(|paths| paths.contains(&workspace.path))
                && eligible(&workspace.path)?
            {
                anyhow::ensure!(
                    selected.insert(&workspace.path),
                    "Ambiguous project registration."
                );
                targets.push(workspace);
            }
        }
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let removed = targets.iter().map(|w| w.path.clone()).collect::<Vec<_>>();
        forget_history_with(tx, &removed, || targets.into_iter().try_for_each(purge))?;
        registered.retain(|w| !removed.contains(&w.path));
        tx.save_workspaces(&registered)?;
        Ok(removed)
    })
}

/// Forget a project with daemon state but no registration, under the registry
/// lock. The caller must recheck ownership in `prepare` and pass the proof and
/// any writer locks to `finish`. Remove the final proof only in `finish`, so
/// history persistence failures remain retryable. Neither callback may acquire
/// the registry lock.
///
/// # Errors
///
/// Returns an error on a concurrent registration, cleanup or persistence failure.
pub fn forget_unregistered_with<T>(
    storage: &impl WorkspaceRepository,
    root: &Path,
    prepare: impl FnOnce() -> Result<T>,
    finish: impl FnOnce(T) -> Result<()>,
) -> Result<()> {
    storage.transact(|tx| {
        anyhow::ensure!(
            !tx.load_workspaces()?.iter().any(|entry| entry.path == root),
            "Project registration changed. Preview again before applying."
        );
        let pending = forget_history_with(tx, &[root.to_owned()], prepare)?;
        finish(pending)
    })
}

fn forget_history_with<T>(
    tx: &dyn WorkspaceRegistryTransaction,
    removed: &[PathBuf],
    purge: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let mut groups = tx.load_unites()?;
    let last = tx.last_projects()?;
    let pending = purge()?;
    if groups
        .iter()
        .any(|g| g.paths.iter().any(|p| removed.contains(p)))
    {
        retain_unite_members(&mut groups, |p| !removed.contains(p));
        tx.save_unites(&groups)?;
    }
    if let Some(mut last) = last
        && last.paths.iter().any(|p| removed.contains(p))
    {
        last.retain_paths(|p| !removed.iter().any(|removed| removed == p));
        tx.replace_last_projects((!last.paths.is_empty()).then_some(&last))?;
    }
    Ok(pending)
}

/// Two distinct saved decks can become the same ordered deck after a member goes away.
fn retain_unite_members(groups: &mut Vec<Unite>, keep: impl Fn(&std::path::PathBuf) -> bool) {
    let mut seen = HashSet::new();
    groups.sort_by_key(|group| std::cmp::Reverse(group.updated_at));
    groups.retain_mut(|group| {
        group.paths.retain(&keep);
        !group.paths.is_empty() && seen.insert(group.paths.clone())
    });
}

/// Build recent-list entries for all registered workspaces, ordered by
/// `updated_at` descending.
///
/// Single-workspace entries come from the registry. Persisted Unite records are
/// joined to those overviews by path and keep their stored tab order. Missing
/// Unite members are skipped; a broken optional Unite store degrades to the
/// healthy single-workspace list. Missing or unreadable repository-local state
/// contributes zero counts without hiding healthy siblings.
///
/// # Errors
///
/// Returns an error when the global workspace registry cannot be read. Errors
/// confined to an individual registered workspace are degraded to zero counts.
pub fn recent(storage: &impl WorkspaceRepository) -> Result<Vec<Recent>> {
    Ok(recent_for_workspaces(storage, storage.load_workspaces()?))
}

/// Build the ordered single and Unite history from one caller-selected registry snapshot.
pub fn recent_for_workspaces(
    storage: &impl WorkspaceRepository,
    mut workspaces: Vec<Workspace>,
) -> Vec<Recent> {
    workspaces.sort_by_key(|workspace| std::cmp::Reverse(workspace.updated_at));
    let overviews = workspaces
        .into_iter()
        .map(|workspace| overview_for(storage, workspace))
        .collect::<Vec<_>>();
    let by_path = overviews
        .iter()
        .map(|overview| (&overview.workspace.path, overview))
        .collect::<HashMap<_, _>>();
    // Unite storage is optional: a damaged file still leaves single-workspace recents usable.
    let mut groups = storage.load_unites().unwrap_or_default();
    retain_unite_members(&mut groups, |path| by_path.contains_key(path));
    let unites = groups
        .into_iter()
        .map(|group| {
            let members = group
                .paths
                .iter()
                .map(|path| by_path[path].clone())
                .collect();
            Recent::Unite(UniteOverview::with_updated_at(members, group.updated_at))
        })
        .collect::<Vec<_>>();
    let mut recent = overviews
        .into_iter()
        .map(Recent::Workspace)
        .chain(unites)
        .collect::<Vec<_>>();
    recent.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at()));
    recent
}

/// Only the registrations seen by this deck can contribute to saved history.
/// A stale tab must not recreate a forgotten project after a replacement has
/// already claimed its path.
fn check_deck(
    registered: &[Workspace],
    paths: &[PathBuf],
    current: impl Fn(&Workspace) -> bool,
) -> Result<()> {
    anyhow::ensure!(
        paths
            .iter()
            .all(|path| registered.iter().any(|w| &w.path == path && current(w))),
        "Project registration changed. Close the old project tabs and reopen."
    );
    Ok(())
}

/// Save the active deck only while its original registrations still exist.
///
/// # Errors
/// Returns an error for invalid decks, stale members or storage failures.
pub fn record_last_projects(
    storage: &impl WorkspaceRepository,
    projects: &LastProjectSet,
    current: impl Fn(&Workspace) -> bool,
) -> Result<()> {
    storage.transact(|tx| {
        check_deck(&tx.load_workspaces()?, &projects.paths, current)?;
        tx.replace_last_projects(Some(projects))
    })
}

/// Touch one ordered project-tab set in user-data storage.
///
/// Duplicate paths inside the request are removed by first occurrence. A deck
/// with fewer than two distinct members is a normal single-workspace recent and
/// is not written to Unite storage.
///
/// # Errors
///
/// Returns an error for stale members or registry or Unite storage failures.
pub fn touch_unite(
    storage: &impl WorkspaceRepository,
    paths: &[PathBuf],
    now: DateTime<Utc>,
    current: impl Fn(&Workspace) -> bool,
) -> Result<()> {
    let mut seen = HashSet::new();
    let paths = paths
        .iter()
        .filter(|path| seen.insert(*path))
        .cloned()
        .collect::<Vec<_>>();
    if paths.len() < 2 {
        return Ok(());
    }
    storage.transact(|transaction| {
        let mut unites = transaction.load_unites()?;
        check_deck(&transaction.load_workspaces()?, &paths, current)?;
        if let Some(existing) = unites.iter_mut().find(|unite| unite.paths == paths) {
            existing.updated_at = now;
        } else {
            unites.push(Unite::new(paths, now));
        }
        transaction.save_unites(&unites)
    })
}

/// The kind of New-project operation being pre-validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewWorkspaceKind {
    /// Clone a repository into a fresh destination directory.
    Clone,
    /// Register an existing directory as a workspace.
    Existing,
}

/// The filesystem classification of a candidate workspace path.
///
/// The composition root probes the real filesystem and hands the result to
/// [`preflight_new_workspace`], keeping that decision pure and testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceProbe {
    /// Nothing exists at the path.
    Missing,
    /// A directory exists at the path.
    Directory,
    /// Something that is not a directory (a file, symlink target, …) exists.
    NonDirectory,
}

/// Why a New-project request cannot proceed to creation.
///
/// Each variant carries a short, user-facing, side-effect-free
/// [`message`](Self::message) safe to show in the New form's notice slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewWorkspaceError {
    /// A Clone destination already exists on disk.
    CloneDestinationExists,
    /// An Existing path does not exist.
    ExistingPathMissing,
    /// An Existing path exists but is not a directory.
    ExistingPathNotDirectory,
    /// The target directory is already a registered workspace.
    AlreadyRegistered,
}

impl NewWorkspaceError {
    /// A one-line, safe, actionable message for the New form's notice slot.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::CloneDestinationExists => {
                "a directory already exists at the clone destination; choose another location or name"
            }
            Self::ExistingPathMissing => "directory not found; enter a path that exists",
            Self::ExistingPathNotDirectory => "path is not a directory; choose a directory",
            Self::AlreadyRegistered => "this directory is already a registered workspace",
        }
    }
}

/// Whether `path` is already a registered workspace, using the same identity as
/// [`register`]: exact [`Path`] equality (no normalization). Callers trim their
/// input before building the path, so leading/trailing whitespace does not
/// defeat the match.
#[must_use]
pub fn is_registered(workspaces: &[Workspace], path: &Path) -> bool {
    workspaces.iter().any(|workspace| workspace.path == path)
}

/// Decide whether a New-project request may proceed to creation, without any
/// side effect.
///
/// The composition root supplies the filesystem `probe` of the target path and
/// whether the target is already `registered` (see [`is_registered`]). This
/// function performs no IO so it can be unit tested exhaustively; the caller
/// runs it *before* creating directories, cloning, or writing the registry, so
/// a rejection leaves the filesystem and registry untouched.
///
/// # Errors
///
/// Returns a [`NewWorkspaceError`] when the target is already registered, a
/// Clone destination already exists, or an Existing path is missing or not a
/// directory.
pub fn preflight_new_workspace(
    kind: NewWorkspaceKind,
    registered: bool,
    probe: WorkspaceProbe,
) -> Result<(), NewWorkspaceError> {
    if registered {
        return Err(NewWorkspaceError::AlreadyRegistered);
    }
    match kind {
        NewWorkspaceKind::Clone => match probe {
            WorkspaceProbe::Missing => Ok(()),
            WorkspaceProbe::Directory | WorkspaceProbe::NonDirectory => {
                Err(NewWorkspaceError::CloneDestinationExists)
            }
        },
        NewWorkspaceKind::Existing => match probe {
            WorkspaceProbe::Directory => Ok(()),
            WorkspaceProbe::Missing => Err(NewWorkspaceError::ExistingPathMissing),
            WorkspaceProbe::NonDirectory => Err(NewWorkspaceError::ExistingPathNotDirectory),
        },
    }
}

fn resolve_or_register(
    workspaces: &mut Vec<Workspace>,
    path: &Path,
    name_override: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Workspace, bool)> {
    if let Some(workspace) = workspaces
        .iter_mut()
        .find(|workspace| workspace.path == path)
    {
        workspace.updated_at = now;
        return Ok((workspace.clone(), true));
    }

    let base_name = name_override.map_or_else(
        || {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "workspace".to_string())
        },
        str::to_owned,
    );
    validate_workspace_name(&base_name)?;
    let name = available_name(workspaces, &base_name);
    let workspace = Workspace {
        name,
        path: path.to_path_buf(),
        created_at: now,
        updated_at: now,
    };
    let persist = path.to_str().is_some();
    if persist {
        workspaces.push(workspace.clone());
    }
    Ok((workspace, persist))
}

fn available_name(workspaces: &[Workspace], base: &str) -> String {
    let is_taken = |candidate: &str| {
        workspaces
            .iter()
            .any(|workspace| workspace.name == candidate)
    };
    if !is_taken(base) {
        return base.to_string();
    }

    let mut suffix = 2_u64;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !is_taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn overview_for(storage: &impl WorkspaceRepository, workspace: Workspace) -> WorkspaceOverview {
    let state = storage.workspace_state(&workspace.path).ok().flatten();
    let session_count = state.as_ref().map_or(0, |state| state.sessions.len());
    let pr_count = state.as_ref().map_or(0, |state| {
        state
            .sessions
            .iter()
            .flat_map(|session| &session.prs)
            .map(PrLink::pr_key)
            .collect::<HashSet<_>>()
            .len()
    });
    WorkspaceOverview::new(workspace, session_count, pr_count)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use chrono::{DateTime, TimeZone, Utc};

    use super::{
        NewWorkspaceError, NewWorkspaceKind, WorkspaceProbe, forget_unregistered_with, forget_with,
        is_registered, open, preflight_new_workspace, recent, record_last_projects, register,
        touch_unite,
    };
    use crate::domain::note::Scratchpad;
    use crate::domain::pullrequest::PrLink;
    use crate::domain::recent::{LastProjectSet, Recent, Unite};
    use crate::domain::session::{SessionOrigin, SessionRecord};
    use crate::domain::workspace::{Workspace, WorkspaceOverview};
    use crate::domain::workspace_state::WorkspaceState;
    use crate::infrastructure::paths::project_data_dir;
    use crate::infrastructure::store::state::WorkspaceStateStore;
    use crate::infrastructure::store::workspace::Storage;

    fn ts(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, day, 0, 0, 0).unwrap()
    }

    fn workspace(name: &str, path: impl Into<PathBuf>, updated_at: DateTime<Utc>) -> Workspace {
        Workspace {
            name: name.to_string(),
            path: path.into(),
            created_at: ts(1),
            updated_at,
        }
    }

    fn storage() -> (tempfile::TempDir, Storage) {
        let tmp = tempfile::tempdir().unwrap();
        let storage = Storage::new(tmp.path().join("home"));
        (tmp, storage)
    }

    fn session(name: &str, root: &Path, prs: Vec<PrLink>) -> SessionRecord {
        SessionRecord {
            name: name.to_string(),
            display_name: None,
            origin: SessionOrigin::Human,
            started_from: None,
            root: root.join(".usagi/sessions").join(name),
            created_at: ts(2),
            last_active: None,
            notes: Scratchpad::default(),
            prs,
        }
    }

    #[test]
    fn open_registers_a_new_path_with_injected_timestamps() {
        let (tmp, storage) = storage();
        let path = tmp.path().join("alpha");

        let opened = open(&storage, &path, ts(10)).unwrap();

        assert_eq!(opened.name, "alpha");
        assert_eq!(opened.path, path);
        assert_eq!(opened.created_at, ts(10));
        assert_eq!(opened.updated_at, ts(10));
        assert_eq!(storage.load_workspaces().unwrap(), vec![opened]);
    }

    #[test]
    fn register_seeds_the_entry_name_from_the_supplied_name() {
        let (tmp, storage) = storage();
        let path = tmp.path().join("checkout");

        let registered = register(&storage, &path, "My App", ts(10)).unwrap();

        // The display name comes from the supplied name, not the directory.
        assert_eq!(registered.name, "My App");
        assert_eq!(registered.path, path);
        assert_eq!(registered.updated_at, ts(10));
        assert_eq!(storage.load_workspaces().unwrap(), vec![registered]);
    }

    #[test]
    fn register_falls_back_to_the_directory_name_when_blank() {
        let (tmp, storage) = storage();
        let path = tmp.path().join("beta");

        let registered = register(&storage, &path, "   ", ts(10)).unwrap();

        assert_eq!(registered.name, "beta");
    }

    #[test]
    fn register_rejects_unsafe_explicit_and_derived_names() {
        let (tmp, storage) = storage();
        assert!(
            register(
                &storage,
                &tmp.path().join("checkout"),
                "spoof\u{202e}txt",
                ts(10),
            )
            .is_err()
        );
        assert!(open(&storage, &tmp.path().join("line\nbreak"), ts(10)).is_err());
        assert_eq!(storage.load_workspaces().unwrap(), [] as [Workspace; 0]);
    }

    #[test]
    fn register_resolves_a_name_collision_with_a_suffix() {
        let (tmp, storage) = storage();
        let existing = workspace("app", tmp.path().join("one"), ts(3));
        storage
            .save_workspaces(std::slice::from_ref(&existing))
            .unwrap();

        let registered = register(&storage, &tmp.path().join("two"), "app", ts(10)).unwrap();

        assert_eq!(registered.name, "app-2");
        assert_eq!(storage.load_workspaces().unwrap().len(), 2);
    }

    #[test]
    fn register_reuses_an_existing_path_without_renaming() {
        let (tmp, storage) = storage();
        let path = tmp.path().join("gamma");
        let existing = workspace("original", &path, ts(3));
        storage
            .save_workspaces(std::slice::from_ref(&existing))
            .unwrap();

        let registered = register(&storage, &path, "ignored", ts(10)).unwrap();

        // The existing entry is reused and touched; its name is not overwritten.
        assert_eq!(registered.name, "original");
        assert_eq!(registered.updated_at, ts(10));
        assert_eq!(storage.load_workspaces().unwrap().len(), 1);
    }

    #[test]
    fn open_reuses_the_same_path_and_touches_it_without_duplicating() {
        let (tmp, storage) = storage();
        let path = tmp.path().join("alpha");
        let registered = workspace("custom-label", &path, ts(3));
        storage
            .save_workspaces(std::slice::from_ref(&registered))
            .unwrap();

        let opened = open(&storage, &path, ts(11)).unwrap();

        assert_eq!(opened.name, "custom-label");
        assert_eq!(opened.created_at, registered.created_at);
        assert_eq!(opened.updated_at, ts(11));
        assert_eq!(storage.load_workspaces().unwrap(), vec![opened]);
    }

    #[test]
    fn open_avoids_names_owned_by_different_paths() {
        let (tmp, storage) = storage();
        let first = workspace("project", "/first/project", ts(3));
        let second = workspace("project-2", "/second/project", ts(4));
        storage.save_workspaces(&[first, second]).unwrap();
        let third_path = tmp.path().join("third/project");

        let opened = open(&storage, &third_path, ts(12)).unwrap();

        assert_eq!(opened.name, "project-3");
        assert_eq!(storage.load_workspaces().unwrap().len(), 3);
    }

    #[test]
    fn open_uses_a_fallback_name_when_the_path_has_no_final_component() {
        let (_tmp, storage) = storage();

        let opened = open(&storage, Path::new("/"), ts(12)).unwrap();

        assert_eq!(opened.name, "workspace");
        assert_eq!(opened.path, Path::new("/"));
    }

    #[test]
    fn open_reports_an_unreadable_registry() {
        let (tmp, storage) = storage();
        fs::create_dir_all(storage.dir()).unwrap();
        fs::write(storage.dir().join("workspaces.json"), "{ broken").unwrap();

        assert!(open(&storage, tmp.path(), ts(12)).is_err());
    }

    const ELIGIBLE: fn(&Path) -> anyhow::Result<bool> = |_| Ok(true);
    const NO_PURGE: fn(&Workspace) -> anyhow::Result<()> = |_| Ok(());
    const CURRENT: fn(&Workspace) -> bool = |_| true;

    #[test]
    fn incomplete_cleanup_retains_registrations_and_history_for_retry() {
        let (_tmp, storage) = storage();
        let alpha = workspace("alpha", "/alpha", ts(1));
        let beta = workspace("beta", "/beta", ts(2));
        let deck = LastProjectSet {
            paths: vec![alpha.path.clone(), beta.path.clone()],
            active: alpha.path.clone(),
        };
        let registered = [alpha, beta];
        storage.save_workspaces(&registered).unwrap();
        record_last_projects(&storage, &deck, CURRENT).unwrap();
        touch_unite(&storage, &deck.paths, ts(5), CURRENT).unwrap();

        let mut purged = Vec::new();
        let failed = forget_with(&storage, None, ELIGIBLE, |w| {
            purged.push(w.path.clone());
            anyhow::ensure!(w.name != "beta", "busy");
            Ok(())
        });
        assert_eq!(failed.unwrap_err().to_string(), "busy");
        assert_eq!(purged, deck.paths);
        assert_eq!(storage.load_workspaces().unwrap(), registered);
        assert_eq!(storage.load_last_projects().unwrap().as_ref(), Some(&deck));
        assert_eq!(storage.load_unites().unwrap()[0].paths, deck.paths);

        assert_eq!(
            forget_with(&storage, None, ELIGIBLE, NO_PURGE).unwrap(),
            deck.paths
        );
        assert_eq!(storage.load_workspaces().unwrap(), [] as [Workspace; 0]);
        assert_eq!(storage.load_unites().unwrap(), [] as [Unite; 0]);
        assert!(storage.load_last_projects().unwrap().is_none());
    }

    #[test]
    fn corrupt_history_aborts_before_project_data_is_purged() {
        let (_tmp, storage) = storage();
        let alpha = workspace("alpha", "/alpha", ts(1));
        storage
            .save_workspaces(std::slice::from_ref(&alpha))
            .unwrap();
        fs::write(storage.dir().join("unites.json"), "{ broken").unwrap();
        let purges = std::cell::Cell::new(0);
        let remove = || {
            forget_with(&storage, None, ELIGIBLE, |_| {
                purges.set(purges.get() + 1);
                Ok(())
            })
        };
        assert!(remove().is_err());
        assert_eq!(purges.get(), 0);
        assert_eq!(
            storage.load_workspaces().unwrap(),
            std::slice::from_ref(&alpha)
        );
        storage.save_unites(&[]).unwrap();
        storage
            .save_workspaces(&[alpha.clone(), alpha.clone()])
            .unwrap();
        assert!(remove().is_err());
        assert_eq!(purges.get(), 0);
        storage
            .save_workspaces(std::slice::from_ref(&alpha))
            .unwrap();
        assert_eq!(remove().unwrap(), [alpha.path]);
        assert_eq!(purges.get(), 1);
    }

    #[test]
    fn stale_history_writes_cannot_restore_a_forgotten_registration() {
        let (_tmp, storage) = storage();
        let alpha = open(&storage, Path::new("/alpha"), ts(1)).unwrap();
        let beta = open(&storage, Path::new("/beta"), ts(1)).unwrap();
        let deck = LastProjectSet {
            paths: vec![alpha.path.clone(), beta.path.clone()],
            active: alpha.path.clone(),
        };
        let current = |w: &Workspace| w.created_at == ts(1);
        let mut invalid = deck.clone();
        invalid.active = "/absent".into();
        assert!(record_last_projects(&storage, &invalid, current).is_err());
        assert_eq!(
            forget_with(&storage, None, |path| Ok(path == alpha.path), NO_PURGE).unwrap(),
            std::slice::from_ref(&alpha.path)
        );
        assert!(record_last_projects(&storage, &deck, current).is_err());
        assert!(touch_unite(&storage, &deck.paths, ts(2), current).is_err());
        open(&storage, &alpha.path, ts(3)).unwrap();
        assert!(record_last_projects(&storage, &deck, current).is_err());
        assert!(touch_unite(&storage, &deck.paths, ts(3), current).is_err());
        assert_eq!(storage.load_unites().unwrap(), [] as [Unite; 0]);
        assert!(storage.load_last_projects().unwrap().is_none());
    }

    #[test]
    fn forgetting_a_missing_project_prunes_stored_history_and_preserves_other_members() {
        let (_tmp, storage) = storage();
        let keep = workspace("keep", "/keep", ts(1));
        let gone = workspace("gone", "/gone", ts(2));
        let group = Unite::new(vec![gone.path.clone(), keep.path.clone()], ts(3));
        let last = LastProjectSet {
            paths: group.paths.clone(),
            active: gone.path.clone(),
        };
        storage
            .save_workspaces(&[keep.clone(), gone.clone()])
            .unwrap();
        storage
            .save_unites(&[group, Unite::new(vec![keep.path.clone()], ts(4))])
            .unwrap();
        let projected = super::recent_for_workspaces(&storage, vec![keep.clone()]);
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].updated_at(), Some(ts(4)));
        record_last_projects(&storage, &last, |_| true).unwrap();

        let selected = std::slice::from_ref(&gone.path);
        assert!(
            forget_with(
                &storage,
                Some(selected),
                |_| anyhow::bail!("permission denied"),
                NO_PURGE
            )
            .is_err()
        );
        assert_eq!(storage.load_last_projects().unwrap(), Some(last));
        assert_eq!(
            forget_with(&storage, Some(selected), ELIGIBLE, NO_PURGE).unwrap(),
            selected
        );
        let surviving = vec![keep.path.clone()];
        assert_eq!(
            storage.load_unites().unwrap(),
            vec![Unite::new(surviving.clone(), ts(4))]
        );
        assert_eq!(
            storage.load_last_projects().unwrap(),
            Some(LastProjectSet {
                paths: surviving,
                active: keep.path.clone()
            })
        );
        assert_eq!(storage.load_workspaces().unwrap(), vec![keep.clone()]);
        forget_with(&storage, None, ELIGIBLE, NO_PURGE).unwrap();
        assert_eq!(storage.load_last_projects().unwrap(), None);
        assert_eq!(storage.load_unites().unwrap(), Vec::<Unite>::new());
    }

    #[test]
    fn forgetting_an_unregistered_project_keeps_proof_until_history_is_saved() {
        use crate::infrastructure::persistence::json_file::{
            AtomicWriteStage, fail_next_atomic_write,
        };
        use crate::usecase::ports::WorkspaceRepository;
        use std::cell::Cell;

        let (_tmp, storage) = storage();
        let gone = PathBuf::from("/gone");
        let keep = workspace("keep", "/keep", ts(1));
        let last = LastProjectSet {
            paths: vec![gone.clone(), keep.path.clone()],
            active: gone.clone(),
        };
        storage
            .save_workspaces(std::slice::from_ref(&keep))
            .unwrap();
        storage
            .save_unites(&[Unite::new(last.paths.clone(), ts(2))])
            .unwrap();
        storage
            .transact(|tx| tx.replace_last_projects(Some(&last)))
            .unwrap();

        let prepared = Cell::new(0);
        let finished = Cell::new(false);
        let try_forget = || {
            forget_unregistered_with(
                &storage,
                &gone,
                || {
                    prepared.set(prepared.get() + 1);
                    Ok(&finished)
                },
                |proof| {
                    proof.set(true);
                    Ok(())
                },
            )
        };
        fail_next_atomic_write(
            &storage.dir().join("last-projects.json"),
            AtomicWriteStage::Rename,
        );
        assert!(try_forget().is_err());
        assert_eq!(prepared.get(), 1);
        assert!(!finished.get());
        assert_eq!(storage.load_last_projects().unwrap(), Some(last));
        let remaining = vec![keep.path.clone()];
        assert_eq!(
            storage.load_unites().unwrap(),
            vec![Unite::new(remaining.clone(), ts(2))]
        );

        try_forget().unwrap();
        assert!(finished.get());
        assert_eq!(
            storage.load_last_projects().unwrap(),
            Some(LastProjectSet {
                paths: remaining,
                active: keep.path.clone(),
            })
        );
        assert_eq!(storage.load_workspaces().unwrap(), vec![keep]);
        open(&storage, &gone, ts(3)).unwrap();
        assert!(try_forget().is_err());
        assert_eq!(prepared.get(), 2);
    }

    #[test]
    fn forgetting_a_project_outside_the_saved_deck_preserves_unrelated_history() {
        let (_tmp, storage) = storage();
        let gone = workspace("gone", "/gone", ts(2));
        let alpha = workspace("alpha", "/alpha", ts(1));
        let beta = workspace("beta", "/beta", ts(1));
        storage
            .save_workspaces(&[alpha.clone(), beta.clone(), gone.clone()])
            .unwrap();
        let group = Unite::new(vec!["/alpha".into(), "/beta".into()], ts(1));
        storage.save_unites(std::slice::from_ref(&group)).unwrap();
        let deck = LastProjectSet {
            paths: group.paths.clone(),
            active: "/beta".into(),
        };
        record_last_projects(&storage, &deck, |_| true).unwrap();

        let selected = Some(std::slice::from_ref(&gone.path));
        assert_eq!(
            forget_with(&storage, selected, ELIGIBLE, NO_PURGE).unwrap(),
            vec![gone.path.clone()]
        );
        assert_eq!(
            forget_with(&storage, selected, ELIGIBLE, NO_PURGE).unwrap(),
            Vec::<PathBuf>::new()
        );
        assert_eq!(storage.load_workspaces().unwrap(), vec![alpha, beta]);
        assert_eq!(storage.load_unites().unwrap(), vec![group]);
        assert_eq!(storage.load_last_projects().unwrap(), Some(deck));
    }

    #[test]
    fn remove_deletes_only_the_requested_registered_paths() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(dir.path());
        let alpha = workspace("alpha", "/tmp/alpha", ts(1));
        let beta = workspace("beta", "/tmp/beta", ts(2));
        storage
            .save_workspaces(&[alpha.clone(), beta.clone()])
            .unwrap();

        assert_eq!(
            forget_with(
                &storage,
                Some(std::slice::from_ref(&alpha.path)),
                ELIGIBLE,
                NO_PURGE
            )
            .unwrap(),
            vec![alpha.path]
        );
        assert_eq!(storage.load_workspaces().unwrap(), vec![beta]);
        assert_eq!(
            forget_with(
                &storage,
                Some(&[PathBuf::from("/tmp/unknown")]),
                ELIGIBLE,
                NO_PURGE
            )
            .unwrap(),
            [] as [PathBuf; 0]
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_keeps_a_new_non_utf8_path_transient_and_intact() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let (_tmp, storage) = storage();
        let path = PathBuf::from(OsString::from_vec(b"/tmp/project-\xff".to_vec()));

        let opened = open(&storage, &path, ts(12)).unwrap();

        assert_eq!(
            opened.path.as_os_str().as_bytes(),
            path.as_os_str().as_bytes()
        );
        assert_eq!(storage.load_workspaces().unwrap(), [] as [Workspace; 0]);
        assert_eq!(recent(&storage).unwrap(), [] as [Recent; 0]);
    }

    #[test]
    fn recent_is_empty_for_an_empty_registry() {
        let (_tmp, storage) = storage();
        assert_eq!(recent(&storage).unwrap(), [] as [Recent; 0]);
    }

    #[test]
    fn recent_sorts_and_counts_sessions_and_unique_prs() {
        let (tmp, storage) = storage();
        let alpha_root = tmp.path().join("alpha");
        let beta_root = tmp.path().join("beta");
        storage
            .save_workspaces(&[
                workspace("alpha", &alpha_root, ts(5)),
                workspace("beta", &beta_root, ts(9)),
            ])
            .unwrap();

        let shared = PrLink::new(7, "https://example.test/org/repo/pull/7");
        let shared_files = PrLink::new(7, "https://example.test/org/repo/pull/7/files");
        let other = PrLink::new(8, "https://example.test/org/repo/pull/8");
        WorkspaceStateStore::new(&beta_root)
            .save(&WorkspaceState {
                sessions: vec![
                    session("one", &beta_root, vec![shared, other]),
                    session("two", &beta_root, vec![shared_files]),
                ],
                session_notes: std::collections::BTreeMap::new(),
                session_display_names: std::collections::BTreeMap::new(),
                root_notes: Scratchpad::default(),
                updated_at: ts(9),
            })
            .unwrap();
        let items = recent(&storage).unwrap();

        assert_eq!(
            items,
            vec![
                Recent::Workspace(WorkspaceOverview::new(
                    workspace("beta", &beta_root, ts(9)),
                    2,
                    2,
                )),
                Recent::Workspace(WorkspaceOverview::new(
                    workspace("alpha", &alpha_root, ts(5)),
                    0,
                    0,
                )),
            ]
        );
    }

    #[test]
    fn unite_touch_deduplicates_exact_order_and_recent_joins_registered_members() {
        let (tmp, storage) = storage();
        let alpha = workspace("alpha", tmp.path().join("alpha"), ts(3));
        let beta = workspace("beta", tmp.path().join("beta"), ts(4));
        storage
            .save_workspaces(&[alpha.clone(), beta.clone()])
            .unwrap();

        touch_unite(
            &storage,
            &[alpha.path.clone(), beta.path.clone(), alpha.path.clone()],
            ts(10),
            CURRENT,
        )
        .unwrap();
        let paths = vec![alpha.path.clone(), beta.path.clone()];
        assert_eq!(
            storage.load_unites().unwrap(),
            [Unite::new(paths.clone(), ts(10))]
        );
        touch_unite(&storage, &paths, ts(12), CURRENT).unwrap();
        assert_eq!(storage.load_unites().unwrap(), [Unite::new(paths, ts(12))]);
        let items = recent(&storage).unwrap();
        let unites = items
            .iter()
            .filter_map(|recent| match recent {
                Recent::Unite(unite) => Some(unite),
                Recent::Workspace(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(unites.len(), 1);
        let unite = unites[0];
        assert_eq!(unite.updated_at(), Some(ts(12)));
        assert_eq!(
            unite
                .members()
                .iter()
                .map(|member| member.workspace.path.clone())
                .collect::<Vec<_>>(),
            vec![alpha.path, beta.path]
        );
    }

    #[test]
    fn a_single_workspace_is_not_persisted_as_a_unite() {
        let (_tmp, storage) = storage();
        touch_unite(&storage, &[PathBuf::from("/alpha")], ts(10), CURRENT).unwrap();
        assert_eq!(storage.load_unites().unwrap(), [] as [Unite; 0]);
        assert!(!storage.dir().join("unites.json").exists());
    }

    #[test]
    fn unite_recent_drops_missing_members_and_corruption_degrades_to_singles() {
        let (tmp, storage) = storage();
        let alpha = workspace("alpha", tmp.path().join("alpha"), ts(3));
        storage
            .save_workspaces(std::slice::from_ref(&alpha))
            .unwrap();
        storage
            .save_unites(&[
                Unite::new(vec![PathBuf::from("/missing"), alpha.path.clone()], ts(10)),
                Unite::new(vec![PathBuf::from("/also-missing")], ts(11)),
            ])
            .unwrap();

        let items = recent(&storage).unwrap();
        let unites = items
            .iter()
            .filter_map(|recent| match recent {
                Recent::Unite(unite) => Some(unite),
                Recent::Workspace(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(unites.len(), 1);
        let unite = unites[0];
        assert_eq!(unite.members().len(), 1);

        fs::write(storage.dir().join("unites.json"), "{ broken").unwrap();
        assert_eq!(
            recent(&storage).unwrap(),
            vec![Recent::Workspace(WorkspaceOverview::new(
                alpha.clone(),
                0,
                0
            ))]
        );

        let future = r#"{"version":999,"unites":[]}"#;
        fs::write(storage.dir().join("unites.json"), future).unwrap();
        assert_eq!(
            recent(&storage).unwrap(),
            vec![Recent::Workspace(WorkspaceOverview::new(alpha, 0, 0))]
        );
        assert!(
            touch_unite(
                &storage,
                &[PathBuf::from("/alpha"), PathBuf::from("/beta")],
                ts(12),
                CURRENT
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(storage.dir().join("unites.json")).unwrap(),
            future
        );
    }

    #[test]
    fn recent_degrades_a_broken_workspace_without_hiding_siblings() {
        let (tmp, storage) = storage();
        let healthy_root = tmp.path().join("healthy");
        let broken_root = tmp.path().join("broken");
        storage
            .save_workspaces(&[
                workspace("healthy", &healthy_root, ts(5)),
                workspace("broken", &broken_root, ts(9)),
            ])
            .unwrap();
        fs::create_dir_all(project_data_dir(&broken_root)).unwrap();
        fs::write(
            project_data_dir(&broken_root).join("state.json"),
            "{ broken",
        )
        .unwrap();

        let items = recent(&storage).unwrap();

        assert_eq!(
            items,
            vec![
                Recent::Workspace(WorkspaceOverview::new(
                    workspace("broken", &broken_root, ts(9)),
                    0,
                    0,
                )),
                Recent::Workspace(WorkspaceOverview::new(
                    workspace("healthy", &healthy_root, ts(5)),
                    0,
                    0,
                )),
            ]
        );
    }

    #[test]
    fn recent_reports_a_broken_global_registry() {
        let (_tmp, storage) = storage();
        fs::create_dir_all(storage.dir()).unwrap();
        fs::write(storage.dir().join("workspaces.json"), "{ broken").unwrap();

        assert!(recent(&storage).is_err());
    }

    #[test]
    fn is_registered_matches_an_existing_path_exactly() {
        let entries = [
            workspace("app", "/projects/app", ts(3)),
            workspace("lib", "/projects/lib", ts(4)),
        ];

        assert!(is_registered(&entries, Path::new("/projects/app")));
        assert!(is_registered(&entries, Path::new("/projects/lib")));
        assert!(!is_registered(&entries, Path::new("/projects/other")));
    }

    #[test]
    fn is_registered_does_not_normalize_trailing_whitespace() {
        // The caller trims its input before building the path; core keeps exact
        // identity so a raw trailing-space path is intentionally not a match.
        let entries = [workspace("app", "/projects/app", ts(3))];

        assert!(!is_registered(&entries, Path::new("/projects/app ")));
        // After trimming (the caller's job) it matches.
        assert!(is_registered(&entries, Path::new("/projects/app".trim())));
    }

    #[test]
    fn is_registered_matches_unicode_paths_exactly() {
        let entries = [workspace("プロジェクト", "/projects/プロジェクト", ts(3))];

        assert!(is_registered(&entries, Path::new("/projects/プロジェクト")));
        assert!(!is_registered(&entries, Path::new("/projects/project")));
    }

    #[test]
    fn preflight_rejects_an_already_registered_target_in_either_mode() {
        for kind in [NewWorkspaceKind::Clone, NewWorkspaceKind::Existing] {
            // A registered target is rejected regardless of its probe result.
            for probe in [
                WorkspaceProbe::Missing,
                WorkspaceProbe::Directory,
                WorkspaceProbe::NonDirectory,
            ] {
                assert_eq!(
                    preflight_new_workspace(kind, true, probe),
                    Err(NewWorkspaceError::AlreadyRegistered),
                );
            }
        }
    }

    #[test]
    fn preflight_clone_allows_a_missing_destination_and_rejects_an_existing_one() {
        assert_eq!(
            preflight_new_workspace(NewWorkspaceKind::Clone, false, WorkspaceProbe::Missing),
            Ok(()),
        );
        assert_eq!(
            preflight_new_workspace(NewWorkspaceKind::Clone, false, WorkspaceProbe::Directory),
            Err(NewWorkspaceError::CloneDestinationExists),
        );
        assert_eq!(
            preflight_new_workspace(NewWorkspaceKind::Clone, false, WorkspaceProbe::NonDirectory),
            Err(NewWorkspaceError::CloneDestinationExists),
        );
    }

    #[test]
    fn preflight_existing_requires_an_existing_directory() {
        assert_eq!(
            preflight_new_workspace(NewWorkspaceKind::Existing, false, WorkspaceProbe::Directory),
            Ok(()),
        );
        assert_eq!(
            preflight_new_workspace(NewWorkspaceKind::Existing, false, WorkspaceProbe::Missing),
            Err(NewWorkspaceError::ExistingPathMissing),
        );
        assert_eq!(
            preflight_new_workspace(
                NewWorkspaceKind::Existing,
                false,
                WorkspaceProbe::NonDirectory,
            ),
            Err(NewWorkspaceError::ExistingPathNotDirectory),
        );
    }

    #[test]
    fn new_workspace_error_messages_are_one_line_and_specific() {
        for error in [
            NewWorkspaceError::CloneDestinationExists,
            NewWorkspaceError::ExistingPathMissing,
            NewWorkspaceError::ExistingPathNotDirectory,
            NewWorkspaceError::AlreadyRegistered,
        ] {
            let message = error.message();
            assert_ne!(message, "");
            assert!(!message.contains('\n'));
        }
    }

    #[test]
    fn remove_with_no_paths_is_a_storage_free_noop() {
        let (_tmp, storage) = storage();
        assert_eq!(
            forget_with(&storage, Some(&[]), ELIGIBLE, NO_PURGE).unwrap(),
            [] as [PathBuf; 0]
        );
        assert!(!storage.dir().exists());
    }
}
