//! Session sleep and keep-alive request parsing and runtime helpers.

use super::super::{SessionRuntimeError, SharedAgentRuntime};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::runtime::daemon) enum SleepRequest {
    All,
    Named(String),
}

pub(in crate::runtime::daemon) fn parse_sleep_request(
    payload: &serde_json::Value,
    is_mcp_caller: bool,
) -> Result<SleepRequest, SessionRuntimeError> {
    let all = match payload.get("all") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(_) => return Err(SessionRuntimeError::InvalidRequest),
    };
    if all {
        if is_mcp_caller {
            return Err(SessionRuntimeError::PermissionDenied);
        }
        if let Some(value) = payload.get("name")
            && !value.is_null()
        {
            return Err(SessionRuntimeError::InvalidRequest);
        }
        return Ok(SleepRequest::All);
    }
    let name = payload
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    Ok(SleepRequest::Named(name.to_owned()))
}

pub(in crate::runtime::daemon) fn parse_keep_alive_request(
    payload: &serde_json::Value,
    is_mcp_caller: bool,
) -> Result<(String, bool), SessionRuntimeError> {
    if is_mcp_caller {
        return Err(SessionRuntimeError::PermissionDenied);
    }
    let name = payload
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    let keep_alive = payload
        .get("keep_alive")
        .and_then(serde_json::Value::as_bool)
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    Ok((name.to_owned(), keep_alive))
}

fn delivery_error(error: usagi_core::infrastructure::ipc::ProtocolError) -> SessionRuntimeError {
    SessionRuntimeError::Delivery(error.message)
}

pub(in crate::runtime::daemon) fn sleep_all_sessions(
    sessions: &std::sync::Mutex<usagi_daemon::usecase::session_runtime::SessionRuntime>,
    agent: &SharedAgentRuntime,
) -> Result<(usize, usize, usize), SessionRuntimeError> {
    // Match canonical lock order (`Agent -> session scope`) and keep the
    // session lock held across candidate selection and sleep so a concurrent
    // `keep_alive` toggle cannot race between them.
    let mut guard = agent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session_guard = sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let candidates = session_guard.sleepable_sessions()?;
    let mut candidate_ids = Vec::with_capacity(candidates.len());
    for (id, _) in candidates {
        candidate_ids.push(id);
    }
    guard.sleep_sessions(&candidate_ids).map_err(delivery_error)
}

pub(in crate::runtime::daemon) fn sleep_single_session(
    agent: &SharedAgentRuntime,
    id: usagi_core::domain::id::SessionId,
) -> Result<usize, SessionRuntimeError> {
    let mut guard = agent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.sleep_session(id).map_err(delivery_error)
}

pub(in crate::runtime::daemon) fn set_session_keep_alive(
    sessions: &std::sync::Mutex<usagi_daemon::usecase::session_runtime::SessionRuntime>,
    id: usagi_core::domain::id::SessionId,
    keep_alive: bool,
) -> Result<(), SessionRuntimeError> {
    sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_keep_alive(id, keep_alive)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_and_keep_alive_request_parsers_validate_payloads_and_mcp_boundaries() {
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": false, "name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": null, "name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true}), false),
            Ok(SleepRequest::All)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true, "name": null}), false),
            Ok(SleepRequest::All)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true}), true),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true, "name": "alpha"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": "yes"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );

        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": true}),
                false
            ),
            Ok(("alpha".into(), true))
        );
        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": false}),
                false
            ),
            Ok(("alpha".into(), false))
        );
        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": true}),
                true
            ),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            parse_keep_alive_request(&serde_json::json!({"name": "alpha"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_keep_alive_request(&serde_json::json!({"keep_alive": true}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
    }
}
