//! Remove storage dedicated to one verified workspace incarnation.
//! The caller holds the registry and daemon fences and retires its root record last.

use fs2::FileExt;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, openat, statat, unlinkat};
use serde::Deserialize as _;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use usagi_core::domain::id::{SessionId, WorkspaceId};
use usagi_core::domain::session_lifecycle::WorkspaceLifecycleState;
use usagi_core::domain::settings::LocalSettings;
use usagi_core::domain::workspace_state::WorkspaceState as Annotations;
use usagi_core::infrastructure::paths::{
    DataHome, RuntimeMode, project_data_dir, project_data_dir_for, runtime_mode,
};
use usagi_core::infrastructure::persistence::json_file::FILE_FORMAT_VERSION;
use usagi_core::infrastructure::workspace_state::WorkspaceState;

fn unsafe_path() -> io::Error {
    io::Error::other("Cannot verify ownership of workspace data")
}

fn absolute(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
}

// Pin every ancestor, including the data home itself. An absent component is an
// idempotent retry. A link, file in place of a directory or access error is not.
pub(super) fn directory(path: &Path) -> io::Result<Option<File>> {
    if !absolute(path) {
        return Err(unsafe_path());
    }
    let mut dir = File::open("/")?;
    for name in path.components().skip(1) {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
        match openat(&dir, name.as_os_str(), flags, Mode::empty()) {
            Ok(child) => {
                exact_name(&dir, name.as_os_str())?;
                dir = child.into();
            }
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(dir))
}

pub(super) fn same_file(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

// A generated name must exist with precisely this spelling, including on
// case-insensitive filesystems. Directory iteration already gives exact names.
fn exact_name(dir: &File, name: &OsStr) -> io::Result<()> {
    for item in Dir::read_from(dir)? {
        if item?.file_name().to_bytes() == name.as_bytes() {
            return Ok(());
        }
    }
    Err(unsafe_path())
}

pub(super) fn named(dir: &File, name: &OsStr) -> io::Result<Option<Stat>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            exact_name(dir, name)?;
            Ok(Some(stat))
        }
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn verified(dir: &File, name: &OsStr, stat: &Stat, kind: FileType) -> io::Result<File> {
    let parent = fstat(dir)?;
    if FileType::from_raw_mode(stat.st_mode) != kind
        || (kind == FileType::RegularFile && stat.st_nlink != 1)
        || stat.st_dev != parent.st_dev
        || stat.st_uid != parent.st_uid
    {
        return Err(unsafe_path());
    }
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if kind == FileType::Directory {
        flags |= OFlags::DIRECTORY;
    }
    let file = File::from(openat(dir, name, flags, Mode::empty())?);
    if !same_file(stat, &fstat(&file)?) {
        return Err(unsafe_path());
    }
    Ok(file)
}

fn remove(dir: &File, name: &OsStr, expected: &Stat, flags: AtFlags) -> io::Result<()> {
    let current = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if !same_file(expected, &current) || (flags.is_empty() && current.st_nlink != 1) {
        return Err(unsafe_path());
    }
    Ok(unlinkat(dir, name, flags)?)
}

fn lock_existing(dir: &File, name: &str) -> io::Result<Option<File>> {
    let name = OsStr::new(name);
    let Some(stat) = named(dir, name)? else {
        return Ok(None);
    };
    let file = verified(dir, name, &stat, FileType::RegularFile)?;
    FileExt::try_lock_exclusive(&file)?;
    Ok(Some(file))
}

fn private_tree(dir: &File, depth: usize, apply: bool) -> io::Result<()> {
    // All current private stores are shallow (at most .usagi/memory below an ID).
    if depth > 4 {
        return Err(unsafe_path());
    }
    // Manual Memory and TUI writers can outlive the daemon. Never unlink a
    // contended lock, and retire lock files after their protected documents.
    let locks = [
        (".lock", lock_existing(dir, ".lock")?),
        ("agent-tabs.lock", lock_existing(dir, "agent-tabs.lock")?),
    ];
    for item in Dir::read_from(dir)? {
        let item = item?;
        let name = OsStr::from_bytes(item.file_name().to_bytes());
        if name == "." || name == ".." || locks.iter().any(|(lock, _)| name == *lock) {
            continue;
        }
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let directory = FileType::from_raw_mode(stat.st_mode) == FileType::Directory;
        let kind = if directory {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        let child = verified(dir, name, &stat, kind)?;
        let flags = if directory {
            private_tree(&child, depth + 1, apply)?;
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        if apply {
            remove(dir, name, &stat, flags)?;
        }
    }
    if apply {
        for (name, file) in &locks {
            if let Some(file) = file {
                remove(dir, OsStr::new(name), &fstat(file)?, AtFlags::empty())?;
            }
        }
    }
    Ok(())
}

fn private_dir(path: &Path, apply: bool) -> io::Result<()> {
    let Some(dir) = directory(path.parent().ok_or_else(unsafe_path)?)? else {
        return Ok(());
    };
    let name = path.file_name().ok_or_else(unsafe_path)?;
    let Some(stat) = named(&dir, name)? else {
        return Ok(());
    };
    let child = verified(&dir, name, &stat, FileType::Directory)?;
    private_tree(&child, 0, apply)?;
    if apply {
        remove(&dir, name, &stat, AtFlags::REMOVEDIR)?;
    }
    Ok(())
}

pub(super) fn check_private_dir(path: &Path) -> io::Result<()> {
    private_dir(path, false)
}

pub(super) fn remove_private_dir(path: &Path) -> io::Result<()> {
    private_dir(path, true)
}

fn owned_json(file: &File, name: &str, id: WorkspaceId) -> io::Result<bool> {
    let value: serde_json::Value = match serde_json::from_reader(BufReader::new(file)) {
        Ok(value) => value,
        Err(error) if error.is_io() => return Err(error.into()),
        Err(_) => return Ok(false),
    };
    if name == "lifecycle-state.json" {
        return Ok(serde_json::from_value::<WorkspaceLifecycleState>(value)
            .is_ok_and(|state| state.workspace_id == id && state.validate().is_ok()));
    }
    let Some(fields) = value.as_object() else {
        return Ok(false);
    };
    if value["version"] != FILE_FORMAT_VERSION || fields.len() < 2 {
        return Ok(false);
    }
    // The normal readers tolerate unknown fields and fill missing defaults.
    // Deletion requires every stored field to survive the project schema.
    let known = match name {
        "settings.json" => LocalSettings::deserialize(&value).and_then(serde_json::to_value),
        "state.json" => Annotations::deserialize(&value).and_then(serde_json::to_value),
        _ => {
            return Ok(
                fields.len() == 2 && Vec::<SessionId>::deserialize(&value["sessions"]).is_ok()
            );
        }
    };
    Ok(known.is_ok_and(|known| {
        fields
            .iter()
            .all(|(key, field)| key == "version" || known.get(key) == Some(field))
    }))
}

// Keep project sources, shared catalogs, worktrees and other modes intact.
// A missing or replaced root provides no authority to remove local files.
fn local_files(
    data_dir: &Path,
    root: &Path,
    id: WorkspaceId,
    state: &WorkspaceState,
    user_home: Option<&Path>,
) -> io::Result<()> {
    let Some(user_home) = user_home else {
        return Ok(());
    };
    let local = project_data_dir(root);
    if state.root() != root {
        return Ok(());
    }
    let Some(project) = directory(root)? else {
        return Ok(());
    };
    if !state.matches_directory(&project.metadata()?) || !state.matches_original() {
        return Ok(());
    }
    let mut dir = project;
    for name in local.strip_prefix(root).map_err(io::Error::other)? {
        let Some(stat) = named(&dir, name)? else {
            return Ok(());
        };
        dir = verified(&dir, name, &stat, FileType::Directory)?;
    }
    // A custom USAGI_HOME can make this project's local directory the
    // production data home, even while running in local or development mode.
    let local_stat = fstat(&dir)?;
    let home = DataHome::from_selected(data_dir, runtime_mode());
    for path in [data_dir, home.base()] {
        if let Some(data) = directory(path)?
            && same_file(&fstat(&data)?, &local_stat)
        {
            return Ok(());
        }
    }
    // HOME can itself be a project while USAGI_HOME points elsewhere.
    // Follow aliases only for this exclusion check, never for deletion.
    for mode in [
        RuntimeMode::Production,
        RuntimeMode::Development,
        RuntimeMode::Local,
    ] {
        match rustix::fs::stat(project_data_dir_for(user_home, mode)) {
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {}
            candidate => {
                if same_file(&candidate?, &local_stat) {
                    return Ok(());
                }
            }
        }
    }
    let _guard = lock_existing(&dir, ".lock")?;
    // Keep all verified files pinned. A late unsafe entry must not cause an
    // earlier local document to disappear before the user can retry.
    let mut pending = Vec::new();
    for file in [
        "state.json",
        "settings.json",
        "session-favorites.json",
        "session-order.json",
        "lifecycle-state.json",
    ] {
        let name = OsStr::new(file);
        if let Some(stat) = named(&dir, name)? {
            let source = verified(&dir, name, &stat, FileType::RegularFile)?;
            if owned_json(&source, file, id)? {
                pending.push((name, stat, source));
            }
        }
    }
    for (name, stat, _source) in pending {
        remove(&dir, name, &stat, AtFlags::empty())?;
    }
    Ok(())
}

pub(super) fn purge(
    data_dir: &Path,
    root: &Path,
    workspace: WorkspaceId,
    original: Option<&WorkspaceState>,
) -> io::Result<()> {
    if !absolute(data_dir) || !absolute(root) {
        return Err(unsafe_path());
    }
    let id = workspace.as_str();
    let targets = ["agent-memory", "tui/workspaces", "daemon/peer-messages"]
        .map(|base| data_dir.join(base).join(&id));
    for path in &targets {
        if root.starts_with(path) {
            return Err(unsafe_path());
        }
        check_private_dir(path)?;
    }
    if let Some(dir) = directory(&data_dir.join("attention-checks"))? {
        let file = format!("{id}.json");
        let name = OsStr::new(&file);
        if let Some(stat) = named(&dir, name)? {
            let _file = verified(&dir, name, &stat, FileType::RegularFile)?;
            remove(&dir, name, &stat, AtFlags::empty())?;
        }
    }
    if let Some(state) = original {
        local_files(
            data_dir,
            root,
            workspace,
            state,
            dirs::home_dir().as_deref(),
        )?;
    }
    for path in targets {
        remove_private_dir(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use usagi_core::infrastructure::paths::channel_data_dir;
    use usagi_core::infrastructure::persistence::json_file;
    use usagi_core::infrastructure::store::{
        session_favorites::SessionFavoritesStore, settings::WorkspaceSettingsStore,
        state::WorkspaceStateStore,
    };
    use usagi_core::infrastructure::workspace_state;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, WorkspaceState) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let data = base.join("data");
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        let state = workspace_state::resolve(&data.join("daemon"), &root).unwrap();
        (tmp, data, root, state)
    }

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"keep").unwrap();
    }

    #[test]
    fn only_this_id_is_purged_and_no_missing_project_is_created() {
        let (_tmp, data, root, state) = fixture();
        fs::remove_dir(&root).unwrap();
        let id = WorkspaceId::new();
        let sibling = WorkspaceId::new();
        let paths = |workspace| {
            [
                data.join(format!("agent-memory/{workspace}/.usagi/memory/note.md")),
                data.join(format!(
                    "agent-memory/{workspace}/.usagi/memory/.history.json"
                )),
                data.join(format!("tui/workspaces/{workspace}/agent-tabs.json")),
                data.join(format!("daemon/peer-messages/{workspace}/session.json")),
                data.join(format!("attention-checks/{workspace}.json")),
            ]
        };
        for path in paths(id).into_iter().chain(paths(sibling)) {
            write(&path);
        }
        let lock = paths(id)[0].with_file_name(".lock");
        write(&lock);
        write(&paths(id)[2].with_file_name("agent-tabs.lock"));
        let held = File::open(&lock).unwrap();
        FileExt::try_lock_exclusive(&held).unwrap();
        assert!(purge(&data, &root, id, None).is_err());
        assert!(paths(id).iter().all(|path| path.is_file()));
        drop(held);
        purge(&data, &root, id, None).unwrap();
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(!root.exists());
        assert!(state.dir().join("root.json").exists());
        assert!(paths(id).iter().all(|path| !path.exists()));
        assert!(paths(sibling).iter().all(|path| path.is_file()));
        assert!(!data.join("agent-memory").join(id.as_str()).exists());
    }

    #[test]
    fn local_cleanup_only_removes_managed_documents_of_the_original_project_and_mode() {
        let (_tmp, data, root, state) = fixture();
        let dir = project_data_dir(&root);
        let id = WorkspaceId::new();
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(!dir.exists());
        let settings = WorkspaceSettingsStore::new(&root);
        settings.initialize(&LocalSettings::default()).unwrap();
        WorkspaceStateStore::new(&root)
            .save(&Annotations::default())
            .unwrap();
        let favorites = SessionFavoritesStore::new(&root);
        let session = SessionId::new();
        favorites.toggle(session).unwrap();
        favorites.save_order(&[session]).unwrap();
        let legacy = dir.join("lifecycle-state.json");
        let old = WorkspaceLifecycleState::new(id, chrono::Utc::now());
        json_file::write_atomic(&dir, &legacy, &old).unwrap();
        let sibling_settings = [
            RuntimeMode::Production,
            RuntimeMode::Development,
            RuntimeMode::Local,
        ]
        .into_iter()
        .filter(|&mode| mode != runtime_mode())
        .map(|mode| project_data_dir_for(&root, mode).join("settings.json"))
        .collect::<Vec<_>>();
        let saved = fs::read(settings.path()).unwrap();
        for path in &sibling_settings {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &saved).unwrap();
        }
        let retained = [
            data.join("settings.json"),
            root.join(".usagi/config.toml"),
            root.join(".usagi/snippets.toml"),
            root.join(".usagi/roles.toml"),
            root.join(".usagi/memory/legacy.md"),
            root.join(".usagi/artifacts/build/snapshot/asset"),
            root.join(".usagi/sessions/topic/README.md"),
            root.join("README.md"),
            dir.join("own.json"),
        ];
        for file in &retained {
            write(file);
        }

        let guard = settings.lock().unwrap();
        assert!(purge(&data, &root, id, Some(&state)).is_err());
        assert!(settings.path().exists());
        drop(guard);
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(dir.join(".lock").exists());
        assert!(!settings.path().exists());
        assert!(!dir.join("state.json").exists());
        assert!(!dir.join("session-order.json").exists());
        assert!(!dir.join("session-favorites.json").exists());
        assert!(!legacy.exists());
        for path in sibling_settings {
            assert_eq!(fs::read(path).unwrap(), saved);
        }
        for file in retained {
            assert_eq!(fs::read(file).unwrap(), b"keep");
        }
    }

    #[test]
    fn stale_registration_or_global_home_never_authorizes_local_cleanup() {
        let (_tmp, data, root, state) = fixture();
        let id = WorkspaceId::new();
        let local = WorkspaceSettingsStore::new(&root);
        local.save(&LocalSettings::default()).unwrap();
        purge(local.path().parent().unwrap(), &root, id, Some(&state)).unwrap();
        assert!(local.path().is_file());
        let selected = channel_data_dir(local.path().parent().unwrap());
        fs::create_dir_all(&selected).unwrap();
        purge(&selected, &root, id, Some(&state)).unwrap();
        assert!(local.path().is_file());
        fs::rename(&root, root.with_file_name("old")).unwrap();
        local.save(&LocalSettings::default()).unwrap();
        let memory = data.join("agent-memory").join(id.as_str()).join("old");
        write(&memory);
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(!memory.exists());
        assert!(local.path().is_file());
        purge(&data, &root, id, None).unwrap();
        let other = root.with_file_name("old");
        purge(&data, &other, id, Some(&state)).unwrap();
        assert!(WorkspaceSettingsStore::new(other).path().is_file());
    }

    #[test]
    fn a_data_home_override_does_not_authorize_removing_conventional_home_files() {
        let (_tmp, data, root, state) = fixture();
        let id = WorkspaceId::new();
        let dir = project_data_dir(&root);
        let settings = dir.join("settings.json");
        let global = usagi_core::domain::settings::Settings::default();
        json_file::write_versioned(&dir, &settings, &global).unwrap();
        let saved = fs::read(&settings).unwrap();
        // Even a fully recognized workspace document in the global directory
        // must survive. Its shape alone cannot authorize removal here.
        let annotations = dir.join("state.json");
        WorkspaceStateStore::new(&root)
            .save(&Annotations::default())
            .unwrap();
        let home_alias = root.with_file_name("home");
        symlink(&root, &home_alias).unwrap();
        for home in [Some(&root), Some(&home_alias), None] {
            local_files(&data, &root, id, &state, home.map(PathBuf::as_path)).unwrap();
            assert_eq!(fs::read(&settings).unwrap(), saved);
            assert!(annotations.is_file());
        }
        // In an ordinary project only the recognized annotations can go.
        local_files(&data, &root, id, &state, Some(&data)).unwrap();
        assert!(!annotations.exists());
        assert_eq!(fs::read(&settings).unwrap(), saved);
    }

    #[test]
    fn foreign_fields_and_unknown_settings_are_preserved_in_an_ordinary_project() {
        let (_tmp, data, root, state) = fixture();
        let id = WorkspaceId::new();
        let dir = project_data_dir(&root);
        fs::create_dir_all(&dir).unwrap();
        let retained = [
            ("settings.json", r#"{"version":1,"env":{},"foreign":true}"#),
            (
                "state.json",
                r#"{"version":1,"updated_at":"2026-01-01T00:00:00Z","foreign":true}"#,
            ),
            (
                "session-order.json",
                r#"{"version":1,"sessions":[],"foreign":true}"#,
            ),
            ("session-favorites.json", "[]"),
        ];
        for (name, bytes) in retained {
            fs::write(dir.join(name), bytes).unwrap();
        }
        purge(&data, &root, id, Some(&state)).unwrap();
        for (name, bytes) in retained {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), bytes);
        }
        let settings = dir.join("settings.json");
        for bytes in [
            r#"{"version":1}"#,
            r#"{"version":1,"default_model":"unknown"}"#,
        ] {
            fs::write(&settings, bytes).unwrap();
            purge(&data, &root, id, Some(&state)).unwrap();
            assert_eq!(fs::read_to_string(&settings).unwrap(), bytes);
        }
        fs::write(&settings, r#"{"version":1,"memory_enabled":false}"#).unwrap();
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(!settings.exists());
    }

    #[test]
    fn a_changed_git_directory_does_not_authorize_cleanup_at_the_same_root() {
        let (_tmp, data, root, _state) = fixture();
        let git = root.join(".git");
        fs::create_dir(&git).unwrap();
        let state = workspace_state::resolve(&data.join("daemon"), &root).unwrap();
        let settings = WorkspaceSettingsStore::new(&root);
        settings.save(&LocalSettings::default()).unwrap();
        fs::rename(&git, root.join("old-git")).unwrap();
        fs::create_dir(&git).unwrap();
        purge(&data, &root, WorkspaceId::new(), Some(&state)).unwrap();
        assert!(settings.path().exists());
    }

    #[test]
    fn unexpected_local_files_and_foreign_lifecycle_are_retained() {
        let (_tmp, data, root, state) = fixture();
        let dir = project_data_dir(&root);
        let legacy = dir.join("lifecycle-state.json");
        json_file::write_atomic(
            &dir,
            &legacy,
            &WorkspaceLifecycleState::new(WorkspaceId::new(), chrono::Utc::now()),
        )
        .unwrap();
        fs::write(dir.join("settings.json"), r#"{"version":1,"own":true}"#).unwrap();
        fs::write(dir.join("state.json"), r#"{"version":2}"#).unwrap();
        fs::write(dir.join("session-order.json"), "invalid").unwrap();
        purge(&data, &root, WorkspaceId::new(), Some(&state)).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 4);
        assert!(owned_json(&File::open(&dir).unwrap(), "state.json", WorkspaceId::new()).is_err());
    }

    #[test]
    fn links_and_shared_files_refuse_deletion_and_allow_a_safe_retry() {
        let (_tmp, data, root, state) = fixture();
        let id = WorkspaceId::new();
        let path = data.join("tui/workspaces").join(id.as_str());
        let outside = root.join("outside");
        write(&outside);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(&root, &path).unwrap();
        assert!(purge(&data, &root, id, Some(&state)).is_err());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let item = path.join("item");
        fs::hard_link(&outside, &item).unwrap();
        assert!(purge(&data, &root, id, Some(&state)).is_err());
        fs::remove_file(&item).unwrap();
        symlink(&outside, &item).unwrap();
        assert!(check_private_dir(&path).is_err());
        fs::remove_file(&item).unwrap();
        symlink(&root, data.join("attention-checks")).unwrap();
        assert!(purge(&data, &root, id, None).is_err());
        fs::remove_file(data.join("attention-checks")).unwrap();
        symlink(&data, root.join(".usagi")).unwrap();
        assert!(purge(&data, &root, id, Some(&state)).is_err());
        fs::remove_file(root.join(".usagi")).unwrap();
        let settings = WorkspaceSettingsStore::new(&root);
        settings.save(&LocalSettings::default()).unwrap();
        let fake = project_data_dir(&root).join("session-order.json");
        symlink(&outside, &fake).unwrap();
        assert!(purge(&data, &root, id, Some(&state)).is_err());
        assert!(settings.path().is_file());
        fs::remove_file(fake).unwrap();
        purge(&data, &root, id, Some(&state)).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }

    #[test]
    fn refuse_ambiguous_names_and_replacements_between_inspection_and_removal() {
        let (_tmp, data, root, _state) = fixture();
        let id = WorkspaceId::new();
        assert!(purge(Path::new("relative"), &root, id, None).is_err());
        assert!(purge(&data, &root.join(".."), id, None).is_err());
        let target = data.join("agent-memory").join(id.as_str());
        assert!(purge(&data, &target, id, None).is_err());
        assert!(remove_private_dir(Path::new("relative/target")).is_err());
        fs::create_dir_all(target.join("1/2/3/4/5")).unwrap();
        assert!(check_private_dir(&target).is_err());
        let dir = File::open(&root).unwrap();
        let name = OsStr::new("item");
        assert!(exact_name(&dir, name).is_err());
        let item = root.join(name);
        write(&item);
        let stat = named(&dir, name).unwrap().unwrap();
        fs::rename(&item, root.join("old")).unwrap();
        write(&item);
        assert!(verified(&dir, name, &stat, FileType::RegularFile).is_err());
        assert!(remove(&dir, name, &stat, AtFlags::empty()).is_err());
        assert!(named(&File::open(&item).unwrap(), name).is_err());
        assert!(item.exists());
    }
}
