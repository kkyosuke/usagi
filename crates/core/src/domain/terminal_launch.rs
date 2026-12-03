//! Safe, terminal-only launch vocabulary.
//!
//! This intentionally has no agent profile, command string, secret value, or
//! PTY dependency. A daemon resolves the selected profile from trusted local
//! configuration; clients can only select its stable identity.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::{
    agent::EnvironmentVariableName,
    id::{
        SessionId, TerminalContinuationRef, TerminalRef, TerminalResumeSourceId, WorkspaceId,
        WorktreeId,
    },
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct TerminalProfileId(String);

impl<'de> Deserialize<'de> for TerminalProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl TerminalProfileId {
    /// Creates a canonical terminal profile ID.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalLaunchValidationError::InvalidProfileId`] for an
    /// empty or non-canonical identifier.
    pub fn new(value: impl Into<String>) -> Result<Self, TerminalLaunchValidationError> {
        let value = value.into();
        (!value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
        .then_some(Self(value))
        .ok_or(TerminalLaunchValidationError::InvalidProfileId)
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl fmt::Display for TerminalProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The registered resource scope in which the daemon may launch a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalLaunchScope {
    pub workspace_id: WorkspaceId,
    pub session_id: Option<SessionId>,
    pub worktree_id: WorktreeId,
}
/// The canonical intent digest that decides whether two launches carrying the
/// same producer `OperationId` are the same request.
///
/// It covers exactly what makes a launch distinct — the trusted profile
/// selector, the fully fenced scope, and the requested geometry — so a repeated
/// delivery replays the recorded terminal while a different scope, profile, or
/// geometry under the same id is an idempotency conflict (#518).
#[must_use]
pub fn canonical_launch_digest(request: &TerminalLaunchRequest, cols: u16, rows: u16) -> String {
    let scope = &request.scope;
    format!(
        "v1|{}|{}|{}|{}|{cols}x{rows}",
        request.profile_id.as_str(),
        scope.workspace_id.as_str(),
        scope
            .session_id
            .map_or_else(|| "root".to_owned(), |session| session.as_str()),
        scope.worktree_id.as_str(),
    )
}

/// Client-visible intent. It deliberately contains no command, argv, cwd, or env.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalLaunchRequest {
    pub profile_id: TerminalProfileId,
    pub scope: TerminalLaunchScope,
}

/// Which daemon owner produced an inventory entry. A client projects an
/// `Agent` entry into an Agent pane tab and a `Terminal` entry into a generic
/// terminal tab; both carry the same fenced [`TerminalRef`] stream identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    Terminal,
    Agent,
}

/// One daemon-owned runtime in a requested scope, as returned by the terminal
/// `Inventory` request. It carries only the fenced [`TerminalRef`], the owning
/// [`TerminalKind`], and whether the current daemon generation still owns a
/// running PTY that a client may attach to (`live`). It never carries argv,
/// environment values, secrets, or provider transcript, so it is safe to send
/// on the wire and to persist in a durable snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInventoryEntry {
    pub terminal: TerminalRef,
    pub kind: TerminalKind,
    pub live: bool,
}

/// Non-secret, immutable provenance saved before an external PTY spawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableTerminalLaunchSnapshot {
    pub schema_version: u16,
    pub request: TerminalLaunchRequest,
    pub profile_revision: u32,
    pub program: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    pub working_directory: PathBuf,
    pub environment_allowlist: BTreeSet<EnvironmentVariableName>,
}
impl DurableTerminalLaunchSnapshot {
    pub const SCHEMA_VERSION: u16 = 1;
    /// Constructs the non-secret durable boundary for a resolved profile.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the profile revision, program, or working
    /// directory cannot safely describe a process launch.
    pub fn new(
        request: TerminalLaunchRequest,
        profile_revision: u32,
        program: impl Into<String>,
        arguments: Vec<String>,
        working_directory: PathBuf,
        environment_allowlist: impl IntoIterator<Item = EnvironmentVariableName>,
    ) -> Result<Self, TerminalLaunchValidationError> {
        let program = program.into();
        if profile_revision == 0 {
            return Err(TerminalLaunchValidationError::InvalidProfileRevision);
        }
        if program.is_empty()
            || program.contains('\0')
            || arguments.iter().any(|arg| arg.contains('\0'))
        {
            return Err(TerminalLaunchValidationError::InvalidProgram);
        }
        if working_directory.as_os_str().is_empty() {
            return Err(TerminalLaunchValidationError::InvalidWorkingDirectory);
        }
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION,
            request,
            profile_revision,
            program,
            arguments,
            working_directory,
            environment_allowlist: environment_allowlist.into_iter().collect(),
        })
    }
}

