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

use crate::domain::memory::{
    MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS, MAX_MEMORY_TITLE_CHARS, Memory, MemorySummary,
    MemoryType, slugify,
};
use crate::usecase::ports::{MemoryRepository, MemoryTransaction};

fn validate_memory_fields(
    name: &str,
    title: &str,
    body: &str,
    enforce_name_limit: bool,
) -> Result<()> {
    if enforce_name_limit && name.chars().count() > MAX_MEMORY_NAME_CHARS {
        anyhow::bail!("Memory name is too long (max {MAX_MEMORY_NAME_CHARS} chars)");
    }
    if title.trim().is_empty() {
        anyhow::bail!("Memory title is required");
    }
    if title.chars().count() > MAX_MEMORY_TITLE_CHARS {
        anyhow::bail!("Memory title is too long (max {MAX_MEMORY_TITLE_CHARS} chars)");
    }
    if body.len() > MAX_MEMORY_BODY_BYTES {
        anyhow::bail!("Memory body is too large (max 256 KiB)");
    }
    Ok(())
}

/// The fields supplied when saving a memory. [`save`] slugifies new names
/// and assigns the timestamps.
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

// Resolve the write target under the same lock as the mutation. The
// transaction verifies that an existing name still addresses its source.
fn save_target(
    transaction: &dyn MemoryTransaction,
    name: &str,
) -> Result<(String, Option<Memory>)> {
    let slug = slugify(name);
    // New names can contain separators or be too long for a single filename
    // (e.g. 128 Japanese characters). Only probe possible exact names.
    let exact = if name == slug
        || matches!(name, "" | "." | "..")
        || name.contains(['/', '\\', '\0'])
    {
        None
    } else {
        match transaction.get(name) {
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|source| source.kind() == std::io::ErrorKind::InvalidFilename) =>
            {
                None
            }
            result => result?,
        }
    };
    let existing = if exact.is_some() {
        exact
    } else {
        let existing = transaction.get(&slug)?;
        // Like get(), don't let punctuation alone alias an unrelated note.md.
        anyhow::ensure!(
            existing.is_none() || name.chars().any(char::is_alphanumeric),
            "Use the exact Memory name to update an existing note"
        );
        existing
    };
    let target = existing.as_ref().map_or(slug, |memory| memory.name.clone());
    Ok((target, existing))
}

