//! Workspace post-restart restore plan modal.
//!
//! Pure presentation layer for [`Overlay::RestorePlan`]: renders the
//! daemon-projected interrupted Agents and generic terminals, checkboxes,
//! screen-checkpoint availability badges, per-item execution status, and safe
//! feedback. Never triggers resumes or mutates daemon state.

use crate::presentation::theme::{Role, Style};
use crate::presentation::widgets::{self, modal};

const INNER_WIDTH: usize = 66;
const BODY_HEIGHT: usize = 16;

/// Visual execution state of one restore checklist row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestoreRowStatus {
    Pending,
    InFlight,
    Succeeded,
    Failed(String),
}

/// Pure display projection of one item in the workspace restore checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlanRow {
    pub kind_badge: &'static str,
    pub scope_label: String,
    pub label: String,
    pub has_checkpoint: bool,
    pub resumable: bool,
    pub selected: bool,
    pub reason: Option<String>,
    pub status: RestoreRowStatus,
}

/// Pure display projection of the workspace restore plan modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlanModal {
    pub loading: bool,
    pub error: Option<String>,
    pub rows: Vec<RestorePlanRow>,
    pub cursor: usize,
    pub feedback: Option<String>,
}

fn body(state: &RestorePlanModal, body_height: usize) -> Vec<String> {
    let mut lines = vec![format!(
        "{}{}{}",
        modal::footer("Space: toggle  ·  a: all  ·  "),
        Role::Feature.style().bold().paint("Enter: restore"),
        modal::footer("  ·  r: refresh  ·  Esc: close"),
    )];
    let feedback_row = state.feedback.as_ref().map(|message| {
        Role::Warning.style().paint(&format!(
            "  {}",
            widgets::clip_to_width(message, INNER_WIDTH.saturating_sub(2))
        ))
    });
    if state.loading {
        lines.push(modal::empty_notice("Loading workspace restore plan…"));
    } else if let Some(error) = &state.error {
        lines.push(Role::Danger.style().paint(&format!(
            "  {}",
            widgets::clip_to_width(error, INNER_WIDTH.saturating_sub(2))
        )));
    } else if state.rows.is_empty() {
        lines.push(modal::empty_notice(
            "No interrupted Agents or Terminals to restore.",
        ));
    } else {
        let rows = state
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let marker = modal::selection_marker(index == state.cursor);
                let check = match &row.status {
                    RestoreRowStatus::InFlight => Role::Feature.style().bold().paint("[…]"),
                    RestoreRowStatus::Succeeded => Role::Success.style().bold().paint("[✓]"),
                    RestoreRowStatus::Failed(_) if row.selected => {
                        Role::Danger.style().bold().paint("[✗]")
                    }
                    RestoreRowStatus::Failed(_) => Role::Danger.style().paint("[ ]"),
                    RestoreRowStatus::Pending if !row.resumable => "[-]".to_owned(),
                    RestoreRowStatus::Pending if row.selected => {
                        Role::Feature.style().bold().paint("[x]")
                    }
                    RestoreRowStatus::Pending => "[ ]".to_owned(),
                };
                let screen_tag = if row.has_checkpoint { " [screen]" } else { "" };
                let raw_text = format!(
                    "{} · {} · {}{}",
                    row.kind_badge, row.scope_label, row.label, screen_tag
                );
                let clipped = widgets::clip_to_width(&raw_text, INNER_WIDTH.saturating_sub(10));
                let styled = if matches!(row.status, RestoreRowStatus::Failed(_)) {
                    Role::Danger.style().paint(&clipped)
                } else if !row.resumable {
                    Style::new().dim().paint(&clipped)
                } else {
                    clipped
                };
                modal::content_line(&format!("{marker} {check} {styled}"), INNER_WIDTH)
            })
            .collect::<Vec<_>>();
        let focused = &state.rows[state.cursor.min(state.rows.len() - 1)];
        let detail = match &focused.status {
            RestoreRowStatus::Failed(message) => Some(Role::Danger.style().paint(&format!(
                "  {}",
                widgets::clip_to_width(message, INNER_WIDTH.saturating_sub(2))
            ))),
            _ => focused.reason.as_ref().map(|reason| {
                Style::new().dim().paint(&format!(
                    "  {}",
                    widgets::clip_to_width(reason, INNER_WIDTH.saturating_sub(2))
                ))
            }),
        };
        let tail_rows = usize::from(detail.is_some()) + if feedback_row.is_some() { 2 } else { 0 };
        let list_capacity = body_height.saturating_sub(1 + tail_rows).clamp(1, 11);
        lines.extend(modal::bounded_list_rows(&rows, state.cursor, list_capacity));
        if let Some(detail) = detail {
            lines.push(detail);
        }
    }
    if let Some(feedback) = feedback_row {
        if lines.len() + 2 <= body_height {
            lines.push(String::new());
        }
        lines.push(feedback);
    }
    lines
}

#[must_use]
pub fn render_over(
    height: usize,
    width: usize,
    base: &[String],
    state: &RestorePlanModal,
) -> Vec<String> {
    let reserved = modal::reserved_body_height(height, width, BODY_HEIGHT);
    modal::render_body_over(
        height,
        width,
        base,
        "Restore workspace surfaces",
        INNER_WIDTH,
        BODY_HEIGHT,
        body(state, reserved),
    )
}

