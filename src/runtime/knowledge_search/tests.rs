use super::*;
use std::fs;

fn memory(root: &Path, file: &str, name: &str, body: &str) {
    fs::create_dir_all(root.join(".usagi/memory")).unwrap();
    fs::write(root.join(".usagi/memory").join(file), format!("---\nname: {name}\ntitle: Remember this\ntype: project\ncreated_at: 2026-10-20T00:00:00Z\nupdated_at: 2026-10-20T00:00:00Z\n---\n{body}\n")).unwrap();
}

#[test]
fn knowledge_search_uses_body_matching_and_exact_source_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut reader = KnowledgeSearch::new(root);
    assert_eq!(reader.search("", Arc::default()), Results::default());
    memory(root, "noncanonical.md", "memory-name", "NEEDLE 日本語");
    memory(root, "other.md", "other-name", "unrelated");
    let results = reader.search("NeEdLe", Arc::default());
    assert_eq!(results.documents.len(), 1);
    assert_eq!(results.errors, [] as [std::string::String; 0]);
    assert_eq!(results.documents[0].path, ".usagi/memory/noncanonical.md");
    assert_eq!(results.documents[0].title, "memory-name · Remember this");
    assert_eq!(results.documents[0].detail, "project");
    for doc in results.documents {
        let lines = reader.read(&doc.path).unwrap().join("\n");
        assert!(lines.to_lowercase().contains("needle"));
    }
    assert_eq!(reader.search("日本語", Arc::default()).documents.len(), 1);
    assert_eq!(
        reader.search("memory-name", Arc::default()).documents.len(),
        1
    );
    assert_eq!(reader.search("Remember", Arc::default()).documents.len(), 2);
    assert_eq!(
        reader.search("missing", Arc::default()).documents,
        [] as [usagi_tui::usecase::application::knowledge_search::Document; 0]
    );
}

#[test]
fn knowledge_search_limits_results_and_reports_store_failure() {
    let tmp = tempfile::tempdir().unwrap();
    for number in 1..=102 {
        memory(
            tmp.path(),
            &format!("m{number}.md"),
            &format!("m{number}"),
            "",
        );
    }
    let mut reader = KnowledgeSearch::new(tmp.path());
    let result = reader.search("", Arc::default());
    assert_eq!(result.documents.len(), 100);
    assert_eq!(result.omitted, 2);
    fs::remove_dir_all(tmp.path().join(".usagi/memory")).unwrap();
    fs::write(tmp.path().join(".usagi/memory"), "not a directory").unwrap();
    let result = reader.search("Remember", Arc::default());
    assert_eq!(result.documents.len(), 0);
    assert_eq!(result.errors.len(), 1);
}

#[test]
fn knowledge_search_preview_rejects_missing_escaping_symlink_and_oversized_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let mut reader = KnowledgeSearch::new(tmp.path());
    for path in [
        "README.md",
        ".usagi/memory/../secret.md",
        ".usagi/memory/",
        ".usagi/memory/a.txt",
        ".usagi/issues/001-retired.md",
        ".usagi/memory/MEMORY.md",
        ".usagi/memory/missing.md",
    ] {
        assert!(reader.read(path).is_err(), "{path}");
    }
    memory(tmp.path(), "large.md", "large", &"x".repeat(512 * 1024));
    assert!(
        reader
            .read(".usagi/memory/large.md")
            .unwrap_err()
            .contains("512 KiB")
    );
    fs::write(tmp.path().join("secret.md"), "secret").unwrap();
    std::os::unix::fs::symlink(
        tmp.path().join("secret.md"),
        tmp.path().join(".usagi/memory/link.md"),
    )
    .unwrap();
    assert!(reader.read(".usagi/memory/link.md").is_err());
}

