//! Process-level attention list. Snapshot failures never become zero work.
mod checkpoint;
mod view;
pub(super) use checkpoint::Checkpoint;

pub(super) use view::{can_record_check, handle_input, render};

use super::{
    AttentionDestination, DeckOverlay, HashSet, Key, OverlayIntent, Path, PathBuf, Role, SessionId,
    WorkspaceDeck, WorkspaceId, WorkspaceSlot, modal, widgets,
};
use crate::presentation::theme::Style;
use crate::usecase::fuzzy::contiguous_match;
use usagi_core::domain::{
    attention::{AttentionKind, AttentionTarget, PrimaryResult, WorkspaceAttention},
    presentation_text::sanitize_presentation_line,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum InboxView {
    #[default]
    Actions,
    Updates,
    Changes,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct AttentionList {
    selected: Option<(WorkspaceId, String)>,
    filter: String,
    view: InboxView,
}

struct Row {
    session: Option<SessionId>,
    identity: (WorkspaceId, String),
    context: String,
    reason: String,
    action: &'static str,
    open_label: &'static str,
    intent: OverlayIntent,
    rank: u8,
}

fn rows(slots: &[WorkspaceSlot], filter: &str, view: InboxView) -> Vec<Row> {
    let mut rows = Vec::new();
    for slot in slots {
        let project = sanitize_presentation_line(&slot.label);
        if let Some(snapshot) = slot.attention.as_ref().filter(|_| !slot.attention_stale) {
            for item in &snapshot.items {
                let is_result = matches!(item.target, Some(AttentionTarget::Result { .. }));
                let include = match view {
                    InboxView::Actions => item.kind.needs_action(),
                    InboxView::Updates => !item.kind.needs_action(),
                    InboxView::Changes => {
                        (is_result || item.kind.needs_action())
                            && !slot.checked_attention.contains(item)
                    }
                };
                if !include {
                    continue;
                }
                let destination = match &item.target {
                    Some(AttentionTarget::Result {
                        primary: PrimaryResult::Artifact(path),
                    }) => AttentionDestination::Artifact(path.clone()),
                    Some(AttentionTarget::Result {
                        primary: PrimaryResult::PullRequest(pr),
                    }) => AttentionDestination::ResultPr(pr.clone()),
                    Some(AttentionTarget::Decision { decision_id }) => {
                        AttentionDestination::Decision(*decision_id)
                    }
                    _ if item.kind == AttentionKind::Decision => AttentionDestination::Decisions,
                    _ => AttentionDestination::Session,
                };
                let intent = OverlayIntent::AttentionVisit {
                    path: slot.path.clone(),
                    workspace: slot.workspace_id,
                    session: item.session,
                    destination: destination.clone(),
                };
                rows.push(Row {
                    session: item.session,
                    identity: (slot.workspace_id, item.key.clone()),
                    context: format!("{} / {}", project, sanitize_presentation_line(&item.label)),
                    reason: sanitize_presentation_line(&item.reason),
                    action: if item.key.starts_with("artifact:") {
                        "New artifact"
                    } else if is_result {
                        "Result ready"
                    } else {
                        match item.kind {
                            AttentionKind::Decision => "Answer question",
                            AttentionKind::Blocked => "Check stopped task",
                            AttentionKind::System | AttentionKind::Review => "Waiting",
                            AttentionKind::Running => "Running",
                        }
                    },
                    open_label: match destination {
                        AttentionDestination::Artifact(_) => "Open result",
                        AttentionDestination::ResultPr(_) => "Open PR",
                        AttentionDestination::Decision(_) => "Answer question",
                        AttentionDestination::Decisions => "Open questions",
                        _ => "Open session",
                    },
                    intent,
                    rank: match item.kind {
                        AttentionKind::Decision => 0,
                        AttentionKind::Blocked => 1,
                        AttentionKind::System | AttentionKind::Review => 2,
                        AttentionKind::Running => 3,
                    },
                });
            }
        }
    }
    if view == InboxView::Changes {
        rows = group_sessions(rows);
    }
    if filter.is_empty() {
        rows.sort_by_key(|row| row.rank);
    } else {
        // Search visible text by complete fragments. A query such as "CI"
        // must not match unrelated C…i subsequences across row fields.
        let mut matches = rows
            .into_iter()
            .filter_map(|row| {
                let score = [row.action, row.context.as_str(), row.reason.as_str()]
                    .into_iter()
                    .filter_map(|text| contiguous_match(text, filter).map(|range| range.start))
                    .min()?;
                Some((score, row))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|(score, row)| (*score, row.rank));
        return matches.into_iter().map(|(_, row)| row).collect();
    }
    rows
}

fn group_sessions(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort_by_key(|row| row.rank);
    let mut grouped = Vec::<Row>::new();
    let mut positions = std::collections::HashMap::new();
    for row in rows {
        let session = (row.identity.0, row.session);
        if let Some(&index) = positions.get(&session) {
            let first: &mut Row = &mut grouped[index];
            first.reason.push_str(" · ");
            first.reason.push_str(&row.reason);
        } else {
            positions.insert(session, grouped.len());
            grouped.push(row);
        }
    }
    grouped
}

impl AttentionList {
    pub(super) fn showing_changes(&self) -> bool {
        self.view == InboxView::Changes
    }

    fn select_first(&mut self, slots: &[WorkspaceSlot]) {
        self.selected = rows(slots, &self.filter, self.view)
            .first()
            .map(|row| row.identity.clone());
    }

    fn set_view(&mut self, view: InboxView, slots: &[WorkspaceSlot]) {
        self.view = view;
        self.select_first(slots);
    }

    fn index(&self, rows: &[Row]) -> usize {
        self.selected
            .as_ref()
            .and_then(|selected| rows.iter().position(|row| &row.identity == selected))
            .unwrap_or(0)
    }

    pub(super) fn handle(&mut self, key: &Key, slots: &[WorkspaceSlot]) -> OverlayIntent {
        let next_view = match key {
            Key::Left => Some(match self.view {
                InboxView::Changes => InboxView::Updates,
                InboxView::Updates | InboxView::Actions => InboxView::Actions,
            }),
            Key::Right => Some(match self.view {
                InboxView::Actions => InboxView::Updates,
                InboxView::Updates | InboxView::Changes => InboxView::Changes,
            }),
            Key::Tab => Some(match self.view {
                InboxView::Actions => InboxView::Updates,
                InboxView::Updates => InboxView::Changes,
                InboxView::Changes => InboxView::Actions,
            }),
            _ => None,
        };
        if let Some(view) = next_view {
            self.set_view(view, slots);
            return OverlayIntent::Stay;
        }
        let rows = rows(slots, &self.filter, self.view);
        let has_selected = self
            .selected
            .as_ref()
            .is_none_or(|selected| rows.iter().any(|row| &row.identity == selected));
        let index = self.index(&rows);
        let next = match key {
            Key::Up => index.saturating_sub(1),
            Key::Down => (index + usize::from(has_selected)).min(rows.len().saturating_sub(1)),
            Key::PageUp => index.saturating_sub(8),
            Key::PageDown => (index + 8).min(rows.len().saturating_sub(1)),
            Key::Enter => {
                return rows
                    .get(index)
                    .filter(|_| has_selected)
                    .map_or(OverlayIntent::Stay, |row| row.intent.clone());
            }
            Key::Escape | Key::Quit => return OverlayIntent::Cancel,
            Key::Char(character) => {
                self.filter.push(*character);
                self.select_first(slots);
                return OverlayIntent::Stay;
            }
            Key::Paste(text) => {
                self.filter.push_str(&sanitize_presentation_line(text));
                self.select_first(slots);
                return OverlayIntent::Stay;
            }
            Key::Backspace => {
                self.filter.truncate(
                    unicode_segmentation::UnicodeSegmentation::grapheme_indices(
                        self.filter.as_str(),
                        true,
                    )
                    .next_back()
                    .map_or(0, |(idx, _)| idx),
                );
                self.select_first(slots);
                return OverlayIntent::Stay;
            }
            _ => return OverlayIntent::Stay,
        };
        self.selected = rows.get(next).map(|row| row.identity.clone());
        OverlayIntent::Stay
    }
}

pub(super) fn badge(slot: &WorkspaceSlot) -> String {
    match &slot.attention {
        _ if slot.attention_stale => " ?".into(),
        None => " ?".into(),
        Some(snapshot) => {
            let count = snapshot
                .items
                .iter()
                .filter(|item| item.kind.needs_action())
                .count();
            if count == 0 {
                String::new()
            } else {
                format!(" !{count}")
            }
        }
    }
}

#[derive(Default)]
struct Summary {
    actions: usize,
    updates: usize,
    unknown: usize,
}

impl Summary {
    fn from_slots(slots: &[WorkspaceSlot]) -> Self {
        let mut summary = Self::default();
        for slot in slots {
            if let Some(snapshot) = slot.attention.as_ref().filter(|_| !slot.attention_stale) {
                for item in &snapshot.items {
                    if item.kind.needs_action() {
                        summary.actions += 1;
                    } else {
                        summary.updates += 1;
                    }
                }
            } else {
                summary.unknown += 1;
            }
        }
        summary
    }

    fn action_total(&self) -> String {
        match (self.actions, self.has_unknown()) {
            (0, true) => "?".into(),
            (count, true) => format!("{count}+"),
            (count, false) => count.to_string(),
        }
    }

    fn has_unknown(&self) -> bool {
        self.unknown > 0
    }
}

/// The bar counts only fresh work that needs a person. Unknown projects keep
/// the total visibly incomplete instead of turning missing observations into zero.
pub(super) fn indicator(slots: &[WorkspaceSlot]) -> (String, Style) {
    let summary = Summary::from_slots(slots);
    if summary.actions == 0 {
        return (
            if summary.has_unknown() {
                "Checking status…"
            } else {
                "No action needed"
            }
            .into(),
            Style::new().dim(),
        );
    }
    (
        format!("! Action needed ({})", summary.action_total()),
        Role::Warning.style().bold(),
    )
}

/// Compact indicator (`!N`) for narrow project bars so pending actions stay visible
/// when the full `! Action needed (N)` pill does not fit.
pub(super) fn compact_indicator(slots: &[WorkspaceSlot]) -> Option<(String, Style)> {
    let summary = Summary::from_slots(slots);
    (summary.actions > 0).then(|| {
        (
            format!("!{}", summary.action_total()),
            Role::Warning.style().bold(),
        )
    })
}

impl WorkspaceDeck {
    pub fn schedule_attention_visit(
        &mut self,
        path: PathBuf,
        session: Option<SessionId>,
        destination: AttentionDestination,
    ) {
        self.pending_attention = Some((path, session, destination));
    }

    pub fn take_attention_visit(
        &mut self,
        path: &Path,
    ) -> Option<(Option<SessionId>, AttentionDestination)> {
        if self
            .pending_attention
            .as_ref()
            .is_some_and(|(target, _, _)| target == path)
        {
            self.pending_attention
                .take()
                .map(|(_, session, destination)| (session, destination))
        } else {
            None
        }
    }

    pub fn open_attention(&mut self) {
        let selected = rows(&self.slots, "", InboxView::Actions)
            .first()
            .map(|row| row.identity.clone());
        self.overlay = Some(DeckOverlay::Attention(AttentionList {
            selected,
            filter: String::new(),
            view: InboxView::Actions,
        }));
        self.notice = None;
    }

    /// Fair, bounded rounds include the active tab; no project is starved after 16.
    pub fn attention_workspaces(&mut self) -> Vec<WorkspaceId> {
        let count = self.slots.len();
        if count == 0 {
            return Vec::new();
        }
        let targets = (0..count.min(16))
            .map(|offset| self.slots[(self.attention_cursor + offset) % count].workspace_id)
            .collect();
        self.attention_cursor = (self.attention_cursor + count.min(16)) % count;
        targets
    }

    /// A stalled observation worker cannot leave an indefinitely fresh count.
    pub fn expire_attention(&mut self, now: std::time::Instant) -> bool {
        let mut changed = false;
        for slot in &mut self.slots {
            if !slot.attention_stale
                && slot.attention_observed_at.is_some_and(|seen| {
                    now.saturating_duration_since(seen) >= std::time::Duration::from_secs(30)
                })
            {
                slot.attention_stale = true;
                changed = true;
            }
        }
        changed
    }

    /// Install only complete, identity-checked observations. Keep old rows as stale.
    pub fn apply_attention(
        &mut self,
        workspace: WorkspaceId,
        result: Result<WorkspaceAttention, String>,
    ) -> bool {
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.workspace_id == workspace)
        else {
            return false;
        };
        let previous = (slot.attention.clone(), slot.attention_stale);
        match result {
            Ok(mut snapshot) if valid_snapshot(workspace, &snapshot) => {
                // Older daemons may still send GitHub work. Keep Inbox scoped to
                // questions and task state owned by usagi, including its badges.
                snapshot.items.retain(|item| {
                    item.kind != AttentionKind::Review
                        && !matches!(item.target, Some(AttentionTarget::PullRequest { .. }))
                        && !item.key.starts_with("pr:")
                });
                slot.attention = Some(snapshot);
                slot.attention_stale = false;
                slot.attention_observed_at = Some(std::time::Instant::now());
            }
            _ => slot.attention_stale = true,
        }
        let changed = previous != (slot.attention.clone(), slot.attention_stale);
        if let Some(DeckOverlay::Attention(list)) = self.overlay.as_mut()
            && list.selected.is_none()
        {
            list.select_first(&self.slots);
        }
        changed
    }
}

fn valid_snapshot(workspace: WorkspaceId, snapshot: &WorkspaceAttention) -> bool {
    let mut keys = HashSet::new();
    snapshot.workspace == workspace
        && snapshot.items.len() <= usagi_core::domain::attention::ATTENTION_ITEMS_MAX
        && snapshot.items.iter().all(|item| {
            !item.key.is_empty()
                && item.key.len() <= 1024
                && item.label.len() <= 1024
                && item.reason.len() <= 1024
                && (!item.status_unknown || !item.kind.needs_action())
                && match &item.target {
                    None => true,
                    Some(AttentionTarget::Result { primary }) => {
                        item.kind == AttentionKind::System
                            && item.session.is_some()
                            && match primary {
                                usagi_core::domain::attention::PrimaryResult::Artifact(path) => {
                                    usagi_core::domain::attention::PrimaryResult::valid_artifact(
                                        path,
                                    )
                                }
                                usagi_core::domain::attention::PrimaryResult::PullRequest(_) => {
                                    true
                                }
                            }
                    }
                    Some(AttentionTarget::Decision { .. }) => item.kind == AttentionKind::Decision,
                    Some(AttentionTarget::PullRequest { identity }) => {
                        item.kind != AttentionKind::Decision
                            && item.session.is_some()
                            && usagi_core::domain::pr_inventory::canonicalize(identity.as_url())
                                .as_ref()
                                == Some(identity)
                    }
                }
                && keys.insert(&item.key)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::workspace_deck::{
        ProjectBarTarget, Workspace, WorkspaceSnapshot, project_bar, render_overlay,
    };
    use chrono::Utc;
    use usagi_core::domain::attention::{AttentionItem, AttentionKind};

    pub(super) fn deck() -> WorkspaceDeck {
        let snapshots = (0..2)
            .map(|n| {
                WorkspaceSnapshot::with_runtime_ids(
                    Workspace {
                        name: format!("project-{n}"),
                        path: PathBuf::from(format!("/project-{n}")),
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                    usagi_core::domain::workspace_state::WorkspaceState::default(),
                    WorkspaceId::new(),
                    Vec::new(),
                )
            })
            .collect::<Vec<_>>();
        WorkspaceDeck::from_snapshots(&snapshots).unwrap()
    }
    pub(super) fn item(key: &str, kind: AttentionKind) -> AttentionItem {
        AttentionItem {
            key: key.into(),
            session: Some(SessionId::new()),
            label: "build".into(),
            kind,
            reason: "needs a choice".into(),
            target: None,
            status_unknown: false,
        }
    }
    pub(super) fn update(deck: &mut WorkspaceDeck, index: usize, items: Vec<AttentionItem>) {
        let workspace = deck.slots[index].workspace_id;
        deck.apply_attention(workspace, Ok(WorkspaceAttention { workspace, items }));
    }

    #[test]
    fn left_and_right_follow_adjacent_tabs_and_stop_at_the_edges() {
        let mut list = AttentionList::default();
        for (key, expected) in [
            (Key::Left, InboxView::Actions),
            (Key::Right, InboxView::Updates),
            (Key::Right, InboxView::Changes),
            (Key::Right, InboxView::Changes),
            (Key::Left, InboxView::Updates),
            (Key::Left, InboxView::Actions),
        ] {
            list.handle(&key, &[]);
            assert_eq!(list.view, expected);
        }
    }

    #[test]
    fn entering_changes_with_a_hidden_list_keeps_the_previous_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let mut deck = deck();
        deck.set_attention_cache(Some(dir.path().to_owned()));
        update(&mut deck, 0, vec![item("result", AttentionKind::Blocked)]);
        for (key, height) in [(Key::Char('x'), 24), (Key::Other, 3)] {
            deck.open_attention();
            deck.handle_overlay_key_at(&key, height, 100);
            for _ in 0..2 {
                deck.handle_overlay_key_at(&Key::Tab, height, 100);
            }
            assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        }
    }

    #[test]
    fn change_review_handles_an_empty_or_unreadable_checkpoint_and_artifact_targets() {
        let mut deck = deck();
        let workspace = deck.slots[0].workspace_id;
        let temp = tempfile::tempdir().unwrap();
        deck.begin_attention_check(false);
        deck.set_attention_cache(Some(temp.path().to_owned()));
        deck.begin_attention_check(false);
        let bad = temp.path().join(format!("{workspace}.json"));
        std::fs::write(&bad, "not a checkpoint").unwrap();
        deck.begin_attention_check(true);
        assert!(deck.notice.as_deref().unwrap().contains("previous check"));
        std::fs::remove_file(bad).unwrap();
        let mut file = item("artifact:test", AttentionKind::System);
        file.target = Some(AttentionTarget::Result {
            primary: PrimaryResult::Artifact("answer.md".into()),
        });
        update(&mut deck, 0, vec![file.clone()]);
        assert_eq!(
            rows(&deck.slots, "", InboxView::Changes)[0].action,
            "New artifact"
        );
        let mut list = AttentionList::default();
        for _ in 0..3 {
            list.handle(&Key::Tab, &deck.slots);
        }
        assert_eq!(list.view, InboxView::Actions);
        file.session = None;
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![file]
            }
        ));
        let mut unavailable = temp.path().join("missing");
        unavailable.push("cache");
        std::os::unix::fs::symlink("absent-target", temp.path().join("missing")).unwrap();
        deck.set_attention_cache(Some(unavailable));
        deck.begin_attention_check(true);
        assert!(deck.notice.as_deref().unwrap().contains("save"));
    }

    #[test]
    fn changes_survive_reopen_group_sessions_and_dispatch_exact_results() {
        let temp = tempfile::tempdir().unwrap();
        let mut deck = deck();
        deck.set_attention_cache(Some(temp.path().to_owned()));
        let mut file = item("result:one", AttentionKind::System);
        file.target = Some(AttentionTarget::Result {
            primary: PrimaryResult::Artifact("report.md".into()),
        });
        let mut stopped = item("session:blocked", AttentionKind::Blocked);
        stopped.session = file.session;
        update(&mut deck, 0, vec![file.clone(), stopped.clone()]);
        deck.open_attention();
        let open_changes = |deck: &mut WorkspaceDeck| {
            deck.handle_overlay_key_at(&Key::Tab, 24, 100);
            deck.handle_overlay_key_at(&Key::Tab, 24, 100);
        };
        open_changes(&mut deck);
        let changes = rows(&deck.slots, "", InboxView::Changes);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].action, "Check stopped task");
        let mut reopened = deck.clone();
        reopened.slots[0].checked_attention = Checkpoint::default();
        reopened.open_attention();
        open_changes(&mut reopened);
        assert!(rows(&reopened.slots, "", InboxView::Changes).is_empty());
        file.key = "result:two".into();
        update(&mut reopened, 0, vec![file.clone(), stopped]);
        let new = rows(&reopened.slots, "", InboxView::Changes);
        assert_eq!(new.len(), 1);
        assert!(
            matches!(&new[0].intent,OverlayIntent::AttentionVisit{destination: AttentionDestination::Artifact(p),..} if p == "report.md")
        );
        file.target = Some(AttentionTarget::Result {
            primary: PrimaryResult::PullRequest(
                usagi_core::domain::pr_inventory::canonicalize("https://github.com/a/b/pull/1")
                    .unwrap(),
            ),
        });
        update(&mut reopened, 0, vec![file]);
        assert_eq!(
            rows(&reopened.slots, "", InboxView::Updates)[0].open_label,
            "Open PR"
        );
    }
    #[test]
    fn attention_is_live_across_projects_and_never_turns_an_error_into_zero() {
        let mut deck = deck();
        assert_eq!(badge(&deck.slots[0]), " ?");
        let decision = item("question", AttentionKind::Decision);
        let expected = decision.session.unwrap();
        update(
            &mut deck,
            1,
            vec![
                decision.clone(),
                item("ci", AttentionKind::System),
                item("running", AttentionKind::Running),
            ],
        );
        assert_eq!(badge(&deck.slots[1]), " !1");
        update(&mut deck, 0, Vec::new());
        assert_eq!(badge(&deck.slots[0]), "");
        deck.open_attention();
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                path: deck.slots[1].path.clone(),
                workspace: deck.slots[1].workspace_id,
                session: Some(expected),
                destination: AttentionDestination::Decisions
            }
        );
        let before = deck.clone();
        let workspace = deck.slots[1].workspace_id;
        assert!(!deck.apply_attention(workspace, Ok(deck.slots[1].attention.clone().unwrap())));
        assert_eq!(deck.slots[1].attention, before.slots[1].attention);
        assert!(deck.apply_attention(workspace, Err("offline".into())));
        assert_eq!(badge(&deck.slots[1]), " ?");
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(!frame.contains("needs a choice"));
        assert!(frame.contains("Status unknown for 1 project"));
        assert!(frame.contains("No confirmed actions"));
        update(&mut deck, 1, vec![decision]);
        assert_eq!(badge(&deck.slots[1]), " !1");
        assert!(!deck.apply_attention(WorkspaceId::new(), Err("gone".into())));
    }

    #[test]
    fn attention_rejects_wrong_workspace_duplicates_and_oversized_items() {
        let mut deck = deck();
        let workspace = deck.slots[0].workspace_id;
        let entry = item("entry", AttentionKind::Blocked);
        assert!(deck.apply_attention(
            workspace,
            Ok(WorkspaceAttention {
                workspace: WorkspaceId::new(),
                items: vec![entry.clone()]
            })
        ));
        assert!(deck.slots[0].attention.is_none());
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![entry.clone(), entry.clone()]
            }
        ));
        let mut too_long = entry;
        too_long.reason = "x".repeat(1025);
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![too_long]
            }
        ));
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![item("", AttentionKind::Review)]
            }
        ));
        assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Stay);
    }

    #[test]
    fn attention_preserves_selected_identity_when_rows_move_or_disappear() {
        let mut deck = deck();
        let first = item("a", AttentionKind::Decision);
        let second = item("b", AttentionKind::Decision);
        update(&mut deck, 0, vec![first.clone(), second.clone()]);
        update(&mut deck, 1, vec![]);
        deck.open_attention();
        deck.handle_overlay_key(&Key::Down);
        update(&mut deck, 0, vec![second.clone(), first.clone()]);
        assert!(
            matches!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::AttentionVisit { session, .. } if session == second.session)
        );
        update(&mut deck, 0, vec![first.clone(), second.clone()]);
        assert_eq!(deck.handle_overlay_key(&Key::Down), OverlayIntent::Stay);
        update(&mut deck, 0, vec![first.clone()]);
        let unhighlighted = render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n");
        assert!(!unhighlighted.contains("> ["));
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        deck.handle_overlay_key(&Key::Down);
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit { .. }
        ));
        update(&mut deck, 0, vec![second.clone(), first.clone()]);
        deck.handle_overlay_key(&Key::Down);
        update(&mut deck, 0, vec![first]);
        deck.handle_overlay_key(&Key::Up);
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit { .. }
        ));
        for key in [
            Key::PageDown,
            Key::PageUp,
            Key::Paste("e\u{301}z".into()),
            Key::Backspace,
            Key::Backspace,
            Key::Char('z'),
            Key::Backspace,
            Key::Paste("nomatch".into()),
            Key::Other,
        ] {
            deck.handle_overlay_key(&key);
        }
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        deck.set_notice("safe error");
        let frame = render_overlay(&deck, 24, 80, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("No items match this filter"));
        assert!(frame.contains("safe error"));
        assert_eq!(deck.handle_overlay_key(&Key::Quit), OverlayIntent::Cancel);
        deck.open_attention();
        assert_eq!(deck.handle_overlay_key(&Key::Escape), OverlayIntent::Cancel);
    }

    #[test]
    fn attention_root_rows_and_bar_button_have_stable_targets() {
        let mut deck = deck();
        let mut root = item("root", AttentionKind::Decision);
        root.session = None;
        update(&mut deck, 1, vec![root]);
        update(
            &mut deck,
            0,
            vec![
                item("system", AttentionKind::System),
                item("running", AttentionKind::Running),
            ],
        );
        deck.open_attention();
        assert_eq!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                path: deck.slots[1].path.clone(),
                workspace: deck.slots[1].workspace_id,
                session: None,
                destination: AttentionDestination::Decisions
            }
        );
        let bar = project_bar(&deck, 100);
        assert!(bar.line.contains("!1"));
        assert!(
            bar.hits
                .iter()
                .any(|hit| hit.target == ProjectBarTarget::Attention
                    && bar.target_at(hit.columns.start) == Some(&ProjectBarTarget::Attention))
        );
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Updates (2)"));
        assert!(!frame.contains("Waiting"));
        deck.handle_overlay_key(&Key::Right);
        let updates = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(updates.contains("Waiting"));
        assert!(updates.contains("Running"));
        let small = render_overlay(&deck, 5, 12, &vec![String::new(); 5]);
        assert_eq!(small.len(), 5);
    }

    #[test]
    fn bar_notice_counts_fresh_actions_and_keeps_unknown_totals_explicit() {
        let mut deck = deck();
        let assert_notice = |deck: &WorkspaceDeck, label: &str, style: Style| {
            let bar = project_bar(deck, 120);
            assert!(bar.line.ends_with(&style.paint(&format!(" {label} "))));
        };
        let warning = Role::Warning.style().bold();
        assert_notice(&deck, "Checking status…", Style::new().dim());
        let work = vec![
            item("question", AttentionKind::Decision),
            item("review", AttentionKind::Review),
            item("blocked", AttentionKind::Blocked),
            item("ci", AttentionKind::System),
            item("agent", AttentionKind::Running),
        ];
        update(&mut deck, 0, work);
        assert_notice(&deck, "! Action needed (2+)", warning);
        update(&mut deck, 1, vec![item("other", AttentionKind::Decision)]);
        assert_notice(&deck, "! Action needed (3)", warning);

        let workspace = deck.slots[0].workspace_id;
        deck.apply_attention(workspace, Err("offline".into()));
        assert_notice(&deck, "! Action needed (1+)", warning);
        update(&mut deck, 1, vec![]);
        assert_notice(&deck, "Checking status…", Style::new().dim());
        update(
            &mut deck,
            0,
            vec![
                item("ci", AttentionKind::System),
                item("agent", AttentionKind::Running),
            ],
        );
        assert_notice(&deck, "No action needed", Style::new().dim());
    }

    #[test]
    fn right_aligned_notice_separates_actions_and_preserves_click_targets() {
        let mut deck = deck();
        "日本語プロジェクト".clone_into(&mut deck.slots[0].label);
        update(
            &mut deck,
            0,
            vec![item("question", AttentionKind::Decision)],
        );
        update(&mut deck, 1, vec![]);
        for width in 0..160 {
            let bar = project_bar(&deck, width);
            assert!(widgets::display_width(&bar.line) <= width);
            for hit in &bar.hits {
                assert!(hit.columns.end <= width);
                for column in hit.columns.clone() {
                    assert_eq!(bar.target_at(column), Some(&hit.target));
                }
            }
            let Some(notice) = bar
                .hits
                .iter()
                .find(|hit| hit.target == ProjectBarTarget::Attention)
            else {
                continue;
            };
            assert_eq!(notice.columns.end, width);
            if let Some(add) = bar
                .hits
                .iter()
                .find(|hit| hit.target == ProjectBarTarget::Add)
            {
                assert!(notice.columns.start >= add.columns.end + 2);
                for column in add.columns.end..notice.columns.start {
                    assert_eq!(bar.target_at(column), None);
                }
            }
        }
        let bar = project_bar(&deck, 120);
        assert!(
            bar.line
                .contains(&Role::Warning.style().bold().paint(" !1"))
        );
    }

    #[test]
    fn attention_expires_and_pending_navigation_is_consumed_only_at_its_destination() {
        let mut deck = deck();
        assert!(!deck.expire_attention(std::time::Instant::now()));
        update(&mut deck, 0, vec![item("ci", AttentionKind::System)]);
        let later = std::time::Instant::now() + std::time::Duration::from_secs(31);
        assert!(deck.expire_attention(later));
        assert!(!deck.expire_attention(later));
        assert_eq!(badge(&deck.slots[0]), " ?");
        let path = deck.slots[1].path.clone();
        let session = Some(SessionId::new());
        deck.schedule_attention_visit(path.clone(), session, AttentionDestination::Session);
        assert!(deck.take_attention_visit(Path::new("/wrong")).is_none());
        assert_eq!(
            deck.take_attention_visit(&path),
            Some((session, AttentionDestination::Session))
        );
        assert!(deck.take_attention_visit(&path).is_none());
        deck.schedule_attention_visit(path.clone(), session, AttentionDestination::Session);
        deck.close_path(&path);
        assert!(deck.take_attention_visit(&path).is_none());
    }

    #[test]
    fn attention_renders_loading_and_all_action_categories() {
        let mut deck = deck();
        deck.open_attention();
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Status unknown"));
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        update(
            &mut deck,
            0,
            vec![
                item("blocked", AttentionKind::Blocked),
                item("question", AttentionKind::Decision),
            ],
        );
        update(&mut deck, 1, vec![]);
        deck.open_attention();
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Action needed (2)"));
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Decisions,
                ..
            }
        ));
        deck.handle_overlay_key(&Key::Down);
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Session,
                ..
            }
        ));
        let workspace = deck.slots[0].workspace_id;
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: (0..=usagi_core::domain::attention::ATTENTION_ITEMS_MAX)
                    .map(|n| item(&n.to_string(), AttentionKind::Running))
                    .collect()
            }
        ));
    }

    #[test]
    fn inbox_starts_with_actions_and_keeps_progress_in_its_own_view() {
        let mut deck = deck();
        let question = item("question", AttentionKind::Decision);
        let question_session = question.session;
        let mut waiting = item("session:creating", AttentionKind::System);
        waiting.reason = "Session is being created".into();
        update(
            &mut deck,
            0,
            vec![
                question,
                item("review", AttentionKind::Review),
                waiting,
                item("agent", AttentionKind::Running),
            ],
        );
        update(&mut deck, 1, vec![item("failed", AttentionKind::Blocked)]);
        deck.open_attention();
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Answer question"));
        assert!(!frame.contains("Review PR"));
        assert!(frame.contains("Check stopped task"));
        assert!(frame.contains("Enter: Open questions"));
        assert!(!frame.contains("Session is being created"));
        assert!(!frame.contains("Running"));
        assert!(
            matches!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::AttentionVisit { session, destination: AttentionDestination::Decisions, .. } if session == question_session)
        );

        deck.handle_overlay_key(&Key::Right);
        let frame = render_overlay(&deck, 24, 120, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Session is being created"));
        assert!(frame.contains("No action needed here"));
        assert!(!frame.contains("Answer question"));
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Session,
                ..
            }
        ));
        deck.handle_overlay_key(&Key::Tab);
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Decisions,
                ..
            }
        ));

        deck.handle_overlay_key(&Key::Paste("Session is being created".into()));
        assert_eq!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::Stay);
        deck.handle_overlay_key(&Key::Left);
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Session,
                ..
            }
        ));
        deck.close_overlay();
        deck.open_attention();
        assert!(matches!(
            deck.handle_overlay_key(&Key::Enter),
            OverlayIntent::AttentionVisit {
                destination: AttentionDestination::Decisions,
                ..
            }
        ));
    }

    #[test]
    fn switching_views_pins_selection_across_reordered_or_removed_items() {
        for key in [Key::Right, Key::Tab] {
            let mut deck = deck();
            let first = item("first", AttentionKind::System);
            let second = item("second", AttentionKind::System);
            update(&mut deck, 0, vec![first.clone(), second.clone()]);
            update(&mut deck, 1, vec![]);
            deck.open_attention();
            deck.handle_overlay_key_at(&key, 24, 120);
            update(&mut deck, 0, vec![second.clone(), first.clone()]);
            assert!(
                matches!(deck.handle_overlay_key_at(&Key::Enter, 24, 120), OverlayIntent::AttentionVisit { session, .. } if session == first.session)
            );
            update(&mut deck, 0, vec![second]);
            deck.handle_overlay_key_at(&Key::Other, 24, 120);
            assert_eq!(
                deck.handle_overlay_key_at(&Key::Enter, 24, 120),
                OverlayIntent::Stay
            );
        }
    }

    #[test]
    fn editing_a_filter_pins_selection_across_reordered_or_removed_items() {
        for key in [Key::Char('b'), Key::Paste("build".into()), Key::Backspace] {
            let mut deck = deck();
            let first = item("first", AttentionKind::Decision);
            let second = item("second", AttentionKind::Decision);
            update(&mut deck, 0, vec![first.clone(), second.clone()]);
            update(&mut deck, 1, vec![]);
            deck.open_attention();
            if key == Key::Backspace {
                deck.handle_overlay_key_at(&Key::Paste("buildx".into()), 24, 120);
            }
            deck.handle_overlay_key_at(&key, 24, 120);
            update(&mut deck, 0, vec![second.clone(), first.clone()]);
            assert!(
                matches!(deck.handle_overlay_key_at(&Key::Enter, 24, 120), OverlayIntent::AttentionVisit { session, .. } if session == first.session)
            );
            update(&mut deck, 0, vec![second]);
            assert_eq!(
                deck.handle_overlay_key_at(&Key::Enter, 24, 120),
                OverlayIntent::Stay
            );
        }
    }

    #[test]
    fn first_observed_items_pin_selection_in_an_empty_or_filtered_inbox() {
        for filter in ["", "build"] {
            let mut deck = deck();
            deck.open_attention();
            deck.handle_overlay_key_at(&Key::Paste(filter.into()), 24, 120);
            let first = item("first", AttentionKind::Decision);
            let second = item("second", AttentionKind::Decision);
            update(&mut deck, 0, vec![first.clone(), second.clone()]);
            update(&mut deck, 0, vec![second.clone(), first.clone()]);
            assert!(
                matches!(deck.handle_overlay_key_at(&Key::Enter, 24, 120), OverlayIntent::AttentionVisit { session, .. } if session == first.session)
            );
            update(&mut deck, 0, vec![second]);
            deck.handle_overlay_key_at(&Key::Other, 24, 120);
            assert_eq!(
                deck.handle_overlay_key_at(&Key::Enter, 24, 120),
                OverlayIntent::Stay
            );
        }
    }

    #[test]
    fn progress_and_unknown_observations_never_claim_a_person_must_act() {
        let mut deck = deck();
        assert_eq!(
            deck.handle_overlay_key_at(&Key::Enter, 24, 80),
            OverlayIntent::Stay
        );
        update(&mut deck, 0, vec![item("agent", AttentionKind::Running)]);
        update(&mut deck, 1, vec![item("ci", AttentionKind::System)]);
        deck.open_attention();
        assert_eq!(
            deck.handle_overlay_key_at(&Key::Enter, 24, 80),
            OverlayIntent::Stay
        );
        assert!(
            render_overlay(&deck, 24, 80, &vec![String::new(); 24])
                .join("\n")
                .contains("No action needed. Ongoing work is in Updates.")
        );
        assert!(!project_bar(&deck, 100).line.contains("\u{1b}[1;33m"));
        deck.handle_overlay_key(&Key::Right);
        let workspace = deck.slots[0].workspace_id;
        deck.apply_attention(workspace, Err("unavailable".into()));
        assert!(!project_bar(&deck, 100).line.contains("! Action needed"));
        let frame = render_overlay(&deck, 24, 100, &vec![String::new(); 24]).join("\n");
        assert!(frame.contains("Status unknown for 1 project"));
        assert!(!frame.contains("Running"));
        deck.handle_overlay_key(&Key::Left);
        assert!(
            render_overlay(&deck, 24, 100, &vec![String::new(); 24])
                .join("\n")
                .contains("No confirmed actions")
        );
    }

    #[test]
    fn observation_rounds_do_not_starve_projects_beyond_sixteen() {
        let mut deck = deck();
        let template = deck.slots[0].clone();
        for _ in 0..20 {
            let mut slot = template.clone();
            slot.workspace_id = WorkspaceId::new();
            deck.slots.push(slot);
        }
        let first = deck.attention_workspaces();
        let second = deck.attention_workspaces();
        assert_eq!(first.len(), 16);
        assert_eq!(second.len(), 16);
        let all = first.into_iter().chain(second).collect::<HashSet<_>>();
        assert_eq!(all.len(), 22);
        deck.slots.clear();
        assert_eq!(
            deck.attention_workspaces(),
            [] as [usagi_core::domain::id::WorkspaceId; 0]
        );
    }
    #[test]
    fn inbox_preserves_exact_question_targets_and_rejects_invalid_metadata() {
        use usagi_core::domain::{
            id::UserDecisionId,
            pr_inventory::{PrIdentity, canonicalize},
        };
        let mut deck = deck();
        let first = UserDecisionId::new();
        let second = UserDecisionId::new();
        let pr = canonicalize("https://github.com/example/repo/pull/2").unwrap();
        let mut question = item("decision:a", AttentionKind::Decision);
        question.target = Some(AttentionTarget::Decision { decision_id: first });
        let mut other = question.clone();
        other.key = "decision:b".into();
        other.target = Some(AttentionTarget::Decision {
            decision_id: second,
        });
        let mut review = item("pr:two", AttentionKind::Review);
        review.target = Some(AttentionTarget::PullRequest {
            identity: pr.clone(),
        });
        update(&mut deck, 0, vec![question.clone(), other, review.clone()]);
        update(&mut deck, 1, vec![]);
        deck.open_attention();
        for destination in [
            AttentionDestination::Decision(first),
            AttentionDestination::Decision(second),
        ] {
            assert!(
                matches!(deck.handle_overlay_key(&Key::Enter), OverlayIntent::AttentionVisit { destination: actual, .. } if actual == destination)
            );
            deck.handle_overlay_key(&Key::Down);
        }
        assert_eq!(deck.slots[0].attention.as_ref().unwrap().items.len(), 2);
        let workspace = deck.slots[0].workspace_id;
        question.kind = AttentionKind::Review;
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![question]
            }
        ));
        review.status_unknown = true;
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![review.clone()]
            }
        ));
        review.status_unknown = false;
        assert!(
            serde_json::from_value::<PrIdentity>(serde_json::json!("https://example.com/not-a-pr"))
                .is_err()
        );
        review.session = None;
        assert!(!valid_snapshot(
            workspace,
            &WorkspaceAttention {
                workspace,
                items: vec![review]
            }
        ));
    }

    #[test]
    fn fragment_search_omits_gapped_matches() {
        let mut deck = deck();
        let mut question = item("question", AttentionKind::Decision);
        question.label = "notice-ui".into();
        let mut failed = item("session:failed", AttentionKind::Blocked);
        failed.label = "fix-ci".into();
        failed.reason = "Agent failed".into();
        let mut stopped = item("stopped", AttentionKind::Blocked);
        stopped.label = "import-data".into();
        stopped.reason = "Agent stopped".into();
        update(&mut deck, 0, vec![question, failed, stopped]);
        update(&mut deck, 1, vec![]);
        let matches = rows(&deck.slots, "ci", InboxView::Actions);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].reason, "Agent failed");
    }

    #[test]
    fn github_items_never_enter_inbox_counts_rows_or_unknown_status() {
        use usagi_core::domain::pr_inventory::canonicalize;
        let mut deck = deck();
        let mut pr_items = vec![
            item("legacy-review", AttentionKind::Review),
            item("pr:failed", AttentionKind::Blocked),
            item("pr:pending", AttentionKind::System),
        ];
        for (index, kind) in [AttentionKind::Blocked, AttentionKind::System]
            .into_iter()
            .enumerate()
        {
            let mut entry = item(&format!("external-{index}"), kind);
            entry.target = Some(AttentionTarget::PullRequest {
                identity: canonicalize("https://github.com/example/repo/pull/2").unwrap(),
            });
            entry.status_unknown = kind == AttentionKind::System;
            pr_items.push(entry);
        }
        update(&mut deck, 0, pr_items.clone());
        update(&mut deck, 1, vec![]);
        assert_eq!(badge(&deck.slots[0]), "");
        assert_eq!(indicator(&deck.slots).0, "No action needed");
        for view in [InboxView::Actions, InboxView::Updates] {
            assert!(rows(&deck.slots, "", view).is_empty());
        }

        pr_items.extend([
            item("question", AttentionKind::Decision),
            item("session:failed", AttentionKind::Blocked),
            item("session:running", AttentionKind::Running),
        ]);
        update(&mut deck, 0, pr_items);
        assert_eq!(badge(&deck.slots[0]), " !2");
        assert_eq!(indicator(&deck.slots).0, "! Action needed (2)");
        let actions = rows(&deck.slots, "", InboxView::Actions);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].action, "Answer question");
        assert_eq!(actions[1].action, "Check stopped task");
        let updates = rows(&deck.slots, "", InboxView::Updates);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].action, "Running");
    }
}
