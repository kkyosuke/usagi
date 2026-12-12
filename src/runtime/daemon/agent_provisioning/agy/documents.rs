//! Antigravity workspace integration path and configuration document builders.

use std::path::PathBuf;

use usagi_core::infrastructure::paths;

use super::super::shell_quote;

pub(super) fn agy_integration_root(
    data_home: &paths::DataHome,
    workspace: usagi_core::domain::id::WorkspaceId,
    inject_mcp: bool,
) -> Result<PathBuf, ()> {
    let selected = data_home.selected().canonicalize().map_err(|_| ())?;
    let integration = selected
        .join("agent-integrations")
        .join(workspace.to_string())
        .join("agy");
    Ok(if inject_mcp {
        integration.join("workspace")
    } else {
        integration.join("prompt-only")
    })
}

/// Provider-native workspace configuration documents loaded by Antigravity CLI.
#[must_use]
pub(in crate::runtime::daemon) fn agy_workspace_documents(
    command: &str,
    inject_mcp: bool,
) -> (serde_json::Value, serde_json::Value) {
    let hook = |event: &str, phase: &str| {
        format!(
            "{} agent-phase {phase} --hook-event {event}",
            shell_quote(command)
        )
    };
    let mcp = if inject_mcp {
        serde_json::json!({
            "mcpServers": {
                "usagi": {
                    "command": command,
                    "args": ["mcp"]
                }
            }
        })
    } else {
        serde_json::json!({"mcpServers":{}})
    };
    let mut hooks = if inject_mcp {
        serde_json::json!({
            "usagi-runtime": {
                "PreInvocation": [{
                    "type": "command",
                    "command": hook("PreInvocation", "running"),
                    "timeout": 10
                }],
                "PreToolUse": [{
                    "matcher": "*",
                    "hooks": [{
                        "type": "command",
                        "command": hook("PreToolUse", "running"),
                        "timeout": 10
                    }]
                }],
                "PostToolUse": [{
                    "matcher": "*",
                    "hooks": [{
                        "type": "command",
                        "command": hook("PostToolUse", "waiting"),
                        "timeout": 10
                    }]
                }],
                "Stop": [{
                    "type": "command",
                    "command": hook("Stop", "ended"),
                    "timeout": 3
                }]
            }
        })
    } else {
        serde_json::json!({"usagi-runtime":{"PreInvocation":[]}})
    };
    hooks["usagi-runtime"]["PreInvocation"]
        .as_array_mut()
        .expect("literal PreInvocation is an array")
        .push(serde_json::json!({
            "type":"command",
            "command":format!("{} agy-system-prompt", shell_quote(command)),
            "timeout":3
        }));
    (mcp, hooks)
}
