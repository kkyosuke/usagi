//! Workspace-scoped adapter over the existing Memory store.
use chrono::Utc;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use usagi_core::domain::memory::{MAX_MEMORY_FILE_BYTES, Memory, slugify};
use usagi_core::infrastructure::store::memory::{
    MemoryFileTooLarge, MemoryStore, memory_fingerprint, migrate_repo_memory_cancellable,
};
use usagi_core::usecase::memory;
use usagi_core::usecase::ports::MemoryRepository;
use usagi_tui::usecase::application::knowledge_search::{
    Document, EditableMemory, KnowledgeSearchPort, MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS,
    MAX_MEMORY_TITLE_CHARS, RESULT_LIMIT, Results,
};

pub(crate) struct KnowledgeSearch {
    root: PathBuf,
    fallback: PathBuf,
}

impl KnowledgeSearch {
    pub(crate) fn new(root: &Path) -> Self {
        Self::with_fallback(root, root)
    }

    pub(crate) fn with_fallback(root: &Path, fallback: &Path) -> Self {
        Self {
            root: root.into(),
            fallback: fallback.into(),
        }
    }

    fn active_root(&self) -> &Path {
        let primary_present = dir_is_symlink(&self.root.join(".usagi"))
            || !matches!(
                std::fs::symlink_metadata(self.root.join(".usagi/memory")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
        if primary_present || !has_usable_memory_dir(&self.fallback) {
            &self.root
        } else {
            &self.fallback
        }
    }

    fn prepare_mutation_root(
        &self,
        error_message: &str,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<&Path, String> {
        ensure_memory_dirs_not_symlink(&self.root, error_message)?;
        if self.root != self.fallback {
            migrate_repo_memory_cancellable(&self.fallback, &self.root, Arc::clone(cancelled))
                .map_err(|_| error_message.to_owned())?;
        }
        Ok(&self.root)
    }
}

fn dir_is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

fn has_usable_memory_dir(root: &Path) -> bool {
    let usagi_dir = root.join(".usagi");
    let memory_dir = usagi_dir.join("memory");
    !dir_is_symlink(&usagi_dir)
        && std::fs::symlink_metadata(&memory_dir).is_ok_and(|meta| meta.is_dir())
}

fn ensure_memory_dirs_not_symlink(root: &Path, message: &str) -> Result<(), String> {
    let usagi_dir = root.join(".usagi");
    let memory_dir = usagi_dir.join("memory");
    if dir_is_symlink(&usagi_dir) || dir_is_symlink(&memory_dir) {
        return Err(message.to_owned());
    }
    Ok(())
}

pub(crate) fn memory_source_stem(path: &str) -> Result<&str, String> {
    path.strip_prefix(".usagi/memory/")
        .and_then(|file| file.strip_suffix(".md"))
        .filter(|stem| {
            !stem.is_empty()
                && !stem.eq_ignore_ascii_case("memory")
                && !stem.contains(['/', '\\'])
                && !matches!(*stem, "." | "..")
        })
        .ok_or_else(|| "Invalid Memory source".to_owned())
}

fn validate_memory_file_for_load(root: &Path, stem: &str) -> Result<(), String> {
    ensure_memory_dirs_not_symlink(root, "Failed to load memory")?;
    let target = root.join(".usagi/memory").join(format!("{stem}.md"));
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if !meta.is_file() {
            return Err("Failed to load memory".to_owned());
        }
        if meta.len() > MAX_MEMORY_FILE_BYTES {
            return Err(MemoryFileTooLarge.to_string());
        }
    }
    Ok(())
}

impl KnowledgeSearchPort for KnowledgeSearch {
    fn search(&mut self, query: &str, cancelled: Arc<AtomicBool>) -> Results {
        let mut result = Results::default();
        if cancelled.load(Ordering::Acquire) {
            return result;
        }
        let root = self.active_root();
        if let Err(error) =
            ensure_memory_dirs_not_symlink(root, "Memory store is unavailable; refresh to retry")
        {
            result.errors.push(error);
            return result;
        }
        match memory::search(
            &MemoryStore::new(root).with_lock_cancellation(Arc::clone(&cancelled)),
            query,
            &memory::MemoryFilter::default(),
        ) {
            Ok(memories) => {
                result.omitted += memories.len().saturating_sub(RESULT_LIMIT);
                result
                    .documents
                    .extend(
                        memories
                            .into_iter()
                            .take(RESULT_LIMIT)
                            .map(|item| Document {
                                path: format!(".usagi/memory/{}", item.file),
                                title: format!("{} · {}", item.name, item.title),
                                detail: item.kind.as_str().into(),
                            }),
                    );
            }
            Err(_) => result
                .errors
                .push("Memory store is unavailable; refresh to retry".into()),
        }
        if cancelled.load(Ordering::Acquire) {
            return Results::default();
        }
        result
    }

    fn read(&mut self, path: &str) -> Result<Vec<String>, String> {
        // Only exact immediate source filenames are admitted; the common
        // preview reader rejects symlinks, traversal, binary and oversized files.
        memory_source_stem(path)?;
        super::file_preview::read_file(self.active_root(), path)
            .map_err(|error| error.message().to_owned())
    }

    fn load_memory(
        &mut self,
        path: &str,
        cancelled: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String> {
        if cancelled.load(Ordering::Acquire) {
            return Err("Failed to load memory".to_owned());
        }
        let stem = memory_source_stem(path)?;
        let root = self.active_root();
        validate_memory_file_for_load(root, stem)?;
        // Read without acquiring the derived-repair write lock so opening an
        // editor never blocks on a concurrent writer rebuilding `index.json`.
        let memory = MemoryStore::new(root)
            .read_unlocked(stem)
            .map_err(|_| "Failed to load memory".to_owned())?
            .ok_or_else(|| "Memory not found".to_owned())?;
        if memory.name != stem {
            return Err("Cannot edit memory whose filename differs from its name".to_owned());
        }
        if memory.body.len() > MAX_MEMORY_BODY_BYTES {
            return Err("Memory body is too large to edit (max 256 KiB)".to_owned());
        }
        let fingerprint = memory_fingerprint(&memory);
        Ok(EditableMemory {
            name: memory.name,
            title: memory.title,
            kind: memory.kind,
            body: memory.body,
            expected_fingerprint: Some(fingerprint),
        })
    }

    fn save_memory(
        &mut self,
        memory: &EditableMemory,
        overwrite: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<EditableMemory, String> {
        let trimmed_name = memory.name.trim();
        if trimmed_name.is_empty() {
            return Err("Memory name is required".to_owned());
        }
        if !overwrite && trimmed_name.chars().count() > MAX_MEMORY_NAME_CHARS {
            return Err(format!(
                "Memory name is too long (max {MAX_MEMORY_NAME_CHARS} chars)"
            ));
        }
        let trimmed_title = memory.title.trim();
        if trimmed_title.is_empty() {
            return Err("Memory title is required".to_owned());
        }
        if trimmed_title.chars().count() > MAX_MEMORY_TITLE_CHARS {
            return Err(format!(
                "Memory title is too long (max {MAX_MEMORY_TITLE_CHARS} chars)"
            ));
        }
        if memory.body.len() > MAX_MEMORY_BODY_BYTES {
            return Err("Memory body is too large (max 256 KiB)".to_owned());
        }
        let name = if overwrite {
            trimmed_name.to_owned()
        } else {
            slugify(trimmed_name)
        };
        if name.eq_ignore_ascii_case("memory") {
            return Err("Memory name 'memory' is reserved".to_owned());
        }
        if cancelled.load(Ordering::Acquire) {
            return Err("Failed to save memory".to_owned());
        }
        let target_root = self.prepare_mutation_root("Failed to save memory", &cancelled)?;
        let now = Utc::now();
        let store = MemoryStore::new(target_root).with_lock_cancellation(cancelled);
        let outcome = store.transact(|transaction| {
            let existing = transaction.get(&name)?;
            if !overwrite && existing.is_some() {
                return Ok(Err(format!("Memory '{name}' already exists")));
            }
            if overwrite && let Some(expected) = memory.expected_fingerprint.as_deref() {
                let Some(previous) = existing.as_ref() else {
                    return Ok(Err(
                        "Memory was deleted while you were editing; refresh or save as a new memory"
                            .to_owned(),
                    ));
                };
                if memory_fingerprint(previous) != expected {
                    return Ok(Err(
                        "Memory changed on disk since you started editing; reload before saving"
                            .to_owned(),
                    ));
                }
            }
            let (created_at, related) = existing.map_or_else(
                || (now, Vec::new()),
                |previous| (previous.created_at, previous.related),
            );
            let record = Memory {
                name: name.clone(),
                title: trimmed_title.to_owned(),
                kind: memory.kind,
                related,
                created_at,
                updated_at: now,
                body: memory.body.clone(),
            };
            transaction.save(&record)?;
            let updated_fingerprint = memory_fingerprint(&record);
            Ok(Ok(EditableMemory {
                name: record.name,
                title: record.title,
                kind: record.kind,
                body: record.body,
                expected_fingerprint: Some(updated_fingerprint),
            }))
        });
        match outcome {
            Ok(result) => result,
            Err(error) if error.is::<MemoryFileTooLarge>() => Err(MemoryFileTooLarge.to_string()),
            Err(_) => Err("Failed to save memory".to_owned()),
        }
    }

    fn delete_memory(&mut self, path: &str, cancelled: Arc<AtomicBool>) -> Result<bool, String> {
        let stem = memory_source_stem(path)?;
        if cancelled.load(Ordering::Acquire) {
            return Err("Failed to delete memory".to_owned());
        }
        let target_root = self.prepare_mutation_root("Failed to delete memory", &cancelled)?;
        MemoryStore::new(target_root)
            .with_lock_cancellation(cancelled)
            .remove(stem)
            .map_err(|_| "Failed to delete memory".to_owned())
    }
}

#[cfg(test)]
mod tests;
