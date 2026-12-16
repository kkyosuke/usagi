//! Safe file discovery and text loading for the Home Preview overlay.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use usagi_core::domain::presentation_text::{
    presentation_character_is_safe, sanitize_presentation_line,
};
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};
use usagi_core::infrastructure::git::confined_git_command;
use usagi_tui::usecase::application::controller::PreviewFileFilter;

/// `(files, changed, lines)` of one completed preview job. A document read
/// populates only the lines; a listing populates the files and, for the All
/// group, the changed files the finder rests on.
pub(crate) type PreviewPayload = (
    Vec<String>,
    Vec<String>,
    Vec<String>,
    std::collections::BTreeMap<String, String>,
);

/// Maximum number of repository paths offered to the fuzzy finder.
pub(crate) const MAX_PREVIEW_FILES: usize = 20_000;
/// Maximum bytes read from one previewed file.
pub(crate) const MAX_PREVIEW_BYTES: usize = 512 * 1024;
/// Maximum bytes retained from `git ls-files` before the child is terminated.
pub(crate) const MAX_PREVIEW_LIST_BYTES: usize = 8 * 1024 * 1024;
/// Byte budget for one export or one native view including relative assets.
const MAX_ARTIFACT_COPY_BYTES: u64 = 64 * 1024 * 1024;

/// Reject a broad completion instead of presenting a truncated list as complete.
const MAX_SAVE_FOLDER_MATCHES: usize = 128;

const PREVIEW_LIST_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(2),
    terminate_grace: Duration::from_millis(100),
    output_limit: MAX_PREVIEW_LIST_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilePreviewError {
    FilesUnavailable,
    FileUnavailable,
    OutsideRoot,
    NotRegular,
    TooLarge,
    Binary,
    NotUtf8,
    NativeViewTooLarge,
    SaveFolder,
    FolderListUnavailable,
    TooManyFolders,
    SaveExists,
    SaveFailed,
    UnsupportedFormat,
    ScopeUnavailable,
}

impl FilePreviewError {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::FilesUnavailable => "Files are unavailable.",
            Self::FileUnavailable => "This file is unavailable.",
            Self::OutsideRoot => "This file is outside the preview root.",
            Self::NotRegular => "Only regular files can be previewed.",
            Self::UnsupportedFormat => "This file type cannot be opened externally.",
            Self::ScopeUnavailable => {
                "The preview target changed or is unavailable. Reopen the file list."
            }
            Self::SaveFolder => "Use a writable folder such as ~/Downloads.",
            Self::FolderListUnavailable => "Cannot list folders at that path.",
            Self::TooManyFolders => "Too many folders. Type more characters.",
            Self::SaveExists => "Name already exists. Choose another folder.",
            Self::SaveFailed => "Could not save this artifact. Check space and permissions.",
            Self::TooLarge => "Files larger than 512 KiB cannot be previewed.",
            Self::Binary => "Binary files cannot be previewed.",
            Self::NotUtf8 => "Only UTF-8 text files can be previewed.",
            Self::NativeViewTooLarge => "Artifact copies are limited to 64 MiB including assets.",
        }
    }

    pub(crate) const fn error_id(self) -> &'static str {
        match self {
            Self::FilesUnavailable => "preview-files",
            Self::FileUnavailable => "preview-file",
            Self::OutsideRoot => "preview-outside-root",
            Self::NotRegular => "preview-not-regular",
            Self::TooLarge => "preview-too-large",
            Self::Binary => "preview-binary",
            Self::NotUtf8 => "preview-not-utf8",
            Self::NativeViewTooLarge => "preview-native-too-large",
            Self::SaveFolder => "preview-save-folder",
            Self::FolderListUnavailable => "preview-folder-list",
            Self::TooManyFolders => "preview-too-many-folders",
            Self::SaveExists => "preview-save-exists",
            Self::SaveFailed => "preview-save-failed",
            Self::UnsupportedFormat => "preview-native-format",
            Self::ScopeUnavailable => "preview-scope",
        }
    }
}

/// Return the requested repository file group in stable order.
#[cfg(test)]
fn list_files(root: &Path, filter: PreviewFileFilter) -> Result<Vec<String>, FilePreviewError> {
    list_files_with(root, filter, &mut run_git)
}

fn list_files_with(
    root: &Path,
    filter: PreviewFileFilter,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<Vec<String>, FilePreviewError> {
    let mut files = Vec::new();
    match filter {
        PreviewFileFilter::Artifacts | PreviewFileFilter::AllArtifacts => {
            return usagi_core::infrastructure::artifacts::list(
                root,
                filter == PreviewFileFilter::AllArtifacts,
            )
            .map_err(|_| FilePreviewError::FilesUnavailable);
        }
        PreviewFileFilter::All => extend_listed_files(
            &mut files,
            run(
                root,
                &[
                    "ls-files",
                    "-z",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                ],
            ),
        )?,
        PreviewFileFilter::Changed => {
            let tracked = match integration_base(root, run)? {
                Some(base) => run(root, &changed_diff_arguments(base)),
                // Before the first commit every indexed path is newly added.
                None => run(root, &["ls-files", "-z", "--cached"]),
            };
            extend_listed_files(&mut files, tracked)?;
            extend_listed_files(
                &mut files,
                run(root, &["ls-files", "-z", "--others", "--exclude-standard"]),
            )?;
        }
        PreviewFileFilter::Tracked => {
            extend_listed_files(&mut files, run(root, &["ls-files", "-z", "--cached"]))?;
        }
    }
    files.sort();
    files.dedup();
    files.truncate(MAX_PREVIEW_FILES);
    Ok(files)
}

fn changed_diff_arguments(base: &str) -> [&str; 9] {
    [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--name-only",
        "-z",
        "--diff-filter=ACMRTUXB",
        "--merge-base",
        base,
        "--",
    ]
}

fn run_git(root: &Path, arguments: &[&str]) -> ChildOutputObservation {
    let mut command = confined_git_command(root);
    command.args(arguments);
    observe_command_output(command, PREVIEW_LIST_POLICY)
}

fn integration_base(
    root: &Path,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<Option<&'static str>, FilePreviewError> {
    // Check HEAD before choosing a base: an orphan branch can coexist with
    // valid remote or local base refs, but has no merge base yet.
    match run(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
        ChildOutputObservation::Success { .. } => {}
        ChildOutputObservation::ExitFailure => {
            return match run(root, &["symbolic-ref", "--quiet", "HEAD"]) {
                ChildOutputObservation::Success { .. } => Ok(None),
                _ => Err(FilePreviewError::FilesUnavailable),
            };
        }
        _ => return Err(FilePreviewError::FilesUnavailable),
    }
    for base in [
        "refs/remotes/origin/HEAD",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        // Existence alone is insufficient for independent or shallow histories.
        match run(root, &["merge-base", "HEAD", base]) {
            ChildOutputObservation::Success { .. } => return Ok(Some(base)),
            ChildOutputObservation::ExitFailure => {}
            _ => return Err(FilePreviewError::FilesUnavailable),
        }
    }
    Ok(Some("HEAD"))
}

fn extend_listed_files(
    files: &mut Vec<String>,
    observation: ChildOutputObservation,
) -> Result<(), FilePreviewError> {
    let ChildOutputObservation::Success { stdout, .. } = observation else {
        return Err(FilePreviewError::FilesUnavailable);
    };
    files.extend(
        stdout
            .split(|byte| *byte == 0)
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| valid_relative_path(path))
            .filter(|path| path.chars().all(presentation_character_is_safe))
            .map(str::to_owned),
    );
    Ok(())
}

/// Load one finder listing or one selected document for the background preview
/// lane.
///
/// A document read populates only `lines`. A listing populates `files`, and for
/// the All group it also returns the changed files, which the finder shows as
/// its starting point before anything is typed. A failed changed listing is
/// reported rather than misrepresented as no changed files.
pub(crate) fn load_preview(
    root: &Path,
    path: Option<&str>,
    filter: PreviewFileFilter,
) -> Result<PreviewPayload, FilePreviewError> {
    load_preview_with(root, path, filter, &mut run_git)
}

