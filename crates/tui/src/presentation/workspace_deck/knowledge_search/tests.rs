use super::*;
use crate::presentation::workspace_deck::{render_overlay, tests::snapshot_with_sessions};
use crate::usecase::application::knowledge_search::{EditableMemory, MAX_MEMORY_BODY_BYTES};
use usagi_core::domain::memory::MemoryType;

fn preview(lines: Vec<String>) -> Response {
    let mut document = results().documents.remove(0);
    document.fingerprint = [2; 32];
    Response::Read(Ok(
        crate::usecase::application::knowledge_search::MemoryPreview { lines, document },
    ))
}

fn deck() -> WorkspaceDeck {
    WorkspaceDeck::new(&snapshot_with_sessions("project", "/project", &["session"]))
}
fn results() -> Results {
    Results {
        documents: vec![
            Document {
                fingerprint: [1; 32],
                path: ".usagi/memory/first.md".into(),
                title: "first · First memory".into(),
                detail: "project".into(),
            },
            Document {
                fingerprint: [1; 32],
                path: ".usagi/memory/noncanonical.md".into(),
                title: "A memory".into(),
                detail: "feedback".into(),
            },
        ],
        omitted: 3,
        errors: vec!["partial failure".into()],
    }
}
fn search(deck: &WorkspaceDeck) -> &Search {
    let Some(DeckOverlay::Knowledge(search)) = &deck.overlay else {
        panic!()
    };
    search
}
fn read_scroll(deck: &WorkspaceDeck) -> usize {
    match &search(deck).mode {
        Mode::Read { scroll, .. } => *scroll,
        other => panic!("expected Mode::Read, got {other:?}"),
    }
}

#[test]
fn knowledge_search_preserves_exact_sources_and_fences_query_close_and_document_responses() {
    let mut deck = deck();
    assert_eq!(deck.knowledge_search_token(), None);
    assert!(deck.take_knowledge_request().is_none());
    assert!(!deck.apply_knowledge_response((0, 0), Response::Search(results())));
    deck.open_knowledge_search();
    let (old, _) = deck.take_knowledge_request().unwrap();
    assert_eq!(deck.knowledge_search_token(), Some(old));
    deck.handle_overlay_key(&Key::Paste("needle".into()));
    let (token, request) = deck.take_knowledge_request().unwrap();
    assert_eq!(deck.knowledge_search_token(), Some(token));
    assert_eq!(request, Request::Search("needle".into()));
    assert!(deck.take_knowledge_request().is_none());
    assert!(!deck.apply_knowledge_response(old, Response::Search(results())));
    assert!(!deck.apply_knowledge_response(token, preview(vec![])));
    assert!(!deck.apply_knowledge_response(token, Response::Loaded(Err("wrong mode".into()))));
    assert!(!deck.apply_knowledge_response(token, Response::Saved(Err("wrong mode".into()))));
    assert!(!deck.apply_knowledge_response(token, Response::Deleted(Ok(true))));
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    let frame = render_overlay(&deck, 35, 140, &[]).join("\n");
    for text in [
        "Search Memory",
        "2 results",
        "3 omitted",
        "partial failure",
        "Workspace: /project",
        "first · First memory",
        "Ctrl-N new",
        "Ctrl-X delete",
    ] {
        assert!(frame.contains(text), "{frame}");
    }
    deck.handle_overlay_key(&Key::Down);
    assert_eq!(search(&deck).cursor, 1);
    deck.handle_overlay_key(&Key::Enter);
    let (read_token, request) = deck.take_knowledge_request().unwrap();
    assert_eq!(
        request,
        Request::Read(".usagi/memory/noncanonical.md".into())
    );
    assert!(!deck.apply_knowledge_response(token, Response::Search(results())));
    assert!(!deck.apply_knowledge_response(read_token, Response::Search(results())));
    assert!(deck.apply_knowledge_response(
        read_token,
        preview(vec!["before".into(), "NEEDLE body".into(), "after".into()])
    ));
    assert_eq!(read_scroll(&deck), 1);
    let frame = render_overlay(&deck, 30, 140, &[]).join("\n");
    assert!(frame.contains("2: NEEDLE body"));
    assert!(frame.contains("e edit"));
    for key in [
        Key::Down,
        Key::PageDown,
        Key::Up,
        Key::PageUp,
        Key::End,
        Key::Home,
        Key::Right,
        Key::Left,
        Key::Paste("ignored".into()),
        Key::Char('q'),
    ] {
        deck.handle_overlay_key(&key);
    }
    assert_eq!(search(&deck).input.value(), "needle");
    deck.handle_overlay_key(&Key::Escape);
    assert!(deck.take_knowledge_request().is_none());
    assert!(!deck.apply_knowledge_response(read_token, preview(vec![])));
    assert_eq!(search(&deck).rows().len(), 2);
    deck.handle_overlay_key(&Key::Enter);
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Read(Err("Source disappeared".into()))));
    assert!(
        render_overlay(&deck, 25, 100, &[])
            .join("\n")
            .contains("Source disappeared")
    );
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();
    deck.open_knowledge_search();
    assert!(!deck.apply_knowledge_response(token, Response::Read(Err("stale".into()))));
    assert_eq!(deck.clone(), deck);
    assert!(format!("{deck:?}").contains("Knowledge"));
}

