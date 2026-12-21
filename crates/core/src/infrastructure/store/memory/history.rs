//! Opt-in, bounded pre-change snapshots for daemon-managed Memory stores.
//! The private archive's presence enables recording. All operations share
//! the Memory write lock, including the absence check before a restore.
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{MemoryStore, memory_file_name};
use crate::domain::frontmatter::FrontmatterDoc as _;
use crate::domain::id::{OperationId, WorkspaceId};
use crate::domain::memory::{MAX_MEMORY_FILE_BYTES, MAX_MEMORY_NAME_CHARS, Memory, slugify};
use crate::infrastructure::persistence::json_file;

const MAX_VERSIONS: usize = 20;
// JSON escaping can expand a source byte to six bytes.
const MAX_ARCHIVE_BYTES: usize = 40 * 1024 * 1024;

/// Metadata visible to the human history command. Source text stays private.
#[derive(Serialize, Deserialize)]
pub struct Revision {
    pub id: OperationId,
    pub name: String,
    pub saved_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    revision: Revision,
    source: String,
}

pub(super) fn managed_root(root: &Path, data_dir: Option<&Path>) -> bool {
    let (Some(data_dir), Some(parent), Some(id)) = (
        data_dir,
        root.parent(),
        root.file_name().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    let expected = data_dir.join("agent-memory");
    WorkspaceId::parse(id).is_ok()
        && (parent == expected
            || expected
                .canonicalize()
                .is_ok_and(|canonical| canonical == parent))
}

// Do not follow a final symlink or block a writer on a special file.
pub(super) fn read_source(path: &Path, limit: u64) -> Result<Option<String>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(file.metadata()?.is_file(), "Expected a regular Memory file");
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= limit,
        "Memory history size limit exceeded"
    );
    Ok(Some(text))
}

impl MemoryStore {
    fn archive_path(&self) -> Result<PathBuf> {
        ensure!(self.managed, "Memory history requires an adopted workspace");
        Ok(self.dir().join(".history.json"))
    }

    fn load_archive(&self) -> Result<Option<Vec<Snapshot>>> {
        let Some(text) = read_source(&self.archive_path()?, MAX_ARCHIVE_BYTES as u64)? else {
            return Ok(None);
        };
        let entries: Vec<Snapshot> = serde_json::from_str(&text)?;
        ensure!(
            entries.len() <= MAX_VERSIONS,
            "Too many Memory history entries"
        );
        Ok(Some(entries))
    }

    fn save_archive(&self, entries: &[Snapshot]) -> Result<()> {
        json_file::write_atomic_bounded(
            self.dir(),
            &self.archive_path()?,
            &entries,
            MAX_ARCHIVE_BYTES,
        )
    }

    pub(super) fn archive_previous(&self, name: &str, path: &Path) -> Result<()> {
        if !self.managed {
            return Ok(());
        }
        let Some(mut entries) = self.load_archive()? else {
            return Ok(());
        };
        let Some(source) = read_source(path, MAX_MEMORY_FILE_BYTES)? else {
            return Ok(());
        };
        entries.truncate(MAX_VERSIONS - 1);
        entries.insert(
            0,
            Snapshot {
                revision: Revision {
                    name: name.to_owned(),
                    id: OperationId::new(),
                    saved_at: Utc::now(),
                },
                source,
            },
        );
        self.save_archive(&entries)
    }

    /// Start retaining previous versions in this workspace. Idempotent.
    ///
    /// # Errors
    /// Fails for unmanaged stores, invalid archives or storage errors.
    pub fn enable_history(&self) -> Result<()> {
        let _lock = self.lock()?;
        if self.load_archive()?.is_none() {
            self.save_archive(&[])?;
        }
        Ok(())
    }

    /// Stop recording and discard all saved versions for this workspace.
    ///
    /// # Errors
    /// Fails for unmanaged stores or when the archive cannot be removed.
    pub fn disable_history(&self) -> Result<()> {
        let _lock = self.lock()?;
        match fs::remove_file(self.archive_path()?) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// List metadata newest first, or return None if history is disabled.
    ///
    /// # Errors
    /// Fails for unmanaged stores, invalid archives or storage errors.
    pub fn history(&self) -> Result<Option<Vec<Revision>>> {
        let _lock = self.lock()?;
        Ok(self
            .load_archive()?
            .map(|entries| entries.into_iter().map(|entry| entry.revision).collect()))
    }

    /// Restore a snapshot as a new Memory. Never overwrite a live destination.
    ///
    /// # Errors
    /// Fails if the archive, version or destination name is invalid, the
    /// destination already exists, or the snapshot cannot be persisted.
    pub fn restore_revision(&self, id: OperationId, alias: Option<&str>) -> Result<()> {
        let lock = self.lock()?;
        let entry = self
            .load_archive()?
            .context("Memory history is disabled")?
            .into_iter()
            .find(|entry| entry.revision.id == id)
            .context("Unknown Memory revision")?;
        let mut memory = Memory::from_markdown(&entry.source)?;
        if let Some(alias) = alias {
            ensure!(
                alias.chars().count() <= MAX_MEMORY_NAME_CHARS && slugify(alias) == alias,
                "Use a lowercase slug for --as"
            );
            alias.clone_into(&mut memory.name);
        } else {
            ensure!(
                memory.name == entry.revision.name,
                "Noncanonical Memory requires --as"
            );
        }
        let destination = self.dir().join(memory_file_name(&memory.name)?);
        ensure!(
            matches!(fs::symlink_metadata(destination), Err(error) if error.kind() == ErrorKind::NotFound),
            "Memory already exists or is inaccessible; choose another name with --as"
        );
        memory.updated_at = Utc::now();
        self.write_locked(&lock, &memory)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
