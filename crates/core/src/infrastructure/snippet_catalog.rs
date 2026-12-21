//! Versioned global/workspace prompt snippet catalog (`snippets.toml`).

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::persistence::json_file::write_text_atomic;
use super::persistence::store_lock::StoreLock;
use crate::domain::prompt_snippet::{
    EffectiveSnippet, EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};

const CATALOG_VERSION: u16 = 1;
const MAX_CATALOG_BYTES: u64 = 1_048_576;
const SNIPPETS_FILE: &str = "snippets.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnippetCatalogFile {
    version: u16,
    #[serde(default)]
    snippets: BTreeMap<SnippetId, SnippetDefinition>,
}

impl Default for SnippetCatalogFile {
    fn default() -> Self {
        Self {
            version: CATALOG_VERSION,
            snippets: BTreeMap::new(),
        }
    }
}

/// Errors returned while loading or mutating `snippets.toml`.
#[derive(Debug)]
pub enum SnippetCatalogError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Lock(String),
    Symlink(PathBuf),
    TooLarge(PathBuf),
    Malformed {
        path: PathBuf,
        source: toml::de::Error,
    },
    UnsupportedVersion {
        path: PathBuf,
        version: u16,
    },
    InvalidSnippet {
        path: PathBuf,
        id: SnippetId,
        reason: &'static str,
    },
    Conflict,
    AlreadyExists {
        scope: SnippetScope,
        id: SnippetId,
    },
}

impl fmt::Display for SnippetCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "could not access {}: {source}", path.display())
            }
            Self::Lock(message) => write!(formatter, "could not lock snippet catalog: {message}"),
            Self::Symlink(path) => {
                write!(
                    formatter,
                    "refusing symlink snippet catalog {}",
                    path.display()
                )
            }
            Self::TooLarge(path) => {
                write!(
                    formatter,
                    "snippet catalog {} exceeds 1 MiB",
                    path.display()
                )
            }
            Self::Malformed { path, source } => write!(
                formatter,
                "invalid snippet catalog {}: {source}",
                path.display()
            ),
            Self::UnsupportedVersion { path, version } => write!(
                formatter,
                "unsupported snippet catalog version {version} in {}",
                path.display()
            ),
            Self::InvalidSnippet { path, id, reason } => write!(
                formatter,
                "snippet \"{id}\" in {} is invalid: {reason}",
                path.display()
            ),
            Self::Conflict => formatter.write_str("snippet changed or was deleted"),
            Self::AlreadyExists { scope, id } => write!(
                formatter,
                "snippet \"{id}\" already exists in {} catalog",
                scope.as_str()
            ),
        }
    }
}

impl std::error::Error for SnippetCatalogError {}

/// Path to the global prompt snippet catalog (`<data_home>/snippets.toml`).
#[must_use]
pub fn global_catalog_path(data_home: &Path) -> PathBuf {
    data_home.join(SNIPPETS_FILE)
}

/// Path to the workspace prompt snippet catalog (`<workspace_root>/.usagi/snippets.toml`).
#[must_use]
pub fn workspace_catalog_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(".usagi").join(SNIPPETS_FILE)
}

fn catalog_path(data_home: &Path, workspace_root: &Path, scope: SnippetScope) -> PathBuf {
    match scope {
        SnippetScope::Global => global_catalog_path(data_home),
        SnippetScope::Workspace => workspace_catalog_path(workspace_root),
    }
}

fn ensure_not_symlink(path: &Path) -> Result<(), SnippetCatalogError> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(SnippetCatalogError::Symlink(path.to_owned()));
    }
    Ok(())
}

enum ReadBounded {
    NotRegularFile,
    TooLarge,
    Bytes(Vec<u8>),
}

#[cfg(unix)]
const READ_OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

