//! Persistence for a repository's agent memories.
//!
//! Memories live as `<name>.md` files under `<repo>/.usagi/memory/`, each a
//! frontmatter markdown document (see [`crate::domain::memory`]). The markdown
//! files are the source of truth. Two derived artifacts sit alongside them:
//!
//! - `MEMORY.md` — a human/agent-facing table of contents, committed and shared
//!   like the memory files themselves.
//! - `index.json` — a local rebuildable metadata cache used only for speed.
//!
//! The derived files are rebuilt whenever the cache is missing, unreadable, or
//! stale relative to the markdown source files.

use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::domain::memory::{Memory, MemorySummary};
use crate::infrastructure::paths::STATE_DIR;
use crate::infrastructure::persistence::markdown_store::{
    MarkdownEntry, MarkdownSource, MarkdownStore,
};
use crate::infrastructure::persistence::store_lock::StoreLock;
use crate::infrastructure::store::MutationOutcome;
use crate::usecase::ports::{MemoryRepository, MemorySource, MemoryTransaction};

const MEMORY_DIR_NAME: &str = "memory";
const TOC_FILE: &str = "MEMORY.md";

#[derive(Debug, Deserialize)]
struct IndexFile {
    version: u32,
    source_fingerprint: String,
    memories: Vec<MemorySummary>,
}

#[derive(Serialize)]
struct IndexFileRef<'a> {
    version: u32,
    source_fingerprint: &'a str,
    memories: &'a [MemorySummary],
}

struct MemoryEntry;

impl MarkdownEntry for MemoryEntry {
    type Entry = Memory;
    type Summary = MemorySummary;
    type IndexFile = IndexFile;
    type IndexFileRef<'a> = IndexFileRef<'a>;

    const NAME: &'static str = "memory";

    fn is_entry_file(path: &Path) -> bool {
        is_memory_file(path)
    }

    fn file_name(entry: &Memory) -> Result<String> {
        memory_file_name(&entry.name)
    }

    fn summary(entry: &Memory, file: &str) -> MemorySummary {
        entry.summary(file)
    }

    fn sort_sources(sources: &mut [MarkdownSource<Memory>]) {
        sources.sort_by(|left, right| {
            left.entry
                .name
                .cmp(&right.entry.name)
                .then_with(|| left.file.cmp(&right.file))
        });
    }

    fn index_parts(index: IndexFile) -> (u32, String, Vec<MemorySummary>) {
        (index.version, index.source_fingerprint, index.memories)
    }

    fn index_file_ref<'a>(
        summaries: &'a [MemorySummary],
        source_fingerprint: &'a str,
    ) -> IndexFileRef<'a> {
        IndexFileRef {
            version: crate::infrastructure::persistence::markdown_store::INDEX_FORMAT_VERSION,
            source_fingerprint,
            memories: summaries,
        }
    }

    fn write_extra_derived(dir: &Path, summaries: &[MemorySummary]) -> Result<()> {
        let toc = dir.join(TOC_FILE);
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(dir)?;
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(&toc)?;
        crate::infrastructure::persistence::json_file::write_text_atomic(
            &toc,
            &render_toc(summaries),
        )
    }
}

/// The on-disk filename for a memory `name`, rejecting anything that is not a
/// single safe path component so a name can never escape the memory directory.
fn memory_file_name(name: &str) -> Result<String> {
    let mut components = Path::new(name).components();
    let single_component = !name.contains(['/', '\\'])
        && matches!(components.next(), Some(Component::Normal(component)) if component == name)
        && components.next().is_none();
    if !single_component {
        anyhow::bail!(
            "refusing to use {name:?} as a memory name: it must be a single path \
             component with no separators or `..`"
        );
    }
    let file = format!("{name}.md");
    if file.eq_ignore_ascii_case(TOC_FILE) {
        anyhow::bail!(
            "refusing to use {name:?} as a memory name: {TOC_FILE} is reserved for the table of contents"
        );
    }
    Ok(file)
}

/// File-based persistence rooted at a repository's `.usagi/memory/` directory.
pub struct MemoryStore {
    inner: MarkdownStore<MemoryEntry>,
}

impl MemoryStore {
    /// Open the memory store for the repository at `repo_root`.
    #[must_use]
    pub fn new(repo_root: impl AsRef<Path>) -> Self {
        Self {
            inner: MarkdownStore::new(repo_root.as_ref().join(STATE_DIR).join(MEMORY_DIR_NAME)),
        }
    }

