//! Whole-message pagination within one negotiated dispatch response frame.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use usagi_core::{
    domain::agent::CallerRef,
    infrastructure::{
        ipc::{
            DEFAULT_MAX_FRAME_BYTES, ErrorCode, ProtocolError, RequestId, ResponseOutcome,
            ServerHello,
        },
        store::dispatch::{DispatchStore, InboxCursor},
    },
};

pub(super) fn peers(
    hello: &ServerHello,
    request: &RequestId,
    mut response: Value,
) -> Result<Value, ProtocolError> {
    let messages = std::mem::take(
        response["messages"]
            .as_array_mut()
            .expect("agent_messages returns a message array"),
    );
    let entries = messages.into_iter().map(|message| {
        let header = json!({"messages": [], "next_cursor": message["message_id"]});
        (message, header)
    });
    bounded(hello, request, response, entries)
}

#[derive(Deserialize)]
struct InboxPayload {
    #[serde(default)]
    cursor: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    since: Option<DateTime<Utc>>,
    #[serde(default)]
    unread_only: bool,
}

pub(super) fn inbox(
    store: &DispatchStore,
    caller: &CallerRef,
    hello: &ServerHello,
    request: &RequestId,
    payload: Value,
) -> Result<Value, ProtocolError> {
    let input = serde_json::from_value::<InboxPayload>(payload).map_err(|_| {
        ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent_inbox payload")
    })?;
    let page = store
        .inbox_page(
            caller,
            input
                .cursor
                .map(|next_sequence| InboxCursor { next_sequence }),
            input.limit.unwrap_or(super::INBOX_PAGE_MAX),
            input.unread_only,
            input.since,
        )
        .map_err(|error| super::map_inbox_query_error(&error))?;
    let header = json!({"messages": [], "next_cursor": page.next_cursor.next_sequence, "has_more": page.has_more});
    let entries = page
        .messages
        .into_iter()
        .zip(page.message_cursors)
        .map(|(message, cursor)| {
            let partial =
                json!({"messages": [], "next_cursor": cursor.next_sequence, "has_more": true});
            (json!(message), partial)
        });
    bounded(hello, request, header, entries)
}

fn encoded_len(value: &impl Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("dispatch responses contain only JSON values")
        .len()
}

fn too_large() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::ResourceExhausted,
        "message page does not fit the negotiated frame",
    )
}

fn bounded(
    hello: &ServerHello,
    request: &RequestId,
    mut complete: Value,
    entries: impl ExactSizeIterator<Item = (Value, Value)>,
) -> Result<Value, ProtocolError> {
    // Measure the envelope once, including JSON escapes in the caller's request ID.
    let envelope = super::envelope(hello, request.clone(), ResponseOutcome::Ok, Value::Null);
    let overhead = encoded_len(&envelope) - encoded_len(&Value::Null);
    let budget = (hello.limits.max_frame_bytes as usize)
        .min(DEFAULT_MAX_FRAME_BYTES)
        .saturating_sub(overhead);
    let count = entries.len();
    if count == 0 && encoded_len(&complete) > budget {
        return Err(too_large());
    }

    // Headers include the empty array. Add each encoded message and its comma
    // once. Only the full page can use the store's end cursor and has_more.
    let mut messages = Vec::new();
    let mut bytes = 0;
    let mut previous = None;
    for (index, (message, partial)) in entries.enumerate() {
        bytes += encoded_len(&message) + usize::from(index != 0);
        let header = if index + 1 == count {
            &complete
        } else {
            &partial
        };
        if bytes + encoded_len(header) > budget {
            complete = previous.ok_or_else(too_large)?;
            break;
        }
        previous = Some(partial);
        messages.push(message);
    }
    complete["messages"] = Value::Array(messages);
    Ok(complete)
}

#[cfg(test)]
mod tests;
