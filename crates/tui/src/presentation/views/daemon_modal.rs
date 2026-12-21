//! Overview の `daemon` command が開く status / lifecycle control modal。
//!
//! daemon metrics、診断 health、daemon-authoritative session projection を一つの
//! surface にまとめる。診断値は表示専用であり、lifecycle 操作は controller の typed
//! effect だけを通る。

use crate::usecase::application::daemon_health::{DaemonHealth, HealthReason};
use usagi_core::domain::agent::{
    AgentLaunchProvenance, AgentLaunchSource, AgentRuntimeInventoryState, ResumeEvidence,
};
use usagi_core::infrastructure::ipc::{BuildIdentity, DaemonMetrics};
use usagi_core::usecase::session_state::SessionStateCounts;

use crate::presentation::theme::{Role, Style};
use crate::presentation::widgets::{self, modal};
use crate::usecase::application::controller::{DaemonAction, DaemonControlState};

const INNER_WIDTH: usize = 60;
const MAX_BODY_HEIGHT: usize = 30;
const MEBIBYTE: u64 = 1_048_576;

/// Presentation-safe row derived from the daemon-authoritative Agent inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentRuntimeRow {
    pub(crate) integration: Option<usagi_core::domain::agent::AgentIntegration>,
    pub(crate) scope: String,
    pub(crate) runtime_id: String,
    pub(crate) state: AgentRuntimeInventoryState,
    pub(crate) origin: &'static str,
}

/// Creation origin remains stable when a person later resumes an MCP worker.
pub(crate) fn origin_label(provenance: Option<&AgentLaunchProvenance>) -> &'static str {
    match provenance
        .and_then(|provenance| provenance.created.as_ref())
        .map(|origin| origin.source)
    {
        Some(AgentLaunchSource::Manual) => "Manual",
        Some(AgentLaunchSource::Mcp) => "MCP",
        Some(AgentLaunchSource::Daemon) => "Daemon",
        Some(AgentLaunchSource::Unknown) | None => "Unknown",
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DaemonProjection<'a> {
    pub(crate) metrics: Option<&'a DaemonMetrics>,
    /// This client's build, compared with the build the daemon reports.
    pub(crate) client_build: Option<&'a BuildIdentity>,
    pub(crate) health: DaemonHealth,
    pub(crate) sessions: SessionStateCounts,
    pub(crate) session_total: usize,
    pub(crate) runtimes: Option<&'a [AgentRuntimeRow]>,
    pub(crate) control: &'a DaemonControlState,
}

/// Home frame の上へ daemon status を合成する。
#[must_use]
pub(crate) fn render_over(
    raw_height: usize,
    raw_width: usize,
    base: &[String],
    projection: DaemonProjection<'_>,
) -> Vec<String> {
    let (height, _) = widgets::normalize_size(raw_height, raw_width);
    // Four modal rows belong to border + internal vertical padding. Keep one
    // Home row visible above and below on short terminals as the shared modal
    // overlay contract requires.
    let body_height = height.saturating_sub(6).min(MAX_BODY_HEIGHT);
    modal::render_over(
        raw_height,
        raw_width,
        base,
        "Daemon",
        INNER_WIDTH,
        &body(projection, body_height),
    )
}

fn body(projection: DaemonProjection<'_>, body_height: usize) -> Vec<String> {
    let DaemonProjection {
        metrics,
        client_build,
        health,
        sessions,
        session_total,
        runtimes,
        control,
    } = projection;
    let footer = modal::footer(if control.confirming_stop().is_some() {
        "Enter: select  y: stop  Esc/n: cancel  ←→/Tab: choose"
    } else {
        "↑/↓: select  Enter: run  Esc: close"
    });
    if body_height == 0 {
        return Vec::new();
    }
    let content_budget = body_height.saturating_sub(1);
    let mut lines = if content_budget < 9 {
        vec![
            status_line(metrics, health),
            action_line(control),
            action_result_line(control),
        ]
    } else {
        vec![
            modal::heading("Status"),
            status_line(metrics, health),
            build_line(metrics, client_build),
            metric_line(metrics),
            session_line(sessions, session_total),
            String::new(),
            modal::caption("Lifecycle actions (non-force)"),
            action_line(control),
            action_result_line(control),
        ]
    };
    if lines.len() + 3 <= content_budget {
        lines.push(String::new());
        lines.push(modal::caption("Agent capacity"));
        lines.push(agent_capacity_line(metrics));
    }
    if lines.len() + 2 < content_budget {
        // Preserve a tab and the overflow count on a short screen. The
        // content budget already excludes the footer.
        if lines.len() + 3 < content_budget {
            lines.push(String::new());
        }
        lines.push(modal::caption(&runtime_heading(runtimes)));
        let runtime_budget = content_budget.saturating_sub(lines.len());
        lines.extend(runtime_lines(runtimes, runtime_budget));
    }
    lines.truncate(content_budget);
    lines.resize(content_budget, String::new());
    lines.push(footer);
    lines
}

