//! Memory CRUD operations over the memory store.
//!
//! The application-level operations called by the agent-facing MCP tools
//! (`memory_*`): save (create or overwrite by name), fetch, list, and
//! delete a durable agent memory. Each takes the injected
//! [`MemoryRepository`](crate::usecase::ports::MemoryRepository) and, for
//! [`save`], the current time (`now`), so this layer stays clock-free and
//! testable; infrastructure binds the concrete store.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::domain::memory::{Memory, MemorySummary, MemoryType, slugify};
use crate::usecase::ports::MemoryRepository;

/// The fields supplied when saving a memory. `name` is slugified into the
/// filename-safe identity by [`save`]; the timestamps are assigned there.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewMemory {
    pub name: String,
    pub title: String,
    #[serde(default, rename = "type")]
    pub kind: MemoryType,
    #[serde(default)]
    pub related: Vec<String>,
    #[serde(default)]
    pub body: String,
}

/// Optional fields accepted by the `memory_save` upsert surface.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MemoryPatch {
    pub title: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<MemoryType>,
    pub related: Option<Vec<String>>,
    pub body: Option<String>,
}

/// Filters applied to memory searches.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MemoryFilter {
    #[serde(rename = "type")]
    pub kind: Option<MemoryType>,
}

/// Save a memory: slugify its name, then create it or overwrite the existing
/// memory with that name. `created_at` is preserved from an existing memory (so
/// a save is an edit, not a re-creation) or stamped `now` for a new one;
/// `updated_at` is always `now`. Returns the saved memory.
///
/// # Errors
///
/// Returns an error when the store cannot be read or written.
pub fn save(store: &impl MemoryRepository, spec: NewMemory, now: DateTime<Utc>) -> Result<Memory> {
    let name = slugify(&spec.name);
    store.transact(|transaction| {
        let created_at = transaction
            .get(&name)?
            .map_or(now, |existing| existing.created_at);
        let memory = Memory {
            name,
            title: spec.title,
            kind: spec.kind,
            related: spec.related,
            created_at,
            updated_at: now,
            body: spec.body,
        };
        transaction.save(&memory)?;
        Ok(memory)
    })
}

fn fallback_slug(name: &str) -> Option<String> {
    if !name.chars().any(char::is_alphanumeric) {
        return None;
    }
    let slug = slugify(name);
    if slug == name || slug.eq_ignore_ascii_case("memory") {
        return None;
    }
    Some(slug)
}

/// Fetch one memory by name (exact match first, then normalized slug when the
/// input contains alphanumerics and does not normalize to the reserved
/// `MEMORY` filename), or `None` when it does not exist.
///
/// # Errors
///
/// Returns an error when the name is unsafe or the backing file cannot be read
/// or parsed.
pub fn get(store: &impl MemoryRepository, name: &str) -> Result<Option<Memory>> {
    if let Some(found) = store.get(name)? {
        return Ok(Some(found));
    }
    match fallback_slug(name) {
        Some(slug) => store.get(&slug),
        None => Ok(None),
    }
}

/// Metadata summaries for every memory, in name order.
///
/// # Errors
///
/// Returns an error when the index cannot be read and the markdown source cannot
/// be rescanned.
pub fn list(store: &impl MemoryRepository) -> Result<Vec<MemorySummary>> {
    store.summaries()
}

/// Partially update an existing memory or create one. New memories require a
/// title; omitted fields take their domain defaults.
///
/// # Errors
///
/// Returns an error when a new memory has no title or persistence fails.
pub fn save_partial(
    store: &impl MemoryRepository,
    name: &str,
    patch: MemoryPatch,
    now: DateTime<Utc>,
) -> Result<Memory> {
    let slug = slugify(name);
    store.transact(|transaction| {
        let memory = if let Some(mut memory) = transaction.get(&slug)? {
            if let Some(title) = patch.title {
                memory.title = title;
            }
            if let Some(kind) = patch.kind {
                memory.kind = kind;
            }
            if let Some(related) = patch.related {
                memory.related = related;
            }
            if let Some(body) = patch.body {
                memory.body = body;
            }
            memory.updated_at = now;
            memory
        } else {
            Memory {
                name: slug,
                title: patch.title.ok_or_else(|| {
                    anyhow::anyhow!("`title` is required when creating a new memory")
                })?,
                kind: patch.kind.unwrap_or_default(),
                related: patch.related.unwrap_or_default(),
                created_at: now,
                updated_at: now,
                body: patch.body.unwrap_or_default(),
            }
        };
        transaction.save(&memory)?;
        Ok(memory)
    })
}

