use super::*;
use crate::usecase::application::knowledge_search::{EditableMemory, UnavailableKnowledgeSearch};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use usagi_core::domain::memory::MemoryType;

fn document(path: &str) -> Document {
    Document {
        path: path.into(),
        title: "Sample".into(),
        detail: "project".into(),
        fingerprint: [9; 32],
    }
}

fn sample_memory(name: &str) -> EditableMemory {
    EditableMemory {
        name: name.into(),
        title: "Sample".into(),
        kind: MemoryType::Project,
        body: "body".into(),
        expected_fingerprint: None,
    }
}

struct Port {
    entered: Sender<()>,
    release: mpsc::Receiver<()>,
}
impl KnowledgeSearchPort for Port {
    fn search(&mut self, query: &str, _: Arc<AtomicBool>) -> Results {
        self.entered.send(()).unwrap();
        self.release.recv().unwrap();
        assert_ne!(query, "panic");
        Results::default()
    }
    fn read(&mut self, _: &str) -> Result<MemoryPreview, String> {
        panic!("unavailable");
    }
    fn load_memory(&mut self, path: &str, _: Arc<AtomicBool>) -> Result<EditableMemory, String> {
        assert_ne!(path, "panic");
        Ok(sample_memory("loaded"))
    }
    fn save_memory(
        &mut self,
        memory: &EditableMemory,
        overwrite: bool,
        _: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String> {
        assert_ne!(memory.name, "panic");
        Ok(EditableMemory {
            name: if overwrite {
                format!("{}-updated", memory.name)
            } else {
                memory.name.clone()
            },
            ..memory.clone()
        })
    }
    fn delete_memory(&mut self, target: &Document, _: Arc<AtomicBool>) -> Result<bool, String> {
        assert_ne!(target.path, "panic");
        Ok(true)
    }
}
#[test]
fn knowledge_search_worker_returns_port_and_contains_read_search_and_crud_panics() {
    let (entered, calls) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (sender, receiver) = mpsc::channel();
    let mut port: Box<dyn KnowledgeSearchPort> = Box::new(Port {
        entered,
        release: gate,
    });
    for query in ["normal", "panic"] {
        let job = spawn(port, (1, 2), Request::Search(query.into()), sender.clone());
        calls
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(receiver.try_recv().is_err());
        release.send(()).unwrap();
        let completion = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        drop(job);
        assert_eq!(completion.token, (1, 2));
        let Response::Search(result) = completion.response else {
            panic!()
        };
        assert_eq!(result.errors.is_empty(), query == "normal");
        port = completion.port;
    }
    let job = spawn(port, (2, 0), Request::Read("path".into()), sender.clone());
    let completion = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    drop(job);
    assert!(matches!(completion.response, Response::Read(Err(_))));
    port = completion.port;

    for (path, expect_ok) in [(".usagi/memory/a.md", true), ("panic", false)] {
        let job = spawn(port, (3, 0), Request::Load(path.into()), sender.clone());
        let completion = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        drop(job);
        let Response::Loaded(result) = completion.response else {
            panic!()
        };
        assert_eq!(result.is_ok(), expect_ok);
        port = completion.port;
    }

    for (name, overwrite, expect_name) in [
        ("note", false, Some("note")),
        ("note", true, Some("note-updated")),
        ("panic", false, None),
    ] {
        let job = spawn(
            port,
            (4, 0),
            Request::Save {
                memory: sample_memory(name),
                overwrite,
            },
            sender.clone(),
        );
        let completion = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        drop(job);
        let Response::Saved(result) = completion.response else {
            panic!()
        };
        assert_eq!(
            result.ok().map(|saved| saved.name),
            expect_name.map(str::to_owned)
        );
        port = completion.port;
    }

    for (path, expect_ok) in [(".usagi/memory/a.md", true), ("panic", false)] {
        let job = spawn(
            port,
            (5, 0),
            Request::Delete(document(path)),
            sender.clone(),
        );
        let completion = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        drop(job);
        let Response::Deleted(result) = completion.response else {
            panic!()
        };
        assert_eq!(
            result,
            if expect_ok {
                Ok(true)
            } else {
                Err("Failed to delete memory".into())
            }
        );
        port = completion.port;
    }
    drop(port);
}

#[test]
fn unavailable_knowledge_search_port_reports_errors_for_all_operations() {
    let mut fallback = UnavailableKnowledgeSearch;
    assert_eq!(fallback.search("", Arc::default()).errors.len(), 1);
    assert!(fallback.read("missing").is_err());
    assert!(fallback.load_memory("missing", Arc::default()).is_err());
    assert!(
        fallback
            .save_memory(&sample_memory("a"), false, Arc::default())
            .is_err()
    );
    assert!(
        fallback
            .delete_memory(&document("missing"), Arc::default())
            .is_err()
    );
}

struct CancellablePort {
    finished: Arc<AtomicBool>,
}
impl KnowledgeSearchPort for CancellablePort {
    fn search(&mut self, _: &str, cancelled: Arc<AtomicBool>) -> Results {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cancelled.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        self.finished
            .store(cancelled.load(Ordering::Acquire), Ordering::Release);
        Results::default()
    }
    fn read(&mut self, _: &str) -> Result<MemoryPreview, String> {
        unreachable!("this fixture only searches")
    }
    fn load_memory(&mut self, _: &str, _: Arc<AtomicBool>) -> Result<EditableMemory, String> {
        unreachable!("this fixture only searches")
    }
    fn save_memory(
        &mut self,
        _: &EditableMemory,
        _: bool,
        _: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String> {
        unreachable!("this fixture only searches")
    }
    fn delete_memory(&mut self, _: &Document, _: Arc<AtomicBool>) -> Result<bool, String> {
        unreachable!("this fixture only searches")
    }
}

#[test]
fn knowledge_search_worker_cancels_stale_queries_close_and_drop_then_joins() {
    for target in [Some(Some((1, 1))), Some(None), None] {
        let finished = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let job = spawn(
            Box::new(CancellablePort {
                finished: Arc::clone(&finished),
            }),
            (1, 0),
            Request::Search("query".into()),
            sender,
        );
        job.cancel_unless_current(Some((1, 0)));
        if let Some(target) = target {
            job.cancel_unless_current(target);
        }
        drop(job);
        assert!(
            finished.load(Ordering::Acquire),
            "drop must cancel and join the worker"
        );
        assert_eq!(receiver.try_recv().unwrap().token, (1, 0));
    }
}

#[test]
fn request_and_editable_memory_derive_debug_clone_and_eq() {
    let mem = sample_memory("demo");
    let mem_clone = mem.clone();
    assert_eq!(mem, mem_clone);
    assert!(format!("{mem:?}").contains("demo"));

    let requests = [
        Request::Search("q".into()),
        Request::Read(".usagi/memory/demo.md".into()),
        Request::Load(".usagi/memory/demo.md".into()),
        Request::Save {
            memory: mem,
            overwrite: true,
        },
        Request::Delete(document(".usagi/memory/demo.md")),
    ];
    for request in &requests {
        assert_eq!(request.clone(), *request);
        assert_ne!(format!("{request:?}"), "");
    }
    assert_ne!(requests[0], requests[1]);
}