#[test]
fn knowledge_search_input_caps_refresh_navigation_empty_results_and_small_frames() {
    let mut deck = deck();
    deck.open_knowledge_search();
    deck.handle_overlay_key(&Key::Enter);
    deck.handle_overlay_key(&Key::CtrlX);
    for key in [
        Key::Char('a'),
        Key::Left,
        Key::Delete,
        Key::Char('b'),
        Key::Home,
        Key::Right,
        Key::End,
        Key::Backspace,
        Key::LineStart,
        Key::LineEnd,
        Key::Up,
        Key::Down,
        Key::PageUp,
        Key::PageDown,
        Key::Passthrough(vec![3]),
    ] {
        assert_eq!(deck.handle_overlay_key(&key), OverlayIntent::Stay);
    }
    assert_eq!(search(&deck).input.value(), "");
    deck.handle_overlay_key(&Key::Paste(format!("\n\r{}", "語".repeat(300))));
    deck.handle_overlay_key(&Key::Char('x'));
    assert_eq!(search(&deck).input.value().chars().count(), QUERY_LIMIT);
    let (token, _) = deck.take_knowledge_request().unwrap();
    deck.open_knowledge_search();
    let (next, _) = deck.take_knowledge_request().unwrap();
    assert_eq!(next.0, token.0);
    assert_eq!(search(&deck).input.value().chars().count(), QUERY_LIMIT);
    assert_ne!(token, next);
    assert!(deck.apply_knowledge_response(next, Response::Search(Results::default())));
    assert!(
        render_overlay(&deck, 28, 120, &[])
            .join("\n")
            .contains("No matching memories")
    );
    assert!(deck.apply_knowledge_response(next, Response::Search(results())));
    deck.handle_overlay_key(&Key::PageDown);
    assert_eq!(search(&deck).cursor, 1);
    deck.handle_overlay_key(&Key::Up);
    deck.handle_overlay_key(&Key::Down);
    deck.handle_overlay_key(&Key::PageUp);
    assert_eq!(search(&deck).cursor, 0);
    for (height, width) in [(1, 1), (5, 8), (12, 25)] {
        assert_eq!(render_overlay(&deck, height, width, &[]).len(), height);
    }
    deck.handle_overlay_key(&Key::Enter);
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, preview(vec!["no match".into()])));
    assert_eq!(read_scroll(&deck), 0);
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenKnowledgeSearch));
    assert!(matches!(search(&deck).mode, Mode::List));
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);
}

#[test]
fn knowledge_search_new_memory_validates_and_preserves_draft_on_refresh() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (init_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(init_token, Response::Search(results())));

    assert_eq!(
        deck.handle_overlay_key(&Key::Passthrough(vec![0x0e])),
        OverlayIntent::Stay
    );
    let frame = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(frame.contains("New Memory"), "{frame}");
    assert!(
        frame.contains("[project] user feedback reference"),
        "{frame}"
    );

    // Refresh shortcut must not discard an active editor draft.
    deck.open_knowledge_search();
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenKnowledgeSearch));
    assert!(matches!(search(&deck).mode, Mode::Edit(_)));
    assert!(deck.take_knowledge_request().is_none());

    // Empty name, empty title, and reserved "MEMORY" validations.
    deck.handle_overlay_key(&Key::Management {
        action: AppKey::SaveRoles,
        passthrough: vec![0x13],
    });
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Memory name is required")
    );
    deck.handle_overlay_key(&Key::Paste("MEMORY".into()));
    deck.handle_overlay_key(&Key::Enter); // Name -> Title
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Memory title is required")
    );
    deck.handle_overlay_key(&Key::Paste("Some title".into()));
    deck.handle_overlay_key(&Key::Passthrough(vec![0x13]));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("reserved")
    );
    deck.handle_overlay_key(&Key::Escape);
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Save changes before closing?")
    );
    deck.handle_overlay_key(&Key::Char('d'));
    assert!(matches!(search(&deck).mode, Mode::List));
}