#[test]
fn knowledge_search_cancels_a_held_store_lock() {
    use std::sync::mpsc;
    use std::time::Duration;
    let tmp = tempfile::tempdir().unwrap();
    let mut reader = KnowledgeSearch::new(tmp.path());
    assert_eq!(
        reader.search("", Arc::new(AtomicBool::new(true))),
        Results::default()
    );
    assert!(!tmp.path().join(".usagi").exists());

    let tmp = tempfile::tempdir().unwrap();
    memory(tmp.path(), "m.md", "m", "needle");
    let store_dir = tmp.path().join(".usagi/memory");
    fs::write(store_dir.join(".derived-dirty"), "repair").unwrap();
    let held = usagi_core::infrastructure::persistence::store_lock::StoreLock::acquire(&store_dir)
        .unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let mut reader = KnowledgeSearch::new(tmp.path());
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        sender.send(reader.search("", worker_cancelled)).unwrap();
    });
    assert!(receiver.recv_timeout(Duration::from_millis(50)).is_err());
    cancelled.store(true, Ordering::Release);
    let result = receiver.recv_timeout(Duration::from_secs(5));
    // Always release and join, including on a regression, before asserting.
    drop(held);
    worker.join().unwrap();
    assert_eq!(result.unwrap(), Results::default());
    // A cancelled empty-query listing must not rebuild the missing index.
    assert!(!tmp.path().join(".usagi/memory/index.json").exists());
}

#[test]
fn knowledge_search_with_fallback_prefers_primary_store_when_provisioned() {
    let primary = tempfile::tempdir().unwrap();
    let fallback = tempfile::tempdir().unwrap();
    let mut reader = KnowledgeSearch::with_fallback(primary.path(), fallback.path());
    assert_eq!(reader.search("", Arc::default()), Results::default());

    memory(fallback.path(), "legacy.md", "legacy-note", "from-fallback");
    let results = reader.search("from-fallback", Arc::default());
    assert_eq!(results.documents.len(), 1);
    assert!(
        reader
            .read(&results.documents[0].path)
            .unwrap()
            .join("\n")
            .contains("from-fallback")
    );

    memory(primary.path(), "managed.md", "managed-note", "from-primary");
    assert_eq!(
        reader.search("from-fallback", Arc::default()).documents,
        [] as [usagi_tui::usecase::application::knowledge_search::Document; 0]
    );
    let results = reader.search("from-primary", Arc::default());
    assert_eq!(results.documents.len(), 1);
    assert!(
        reader
            .read(&results.documents[0].path)
            .unwrap()
            .join("\n")
            .contains("from-primary")
    );
}

#[test]
fn memory_source_stem_rejects_traversal_reserved_and_malformed_paths() {
    assert_eq!(memory_source_stem(".usagi/memory/note.md"), Ok("note"));
    for invalid in [
        "README.md",
        ".usagi/memory/",
        ".usagi/memory/.md",
        ".usagi/memory/a.txt",
        ".usagi/memory/a.MD",
        ".usagi/memory/MEMORY.md",
        ".usagi/memory/memory.md",
        ".usagi/memory/Memory.md",
        ".usagi/memory/../secret.md",
        ".usagi/memory/sub/note.md",
        ".usagi/memory/sub\\note.md",
        ".usagi/memory/..md",
        ".usagi/memory/...md",
    ] {
        assert_eq!(
            memory_source_stem(invalid),
            Err("Invalid Memory source".to_owned()),
            "{invalid}"
        );
    }
}

