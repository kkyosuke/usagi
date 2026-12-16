//! Bounded Artifact actions with filesystem copies off the render thread.

use std::path::PathBuf;
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;

use usagi_core::domain::id::RequestId;
use usagi_tui::usecase::application::controller::{
    AppEvent, ArtifactAction, ArtifactOpenOutcome, BackendEvent, PreviewFileFilter, SafeError,
    SafeMessage, Target,
};
use usagi_tui::usecase::application::daemon_backend::Completions;

use super::file_preview::{
    artifact_copy_path, artifact_open_view, complete_save_directory, stage_artifact_save,
};
use super::preview_authority::PreviewAuthority;
use usagi_tui::usecase::application::terminal_selection::ClipboardPort;

/// Native helpers run on this worker and report exit or bounded uncertainty.
pub(crate) trait ArtifactViewer: Send {
    fn open(&mut self, path: &str) -> Result<ArtifactOpenOutcome, String>;
}

pub(crate) struct Request {
    pub action: ArtifactAction,
    pub root: PathBuf,
    pub target: Target,
    pub id: RequestId,
    pub path: String,
    pub filter: PreviewFileFilter,
    pub completions: Completions,
}

/// One active request and one queued request; every request reports a fenced result.
pub(crate) struct ArtifactOpener {
    sender: Option<SyncSender<Request>>,
    worker: Option<JoinHandle<()>>,
}

impl ArtifactOpener {
    pub(crate) fn spawn(
        mut browser: Box<dyn ArtifactViewer>,
        mut authority: Box<dyn PreviewAuthority>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            while let Ok(request) = receiver.recv() {
                dispatch(
                    &request,
                    &mut *browser,
                    &mut *authority,
                    &mut super::clipboard::PlatformClipboard,
                );
            }
        });
        Self {
            sender: Some(sender),
            worker: Some(worker),
        }
    }

    pub(crate) fn request(&self, request: Request) {
        if let Err(mpsc::TrySendError::Full(request) | mpsc::TrySendError::Disconnected(request)) =
            self.sender.as_ref().unwrap().try_send(request)
        {
            finish(
                &request,
                Err(SafeError {
                    message: SafeMessage::new("Artifact viewer is busy or unavailable. Try again."),
                    error_id: "artifact-viewer-busy".into(),
                }),
            );
        }
    }
}

fn finish(request: &Request, result: Result<ArtifactOpenOutcome, SafeError>) {
    request
        .completions
        .emit(AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
            target: request.target,
            request_id: request.id,
            path: request.path.clone(),
            filter: request.filter,
            result,
        }));
}

fn dispatch(
    request: &Request,
    browser: &mut dyn ArtifactViewer,
    authority: &mut dyn PreviewAuthority,
    clipboard: &mut dyn ClipboardPort,
) {
    let result = perform(request, browser, authority, clipboard);
    finish(request, result);
}

fn perform(
    request: &Request,
    browser: &mut dyn ArtifactViewer,
    authority: &mut dyn PreviewAuthority,
    clipboard: &mut dyn ClipboardPort,
) -> Result<ArtifactOpenOutcome, SafeError> {
    let mut validate = || {
        authority
            .validate(request.target, &request.root)
            .map_err(preview_error)
    };
    validate()?;
    match &request.action {
        ArtifactAction::CompleteDirectory(input) => {
            let names = complete_save_directory(input, dirs::home_dir()).map_err(preview_error)?;
            validate()?;
            Ok(ArtifactOpenOutcome::Directories(names))
        }
        ArtifactAction::SaveTo(folder) => {
            let save = stage_artifact_save(&request.root, &request.path, request.filter, folder)
                .map_err(preview_error)?;
            validate()?;
            save.publish().map_err(preview_error)?;
            Ok(ArtifactOpenOutcome::Saved)
        }
        ArtifactAction::CopyPath => {
            let path = artifact_copy_path(&request.root, &request.path, request.filter)
                .map_err(preview_error)?;
            validate()?;
            clipboard.write_text(&path).map_err(|_| SafeError {
                message: SafeMessage::new("Could not copy the artifact path."),
                error_id: "artifact-clipboard".into(),
            })?;
            Ok(ArtifactOpenOutcome::PathCopied)
        }
        ArtifactAction::Open => {
            let view = artifact_open_view(&request.root, &request.path, request.filter)
                .map_err(preview_error)?;
            validate()?;
            let outcome = browser
                .open(&view.path().to_string_lossy())
                .map_err(|_| SafeError {
                    message: SafeMessage::new("Could not open this artifact in an external app."),
                    error_id: "artifact-viewer-open".into(),
                })?;
            view.retain();
            Ok(outcome)
        }
    }
}

