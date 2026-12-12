use super::*;
use crate::presentation::workspace_deck::{render_overlay, tests::snapshot_with_sessions};
use usagi_core::domain::prompt_snippet::{
    MAX_SNIPPET_BODY_BYTES, SnippetDefinition, SnippetId, SnippetScope,
};

fn deck() -> WorkspaceDeck {
    WorkspaceDeck::new(&snapshot_with_sessions("project", "/project", &["session"]))
}

fn id(raw: &str) -> SnippetId {
    SnippetId::new(raw).expect("valid snippet id")
}

fn catalog() -> EffectiveSnippetCatalog {
    EffectiveSnippetCatalog {
        snippets: vec![
            EffectiveSnippet {
                id: id("review"),
                title: "Code Review".into(),
                body: "Review the diff.\nList risks first.".into(),
                scope: SnippetScope::Workspace,
                shadows_global: true,
            },
            EffectiveSnippet {
                id: id("tests"),
                title: "Run Tests".into(),
                body: "Run cargo test --workspace".into(),
                scope: SnippetScope::Global,
                shadows_global: false,
            },
        ],
    }
}

fn snippets(deck: &WorkspaceDeck) -> &Snippets {
    let Some(DeckOverlay::Snippets(snippets)) = &deck.overlay else {
        panic!("expected Snippets overlay");
    };
    snippets
}

#[test]
fn snippets_preview_reports_omitted_line_count_beyond_three_lines() {
    let mut deck = deck();
    deck.open_snippets();
    let (token, _) = deck.take_snippets_request().unwrap();
    let catalog = EffectiveSnippetCatalog {
        snippets: vec![EffectiveSnippet {
            id: id("long"),
            title: "Long Prompt".into(),
            body: "line 1\nline 2\nline 3\nline 4\nline 5".into(),
            scope: SnippetScope::Workspace,
            shadows_global: false,
        }],
    };
    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog))));
    let frame = render_overlay(&deck, 34, 120, &[]).join("\n");
    assert!(frame.contains("line 3"), "{frame}");
    assert!(!frame.contains("line 4"), "{frame}");
    assert!(frame.contains("… +2 more line(s)"), "{frame}");
}

#[test]
fn snippets_load_filter_navigate_insert_and_fence_stale_responses() {
    let mut deck = deck();
    assert_eq!(deck.snippets_token(), None);
    assert!(deck.take_snippets_request().is_none());
    assert!(!deck.apply_snippets_response((0, 0), Response::Loaded(Ok(catalog()))));

    deck.open_snippets();
    let loading = render_overlay(&deck, 34, 120, &[]).join("\n");
    assert!(loading.contains("Loading snippets…"), "{loading}");
    assert!(!loading.contains("No matching snippets"), "{loading}");
    let (token, req) = deck.take_snippets_request().unwrap();
    assert!(token.0 > 0);
    assert_eq!(deck.snippets_token(), Some(token));
    assert_eq!(req, Request::Load);
    assert!(deck.take_snippets_request().is_none());
    assert!(!deck.apply_snippets_response((0, 0), Response::Loaded(Ok(catalog()))));
    assert!(!deck.apply_snippets_response(token, Response::Saved(Ok(id("review")))));
    assert!(!deck.apply_snippets_response(token, Response::Saved(Err("wrong".into()))));
    assert!(!deck.apply_snippets_response(token, Response::Deleted(Ok(true))));
    assert!(!deck.apply_snippets_response(token, Response::Deleted(Err("wrong".into()))));

    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));
    let frame = render_overlay(&deck, 34, 120, &[]).join("\n");
    assert!(!frame.contains("No matching snippets"), "{frame}");
    for expected in [
        "Prompt Snippets",
        "2 snippets",
        "review · Code Review [workspace · overrides global]",
        "tests · Run Tests [global]",
        "Preview:",
        "Review the diff.",
        "Enter insert",
    ] {
        assert!(frame.contains(expected), "{frame}");
    }

    // Navigation & insertion.
    deck.handle_overlay_key(&Key::Down);
    assert_eq!(snippets(&deck).cursor, 1);
    deck.handle_overlay_key(&Key::Up);
    assert_eq!(snippets(&deck).cursor, 0);
    deck.handle_overlay_key(&Key::PageDown);
    assert_eq!(snippets(&deck).cursor, 1);
    deck.handle_overlay_key(&Key::PageUp);
    assert_eq!(snippets(&deck).cursor, 0);
    assert_eq!(deck.clone(), deck);
    assert!(format!("{deck:?}").contains("Snippets"));
    let intent = deck.handle_overlay_key(&Key::Enter);
    assert_eq!(
        intent,
        OverlayIntent::InsertSnippet("Review the diff.\nList risks first.".into())
    );
    assert_eq!(intent.clone(), intent);
    assert!(format!("{intent:?}").contains("InsertSnippet"));

    // Filter matches id/title/body and clears cleanly.
    deck.handle_overlay_key(&Key::Paste("cargo".into()));
    assert_eq!(snippets(&deck).filtered().len(), 1);
    assert_eq!(
        deck.handle_overlay_key(&Key::Enter),
        OverlayIntent::InsertSnippet("Run cargo test --workspace".into())
    );
    deck.handle_overlay_key(&Key::Paste("zzz".into()));
    assert!(
        render_overlay(&deck, 28, 100, &[])
            .join("\n")
            .contains("No matching snippets")
    );
    assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);

    // Refresh via open_snippets / Ctrl-O e reloads.
    deck.set_notice("Focus a live Agent or terminal pane to insert a snippet.");
    assert!(
        render_overlay(&deck, 28, 100, &[])
            .join("\n")
            .contains("Focus a live Agent or terminal pane to insert a snippet.")
    );
    deck.open_snippets();
    let (r1, _) = deck.take_snippets_request().unwrap();
    assert!(
        deck.apply_snippets_response(r1, Response::Loaded(Err("Malformed snippets.toml".into())))
    );
    assert!(
        render_overlay(&deck, 28, 100, &[])
            .join("\n")
            .contains("Malformed snippets.toml")
    );
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenSnippets));
    let (r2, _) = deck.take_snippets_request().unwrap();
    assert!(
        deck.apply_snippets_response(r2, Response::Loaded(Ok(EffectiveSnippetCatalog::default())))
    );
    assert!(
        render_overlay(&deck, 28, 100, &[])
            .join("\n")
            .contains("No snippets yet")
    );
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);
}