#[test]
fn knowledge_search_crud_creates_edits_preserves_metadata_and_deletes() {
    use usagi_core::domain::memory::MemoryType;

    let tmp = tempfile::tempdir().unwrap();
    let mut store_port = KnowledgeSearch::new(tmp.path());

    // Create new memory (slugifies name and trims whitespace).
    let created = store_port
        .save_memory(
            &EditableMemory {
                name: "  Release Checklist  ".into(),
                title: "  Deploy steps  ".into(),
                kind: MemoryType::Feedback,
                body: "line 1\nline 2".into(),
            },
            false,
        )
        .unwrap();
    assert_eq!(created.name, "release-checklist");
    assert_eq!(created.title, "Deploy steps");
    assert_eq!(created.kind, MemoryType::Feedback);
    assert_eq!(created.body, "line 1\nline 2");
    assert!(
        tmp.path()
            .join(".usagi/memory/release-checklist.md")
            .exists()
    );
    assert!(
        fs::read_to_string(tmp.path().join(".usagi/memory/MEMORY.md"))
            .unwrap()
            .contains("release-checklist")
    );

    // Duplicate create is refused without overwriting.
    let duplicate = store_port
        .save_memory(
            &EditableMemory {
                name: "Release Checklist".into(),
                title: "Different".into(),
                kind: MemoryType::User,
                body: "overwrite attempt".into(),
            },
            false,
        )
        .unwrap_err();
    assert!(duplicate.contains("already exists"), "{duplicate}");

    // Seed `related` metadata and an older `created_at`, then edit via load + save(overwrite=true).
    let raw_path = tmp.path().join(".usagi/memory/release-checklist.md");
    fs::write(
        &raw_path,
        "---\nname: release-checklist\ntitle: Deploy steps\ntype: feedback\nrelated: [other-note]\ncreated_at: 2025-01-02T03:04:05Z\nupdated_at: 2025-01-02T03:04:05Z\n---\nline 1\nline 2\n",
    )
    .unwrap();
    let loaded = store_port
        .load_memory(".usagi/memory/release-checklist.md")
        .unwrap();
    assert_eq!(loaded, created);

    let updated = store_port
        .save_memory(
            &EditableMemory {
                name: loaded.name,
                title: "Updated deploy steps".into(),
                kind: MemoryType::Reference,
                body: "updated body".into(),
            },
            true,
        )
        .unwrap();
    assert_eq!(updated.name, "release-checklist");
    assert_eq!(updated.title, "Updated deploy steps");
    assert_eq!(updated.kind, MemoryType::Reference);
    assert_eq!(updated.body, "updated body");

    let persisted = MemoryStore::new(tmp.path())
        .read("release-checklist")
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.created_at.to_rfc3339(),
        "2025-01-02T03:04:05+00:00"
    );
    assert_eq!(persisted.related, vec!["other-note".to_owned()]);
    assert_eq!(persisted.body, "updated body");
    assert!(
        store_port
            .delete_memory(".usagi/memory/release-checklist.md")
            .unwrap()
    );
    assert!(
        !tmp.path()
            .join(".usagi/memory/release-checklist.md")
            .exists()
    );
}

#[test]
fn knowledge_search_crud_preserves_mixed_case_filename_and_deletes_noncanonical() {
    use usagi_core::domain::memory::MemoryType;

    let tmp = tempfile::tempdir().unwrap();
    let mut store_port = KnowledgeSearch::new(tmp.path());

    // Editing a canonical file with mixed-case / underscore name preserves the exact filename.
    memory(tmp.path(), "My_Note.md", "My_Note", "initial");
    let mixed = store_port.load_memory(".usagi/memory/My_Note.md").unwrap();
    assert_eq!(mixed.name, "My_Note");
    let saved_mixed = store_port
        .save_memory(
            &EditableMemory {
                title: "Renamed title".into(),
                ..mixed
            },
            true,
        )
        .unwrap();
    assert_eq!(saved_mixed.name, "My_Note");
    assert!(tmp.path().join(".usagi/memory/My_Note.md").exists());
    assert!(!tmp.path().join(".usagi/memory/my-note.md").exists());

    // Editing when file was removed externally recreates cleanly under overwrite=true.
    assert!(
        store_port
            .delete_memory(".usagi/memory/My_Note.md")
            .unwrap()
    );
    assert!(
        !store_port
            .delete_memory(".usagi/memory/My_Note.md")
            .unwrap()
    );
    let recreated = store_port
        .save_memory(
            &EditableMemory {
                name: "My_Note".into(),
                title: "Recreated".into(),
                kind: MemoryType::User,
                body: "fresh".into(),
            },
            true,
        )
        .unwrap();
    assert_eq!(recreated.name, "My_Note");
    assert!(
        store_port
            .delete_memory(".usagi/memory/My_Note.md")
            .unwrap()
    );
    // Delete non-canonical files cleanly.
    memory(tmp.path(), "noncanonical.md", "different-slug", "body");
    assert!(
        store_port
            .delete_memory(".usagi/memory/noncanonical.md")
            .unwrap()
    );
    assert!(!tmp.path().join(".usagi/memory/noncanonical.md").exists());
}

