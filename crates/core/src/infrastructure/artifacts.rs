//! Session-generated files and immutable, workspace-local artifact archives.
//!
//! Archives are independent of session worktrees and never removed by session
//! teardown. Failed snapshots leave the original artifacts intact.

use std::collections::{BTreeMap, BTreeSet};

mod publish;
pub use publish::{Publication, publish};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crate::domain::presentation_text::presentation_character_is_safe;
use crate::domain::workspace_layout::{SESSIONS_DIR, STATE_DIR};

/// Reserved session artifact directory, also used below `.usagi` for archives.
pub const ARTIFACTS_DIR: &str = "artifacts";
/// Optional list of user-facing paths relative to the artifact directory.
pub const ARTIFACT_INDEX: &str = ".index.json";
const MAX_INDEX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 64;
const MAX_ASSETS: usize = 256;

fn invalid() -> io::Error {
    io::Error::other(
        "artifacts contain an unsafe path, unsupported entry, or exceed traversal limits",
    )
}

/// Create a real directory, refusing links and other occupied entries.
fn directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        Err(error) => Err(error),
    }
}

/// Prepare the session's ignored artifact directory without replacing user files.
///
/// # Errors
/// Returns an error if the directory cannot be created safely or written.
pub fn prepare(session: &Path) -> io::Result<()> {
    let root = session.join(ARTIFACTS_DIR);
    directory(&root)?;
    write_new(
        &root.join(".gitignore"),
        b"# Generated artifacts are retained separately from Git.\n*\n",
    )
}

fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(bytes),
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_file() =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Prepare a newly created session before its setup commands run.
///
/// # Errors
/// Returns an error if the ignored directories or initial index cannot be created.
pub fn prepare_session(session: &Path) -> io::Result<()> {
    prepare(session)?;
    let work = session.join(".work");
    directory(&work)?;
    write_new(&work.join(".gitignore"), b"*\n")?;
    write_new(&session.join(ARTIFACTS_DIR).join(ARTIFACT_INDEX), b"[]\n")
}

#[derive(Default)]
struct Inventory {
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
    visited: usize,
}