#[test]
fn knowledge_search_create_memory_edits_fields_and_saves_with_refresh() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (init_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(init_token, Response::Search(results())));
    deck.handle_overlay_key(&Key::Char('\u{e}'));

    deck.handle_overlay_key(&Key::Paste("my-note".into()));
    deck.handle_overlay_key(&Key::Tab); // Name -> Title
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Name: my-note")
    );
    deck.handle_overlay_key(&Key::Paste("My Title".into()));
    deck.handle_overlay_key(&Key::Enter); // Title -> Kind

    for key in [
        Key::Char('z'),
        Key::Right,
        Key::Char('l'),
        Key::Char(' '),
        Key::Right,
        Key::Left,
        Key::Char('h'),
        Key::Left,
        Key::Left,
        Key::Right,
        Key::Enter,
    ] {
        deck.handle_overlay_key(&key);
    }

    deck.handle_overlay_key(&Key::Paste("Ab\ncd\nef\n".into()));
    let body_frame = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(
        body_frame.contains("[user]") && body_frame.contains("Body:"),
        "{body_frame}"
    );

    // Cycle Body -> Save -> Name -> ... -> Save and submit via Enter.
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Char('x'));
    deck.handle_overlay_key(&Key::Tab);
    for _ in 0..4 {
        deck.handle_overlay_key(&Key::Tab);
    }
    deck.handle_overlay_key(&Key::Enter);
    let (save_token, request) = deck.take_knowledge_request().unwrap();
    let expected = EditableMemory {
        name: "my-note".into(),
        title: "My Title".into(),
        kind: MemoryType::User,
        body: "Ab\ncd\nef\n".into(),
        expected_fingerprint: None,
    };
    assert_eq!(
        request,
        Request::Save {
            memory: expected.clone(),
            overwrite: false
        }
    );
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Stay);
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("[ Saving… ]")
    );
    assert!(deck.apply_knowledge_response(save_token, Response::Saved(Err("disk full".into()))));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("disk full")
    );

    deck.handle_overlay_key(&Key::Management {
        action: AppKey::SaveRoles,
        passthrough: vec![0x13],
    });
    let (retry_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(retry_token, Response::Saved(Ok(expected))));
    let (refresh_token, refresh_req) = deck.take_knowledge_request().unwrap();
    assert_eq!(refresh_req, Request::Search(String::new()));
    assert!(deck.apply_knowledge_response(refresh_token, Response::Search(results())));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Saved memory 'my-note'")
    );
}

#[test]
fn knowledge_search_edit_existing_memory_loads_skips_readonly_name_and_returns_to_reader() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    deck.handle_overlay_key(&Key::Enter);
    let (read_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(read_token, preview(vec!["hello".into()])));

    deck.handle_overlay_key(&Key::Char('e'));
    let (load_err_token, req) = deck.take_knowledge_request().unwrap();
    assert_eq!(req, Request::Load(".usagi/memory/first.md".into()));
    assert!(
        deck.apply_knowledge_response(load_err_token, Response::Loaded(Err("Cannot edit".into())))
    );
    assert!(matches!(search(&deck).mode, Mode::Read { .. }));
    assert!(
        render_overlay(&deck, 28, 100, &[])
            .join("\n")
            .contains("Cannot edit")
    );

    deck.handle_overlay_key(&Key::Char('E'));
    let (load_ok_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(
        load_ok_token,
        Response::Loaded(Ok(EditableMemory {
            name: "first".into(),
            title: "First memory".into(),
            kind: MemoryType::Project,
            body: "line 1\nline 2".into(),
            expected_fingerprint: Some("sha256:abc".into()),
        }))
    ));
    let edit_frame = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(edit_frame.contains("Edit Memory"), "{edit_frame}");
    assert!(
        edit_frame.contains("Name: first (read-only)"),
        "{edit_frame}"
    );

    for _ in 0..4 {
        deck.handle_overlay_key(&Key::Tab);
    }
    let Mode::Edit(editor) = &search(&deck).mode else {
        panic!("expected edit mode");
    };
    assert_eq!(editor.field, editor::EditorField::Title);
    assert_eq!(editor.clone(), *editor);
    assert!(format!("{editor:?}").contains("Editor"));
    assert!(format!("{:?}", editor.field).contains("Title"));
    assert_eq!(
        editor.validate().unwrap().expected_fingerprint.as_deref(),
        Some("sha256:abc")
    );

    deck.handle_overlay_key(&Key::Escape);
    let (re_read_token, re_read_req) = deck.take_knowledge_request().unwrap();
    assert_eq!(re_read_req, Request::Read(".usagi/memory/first.md".into()));
    assert!(deck.apply_knowledge_response(re_read_token, preview(vec!["hello".into()])));

    deck.handle_overlay_key(&Key::Char('n'));
    assert!(matches!(search(&deck).mode, Mode::Edit(_)));
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
}

