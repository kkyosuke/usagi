use super::*;
use std::fs;
use usagi_core::domain::id::{SessionId, WorkspaceId};
use usagi_core::usecase::terminal_search::WorkspaceOutputSearch;
use usagi_tui::usecase::application::unified_search::{CurrentSession, Project};

#[derive(Default)]
struct Terminals {
    calls: Vec<(WorkspaceId, String, Option<SessionId>)>,
    mismatch: bool,
    cancel: Option<Arc<AtomicBool>>,
}
impl GardenInventoryPort for Terminals {
    fn inventory(
        &mut self,
        _: WorkspaceId,
    ) -> Result<usagi_core::domain::agent::AgentWorkspaceObservation, String> {
        unreachable!("search must not observe Agent inventory")
    }
    fn search_terminal_output(
        &mut self,
        workspace: WorkspaceId,
        query: &str,
        session: Option<SessionId>,
    ) -> Result<WorkspaceOutputSearch, String> {
        self.calls.push((workspace, query.into(), session));
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
        }
        Ok(WorkspaceOutputSearch {
            workspace,
            query: query.into(),
            session: if self.mismatch { None } else { session },
            terminals: vec![],
            omitted_terminals: 0,
        })
    }
}
fn query(root: &Path) -> Query {
    Query {
        text: "report".into(),
        scope: Scope::All,
        projects: vec![Project {
            workspace: WorkspaceId::new(),
            root: root.into(),
        }],
        current: None,
    }
}
fn file(root: &Path, path: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "body").unwrap();
}

#[test]
fn artifact_search_respects_curated_reports_and_legacy_work_file_exclusions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for path in [
        "artifacts/workspace-member-removal/report.html",
        "artifacts/assets/report.png",
        "artifacts/report.log",
        ".usagi/sessions/one/artifacts/report.html",
        ".usagi/sessions/one/artifacts/report-draft.md",
        ".usagi/sessions/one/artifacts/assets/report.png",
        ".usagi/sessions/two/artifacts/report.md",
        ".usagi/sessions/two/artifacts/report.log",
        ".usagi/sessions/two/artifacts/report.ts",
        ".usagi/sessions/two/artifacts/report-metrics.json",
    ] {
        file(root, path);
    }
    fs::write(
        root.join(".usagi/sessions/one/artifacts/.index.json"),
        r#"["report.html"]"#,
    )
    .unwrap();
    let mut port = UnifiedSearch::new(root, Box::<Terminals>::default());
    let mut query = query(root);
    query.scope = Scope::Artifact;
    let result = port.search(&query, Arc::default());
    assert_eq!(result.errors, [] as [std::string::String; 0]);
    let paths = result
        .artifacts
        .iter()
        .map(|entry| entry.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths.len(), 3);
    assert!(paths.contains(&"artifacts/workspace-member-removal/report.html"));
    assert!(
        result
            .artifacts
            .iter()
            .all(|entry| entry.target == Target::Root(query.projects[0].workspace))
    );
    assert!(paths.contains(&".usagi/sessions/one/artifacts/report.html"));
    assert!(paths.contains(&".usagi/sessions/two/artifacts/report.md"));
}

#[test]
fn unified_search_combines_sources_and_isolates_current_session_before_project_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    file(root, ".usagi/sessions/one/artifacts/report.txt");
    file(root, ".usagi/sessions/two/artifacts/report.txt");
    file(
        root,
        ".usagi/artifacts/one/00000000-0000-0000-0000-000000000001/report.txt",
    );
    file(root, "report-secret.txt");
    let mut port = UnifiedSearch::new(root, Box::<Terminals>::default());
    let mut query = query(root);
    let result = port.search(&query, Arc::default());
    assert_eq!(result.artifacts.len(), 3);
    assert_eq!(result.outputs.len(), 1);
    assert_eq!(result.errors, [] as [std::string::String; 0]);
    assert!(
        result
            .artifacts
            .iter()
            .all(|file| file.target == Target::Root(query.projects[0].workspace))
    );
    query.scope = Scope::Terminal;
    assert_eq!(
        port.search(&query, Arc::default()).artifacts,
        [] as [usagi_tui::usecase::application::unified_search::Artifact; 0]
    );
    query.scope = Scope::Artifact;
    assert_eq!(
        port.search(&query, Arc::default()).outputs,
        [] as [(
            usagi_core::domain::id::WorkspaceId,
            std::result::Result<
                usagi_core::usecase::terminal_search::WorkspaceOutputSearch,
                std::string::String,
            >
        ); 0]
    );
    query.text = "missing".into();
    assert_eq!(
        port.search(&query, Arc::default()).artifacts,
        [] as [usagi_tui::usecase::application::unified_search::Artifact; 0]
    );
    query.text = "report".into();
    query.scope = Scope::CurrentSession;
    assert_eq!(port.search(&query, Arc::default()).errors.len(), 1);
    let current = CurrentSession {
        workspace: query.projects[0].workspace,
        session: SessionId::new(),
        root: root.join(".usagi/sessions/one"),
    };
    query.current = Some(current.clone());
    for _ in 0..=PROJECT_LIMIT {
        query.projects.insert(
            0,
            Project {
                workspace: WorkspaceId::new(),
                root: root.into(),
            },
        );
    }
    let result = port.search(&query, Arc::default());
    assert_eq!(result.omitted, 0);
    assert_eq!(result.artifacts.len(), 1);
    assert_eq!(result.artifacts[0].path, "artifacts/report.txt");
    assert_eq!(result.artifacts[0].target, Target::Session(current.session));
    assert_eq!(
        result.outputs[0].1.as_ref().unwrap().session,
        Some(current.session)
    );
    port.terminals = Box::new(Terminals {
        mismatch: true,
        ..Terminals::default()
    });
    assert!(port.search(&query, Arc::default()).outputs[0].1.is_err());
    query.scope = Scope::Terminal;
    assert_eq!(port.search(&query, Arc::default()).omitted, 2);
    assert!(port.read("../secret").is_err());
}