    /// Allow a background reader to cancel waits for the store lock.
    #[must_use]
    pub fn with_lock_cancellation(mut self, cancelled: Arc<AtomicBool>) -> Self {
        self.inner = self.inner.with_lock_cancellation(cancelled);
        self
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        self.inner.dir()
    }

    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        self.inner.index_path()
    }

    #[must_use]
    pub fn toc_path(&self) -> PathBuf {
        self.dir().join(TOC_FILE)
    }

    /// Acquire this store's cross-process write lock, blocking until it is free.
    /// Hold the guard across read-modify-write operations that must be atomic.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be acquired.
    pub fn lock(&self) -> Result<StoreLock> {
        self.inner.lock()
    }

    /// Read parseable memories paired with their exact source filenames so
    /// callers building summaries name a source that exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be read or a source filename
    /// is not UTF-8.
    pub(crate) fn scan_sources_lenient(&self) -> Result<Vec<MarkdownSource<Memory>>> {
        self.inner.scan_sources_lenient()
    }

    /// Read a single memory by name, or `None` if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error when `name` is not a single safe path component, or the
    /// backing file exists but cannot be read or parsed.
    pub fn read(&self, name: &str) -> Result<Option<Memory>> {
        self.inner.repair_derived_best_effort();
        self.read_locked(name)
    }

    /// Read source while the caller already holds the store lock.
    ///
    /// # Errors
    ///
    /// Returns an error when the name or source file is invalid.
    pub fn read_locked(&self, name: &str) -> Result<Option<Memory>> {
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(self.dir())?;
        let path = self.dir().join(memory_file_name(name)?);
        match self.inner.read_existing_path(&path) {
            Ok(memory) => Ok(Some(memory)),
            Err(e) if path_missing(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write `memory` to disk and refresh the derived files, taking the store
    /// lock for the duration so concurrent writers serialise.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be acquired, the name is unsafe, or
    /// source cannot be committed. A derived refresh failure is in the outcome.
    pub fn write(&self, memory: &Memory) -> Result<MutationOutcome<()>> {
        let _ = memory_file_name(&memory.name)?;
        let lock = self.lock()?;
        self.write_locked(&lock, memory)
    }

    /// Like [`write`](Self::write) but assumes the caller already holds this
    /// store's [`lock`](Self::lock).
    ///
    /// # Errors
    ///
    /// Returns an error when the name is unsafe, source cannot be committed, or
    /// the dirty marker cannot be scheduled.
    pub fn write_locked(&self, _lock: &StoreLock, memory: &Memory) -> Result<MutationOutcome<()>> {
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(self.dir())?;
        let target = self.dir().join(memory_file_name(&memory.name)?);
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(&target)?;
        self.inner.mark_derived_dirty()?;
        self.inner.write_markdown(memory)?;
        let refresh = self.inner.rebuild_derived().map(|_| ());
        Ok(self.inner.finish_committed((), refresh))
    }

    /// Remove the memory with `name`, returning whether anything was deleted,
    /// then refresh the derived files. Takes the store lock for the duration.
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be acquired, the name is unsafe, or
    /// source cannot be removed. Derived failure does not change the delete.
    pub fn remove(&self, name: &str) -> Result<bool> {
        Ok(self.remove_with_outcome(name)?.value)
    }

    /// Remove a memory and report whether committed source left derived files
    /// fresh or scheduled for rebuild.
    ///
    /// # Errors
    ///
    /// Returns an error only before the source removal commits.
    pub fn remove_with_outcome(&self, name: &str) -> Result<MutationOutcome<bool>> {
        let file = memory_file_name(name)?;
        let _lock = self.lock()?;
        crate::infrastructure::persistence::markdown_store::ensure_not_symlink(self.dir())?;
        let path = self.dir().join(file);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let repair = self.inner.repair_derived_locked();
                return Ok(self.inner.finish_committed(false, repair));
            }
            Err(error) => {
                return Err(error).context(format!("failed to inspect {}", path.display()));
            }
        };
        anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "failed to remove {}: refusing to remove symlink",
            path.display()
        );
        anyhow::ensure!(
            metadata.is_file(),
            "failed to remove {}: not a regular file",
            path.display()
        );
        self.inner.mark_derived_dirty()?;
        fs::remove_file(&path).context(format!("failed to remove {}", path.display()))?;
        let refresh = self.inner.rebuild_derived().map(|_| ());
        Ok(self.inner.finish_committed(true, refresh))
    }

    /// Metadata summaries for every memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the index cannot be read and the markdown source
    /// cannot be rescanned.
    pub fn summaries(&self) -> Result<Vec<MemorySummary>> {
        self.inner.repair_derived_best_effort();
        if self.inner.derived_is_dirty() {
            return self.inner.source_summaries();
        }
        self.inner.summaries()
    }
}

struct LockedMemoryStore<'a> {
    store: &'a MemoryStore,
    lock: StoreLock,
}

impl MemoryTransaction for LockedMemoryStore<'_> {
    fn get(&self, name: &str) -> Result<Option<Memory>> {
        self.store.read_locked(name)
    }

    fn save(&self, memory: &Memory) -> Result<()> {
        self.store.write_locked(&self.lock, memory).map(|_| ())
    }
}