fn preview_error(error: super::file_preview::FilePreviewError) -> SafeError {
    SafeError {
        message: SafeMessage::new(error.message()),
        error_id: error.error_id().into(),
    }
}

impl Drop for ArtifactOpener {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Duration;

    use super::*;

    struct Browser {
        opened: Sender<PathBuf>,
        release: Option<Receiver<()>>,
        fail: bool,
    }

    impl ArtifactViewer for Browser {
        fn open(&mut self, path: &str) -> Result<ArtifactOpenOutcome, String> {
            self.opened.send(PathBuf::from(path)).unwrap();
            if let Some(release) = &self.release {
                release.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            if self.fail {
                Err("unavailable".into())
            } else {
                Ok(ArtifactOpenOutcome::Sent)
            }
        }
    }

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("artifacts")).unwrap();
        fs::write(root.path().join("artifacts/report.md"), "report").unwrap();
        root
    }

    fn request(opener: &ArtifactOpener, root: &Path, path: &str) -> Receiver<AppEvent> {
        let (completions, events) = Completions::channel();
        opener.request(Request {
            root: root.to_path_buf(),
            target: Target::Session(usagi_core::domain::id::SessionId::new()),
            id: RequestId::new(),
            path: path.into(),
            filter: PreviewFileFilter::Artifacts,
            action: ArtifactAction::Open,
            completions,
        });
        events
    }

    #[derive(Default)]
    struct Clipboard {
        writes: Vec<String>,
        fail: bool,
    }

    impl ClipboardPort for Clipboard {
        fn write_text(&mut self, text: &str) -> Result<(), String> {
            if self.fail {
                return Err("private helper diagnostic".into());
            }
            self.writes.push(text.into());
            Ok(())
        }
    }

    #[test]
    fn copy_rechecks_the_published_path_and_authority_before_writing() {
        use crate::runtime::preview_authority::AllowPreview;
        let root = fixture();
        let (opened, views) = mpsc::channel();
        let mut browser = Browser {
            opened,
            release: None,
            fail: false,
        };
        let mut clipboard = Clipboard::default();
        let (completions, _) = Completions::channel();
        let mut request = Request {
            root: root.path().to_owned(),
            target: Target::Session(usagi_core::domain::id::SessionId::new()),
            id: RequestId::new(),
            path: "artifacts/report.md".into(),
            filter: PreviewFileFilter::Artifacts,
            action: ArtifactAction::CopyPath,
            completions,
        };
        let mut copy =
            |request: &Request, authority: &mut dyn PreviewAuthority, clipboard: &mut Clipboard| {
                perform(request, &mut browser, authority, clipboard)
            };
        assert_eq!(
            copy(&request, &mut AllowPreview, &mut clipboard),
            Ok(ArtifactOpenOutcome::PathCopied)
        );
        assert_eq!(
            clipboard.writes,
            [root
                .path()
                .canonicalize()
                .unwrap()
                .join(&request.path)
                .to_str()
                .unwrap()]
        );
        clipboard.fail = true;
        let error = copy(&request, &mut AllowPreview, &mut clipboard).unwrap_err();
        assert_eq!(error.error_id, "artifact-clipboard");
        assert!(!error.message.as_str().contains("private"));
        clipboard.fail = false;
        let mut revoked = Revoked {
            checks: 0,
            deny_at: 2,
        };
        assert_eq!(
            copy(&request, &mut revoked, &mut clipboard)
                .unwrap_err()
                .error_id,
            "preview-scope"
        );
        fs::write(root.path().join("artifacts/.index.json"), "[]").unwrap();
        assert_eq!(
            copy(&request, &mut AllowPreview, &mut clipboard)
                .unwrap_err()
                .error_id,
            "preview-file"
        );
        request.path = "artifacts/../outside.md".into();
        assert!(copy(&request, &mut AllowPreview, &mut clipboard).is_err());
        request.path = "artifacts/missing.md".into();
        assert!(copy(&request, &mut AllowPreview, &mut clipboard).is_err());
        assert_eq!(clipboard.writes.len(), 1);
        assert!(views.try_recv().is_err());
    }

    #[test]
    fn save_exports_one_binary_after_revalidation_without_clobbering_or_opening_it() {
        use crate::runtime::preview_authority::AllowPreview;
        let root = fixture();
        let output = tempfile::tempdir().unwrap();
        let folder = output.path().join("保存 先");
        fs::create_dir(&folder).unwrap();
        let relative = "artifacts/data/写真 1.png";
        let source = root.path().join(relative);
        fs::create_dir(source.parent().unwrap()).unwrap();
        let bytes = [0, 1, 255, 0, 128];
        fs::write(&source, bytes).unwrap();
        let (opened, views) = mpsc::channel();
        let mut browser = Browser {
            opened,
            release: None,
            fail: false,
        };
        let mut clipboard = Clipboard::default();
        let (completions, _) = Completions::channel();
        let mut request = Request {
            root: root.path().to_owned(),
            target: Target::Session(usagi_core::domain::id::SessionId::new()),
            id: RequestId::new(),
            path: relative.into(),
            filter: PreviewFileFilter::Artifacts,
            action: ArtifactAction::CompleteDirectory(format!("{}/保", output.path().display())),
            completions,
        };
        let mut run = |request: &Request, authority: &mut dyn PreviewAuthority| {
            perform(request, &mut browser, authority, &mut clipboard)
        };
        assert_eq!(
            run(&request, &mut AllowPreview),
            Ok(ArtifactOpenOutcome::Directories(vec!["保存 先".to_owned()]))
        );
        let mut revoked = Revoked {
            checks: 0,
            deny_at: 2,
        };
        assert_eq!(
            run(&request, &mut revoked).unwrap_err().error_id,
            "preview-scope"
        );
        request.action = ArtifactAction::SaveTo(folder.to_str().unwrap().into());
        for deny_at in [1, 2] {
            let mut revoked = Revoked { checks: 0, deny_at };
            assert_eq!(
                run(&request, &mut revoked).unwrap_err().error_id,
                "preview-scope"
            );
            assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        }
        assert_eq!(
            run(&request, &mut AllowPreview),
            Ok(ArtifactOpenOutcome::Saved)
        );
        assert_eq!(fs::read(&source).unwrap(), bytes);
        fs::write(&source, "new content").unwrap();
        assert_eq!(
            run(&request, &mut AllowPreview).unwrap_err().error_id,
            "preview-save-exists"
        );
        assert_eq!(fs::read(folder.join("写真 1.png")).unwrap(), bytes);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert_eq!(clipboard.writes, [] as [String; 0]);
        assert!(views.try_recv().is_err());
    }

    #[test]
    fn copy_workspace_paths_preserves_the_session_or_archive_and_unicode() {
        let root = tempfile::tempdir().unwrap();
        for relative in [
            "artifacts/考察 1.pdf",
            ".usagi/sessions/one/artifacts/report.md",
            ".usagi/artifacts/one/00000000-0000-0000-0000-000000000000/report.md",
        ] {
            let file = root.path().join(relative);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "report").unwrap();
            assert_eq!(
                artifact_copy_path(root.path(), relative, PreviewFileFilter::AllArtifacts).unwrap(),
                file.canonicalize().unwrap().to_str().unwrap()
            );
        }
    }

    #[test]
    fn native_view_survives_helper_and_tui_lifetimes_and_source_removal() {
        let root = fixture();
        let (delivered, received) = mpsc::channel();
        let opener = ArtifactOpener::spawn(
            Box::new(Browser {
                opened: delivered,
                release: None,
                fail: false,
            }),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let events = request(&opener, root.path(), "artifacts/report.md");
        let path = received.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(opener);
        drop(root);
        assert_eq!(fs::read_to_string(&path).unwrap(), "report");
        assert!(matches!(
            events.try_recv(),
            Ok(AppEvent::Backend(BackendEvent::ArtifactOpenFinished {
                result: Ok(ArtifactOpenOutcome::Sent),
                ..
            }))
        ));
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn failures_report_results_and_discard_unopened_copies() {
        let root = fixture();
        let (delivered, received) = mpsc::channel();
        let opener = ArtifactOpener::spawn(
            Box::new(Browser {
                opened: delivered,
                release: None,
                fail: true,
            }),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let events = request(&opener, root.path(), "artifacts/report.md");
        let path = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished { result: Err(_), .. })
        ));
        let errors = request(&opener, root.path(), "artifacts/missing.md");
        assert!(matches!(
            errors.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished { result: Err(_), .. })
        ));
        drop(opener);
        assert!(!path.exists());
    }

    #[test]
    fn native_open_admission_is_bounded_and_never_blocks_the_caller() {
        let root = fixture();
        let (delivered, received) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let opener = ArtifactOpener::spawn(
            Box::new(Browser {
                opened: delivered,
                release: Some(gate),
                fail: true,
            }),
            Box::new(crate::runtime::preview_authority::AllowPreview),
        );
        let first = request(&opener, root.path(), "artifacts/report.md");
        let path = received.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = request(&opener, root.path(), "artifacts/missing.md");
        let rejected = request(&opener, root.path(), "artifacts/report.md");
        assert!(matches!(
            rejected.recv_timeout(Duration::from_secs(5)).unwrap(),
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished { result: Err(_), .. })
        ));
        release.send(()).unwrap();
        drop(opener);
        assert!(!path.exists());
        assert!(first.try_recv().is_ok());
        assert!(second.try_recv().is_ok());
    }

    #[test]
    fn a_stopped_native_worker_reports_a_notice() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let opener = ArtifactOpener {
            sender: Some(sender),
            worker: None,
        };
        let events = request(&opener, Path::new("/unused"), "artifacts/report.md");
        assert!(matches!(
            events.try_recv().unwrap(),
            AppEvent::Backend(BackendEvent::ArtifactOpenFinished { result: Err(_), .. })
        ));
    }

    struct Revoked {
        checks: usize,
        deny_at: usize,
    }

    impl PreviewAuthority for Revoked {
        fn validate(
            &mut self,
            _: Target,
            _: &Path,
        ) -> Result<(), super::super::file_preview::FilePreviewError> {
            self.checks += 1;
            if self.checks == self.deny_at {
                Err(super::super::file_preview::FilePreviewError::ScopeUnavailable)
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn revoked_targets_are_rejected_before_copying_and_before_external_dispatch() {
        for deny_at in [1, 2] {
            let root = fixture();
            let (delivered, received) = mpsc::channel();
            let opener = ArtifactOpener::spawn(
                Box::new(Browser {
                    opened: delivered,
                    release: None,
                    fail: false,
                }),
                Box::new(Revoked { checks: 0, deny_at }),
            );
            let events = request(&opener, root.path(), "artifacts/report.md");
            assert!(matches!(
                events.recv_timeout(Duration::from_secs(5)).unwrap(),
                AppEvent::Backend(BackendEvent::ArtifactOpenFinished { result: Err(error), .. })
                    if error.error_id == "preview-scope"
            ));
            drop(opener);
            assert!(received.try_recv().is_err());
        }
    }
}
