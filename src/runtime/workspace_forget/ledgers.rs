//! Offline removal from daemon-wide stores. The caller holds the registry and
//! daemon fences and keeps the lifecycle as the ownership proof across retries.

use std::{collections::BTreeMap, fs, io, os::unix::fs::MetadataExt as _, path::Path};

use anyhow::{Context as _, Result, ensure};
use usagi_core::{
    domain::{
        clock::LogicalClock as _,
        id::{DaemonGeneration, OperationId, TerminalId, TerminalRef, WorkspaceId},
        session_lifecycle::WorkspaceLifecycleState,
        terminal_visibility::TerminalVisibilityRecord,
    },
    infrastructure::{
        persistence::json_file,
        store::{pr_inventory::PrInventoryStore, user_decision::UserDecisionStore},
    },
};
use usagi_daemon::{
    infrastructure::resource_store::{AllocatorFile, ShardArchiveFiles},
    usecase::{
        desktop_notifications::NotificationStore as _,
        resources::{
            CasDocument as _, CasSnapshot, CasStore,
            allocator::{AllocatorDocument, ResourceKind},
            durable::{
                ShardArchive as _, UnprovenChildren, migrate_legacy, project_agent,
                project_terminal, shipping_retention_limits,
            },
            retention::{GcPhase, apply_phase},
            shard::{OwnerShard, ShardDocument},
        },
        terminal_visibility_ipc::{MAX_VISIBILITY_FILE_BYTES, VISIBILITY_FILE_NAME},
    },
};

use super::files;
use crate::runtime::daemon::{FileLedger, SystemLogicalClock};

pub(super) fn purge(data: &Path, lifecycle: &WorkspaceLifecycleState) -> io::Result<()> {
    purge_offline(data, lifecycle).map_err(io::Error::other)
}

// Screen directories and replay tombstones have only one ID. Reject conflicting
// ownership before using either ID outside its complete runtime reference.
#[derive(Default)]
struct Owners {
    terminals: BTreeMap<TerminalId, TerminalRef>,
    operations: BTreeMap<OperationId, TerminalId>,
}

impl Owners {
    fn observe(&mut self, terminal: &TerminalRef, operation: Option<OperationId>) -> Result<()> {
        let id = terminal.terminal_id;
        ensure!(
            self.terminals.entry(id).or_insert_with(|| terminal.clone()) == terminal,
            "Conflicting terminal references in daemon state"
        );
        if let Some(operation) = operation {
            ensure!(
                *self.operations.entry(operation).or_insert(id) == id,
                "Conflicting operation owners in daemon state"
            );
        }
        Ok(())
    }
}

fn purge_offline(data: &Path, lifecycle: &WorkspaceLifecycleState) -> Result<()> {
    let workspace = lifecycle.workspace_id;
    let dir = data.join("daemon");
    let archive = ShardArchiveFiles::new(data)?;
    let mut owners = Owners::default();
    for record in migrate_legacy(&archive.legacy()?)?.unknown {
        ensure!(
            record.resource.workspace_id != workspace,
            "Project has unmigrated runtimes"
        );
        owners.observe(&record.resource, None)?;
    }

    let allocations = CasStore::new(AllocatorFile::new(data)?);
    let current = allocations.load(AllocatorDocument::default)?;
    let shards = prepare_shards(&dir, &archive, current.document(), workspace, &mut owners)?;
    let next = prune_allocations(&current, workspace, &mut owners)?;

    let inventory = PrInventoryStore::new(&dir);
    let notifications = FileLedger(dir.clone());
    let decisions = UserDecisionStore::new(&dir);
    let visibility = dir.join(VISIBILITY_FILE_NAME);
    for path in [
        inventory.path(),
        notifications.path(),
        decisions.path(),
        visibility.clone(),
    ] {
        if !super::absent(&path)? {
            let meta = fs::symlink_metadata(&path)?;
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "Unexpected daemon ledger {}",
                path.display()
            );
        }
    }
    let mut prs = inventory.load()?;
    let before = prs.sessions.len();
    for session in &lifecycle.sessions {
        prs.sessions.remove(&session.session_id);
    }
    let mut ledger = notifications.load()?;
    let changed = ledger.forget_workspace(workspace)?;
    let mut rows: Vec<TerminalVisibilityRecord> =
        json_file::read_bounded(&visibility, MAX_VISIBILITY_FILE_BYTES)?.unwrap_or_default();
    for row in &rows {
        owners.observe(&row.terminal, None)?;
    }
    let previous_count = rows.len();
    rows.retain(|row| row.terminal.workspace_id != workspace);
    let visibility_changed = rows.len() != previous_count;
    ensure!(
        !visibility_changed || serde_json::to_vec_pretty(&rows)?.len() < MAX_VISIBILITY_FILE_BYTES,
        "Terminal visibility document exceeds its byte limit"
    );
    let screens: Vec<_> = owners
        .terminals
        .values()
        .filter(|terminal| terminal.workspace_id == workspace)
        .map(|terminal| dir.join("screens").join(terminal.terminal_id.as_str()))
        .collect();
    for path in &screens {
        files::check_private_dir(path)?;
    }

    // Decisions are read, validated and committed under their own lock. Remove
    // screen files before the references which prove which project owned them.
    decisions.forget_workspace(workspace)?;
    if prs.sessions.len() != before {
        inventory.save(&prs)?;
    }
    if changed {
        notifications.save(&ledger)?;
    }
    for path in &screens {
        files::remove_private_dir(path)?;
    }
    if visibility_changed {
        json_file::write_atomic(&dir, &visibility, &rows)?;
    }
    if next != *current.document() {
        allocations.commit(&current, next)?;
    }
    for (shard, next) in shards {
        CasStore::new(archive.shard(next.owner)?).commit(&shard, next)?;
    }
    Ok(())
}

