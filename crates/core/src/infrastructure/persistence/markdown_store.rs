//! Shared persistence for markdown-source stores with a derived `index.json`.
//!
//! [`MarkdownStore`] owns the common mechanics for stores whose source of truth
//! is a directory of frontmatter markdown files and whose JSON index is only a
//! rebuildable metadata cache. It uses the entity's [`FrontmatterDoc`] format
//! and owns cancellable locking and derived-file repair. Store-specific code
//! supplies filename derivation, summary extraction, the on-disk index shape,
//! and extra derived artifacts such as memory's `MEMORY.md` table of contents.

use std::fs;
use std::io::Read;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::json_file;
use super::store_lock::StoreLock;
use crate::domain::frontmatter::FrontmatterDoc;
use crate::infrastructure::error_log::ErrorLog;
use crate::infrastructure::store::{DerivedState, MutationOutcome};

/// Filename of the derived metadata cache shared by markdown-backed stores.
/// Kept out of git by usagi's ignore rules.
pub(crate) const INDEX_FILE: &str = "index.json";
const DIRTY_FILE: &str = ".derived-dirty";
pub(crate) const INDEX_FORMAT_VERSION: u32 = 2;
const FINGERPRINT_ALGORITHM: &str = "sha256";

/// A parsed entry together with the exact source file that supplied it.
///
/// Summaries report this file name rather than the canonical name derived from
/// the entry's own fields, so a reader is never handed a path that does not
/// exist. The two names differ whenever a source was written outside the store
/// or its title changed since the last write.
pub(crate) struct MarkdownSource<T> {
    pub entry: T,
    pub file: String,
}

/// The file name a summary reports for the source at `path`.
pub(crate) fn source_file_name(path: &Path) -> Result<String> {
    Ok(path
        .file_name()
        .and_then(|name| name.to_str())
        .context(format!("source filename is not UTF-8: {}", path.display()))?
        .to_owned())
}

/// Store-specific behavior for one kind of markdown entry.
pub(crate) trait MarkdownEntry: Sync {
    type Entry: FrontmatterDoc + Send;
    type Summary: Clone + Serialize + DeserializeOwned + Send + Sync;
    type IndexFile: DeserializeOwned;
    type IndexFileRef<'a>: Serialize
    where
        Self: 'a;

    /// Human-readable singular name used in error-log messages.
    const NAME: &'static str;

    fn is_entry_file(path: &Path) -> bool;
    fn file_name(entry: &Self::Entry) -> Result<String>;
    /// Build a summary for `entry`, reported as living in the source `file`.
    fn summary(entry: &Self::Entry, file: &str) -> Self::Summary;
    /// Order sources by the store's identity, then by file name so a duplicated
    /// identity still lists deterministically rather than in directory order.
    fn sort_sources(sources: &mut [MarkdownSource<Self::Entry>]);
    fn index_parts(index: Self::IndexFile) -> (u32, String, Vec<Self::Summary>);
    fn index_file_ref<'a>(
        summaries: &'a [Self::Summary],
        source_fingerprint: &'a str,
    ) -> Self::IndexFileRef<'a>;

    /// Write extra derived files (such as a table of contents) after
    /// `index.json`.
    fn write_extra_derived(dir: &Path, summaries: &[Self::Summary]) -> Result<()>;
}

pub(crate) struct MarkdownIndex<E: MarkdownEntry> {
    version: u32,
    source_fingerprint: String,
    summaries: Vec<E::Summary>,
}

/// Common markdown + derived-index persistence rooted at one store directory.
pub(crate) struct MarkdownStore<E: MarkdownEntry> {
    dir: PathBuf,
    lock_cancellation: Option<Arc<AtomicBool>>,
    _entry: PhantomData<E>,
}

impl<E: MarkdownEntry> MarkdownStore<E> {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            lock_cancellation: None,
            _entry: PhantomData,
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn with_lock_cancellation(mut self, cancelled: Arc<AtomicBool>) -> Self {
        self.lock_cancellation = Some(cancelled);
        self
    }

    pub(crate) fn lock(&self) -> Result<StoreLock> {
        ensure_not_symlink(&self.dir)?;
        StoreLock::acquire_cancellable(self.dir(), || {
            self.lock_cancellation
                .as_ref()
                .is_some_and(|cancelled| cancelled.load(Ordering::Acquire))
        })
    }

    pub(crate) fn index_path(&self) -> PathBuf {
        self.dir.join(INDEX_FILE)
    }

    fn dirty_path(&self) -> PathBuf {
        self.dir.join(DIRTY_FILE)
    }

