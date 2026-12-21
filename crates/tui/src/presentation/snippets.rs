//! One background prompt-snippet worker, returned to the frame loop after each request.

pub(super) use super::background_job::SearchJob as Job;
use crate::usecase::application::snippets::{PromptSnippetPort, SnippetSaveError};
use std::sync::mpsc::Sender;
use usagi_core::domain::prompt_snippet::{
    EffectiveSnippetCatalog, SnippetDefinition, SnippetId, SnippetScope,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    Load,
    Save {
        scope: SnippetScope,
        id: SnippetId,
        definition: SnippetDefinition,
        expected: Option<SnippetDefinition>,
    },
    Delete {
        scope: SnippetScope,
        id: SnippetId,
        expected: SnippetDefinition,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Response {
    Loaded(Result<EffectiveSnippetCatalog, String>),
    Saved(Result<SnippetId, SnippetSaveError>),
    Deleted(Result<bool, String>),
}

pub(super) struct Completion {
    pub token: (u64, u64),
    pub response: Response,
    pub port: Box<dyn PromptSnippetPort>,
}

pub(super) fn spawn(
    mut port: Box<dyn PromptSnippetPort>,
    token: (u64, u64),
    request: Request,
    sender: Sender<Completion>,
) -> Job {
    Job::spawn(token, move |_cancel| {
        let response = match request {
            Request::Load => Response::Loaded(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| port.load()))
                    .unwrap_or_else(|_| Err("Prompt snippets are unavailable".into())),
            ),
            Request::Save {
                scope,
                id,
                definition,
                expected,
            } => Response::Saved(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.save(scope, &id, &definition, expected.as_ref())
                }))
                .unwrap_or_else(|_| Err(SnippetSaveError::Failed("Failed to save snippet".into())))
                .map(|()| id),
            ),
            Request::Delete {
                scope,
                id,
                expected,
            } => Response::Deleted(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.delete(scope, &id, &expected)
                }))
                .unwrap_or_else(|_| Err("Failed to delete snippet".into())),
            ),
        };
        let _ = sender.send(Completion {
            token,
            response,
            port,
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct PanicPort;

    impl PromptSnippetPort for PanicPort {
        fn load(&mut self) -> Result<EffectiveSnippetCatalog, String> {
            panic!("load boom")
        }

        fn save(
            &mut self,
            _: SnippetScope,
            _: &SnippetId,
            _: &SnippetDefinition,
            _: Option<&SnippetDefinition>,
        ) -> Result<(), SnippetSaveError> {
            panic!("save boom")
        }

        fn delete(
            &mut self,
            _: SnippetScope,
            _: &SnippetId,
            _: &SnippetDefinition,
        ) -> Result<bool, String> {
            panic!("delete boom")
        }
    }

    struct OkPort;

    impl PromptSnippetPort for OkPort {
        fn load(&mut self) -> Result<EffectiveSnippetCatalog, String> {
            Ok(EffectiveSnippetCatalog::default())
        }

        fn save(
            &mut self,
            _: SnippetScope,
            _: &SnippetId,
            _: &SnippetDefinition,
            _: Option<&SnippetDefinition>,
        ) -> Result<(), SnippetSaveError> {
            Ok(())
        }

        fn delete(
            &mut self,
            _: SnippetScope,
            _: &SnippetId,
            _: &SnippetDefinition,
        ) -> Result<bool, String> {
            Ok(true)
        }
    }

    #[test]
    fn worker_executes_requests_and_contains_panics() {
        let (tx, rx) = mpsc::channel();
        let id = SnippetId::new("review").expect("id");
        let definition = SnippetDefinition {
            title: "Review".into(),
            body: "Check diff".into(),
        };

        let mut port: Box<dyn PromptSnippetPort> = Box::new(OkPort);
        for (index, request) in [
            Request::Load,
            Request::Save {
                scope: SnippetScope::Workspace,
                id: id.clone(),
                definition: definition.clone(),
                expected: None,
            },
            Request::Delete {
                scope: SnippetScope::Workspace,
                id: id.clone(),
                expected: definition.clone(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(request.clone(), request);
            assert!(
                format!("{request:?}").contains("Load")
                    || format!("{request:?}").contains("review")
            );
            let _job = spawn(port, (1, index as u64), request, tx.clone());
            let completion = rx.recv().expect("completion");
            assert_eq!(completion.token, (1, index as u64));
            assert_eq!(completion.response.clone(), completion.response);
            assert!(format!("{:?}", completion.response).len() > 2);
            port = completion.port;
        }

        let mut panicking: Box<dyn PromptSnippetPort> = Box::new(PanicPort);
        for (index, (request, expected)) in [
            (
                Request::Load,
                Response::Loaded(Err("Prompt snippets are unavailable".into())),
            ),
            (
                Request::Save {
                    scope: SnippetScope::Global,
                    id: id.clone(),
                    definition: definition.clone(),
                    expected: Some(definition.clone()),
                },
                Response::Saved(Err(SnippetSaveError::Failed(
                    "Failed to save snippet".into(),
                ))),
            ),
            (
                Request::Delete {
                    scope: SnippetScope::Global,
                    id,
                    expected: definition,
                },
                Response::Deleted(Err("Failed to delete snippet".into())),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let _job = spawn(panicking, (2, index as u64), request, tx.clone());
            let completion = rx.recv().expect("panic completion");
            assert_eq!(completion.response, expected);
            panicking = completion.port;
        }
    }
}