fn editing_memory(name: &str) -> WorkspaceDeck {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    let mut rows = results();
    rows.documents[0].path = format!(".usagi/memory/{name}.md");
    assert!(deck.apply_knowledge_response(token, Response::Search(rows)));
    deck.handle_overlay_key(&Key::Enter);
    deck.handle_overlay_key(&Key::Char('e'));
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(
        token,
        Response::Loaded(Ok(EditableMemory {
            name: name.into(),
            title: "Deploy".into(),
            kind: MemoryType::Project,
            body: "Build".into(),
            expected_fingerprint: Some("original".into()),
        })),
    ));
    deck
}

#[test]
fn knowledge_search_ctrl_n_recovers_a_failed_edit_as_a_new_memory() {
    let mut deck = editing_memory("deploy-plan");
    for key in [
        Key::Paste(" checklist".into()),
        Key::Tab,
        Key::Right,
        Key::Tab,
        Key::Paste("\nVerify 日本語".into()),
        Key::Char('\u{13}'),
    ] {
        deck.handle_overlay_key(&key);
    }
    let (
        saving,
        Request::Save {
            mut memory,
            overwrite,
        },
    ) = deck.take_knowledge_request().unwrap()
    else {
        panic!("expected an update");
    };
    assert!(overwrite);
    assert_eq!(memory.expected_fingerprint.as_deref(), Some("original"));
    assert_eq!(memory.title, "Deploy checklist");
    assert_eq!(memory.kind, MemoryType::User);
    assert_eq!(memory.body, "Build\nVerify 日本語");

    // Do not change the destination while saving or confirming a discard.
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert_eq!(deck.knowledge_search_token(), Some(saving));
    assert!(deck.apply_knowledge_response(saving, Response::Saved(Err("external edit".into()))));
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    deck.handle_overlay_key(&Key::Escape);
    let frame = render_overlay(&deck, 24, 80, &[]).join("\n");
    assert!(frame.contains("Name: deploy-plan (read-only)"), "{frame}");

    deck.handle_overlay_key(&Key::Passthrough(vec![0x0e]));
    let frame = render_overlay(&deck, 24, 80, &[]).join("\n");
    assert!(frame.contains("New Memory"), "{frame}");
    assert!(frame.contains("Choose an unused name"), "{frame}");
    assert!(!frame.contains("external edit"), "{frame}");
    assert!(deck.has_unsaved_overlay_draft());
    assert!(deck.take_knowledge_request().is_none());
    assert!(!deck.apply_knowledge_response(saving, Response::Saved(Ok(memory.clone()))));
    let Mode::Edit(editor) = &search(&deck).mode else {
        panic!()
    };
    assert_eq!(editor.field, editor::EditorField::Name);
    assert_eq!(editor.name.value(), "");
    assert_eq!(editor.title.value(), memory.title);
    assert_eq!(editor.kind, memory.kind);
    assert_eq!(editor.body.value(), memory.body);

    // Never silently recreate the original, even under an equivalent slug.
    deck.handle_overlay_key(&Key::Paste("Deploy PLAN".into()));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    assert!(deck.take_knowledge_request().is_none());
    assert!(
        render_overlay(&deck, 24, 80, &[])
            .join("\n")
            .contains("different name")
    );

    deck.handle_overlay_key(&Key::Paste("-copy".into()));
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    memory.expected_fingerprint = None;
    memory.name = "Deploy PLAN-copy".into();
    let (copy, request) = deck.take_knowledge_request().unwrap();
    assert_eq!(
        request,
        Request::Save {
            memory: memory.clone(),
            overwrite: false
        }
    );
    assert!(deck.apply_knowledge_response(copy, Response::Saved(Err("already exists".into()))));
    deck.handle_overlay_key(&Key::Char('2'));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    memory.name.push('2');
    let (retry, request) = deck.take_knowledge_request().unwrap();
    assert_eq!(
        request,
        Request::Save {
            memory: memory.clone(),
            overwrite: false
        }
    );
    assert!(deck.apply_knowledge_response(retry, Response::Saved(Ok(memory))));
    assert!(!deck.has_unsaved_overlay_draft());
    assert_eq!(
        deck.take_knowledge_request().unwrap().1,
        Request::Search(String::new())
    );
}

#[test]
fn knowledge_search_copy_requires_a_different_name_and_explicit_discard_even_without_edits() {
    let mut deck = editing_memory("Deploy_Plan");
    let frame = render_overlay(&deck, 24, 80, &[]).join("\n");
    assert!(frame.contains("Ctrl-N save as new"), "{frame}");
    assert!(frame.contains("←→ type"), "{frame}");
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    deck.handle_overlay_key(&Key::Paste("Deploy_Plan".into()));
    deck.handle_overlay_key(&Key::Escape);
    assert!(
        render_overlay(&deck, 24, 80, &[])
            .join("\n")
            .contains("Save changes before closing?")
    );
    deck.handle_overlay_key(&Key::Char('s'));
    assert!(deck.take_knowledge_request().is_none());
    assert!(
        render_overlay(&deck, 24, 80, &[])
            .join("\n")
            .contains("different name")
    );
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Char('d'));
    assert_eq!(
        deck.take_knowledge_request().unwrap().1,
        Request::Read(".usagi/memory/Deploy_Plan.md".into())
    );
}