/// Walk bounded, regular artifact files only. Symlinks and special files are
/// refused instead of dereferenced or silently lost during archiving.
fn walk(directory: &File, relative: &Path, inventory: &mut Inventory) -> io::Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat};
    if relative.components().count() > MAX_DEPTH {
        return Err(invalid());
    }
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        inventory.visited += 1;
        if inventory.visited > MAX_ENTRIES {
            return Err(invalid());
        }
        if relative.as_os_str().is_empty() && name.to_bytes() == b".gitignore" {
            continue;
        }
        let path = relative.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let stat = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                let child = File::from(openat(directory, name, flags, Mode::empty())?);
                walk(&child, &path, inventory)?;
                inventory.directories.insert(path);
            }
            FileType::RegularFile if path.components().count() <= MAX_DEPTH => {
                inventory.files.insert(path);
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

fn directory_inventory(directory: &File) -> io::Result<Inventory> {
    let mut result = Inventory::default();
    walk(directory, Path::new(""), &mut result)?;
    Ok(result)
}

/// Discover bounded regular files relative to one artifact directory.
///
/// # Errors
/// Refuses links, special entries, inaccessible files, and traversal limits.
pub fn files(root: &Path) -> io::Result<Vec<PathBuf>> {
    match open_relative(root, Path::new("")) {
        Ok(directory) => Ok(directory_inventory(&directory)?.files.into_iter().collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Discover the deliverables offered in the sidebar, finder, and search.
/// An explicit index curates entry points without listing their supporting
/// assets. Older directories keep their readable documents and images visible.
/// Archiving and external-view copies continue to use [`files`] to retain assets.
///
/// # Errors
/// Refuses unsafe files, invalid indexes, and the same traversal limits as files.
pub fn presented_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    Ok(presented_entries(root)?.into_keys().collect())
}

type Index = BTreeMap<PathBuf, Entry>;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum Entry {
    Path(PathBuf),
    Review(Review),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<PathBuf>,
    purpose: String,
    #[serde(default)]
    assets: Vec<PathBuf>,
}

impl Entry {
    fn path(&self) -> &Path {
        match self {
            Self::Path(path) => path,
            Self::Review(review) => &review.path,
        }
    }
}

fn presented_entries(root: &Path) -> io::Result<Index> {
    let available = files(root)?;
    let mut index = load_index(root)?;
    Ok(available
        .into_iter()
        .filter(|p| displayable_path(p))
        .filter_map(|path| {
            let entry = match &mut index {
                Some(entries) => entries.remove(&path)?,
                None if legacy_deliverable(&path) => Entry::Path(path.clone()),
                None => return None,
            };
            Some((path, entry))
        })
        .collect())
}

fn load_index(root: &Path) -> io::Result<Option<Index>> {
    match open_relative(root, Path::new(ARTIFACT_INDEX)) {
        Ok(mut file) if file.metadata()?.is_file() => read_index(&mut file).map(Some),
        Ok(_) => Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn valid_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| {
        text.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
            && text.chars().all(presentation_character_is_safe)
    })
}

fn valid_purpose(purpose: &str) -> bool {
    !purpose.trim().is_empty()
        && purpose.len() <= 512
        && purpose.chars().all(presentation_character_is_safe)
}

/// Read only explicitly published paths. Pin the workspace directory and refuse
/// symlink traversal through the session container or any artifact directory.
///
/// # Errors
/// Returns an error for an inaccessible, unsafe or malformed artifact index.
pub fn indexed_session_files(
    workspace: &Path,
    session: &str,
    limit: usize,
) -> io::Result<Vec<String>> {
    if session.is_empty() || session == "." || session == ".." || session.contains('/') {
        return Err(invalid());
    }
    let prefix = Path::new(STATE_DIR)
        .join(SESSIONS_DIR)
        .join(session)
        .join(ARTIFACTS_DIR);
    let mut index = match open_relative(workspace, &prefix.join(ARTIFACT_INDEX)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    if !index.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut paths = Vec::new();
    for relative in read_index(&mut index)?.into_keys() {
        if paths.len() >= limit {
            break;
        }
        let Ok(file) = open_relative(workspace, &prefix.join(&relative)) else {
            continue;
        };
        if file.metadata()?.is_file() {
            paths.push(relative.to_string_lossy().into_owned());
        }
    }
    Ok(paths)
}

fn read_index(input: &mut dyn Read) -> io::Result<Index> {
    let mut bytes = Vec::new();
    input.take(MAX_INDEX_BYTES + 1).read_to_end(&mut bytes)?;
    let entries: Vec<Entry> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_INDEX_BYTES || entries.len() > MAX_ENTRIES {
        return Err(invalid());
    }
    let mut result = Index::new();
    for entry in entries {
        let path = entry.path();
        if !valid_path(path)
            || path.components().count() > MAX_DEPTH
            || path == Path::new(ARTIFACT_INDEX)
            || path == Path::new(".gitignore")
        {
            return Err(invalid());
        }
        if let Entry::Review(review) = &entry
            && (!valid_purpose(&review.purpose)
                || review.assets.len() > MAX_ASSETS
                || review.assets.iter().any(|asset| {
                    !valid_path(asset)
                        || path.components().count() - 1 + asset.components().count() > MAX_DEPTH
                }))
        {
            return Err(invalid());
        }
        result.insert(path.to_owned(), entry);
    }
    Ok(result)
}

fn displayable_path(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.chars().all(presentation_character_is_safe))
}

fn legacy_deliverable(path: &Path) -> bool {
    if path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy();
        name.starts_with('.')
            || matches!(
                name.as_ref(),
                "assets" | "logs" | "tmp" | "cache" | "node_modules" | "target"
            )
    }) {
        return false;
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "md" | "txt"
                    | "html"
                    | "htm"
                    | "pdf"
                    | "csv"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "svg"
            )
        })
}

/// Recheck a selection against the manifest in the pinned workspace or session
/// just before constructing a native viewer copy. Supporting files need not be
/// listed; only the document the human opens must be a published entry point.
///
/// # Errors
/// Returns an error if the manifest cannot be safely opened or decoded.
pub fn published_selection(root: &File, directory: &Path, selected: &Path) -> io::Result<bool> {
    Ok(selected_entry(root, directory, selected)?.is_some())
}

/// Resolve the supporting files for a currently published document in one
/// manifest read. Legacy documents keep their original relative references.
///
/// # Errors
/// Rejects unreadable manifests and unsafe directories.
pub fn published_document_files(
    root: &File,
    directory: &Path,
    selected: &Path,
) -> io::Result<Option<Vec<PathBuf>>> {
    let pinned = open_from_directory(root.try_clone()?, directory)?;
    match selected_entry(&pinned, Path::new(""), selected)? {
        Some(Entry::Path(_)) => Ok(Some(
            directory_inventory(&pinned)?.files.into_iter().collect(),
        )),
        Some(Entry::Review(review)) => {
            let parent = selected.parent().ok_or_else(invalid)?;
            Ok(Some(review.assets.iter().map(|p| parent.join(p)).collect()))
        }
        None => Ok(None),
    }
}

fn selected_entry(root: &File, directory: &Path, selected: &Path) -> io::Result<Option<Entry>> {
    match open_from_directory(root.try_clone()?, &directory.join(ARTIFACT_INDEX)) {
        Ok(mut file) if file.metadata()?.is_file() => Ok(read_index(&mut file)?.remove(selected)),
        Ok(_) => Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(legacy_deliverable(selected).then(|| Entry::Path(selected.to_owned())))
        }
        Err(error) => Err(error),
    }
}

