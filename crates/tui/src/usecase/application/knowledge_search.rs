//! Memory discovery and CRUD boundary for the human TUI.
use std::sync::{Arc, atomic::AtomicBool};
use usagi_core::domain::memory::MemoryType;
pub use usagi_core::domain::memory::{
    MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS, MAX_MEMORY_TITLE_CHARS,
};

/// Maximum displayed results. A full store scan can return more.
pub const RESULT_LIMIT: usize = 100;
/// Maximum query length in Unicode scalar values.
pub const QUERY_LIMIT: usize = 256;

/// Exact source identity, independent of the memory slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub path: String,
    pub title: String,
    pub detail: String,
    /// SHA-256 of the exact source bytes used for this row or preview.
    pub fingerprint: [u8; 32],
}

/// Memory preview and its source identity from the same read.
#[derive(Debug)]
pub struct MemoryPreview {
    pub lines: Vec<String>,
    pub document: Document,
}

/// Editable fields of a single Memory document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditableMemory {
    pub name: String,
    pub title: String,
    pub kind: MemoryType,
    pub body: String,
    /// Content fingerprint captured when loaded for editing so saving detects
    /// concurrent edits or deletions from MCP or another session.
    pub expected_fingerprint: Option<String>,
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
    fn read(&mut self, path: &str) -> Result<MemoryPreview, String>;
    /// Load a canonical Memory document for editing.
    /// # Errors
    /// Returns safe feedback when the source is invalid, missing, non-canonical, or unreadable.
    fn load_memory(
        &mut self,
        path: &str,
        cancelled: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String>;
    /// Create (`overwrite == false`) or update (`overwrite == true`) a Memory document.
    /// # Errors
    /// Returns safe feedback when validation fails, a new slug collides, a concurrent edit/delete occurred, or persistence fails.
    fn save_memory(
        &mut self,
        memory: &EditableMemory,
        overwrite: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String>;
    /// Delete only the displayed version of this Memory source.
    /// # Errors
    /// Returns safe feedback when the source path is invalid or removal fails.
    fn delete_memory(
        &mut self,
        document: &Document,
        cancelled: Arc<AtomicBool>,
    ) -> Result<bool, String>;
}

pub struct UnavailableKnowledgeSearch;

impl KnowledgeSearchPort for UnavailableKnowledgeSearch {
    fn search(&mut self, _: &str, _: Arc<AtomicBool>) -> Results {
        Results {
            errors: vec!["Memory search is unavailable".into()],
            ..Results::default()
        }
    }

    fn read(&mut self, _: &str) -> Result<MemoryPreview, String> {
        Err("Document is unavailable".into())
    }

    fn load_memory(&mut self, _: &str, _: Arc<AtomicBool>) -> Result<EditableMemory, String> {
        Err("Memory editor is unavailable".into())
    }

    fn save_memory(
        &mut self,
        _: &EditableMemory,
        _: bool,
        _: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String> {
        Err("Memory editor is unavailable".into())
    }

    fn delete_memory(&mut self, _: &Document, _: Arc<AtomicBool>) -> Result<bool, String> {
        Err("Memory editor is unavailable".into())
    }
}