#[test]
fn knowledge_search_delete_confirmation_handles_cancel_failure_and_success() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(t, Response::Search(results())));
    deck.handle_overlay_key(&Key::Enter);
    let (t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(t, preview(vec!["hello".into()])));

    deck.handle_overlay_key(&Key::CtrlX);
    let confirm_frame = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(confirm_frame.contains("Delete Memory"), "{confirm_frame}");
    assert!(
        confirm_frame.contains("This removes the markdown file"),
        "{confirm_frame}"
    );
    deck.handle_overlay_key(&Key::Char('z'));
    deck.handle_overlay_key(&Key::Char('n'));
    let (t, req) = deck.take_knowledge_request().unwrap();
    assert_eq!(req, Request::Read(".usagi/memory/first.md".into()));
    assert!(deck.apply_knowledge_response(t, preview(vec!["hello".into()])));

    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::CtrlX);
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();

    deck.open_knowledge_search();
    let (t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(t, Response::Search(results())));
    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Escape);
    assert!(matches!(search(&deck).mode, Mode::List));

    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Char('y'));
    let (del_token, del_req) = deck.take_knowledge_request().unwrap();
    assert_eq!(del_req, Request::Delete(results().documents.remove(0)));
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Deleting memory…")
    );
    assert!(deck.apply_knowledge_response(del_token, Response::Deleted(Err("locked".into()))));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("locked")
    );

    deck.handle_overlay_key(&Key::Left);
    deck.handle_overlay_key(&Key::Enter);
    let (del_ok, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(del_ok, Response::Deleted(Ok(true))));
    let (refresh_t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(refresh_t, Response::Search(results())));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Deleted .usagi/memory/first.md")
    );

    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Char('Y'));
    let (del_absent, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(del_absent, Response::Deleted(Ok(false))));
    let (refresh_t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(refresh_t, Response::Search(Results::default())));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Memory already absent: .usagi/memory/first.md")
    );
}

#[test]
fn memory_rejects_oversized_body_edits_and_saves_only_after_correction() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    let draft = "a".repeat(MAX_MEMORY_BODY_BYTES - 1);
    for key in [
        Key::Char('\u{e}'),
        Key::Paste("my-note".into()),
        Key::Enter,
        Key::Paste("My Title".into()),
        Key::Enter,
        Key::Enter,
        Key::Paste(draft.clone()),
        Key::Char('あ'),
    ] {
        deck.handle_overlay_key(&key);
    }
    let frame = render_overlay(&deck, 24, 80, &[]).join("\n");
    assert!(
        frame.contains("Body input rejected (max 262144 bytes)"),
        "{frame}"
    );
    assert!(frame.contains("Shorten and retry"), "{frame}");
    deck.handle_overlay_key(&Key::Paste("bあ".into()));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    assert!(deck.take_knowledge_request().is_none());
    let Mode::Edit(editor) = &search(&deck).mode else {
        panic!()
    };
    assert_eq!(editor.body.value(), draft);
    deck.handle_overlay_key(&Key::Char('z'));
    assert!(
        !render_overlay(&deck, 24, 80, &[])
            .join("\n")
            .contains("rejected")
    );
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    let (_, Request::Save { memory, .. }) = deck.take_knowledge_request().unwrap() else {
        panic!()
    };
    assert_eq!(memory.body, draft + "z");
}

fn read_horizontal(deck: &WorkspaceDeck) -> usize {
    match &search(deck).mode {
        Mode::Read { horizontal, .. } => *horizontal,
        other => panic!("expected Mode::Read, got {other:?}"),
    }
}