/// Update the exact existing name, falling back to its slug for an update
/// or creation. `created_at` is preserved from an existing memory (so
/// a save is an edit, not a re-creation) or stamped `now` for a new one;
/// `updated_at` is always `now`. Returns the saved memory.
///
/// # Errors
///
/// Returns an error if the filename and name disagree, a field is invalid,
/// or the store cannot be read or written.
pub fn save(store: &impl MemoryRepository, spec: NewMemory, now: DateTime<Utc>) -> Result<Memory> {
    store.transact(|transaction| {
        let (name, existing) = save_target(transaction, &spec.name)?;
        validate_memory_fields(&name, &spec.title, &spec.body, existing.is_none())?;
        let created_at = existing.map_or(now, |existing| existing.created_at);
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

/// Fetch one memory by name (exact canonical filename first, then normalized
/// slug when the input contains alphanumerics and does not normalize to the
/// reserved `MEMORY` filename, then a declared-name scan for hand-authored
/// non-canonical filenames), or `None` when it does not exist.
///
/// # Errors
///
/// Returns an error when the name is unsafe or the backing file cannot be read
/// or parsed.
pub fn get(store: &impl MemoryRepository, name: &str) -> Result<Option<Memory>> {
    if let Some(found) = store.get(name)? {
        return Ok(Some(found));
    }
    let slug = fallback_slug(name);
    if let Some(slug) = slug.as_deref()
        && let Some(found) = store.get(slug)?
    {
        return Ok(Some(found));
    }
    let matches = store.filter_map_sources(|source| {
        (source.memory.name == name || slug.as_deref() == Some(source.memory.name.as_str()))
            .then_some(source)
    })?;
    // Preserve the original source ordering when hand-authored files share
    // a declared name or both the exact and normalized names occur.
    Ok(matches
        .into_iter()
        .min_by(|a, b| {
            a.memory
                .name
                .cmp(&b.memory.name)
                .then_with(|| a.file.cmp(&b.file))
        })
        .map(|source| source.memory))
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

/// Partially update an existing memory or create one using the same target
/// selection as [`save`]. New memories require a title and omitted fields
/// take their domain defaults.
///
/// # Errors
///
/// Returns an error when a new memory has no title, a shared size limit is
/// exceeded, the filename and name disagree, or persistence fails.
pub fn save_partial(
    store: &impl MemoryRepository,
    name: &str,
    patch: MemoryPatch,
    now: DateTime<Utc>,
) -> Result<Memory> {
    store.transact(|transaction| {
        let (name, existing) = save_target(transaction, name)?;
        let (memory, is_new) = if let Some(mut memory) = existing {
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
            (memory, false)
        } else {
            (
                Memory {
                    name,
                    title: patch.title.ok_or_else(|| {
                        anyhow::anyhow!("`title` is required when creating a new memory")
                    })?,
                    kind: patch.kind.unwrap_or_default(),
                    related: patch.related.unwrap_or_default(),
                    created_at: now,
                    updated_at: now,
                    body: patch.body.unwrap_or_default(),
                },
                true,
            )
        };
        validate_memory_fields(&memory.name, &memory.title, &memory.body, is_new)?;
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
        store.filter_map_sources(|source| {
            (source.memory.name.to_lowercase().contains(&needle)
                || source.memory.title.to_lowercase().contains(&needle)
                || source.memory.body.to_lowercase().contains(&needle))
            .then(|| source.memory.summary(&source.file))
        })?
    };
    summaries.retain(|summary| filter.kind.is_none_or(|kind| summary.kind == kind));
    summaries.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.file.cmp(&b.file))
    });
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
    use crate::domain::memory::{MemoryType, ParseMemoryError};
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
    fn get_reports_parse_errors_in_the_fallback_slug_file() {
        let (_tmp, store) = store();
        save(&store, spec("my-fact", "Hand-authored"), ts(20)).unwrap();
        let slug = store.dir().join("my-fact.md");
        std::fs::rename(&slug, store.dir().join("other.md")).unwrap();
        std::fs::write(&slug, "invalid memory").unwrap();

        let error = get(&store, "My Fact!").unwrap_err();
        assert!(error.is::<ParseMemoryError>());
    }

    #[cfg(unix)]
    #[test]
    fn get_and_search_propagate_directory_scan_errors() {
        use std::os::unix::fs::PermissionsExt;
        use std::{fs, io};

        let (_tmp, store) = store();
        let saved = save(&store, spec("fact", "A fact"), ts(20)).unwrap();
        let dir = store.dir();
        let original = fs::metadata(dir).unwrap().permissions();
        // Execute permission allows direct lookups, but listing the directory
        // requires read permission even when the cached index is available.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o100)).unwrap();
        // Privileged users may still be able to list the directory.
        let scan_error = fs::read_dir(dir).err().map(|error| error.kind());
        let known = get(&store, "fact");
        let missing = get(&store, "Missing Fact!");
        let [all, matches] =
            ["", "fact"].map(|query| search(&store, query, &MemoryFilter::default()));
        fs::set_permissions(dir, original).unwrap();

        assert_eq!(known.unwrap(), Some(saved));
        for error in [missing.err(), all.err(), matches.err()] {
            assert_eq!(
                error.map(|err| err.downcast::<io::Error>().unwrap().kind()),
                scan_error
            );
        }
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

    #[test]
    fn saves_preserve_an_exact_name_without_touching_the_slug_sibling() {
        let (_tmp, store) = store();
        let sibling = save(&store, spec("my-note", "Other"), ts(20)).unwrap();
        let mut mixed = sibling.clone();
        mixed.name = "My_Note".into();
        mixed.title = "Exact".into();
        mixed.related = vec!["first".into()];
        store.write(&mixed).unwrap();

        let patch = MemoryPatch {
            body: Some("New body".into()),
            ..Default::default()
        };
        let edited = save_partial(&store, "My_Note", patch, ts(21)).unwrap();
        assert_eq!(edited.name, "My_Note");
        assert_eq!(edited.title, "Exact");
        assert_eq!(edited.related, mixed.related);
        assert_eq!(edited.body, "New body");
        assert_eq!(get(&store, "My_Note").unwrap(), Some(edited));
        let replaced = save(&store, spec("My_Note", "Replaced"), ts(22)).unwrap();
        assert_eq!(replaced.name, "My_Note");
        assert_eq!(replaced.created_at, mixed.created_at);
        assert_eq!(get(&store, "My_Note").unwrap(), Some(replaced));
        assert_eq!(get(&store, "my-note").unwrap(), Some(sibling));
    }

    #[test]
    fn saves_refuse_to_follow_a_renamed_files_declared_name() {
        let (_tmp, store) = store();
        save(&store, spec("plan", "Original"), ts(20)).unwrap();
        let original = store.dir().join("plan.md");
        let renamed = store.dir().join("old-name.md");
        std::fs::rename(&original, &renamed).unwrap();
        save(&store, spec("plan", "Unrelated"), ts(21)).unwrap();
        let before = [&original, &renamed].map(|file| std::fs::read(file).unwrap());

        // Both the exact and normalized lookup find old-name.md. Its metadata
        // must never be allowed to redirect the write to plan.md.
        for name in ["old-name", "Old Name!"] {
            let patch = MemoryPatch {
                body: Some("New body".into()),
                ..Default::default()
            };
            let err = save_partial(&store, name, patch, ts(22)).unwrap_err();
            assert!(err.to_string().contains("filename"));
            assert!(save(&store, spec(name, "Updated"), ts(22)).is_err());
        }
        assert_eq!(
            [&original, &renamed].map(|file| std::fs::read(file).unwrap()),
            before
        );
    }

    #[test]
    fn saves_only_fall_back_for_missing_exact_sources() {
        use crate::domain::memory::MAX_MEMORY_NAME_CHARS;

        let (_tmp, store) = store();
        for name in [
            "設".repeat(MAX_MEMORY_NAME_CHARS),
            "API/CLI".into(),
            "My Note".into(),
            "Fact".into(),
        ] {
            let created = save(&store, spec(&name, "Title"), ts(20)).unwrap();
            assert_eq!(created.name, super::slugify(&name));
            let updated = save_partial(&store, &name, MemoryPatch::default(), ts(21)).unwrap();
            assert_eq!(updated.name, created.name);
            assert_eq!(updated.created_at, created.created_at);
        }

        let before = get(&store, "my-note").unwrap();
        std::fs::write(store.dir().join("My Note.md"), "invalid").unwrap();
        let err = save_partial(&store, "My Note", MemoryPatch::default(), ts(22)).unwrap_err();
        assert!(err.is::<ParseMemoryError>());
        assert_eq!(get(&store, "my-note").unwrap(), before);
        let note = save(&store, spec("note", "Keep"), ts(20)).unwrap();
        assert!(save_partial(&store, "!!!", MemoryPatch::default(), ts(21)).is_err());
        assert_eq!(get(&store, "note").unwrap(), Some(note));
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
    fn search_keeps_full_body_matches_and_orders_ties_by_name_then_filename() {
        let (_tmp, store) = store();
        let mut beta = spec("beta", "Project notes");
        let suffix = "Été";
        beta.body = "x".repeat(crate::domain::memory::MAX_MEMORY_BODY_BYTES - suffix.len());
        beta.body.push_str(suffix);
        save(&store, beta, ts(20)).unwrap();
        std::fs::copy(store.dir().join("beta.md"), store.dir().join("a.md")).unwrap();
        save(&store, spec("alpha", "Été"), ts(20)).unwrap();

        let results = search(&store, "ÉTÉ", &MemoryFilter::default()).unwrap();
        assert_eq!(
            results
                .iter()
                .map(|item| item.file.as_str())
                .collect::<Vec<_>>(),
            ["alpha.md", "a.md", "beta.md"]
        );
        assert_eq!(
            results,
            search(&store, "", &MemoryFilter::default()).unwrap()
        );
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

    #[test]
    fn save_and_save_partial_enforce_shared_limits_and_allow_editing_existing_long_names() {
        use crate::domain::memory::{
            MAX_MEMORY_BODY_BYTES, MAX_MEMORY_NAME_CHARS, MAX_MEMORY_TITLE_CHARS,
        };

        let (_tmp, store) = store();
        let long_name = "m".repeat(MAX_MEMORY_NAME_CHARS + 3);
        let long_title = "t".repeat(MAX_MEMORY_TITLE_CHARS + 1);
        let long_body = "b".repeat(MAX_MEMORY_BODY_BYTES + 1);

        // Creating new memories rejects overlong name, blank title, overlong title, and >256 KiB body.
        assert!(
            save(&store, spec(&long_name, "ok"), ts(1))
                .unwrap_err()
                .to_string()
                .contains("too long")
        );
        assert!(
            save(&store, spec("blank-title", "   "), ts(1))
                .unwrap_err()
                .to_string()
                .contains("title is required")
        );
        assert!(
            save(&store, spec("long-title", &long_title), ts(1))
                .unwrap_err()
                .to_string()
                .contains("title is too long")
        );
        let mut oversized = spec("oversized", "ok");
        oversized.body.clone_from(&long_body);
        assert!(
            save(&store, oversized, ts(1))
                .unwrap_err()
                .to_string()
                .contains("256 KiB")
        );
        assert!(
            save_partial(
                &store,
                &long_name,
                MemoryPatch {
                    title: Some("ok".into()),
                    ..MemoryPatch::default()
                },
                ts(1),
            )
            .is_err()
        );

        // Pre-existing legacy >128-char memory remains editable via both save and save_partial.
        let legacy = crate::domain::memory::Memory {
            name: long_name.clone(),
            title: "Legacy".into(),
            kind: MemoryType::Project,
            related: vec![],
            created_at: ts(1),
            updated_at: ts(1),
            body: "initial".into(),
        };
        store.write(&legacy).unwrap();
        let updated = save(&store, spec(&long_name, "Updated via save"), ts(2)).unwrap();
        assert_eq!(updated.title, "Updated via save");
        let patched = save_partial(
            &store,
            &long_name,
            MemoryPatch {
                body: Some("patched".into()),
                ..MemoryPatch::default()
            },
            ts(3),
        )
        .unwrap();
        assert_eq!(patched.body, "patched");
    }

    #[test]
    fn get_finds_hand_authored_noncanonical_files_while_preferring_canonical_matches() {
        let (tmp, store) = store();
        let dir = tmp.path().join(".usagi/memory");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("hand-authored.md"),
            "---\nname: declared-note\ntitle: From hand-authored file\ntype: project\ncreated_at: 2026-06-01T00:00:00Z\nupdated_at: 2026-06-01T00:00:00Z\n---\nbody\n",
        )
        .unwrap();

        // Exact declared name and unslugified input both resolve via fallback scan.
        assert_eq!(
            get(&store, "declared-note").unwrap().unwrap().title,
            "From hand-authored file"
        );
        assert_eq!(
            get(&store, "Declared Note!").unwrap().unwrap().title,
            "From hand-authored file"
        );

        // The exact spelling sorts before the slug, even though its source
        // files sort after hand-authored.md. Ties use the real file name.
        for (file, title) in [("z.md", "Last"), ("y.md", "First")] {
            std::fs::write(
                dir.join(file),
                format!("---\nname: Declared Note!\ntitle: {title}\ncreated_at: 2026-06-01T00:00:00Z\nupdated_at: 2026-06-01T00:00:00Z\n---\nbody\n"),
            )
            .unwrap();
        }
        assert_eq!(
            get(&store, "Declared Note!").unwrap().unwrap().title,
            "First"
        );

        // Once a canonical file exists for the same name, canonical lookup takes precedence.
        save(&store, spec("declared-note", "Canonical winner"), ts(5)).unwrap();
        assert_eq!(
            get(&store, "declared-note").unwrap().unwrap().title,
            "Canonical winner"
        );
        assert_eq!(
            get(&store, "Declared Note!").unwrap().unwrap().title,
            "Canonical winner"
        );
    }
}
