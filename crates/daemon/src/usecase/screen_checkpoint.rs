//! Durable semantic screen checkpoint persistence, verification, throttling,
//! and garbage collection for post-restart read-only history display.
//!
//! Write order follows the crash-safe C1 -> C2 -> C3 contract:
//! - C1: persist an immutable object keyed by `(terminal_id, sha256_digest)`
//!   without overwriting an existing object;
//! - C2: commit the [`ScreenCheckpointRef`] on the owner shard record;
//! - C3: garbage-collect objects that are no longer referenced by any shard
//!   record.
//!
//! Readers never guess "the newest file": they accept only the exact
//! `(terminal_id, digest, revision)` pointed to by the owner shard and verify
//! the SHA-256 digest and [`ScreenCheckpoint::validate`] before exposing it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use usagi_core::domain::id::TerminalId;
use usagi_core::domain::terminal_launch::ScreenCheckpointRef;
use usagi_core::usecase::vt_screen::{CHECKPOINT_BYTES_MAX, ScreenCheckpoint, VtScreen};

/// Current on-disk schema version for persisted screen checkpoint objects.
pub const PERSISTED_SCREEN_CHECKPOINT_SCHEMA: u16 = 1;

/// Shortest interval between durable writes for one terminal while output is
/// still arriving.
pub const DEFAULT_CHECKPOINT_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// Quiet interval after the last output before flushing a dirty screen even if
/// the throttle window has not elapsed yet.
pub const DEFAULT_CHECKPOINT_QUIESCENCE: Duration = Duration::from_secs(2);

/// Durable JSON document stored in an immutable screen checkpoint object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedScreenCheckpoint {
    pub schema_version: u16,
    pub observed_at: DateTime<Utc>,
    pub revision: u64,
    pub checkpoint: ScreenCheckpoint,
}

/// Typed failure while persisting or verifying a durable screen checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenCheckpointError {
    Missing,
    DigestMismatch,
    InvalidFormat,
    UnsupportedSchema(u16),
    RevisionMismatch,
    InvalidCheckpoint,
    TooLarge,
    BudgetExhausted,
    StoreUnavailable,
}

impl fmt::Display for ScreenCheckpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("screen checkpoint object is missing"),
            Self::DigestMismatch => f.write_str("screen checkpoint digest mismatch"),
            Self::InvalidFormat => f.write_str("screen checkpoint payload is malformed"),
            Self::UnsupportedSchema(version) => {
                write!(f, "unsupported screen checkpoint schema version {version}")
            }
            Self::RevisionMismatch => f.write_str("screen checkpoint revision mismatch"),
            Self::InvalidCheckpoint => f.write_str("screen checkpoint failed semantic validation"),
            Self::TooLarge => f.write_str("screen checkpoint exceeds maximum serialized size"),
            Self::BudgetExhausted => f.write_str("screen checkpoint retention budget is full"),
            Self::StoreUnavailable => f.write_str("screen checkpoint store is unavailable"),
        }
    }
}

impl std::error::Error for ScreenCheckpointError {}

/// Storage seam for immutable screen checkpoint objects.
pub trait ScreenCheckpointStore {
    /// Persist `bytes` under `(terminal_id, digest)` without overwriting an
    /// existing object. Returns the stored object size in bytes.
    ///
    /// # Errors
    /// Returns [`ScreenCheckpointError::StoreUnavailable`] when storage IO fails.
    fn write_immutable(
        &mut self,
        terminal_id: TerminalId,
        digest: &str,
        bytes: &[u8],
    ) -> Result<u64, ScreenCheckpointError>;

    /// Read raw bytes for `(terminal_id, digest)`, or `Ok(None)` when absent.
    ///
    /// # Errors
    /// Returns [`ScreenCheckpointError::StoreUnavailable`] when storage IO fails.
    fn read_immutable(
        &self,
        terminal_id: TerminalId,
        digest: &str,
    ) -> Result<Option<Vec<u8>>, ScreenCheckpointError>;

