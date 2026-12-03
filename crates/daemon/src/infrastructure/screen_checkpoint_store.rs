//! Owner-only filesystem store for immutable screen checkpoint objects.
//!
//! Objects live under `<data-dir>/daemon/screens/<terminal-id>/<digest>.json`.
//! Existing objects are never overwritten: writes use a private temporary file,
//! fsync, and atomic rename, while directories and files keep `0700`/`0600`
//! permissions.

use std::fs;
use std::path::{Path, PathBuf};

use usagi_core::domain::id::TerminalId;

use crate::infrastructure::unix_transport::{
    ensure_private_dir_all, read_private_bytes_if_present, write_private_file,
};
use crate::usecase::screen_checkpoint::{ScreenCheckpointError, ScreenCheckpointStore};

const SCREENS_DIR: &str = "screens";
const JSON_EXT: &str = ".json";

/// Filesystem-backed immutable checkpoint store inside `<data-dir>/daemon/screens`.
#[derive(Debug, Clone)]
pub struct FsScreenCheckpointStore {
    root: PathBuf,
}

impl FsScreenCheckpointStore {
    /// Bind the store under `<data_dir>/daemon/screens`.
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("daemon").join(SCREENS_DIR),
        }
    }

    fn is_valid_digest(digest: &str) -> bool {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    fn terminal_dir(&self, terminal_id: TerminalId) -> PathBuf {
        self.root.join(terminal_id.as_str())
    }

    fn object_path(&self, terminal_id: TerminalId, digest: &str) -> Option<PathBuf> {
        Self::is_valid_digest(digest).then(|| {
            self.terminal_dir(terminal_id)
                .join(format!("{digest}{JSON_EXT}"))
        })
    }
}

fn store_unavailable<E>(_: E) -> ScreenCheckpointError {
    ScreenCheckpointError::StoreUnavailable
}

impl ScreenCheckpointStore for FsScreenCheckpointStore {
    fn write_immutable(
        &mut self,
        terminal_id: TerminalId,
        digest: &str,
        bytes: &[u8],
    ) -> Result<u64, ScreenCheckpointError> {
        let Some(path) = self.object_path(terminal_id, digest) else {
            return Err(ScreenCheckpointError::InvalidFormat);
        };
        let dir = self.terminal_dir(terminal_id);
        ensure_private_dir_all(&dir).map_err(store_unavailable)?;
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_file() {
                return Ok(meta.len());
            }
            return Err(ScreenCheckpointError::StoreUnavailable);
        }
        let file_name = format!("{digest}.json");
        let temp_prefix = format!(".{digest}.tmp.");
        write_private_file(&dir, &file_name, &temp_prefix, bytes).map_err(store_unavailable)?;
        Ok(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
    }

    fn read_immutable(
        &self,
        terminal_id: TerminalId,
        digest: &str,
    ) -> Result<Option<Vec<u8>>, ScreenCheckpointError> {
        let Some(path) = self.object_path(terminal_id, digest) else {
            return Err(ScreenCheckpointError::InvalidFormat);
        };
        read_private_bytes_if_present(&path).map_err(store_unavailable)
    }

