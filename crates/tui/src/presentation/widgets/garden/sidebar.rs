//! Project/session list beside the meadow. It shares the garden's safe state
//! and stable click targets; scrolling never changes the meadow viewport.

use std::ops::Deref;

use chrono::NaiveTime;
use usagi_core::domain::{id::WorkspaceId, session_lifecycle::SessionLifecycle};

use super::world::pixels;
use super::{GardenFrame, GardenHitbox, GardenSession, agent_status};
use crate::presentation::theme::{GardenTone, Role, Style};
use crate::presentation::widgets::{clip_to_width, pad_to_width};

const MIN_PANEL_WIDTH: usize = 34;
const MAX_PANEL_WIDTH: usize = 48;
const CONTENT_TOP: usize = 2;

/// Optional display facts; absent facts are never inferred from a display name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionDetails {
    pub project: Option<(WorkspaceId, String)>,
    pub name: String,
    pub branch: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ViewOptions {
    pub tick: u64,
    pub reduced_motion: bool,
    pub scroll: usize,
    /// Garden-relative terminal cell; hit testing is repeated against each drawn frame.
    pub pointer: Option<(u16, u16)>,
}

/// Geometry and bounded scroll position of the list actually drawn this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidebarViewport {
    pub column: usize,
    pub width: usize,
    pub footer_row: usize,
    pub scroll: usize,
    pub max_scroll: usize,
    pub page_size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GardenView {
    pub frame: GardenFrame,
    pub sidebar: Option<SidebarViewport>,
}

impl Deref for GardenView {
    type Target = GardenFrame;

    fn deref(&self) -> &Self::Target {
        &self.frame
    }
}

/// Keep at least the compact garden's minimum width next to the list.
#[must_use]
pub fn scene_width(width: usize) -> usize {
    if width < super::MIN_WIDTH + MIN_PANEL_WIDTH + 1 {
        return width;
    }
    // Divide the usable columns only. A one-column resize can now give the
    // list at most one extra column, never taking space back from the meadow.
    let usable = width - 1 - 2 * super::SIDE_PADDING;
    let panel = (usable.saturating_mul(3) / 10).clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
    width - panel - 1
}

/// Compose both surfaces and their hitboxes in a single coordinate space.
#[must_use]
pub fn render(
    height: usize,
    width: usize,
    scope: &str,
    sessions: &[GardenSession],
    options: ViewOptions,
) -> Option<GardenView> {
    render_at(height, width, scope, sessions, options, NaiveTime::MIN)
}

/// The local clock controls the landscape only. Animation and hit testing
/// share the tick from the material that was actually drawn.
#[must_use]
pub fn render_at(
    height: usize,
    width: usize,
    scope: &str,
    sessions: &[GardenSession],
    options: ViewOptions,
    local_time: NaiveTime,
) -> Option<GardenView> {
    let left_width = scene_width(width);
    let mut frame = if left_width == width {
        super::render(
            height,
            left_width,
            scope,
            sessions,
            options.tick,
            options.reduced_motion,
        )?
    } else if let Some(size) = pixels::size(height, left_width, sessions) {
        pixels::render(height, left_width, sessions, options, local_time, size)
    } else {
        super::render_without_session_homes(
            height,
            left_width,
            scope,
            sessions,
            options.tick,
            options.reduced_motion,
        )?
    };
    if left_width == width {
        return Some(GardenView {
            frame,
            sidebar: None,
        });
    }
    let hovered = options.pointer.and_then(|(column, row)| {
        frame
            .hitboxes
            .iter()
            .find(|hitbox| {
                hitbox.agent.is_some() && hitbox.contains(usize::from(column), usize::from(row))
            })
            .copied()
    });
    let column = left_width + 1;
    let panel_width = width - column;
    let content = content_rows(sessions, scope, panel_width);
    let page_size = height - CONTENT_TOP - 1;
    let max_scroll = content.len().saturating_sub(page_size);
    let scroll = options.scroll.min(max_scroll);
    let viewport = SidebarViewport {
        column,
        width: panel_width,
        footer_row: height - 1,
        scroll,
        max_scroll,
        page_size,
    };
    let divider = Style::new().dim().paint("│");
    // One header spans both panes. The list starts beneath it.
    frame.rows[0] = super::header_line(width, scope, sessions);
    let heading = hovered
        .and_then(|rabbit| offscreen_heading(rabbit, &content, sessions, viewport))
        .unwrap_or_else(|| " Sessions".into());
    frame.rows[1] = format!(
        "{}{divider}{}",
        frame.rows[1],
        pad_to_width(&Style::new().bold().paint(&heading), panel_width),
    );
    for row in CONTENT_TOP..height - 1 {
        let item = content.get(scroll + row - CONTENT_TOP);
        let text = hovered_row_text(item, hovered);
        frame.rows[row] = format!(
            "{}{divider}{}",
            frame.rows[row],
            pad_to_width(&text, panel_width),
        );
        if let Some(target) = item.and_then(|item| item.target) {
            frame.hitboxes.push(GardenHitbox {
                column,
                row,
                width: panel_width,
                height: 1,
                ..target
            });
        }
    }
    let half = panel_width / 2;
    let previous = if scroll > 0 { " ↑ Previous" } else { "" };
    let next = if scroll < max_scroll { "↓ Next " } else { "" };
    frame.rows[height - 1] = format!(
        "{}{divider}{}{}",
        pad_to_width(
            &Style::new()
                .dim()
                .paint(" Garden Action Center · hover/click · ↑/↓ list · Esc wake"),
            left_width
        ),
        Role::Accent.style().paint(&pad_to_width(previous, half)),
        Role::Accent
            .style()
            .paint(&pad_to_width(next, panel_width - half)),
    );
    Some(GardenView {
        frame,
        sidebar: Some(viewport),
    })
}