/// Ephemeral resolved values for one spawn. Values are never serializable or durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTerminalLaunch {
    pub snapshot: DurableTerminalLaunchSnapshot,
    pub environment: BTreeMap<EnvironmentVariableName, String>,
}
impl ResolvedTerminalLaunch {
    /// Pairs the durable snapshot with ephemeral non-secret environment values.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalLaunchValidationError::InvalidEnvironment`] when a
    /// value is not allowlisted or contains a NUL byte.
    pub fn new(
        snapshot: DurableTerminalLaunchSnapshot,
        environment: BTreeMap<EnvironmentVariableName, String>,
    ) -> Result<Self, TerminalLaunchValidationError> {
        if environment
            .keys()
            .any(|name| !snapshot.environment_allowlist.contains(name))
            || environment.values().any(|value| value.contains('\0'))
        {
            return Err(TerminalLaunchValidationError::InvalidEnvironment);
        }
        Ok(Self {
            snapshot,
            environment,
        })
    }
}

/// Opaque reference to one immutable durable screen checkpoint object.
///
/// It deliberately carries no filesystem path: clients echo this reference back
/// to the daemon's `history_snapshot` request so the daemon verifies the shard
/// pointer and SHA-256 digest before returning a bounded semantic screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScreenCheckpointRef {
    pub digest: String,
    pub revision: u64,
    pub observed_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct ScreenCheckpointRefWire {
    digest: String,
    revision: u64,
    observed_at: DateTime<Utc>,
}

impl<'de> Deserialize<'de> for ScreenCheckpointRef {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = ScreenCheckpointRefWire::deserialize(deserializer)?;
        Self::new(wire.digest, wire.revision, wire.observed_at).map_err(serde::de::Error::custom)
    }
}

impl ScreenCheckpointRef {
    /// Builds a validated screen checkpoint reference.
    ///
    /// # Errors
    ///
    /// Returns [`ScreenCheckpointRefError::InvalidDigest`] unless `digest` is
    /// a 64-character lowercase hexadecimal SHA-256 string.
    pub fn new(
        digest: impl Into<String>,
        revision: u64,
        observed_at: DateTime<Utc>,
    ) -> Result<Self, ScreenCheckpointRefError> {
        let digest = digest.into();
        let valid = digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return Err(ScreenCheckpointRefError::InvalidDigest);
        }
        Ok(Self {
            digest,
            revision,
            observed_at,
        })
    }
}

/// A malformed [`ScreenCheckpointRef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenCheckpointRefError {
    InvalidDigest,
}

impl fmt::Display for ScreenCheckpointRefError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("screen checkpoint digest must be 64 lowercase hex characters")
    }
}

impl std::error::Error for ScreenCheckpointRefError {}

/// Exact target identifying one interrupted generic terminal to resume.
///
/// The client carries only daemon-issued opaque identities and profile
/// metadata — never a cwd, shell argv, or environment value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResumeTarget {
    pub workspace_id: WorkspaceId,
    pub session_id: Option<SessionId>,
    pub worktree_id: WorktreeId,
    pub profile_id: TerminalProfileId,
    pub profile_revision: u32,
    pub continuation: TerminalContinuationRef,
    pub source_id: TerminalResumeSourceId,
    pub source_terminal: TerminalRef,
}