#[test]
fn snippets_create_validates_switches_scope_and_saves() {
    let mut deck = deck();
    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(catalog()))));

    deck.handle_overlay_key(&Key::Passthrough(vec![0x0e]));
    let frame = render_overlay(&deck, 32, 110, &[]).join("\n");
    assert!(frame.contains("New Snippet"), "{frame}");
    assert!(frame.contains("[workspace] global"), "{frame}");

    // Refresh while editing must preserve draft.
    deck.open_snippets();
    deck.handle_overlay_key(&Key::Live(LiveTerminalAction::OpenSnippets));
    assert!(deck.take_snippets_request().is_none());

    // Validation errors for invalid ID, empty title, empty body.
    let save_key = Key::Management {
        action: AppKey::SaveRoles,
        passthrough: vec![0x13],
    };
    deck.handle_overlay_key(&save_key);
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("kebab-case")
    );

    // Tab through Scope -> Id -> Title -> Body -> Save and toggle Scope to global.
    deck.handle_overlay_key(&Key::Tab); // Scope -> Id
    deck.handle_overlay_key(&Key::Paste("ship-pr".into()));
    deck.handle_overlay_key(&save_key);
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("snippet title is required")
    );
    deck.handle_overlay_key(&Key::Enter); // Id -> Title
    deck.handle_overlay_key(&Key::Paste("Ship PR".into()));
    deck.handle_overlay_key(&save_key);
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("snippet body is required")
    );
    deck.handle_overlay_key(&Key::Enter); // Title -> Body
    deck.handle_overlay_key(&Key::Paste("Check CI and merge.".into()));
    deck.handle_overlay_key(&Key::Tab); // Body -> Save
    deck.handle_overlay_key(&Key::Char('x'));
    deck.handle_overlay_key(&Key::Tab); // Save -> Scope
    for key in [
        Key::Char('z'),
        Key::Right,
        Key::Left,
        Key::Char('h'),
        Key::Char('l'),
        Key::Char(' '),
        Key::Enter, // Scope -> Id
    ] {
        deck.handle_overlay_key(&key);
    }
    for _ in 0..3 {
        deck.handle_overlay_key(&Key::Tab); // Id -> Title -> Body -> Save
    }
    deck.handle_overlay_key(&Key::Enter); // Submit via Enter on Save

    let (save_t, req) = deck.take_snippets_request().unwrap();
    assert_eq!(
        req,
        Request::Save {
            scope: SnippetScope::Global,
            id: id("ship-pr"),
            definition: SnippetDefinition {
                title: "Ship PR".into(),
                body: "Check CI and merge.".into(),
            },
            overwrite: false,
        }
    );
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("[ Saving… ]")
    );

    assert!(deck.apply_snippets_response(save_t, Response::Saved(Err("catalog busy".into()))));
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("catalog busy")
    );

    deck.handle_overlay_key(&Key::Char('\u{13}'));
    let (retry_t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(retry_t, Response::Saved(Ok(id("ship-pr")))));
    let reloading = render_overlay(&deck, 32, 110, &[]).join("\n");
    assert!(reloading.contains("Loading snippets…"), "{reloading}");
    assert!(!reloading.contains("No matching snippets"), "{reloading}");
    let (reload_t, reload_req) = deck.take_snippets_request().unwrap();
    assert_eq!(reload_req, Request::Load);
    assert!(deck.apply_snippets_response(reload_t, Response::Loaded(Ok(catalog()))));
    assert!(
        render_overlay(&deck, 32, 110, &[])
            .join("\n")
            .contains("Saved snippet 'ship-pr'")
    );
}