/// Search memory names, titles, and bodies case-insensitively, optionally
/// filtering by type. Results are newest first.
///
/// # Errors
///
/// Returns an error when the store cannot be scanned or indexed.
pub fn search(
    store: &impl MemoryRepository,
    query: &str,
    filter: &MemoryFilter,
) -> Result<Vec<MemorySummary>> {
    let needle = query.to_lowercase();
    let mut summaries = if needle.is_empty() {
        store.summaries()?
    } else {
        store
            .sources()?
            .into_iter()
            .filter(|source| {
                source.memory.name.to_lowercase().contains(&needle)
                    || source.memory.title.to_lowercase().contains(&needle)
                    || source.memory.body.to_lowercase().contains(&needle)
            })
            .map(|source| source.memory.summary(&source.file))
            .collect()
    };
    summaries.retain(|summary| filter.kind.is_none_or(|kind| summary.kind == kind));
    summaries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.name.cmp(&b.name)));
    Ok(summaries)
}

/// Delete the memory named `name` by exact source key, returning whether one
/// was removed. Exact-key addressing keeps retries idempotent when a
/// hand-authored file and a slugified sibling coexist.
///
/// # Errors
///
/// Returns an error when the name is unsafe, the lock cannot be taken, or the
/// file cannot be removed.
pub fn delete(store: &impl MemoryRepository, name: &str) -> Result<bool> {
    store.delete(name)
}

#[cfg(test)]
mod tests {
    use super::{
        MemoryFilter, MemoryPatch, NewMemory, delete, get, list, save, save_partial, search,
    };
    use crate::domain::memory::MemoryType;
    use crate::infrastructure::store::memory::MemoryStore;
    use chrono::{DateTime, TimeZone, Utc};