#[test]
fn knowledge_search_save_enforces_validation_bounds_and_reserved_names() {
    use usagi_core::domain::memory::MemoryType;

    let tmp = tempfile::tempdir().unwrap();
    let mut store_port = KnowledgeSearch::new(tmp.path());

    // Exact boundary lengths are accepted.
    let exact_name = "a".repeat(MAX_MEMORY_NAME_CHARS);
    let exact_title = "t".repeat(MAX_MEMORY_TITLE_CHARS);
    let exact_body = "b".repeat(MAX_MEMORY_BODY_BYTES);
    let saved = store_port
        .save_memory(
            &EditableMemory {
                name: exact_name.clone(),
                title: exact_title,
                kind: MemoryType::Project,
                body: exact_body,
            },
            false,
        )
        .unwrap();
    assert_eq!(saved.name, exact_name);
    let loaded = store_port
        .load_memory(&format!(".usagi/memory/{exact_name}.md"))
        .unwrap();
    assert_eq!(loaded.body.len(), MAX_MEMORY_BODY_BYTES);

    let make = |name: String, title: String, body: String| EditableMemory {
        name,
        title,
        kind: MemoryType::Project,
        body,
    };
    let cases = [
        (
            make("   ".into(), "ok".into(), String::new()),
            false,
            "Memory name is required",
        ),
        (
            make(
                "a".repeat(MAX_MEMORY_NAME_CHARS + 1),
                "ok".into(),
                String::new(),
            ),
            false,
            "Memory name is too long",
        ),
        (
            make("valid".into(), "   ".into(), String::new()),
            false,
            "Memory title is required",
        ),
        (
            make(
                "valid".into(),
                "t".repeat(MAX_MEMORY_TITLE_CHARS + 1),
                String::new(),
            ),
            false,
            "Memory title is too long",
        ),
        (
            make(
                "valid".into(),
                "ok".into(),
                "b".repeat(MAX_MEMORY_BODY_BYTES + 1),
            ),
            false,
            "Memory body is too large",
        ),
        (
            make("MEMORY".into(), "ok".into(), String::new()),
            false,
            "reserved",
        ),
        (
            make("memory".into(), "ok".into(), String::new()),
            true,
            "reserved",
        ),
        (
            make("../escape".into(), "ok".into(), String::new()),
            true,
            "Failed to save memory",
        ),
    ];
    for (input, overwrite, expected) in cases {
        let error = store_port.save_memory(&input, overwrite).unwrap_err();
        assert!(
            error.contains(expected),
            "got `{error}` expected `{expected}`"
        );
    }
}

#[test]
fn knowledge_search_load_and_delete_reject_invalid_noncanonical_oversized_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store_port = KnowledgeSearch::new(tmp.path());

    assert_eq!(
        store_port.load_memory("README.md").unwrap_err(),
        "Invalid Memory source"
    );
    assert_eq!(
        store_port
            .load_memory(".usagi/memory/missing.md")
            .unwrap_err(),
        "Memory not found"
    );
    memory(tmp.path(), "mismatch.md", "other-name", "body");
    assert!(
        store_port
            .load_memory(".usagi/memory/mismatch.md")
            .unwrap_err()
            .contains("filename differs")
    );
    memory(
        tmp.path(),
        "oversized.md",
        "oversized",
        &"x".repeat(MAX_MEMORY_BODY_BYTES + 1),
    );
    assert!(
        store_port
            .load_memory(".usagi/memory/oversized.md")
            .unwrap_err()
            .contains("256 KiB")
    );
    fs::write(
        tmp.path().join(".usagi/memory/broken.md"),
        "not frontmatter",
    )
    .unwrap();
    assert_eq!(
        store_port
            .load_memory(".usagi/memory/broken.md")
            .unwrap_err(),
        "Failed to load memory"
    );

    fs::write(tmp.path().join("outside.md"), "secret").unwrap();
    std::os::unix::fs::symlink(
        tmp.path().join("outside.md"),
        tmp.path().join(".usagi/memory/link.md"),
    )
    .unwrap();
    assert_eq!(
        store_port.load_memory(".usagi/memory/link.md").unwrap_err(),
        "Failed to load memory"
    );
    assert_eq!(
        store_port
            .delete_memory(".usagi/memory/link.md")
            .unwrap_err(),
        "Failed to delete memory"
    );
    assert_eq!(
        store_port.delete_memory("README.md").unwrap_err(),
        "Invalid Memory source"
    );
}