fn action_line(control: &DaemonControlState) -> String {
    let actions = DaemonAction::ALL.map(|action| {
        let label = action.label();
        if action == control.selected() {
            Role::Accent
                .style()
                .bold()
                .paint(&format!("{} {label}", modal::selection_marker(true)))
        } else {
            Style::new().dim().paint(&format!("  {label}"))
        }
    });
    modal::content_line(&actions.join("   "), INNER_WIDTH)
}

fn action_result_line(control: &DaemonControlState) -> String {
    if let Some(confirm) = control.confirming_stop() {
        return modal::content_line(
            &format!("Stop daemon?  {}", modal::confirm_yes_no_buttons(confirm)),
            INNER_WIDTH,
        );
    }
    if let Some(action) = control.pending() {
        return modal::content_line(
            &Role::Accent
                .style()
                .paint(&format!("… {} in progress", action.label())),
            INNER_WIDTH,
        );
    }
    match control.result() {
        Some(Ok(notice)) => {
            modal::content_line(&Role::Success.style().paint(&notice.message), INNER_WIDTH)
        }
        Some(Err(error)) => modal::error_line(error.message.as_str(), INNER_WIDTH),
        None => modal::content_line(
            &Style::new().dim().paint("force actions remain CLI-only"),
            INNER_WIDTH,
        ),
    }
}

fn runtime_heading(runtimes: Option<&[AgentRuntimeRow]>) -> String {
    let mut live = 0;
    let mut ready = 0;
    for row in runtimes.unwrap_or_default() {
        if let Some(status) = row.integration {
            live += 1;
            ready += usize::from(status.resume == ResumeEvidence::Ready);
        }
    }
    if live == 0 {
        return "Agent runtimes".to_owned();
    }
    format!("Agent runtimes · resume ready {ready}/{live} · ? unseen")
}

fn runtime_lines(runtimes: Option<&[AgentRuntimeRow]>, capacity: usize) -> Vec<String> {
    if capacity == 0 {
        return Vec::new();
    }
    let Some(runtimes) = runtimes else {
        return vec![modal::empty_notice("waiting for Agent inventory")];
    };
    if runtimes.is_empty() {
        return vec![modal::empty_notice("(none)")];
    }

    let visible = if runtimes.len() > capacity {
        capacity.saturating_sub(1)
    } else {
        runtimes.len()
    };
    // Keep tabs lacking resume metadata visible even with a short viewport.
    let mut rows = runtimes.iter().collect::<Vec<_>>();
    rows.sort_by_key(|row| {
        row.integration
            .map_or(2, |status| u8::from(status.resume == ResumeEvidence::Ready))
    });
    let mut lines = rows
        .into_iter()
        .take(visible)
        .map(runtime_line)
        .collect::<Vec<_>>();
    if visible < runtimes.len() {
        lines.push(modal::scroll_below(runtimes.len() - visible));
    }
    lines
}

