use super::super::{envelope, tests::hello};
use super::*;
use usagi_core::{
    domain::{
        agent::{AgentProfileId, InboxKind, InboxMessage, ModelSelector, WorkerRef},
        agent_message::{AgentMessage, MessageKind, SendMessage},
        id::{AgentId, OperationId, SessionId, WorkspaceId},
    },
    infrastructure::{
        ipc::{DispatchToolAction, Envelope, SideEffect, read_json_frame, write_json_frame},
        store::dispatch::INBOX_PAGE_MAX,
    },
};

fn frame_size(hello: &ServerHello, request: &RequestId, body: &Value) -> u32 {
    let reply = envelope(hello, request.clone(), ResponseOutcome::Ok, body.clone());
    u32::try_from(serde_json::to_vec(&reply).unwrap().len()).unwrap()
}

fn assert_fits(hello: &ServerHello, request: &RequestId, outcome: ResponseOutcome, body: Value) {
    let reply = envelope(hello, request.clone(), outcome, body);
    let mut wire = Vec::new();
    let limit = hello.limits.max_frame_bytes as usize;
    write_json_frame(&mut wire, &reply, limit).unwrap();
    assert_eq!(
        read_json_frame::<Envelope>(&mut wire.as_slice(), limit).unwrap(),
        Some(reply)
    );
}

fn caller() -> CallerRef {
    CallerRef {
        agent_id: AgentId::new(),
        session_id: None,
    }
}

fn report(summary: String) -> InboxMessage {
    InboxMessage {
        run_id: OperationId::new(),
        from: WorkerRef {
            agent_id: AgentId::new(),
            session_id: Some(SessionId::new()),
        },
        kind: InboxKind::Completed,
        summary,
        result: None,
        created_at: chrono::Utc::now(),
        read: false,
    }
}

#[test]
fn default_inbox_pages_deliver_every_report_without_ack() {
    let dir = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(dir.path());
    let caller = caller();
    let mut expected = Vec::new();
    for _ in 0..INBOX_PAGE_MAX {
        let message = report("a".repeat(16 * 1024));
        store.append_inbox(&caller, message.clone()).unwrap();
        expected.push(message);
    }
    let hello = hello();
    let request = RequestId("reports".into());
    let mut payload = json!({"unread_only":true});
    let mut delivered = 0;
    loop {
        let body = inbox(&store, &caller, &hello, &request, payload.clone()).unwrap();
        let count = body["messages"].as_array().unwrap().len();
        assert!((1..INBOX_PAGE_MAX).contains(&count));
        assert_eq!(
            body["messages"],
            json!(expected[delivered..delivered + count])
        );
        delivered += count;
        assert_eq!(body["next_cursor"], delivered + 1);
        assert_eq!(body["has_more"], delivered < expected.len());
        payload["cursor"] = body["next_cursor"].clone();
        assert_fits(&hello, &request, ResponseOutcome::Ok, body);
        if delivered == expected.len() {
            break;
        }
    }
    assert_eq!(
        store
            .inbox_page(&caller, None, INBOX_PAGE_MAX, true, None)
            .unwrap()
            .messages,
        expected
    );
}

#[test]
fn default_peer_pages_resume_after_the_last_delivered_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(dir.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let agent = store
        .upsert_agent_by_runtime_model(
            workspace,
            Some(session),
            AgentProfileId::new("codex").unwrap(),
            ModelSelector::new("default").unwrap(),
        )
        .unwrap();
    let caller = CallerRef {
        agent_id: agent.agent_id,
        session_id: Some(session),
    };
    let sender = AgentId::new();
    let entries: Vec<_> = (0..100)
        .map(|_| AgentMessage {
            from_agent_id: sender,
            from_run_id: OperationId::new(),
            created_at: chrono::Utc::now(),
            acknowledged: false,
            message: SendMessage {
                message_id: OperationId::new(),
                to_agent_id: caller.agent_id,
                kind: MessageKind::Message,
                body: "a".repeat(16 * 1024),
                review: None,
                in_reply_to: None,
            },
        })
        .collect();
    // Seed once instead of rewriting the growing journal for each message.
    let path = dir.path().join("peer-messages").join(workspace.as_str());
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(
        path.join(format!("{}.json", session.as_str())),
        serde_json::to_vec(&json!({"version":1,"entries":entries})).unwrap(),
    )
    .unwrap();

    let hello = hello();
    let request = RequestId("peers".into());
    let mut payload = json!({"unread_only": true});
    let mut delivered = 0;
    loop {
        let page = usagi_daemon::usecase::peer_messages::handle(
            &store,
            workspace,
            &caller,
            OperationId::new(),
            DispatchToolAction::AgentMessages,
            payload.clone(),
        )
        .unwrap();
        let body = peers(&hello, &request, page).unwrap();
        let count = body["messages"].as_array().unwrap().len();
        if count == 0 {
            assert_eq!(body, json!({"messages": [], "next_cursor": null}));
            assert_eq!(delivered, entries.len());
            break;
        }
        assert!(count < entries.len());
        let end = delivered + count;
        assert_eq!(
            body,
            json!({"messages": entries[delivered..end], "next_cursor": entries[end-1].message.message_id})
        );
        delivered = end;
        payload["after"] = body["next_cursor"].clone();
        assert_fits(&hello, &request, ResponseOutcome::Ok, body);
    }
    assert_eq!(
        store.messages(workspace, &caller, None, 100, true).unwrap(),
        entries
    );
}