#[test]
fn snippets_edit_and_delete_cover_readonly_fields_and_confirmation_paths() {
    let mut deck = deck();
    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(
        deck.apply_snippets_response(t, Response::Loaded(Ok(EffectiveSnippetCatalog::default())))
    );
    // No selection: Ctrl-E / Ctrl-X are safe no-ops; plain 'e' edits the filter.
    deck.handle_overlay_key(&Key::LineEnd);
    deck.handle_overlay_key(&Key::CtrlX);
    assert!(matches!(snippets(&deck).mode, Mode::List));

    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(catalog()))));

    deck.handle_overlay_key(&Key::LineEnd);
    let edit_frame = render_overlay(&deck, 32, 110, &[]).join("\n");
    assert!(edit_frame.contains("Edit Snippet"), "{edit_frame}");
    assert!(
        edit_frame.contains("Scope: workspace (read-only)"),
        "{edit_frame}"
    );
    assert!(
        edit_frame.contains("ID: review (read-only)"),
        "{edit_frame}"
    );
    for _ in 0..3 {
        deck.handle_overlay_key(&Key::Tab); // Title -> Body -> Save -> Title
    }
    let Mode::Edit(editor) = &snippets(&deck).mode else {
        panic!("expected edit mode");
    };
    assert_eq!(editor.field, editor::EditorField::Title);
    assert_eq!(editor.clone(), *editor);
    assert!(format!("{editor:?}").contains("Editor"));
    deck.handle_overlay_key(&Key::Escape);
    assert!(matches!(snippets(&deck).mode, Mode::List));

    // Ctrl-N then Quit cancels overlay when clean.
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();
}

#[test]
fn snippets_delete_covers_confirmation_paths_and_shadowing() {
    let mut deck = deck();
    // Delete confirmation flow (shadows_global hint, cancel, error, removed, absent).
    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(catalog()))));
    deck.handle_overlay_key(&Key::CtrlX);
    let del_frame = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(del_frame.contains("Delete Snippet"), "{del_frame}");
    assert!(
        del_frame.contains("The global snippet with the same ID will become active again."),
        "{del_frame}"
    );
    deck.handle_overlay_key(&Key::Char('z'));
    deck.handle_overlay_key(&Key::Char('n'));
    assert!(matches!(snippets(&deck).mode, Mode::List));

    deck.handle_overlay_key(&Key::CtrlX);
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();

    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(catalog()))));
    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::Char('y'));
    let (dt, req) = deck.take_snippets_request().unwrap();
    assert_eq!(
        req,
        Request::Delete {
            scope: SnippetScope::Workspace,
            id: id("review"),
        }
    );
    assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Deleting snippet…")
    );
    assert!(deck.apply_snippets_response(dt, Response::Deleted(Err("locked".into()))));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("locked")
    );
    // Enter defaults to [no]; toggling to [yes] before Enter submits delete.
    deck.handle_overlay_key(&Key::Left);
    deck.handle_overlay_key(&Key::Enter);
    let (dt2, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(dt2, Response::Deleted(Ok(true))));
    let (rt, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(rt, Response::Loaded(Ok(catalog()))));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("Deleted workspace snippet 'review'")
    );

    deck.handle_overlay_key(&Key::Down);
    deck.handle_overlay_key(&Key::CtrlX);
    let global_del = render_overlay(&deck, 30, 110, &[]).join("\n");
    assert!(
        !global_del.contains("global snippet with the same ID"),
        "{global_del}"
    );
    deck.handle_overlay_key(&Key::Char('Y'));
    let (dt3, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(dt3, Response::Deleted(Ok(false))));
    assert_eq!(snippets(&deck).catalog.snippets, Vec::new());
    let (rt2, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(rt2, Response::Loaded(Ok(catalog()))));
    assert!(
        render_overlay(&deck, 30, 110, &[])
            .join("\n")
            .contains("already absent")
    );
}