#[test]
fn knowledge_search_preread_rejects_nonregular_oversized_dir_symlinks_and_allows_long_name_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store_port = KnowledgeSearch::new(tmp.path());

    // Non-regular target (directory named `dir.md`) is rejected upfront.
    fs::create_dir_all(tmp.path().join(".usagi/memory/dir.md")).unwrap();
    assert_eq!(
        store_port.load_memory(".usagi/memory/dir.md").unwrap_err(),
        "Failed to load memory"
    );

    // Raw files at exact MAX_MEMORY_FILE_BYTES reach parser ("Failed to load memory"),
    // while files above MAX_MEMORY_FILE_BYTES are rejected upfront before parsing.
    let exact_bytes = usize::try_from(MAX_MEMORY_FILE_BYTES).unwrap();
    fs::write(
        tmp.path().join(".usagi/memory/exact-raw.md"),
        "x".repeat(exact_bytes),
    )
    .unwrap();
    assert_eq!(
        store_port
            .load_memory(".usagi/memory/exact-raw.md")
            .unwrap_err(),
        "Failed to load memory"
    );
    fs::write(
        tmp.path().join(".usagi/memory/huge.md"),
        "x".repeat(exact_bytes + 1),
    )
    .unwrap();
    assert!(
        store_port
            .load_memory(".usagi/memory/huge.md")
            .unwrap_err()
            .contains("256 KiB")
    );

    // Editing an existing memory with a >128-char name succeeds under overwrite=true.
    let long_name = "m".repeat(MAX_MEMORY_NAME_CHARS + 5);
    memory(tmp.path(), &format!("{long_name}.md"), &long_name, "old");
    let loaded_long = store_port
        .load_memory(&format!(".usagi/memory/{long_name}.md"))
        .unwrap();
    let updated_long = store_port
        .save_memory(
            &EditableMemory {
                title: "Updated".into(),
                ..loaded_long
            },
            true,
        )
        .unwrap();
    assert_eq!(updated_long.name, long_name);

    // Symlink on `.usagi` or `.usagi/memory` is rejected upfront.
    let sym_root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), sym_root.path().join(".usagi")).unwrap();
    let mut sym_port = KnowledgeSearch::new(sym_root.path());
    assert_eq!(
        sym_port.load_memory(".usagi/memory/note.md").unwrap_err(),
        "Failed to load memory"
    );

    let sym_mem_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(sym_mem_root.path().join(".usagi")).unwrap();
    std::os::unix::fs::symlink(outside.path(), sym_mem_root.path().join(".usagi/memory")).unwrap();
    let mut sym_mem_port = KnowledgeSearch::new(sym_mem_root.path());
    assert_eq!(
        sym_mem_port
            .load_memory(".usagi/memory/note.md")
            .unwrap_err(),
        "Failed to load memory"
    );
}

