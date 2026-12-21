use super::WorkspaceState;
use crate::domain::note::{Scratchpad, SessionTodo};
use crate::domain::session::{SessionOrigin, SessionRecord};
use chrono::{TimeZone, Utc};

fn session(name: &str) -> SessionRecord {
    let ts = Utc.with_ymd_and_hms(2026, 6, 20, 0, 0, 0).unwrap();
    SessionRecord {
        name: name.to_string(),
        display_name: None,
        origin: SessionOrigin::Human,
        started_from: None,
        root: format!("/repo/.usagi/sessions/{name}").into(),
        created_at: ts,
        last_active: None,
        notes: Scratchpad::default(),
        prs: Vec::new(),
    }
}

#[test]
fn new_and_default_are_empty() {
    let state = WorkspaceState::new();
    assert_eq!(state.sessions, [] as [SessionRecord; 0]);
    assert!(state.root_notes.is_empty());
    // Default defers to new(); both start empty.
    let def = WorkspaceState::default();
    assert_eq!(def.sessions, [] as [SessionRecord; 0]);
    assert!(def.root_notes.is_empty());
}

#[test]
fn the_last_representable_annotation_time_does_not_overflow() {
    let last = chrono::DateTime::<Utc>::MAX_UTC;
    let state = WorkspaceState::for_update(None, last);
    let updated = WorkspaceState::for_update(Some(state), chrono::DateTime::UNIX_EPOCH);
    assert_eq!(updated.updated_at, last);
}

#[test]
fn empty_state_omits_sessions_and_root_notes() {
    let state = WorkspaceState::new();
    let json = serde_json::to_string(&state).unwrap();
    assert!(!json.contains("sessions"), "{json}");
    assert!(!json.contains("root_notes"), "{json}");
    assert!(json.contains("updated_at"));
}

#[test]
fn populated_state_round_trips_through_json() {
    let ts = Utc.with_ymd_and_hms(2026, 6, 20, 1, 0, 0).unwrap();
    let state = WorkspaceState {
        sessions: vec![session("alpha"), session("beta")],
        session_notes: std::collections::BTreeMap::new(),
        session_display_names: std::collections::BTreeMap::new(),
        root_notes: Scratchpad {
            note: Some("root memo".to_string()),
            todos: vec![SessionTodo::new("triage")],
            decisions: Vec::new(),
        },
        updated_at: ts,
    };

    let json = serde_json::to_string(&state).unwrap();
    assert!(json.contains("\"sessions\""));
    assert!(json.contains("root_notes"));

    let back: WorkspaceState = serde_json::from_str(&json).unwrap();
    assert_eq!(back, state);
    // Exercise the derived Clone / Debug.
    assert_eq!(state.clone(), state);
    assert!(format!("{state:?}").contains("alpha"));
}

#[test]
fn an_older_file_without_optional_keys_loads() {
    // A state.json with only `updated_at` (older / minimal) loads with empty
    // sessions and an empty root scratchpad.
    let restored: WorkspaceState =
        serde_json::from_str(r#"{"updated_at":"2026-06-13T05:01:18.659149Z"}"#).unwrap();
    assert_eq!(restored.sessions, [] as [SessionRecord; 0]);
    assert!(restored.root_notes.is_empty());
}
