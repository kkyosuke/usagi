use super::*;
use crate::presentation::widgets::strip_ansi;
use usagi_core::domain::id::{AgentRuntimeId, SessionId};
use usagi_core::domain::session_lifecycle::{AgentPhase, SessionLifecycle};

fn session(index: usize) -> GardenSession {
    GardenSession {
        sidebar: SessionDetails {
            project: Some((
                WorkspaceId::parse("00000000-0000-4000-8000-000000000001").unwrap(),
                "acme-web".into(),
            )),
            name: format!("session-{index}"),
            branch: format!("feature/session-{index}"),
        },
        id: SessionId::parse(&format!("{index:08x}-0000-4000-8000-000000000001")).unwrap(),
        label: format!("acme-web / session-{index}"),
        lifecycle: SessionLifecycle::Available,
        failure_summary: None,
        agents_observed: true,
        agents: vec![super::super::GardenAgent {
            runtime_id: AgentRuntimeId::parse(&format!("{index:08x}-0000-4000-8000-000000000002"))
                .unwrap(),
            phase: AgentPhase::Running,
        }],
        agent_status: None,
        pending_decisions: 0,
        pr_merged: false,
    }
}

fn plain(view: &GardenView) -> String {
    view.rows
        .iter()
        .map(|row| strip_ansi(row))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn grouped_list_keeps_project_identity_and_exact_session_agent_targets() {
    let mut sessions = vec![session(0), session(1), session(2)];
    sessions[2].sidebar.project.as_mut().unwrap().0 = WorkspaceId::new();
    let view = render(32, 160, "2 projects", &sessions, ViewOptions::default()).unwrap();
    let sidebar = view.sidebar.unwrap();
    let text = plain(&view);
    assert_eq!(
        text.matches("▱ acme-web").count(),
        2,
        "same labels do not merge different projects"
    );
    assert!(text.contains("feature/session-1"), "{text}");
    assert!(text.contains("  ● session-1"), "{text}");
    assert!(!text.contains('›'), "{text}");
    assert!(!text.contains('╰'), "{text}");
    assert!(!text.contains("││"), "{text}");
    assert!(text.contains("running      00000001"), "{text}");
    assert!(
        !text.contains("acme-web / session-0"),
        "the meadow must not repeat session labels already shown in the sidebar: {text}"
    );
    assert!(
        view.hitboxes
            .iter()
            .filter(|hitbox| hitbox.column < sidebar.column)
            .all(|hitbox| hitbox.agent.is_some()),
        "the meadow must not retain duplicate session-home targets"
    );
    for session in &sessions {
        let targets = view
            .hitboxes
            .iter()
            .filter(|hitbox| hitbox.column == sidebar.column && hitbox.session_id == session.id)
            .collect::<Vec<_>>();
        assert!(targets.iter().any(|target| target.agent.is_none()));
        let agent = targets
            .iter()
            .find(|target| target.agent == Some(session.agents[0].runtime_id))
            .unwrap();
        assert!(strip_ansi(&view.rows[agent.row]).contains("running"));
        assert!(agent.contains(sidebar.column + sidebar.width - 1, agent.row));
    }
}

#[test]
fn scrolling_reaches_every_target_without_moving_any_rabbit() {
    let sessions = (0..20).map(session).collect::<Vec<_>>();
    let first = render(24, 120, "repo", &sessions, ViewOptions::default()).unwrap();
    let viewport = first.sidebar.unwrap();
    let mut visited = std::collections::BTreeSet::new();
    let rabbits = first
        .hitboxes
        .iter()
        .filter(|h| h.column < viewport.column)
        .copied()
        .collect::<Vec<_>>();
    for scroll in 0..=viewport.max_scroll {
        let frame = render(
            24,
            120,
            "repo",
            &sessions,
            ViewOptions {
                scroll,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            frame
                .hitboxes
                .iter()
                .filter(|h| h.column < viewport.column)
                .copied()
                .collect::<Vec<_>>(),
            rabbits
        );
        for target in frame
            .hitboxes
            .iter()
            .filter(|h| h.column == viewport.column)
        {
            visited.insert((target.session_id, target.agent));
            assert!((CONTENT_TOP..23).contains(&target.row));
        }
    }
    for session in &sessions {
        assert!(visited.contains(&(session.id, None)));
        assert!(visited.contains(&(session.id, Some(session.agents[0].runtime_id))));
    }
    let last = render(
        24,
        120,
        "repo",
        &sessions,
        ViewOptions {
            scroll: usize::MAX,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(last.sidebar.unwrap().scroll, viewport.max_scroll);
    assert!(!strip_ansi(&last.rows[23]).contains("Next"));
    let shrunk = render(
        24,
        120,
        "repo",
        &sessions[..1],
        ViewOptions {
            scroll: viewport.max_scroll,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(shrunk.sidebar.unwrap().scroll, 0);
}

#[test]
fn sidebar_breakpoint_preserves_small_garden_and_clips_cjk_names() {
    let mut value = session(0);
    value.sidebar.name = "長い日本語のセッション名".repeat(20);
    value.sidebar.branch = "feature/日本語".repeat(20);
    value.sidebar.project.as_mut().unwrap().1 = "非常に長いプロジェクト".repeat(20);
    for width in [64, 98, 99, 100, 120, 160, 240] {
        let view = render(
            24,
            width,
            "repo",
            std::slice::from_ref(&value),
            ViewOptions::default(),
        )
        .unwrap();
        assert_eq!(view.rows.len(), 24);
        assert!(
            view.rows
                .iter()
                .all(|row| crate::presentation::widgets::display_width(row) == width)
        );
        assert_eq!(view.sidebar.is_some(), width >= 99);
        if width < 99 {
            assert_eq!(
                view.frame,
                super::super::render(24, width, "repo", std::slice::from_ref(&value), 0, false)
                    .unwrap()
            );
            assert!(
                view.hitboxes.iter().any(|hitbox| hitbox.agent.is_none()),
                "without a sidebar the session home remains the navigation target"
            );
        } else {
            let sidebar = view.sidebar.unwrap();
            assert!(
                !plain(&view).contains(&value.label),
                "the meadow must not repeat session labels at the sidebar breakpoint"
            );
            assert!(
                view.hitboxes
                    .iter()
                    .filter(|hitbox| hitbox.column < sidebar.column)
                    .all(|hitbox| hitbox.agent.is_some()),
                "the meadow must not retain session-level targets beside the sidebar"
            );
        }
    }
    for height in [13, 17] {
        let view = render(
            height,
            160,
            "repo",
            std::slice::from_ref(&value),
            ViewOptions::default(),
        )
        .unwrap();
        let sidebar = view.sidebar.unwrap();
        assert!(!plain(&view).contains(&value.label));
        assert!(
            view.hitboxes
                .iter()
                .filter(|hitbox| hitbox.column < sidebar.column)
                .all(|hitbox| hitbox.agent.is_some())
        );
    }
    assert!(render(12, 160, "repo", &[], ViewOptions::default()).is_none());
    assert!(render(24, 63, "repo", &[], ViewOptions::default()).is_none());
}

#[test]
fn sidebar_dense_fallback_keeps_only_agent_targets_in_the_meadow() {
    let mut value = session(0);
    value
        .agents
        .extend((1..182).map(|index| super::super::GardenAgent {
            runtime_id:
                AgentRuntimeId::parse(&format!("{index:08x}-0000-4000-8000-000000000002")).unwrap(),
            phase: AgentPhase::Running,
        }));
    let mut empty = session(1);
    empty.agents.clear();
    let view = render(
        13,
        99,
        "repo",
        &[value.clone(), empty.clone()],
        ViewOptions::default(),
    )
    .unwrap();
    let sidebar = view.sidebar.unwrap();
    let meadow_targets = view
        .hitboxes
        .iter()
        .filter(|hitbox| hitbox.column < sidebar.column)
        .collect::<Vec<_>>();
    assert_eq!(meadow_targets.len(), value.agents.len());
    assert!(meadow_targets.iter().all(|hitbox| hitbox.agent.is_some()));
    assert!(!plain(&view).contains(&value.label));
    assert!(!plain(&view).contains(&empty.label));
}

#[test]
fn inactive_empty_and_dispatch_states_are_explicit() {
    let mut value = session(0);
    value.agents.clear();
    value.agents_observed = false;
    value.sidebar.branch.clear();
    value.sidebar.name.clear();
    value.sidebar.project = None;
    let inactive = render(
        24,
        120,
        "fallback-project",
        &[value.clone()],
        ViewOptions::default(),
    )
    .unwrap();
    assert!(plain(&inactive).contains("project inactive"));
    assert!(plain(&inactive).contains("▱ fallback-project"));
    value.agents_observed = true;
    assert!(
        plain(&render(24, 120, "repo", &[value.clone()], ViewOptions::default()).unwrap())
            .contains("No agent activity.")
    );
    value.agents = session(0).agents;
    value.agent_status = Some(usagi_core::domain::agent::AgentStatus::Idle);
    assert!(
        plain(&render(24, 120, "repo", &[value.clone()], ViewOptions::default()).unwrap())
            .contains("completed    00000000")
    );
    value.agent_status = Some(usagi_core::domain::agent::AgentStatus::Failed);
    assert!(
        plain(&render(24, 120, "repo", &[value], ViewOptions::default()).unwrap())
            .contains("failed       00000000")
    );
    let mut failed = session(0);
    failed.lifecycle = SessionLifecycle::Failed;
    failed.failure_summary = Some("worktree missing".into());
    assert!(
        plain(&render(24, 120, "repo", &[failed], ViewOptions::default()).unwrap())
            .contains("failed · worktree missing")
    );
    assert!(
        plain(&render(24, 120, "repo", &[], ViewOptions::default()).unwrap())
            .contains("No sessions")
    );
}

#[test]
fn session_summary_preserves_every_session_only_state_in_the_sidebar() {
    let mut value = session(0);
    assert_eq!(session_row_summary(&value, 1), "1 agent");
    assert_eq!(session_row_summary(&value, 2), "2 agents");

    value.agents_observed = false;
    for (lifecycle, expected) in [
        (SessionLifecycle::Available, "project inactive"),
        (SessionLifecycle::Creating, "cached · creating"),
        (SessionLifecycle::Initializing, "cached · creating"),
        (SessionLifecycle::Deleting, "cached · deleting"),
        (SessionLifecycle::Failed, "cached · failed"),
    ] {
        value.lifecycle = lifecycle;
        assert_eq!(session_row_summary(&value, 0), expected);
    }
    value.agents_observed = true;
    value.lifecycle = SessionLifecycle::Available;
    value.pending_decisions = 1;
    assert_eq!(session_row_summary(&value, 1), "action · 1 decision");
    value.pending_decisions = 2;
    assert_eq!(session_row_summary(&value, 1), "action · 2 decisions");

    value.pending_decisions = 0;
    value.lifecycle = SessionLifecycle::Failed;
    assert_eq!(session_row_summary(&value, 0), "failed");
    value.failure_summary = Some("worktree missing".into());
    assert_eq!(session_row_summary(&value, 0), "failed · worktree missing");

    value.lifecycle = SessionLifecycle::Available;
    value.pr_merged = true;
    assert_eq!(session_row_summary(&value, 0), "PR merged!");
    value.pr_merged = false;
    assert_eq!(session_row_summary(&value, 0), "No agent activity.");
}

#[test]
fn list_uses_attention_order_and_reduced_motion_is_deterministic() {
    let mut value = session(0);
    let mut waiting = session(1).agents[0];
    waiting.phase = AgentPhase::Waiting;
    value.agents.push(waiting);
    let first = render(
        24,
        120,
        "repo",
        &[value.clone()],
        ViewOptions {
            reduced_motion: true,
            ..Default::default()
        },
    )
    .unwrap();
    value.agents.reverse();
    let next = render(
        24,
        120,
        "repo",
        &[value],
        ViewOptions {
            tick: 77,
            reduced_motion: true,
            scroll: 0,
            pointer: None,
        },
    )
    .unwrap();
    assert_eq!(first, next);
    let text = plain(&first);
    assert!(
        text.find("waiting      00000001").unwrap() < text.find("running      00000000").unwrap()
    );
    assert!(text.contains("2 agents"));
}

#[test]
fn status_columns_align_and_project_spacing_has_no_click_target() {
    let mut values = vec![session(0), session(1)];
    let runtime_id = values[1].agents[0].runtime_id;
    values[0].agents.push(super::super::GardenAgent {
        runtime_id,
        phase: AgentPhase::Interrupted,
    });
    values[1].sidebar.project.as_mut().unwrap().0 = WorkspaceId::new();
    let rows = content_rows(&values, "repo", 34);
    let agent_rows = rows
        .iter()
        .filter(|row| row.target.is_some_and(|target| target.agent.is_some()))
        .collect::<Vec<_>>();
    let columns = agent_rows
        .iter()
        .map(|row| {
            let id = row.target.unwrap().agent.unwrap().to_string();
            let text = strip_ansi(&row.text);
            crate::presentation::widgets::display_width(&text[..text.find(&id[..8]).unwrap()])
        })
        .collect::<Vec<_>>();
    assert!(columns.iter().all(|column| *column == columns[0]));
    let headers = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| strip_ansi(&row.text).contains("▱"))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let second = headers[1];
    assert_eq!(rows[second - 1].text, "");
    assert_eq!(rows[second - 2].text, "");
    assert!(rows[second - 1].target.is_none());
    assert!(
        rows.iter()
            .all(|row| crate::presentation::widgets::display_width(&row.text) <= 34)
    );
}

#[test]
fn hovering_a_rabbit_underlines_its_session_without_changing_targets_or_status_colours() {
    let mut values = vec![session(0), session(1)];
    values[0].agents.push(session(2).agents[0]);
    for width in [99, 160] {
        let normal = render(32, width, "repo", &values, ViewOptions::default()).unwrap();
        let rabbit = normal
            .hitboxes
            .iter()
            .find(|hitbox| hitbox.agent == Some(values[0].agents[0].runtime_id))
            .unwrap();
        let hovered = render(
            32,
            width,
            "repo",
            &values,
            ViewOptions {
                pointer: Some((
                    u16::try_from(rabbit.column).unwrap(),
                    u16::try_from(rabbit.row).unwrap(),
                )),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(normal.hitboxes, hovered.hitboxes);
        assert_eq!(plain(&normal), plain(&hovered));
        let sidebar = hovered.sidebar.unwrap();
        for hitbox in hovered
            .hitboxes
            .iter()
            .filter(|hitbox| hitbox.column == sidebar.column)
        {
            let expected = hitbox.session_id == values[0].id
                && (hitbox.agent == rabbit.agent
                    || strip_ansi(&hovered.rows[hitbox.row]).contains("● session-0"));
            assert_eq!(hovered.rows[hitbox.row].contains("\u{1b}[4m"), expected);
        }
        for row in &hovered.rows {
            assert_eq!(crate::presentation::widgets::display_width(row), width);
        }
        let outside = render(
            32,
            width,
            "repo",
            &values,
            ViewOptions {
                pointer: Some((0, 0)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(normal, outside);
        let scrolled = render(
            13,
            width,
            "repo",
            &values,
            ViewOptions {
                scroll: usize::MAX,
                pointer: Some((0, 0)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!scrolled.rows.iter().any(|row| row.contains("\u{1b}[4m")));
    }
}

#[test]
fn local_time_changes_the_lake_without_moving_targets() {
    use crate::presentation::theme::{Appearance, push_appearance};
    let _guard = push_appearance(Appearance {
        true_color: true,
        ..Default::default()
    });
    let sessions = [session(0), session(1)];
    let scene = |hour, minute, tick| {
        render_at(
            39,
            165,
            "repo",
            &sessions,
            ViewOptions {
                reduced_motion: true,
                tick,
                ..Default::default()
            },
            NaiveTime::from_hms_opt(hour, minute, 0).unwrap(),
        )
        .unwrap()
    };
    let night = scene(22, 30, 0);
    assert_eq!(night, scene(22, 30, 99));
    assert!(plain(&night).contains("22:30  Night"));
    assert!(night.rows[2].contains("\x1b[48;2;"));
    for (hour, label) in [
        (5, "Dawn"),
        (7, "Dawn"),
        (12, "Day"),
        (16, "Dusk"),
        (18, "Dusk"),
    ] {
        let view = scene(hour, 15, 22);
        assert!(view.rows[1].contains(label));
        assert_ne!(view.rows[2], night.rows[2]);
        assert_eq!(view.hitboxes, night.hitboxes);
        assert!(
            view.rows
                .iter()
                .all(|row| crate::presentation::widgets::display_width(row) == 165)
        );
    }
    let empty = render(24, 120, "repo", &[], ViewOptions::default()).unwrap();
    assert!(plain(&empty).contains("No sessions in the garden"));
}

#[test]
fn indexed_night_keeps_the_trees_visible_against_the_sky() {
    use crate::presentation::theme::{Appearance, push_appearance};
    let _guard = push_appearance(Appearance::default());
    let scene = render(39, 165, "repo", &[], ViewOptions::default()).unwrap();
    // The first treetop and the sky used to round to the same blue.
    assert!(scene.rows[3].contains("\x1b[48;5;17m"));
    assert!(scene.rows[3].contains("\x1b[48;5;234m"));
}

#[test]
fn pixel_capacity_and_monochrome_preserve_every_runtime() {
    use crate::presentation::theme::{Appearance, push_appearance};
    let sessions = (0..7).map(session).collect::<Vec<_>>();
    let scene = |height: usize, n: usize| {
        let view = render(height, 99, "repo", &sessions[..n], ViewOptions::default()).unwrap();
        let column = view.sidebar.unwrap().column;
        assert_eq!(
            view.hitboxes.iter().filter(|h| h.column < column).count(),
            n
        );
        view
    };
    assert!(plain(&scene(21, 5)).contains('▄'));
    assert!(!plain(&scene(20, 5)).contains('▄'));
    assert!(plain(&scene(21, 6)).contains('▄'));
    assert!(!plain(&scene(21, 7)).contains('▄'));
    let _guard = push_appearance(Appearance {
        no_color: true,
        ..Default::default()
    });
    // Switching to the text meadow must switch the frame key with it.
    let canonical = canonical_tick(21, 99, &sessions[..5], 17, false).unwrap();
    let frame = |tick| {
        render(
            21,
            99,
            "repo",
            &sessions[..5],
            ViewOptions {
                tick,
                ..Default::default()
            },
        )
    };
    assert_eq!(frame(canonical), frame(17));
    let mono = scene(21, 5);
    assert!(!plain(&mono).contains('▄'));
    assert!(!mono.rows.join("").contains("[48;"));
}

#[test]
fn pixel_targets_match_all_poses_and_survive_animation_and_scroll() {
    let mut sessions = (0..10).map(session).collect::<Vec<_>>();
    sessions[1].agents[0].phase = AgentPhase::Waiting;
    sessions[2].agents[0].phase = AgentPhase::Interrupted;
    sessions[3].pr_merged = true;
    sessions[4].lifecycle = SessionLifecycle::Creating;
    sessions[5].lifecycle = SessionLifecycle::Failed;
    sessions[6].lifecycle = SessionLifecycle::Deleting;
    sessions[7].agent_status = Some(super::super::DispatchAgentStatus::Idle);
    sessions[9].agents_observed = false;
    sessions[9].agents.clear();
    for tick in (0..300).step_by(5) {
        let view = render(
            39,
            165,
            "repo",
            &sessions,
            ViewOptions {
                tick,
                scroll: 10,
                ..Default::default()
            },
        )
        .unwrap();
        let column = view.sidebar.unwrap().column;
        let rabbits = view
            .hitboxes
            .iter()
            .filter(|h| h.column < column)
            .collect::<Vec<_>>();
        assert_eq!(rabbits.len(), 9);
        for (i, rabbit) in rabbits.iter().enumerate() {
            assert_eq!(rabbit.agent, Some(sessions[i].agents[0].runtime_id));
            assert!(rabbit.row + rabbit.height <= 38 && rabbit.column + rabbit.width <= column);
            for other in &rabbits[..i] {
                assert!(
                    rabbit.column + rabbit.width <= other.column
                        || other.column + other.width <= rabbit.column
                        || rabbit.row + rabbit.height <= other.row
                        || other.row + other.height <= rabbit.row
                );
            }
        }
    }
}

#[test]
fn pixel_diff_replays_the_same_terminal_colors_as_a_full_paint() {
    use crate::presentation::{
        frame::{Frame, FrameRenderer},
        theme::{Appearance, push_appearance},
    };
    use usagi_core::usecase::vt_screen::VtScreen;
    for true_color in [false, true] {
        let _guard = push_appearance(Appearance {
            true_color,
            ..Default::default()
        });
        let mut renderer = FrameRenderer::new();
        let mut screen = VtScreen::new(24, 100);
        for tick in [0, 1, 15, 31, 91, 217] {
            let view = render(
                24,
                100,
                "repo",
                &[session(0)],
                ViewOptions {
                    tick,
                    ..Default::default()
                },
            )
            .unwrap();
            let mut full = VtScreen::new(24, 100);
            full.advance(view.rows.join("\r\n").as_bytes());
            let diff = renderer.render(Frame::from_lines(100, 24, &view.rows));
            for span in diff.spans {
                screen.advance(
                    format!("\x1b[{};{}H{}", span.row + 1, span.column + 1, span.text).as_bytes(),
                );
            }
            for y in 2..23 {
                for x in 2..63 {
                    let actual = &screen.grid()[y][x];
                    let expected = &full.grid()[y][x];
                    assert_eq!(
                        (actual.ch(), actual.style()),
                        (expected.ch(), expected.style()),
                        "tick={tick} ({x},{y})"
                    );
                }
            }
        }
    }
}

#[test]
fn growing_the_viewport_never_shrinks_the_meadow() {
    for width in 99..=240 {
        let left = scene_width(width);
        assert!(left <= scene_width(width + 1));
        assert!((MIN_PANEL_WIDTH..=MAX_PANEL_WIDTH).contains(&(width - left - 1)));
    }
    let values = (0..10).map(session).collect::<Vec<_>>();
    for width in 158..=161 {
        assert_eq!(
            pixels::size(32, scene_width(width), &values[..9]),
            Some(pixels::Size::Regular)
        );
    }
    let width = scene_width(120);
    assert_eq!(
        pixels::size(24, width, &values[..6]),
        Some(pixels::Size::Regular)
    );
    assert_eq!(
        pixels::size(24, width, &values[..9]),
        Some(pixels::Size::Small)
    );
    assert_eq!(pixels::size(24, width, &values), None);
}

#[test]
fn waiting_changes_sidebar_order_but_never_trades_plots() {
    let mut value = session(0);
    let mut second = session(1).agents[0];
    second.phase = AgentPhase::Waiting;
    value.agents.insert(0, second);
    let mut updated = value.clone();
    updated.agents.reverse();
    updated.agents[0].phase = AgentPhase::Waiting;
    for (height, width) in [(24, 120), (18, 120), (16, 70)] {
        let other = |target: &GardenSession| {
            let view = render(
                height,
                width,
                "repo",
                std::slice::from_ref(target),
                ViewOptions::default(),
            )
            .unwrap();
            let rabbit = view
                .hitboxes
                .iter()
                .find(|h| h.agent == Some(second.runtime_id))
                .copied()
                .unwrap();
            let hover = render(
                height,
                width,
                "repo",
                std::slice::from_ref(target),
                ViewOptions {
                    pointer: Some((
                        u16::try_from(rabbit.column).unwrap(),
                        u16::try_from(rabbit.row).unwrap(),
                    )),
                    ..Default::default()
                },
            )
            .unwrap();
            if view.sidebar.is_some() {
                assert!(
                    hover
                        .rows
                        .iter()
                        .any(|r| r.contains("00000001") && r.contains("\x1b[4m"))
                );
                let text = plain(&hover);
                assert_eq!(
                    text.find("00000001") < text.find("00000000"),
                    target == &value
                );
            }
            rabbit
        };
        assert_eq!(other(&value), other(&updated));
    }
}

#[test]
fn offscreen_hover_keeps_identity_direction_and_current_scroll() {
    let mut values = (0..6).map(session).collect::<Vec<_>>();
    values[5].sidebar.name = "庭のセッション".repeat(10);
    values[0].sidebar.name.clear();
    values[0].label = "first".into();
    let scene = |pointer, scroll| {
        render(
            24,
            120,
            "repo",
            &values,
            ViewOptions {
                scroll,
                pointer,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let before = scene(None, 0);
    let point = |i: usize| {
        let b = before.hitboxes[i];
        Some((
            u16::try_from(b.column).unwrap(),
            u16::try_from(b.row).unwrap(),
        ))
    };
    let down = scene(point(5), 0);
    assert_eq!(down.sidebar, before.sidebar);
    assert_eq!(down.hitboxes, before.hitboxes);
    let title = strip_ansi(&down.rows[1]);
    assert!(title.contains("↓ 庭のセッション") && title.contains("… · 00000005"));
    assert_eq!(
        crate::presentation::widgets::display_width(&down.rows[1]),
        120
    );
    let up = scene(point(0), usize::MAX);
    assert!(strip_ansi(&up.rows[1]).contains("↑ first · 00000000"));
    assert_eq!(up.sidebar, scene(None, usize::MAX).sidebar);
    assert_eq!(scene(point(5), usize::MAX).rows[1], before.rows[1]);
    assert_eq!(scene(Some((0, 0)), 0), before);
}

#[test]
fn offscreen_heading_requires_a_known_agent_row_and_session() {
    let sessions = [session(0), session(1)];
    let content = content_rows(&sessions, "repo", 34);
    let view = render(21, 99, "repo", &sessions, ViewOptions::default()).unwrap();
    let viewport = SidebarViewport {
        page_size: 1,
        ..view.sidebar.unwrap()
    };
    let rabbit = view.hitboxes[0];
    let mut home = rabbit;
    home.agent = None;
    assert_eq!(offscreen_heading(home, &content, &sessions, viewport), None);
    assert_eq!(offscreen_heading(rabbit, &[], &sessions, viewport), None);
    assert_eq!(
        offscreen_heading(rabbit, &content, &sessions[1..], viewport),
        None
    );
}