#[test]
fn snippets_body_input_handles_multiline_edges_and_byte_limit() {
    let mut body = editor::BodyInput::default();
    for key in [
        Key::Backspace,
        Key::Delete,
        Key::Left,
        Key::Right,
        Key::Char('a'),
        Key::Char('b'),
        Key::Char('\u{1}'),
        Key::Enter,
        Key::Paste("cd\r\nef\rg".into()),
        Key::Up,
        Key::Up,
        Key::Up,
        Key::Home,
        Key::End,
        Key::Down,
        Key::Down,
        Key::Down,
        Key::Down,
        Key::Home,
        Key::End,
        Key::LineStart,
        Key::LineEnd,
        Key::Left,
        Key::Right,
        Key::Backspace,
        Key::Up,
        Key::Up,
        Key::Up,
        Key::Up,
        Key::Home,
        Key::Delete,
        Key::Char('A'),
        Key::Other,
    ] {
        body.edit(&key);
    }
    assert_eq!(body.value(), "Ab\ncd\nef\n");
    assert_eq!(body.clone(), body);
    assert!(format!("{body:?}").contains("BodyInput"));

    let mut capped = editor::BodyInput::new(&"x".repeat(MAX_SNIPPET_BODY_BYTES + 16));
    assert_eq!(capped.value().len(), MAX_SNIPPET_BODY_BYTES);
    capped.edit(&Key::Char('y'));
    assert_eq!(capped.value().len(), MAX_SNIPPET_BODY_BYTES);
    capped.edit(&Key::Backspace);
    capped.edit(&Key::Char('y'));
    assert_eq!(capped.value().len(), MAX_SNIPPET_BODY_BYTES);
    assert!(capped.value().ends_with('y'));

    // Multi-byte / combining truncation must stop at cap without splicing trailing ASCII.
    let mut near_cap = editor::BodyInput::new(&"a".repeat(MAX_SNIPPET_BODY_BYTES - 2));
    near_cap.edit(&Key::Paste("日本語ab".into()));
    assert_eq!(near_cap.value().len(), MAX_SNIPPET_BODY_BYTES - 2);
    near_cap.edit(&Key::Paste("e\u{301}x".into()));
    assert_eq!(near_cap.value().len(), MAX_SNIPPET_BODY_BYTES - 2);

    // ZWJ cluster merge keeps cursor on valid grapheme boundary.
    let mut zwj = editor::BodyInput::new("👩💻");
    zwj.edit(&Key::Left);
    zwj.edit(&Key::Paste("\u{200d}".into()));
    assert_eq!(zwj.value(), "👩\u{200d}💻");
    assert_eq!(zwj.caret_line_and_offset(), (0, "👩\u{200d}💻".len()));
    zwj.edit(&Key::Backspace);
    assert_eq!(zwj.value(), "");

    let mut exact = editor::BodyInput::new("abcd\nefgh\nijkl");
    assert_eq!(exact.caret_line_and_offset(), (2, 4));
    exact.edit(&Key::Left);
    exact.edit(&Key::Left);
    assert_eq!(exact.caret_line_and_offset(), (2, 2));
    exact.edit(&Key::Char('Z'));
    assert_eq!(exact.value(), "abcd\nefgh\nijZkl");
    exact.edit(&Key::Home);
    assert_eq!(exact.caret_line_and_offset(), (2, 0));
    exact.edit(&Key::Char('H'));
    exact.edit(&Key::Up);
    assert_eq!(exact.caret_line_and_offset(), (1, 1));
    exact.edit(&Key::Char('U'));
    exact.edit(&Key::End);
    assert_eq!(exact.caret_line_and_offset(), (1, 5));
    exact.edit(&Key::Char('E'));
    exact.edit(&Key::Up);
    assert_eq!(exact.caret_line_and_offset(), (0, 4));
    exact.edit(&Key::Char('T'));
    assert_eq!(exact.value(), "abcdT\neUfghE\nHijZkl");
}