impl MemoryRepository for MemoryStore {
    fn transact<T>(
        &self,
        operation: impl FnOnce(&dyn MemoryTransaction) -> Result<T>,
    ) -> Result<T> {
        let transaction = LockedMemoryStore {
            store: self,
            lock: self.lock()?,
        };
        operation(&transaction)
    }

    fn get(&self, name: &str) -> Result<Option<Memory>> {
        self.read(name)
    }

    fn summaries(&self) -> Result<Vec<MemorySummary>> {
        MemoryStore::summaries(self)
    }

    fn sources(&self) -> Result<Vec<MemorySource>> {
        Ok(self
            .scan_sources_lenient()?
            .into_iter()
            .map(|source| MemorySource {
                memory: source.entry,
                file: source.file,
            })
            .collect())
    }

    fn delete(&self, name: &str) -> Result<bool> {
        self.remove(name)
    }
}

fn path_missing(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

fn escape_toc_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' | '[' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn escape_toc_destination(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            other => out.push(other),
        }
    }
    out
}

/// Render the `MEMORY.md` table of contents: a heading and one bullet per memory
/// (newest first), each linking to its file with the type as a one-word hook.
fn render_toc(summaries: &[MemorySummary]) -> String {
    let mut sorted: Vec<&MemorySummary> = summaries.iter().collect();
    sorted.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.name.cmp(&b.name)));

    let mut out = String::from("# Memory\n\n");
    if sorted.is_empty() {
        out.push_str("_No memories yet._\n");
        return out;
    }
    for s in sorted {
        // Writing into a `String` is infallible, so the result is discarded.
        let _ = writeln!(
            out,
            "- [{}]({}) — {}",
            escape_toc_label(&s.title),
            escape_toc_destination(&s.file),
            s.kind.as_str()
        );
    }
    out
}