// Open through directory descriptors so swapped intermediate symlinks cannot
// redirect an archive read out of the session while teardown is in progress.
fn open_relative(root: &Path, relative: &Path) -> io::Result<File> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    open_from_directory(directory, relative)
}

fn open_from_directory(mut directory: File, relative: &Path) -> io::Result<File> {
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        let name = CString::new(name.as_bytes()).map_err(|_| invalid())?;
        let flags = libc::O_RDONLY
            | libc::O_NONBLOCK
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if components.peek().is_some() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: the directory descriptor is live and name is NUL terminated.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ownership of the newly opened descriptor transfers once.
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}

/// Snapshot all artifact files before removing a session. Published snapshots
/// have unique names, so retries and reused session names never overwrite data.
/// `session` has already passed the daemon's canonical teardown fence.
///
/// # Errors
/// Refuses unsafe entries, invalid session layouts, and incomplete copies.
pub fn archive(session: &Path) -> io::Result<Option<PathBuf>> {
    let source = session.join(ARTIFACTS_DIR);
    let entries = files(&source)?;
    if entries.is_empty()
        || (entries.as_slice() == [Path::new(ARTIFACT_INDEX)]
            && load_index(&source)
                .is_ok_and(|index| index.is_some_and(|entries| entries.is_empty())))
    {
        return Ok(None);
    }
    let container = session.parent().ok_or_else(invalid)?;
    let state = container.parent().ok_or_else(invalid)?;
    if container.file_name() != Some(SESSIONS_DIR.as_ref())
        || state.file_name() != Some(STATE_DIR.as_ref())
    {
        return Err(invalid());
    }
    let name = session.file_name().ok_or_else(invalid)?;
    let archives = state.join(ARTIFACTS_DIR);
    directory(&archives)?;
    prepare(state)?;
    File::open(state)?.sync_all()?;
    let owner = archives.join(name);
    directory(&owner)?;
    File::open(&archives)?.sync_all()?;
    let id = uuid::Uuid::new_v4().to_string();
    let staging = owner.join(format!(".partial-{id}"));
    fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let published = owner.join(id);
    let result = (|| {
        for relative in entries {
            let destination = staging.join(&relative);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(destination.parent().ok_or_else(invalid)?)?;
            let input = open_relative(session, &Path::new(ARTIFACTS_DIR).join(&relative))?;
            copy_regular(input, &destination)?;
        }
        sync_directories(&staging)?;
        fs::rename(&staging, &published)?;
        File::open(&owner)?.sync_all()?;
        Ok(Some(published))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(staging);
    }
    result
}

/// Preserve artifacts before removal, allowing explicit force to discard them
/// when archiving fails. Report that loss before the caller removes the tree.
///
/// # Errors
/// Returns an archive error with recovery guidance unless `force` is set.
pub fn archive_before_removal(session: &Path, force: bool, warn: &dyn Fn(&str)) -> io::Result<()> {
    match archive(session) {
        Ok(_) => Ok(()),
        Err(error) if force => {
            warn(&format!(
                "artifact archive failed for {}: {error}; forced removal will discard unarchived artifacts",
                session.display()
            ));
            Ok(())
        }
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "artifact archive failed: {error}; use --force to remove the session and discard unarchived artifacts"
            ),
        )),
    }
}

fn copy_regular(mut input: File, destination: &Path) -> io::Result<()> {
    if !input.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)?;
    io::copy(&mut input, &mut output)?;
    output.sync_all()
}

fn sync_directories(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_directories(&entry.path())?;
        }
    }
    File::open(root)?.sync_all()
}

/// Paths offered by the artifact list, relative to its session/workspace root.
/// Discovery deliberately does not use Git, so ignored generated files appear.
///
/// # Errors
/// Returns an error for unsafe entries, traversal limits, or inaccessible files.
pub fn list(root: &Path, all: bool) -> io::Result<Vec<String>> {
    Ok(list_reviews(root, all)?.into_keys().collect())
}