#[cfg(test)]
mod tests {
    use super::{RestorePlanModal, RestorePlanRow, RestoreRowStatus, render_over};
    use crate::presentation::widgets::strip_ansi;

    // Single matrix verifies loading, error, empty, row badges, detail lines, and scroll clipping on one base frame.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn renders_loading_error_empty_and_all_row_statuses() {
        let base = vec![String::new(); 24];

        let loading = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: true,
                    error: None,
                    rows: Vec::new(),
                    cursor: 0,
                    feedback: None,
                },
            )
            .join("\n"),
        );
        assert!(loading.contains("Restore workspace surfaces"));
        assert!(loading.contains("Loading workspace restore plan"));

        let error = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: false,
                    error: Some("daemon offline".to_owned()),
                    rows: Vec::new(),
                    cursor: 0,
                    feedback: None,
                },
            )
            .join("\n"),
        );
        assert!(error.contains("daemon offline"));

        let empty = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows: Vec::new(),
                    cursor: 0,
                    feedback: Some("nothing pending".to_owned()),
                },
            )
            .join("\n"),
        );
        assert!(empty.contains("No interrupted Agents or Terminals"));
        assert!(empty.contains("nothing pending"));

        let rows = vec![
            RestorePlanRow {
                kind_badge: "Agent",
                scope_label: "feature-a".to_owned(),
                label: "claude".to_owned(),
                has_checkpoint: true,
                resumable: true,
                selected: true,
                reason: Some("interrupted; ready to resume".to_owned()),
                status: RestoreRowStatus::Pending,
            },
            RestorePlanRow {
                kind_badge: "Term",
                scope_label: "root".to_owned(),
                label: "login-shell".to_owned(),
                has_checkpoint: false,
                resumable: true,
                selected: false,
                reason: None,
                status: RestoreRowStatus::Pending,
            },
            RestorePlanRow {
                kind_badge: "Agent",
                scope_label: "feature-b".to_owned(),
                label: "codex".to_owned(),
                has_checkpoint: false,
                resumable: false,
                selected: false,
                reason: Some("missing provider id".to_owned()),
                status: RestoreRowStatus::Pending,
            },
            RestorePlanRow {
                kind_badge: "Agent",
                scope_label: "feature-c".to_owned(),
                label: "claude".to_owned(),
                has_checkpoint: true,
                resumable: true,
                selected: true,
                reason: None,
                status: RestoreRowStatus::InFlight,
            },
            RestorePlanRow {
                kind_badge: "Term",
                scope_label: "feature-d".to_owned(),
                label: "login-shell".to_owned(),
                has_checkpoint: true,
                resumable: true,
                selected: false,
                reason: None,
                status: RestoreRowStatus::Succeeded,
            },
            RestorePlanRow {
                kind_badge: "Agent",
                scope_label: "feature-e".to_owned(),
                label: "agy".to_owned(),
                has_checkpoint: false,
                resumable: true,
                selected: true,
                reason: None,
                status: RestoreRowStatus::Failed("scope unavailable".to_owned()),
            },
            RestorePlanRow {
                kind_badge: "Term",
                scope_label: "feature-f".to_owned(),
                label: "login-shell".to_owned(),
                has_checkpoint: false,
                resumable: true,
                selected: false,
                reason: None,
                status: RestoreRowStatus::Failed("retry deselected".to_owned()),
            },
        ];

        let populated = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows: rows.clone(),
                    cursor: 0,
                    feedback: None,
                },
            )
            .join("\n"),
        );
        assert!(populated.contains("[screen]"));
        assert!(populated.contains("[x]"));
        assert!(populated.contains("[ ]"));
        assert!(populated.contains("[-]"));
        assert!(populated.contains("[…]"));
        assert!(populated.contains("[✓]"));
        assert!(populated.contains("[✗]"));
        assert!(populated.contains("interrupted; ready to resume"));

        let no_detail = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows: rows.clone(),
                    cursor: 1,
                    feedback: None,
                },
            )
            .join("\n"),
        );
        assert!(no_detail.contains("login-shell"));

        let failed_focus = strip_ansi(
            &render_over(
                24,
                84,
                &base,
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows,
                    cursor: 5,
                    feedback: Some("1 failed".to_owned()),
                },
            )
            .join("\n"),
        );
        assert!(failed_focus.contains("scope unavailable"));
        assert!(failed_focus.contains("1 failed"));

        let short_restore = strip_ansi(
            &render_over(
                12,
                96,
                &vec![" ".repeat(96); 12],
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows: Vec::new(),
                    cursor: 0,
                    feedback: None,
                },
            )
            .join("\n"),
        );
        assert!(short_restore.contains("Enter: restore"));

        let tight_feedback = strip_ansi(
            &render_over(
                9,
                96,
                &vec![" ".repeat(96); 9],
                &RestorePlanModal {
                    loading: false,
                    error: None,
                    rows: Vec::new(),
                    cursor: 0,
                    feedback: Some("1 failed".to_owned()),
                },
            )
            .join("\n"),
        );
        assert!(tight_feedback.contains("1 failed"));
    }
}