#[test]
fn filtered_inbox_cursors_keep_sequence_gaps_and_trailing_skips() {
    let dir = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(dir.path());
    let caller = caller();
    let mut hello = hello();
    let request = RequestId("id\"\\\n".repeat(12));
    let since = chrono::Utc::now();
    let mut reports = Vec::new();
    for sequence in 1..=13 {
        let mut message = report("秘密\"\\\n".repeat(128));
        message.created_at = if [1, 3, 9, 12].contains(&sequence) {
            since + chrono::Duration::seconds(1)
        } else {
            since
        };
        store.append_inbox(&caller, message.clone()).unwrap();
        reports.push(message);
    }
    store
        .ack_inbox(&caller, InboxCursor { next_sequence: 2 })
        .unwrap();
    let query = json!({"unread_only": true, "since": since});
    let expected = json!({"messages": [reports[2],reports[8]], "next_cursor":10, "has_more":true});
    hello.limits.max_frame_bytes = frame_size(&hello, &request, &expected);
    let first = inbox(&store, &caller, &hello, &request, query.clone()).unwrap();
    assert_eq!(first, expected);
    assert_fits(&hello, &request, ResponseOutcome::Ok, first);
    hello.limits.max_frame_bytes -= 1;
    let short = inbox(&store, &caller, &hello, &request, query.clone()).unwrap();
    assert_eq!(
        short,
        json!({"messages":[reports[2]],"next_cursor":4,"has_more":true})
    );
    let mut next = query.clone();
    next["cursor"] = expected["next_cursor"].clone();
    let last = inbox(&store, &caller, &hello, &request, next).unwrap();
    assert_eq!(
        last,
        json!({"messages":[reports[11]], "next_cursor":14,"has_more":false})
    );
    hello.limits.max_frame_bytes = frame_size(&hello, &request, &short) - 1;
    let error = inbox(&store, &caller, &hello, &request, query).unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted);
    assert_eq!(error.side_effect, SideEffect::None);
    assert!(!error.message.contains("秘密"));
    assert_fits(&hello, &request, ResponseOutcome::Error(error), Value::Null);
}

#[test]
fn peer_pages_respect_escaped_ids_exact_limits_and_the_default_ceiling() {
    let mut hello = hello();
    let request = RequestId("peer\"\\\n".repeat(12));
    let id = OperationId::new();
    let page =
        json!({"messages":[{"message_id":id,"body":"x\"\\\n".repeat(512)}],"next_cursor":id});
    hello.limits.max_frame_bytes = frame_size(&hello, &request, &page);
    assert_eq!(peers(&hello, &request, page.clone()).unwrap(), page);
    hello.limits.max_frame_bytes -= 1;
    let error = peers(&hello, &request, page).unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted);
    assert_fits(&hello, &request, ResponseOutcome::Error(error), Value::Null);
    hello.limits.max_frame_bytes = u32::MAX;
    let message = json!({"message_id":id, "body":"a".repeat(16*1024)});
    let page = json!({"messages":vec![message;100],"next_cursor":id});
    let body = peers(&hello, &request, page).unwrap();
    assert_fits(&hello, &request, ResponseOutcome::Ok, body);
}

#[test]
fn empty_pages_require_room_for_the_envelope_and_invalid_queries_fail() {
    let dir = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(dir.path());
    let caller = caller();
    let mut hello = hello();
    let request = RequestId("empty".into());
    let expected = json!({"messages":[],"next_cursor":1,"has_more":false});
    hello.limits.max_frame_bytes = frame_size(&hello, &request, &expected);
    assert_eq!(
        inbox(&store, &caller, &hello, &request, json!({})).unwrap(),
        expected
    );
    hello.limits.max_frame_bytes -= 1;
    assert_eq!(
        inbox(&store, &caller, &hello, &request, json!({}))
            .unwrap_err()
            .code,
        ErrorCode::ResourceExhausted
    );
    hello.limits.max_frame_bytes = 0;
    assert_eq!(
        peers(&hello, &request, json!({"messages":[],"next_cursor":null}))
            .unwrap_err()
            .code,
        ErrorCode::ResourceExhausted
    );
    for bad in [
        json!({"limit":0}),
        json!({"limit":"invalid"}),
        json!({"cursor":0}),
    ] {
        assert_eq!(
            inbox(&store, &caller, &hello, &request, bad)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
    }
}