#[test]
fn snippets_editor_highlights_only_active_field_and_caret_line() {
    let mut ed = editor::Editor::new_snippet();
    ed.field = editor::EditorField::Scope;
    ed.handle_field_key(&Key::Tab);
    assert_eq!(ed.field, editor::EditorField::Id);

    ed.body = editor::BodyInput::new("one\n\ttwo\nthree");
    assert_eq!(ed.body.value(), "one\n\ttwo\nthree");
    ed.body.edit(&Key::Up);

    let mut id_lines = Vec::new();
    ed.render_lines(&mut id_lines, 80, 6);
    assert!(
        id_lines
            .iter()
            .any(|l| l.contains("›") && l.contains("ID:"))
    );
    assert!(id_lines.iter().any(|l| l == "  Title: "));
    assert!(id_lines.iter().any(|l| l == "    one"));
    assert!(id_lines.iter().any(|l| l == "     two"));
    assert!(id_lines.iter().any(|l| l == "    three"));

    ed.field = editor::EditorField::Title;
    let mut title_lines = Vec::new();
    ed.render_lines(&mut title_lines, 80, 6);
    assert!(title_lines.iter().any(|l| l == "  ID: "));
    assert!(
        title_lines
            .iter()
            .any(|l| l.contains("›") && l.contains("Title:"))
    );
    assert!(title_lines.iter().any(|l| l == "     two"));

    ed.field = editor::EditorField::Body;
    let mut body_lines = Vec::new();
    ed.render_lines(&mut body_lines, 80, 6);
    assert!(body_lines.iter().all(|l| !l.contains('\t')));
    assert!(body_lines.iter().any(|l| l == "    one"));
    assert!(body_lines.iter().any(|l| l == "    three"));
    assert!(!body_lines.iter().any(|l| l == "     two"));
    assert!(
        body_lines
            .iter()
            .any(|l| l.contains("two") && l.contains('\u{1b}'))
    );
}

#[test]
fn snippets_modes_derives_and_deck_guard_predicates() {
    let mut deck = deck();
    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(catalog()))));

    // List mode
    assert!(!deck.overlay_mutation_in_flight());
    assert!(!deck.has_unsaved_overlay_draft());
    assert_eq!(snippets(&deck).mode.clone(), snippets(&deck).mode);
    assert!(format!("{:?}", snippets(&deck).mode).contains("List"));

    // ConfirmDelete mode
    deck.handle_overlay_key(&Key::CtrlX);
    assert!(!deck.has_unsaved_overlay_draft());
    assert!(!deck.overlay_mutation_in_flight());
    assert_eq!(snippets(&deck).mode.clone(), snippets(&deck).mode);
    assert!(format!("{:?}", snippets(&deck).mode).contains("ConfirmDelete"));
    deck.handle_overlay_key(&Key::Char('y'));
    assert!(deck.overlay_mutation_in_flight());
    let (dt, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(dt, Response::Deleted(Ok(true))));
    assert!(!deck.overlay_mutation_in_flight());

    // Edit mode (new snippet starts on Scope)
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert!(deck.has_unsaved_overlay_draft());
    assert!(!deck.overlay_mutation_in_flight());
    assert_eq!(snippets(&deck).mode.clone(), snippets(&deck).mode);
    assert!(format!("{:?}", snippets(&deck).mode).contains("Edit"));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("draft-id".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("Draft Title".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("Draft Body".into()));
    deck.handle_overlay_key(&Key::Char('\u{13}'));
    assert!(deck.overlay_mutation_in_flight());
}