fn prepare_shards(
    dir: &Path,
    archive: &ShardArchiveFiles,
    allocator: &AllocatorDocument,
    workspace: WorkspaceId,
    owners: &mut Owners,
) -> Result<Vec<(CasSnapshot<ShardDocument>, ShardDocument)>> {
    let mut shards = Vec::new();
    for entry in fs::read_dir(dir.join("shards"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let generation =
            DaemonGeneration::parse(&path.file_stem().unwrap_or_default().to_string_lossy())?;
        let shard = OwnerShard::new(archive.shard(generation)?, generation).load()?;
        ensure!(
            shard.document().owner == generation,
            "Daemon shard owner mismatch"
        );
        if let Some(next) = prune_shard(&shard, allocator, workspace, owners)? {
            shards.push((shard, next));
        }
    }
    Ok(shards)
}

fn prune_shard(
    snapshot: &CasSnapshot<ShardDocument>,
    allocator: &AllocatorDocument,
    workspace: WorkspaceId,
    owners: &mut Owners,
) -> Result<Option<ShardDocument>> {
    let shard = snapshot.document();
    for command in &shard.in_flight {
        owners.observe(&command.resource, None)?;
        ensure!(
            command.resource.workspace_id != workspace,
            "Project has an unfinished terminal command"
        );
    }
    for event in &shard.outbox {
        owners.observe(&event.resource, None)?;
        if event.resource.workspace_id == workspace && allocator.claim(&event.resource).is_some() {
            ensure!(
                allocator
                    .consumed_revision(&event.resource)
                    .is_some_and(|revision| revision >= event.event_revision),
                "Project has an unconsumed terminal event"
            );
        }
    }
    let mut staged = None;
    for entry in &shard.resources {
        owners.observe(&entry.resource, Some(entry.operation))?;
        if entry.resource.workspace_id != workspace {
            continue;
        }
        if let Some(payload) = &entry.payload {
            let projected = match entry.kind {
                ResourceKind::Agent => {
                    project_agent(&serde_json::from_str(payload)?, &UnprovenChildren)
                }
                ResourceKind::Terminal => {
                    project_terminal(&serde_json::from_str(payload)?, &UnprovenChildren)
                }
            };
            ensure!(
                projected.resource == entry.resource
                    && projected.operation == entry.operation
                    && !projected.state.holds_capacity(),
                "Project has an unverified runtime"
            );
        }
        // The shard's own guard refuses reserved, live and unproven resources.
        staged
            .get_or_insert_with(|| snapshot.to_document())
            .forget(&entry.resource)
            .context("Project still has a reserved, live or unverified runtime")?;
    }
    if let Some(next) = &mut staged {
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Shard revision exhausted"))?;
        next.validate()?;
    }
    Ok(staged)
}

fn prune_allocations(
    snapshot: &CasSnapshot<AllocatorDocument>,
    workspace: WorkspaceId,
    owners: &mut Owners,
) -> Result<AllocatorDocument> {
    let allocator = snapshot.document();
    for claim in &allocator.claims {
        owners.observe(&claim.resource, Some(claim.operation))?;
    }
    for event in &allocator.consumed {
        owners.observe(&event.resource, None)?;
    }
    let mut expired = Vec::new();
    for operation in &allocator.operations {
        owners.observe(&operation.resource, Some(operation.operation))?;
        if operation.resource.workspace_id == workspace {
            expired.push(operation.operation);
        }
    }
    // Explicit removal ends the full-answer replay window. Normal eviction
    // still requires a definite final and proof that capacity was released.
    let mut limits = shipping_retention_limits();
    limits.min_window = 0;
    let mut next = snapshot.to_document();
    apply_phase(
        &mut next,
        &GcPhase::Evict(expired),
        &limits,
        SystemLogicalClock.now(),
    )
    .context("Project has unfinished or unverified runtime allocations")?;
    for tombstone in &mut next.tombstones {
        if let Some(id) = owners.operations.get(&tombstone.operation)
            && owners.terminals[id].workspace_id == workspace
        {
            // Legacy digests may contain a prompt. Refusal of a retry is keyed
            // solely by operation ID, so the digest is no longer needed.
            tombstone.digest.clear();
        }
    }
    if next != *allocator {
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Allocator revision exhausted"))?;
        next.validate()?;
    }
    Ok(next)
}

#[cfg(test)]
mod tests;
