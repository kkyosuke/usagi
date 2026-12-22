//! Bounded resident worker for Home file-preview requests.

use std::path::{Path, PathBuf};

use usagi_core::domain::id::RequestId;
use usagi_tui::usecase::application::controller::{PreviewFileFilter, Target};

use super::file_preview::FilePreviewError;
use super::preview_authority::PreviewAuthority;
use super::viewer_worker::ViewerWorker;

pub(crate) use super::file_preview::PreviewPayload;

#[derive(Debug)]
pub(crate) struct PreviewCompletion {
    pub(crate) target: Target,
    pub(crate) request_id: RequestId,
    pub(crate) path: Option<String>,
    pub(crate) filter: PreviewFileFilter,
    pub(crate) result: Result<PreviewPayload, FilePreviewError>,
}

struct PreviewJob {
    target: Target,
    request_id: RequestId,
    path: Option<String>,
    filter: PreviewFileFilter,
    root: PathBuf,
}

pub(crate) struct PreviewPump(ViewerWorker<PreviewJob, PreviewCompletion>);

impl PreviewPump {
    pub(crate) fn spawn<F>(mut fetch: F, mut authority: Box<dyn PreviewAuthority>) -> Self
    where
        F: FnMut(
                &Path,
                Option<&str>,
                PreviewFileFilter,
            ) -> Result<PreviewPayload, FilePreviewError>
            + Send
            + 'static,
    {
        Self(ViewerWorker::spawn(move |job: PreviewJob| {
            let result = authority.validate(job.target, &job.root).and_then(|()| {
                let payload = fetch(&job.root, job.path.as_deref(), job.filter)?;
                authority.validate(job.target, &job.root)?;
                Ok(payload)
            });

            PreviewCompletion {
                target: job.target,
                request_id: job.request_id,
                path: job.path,
                filter: job.filter,
                result,
            }
        }))
    }

    pub(crate) fn request(
        &self,
        target: Target,
        request_id: RequestId,
        path: Option<String>,
        filter: PreviewFileFilter,
        root: PathBuf,
    ) {
        self.0.request(PreviewJob {
            target,
            request_id,
            path,
            filter,
            root,
        });
    }

    pub(crate) fn cancel(&self) {
        self.0.cancel();
    }

    pub(crate) fn take(&self) -> Option<PreviewCompletion> {
        self.0.take()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use usagi_core::domain::id::WorkspaceId;

    use super::*;

    #[test]
    fn a_request_runs_off_thread_and_returns_one_completion() {
        let pump = PreviewPump::spawn(
            |root, path, filter| {
                assert_eq!(filter, PreviewFileFilter::Tracked);
                Ok((
                    vec![root.display().to_string()],
                    Vec::new(),
                    vec![path.unwrap_or_default().to_owned()],
                    std::collections::BTreeMap::new(),
                ))
            },
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let target = Target::Root(WorkspaceId::new());
        let request_id = RequestId::new();
        pump.request(
            target,
            request_id,
            Some("README.md".to_owned()),
            PreviewFileFilter::Tracked,
            PathBuf::from("/repo"),
        );
        pump.0.wait_ready();
        let completion = pump.take().unwrap();
        assert_eq!(completion.target, target);
        assert_eq!(completion.request_id, request_id);
        assert_eq!(completion.path.as_deref(), Some("README.md"));
        assert_eq!(completion.filter, PreviewFileFilter::Tracked);
        assert_eq!(
            completion.result.unwrap(),
            (
                vec!["/repo".to_owned()],
                Vec::new(),
                vec!["README.md".to_owned()],
                std::collections::BTreeMap::new()
            )
        );
        assert!(pump.take().is_none());
    }

    #[test]
    fn a_new_request_fences_the_in_flight_result_and_coalesces_the_queue() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let timeout = Duration::from_secs(2);
        let pump = PreviewPump::spawn(
            move |_, path, _| {
                let path = path.unwrap().to_owned();
                started_tx.send(path.clone()).unwrap();
                release_rx.recv_timeout(timeout).unwrap();
                Ok((
                    Vec::new(),
                    Vec::new(),
                    vec![path],
                    std::collections::BTreeMap::new(),
                ))
            },
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let target = Target::Root(WorkspaceId::new());
        pump.request(
            target,
            RequestId::new(),
            Some("first".to_owned()),
            PreviewFileFilter::All,
            PathBuf::from("/repo"),
        );
        assert_eq!(started_rx.recv_timeout(timeout).unwrap(), "first");
        pump.request(
            target,
            RequestId::new(),
            Some("second".to_owned()),
            PreviewFileFilter::Changed,
            PathBuf::from("/repo"),
        );
        let latest_request = RequestId::new();
        pump.request(
            target,
            latest_request,
            Some("latest".to_owned()),
            PreviewFileFilter::Tracked,
            PathBuf::from("/repo"),
        );
        release_tx.send(()).unwrap();

        // The superseded request never ran, and the stale first result is
        // unavailable even while its replacement is still being fetched.
        assert_eq!(started_rx.recv_timeout(timeout).unwrap(), "latest");
        assert!(pump.take().is_none());
        release_tx.send(()).unwrap();
        pump.0.wait_ready();
        let completion = pump.take().unwrap();
        assert_eq!(completion.request_id, latest_request);
        assert_eq!(completion.path.as_deref(), Some("latest"));
        assert_eq!(completion.filter, PreviewFileFilter::Tracked);
        assert_eq!(completion.result.unwrap().2, vec!["latest"]);
    }

    #[test]
    fn replacement_and_cancellation_clear_unread_completions() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pump = PreviewPump::spawn(
            move |_, path, _| {
                if path.is_some() {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                Err(FilePreviewError::FilesUnavailable)
            },
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let target = Target::Root(WorkspaceId::new());
        let request = |path| {
            pump.request(
                target,
                RequestId::new(),
                path,
                PreviewFileFilter::All,
                PathBuf::from("/repo"),
            );
        };
        request(None);
        pump.0.wait_ready();
        request(Some("new".to_owned()));
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(pump.take().is_none());
        release_tx.send(()).unwrap();
        pump.0.wait_ready();
        pump.cancel();
        assert!(pump.take().is_none());
    }
}
