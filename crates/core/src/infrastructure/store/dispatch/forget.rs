//! Explicit project removal. Unlike normal store maintenance this must never
//! compact another workspace's history while rewriting the shared documents.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;

use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat, unlinkat};
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{
    AgentId, DispatchStore, INBOX_ACK_SUFFIX, INBOX_DIR, INBOX_INDEX_SUFFIX, OperationId,
    REGISTRY_FILE, Registry, SessionId, StoreLock, WORKSPACE_REGISTRY_FILE, WorkspaceId,
    WorkspaceRegistry, json_file, serialized_document_len, session_segment,
};

impl DispatchStore {
    /// Remove one verified workspace's dispatch records and caller inboxes.
    /// The caller must exclude daemon startup and hold the workspace registry
    /// lock while validating the lifecycle and its exclusive session IDs.
    ///
    /// # Errors
    /// Refuses conflicting ownership, corrupt registries and unsafe inbox files.
    /// Retain the lifecycle until this operation succeeds so a retry is safe.
    pub fn forget_workspace(
        &self,
        workspace: WorkspaceId,
        sessions: &BTreeSet<SessionId>,
    ) -> Result<()> {
        let dir = match open(&self.dir, DIRECTORY, Mode::empty()) {
            Err(rustix::io::Errno::NOENT) => return Ok(()),
            dir => File::from(dir?),
        };
        let _lock = StoreLock::acquire(&self.dir)?;
        let (registry, mut shared) =
            Document::load(&dir, REGISTRY_FILE, self.limits.registry_bytes)?;
        let (owners, mut scoped) = Document::load(
            &dir,
            WORKSPACE_REGISTRY_FILE,
            self.limits.workspace_registry_bytes,
        )?;
        let scope = Scope::resolve(workspace, sessions, &registry, &owners)?;
        shared.remove_rows("agents", &registry.agents, |a| {
            scope.agents.contains(&a.agent_id)
        });
        shared.remove_rows("runs", &registry.runs, |r| scope.runs.contains(&r.run_id));
        shared.remove_rows("bindings", &registry.bindings, |b| {
            scope.runs.contains(&b.run_id)
        });
        shared.remove_rows("admissions", &registry.admissions, |a| {
            scope.runs.contains(&a.operation_id)
        });
        shared.remove_rows("prompts", &registry.prompts, |p| {
            p.session_id.is_some_and(|s| sessions.contains(&s))
                || p.caller
                    .as_ref()
                    .is_some_and(|c| scope.agents.contains(&c.agent_id))
        });
        for id in &scope.runs {
            shared.remove_key("results", &id.as_str());
        }
        for id in &scope.agents {
            scoped.remove_key("agent_workspaces", &id.as_str());
        }
        scoped.remove_rows("prompts", &owners.prompts, |p| p.workspace_id == workspace);
        scoped.remove_rows("lineages", &owners.lineages, |l| l.workspace == workspace);
        scoped.remove_rows(
            "delegation_reservations",
            &owners.delegation_reservations,
            |r| r.workspace == workspace,
        );

        // A compact legacy document can grow when pretty-printed. Never run
        // normal count/age pruning to make a removal fit.
        ensure!(
            (!shared.changed
                || serialized_document_len(&shared.json)? <= self.limits.registry_bytes)
                && (!scoped.changed
                    || serialized_document_len(&scoped.json)?
                        <= self.limits.workspace_registry_bytes),
            "remaining dispatch state exceeds capacity"
        );
        // Keep the proofs for each step until its dependents are gone.
        scope.remove_inboxes(&dir, sessions, &owners)?;
        if shared.changed {
            json_file::write_atomic(&self.dir, &self.registry_path(), &shared.json)?;
        }
        if scoped.changed {
            json_file::write_atomic(&self.dir, &self.workspace_registry_path(), &scoped.json)?;
        }
        Ok(())
    }
}

// Use typed records to establish ownership. Remove the corresponding rows
// from the original JSON so unknown fields and older records owned by other
// workspaces survive, even if this client cannot serialize them itself.
#[derive(Default)]
struct Document {
    json: Value,
    changed: bool,
}

