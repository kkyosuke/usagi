//! Memory discovery and CRUD boundary for the human TUI.
use std::sync::{Arc, atomic::AtomicBool};
use usagi_core::domain::memory::MemoryType;

/// Maximum displayed results. A full store scan can return more.
pub const RESULT_LIMIT: usize = 100;
/// Maximum query length in Unicode scalar values.
pub const QUERY_LIMIT: usize = 256;
/// Maximum memory name length in Unicode scalar values.
pub const MAX_MEMORY_NAME_CHARS: usize = 128;
/// Maximum memory title length in Unicode scalar values.
pub const MAX_MEMORY_TITLE_CHARS: usize = 256;
/// Maximum memory body length in UTF-8 bytes (below the 512 KiB preview cap).
pub const MAX_MEMORY_BODY_BYTES: usize = 256 * 1024;

/// Exact source identity, independent of the memory slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub path: String,
    pub title: String,
    pub detail: String,
}

/// Editable fields of a single Memory document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableMemory {
    pub name: String,
    pub title: String,
    pub kind: MemoryType,
    pub body: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Results {
    pub documents: Vec<Document>,
    pub omitted: usize,
    pub errors: Vec<String>,
}

/// Moved into a worker; none of these methods run on the frame thread.
pub trait KnowledgeSearchPort: Send {
    /// Observe cancellation during lock waits. A cancelled
    /// response retains its request token and is discarded by the frame loop.
    fn search(&mut self, query: &str, cancelled: Arc<AtomicBool>) -> Results;
    /// Read the current exact source using the bounded preview policy.
    /// # Errors
    /// Returns safe feedback when the source is missing or cannot be previewed.
    fn read(&mut self, path: &str) -> Result<Vec<String>, String>;
    /// Load a canonical Memory document for editing.
    /// # Errors
    /// Returns safe feedback when the source is invalid, missing, non-canonical, or unreadable.
    fn load_memory(&mut self, path: &str) -> Result<EditableMemory, String>;
    /// Create (`overwrite == false`) or update (`overwrite == true`) a Memory document.
    /// # Errors
    /// Returns safe feedback when validation fails, a new slug collides, or persistence fails.
    fn save_memory(
        &mut self,
        memory: &EditableMemory,
        overwrite: bool,
    ) -> Result<EditableMemory, String>;
    /// Delete a Memory source file by its exact store-relative path.
    /// # Errors
    /// Returns safe feedback when the source path is invalid or removal fails.
    fn delete_memory(&mut self, path: &str) -> Result<bool, String>;
}

pub struct UnavailableKnowledgeSearch;

impl KnowledgeSearchPort for UnavailableKnowledgeSearch {
    fn search(&mut self, _: &str, _: Arc<AtomicBool>) -> Results {
        Results {
            errors: vec!["Memory search is unavailable".into()],
            ..Results::default()
        }
    }

    fn read(&mut self, _: &str) -> Result<Vec<String>, String> {
        Err("Document is unavailable".into())
    }

    fn load_memory(&mut self, _: &str) -> Result<EditableMemory, String> {
        Err("Memory editor is unavailable".into())
    }

    fn save_memory(&mut self, _: &EditableMemory, _: bool) -> Result<EditableMemory, String> {
        Err("Memory editor is unavailable".into())
    }

    fn delete_memory(&mut self, _: &str) -> Result<bool, String> {
        Err("Memory editor is unavailable".into())
    }
}