#[test]
fn knowledge_search_epoch_status_fence_read_navigation_and_empty_guard() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let loading = render_overlay(&deck, 28, 120, &[]).join("\n");
    assert!(loading.contains("Searching…"), "{loading}");
    assert!(!loading.contains("No matching memories"), "{loading}");
    let (first_token, _) = deck.take_knowledge_request().unwrap();
    assert!(first_token.0 > 0);
    assert!(deck.apply_knowledge_response(first_token, Response::Search(results())));
    let loaded = render_overlay(&deck, 28, 120, &[]).join("\n");
    assert!(!loaded.contains("No matching memories"), "{loaded}");

    // Reader navigation updates scroll and horizontal offsets accurately.
    deck.handle_overlay_key(&Key::Enter);
    let (read_token, _) = deck.take_knowledge_request().unwrap();
    let doc_lines = (0..15).map(|i| format!("line {i}")).collect::<Vec<_>>();
    assert!(deck.apply_knowledge_response(read_token, preview(doc_lines)));
    assert_eq!(read_scroll(&deck), 0);
    assert_eq!(read_horizontal(&deck), 0);

    deck.handle_overlay_key(&Key::Down);
    assert_eq!(read_scroll(&deck), 1);
    deck.handle_overlay_key(&Key::PageDown);
    assert_eq!(read_scroll(&deck), 11);
    deck.handle_overlay_key(&Key::End);
    assert_eq!(read_scroll(&deck), 14);
    deck.handle_overlay_key(&Key::Up);
    assert_eq!(read_scroll(&deck), 13);
    deck.handle_overlay_key(&Key::PageUp);
    assert_eq!(read_scroll(&deck), 3);
    deck.handle_overlay_key(&Key::Home);
    assert_eq!(read_scroll(&deck), 0);
    deck.handle_overlay_key(&Key::Right);
    assert_eq!(read_horizontal(&deck), 10);
    deck.handle_overlay_key(&Key::Left);
    assert_eq!(read_horizontal(&deck), 0);

    // Escape from reader fences the read token before returning to list.
    deck.handle_overlay_key(&Key::Escape);
    assert_ne!(deck.knowledge_search_token(), Some(read_token));

    // Reopening after close advances epoch and rejects stale (old_epoch, 0).
    deck.close_overlay();
    deck.open_knowledge_search();
    let (second_token, _) = deck.take_knowledge_request().unwrap();
    assert_ne!(first_token.0, second_token.0);
    assert!(!deck.apply_knowledge_response((first_token.0, 0), Response::Search(results())));

    // Refresh while empty keeps "No matching memories" hidden while pending.
    assert!(deck.apply_knowledge_response(second_token, Response::Search(Results::default())));
    deck.open_knowledge_search();
    let refreshing = render_overlay(&deck, 28, 120, &[]).join("\n");
    assert!(!refreshing.contains("No matching memories"), "{refreshing}");
}

#[test]
fn knowledge_search_editor_cycles_kind_backwards_and_highlights_only_active_field_and_caret_line() {
    let mut ed = editor::Editor::new_memory();
    ed.body.edit(&Key::Paste("one\ntwo\nthree".into()));
    ed.body.edit(&Key::Up);

    // Name active: Title and all Body lines are unhighlighted.
    let mut name_lines = Vec::new();
    ed.render_lines(&mut name_lines, 80, 6);
    assert!(name_lines.iter().any(|l| l == "  Title: "));
    assert!(name_lines.iter().any(|l| l == "    one"));
    assert!(name_lines.iter().any(|l| l == "    two"));
    assert!(name_lines.iter().any(|l| l == "    three"));

    // Title active: Title gets selection marker; Body lines stay plain.
    ed.field = editor::EditorField::Title;
    let mut title_lines = Vec::new();
    ed.render_lines(&mut title_lines, 80, 6);
    assert!(
        title_lines
            .iter()
            .any(|l| l.contains("›") && l.contains("Title:"))
    );
    assert!(title_lines.iter().any(|l| l == "    two"));

    // Kind backward cycling via Left and 'h'.
    ed.field = editor::EditorField::Kind;
    ed.handle_field_key(&Key::Left);
    assert_eq!(ed.kind, MemoryType::Reference);
    ed.handle_field_key(&Key::Char('h'));
    assert_eq!(ed.kind, MemoryType::Feedback);

    // Body active with caret on line 1 ("two"): only line 1 carries the styled caret.
    ed.field = editor::EditorField::Body;
    let mut body_lines = Vec::new();
    ed.render_lines(&mut body_lines, 80, 6);
    assert!(body_lines.iter().any(|l| l == "    one"));
    assert!(body_lines.iter().any(|l| l == "    three"));
    assert!(!body_lines.iter().any(|l| l == "    two"));
    assert!(
        body_lines
            .iter()
            .any(|l| l.contains("two") && l.contains('\u{1b}'))
    );
}

#[test]
fn knowledge_search_body_input_preserves_tabs() {
    // Tabs are preserved in the buffer and rendered safely as spaces on both active and plain lines.
    let mut ed = editor::Editor::new_memory();
    ed.body.edit(&Key::Paste("\tindented\n\tsecond".into()));
    assert_eq!(ed.body.value(), "\tindented\n\tsecond");
    ed.field = editor::EditorField::Body;
    let mut rendered = Vec::new();
    ed.render_lines(&mut rendered, 80, 6);
    assert!(rendered.iter().all(|line| !line.contains('\t')));
    assert!(rendered.iter().any(|line| line.contains("indented")));
    assert!(rendered.iter().any(|line| line.contains("second")));
}