    fn is_cancelled(&self) -> bool {
        self.lock_cancellation
            .as_ref()
            .is_some_and(|cancelled| cancelled.load(Ordering::Acquire))
    }

    /// Read parseable entries with their exact source filenames, logging and
    /// skipping unreadable or corrupt siblings so healthy entries remain
    /// available on unlocked read paths.
    pub(crate) fn scan_sources_lenient(&self) -> Result<Vec<MarkdownSource<E::Entry>>> {
        let mut sources = self.filter_map_sources_lenient(Some)?;
        E::sort_sources(&mut sources);
        Ok(sources)
    }

    /// Project each parsed file on its worker so a summary-only scan can drop
    /// the body before reading the next file. The caller orders the results.
    pub(crate) fn filter_map_sources_lenient<T: Send>(
        &self,
        project: impl Fn(MarkdownSource<E::Entry>) -> Option<T> + Sync,
    ) -> Result<Vec<T>> {
        use rayon::prelude::*;

        // Defer logging until after the cancellation check, while dropping
        // unmatched entries on the worker without keeping a slot for them.
        enum Scanned<T> {
            Match(T),
            Unparseable(PathBuf, anyhow::Error),
        }

        let parsed: Vec<_> = self
            .entry_files()?
            .into_par_iter()
            .filter_map(|path| {
                if self.is_cancelled() {
                    return None;
                }
                match self.read_existing_path(&path) {
                    Ok(entry) => source_file_name(&path)
                        .map(|file| project(MarkdownSource { entry, file }).map(Scanned::Match))
                        .transpose(),
                    Err(e) => Some(Ok(Scanned::Unparseable(path, e))),
                }
            })
            .collect();
        if self.is_cancelled() {
            return Ok(Vec::new());
        }

        let mut sources = Vec::with_capacity(parsed.len());
        for item in parsed {
            match item? {
                Scanned::Match(value) => sources.push(value),
                Scanned::Unparseable(path, e) => ErrorLog::record(&format!(
                    "skipping unparseable {} file {}: {e:#}",
                    E::NAME,
                    path.display()
                )),
            }
        }
        Ok(sources)
    }