/// Canonicalize the meadow clock against the same responsive scene that
/// [`render`] draws. A visible sidebar removes the duplicate session homes and
/// gives their rows back to roaming rabbits.
#[must_use]
pub fn canonical_tick(
    height: usize,
    width: usize,
    sessions: &[GardenSession],
    tick: u64,
    reduced_motion: bool,
) -> Option<u64> {
    let left_width = scene_width(width);
    if left_width == width {
        super::canonical_tick(height, left_width, sessions, tick, reduced_motion)
    } else if pixels::size(height, left_width, sessions).is_some() {
        Some(pixels::canonical_tick(tick, reduced_motion))
    } else {
        super::canonical_tick_without_session_homes(
            height,
            left_width,
            sessions,
            tick,
            reduced_motion,
        )
    }
}

struct ListRow {
    emphasize_on_hover: bool,
    text: String,
    target: Option<GardenHitbox>,
}

/// Identify a rabbit outside the visible page without moving the user's scroll
/// position. Keep the runtime suffix even when the name is long or wide.
fn offscreen_heading(
    rabbit: GardenHitbox,
    content: &[ListRow],
    sessions: &[GardenSession],
    viewport: SidebarViewport,
) -> Option<String> {
    let id = rabbit.agent?;
    let row = content.iter().position(|item| {
        item.target.is_some_and(|target| {
            target.session_id == rabbit.session_id && target.agent == Some(id)
        })
    })?;
    if (viewport.scroll..viewport.scroll + viewport.page_size).contains(&row) {
        return None;
    }
    let direction = if row < viewport.scroll { '↑' } else { '↓' };
    let session = sessions.iter().find(|s| s.id == rabbit.session_id)?;
    let name = clip_to_width(session_name(session), viewport.width - 14);
    Some(format!(" {direction} {name} · {}", &id.as_str()[..8]))
}

fn hovered_row_text(
    item: Option<&ListRow>,
    hovered: Option<GardenHitbox>,
) -> std::borrow::Cow<'_, str> {
    let text = item.map_or("", |item| item.text.as_str());
    let highlighted = item
        .filter(|item| item.emphasize_on_hover)
        .and_then(|item| item.target)
        .zip(hovered)
        .filter(|(target, hovered)| {
            target.session_id == hovered.session_id
                && (target.agent.is_none() || target.agent == hovered.agent)
        })
        // Inner foreground resets must retain the hover underline without
        // losing the status colours. The outer paint closes it at row end.
        .map(|_| {
            Style::new()
                .underline()
                .paint(&text.replace("\u{1b}[0m", "\u{1b}[0;4m"))
        });
    highlighted.map_or_else(|| std::borrow::Cow::Borrowed(text), std::borrow::Cow::Owned)
}