#[test]
fn knowledge_search_modes_derives_notice_stale_clear_and_confirm_delete_refresh_guard() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(t, Response::Search(results())));

    // List mode derive coverage + guard predicates.
    assert!(!deck.overlay_mutation_in_flight());
    assert!(!deck.has_unsaved_overlay_draft());
    assert_eq!(search(&deck).mode.clone(), search(&deck).mode);
    assert!(format!("{:?}", search(&deck).mode).contains("List"));

    // Read mode derive coverage.
    deck.handle_overlay_key(&Key::Enter);
    let (t, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(t, preview(vec!["line".into()])));
    assert_eq!(search(&deck).mode.clone(), search(&deck).mode);
    assert!(format!("{:?}", search(&deck).mode).contains("Read"));

    // ConfirmDelete mode: Ctrl-O m preserves confirmation, derive coverage, in-flight guard, and stale clear on completion.
    deck.handle_overlay_key(&Key::CtrlX);
    assert_eq!(search(&deck).mode.clone(), search(&deck).mode);
    assert!(format!("{:?}", search(&deck).mode).contains("ConfirmDelete"));
    deck.open_knowledge_search();
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenKnowledgeSearch));
    assert!(matches!(search(&deck).mode, Mode::ConfirmDelete { .. }));
    assert!(deck.take_knowledge_request().is_none());

    deck.handle_overlay_key(&Key::Char('y'));
    assert!(deck.overlay_mutation_in_flight());
    let (del_token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(del_token, Response::Deleted(Ok(true))));
    assert!(!deck.overlay_mutation_in_flight());
    // Stale rows are cleared immediately while refresh search is in flight.
    assert_eq!(search(&deck).rows(), Vec::<&Document>::new());
    assert_eq!(search(&deck).cursor, 0);

    // Edit mode derive coverage, draft guard, saving guard, and deck notice display.
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert!(deck.has_unsaved_overlay_draft());
    assert!(!deck.overlay_mutation_in_flight());
    assert_eq!(search(&deck).mode.clone(), search(&deck).mode);
    assert!(format!("{:?}", search(&deck).mode).contains("Edit"));
    deck.set_notice("Save or cancel the current draft before switching.");
    assert_eq!(deck.handle_overlay_key(&Key::Other), OverlayIntent::Stay);
    assert_eq!(
        deck.notice(),
        Some("Save or cancel the current draft before switching.")
    );
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Save or cancel the current draft before switching.")
    );
    deck.handle_overlay_key(&Key::Paste("note".into()));
    assert_eq!(deck.notice(), None);
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("title".into()));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    assert!(deck.overlay_mutation_in_flight());
}

#[test]
fn knowledge_search_debounces_rapid_query_typing_but_keeps_refresh_immediate() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let now = std::time::Instant::now();
    // Initial open dispatches immediately without waiting for debounce.
    let (_, initial) = deck.take_knowledge_request_due(now).unwrap();
    assert_eq!(initial, Request::Search(String::new()));

    // Rapid typing coalesces into a single debounced search request.
    deck.handle_overlay_key(&Key::Char('a'));
    assert!(deck.take_knowledge_request_due(now).is_none());
    deck.handle_overlay_key(&Key::Char('b'));
    assert!(deck.take_knowledge_request_due(now).is_none());
    let (_, coalesced) = deck
        .take_knowledge_request_due(std::time::Instant::now() + super::SEARCH_DEBOUNCE)
        .unwrap();
    assert_eq!(coalesced, Request::Search("ab".into()));

    // Explicit refresh (Ctrl-O m) dispatches immediately without debounce.
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenKnowledgeSearch));
    let (_, immediate) = deck
        .take_knowledge_request_due(std::time::Instant::now())
        .unwrap();
    assert_eq!(immediate, Request::Search("ab".into()));
}

#[test]
fn knowledge_search_defaults_delete_to_no_and_supports_clean_backtab() {
    use crate::presentation::widgets::strip_ansi;

    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));

    // ConfirmDelete defaults to [ no ], so Enter cancels safely; BackTab selects [ yes ].
    deck.handle_overlay_key(&Key::CtrlX);
    let rendered_no =
        strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(rendered_no.contains("[ no  ]"));
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(search(&deck).mode, Mode::List));

    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::BackTab);
    let rendered_yes =
        strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(rendered_yes.contains("[ yes ]"));
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(
        deck.take_knowledge_request(),
        Some((_, Request::Delete(_)))
    ));

    // Clean new editor: BackTab cycles all fields backwards; Escape closes without prompt.
    let mut deck = super::tests::deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    for _ in 0..5 {
        deck.handle_overlay_key(&Key::BackTab);
    }
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    assert!(matches!(search(&deck).mode, Mode::List));

    // Clean new editor Ctrl-C (Quit) closes overlay immediately.
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();
}