    /// Enumerate all retained `(terminal_id, digest, byte_len)` objects.
    ///
    /// # Errors
    /// Returns [`ScreenCheckpointError::StoreUnavailable`] when storage IO fails.
    fn list_objects(&self) -> Result<Vec<(TerminalId, String, u64)>, ScreenCheckpointError>;

    /// Remove one unreferenced object.
    ///
    /// # Errors
    /// Returns [`ScreenCheckpointError::StoreUnavailable`] when storage IO fails.
    fn remove_object(
        &mut self,
        terminal_id: TerminalId,
        digest: &str,
    ) -> Result<(), ScreenCheckpointError>;
}

/// Read-only verification seam used by IPC handlers to serve
/// `TerminalRequest::HistorySnapshot` after checking the shard pointer.
pub trait HistoryCheckpointReader: Send + Sync {
    /// Load and verify one persisted screen checkpoint referenced by a shard.
    ///
    /// # Errors
    /// Fails closed on missing, corrupted, mismatched, or invalid checkpoints.
    fn load_verified(
        &self,
        terminal_id: TerminalId,
        reference: &ScreenCheckpointRef,
    ) -> Result<PersistedScreenCheckpoint, ScreenCheckpointError>;
}

/// Compute lowercase 64-character SHA-256 hex digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .fold(String::with_capacity(64), |mut acc, byte| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{byte:02x}");
            acc
        })
}

/// Pure coordinator for C1 writes, verified reads, budget checks, and C3 GC.
pub struct ScreenCheckpointService<S> {
    store: S,
    max_total_bytes: u64,
}

impl<S: ScreenCheckpointStore> ScreenCheckpointService<S> {
    /// Construct a checkpoint service bounded by `max_total_bytes`.
    #[must_use]
    pub const fn new(store: S, max_total_bytes: u64) -> Self {
        Self {
            store,
            max_total_bytes,
        }
    }

    /// Borrow the underlying store.
    #[must_use]
    pub const fn store(&self) -> &S {
        &self.store
    }

    /// C1: validate, bound-check, hash, and immutably persist `checkpoint`.
    ///
    /// When the aggregate byte budget cannot admit the new object, returns
    /// [`ScreenCheckpointError::BudgetExhausted`] and skips the write instead
    /// of silently dropping retained history.
    ///
    /// # Errors
    /// Returns a typed [`ScreenCheckpointError`] when validation, size,
    /// budget, or storage fails.
    ///
    /// # Panics
    /// Cannot panic in practice: `sha256_hex` always produces a 64-character
    /// lowercase hex digest accepted by [`ScreenCheckpointRef::new`].
    pub fn save_checkpoint(
        &mut self,
        terminal_id: TerminalId,
        revision: u64,
        observed_at: DateTime<Utc>,
        checkpoint: &ScreenCheckpoint,
    ) -> Result<(ScreenCheckpointRef, u64), ScreenCheckpointError> {
        let doc = PersistedScreenCheckpoint {
            schema_version: PERSISTED_SCREEN_CHECKPOINT_SCHEMA,
            observed_at,
            revision,
            checkpoint: checkpoint.clone(),
        };
        let bytes = serde_json::to_vec(&doc).map_err(|_| ScreenCheckpointError::InvalidFormat)?;
        if bytes.len() > CHECKPOINT_BYTES_MAX {
            return Err(ScreenCheckpointError::TooLarge);
        }
        VtScreen::from_checkpoint(checkpoint)
            .map_err(|_| ScreenCheckpointError::InvalidCheckpoint)?;
        let digest = sha256_hex(&bytes);
        let existing = self.store.list_objects()?;
        let already_present = existing
            .iter()
            .find(|(id, d, _)| *id == terminal_id && d == &digest)
            .map(|(_, _, size)| *size);
        let stored_bytes = if let Some(size) = already_present {
            size
        } else {
            let total_bytes: u64 = existing.iter().map(|(_, _, size)| *size).sum();
            let candidate_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            if total_bytes.saturating_add(candidate_bytes) > self.max_total_bytes {
                return Err(ScreenCheckpointError::BudgetExhausted);
            }
            self.store.write_immutable(terminal_id, &digest, &bytes)?
        };
        let reference = ScreenCheckpointRef::new(digest, revision, observed_at)
            .expect("sha256_hex produces a valid checkpoint digest");
        Ok((reference, stored_bytes))
    }