fn runtime_line(runtime: &AgentRuntimeRow) -> String {
    let state = match runtime.state {
        AgentRuntimeInventoryState::Reserved => "reserved",
        AgentRuntimeInventoryState::Live => "live",
        AgentRuntimeInventoryState::Sleeping => "sleeping",
        AgentRuntimeInventoryState::Interrupted => "interrupted",
        AgentRuntimeInventoryState::Exited => "exited",
        AgentRuntimeInventoryState::Reclaimed => "reclaimed",
        AgentRuntimeInventoryState::Unavailable => "unavailable",
    };
    if let Some(status) = runtime.integration {
        let mark = |seen| if seen { "+" } else { "?" };
        return modal::content_line(
            &format!(
                "#{} hook{} MCP{} ID{} {} {state} [{}] {}",
                runtime.runtime_id,
                mark(status.hook_observed),
                mark(status.mcp_observed),
                mark(status.resume != ResumeEvidence::Unobserved),
                if status.resume == ResumeEvidence::Ready {
                    "ready"
                } else {
                    "check"
                },
                runtime.origin,
                runtime.scope,
            ),
            INNER_WIDTH,
        );
    }
    modal::content_line(
        &format!(
            "{}  [{}]  {state}  #{}",
            runtime.scope, runtime.origin, runtime.runtime_id
        ),
        INNER_WIDTH,
    )
}

#[cfg(test)]
mod origin_tests {
    use super::*;
    use usagi_core::domain::agent::{AgentLaunchEntry, AgentLaunchOrigin};
    use usagi_core::domain::id::OperationId;

    #[test]
    fn origin_labels_use_creation_and_do_not_guess_legacy_metadata() {
        assert_eq!(origin_label(None), "Unknown");
        for (source, label) in [
            (AgentLaunchSource::Unknown, "Unknown"),
            (AgentLaunchSource::Manual, "Manual"),
            (AgentLaunchSource::Mcp, "MCP"),
            (AgentLaunchSource::Daemon, "Daemon"),
        ] {
            let origin = AgentLaunchOrigin {
                source,
                entrypoint: AgentLaunchEntry::Agent,
                caller: None,
                caller_operation_id: None,
                client: None,
                operation_id: OperationId::new(),
                at: chrono::Utc::now(),
            };
            let mut provenance = AgentLaunchProvenance {
                agent_id: None,
                created: Some(origin.clone()),
                launched: origin,
            };
            provenance.launched.source = AgentLaunchSource::Manual;
            assert_eq!(origin_label(Some(&provenance)), label);
            provenance.created = None;
            assert_eq!(origin_label(Some(&provenance)), "Unknown");
        }
        let row = AgentRuntimeRow {
            integration: None,
            scope: "worker".into(),
            runtime_id: "abc12345".into(),
            state: AgentRuntimeInventoryState::Live,
            origin: "MCP",
        };
        assert!(runtime_line(&row).contains("[MCP]"));
    }
}

fn status_line(metrics: Option<&DaemonMetrics>, health: DaemonHealth) -> String {
    match health {
        DaemonHealth::Ok if metrics.is_some() => {
            modal::content_line(&Role::Success.style().paint("● healthy"), INNER_WIDTH)
        }
        DaemonHealth::Ok => modal::content_line(
            &Style::new().dim().paint("○ waiting for daemon observation"),
            INNER_WIDTH,
        ),
        DaemonHealth::Warning(reason) => modal::content_line(
            &Role::Warning
                .style()
                .paint(&format!("⚠ {}", health_reason(reason))),
            INNER_WIDTH,
        ),
        DaemonHealth::Danger(reason) => modal::content_line(
            &Role::Danger
                .style()
                .paint(&format!("⚠ {}", health_reason(reason))),
            INNER_WIDTH,
        ),
    }
}

/// The build the daemon process runs. The CLI prefix and the startup banner
/// name this client's version, which after an update is not the daemon's, so a
/// daemon still on another build is called out beside this client's.
fn build_line(metrics: Option<&DaemonMetrics>, client: Option<&BuildIdentity>) -> String {
    let Some(daemon) = metrics.and_then(|metrics| metrics.build.as_ref()) else {
        return modal::content_line(&Style::new().dim().paint("daemon build —"), INNER_WIDTH);
    };
    let text = format!("daemon {}", daemon.label());
    let styled = match client {
        Some(client) if daemon.differs_from(client) => Role::Warning
            .style()
            .paint(&format!("{text}  ≠ client {}", client.label())),
        _ => Style::new().dim().paint(&text),
    };
    modal::content_line(&styled, INNER_WIDTH)
}