impl TerminalResumeTarget {
    /// Verifies that scope dimensions and profile revision are internally consistent.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalLaunchValidationError::InvalidProfileRevision`] when
    /// `profile_revision == 0`, or [`TerminalLaunchValidationError::ScopeMismatch`]
    /// when `source_terminal` disagrees with the target scope.
    pub fn validate(&self) -> Result<(), TerminalLaunchValidationError> {
        if self.profile_revision == 0 {
            return Err(TerminalLaunchValidationError::InvalidProfileRevision);
        }
        if self.source_terminal.workspace_id != self.workspace_id
            || self.source_terminal.session_id != self.session_id
            || self.source_terminal.worktree_id != self.worktree_id
        {
            return Err(TerminalLaunchValidationError::ScopeMismatch);
        }
        Ok(())
    }

    /// Scope addressed by this resume target.
    #[must_use]
    pub fn scope(&self) -> TerminalLaunchScope {
        TerminalLaunchScope {
            workspace_id: self.workspace_id,
            session_id: self.session_id,
            worktree_id: self.worktree_id,
        }
    }
}

/// Durable resume relation recorded alongside a generic terminal record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResumeRelation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from: Option<TerminalResumeSourceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<TerminalRef>,
}

/// Canonical intent digest deciding whether two `ResumeTerminal` requests
/// carrying the same producer `OperationId` describe the exact same resume.
#[must_use]
pub fn canonical_resume_digest(target: &TerminalResumeTarget, cols: u16, rows: u16) -> String {
    format!(
        "resume-v1|{}|{}|{}|{}|{}|{}|{}|{}|{}|{cols}x{rows}",
        target.profile_id.as_str(),
        target.profile_revision,
        target.workspace_id.as_str(),
        target
            .session_id
            .map_or_else(|| "root".to_owned(), |session| session.as_str()),
        target.worktree_id.as_str(),
        target.continuation.as_str(),
        target.source_id.as_str(),
        target.source_terminal.daemon_generation.as_str(),
        target.source_terminal.terminal_id.as_str(),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalLaunchValidationError {
    InvalidProfileId,
    InvalidProfileRevision,
    InvalidProgram,
    InvalidWorkingDirectory,
    InvalidEnvironment,
    UnknownProfile { profile_id: TerminalProfileId },
    DisabledProfile { profile_id: TerminalProfileId },
    ProfileRevisionMismatch { expected: u32, actual: u32 },
    SnapshotSchemaMismatch { expected: u16, actual: u16 },
    ScopeMismatch,
}
impl fmt::Display for TerminalLaunchValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "terminal launch validation failed: {self:?}")
    }
}
impl std::error::Error for TerminalLaunchValidationError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::id::{SessionId, WorkspaceId, WorktreeId};
    fn request() -> TerminalLaunchRequest {
        TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
        }
    }
    #[test]
    fn the_canonical_digest_separates_scope_profile_and_geometry() {
        let base = request();
        let digest = canonical_launch_digest(&base, 80, 24);
        assert_eq!(digest, canonical_launch_digest(&base, 80, 24));
        // Geometry, profile, and every scope component are part of the identity.
        assert_ne!(digest, canonical_launch_digest(&base, 120, 24));
        assert_ne!(digest, canonical_launch_digest(&base, 80, 48));
        let other_profile = TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("other-shell").unwrap(),
            scope: base.scope.clone(),
        };
        assert_ne!(digest, canonical_launch_digest(&other_profile, 80, 24));
        let root = TerminalLaunchRequest {
            profile_id: base.profile_id.clone(),
            scope: TerminalLaunchScope {
                session_id: None,
                ..base.scope
            },
        };
        let root_digest = canonical_launch_digest(&root, 80, 24);
        assert_ne!(digest, root_digest);
        assert!(root_digest.contains("root"));
        assert_ne!(digest, canonical_launch_digest(&request(), 80, 24));
    }

    #[test]
    fn request_is_selection_only_and_snapshot_redacts_values() {
        let snapshot = DurableTerminalLaunchSnapshot::new(
            request(),
            1,
            "/bin/sh",
            vec!["-l".into(), "-i".into()],
            PathBuf::from("."),
            [EnvironmentVariableName::new("TERM").unwrap()],
        )
        .unwrap();
        let resolved = ResolvedTerminalLaunch::new(
            snapshot.clone(),
            BTreeMap::from([(
                EnvironmentVariableName::new("TERM").unwrap(),
                "xterm-256color".into(),
            )]),
        )
        .unwrap();
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("xterm-256color"));
        assert_eq!(resolved.environment.len(), 1);
    }
    #[test]
    fn rejects_untrusted_or_invalid_values() {
        assert!(TerminalProfileId::new("bad value").is_err());
        assert!(TerminalProfileId::new("a".repeat(65)).is_err());
        assert_eq!(
            TerminalProfileId::new("shell").unwrap().to_string(),
            "shell"
        );
        let snapshot =
            DurableTerminalLaunchSnapshot::new(request(), 1, "", vec![], PathBuf::from("."), [])
                .unwrap_err();
        assert_eq!(snapshot, TerminalLaunchValidationError::InvalidProgram);
        assert_eq!(
            DurableTerminalLaunchSnapshot::new(
                request(),
                1,
                "sh\0",
                vec![],
                PathBuf::from("."),
                []
            )
            .unwrap_err(),
            TerminalLaunchValidationError::InvalidProgram
        );
        assert_eq!(
            DurableTerminalLaunchSnapshot::new(request(), 0, "sh", vec![], PathBuf::from("."), [])
                .unwrap_err(),
            TerminalLaunchValidationError::InvalidProfileRevision
        );
        assert_eq!(
            DurableTerminalLaunchSnapshot::new(request(), 1, "sh", vec![], PathBuf::new(), [])
                .unwrap_err(),
            TerminalLaunchValidationError::InvalidWorkingDirectory
        );
        let snapshot =
            DurableTerminalLaunchSnapshot::new(request(), 1, "sh", vec![], PathBuf::from("."), [])
                .unwrap();
        assert_eq!(
            ResolvedTerminalLaunch::new(
                snapshot,
                BTreeMap::from([(EnvironmentVariableName::new("TERM").unwrap(), "x".into())])
            )
            .unwrap_err(),
            TerminalLaunchValidationError::InvalidEnvironment
        );
        let snapshot = DurableTerminalLaunchSnapshot::new(
            request(),
            1,
            "sh",
            vec![],
            PathBuf::from("."),
            [EnvironmentVariableName::new("TERM").unwrap()],
        )
        .unwrap();
        assert_eq!(
            ResolvedTerminalLaunch::new(
                snapshot,
                BTreeMap::from([(
                    EnvironmentVariableName::new("TERM").unwrap(),
                    "bad\0".into()
                )])
            )
            .unwrap_err(),
            TerminalLaunchValidationError::InvalidEnvironment
        );
    }
    #[test]
    fn typed_errors_are_displayable() {
        let profile = TerminalProfileId::new("login-shell").unwrap();
        assert_eq!(profile.as_str(), "login-shell");
        let errors = [
            TerminalLaunchValidationError::InvalidProfileId,
            TerminalLaunchValidationError::InvalidProfileRevision,
            TerminalLaunchValidationError::InvalidProgram,
            TerminalLaunchValidationError::InvalidWorkingDirectory,
            TerminalLaunchValidationError::InvalidEnvironment,
            TerminalLaunchValidationError::UnknownProfile {
                profile_id: profile.clone(),
            },
            TerminalLaunchValidationError::DisabledProfile {
                profile_id: profile,
            },
            TerminalLaunchValidationError::ProfileRevisionMismatch {
                expected: 1,
                actual: 2,
            },
            TerminalLaunchValidationError::SnapshotSchemaMismatch {
                expected: 1,
                actual: 2,
            },
            TerminalLaunchValidationError::ScopeMismatch,
        ];
        assert!(errors.iter().all(|error| {
            error
                .to_string()
                .starts_with("terminal launch validation failed")
        }));
        assert_eq!(
            serde_json::from_str::<TerminalProfileId>("\"login-shell\"")
                .unwrap()
                .as_str(),
            "login-shell"
        );
        for bad in ["\"\"", "\"bad|pipe\"", "\"UPPER\""] {
            assert!(serde_json::from_str::<TerminalProfileId>(bad).is_err());
        }
    }

    #[test]
    fn screen_checkpoint_ref_validates_and_round_trips() {
        use super::{ScreenCheckpointRef, ScreenCheckpointRefError};
        use chrono::{TimeZone, Utc};

        let valid_digest = "a".repeat(64);
        let ts = Utc.with_ymd_and_hms(2026, 8, 19, 12, 30, 0).unwrap();
        let checkpoint = ScreenCheckpointRef::new(valid_digest, 7, ts).unwrap();
        let encoded = serde_json::to_string(&checkpoint).unwrap();
        assert_eq!(
            serde_json::from_str::<ScreenCheckpointRef>(&encoded).unwrap(),
            checkpoint
        );
        assert_eq!(
            ScreenCheckpointRef::new("short", 1, ts),
            Err(ScreenCheckpointRefError::InvalidDigest)
        );
        assert_eq!(
            ScreenCheckpointRef::new("A".repeat(64), 1, ts),
            Err(ScreenCheckpointRefError::InvalidDigest)
        );
        assert!(
            ScreenCheckpointRefError::InvalidDigest
                .to_string()
                .contains("64 lowercase hex")
        );
        let bad_json = format!(
            "{{\"digest\":\"bad\",\"revision\":1,\"observed_at\":\"{}\"}}",
            ts.to_rfc3339()
        );
        assert!(serde_json::from_str::<ScreenCheckpointRef>(&bad_json).is_err());
    }

    #[test]
    fn resume_target_and_relation_validate_and_round_trip() {
        use super::{TerminalResumeRelation, TerminalResumeTarget, canonical_resume_digest};
        use crate::domain::id::{
            DaemonGeneration, TerminalContinuationRef, TerminalId, TerminalRef,
            TerminalResumeSourceId,
        };

        let workspace_id = WorkspaceId::new();
        let session_id = Some(SessionId::new());
        let worktree_id = WorktreeId::new();
        let source_terminal = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id,
            session_id,
            worktree_id,
        };
        let target = TerminalResumeTarget {
            workspace_id,
            session_id,
            worktree_id,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: TerminalContinuationRef::new(),
            source_id: TerminalResumeSourceId::new(),
            source_terminal: source_terminal.clone(),
        };
        assert_eq!(target.validate(), Ok(()));
        assert_eq!(
            target.scope(),
            TerminalLaunchScope {
                workspace_id,
                session_id,
                worktree_id,
            }
        );

        let mut bad_rev = target.clone();
        bad_rev.profile_revision = 0;
        assert_eq!(
            bad_rev.validate(),
            Err(TerminalLaunchValidationError::InvalidProfileRevision)
        );
        let mut bad_scope = target.clone();
        bad_scope.source_terminal.workspace_id = WorkspaceId::new();
        assert_eq!(
            bad_scope.validate(),
            Err(TerminalLaunchValidationError::ScopeMismatch)
        );
        let mut bad_session = target.clone();
        bad_session.source_terminal.session_id = None;
        assert_eq!(
            bad_session.validate(),
            Err(TerminalLaunchValidationError::ScopeMismatch)
        );
        let mut bad_worktree = target.clone();
        bad_worktree.source_terminal.worktree_id = WorktreeId::new();
        assert_eq!(
            bad_worktree.validate(),
            Err(TerminalLaunchValidationError::ScopeMismatch)
        );

        let d1 = canonical_resume_digest(&target, 80, 24);
        assert_eq!(d1, canonical_resume_digest(&target, 80, 24));
        assert_ne!(d1, canonical_resume_digest(&target, 120, 24));
        let mut root_target = target.clone();
        root_target.session_id = None;
        root_target.source_terminal.session_id = None;
        assert!(canonical_resume_digest(&root_target, 80, 24).contains("|root|"));

        let relation = TerminalResumeRelation {
            resumed_from: Some(target.source_id),
            superseded_by: Some(source_terminal),
        };
        let rel_json = serde_json::to_string(&relation).unwrap();
        assert_eq!(
            serde_json::from_str::<TerminalResumeRelation>(&rel_json).unwrap(),
            relation
        );
        assert_eq!(
            serde_json::from_str::<TerminalResumeRelation>("{}").unwrap(),
            TerminalResumeRelation::default()
        );
    }
}