impl Document {
    fn load<T: DeserializeOwned + Default>(
        dir: &File,
        name: &str,
        limit: u64,
    ) -> Result<(T, Self)> {
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let file = match openat(dir, name, flags, Mode::empty()) {
            Err(rustix::io::Errno::NOENT) => return Ok((T::default(), Self::default())),
            fd => File::from(fd?),
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "unsafe dispatch registry"
        );
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= limit,
            "dispatch registry exceeds its byte limit"
        );
        let typed = serde_json::from_slice(&bytes)?;
        let json: Value = serde_json::from_slice(&bytes)?;
        ensure!(json.is_object(), "invalid dispatch registry");
        Ok((
            typed,
            Self {
                json,
                changed: false,
            },
        ))
    }

    fn remove_rows<T>(&mut self, key: &str, rows: &[T], remove: impl Fn(&T) -> bool) {
        if let Some(entries) = self.json.get_mut(key).and_then(Value::as_array_mut) {
            let mut typed = rows.iter();
            entries.retain(|_| !typed.next().is_some_and(&remove));
            self.changed |= entries.len() != rows.len();
        }
    }

    fn remove_key(&mut self, key: &str, id: &str) {
        if let Some(map) = self.json.get_mut(key).and_then(Value::as_object_mut) {
            self.changed |= map.remove(id).is_some();
        }
    }
}

struct Scope {
    agents: BTreeSet<AgentId>,
    runs: BTreeSet<OperationId>,
    locations: BTreeMap<AgentId, Option<SessionId>>,
}

impl Scope {
    fn resolve(
        workspace: WorkspaceId,
        sessions: &BTreeSet<SessionId>,
        registry: &Registry,
        owners: &WorkspaceRegistry,
    ) -> Result<Self> {
        let owned = |id: Option<SessionId>| id.is_some_and(|id| sessions.contains(&id));
        let mut agents: BTreeSet<_> = owners
            .agent_workspaces
            .iter()
            .filter_map(|(id, ws)| (*ws == workspace).then_some(*id))
            .collect();
        // A verified session proves a legacy Agent's ownership. An unscoped
        // legacy root Agent or prompt has no such proof and stays quarantined.
        let mut locations = BTreeMap::new();
        let mut observe = |agent, session| -> Result<()> {
            ensure!(
                *locations.entry(agent).or_insert(session) == session,
                "conflicting dispatch agent sessions"
            );
            if owned(session) {
                agents.insert(agent);
            }
            Ok(())
        };
        for agent in &registry.agents {
            observe(agent.agent_id, agent.session_id)?;
        }
        for binding in &registry.bindings {
            observe(binding.worker.agent_id, binding.worker.session_id)?;
            observe(binding.caller.agent_id, binding.caller.session_id)?;
        }
        for caller in registry.prompts.iter().filter_map(|p| p.caller.as_ref()) {
            observe(caller.agent_id, caller.session_id)?;
        }
        let foreign = |id: &AgentId| {
            owners
                .agent_workspaces
                .get(id)
                .is_some_and(|ws| *ws != workspace)
        };
        ensure!(
            !agents.iter().any(foreign)
                && !owners.lineages.iter().any(|l| l.workspace != workspace
                    && (sessions.contains(&l.session) || owned(l.parent)))
                && !owners
                    .delegation_reservations
                    .iter()
                    .any(|r| r.workspace != workspace && owned(r.parent))
                && !owners.prompts.iter().any(|p| p.workspace_id != workspace
                    && (owned(p.session_id)
                        || p.caller
                            .as_ref()
                            .is_some_and(|c| agents.contains(&c.agent_id) || owned(c.session_id)))),
            "dispatch session belongs to another workspace"
        );
        let mut operations = BTreeMap::new();
        let mut record = |id, target| -> Result<()> {
            ensure!(
                *operations.entry(id).or_insert(target) == target,
                "dispatch operation belongs to multiple workspaces"
            );
            Ok(())
        };
        for binding in &registry.bindings {
            let caller = &binding.caller.agent_id;
            let worker = &binding.worker.agent_id;
            let target = agents.contains(caller) || agents.contains(worker);
            ensure!(
                !target || (!foreign(caller) && !foreign(worker)),
                "dispatch binding crosses workspaces"
            );
            record(binding.run_id, target)?;
        }
        for run in &registry.runs {
            record(run.run_id, agents.contains(&run.agent_id))?;
        }
        for agent in &registry.agents {
            if let Some(id) = agent.current_run {
                record(id, agents.contains(&agent.agent_id))?;
            }
        }
        for reservation in &owners.delegation_reservations {
            record(reservation.operation, reservation.workspace == workspace)?;
        }
        for prompt in &owners.prompts {
            if let Some(id) = prompt.operation_id {
                record(id, prompt.workspace_id == workspace)?;
            }
        }
        let runs = operations
            .into_iter()
            .filter_map(|(id, target)| target.then_some(id))
            .collect();
        Ok(Self {
            agents,
            runs,
            locations,
        })
    }

