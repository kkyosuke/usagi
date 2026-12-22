//! Bounded resident worker for Home Git diff requests.

use std::path::{Path, PathBuf};

use usagi_core::domain::id::RequestId;
use usagi_tui::usecase::application::controller::{DiffDocument, DiffMode, Target};

use super::diff_viewer::DiffViewerError;
use super::preview_authority::PreviewAuthority;
use super::viewer_worker::ViewerWorker;

pub(crate) type DiffFetcher =
    Box<dyn FnMut(&Path, DiffMode) -> Result<DiffDocument, DiffViewerError> + Send>;

#[derive(Debug)]
pub(crate) struct DiffCompletion {
    pub(crate) target: Target,
    pub(crate) request_id: RequestId,
    pub(crate) result: Result<DiffDocument, DiffViewerError>,
}

struct DiffJob {
    target: Target,
    request_id: RequestId,
    mode: DiffMode,
    root: PathBuf,
}

pub(crate) struct DiffPump(ViewerWorker<DiffJob, DiffCompletion>);

impl DiffPump {
    pub(crate) fn spawn(mut fetch: DiffFetcher, mut authority: Box<dyn PreviewAuthority>) -> Self {
        Self(ViewerWorker::spawn(move |job: DiffJob| {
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

            DiffCompletion {
                target: job.target,
                request_id: job.request_id,
                result,
            }
        }))
    }

    pub(crate) fn request(
        &self,
        target: Target,
        request_id: RequestId,
        mode: DiffMode,
        root: PathBuf,
    ) {
        self.0.request(DiffJob {
            target,
            request_id,
            mode,
            root,
        });
    }

    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }

    pub(crate) fn take(&self) -> Option<DiffCompletion> {
        self.0.take()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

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
        pump.0.wait_ready();
        pump.take().unwrap()
    }

    fn empty_doc(mode: DiffMode, base: &str) -> DiffDocument {
        DiffDocument {
            mode,
            base_label: base.to_owned(),
            files: Vec::new(),
            truncated: false,
        }
    }

    #[test]
    fn request_runs_off_thread_and_fences_authority_and_cancellations() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pump = DiffPump::spawn(
            Box::new(move |root, mode| {
                if root == Path::new("/one") {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                Ok(empty_doc(mode, &root.display().to_string()))
            }),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );

        let target = Target::Root(WorkspaceId::new());
        // Cancel a completion that is already waiting for the render thread.
        let cancelled = RequestId::new();
        pump.request(
            target,
            cancelled,
            DiffMode::WorkingTree,
            PathBuf::from("/cancel"),
        );
        pump.0.wait_ready();
        pump.cancel();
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
        assert_eq!(started_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(pump);
        assert_eq!(started_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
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