#[test]
fn snippets_filter_fields_edit_key_guard_and_cursor_clamp() {
    let mut deck = deck();
    deck.open_snippets();
    let (t, _) = deck.take_snippets_request().unwrap();
    let disjoint = EffectiveSnippetCatalog {
        snippets: vec![
            EffectiveSnippet {
                id: id("id-only"),
                title: "TitleUnique".into(),
                body: "BodyUnique".into(),
                scope: SnippetScope::Workspace,
                shadows_global: false,
            },
            EffectiveSnippet {
                id: id("other-item"),
                title: "Second".into(),
                body: "Other".into(),
                scope: SnippetScope::Global,
                shadows_global: false,
            },
        ],
    };
    assert!(deck.apply_snippets_response(t, Response::Loaded(Ok(disjoint.clone()))));

    // Move cursor to index 1; an unrelated key keeps cursor at 1 while typing resets it to 0.
    deck.handle_overlay_key(&Key::Down);
    assert_eq!(snippets(&deck).cursor, 1);
    deck.handle_overlay_key(&Key::Other);
    assert_eq!(snippets(&deck).cursor, 1);

    // Filter matching title-only ("titleunique"), typing 'e' with non-empty filter stays in List.
    for ch in ['t', 'i', 't', 'l', 'e'] {
        deck.handle_overlay_key(&Key::Char(ch));
    }
    assert_eq!(snippets(&deck).cursor, 0);
    assert!(matches!(snippets(&deck).mode, Mode::List));
    assert_eq!(snippets(&deck).input.value(), "title");
    assert_eq!(snippets(&deck).filtered().len(), 1);
    assert_eq!(snippets(&deck).filtered()[0].id.as_str(), "id-only");

    // Match id-only ("id-only") and body-only ("bodyunique").
    for _ in 0..5 {
        deck.handle_overlay_key(&Key::Backspace);
    }
    deck.handle_overlay_key(&Key::Paste("id-only".into()));
    assert_eq!(snippets(&deck).filtered().len(), 1);
    assert_eq!(snippets(&deck).filtered()[0].id.as_str(), "id-only");

    for _ in 0..7 {
        deck.handle_overlay_key(&Key::Backspace);
    }
    deck.handle_overlay_key(&Key::Paste("bodyunique".into()));
    assert_eq!(snippets(&deck).filtered().len(), 1);
    assert_eq!(snippets(&deck).filtered()[0].id.as_str(), "id-only");

    // Reloading a smaller catalog clamps cursor from 1 down to 0.
    for _ in 0..10 {
        deck.handle_overlay_key(&Key::Backspace);
    }
    deck.handle_overlay_key(&Key::Down);
    assert_eq!(snippets(&deck).cursor, 1);
    deck.open_snippets();
    let (t2, _) = deck.take_snippets_request().unwrap();
    let single = EffectiveSnippetCatalog {
        snippets: vec![disjoint.snippets[0].clone()],
    };
    assert!(deck.apply_snippets_response(t2, Response::Loaded(Ok(single))));
    assert_eq!(snippets(&deck).cursor, 0);
}

#[test]
fn snippets_filter_keeps_e_for_typing_supports_ctrl_e_and_defaults_delete_to_no() {
    use crate::presentation::widgets::strip_ansi;

    let mut deck = deck();
    deck.open_snippets();
    let (token, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));

    // Typing 'e' filters the list instead of hijacking into the edit form.
    deck.handle_overlay_key(&Key::Char('e'));
    assert!(matches!(snippets(&deck).mode, Mode::List));
    assert_eq!(snippets(&deck).input.value(), "e");
    deck.handle_overlay_key(&Key::Backspace);

    // ConfirmDelete defaults to [ no ], so Enter cancels; BackTab selects [ yes ].
    deck.handle_overlay_key(&Key::CtrlX);
    let no_frame = strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(no_frame.contains("[ no  ]"));
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(snippets(&deck).mode, Mode::List));

    deck.handle_overlay_key(&Key::CtrlX);
    deck.handle_overlay_key(&Key::BackTab);
    let yes_frame = strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(yes_frame.contains("[ yes ]"));
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(
        deck.take_snippets_request(),
        Some((_, Request::Delete { .. }))
    ));

    // Ctrl-E variants (LineEnd, Char('\u{5}'), Passthrough([0x05])) open edit mode.
    let mut deck = super::tests::deck();
    deck.open_snippets();
    let (token, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));
    for key in [
        Key::LineEnd,
        Key::Char('\u{5}'),
        Key::Passthrough(vec![0x05]),
    ] {
        deck.handle_overlay_key(&key);
        assert!(matches!(snippets(&deck).mode, Mode::Edit(_)));
        for _ in 0..3 {
            deck.handle_overlay_key(&Key::BackTab);
        }
        deck.handle_overlay_key(&Key::Escape);
        assert!(matches!(snippets(&deck).mode, Mode::List));
    }

    // New snippet starts on Scope; clean Quit cancels overlay.
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
    deck.close_overlay();
}