#[test]
fn unified_search_bounds_artifacts_reports_errors_and_cancels_between_sources() {
    let tmp = tempfile::tempdir().unwrap();
    for index in 0..RESULT_LIMIT + 2 {
        file(
            tmp.path(),
            &format!(".usagi/sessions/s/artifacts/report-{index}.txt"),
        );
    }
    let mut port = UnifiedSearch::new(tmp.path(), Box::<Terminals>::default());
    let mut query = query(tmp.path());
    query.scope = Scope::Artifact;
    query.text.clear();
    let result = port.search(&query, Arc::default());
    assert_eq!(result.artifacts.len(), RESULT_LIMIT);
    assert_eq!(result.omitted, 2);
    assert_eq!(
        port.search(&query, Arc::new(AtomicBool::new(true))),
        Results::default()
    );
    std::os::unix::fs::symlink(
        tmp.path().join("secret"),
        tmp.path().join(".usagi/sessions/s/artifacts/link"),
    )
    .unwrap();
    assert_eq!(port.search(&query, Arc::default()).errors.len(), 1);
    query.scope = Scope::All;
    query.text = "report".into();
    let cancelled = Arc::new(AtomicBool::new(false));
    port.terminals = Box::new(Terminals {
        cancel: Some(cancelled.clone()),
        ..Terminals::default()
    });
    assert_eq!(port.search(&query, cancelled), Results::default());
    // The workspace-local knowledge reader must also stay idle when the project
    // inventory is empty and the request has already been cancelled.
    query.projects.clear();
    assert_eq!(
        port.search(&query, Arc::new(AtomicBool::new(true))),
        Results::default()
    );
    assert!(!tmp.path().join(".usagi/memory/index.json").exists());
}

#[test]
fn unified_search_cancels_knowledge_lock_wait_and_joins_without_partial_results() {
    use std::sync::mpsc;
    use std::time::Duration;
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join(".usagi/memory");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("report.md"), "---\nname: report\ntitle: Report\ntype: project\ncreated_at: 2026-10-20T00:00:00Z\nupdated_at: 2026-10-20T00:00:00Z\n---\nreport\n").unwrap();
    // A pending derived repair makes the read wait for the store lock.
    fs::write(store.join(".derived-dirty"), "repair").unwrap();
    let held =
        usagi_core::infrastructure::persistence::store_lock::StoreLock::acquire(&store).unwrap();
    let mut port = UnifiedSearch::new(tmp.path(), Box::<Terminals>::default());
    let mut query = query(tmp.path());
    query.text.clear();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel = Arc::clone(&cancelled);
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = sender.send(port.search(&query, cancel));
    });
    let waiting = receiver.recv_timeout(Duration::from_millis(50));
    cancelled.store(true, Ordering::Release);
    let result = receiver.recv_timeout(Duration::from_secs(5));
    // Release and join even if a regression produced a premature result or timeout.
    drop(held);
    worker.join().unwrap();
    assert!(waiting.is_err());
    assert_eq!(result.unwrap(), Results::default());
    assert!(!tmp.path().join(".usagi/memory/index.json").exists());
}

#[test]
fn unified_search_reads_memory_preview_lines_without_the_delete_token() {
    let tmp = tempfile::tempdir().unwrap();
    let path = ".usagi/memory/report.md";
    fs::create_dir_all(tmp.path().join(".usagi/memory")).unwrap();
    let markdown = "---\nname: report\ntitle: Report\ntype: project\ncreated_at: 2026-10-20T00:00:00Z\nupdated_at: 2026-10-20T00:00:00Z\n---\nReport body\n";
    fs::write(tmp.path().join(path), markdown).unwrap();
    let mut port = UnifiedSearch::new(tmp.path(), Box::<Terminals>::default());
    let results = port.search(&query(tmp.path()), Arc::default());
    assert_eq!(results.knowledge.documents.len(), 1);
    let document = &results.knowledge.documents[0];
    assert_eq!(document.path, path);
    assert_eq!(
        port.read(&document.path).unwrap(),
        markdown.lines().collect::<Vec<_>>()
    );
}
