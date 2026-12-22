use super::{
    AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId, AgentRuntimeRef, ClientId,
    CompletionFence, ConnectionId, DaemonGeneration, IdParseError, OperationId, ProtocolVersion,
    ProtocolVersionError, RequestId, ScopeError, SessionId, TerminalContinuationRef, TerminalId,
    TerminalRef, TerminalResumeSourceId, WorkspaceId, WorktreeId,
};

fn terminal(session_id: Option<SessionId>) -> TerminalRef {
    TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id,
        worktree_id: WorktreeId::new(),
    }
}

#[test]
fn resource_ids_round_trip_through_canonical_text_and_serde() {
    let ids = [
        WorkspaceId::new().as_str(),
        SessionId::new().as_str(),
        WorktreeId::new().as_str(),
        TerminalId::new().as_str(),
        AgentRuntimeId::new().as_str(),
        AgentContinuationRef::new().as_str(),
        AgentResumeSourceId::new().as_str(),
        TerminalContinuationRef::new().as_str(),
        TerminalResumeSourceId::new().as_str(),
        ClientId::new().as_str(),
        ConnectionId::new().as_str(),
        RequestId::new().as_str(),
        DaemonGeneration::new().as_str(),
    ];
    assert!(
        ids.iter()
            .all(|id| id.len() == 36 && id == &id.to_lowercase())
    );

    let id = WorkspaceId::new();
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(serde_json::from_str::<WorkspaceId>(&json).unwrap(), id);
    assert_eq!(WorkspaceId::parse(&id.as_str()).unwrap(), id);
    assert_eq!(id.to_string(), id.as_str());

    let continuation = TerminalContinuationRef::new();
    let continuation_json = serde_json::to_string(&continuation).unwrap();
    assert_eq!(
        serde_json::from_str::<TerminalContinuationRef>(&continuation_json).unwrap(),
        continuation
    );
    assert_eq!(
        TerminalContinuationRef::parse(&continuation.as_str()).unwrap(),
        continuation
    );
    assert_eq!(continuation.to_string(), continuation.as_str());

    let resume_source = TerminalResumeSourceId::new();
    let resume_source_json = serde_json::to_string(&resume_source).unwrap();
    assert_eq!(
        serde_json::from_str::<TerminalResumeSourceId>(&resume_source_json).unwrap(),
        resume_source
    );
    assert_eq!(
        TerminalResumeSourceId::parse(&resume_source.as_str()).unwrap(),
        resume_source
    );
    assert_eq!(resume_source.to_string(), resume_source.as_str());
}

#[test]
fn ids_keep_the_same_wire_text_for_display_and_serde() {
    let text = "018f1234-5678-7abc-9def-0123456789ab";
    let json = r#""018f1234-5678-7abc-9def-0123456789ab""#;
    let escaped = r#""018\u00661234-5678-7abc-9def-0123456789ab""#;
    let resource = WorkspaceId::parse(text).unwrap();
    let operation = OperationId::parse(text).unwrap();

    assert_eq!(resource.as_str(), text);
    assert_eq!(operation.as_str(), text);
    assert_eq!(format!("{resource:>42.8}"), text);
    assert_eq!(format!("{operation:>42.8}"), text);
    assert_eq!(serde_json::to_string(&resource).unwrap(), json);
    assert_eq!(serde_json::to_string(&operation).unwrap(), json);
    assert_eq!(
        serde_json::from_str::<WorkspaceId>(escaped).unwrap(),
        resource
    );
    assert_eq!(
        serde_json::from_reader::<_, OperationId>(escaped.as_bytes()).unwrap(),
        operation
    );
    assert_eq!(
        serde_json::from_value::<OperationId>(text.into()).unwrap(),
        operation
    );
}

#[test]
fn id_deserialization_accepts_utf8_bytes_and_rejects_invalid_strings() {
    use serde::Deserialize;
    use serde::de::value::{BytesDeserializer, Error};

    let text = "550e8400-e29b-41d4-a716-446655440000";
    let bytes = BytesDeserializer::<Error>::new(text.as_bytes());
    assert_eq!(
        WorkspaceId::deserialize(bytes).unwrap(),
        WorkspaceId::parse(text).unwrap()
    );
    let invalid = BytesDeserializer::<Error>::new(&[0xff]);
    assert!(
        WorkspaceId::deserialize(invalid)
            .unwrap_err()
            .to_string()
            .contains("expected a string")
    );
    assert!(
        serde_json::from_str::<OperationId>("42")
            .unwrap_err()
            .to_string()
            .contains("expected a string")
    );
}

#[test]
fn operation_id_rejects_noncanonical_text_before_checking_the_version() {
    for (text, error) in [
        ("not-an-id", IdParseError::InvalidUuid),
        (
            "550E8400-E29B-41D4-A716-446655440000",
            IdParseError::NonCanonical,
        ),
        (
            "550e8400e29b41d4a716446655440000",
            IdParseError::NonCanonical,
        ),
        (
            "550e8400-e29b-41d4-a716-446655440000",
            IdParseError::WrongVersion {
                expected: 7,
                actual: Some(4),
            },
        ),
    ] {
        assert_eq!(OperationId::parse(text).unwrap_err(), error);
        let json = serde_json::to_string(text).unwrap();
        let wire_error = serde_json::from_str::<OperationId>(&json).unwrap_err();
        assert_eq!(wire_error.to_string(), error.to_string());
    }
}