#[test]
fn snippets_editor_protects_unsaved_drafts_on_escape_and_quit() {
    use crate::presentation::widgets::strip_ansi;

    let mut deck = deck();
    deck.open_snippets();
    let (token, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));
    deck.handle_overlay_key(&Key::Char('\u{e}'));
    for _ in 0..5 {
        deck.handle_overlay_key(&Key::BackTab);
    }
    deck.handle_overlay_key(&Key::Right);
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("new-snip".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("New Snip".into()));
    deck.handle_overlay_key(&Key::Tab);
    deck.handle_overlay_key(&Key::Paste("x".repeat(90)));
    let edit_frame =
        strip_ansi(&render_overlay(&deck, 24, 70, &vec![String::new(); 24]).join("\n"));
    assert!(edit_frame.contains("Tab/Shift-Tab"));

    // Dirty Escape opens close_confirm; exercise all arms.
    deck.handle_overlay_key(&Key::Escape);
    let confirm_frame =
        strip_ansi(&render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n"));
    assert!(confirm_frame.contains("Save changes before closing?"));
    for key in [Key::Left, Key::BackTab, Key::Right, Key::Tab, Key::PageUp] {
        deck.handle_overlay_key(&key);
    }
    deck.handle_overlay_key(&Key::Char('k'));
    assert!(matches!(snippets(&deck).mode, Mode::Edit(_)));
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Enter);
    assert!(matches!(snippets(&deck).mode, Mode::Edit(_)));

    // 's' and Enter on Save submit the draft.
    for save_keys in [vec![Key::Char('s')], vec![Key::Tab, Key::Enter]] {
        deck.handle_overlay_key(&Key::Escape);
        for key in save_keys {
            deck.handle_overlay_key(&key);
        }
        let (save_tok, req) = deck.take_snippets_request().unwrap();
        assert!(matches!(req, Request::Save { .. }));
        assert!(deck.apply_snippets_response(save_tok, Response::Saved(Err("nope".into()))));
    }

    // Dirty Escape -> Enter on Discard and 'd' return to list.
    deck.handle_overlay_key(&Key::Escape);
    deck.handle_overlay_key(&Key::Left);
    assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
    assert!(matches!(snippets(&deck).mode, Mode::List));

    deck.handle_overlay_key(&Key::Char('\u{e}'));
    deck.handle_overlay_key(&Key::Right);
    deck.handle_overlay_key(&Key::Escape);
    assert_eq!(
        deck.handle_overlay_key(&Key::Char('d')),
        OverlayIntent::Stay
    );
    assert!(matches!(snippets(&deck).mode, Mode::List));

    // Dirty Quit -> 'd' and Enter on Discard close overlay.
    for discard_keys in [vec![Key::Char('d')], vec![Key::Left, Key::Enter]] {
        let mut deck = super::tests::deck();
        deck.open_snippets();
        let (token, _) = deck.take_snippets_request().unwrap();
        assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));
        deck.handle_overlay_key(&Key::Char('\u{e}'));
        deck.handle_overlay_key(&Key::Right);
        assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Stay);
        let mut last = OverlayIntent::Stay;
        for key in discard_keys {
            last = deck.handle_overlay_key(&key);
        }
        assert_eq!(last, OverlayIntent::Cancel);
    }

    // Short-height list covers reduced preview (available 3..=7) and zero-preview (available < 3).
    let mut deck = super::tests::deck();
    deck.open_snippets();
    let (token, _) = deck.take_snippets_request().unwrap();
    assert!(deck.apply_snippets_response(token, Response::Loaded(Ok(catalog()))));
    let compact = strip_ansi(&render_overlay(&deck, 14, 80, &vec![String::new(); 14]).join("\n"));
    assert!(compact.contains("Preview:"));
    assert!(compact.contains("Esc"));
    let tiny = strip_ansi(&render_overlay(&deck, 11, 80, &vec![String::new(); 11]).join("\n"));
    assert!(!tiny.contains("Preview:"));
    assert!(tiny.contains("Esc"));
}