    /// Paths of every regular, non-symlink source markdown file in the
    /// directory. Empty when the directory does not exist. Individual symlinks
    /// or non-regular siblings are logged and skipped instead of disabling the
    /// whole store.
    pub(crate) fn entry_files(&self) -> Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => {
                ensure_not_symlink(&self.dir)?;
                entries
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if path_is_genuinely_missing(&self.dir)? {
                    return Ok(Vec::new());
                }
                return Err(e).context(format!("failed to read {}", self.dir.display()));
            }
            Err(e) => return Err(e).context(format!("failed to read {}", self.dir.display())),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry =
                entry.context(format!("failed to read an entry in {}", self.dir.display()))?;
            let path = entry.path();
            if E::is_entry_file(&path) && is_regular_entry_file(E::NAME, &path) {
                files.push(path);
            }
        }
        Ok(files)
    }

    /// Compute a deterministic identity for the complete source set.
    ///
    /// Each entry contributes its UTF-8 file name and exact bytes, both framed
    /// with fixed-width lengths. Sorting names makes the result independent of
    /// directory iteration order. Reading bytes (rather than metadata) catches
    /// preserved/coarse mtimes and same-size edits.
    fn source_fingerprint(mut files: Vec<PathBuf>) -> Result<String> {
        files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
        let mut hasher = Sha256::new();
        for path in files {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context(format!("source filename is not UTF-8: {}", path.display()))?;
            let mut file = match fs::File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(error).context(format!("failed to read {}", path.display()));
                }
                Err(error) => {
                    ErrorLog::record(&format!(
                        "skipping unreadable {} file {}: {error}",
                        E::NAME,
                        path.display()
                    ));
                    continue;
                }
            };
            let name = name.as_bytes();
            hasher.update((name.len() as u64).to_be_bytes());
            hasher.update(name);
            let length = file
                .metadata()
                .context(format!("failed to inspect {}", path.display()))?
                .len();
            hasher.update(length.to_be_bytes());
            let mut buffer = [0_u8; 16 * 1024];
            loop {
                let read = file
                    .read(&mut buffer)
                    .context(format!("failed to read {}", path.display()))?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
            }
        }
        Ok(finalize_fingerprint(hasher))
    }

    /// Scan every markdown entry once, computing parsed entries and the
    /// fingerprint from the exact same bytes so `index.json` can never stamp a
    /// newer file's digest over older parsed metadata.
    ///
    /// Processes one file at a time so raw file bytes are hashed, parsed, and
    /// immediately dropped rather than buffered simultaneously alongside every
    /// parsed entry body.
    fn scan_sources_with_fingerprint(&self) -> Result<(Vec<MarkdownSource<E::Entry>>, String)> {
        let mut files = self.entry_files()?;
        files.sort_by(|left, right| left.file_name().cmp(&right.file_name()));

        let mut hasher = Sha256::new();
        let mut sources = Vec::with_capacity(files.len());
        for path in files {
            let file = source_file_name(&path)?;
            let Some(bytes) = read_regular_entry_bytes(E::NAME, &path) else {
                continue;
            };
            hash_entry_bytes(&mut hasher, &file, &bytes);
            let parsed = std::str::from_utf8(&bytes)
                .map_err(anyhow::Error::new)
                .and_then(|text| E::Entry::from_markdown(text).map_err(anyhow::Error::new))
                .with_context(|| format!("failed to parse {}", path.display()));
            drop(bytes);
            match parsed {
                Ok(entry) => sources.push(MarkdownSource { entry, file }),
                Err(error) => ErrorLog::record(&format!(
                    "skipping unparseable {} file {}: {error:#}",
                    E::NAME,
                    self.dir.join(&file).display()
                )),
            }
        }
        E::sort_sources(&mut sources);
        Ok((sources, finalize_fingerprint(hasher)))
    }

    // Takes `&self` for call-site consistency with the store's other methods
    // even though it only needs `path` and `E`.
    #[allow(clippy::unused_self)] // trait 実装と署名を揃えるため、`self` を取る。
    pub(crate) fn read_existing_path(&self, path: &Path) -> Result<E::Entry> {
        ensure_not_symlink(path)?;
        let text =
            fs::read_to_string(path).context(format!("failed to read {}", path.display()))?;
        E::Entry::from_markdown(&text)
            .with_context(|| format!("failed to parse {}", path.display()))
    }

    pub(crate) fn write_markdown(&self, entry: &E::Entry, markdown: &str) -> Result<PathBuf> {
        ensure_not_symlink(&self.dir)?;
        fs::create_dir_all(&self.dir)
            .context(format!("failed to create {}", self.dir.display()))?;
        let target = self.dir.join(E::file_name(entry)?);
        ensure_not_symlink(&target)?;
        json_file::write_text_atomic(&target, markdown)?;
        Ok(target)
    }

    /// Durably schedule a rebuild before changing source Markdown. A crash at
    /// any later point leaves enough information for the next reader to repair
    /// derived files from the source state that actually reached disk.
    pub(crate) fn mark_derived_dirty(&self) -> Result<()> {
        ensure_not_symlink(&self.dir)?;
        fs::create_dir_all(&self.dir)
            .context(format!("failed to create {}", self.dir.display()))?;
        let dirty = self.dirty_path();
        ensure_not_symlink(&dirty)?;
        json_file::write_text_atomic(&dirty, "rebuild from markdown\n")
    }

    /// Convert a derived refresh result into the outcome of an already
    /// committed source mutation. Derived errors are logged and retained as a
    /// dirty marker; they never masquerade as an unapplied source error.
    pub(crate) fn finish_committed<T>(&self, value: T, refresh: Result<()>) -> MutationOutcome<T> {
        let refresh = refresh.and_then(|()| self.clear_derived_dirty());
        MutationOutcome::new(value, committed_derived_state(E::NAME, refresh))
    }

    /// Repair a previously scheduled rebuild while the caller holds the store
    /// lock. Missing markers make this a no-op.
    pub(crate) fn repair_derived_locked(&self) -> Result<()> {
        if !self.derived_is_dirty() {
            return Ok(());
        }
        self.rebuild_derived()?;
        self.clear_derived_dirty()
    }

    /// Readers keep committed source available when a scheduled rebuild fails.
    pub(crate) fn repair_derived_best_effort(&self) {
        if !self.derived_is_dirty() {
            return;
        }
        let repair = self.lock().and_then(|_lock| self.repair_derived_locked());
        Self::log_repair_failure(repair);
    }

    fn log_repair_failure(repair: Result<()>) {
        if let Err(error) = repair {
            ErrorLog::record(&format!(
                "{} derived rebuild remains scheduled after read: {error:#}",
                E::NAME
            ));
        }
    }

    pub(crate) fn derived_is_dirty(&self) -> bool {
        fs::symlink_metadata(self.dirty_path()).is_ok()
    }

    fn clear_derived_dirty(&self) -> Result<()> {
        let dirty = self.dirty_path();
        ensure_not_symlink(&dirty)?;
        match fs::remove_file(&dirty) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context(format!(
                "failed to clear derived rebuild marker {}",
                dirty.display()
            )),
        }
    }

    /// Metadata summaries for every entry. The index is used only when it is
    /// parseable and fresh relative to the markdown files.
    pub(crate) fn summaries(&self) -> Result<Vec<E::Summary>> {
        self.summaries_with_lock_hook(None)
    }

    pub(crate) fn summaries_with_lock_hook(
        &self,
        before_lock: Option<&mut dyn FnMut()>,
    ) -> Result<Vec<E::Summary>> {
        if let Some(index) = self.load_fresh_index()? {
            return Ok(index.summaries);
        }
        if !self.dir.exists() {
            return self.source_summaries();
        }
        if let Some(hook) = before_lock {
            hook();
        }
        let _lock = self.lock()?;
        if let Some(index) = self.load_fresh_index()? {
            return Ok(index.summaries);
        }
        self.rebuild_derived()
    }

    /// Build summaries directly from source without publishing derived files.
    pub(crate) fn source_summaries(&self) -> Result<Vec<E::Summary>> {
        Ok(self
            .scan_sources_lenient()?
            .iter()
            .map(|source| E::summary(&source.entry, &source.file))
            .collect())
    }

    /// Write the sorted summaries to `index.json` with a precomputed source
    /// fingerprint.
    fn write_index_with_fingerprint(
        &self,
        summaries: &[E::Summary],
        fingerprint: &str,
    ) -> Result<()> {
        ensure_not_symlink(&self.dir)?;
        fs::create_dir_all(&self.dir)
            .context(format!("failed to create {}", self.dir.display()))?;
        let index_path = self.index_path();
        ensure_not_symlink(&index_path)?;
        let index = E::index_file_ref(summaries, fingerprint);
        json_file::write_atomic_cache(&self.dir, &index_path, &index)
    }

    /// Write the sorted summaries to `index.json` as a rebuildable cache.
    #[cfg(test)]
    pub(crate) fn write_index(&self, summaries: &[E::Summary]) -> Result<()> {
        let fingerprint = Self::source_fingerprint(self.entry_files()?)?;
        self.write_index_with_fingerprint(summaries, &fingerprint)
    }

    /// Rebuild all derived files from the complete markdown source set, so an
    /// unrelated manual edit cannot be hidden behind a newly stamped identity.
    pub(crate) fn rebuild_derived(&self) -> Result<Vec<E::Summary>> {
        let (sources, fingerprint) = self.scan_sources_with_fingerprint()?;
        let summaries: Vec<E::Summary> = sources
            .iter()
            .map(|source| E::summary(&source.entry, &source.file))
            .collect();
        self.write_index_with_fingerprint(&summaries, &fingerprint)?;
        E::write_extra_derived(&self.dir, &summaries)?;
        Ok(summaries)
    }

    pub(crate) fn fingerprint_or_stale(files: Vec<PathBuf>) -> Result<Option<String>> {
        match Self::source_fingerprint(files) {
            Ok(fingerprint) => Ok(Some(fingerprint)),
            Err(error) if is_not_found(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Load `index.json` only when it is fresh relative to the markdown files.
    /// A missing, unreadable, corrupt, legacy, unknown-version, or identity-
    /// mismatched cache returns `None` so callers rebuild from markdown.
    pub(crate) fn load_fresh_index(&self) -> Result<Option<MarkdownIndex<E>>> {
        let Some(index) = self.load_index()? else {
            return Ok(None);
        };
        let files = self.entry_files()?;
        if index.version != INDEX_FORMAT_VERSION
            || !valid_fingerprint(&index.source_fingerprint)
            || Self::fingerprint_or_stale(files)?.as_deref()
                != Some(index.source_fingerprint.as_str())
        {
            return Ok(None);
        }
        Ok(Some(index))
    }

    /// Load `index.json`, returning `None` when it is missing or corrupt. A
    /// present-but-corrupt cache is recoverable but logged before rebuilding.
    fn load_index(&self) -> Result<Option<MarkdownIndex<E>>> {
        let index_path = self.index_path();
        ensure_not_symlink(&index_path)?;
        let text = match fs::read_to_string(&index_path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).context(format!("failed to read {}", index_path.display()));
            }
        };
        ensure_not_symlink(&self.dir)?;
        match serde_json::from_str::<E::IndexFile>(&text) {
            Ok(index) => {
                let (version, source_fingerprint, summaries) = E::index_parts(index);
                Ok(Some(MarkdownIndex {
                    version,
                    source_fingerprint,
                    summaries,
                }))
            }
            Err(e) => {
                ErrorLog::record(&format!(
                    "{} index {} is corrupt; rebuilding from markdown: {e}",
                    E::NAME,
                    index_path.display()
                ));
                Ok(None)
            }
        }
    }
}