/// Listed artifact paths and their optional human review instructions.
///
/// # Errors
/// Returns an error when artifact discovery fails.
pub fn list_reviews(root: &Path, all: bool) -> io::Result<BTreeMap<String, Option<String>>> {
    let mut paths = BTreeMap::new();
    if all {
        let state = root.join(STATE_DIR);
        match fs::symlink_metadata(&state) {
            Ok(metadata) if !metadata.is_dir() => return Err(invalid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return list_reviews(root, false);
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        for base in [state.join(SESSIONS_DIR), state.join(ARTIFACTS_DIR)] {
            if let Ok(metadata) = fs::symlink_metadata(&base)
                && !metadata.is_dir()
            {
                return Err(invalid());
            }
            let entries = match fs::read_dir(&base) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                if base.ends_with(SESSIONS_DIR) {
                    append(root, &entry.path().join(ARTIFACTS_DIR), &mut paths)?;
                } else {
                    for snapshot in fs::read_dir(entry.path())? {
                        let snapshot = snapshot?;
                        if snapshot.file_type()?.is_dir()
                            && uuid::Uuid::parse_str(&snapshot.file_name().to_string_lossy())
                                .is_ok()
                        {
                            append(root, &snapshot.path(), &mut paths)?;
                        }
                    }
                }
            }
        }
    }
    append(root, &root.join(ARTIFACTS_DIR), &mut paths)?;
    Ok(paths)
}

fn append(
    root: &Path,
    directory: &Path,
    paths: &mut BTreeMap<String, Option<String>>,
) -> io::Result<()> {
    for (relative, entry) in presented_entries(directory)? {
        let path = directory.join(relative);
        let relative = path.strip_prefix(root).map_err(|_| invalid())?;
        if let Some(text) = relative.to_str()
            && text.chars().all(presentation_character_is_safe)
        {
            paths.insert(
                text.to_owned(),
                match entry {
                    Entry::Path(_) => None,
                    Entry::Review(review) => Some(review.purpose),
                },
            );
        }
        if paths.len() > MAX_ENTRIES {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Restrict file reads and external-open requests to the selected artifact scope.
#[must_use]
pub fn contains(relative: &str, all: bool) -> bool {
    let parts = Path::new(relative)
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>();
    let Some(parts) = parts else {
        return false;
    };
    if !relative.chars().all(presentation_character_is_safe) {
        return false;
    }
    if matches!(parts.as_slice(), [ARTIFACTS_DIR, _, ..]) {
        true
    } else if all {
        matches!(
            parts.as_slice(),
            [STATE_DIR, SESSIONS_DIR, _, ARTIFACTS_DIR, _, ..]
        ) || matches!(parts.as_slice(), [STATE_DIR, ARTIFACTS_DIR, _, snapshot, _, ..] if uuid::Uuid::parse_str(snapshot).is_ok())
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn indexed_session_files_use_the_pinned_workspace_and_only_offer_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let artifacts = root.join(".usagi/sessions/task/artifacts");
        std::fs::create_dir_all(&artifacts).unwrap();
        assert!(super::indexed_session_files(root, "../task", 1).is_err());
        assert!(super::indexed_session_files(root, ".", 1).is_err());
        assert!(super::indexed_session_files(root, "a/b", 1).is_err());
        assert!(super::indexed_session_files(root, "", 1).is_err());
        assert_eq!(
            super::indexed_session_files(root, "task", 20).unwrap(),
            [] as [std::string::String; 0]
        );
        std::fs::write(
            artifacts.join(".index.json"),
            r#"["a.md",{"path":"spec.md","purpose":"Review the API","assets":["chart.svg"]},"folder","gone.txt","unsafe.txt"]"#,
        )
        .unwrap();
        std::fs::create_dir(artifacts.join("folder")).unwrap();
        std::fs::write(artifacts.join("a.md"), "report").unwrap();
        std::fs::write(artifacts.join("spec.md"), "spec").unwrap();
        std::fs::write(artifacts.join("chart.svg"), "image").unwrap();
        std::os::unix::fs::symlink(root, artifacts.join("unsafe.txt")).unwrap();
        assert_eq!(
            super::indexed_session_files(root, "task", 10).unwrap(),
            ["a.md", "spec.md"]
        );
        // Limit applies to surviving valid files, not raw index slots consumed by
        // missing, non-regular, or symlinked entries sorting earlier.
        assert_eq!(
            super::indexed_session_files(root, "task", 2).unwrap(),
            ["a.md", "spec.md"]
        );
        assert_eq!(
            super::indexed_session_files(root, "task", 1).unwrap(),
            ["a.md"]
        );
        assert_eq!(
            super::indexed_session_files(root, "task", 0).unwrap(),
            [] as [std::string::String; 0]
        );
        std::fs::remove_file(artifacts.join(".index.json")).unwrap();
        std::os::unix::fs::symlink("a.md", artifacts.join(".index.json")).unwrap();
        assert!(super::indexed_session_files(root, "task", 10).is_err());
        std::fs::remove_file(artifacts.join(".index.json")).unwrap();
        std::fs::create_dir(artifacts.join(".index.json")).unwrap();
        assert!(super::indexed_session_files(root, "task", 10).is_err());
    }
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    struct BrokenRead;

    impl Read for BrokenRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }

    fn session(root: &Path, name: &str) -> PathBuf {
        let session = root.join(STATE_DIR).join(SESSIONS_DIR).join(name);
        fs::create_dir_all(&session).unwrap();
        prepare(&session).unwrap();
        session
    }

    fn archive_with_warnings(session: &Path, force: bool) -> (io::Result<()>, Vec<String>) {
        let warnings = std::cell::RefCell::new(Vec::new());
        let result = archive_before_removal(session, force, &|message| {
            warnings.borrow_mut().push(message.to_owned());
        });
        (result, warnings.into_inner())
    }

    #[test]
    fn workspace_lists_include_nested_reports_before_any_session_exists() {
        let temp = tempfile::tempdir().unwrap();
        prepare(temp.path()).unwrap();
        let report = "artifacts/workspace-member-removal/index.html";
        let destination = temp.path().join(report);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(destination, "<h1>Verification</h1>").unwrap();
        assert_eq!(list(temp.path(), true).unwrap(), [report]);
        assert!(contains(report, true));
        let session = session(temp.path(), "review");
        fs::write(session.join("artifacts/summary.md"), "summary").unwrap();
        let snapshot = archive(&session).unwrap().unwrap();
        let listed = list(temp.path(), true).unwrap();
        assert_eq!(listed.len(), 3);
        assert!(listed.contains(&report.to_owned()));
        assert!(listed.contains(&".usagi/sessions/review/artifacts/summary.md".to_owned()));
        assert!(
            listed.contains(
                &snapshot
                    .join("summary.md")
                    .strip_prefix(temp.path())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
    }

    #[test]
    fn legacy_lists_keep_documents_and_images_without_work_files_or_support_assets() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "legacy");
        for directory in [
            "nested",
            "assets",
            "logs",
            "tmp",
            "cache",
            ".private",
            "node_modules",
            "target",
        ] {
            fs::create_dir(session.join("artifacts").join(directory)).unwrap();
        }
        for path in [
            "nested/findings.md",
            "preview.HTML",
            "diagram.PNG",
            "summary.txt",
            "table.csv",
            "build.log",
            "build-report.ts",
            "metrics.json",
            "settings.toml",
            "changes.patch",
            "font.ttf",
            "unknown",
            "assets/chart.svg",
            "logs/report.md",
            "tmp/report.html",
            "cache/image.png",
            ".private/notes.txt",
            "node_modules/readme.md",
            "target/report.txt",
        ] {
            fs::write(session.join("artifacts").join(path), "content").unwrap();
        }
        fs::write(session.join("artifacts/hidden\u{1b}.md"), "unsafe name").unwrap();
        assert_eq!(
            list(&session, false).unwrap(),
            [
                "artifacts/diagram.PNG",
                "artifacts/nested/findings.md",
                "artifacts/preview.HTML",
                "artifacts/summary.txt",
                "artifacts/table.csv",
            ]
        );
        assert_eq!(
            presented_files(&session.join(ARTIFACTS_DIR)).unwrap().len(),
            5
        );
    }

    #[test]
    fn an_index_curates_entry_points_and_archives_keep_their_supporting_files() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "curated");
        let output = session.join(ARTIFACTS_DIR);
        fs::create_dir(output.join("assets")).unwrap();
        for path in [
            "report.html",
            "summary.md",
            "assets/chart.svg",
            "assets/data.json",
            "build.log",
        ] {
            fs::write(output.join(path), "content").unwrap();
        }
        fs::write(
            output.join(ARTIFACT_INDEX),
            r#"["report.html", "summary.md", "missing.pdf", "report.html"]"#,
        )
        .unwrap();
        assert_eq!(
            list(&session, false).unwrap(),
            ["artifacts/report.html", "artifacts/summary.md"]
        );
        assert_eq!(presented_files(&output).unwrap().len(), 2);
        let snapshot = archive(&session).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(snapshot.join("assets/data.json")).unwrap(),
            "content"
        );
        assert!(snapshot.join(ARTIFACT_INDEX).is_file());
        assert_eq!(presented_files(&snapshot).unwrap().len(), 2);
        assert_eq!(list(temp.path(), true).unwrap().len(), 4);

        // Explicitly requested data can be a deliverable even though legacy
        // discovery hides uncurated JSON such as test metrics and config.
        fs::write(output.join(ARTIFACT_INDEX), r#"["assets/data.json"]"#).unwrap();
        assert_eq!(
            list(&session, false).unwrap(),
            ["artifacts/assets/data.json"]
        );
        fs::write(output.join(ARTIFACT_INDEX), "[]").unwrap();
        assert_eq!(list(&session, false).unwrap(), [] as [String; 0]);
        assert_eq!(files(&output).unwrap().len(), 6);
    }

    #[test]
    fn indexes_reject_invalid_shapes_paths_limits_and_io_failures() {
        for input in [
            "",
            "{}",
            "[1]",
            "[",
            r#"[""]"#,
            r#"["/etc/passwd"]"#,
            r#"["../report.md"]"#,
            r#"["a/../report.md"]"#,
            r#"["./report.md"]"#,
            r#"["a/./report.md"]"#,
            r#"["a//report.md"]"#,
            r#"["a/"]"#,
            r#"[".index.json"]"#,
            r#"[".gitignore"]"#,
            r#"[{"path":"spec.md","purpose":"review","assets":["../private"]}]"#,
            r#"["report\u001b.md"]"#,
        ] {
            assert!(read_index(&mut input.as_bytes()).is_err(), "{input}");
        }
        assert!(read_index(&mut "[]".as_bytes()).unwrap().is_empty());
        let deep_path = format!(
            r#"["{}"]"#,
            std::iter::repeat_n("d", MAX_DEPTH + 1)
                .collect::<Vec<_>>()
                .join("/")
        );
        assert!(read_index(&mut deep_path.as_bytes()).is_err());
        let too_many = serde_json::to_vec(&vec!["report.md"; MAX_ENTRIES + 1]).unwrap();
        assert!(read_index(&mut too_many.as_slice()).is_err());
        // Valid JSON padded past MAX_INDEX_BYTES must be rejected by the byte limit,
        // not merely by a parse failure.
        let mut exact_size = b"[]".to_vec();
        exact_size.resize(usize::try_from(MAX_INDEX_BYTES).unwrap(), b' ');
        assert!(read_index(&mut exact_size.as_slice()).unwrap().is_empty());
        exact_size.push(b' ');
        assert!(read_index(&mut exact_size.as_slice()).is_err());

        assert!(read_index(&mut BrokenRead).is_err());

        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(ARTIFACT_INDEX)).unwrap();
        assert!(presented_files(temp.path()).is_err());
        fs::remove_dir(temp.path().join(ARTIFACT_INDEX)).unwrap();
        fs::write(temp.path().join(ARTIFACT_INDEX), "not an index").unwrap();
        assert!(presented_files(temp.path()).is_err());
    }

    #[test]
    fn unreadable_indexes_fail_instead_of_publishing_unselected_files() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let index = temp.path().join(ARTIFACT_INDEX);
        fs::write(&index, "[]").unwrap();
        fs::set_permissions(&index, fs::Permissions::from_mode(0o000)).unwrap();
        let result = presented_files(temp.path());
        fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn presentation_paths_require_safe_utf8_without_lossy_substitution() {
        assert!(displayable_path(Path::new("report.md")));
        assert!(!displayable_path(Path::new("bad\u{1b}.md")));
        let non_utf8 = std::ffi::OsString::from_vec(b"bad-\xff.txt".to_vec());
        assert!(!displayable_path(Path::new(&non_utf8)));
    }

    #[test]
    fn presentation_omits_unsafe_session_names_without_removing_their_files() {
        let temp = tempfile::tempdir().unwrap();
        let valid = session(temp.path(), "safe");
        fs::write(valid.join("artifacts/report.md"), "safe").unwrap();
        let unsafe_session = session(temp.path(), "unsafe\u{1b}");
        let unsafe_file = unsafe_session.join("artifacts/report.md");
        fs::write(&unsafe_file, "retained").unwrap();

        assert_eq!(
            list(temp.path(), true).unwrap(),
            [".usagi/sessions/safe/artifacts/report.md"]
        );
        assert_eq!(fs::read_to_string(unsafe_file).unwrap(), "retained");
    }

    #[test]
    fn teardown_preserves_user_index_data_when_no_document_remains() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "index-only");
        let index = session.join(ARTIFACTS_DIR).join(ARTIFACT_INDEX);
        for content in [r#"["missing.md"]"#, "incomplete index"] {
            fs::write(&index, content).unwrap();
            let snapshot = archive(&session).unwrap().unwrap();
            assert_eq!(
                fs::read_to_string(snapshot.join(ARTIFACT_INDEX)).unwrap(),
                content
            );
        }
    }

    #[test]
    fn artifacts_survive_removal_and_same_named_sessions_never_overwrite_archives() {
        let temp = tempfile::tempdir().unwrap();
        let first = session(temp.path(), "first");
        let second = session(temp.path(), "second");
        assert_eq!(archive(&first).unwrap(), None);
        prepare(&first).unwrap();
        fs::create_dir(first.join("artifacts/nested")).unwrap();
        fs::write(first.join("artifacts/nested/report.md"), "first result").unwrap();
        fs::write(second.join("artifacts/chart.png"), [1, 2, 3]).unwrap();
        assert_eq!(list(&first, false).unwrap(), ["artifacts/nested/report.md"]);
        assert_eq!(list(temp.path(), true).unwrap().len(), 2);
        let archived = archive(&first).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(archived.join("nested/report.md")).unwrap(),
            "first result"
        );
        assert!(first.join("artifacts/nested/report.md").exists());
        fs::remove_dir_all(&first).unwrap();
        let recreated = session(temp.path(), "first");
        fs::write(recreated.join("artifacts/report.md"), "new result").unwrap();
        let newer = archive(&recreated).unwrap().unwrap();
        assert_ne!(archived, newer);
        assert_eq!(
            fs::read_to_string(archived.join("nested/report.md")).unwrap(),
            "first result"
        );
        let listed = list(temp.path(), true).unwrap();
        assert_eq!(listed.len(), 4);
        assert!(listed.iter().all(|path| contains(path, true)));
        fs::create_dir(newer.parent().unwrap().join(".partial-interrupted")).unwrap();
        fs::write(
            newer
                .parent()
                .unwrap()
                .join(".partial-interrupted/hidden.txt"),
            "partial",
        )
        .unwrap();
        assert_eq!(list(temp.path(), true).unwrap(), listed);
    }

    #[test]
    fn missing_artifacts_are_empty_and_non_directories_or_links_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(list(temp.path(), false).unwrap(), [] as [String; 0]);
        assert_eq!(list(temp.path(), true).unwrap(), [] as [String; 0]);
        assert!(archive(temp.path()).unwrap().is_none());
        fs::write(temp.path().join("artifacts"), "occupied").unwrap();
        assert!(prepare(temp.path()).is_err());
        assert!(list(temp.path(), false).is_err());
        fs::remove_file(temp.path().join("artifacts")).unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, temp.path().join("artifacts")).unwrap();
        assert!(prepare(temp.path()).is_err());
        assert!(list(temp.path(), false).is_err());
        assert!(list(temp.path(), true).is_err());
        fs::remove_file(temp.path().join("artifacts")).unwrap();
        symlink(&outside, temp.path().join(STATE_DIR)).unwrap();
        assert!(list(temp.path(), true).is_err());
        fs::remove_file(temp.path().join(STATE_DIR)).unwrap();
        fs::create_dir(temp.path().join(STATE_DIR)).unwrap();
        symlink(&outside, temp.path().join(STATE_DIR).join(SESSIONS_DIR)).unwrap();
        assert!(list(temp.path(), true).is_err());
    }

    #[test]
    fn unsafe_entry_prevents_publication_and_keeps_original_files() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "safe");
        fs::write(session.join("artifacts/report.txt"), "keep").unwrap();
        symlink(temp.path(), session.join("artifacts/link")).unwrap();
        assert!(archive(&session).is_err());
        assert!(session.join("artifacts/report.txt").exists());
        assert!(!temp.path().join(".usagi/artifacts").exists());
        assert!(open_relative(&session, Path::new("artifacts/link/secret")).is_err());
        fs::remove_file(session.join("artifacts/link")).unwrap();
        fs::write(session.join("artifacts/escape\u{1b}.txt"), "not displayed").unwrap();
        assert_eq!(list(&session, false).unwrap(), ["artifacts/report.txt"]);
        assert!(
            archive(&session)
                .unwrap()
                .unwrap()
                .join("escape\u{1b}.txt")
                .exists()
        );
        assert!(open_relative(&session, Path::new("../secret")).is_err());
        assert!(open_relative(&session, Path::new("artifacts/a\0b")).is_err());
        assert!(
            open_relative(&session, Path::new("artifacts/report.txt"))
                .unwrap()
                .metadata()
                .unwrap()
                .is_file()
        );
    }

    #[test]
    fn forced_removal_reports_archive_failure_without_following_links() {
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "forced");
        fs::write(session.join("artifacts/report.txt"), "report").unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), "keep").unwrap();
        symlink(&outside, session.join("artifacts/link")).unwrap();
        let (result, warnings) = archive_with_warnings(&session, false);
        let error = result.unwrap_err();
        assert!(error.to_string().contains("--force"));
        assert_eq!(warnings, [] as [String; 0]);
        let (result, warnings) = archive_with_warnings(&session, true);
        result.unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("forced removal will discard unarchived artifacts"));
        assert_eq!(
            fs::read_to_string(outside.join("sentinel")).unwrap(),
            "keep"
        );
        assert!(session.join("artifacts/report.txt").is_file());
        assert!(!temp.path().join(".usagi/artifacts").exists());
    }

    #[test]
    fn removal_archives_valid_artifacts_even_when_forced() {
        let temp = tempfile::tempdir().unwrap();
        for force in [false, true] {
            let session = session(temp.path(), &format!("valid-{force}"));
            fs::write(session.join("artifacts/report.txt"), "report").unwrap();
            let (result, warnings) = archive_with_warnings(&session, force);
            result.unwrap();
            assert_eq!(warnings, [] as [String; 0]);
            let snapshots = temp
                .path()
                .join(".usagi/artifacts")
                .join(format!("valid-{force}"));
            let snapshot = fs::read_dir(snapshots).unwrap().next().unwrap().unwrap();
            assert_eq!(
                fs::read_to_string(snapshot.path().join("report.txt")).unwrap(),
                "report"
            );
        }
    }

    #[test]
    fn archive_requires_managed_container_and_refuses_occupied_archive_roots() {
        let temp = tempfile::tempdir().unwrap();
        prepare(temp.path()).unwrap();
        fs::write(temp.path().join("artifacts/result.txt"), "result").unwrap();
        assert!(archive(temp.path()).is_err());
        let session = session(temp.path(), "one");
        fs::write(session.join("artifacts/result.txt"), "result").unwrap();
        fs::write(temp.path().join(".usagi/artifacts"), "occupied").unwrap();
        assert!(archive(&session).is_err());
        assert!(session.join("artifacts/result.txt").exists());
    }

    #[test]
    fn artifact_scope_rejects_traversal_and_non_artifact_files() {
        for path in [
            "",
            "/artifacts/a",
            "artifacts/../secret",
            "src/main.rs",
            "artifacts/a\n.txt",
        ] {
            assert!(!contains(path, false), "{path}");
            assert!(!contains(path, true), "{path}");
        }
        assert!(contains("artifacts/nested/a.txt", false));
        assert!(contains("artifacts/nested/a.txt", true));
        assert!(contains(".usagi/sessions/one/artifacts/a.txt", true));
        assert!(!contains(".usagi/sessions/one/src/a.txt", true));
        assert!(!contains(".usagi/artifacts/one/.partial-123/a.txt", true));
        assert!(contains(
            ".usagi/artifacts/one/00000000-0000-4000-8000-000000000000/a.txt",
            true
        ));
    }

    #[test]
    fn archives_keep_private_files_and_directories_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "private");
        let source = session.join("artifacts/private");
        fs::create_dir(&source).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(source.join("report.md"), "private report").unwrap();
        fs::set_permissions(source.join("report.md"), fs::Permissions::from_mode(0o600)).unwrap();
        let snapshot = archive(&session).unwrap().unwrap();
        for path in [&snapshot, &snapshot.join("private")] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert_eq!(
            fs::metadata(snapshot.join("private/report.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(snapshot.join("private/report.md")).unwrap(),
            "private report"
        );
    }

    #[test]
    fn traversal_limits_fail_without_publishing_a_partial_inventory() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "a").unwrap();
        assert!(
            walk(
                &File::open(temp.path()).unwrap(),
                Path::new(""),
                &mut Inventory {
                    visited: MAX_ENTRIES,
                    ..Inventory::default()
                }
            )
            .is_err()
        );
        let deep = PathBuf::from(vec!["a"; MAX_DEPTH + 1].join("/"));
        assert!(
            walk(
                &File::open(temp.path()).unwrap(),
                &deep,
                &mut Inventory::default()
            )
            .is_err()
        );
        let mut existing = (0..MAX_ENTRIES).map(|n| (n.to_string(), None)).collect();
        assert!(append(temp.path(), temp.path(), &mut existing).is_err());
    }
    #[test]
    fn filesystem_errors_leave_sources_and_refuse_incomplete_inventories() {
        let temp = tempfile::tempdir().unwrap();
        let blocked = temp.path().join("blocked");
        fs::write(&blocked, "file").unwrap();
        assert!(directory(&blocked.join("child")).is_err());
        assert!(files(&blocked.join("child")).is_err());
        assert!(list(&blocked.join("child"), true).is_err());
        assert!(copy_regular(File::open(temp.path()).unwrap(), &temp.path().join("copy")).is_err());
        fs::write(temp.path().join("other.txt"), "other").unwrap();
        assert!(append(&blocked, temp.path(), &mut BTreeMap::new()).is_err());
        let session = session(temp.path(), "many");
        let many = session.join(ARTIFACTS_DIR);
        for index in 0..=MAX_ENTRIES {
            fs::write(many.join(index.to_string()), "").unwrap();
        }
        assert!(files(&many).is_err());
        let (result, warnings) = archive_with_warnings(&session, false);
        assert!(result.is_err());
        assert_eq!(warnings, [] as [String; 0]);
        let (result, warnings) = archive_with_warnings(&session, true);
        result.unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(many.join("0").is_file());
        assert!(!temp.path().join(".usagi/artifacts").exists());
    }

    #[test]
    fn permission_errors_abort_archive_and_remove_partial_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let session = session(temp.path(), "one");
        let unreadable = session.join("artifacts/unreadable.txt");
        fs::write(&unreadable, "keep").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let result = archive(&session);
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(unreadable).unwrap(), "keep");
        assert_eq!(
            fs::read_dir(temp.path().join(".usagi/artifacts/one"))
                .unwrap()
                .count(),
            0
        );
        let output = session.join("artifacts");
        fs::remove_file(output.join(".gitignore")).unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o500)).unwrap();
        let result = prepare(&session);
        fs::set_permissions(&output, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        let container = temp.path().join(".usagi/sessions");
        fs::set_permissions(&container, fs::Permissions::from_mode(0o000)).unwrap();
        let result = list(temp.path(), true);
        fs::set_permissions(&container, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
    }
}
