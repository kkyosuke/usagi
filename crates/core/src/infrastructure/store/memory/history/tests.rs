use super::*;
use crate::infrastructure::persistence::json_file::{AtomicWriteStage, fail_next_atomic_write};

fn store(root: &Path) -> MemoryStore {
    let mut store = MemoryStore::new(root);
    store.managed = true;
    store
}

fn note(body: &str) -> Memory {
    Memory::from_markdown(&format!("---\nname: note\ntitle: Note\ntype: feedback\nrelated: [other]\ncreated_at: 2026-07-01T00:00:00Z\nupdated_at: 2026-07-01T00:00:00Z\n---\n{body}\n")).unwrap()
}

#[test]
fn history_is_scoped_to_managed_data_home_and_disabled_by_default() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path().join("agent-memory");
    let root = base.join(WorkspaceId::new().as_str());
    assert!(managed_root(&root, Some(home.path())));
    assert!(!managed_root(&root, None));
    assert!(!managed_root(&base.join("demo"), Some(home.path())));
    assert!(!managed_root(&root, Some(&home.path().join("other"))));
    assert!(MemoryStore::new(home.path()).enable_history().is_err());
    let store = store(&root);
    store.write(&note("one")).unwrap();
    store.write(&note("two")).unwrap();
    assert!(store.history().unwrap().is_none());
    assert!(!store.archive_path().unwrap().exists());
    assert!(!managed_root(&root, Some(&base)));
    #[cfg(unix)]
    {
        let alias = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&base, alias.path().join("agent-memory")).unwrap();
        assert!(managed_root(
            &root.canonicalize().unwrap(),
            Some(alias.path())
        ));
    }
}

#[test]
fn history_round_trips_updates_and_deletes_without_clobbering() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store(tmp.path());
    store.enable_history().unwrap();
    store.write(&note("before")).unwrap();
    assert_eq!(store.history().unwrap().unwrap().len(), 0);
    store.write(&note("after")).unwrap();
    store.enable_history().unwrap();
    let entries = store.history().unwrap().unwrap();
    assert_eq!(entries.len(), 1);
    let id = entries[0].id;
    assert!(store.restore_revision(id, None).is_err());
    assert_eq!(store.read("note").unwrap().unwrap().body, "after");
    assert!(store.restore_revision(id, Some("../escape")).is_err());
    assert!(store.restore_revision(id, Some("memory")).is_err());
    store.restore_revision(id, Some("copy")).unwrap();
    let copy = store.read("copy").unwrap().unwrap();
    assert_eq!(copy.name, "copy");
    assert_eq!(copy.body, "before");
    assert_eq!(copy.related, note("before").related);
    assert_eq!(copy.created_at, note("before").created_at);
    assert!(store.restore_revision(id, Some("copy")).is_err());
    assert!(store.remove("note").unwrap());
    let entries = store.history().unwrap().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].id, id);
    store.restore_revision(entries[0].id, None).unwrap();
    assert_eq!(store.read("note").unwrap().unwrap().body, "after");
    assert_eq!(store.summaries().unwrap().len(), 2);
    assert!(
        fs::read_to_string(store.toc_path())
            .unwrap()
            .contains("note.md")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(store.archive_path().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    store.disable_history().unwrap();
    store.disable_history().unwrap();
    assert!(!store.archive_path().unwrap().exists());
    assert!(store.restore_revision(id, None).is_err());
    assert_eq!(store.read("copy").unwrap().unwrap(), copy);
}

#[test]
fn history_expires_the_oldest_revision_and_rejects_invalid_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store(tmp.path());
    store.enable_history().unwrap();
    store.write(&note("zero")).unwrap();
    store.write(&note("first")).unwrap();
    let expired = store.history().unwrap().unwrap()[0].id;
    for index in 0..MAX_VERSIONS {
        store.write(&note(&format!("body {index}"))).unwrap();
    }
    assert_eq!(store.history().unwrap().unwrap().len(), MAX_VERSIONS);
    assert!(store.restore_revision(expired, Some("too-old")).is_err());
    fs::write(store.dir().join("other.md"), note("other").to_markdown()).unwrap();
    store.remove("other").unwrap();
    let id = store.history().unwrap().unwrap()[0].id;
    assert!(store.restore_revision(id, None).is_err());
    store.restore_revision(id, Some("other")).unwrap();
    assert_eq!(store.read("other").unwrap().unwrap().name, "other");
}

#[test]
fn history_rejects_excess_versions_without_discarding_the_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store(tmp.path());
    store.write(&note("current")).unwrap();
    let entries: Vec<_> = (0..=MAX_VERSIONS)
        .map(|_| Snapshot {
            revision: Revision {
                id: OperationId::new(),
                name: "note".to_owned(),
                saved_at: Utc::now(),
            },
            source: note("previous").to_markdown(),
        })
        .collect();
    store.save_archive(&entries).unwrap();
    let path = store.archive_path().unwrap();
    let original = fs::read(&path).unwrap();
    assert!(store.history().is_err());
    assert!(store.remove("note").is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(store.read("note").unwrap().unwrap().body, "current");
}

#[test]
fn history_failures_leave_the_current_memory_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store(tmp.path());
    store.enable_history().unwrap();
    let path = store.archive_path().unwrap();
    store.write(&note("original")).unwrap();
    fail_next_atomic_write(&path, AtomicWriteStage::Rename);
    assert!(store.write(&note("changed")).is_err());
    assert_eq!(store.history().unwrap().unwrap().len(), 0);
    fs::write(&path, "invalid").unwrap();
    assert!(store.remove("note").is_err());
    assert!(store.enable_history().is_err());
    assert_eq!(store.read("note").unwrap().unwrap().body, "original");
    assert!(read_source(&path, 1).is_err());
    store.disable_history().unwrap();
    fs::create_dir(&path).unwrap();
    assert!(store.disable_history().is_err());
    assert!(store.history().is_err());
    #[cfg(unix)]
    {
        fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(store.dir().join("note.md"), &path).unwrap();
        assert!(store.remove("note").is_err());
        assert!(store.dir().join("note.md").exists());
    }
}