fn load_preview_with(
    root: &Path,
    path: Option<&str>,
    filter: PreviewFileFilter,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<PreviewPayload, FilePreviewError> {
    if let Some(path) = path {
        if filter.is_artifacts()
            && !usagi_core::infrastructure::artifacts::contains(
                path,
                filter == PreviewFileFilter::AllArtifacts,
            )
        {
            return Err(FilePreviewError::OutsideRoot);
        }
        return read_file(root, path).map(|lines| {
            (
                Vec::new(),
                Vec::new(),
                lines,
                std::collections::BTreeMap::new(),
            )
        });
    }
    if filter.is_artifacts() {
        let reviews = usagi_core::infrastructure::artifacts::list_reviews(
            root,
            filter == PreviewFileFilter::AllArtifacts,
        )
        .map_err(|_| FilePreviewError::FilesUnavailable)?;
        let files = reviews.keys().cloned().collect();
        let purposes = reviews
            .into_iter()
            .filter_map(|(path, purpose)| purpose.map(|p| (path, p)))
            .collect();
        return Ok((files, Vec::new(), Vec::new(), purposes));
    }
    let files = list_files_with(root, filter, run)?;
    let changed = if matches!(filter, PreviewFileFilter::All) {
        list_files_with(root, PreviewFileFilter::Changed, run)?
    } else {
        Vec::new()
    };
    Ok((
        files,
        changed,
        Vec::new(),
        std::collections::BTreeMap::new(),
    ))
}

/// One private, disposable native-view snapshot. Its files are independent of
/// source names so replacement or session teardown cannot redirect an OS open.
pub(crate) struct ArtifactView {
    directory: tempfile::TempDir,
    selected: PathBuf,
}

impl ArtifactView {
    pub(crate) fn path(&self) -> &Path {
        &self.selected
    }

    /// Helpers return before their GUI app necessarily reads the file. Keep a
    /// successful view in the OS temporary area, independent of TUI lifetime.
    pub(crate) fn retain(self) {
        let _ = self.directory.keep();
    }
}

/// Snapshot an explicit native-view request and its relative assets. Executables
/// and application bundles are never handed to the OS opener.
pub(crate) fn artifact_open_view(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
) -> Result<ArtifactView, FilePreviewError> {
    artifact_open_view_with(root, path, filter, &mut native_view_directory)
}

fn native_view_directory() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("usagi-artifact-view-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
}

fn file_unavailable<T>(_: T) -> FilePreviewError {
    FilePreviewError::FileUnavailable
}

fn files_unavailable<T>(_: T) -> FilePreviewError {
    FilePreviewError::FilesUnavailable
}

struct ArtifactSource {
    root: PathBuf,
    source_directory: File,
    file: File,
    artifact_root: PathBuf,
    selected: PathBuf,
}

fn artifact_source(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
) -> Result<ArtifactSource, FilePreviewError> {
    if !filter.is_artifacts()
        || !usagi_core::infrastructure::artifacts::contains(
            path,
            filter == PreviewFileFilter::AllArtifacts,
        )
    {
        return Err(FilePreviewError::OutsideRoot);
    }
    let root = root.canonicalize().map_err(file_unavailable)?;
    // Keep the source directory pinned for the entire snapshot. Reopening its
    // absolute path for each asset would follow swapped ancestors of a session
    // root even though every component below that root rejects symlinks.
    let source_directory = open_directory(&root)?;
    let file = open_beneath_directory(&source_directory, path)?;
    if !file.metadata().map_err(file_unavailable)?.is_file() {
        return Err(FilePreviewError::NotRegular);
    }
    let prefix_len = if Path::new(path).starts_with("artifacts") {
        1
    } else {
        4
    };
    let artifact_root = Path::new(path)
        .components()
        .take(prefix_len)
        .collect::<PathBuf>();
    let selected = Path::new(path)
        .components()
        .skip(prefix_len)
        .collect::<PathBuf>();
    Ok(ArtifactSource {
        root,
        source_directory,
        file,
        artifact_root,
        selected,
    })
}

fn published_artifact_source(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
) -> Result<ArtifactSource, FilePreviewError> {
    let source = artifact_source(root, path, filter)?;
    if !usagi_core::infrastructure::artifacts::published_selection(
        &source.source_directory,
        &source.artifact_root,
        &source.selected,
    )
    .map_err(files_unavailable)?
    {
        return Err(FilePreviewError::FileUnavailable);
    }
    Ok(source)
}

/// Return the published file's own path, never a temporary viewer snapshot.
pub(crate) fn artifact_copy_path(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
) -> Result<String, FilePreviewError> {
    let source = published_artifact_source(root, path, filter)?;
    source
        .root
        .join(path)
        .into_os_string()
        .into_string()
        .ok()
        .filter(|value| usagi_core::domain::presentation_text::presentation_text_is_safe(value))
        .ok_or(FilePreviewError::FileUnavailable)
}

fn save_folder(input: &Path, home: Option<PathBuf>) -> Result<PathBuf, FilePreviewError> {
    let folder = if let Ok(relative) = input.strip_prefix("~") {
        home.ok_or(FilePreviewError::SaveFolder)?.join(relative)
    } else {
        input.to_owned()
    };
    if !folder.is_absolute() {
        return Err(FilePreviewError::SaveFolder);
    }
    Ok(folder)
}

/// Return complete child names only. Keep a trailing slash meaningful and
/// never treat a read error as evidence that a partially read match is unique.
pub(crate) fn complete_save_directory(
    input: &str,
    home: Option<PathBuf>,
) -> Result<Vec<String>, FilePreviewError> {
    let slash = input.rfind('/').ok_or(FilePreviewError::SaveFolder)?;
    let (parent, prefix) = input.split_at(slash + 1);
    let folder = save_folder(Path::new(parent), home)?;
    let unavailable = FilePreviewError::FolderListUnavailable;
    let mut names = Vec::new();
    for child in fs::read_dir(folder).or(Err(unavailable))? {
        let child = child.or(Err(unavailable))?;
        if let Ok(name) = child.file_name().into_string()
            && name.starts_with(prefix)
            && (!prefix.is_empty() || !name.starts_with('.'))
            && name.chars().all(presentation_character_is_safe)
            && child.file_type().or(Err(unavailable))?.is_dir()
        {
            if names.len() == MAX_SAVE_FOLDER_MATCHES {
                return Err(FilePreviewError::TooManyFolders);
            }
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// The final name becomes visible only after the worker rechecks its authority.
/// Dropping a failed or revoked request also removes its partial copy.
pub(crate) struct ArtifactSave {
    staged: tempfile::NamedTempFile,
    destination: PathBuf,
}

impl ArtifactSave {
    pub(crate) fn publish(self) -> Result<(), FilePreviewError> {
        if let Err(error) = self.staged.persist_noclobber(self.destination) {
            return Err(match error.error.kind() {
                io::ErrorKind::AlreadyExists => FilePreviewError::SaveExists,
                _ => FilePreviewError::SaveFailed,
            });
        }
        Ok(())
    }
}

/// Export only the selected entry, keeping its basename and original bytes.
pub(crate) fn stage_artifact_save(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
    folder: &str,
) -> Result<ArtifactSave, FilePreviewError> {
    let folder = save_folder(Path::new(folder), dirs::home_dir())?;
    let mut source = published_artifact_source(root, path, filter)?;
    let name = source
        .selected
        .file_name()
        .ok_or(FilePreviewError::OutsideRoot)?;
    let size = source.file.metadata().map_err(file_unavailable)?.len();
    if size > MAX_ARTIFACT_COPY_BYTES {
        return Err(FilePreviewError::NativeViewTooLarge);
    }
    let mut staged =
        tempfile::NamedTempFile::new_in(&folder).or(Err(FilePreviewError::SaveFolder))?;
    copy_export(&mut source.file, &mut staged, size)?;
    staged
        .as_file()
        .sync_data()
        .or(Err(FilePreviewError::SaveFailed))?;
    Ok(ArtifactSave {
        staged,
        destination: folder.join(name),
    })
}

// Bound a growing file and refuse a truncated copy.
fn copy_export(
    input: &mut dyn Read,
    output: &mut dyn io::Write,
    size: u64,
) -> Result<(), FilePreviewError> {
    let copied = io::copy(&mut input.take(size), output).or(Err(FilePreviewError::SaveFailed))?;
    if copied != size {
        return Err(FilePreviewError::FileUnavailable);
    }
    Ok(())
}

fn artifact_open_view_with(
    root: &Path,
    path: &str,
    filter: PreviewFileFilter,
    create: &mut dyn FnMut() -> io::Result<tempfile::TempDir>,
) -> Result<ArtifactView, FilePreviewError> {
    let ArtifactSource {
        source_directory,
        file,
        artifact_root,
        selected,
        ..
    } = artifact_source(root, path, filter)?;
    let extension = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "txt"
            | "md"
            | "csv"
            | "json"
            | "html"
            | "htm"
            | "pdf"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "svg"
    ) {
        return Err(FilePreviewError::UnsupportedFormat);
    }
    let entries = if matches!(extension.as_str(), "html" | "htm" | "md" | "svg") {
        usagi_core::infrastructure::artifacts::published_document_files(
            &source_directory,
            &artifact_root,
            &selected,
        )
        .map_err(files_unavailable)?
        .ok_or(FilePreviewError::FileUnavailable)?
    } else if usagi_core::infrastructure::artifacts::published_selection(
        &source_directory,
        &artifact_root,
        &selected,
    )
    .map_err(files_unavailable)?
    {
        Vec::new()
    } else {
        return Err(FilePreviewError::FileUnavailable);
    };
    let directory = create().map_err(file_unavailable)?;
    let mut remaining = MAX_ARTIFACT_COPY_BYTES;
    copy_artifact_file(&file, &directory.path().join(&selected), &mut remaining)?;
    for relative in entries {
        if relative != selected {
            let input = open_beneath_directory(
                &source_directory,
                artifact_root
                    .join(&relative)
                    .to_str()
                    .ok_or(FilePreviewError::FileUnavailable)?,
            )?;
            copy_artifact_file(&input, &directory.path().join(relative), &mut remaining)?;
        }
    }
    let selected = directory.path().join(selected);
    Ok(ArtifactView {
        directory,
        selected,
    })
}

fn copy_artifact_file(
    mut input: &File,
    destination: &Path,
    remaining: &mut u64,
) -> Result<(), FilePreviewError> {
    let metadata = input.metadata().map_err(file_unavailable)?;
    if !metadata.is_file() {
        return Err(FilePreviewError::NotRegular);
    }
    if metadata.len() > *remaining {
        return Err(FilePreviewError::NativeViewTooLarge);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(
            destination
                .parent()
                .ok_or(FilePreviewError::FileUnavailable)?,
        )
        .map_err(file_unavailable)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(file_unavailable)?;
    copy_with_budget(&mut input, &mut output, remaining)
}

fn copy_with_budget(
    input: &mut dyn Read,
    output: &mut dyn io::Write,
    remaining: &mut u64,
) -> Result<(), FilePreviewError> {
    let copied = io::copy(&mut input.take(*remaining + 1), output).map_err(file_unavailable)?;
    *remaining = remaining
        .checked_sub(copied)
        .ok_or(FilePreviewError::NativeViewTooLarge)?;
    Ok(())
}

/// Read one UTF-8 regular file without allowing the requested path to escape
/// the target workspace or session worktree.
pub(crate) fn read_file(root: &Path, relative: &str) -> Result<Vec<String>, FilePreviewError> {
    decode_file(read_file_bytes(root, relative)?)
}

/// Return the exact bounded bytes for callers that also need a content digest.
pub(super) fn read_file_bytes(root: &Path, relative: &str) -> Result<Vec<u8>, FilePreviewError> {
    if !valid_relative_path(relative) {
        return Err(FilePreviewError::OutsideRoot);
    }
    let file = open_beneath(&root.canonicalize().map_err(file_unavailable)?, relative)?;
    let metadata = file.metadata().map_err(file_unavailable)?;
    if !metadata.is_file() {
        return Err(FilePreviewError::NotRegular);
    }
    if metadata.len() > MAX_PREVIEW_BYTES as u64 {
        return Err(FilePreviewError::TooLarge);
    }

    let capacity = usize::try_from(metadata.len())
        .unwrap_or(MAX_PREVIEW_BYTES)
        .min(MAX_PREVIEW_BYTES);
    let mut bytes = Vec::with_capacity(capacity);
    file.take((MAX_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(file_unavailable)?;
    Ok(bytes)
}

/// Open every component relative to an already-open directory descriptor.
/// `O_NOFOLLOW` on each hop makes the containment decision and the final read
/// one descriptor chain rather than a check-then-open path race.
pub(crate) fn open_beneath(root: &Path, relative: &str) -> Result<File, FilePreviewError> {
    let directory = open_directory(root)?;
    open_beneath_directory(&directory, relative)
}

fn open_directory(root: &Path) -> Result<File, FilePreviewError> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)
        .map_err(file_unavailable)
}

fn open_beneath_directory(root: &File, relative: &str) -> Result<File, FilePreviewError> {
    let mut directory = None;
    let mut components = Path::new(relative).components().peekable();
    while let Some(Component::Normal(component)) = components.next() {
        let name = CString::new(component.as_bytes()).map_err(|_| FilePreviewError::OutsideRoot)?;
        let directory_flag = if components.peek().is_some() {
            libc::O_DIRECTORY
        } else {
            0
        };
        // SAFETY: the borrowed root or owned directory keeps the descriptor
        // live, `name` is NUL-terminated, and each successful descriptor moves
        // into exactly one `File`.
        let descriptor = unsafe {
            libc::openat(
                directory.as_ref().unwrap_or(root).as_raw_fd(),
                name.as_ptr(),
                // A FIFO must reach the descriptor type check without waiting
                // for a writer. O_NONBLOCK has no effect on regular file reads.
                libc::O_RDONLY
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC
                    | libc::O_NOFOLLOW
                    | directory_flag,
            )
        };
        if descriptor < 0 {
            return Err(open_error(&std::io::Error::last_os_error()));
        }
        // SAFETY: this branch owns the newly returned descriptor exactly once.
        let opened = unsafe { File::from_raw_fd(descriptor) };
        if components.peek().is_none() {
            return Ok(opened);
        }
        directory = Some(opened);
    }
    Err(FilePreviewError::OutsideRoot)
}

fn open_error(error: &std::io::Error) -> FilePreviewError {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => FilePreviewError::OutsideRoot,
        _ => FilePreviewError::FileUnavailable,
    }
}

pub(super) fn decode_file(bytes: Vec<u8>) -> Result<Vec<String>, FilePreviewError> {
    if bytes.len() > MAX_PREVIEW_BYTES {
        return Err(FilePreviewError::TooLarge);
    }
    if bytes.contains(&0) {
        return Err(FilePreviewError::Binary);
    }
    let text = String::from_utf8(bytes).map_err(|_| FilePreviewError::NotUtf8)?;
    Ok(text.lines().map(sanitize_presentation_line).collect())
}

fn valid_relative_path(raw: &str) -> bool {
    !raw.is_empty()
        && Path::new(raw)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fmt::Write as _;
    use std::fs;
    use std::process::Command;

    use tempfile::tempdir;

    use super::*;

    fn output(stdout: &str) -> ChildOutputObservation {
        ChildOutputObservation::Success {
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn listed(stdout: &str) -> Result<Vec<String>, FilePreviewError> {
        let mut files = Vec::new();
        extend_listed_files(&mut files, output(stdout))?;
        files.sort();
        files.dedup();
        files.truncate(MAX_PREVIEW_FILES);
        Ok(files)
    }

    #[test]
    fn result_open_respects_the_current_manifest() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("artifacts");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("report.md"), "completed").unwrap();
        fs::write(directory.join("detail.json"), "{}").unwrap();
        let open = |path| artifact_open_view(root.path(), path, PreviewFileFilter::Artifacts);
        assert!(open("artifacts/report.md").is_ok());
        assert!(matches!(
            open("artifacts/detail.json"),
            Err(FilePreviewError::FileUnavailable)
        ));
        let index = directory.join(".index.json");
        fs::write(&index, r#"["detail.json"]"#).unwrap();
        assert!(open("artifacts/detail.json").is_ok());
        assert!(matches!(
            open("artifacts/report.md"),
            Err(FilePreviewError::FileUnavailable)
        ));
        fs::remove_file(&index).unwrap();
        fs::create_dir(&index).unwrap();
        assert!(matches!(
            open("artifacts/report.md"),
            Err(FilePreviewError::FilesUnavailable)
        ));
        fs::remove_dir(&index).unwrap();
        std::os::unix::fs::symlink("report.md", index).unwrap();
        assert!(matches!(
            open("artifacts/report.md"),
            Err(FilePreviewError::FilesUnavailable)
        ));
    }
    #[test]
    fn listing_sorts_deduplicates_and_rejects_unsafe_paths() {
        assert_eq!(
            listed("src/z.rs\0README.md\0src/z.rs\0../outside\0/a/./b\0bad\nname\0\0").unwrap(),
            vec!["README.md", "src/z.rs"]
        );
    }

    #[test]
    fn listing_maps_spawn_and_exit_failures_to_a_safe_error() {
        for failure in [
            ChildOutputObservation::SpawnFailed,
            ChildOutputObservation::ExitFailure,
            ChildOutputObservation::TimedOut,
            ChildOutputObservation::OutputTooLarge,
            ChildOutputObservation::ObservationFailed,
        ] {
            assert_eq!(
                extend_listed_files(&mut Vec::new(), failure),
                Err(FilePreviewError::FilesUnavailable)
            );
        }
    }

    #[test]
    fn changed_listing_propagates_each_bounded_git_failure() {
        let root = Path::new("/repo");
        for observations in [
            vec![
                output("head"),
                output("origin/main\n"),
                ChildOutputObservation::ExitFailure,
            ],
            vec![
                output("head"),
                output("origin/main\n"),
                output("changed\0"),
                ChildOutputObservation::TimedOut,
            ],
        ] {
            let mut observations = VecDeque::from(observations);
            let mut run = |_: &Path, _: &[&str]| {
                observations
                    .pop_front()
                    .unwrap_or(ChildOutputObservation::ObservationFailed)
            };
            assert_eq!(
                list_files_with(root, PreviewFileFilter::Changed, &mut run),
                Err(FilePreviewError::FilesUnavailable)
            );
        }

        let mut empty = |_: &Path, _: &[&str]| ChildOutputObservation::ObservationFailed;
        assert_eq!(
            list_files_with(root, PreviewFileFilter::All, &mut empty),
            Err(FilePreviewError::FilesUnavailable)
        );
    }

    #[test]
    fn an_all_listing_returns_changed_files_and_reports_their_failure() {
        // All 群は finder の起点になる changed も一緒に返す。
        let mut observations = VecDeque::from([
            output("README.md\0src/lib.rs\0"),
            output("head"),
            output("origin/main\n"),
            output("src/lib.rs\0"),
            output(""),
        ]);
        let mut run = |_: &Path, _: &[&str]| {
            observations
                .pop_front()
                .unwrap_or(ChildOutputObservation::ObservationFailed)
        };
        let (files, changed, lines, _) =
            load_preview_with(Path::new("/repo"), None, PreviewFileFilter::All, &mut run).unwrap();
        assert_eq!(files, ["README.md", "src/lib.rs"]);
        assert_eq!(changed, ["src/lib.rs"]);
        assert_eq!(lines, [] as [std::string::String; 0]);

        // changed の取得失敗を「変更なし」に置き換えない。
        let mut observations = VecDeque::from([output("README.md\0")]);
        let mut failing = |_: &Path, _: &[&str]| {
            observations
                .pop_front()
                .unwrap_or(ChildOutputObservation::ObservationFailed)
        };
        assert_eq!(
            load_preview_with(
                Path::new("/repo"),
                None,
                PreviewFileFilter::All,
                &mut failing
            ),
            Err(FilePreviewError::FilesUnavailable)
        );

        // Tracked は changed を引かない。
        let mut observations = VecDeque::from([output("README.md\0")]);
        let mut tracked = |_: &Path, _: &[&str]| {
            observations
                .pop_front()
                .unwrap_or(ChildOutputObservation::ObservationFailed)
        };
        let (files, changed, _, _) = load_preview_with(
            Path::new("/repo"),
            None,
            PreviewFileFilter::Tracked,
            &mut tracked,
        )
        .unwrap();
        assert_eq!(files, ["README.md"]);
        assert_eq!(changed, [] as [std::string::String; 0]);
    }

    #[test]
    fn changed_listing_falls_back_to_main_when_origin_head_is_unavailable() {
        let mut observations = VecDeque::from([
            output("head"),
            ChildOutputObservation::ExitFailure,
            output("commit\n"),
            output("changed\0"),
            output("untracked\0"),
        ]);
        let mut calls = Vec::new();
        let mut run = |_: &Path, arguments: &[&str]| {
            calls.push(
                arguments
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            );
            observations
                .pop_front()
                .unwrap_or(ChildOutputObservation::ObservationFailed)
        };
        assert_eq!(
            list_files_with(Path::new("/repo"), PreviewFileFilter::Changed, &mut run).unwrap(),
            ["changed", "untracked"]
        );
        assert!(calls[3].contains(&"refs/heads/main".to_owned()));
    }

    #[test]
    fn integration_base_checks_existing_refs_and_refuses_observation_failures() {
        for (missing, expected) in [
            (0, Some("refs/remotes/origin/HEAD")),
            (1, Some("refs/heads/main")),
            (2, Some("refs/heads/master")),
            (3, Some("HEAD")),
        ] {
            let mut calls = 0;
            let mut run = |_: &Path, _: &[&str]| {
                calls += 1;
                if calls > 1 && calls <= missing + 1 {
                    ChildOutputObservation::ExitFailure
                } else {
                    output("resolved")
                }
            };
            assert_eq!(integration_base(Path::new("/repo"), &mut run), Ok(expected));
        }
        let mut calls = 0;
        let mut unborn = |_: &Path, _: &[&str]| {
            calls += 1;
            if calls == 1 {
                ChildOutputObservation::ExitFailure
            } else {
                output("refs/heads/orphan")
            }
        };
        assert_eq!(integration_base(Path::new("/repo"), &mut unborn), Ok(None));
        let mut calls = 0;
        let mut failed_base = |_: &Path, _: &[&str]| {
            calls += 1;
            if calls == 1 {
                output("head")
            } else {
                ChildOutputObservation::TimedOut
            }
        };
        assert_eq!(
            integration_base(Path::new("/repo"), &mut failed_base),
            Err(FilePreviewError::FilesUnavailable)
        );
        for failure in [
            ChildOutputObservation::TimedOut,
            ChildOutputObservation::ExitFailure,
        ] {
            let mut run = |_: &Path, _: &[&str]| failure.clone();
            assert_eq!(
                integration_base(Path::new("/repo"), &mut run),
                Err(FilePreviewError::FilesUnavailable)
            );
        }
    }

    #[test]
    fn changed_and_all_work_on_local_non_main_and_unborn_branches() {
        for branch in ["master", "develop"] {
            let root = tempdir().unwrap();
            let git = |args: &[&str]| {
                let result = confined_git_command(root.path())
                    .args(args)
                    .output()
                    .unwrap();
                let stderr = String::from_utf8_lossy(&result.stderr);
                assert!(result.status.success(), "{stderr}");
            };
            git(&["init", "--quiet", "--initial-branch", branch]);
            fs::write(root.path().join("tracked"), "before").unwrap();
            git(&["add", "tracked"]);
            // An unborn branch still has both staged and untracked additions.
            fs::write(root.path().join("untracked"), "new").unwrap();
            assert_eq!(
                list_files(root.path(), PreviewFileFilter::Changed).unwrap(),
                ["tracked", "untracked"]
            );
            git(&[
                "-c",
                "user.name=Preview",
                "-c",
                "user.email=preview@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "base",
            ]);
            fs::write(root.path().join("tracked"), "after").unwrap();
            assert_eq!(
                list_files(root.path(), PreviewFileFilter::Changed).unwrap(),
                ["tracked", "untracked"]
            );
            git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            git(&[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ]);
            git(&["checkout", "--quiet", "--orphan", "orphan"]);
            fs::write(root.path().join("tracked"), "after").unwrap();
            for filter in [PreviewFileFilter::Changed, PreviewFileFilter::All] {
                let (files, changed, _, _) = load_preview(root.path(), None, filter).unwrap();
                assert_eq!(files, ["tracked", "untracked"]);
                if filter == PreviewFileFilter::All {
                    assert_eq!(changed, files);
                }
            }
        }
    }

    #[test]
    fn changed_and_all_skip_bases_with_no_common_ancestor() {
        let root = tempdir().unwrap();
        let git = |args: &[&str]| {
            let result = confined_git_command(root.path())
                .args(args)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(result.status.success(), "{stderr}");
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["config", "user.name", "Preview"]);
        git(&["config", "user.email", "preview@example.invalid"]);
        git(&["config", "commit.gpgsign", "false"]);
        fs::write(root.path().join("tracked"), "base").unwrap();
        git(&["add", "tracked"]);
        git(&["commit", "--quiet", "-m", "main"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["branch", "master"]);
        git(&["checkout", "--quiet", "--orphan", "independent"]);
        git(&["commit", "--quiet", "-m", "independent root"]);
        fs::write(root.path().join("tracked"), "changed").unwrap();
        fs::write(root.path().join("untracked"), "new").unwrap();
        for filter in [PreviewFileFilter::Changed, PreviewFileFilter::All] {
            let (files, changed, _, _) = load_preview(root.path(), None, filter).unwrap();
            assert_eq!(files, ["tracked", "untracked"]);
            if filter == PreviewFileFilter::All {
                assert_eq!(changed, files);
            }
        }
        // A later related candidate still wins over HEAD after an unrelated one.
        git(&["branch", "--force", "master", "HEAD"]);
        assert_eq!(
            integration_base(root.path(), &mut run_git),
            Ok(Some("refs/heads/master"))
        );
    }

    #[test]
    fn a_fifo_is_rejected_without_waiting_for_a_writer() {
        let root = tempdir().unwrap();
        let path = root.path().join("pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        let directory = root.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            sender.send(read_file(&directory, "pipe")).unwrap();
        });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        // Rescue after the bounded observation, even on success: a regression
        // must fail the timeout assertion without leaving a blocked worker.
        let rescue = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        worker.join().unwrap();
        drop(rescue);
        assert_eq!(result.unwrap(), Err(FilePreviewError::NotRegular));
    }

    #[test]
    fn listing_is_bounded() {
        let stdout = (0..=MAX_PREVIEW_FILES).fold(String::new(), |mut output, index| {
            write!(&mut output, "{index:05}.txt\0").unwrap();
            output
        });
        let files = listed(&stdout).unwrap();
        assert_eq!(files.len(), MAX_PREVIEW_FILES);
    }

    #[test]
    fn listing_runs_git_with_a_bounded_machine_output_contract() {
        let root = tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(root.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(root.path().join("b.txt"), "b").unwrap();
        fs::write(root.path().join("a.txt"), "a").unwrap();
        assert_eq!(
            list_files(root.path(), PreviewFileFilter::All).unwrap(),
            vec!["a.txt", "b.txt"]
        );
        assert_eq!(
            list_files(&root.path().join("missing"), PreviewFileFilter::All),
            Err(FilePreviewError::FilesUnavailable)
        );
    }

    #[test]
    fn changed_listing_disables_repository_configured_diff_programs() {
        assert_eq!(
            changed_diff_arguments("origin/main"),
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-only",
                "-z",
                "--diff-filter=ACMRTUXB",
                "--merge-base",
                "origin/main",
                "--",
            ]
        );
    }

    #[test]
    fn listing_selects_all_changed_and_tracked_git_views() {
        let root = tempdir().unwrap();
        let git = |arguments: &[&str]| {
            assert!(
                Command::new("git")
                    .args(arguments)
                    .current_dir(root.path())
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["config", "user.email", "preview@example.invalid"]);
        git(&["config", "user.name", "Preview Test"]);
        fs::write(root.path().join("modified"), "before").unwrap();
        fs::write(root.path().join("clean"), "clean").unwrap();
        fs::write(root.path().join("deleted"), "deleted").unwrap();
        git(&["add", "modified", "clean", "deleted"]);
        git(&["commit", "--quiet", "-m", "base"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        fs::write(root.path().join("modified"), "after").unwrap();
        fs::remove_file(root.path().join("deleted")).unwrap();
        fs::write(root.path().join("untracked"), "new").unwrap();

        assert_eq!(
            list_files(root.path(), PreviewFileFilter::Changed).unwrap(),
            ["modified", "untracked"]
        );
        assert_eq!(
            list_files(root.path(), PreviewFileFilter::Tracked).unwrap(),
            ["clean", "deleted", "modified"]
        );
        assert_eq!(
            list_files(root.path(), PreviewFileFilter::All).unwrap(),
            ["clean", "deleted", "modified", "untracked"]
        );
    }

    #[test]
    fn text_reading_is_bounded_utf8_and_terminal_safe() {
        let root = tempdir().unwrap();
        fs::write(root.path().join("safe.txt"), "one\ttwo\n\u{1b}[31mred").unwrap();
        assert_eq!(
            read_file(root.path(), "safe.txt").unwrap(),
            vec!["one two", "�[31mred"]
        );

        fs::write(root.path().join("binary"), b"a\0b").unwrap();
        assert_eq!(
            read_file(root.path(), "binary"),
            Err(FilePreviewError::Binary)
        );
        fs::write(root.path().join("not-utf8"), [0xff]).unwrap();
        assert_eq!(
            read_file(root.path(), "not-utf8"),
            Err(FilePreviewError::NotUtf8)
        );
        fs::write(root.path().join("large"), vec![b'x'; MAX_PREVIEW_BYTES + 1]).unwrap();
        assert_eq!(
            read_file(root.path(), "large"),
            Err(FilePreviewError::TooLarge)
        );
        assert_eq!(
            decode_file(vec![b'x'; MAX_PREVIEW_BYTES + 1]),
            Err(FilePreviewError::TooLarge)
        );
    }

    #[test]
    fn background_loader_reads_a_nested_document_and_rejects_an_empty_path() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(root.path().join("nested/file.txt"), "one\ntwo").unwrap();

        assert_eq!(
            load_preview(root.path(), Some("nested/file.txt"), PreviewFileFilter::All,).unwrap(),
            (
                Vec::new(),
                Vec::new(),
                vec!["one".to_owned(), "two".to_owned()],
                std::collections::BTreeMap::new()
            )
        );
        assert!(matches!(
            open_beneath(root.path(), ""),
            Err(FilePreviewError::OutsideRoot)
        ));
    }

    #[test]
    fn reading_rejects_invalid_missing_and_non_file_targets() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("directory")).unwrap();
        assert_eq!(
            read_file(root.path(), "../outside"),
            Err(FilePreviewError::OutsideRoot)
        );
        assert_eq!(
            read_file(root.path(), "missing"),
            Err(FilePreviewError::FileUnavailable)
        );
        assert_eq!(
            read_file(root.path(), "directory"),
            Err(FilePreviewError::NotRegular)
        );
        assert_eq!(
            read_file(&root.path().join("missing-root"), "file"),
            Err(FilePreviewError::FileUnavailable)
        );
    }

    #[cfg(unix)]
    #[test]
    fn reading_rejects_a_symlink_that_escapes_the_root() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret"), "secret").unwrap();
        symlink(outside.path().join("secret"), root.path().join("link")).unwrap();
        assert_eq!(
            read_file(root.path(), "link"),
            Err(FilePreviewError::OutsideRoot)
        );
    }

    #[cfg(unix)]
    #[test]
    fn reading_rejects_symlinks_at_every_descriptor_hop() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("real")).unwrap();
        fs::write(root.path().join("real/file"), "safe").unwrap();
        symlink(
            root.path().join("real"),
            root.path().join("linked-directory"),
        )
        .unwrap();
        symlink(
            root.path().join("real/file"),
            root.path().join("linked-file"),
        )
        .unwrap();

        assert_eq!(
            read_file(root.path(), "linked-directory/file"),
            Err(FilePreviewError::OutsideRoot)
        );
        assert_eq!(
            read_file(root.path(), "linked-file"),
            Err(FilePreviewError::OutsideRoot)
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_open_descriptor_cannot_be_redirected_by_a_later_path_swap() {
        use std::os::unix::fs::symlink;

        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(root.path().join("file"), "safe").unwrap();
        fs::write(outside.path().join("secret"), "secret").unwrap();
        let mut opened = open_beneath(root.path(), "file").unwrap();

        fs::rename(root.path().join("file"), root.path().join("old")).unwrap();
        symlink(outside.path().join("secret"), root.path().join("file")).unwrap();
        let mut contents = String::new();
        opened.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "safe");
    }

    #[test]
    fn open_errors_distinguish_symlink_or_non_directory_escape() {
        assert_eq!(
            open_error(&std::io::Error::from_raw_os_error(libc::ELOOP)),
            FilePreviewError::OutsideRoot
        );
        assert_eq!(
            open_error(&std::io::Error::from_raw_os_error(libc::ENOTDIR)),
            FilePreviewError::OutsideRoot
        );
        assert_eq!(
            open_error(&std::io::Error::from_raw_os_error(libc::ENOENT)),
            FilePreviewError::FileUnavailable
        );
    }

    #[test]
    fn artifact_save_folder_accepts_absolute_paths_and_expands_only_a_home_component() {
        let home = Path::new("/home/test");
        let folder = |input: &str| save_folder(Path::new(input), Some(home.to_owned()));
        assert_eq!(folder("~"), Ok(home.to_owned()));
        assert_eq!(folder("~/My Files/"), Ok(home.join("My Files")));
        assert_eq!(folder("/tmp/保存"), Ok(PathBuf::from("/tmp/保存")));
        for invalid in ["", ".", "Downloads", "~other/temp"] {
            assert_eq!(folder(invalid), Err(FilePreviewError::SaveFolder));
        }
        assert_eq!(
            save_folder(Path::new("~"), None),
            Err(FilePreviewError::SaveFolder)
        );
    }

    #[test]
    fn artifact_directory_completion_lists_only_safe_matching_directories() {
        let home = tempdir().unwrap();
        for name in ["Downloads", "Documents", "保存 先", ".hidden", "Do\nunsafe"] {
            fs::create_dir(home.path().join(name)).unwrap();
        }
        fs::create_dir(home.path().join("Documents/Work")).unwrap();
        fs::write(home.path().join("Document.txt"), "file").unwrap();
        std::os::unix::fs::symlink(home.path(), home.path().join("Do-link")).unwrap();
        let complete = |input| complete_save_directory(input, Some(home.path().to_owned()));
        assert_eq!(
            complete("~/").unwrap(),
            ["Documents", "Downloads", "保存 先"]
        );
        assert_eq!(complete("~/Do").unwrap(), ["Documents", "Downloads"]);
        assert_eq!(complete("~/保").unwrap(), ["保存 先"]);
        assert_eq!(complete("~/Documents/").unwrap(), ["Work"]);
        assert_eq!(complete("~/.").unwrap(), [".hidden"]);
        assert_eq!(complete("~/No").unwrap(), [] as [String; 0]);
        assert_eq!(complete("relative"), Err(FilePreviewError::SaveFolder));
        assert_eq!(complete("relative/"), Err(FilePreviewError::SaveFolder));
        assert_eq!(
            complete("~/absent/"),
            Err(FilePreviewError::FolderListUnavailable)
        );
    }

    #[test]
    fn artifact_directory_completion_never_truncates_a_broad_prefix() {
        let home = tempdir().unwrap();
        for i in 0..=MAX_SAVE_FOLDER_MATCHES {
            fs::create_dir(home.path().join(format!("match-{i}"))).unwrap();
        }
        let complete = |input| complete_save_directory(input, Some(home.path().to_owned()));
        assert_eq!(complete("~/m"), Err(FilePreviewError::TooManyFolders));
        assert_eq!(complete("~/match-0").unwrap(), ["match-0"]);
    }

    #[test]
    fn artifact_export_is_bounded_and_reports_short_reads_and_write_errors() {
        let mut data = Vec::new();
        copy_export(&mut &b"growing"[..], &mut data, 4).unwrap();
        assert_eq!(data, b"grow");
        assert_eq!(
            copy_export(&mut io::empty(), &mut data, 1),
            Err(FilePreviewError::FileUnavailable)
        );
        assert_eq!(
            copy_export(&mut &b"bytes"[..], &mut io::Cursor::new([0; 1]), 5),
            Err(FilePreviewError::SaveFailed)
        );
    }

    #[test]
    fn artifact_save_enforces_the_publication_and_size_limits_and_preserves_collisions() {
        let root = tempdir().unwrap();
        let output = tempdir().unwrap();
        let artifacts = root.path().join("artifacts");
        fs::create_dir(&artifacts).unwrap();
        let file = File::create(artifacts.join("item.pdf")).unwrap();
        let stage = |folder: &Path| {
            stage_artifact_save(
                root.path(),
                "artifacts/item.pdf",
                PreviewFileFilter::Artifacts,
                folder.to_str().unwrap(),
            )
        };
        let index = artifacts.join(".index.json");
        fs::write(&index, "[]").unwrap();
        assert!(matches!(
            stage(output.path()),
            Err(FilePreviewError::FileUnavailable)
        ));
        fs::write(index, r#"["item.pdf"]"#).unwrap();
        file.set_len(MAX_ARTIFACT_COPY_BYTES + 1).unwrap();
        assert!(matches!(
            stage(output.path()),
            Err(FilePreviewError::NativeViewTooLarge)
        ));
        file.set_len(0).unwrap();
        let missing = output.path().join("missing");
        assert!(matches!(stage(&missing), Err(FilePreviewError::SaveFolder)));
        assert!(!missing.exists());

        let pending = stage(output.path()).unwrap();
        let destination = output.path().join("item.pdf");
        assert!(!destination.exists());
        std::os::unix::fs::symlink(&missing, &destination).unwrap();
        assert_eq!(pending.publish(), Err(FilePreviewError::SaveExists));
        assert_eq!(fs::read_link(&destination).unwrap(), missing);
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(output.path()).unwrap().count(), 1);

        let pending = stage(output.path()).unwrap();
        output.close().unwrap();
        assert_eq!(pending.publish(), Err(FilePreviewError::SaveFailed));
    }

    #[test]
    fn every_error_has_a_safe_message_and_stable_id() {
        for error in [
            FilePreviewError::FilesUnavailable,
            FilePreviewError::FileUnavailable,
            FilePreviewError::OutsideRoot,
            FilePreviewError::NotRegular,
            FilePreviewError::TooLarge,
            FilePreviewError::Binary,
            FilePreviewError::NotUtf8,
            FilePreviewError::NativeViewTooLarge,
            FilePreviewError::SaveFolder,
            FilePreviewError::FolderListUnavailable,
            FilePreviewError::TooManyFolders,
            FilePreviewError::SaveExists,
            FilePreviewError::SaveFailed,
            FilePreviewError::UnsupportedFormat,
            FilePreviewError::ScopeUnavailable,
        ] {
            assert_ne!(error.message(), "");
            assert!(error.error_id().starts_with("preview-"));
        }
    }
    #[test]
    fn unsupported_regular_artifacts_have_an_accurate_text_preview_hint() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("artifacts")).unwrap();
        fs::write(root.path().join("artifacts/tests.log"), "all tests passed").unwrap();
        let error = artifact_open_view(
            root.path(),
            "artifacts/tests.log",
            PreviewFileFilter::Artifacts,
        )
        .err()
        .unwrap();
        assert_eq!(error, FilePreviewError::UnsupportedFormat);
        assert!(error.message().contains("cannot be opened externally"));
        assert_eq!(
            read_file(root.path(), "artifacts/tests.log").unwrap(),
            ["all tests passed"]
        );
        fs::create_dir(root.path().join("artifacts/directory.log")).unwrap();
        assert!(matches!(
            artifact_open_view(
                root.path(),
                "artifacts/directory.log",
                PreviewFileFilter::Artifacts
            ),
            Err(FilePreviewError::NotRegular)
        ));
        assert!(matches!(
            artifact_open_view(
                root.path(),
                "artifacts/missing.log",
                PreviewFileFilter::Artifacts
            ),
            Err(FilePreviewError::FileUnavailable)
        ));
    }

    #[test]
    fn workspace_artifact_html_opens_with_nested_relative_assets() {
        let root = tempfile::tempdir().unwrap();
        let path = "artifacts/workspace-member-removal/index.html";
        fs::create_dir_all(root.path().join("artifacts/workspace-member-removal")).unwrap();
        fs::create_dir(root.path().join("artifacts/assets")).unwrap();
        let html = "<img src=\"../assets/desktop.svg\"><a href=\"mobile.html\">Mobile</a>";
        fs::write(root.path().join(path), html).unwrap();
        fs::write(root.path().join("artifacts/assets/desktop.svg"), "desktop").unwrap();
        fs::write(
            root.path()
                .join("artifacts/workspace-member-removal/mobile.html"),
            "mobile",
        )
        .unwrap();
        fs::write(
            root.path().join("artifacts/.index.json"),
            r#"["workspace-member-removal/index.html"]"#,
        )
        .unwrap();
        assert_eq!(
            list_files(root.path(), PreviewFileFilter::AllArtifacts).unwrap(),
            [path]
        );
        let (_, _, lines, _) =
            load_preview(root.path(), Some(path), PreviewFileFilter::AllArtifacts).unwrap();
        assert_eq!(lines, [html]);
        let view = artifact_open_view(root.path(), path, PreviewFileFilter::AllArtifacts).unwrap();
        drop(root);
        assert_eq!(fs::read_to_string(view.path()).unwrap(), html);
        let parent = view.path().parent().unwrap();
        assert_eq!(
            fs::read_to_string(parent.join("../assets/desktop.svg")).unwrap(),
            "desktop"
        );
        assert_eq!(
            fs::read_to_string(parent.join("mobile.html")).unwrap(),
            "mobile"
        );
    }

    #[test]
    fn artifacts_are_listed_without_git_and_native_open_is_confined() {
        let temp = tempdir().unwrap();
        let session = temp.path().join(".usagi/sessions/one");
        fs::create_dir_all(&session).unwrap();
        usagi_core::infrastructure::artifacts::prepare(&session).unwrap();
        fs::write(
            session.join("artifacts/report.md"),
            "hello\n\u{1b}[31mworld",
        )
        .unwrap();
        fs::write(session.join("artifacts/image.PNG"), [0, 1, 2]).unwrap();
        fs::write(session.join("artifacts/execute.sh"), "exit 1").unwrap();
        let (files, changed, _, _) =
            load_preview(&session, None, PreviewFileFilter::Artifacts).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(changed, [] as [std::string::String; 0]);
        let (all, _, _, _) =
            load_preview(temp.path(), None, PreviewFileFilter::AllArtifacts).unwrap();
        assert_eq!(all.len(), 2);
        let (_, _, lines, _) = load_preview(
            &session,
            Some("artifacts/report.md"),
            PreviewFileFilter::Artifacts,
        )
        .unwrap();
        assert_eq!(lines[0], "hello");
        assert!(!lines[1].contains('\u{1b}'));
        assert!(load_preview(&session, Some("Cargo.toml"), PreviewFileFilter::Artifacts).is_err());
        assert!(
            artifact_open_view(
                &session,
                "artifacts/image.PNG",
                PreviewFileFilter::Artifacts
            )
            .unwrap()
            .path()
            .is_absolute()
        );
        assert!(
            artifact_open_view(&session, "artifacts/report.md", PreviewFileFilter::All).is_err()
        );
        assert!(
            artifact_open_view(
                &session,
                "artifacts/execute.sh",
                PreviewFileFilter::Artifacts
            )
            .is_err()
        );
        fs::create_dir(session.join("artifacts/dir.pdf")).unwrap();
        assert!(
            artifact_open_view(&session, "artifacts/dir.pdf", PreviewFileFilter::Artifacts)
                .is_err()
        );
        std::os::unix::fs::symlink(temp.path(), session.join("artifacts/link")).unwrap();
        assert!(
            artifact_open_view(
                &session,
                "artifacts/link/secret.pdf",
                PreviewFileFilter::Artifacts
            )
            .is_err()
        );
        assert!(load_preview(&session, None, PreviewFileFilter::Artifacts).is_err());
    }

    #[test]
    fn native_snapshot_pins_files_and_relative_assets_across_replacement_and_removal() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempdir().unwrap();
        let session = temp.path().join(".usagi/sessions/view");
        fs::create_dir_all(session.join("artifacts/pages")).unwrap();
        fs::create_dir_all(session.join("artifacts/images")).unwrap();
        fs::write(
            session.join("artifacts/pages/report.html"),
            "<img src='../images/chart.svg'>",
        )
        .unwrap();
        fs::write(session.join("artifacts/images/chart.svg"), "original chart").unwrap();
        fs::write(
            session.join("artifacts/.index.json"),
            r#"["pages/report.html"]"#,
        )
        .unwrap();
        let (listed, _, _, _) = load_preview(&session, None, PreviewFileFilter::Artifacts).unwrap();
        assert_eq!(listed, ["artifacts/pages/report.html"]);
        let view = artifact_open_view(
            &session,
            "artifacts/pages/report.html",
            PreviewFileFilter::Artifacts,
        )
        .unwrap();
        let copied_root = view.directory.path();
        assert_eq!(
            fs::metadata(copied_root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(view.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(view.path().parent().unwrap().join("../images/chart.svg")).unwrap(),
            "original chart"
        );

        let outside = temp.path().join("private.html");
        fs::write(&outside, "outside artifact scope").unwrap();
        fs::remove_file(session.join("artifacts/pages/report.html")).unwrap();
        symlink(&outside, session.join("artifacts/pages/report.html")).unwrap();
        assert_eq!(
            fs::read_to_string(view.path()).unwrap(),
            "<img src='../images/chart.svg'>"
        );
        fs::remove_dir_all(&session).unwrap();
        assert!(view.path().exists());
        drop(view);

        let retained = temp
            .path()
            .join(".usagi/artifacts/view/00000000-0000-4000-8000-000000000000");
        fs::create_dir_all(&retained).unwrap();
        fs::write(retained.join("report.md"), "retained").unwrap();
        let view = artifact_open_view(
            temp.path(),
            ".usagi/artifacts/view/00000000-0000-4000-8000-000000000000/report.md",
            PreviewFileFilter::AllArtifacts,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(view.path()).unwrap(), "retained");
    }

    #[test]
    fn published_markdown_opens_with_only_its_declared_assets() {
        let root = tempdir().unwrap();
        let output = root.path().join("artifacts");
        fs::create_dir_all(output.join("report/assets")).unwrap();
        fs::write(output.join("report/spec.md"), "![chart](assets/chart.png)").unwrap();
        fs::write(output.join("report/assets/chart.png"), "chart").unwrap();
        File::create(output.join("unrelated.log"))
            .unwrap()
            .set_len(MAX_ARTIFACT_COPY_BYTES + 1)
            .unwrap();
        fs::write(output.join(".index.json"), r#"[{"path":"report/spec.md","purpose":"Review the chart","assets":["assets/chart.png"]}]"#).unwrap();
        let (_, _, _, purposes) =
            load_preview(root.path(), None, PreviewFileFilter::Artifacts).unwrap();
        assert_eq!(purposes["artifacts/report/spec.md"], "Review the chart");
        let view = artifact_open_view(
            root.path(),
            "artifacts/report/spec.md",
            PreviewFileFilter::Artifacts,
        )
        .unwrap();
        assert_eq!(
            fs::read(view.path().with_file_name("assets/chart.png")).unwrap(),
            b"chart"
        );
        assert!(!view.directory.path().join("unrelated.log").exists());
    }

    #[test]
    fn a_superseded_publication_keeps_its_link_but_cannot_be_opened_from_a_stale_selection() {
        let root = tempdir().unwrap();
        let bundle = format!("review-{}", "0".repeat(64));
        let path = format!("artifacts/{bundle}/spec.md");
        let output = root.path().join("artifacts");
        fs::create_dir_all(output.join(&bundle)).unwrap();
        fs::write(root.path().join(&path), "original spec").unwrap();
        fs::write(output.join(".index.json"), "[]").unwrap();
        assert!(matches!(
            artifact_open_view(root.path(), &path, PreviewFileFilter::Artifacts),
            Err(FilePreviewError::FileUnavailable)
        ));
        assert_eq!(
            fs::read_to_string(root.path().join(&path)).unwrap(),
            "original spec"
        );
    }

    #[test]
    fn handwritten_asset_declarations_obey_the_same_depth_and_count_limits() {
        let root = tempdir().unwrap();
        let output = root.path().join("artifacts");
        fs::create_dir_all(output.join("report")).unwrap();
        fs::write(output.join("report/spec.md"), "spec").unwrap();
        let excessive = vec!["nested"; 64].join("/");
        for assets in [vec!["asset".to_owned(); 257], vec![excessive]] {
            let index = serde_json::json!([{"path":"report/spec.md", "purpose":"Review", "assets": assets}]);
            fs::write(output.join(".index.json"), index.to_string()).unwrap();
            assert!(load_preview(root.path(), None, PreviewFileFilter::Artifacts).is_err());
            assert!(matches!(
                artifact_open_view(
                    root.path(),
                    "artifacts/report/spec.md",
                    PreviewFileFilter::Artifacts
                ),
                Err(FilePreviewError::FilesUnavailable)
            ));
        }
    }

    #[test]
    fn native_snapshot_failures_leave_sources_and_never_open_unsafe_assets() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("artifacts")).unwrap();
        fs::write(temp.path().join("artifacts/report.md"), "source").unwrap();
        let path = "artifacts/report.md";
        let result =
            artifact_open_view_with(temp.path(), path, PreviewFileFilter::Artifacts, &mut || {
                Err(io::Error::other("full temporary storage"))
            });
        assert!(matches!(result, Err(FilePreviewError::FileUnavailable)));
        std::os::unix::fs::symlink(temp.path(), temp.path().join("artifacts/link")).unwrap();
        assert!(matches!(
            artifact_open_view(temp.path(), path, PreviewFileFilter::Artifacts),
            Err(FilePreviewError::FilesUnavailable)
        ));
        fs::remove_file(temp.path().join("artifacts/link")).unwrap();
        let huge = File::create(temp.path().join("artifacts/large.pdf")).unwrap();
        huge.set_len(MAX_ARTIFACT_COPY_BYTES + 1).unwrap();
        fs::write(temp.path().join("artifacts/image.png"), [1, 2, 3]).unwrap();
        let image = artifact_open_view(
            temp.path(),
            "artifacts/image.png",
            PreviewFileFilter::Artifacts,
        )
        .unwrap();
        assert_eq!(fs::read(image.path()).unwrap(), [1, 2, 3]);
        assert!(matches!(
            artifact_open_view(
                temp.path(),
                "artifacts/large.pdf",
                PreviewFileFilter::Artifacts
            ),
            Err(FilePreviewError::NativeViewTooLarge)
        ));
        assert!(matches!(
            artifact_open_view(temp.path(), path, PreviewFileFilter::Artifacts),
            Err(FilePreviewError::NativeViewTooLarge)
        ));
        assert!(matches!(
            artifact_open_view(
                &temp.path().join("missing"),
                path,
                PreviewFileFilter::Artifacts
            ),
            Err(FilePreviewError::FileUnavailable)
        ));
        assert_eq!(
            fs::read_to_string(temp.path().join(path)).unwrap(),
            "source"
        );
    }

    #[test]
    fn native_snapshot_reads_the_pinned_file_and_rejects_assets_swapped_before_copy() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("artifacts")).unwrap();
        let selected = temp.path().join("artifacts/report.html");
        let asset = temp.path().join("artifacts/chart.svg");
        let outside = temp.path().join("private.html");
        fs::write(&selected, "validated document").unwrap();
        fs::write(&asset, "validated asset").unwrap();
        fs::write(&outside, "outside scope").unwrap();
        let view = artifact_open_view_with(
            temp.path(),
            "artifacts/report.html",
            PreviewFileFilter::Artifacts,
            &mut || {
                // This runs after descriptor validation and inventory, before copy.
                fs::remove_file(&selected)?;
                symlink(&outside, &selected)?;
                native_view_directory()
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(view.path()).unwrap(),
            "validated document"
        );
        fs::remove_file(&selected).unwrap();
        fs::write(&selected, "validated document").unwrap();
        let mut staging = None;
        let result = artifact_open_view_with(
            temp.path(),
            "artifacts/report.html",
            PreviewFileFilter::Artifacts,
            &mut || {
                fs::remove_file(&asset)?;
                symlink(&outside, &asset)?;
                let directory = native_view_directory()?;
                staging = Some(directory.path().to_path_buf());
                Ok(directory)
            },
        );
        assert!(matches!(result, Err(FilePreviewError::OutsideRoot)));
        assert!(!staging.unwrap().exists());
        assert_eq!(fs::read_to_string(outside).unwrap(), "outside scope");
    }

    #[test]
    fn native_snapshot_pins_source_directory_across_ancestor_replacement() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let sessions = workspace.join(".usagi/sessions");
        let session = sessions.join("view");
        let outside = temp.path().join("outside");
        fs::create_dir_all(session.join("artifacts")).unwrap();
        fs::create_dir_all(outside.join("view/artifacts")).unwrap();
        fs::write(
            session.join("artifacts/report.html"),
            "<img src='chart.svg'>",
        )
        .unwrap();
        fs::write(session.join("artifacts/chart.svg"), "validated asset").unwrap();
        fs::write(
            outside.join("view/artifacts/chart.svg"),
            "outside private asset",
        )
        .unwrap();
        let view = artifact_open_view_with(
            &session,
            "artifacts/report.html",
            PreviewFileFilter::Artifacts,
            &mut || {
                fs::rename(&sessions, workspace.join(".usagi/sessions-original"))?;
                std::os::unix::fs::symlink(&outside, &sessions)?;
                native_view_directory()
            },
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(view.path()).unwrap(),
            "<img src='chart.svg'>"
        );
        assert_eq!(
            fs::read_to_string(view.path().parent().unwrap().join("chart.svg")).unwrap(),
            "validated asset"
        );
    }

    #[test]
    fn native_copy_checks_file_types_destinations_and_growth_budget() {
        let temp = tempdir().unwrap();
        let source = temp.path().join("source");
        fs::write(&source, "report").unwrap();
        let copy = temp.path().join("copy");
        let mut remaining = MAX_ARTIFACT_COPY_BYTES;
        fs::write(&copy, "occupied").unwrap();
        assert!(matches!(
            copy_artifact_file(&File::open(&source).unwrap(), &copy, &mut remaining),
            Err(FilePreviewError::FileUnavailable)
        ));
        assert!(matches!(
            copy_artifact_file(
                &File::open(&source).unwrap(),
                &copy.join("child"),
                &mut remaining
            ),
            Err(FilePreviewError::FileUnavailable)
        ));
        assert!(matches!(
            copy_artifact_file(&File::open(temp.path()).unwrap(), &copy, &mut remaining),
            Err(FilePreviewError::NotRegular)
        ));
        let write_only = OpenOptions::new().write(true).open(&source).unwrap();
        assert!(matches!(
            copy_artifact_file(&write_only, &temp.path().join("unreadable"), &mut remaining),
            Err(FilePreviewError::FileUnavailable)
        ));
        assert!(matches!(
            copy_with_budget(&mut &b"grown"[..], &mut Vec::new(), &mut 2),
            Err(FilePreviewError::NativeViewTooLarge)
        ));
    }
}
