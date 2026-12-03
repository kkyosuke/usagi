//! Bounded resident worker for Home Git diff requests.
//!
//! Mirrors `preview_pump`: the render thread only replaces the single pending
//! request and drains the single latest completion. Slow Git work stays off the
//! frame loop, and a newer request or cancellation fences out stale results.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use usagi_core::domain::id::RequestId;
use usagi_tui::usecase::application::controller::{DiffDocument, DiffMode, Target};

use super::diff_viewer::DiffViewerError;
use super::preview_authority::PreviewAuthority;

pub(crate) type DiffFetcher =
    Box<dyn FnMut(&Path, DiffMode) -> Result<DiffDocument, DiffViewerError> + Send>;

#[derive(Debug)]
pub(crate) struct DiffCompletion {
    pub(crate) target: Target,
    pub(crate) request_id: RequestId,
    pub(crate) result: Result<DiffDocument, DiffViewerError>,
}

struct DiffJob {
    generation: u64,
    target: Target,
    request_id: RequestId,
    mode: DiffMode,
    root: PathBuf,
}

#[derive(Default)]
struct DiffState {
    generation: u64,
    pending: Option<DiffJob>,
    completed: Option<DiffCompletion>,
    stopped: bool,
}

struct Shared {
    state: Mutex<DiffState>,
    signal: Condvar,
}

fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, DiffState> {
    shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One resident, coalescing Git diff lane bounded to one pending request and
/// one completion regardless of input rate.
pub(crate) struct DiffPump {
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

impl DiffPump {
    pub(crate) fn spawn(mut fetch: DiffFetcher, mut authority: Box<dyn PreviewAuthority>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(DiffState::default()),
            signal: Condvar::new(),
        });
        let worker = Arc::clone(&shared);
        let handle = std::thread::spawn(move || {
            loop {
                let job = {
                    let mut state = lock(&worker);
                    while state.pending.is_none() && !state.stopped {
                        state = worker
                            .signal
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    if state.stopped {
                        return;
                    }
                    state.pending.take().expect("pending diff job")
                };
                let result = authority
                    .validate(job.target, &job.root)
                    .map_err(|_| DiffViewerError::ScopeUnavailable)
                    .and_then(|()| {
                        let doc = fetch(&job.root, job.mode)?;
                        authority
                            .validate(job.target, &job.root)
                            .map_err(|_| DiffViewerError::ScopeUnavailable)?;
                        Ok(doc)
                    });
                let mut state = lock(&worker);
                if state.generation == job.generation && !state.stopped {
                    state.completed = Some(DiffCompletion {
                        target: job.target,
                        request_id: job.request_id,
                        result,
                    });
                }
            }
        });
        Self {
            shared,
            handle: Some(handle),
        }
    }

    pub(crate) fn request(
        &self,
        target: Target,
        request_id: RequestId,
        mode: DiffMode,
        root: PathBuf,
    ) {
        let mut state = lock(&self.shared);
        state.generation = state.generation.wrapping_add(1);
        state.pending = Some(DiffJob {
            generation: state.generation,
            target,
            request_id,
            mode,
            root,
        });
        state.completed = None;
        drop(state);
        self.shared.signal.notify_one();
    }

    pub(crate) fn cancel(&self) {
        let mut state = lock(&self.shared);
        state.generation = state.generation.wrapping_add(1);
        state.pending = None;
        state.completed = None;
    }

    pub(crate) fn take(&self) -> Option<DiffCompletion> {
        lock(&self.shared).completed.take()
    }
}

impl Drop for DiffPump {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.shared);
            state.stopped = true;
            state.pending = None;
            state.completed = None;
        }
        self.shared.signal.notify_one();
        let handle = self
            .handle
            .take()
            .expect("worker handle is present until drop");
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use usagi_core::domain::id::WorkspaceId;

    use super::*;
    use crate::runtime::file_preview::FilePreviewError;

    struct RejectAuthority;
    impl PreviewAuthority for RejectAuthority {
        fn validate(&mut self, _: Target, _: &Path) -> Result<(), FilePreviewError> {
            Err(FilePreviewError::ScopeUnavailable)
        }
    }

    struct RevokeAfterFetchAuthority {
        calls: usize,
    }

    impl PreviewAuthority for RevokeAfterFetchAuthority {
        fn validate(&mut self, _: Target, _: &Path) -> Result<(), FilePreviewError> {
            self.calls += 1;
            if self.calls == 1 {
                Ok(())
            } else {
                Err(FilePreviewError::ScopeUnavailable)
            }
        }
    }

    fn stub_fetch(root: &Path, mode: DiffMode) -> Result<DiffDocument, DiffViewerError> {
        if root == Path::new("/fail") {
            Err(DiffViewerError::TooLarge)
        } else {
            Ok(empty_doc(mode, "stub"))
        }
    }

    fn take_until(pump: &DiffPump) -> DiffCompletion {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(completion) = pump.take() {
                return completion;
            }
            assert!(Instant::now() < deadline, "diff worker did not complete");
            std::thread::yield_now();
        }
    }

    fn empty_doc(mode: DiffMode, base: &str) -> DiffDocument {
        DiffDocument {
            mode,
            base_label: base.to_owned(),
            files: Vec::new(),
            truncated: false,
        }
    }

    struct DropSignal(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn request_runs_off_thread_and_fences_authority_and_cancellations() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_signal = DropSignal(Arc::clone(&worker_dropped));
        let mut calls = 0;
        let pump = DiffPump::spawn(
            Box::new(move |root, mode| {
                let _keep = &drop_signal;
                calls += 1;
                if calls <= 2 {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
                let doc = empty_doc(mode, &root.display().to_string());
                let _ = finished_tx.send(calls);
                Ok(doc)
            }),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        // Let the worker park in the idle condvar wait before any request arrives.
        std::thread::sleep(Duration::from_millis(15));

        let target = Target::Root(WorkspaceId::new());
        // Standalone cancel() discards an in-flight completion without a follow-up request.
        let cancelled = RequestId::new();
        pump.request(
            target,
            cancelled,
            DiffMode::WorkingTree,
            PathBuf::from("/cancel"),
        );
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        pump.cancel();
        release_tx.send(()).unwrap();
        assert_eq!(finished_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 1);
        std::thread::sleep(Duration::from_millis(15));
        assert!(pump.take().is_none());

        let first = RequestId::new();
        let second = RequestId::new();
        pump.request(target, first, DiffMode::WorkingTree, PathBuf::from("/one"));
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // Cancel and replace while the job is still in flight.
        pump.cancel();
        pump.request(target, second, DiffMode::VsBase, PathBuf::from("/two"));
        release_tx.send(()).unwrap();

        let completion = take_until(&pump);
        assert_eq!(completion.target, target);
        assert_eq!(completion.request_id, second);
        let doc = completion.result.expect("second diff completed");
        assert_eq!(doc.mode, DiffMode::VsBase);
        assert_eq!(doc.base_label, "/two");
        assert!(pump.take().is_none());

        // Dropping the pump signals and joins the background worker cleanly.
        assert!(!worker_dropped.load(std::sync::atomic::Ordering::SeqCst));
        drop(pump);
        assert!(worker_dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn authority_failures_and_fetcher_errors_propagate_cleanly() {
        let target = Target::Root(WorkspaceId::new());

        // Rejected authority maps cleanly to ScopeUnavailable without invoking fetcher.
        let rejected = DiffPump::spawn(Box::new(stub_fetch), Box::new(RejectAuthority));
        let req = RequestId::new();
        rejected.request(target, req, DiffMode::WorkingTree, PathBuf::from("/bad"));
        let res = take_until(&rejected);
        assert_eq!(res.request_id, req);
        assert_eq!(res.result, Err(DiffViewerError::ScopeUnavailable));

        // Fetcher failure propagates through the worker cleanly.
        let failing = DiffPump::spawn(
            Box::new(stub_fetch),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let fail_id = RequestId::new();
        failing.request(
            target,
            fail_id,
            DiffMode::WorkingTree,
            PathBuf::from("/fail"),
        );
        let fail_completion = take_until(&failing);
        assert_eq!(fail_completion.request_id, fail_id);
        assert_eq!(fail_completion.result, Err(DiffViewerError::TooLarge));

        // Revocation after fetch completes also fails closed as ScopeUnavailable.
        let revoked = DiffPump::spawn(
            Box::new(stub_fetch),
            Box::new(RevokeAfterFetchAuthority { calls: 0 }),
        );
        let revoked_id = RequestId::new();
        revoked.request(
            target,
            revoked_id,
            DiffMode::WorkingTree,
            PathBuf::from("/revoked"),
        );
        let revoked_completion = take_until(&revoked);
        assert_eq!(revoked_completion.request_id, revoked_id);
        assert_eq!(
            revoked_completion.result,
            Err(DiffViewerError::ScopeUnavailable)
        );
    }
}
