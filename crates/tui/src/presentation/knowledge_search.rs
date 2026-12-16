//! One background Memory worker, returned to the frame loop after each request.
pub(super) use super::background_job::SearchJob as Job;
use crate::usecase::application::knowledge_search::{
    Document, EditableMemory, KnowledgeSearchPort, MemoryPreview, Results,
};
use std::sync::mpsc::Sender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    Search(String),
    Read(String),
    Load(String),
    Save {
        memory: EditableMemory,
        overwrite: bool,
    },
    Delete(Document),
}

pub(crate) enum Response {
    Search(Results),
    Read(Result<MemoryPreview, String>),
    Loaded(Result<EditableMemory, String>),
    Saved(Result<EditableMemory, String>),
    Deleted(Result<bool, String>),
}

pub(super) struct Completion {
    pub token: (u64, u64),
    pub response: Response,
    pub port: Box<dyn KnowledgeSearchPort>,
}

pub(super) fn spawn(
    mut port: Box<dyn KnowledgeSearchPort>,
    token: (u64, u64),
    request: Request,
    sender: Sender<Completion>,
) -> Job {
    Job::spawn(token, move |cancel| {
        let response = match request {
            Request::Search(query) => Response::Search(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.search(&query, cancel)
                }))
                .unwrap_or_else(|_| Results {
                    errors: vec!["Search is unavailable; refresh to retry".into()],
                    ..Results::default()
                }),
            ),
            Request::Read(path) => Response::Read(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| port.read(&path)))
                    .unwrap_or_else(|_| Err("Document is unavailable".into())),
            ),
            Request::Load(path) => Response::Loaded(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.load_memory(&path, cancel)
                }))
                .unwrap_or_else(|_| Err("Memory editor is unavailable".into())),
            ),
            Request::Save { memory, overwrite } => Response::Saved(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.save_memory(&memory, overwrite, cancel)
                }))
                .unwrap_or_else(|_| Err("Failed to save memory".into())),
            ),
            Request::Delete(document) => Response::Deleted(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    port.delete_memory(&document, cancel)
                }))
                .unwrap_or_else(|_| Err("Failed to delete memory".into())),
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
mod tests;