/// Keep the success/error branch outside the generic store implementation so
/// every entry/value instantiation uses the same behavior and coverage.
fn committed_derived_state(entry_name: &str, refresh: Result<()>) -> DerivedState {
    match refresh {
        Ok(()) => DerivedState::Fresh,
        Err(error) => {
            ErrorLog::record(&format!(
                "{entry_name} source committed but derived refresh failed; rebuild remains scheduled: {error:#}"
            ));
            DerivedState::RebuildNeeded
        }
    }
}

/// Return true only when a missing path reaches an existing real-directory
/// ancestor. Encountering a symlink or non-directory first is ambiguous (most
/// importantly, a dangling symlink) and must not be treated as an empty store.
fn path_is_genuinely_missing(path: &Path) -> Result<bool> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                return Ok(metadata.is_dir() && !metadata.file_type().is_symlink());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .context(format!("failed to inspect ancestor {}", ancestor.display()));
            }
        }
    }
    Ok(false)
}

pub(crate) fn ensure_not_symlink(path: &Path) -> Result<()> {
    anyhow::ensure!(
        !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()),
        "failed to read {}: refusing to follow symlink",
        path.display()
    );
    Ok(())
}

fn is_regular_entry_file(entry_name: &str, path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            ErrorLog::record(&format!(
                "skipping symlink {entry_name} file {}",
                path.display()
            ));
            false
        }
        Ok(metadata) if !metadata.is_file() => {
            ErrorLog::record(&format!(
                "skipping non-regular {entry_name} entry {}",
                path.display()
            ));
            false
        }
        Ok(_) => true,
        Err(error) => {
            ErrorLog::record(&format!(
                "skipping unreadable {entry_name} entry {}: {error}",
                path.display()
            ));
            false
        }
    }
}