#[test]
fn ids_reject_invalid_and_noncanonical_input() {
    assert_eq!(
        WorkspaceId::parse("not-an-id"),
        Err(IdParseError::InvalidUuid)
    );
    assert_eq!(
        WorkspaceId::parse("550E8400-E29B-41D4-A716-446655440000"),
        Err(IdParseError::NonCanonical)
    );
    assert!(serde_json::from_str::<WorkspaceId>("\"not-an-id\"").is_err());
    assert!(IdParseError::InvalidUuid.to_string().contains("UUID"));
    assert!(IdParseError::NonCanonical.to_string().contains("canonical"));
}

#[test]
fn operation_id_is_uuid_v7_and_rejects_other_uuid_versions() {
    let operation = OperationId::new();
    assert_eq!(OperationId::parse(&operation.as_str()).unwrap(), operation);
    assert_eq!(
        serde_json::from_str::<OperationId>(&serde_json::to_string(&operation).unwrap()).unwrap(),
        operation
    );
    assert!(matches!(
        OperationId::parse(&WorkspaceId::new().as_str()),
        Err(IdParseError::WrongVersion {
            expected: 7,
            actual: Some(4)
        })
    ));
    assert!(
        IdParseError::WrongVersion {
            expected: 7,
            actual: Some(4),
        }
        .to_string()
        .contains("UUIDv7")
    );
    assert_eq!(operation.to_string(), operation.as_str());
}

#[test]
fn protocol_version_reserves_zero_generation() {
    assert_eq!(
        ProtocolVersion::new(0, 1),
        Err(ProtocolVersionError::ZeroGeneration)
    );
    let version = ProtocolVersion::new(2, 3).unwrap();
    assert_eq!(
        serde_json::from_str::<ProtocolVersion>(&serde_json::to_string(&version).unwrap()).unwrap(),
        version
    );
    assert_eq!(
        ProtocolVersionError::ZeroGeneration.to_string(),
        "protocol generation must be greater than zero"
    );
    assert!(serde_json::from_str::<ProtocolVersion>("{\"generation\":0,\"revision\":1}").is_err());
}

#[test]
fn terminal_fence_rejects_every_stale_scope_dimension() {
    let current = terminal(Some(SessionId::new()));
    let cases = [
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            ..current.clone()
        },
        TerminalRef {
            terminal_id: TerminalId::new(),
            ..current.clone()
        },
        TerminalRef {
            workspace_id: WorkspaceId::new(),
            ..current.clone()
        },
        TerminalRef {
            session_id: Some(SessionId::new()),
            ..current.clone()
        },
        TerminalRef {
            worktree_id: WorktreeId::new(),
            ..current
        },
    ];
    assert!(current.fences(&current));
    assert!(cases.iter().all(|candidate| !current.fences(candidate)));
}

#[test]
fn runtime_scope_requires_its_terminal_session_and_runtime_id() {
    let session = SessionId::new();
    let scoped_terminal = terminal(Some(session));
    let current =
        AgentRuntimeRef::new(AgentRuntimeId::new(), scoped_terminal, Some(session)).unwrap();
    let other = AgentRuntimeRef::new(
        AgentRuntimeId::new(),
        current.terminal.clone(),
        Some(session),
    )
    .unwrap();
    assert!(!current.fences(&other));
    // A session runtime cannot host a workspace-root terminal, and vice versa.
    assert_eq!(
        AgentRuntimeRef::new(AgentRuntimeId::new(), terminal(None), Some(session)),
        Err(ScopeError::SessionDoesNotOwnTerminal)
    );
    assert_eq!(
        AgentRuntimeRef::new(AgentRuntimeId::new(), terminal(Some(session)), None),
        Err(ScopeError::SessionDoesNotOwnTerminal)
    );
    // A workspace-root runtime hosts a workspace-root terminal.
    let valid_root = AgentRuntimeRef::new(AgentRuntimeId::new(), terminal(None), None).unwrap();
    let encoded = serde_json::to_value(&valid_root).unwrap();
    assert_eq!(
        serde_json::from_value::<AgentRuntimeRef>(encoded.clone()).unwrap(),
        valid_root
    );
    let mut mismatched = encoded;
    mismatched["session_id"] = serde_json::to_value(Some(session)).unwrap();
    assert!(serde_json::from_value::<AgentRuntimeRef>(mismatched).is_err());
    assert!(
        ScopeError::SessionDoesNotOwnTerminal
            .to_string()
            .contains("must own")
    );
}

#[test]
fn completion_fence_rejects_every_late_worker_mismatch() {
    let current = CompletionFence {
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        operation_id: OperationId::new(),
        owner_daemon_generation: DaemonGeneration::new(),
        execution_attempt: 1,
        lifecycle_attempt: 1,
        expected_revision: 4,
    };
    let cases = [
        CompletionFence {
            workspace_id: WorkspaceId::new(),
            ..current.clone()
        },
        CompletionFence {
            session_id: Some(SessionId::new()),
            ..current.clone()
        },
        CompletionFence {
            session_id: None,
            ..current.clone()
        },
        CompletionFence {
            operation_id: OperationId::new(),
            ..current.clone()
        },
        CompletionFence {
            owner_daemon_generation: DaemonGeneration::new(),
            ..current.clone()
        },
        CompletionFence {
            execution_attempt: 2,
            ..current.clone()
        },
        CompletionFence {
            lifecycle_attempt: 2,
            ..current.clone()
        },
        CompletionFence {
            expected_revision: 5,
            ..current
        },
    ];
    assert!(current.fences(&current));
    assert!(cases.iter().all(|candidate| !current.fences(candidate)));
}