/// Whether `path` is a memory markdown file (a `*.md` that is not the table of
/// contents).
fn is_memory_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("md")
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| !name.eq_ignore_ascii_case(TOC_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::frontmatter::FrontmatterDoc;
    use crate::domain::memory::MemoryType;
    use crate::infrastructure::persistence::json_file::{AtomicWriteStage, fail_next_atomic_write};
    use crate::infrastructure::store::DerivedState;
    use chrono::{TimeZone, Utc};

    fn source_memories(store: &MemoryStore) -> Vec<Memory> {
        let sources = store
            .scan_sources_lenient()
            .expect("source entries remain readable");
        assert_eq!(
            sources.len(),
            store.inner.entry_files().unwrap().len(),
            "a durability assertion must not hide an unreadable source"
        );
        sources.into_iter().map(|source| source.entry).collect()
    }

    fn memory(name: &str, title: &str) -> Memory {
        let ts = Utc.with_ymd_and_hms(2026, 6, 17, 0, 0, 0).unwrap();
        Memory {
            name: name.to_string(),
            title: title.to_string(),
            kind: MemoryType::Project,
            related: vec![],
            created_at: ts,
            updated_at: ts,
            body: format!("Body for {title}."),
        }
    }

    /// Pin a file's modification time so freshness tests are independent of the
    /// filesystem's timestamp granularity.
    fn set_mtime(path: &Path, secs_from_epoch: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs_from_epoch);
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn summaries_error_when_the_memory_directory_is_a_dangling_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("missing"), store.dir()).unwrap();
        assert!(store.summaries().is_err());
    }

    #[test]
    fn a_dirty_marker_that_cannot_be_cleared_keeps_the_rebuild_scheduled() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        // A directory at the marker path cannot be removed with `remove_file`.
        let marker = store.dir().join(".derived-dirty");
        fs::create_dir_all(marker.join("child")).unwrap();

        let names: Vec<_> = store
            .summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, vec!["one"]);
        assert!(marker.is_dir());

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn sources_are_empty_when_directory_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        assert_eq!(source_memories(&store), [] as [Memory; 0]);
    }

    #[test]
    fn dir_and_paths_point_under_usagi_memory() {
        let store = MemoryStore::new("/repo");
        assert_eq!(store.dir(), Path::new("/repo/.usagi/memory"));
        assert_eq!(
            store.index_path(),
            PathBuf::from("/repo/.usagi/memory/index.json")
        );
        assert_eq!(
            store.toc_path(),
            PathBuf::from("/repo/.usagi/memory/MEMORY.md")
        );
    }

    #[test]
    fn write_then_read_round_trips_and_writes_derived_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        let m = memory("first-fact", "First fact");

        store.write(&m).unwrap();

        assert!(tmp.path().join(".usagi/memory/first-fact.md").is_file());
        assert!(store.index_path().is_file());
        assert!(store.toc_path().is_file());
        assert_eq!(store.read("first-fact").unwrap().unwrap(), m);
    }

    #[test]
    fn read_returns_none_for_a_missing_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        assert!(store.read("nope").unwrap().is_none());
    }

    #[test]
    fn read_and_remove_reject_a_path_traversing_name() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        for bad in ["../../etc/passwd", "a/b", "..", "/etc/hosts"] {
            assert!(
                store.read(bad).is_err(),
                "read should reject the traversing name {bad:?}"
            );
            assert!(
                store.remove(bad).is_err(),
                "remove should reject the traversing name {bad:?}"
            );
            assert!(
                store.write(&memory(bad, "evil")).is_err(),
                "write should reject the traversing name {bad:?}"
            );
        }
        assert!(store.read("ok-name").unwrap().is_none());
    }

    #[test]
    fn index_records_version_and_toc_lists_the_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("a-fact", "A fact")).unwrap();

        let index = fs::read_to_string(store.index_path()).unwrap();
        assert!(index.contains("\"version\": 2"));
        assert!(index.contains("\"source_fingerprint\": \"sha256:"));
        assert!(index.contains("\"name\": \"a-fact\""));

        let toc = fs::read_to_string(store.toc_path()).unwrap();
        assert!(toc.starts_with("# Memory\n"));
        assert!(toc.contains("- [A fact](a-fact.md) — project\n"));
    }

    #[test]
    fn write_same_name_overwrites_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("fact", "Old")).unwrap();

        let mut updated = memory("fact", "New");
        updated.body = "changed".to_string();
        store.write(&updated).unwrap();

        assert_eq!(source_memories(&store).len(), 1);
        assert_eq!(store.read("fact").unwrap().unwrap().title, "New");
    }

    #[test]
    fn toc_orders_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        let mut older = memory("older", "Older");
        older.updated_at = Utc.with_ymd_and_hms(2026, 6, 16, 0, 0, 0).unwrap();
        let mut newer = memory("newer", "Newer");
        newer.updated_at = Utc.with_ymd_and_hms(2026, 6, 18, 0, 0, 0).unwrap();
        store.write(&older).unwrap();
        store.write(&newer).unwrap();

        let toc = fs::read_to_string(store.toc_path()).unwrap();
        let newer_at = toc.find("Newer").unwrap();
        let older_at = toc.find("Older").unwrap();
        assert!(newer_at < older_at);
    }

    #[test]
    fn remove_deletes_the_file_and_reports_success() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("doomed", "Doomed")).unwrap();

        assert!(store.remove("doomed").unwrap());
        assert!(store.read("doomed").unwrap().is_none());
        assert!(!store.remove("doomed").unwrap());
    }

    #[test]
    fn remove_rebuilds_the_derived_files_when_the_cache_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        store.write(&memory("two", "Two")).unwrap();
        fs::remove_file(store.index_path()).unwrap();

        assert!(store.remove("one").unwrap());

        let names: Vec<String> = store
            .summaries()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(names, vec!["two".to_string()]);
        assert!(store.index_path().is_file());
    }

    #[test]
    fn remove_leaves_the_cache_untouched_when_the_name_is_absent_from_it() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("two", "Two")).unwrap();
        fs::write(
            store.dir().join("one.md"),
            memory("one", "One").to_markdown(),
        )
        .unwrap();

        assert!(store.remove("one").unwrap());
        let names: Vec<String> = store
            .summaries()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(names, vec!["two".to_string()]);
    }

    #[test]
    fn summaries_rebuild_when_index_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        store.write(&memory("two", "Two")).unwrap();

        fs::remove_file(store.index_path()).unwrap();
        let summaries = store.summaries().unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].name, "one");
        assert_eq!(summaries[1].name, "two");
        assert!(store.index_path().is_file());
    }

    #[test]
    fn summaries_rebuild_when_index_is_corrupt() {
        let _guard = crate::test_support::process_env_guard();
        let home = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, home.path());
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::write(store.index_path(), "{ not json").unwrap();

        let summaries = store.summaries().unwrap();
        assert_eq!(summaries.len(), 1);
        let text = fs::read_to_string(store.index_path()).unwrap();
        assert!(text.contains("\"version\": 2"));

        let entry = fs::read_dir(
            crate::infrastructure::paths::data_dir()
                .unwrap()
                .join("logs"),
        )
        .expect("logs dir exists")
        .next()
        .expect("a log file was written")
        .expect("readable entry");
        assert!(
            fs::read_to_string(entry.path())
                .unwrap()
                .contains("is corrupt")
        );

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn summaries_are_empty_without_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        assert_eq!(store.summaries().unwrap(), [] as [MemorySummary; 0]);
        assert!(!store.dir().exists());
    }

    #[test]
    fn point_read_propagates_parse_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        fs::write(store.dir().join("broken.md"), "not a memory").unwrap();

        let err = store.read("broken").unwrap_err();
        assert!(err.to_string().contains("failed to parse"));
    }

    #[test]
    fn write_tolerates_a_corrupt_sibling_and_indexes_the_parseable_files() {
        let _guard = crate::test_support::process_env_guard();
        let home = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, home.path());
        }

        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::write(store.dir().join("broken.md"), "not a memory").unwrap();

        store.write(&memory("two", "Two")).unwrap();
        let names: Vec<String> = store
            .summaries()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(names, vec!["one".to_string(), "two".to_string()]);

        fs::remove_file(store.index_path()).unwrap();
        let rebuilt: Vec<String> = store
            .summaries()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(rebuilt, vec!["one".to_string(), "two".to_string()]);
        assert!(store.read("broken").is_err());

        let entry = fs::read_dir(
            crate::infrastructure::paths::data_dir()
                .unwrap()
                .join("logs"),
        )
        .expect("logs dir exists")
        .next()
        .expect("a log file was written")
        .expect("readable entry");
        assert!(
            fs::read_to_string(entry.path())
                .unwrap()
                .contains("skipping unparseable memory file")
        );

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn sources_error_when_the_memory_path_is_not_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".usagi")).unwrap();
        fs::write(tmp.path().join(".usagi/memory"), "not a dir").unwrap();
        let store = MemoryStore::new(tmp.path());

        assert!(
            store
                .scan_sources_lenient()
                .err()
                .expect("a file cannot serve as the source directory")
                .to_string()
                .contains("failed to read")
        );
    }

    #[test]
    fn summaries_error_when_the_index_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::remove_file(store.index_path()).unwrap();
        fs::create_dir(store.index_path()).unwrap();

        assert!(
            store
                .summaries()
                .unwrap_err()
                .to_string()
                .contains("failed to read")
        );
    }

    #[test]
    fn read_propagates_parse_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        fs::write(store.dir().join("broken.md"), "not a memory").unwrap();

        let err = store.read("broken").unwrap_err();
        assert!(err.to_string().contains("failed to parse"));
    }

    #[test]
    fn read_errors_when_the_backing_file_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        fs::create_dir(store.dir().join("broken.md")).unwrap();

        assert!(
            store
                .read("broken")
                .unwrap_err()
                .to_string()
                .contains("failed to read")
        );
    }

    #[test]
    fn remove_errors_when_the_path_is_not_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        fs::create_dir(store.dir().join("weird.md")).unwrap();

        assert!(
            store
                .remove("weird")
                .unwrap_err()
                .to_string()
                .contains("failed to remove")
        );
    }

    #[test]
    fn the_lock_file_is_not_picked_up_as_a_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        let _guard = store.lock().unwrap();
        assert!(store.dir().join(".lock").is_file());
        assert_eq!(source_memories(&store).len(), 1);
    }

    #[test]
    fn sources_ignore_toc_index_and_non_markdown_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::write(store.dir().join("README.txt"), "ignore me").unwrap();

        assert_eq!(source_memories(&store).len(), 1);
    }

    #[test]
    fn sources_retain_the_parseable_memory_and_its_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        let sources = store.scan_sources_lenient().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].entry, memory("one", "One"));
        assert_eq!(sources[0].file, "one.md");
    }

    #[test]
    fn summaries_rebuild_when_a_memory_file_is_newer_than_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();

        let edited = memory("one", "Updated title");
        let path = store.dir().join("one.md");
        fs::write(&path, edited.to_markdown()).unwrap();

        set_mtime(&store.index_path(), 1_000);
        set_mtime(&path, 2_000);

        assert_eq!(store.summaries().unwrap()[0].title, "Updated title");
    }

    /// Two sources declaring the same name are ordered by their file name, so a
    /// duplicate lists deterministically instead of in directory order.
    #[test]
    fn sources_sharing_a_name_are_ordered_by_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        for file in ["second.md", "first.md"] {
            fs::write(store.dir().join(file), memory("dup", "Dup").to_markdown()).unwrap();
        }

        let files: Vec<String> = store
            .summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.file)
            .collect();

        assert_eq!(files, ["first.md", "second.md"]);
    }

    /// A memory file whose name disagrees with its `name` field is still
    /// reported by the file it lives in, through both the cached-index and the
    /// rebuild path.
    #[test]
    fn summaries_report_a_memory_file_that_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        fs::write(
            store.dir().join("authored-by-hand.md"),
            memory("declared-name", "Declared").to_markdown(),
        )
        .unwrap();

        let rebuilt = store.summaries().unwrap();
        assert_eq!(rebuilt[0].name, "declared-name");
        assert_eq!(rebuilt[0].file, "authored-by-hand.md");
        assert!(store.dir().join(&rebuilt[0].file).is_file());

        assert_eq!(store.summaries().unwrap(), rebuilt);
    }

    #[test]
    fn summaries_trust_a_fresh_memory_index_without_parsing_markdown() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        // The index stamped by `rebuild_derived` via `hash_entry_bytes` must
        // immediately validate as fresh against `source_fingerprint`.
        assert!(store.inner.load_fresh_index().unwrap().is_some());
        let mut cached = memory("one", "One").summary("one.md");
        cached.title = "Cached title".to_string();
        store.inner.write_index(&[cached]).unwrap();

        assert_eq!(store.summaries().unwrap()[0].title, "Cached title");
    }

    #[test]
    fn summaries_rebuild_after_same_count_memory_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        let mut cached = memory("one", "One").summary("one.md");
        cached.title = "Stale cache".to_string();
        store.inner.write_index(&[cached]).unwrap();
        fs::rename(store.dir().join("one.md"), store.dir().join("renamed.md")).unwrap();

        let summary = &store.summaries().unwrap()[0];
        assert_eq!(summary.name, "one");
        assert_eq!(summary.title, "One");
    }

    #[test]
    fn summaries_rebuild_after_same_count_memory_delete_and_add() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::remove_file(store.dir().join("one.md")).unwrap();
        fs::write(
            store.dir().join("two.md"),
            memory("two", "Two").to_markdown(),
        )
        .unwrap();

        assert_eq!(store.summaries().unwrap()[0].name, "two");
    }

    #[test]
    fn summaries_rebuild_after_same_size_memory_edit_with_coarse_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        let path = store.dir().join("one.md");
        set_mtime(&path, 1_000);
        let original_len = fs::metadata(&path).unwrap().len();

        fs::write(&path, memory("one", "Two").to_markdown()).unwrap();
        set_mtime(&path, 1_000);
        set_mtime(&store.index_path(), 1_000);

        assert_eq!(fs::metadata(&path).unwrap().len(), original_len);
        assert_eq!(store.summaries().unwrap()[0].title, "Two");
    }

    #[test]
    fn summaries_rebuild_after_memory_edit_with_preserved_older_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        let path = store.dir().join("one.md");

        fs::write(&path, memory("one", "Updated title").to_markdown()).unwrap();
        set_mtime(&path, 1_000);
        set_mtime(&store.index_path(), 2_000);

        assert_eq!(store.summaries().unwrap()[0].title, "Updated title");
    }

    #[test]
    fn summaries_rebuild_legacy_and_unknown_memory_fingerprint_metadata() {
        let _guard = crate::test_support::process_env_guard();
        let home = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, home.path());
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();

        for metadata in [
            r#"{"version":1,"memories":[]}"#,
            r#"{"version":2,"source_fingerprint":"md5:unknown","memories":[]}"#,
        ] {
            fs::write(store.index_path(), metadata).unwrap();
            assert_eq!(store.summaries().unwrap()[0].title, "One");
        }
        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn derived_toc_failures_commit_create_and_self_heal_on_reopen() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }

        for stage in [AtomicWriteStage::Write, AtomicWriteStage::Rename] {
            let tmp = tempfile::tempdir().unwrap();
            let store = MemoryStore::new(tmp.path());
            let created = memory("created", "Created");
            fail_next_atomic_write(&store.toc_path(), stage);

            let outcome = store.write(&created).unwrap();
            assert_eq!(outcome.derived, DerivedState::RebuildNeeded);
            assert_eq!(source_memories(&store), vec![created.clone()]);

            let reopened = MemoryStore::new(tmp.path());
            assert_eq!(reopened.read("created").unwrap(), Some(created.clone()));
            assert!(reopened.toc_path().is_file());
            assert_eq!(
                reopened.write(&created).unwrap().derived,
                DerivedState::Fresh
            );
            assert_eq!(source_memories(&reopened), vec![created]);
        }

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn derived_toc_failures_commit_update_and_retry_same_identity() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }

        for stage in [AtomicWriteStage::Write, AtomicWriteStage::Rename] {
            let tmp = tempfile::tempdir().unwrap();
            let store = MemoryStore::new(tmp.path());
            store.write(&memory("fact", "Old")).unwrap();
            let updated = memory("fact", "Updated");
            fail_next_atomic_write(&store.toc_path(), stage);

            let outcome = store.write(&updated).unwrap();
            assert_eq!(outcome.derived, DerivedState::RebuildNeeded);
            assert_eq!(source_memories(&store), vec![updated.clone()]);

            let reopened = MemoryStore::new(tmp.path());
            assert_eq!(reopened.read("fact").unwrap(), Some(updated.clone()));
            assert_eq!(
                reopened.write(&updated).unwrap().derived,
                DerivedState::Fresh
            );
            assert_eq!(source_memories(&reopened), vec![updated]);
        }

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn derived_toc_failures_commit_remove_and_retry_without_double_delete() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }

        for stage in [AtomicWriteStage::Write, AtomicWriteStage::Rename] {
            let tmp = tempfile::tempdir().unwrap();
            let store = MemoryStore::new(tmp.path());
            store.write(&memory("doomed", "Doomed")).unwrap();
            fail_next_atomic_write(&store.toc_path(), stage);

            let outcome = store.remove_with_outcome("doomed").unwrap();
            assert!(outcome.value);
            assert_eq!(outcome.derived, DerivedState::RebuildNeeded);
            assert_eq!(source_memories(&store), [] as [Memory; 0]);

            let reopened = MemoryStore::new(tmp.path());
            assert_eq!(reopened.summaries().unwrap(), [] as [MemorySummary; 0]);
            let retry = reopened.remove_with_outcome("doomed").unwrap();
            assert!(!retry.value);
            assert_eq!(retry.derived, DerivedState::Fresh);
        }

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn source_atomic_failure_returns_error_without_mutating_memory() {
        for stage in [AtomicWriteStage::Write, AtomicWriteStage::Rename] {
            let tmp = tempfile::tempdir().unwrap();
            let store = MemoryStore::new(tmp.path());
            let source = store.dir().join("fact.md");
            fail_next_atomic_write(&source, stage);
            assert!(store.write(&memory("fact", "Created")).is_err());
            assert_eq!(source_memories(&store), [] as [Memory; 0]);

            store.write(&memory("fact", "Old")).unwrap();
            fail_next_atomic_write(&source, stage);
            assert!(store.write(&memory("fact", "Updated")).is_err());
            assert_eq!(store.read("fact").unwrap().unwrap().title, "Old");
        }
    }

    #[test]
    fn next_mutation_rebuilds_index_and_toc_when_derived_was_already_dirty() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fail_next_atomic_write(&store.index_path(), AtomicWriteStage::Rename);
        assert_eq!(
            store.write(&memory("two", "Two")).unwrap().derived,
            DerivedState::RebuildNeeded
        );

        assert_eq!(
            store.write(&memory("three", "Three")).unwrap().derived,
            DerivedState::Fresh
        );
        let names: Vec<_> = store
            .summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, vec!["one", "three", "two"]);
        let toc = fs::read_to_string(store.toc_path()).unwrap();
        assert!(toc.contains("one.md"));
        assert!(toc.contains("two.md"));
        assert!(toc.contains("three.md"));

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn dirty_remove_rebuilds_and_failed_read_repair_returns_source_summaries() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fail_next_atomic_write(&store.toc_path(), AtomicWriteStage::Rename);
        store.write(&memory("two", "Two")).unwrap();

        assert_eq!(
            store.remove_with_outcome("one").unwrap().derived,
            DerivedState::Fresh
        );
        fail_next_atomic_write(&store.toc_path(), AtomicWriteStage::Rename);
        store.write(&memory("three", "Three")).unwrap();
        fail_next_atomic_write(&store.index_path(), AtomicWriteStage::Rename);
        let names: Vec<_> = store
            .summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, vec!["three", "two"]);

        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_and_reads_reject_symlinks_and_metadata_errors_without_mutation() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        let target = tmp.path().join("outside.md");
        fs::write(&target, memory("outside", "Outside").to_markdown()).unwrap();
        let path = store.dir().join("linked.md");
        symlink(&target, &path).unwrap();

        assert!(store.remove("linked").is_err());
        assert!(path.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!store.inner.derived_is_dirty());
        assert!(store.get("linked").is_err());
        assert!(store.summaries().is_err());

        let overlong = "a".repeat(255);
        assert!(store.remove(&overlong).is_err());
        assert!(store.write(&memory("MEMORY", "Reserved")).is_err());
        assert!(store.get("MEMORY").is_err());
        assert!(store.remove("MEMORY").is_err());

        fs::remove_file(&path).unwrap();
        store.write(&memory("valid", "Valid")).unwrap();
        fs::remove_file(store.toc_path()).unwrap();
        symlink(&target, store.toc_path()).unwrap();
        assert_eq!(
            store.write(&memory("valid", "Valid")).unwrap().derived,
            DerivedState::RebuildNeeded
        );
        fs::remove_file(store.toc_path()).unwrap();
        assert_eq!(store.summaries().unwrap().len(), 1);
        fs::remove_file(store.index_path()).unwrap();
        symlink(&target, store.index_path()).unwrap();
        assert!(store.summaries().is_err());
    }

    #[test]
    fn rejects_trailing_separators_and_case_insensitive_toc_names_without_creating_lock_or_dirty() {
        let _guard = crate::test_support::process_env_guard();
        let logs = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(crate::infrastructure::paths::DATA_DIR_ENV, logs.path());
        }
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        for bad in ["sub/", "sub/.", "a\\b", "memory", "Memory", "MeMoRy"] {
            assert!(store.write(&memory(bad, "bad")).is_err(), "{bad:?}");
            assert!(store.read(bad).is_err(), "{bad:?}");
            assert!(store.remove(bad).is_err(), "{bad:?}");
        }
        assert!(
            !store.dir().exists(),
            "rejected names must not create the store directory or lock file"
        );

        // An existing lowercase `memory.md` is ignored by source scans like `MEMORY.md`.
        // Remove the generated uppercase `MEMORY.md` first so case-insensitive
        // filesystems actually materialize a lowercase entry rather than reusing it.
        store.write(&memory("keep", "Keep")).unwrap();
        fs::remove_file(store.toc_path()).unwrap();
        fs::write(
            store.dir().join("memory.md"),
            memory("keep-shadow", "Shadow").to_markdown(),
        )
        .unwrap();
        let names: Vec<String> = store
            .summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(names, vec!["keep"]);

        // Removing a non-regular entry fails before scheduling a dirty rebuild,
        // while unlocked lenient reads skip the directory and keep healthy entries.
        fs::create_dir(store.dir().join("dir-entry.md")).unwrap();
        assert!(store.remove("dir-entry").is_err());
        assert!(!store.inner.derived_is_dirty());
        let lenient_names: Vec<String> = store
            .inner
            .source_summaries()
            .unwrap()
            .into_iter()
            .map(|summary| summary.name)
            .collect();
        assert_eq!(lenient_names, vec!["keep"]);
        assert_eq!(store.scan_sources_lenient().unwrap().len(), 1);
        unsafe {
            std::env::remove_var(crate::infrastructure::paths::DATA_DIR_ENV);
        }
    }

    #[test]
    fn summaries_rebuild_waits_for_store_lock_and_reuses_fresh_index_after_acquiring() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();
        fs::remove_file(store.index_path()).unwrap();

        let lock = store.lock().unwrap();
        let reader_root = tmp.path().to_path_buf();
        let (reached_lock_tx, reached_lock_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let reader_store = MemoryStore::new(&reader_root);
            reader_store
                .inner
                .summaries_with_lock_hook(Some(&mut || {
                    reached_lock_tx.send(()).unwrap();
                }))
                .unwrap()
        });
        // The reader has missed the unlocked cache check and is about to block
        // on `self.lock()`, which this thread still owns.
        reached_lock_rx.recv().unwrap();

        // While holding the lock, rebuild the index with a cached title so we can
        // observe that the waiting reader re-checks `load_fresh_index` under the
        // lock instead of performing a redundant rebuild.
        let mut cached = memory("one", "One").summary("one.md");
        cached.title = "Built Under Lock".to_string();
        store.inner.write_index(&[cached]).unwrap();
        drop(lock);

        let summaries = reader.join().unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].title, "Built Under Lock");
    }

    #[cfg(unix)]
    #[test]
    fn write_locked_and_lock_reject_symlink_targets_without_leaving_dirty_marker() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        fs::create_dir_all(store.dir()).unwrap();
        let outside = tmp.path().join("outside.md");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, store.dir().join("linked.md")).unwrap();

        assert!(store.write(&memory("linked", "Linked")).is_err());
        assert!(!store.inner.derived_is_dirty());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");

        let linked_root = tmp.path().join("linked-repo");
        let linked_store = MemoryStore::new(&linked_root);
        fs::create_dir_all(linked_store.dir().parent().unwrap()).unwrap();
        symlink(store.dir(), linked_store.dir()).unwrap();
        assert!(linked_store.lock().is_err());
    }

    #[test]
    fn render_toc_escapes_markdown_brackets_backslashes_newlines_and_link_destinations() {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let summary = MemorySummary {
            name: "note-a".into(),
            title: "Use [tags]\\here\nline2\rline3".into(),
            kind: MemoryType::Project,
            related: Vec::new(),
            file: "my (note) <1>.md".into(),
            created_at: now,
            updated_at: now,
        };
        let toc = render_toc(&[summary]);
        assert!(
            toc.contains(
                "- [Use \\[tags\\]\\\\here line2 line3](my%20%28note%29%20%3C1%3E.md) — project\n"
            ),
            "{toc}"
        );
    }

    #[test]
    fn load_fresh_index_treats_concurrent_delete_as_stale_and_surfaces_read_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.write(&memory("one", "One")).unwrap();

        // Missing file in fingerprint_or_stale (simulating delete between entry_files and open)
        // returns Ok(None) so callers fall back to locked rebuild instead of failing.
        let missing = store.dir().join("vanished.md");
        assert!(
            MarkdownStore::<MemoryEntry>::fingerprint_or_stale(vec![missing])
                .unwrap()
                .is_none()
        );

        // A non-NotFound I/O error (e.g. a directory masquerading as a .md file)
        // must still surface as Err rather than being masked as stale.
        let bogus_dir = store.dir().join("bogus.md");
        fs::create_dir(&bogus_dir).unwrap();
        assert!(MarkdownStore::<MemoryEntry>::fingerprint_or_stale(vec![bogus_dir]).is_err());
        assert!(store.inner.load_fresh_index().is_err());
    }
}