fn read_regular_file_bounded(path: &Path) -> std::io::Result<ReadBounded> {
    use std::io::Read as _;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(READ_OPEN_FLAGS);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(ReadBounded::NotRegularFile);
    }
    let mut bytes = Vec::new();
    file.take(MAX_CATALOG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Ok(ReadBounded::TooLarge);
    }
    Ok(ReadBounded::Bytes(bytes))
}

fn read_optional(path: &Path) -> Result<Option<SnippetCatalogFile>, SnippetCatalogError> {
    let bytes = match read_regular_file_bounded(path) {
        Ok(ReadBounded::Bytes(bytes)) => bytes,
        Ok(ReadBounded::NotRegularFile) => {
            return Err(SnippetCatalogError::Io {
                path: path.to_owned(),
                source: std::io::Error::other("snippet catalog must be a regular file"),
            });
        }
        Ok(ReadBounded::TooLarge) => {
            return Err(SnippetCatalogError::TooLarge(path.to_owned()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(SnippetCatalogError::Symlink(path.to_owned()));
        }
        Err(source) => {
            return Err(SnippetCatalogError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let source = String::from_utf8(bytes).map_err(|error| SnippetCatalogError::Io {
        path: path.to_owned(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidData, error),
    })?;
    parse_source(path, &source).map(Some)
}

fn parse_source(path: &Path, source: &str) -> Result<SnippetCatalogFile, SnippetCatalogError> {
    let catalog: SnippetCatalogFile =
        toml::from_str(source).map_err(|source| SnippetCatalogError::Malformed {
            path: path.to_owned(),
            source,
        })?;
    if catalog.version != CATALOG_VERSION {
        return Err(SnippetCatalogError::UnsupportedVersion {
            path: path.to_owned(),
            version: catalog.version,
        });
    }
    for (id, definition) in &catalog.snippets {
        if let Err(reason) = definition.validate() {
            return Err(SnippetCatalogError::InvalidSnippet {
                path: path.to_owned(),
                id: id.clone(),
                reason,
            });
        }
    }
    Ok(catalog)
}

fn render_catalog_toml(catalog: &SnippetCatalogFile) -> String {
    let mut out = format!("version = {}\n", catalog.version);
    for (id, definition) in &catalog.snippets {
        out.push('\n');
        let _ = writeln!(out, "[snippets.{}]", id.as_str());
        let _ = writeln!(
            out,
            "title = {}",
            toml::Value::String(definition.title.clone())
        );
        let _ = writeln!(
            out,
            "body = {}",
            toml::Value::String(definition.body.clone())
        );
    }
    out
}

fn write_catalog(path: &Path, catalog: &SnippetCatalogFile) -> Result<(), SnippetCatalogError> {
    ensure_not_symlink(path)?;
    let serialized = render_catalog_toml(catalog);
    if serialized.len() as u64 > MAX_CATALOG_BYTES {
        return Err(SnippetCatalogError::TooLarge(path.to_owned()));
    }
    write_text_atomic(path, &serialized).map_err(|error| SnippetCatalogError::Io {
        path: path.to_owned(),
        source: std::io::Error::other(error),
    })
}

fn lock_for_scope(
    data_home: &Path,
    workspace_root: &Path,
    scope: SnippetScope,
) -> Result<StoreLock, SnippetCatalogError> {
    let dir = match scope {
        SnippetScope::Global => data_home.to_path_buf(),
        SnippetScope::Workspace => workspace_root.join(".usagi"),
    };
    StoreLock::acquire(&dir).map_err(|error| SnippetCatalogError::Lock(error.to_string()))
}

fn ensure_scope_parent_not_symlink(
    workspace_root: &Path,
    scope: SnippetScope,
) -> Result<(), SnippetCatalogError> {
    if scope == SnippetScope::Workspace {
        ensure_not_symlink(&workspace_root.join(".usagi"))?;
    }
    Ok(())
}

/// Load and deterministically merge the global and workspace snippet catalogs.
/// Workspace snippets override global snippets with the same [`SnippetId`].
/// Keep title and body verbatim for comparing against the stored definition.
/// Presentation trims the title and normalizes line endings for editing.
///
/// # Errors
///
/// Returns [`SnippetCatalogError`] if either file is a symlink, exceeds 1 MiB,
/// is unreadable, has malformed TOML, has an unsupported version, or contains an
/// invalid snippet definition.
pub fn load_effective(
    data_home: &Path,
    workspace_root: &Path,
) -> Result<EffectiveSnippetCatalog, SnippetCatalogError> {
    ensure_scope_parent_not_symlink(workspace_root, SnippetScope::Workspace)?;
    let global = read_optional(&global_catalog_path(data_home))?;
    let workspace = read_optional(&workspace_catalog_path(workspace_root))?;

    let mut merged: BTreeMap<SnippetId, EffectiveSnippet> = BTreeMap::new();
    if let Some(catalog) = global {
        for (id, definition) in catalog.snippets {
            merged.insert(
                id.clone(),
                EffectiveSnippet {
                    id,
                    title: definition.title,
                    body: definition.body,
                    scope: SnippetScope::Global,
                    shadows_global: false,
                },
            );
        }
    }
    if let Some(catalog) = workspace {
        for (id, definition) in catalog.snippets {
            let shadows_global = merged.contains_key(&id);
            merged.insert(
                id.clone(),
                EffectiveSnippet {
                    id,
                    title: definition.title,
                    body: definition.body,
                    scope: SnippetScope::Workspace,
                    shadows_global,
                },
            );
        }
    }

    Ok(EffectiveSnippetCatalog {
        snippets: merged.into_values().collect(),
    })
}

/// Create a snippet (`expected == None`) or replace the exact definition that
/// was loaded for editing, under the selected catalog layer's directory lock.
///
/// # Errors
///
/// Returns [`SnippetCatalogError::Conflict`] if an edited entry changed or was
/// removed. Also fails on invalid contents, duplicate create, lock/IO failure,
/// symlink refusal, or a corrupt catalog.
pub fn save_snippet(
    data_home: &Path,
    workspace_root: &Path,
    scope: SnippetScope,
    id: &SnippetId,
    definition: &SnippetDefinition,
    expected: Option<&SnippetDefinition>,
) -> Result<(), SnippetCatalogError> {
    let path = catalog_path(data_home, workspace_root, scope);
    if let Err(reason) = definition.validate() {
        return Err(SnippetCatalogError::InvalidSnippet {
            path,
            id: id.clone(),
            reason,
        });
    }
    ensure_scope_parent_not_symlink(workspace_root, scope)?;
    let _lock = lock_for_scope(data_home, workspace_root, scope)?;
    let mut catalog = read_optional(&path)?.unwrap_or_default();
    let current = catalog.snippets.get(id);
    if expected.is_some() && current != expected {
        return Err(SnippetCatalogError::Conflict);
    }
    if expected.is_none() && current.is_some() {
        return Err(SnippetCatalogError::AlreadyExists {
            scope,
            id: id.clone(),
        });
    }
    catalog.snippets.insert(
        id.clone(),
        SnippetDefinition {
            title: definition.title.trim().to_owned(),
            body: definition.body.clone(),
        },
    );
    write_catalog(&path, &catalog)
}

/// Delete one snippet from the selected catalog layer under an advisory directory lock.
/// Returns `Ok(true)` if an entry was removed and `Ok(false)` if absent.
///
/// # Errors
///
/// Returns [`SnippetCatalogError::Conflict`] if the definition changed since
/// confirmation opened. Also fails on lock/IO failure, symlinks, or a corrupt catalog.
pub fn delete_snippet(
    data_home: &Path,
    workspace_root: &Path,
    scope: SnippetScope,
    id: &SnippetId,
    expected: &SnippetDefinition,
) -> Result<bool, SnippetCatalogError> {
    let path = catalog_path(data_home, workspace_root, scope);
    ensure_scope_parent_not_symlink(workspace_root, scope)?;
    let _lock = lock_for_scope(data_home, workspace_root, scope)?;
    let Some(mut catalog) = read_optional(&path)? else {
        return Ok(false);
    };
    let Some(current) = catalog.snippets.get(id) else {
        return Ok(false);
    };
    if current != expected {
        return Err(SnippetCatalogError::Conflict);
    }
    catalog.snippets.remove(id);
    write_catalog(&path, &catalog)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn id(raw: &str) -> SnippetId {
        SnippetId::new(raw).expect("valid snippet id")
    }

    fn def(title: &str, body: &str) -> SnippetDefinition {
        SnippetDefinition {
            title: title.into(),
            body: body.into(),
        }
    }

    #[test]
    fn load_empty_save_override_and_delete_round_trip() {
        let home = tempdir().expect("home");
        let workspace = tempdir().expect("workspace");

        assert_eq!(
            load_effective(home.path(), workspace.path())
                .expect("empty load")
                .snippets,
            Vec::new()
        );

        save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Global,
            &id("review"),
            &def("  Global Review  ", "Check global checklist"),
            None,
        )
        .expect("save global");
        save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Global,
            &id("tests"),
            &def("Run Tests", "Run cargo test"),
            None,
        )
        .expect("save second global");

        // Duplicate create in the same scope fails closed.
        let dup = save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Global,
            &id("review"),
            &def("Other", "Other"),
            None,
        )
        .expect_err("duplicate create must fail");
        assert!(dup.to_string().contains("already exists"));

        // Workspace layer overrides global with shadows_global == true.
        save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Workspace,
            &id("review"),
            &def("Repo Review", "Check repo checklist"),
            None,
        )
        .expect("save workspace override");

        let effective = load_effective(home.path(), workspace.path()).expect("merged");
        assert_eq!(effective.snippets.len(), 2);
        assert_eq!(effective.snippets[0].id, id("review"));
        assert_eq!(effective.snippets[0].title, "Repo Review");
        assert_eq!(effective.snippets[0].body, "Check repo checklist");
        assert_eq!(effective.snippets[0].scope, SnippetScope::Workspace);
        assert!(effective.snippets[0].shadows_global);
        assert_eq!(effective.snippets[1].id, id("tests"));
        assert_eq!(effective.snippets[1].scope, SnippetScope::Global);
        assert!(!effective.snippets[1].shadows_global);

        // Overwrite updates in place.
        save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Workspace,
            &id("review"),
            &def("Updated Repo Review", "Updated checklist"),
            Some(&def("Repo Review", "Check repo checklist")),
        )
        .expect("overwrite workspace");
        let updated = load_effective(home.path(), workspace.path()).expect("reloaded");
        assert_eq!(updated.snippets[0].title, "Updated Repo Review");
        assert_eq!(updated.snippets[0].body, "Updated checklist");

        // Deleting the override reveals the global entry again. A retry must
        // still address the workspace even when the global entry is visible.
        let delete_override = || {
            delete_snippet(
                home.path(),
                workspace.path(),
                SnippetScope::Workspace,
                &id("review"),
                &def("Updated Repo Review", "Updated checklist"),
            )
        };
        assert!(delete_override().expect("delete override"));
        assert!(!delete_override().expect("delete absent entry"));
        let fallback = load_effective(home.path(), workspace.path()).expect("fallback");
        assert_eq!(fallback.snippets[0].title, "Global Review");
        assert_eq!(fallback.snippets[0].scope, SnippetScope::Global);
        assert!(!fallback.snippets[0].shadows_global);

        // Delete when file does not exist returns Ok(false).
        let fresh = tempdir().expect("fresh");
        assert!(
            !delete_snippet(
                fresh.path(),
                workspace.path(),
                SnippetScope::Global,
                &id("review"),
                &def("Updated Repo Review", "Updated checklist"),
            )
            .expect("delete missing catalog")
        );
    }

    #[test]
    fn mutations_compare_only_the_selected_stored_definition() {
        let home = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let (data, root) = (home.path(), workspace.path());
        let path = global_catalog_path(data);
        let scope = SnippetScope::Global;
        let key = id("review");
        let original = def("  Review  ", "one\r\ntwo");
        let draft = def("My review", "my draft");
        let mut catalog = SnippetCatalogFile::default();
        catalog.snippets.insert(key.clone(), original.clone());
        write_catalog(&path, &catalog).unwrap();
        let loaded = load_effective(data, root).unwrap().snippets.pop().unwrap();
        assert_eq!(def(&loaded.title, &loaded.body), original);

        // Even edits that would look identical in a normalized input field
        // are visible to the comparison under the write lock.
        for changed in [
            def("Review", &original.body),
            def(&original.title, "one\ntwo"),
        ] {
            catalog.snippets.insert(key.clone(), changed);
            write_catalog(&path, &catalog).unwrap();
            let before = fs::read(&path).unwrap();
            let err = save_snippet(data, root, scope, &key, &draft, Some(&original)).unwrap_err();
            assert!(matches!(err, SnippetCatalogError::Conflict));
            assert_eq!(err.to_string(), "snippet changed or was deleted");
            assert!(matches!(
                delete_snippet(data, root, scope, &key, &original),
                Err(SnippetCatalogError::Conflict)
            ));
            assert_eq!(fs::read(&path).unwrap(), before);
        }

        // Changes to another ID or layer never invalidate this snapshot.
        catalog.snippets.insert(key.clone(), original.clone());
        write_catalog(&path, &catalog).unwrap();
        let other = def("Other", "different body");
        save_snippet(data, root, scope, &id("other"), &other, None).unwrap();
        save_snippet(data, root, SnippetScope::Workspace, &key, &other, None).unwrap();
        save_snippet(data, root, scope, &key, &draft, Some(&original)).unwrap();
        assert!(delete_snippet(data, root, scope, &key, &draft).unwrap());
        assert!(!delete_snippet(data, root, scope, &key, &draft).unwrap());
        assert!(matches!(
            save_snippet(data, root, scope, &key, &draft, Some(&draft)),
            Err(SnippetCatalogError::Conflict)
        ));
        let remaining = read_optional(&path).unwrap().unwrap();
        assert_eq!(
            remaining.snippets,
            BTreeMap::from([(id("other"), other.clone())])
        );
        let workspace = read_optional(&workspace_catalog_path(root))
            .unwrap()
            .unwrap();
        assert_eq!(workspace.snippets[&key], other);
    }

    #[test]
    fn rejects_invalid_version_unknown_fields_oversized_invalid_entries_and_utf8() {
        let home = tempdir().expect("home");
        let workspace = tempdir().expect("workspace");
        let path = global_catalog_path(home.path());

        fs::write(&path, "version = 2\n").expect("write v2");
        let err = load_effective(home.path(), workspace.path()).expect_err("v2");
        assert!(
            err.to_string()
                .contains("unsupported snippet catalog version 2")
        );

        fs::write(&path, "version = 1\nunknown = true\n").expect("write unknown");
        let err = load_effective(home.path(), workspace.path()).expect_err("unknown field");
        assert!(err.to_string().contains("invalid snippet catalog"));

        fs::write(
            &path,
            "version = 1\n[snippets.bad]\ntitle = \"  \"\nbody = \"hello\"\n",
        )
        .expect("write invalid snippet");
        let err = load_effective(home.path(), workspace.path()).expect_err("empty title");
        assert!(err.to_string().contains("snippet title is required"));

        fs::write(&path, [0xff, 0xfe]).expect("write invalid utf8");
        let err = load_effective(home.path(), workspace.path()).expect_err("bad utf8");
        assert!(err.to_string().contains("could not access"));

        let exact_limit = usize::try_from(MAX_CATALOG_BYTES).unwrap();
        let mut exact_valid = b"version = 1\n".to_vec();
        exact_valid.resize(exact_limit, b' ');
        fs::write(&path, exact_valid).expect("write exact limit");
        assert_eq!(
            load_effective(home.path(), workspace.path())
                .expect("exact 1 MiB catalog is accepted")
                .snippets,
            Vec::new()
        );

        let oversized = vec![b'a'; exact_limit + 1];
        fs::write(&path, oversized).expect("write oversized");
        let err = load_effective(home.path(), workspace.path()).expect_err("oversized");
        assert!(err.to_string().contains("exceeds 1 MiB"));

        let err = save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Workspace,
            &id("bad"),
            &def("", "body"),
            None,
        )
        .expect_err("save invalid");
        assert!(err.to_string().contains("snippet title is required"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_catalog_for_read_and_write() {
        use std::os::unix::fs::symlink;

        let home = tempdir().expect("home");
        let workspace = tempdir().expect("workspace");
        let target = home.path().join("outside.toml");
        fs::write(&target, "version = 1\n").expect("write target");
        symlink(&target, global_catalog_path(home.path())).expect("symlink");

        let read_err = load_effective(home.path(), workspace.path()).expect_err("symlink read");
        assert!(read_err.to_string().contains("refusing symlink"));

        let save_err = save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Global,
            &id("review"),
            &def("Review", "Body"),
            None,
        )
        .expect_err("symlink write");
        assert!(save_err.to_string().contains("refusing symlink"));

        // Symlinked workspace `.usagi` directory must be refused before locking/reading/writing.
        let outside_dir = tempdir().expect("outside dir");
        fs::write(
            outside_dir.path().join("snippets.toml"),
            "version = 1\n[snippets.keep]\ntitle = \"Keep\"\nbody = \"Keep\"\n",
        )
        .expect("outside snippets");
        let sym_ws = tempdir().expect("sym ws");
        symlink(outside_dir.path(), sym_ws.path().join(".usagi")).expect("symlink .usagi");
        let clean_home = tempdir().expect("clean home");
        assert!(
            load_effective(clean_home.path(), sym_ws.path())
                .expect_err("workspace .usagi symlink load")
                .to_string()
                .contains("refusing symlink")
        );
        assert!(
            save_snippet(
                clean_home.path(),
                sym_ws.path(),
                SnippetScope::Workspace,
                &id("escape"),
                &def("Escape", "Nope"),
                None,
            )
            .expect_err("workspace .usagi symlink save")
            .to_string()
            .contains("refusing symlink")
        );
        assert!(
            delete_snippet(
                clean_home.path(),
                sym_ws.path(),
                SnippetScope::Workspace,
                &id("keep"),
                &def("Keep", "Keep"),
            )
            .expect_err("workspace .usagi symlink delete")
            .to_string()
            .contains("refusing symlink")
        );
        let outside_after =
            fs::read_to_string(outside_dir.path().join("snippets.toml")).expect("still intact");
        assert!(outside_after.contains("keep"));
        assert!(!outside_after.contains("escape"));

        // Named pipe (FIFO) at catalog path must not block and must be refused as non-regular.
        let fifo_home = tempdir().expect("fifo home");
        let fifo_path = global_catalog_path(fifo_home.path());
        let c_path =
            std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("cstr path");
        // SAFETY: `c_path` is a valid NUL-terminated path and `mkfifo` only reads it.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let fifo_err = load_effective(fifo_home.path(), workspace.path()).expect_err("fifo read");
        assert!(fifo_err.to_string().contains("regular file"), "{fifo_err}");
    }

    #[test]
    fn reports_io_and_lock_errors_cleanly() {
        let dir = tempdir().expect("dir");
        let blocking_file = dir.path().join("not-a-dir");
        fs::write(&blocking_file, "file").expect("blocking file");

        let err = save_snippet(
            &blocking_file,
            dir.path(),
            SnippetScope::Global,
            &id("review"),
            &def("Review", "Body"),
            None,
        )
        .expect_err("lock failure");
        assert!(err.to_string().contains("could not lock snippet catalog"));

        // Make snippets.toml a directory so reading and writing fail with IO errors.
        let ws = tempdir().expect("ws");
        let dir_catalog = workspace_catalog_path(ws.path());
        fs::create_dir_all(&dir_catalog).expect("dir at catalog path");
        let err = load_effective(dir.path(), ws.path()).expect_err("dir read");
        assert!(err.to_string().contains("could not access"));
        let write_err =
            write_catalog(&dir_catalog, &SnippetCatalogFile::default()).expect_err("dir write");
        assert!(write_err.to_string().contains("could not access"));

        // Make `.usagi` a regular file so open hits ENOTDIR.
        let file_usagi = tempdir().expect("file usagi");
        fs::write(file_usagi.path().join(".usagi"), "not a dir").expect("write .usagi file");
        let enotdir = load_effective(dir.path(), file_usagi.path()).expect_err("enotdir");
        assert!(enotdir.to_string().contains("could not access"));
        assert!(format!("{enotdir:?}").contains("Io"));
    }

    #[test]
    fn write_catalog_enforces_exact_one_mib_limit_and_round_trips_toml_escapes() {
        let home = tempdir().expect("home");
        let workspace = tempdir().expect("workspace");

        // Special characters (quotes, backslashes, triple quotes, newlines, tabs, Unicode) round-trip cleanly.
        let tricky = def(
            "Quote \"and\" \\slash\\ 日本語",
            "line1 \"\"\"triple\"\"\"\n\t\\backslash\\ and 日本語",
        );
        save_snippet(
            home.path(),
            workspace.path(),
            SnippetScope::Workspace,
            &id("tricky"),
            &tricky,
            None,
        )
        .expect("save tricky");
        let loaded = load_effective(home.path(), workspace.path()).expect("load tricky");
        assert_eq!(loaded.snippets.len(), 1);
        assert_eq!(loaded.snippets[0].title, tricky.title);
        assert_eq!(loaded.snippets[0].body, tricky.body);

        // Exact 1 MiB serialized catalog succeeds; 1 MiB + 1 byte is rejected before overwriting.
        let limit = usize::try_from(MAX_CATALOG_BYTES).unwrap();
        let mut catalog = SnippetCatalogFile::default();
        for idx in 0..16 {
            catalog.snippets.insert(
                id(&format!("chunk-{idx:02}")),
                def("Chunk", &"x".repeat(65_000)),
            );
        }
        let filler_id = id("filler");
        catalog.snippets.insert(filler_id.clone(), def("F", "a"));
        let base_len = render_catalog_toml(&catalog).len();
        assert!(base_len < limit, "base_len={base_len}");
        let exact_body_len = 1 + (limit - base_len);
        catalog
            .snippets
            .insert(filler_id.clone(), def("F", &"a".repeat(exact_body_len)));
        assert_eq!(render_catalog_toml(&catalog).len(), limit);

        let target = global_catalog_path(home.path());
        write_catalog(&target, &catalog).expect("exact 1 MiB write succeeds");
        assert_eq!(
            fs::metadata(&target).expect("stat").len(),
            MAX_CATALOG_BYTES
        );

        catalog
            .snippets
            .insert(filler_id, def("F", &"a".repeat(exact_body_len + 1)));
        assert_eq!(render_catalog_toml(&catalog).len(), limit + 1);
        let too_large = write_catalog(&target, &catalog).expect_err("1 MiB + 1 write fails");
        assert!(matches!(too_large, SnippetCatalogError::TooLarge(_)));
        assert!(too_large.to_string().contains("exceeds 1 MiB"));
        // Existing catalog on disk remains intact and readable after refused oversized save.
        let still_ok = load_effective(home.path(), workspace.path()).expect("catalog still valid");
        assert_eq!(still_ok.snippets.len(), 18);
    }
}