fn metric_line(metrics: Option<&DaemonMetrics>) -> String {
    let text = metrics.map_or_else(
        || "CPU —   peak RSS —   clients —".to_owned(),
        |metrics| {
            format!(
                "CPU {}%   peak RSS {} MiB   clients {}",
                metrics.cpu_percent_hundredths / 100,
                metrics.resident_memory_bytes / MEBIBYTE,
                metrics.active_subscribers
            )
        },
    );
    modal::content_line(&Style::new().dim().paint(&text), INNER_WIDTH)
}

fn session_line(sessions: SessionStateCounts, total: usize) -> String {
    modal::content_line(
        &format!(
            "Sessions {total}   running {}   waiting {}   failed {}",
            sessions.running, sessions.waiting, sessions.failed
        ),
        INNER_WIDTH,
    )
}

fn agent_capacity_line(metrics: Option<&DaemonMetrics>) -> String {
    let Some(concurrency) = metrics.and_then(|metrics| metrics.agent_concurrency) else {
        return modal::content_line(&Style::new().dim().paint("— unreported"), INNER_WIDTH);
    };
    let text = format!("{}/{}", concurrency.in_use, concurrency.limit);
    let styled = if concurrency.is_saturated() {
        Role::Danger.style().paint(&format!("{text}  saturated"))
    } else if concurrency.reaches_fraction(3, 4) {
        Role::Warning.style().paint(&text)
    } else {
        Style::new().dim().paint(&text)
    };
    modal::content_line(&styled, INNER_WIDTH)
}