#[test]
fn knowledge_editor_protects_unsaved_drafts_on_escape_and_quit() {
    use crate::presentation::widgets::strip_ansi;

    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(Results::default())));
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    deck.handle_overlay_key(&Key::Paste("note-1".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("Title".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("a".repeat(90)));
    let body_frame =
        strip_ansi(&render_overlay(&deck, 24, 70, &vec![String::new(); 24]).join("\n"));
    assert!(body_frame.contains("Tab/Shift-Tab"));

    // Dirty Escape opens close_confirm; test Left, BackTab, Right, Tab, unknown, 'k', Enter KeepEditing.
    deck.handle_overlay_key(&Key::Escape);
    let confirm_frame =
        strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(confirm_frame.contains("Save changes before closing?"));
    for key in [Key::Left, Key::BackTab, Key::Right, Key::Tab, Key::PageUp] {
        deck.handle_overlay_key(&key);
    }
    deck.handle_overlay_key(&Key::Char('k'));
    assert!(matches!(search(&deck).mode, Mode::Edit(_)));
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(search(&deck).mode, Mode::Edit(_)));

    // Dirty Escape -> 's' saves valid draft.
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Char('s'));
    assert!(matches!(
        deck.take_knowledge_request(),
        Some((_, Request::Save { .. }))
    ));

    // Dirty Quit -> Enter on Discard and 'd' close entire overlay.
    for discard_keys in [vec![Key::Left, Key::Enter], vec![Key::Char('d')]] {
        let mut deck = super::tests::deck();
        deck.open_knowledge_search();
        let (token, _) = deck.take_knowledge_request().unwrap();
        assert!(deck.apply_knowledge_response(token, Response::Search(Results::default())));
        deck.handle_overlay_key(&Key::Char('\u{e}'));
        deck.handle_overlay_key(&Key::Char('x'));
        assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Stay);
        let mut last = OverlayIntent::Stay;
        for key in discard_keys {
            last = deck.handle_overlay_key(&key);
        }
        assert_eq!(last, OverlayIntent::Cancel);
    }

    // Existing doc edit exercises overwrite=true BackTab, Enter Save, and Escape + 'd'.
    let mut deck = super::tests::deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    deck.handle_overlay_key(&Key::Enter);
    let (read_tok, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(read_tok, preview(vec!["line".into()])));
    deck.handle_overlay_key(&Key::Char('e'));
    let (load_tok, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(
        load_tok,
        Response::Loaded(Ok(EditableMemory {
            name: "first".into(),
            title: "First memory".into(),
            kind: MemoryType::Project,
            body: "Initial".into(),
            expected_fingerprint: Some("fp".into()),
        })),
    ));
    for _ in 0..4 {
        deck.handle_overlay_key(&Key::BackTab);
    }
    deck.handle_overlay_key(&Key::Char('!'));
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Enter);
    let (save_tok, req) = deck.take_knowledge_request().unwrap();
    assert!(matches!(
        req,
        Request::Save {
            overwrite: true,
            ..
        }
    ));
    assert!(deck.apply_knowledge_response(save_tok, Response::Saved(Err("fail".into()))));
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Char('d'));
    assert!(matches!(search(&deck).mode, Mode::Read { .. }));
    // From Read mode, Ctrl-X opens delete confirmation on [ no ]; Enter cancels back to Read.
    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(search(&deck).mode, Mode::Read { .. }));

    // Short height (<24 rows) keeps footer visible in Read and List modes.
    let short_read =
        strip_ansi(&render_overlay(&deck, 12, 80, &vec![String::new(); 12]).join("\n"));
    assert!(short_read.contains("Esc"));
    deck.handle_overlay_key(&Key::Escape);
    let short_list =
        strip_ansi(&render_overlay(&deck, 12, 80, &vec![String::new(); 12]).join("\n"));
    assert!(short_list.contains("Esc"));
}

#[test]
fn knowledge_search_reader_delete_targets_the_preview_not_the_search_result() {
    let mut deck = deck();
    deck.open_knowledge_search();
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, Response::Search(results())));
    deck.handle_overlay_key(&Key::Enter);
    let (token, _) = deck.take_knowledge_request().unwrap();
    assert!(deck.apply_knowledge_response(token, preview(vec!["changed".into()])));
    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Right);
    deck.handle_overlay_key(&Key::Enter);
    let (_, Request::Delete(target)) = deck.take_knowledge_request().unwrap() else {
        panic!()
    };
    assert_eq!(target.fingerprint, [2; 32]);
}