    fn ts(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, day, 0, 0, 0).unwrap()
    }

    fn store() -> (tempfile::TempDir, MemoryStore) {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        (tmp, store)
    }

    fn spec(name: &str, title: &str) -> NewMemory {
        NewMemory {
            name: name.to_string(),
            title: title.to_string(),
            kind: MemoryType::User,
            body: "body".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn save_slugifies_the_name_and_stamps_times() {
        let (_tmp, store) = store();
        let saved = save(&store, spec("My Fact!", "A fact"), ts(20)).unwrap();
        assert_eq!(saved.name, "my-fact");
        assert_eq!(saved.kind, MemoryType::User);
        assert_eq!(saved.created_at, ts(20));
        assert_eq!(saved.updated_at, ts(20));
        assert_eq!(get(&store, "my-fact").unwrap().unwrap().title, "A fact");
    }

    #[test]
    fn save_overwrites_by_name_and_preserves_created_at() {
        let (_tmp, store) = store();
        save(&store, spec("fact", "Old"), ts(20)).unwrap();

        let mut edit = spec("fact", "New");
        edit.body = "changed".to_string();
        let saved = save(&store, edit, ts(22)).unwrap();

        // Same identity, edited: created_at kept, updated_at advanced.
        assert_eq!(saved.created_at, ts(20));
        assert_eq!(saved.updated_at, ts(22));
        assert_eq!(list(&store).unwrap().len(), 1);
        assert_eq!(get(&store, "fact").unwrap().unwrap().title, "New");
    }

    #[test]
    fn get_is_none_for_a_missing_memory() {
        let (_tmp, store) = store();
        assert!(get(&store, "nope").unwrap().is_none());
    }

    #[test]
    fn list_returns_summaries_in_name_order() {
        let (_tmp, store) = store();
        save(&store, spec("beta", "B"), ts(20)).unwrap();
        save(&store, spec("alpha", "A"), ts(20)).unwrap();
        let names: Vec<String> = list(&store).unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn delete_removes_a_saved_memory_and_reports_success() {
        let (_tmp, store) = store();
        save(&store, spec("fact", "A fact"), ts(20)).unwrap();
        assert!(delete(&store, "fact").unwrap());
        assert!(get(&store, "fact").unwrap().is_none());
        assert!(!delete(&store, "fact").unwrap());
    }

    #[test]
    fn partial_save_creates_with_defaults_and_requires_title() {
        let (_tmp, store) = store();
        let saved = save_partial(
            &store,
            "New Fact!",
            MemoryPatch {
                title: Some("Fact".into()),
                ..Default::default()
            },
            ts(20),
        )
        .unwrap();
        assert_eq!(saved.name, "new-fact");
        assert_eq!(saved.kind, MemoryType::Project);
        assert_eq!(saved.related, [] as [String; 0]);
        assert_eq!(saved.body, "");

        let error = save_partial(&store, "missing", MemoryPatch::default(), ts(20)).unwrap_err();
        assert!(error.to_string().contains("title"));
    }

    #[test]
    fn partial_save_updates_only_supplied_fields() {
        let (_tmp, store) = store();
        save(&store, spec("fact", "Old"), ts(20)).unwrap();
        let saved = save_partial(
            &store,
            "fact",
            MemoryPatch {
                title: Some("New".into()),
                kind: Some(MemoryType::Feedback),
                related: Some(vec!["other".into()]),
                body: Some("changed".into()),
            },
            ts(22),
        )
        .unwrap();
        assert_eq!(saved.title, "New");
        assert_eq!(saved.kind, MemoryType::Feedback);
        assert_eq!(saved.related, vec!["other"]);
        assert_eq!(saved.body, "changed");
        assert_eq!(saved.created_at, ts(20));
        assert_eq!(saved.updated_at, ts(22));

        let unchanged = save_partial(&store, "fact", MemoryPatch::default(), ts(23)).unwrap();
        assert_eq!(unchanged.title, "New");
        assert_eq!(unchanged.kind, MemoryType::Feedback);
    }

    /// `search` builds its own summaries from a lenient scan, so it must name
    /// the file on disk just like the indexed listing does.
    #[test]
    fn search_reports_the_file_on_disk() {
        let (_tmp, store) = store();
        save(&store, spec("alpha", "Needle title"), ts(20)).unwrap();
        std::fs::rename(
            store.dir().join("alpha.md"),
            store.dir().join("renamed-by-hand.md"),
        )
        .unwrap();

        let found = search(&store, "needle", &MemoryFilter::default()).unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].file, "renamed-by-hand.md");
        assert!(store.dir().join(&found[0].file).is_file());
    }

    #[test]
    fn search_matches_text_filters_and_orders_newest_first() {
        let (_tmp, store) = store();
        save(&store, spec("alpha", "Needle title"), ts(20)).unwrap();
        let mut beta = spec("beta", "Beta");
        beta.kind = MemoryType::Feedback;
        beta.body = "needle body".into();
        save(&store, beta, ts(22)).unwrap();

        let all = search(&store, "", &MemoryFilter::default()).unwrap();
        assert_eq!(
            all.iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            vec!["beta", "alpha"]
        );
        let filtered = search(
            &store,
            "NEEDLE",
            &MemoryFilter {
                kind: Some(MemoryType::Feedback),
            },
        )
        .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "beta");
        assert_eq!(
            search(&store, "absent", &MemoryFilter::default()).unwrap(),
            [] as [super::MemorySummary; 0]
        );
    }

    #[test]
    fn japanese_and_unslugified_names_do_not_collide_and_preserve_delete_idempotency() {
        let (_tmp, store) = store();
        let first = save(&store, spec("認証方針", "Auth policy"), ts(20)).unwrap();
        let second = save(&store, spec("設計メモ", "Design note"), ts(21)).unwrap();
        assert_ne!(first.name, second.name);
        assert_eq!(list(&store).unwrap().len(), 2);

        // Lookup by original Japanese or unslugified name resolves via slug fallback.
        assert_eq!(
            get(&store, "認証方針").unwrap().unwrap().title,
            "Auth policy"
        );
        assert_eq!(
            get(&store, "設計メモ").unwrap().unwrap().title,
            "Design note"
        );
        let ascii = save(&store, spec("My Fact!", "ASCII fact"), ts(22)).unwrap();
        assert_eq!(ascii.name, "my-fact");
        assert_eq!(
            get(&store, "My Fact!").unwrap().unwrap().title,
            "ASCII fact"
        );

        // Punctuation-only inputs must not alias onto unrelated `note.md`, and
        // names whose slug is reserved `memory` must not hit `MEMORY.md`.
        let fallback_note = save(&store, spec("note", "Explicit note"), ts(22)).unwrap();
        assert_eq!(fallback_note.name, "note");
        assert!(get(&store, "---").unwrap().is_none());
        assert!(get(&store, "MEMORY!").unwrap().is_none());
        assert!(!delete(&store, "---").unwrap());
        assert!(get(&store, "note").unwrap().is_some());

        // Unsafe traversal and reserved names still fail closed before fallback.
        assert!(get(&store, "../escape").is_err());
        assert!(delete(&store, "../escape").is_err());
        assert!(get(&store, "MEMORY").is_err());
        assert!(delete(&store, "MEMORY").is_err());

        // Deleting by canonical key succeeds once and is idempotent on retry.
        assert!(delete(&store, &first.name).unwrap());
        assert!(get(&store, "認証方針").unwrap().is_none());
        assert!(!delete(&store, &first.name).unwrap());
        assert!(get(&store, "設計メモ").unwrap().is_some());

        // Retrying delete on a hand-authored mixed-case file never cascades into
        // a distinct slugified sibling (`my-note.md`).
        let slug_sibling = save(&store, spec("my-note", "Slug sibling"), ts(23)).unwrap();
        let mut mixed = slug_sibling.clone();
        mixed.name = "My_Note".into();
        mixed.title = "Mixed case".into();
        store.write(&mixed).unwrap();
        assert!(delete(&store, "My_Note").unwrap());
        assert!(!delete(&store, "My_Note").unwrap());
        assert_eq!(
            get(&store, "my-note").unwrap().unwrap().title,
            "Slug sibling"
        );
    }
}