const fn health_reason(reason: HealthReason) -> &'static str {
    match reason {
        HealthReason::DaemonUnresponsive => "daemon unresponsive",
        HealthReason::MetricsStalled => "metrics stalled",
        HealthReason::TerminalOutputDropped => "terminal output dropping",
        HealthReason::TerminalBackpressure => "terminal backpressure",
        HealthReason::PrScanIncomplete => "PR scan incomplete",
        HealthReason::MetricsUpdatesDropped => "metrics updates dropping",
        HealthReason::BackgroundWorkerStopped => "background worker stopped",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentRuntimeRow, DaemonProjection, action_result_line, build_line, render_over,
        runtime_lines,
    };
    use crate::presentation::widgets::display_width;
    use crate::usecase::application::controller::{
        AppEvent, AppKey, AppState, BackendEvent, DaemonAction, DaemonControlState, Notice,
        PendingToken, SafeError, SafeMessage, update,
    };
    use crate::usecase::application::daemon_health::{DaemonHealth, HealthReason};
    use usagi_core::domain::agent::AgentRuntimeInventoryState;
    use usagi_core::domain::id::WorkspaceId;
    use usagi_core::infrastructure::ipc::{AgentConcurrency, BuildIdentity, DaemonMetrics};
    use usagi_core::usecase::session_state::SessionStateCounts;

    fn metrics(in_use: u32) -> DaemonMetrics {
        DaemonMetrics {
            schema_version: 3,
            sampled_at_ms: 1,
            cpu_percent_hundredths: 250,
            resident_memory_bytes: 64 * 1_048_576,
            active_subscribers: 2,
            dropped_updates: 0,
            terminal_dropped_bytes: 0,
            terminal_coalesced_bytes: 0,
            terminal_backpressured_bytes: 0,
            pr_projection_dropped_bytes: 0,
            pr_projection_coalesced_bytes: 0,
            pr_projection_gaps: 0,
            agent_concurrency: Some(AgentConcurrency { in_use, limit: 16 }),
            failed_background_workers: 0,
            build: None,
        }
    }

    fn projection<'a>(
        metrics: Option<&'a DaemonMetrics>,
        health: DaemonHealth,
        sessions: SessionStateCounts,
        session_total: usize,
        runtimes: Option<&'a [AgentRuntimeRow]>,
        control: &'a DaemonControlState,
    ) -> DaemonProjection<'a> {
        DaemonProjection {
            metrics,
            client_build: None,
            health,
            sessions,
            session_total,
            runtimes,
            control,
        }
    }

    fn strip(line: &str) -> String {
        let mut out = String::new();
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) && c != '[' {
                        break;
                    }
                }
                continue;
            }
            out.push(ch);
        }
        out
    }

    #[test]
    fn daemon_metrics_label_peak_resident_memory_in_binary_units() {
        assert!(
            strip(&super::metric_line(Some(&metrics(1))))
                .contains("CPU 2%   peak RSS 64 MiB   clients 2")
        );
        assert!(strip(&super::metric_line(None)).contains("peak RSS —"));
    }

    #[test]
    fn lifecycle_feedback_renders_pending_success_and_safe_failure() {
        let workspace = WorkspaceId::new();
        let mut state = AppState::home(workspace, Vec::new());
        let _ = update(&mut state, AppEvent::Key(AppKey::OpenOverview));
        let _ = update(
            &mut state,
            AppEvent::Key(AppKey::SubmitOverview("daemon".to_owned())),
        );
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('r')));
        assert!(strip(&action_result_line(state.daemon_control())).contains("in progress"));

        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace,
                action: DaemonAction::Restart,
                token: PendingToken::from_raw(1),
                result: Ok(Notice::new("restart complete")),
            }),
        );
        assert!(strip(&action_result_line(state.daemon_control())).contains("restart complete"));

        let _ = update(&mut state, AppEvent::Key(AppKey::Char('x')));
        assert_eq!(state.daemon_control().confirming_stop(), Some(false));
        let confirm_frame = render_over(
            24,
            80,
            &vec!["background".to_owned(); 24],
            projection(
                Some(&metrics(1)),
                DaemonHealth::Ok,
                SessionStateCounts::default(),
                0,
                None,
                state.daemon_control(),
            ),
        )
        .join("\n");
        assert!(strip(&confirm_frame).contains("Stop daemon?"));
        let _ = update(&mut state, AppEvent::Key(AppKey::Char('y')));
        let _ = update(
            &mut state,
            AppEvent::Backend(BackendEvent::DaemonControlFinished {
                workspace,
                action: DaemonAction::Stop,
                token: PendingToken::from_raw(2),
                result: Err(SafeError {
                    message: SafeMessage::new("stop refused"),
                    error_id: "daemon-stop-refused".to_owned(),
                }),
            }),
        );
        assert!(strip(&action_result_line(state.daemon_control())).contains("stop refused"));
    }

    fn build(version: &str, commit: &str) -> BuildIdentity {
        BuildIdentity {
            version: version.to_owned(),
            commit: commit.to_owned(),
            target: "test".to_owned(),
            artifact: String::new(),
        }
    }

    /// After an update the client is the new build while the daemon may still
    /// be the old one; the modal must name the daemon's build and the mismatch.
    #[test]
    fn the_daemon_build_is_named_and_a_mismatch_with_this_client_is_called_out() {
        let mut observed = metrics(1);
        observed.build = Some(build("4.8.5", "1111111111"));
        let client = build("4.8.8", "2222222222");
        let differing = build_line(Some(&observed), Some(&client));
        assert!(
            strip(&differing).contains("daemon v4.8.5 (1111111)  ≠ client v4.8.8 (2222222)"),
            "{differing}"
        );
        assert_ne!(strip(&differing), differing, "a mismatch is styled");

        let same = strip(&build_line(
            Some(&observed),
            Some(&observed.build.clone().unwrap()),
        ));
        assert!(same.contains("daemon v4.8.5 (1111111)"), "{same}");
        assert!(!same.contains("client"), "{same}");
        // Without this client's build there is nothing to compare against.
        assert!(!strip(&build_line(Some(&observed), None)).contains("client"));

        // An older daemon that reports no build, or no observation at all.
        assert!(strip(&build_line(Some(&metrics(1)), Some(&client))).contains("daemon build —"));
        assert!(strip(&build_line(None, None)).contains("daemon build —"));

        let frame = strip(
            &render_over(
                24,
                100,
                &vec!["background".to_owned(); 24],
                DaemonProjection {
                    client_build: Some(&client),
                    ..projection(
                        Some(&observed),
                        DaemonHealth::Ok,
                        SessionStateCounts::default(),
                        0,
                        None,
                        &DaemonControlState::default(),
                    )
                },
            )
            .join("\n"),
        );
        assert!(frame.contains("≠ client v4.8.8"), "{frame}");
    }

    #[test]
    fn missing_resume_metadata_is_visible_before_other_live_tabs() {
        let row = |id: &str, ready| AgentRuntimeRow {
            integration: Some(usagi_core::domain::agent::AgentIntegration {
                hook_observed: ready,
                mcp_observed: ready,
                resume: if ready {
                    super::ResumeEvidence::Ready
                } else {
                    super::ResumeEvidence::Unobserved
                },
            }),
            scope: "root".into(),
            runtime_id: id.into(),
            state: AgentRuntimeInventoryState::Live,
            origin: "Manual",
        };
        let rows = [row("first", true), row("second", false)];
        assert!(super::runtime_heading(Some(&rows)).contains("1/2"));
        let lines = runtime_lines(Some(&rows), 2);
        assert!(lines[0].contains("#second hook? MCP? ID? check"));
        assert!(lines[1].contains("#first hook+ MCP+ ID+ ready"));

        let crowded = [row("first", true), row("second", false), row("third", true)];
        let frame = strip(
            &render_over(
                22,
                80,
                &vec![" ".repeat(80); 22],
                projection(
                    Some(&metrics(3)),
                    DaemonHealth::Ok,
                    SessionStateCounts::default(),
                    3,
                    Some(&crowded),
                    &DaemonControlState::default(),
                ),
            )
            .join("\n"),
        );
        assert!(frame.contains("resume ready 2/3"), "{frame}");
        assert!(frame.contains("#second hook? MCP? ID? check"), "{frame}");
        assert!(frame.contains("↓ 2 more"), "{frame}");
        assert!(frame.contains("Esc: close"), "{frame}");
    }

    #[test]
    fn saturated_daemon_lists_authoritative_agent_runtimes() {
        let base = vec!["background".to_owned(); 24];
        let runtimes = vec![
            AgentRuntimeRow {
                integration: None,
                origin: "Unknown",
                scope: "root".to_owned(),
                runtime_id: "12345678".to_owned(),
                state: AgentRuntimeInventoryState::Live,
            },
            AgentRuntimeRow {
                integration: None,
                origin: "Unknown",
                scope: "review-fix".to_owned(),
                runtime_id: "abcdef01".to_owned(),
                state: AgentRuntimeInventoryState::Interrupted,
            },
        ];
        let frame = render_over(
            24,
            100,
            &base,
            projection(
                Some(&metrics(16)),
                DaemonHealth::Ok,
                SessionStateCounts {
                    running: 3,
                    waiting: 1,
                    failed: 2,
                },
                8,
                Some(&runtimes),
                &DaemonControlState::default(),
            ),
        )
        .join("\n");
        let plain = strip(&frame);
        assert!(plain.contains("Daemon"));
        assert!(plain.contains("Lifecycle actions (non-force)"));
        assert!(plain.contains("Start"));
        assert!(plain.contains("Restart"));
        assert!(plain.contains("Stop"));
        assert!(plain.contains("16/16  saturated"));
        assert!(plain.contains("root  [Unknown]  live  #12345678"));
        assert!(plain.contains("review-fix  [Unknown]  interrupted  #abcdef01"));
        assert!(!plain.contains("means Agent runtimes"));
        assert!(plain.contains("Sessions 8   running 3   waiting 1   failed 2"));
    }

    #[test]
    fn unavailable_and_unhealthy_observations_are_explicit_and_tiny_safe() {
        let base = vec!["background".to_owned(); 4];
        let unavailable = render_over(
            24,
            80,
            &vec!["background".to_owned(); 24],
            projection(
                None,
                DaemonHealth::Ok,
                SessionStateCounts::default(),
                0,
                None,
                &DaemonControlState::default(),
            ),
        )
        .join("\n");
        assert!(unavailable.contains("waiting for daemon observation"));
        assert!(unavailable.contains("unreported"));
        assert!(unavailable.contains("waiting for Agent inventory"));

        let tiny = render_over(
            4,
            5,
            &base,
            projection(
                Some(&metrics(1)),
                DaemonHealth::Danger(HealthReason::DaemonUnresponsive),
                SessionStateCounts::default(),
                0,
                None,
                &DaemonControlState::default(),
            ),
        );
        assert_eq!(tiny.len(), 4);
        assert!(tiny.iter().all(|line| display_width(line) <= 5));
    }

    #[test]
    fn warning_reasons_and_non_saturated_capacity_levels_are_rendered() {
        let base = vec!["background".to_owned(); 24];
        for (reason, label) in [
            (HealthReason::MetricsStalled, "metrics stalled"),
            (
                HealthReason::TerminalOutputDropped,
                "terminal output dropping",
            ),
            (HealthReason::TerminalBackpressure, "terminal backpressure"),
            (HealthReason::PrScanIncomplete, "PR scan incomplete"),
            (
                HealthReason::MetricsUpdatesDropped,
                "metrics updates dropping",
            ),
            (
                HealthReason::BackgroundWorkerStopped,
                "background worker stopped",
            ),
        ] {
            let frame = strip(
                &render_over(
                    24,
                    100,
                    &base,
                    projection(
                        Some(&metrics(1)),
                        DaemonHealth::Warning(reason),
                        SessionStateCounts::default(),
                        0,
                        None,
                        &DaemonControlState::default(),
                    ),
                )
                .join("\n"),
            );
            assert!(frame.contains(label));
            assert!(frame.contains("1/16"));
        }

        let busy = strip(
            &render_over(
                24,
                100,
                &base,
                projection(
                    Some(&metrics(12)),
                    DaemonHealth::Ok,
                    SessionStateCounts::default(),
                    0,
                    Some(&[]),
                    &DaemonControlState::default(),
                ),
            )
            .join("\n"),
        );
        assert!(busy.contains("12/16"));
        assert!(!busy.contains("saturated"));
    }

    #[test]
    fn runtime_rows_cover_every_state_and_bound_the_visible_inventory() {
        let rows = [
            (AgentRuntimeInventoryState::Reserved, "reserved"),
            (AgentRuntimeInventoryState::Live, "live"),
            (AgentRuntimeInventoryState::Sleeping, "sleeping"),
            (AgentRuntimeInventoryState::Interrupted, "interrupted"),
            (AgentRuntimeInventoryState::Exited, "exited"),
            (AgentRuntimeInventoryState::Reclaimed, "reclaimed"),
            (AgentRuntimeInventoryState::Unavailable, "unavailable"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (state, _))| AgentRuntimeRow {
            integration: None,
            origin: "Unknown",
            scope: format!("scope-{index}"),
            runtime_id: format!("runtime-{index}"),
            state,
        })
        .collect::<Vec<_>>();

        let all = strip(&runtime_lines(Some(&rows), rows.len()).join("\n"));
        for (_, label) in [
            (AgentRuntimeInventoryState::Reserved, "reserved"),
            (AgentRuntimeInventoryState::Live, "live"),
            (AgentRuntimeInventoryState::Sleeping, "sleeping"),
            (AgentRuntimeInventoryState::Interrupted, "interrupted"),
            (AgentRuntimeInventoryState::Exited, "exited"),
            (AgentRuntimeInventoryState::Reclaimed, "reclaimed"),
            (AgentRuntimeInventoryState::Unavailable, "unavailable"),
        ] {
            assert!(all.contains(label));
        }

        let bounded = strip(&runtime_lines(Some(&rows), 3).join("\n"));
        assert!(bounded.contains("scope-0"));
        assert!(bounded.contains("scope-1"));
        assert!(bounded.contains("↓ 5 more"));
        assert!(!bounded.contains("scope-2"));
        assert_eq!(runtime_lines(Some(&rows), 0), [] as [String; 0]);

        let control = DaemonControlState::default();
        let short = strip(
            &render_over(
                14,
                80,
                &vec![" ".repeat(80); 14],
                projection(
                    Some(&metrics(2)),
                    DaemonHealth::Ok,
                    SessionStateCounts::default(),
                    1,
                    Some(&rows),
                    &control,
                ),
            )
            .join("\n"),
        );
        assert!(short.contains("Start"));
        assert!(short.contains("Esc: close"));

        let compact_danger = strip(
            &render_over(
                11,
                80,
                &vec![" ".repeat(80); 11],
                projection(
                    Some(&metrics(2)),
                    DaemonHealth::Danger(HealthReason::DaemonUnresponsive),
                    SessionStateCounts::default(),
                    1,
                    Some(&rows),
                    &control,
                ),
            )
            .join("\n"),
        );
        assert!(compact_danger.contains("daemon unresponsive"));
        assert!(compact_danger.contains("Start"));
        assert!(compact_danger.contains("Esc: close"));
    }
}