    /// Read and strictly verify one checkpoint referenced by an owner shard.
    ///
    /// # Errors
    /// Fails closed on missing object, digest mismatch, malformed JSON,
    /// unsupported schema, revision mismatch, or invalid semantic screen.
    pub fn load_verified(
        &self,
        terminal_id: TerminalId,
        reference: &ScreenCheckpointRef,
    ) -> Result<PersistedScreenCheckpoint, ScreenCheckpointError> {
        let Some(bytes) = self.store.read_immutable(terminal_id, &reference.digest)? else {
            return Err(ScreenCheckpointError::Missing);
        };
        if bytes.len() > CHECKPOINT_BYTES_MAX {
            return Err(ScreenCheckpointError::TooLarge);
        }
        if sha256_hex(&bytes) != reference.digest {
            return Err(ScreenCheckpointError::DigestMismatch);
        }
        let doc: PersistedScreenCheckpoint =
            serde_json::from_slice(&bytes).map_err(|_| ScreenCheckpointError::InvalidFormat)?;
        if doc.schema_version != PERSISTED_SCREEN_CHECKPOINT_SCHEMA {
            return Err(ScreenCheckpointError::UnsupportedSchema(doc.schema_version));
        }
        if doc.revision != reference.revision {
            return Err(ScreenCheckpointError::RevisionMismatch);
        }
        VtScreen::from_checkpoint(&doc.checkpoint)
            .map_err(|_| ScreenCheckpointError::InvalidCheckpoint)?;
        Ok(doc)
    }