fn read_regular_entry_bytes(entry_name: &str, path: &Path) -> Option<Vec<u8>> {
    if !is_regular_entry_file(entry_name, path) {
        return None;
    }
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            ErrorLog::record(&format!(
                "skipping unreadable {entry_name} file {}: {error}",
                path.display()
            ));
            None
        }
    }
}

fn hash_entry_bytes(hasher: &mut Sha256, name: &str, bytes: &[u8]) {
    let name = name.as_bytes();
    hasher.update((name.len() as u64).to_be_bytes());
    hasher.update(name);
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn finalize_fingerprint(hasher: Sha256) -> String {
    let digest = hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut output, byte| {
            use std::fmt::Write as _;
            let _ = write!(output, "{byte:02x}");
            output
        });
    format!("{FINGERPRINT_ALGORITHM}:{digest}")
}

fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(crate) fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn relative_path_without_an_existing_ancestor_is_not_genuinely_missing() {
        assert!(!path_is_genuinely_missing(Path::new("")).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_ancestor_is_not_treated_as_a_missing_store() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let unreadable = tmp.path().join("unreadable");
        fs::create_dir(&unreadable).unwrap();
        let original = fs::metadata(&unreadable).unwrap().permissions();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

        let error = path_is_genuinely_missing(&unreadable.join("store/index.json")).unwrap_err();

        fs::set_permissions(&unreadable, original).unwrap();
        assert!(error.to_string().contains("failed to inspect ancestor"));
    }

    #[cfg(unix)]
    #[test]
    fn regular_entry_helpers_skip_missing_symlinks_directories_and_unreadable_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.md");
        fs::write(&target, "hello").unwrap();
        let link = tmp.path().join("link.md");
        symlink(&target, &link).unwrap();
        let dir = tmp.path().join("dir.md");
        fs::create_dir(&dir).unwrap();
        let missing = tmp.path().join("missing.md");
        let unreadable = tmp.path().join("unreadable.md");
        fs::write(&unreadable, "secret").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

        assert_eq!(
            read_regular_entry_bytes("memory", &target),
            Some(b"hello".to_vec())
        );
        assert_eq!(read_regular_entry_bytes("memory", &link), None);
        assert_eq!(read_regular_entry_bytes("memory", &dir), None);
        assert_eq!(read_regular_entry_bytes("memory", &missing), None);
        assert_eq!(read_regular_entry_bytes("memory", &unreadable), None);

        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
    }
}