fn content_rows(sessions: &[GardenSession], scope: &str, width: usize) -> Vec<ListRow> {
    let mut rows = Vec::new();
    // Group by exact workspace identity, retaining deck order even when project
    // labels collide. A standalone renderer uses its injected scope.
    let mut groups: Vec<Vec<&GardenSession>> = Vec::new();
    for session in sessions {
        let identity = session.sidebar.project.as_ref().map(|(id, _)| *id);
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group[0].sidebar.project.as_ref().map(|(id, _)| *id) == identity)
        {
            group.push(session);
        } else {
            groups.push(vec![session]);
        }
    }
    for group in groups {
        if !rows.is_empty() {
            rows.push(ListRow {
                emphasize_on_hover: false,
                text: String::new(),
                target: None,
            });
        }
        let project = group[0]
            .sidebar
            .project
            .as_ref()
            .map_or(scope, |(_, name)| name);
        let count = format!("  {}", group.len());
        rows.push(ListRow {
            emphasize_on_hover: false,
            text: format!(
                " {} {}{}",
                GardenTone::Grass.style().paint("▱"),
                GardenTone::Grass.style().paint(&pad_to_width(
                    project,
                    width.saturating_sub(4 + count.len())
                )),
                Style::new().dim().paint(&count),
            ),
            target: None,
        });
        for session in group {
            session_rows(&mut rows, session);
        }
    }
    if sessions.is_empty() {
        rows.push(ListRow {
            emphasize_on_hover: false,
            text: Style::new().dim().paint(" No sessions"),
            target: None,
        });
    }
    rows
}

fn session_name(session: &GardenSession) -> &str {
    if session.sidebar.name.is_empty() {
        &session.label
    } else {
        &session.sidebar.name
    }
}

fn session_rows(rows: &mut Vec<ListRow>, session: &GardenSession) {
    let target = GardenHitbox {
        session_id: session.id,
        agent: None,
        column: 0,
        row: 0,
        width: 0,
        height: 0,
    };
    let agents = agent_status::ordered(&session.agents);
    let name = session_name(session);
    let (style, glyph) = if super::needs_attention(session) {
        (Role::Warning.style(), "◆")
    } else if let Some(agent) = agents.first() {
        let (style, glyph, _, _) = super::dense_agent_appearance(session, *agent);
        (style, glyph)
    } else {
        let (style, _) = super::session_summary(session);
        (style, "○")
    };
    rows.push(ListRow {
        emphasize_on_hover: true,
        text: format!(
            "  {} {}",
            style.paint(glyph),
            Style::new().bold().paint(name)
        ),
        target: Some(target),
    });
    if !session.sidebar.branch.is_empty() {
        let branch = usagi_core::domain::presentation_text::sanitize_presentation_line(
            &session.sidebar.branch,
        );
        rows.push(ListRow {
            emphasize_on_hover: false,
            text: format!("    {}", Style::new().dim().paint(&branch)),
            target: Some(target),
        });
    }
    let summary = session_row_summary(session, agents.len());
    rows.push(ListRow {
        emphasize_on_hover: false,
        text: format!("    {}", Style::new().dim().paint(&summary)),
        target: Some(target),
    });
    for agent in agents {
        let (style, glyph, status, _) = super::dense_agent_appearance(session, agent);
        let runtime = agent.runtime_id.to_string();
        rows.push(ListRow {
            emphasize_on_hover: true,
            text: format!(
                "    {} {} {}  {}",
                super::garden_rabbit_style(super::stable_hash(&runtime)).paint("■"),
                style.paint(glyph),
                style.paint(&pad_to_width(status, 11)),
                Style::new().dim().paint(&runtime[..8]),
            ),
            target: Some(GardenHitbox {
                agent: Some(agent.runtime_id),
                ..target
            }),
        });
    }
    rows.push(ListRow {
        emphasize_on_hover: false,
        text: String::new(),
        target: None,
    });
}

fn session_row_summary(session: &GardenSession, agent_count: usize) -> String {
    if !session.agents_observed {
        return super::inactive_status(session).to_owned();
    }
    if session.pending_decisions > 0 {
        let noun = if session.pending_decisions == 1 {
            "decision"
        } else {
            "decisions"
        };
        return format!("action · {} {noun}", session.pending_decisions);
    }
    if session.lifecycle == SessionLifecycle::Failed {
        return session.failure_summary.as_ref().map_or_else(
            || "failed".to_owned(),
            |reason| format!("failed · {reason}"),
        );
    }
    if session.pr_merged {
        return "PR merged!".to_owned();
    }
    if agent_count == 0 {
        return super::session_summary(session).1;
    }
    let noun = if agent_count == 1 { "agent" } else { "agents" };
    format!("{agent_count} {noun}")
}

#[cfg(test)]
mod tests;