    /// C3: delete stored objects that are not present in `referenced`.
    ///
    /// # Errors
    /// Returns [`ScreenCheckpointError::StoreUnavailable`] if listing or
    /// removal fails.
    pub fn gc_unreferenced(
        &mut self,
        referenced: &BTreeSet<(TerminalId, String)>,
    ) -> Result<usize, ScreenCheckpointError> {
        let objects = self.store.list_objects()?;
        let mut removed = 0;
        for (terminal_id, digest, _) in objects {
            if !referenced.contains(&(terminal_id, digest.clone())) {
                self.store.remove_object(terminal_id, &digest)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalCheckpointTrack {
    persisted_revision: Option<u64>,
    persisted_at: Option<Duration>,
    observed_revision: u64,
    changed_at: Duration,
}

/// Pure throttle & quiescence policy deciding when each terminal's screen
/// should be persisted off the PTY critical section.
#[derive(Debug, Clone)]
pub struct CheckpointThrottle {
    min_interval: Duration,
    quiescence: Duration,
    tracks: BTreeMap<TerminalId, TerminalCheckpointTrack>,
}

impl Default for CheckpointThrottle {
    fn default() -> Self {
        Self::new(
            DEFAULT_CHECKPOINT_MIN_INTERVAL,
            DEFAULT_CHECKPOINT_QUIESCENCE,
        )
    }
}

impl CheckpointThrottle {
    /// Create a throttle with explicit minimum write interval and quiescence
    /// flush interval.
    #[must_use]
    pub fn new(min_interval: Duration, quiescence: Duration) -> Self {
        Self {
            min_interval,
            quiescence,
            tracks: BTreeMap::new(),
        }
    }

    /// Record a terminal's current `revision` at monotonic time `now` and return
    /// whether it is due for a durable checkpoint write.
    pub fn should_persist(
        &mut self,
        terminal_id: TerminalId,
        revision: u64,
        now: Duration,
    ) -> bool {
        let track = self
            .tracks
            .entry(terminal_id)
            .or_insert(TerminalCheckpointTrack {
                persisted_revision: None,
                persisted_at: None,
                observed_revision: revision,
                changed_at: now,
            });
        if track.observed_revision != revision {
            track.observed_revision = revision;
            track.changed_at = now;
        }
        if track.persisted_revision == Some(revision) {
            return false;
        }
        let interval_due = track
            .persisted_at
            .is_none_or(|last| now.saturating_sub(last) >= self.min_interval);
        let quiescent = now.saturating_sub(track.changed_at) >= self.quiescence;
        interval_due || quiescent
    }

    /// Record that `revision` was durably committed at monotonic time `now`.
    pub fn mark_persisted(&mut self, terminal_id: TerminalId, revision: u64, now: Duration) {
        let track = self
            .tracks
            .entry(terminal_id)
            .or_insert(TerminalCheckpointTrack {
                persisted_revision: None,
                persisted_at: None,
                observed_revision: revision,
                changed_at: now,
            });
        track.persisted_revision = Some(revision);
        track.persisted_at = Some(now);
    }

    /// Drop tracking state for terminals that are no longer live.
    pub fn retain_live(&mut self, live: &BTreeSet<TerminalId>) {
        self.tracks.retain(|id, _| live.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::time::Duration;

    use chrono::{TimeZone, Utc};
    use usagi_core::domain::id::TerminalId;
    use usagi_core::domain::terminal_launch::ScreenCheckpointRef;
    use usagi_core::usecase::vt_screen::{CHECKPOINT_BYTES_MAX, ScreenCheckpoint, VtScreen};

    use super::{
        CheckpointThrottle, PERSISTED_SCREEN_CHECKPOINT_SCHEMA, PersistedScreenCheckpoint,
        ScreenCheckpointError, ScreenCheckpointService, ScreenCheckpointStore, sha256_hex,
    };

    // Independent per-operation fault injection toggles for the in-memory checkpoint store test double.
    #[allow(clippy::struct_excessive_bools)]
    #[derive(Default)]
    struct MemoryCheckpointStore {
        objects: BTreeMap<(TerminalId, String), Vec<u8>>,
        fail_write: bool,
        fail_read: bool,
        fail_list: bool,
        fail_remove: bool,
    }

    impl ScreenCheckpointStore for MemoryCheckpointStore {
        fn write_immutable(
            &mut self,
            terminal_id: TerminalId,
            digest: &str,
            bytes: &[u8],
        ) -> Result<u64, ScreenCheckpointError> {
            if self.fail_write {
                return Err(ScreenCheckpointError::StoreUnavailable);
            }
            let entry = self
                .objects
                .entry((terminal_id, digest.to_owned()))
                .or_insert_with(|| bytes.to_vec());
            Ok(entry.len() as u64)
        }

        fn read_immutable(
            &self,
            terminal_id: TerminalId,
            digest: &str,
        ) -> Result<Option<Vec<u8>>, ScreenCheckpointError> {
            if self.fail_read {
                return Err(ScreenCheckpointError::StoreUnavailable);
            }
            Ok(self.objects.get(&(terminal_id, digest.to_owned())).cloned())
        }

        fn list_objects(&self) -> Result<Vec<(TerminalId, String, u64)>, ScreenCheckpointError> {
            if self.fail_list {
                return Err(ScreenCheckpointError::StoreUnavailable);
            }
            Ok(self
                .objects
                .iter()
                .map(|((id, digest), bytes)| (*id, digest.clone(), bytes.len() as u64))
                .collect())
        }

        fn remove_object(
            &mut self,
            terminal_id: TerminalId,
            digest: &str,
        ) -> Result<(), ScreenCheckpointError> {
            if self.fail_remove {
                return Err(ScreenCheckpointError::StoreUnavailable);
            }
            self.objects.remove(&(terminal_id, digest.to_owned()));
            Ok(())
        }
    }

    fn sample_checkpoint(text: &str) -> ScreenCheckpoint {
        let mut screen = VtScreen::new(4, 20);
        screen.advance(text.as_bytes());
        screen.checkpoint()
    }

    #[test]
    fn save_load_deduplicate_and_gc_unreferenced_objects() {
        let mut service =
            ScreenCheckpointService::new(MemoryCheckpointStore::default(), 1024 * 1024);
        let id = TerminalId::new();
        let ts = Utc.with_ymd_and_hms(2026, 8, 19, 12, 0, 0).unwrap();
        let cp1 = sample_checkpoint("hello");
        let cp2 = sample_checkpoint("hello world");

        let (ref1, size1) = service.save_checkpoint(id, 1, ts, &cp1).unwrap();
        assert!(size1 > 0);
        // Saving identical content deduplicates without adding bytes.
        let (ref1_dup, size1_dup) = service.save_checkpoint(id, 1, ts, &cp1).unwrap();
        assert_eq!(ref1_dup, ref1);
        assert_eq!(size1_dup, size1);

        let (ref2, _) = service.save_checkpoint(id, 2, ts, &cp2).unwrap();
        assert_ne!(ref1.digest, ref2.digest);
        assert_eq!(service.store().objects.len(), 2);

        let loaded = service.load_verified(id, &ref2).unwrap();
        assert_eq!(loaded.revision, 2);
        assert_eq!(loaded.checkpoint, cp2);

        // C3: keep only ref2; ref1 is collected.
        let keep = BTreeSet::from([(id, ref2.digest.clone())]);
        assert_eq!(service.gc_unreferenced(&keep).unwrap(), 1);
        assert_eq!(
            service.load_verified(id, &ref1),
            Err(ScreenCheckpointError::Missing)
        );
        assert!(service.load_verified(id, &ref2).is_ok());
    }

    // Single fail-closed matrix tests tampering, schema, revision, semantic validation, size limit, budget, and store error propagation on one service.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn fails_closed_on_tampering_schema_revision_validation_size_and_budget() {
        let id = TerminalId::new();
        let ts = Utc.with_ymd_and_hms(2026, 8, 19, 12, 0, 0).unwrap();
        let cp = sample_checkpoint("screen");

        // Budget exhaustion skips writes instead of evicting existing history.
        let mut tiny = ScreenCheckpointService::new(MemoryCheckpointStore::default(), 10);
        assert_eq!(
            tiny.save_checkpoint(id, 1, ts, &cp),
            Err(ScreenCheckpointError::BudgetExhausted)
        );

        // Invalid semantic checkpoint is rejected before save.
        let mut bad_cp = cp.clone();
        bad_cp.schema_version = 999;
        let mut service =
            ScreenCheckpointService::new(MemoryCheckpointStore::default(), 1024 * 1024);
        assert_eq!(
            service.save_checkpoint(id, 1, ts, &bad_cp),
            Err(ScreenCheckpointError::InvalidCheckpoint)
        );

        // Oversized checkpoint on save.
        let mut huge_cp = cp.clone();
        huge_cp.styles = vec!["x".repeat(CHECKPOINT_BYTES_MAX + 16)];
        assert_eq!(
            service.save_checkpoint(id, 1, ts, &huge_cp),
            Err(ScreenCheckpointError::TooLarge)
        );

        // Digest mismatch on read.
        let (reference, _) = service.save_checkpoint(id, 1, ts, &cp).unwrap();
        service
            .store
            .objects
            .insert((id, reference.digest.clone()), b"tampered".to_vec());
        assert_eq!(
            service.load_verified(id, &reference),
            Err(ScreenCheckpointError::DigestMismatch)
        );

        // Oversized payload on read.
        let huge_bytes = vec![b' '; CHECKPOINT_BYTES_MAX + 1];
        let huge_ref = ScreenCheckpointRef::new(sha256_hex(&huge_bytes), 1, ts).unwrap();
        service
            .store
            .objects
            .insert((id, huge_ref.digest.clone()), huge_bytes);
        assert_eq!(
            service.load_verified(id, &huge_ref),
            Err(ScreenCheckpointError::TooLarge)
        );

        // Malformed JSON whose digest matches.
        let bad_json = b"{not json".to_vec();
        let bad_json_ref = ScreenCheckpointRef::new(sha256_hex(&bad_json), 1, ts).unwrap();
        service
            .store
            .objects
            .insert((id, bad_json_ref.digest.clone()), bad_json);
        assert_eq!(
            service.load_verified(id, &bad_json_ref),
            Err(ScreenCheckpointError::InvalidFormat)
        );

        // Unsupported outer schema.
        let wrong_schema_bytes = serde_json::to_vec(&PersistedScreenCheckpoint {
            schema_version: PERSISTED_SCREEN_CHECKPOINT_SCHEMA + 1,
            observed_at: ts,
            revision: 1,
            checkpoint: cp.clone(),
        })
        .unwrap();
        let wrong_schema_ref =
            ScreenCheckpointRef::new(sha256_hex(&wrong_schema_bytes), 1, ts).unwrap();
        service
            .store
            .objects
            .insert((id, wrong_schema_ref.digest.clone()), wrong_schema_bytes);
        assert_eq!(
            service.load_verified(id, &wrong_schema_ref),
            Err(ScreenCheckpointError::UnsupportedSchema(2))
        );

        // Revision mismatch between reference and stored doc.
        let rev_bytes = serde_json::to_vec(&PersistedScreenCheckpoint {
            schema_version: PERSISTED_SCREEN_CHECKPOINT_SCHEMA,
            observed_at: ts,
            revision: 4,
            checkpoint: cp.clone(),
        })
        .unwrap();
        let rev_ref = ScreenCheckpointRef::new(sha256_hex(&rev_bytes), 5, ts).unwrap();
        service
            .store
            .objects
            .insert((id, rev_ref.digest.clone()), rev_bytes);
        assert_eq!(
            service.load_verified(id, &rev_ref),
            Err(ScreenCheckpointError::RevisionMismatch)
        );

        // Invalid inner semantic checkpoint on read.
        let invalid_inner_bytes = serde_json::to_vec(&PersistedScreenCheckpoint {
            schema_version: PERSISTED_SCREEN_CHECKPOINT_SCHEMA,
            observed_at: ts,
            revision: 1,
            checkpoint: bad_cp,
        })
        .unwrap();
        let invalid_inner_ref =
            ScreenCheckpointRef::new(sha256_hex(&invalid_inner_bytes), 1, ts).unwrap();
        service
            .store
            .objects
            .insert((id, invalid_inner_ref.digest.clone()), invalid_inner_bytes);
        assert_eq!(
            service.load_verified(id, &invalid_inner_ref),
            Err(ScreenCheckpointError::InvalidCheckpoint)
        );

        // Store errors propagate.
        let mut broken = ScreenCheckpointService::new(
            MemoryCheckpointStore {
                fail_write: true,
                fail_read: true,
                fail_list: true,
                fail_remove: true,
                objects: BTreeMap::new(),
            },
            1024 * 1024,
        );
        assert_eq!(
            broken.save_checkpoint(id, 1, ts, &cp),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        broken.store.fail_list = false;
        assert_eq!(
            broken.save_checkpoint(id, 1, ts, &cp),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        assert_eq!(
            broken.load_verified(id, &reference),
            Err(ScreenCheckpointError::StoreUnavailable)
        );
        broken
            .store
            .objects
            .insert((id, reference.digest.clone()), b"{}".to_vec());
        assert_eq!(
            broken.gc_unreferenced(&BTreeSet::new()),
            Err(ScreenCheckpointError::StoreUnavailable)
        );

        // Display coverage for every variant.
        for error in [
            ScreenCheckpointError::Missing,
            ScreenCheckpointError::DigestMismatch,
            ScreenCheckpointError::InvalidFormat,
            ScreenCheckpointError::UnsupportedSchema(9),
            ScreenCheckpointError::RevisionMismatch,
            ScreenCheckpointError::InvalidCheckpoint,
            ScreenCheckpointError::TooLarge,
            ScreenCheckpointError::BudgetExhausted,
            ScreenCheckpointError::StoreUnavailable,
        ] {
            assert_ne!(error.to_string(), "");
        }
    }

    #[test]
    fn throttle_respects_interval_quiescence_and_live_retention() {
        let mut throttle = CheckpointThrottle::default();
        let id = TerminalId::new();
        let other = TerminalId::new();

        // First observation is immediately due.
        assert!(throttle.should_persist(id, 1, Duration::from_secs(0)));
        throttle.mark_persisted(id, 1, Duration::from_secs(0));
        // Unchanged revision is never re-persisted.
        assert!(!throttle.should_persist(id, 1, Duration::from_secs(10)));

        // Rapid change before interval & quiescence is throttled.
        assert!(!throttle.should_persist(id, 2, Duration::from_secs(1)));
        // After quiescence (2s since revision 2 at t=1), it becomes due even before 5s interval.
        assert!(throttle.should_persist(id, 2, Duration::from_secs(3)));
        throttle.mark_persisted(id, 2, Duration::from_secs(3));

        // Continuous changes hit the 5s minimum interval even without quiescence.
        assert!(!throttle.should_persist(id, 3, Duration::from_secs(6)));
        assert!(throttle.should_persist(id, 4, Duration::from_secs(8)));

        // mark_persisted on untracked id initializes cleanly.
        throttle.mark_persisted(other, 1, Duration::from_secs(8));
        throttle.retain_live(&BTreeSet::from([id]));
        assert!(throttle.should_persist(other, 1, Duration::from_secs(9)));
    }

    #[test]
    fn save_checkpoint_scopes_dedup_by_terminal_and_enforces_cumulative_budget() {
        let mut screen = VtScreen::new(2, 8);
        screen.advance(b"same");
        let cp = screen.checkpoint();
        let ts = Utc.with_ymd_and_hms(2026, 4, 21, 12, 0, 0).unwrap();
        let first = TerminalId::new();
        let second = TerminalId::new();

        // Identical checkpoint bytes for a second terminal must still be written
        // under `second`, not skipped because `first` already has the digest.
        let mut service =
            ScreenCheckpointService::new(MemoryCheckpointStore::default(), 1024 * 1024);
        let (ref1, bytes1) = service.save_checkpoint(first, 1, ts, &cp).unwrap();
        let (ref2, bytes2) = service.save_checkpoint(second, 1, ts, &cp).unwrap();
        assert_eq!(ref1.digest, ref2.digest);
        assert_eq!(bytes1, bytes2);
        assert!(service.load_verified(first, &ref1).is_ok());
        assert!(service.load_verified(second, &ref2).is_ok());

        // Cumulative total budget must reject when `existing + candidate > max_total_bytes`
        // even though `candidate <= max_total_bytes`, and accept at exact equality.
        let mut tight =
            ScreenCheckpointService::new(MemoryCheckpointStore::default(), bytes1 * 2 - 1);
        let (_, _) = tight.save_checkpoint(first, 1, ts, &cp).unwrap();
        assert_eq!(
            tight.save_checkpoint(second, 1, ts, &cp),
            Err(ScreenCheckpointError::BudgetExhausted)
        );

        let mut exact = ScreenCheckpointService::new(MemoryCheckpointStore::default(), bytes1 * 2);
        let (_, _) = exact.save_checkpoint(first, 1, ts, &cp).unwrap();
        let (exact_ref, _) = exact.save_checkpoint(second, 1, ts, &cp).unwrap();
        assert!(exact.load_verified(second, &exact_ref).is_ok());
    }
}