#[test]
fn knowledge_search_mutations_and_fallback_refuse_symlinked_usagi_directories() {
    use usagi_core::domain::memory::MemoryType;

    // 1. Symlinked `.usagi` -> outside: save_memory and delete_memory refuse without touching outside.
    let outside = tempfile::tempdir().unwrap();
    memory(outside.path(), "keep.md", "keep", "precious");
    // Place `keep.md` directly inside `outside/memory/keep.md` so `<root>/.usagi/memory/keep.md` resolves to it.
    let outside_usagi = outside.path().join(".usagi");
    let sym_root = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(&outside_usagi, sym_root.path().join(".usagi")).unwrap();
    let mut sym_port = KnowledgeSearch::new(sym_root.path());
    let draft = EditableMemory {
        name: "escape-write".into(),
        title: "Escape".into(),
        kind: MemoryType::Project,
        body: "nope".into(),
    };
    assert_eq!(
        sym_port.save_memory(&draft, false).unwrap_err(),
        "Failed to save memory"
    );
    assert!(!outside_usagi.join("memory/escape-write.md").exists());
    assert_eq!(
        sym_port.delete_memory(".usagi/memory/keep.md").unwrap_err(),
        "Failed to delete memory"
    );
    assert!(outside_usagi.join("memory/keep.md").exists());

    // 2. Symlinked `.usagi/memory` -> outside/.usagi/memory: save_memory and delete_memory also refuse.
    let sym_mem_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(sym_mem_root.path().join(".usagi")).unwrap();
    std::os::unix::fs::symlink(
        outside_usagi.join("memory"),
        sym_mem_root.path().join(".usagi/memory"),
    )
    .unwrap();
    let mut sym_mem_port = KnowledgeSearch::new(sym_mem_root.path());
    assert_eq!(
        sym_mem_port.save_memory(&draft, false).unwrap_err(),
        "Failed to save memory"
    );
    assert!(!outside_usagi.join("memory/escape-write.md").exists());
    assert_eq!(
        sym_mem_port
            .delete_memory(".usagi/memory/keep.md")
            .unwrap_err(),
        "Failed to delete memory"
    );
    assert!(outside_usagi.join("memory/keep.md").exists());

    // 3. Fallback store with symlinked `.usagi` or `.usagi/memory` is ignored; operations stay on primary.
    let primary = tempfile::tempdir().unwrap();
    let mut with_sym_fallback = KnowledgeSearch::with_fallback(primary.path(), sym_root.path());
    assert_eq!(
        with_sym_fallback.search("precious", Arc::default()),
        Results::default()
    );
    with_sym_fallback.save_memory(&draft, false).unwrap();
    assert!(
        primary
            .path()
            .join(".usagi/memory/escape-write.md")
            .exists()
    );
    assert!(!outside_usagi.join("memory/escape-write.md").exists());

    let primary2 = tempfile::tempdir().unwrap();
    let mut with_sym_mem_fallback =
        KnowledgeSearch::with_fallback(primary2.path(), sym_mem_root.path());
    assert_eq!(
        with_sym_mem_fallback.search("precious", Arc::default()),
        Results::default()
    );

    // 4. `search()` itself must reject symlinked `.usagi` and `.usagi/memory`.
    let sym_search = sym_port.search("precious", Arc::default());
    assert_eq!(sym_search.documents, Vec::new());
    assert_eq!(sym_search.errors.len(), 1);
    let sym_mem_search = sym_mem_port.search("precious", Arc::default());
    assert_eq!(sym_mem_search.documents, Vec::new());
    assert_eq!(sym_mem_search.errors.len(), 1);

    // 5. A primary store with a symlinked `.usagi`, dangling `.usagi/memory`
    // symlink, or non-directory `.usagi` file must stay on primary and fail
    // closed rather than silently falling back to `fallback`.
    let valid_fallback = tempfile::tempdir().unwrap();
    memory(valid_fallback.path(), "fb.md", "fb", "fallback-content");

    let mut sym_with_fallback =
        KnowledgeSearch::with_fallback(sym_root.path(), valid_fallback.path());
    let sym_fb_search = sym_with_fallback.search("fallback-content", Arc::default());
    assert_eq!(sym_fb_search.documents, Vec::new());
    assert_eq!(sym_fb_search.errors.len(), 1);

    let dangling_primary = tempfile::tempdir().unwrap();
    fs::create_dir_all(dangling_primary.path().join(".usagi")).unwrap();
    std::os::unix::fs::symlink(
        dangling_primary.path().join("does-not-exist"),
        dangling_primary.path().join(".usagi/memory"),
    )
    .unwrap();
    let mut dangling_port =
        KnowledgeSearch::with_fallback(dangling_primary.path(), valid_fallback.path());
    let dangling_search = dangling_port.search("fallback-content", Arc::default());
    assert_eq!(dangling_search.documents, Vec::new());
    assert_eq!(dangling_search.errors.len(), 1);

    let file_primary = tempfile::tempdir().unwrap();
    fs::write(file_primary.path().join(".usagi"), "not a directory").unwrap();
    let mut file_primary_port =
        KnowledgeSearch::with_fallback(file_primary.path(), valid_fallback.path());
    let file_primary_search = file_primary_port.search("fallback-content", Arc::default());
    assert_eq!(file_primary_search.documents, Vec::new());
    assert_eq!(file_primary_search.errors.len(), 1);
}

#[test]
fn delete_memory_only_removes_the_exact_file_stem() {
    let tmp = tempfile::tempdir().unwrap();
    memory(tmp.path(), "my-note.md", "my-note", "keep me");

    let mut port = KnowledgeSearch::new(tmp.path());
    assert!(!port.delete_memory(".usagi/memory/My_Note.md").unwrap());
    assert!(tmp.path().join(".usagi/memory/my-note.md").exists());
}