    fn remove_inboxes(
        &self,
        daemon: &File,
        sessions: &BTreeSet<SessionId>,
        owners: &WorkspaceRegistry,
    ) -> Result<()> {
        let Some(parent) = subdirectory(daemon, INBOX_DIR)? else {
            return Ok(());
        };
        let mut inboxes: BTreeSet<_> = sessions.iter().copied().map(Some).collect();
        for id in &self.agents {
            // Retired agents may outlive a lifecycle row. Only remove their
            // own journals there, leaving the rest of the directory alone.
            inboxes.insert(self.locations.get(id).copied().flatten());
        }
        let mut plans = Vec::new();
        for session in inboxes {
            let name = session_segment(session);
            let Some(dir) = subdirectory(&parent, &name)? else {
                continue;
            };
            let exclusive = session.is_some_and(|id| sessions.contains(&id));
            let mut files = Vec::new();
            for entry in Dir::read_from(&dir)? {
                let entry = entry?;
                let file = entry.file_name();
                if matches!(file.to_bytes(), b"." | b"..") {
                    continue;
                }
                let id = file.to_str().ok().and_then(inbox_agent);
                if !exclusive && !id.is_some_and(|id| self.agents.contains(&id)) {
                    continue;
                }
                let id = id.context("unrecognized file in session inbox")?;
                ensure!(
                    self.locations
                        .get(&id)
                        .is_none_or(|actual| *actual == session)
                        && (self.agents.contains(&id)
                            || !owners.agent_workspaces.contains_key(&id)),
                    "foreign agent in session inbox"
                );
                let stat = statat(&dir, file, AtFlags::SYMLINK_NOFOLLOW)?;
                ensure!(
                    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                        && stat.st_nlink == 1,
                    "unsafe dispatch inbox file"
                );
                files.push(file.to_owned());
            }
            plans.push((name, dir, files, exclusive));
        }
        // Pin all relevant directories and validate every entry before unlinking.
        for (name, dir, files, exclusive) in plans {
            for file in files {
                unlinkat(&dir, file.as_c_str(), AtFlags::empty())?;
            }
            dir.sync_all()?;
            if exclusive {
                unlinkat(&parent, name.as_str(), AtFlags::REMOVEDIR)?;
            }
        }
        parent.sync_all()?;
        Ok(())
    }
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn subdirectory(parent: &File, name: &str) -> Result<Option<File>> {
    match openat(parent, name, DIRECTORY, Mode::empty()) {
        Ok(fd) => Ok(Some(fd.into())),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn inbox_agent(file: &str) -> Option<AgentId> {
    let journal = file
        .strip_suffix(INBOX_ACK_SUFFIX)
        .or_else(|| file.strip_suffix(INBOX_INDEX_SUFFIX))
        .unwrap_or(file);
    AgentId::parse(journal.strip_suffix(".jsonl")?).ok()
}
