//! The `Memory` entity: a single durable fact an AI agent should remember across
//! sessions, persisted as a frontmatter markdown file under
//! `<repo>/.usagi/memory/`.
//!
//! A memory captures knowledge that cannot be derived from the code or git history
//! — the user's preferences, working agreements, project constraints, or
//! pointers to external resources. Each memory is one `<name>.md` file: a small
//! line-based frontmatter (the metadata) followed by a free-form markdown body.
//!
//! The `name` is the memory's stable identity and also its filename, so a memory
//! is addressed by a human-readable slug rather than an assigned number. Parsing
//! and serialization are hand-rolled over a fixed set of fields to keep the
//! dependency surface small while staying fully
//! testable.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::frontmatter::str_enum;

/// Maximum memory name length in Unicode scalar values for newly created memories.
pub const MAX_MEMORY_NAME_CHARS: usize = 128;
/// Maximum memory title length in Unicode scalar values.
pub const MAX_MEMORY_TITLE_CHARS: usize = 256;
/// Maximum memory body length in UTF-8 bytes (below the 512 KiB preview cap).
pub const MAX_MEMORY_BODY_BYTES: usize = 256 * 1024;
/// Maximum on-disk regular-file size (256 KiB body + 64 KiB frontmatter headroom).
pub const MAX_MEMORY_FILE_BYTES: u64 = 327_680;

/// What kind of knowledge a memory holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryType {
    /// Who the user is (role, expertise, preferences).
    User,
    /// Guidance on how to work (corrections, confirmed approaches).
    Feedback,
    /// Ongoing work, goals or constraints not derivable from the code.
    #[default]
    Project,
    /// A pointer to an external resource (URL, dashboard, ticket).
    Reference,
}

str_enum!(MemoryType, ParseMemoryError, "type", {
    User => "user",
    Feedback => "feedback",
    Project => "project",
    Reference => "reference",
});

/// A single durable fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Memory {
    /// Stable, filename-safe identity (also the filename stem).
    pub name: String,
    /// One-line summary of the fact.
    pub title: String,
    /// What kind of knowledge this is.
    pub kind: MemoryType,
    /// Names of related memories (a soft, non-blocking cross-reference).
    pub related: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Markdown body below the frontmatter.
    pub body: String,
}

/// Lightweight metadata view of a [`Memory`] — everything except the body — as
/// stored in the JSON index and surfaced by listings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySummary {
    pub name: String,
    pub title: String,
    #[serde(rename = "type")]
    pub kind: MemoryType,
    #[serde(default)]
    pub related: Vec<String>,
    /// Name of the source file (relative to the memory directory) this memory
    /// was read from. Always an existing file, which is not necessarily the
    /// canonical [`Memory::file_name`] the next write will target.
    pub file: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An error parsing a memory's markdown frontmatter: the shared
/// [`crate::domain::frontmatter::ParseError`], kept under this name for the
/// memory module's public API.
pub use crate::domain::frontmatter::ParseError as ParseMemoryError;

/// Turn an arbitrary string into a filename-safe slug: lowercase, with every run
/// of non-alphanumeric characters collapsed to a single hyphen. When the ASCII
/// slug is empty but the input contains Unicode alphanumerics (such as Japanese
/// titles), appends a deterministic FNV-1a hash suffix (`note-<8hex>`) so
/// distinct non-ASCII names do not overwrite one another. Falls back to `"note"`
/// when the input has no alphanumeric characters so it never collides with
/// `MEMORY.md` on case-insensitive filesystems.
#[must_use]
pub fn slugify(text: &str) -> String {
    crate::domain::frontmatter::slugify(text, "note")
}

impl Memory {
    /// The file name backing this memory, e.g. `user-prefers-tabs.md`.
    ///
    /// `name` is interpolated into the path verbatim, so it must already be a
    /// filename-safe slug — the entity does not enforce this itself. Callers that
    /// build a `Memory` from user input go through [`slugify`]; a `Memory` parsed
    /// from a hand-edited file via [`Memory::from_markdown`] carries whatever
    /// `name` the file declared, so the store guards against a traversing name
    /// (`../…`) as defense in depth rather than relying on this method.
    #[must_use]
    pub fn file_name(&self) -> String {
        format!("{}.md", self.name)
    }

    /// Build the metadata summary for this memory, reported as living in `file`.
    ///
    /// `file` is the name of the source that supplied this memory, which the
    /// caller knows and the entity does not. Taking it as an argument keeps a
    /// summary from ever naming a file that does not exist.
    #[must_use]
    pub(crate) fn summary(&self, file: &str) -> MemorySummary {
        MemorySummary {
            name: self.name.clone(),
            title: self.title.clone(),
            kind: self.kind,
            related: self.related.clone(),
            file: file.to_owned(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

mod markdown;

#[cfg(test)]
mod tests;