    fn list_objects(&self) -> Result<Vec<(TerminalId, String, u64)>, ScreenCheckpointError> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(store_unavailable(error)),
        };
        let mut results = Vec::new();
        for entry in entries.flatten() {
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let Some(terminal_id) = is_dir
                .then(|| entry.file_name().into_string().ok())
                .flatten()
                .and_then(|name| TerminalId::parse(&name).ok())
            else {
                continue;
            };
            let Ok(files) = fs::read_dir(entry.path()) else {
                continue;
            };
            for file in files.flatten() {
                let Some((digest, size)) = fs::symlink_metadata(file.path())
                    .ok()
                    .filter(|meta| meta.file_type().is_file())
                    .and_then(|meta| {
                        let name = file.file_name().into_string().ok()?;
                        let digest = name.strip_suffix(JSON_EXT)?;
                        Self::is_valid_digest(digest).then(|| (digest.to_owned(), meta.len()))
                    })
                else {
                    continue;
                };
                results.push((terminal_id, digest, size));
            }
        }
        results.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(results)
    }

    fn remove_object(
        &mut self,
        terminal_id: TerminalId,
        digest: &str,
    ) -> Result<(), ScreenCheckpointError> {
        let Some(path) = self.object_path(terminal_id, digest) else {
            return Err(ScreenCheckpointError::InvalidFormat);
        };
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(ScreenCheckpointError::StoreUnavailable),
        }
        let dir = self.terminal_dir(terminal_id);
        let _ = fs::remove_dir(&dir);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use usagi_core::domain::id::TerminalId;

    use super::FsScreenCheckpointStore;
    use crate::usecase::screen_checkpoint::{
        ScreenCheckpointError, ScreenCheckpointStore, sha256_hex,
    };

    #[test]
    fn fs_store_writes_reads_lists_deduplicates_and_removes_privately() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = FsScreenCheckpointStore::new(tmp.path());
        assert_eq!(store.list_objects().unwrap(), []);

        let id = TerminalId::new();
        let bytes = br#"{"hello":"world"}"#;
        let digest = sha256_hex(bytes);

        let size = store.write_immutable(id, &digest, bytes).unwrap();
        assert_eq!(size, bytes.len() as u64);
        // Existing object is never overwritten.
        let dup_size = store.write_immutable(id, &digest, b"other").unwrap();
        assert_eq!(dup_size, bytes.len() as u64);
        assert_eq!(
            store.read_immutable(id, &digest).unwrap().as_deref(),
            Some(bytes.as_slice())
        );

        let object_path = tmp
            .path()
            .join("daemon")
            .join("screens")
            .join(id.as_str())
            .join(format!("{digest}.json"));
        let mode = fs::metadata(&object_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Unrelated files/dirs are ignored by list_objects.
        let screens = tmp.path().join("daemon").join("screens");
        fs::write(screens.join("stray.txt"), b"x").unwrap();
        fs::create_dir(screens.join("not-a-uuid")).unwrap();
        fs::write(screens.join(id.as_str()).join("temp.tmp"), b"x").unwrap();
        fs::create_dir(screens.join(id.as_str()).join("subdir")).unwrap();
        assert_eq!(
            store.list_objects().unwrap(),
            vec![(id, digest.clone(), bytes.len() as u64)]
        );

        store.remove_object(id, &digest).unwrap();
        // Removing an already absent object is idempotent.
        store.remove_object(id, &digest).unwrap();
        assert_eq!(store.read_immutable(id, &digest).unwrap(), None);
    }

    #[test]
    fn fs_store_rejects_invalid_digests_and_non_file_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = FsScreenCheckpointStore::new(tmp.path());
        let id = TerminalId::new();

        assert_eq!(
            store.write_immutable(id, "../escape", b"x"),
            Err(ScreenCheckpointError::InvalidFormat)
        );
        assert_eq!(
            store.write_immutable(id, &"g".repeat(64), b"x"),
            Err(ScreenCheckpointError::InvalidFormat)
        );
        assert_eq!(
            store.write_immutable(id, &"a".repeat(63), b"x"),
            Err(ScreenCheckpointError::InvalidFormat)
        );
        assert_eq!(
            store.read_immutable(id, "short"),
            Err(ScreenCheckpointError::InvalidFormat)
        );
        assert_eq!(
            store.remove_object(id, "short"),
            Err(ScreenCheckpointError::InvalidFormat)
        );

        // Non-file target at object path inside a valid private dir is rejected on write.
        let digest = sha256_hex(b"abc");
        let existing_digest = sha256_hex(b"seed");
        store
            .write_immutable(id, &existing_digest, b"seed")
            .unwrap();
        let dir = tmp.path().join("daemon").join("screens").join(id.as_str());
        fs::create_dir(dir.join(format!("{digest}.json"))).unwrap();
        assert_eq!(
            store.write_immutable(id, &digest, b"abc"),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        assert_eq!(
            store.remove_object(id, &digest),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        assert_eq!(
            store.read_immutable(id, &digest),
            Err(ScreenCheckpointError::StoreUnavailable)
        );

        // Unreadable terminal directory is skipped by list_objects rather than failing the scan.
        let unreadable_id = TerminalId::new();
        let unreadable_dir = tmp
            .path()
            .join("daemon")
            .join("screens")
            .join(unreadable_id.as_str());
        fs::create_dir(&unreadable_dir).unwrap();
        fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let listed = store.list_objects().unwrap();
        fs::set_permissions(&unreadable_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(listed, vec![(id, existing_digest, 4)]);

        // Root blocked by regular file fails list and write.
        let blocked = tempfile::tempdir().unwrap();
        fs::create_dir_all(blocked.path().join("daemon")).unwrap();
        fs::write(blocked.path().join("daemon").join("screens"), b"file").unwrap();
        let mut blocked_store = FsScreenCheckpointStore::new(blocked.path());
        assert_eq!(
            blocked_store.list_objects(),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        assert_eq!(
            blocked_store.write_immutable(id, &digest, b"abc"),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
    }
}
