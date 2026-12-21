//! Shipping `usagi mcp` -> stdio -> autostarted daemon regression tests.

#![cfg(unix)]

mod support;

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use serde_json::json;
use support::mcp::{FixtureArgv, McpHarness};
use usagi_core::domain::{
    agent::{AgentProfileId, AgentResumeTarget, CallerRef, ModelSelector},
    id::{
        AgentContinuationRef, AgentId, AgentResumeSourceId, AgentRuntimeId, OperationId, SessionId,
        UserDecisionId, WorkspaceId, WorktreeId,
    },
    role::RoleId,
    user_decision::UserDecision,
};
use usagi_core::infrastructure::client::DaemonClient;
use usagi_core::infrastructure::ipc::{
    DaemonReply, DaemonRequest, DispatchAgentIntent, DispatchIntent, TuiUserDecisionAction,
};
use usagi_core::infrastructure::store::{
    DerivedState, memory::MemoryStore, user_decision::UserDecisionStore,
};

#[test]
fn daemon_provisioned_mcp_attaches_without_taking_the_bootstrap_lock() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mcp = McpHarness::start();
    let bootstrap_path = mcp.data_dir().join("daemon/bootstrap.lock");
    let bootstrap = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&bootstrap_path)
        .expect("the running daemon has a bootstrap lock node");
    FileExt::lock_exclusive(&bootstrap).expect("the fixture holds bootstrap authority");

    // `USAGI_WORKSPACE_ROOT` is the non-secret provision marker the daemon
    // injects into its Agent and forwards to the MCP child. The child must
    // attach to that already-running daemon: taking this held lock would spend
    // the five-second bootstrap ceiling and then exit before stdio serve.
    let started = Instant::now();
    let mut child = support::daemon::usagi_command(
        mcp.home(),
        support::daemon::Channel::Local,
        mcp.cwd(),
        &["mcp".as_ref()],
    )
    .env(
        usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV,
        mcp.workspace(),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("daemon-provisioned MCP child starts");
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "clientInfo": {"name": "attached-regression", "version": "1"}
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut response = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut response)
        .unwrap();

    if response.is_empty() {
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        panic!("MCP child closed before initialize: {stderr}");
    }
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["result"]["serverInfo"]["name"], "usagi");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "attached MCP waited on bootstrap.lock"
    );

    let _ = child.kill();
    child.wait().unwrap();
}

#[test]
fn production_artifact_publish_uses_the_authenticated_session_and_returns_an_openable_path() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let request = json!({"source":".work/spec.md","purpose":"Check the interface"});
    assert!(
        mcp.tool("artifact_publish", &request)
            .get("error")
            .is_some()
    );
    let credential = mcp.launch_caller();
    mcp.restart_with_credential(&credential);
    let session = mcp.workspace().join(".usagi/sessions/mcp-caller");
    fs::write(session.join(".work/spec.md"), "proposal").unwrap();
    let result = tool_text(&mcp.tool("artifact_publish", &request));
    let path = std::path::Path::new(result["path"].as_str().unwrap());
    assert!(
        path.starts_with(session.join("artifacts").canonicalize().unwrap()),
        "{path:?} in {session:?}"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "proposal");
    assert!(
        mcp.tool(
            "artifact_publish",
            &json!({"source":"../outside","purpose":"test"})
        )
        .get("error")
        .is_some()
    );
}

#[test]
fn production_tools_list_fixes_the_tool_schema_contract() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let tools = mcp.tools();
    assert_eq!(tools.len(), 46);
    let mut names = std::collections::HashSet::new();
    for tool in &tools {
        assert!(names.insert(tool["name"].as_str().unwrap()));
        assert_ne!(tool["description"].as_str().unwrap(), "");
        assert_eq!(tool["inputSchema"]["type"], "object");
        tool["inputSchema"]["properties"]
            .as_object()
            .expect("every production tool publishes object properties");
    }
    assert!(names.contains("terminal_list"));
    assert!(names.contains("terminal_read"));
    assert!(names.contains("user_decision_ack"));
    assert!(names.contains("session_sleep"));
    for name in [
        "workflow_start",
        "workflow_status",
        "workflow_instruct",
        "workflow_finish",
        "supervisor_start",
        "supervisor_get",
        "supervisor_list",
        "supervisor_cancel",
        "supervisor_resolve_escalation",
        "supervisor_events",
        "issue_create",
        "issue_get",
        "issue_to_prompt",
        "issue_search",
        "issue_update",
        "issue_delete",
        "session_delegate_issue",
    ] {
        assert!(!names.contains(name), "removed tool is advertised: {name}");
        let response = mcp.tool(name, &json!({"name": "removed-workflow"}));
        assert_eq!(response["error"]["code"], -32601, "{response}");
    }
}

#[test]
fn production_settings_do_not_pass_disabled_tool_families_to_mcp() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start_with_tool_availability(false);
    let tools = mcp.tools();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();

    assert_eq!(names.len(), 42);
    assert!(names.iter().all(|name| !name.starts_with("memory_")));
    assert!(names.contains(&"session_list"));
    assert!(names.contains(&"terminal_list"));
    assert!(names.contains(&"terminal_read"));

    let response = mcp.tool("memory_search", &json!({}));
    assert_eq!(response["error"]["code"], -32601);
}

#[test]
fn production_initialize_instructions_follow_caller_mode_and_enabled_families() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let manual_instructions = mcp.initialize_result()["instructions"]
        .as_str()
        .expect("manual initialize returns instructions")
        .to_owned();
    assert!(manual_instructions.contains("手動接続"));
    assert!(manual_instructions.contains("`session_create`"));
    assert!(manual_instructions.contains("`agent_resume_inventory`"));
    assert!(manual_instructions.contains("`session_resume`"));
    assert!(manual_instructions.contains("`memory_search`"));
    assert!(manual_instructions.contains("daemon が起動した Agent 内からのみ"));
    assert!(manual_instructions.contains("usagi://guides/orchestration"));
    assert!(!manual_instructions.contains("session_delegate_brief"));
    assert!(!manual_instructions.contains("user_decision_request"));

    // Confirm workspace-wide resume inventory advertised in manual instructions
    // really succeeds over a manual `usagi mcp` connection.
    let list = tool_text(&mcp.tool("session_list", &json!({})));
    let workspace_id = list["workspace_id"]
        .as_str()
        .expect("session_list returns workspace_id");
    let inventory = mcp.tool(
        "agent_resume_inventory",
        &json!({"workspace_id": workspace_id}),
    );
    assert!(inventory.get("error").is_none(), "{inventory}");

    let guide = mcp.request(
        "resources/read",
        &json!({"uri": "usagi://guides/orchestration"}),
    );
    assert!(
        guide["result"]["contents"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("orchestration")),
        "{guide}"
    );

    drop(mcp.launch_caller());
    let authenticated_instructions = mcp.initialize_result()["instructions"]
        .as_str()
        .expect("claimed MCP child initialize returns instructions");
    assert!(authenticated_instructions.contains("自身が作成した直下 session"));
    assert!(authenticated_instructions.contains("managed session 専用"));
    assert!(authenticated_instructions.contains("`session_delegate_brief`"));
    assert!(authenticated_instructions.contains("`user_decision_request`"));
    assert!(authenticated_instructions.contains("`artifact_publish`"));
    assert!(authenticated_instructions.contains("`terminal_read`"));
    assert!(authenticated_instructions.contains("`memory_search`"));
    assert!(authenticated_instructions.contains("usagi://guides/orchestration"));
}

/// The registry, MCP initialize instructions, and the Agent prompt must come
/// from the same settings, or an Agent is told about a family its own MCP
/// server refused to register. Memory off makes that observable: both the
/// prompt and initialize instructions have to lose memory and keep the rest.
#[test]
fn production_disabled_family_leaves_both_the_registry_and_the_agent_prompt() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start_with_tool_availability(false);
    let manual_instructions = mcp.initialize_result()["instructions"]
        .as_str()
        .expect("manual initialize returns instructions");
    assert!(
        !manual_instructions.contains("memory"),
        "{manual_instructions}"
    );
    assert!(
        !manual_instructions.contains("メモリ"),
        "{manual_instructions}"
    );

    let tools = mcp.tools();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(names.iter().all(|name| !name.starts_with("memory_")));

    drop(mcp.launch_caller());
    let authenticated_instructions = mcp.initialize_result()["instructions"]
        .as_str()
        .expect("claimed MCP child initialize returns instructions");
    assert!(
        !authenticated_instructions.contains("memory"),
        "{authenticated_instructions}"
    );
    assert!(
        !authenticated_instructions.contains("メモリ"),
        "{authenticated_instructions}"
    );
    assert!(authenticated_instructions.contains("`user_decision_request`"));

    let capture = wait_for_fixture_argv(&mcp, "codex", None, "<tools>");
    let prompt = shipping_system_prompt(&capture);
    assert!(
        prompt.contains("- session:"),
        "the session line is not conditional: {prompt}"
    );
    assert!(
        prompt.contains("- user decision:"),
        "the user decision line is not conditional: {prompt}"
    );
    assert!(
        !prompt.contains("- memory:"),
        "a disabled family stayed in the prompt: {prompt}"
    );
    // A disabled family is not described as missing either.
    assert!(!prompt.contains("memory"), "{prompt}");
}

#[test]
fn production_session_create_reaches_daemon_and_durable_lifecycle() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    fs::write(
        mcp.workspace().join(".usagi/config.toml"),
        concat!(
            "[session]\n",
            "setup_commands = [\"printf ready > setup-marker\"]\n",
            "[agents.codex]\n",
            "models = [\"fixture-codex\"]\n",
            "[agents.claude]\n",
            "models = [\"fixture-claude\"]\n",
        ),
    )
    .unwrap();
    let response = mcp.tool("session_create", &json!({"name":"mcp-e2e-session"}));
    assert!(response.get("error").is_none(), "{response}");
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("accepted operation")
    );
    assert!(
        mcp.workspace()
            .join(".usagi/sessions/mcp-e2e-session/.git")
            .exists()
    );
    assert_eq!(
        fs::read_to_string(
            mcp.workspace()
                .join(".usagi/sessions/mcp-e2e-session/setup-marker")
        )
        .unwrap(),
        "ready"
    );
    let lifecycle =
        fs::read_to_string(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap();
    assert!(lifecycle.contains("mcp-e2e-session"));
}

#[test]
fn production_session_roles_default_project_and_conflict_without_instruction_leakage() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    fs::write(
        mcp.workspace().join(".usagi/roles.toml"),
        r#"version = 1
[defaults]
session = "coder"
[roles.coder]
summary = "Implement changes"
scopes = ["session"]
instructions = "ROLE_SECRET_CODER_INSTRUCTION"
[roles.reviewer]
summary = "Review changes"
scopes = ["session"]
instructions = "ROLE_SECRET_REVIEWER_INSTRUCTION"
"#,
    )
    .unwrap();

    let defaulted = mcp.tool("session_create", &json!({"name":"role-default"}));
    assert!(defaulted.get("error").is_none(), "{defaulted}");
    let explicit = mcp.tool(
        "session_create",
        &json!({"name":"role-review", "role":"reviewer"}),
    );
    assert!(explicit.get("error").is_none(), "{explicit}");
    let idempotent = mcp.tool(
        "session_create",
        &json!({"name":"role-review", "role":"reviewer"}),
    );
    assert!(idempotent.get("error").is_none(), "{idempotent}");
    let conflict = mcp.tool(
        "session_create",
        &json!({"name":"role-review", "role":"coder"}),
    );
    assert!(conflict.get("error").is_some(), "{conflict}");

    let list = tool_text(&mcp.tool("session_list", &json!({})));
    assert!(!list.to_string().contains("ROLE_SECRET_"));
    let defaulted = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "role-default")
        .unwrap();
    assert_eq!(defaulted["role_id"], "coder");
    assert_eq!(defaulted["role_summary"], "Implement changes");
    assert!(defaulted["parent_session_name"].is_null());
    assert_eq!(defaulted["organization_depth"], 1);
    assert_eq!(
        defaulted["organization_path"],
        json!(["Director", "role-default"])
    );
    let review = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "role-review")
        .unwrap();
    assert_eq!(review["role_id"], "reviewer");

    let lifecycle =
        fs::read_to_string(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap();
    assert!(lifecycle.contains("\"role_id\": \"reviewer\""));
    assert!(!lifecycle.contains("ROLE_SECRET_"));

    fs::write(mcp.workspace().join(".usagi/roles.toml"), "version = 99\n").unwrap();
    let rejected = mcp.tool("session_create", &json!({"name":"role-invalid"}));
    assert!(rejected.get("error").is_some(), "{rejected}");
    assert!(
        !mcp.workspace()
            .join(".usagi/sessions/role-invalid")
            .exists()
    );
    let still_visible = tool_text(&mcp.tool("session_list", &json!({})));
    assert_eq!(still_visible["sessions"].as_array().unwrap().len(), 2);
    assert!(
        still_visible["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|session| session["role_summary"].is_null())
    );
}

/// `session_remove` returns an acceptance and the daemon's own teardown worker
/// finishes the worktree removal afterwards. The wiring is what matters here: a
/// removal that only completed while the MCP request was still open would hold
/// the caller past its deadline for a session with a large `target/`.
#[test]
fn production_session_remove_is_accepted_before_the_daemon_tears_the_worktree_down() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    assert!(mcp.tool("session_create", &json!({"name":"teardown-target"}))["error"].is_null());
    let session_root = mcp.workspace().join(".usagi/sessions/teardown-target");
    assert!(session_root.join(".git").exists());

    let accepted = mcp.tool("session_remove", &json!({"name":"teardown-target"}));
    assert!(accepted.get("error").is_none(), "{accepted}");
    assert!(
        accepted["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("accepted operation")
    );

    // The daemon-owned worker finishes the teardown without another request:
    // the row leaves the durable snapshot and the worktree leaves the disk.
    wait_until(|| {
        !tool_text(&mcp.tool("session_list", &json!({})))["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| session["name"] == "teardown-target")
    });
    assert!(!session_root.exists());
}

#[test]
fn shutdown_releases_the_workspace_mid_removal_and_restart_resumes_the_delete() {
    use std::os::unix::fs::PermissionsExt as _;

    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let session = json!({"name":"restart-removal"});
    assert!(mcp.tool("session_create", &session)["error"].is_null());
    let root = mcp.workspace().join(".usagi/sessions/restart-removal");
    let state = support::daemon::lifecycle_state_path(&mcp.data_dir());
    let store = usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(
        state.parent().unwrap(),
    );
    let sessions = || store.load().unwrap().unwrap().sessions;

    // The fixture's PATH is private to this daemon. Hold only the first
    // generation's removal until shutdown, independently of filesystem speed.
    let git = mcp.fixture_bin().join("git");
    fs::write(
        &git,
        r#"#!/bin/sh
if [ "$3 $4" = "worktree remove" ]; then
    touch "$(dirname "$0")/removing"
    exec sleep 30
fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let accepted = mcp.tool("session_remove", &session);
    assert!(accepted.get("error").is_none(), "{accepted}");
    wait_until(|| mcp.fixture_bin().join("removing").exists());
    assert!(support::daemon::signal_exact_daemon(
        &mcp.data_dir(),
        libc::SIGTERM
    ));
    assert!(root.is_dir());
    assert_eq!(
        sessions()[0].lifecycle,
        usagi_core::domain::session_lifecycle::SessionLifecycle::Deleting
    );

    fs::remove_file(git).unwrap();
    let restart = decision_daemon_command(&mcp, &["daemon".as_ref(), "restart".as_ref()])
        .output()
        .unwrap();
    assert!(restart.status.success(), "{restart:?}");
    wait_until(|| sessions().is_empty());
    assert!(!root.exists());
}

#[test]
fn production_session_prompt_is_durable_and_status_observes_the_session() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    assert!(mcp.tool("session_create", &json!({"name":"prompt-target"}))["error"].is_null());
    let removed_auto = mcp.tool(
        "session_prompt",
        &json!({"name":"prompt-target","prompt":"legacy mode","mode":"auto"}),
    );
    assert_eq!(removed_auto["error"]["code"], -32602, "{removed_auto}");

    let default_live = mcp.tool(
        "session_prompt",
        &json!({"name":"prompt-target","prompt":"do not defer me"}),
    );
    assert_eq!(default_live["error"]["code"], -32603, "{default_live}");
    assert!(
        default_live["error"]["message"]
            .as_str()
            .unwrap()
            .contains("use session_dispatch")
    );
    let workspace_dispatch =
        fs::read_to_string(mcp.data_dir().join("daemon/dispatch-workspaces.json"))
            .unwrap_or_default();
    assert!(!workspace_dispatch.contains("do not defer me"));

    let response = mcp.tool(
        "session_prompt",
        &json!({"name":"prompt-target","prompt":"continue the task","mode":"queue"}),
    );
    assert!(response.get("error").is_none(), "{response}");
    let delivered = tool_text(&response);
    assert_eq!(delivered["delivered_to"], "queue");
    assert_eq!(delivered["queued"], true);

    let dispatch = fs::read_to_string(mcp.data_dir().join("daemon/dispatch.json")).unwrap();
    let workspace_dispatch =
        fs::read_to_string(mcp.data_dir().join("daemon/dispatch-workspaces.json")).unwrap();
    assert!(!dispatch.contains("continue the task"));
    assert!(workspace_dispatch.contains("continue the task"));
    let status = tool_text(&mcp.tool("session_status", &json!({})));
    let target = status["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "prompt-target")
        .unwrap();
    assert_eq!(target["agent_phase"], "none");
    assert_eq!(target["worktrees"][0]["dirty"], false);
    assert!(target["worktrees"][0]["merged"].is_boolean());
}

#[test]
fn production_session_pr_resolves_the_authenticated_caller_when_name_is_omitted() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    assert!(mcp.tool("session_create", &json!({"name":"named-pr-target"}))["error"].is_null());

    // Existing coordinators and standalone clients can still name a session
    // without an Agent credential.
    let named = mcp.tool("session_pr", &json!({"name":"named-pr-target"}));
    assert!(named.get("error").is_none(), "{named}");
    let named = tool_text(&named);
    assert_eq!(named["name"], "named-pr-target");
    assert_eq!(named["pr"], json!([]));

    // Without either source of identity, the daemon must not infer a session
    // from the MCP process cwd or checked-out branch.
    let anonymous = mcp.tool("session_pr", &json!({}));
    assert!(anonymous.get("error").is_some(), "{anonymous}");

    drop(mcp.launch_caller());
    let current = mcp.tool("session_pr", &json!({}));
    assert!(current.get("error").is_none(), "{current}");
    let current = tool_text(&current);
    assert_eq!(current["name"], "mcp-caller");
    assert_eq!(current["pr"], json!([]));

    // Once the request comes from an Agent, an explicit name is constrained to
    // sessions that exact caller created.
    let explicit = mcp.tool("session_pr", &json!({"name":"named-pr-target"}));
    assert_eq!(explicit["error"]["code"], -32603, "{explicit}");
    assert!(has_permission_denied(&explicit));
}

#[test]
fn production_delegate_brief_immediately_dispatches_an_isolated_triage_worker() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let caller_credential = mcp.launch_caller();
    mcp.restart_with_credential(&caller_credential);
    write_session_role_catalog(
        &mcp,
        "reviewer",
        "Review delegated work",
        "DELEGATE_ROLE_SECRET",
    );
    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"brief-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_complete","arguments":{"message":"brief triaged"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    let response = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"brief-target",
            "role":"reviewer",
            "brief":"investigate flaky startup",
            "agent":{"runtime":"codex","model":"fixture-codex"}
        }),
    );
    assert!(response.get("error").is_none(), "{response}");
    let delegated = tool_text(&response);
    assert_eq!(delegated["name"], "brief-target");
    assert!(delegated["run_id"].is_string());
    assert!(delegated["terminal"].is_object());
    let returned_sessions = delegated["created"]["sessions"].as_array().unwrap();
    assert_eq!(returned_sessions.len(), 1);
    assert_eq!(returned_sessions[0]["name"], "brief-target");
    assert!(
        mcp.workspace()
            .join(".usagi/sessions/brief-target/.git")
            .exists()
    );
    let dispatch = fs::read_to_string(mcp.data_dir().join("daemon/dispatch.json")).unwrap();
    assert!(dispatch.contains("investigate flaky startup"));
    assert!(!dispatch.contains("DELEGATE_ROLE_SECRET"));
    let argv = wait_for_fixture_argv(&mcp, "codex", None, "DELEGATE_ROLE_SECRET");
    assert_shipping_role_argv(&argv, "reviewer", "DELEGATE_ROLE_SECRET", None);
    let sessions = tool_text(&mcp.tool("session_list", &json!({})));
    let delegated_session = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "brief-target")
        .unwrap();
    assert_eq!(delegated_session["role_id"], "reviewer");
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|messages| {
                    messages.iter().any(|message| {
                        message["run_id"] == delegated["run_id"]
                            && message["kind"] == "completed"
                            && message["summary"] == "brief triaged"
                    })
                })
    });
}

/// Runtime/model policy has one authority across MCP schema publication,
/// delegate preflight, and dispatch after a managed worktree exists. A stale
/// MCP snapshot is still revalidated before create, while an uncommitted,
/// machine-local root allowlist governs both existing and newly delegated
/// sessions whose worktrees do not contain that policy.
#[test]
fn production_dispatch_uses_the_trusted_root_before_and_after_session_creation() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let caller_credential = mcp.launch_caller();
    let lifecycle_path = support::daemon::lifecycle_state_path(&mcp.data_dir());

    // The MCP snapshot still advertises `fixture-codex`, but the workspace root
    // no longer allows it. The daemon decides that without any side effect.
    mcp.restart_with_credential(&caller_credential);
    fs::write(
        mcp.workspace().join(".usagi/config.toml"),
        "[agents.codex]\nmodels = [\"another-model\"]\n[agents.claude]\nmodels = [\"fixture-claude\"]\n",
    )
    .unwrap();
    let preflight = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"preflight-target",
            "brief":"must never reach a worktree",
            "agent":{"runtime":"codex","model":"fixture-codex"}
        }),
    );
    assert_eq!(preflight["error"]["code"], -32603);
    assert!(
        !mcp.workspace()
            .join(".usagi/sessions/preflight-target")
            .exists()
    );
    // Nothing was journaled either: this refusal is not a rollback, the create
    // never ran.
    assert!(
        !fs::read_to_string(&lifecycle_path)
            .unwrap()
            .contains("preflight-target")
    );
    assert!(!branches(mcp.workspace()).contains(&"usagi/preflight-target".to_owned()));

    // The workspace root now allows a model the committed configuration does
    // not. Both MCP schema validation and daemon dispatch must use that root
    // authority, while the managed session remains the worker's launch cwd.
    fs::write(
        mcp.workspace().join(".usagi/config.toml"),
        "[agents.codex]\nmodels = [\"fixture-codex\", \"uncommitted-model\"]\n[agents.claude]\nmodels = [\"fixture-claude\"]\n",
    )
    .unwrap();
    mcp.restart_with_credential(&caller_credential);

    let created = mcp.tool("session_create", &json!({"name":"root-policy-target"}));
    assert!(created.get("error").is_none(), "{created}");
    let sessions = tool_text(&mcp.tool("session_list", &json!({})));
    let created_by_agent = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "root-policy-target")
        .unwrap();
    assert_eq!(created_by_agent["parent_session_name"], "mcp-caller");
    assert_eq!(created_by_agent["organization_depth"], 2);
    let dispatched = mcp.tool(
        "session_dispatch",
        &json!({
            "session":{"name":"root-policy-target"},
            "agent":{"runtime":"codex","model":"uncommitted-model"},
            "prompt":"use trusted root policy"
        }),
    );
    assert!(dispatched.get("error").is_none(), "{dispatched}");
    let admission = tool_text(&dispatched);
    assert!(admission["run_id"].is_string());
    assert!(admission["terminal"].is_object());

    let delegated = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"root-policy-delegated",
            "brief":"use trusted root policy after create",
            "agent":{"runtime":"codex","model":"uncommitted-model"}
        }),
    );
    assert!(delegated.get("error").is_none(), "{delegated}");
    let delegated = tool_text(&delegated);
    assert_eq!(delegated["name"], "root-policy-delegated");
    assert!(delegated["run_id"].is_string());
    assert!(
        mcp.workspace()
            .join(".usagi/sessions/root-policy-delegated/.git")
            .exists()
    );
}

/// The shipping tool contract does not advertise an existing-agent selector for a
/// tool that creates the session it dispatches into (#611).
#[test]
fn production_delegate_brief_publishes_and_accepts_only_a_new_agent_selector() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let tools = mcp.tools();
    let branches = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["inputSchema"]["properties"]["agent"]["oneOf"]
            .as_array()
            .unwrap()
            .clone()
    };
    assert!(
        branches("session_delegate_brief")
            .iter()
            .all(|branch| branch["required"] == json!(["runtime", "model"]))
    );
    assert_eq!(branches("session_dispatch")[0]["required"], json!(["id"]));

    let refused = mcp.tool(
        "session_delegate_brief",
        &json!({"brief":"triage","name":"id-selector","agent":{"id":"00000000-0000-4000-8000-000000000000"}}),
    );
    assert_eq!(refused["error"]["code"], -32602);
    assert!(!mcp.workspace().join(".usagi/sessions/id-selector").exists());
}

/// The local branches of one repository, without `refs/heads/`.
fn branches(repo: &std::path::Path) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["branch", "--format=%(refname:short)"])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn production_delegate_brief_rejects_an_unknown_caller_without_creating_a_session() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let response = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"unowned-brief",
            "brief":"must not create a worktree",
            "agent":{"runtime":"codex","model":"fixture-codex"}
        }),
    );
    assert_eq!(response["error"]["code"], -32603);
    assert!(
        !mcp.workspace()
            .join(".usagi/sessions/unowned-brief")
            .exists()
    );
}

#[test]
fn production_store_tools_round_trip_through_stdio_and_durable_files() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start_in_session("store-e2e");
    let saved = tool_text(&mcp.tool(
        "memory_save",
        &json!({
            "name":"MCP Fact",
            "title":"Durable fact",
            "type":"project",
            "body":"remember me"
        }),
    ));
    let memory_root = support::daemon::agent_memory_root(&mcp.data_dir(), mcp.workspace());
    let memory_store = MemoryStore::new(&memory_root);
    let memory_dirty = memory_store.dir().join(".derived-dirty");
    fs::write(&memory_dirty, "rebuild from markdown\n").unwrap();
    let repaired = memory_store.read("mcp-fact").unwrap().unwrap();
    let memory = tool_text(&mcp.tool("memory_get", &json!({"name":"mcp-fact"})));

    assert_eq!(saved["name"], "mcp-fact");
    assert_eq!(repaired.body, "remember me");
    assert!(!memory_dirty.exists());
    let missing = memory_store.remove_with_outcome("missing-memory").unwrap();
    assert!(!missing.value);
    assert_eq!(missing.derived, DerivedState::Fresh);
    assert_eq!(memory["body"], "remember me");
    assert!(memory_root.join(".usagi/memory/mcp-fact.md").is_file());
    assert!(!mcp.cwd().join(".usagi/memory/mcp-fact.md").exists());
    assert!(!mcp.workspace().join(".usagi/memory/mcp-fact.md").exists());

    fs::remove_file(memory_store.index_path()).unwrap();
    fs::create_dir(memory_store.index_path()).unwrap();
    fs::write(&memory_dirty, "rebuild from markdown\n").unwrap();
    let fallback = memory_store.read("mcp-fact").unwrap().unwrap();
    assert_eq!(fallback.body, "remember me");
    assert!(memory_dirty.is_file());
}

#[test]
fn production_delegation_revalidates_the_live_callers_saved_role() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let roles = mcp.workspace().join(".usagi/roles.toml");
    let assigned = r#"version = 1
[defaults]
session = "coordinator"
[roles.coordinator]
summary = "Coordinator"
scopes = ["session"]
instructions = "Delegate implementation."
[roles.coordinator.delegation]
enabled = true
child_roles = ["worker"]
"#;
    fs::write(&roles, assigned).unwrap();
    mcp.launch_caller();

    // Keep the original caller running across valid catalog edits. Neither
    // removal nor a scope change should silently grant unrestricted delegation.
    let child = json!({"name":"implementation", "role":"worker"});
    let worktree = mcp.workspace().join(".usagi/sessions/implementation");
    for (catalog, expected) in [
        ("version = 1\n", "unknown role"),
        (
            r#"version = 1
[roles.coordinator]
summary = "Coordinator"
scopes = ["root"]
instructions = "Coordinate work."
"#,
            "not valid for Session scope",
        ),
    ] {
        fs::write(&roles, catalog).unwrap();
        let denied = mcp.tool("session_create", &child);
        assert!(
            denied["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(expected)),
            "{denied}"
        );
        assert!(!worktree.exists());
    }

    fs::write(&roles, assigned).unwrap();
    let created = mcp.tool("session_create", &child);
    assert!(created.get("error").is_none(), "{created}");
    assert!(worktree.join(".git").exists());
}

#[test]
fn production_delegate_brief_counts_active_children_against_concurrency() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    fs::write(
        mcp.workspace().join(".usagi/roles.toml"),
        r#"version = 1
[defaults]
session = "manager"
[roles.manager]
summary = "Manage"
scopes = ["session"]
instructions = "delegate"
[roles.manager.delegation]
enabled = true
child_roles = ["coder"]
max_depth = 2
max_concurrency = 1
[roles.coder]
summary = "Implement"
scopes = ["session"]
instructions = "code"
[roles.coder.delegation]
enabled = false
"#,
    )
    .unwrap();
    let caller_credential = mcp.launch_caller();
    mcp.restart_with_credential(&caller_credential);

    let first = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"active-one",
            "role":"coder",
            "brief":"implement the first change",
            "agent":{"runtime":"codex","model":"fixture-codex"}
        }),
    );
    assert!(first.get("error").is_none(), "{first}");
    let first = tool_text(&first);
    let returned_sessions = first["created"]["sessions"].as_array().unwrap();
    assert_eq!(returned_sessions.len(), 1);
    assert_eq!(returned_sessions[0]["name"], "active-one");
    let second = mcp.tool(
        "session_delegate_brief",
        &json!({
            "name":"active-two",
            "role":"coder",
            "brief":"implement the second change",
            "agent":{"runtime":"codex","model":"fixture-codex"}
        }),
    );

    assert_eq!(second["error"]["code"], -32603);
    assert!(
        second["error"]["message"]
            .as_str()
            .unwrap()
            .contains("delegation concurrency limit (1) reached")
    );
    assert!(!mcp.workspace().join(".usagi/sessions/active-two").exists());
}

fn tool_text(response: &serde_json::Value) -> serde_json::Value {
    assert!(response.get("error").is_none(), "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn has_permission_denied(response: &serde_json::Value) -> bool {
    response["error"]["message"]
        .as_str()
        .is_some_and(|message| {
            message
                .replace('_', "")
                .to_ascii_lowercase()
                .contains("permissiondenied")
        })
}

fn write_session_role_catalog(mcp: &McpHarness, id: &str, summary: &str, instructions: &str) {
    fs::write(
        mcp.workspace().join(".usagi/roles.toml"),
        format!(
            "version = 1\n[roles.{id}]\nsummary = {summary:?}\nscopes = [\"session\"]\ninstructions = {instructions:?}\n"
        ),
    )
    .unwrap();
}

fn wait_for_fixture_argv(
    mcp: &McpHarness,
    runtime: &str,
    user_prompt: Option<&str>,
    instruction_marker: &str,
) -> FixtureArgv {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(capture) = mcp.fixture_argv().into_iter().find(|capture| {
            capture.runtime == runtime
                && (capture
                    .system_prompt
                    .as_deref()
                    .is_some_and(|context| context.contains(instruction_marker))
                    || capture
                        .arguments
                        .iter()
                        .any(|argument| argument.contains(instruction_marker)))
                && user_prompt.is_none_or(|prompt| {
                    capture.arguments.iter().any(|argument| argument == prompt)
                })
        }) {
            return capture;
        }
        assert!(
            Instant::now() < deadline,
            "shipping {runtime} argv was not captured before timeout"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The single ephemeral system-prompt value a shipping launch passed, read
/// through each product's own grammar.
fn shipping_system_prompt(capture: &FixtureArgv) -> String {
    if capture.runtime == "claude" {
        let positions = capture
            .arguments
            .iter()
            .enumerate()
            .filter_map(|(index, argument)| (argument == "--append-system-prompt").then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(
            positions.len(),
            1,
            "Claude system prompt flag count changed"
        );
        capture
            .arguments
            .get(positions[0] + 1)
            .expect("Claude system prompt value is missing")
            .clone()
    } else if capture.runtime == "agy" {
        capture
            .system_prompt
            .clone()
            .expect("Antigravity transient system hook context is missing")
    } else {
        assert_eq!(capture.runtime, "codex", "unexpected fixture runtime");
        let assignments = capture
            .arguments
            .iter()
            .filter(|argument| argument.starts_with("developer_instructions="))
            .collect::<Vec<_>>();
        assert_eq!(
            assignments.len(),
            1,
            "Codex-compatible developer instruction count changed"
        );
        let parsed: toml::Value = toml::from_str(assignments[0])
            .expect("shipping developer_instructions must remain valid TOML");
        parsed["developer_instructions"]
            .as_str()
            .expect("developer_instructions must remain a TOML string")
            .to_owned()
    }
}

fn assert_shipping_role_argv(
    capture: &FixtureArgv,
    role_id: &str,
    instructions: &str,
    user_prompt: Option<&str>,
) {
    let role = RoleId::new(role_id).unwrap();
    let expected = usagi_core::domain::agent::prompt::launch_system_prompt(
        usagi_core::domain::agent::prompt::PromptScope::Session,
        Some(shipping_tool_families()),
        Some((&role, instructions)),
    );
    let system_prompt = shipping_system_prompt(capture);
    // The flag belongs in browser guidance, never in the Agent CLI's own argv.
    for flag in ["--use-mock-keychain", "--user-data-dir"] {
        assert_eq!(
            system_prompt.matches(flag).count(),
            usize::from(cfg!(target_os = "macos")),
            "unexpected browser guidance for {}",
            capture.runtime,
        );
        assert!(
            !capture
                .arguments
                .iter()
                .any(|argument| argument.starts_with(flag))
        );
    }
    assert!(
        system_prompt == expected,
        "shipping system prompt composition or ordering changed"
    );
    assert_eq!(system_prompt.matches(instructions).count(), 1);
    assert_eq!(
        system_prompt
            .matches(&format!("<role id=\"{role_id}\">"))
            .count(),
        1
    );
    // Codex escapes line breaks in the TOML argument. Count raw arguments
    // using the first line, after checking the full decoded role above.
    let marker = instructions.lines().next().unwrap();
    assert_eq!(
        capture
            .arguments
            .iter()
            .filter(|argument| argument.contains(marker))
            .count(),
        usize::from(capture.runtime != "agy"),
        "role instruction escaped its single ephemeral system argument"
    );
    if let Some(user_prompt) = user_prompt {
        assert_eq!(
            capture
                .arguments
                .iter()
                .filter(|argument| argument.as_str() == user_prompt)
                .count(),
            1,
            "initial user prompt argv changed"
        );
        assert!(
            !user_prompt.contains(instructions),
            "role instruction entered the initial user prompt"
        );
    }
}

fn assert_shipping_agy_workspace(mcp: &McpHarness, capture: &FixtureArgv) {
    assert_eq!(capture.runtime, "agy");
    let positions = capture
        .arguments
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| (argument == "--add-dir").then_some(index))
        .collect::<Vec<_>>();
    assert_eq!(positions.len(), 1, "managed AGY workspace flag changed");
    let alias = Path::new(
        capture
            .arguments
            .get(positions[0] + 1)
            .expect("managed AGY workspace path is missing"),
    );
    // AGY runs commands in the first workspace in path order, so the launch
    // adds the private integration through an alias that sorts after the
    // worktree.
    assert_eq!(
        alias.parent().map(|parent| parent.canonicalize().unwrap()),
        Some(mcp.workspace().canonicalize().unwrap().join(".usagi")),
        "managed AGY workspace {} must be the workspace alias",
        alias.display()
    );
    assert!(
        alias
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("workspace-agy-"))
    );
    let integration = &fs::read_link(alias).expect("the AGY workspace alias is a symlink");
    let relative = integration
        .strip_prefix(
            mcp.data_dir()
                .canonicalize()
                .unwrap()
                .join("agent-integrations"),
        )
        .expect("AGY configuration workspace must remain in daemon-private data");
    assert_eq!(relative.components().count(), 3);
    assert_eq!(
        relative.file_name().and_then(|name| name.to_str()),
        Some("workspace")
    );
    assert!(!integration.starts_with(mcp.workspace()));

    let plugin = integration.join(".agents");
    let mcp_config: serde_json::Value =
        serde_json::from_slice(&fs::read(plugin.join("mcp_config.json")).unwrap()).unwrap();
    let hooks: serde_json::Value =
        serde_json::from_slice(&fs::read(plugin.join("hooks.json")).unwrap()).unwrap();
    assert_eq!(mcp_config["mcpServers"]["usagi"]["args"], json!(["mcp"]));
    assert!(hooks["usagi-runtime"]["PreInvocation"].is_array());
    assert!(
        !mcp.workspace()
            .join(".agents/plugins/usagi-runtime")
            .exists()
    );
    assert!(
        !mcp.home()
            .join(".gemini/config/plugins/usagi-runtime")
            .exists(),
        "managed integration must not persist as a global AGY plugin"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if fs::read_to_string(mcp.fixture_log())
            .is_ok_and(|log| log.lines().any(|line| line == "agy-workspace-ready"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture AGY did not load the workspace configuration and report PreInvocation"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The families a shipping launch gets: this harness leaves Memory at its
/// default (enabled) in both settings layers.
fn shipping_tool_families() -> usagi_core::domain::agent::mcp_tools::McpToolFamilies {
    usagi_core::domain::agent::mcp_tools::McpToolFamilies { memory: true }
}

fn assert_shipping_legacy_argv(capture: &FixtureArgv) {
    let expected = usagi_core::domain::agent::prompt::launch_system_prompt(
        usagi_core::domain::agent::prompt::PromptScope::Session,
        Some(shipping_tool_families()),
        None,
    );
    let assignments = capture
        .arguments
        .iter()
        .filter(|argument| argument.starts_with("developer_instructions="))
        .collect::<Vec<_>>();
    assert_eq!(assignments.len(), 1);
    let parsed: toml::Value = toml::from_str(assignments[0]).unwrap();
    assert!(
        parsed["developer_instructions"].as_str() == Some(expected.as_str()),
        "role-free shipping argv no longer uses the legacy session prompt"
    );
}

fn assert_secret_absent_from_durable_data(mcp: &McpHarness, secrets: &[&str]) {
    fn visit(path: &std::path::Path, fixture_argv: &std::path::Path, secrets: &[&str]) {
        if path == fixture_argv {
            return;
        }
        let Ok(metadata) = path.symlink_metadata() else {
            return;
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(&entry.unwrap().path(), fixture_argv, secrets);
            }
            return;
        }
        // The production harness keeps its MCP transport FIFOs and daemon
        // sockets live while this assertion runs. Reading a FIFO would block;
        // only durable regular files belong to this scan.
        if !metadata.is_file() {
            return;
        }
        let Ok(bytes) = fs::read(path) else {
            return;
        };
        for secret in secrets {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "role instruction entered durable daemon data"
            );
        }
    }

    visit(
        &mcp.data_dir(),
        &mcp.data_dir().join("fixture-argv"),
        secrets,
    );
}

#[test]
fn production_role_prompt_contract_reaches_every_shipping_agent_argv() {
    const ROLE_SECRET: &str = "SHIPPING_ROLE_SECRET";
    const UPDATED_SECRET: &str = "SHIPPING_UPDATED_ROLE_SECRET";

    let _guard = support::daemon::heavy_e2e_lock();

    let mut mcp = McpHarness::start_with_all_agents();
    let caller_credential = mcp.launch_caller();
    let legacy = mcp
        .fixture_argv()
        .into_iter()
        .find(|capture| capture.runtime == "codex")
        .expect("legacy caller argv was captured");
    assert_shipping_legacy_argv(&legacy);
    mcp.restart_with_credential(&caller_credential);
    mcp.write_legacy_local_llm_settings();
    write_session_role_catalog(
        &mcp,
        "shipping-reviewer",
        "Review shipping argv",
        ROLE_SECRET,
    );

    let catalog = mcp.workspace().join(".usagi/roles.toml");
    let source = fs::read_to_string(&catalog).unwrap();
    fs::write(&catalog, format!("{source}\n[roles.shipping-reviewer.effort]\nagy = 'low'\nclaude = 'medium'\ncodex = 'high'\n")).unwrap();
    let cases = [
        ("agy", "fixture-agy", "agy", "check Antigravity argv"),
        ("claude", "fixture-claude", "claude", "check Claude argv"),
        ("codex", "fixture-codex", "codex", "check Codex argv"),
    ];
    let mut responses = Vec::new();
    let mut captures = Vec::new();
    for (index, (runtime, model, executable, prompt)) in cases.into_iter().enumerate() {
        let response = mcp.tool(
            "session_dispatch",
            &json!({
                "session":{"name":format!("shipping-role-{index}"), "role":"shipping-reviewer"},
                "agent":{"runtime":runtime,"model":model},
                "prompt":prompt
            }),
        );
        assert!(
            response.get("error").is_none(),
            "shipping {runtime} dispatch failed with code {:?}: {:?}",
            response["error"]["code"].as_i64(),
            response["error"]["message"].as_str()
        );
        assert!(!response.to_string().contains(ROLE_SECRET));
        responses.push(response);
        let capture = wait_for_fixture_argv(&mcp, executable, Some(prompt), ROLE_SECRET);
        assert_shipping_role_argv(&capture, "shipping-reviewer", ROLE_SECRET, Some(prompt));
        let expected = match runtime {
            "agy" => ["--effort", "low"],
            "claude" => ["--effort", "medium"],
            _ => ["-c", r#"model_reasoning_effort="high""#],
        };
        assert_eq!(
            capture
                .arguments
                .windows(2)
                .filter(|pair| *pair == expected)
                .count(),
            1
        );
        if runtime == "agy" {
            assert_shipping_agy_workspace(&mcp, &capture);
        }
        captures.push(capture);
    }

    for capture in &captures {
        for removed_value in ["usagi-llm", "llm-mcp", "qwen2.5-coder:7b"] {
            assert!(
                capture
                    .arguments
                    .iter()
                    .all(|argument| !argument.contains(removed_value)),
                "legacy local-LLM setting entered shipping {runtime} argv",
                runtime = capture.runtime
            );
        }
    }

    // Editing the catalog cannot rewrite an already-running process's system context.
    write_session_role_catalog(
        &mcp,
        "shipping-reviewer",
        "Review updated shipping argv",
        UPDATED_SECRET,
    );
    assert!(captures.iter().all(|capture| {
        let context = shipping_system_prompt(capture);
        context.contains(ROLE_SECRET)
            && !context.contains(UPDATED_SECRET)
            && capture
                .arguments
                .iter()
                .all(|argument| !argument.contains(UPDATED_SECRET))
    }));

    for response in responses {
        assert!(!response.to_string().contains(ROLE_SECRET));
    }
    assert_secret_absent_from_durable_data(&mcp, &[ROLE_SECRET, UPDATED_SECRET]);
}

#[test]
fn production_hook_capture_works_without_an_inherited_credential() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start_in_production();
    let caller_credential = mcp.launch_caller();
    assert_eq!(caller_credential, "");
    let log = fs::read_to_string(mcp.fixture_log()).unwrap();
    assert!(log.lines().any(|line| line == "credential:unset"));
    assert!(!log.contains("USAGI_MCP_CALLER_CREDENTIAL="));
}

#[test]
fn production_agent_fixture_is_injected_without_cli_credentials() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    assert!(mcp.fixture_bin().join("codex").exists());
    assert!(mcp.fixture_bin().join("claude").exists());
    assert!(!mcp.fixture_log().exists());
    mcp.replace_fixture_agent(
        "codex",
        "#!/bin/sh\nprintf 'custom-worker\\n' >> \"$USAGI_MCP_FIXTURE_LOG\"\n",
    );
    assert!(
        fs::read_to_string(mcp.fixture_bin().join("codex"))
            .unwrap()
            .contains("custom-worker")
    );
    let tools = mcp.tools();
    let dispatch = tools
        .iter()
        .find(|tool| tool["name"] == "session_dispatch")
        .unwrap();
    let branches = dispatch["inputSchema"]["properties"]["agent"]["oneOf"]
        .as_array()
        .unwrap();
    assert!(branches.iter().any(|branch| {
        branch["properties"]["runtime"]["const"] == "codex"
            && branch["properties"]["model"]["enum"] == json!(["fixture-codex"])
    }));
    assert!(branches.iter().any(|branch| {
        branch["properties"]["runtime"]["const"] == "claude"
            && branch["properties"]["model"]["enum"] == json!(["fixture-claude"])
    }));
    let response = mcp.tool("agent_list", &json!({}));
    assert_eq!(response["error"]["code"], -32603);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("caller provenance is unknown")
    );
    assert!(!mcp.fixture_log().exists());
    let response = mcp.tool("user_decision_list", &json!({}));
    assert_eq!(response["error"]["code"], -32603);
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("decision caller provenance is unknown")
    );
}

#[test]
fn production_user_decision_retry_without_deadline_is_idempotent() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let credential = mcp.launch_caller();
    mcp.restart_with_credential(&credential);
    let request = json!({"title":"Retry", "prompt":"Choose", "options":[{"id":"yes","label":"Yes"}], "idempotency_key":"retry-default-expiry"});
    let first = mcp.tool("user_decision_request", &request);
    assert!(first.get("error").is_none(), "{first}");
    let first = tool_text(&first);
    mcp.restart_with_credential(&credential);
    let retry = mcp.tool("user_decision_request", &request);
    assert!(retry.get("error").is_none(), "{retry}");
    assert_eq!(tool_text(&retry), first);
    assert_eq!(
        tool_text(&mcp.tool("user_decision_list", &json!({})))["decisions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut changed = request;
    changed["prompt"] = json!("Different question");
    let conflict = mcp.tool("user_decision_request", &changed);
    assert!(
        conflict["error"]["message"]
            .as_str()
            .unwrap()
            .contains("IdempotencyConflict")
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One authenticated round trip includes legacy recovery and receipt fencing.
fn production_large_legacy_decisions_are_chunked_and_new_oversized_requests_have_no_effect() {
    use usagi_core::infrastructure::ipc::{
        DEFAULT_MAX_FRAME_BYTES, read_json_frame, write_json_frame,
    };
    use usagi_core::infrastructure::store::user_decision::wire::DecisionChunk;

    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    mcp.launch_caller();
    let initial: UserDecision = serde_json::from_value(tool_text(&mcp.tool(
        "user_decision_request",
        &json!({"title":"Legacy", "prompt":"Choose", "options":[{"id":"yes","label":"Yes"}]}),
    )))
    .unwrap();
    let store = UserDecisionStore::new(mcp.data_dir().join("daemon"));
    let options: Vec<_> = (0..32).map(|index| json!({"id":format!("option-{index}"), "label":"Option",
        "description":"\\".repeat(2048), "pros":vec!["\\".repeat(512);4], "cons":vec!["\\".repeat(512);4]})).collect();
    let table = json!({"kind":"table", "title":"Data", "columns":vec!["\\".repeat(512);6],
        "rows":vec![vec!["\\".repeat(512);6];16]});
    let before = fs::read(store.path()).unwrap();
    let rejected = mcp.tool(
        "user_decision_request",
        &json!({"title":"Too large", "prompt":"Choose",
        "options":options, "context":vec![table.clone(); 4]}),
    );
    assert!(rejected.get("error").is_some(), "{rejected}");
    assert_eq!(fs::read(store.path()).unwrap(), before);
    let mut legacy = initial.clone();
    legacy.decision_id = UserDecisionId::new();
    legacy.options = serde_json::from_value(json!(options)).unwrap();
    legacy.context = serde_json::from_value(json!(vec![table; 4])).unwrap();
    legacy.validate_request().unwrap();
    assert!(
        serde_json::to_vec(&legacy).unwrap().len()
            > usagi_core::infrastructure::store::user_decision::wire::MAX_RECORD_BYTES
    );
    // Seed the exact prior-version format; the current admission rejects it.
    let state = json!({"decisions":[initial, legacy],"events":[],"expired_idempotency":{}});
    usagi_core::infrastructure::persistence::json_file::write_atomic(
        &mcp.data_dir().join("daemon"),
        &store.path(),
        &state,
    )
    .unwrap();
    // An unauthenticated peer (e.g., an orphaned double-fork/setsid sandbox child
    // without the host-client auth token) is refused before any privileged dispatch.
    let mut unauthed =
        usagi_daemon::infrastructure::unix_transport::connect_current(&mcp.data_dir()).unwrap();
    unauthed
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    unauthed
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write_json_frame(
        &mut unauthed,
        &json!({
            "kind":"client_hello", "client_id":"unauthed-peer", "connection_nonce":"unauthed-peer",
            "expected_daemon_generation":null,
            "supported_protocols":[{"generation":1,"min_revision":0,"max_revision":4}],
            "capabilities":[], "required_capabilities":[],
            "build":{"version":"old","commit":"old","target":"test","artifact":"old"},
            "workspace":{"scope":"bound","root":mcp.workspace().canonicalize().unwrap()}
        }),
        DEFAULT_MAX_FRAME_BYTES,
    )
    .unwrap();
    let unauthed_hello: serde_json::Value = read_json_frame(&mut unauthed, DEFAULT_MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(unauthed_hello["kind"], "server_hello");
    write_json_frame(
        &mut unauthed,
        &json!({
            "protocol":unauthed_hello["protocol"], "daemon_generation":unauthed_hello["daemon_generation"],
            "kind":"request", "request_id":"unauthed-decision-list", "timeout_ms":10000,
            "body":{"kind":"user_decision","action":"list_all","payload":{}}
        }),
        DEFAULT_MAX_FRAME_BYTES,
    )
    .unwrap();
    let denied: serde_json::Value = read_json_frame(&mut unauthed, DEFAULT_MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(denied["outcome"]["outcome"], "error");
    assert_eq!(denied["outcome"]["value"]["code"], "permission_denied");
    drop(unauthed);

    // An older authenticated host TUI does not understand deferred entries. It
    // must receive an explicit failure, never a successful partial pending inventory.
    let auth = usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
        &mcp.data_dir(),
    )
    .expect("host client auth token is readable outside the sandbox");
    let mut old_tui =
        usagi_daemon::infrastructure::unix_transport::connect_current(&mcp.data_dir()).unwrap();
    old_tui
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    old_tui
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write_json_frame(&mut old_tui, &json!({
        "kind":"client_hello", "client_id":"old-decision-tui", "connection_nonce":"old-decision-tui",
        "expected_daemon_generation":null,
        "supported_protocols":[{"generation":1,"min_revision":0,"max_revision":2}],
        "capabilities":[], "required_capabilities":[],
        "build":{"version":"old","commit":"old","target":"test","artifact":"old"},
        "workspace":{"scope":"bound","root":mcp.workspace().canonicalize().unwrap()},
        "client_auth": auth
    }), DEFAULT_MAX_FRAME_BYTES).unwrap();
    let hello: serde_json::Value = read_json_frame(&mut old_tui, DEFAULT_MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(hello["kind"], "server_hello");
    assert_eq!(hello["protocol"]["revision"], 2);
    let before_legacy_read = fs::read(store.path()).unwrap();
    write_json_frame(
        &mut old_tui,
        &json!({
            "protocol":hello["protocol"], "daemon_generation":hello["daemon_generation"],
            "kind":"request", "request_id":"old-decision-list", "timeout_ms":10000,
            "body":{"kind":"user_decision","action":"list_all","payload":{}}
        }),
        DEFAULT_MAX_FRAME_BYTES,
    )
    .unwrap();
    let rejected: serde_json::Value = read_json_frame(&mut old_tui, DEFAULT_MAX_FRAME_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(rejected["outcome"]["outcome"], "error");
    assert_eq!(rejected["outcome"]["value"]["code"], "capability_missing");
    assert_eq!(rejected["outcome"]["value"]["side_effect"], "none");
    assert!(rejected["body"].is_null());
    assert_eq!(fs::read(store.path()).unwrap(), before_legacy_read);
    drop(old_tui);
    let listed = tool_text(&mcp.tool("user_decision_list", &json!({})));
    assert_eq!(listed["decisions"], json!([initial]));
    assert_eq!(
        listed["deferred"][0]["decision_id"],
        json!(legacy.decision_id)
    );
    let pending_ack = mcp.tool(
        "user_decision_ack",
        &json!({"decision_id":legacy.decision_id}),
    );
    assert!(pending_ack.get("error").is_some());
    let mut cursor = serde_json::Value::Null;
    let mut text = String::new();
    loop {
        let mut arguments = json!({"decision_id":legacy.decision_id});
        if !cursor.is_null() {
            arguments["cursor"] = cursor;
        }
        let chunk: DecisionChunk =
            serde_json::from_value(tool_text(&mcp.tool("user_decision_get", &arguments))).unwrap();
        assert_eq!(chunk.offset, text.len());
        text.push_str(&chunk.data);
        cursor = json!(chunk.next_cursor);
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(serde_json::from_str::<UserDecision>(&text).unwrap(), legacy);
    let changed = mcp.tool(
        "user_decision_get",
        &json!({"decision_id":legacy.decision_id,"cursor":{"revision":"stale","offset":0}}),
    );
    assert!(changed.get("error").is_some());
    let result = tool_text(&mcp.tool(
        "user_decision_resolve",
        &json!({"decision_id":legacy.decision_id,
        "answer":{"kind":"option","option_id":"option-0"}}),
    ));
    assert_eq!(result["decision_id"], json!(legacy.decision_id));
    assert_eq!(store.events().unwrap().len(), 1);
    let _ = mcp.tool(
        "user_decision_get",
        &json!({"decision_id":legacy.decision_id}),
    );
    assert_eq!(store.events().unwrap().len(), 1);
    let ack = tool_text(&mcp.tool(
        "user_decision_ack",
        &json!({"decision_id":legacy.decision_id}),
    ));
    assert_eq!(ack["acknowledged"], true);
    assert_eq!(
        store.events().unwrap(),
        [] as [usagi_core::infrastructure::store::user_decision::UserDecisionResolvedEvent; 0]
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Exercise every page, scope fence and answer outbox through the same authenticated MCP connection.
fn production_user_decision_list_pages_large_owned_backlogs() {
    use usagi_core::domain::user_decision::UserDecisionAnswer;
    use usagi_core::infrastructure::ipc::{DEFAULT_MAX_FRAME_BYTES, UserDecisionPage};
    use usagi_core::infrastructure::store::user_decision::UserDecisionScope;

    let _guard = support::daemon::heavy_e2e_lock();

    let mut mcp = McpHarness::start();
    mcp.launch_caller();
    let first: UserDecision = serde_json::from_value(tool_text(&mcp.tool(
        "user_decision_request",
        &json!({"title":"Large backlog", "prompt":"p".repeat(16 * 1024),
            "options":[{"id":"yes","label":"Yes"}]}),
    )))
    .unwrap();
    let store = UserDecisionStore::new(mcp.data_dir().join("daemon"));
    let mut expected = vec![first.clone()];
    for _ in 1..80 {
        let mut question = first.clone();
        question.decision_id = UserDecisionId::new();
        expected.push(store.create(question).unwrap().unwrap());
    }
    assert!(serde_json::to_vec(&expected).unwrap().len() > DEFAULT_MAX_FRAME_BYTES);
    let mut foreign = first.clone();
    foreign.decision_id = UserDecisionId::new();
    foreign.owner.caller.agent_id = AgentId::new();
    store.create(foreign.clone()).unwrap().unwrap();
    let mut other_run = first.clone();
    other_run.decision_id = UserDecisionId::new();
    other_run.owner.run_id = OperationId::new();
    store.create(other_run).unwrap().unwrap();
    let mut other_workspace = first.clone();
    other_workspace.decision_id = UserDecisionId::new();
    other_workspace.owner.workspace_id = WorkspaceId::new();
    store.create(other_workspace).unwrap().unwrap();
    let mut answered = first.clone();
    answered.decision_id = UserDecisionId::new();
    store.create(answered.clone()).unwrap().unwrap();
    let answered = store
        .resolve(
            answered.owner.workspace_id,
            answered.decision_id,
            UserDecisionAnswer::Option {
                option_id: "yes".into(),
                comment: None,
            },
            chrono::Utc::now(),
        )
        .unwrap()
        .unwrap();
    expected.push(answered);

    let mut arguments = json!({});
    let mut actual = Vec::new();
    let mut first_cursor = None;
    let mut pages = 0;
    loop {
        let body = tool_text(&mcp.tool("user_decision_list", &arguments));
        assert_eq!(body["workspace"], json!(first.owner.workspace_id));
        let page: UserDecisionPage = serde_json::from_value(body).unwrap();
        assert_ne!(
            page.decisions,
            [] as [usagi_core::domain::user_decision::UserDecision; 0]
        );
        actual.extend(page.decisions);
        pages += 1;
        assert!(pages <= expected.len());
        if pages == 1 {
            first_cursor.clone_from(&page.next_cursor);
            // Another agent answering a question must not invalidate our cursor.
            store
                .resolve(
                    foreign.owner.workspace_id,
                    foreign.decision_id,
                    UserDecisionAnswer::Option {
                        option_id: "yes".into(),
                        comment: None,
                    },
                    chrono::Utc::now(),
                )
                .unwrap()
                .unwrap();
        }
        let Some(cursor) = page.next_cursor else {
            break;
        };
        assert_eq!(cursor.offset, actual.len());
        arguments = json!({"cursor":cursor});
    }
    assert!(pages >= 2, "the owned backlog exceeds one IPC frame");
    assert_decision_inventory_eq(&actual, &expected);
    assert_eq!(
        store.events().unwrap().len(),
        2,
        "listing must not ACK answers"
    );
    let cursor = first_cursor.unwrap();
    let replay: UserDecisionPage = serde_json::from_value(tool_text(
        &mcp.tool("user_decision_list", &json!({"cursor":cursor})),
    ))
    .unwrap();
    assert_decision_inventory_eq(&replay.decisions, &expected[cursor.offset..]);
    assert!(replay.next_cursor.is_none());
    // A cursor from the human inventory cannot broaden the authenticated scope.
    let global_cursor = store
        .inbox_page(UserDecisionScope::All, None, DEFAULT_MAX_FRAME_BYTES)
        .unwrap()
        .unwrap()
        .next_cursor
        .unwrap();
    let denied = mcp.tool("user_decision_list", &json!({"cursor":global_cursor}));
    assert!(
        denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("RevisionConflict")
    );
    store
        .terminal(
            first.owner.workspace_id,
            first.decision_id,
            usagi_core::domain::user_decision::UserDecisionStatus::Cancelled,
            chrono::Utc::now(),
        )
        .unwrap()
        .unwrap();
    let stale = mcp.tool("user_decision_list", &json!({"cursor":cursor}));
    assert!(
        stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("RevisionConflict")
    );
    let restarted = tool_text(&mcp.tool("user_decision_list", &json!({})));
    assert_eq!(
        restarted["decisions"][0]["decision_id"],
        json!(expected[1].decision_id)
    );
}

fn assert_decision_inventory_eq(actual: &[UserDecision], expected: &[UserDecision]) {
    assert_eq!(actual.len(), expected.len(), "inbox record count");
    for (actual, expected) in actual.iter().zip(expected) {
        assert!(
            actual == expected,
            "inbox records differ: actual {} / expected {}",
            actual.decision_id,
            expected.decision_id
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)] // Follow the same durable question through two TUI scopes and its real MCP owner.
fn production_cross_workspace_user_decision_requires_explicit_owner_ack() {
    use usagi_core::infrastructure::client::{ClientPolicy, IpcClient};
    use usagi_core::infrastructure::ipc::{ClientWorkspace, SessionAction};
    use usagi_daemon::infrastructure::unix_transport::connect_current;

    let _guard = support::daemon::heavy_e2e_lock();

    let mut mcp = McpHarness::start();
    mcp.launch_caller();
    let requested = tool_text(&mcp.tool(
        "user_decision_request",
        &json!({
            "title":"Question from project A", "prompt":"Choose", "allow_comment":true,
            "options":[{"id":"yes", "label":"Yes"}]
        }),
    ));
    let decision: UserDecision = serde_json::from_value(requested).unwrap();
    let store = UserDecisionStore::new(mcp.data_dir().join("daemon"));

    let other = mcp.workspace().join("other-project");
    fs::create_dir(&other).unwrap();
    let initialized = Command::new("git")
        .arg("-C")
        .arg(&other)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(initialized.success());
    let auth = usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
        &mcp.data_dir(),
    );
    let mut tui = IpcClient::connect_with_auth(
        connect_current(&mcp.data_dir()).unwrap(),
        "decision-tui-e2e".into(),
        OperationId::new().to_string(),
        ClientPolicy::tui(),
        usagi_core::infrastructure::ipc::build_identity(
            env!("CARGO_PKG_VERSION"),
            env!("USAGI_BUILD_COMMIT"),
            env!("USAGI_BUILD_TARGET"),
            env!("USAGI_BUILD_PROFILE"),
            env!("USAGI_BUILD_SOURCE_ID"),
        ),
        ClientWorkspace::Selected {
            root: other.canonicalize().unwrap().to_string_lossy().into_owned(),
        },
        auth.as_deref(),
    )
    .unwrap();
    let DaemonReply::Ok(project) = tui
        .request(DaemonRequest::Session {
            action: SessionAction::List,
            operation_id: OperationId::new().to_string(),
            payload: json!({}),
        })
        .unwrap()
    else {
        panic!("expected the other workspace snapshot")
    };
    let other_workspace: WorkspaceId =
        serde_json::from_value(project["workspace_id"].clone()).unwrap();
    assert_ne!(other_workspace, decision.owner.workspace_id);

    let mut foreign = decision.clone();
    foreign.decision_id = UserDecisionId::new();
    foreign.owner.workspace_id = other_workspace;
    foreign.idempotency_key = None;
    store.create(foreign.clone()).unwrap().unwrap();
    let DaemonReply::Ok(local) = tui
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::List,
            payload: json!({}),
        })
        .unwrap()
    else {
        panic!("expected the local question")
    };
    assert_eq!(local["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(
        local["decisions"][0]["decision_id"],
        json!(foreign.decision_id)
    );
    let DaemonReply::Ok(all) = tui
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::ListAll,
            payload: json!({}),
        })
        .unwrap()
    else {
        panic!("expected all pending questions")
    };
    assert_eq!(all["decisions"].as_array().unwrap().len(), 2);
    let owned = tool_text(&mcp.tool("user_decision_list", &json!({})));
    assert_eq!(owned["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(
        owned["decisions"][0]["decision_id"],
        json!(decision.decision_id)
    );
    let denied = mcp.tool(
        "user_decision_get",
        &json!({"decision_id":foreign.decision_id}),
    );
    assert!(denied.get("error").is_some(), "{denied}");

    let answer = json!({"kind":"option", "option_id":"yes", "comment":"Answered from project B"});
    assert!(
        tui.request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Resolve,
            payload: json!({"decision_id":decision.decision_id,"answer":answer}),
        })
        .is_err(),
        "the current workspace must never replace the question owner"
    );
    assert!(tui.request(DaemonRequest::UserDecision {
        action:TuiUserDecisionAction::Resolve,
        payload:json!({"workspace":"invalid", "decision_id":decision.decision_id,"answer":answer}),
    }).is_err());
    let resolved = tui.request(DaemonRequest::UserDecision {
        action:TuiUserDecisionAction::Resolve,
        payload:json!({"workspace":decision.owner.workspace_id,"decision_id":decision.decision_id,"answer":answer}),
    }).unwrap();
    assert!(matches!(resolved, DaemonReply::Ok(ref body) if body["status"] == "resolved"));
    assert_eq!(store.events().unwrap().len(), 1);
    let inspected = tui.request(DaemonRequest::UserDecision {
        action:TuiUserDecisionAction::Get,
        payload:json!({"workspace":decision.owner.workspace_id,"decision_id":decision.decision_id}),
    }).unwrap();
    assert!(matches!(inspected, DaemonReply::Ok(ref body) if body["answer"] == answer));
    let recovered = tool_text(&mcp.tool("user_decision_list", &json!({})));
    assert_eq!(recovered["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(
        recovered["decisions"][0]["decision_id"],
        json!(decision.decision_id)
    );
    assert_eq!(recovered["decisions"][0]["answer"], answer);
    assert_eq!(
        store.events().unwrap().len(),
        1,
        "TUI reads and inbox lists cannot ACK the agent's answer"
    );
    let received = tool_text(&mcp.tool(
        "user_decision_get",
        &json!({"decision_id":decision.decision_id}),
    ));
    assert_eq!(received["status"], "resolved");
    assert_eq!(received["answer"], answer);
    assert_eq!(store.events().unwrap().len(), 1, "owner reads must not ACK");
    let denied_ack = mcp.tool(
        "user_decision_ack",
        &json!({"decision_id": foreign.decision_id}),
    );
    assert!(denied_ack.get("error").is_some());
    for _ in 0..2 {
        let ack = tool_text(&mcp.tool(
            "user_decision_ack",
            &json!({"decision_id":decision.decision_id}),
        ));
        assert_eq!(ack["acknowledged"], true);
    }
    assert_eq!(
        store.events().unwrap(),
        [] as [usagi_core::infrastructure::store::user_decision::UserDecisionResolvedEvent; 0]
    );
    let replayed = tool_text(&mcp.tool(
        "user_decision_get",
        &json!({"decision_id":decision.decision_id}),
    ));
    assert_eq!(received, replayed);
    assert_eq!(
        tool_text(&mcp.tool("user_decision_list", &json!({})))["decisions"],
        json!([])
    );
    assert_human_decision_discard(&mut mcp, &mut tui, &store, &decision);
    assert_large_decision_inventory_pages(&mut tui, &store, &decision, &foreign);
}

fn assert_human_decision_discard(
    mcp: &mut McpHarness,
    tui: &mut dyn DaemonClient,
    store: &UserDecisionStore,
    original: &UserDecision,
) {
    let mut saved = original.clone();
    saved.decision_id = UserDecisionId::new();
    saved.idempotency_key = Some("discard-answer".into());
    store.create(saved.clone()).unwrap().unwrap();
    let payload = json!({"workspace": saved.owner.workspace_id, "decision_id": saved.decision_id});
    let before = fs::read(store.path()).unwrap();
    assert!(
        tui.request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Discard,
            payload: payload.clone(),
        })
        .is_err()
    );
    assert_eq!(
        fs::read(store.path()).unwrap(),
        before,
        "pending is never discarded"
    );
    store
        .resolve(
            saved.owner.workspace_id,
            saved.decision_id,
            usagi_core::domain::user_decision::UserDecisionAnswer::Option {
                option_id: "yes".into(),
                comment: Some("Saved for review".into()),
            },
            chrono::Utc::now(),
        )
        .unwrap()
        .unwrap();
    let DaemonReply::Ok(inbox) = tui
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::ListAll,
            payload: json!({}),
        })
        .unwrap()
    else {
        panic!("inbox");
    };
    assert!(
        inbox["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["decision_id"] == json!(saved.decision_id) && d["status"] == "resolved")
    );
    assert_eq!(store.events().unwrap().len(), 1);
    let before = fs::read(store.path()).unwrap();
    for invalid in [
        json!({}),
        json!({"decision_id":"bad"}),
        json!({"workspace":"bad","decision_id":saved.decision_id}),
        json!({"workspace":WorkspaceId::new(),"decision_id":saved.decision_id}),
    ] {
        assert!(
            tui.request(DaemonRequest::UserDecision {
                action: TuiUserDecisionAction::Discard,
                payload: invalid
            })
            .is_err()
        );
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }
    let denied = mcp.tool("user_decision_discard", &payload);
    assert!(denied.get("error").is_some(), "disposal is human-only");
    let DaemonReply::Ok(discarded) = tui
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Discard,
            payload: payload.clone(),
        })
        .unwrap()
    else {
        panic!("discard");
    };
    assert_eq!(
        discarded,
        json!({"decision_id":saved.decision_id,"discarded":true})
    );
    assert_eq!(
        store.events().unwrap(),
        [] as [usagi_core::infrastructure::store::user_decision::UserDecisionResolvedEvent; 0]
    );
    assert!(
        store
            .get(saved.owner.workspace_id, saved.decision_id)
            .unwrap()
            .is_none()
    );
    assert!(
        tui.request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Discard,
            payload
        })
        .is_err()
    );
    assert_eq!(
        store.create(saved).unwrap(),
        Err(usagi_core::domain::user_decision::UserDecisionError::IdempotencyExpired)
    );
}

fn assert_large_decision_inventory_pages(
    tui: &mut dyn DaemonClient,
    store: &UserDecisionStore,
    first: &UserDecision,
    second: &UserDecision,
) {
    use std::collections::BTreeSet;
    use usagi_core::infrastructure::ipc::{
        ClientError, ErrorCode, UserDecisionCursor, UserDecisionPage,
    };

    let mut expected = BTreeSet::from([second.decision_id]);
    for template in [first, second] {
        for _ in 0..40 {
            let mut question = template.clone();
            question.decision_id = UserDecisionId::new();
            question.idempotency_key = None;
            question.prompt = "p".repeat(16 * 1024);
            expected.insert(question.decision_id);
            store.create(question).unwrap().unwrap();
        }
    }
    let mut cursor: Option<UserDecisionCursor> = None;
    let mut first_cursor = None;
    let mut actual = BTreeSet::new();
    let mut pages = 0;
    loop {
        let DaemonReply::Ok(body) = tui
            .request(DaemonRequest::UserDecision {
                action: TuiUserDecisionAction::ListAll,
                payload: json!({ "cursor": cursor }),
            })
            .expect("each complete IPC envelope must fit the negotiated frame limit")
        else {
            panic!("expected a decision page")
        };
        let page: UserDecisionPage = serde_json::from_value(body).unwrap();
        pages += 1;
        assert!(pages <= expected.len(), "every page must advance");
        for decision in page.decisions {
            assert!(actual.insert(decision.decision_id), "duplicate decision");
        }
        if pages == 1 {
            first_cursor.clone_from(&page.next_cursor);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert!(pages >= 2, "the combined inventory exceeds one IPC frame");
    assert_eq!(actual, expected);

    let mut changed = second.clone();
    changed.decision_id = UserDecisionId::new();
    changed.idempotency_key = None;
    store.create(changed).unwrap().unwrap();
    let error = tui
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::ListAll,
            payload: json!({ "cursor": first_cursor.unwrap() }),
        })
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Protocol(ref problem) if problem.code == ErrorCode::RevisionConflict),
        "a changed inventory must invalidate earlier continuations"
    );
    assert_eq!(
        store.events().unwrap(),
        [] as [usagi_core::infrastructure::store::user_decision::UserDecisionResolvedEvent; 0]
    );
}

#[test]
fn production_user_decision_round_trip_reaches_the_original_caller() {
    let _guard = support::daemon::heavy_e2e_lock();
    user_decision_round_trip(false);
}

#[test]
fn production_rich_multiple_user_decision_round_trip() {
    let _guard = support::daemon::heavy_e2e_lock();
    user_decision_round_trip(true);
}

#[test]
fn production_restart_keeps_decisions_and_reports_on_the_exact_conversation() {
    let _guard = support::daemon::heavy_e2e_lock();
    decision_restart_round_trip(false);
}

#[test]
fn production_restart_keeps_legacy_decisions_and_reports_on_the_exact_conversation() {
    let _guard = support::daemon::heavy_e2e_lock();
    decision_restart_round_trip(true);
}

#[allow(clippy::too_many_lines)] // One authenticated restart covers decision custody, report routing, and the fresh-conversation boundary.
fn decision_restart_round_trip(legacy: bool) {
    use usagi_core::infrastructure::store::dispatch::DispatchStore;

    let mcp = McpHarness::start();
    install_decision_restart_fixture(&mcp);
    let lifecycle: serde_json::Value = serde_json::from_slice(
        &fs::read(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap(),
    )
    .unwrap();
    let workspace: WorkspaceId =
        serde_json::from_value(lifecycle["state"]["workspace_id"].clone()).unwrap();
    let caller = CallerRef {
        session_id: None,
        agent_id: AgentId::new(),
    };
    let mut client = mcp.daemon_client();
    let initial = client
        .request(DaemonRequest::Dispatch {
            operation_id: OperationId::new().to_string(),
            intent: DispatchIntent {
                workspace,
                session_name: "decision-restart".into(),
                caller: caller.clone(),
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("codex").unwrap(),
                    model: ModelSelector::new("fixture-codex").unwrap(),
                },
                prompt: "await a human decision, then report to the caller".into(),
            },
        })
        .unwrap();
    let DaemonReply::Accepted { body: initial, .. } = initial else {
        panic!("the decision worker was not admitted");
    };
    let initial_responses = decision_restart_responses(&mcp, "initial");
    let initial_continuation = decision_continuation(&mut client, workspace, &initial["terminal"]);
    let pending: UserDecision =
        serde_json::from_value(tool_text(decision_restart_reply(&initial_responses, 2))).unwrap();
    let answered: UserDecision =
        serde_json::from_value(tool_text(decision_restart_reply(&initial_responses, 3))).unwrap();
    fs::write(
        mcp.home().join("pending-decision-id"),
        pending.decision_id.as_str(),
    )
    .unwrap();
    fs::write(
        mcp.home().join("answered-decision-id"),
        answered.decision_id.as_str(),
    )
    .unwrap();
    let dispatch = DispatchStore::new(mcp.data_dir().join("daemon"));
    let source_binding = dispatch.binding(pending.owner.run_id).unwrap().unwrap();
    assert_eq!(source_binding.caller, caller);
    assert_eq!(pending.owner, answered.owner);

    let answer = json!({"kind":"option", "option_id":"yes"});
    assert!(matches!(
        client
            .request(DaemonRequest::UserDecision {
                action: TuiUserDecisionAction::Resolve,
                payload: json!({"decision_id":answered.decision_id,"answer":answer}),
            })
            .unwrap(),
        DaemonReply::Ok(ref body) if body["status"] == "resolved"
    ));
    let decisions = UserDecisionStore::new(mcp.data_dir().join("daemon"));
    let inspected = client
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Get,
            payload: json!({"decision_id":answered.decision_id}),
        })
        .unwrap();
    assert!(matches!(inspected, DaemonReply::Ok(ref body) if body["answer"] == answer));
    assert_eq!(decisions.events().unwrap().len(), 1);
    drop(client);

    let restarted = decision_daemon_command(
        &mcp,
        &[
            "daemon".as_ref(),
            "restart".as_ref(),
            "--restart-agents".as_ref(),
        ],
    )
    .output()
    .unwrap();
    assert!(
        restarted.status.success(),
        "{}{}",
        String::from_utf8_lossy(&restarted.stdout),
        String::from_utf8_lossy(&restarted.stderr)
    );
    assert!(String::from_utf8_lossy(&restarted.stdout).contains("restarted 1 Agent(s)"));
    let resumed = decision_restart_responses(&mcp, "resumed");
    assert_eq!(
        tool_text(decision_restart_reply(&resumed, 2)),
        json!(pending)
    );
    let listed = tool_text(decision_restart_reply(&resumed, 3));
    assert_eq!(listed["decisions"].as_array().unwrap().len(), 2);
    assert!(
        listed["decisions"]
            .as_array()
            .unwrap()
            .contains(&json!(pending))
    );
    assert!(
        listed["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["decision_id"] == json!(answered.decision_id)
                && item["answer"] == answer)
    );
    assert_eq!(
        tool_text(decision_restart_reply(&resumed, 4)),
        json!(pending)
    );
    let fetched_answer = tool_text(decision_restart_reply(&resumed, 5));
    assert_eq!(fetched_answer["decision_id"], json!(answered.decision_id));
    assert_eq!(fetched_answer["owner"], json!(answered.owner));
    assert_eq!(fetched_answer["answer"], answer);
    assert_eq!(fetched_answer["status"], "resolved");
    assert_eq!(
        tool_text(decision_restart_reply(&resumed, 8))["acknowledged"],
        true
    );
    assert_eq!(
        decisions.events().unwrap(),
        [] as [usagi_core::infrastructure::store::user_decision::UserDecisionResolvedEvent; 0]
    );
    assert_eq!(decisions.pending(workspace).unwrap(), vec![pending.clone()]);
    assert_eq!(
        tool_text(decision_restart_reply(&resumed, 6))["delivered_to"],
        json!(caller)
    );
    let reports = dispatch.inbox(&caller).unwrap();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].summary, "decision worker finished");
    assert_eq!(
        reports[0].kind,
        usagi_core::domain::agent::InboxKind::Completed
    );
    let binding = dispatch.binding(reports[0].run_id).unwrap().unwrap();
    assert_eq!(binding.caller, caller);
    assert_eq!(binding.worker, source_binding.worker);
    assert_ne!(binding.run_id, pending.owner.run_id);
    assert_eq!(
        dispatch
            .inbox(&CallerRef {
                session_id: binding.worker.session_id,
                agent_id: binding.worker.agent_id,
            })
            .unwrap(),
        [] as [usagi_core::domain::agent::InboxMessage; 0]
    );
    assert!(mcp.fixture_argv().iter().any(|capture| {
        capture
            .arguments
            .windows(2)
            .any(|pair| pair == ["resume", "decision-initial-conversation"])
            && capture
                .arguments
                .ends_with(&["--".into(), "continue".into()])
    }));

    if legacy {
        exercise_legacy_decision_restart(&mcp, &pending, &binding);
    }

    // Reuse this same Agent identity for a fresh provider conversation. Neither
    // the retained source nor the stable mailbox grants it old decision access.
    let mut client = mcp.daemon_client();
    wait_until(|| {
        let reply = client
            .request(DaemonRequest::AgentInventory {
                workspace,
                caller_context: None,
            })
            .unwrap();
        let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
        body["runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|runtime| runtime["state"] != "live")
    });
    fs::write(mcp.home().join("fresh-decision-conversation"), "").unwrap();
    let fresh = client
        .request(DaemonRequest::Dispatch {
            operation_id: OperationId::new().to_string(),
            intent: DispatchIntent {
                workspace,
                session_name: "decision-restart".into(),
                caller: caller.clone(),
                agent: DispatchAgentIntent::Existing {
                    agent_id: source_binding.worker.agent_id,
                },
                prompt: "begin a fresh conversation".into(),
            },
        })
        .unwrap();
    let DaemonReply::Accepted { body: fresh, .. } = fresh else {
        panic!("the same Agent was not admitted for a fresh conversation");
    };
    assert_ne!(
        initial_continuation,
        decision_continuation(&mut client, workspace, &fresh["terminal"])
    );
    let fresh = decision_restart_responses(&mcp, "fresh");
    for id in [2, 5] {
        let denied = decision_restart_reply(&fresh, id);
        assert_eq!(denied["error"]["code"], -32603, "{denied}");
        assert!(
            denied["error"]["message"]
                .as_str()
                .unwrap()
                .contains("RevisionConflict"),
            "{denied}"
        );
    }
    assert_eq!(
        tool_text(decision_restart_reply(&fresh, 3))["decisions"],
        json!([])
    );
    let fresh_decision: UserDecision =
        serde_json::from_value(tool_text(decision_restart_reply(&fresh, 4))).unwrap();
    assert_ne!(fresh_decision.decision_id, pending.decision_id);
    assert_ne!(fresh_decision.owner.run_id, pending.owner.run_id);
    assert_eq!(
        dispatch
            .binding(fresh_decision.owner.run_id)
            .unwrap()
            .unwrap()
            .worker,
        source_binding.worker
    );
    assert_eq!(
        decisions.pending(workspace).unwrap().len(),
        if legacy { 4 } else { 2 }
    );
    assert_eq!(
        tool_text(decision_restart_reply(&fresh, 6))["delivered_to"],
        json!(caller)
    );
}

fn decision_continuation(
    client: &mut impl DaemonClient,
    workspace: WorkspaceId,
    terminal: &serde_json::Value,
) -> AgentContinuationRef {
    let terminal: usagi_core::domain::id::TerminalRef =
        serde_json::from_value(terminal.clone()).expect("dispatch returns its exact terminal");
    let reply = client
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .unwrap();
    let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
    let inventory: usagi_core::domain::agent::AgentInventory =
        serde_json::from_value(body).unwrap();
    inventory
        .runtimes
        .into_iter()
        .find(|item| item.runtime.terminal == terminal)
        .expect("the exact dispatch runtime is retained")
        .continuation
}

fn decision_daemon_command(mcp: &McpHarness, args: &[&std::ffi::OsStr]) -> Command {
    let mut command = support::daemon::usagi_command(
        mcp.home(),
        support::daemon::Channel::Local,
        mcp.workspace(),
        args,
    );
    // Match the original fixture daemon. A host login shell must not replace
    // PATH or provider settings when the successor starts its Agent.
    command
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", mcp.fixture_bin().display()),
        )
        .env("HOME", mcp.home())
        .env("SHELL", "/bin/sh")
        .env(
            usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
            "1",
        )
        .stdin(Stdio::null());
    command
}

#[allow(clippy::too_many_lines)] // One offline legacy fixture keeps owner-shard, binding, and decision migration assertions together.
fn exercise_legacy_decision_restart(
    mcp: &McpHarness,
    original: &UserDecision,
    source: &usagi_core::domain::agent::DispatchBinding,
) {
    use usagi_core::domain::user_decision::UserDecisionOwner;
    use usagi_core::infrastructure::store::dispatch::DispatchStore;

    // Emulate the old producer's durable A -> B conversation only while every
    // fixture daemon is stopped. B used a self caller and could create its own
    // owner-fenced questions; the current producer must preserve those too.
    support::daemon::reap(mcp.home());
    let source_runtime = remove_decision_anchors(mcp, source.run_id, original.owner.run_id);
    let dispatch = DispatchStore::new(mcp.data_dir().join("daemon"));
    let mut legacy_binding = source.clone();
    legacy_binding.caller = CallerRef {
        session_id: source.worker.session_id,
        agent_id: source.worker.agent_id,
    };
    dispatch.upsert_binding(legacy_binding.clone()).unwrap();
    let legacy_owner = UserDecisionOwner {
        workspace_id: original.owner.workspace_id,
        session_id: source.worker.session_id,
        caller: legacy_binding.caller,
        run_id: source.run_id,
    };
    let decisions = UserDecisionStore::new(mcp.data_dir().join("daemon"));
    let mut duplicate = original.clone();
    duplicate.decision_id = UserDecisionId::new();
    duplicate.owner = legacy_owner;
    decisions.create(duplicate.clone()).unwrap().unwrap();
    let mut legacy_only = duplicate.clone();
    legacy_only.decision_id = UserDecisionId::new();
    legacy_only.title = "Legacy-only approval".into();
    legacy_only.idempotency_key = Some("legacy-only".into());
    decisions.create(legacy_only.clone()).unwrap().unwrap();
    fs::write(mcp.home().join("legacy-decision-conversation"), "").unwrap();

    let started = decision_daemon_command(mcp, &["daemon".as_ref(), "start".as_ref()])
        .output()
        .unwrap();
    assert!(
        started.status.success(),
        "{}{}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let mut client = mcp.daemon_client();
    let reply = client
        .request(DaemonRequest::AgentInventory {
            workspace: original.owner.workspace_id,
            caller_context: None,
        })
        .unwrap();
    let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
    let inventory: usagi_core::domain::agent::AgentInventory =
        serde_json::from_value(body).unwrap();
    let target = inventory
        .resumable
        .into_iter()
        .find(|item| item.runtime_id == source_runtime && item.available)
        .and_then(|item| item.target)
        .expect("the retained legacy source is exactly resumable");
    assert!(matches!(
        client
            .request(DaemonRequest::ResumeAgent {
                operation_id: OperationId::new().to_string(),
                target,
                caller_context: None,
            })
            .unwrap(),
        DaemonReply::Accepted { .. }
    ));
    let replies = decision_restart_responses(mcp, "legacy");
    assert_eq!(
        tool_text(decision_restart_reply(&replies, 2)),
        json!(original)
    );
    let listed = tool_text(decision_restart_reply(&replies, 3));
    let listed = listed["decisions"].as_array().unwrap();
    assert_eq!(listed.len(), 3, "{listed:?}");
    for decision in [original, &duplicate, &legacy_only] {
        assert!(listed.iter().any(|listed| listed == &json!(decision)));
    }
    // If the buggy old producer created the same key under A and B, preserve
    // the most recent legacy owner's result without merging their answers.
    assert_eq!(
        tool_text(decision_restart_reply(&replies, 4)),
        json!(duplicate)
    );
    assert_eq!(
        tool_text(decision_restart_reply(&replies, 7)),
        json!(legacy_only)
    );
    assert_eq!(
        decisions
            .pending(original.owner.workspace_id)
            .unwrap()
            .len(),
        3
    );
    let fetched_answer = tool_text(decision_restart_reply(&replies, 5));
    assert_eq!(fetched_answer["status"], "resolved");
    assert_eq!(fetched_answer["owner"], json!(original.owner));
    assert_eq!(
        tool_text(decision_restart_reply(&replies, 6))["delivered_to"],
        json!(source.caller)
    );
    let reports = dispatch.inbox(&source.caller).unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(reports.iter().all(|report| {
        report.kind == usagi_core::domain::agent::InboxKind::Completed
            && report.from == source.worker
    }));
}

fn remove_decision_anchors(
    mcp: &McpHarness,
    source: OperationId,
    origin: OperationId,
) -> AgentRuntimeId {
    let mut retained_origin = false;
    let mut source_runtime = None;
    for entry in fs::read_dir(mcp.data_dir().join("daemon/shards")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let mut document: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for resource in document["resources"].as_array_mut().unwrap() {
            let Some(payload) = resource["payload"].as_str() else {
                continue;
            };
            let mut record: serde_json::Value = serde_json::from_str(payload).unwrap();
            if !record["runtime"].is_object() {
                continue;
            }
            retained_origin |= record["operation"]["operation_id"] == json!(origin);
            if record["operation"]["operation_id"] == json!(source) {
                source_runtime = Some(
                    serde_json::from_value(record["runtime"]["agent_runtime_id"].clone()).unwrap(),
                );
            }
            record
                .as_object_mut()
                .unwrap()
                .remove("user_decision_owner");
            record
                .as_object_mut()
                .unwrap()
                .remove("user_decision_owner_aliases");
            resource["payload"] = json!(serde_json::to_string(&record).unwrap());
        }
        fs::write(path, serde_json::to_vec_pretty(&document).unwrap()).unwrap();
    }
    assert!(
        retained_origin,
        "the legacy fixture must retain its exact origin"
    );
    source_runtime.expect("the legacy replacement source is retained")
}

fn install_decision_restart_fixture(mcp: &McpHarness) {
    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1 $2" = 'login status' ]; then exit 0; fi
stage=initial
for argument in "$@"; do if [ "$argument" = resume ]; then stage=resumed; fi; done
if [ "$stage" = resumed ] && [ -f "$USAGI_HOME/legacy-decision-conversation" ]; then stage=legacy; fi
if [ "$stage" = initial ] && [ -f "$USAGI_HOME/fresh-decision-conversation" ]; then stage=fresh; fi
if [ "$stage" = initial ] || [ "$stage" = fresh ]; then
  printf '{"session_id":"decision-%s-conversation","hook_event_name":"SessionStart","model":"fixture-codex"}' "$stage" | "$USAGI_E2E_USAGI" codex-session-capture || exit 8
fi
{
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"decision-restart-agent","version":"1"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  if [ "$stage" = initial ]; then
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"user_decision_request","arguments":{"title":"Pending approval","prompt":"Choose","options":[{"id":"yes","label":"Yes"}],"idempotency_key":"pending-approval"}}}'
    printf '%s\n' '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"user_decision_request","arguments":{"title":"Answered approval","prompt":"Choose","options":[{"id":"yes","label":"Yes"}],"idempotency_key":"answered-approval"}}}'
  else
    pending=$(cat "$USAGI_HOME/pending-decision-id")
    answered=$(cat "$USAGI_HOME/answered-decision-id")
    printf '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"user_decision_get","arguments":{"decision_id":"%s"}}}\n' "$pending"
    printf '%s\n' '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"user_decision_list","arguments":{}}}'
    printf '%s\n' '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"user_decision_request","arguments":{"title":"Pending approval","prompt":"Choose","options":[{"id":"yes","label":"Yes"}],"idempotency_key":"pending-approval"}}}'
    printf '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"user_decision_get","arguments":{"decision_id":"%s"}}}\n' "$answered"
    printf '{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"user_decision_ack","arguments":{"decision_id":"%s"}}}\n' "$answered"
    if [ "$stage" = legacy ]; then
      printf '%s\n' '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"user_decision_request","arguments":{"title":"Legacy-only approval","prompt":"Choose","options":[{"id":"yes","label":"Yes"}],"idempotency_key":"legacy-only"}}}'
    fi
    printf '%s\n' '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"decision worker finished"}}}'
  fi
} | "$USAGI_E2E_USAGI" mcp > "$USAGI_HOME/decision-$stage.jsonl" 2>&1
if [ "$stage" = initial ]; then
  printf '%s' '{"session_id":"decision-initial-conversation","hook_event_name":"PostToolUse"}' | "$USAGI_E2E_USAGI" agent-phase waiting || exit 9
fi
: > "$USAGI_HOME/decision-$stage.done"
if [ "$stage" = initial ]; then
  trap 'exit 0' TERM
  while :; do sleep 1; done
fi
"#,
    );
}

fn decision_restart_responses(mcp: &McpHarness, stage: &str) -> Vec<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let output_path = mcp.home().join(format!("decision-{stage}.jsonl"));
    while !mcp.home().join(format!("decision-{stage}.done")).exists() {
        assert!(
            Instant::now() < deadline,
            "{stage} MCP calls did not complete:\n{}\ndispatch:\n{}",
            fs::read_to_string(&output_path).unwrap_or_default(),
            fs::read_to_string(mcp.data_dir().join("daemon/dispatch.json")).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(25));
    }
    fs::read_to_string(output_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn decision_restart_reply(responses: &[serde_json::Value], id: u64) -> &serde_json::Value {
    responses
        .iter()
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("MCP response {id} was not returned: {responses:?}"))
}

#[allow(clippy::too_many_lines)] // One process-spanning round trip keeps every last-mile assertion visible.
fn user_decision_round_trip(multiple: bool) {
    let mcp = McpHarness::start();
    let context = json!([
        {"kind":"table", "title":"Compare", "columns":["Choice", "Cost"], "rows":[["Yes", "Low"], ["Later", "High"]]},
        {"kind":"diagram", "title":"Flow", "text":"Choose -> Deploy\n       -> Wait"}
    ]);
    let mut request_args = json!({"title":"Deploy?", "prompt":"Choose", "options":[{"id":"yes","label":"Yes"}, {"id":"later","label":"Later"}]});
    if multiple {
        request_args["options"][0]["pros"] = json!(["Fast feedback"]);
        request_args["options"][0]["cons"] = json!(["Needs follow-up"]);
        request_args["selection_mode"] = json!("multiple");
        request_args["allow_comment"] = json!(true);
        request_args["require_confirmation"] = json!(true);
        request_args["context"] = context.clone();
        request_args["selection_limits"] = json!({"min":2, "max":2});
        request_args["recommendation"] =
            json!({"option_ids":["yes", "later"], "reason":"Cover both paths"});
    }
    let executable_placeholder = "$USAGI_E2E_USAGI";
    mcp.replace_fixture_agent(
        "codex",
        &format!(
            r#"#!/bin/sh
if [ "$1 $2" = "login status" ]; then exit 0; fi
credential_excluded=false
approval_disabled=false
usagi_required=false
while [ "$#" -gt 0 ]; do
  if [ "$1" = "-c" ] && [ "$2" = 'mcp_servers.usagi.env_vars = ["USAGI_HOME", "USAGI_RUNTIME_MODE", "USAGI_WORKSPACE_ROOT", "USAGI_TRUST_ROOT"]' ]; then
    credential_excluded=true
  fi
  if [ "$1" = "-c" ] && [ "$2" = 'mcp_servers.usagi.required = true' ]; then
    usagi_required=true
  fi
  if [ "$1" = "-c" ] && [ "$2" = 'mcp_servers.usagi.default_tools_approval_mode = "approve"' ]; then
    approval_disabled=true
  fi
  shift
done
if [ "$credential_excluded" != true ] || [ "$approval_disabled" != true ] || [ "$usagi_required" != true ]; then
  printf 'unsafe, optional, or interactive Codex MCP configuration\n' >> "$USAGI_MCP_FIXTURE_LOG"
  exit 1
fi
{{
  printf '%s\n' '{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","clientInfo":{{"name":"decision-agent","version":"1"}}}}}}'
  printf '%s\n' '{{"jsonrpc":"2.0","method":"notifications/initialized"}}'
  printf '%s\n' '{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"user_decision_request","arguments":{request_args}}}}}'
  printf '%s\n' '{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"user_decision_list","arguments":{{}}}}}}'
  IFS= read -r notice || exit 1
  printf 'decision-notice:%s\n' "$notice" >> "$USAGI_MCP_FIXTURE_LOG"
  printf '%s\n' '{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"user_decision_list","arguments":{{}}}}}}'
}} | env -i PATH="$PATH" USAGI_HOME="$USAGI_HOME" USAGI_RUNTIME_MODE="$USAGI_RUNTIME_MODE" USAGI_WORKSPACE_ROOT="$USAGI_WORKSPACE_ROOT" "{executable_placeholder}" mcp >> "$USAGI_MCP_FIXTURE_LOG" 2>&1
"#,
        ),
    );

    let lifecycle: serde_json::Value = serde_json::from_slice(
        &fs::read(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap(),
    )
    .unwrap();
    let workspace: WorkspaceId =
        serde_json::from_value(lifecycle["state"]["workspace_id"].clone()).unwrap();
    let mut client = mcp.daemon_client();
    let reply = client
        .request(DaemonRequest::Dispatch {
            operation_id: OperationId::new().to_string(),
            intent: DispatchIntent {
                workspace,
                session_name: "decision-e2e".into(),
                caller: CallerRef {
                    session_id: None,
                    agent_id: AgentId::new(),
                },
                agent: DispatchAgentIntent::New {
                    runtime: AgentProfileId::new("codex").unwrap(),
                    model: ModelSelector::new("fixture-codex").unwrap(),
                },
                prompt: "request a human decision".into(),
            },
        })
        .unwrap();
    assert!(matches!(reply, DaemonReply::Accepted { .. }));
    let DaemonReply::Accepted {
        body: admission, ..
    } = reply
    else {
        unreachable!()
    };
    let inventory = match client
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .unwrap()
    {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let audit = &inventory["runtimes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["runtime"]["terminal"] == admission["terminal"])
        .unwrap()["launch_provenance"]["created"];
    assert_eq!(audit["source"], "unknown");
    assert_eq!(audit["entrypoint"], "legacy_dispatch");
    assert!(audit["caller"].is_null());
    assert!(audit["caller_operation_id"].is_null());
    assert_eq!(audit["client"]["surface"], "cli");
    assert_eq!(audit["client"]["peer_pid"], std::process::id());

    let decision_path = mcp.data_dir().join("daemon/user-decisions.json");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if fs::read(&decision_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|state| !state["decisions"][0].is_null())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "decision was not created; fixture output:\n{}\ndispatch state:\n{}",
            fs::read_to_string(mcp.fixture_log()).unwrap_or_default(),
            fs::read_to_string(mcp.data_dir().join("daemon/dispatch.json")).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(&decision_path).unwrap()).unwrap();
    let decision: UserDecision = serde_json::from_value(state["decisions"][0].clone()).unwrap();
    let decision_id: UserDecisionId = decision.decision_id;
    assert_eq!(
        serde_json::to_value(&decision.context).unwrap(),
        if multiple { context } else { json!([]) }
    );
    assert_eq!(
        decision.options[0].pros,
        if multiple {
            vec!["Fast feedback"]
        } else {
            vec![]
        }
    );
    assert_eq!(
        decision.options[0].cons,
        if multiple {
            vec!["Needs follow-up"]
        } else {
            vec![]
        }
    );
    assert_eq!(decision.allow_comment, multiple);
    assert_eq!(decision.require_confirmation, multiple);
    let answer = if multiple {
        json!({"kind":"options", "option_ids":["yes", "later"], "comment":"Only staging"})
    } else {
        json!({"kind":"option", "option_id":"yes"})
    };

    let listed = client
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::List,
            payload: json!({}),
        })
        .unwrap();
    assert!(
        matches!(listed, DaemonReply::Ok(ref body) if body["decisions"][0]["decision_id"] == json!(decision_id))
    );
    if multiple {
        assert_eq!(
            serde_json::to_value(decision.selection_limits).unwrap(),
            request_args["selection_limits"]
        );
        assert_eq!(
            serde_json::to_value(&decision.recommendation).unwrap(),
            request_args["recommendation"]
        );
        let rejected = client.request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Resolve,
            payload: json!({"decision_id":decision_id,"answer":{"kind":"options","option_ids":["yes"]}}),
        });
        assert!(matches!(rejected,
            Err(usagi_core::infrastructure::ipc::request::ClientError::Protocol(error))
                if error.code == usagi_core::infrastructure::ipc::ErrorCode::InvalidArgument));
    }
    let resolved = client
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Resolve,
            payload: json!({"decision_id": decision_id, "answer": answer}),
        })
        .unwrap();
    assert!(matches!(resolved, DaemonReply::Ok(ref body) if body["status"] == "resolved"));

    let fetched = client
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Get,
            payload: json!({"decision_id": decision_id}),
        })
        .unwrap();
    assert!(matches!(fetched, DaemonReply::Ok(ref body) if body["answer"] == answer));

    let mut cancellable = decision;
    cancellable.decision_id = UserDecisionId::new();
    cancellable.title = "Cancel me".into();
    cancellable.idempotency_key = None;
    let store = UserDecisionStore::new(mcp.data_dir().join("daemon"));
    store.create(cancellable.clone()).unwrap().unwrap();
    let cancelled = client
        .request(DaemonRequest::UserDecision {
            action: TuiUserDecisionAction::Cancel,
            payload: json!({"decision_id": cancellable.decision_id}),
        })
        .unwrap();
    assert!(matches!(cancelled, DaemonReply::Ok(ref body) if body["status"] == "cancelled"));

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let output = fs::read_to_string(mcp.fixture_log()).unwrap_or_default();
        if output.contains("decision-notice:usagi: 質問への回答が届きました")
            && output.contains("\"id\":2")
            && output.contains("\"id\":3")
            && output.contains("\"id\":4")
            && output.contains("\\\"status\\\":\\\"resolved\\\"")
            && output.contains("\\\"status\\\":\\\"pending\\\"")
            && !output.contains("OwnershipUnknown")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "decision fixture did not observe the submitted chat instruction and resolved answer:\n{output}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let durable: serde_json::Value =
        serde_json::from_slice(&fs::read(decision_path).unwrap()).unwrap();
    assert_eq!(
        durable["events"].as_array().unwrap().len(),
        1,
        "TUI inspection leaves delivery pending until the authenticated owner reads it"
    );
}

/// The Agent child is handed the **mode-neutral** data home plus the runtime
/// mode, and re-applying that mode has to land it back on the very directory
/// the daemon is using.
///
/// This is pinned in `production` because it is the only mode whose selected
/// directory *is* the base: a caller that recovers the base by stripping one
/// component from the selected directory stays correct under `local` / `dev`
/// and silently hands production the directory *above* the data home (#608).
#[test]
fn production_agent_children_reapply_the_runtime_mode_onto_the_daemon_data_home() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start_in_production();
    // production の selected directory は `$USAGI_HOME` そのもの。
    assert_eq!(mcp.data_dir(), mcp.home());

    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
printf 'data-home:%s\n' "$USAGI_HOME" >> "$USAGI_MCP_FIXTURE_LOG"
printf 'runtime-mode:%s\n' "$USAGI_RUNTIME_MODE" >> "$USAGI_MCP_FIXTURE_LOG"
printf 'credential:%s\n' "${USAGI_MCP_CALLER_CREDENTIAL-unset}" >> "$USAGI_MCP_FIXTURE_LOG"
printf 'fixture-ready\n' >> "$USAGI_MCP_FIXTURE_LOG"
while IFS= read -r line; do printf 'fixture-input:%s\n' "$line"; done
"#,
    );
    mcp.launch_caller_without_mcp();

    let log = fs::read_to_string(mcp.fixture_log()).unwrap();
    let logged = |prefix: &str| {
        log.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("the Agent child logged no {prefix} line:\n{log}"))
            .to_owned()
    };
    let child_home = PathBuf::from(logged("data-home:"));
    let child_mode = logged("runtime-mode:");
    assert_eq!(logged("credential:"), "unset");

    assert_eq!(child_mode, "production");
    // The child re-applies the announced mode to the announced home. This test
    // binary's artifact default is local, so dropping the announced
    // `production` spelling would resolve a different directory rather than
    // pass by accident.
    let resolved = usagi_core::infrastructure::paths::DataHome::new(
        &child_home,
        usagi_core::infrastructure::paths::RuntimeMode::from_env_value(
            Some(&child_mode),
            usagi_core::infrastructure::paths::DEFAULT_RUNTIME_MODE,
        ),
    )
    .selected();
    assert_eq!(resolved, mcp.data_dir());
    // And the announced home is never the directory above the data home.
    assert_ne!(
        child_home.as_path(),
        mcp.data_dir().parent().expect("the data home has a parent")
    );
}

fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "condition was not met before timeout"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One authenticated boundary covers every session-targeting MCP family.
fn production_agent_session_tools_only_reach_sessions_created_by_the_caller() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    write_session_role_catalog(&mcp, "coder", "Dispatch coder", "DISPATCH_ROLE_SECRET");
    let created = mcp.tool(
        "session_create",
        &json!({"name":"existing-top-level", "role":"coder"}),
    );
    assert!(created.get("error").is_none(), "{created}");
    let top_level = tool_text(&mcp.tool("session_list", &json!({})));
    let workspace_id: WorkspaceId =
        serde_json::from_value(top_level["workspace_id"].clone()).unwrap();
    let top_level_session: SessionId = serde_json::from_value(
        top_level["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["name"] == "existing-top-level")
            .unwrap()["session_id"]
            .clone(),
    )
    .unwrap();

    let caller_credential = mcp.launch_caller();
    mcp.restart_with_credential(&caller_credential);
    let invalid_base_ref = mcp.tool(
        "session_create",
        &json!({"name":"invalid-base-ref", "base_ref":"main"}),
    );
    assert!(
        invalid_base_ref.get("error").is_some(),
        "{invalid_base_ref}"
    );
    assert!(
        !mcp.workspace()
            .join(".usagi/sessions/invalid-base-ref")
            .exists()
    );
    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
exit 0
"#,
    );
    let list = tool_text(&mcp.tool("session_list", &json!({})));
    assert_eq!(
        list["sessions"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert_eq!(
        tool_text(&mcp.tool("session_status", &json!({})))["sessions"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
    let inventory = tool_text(&mcp.tool(
        "agent_resume_inventory",
        &json!({"workspace_id":workspace_id}),
    ));
    assert_eq!(
        inventory["runtimes"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert_eq!(
        inventory["resumable"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );

    for (tool, arguments) in [
        (
            "session_create",
            json!({"name":"existing-top-level", "role":"coder"}),
        ),
        (
            "session_dispatch",
            json!({
                "session":{"name":"existing-top-level", "role":"coder"},
                "agent":{"runtime":"codex","model":"fixture-codex"},
                "prompt":"must not enter another creator's session"
            }),
        ),
        (
            "session_delegate_brief",
            json!({
                "name":"existing-top-level",
                "role":"coder",
                "brief":"must not reuse another creator's session",
                "agent":{"runtime":"codex","model":"fixture-codex"}
            }),
        ),
        ("session_get", json!({"name":"existing-top-level"})),
        ("agent_list", json!({"session":"existing-top-level"})),
        (
            "session_prompt",
            json!({"name":"existing-top-level","prompt":"must not be delivered","mode":"queue"}),
        ),
        ("session_pr", json!({"name":"existing-top-level"})),
        ("session_remove", json!({"name":"existing-top-level"})),
    ] {
        let refused = mcp.tool(tool, &arguments);
        assert_eq!(refused["error"]["code"], -32603, "{tool}: {refused}");
        assert!(has_permission_denied(&refused), "{tool}: {refused}");
    }
    let refused_resume = mcp.tool(
        "session_resume",
        &json!({
            "target": AgentResumeTarget {
                continuation: AgentContinuationRef::new(),
                source: AgentResumeSourceId::new(),
                workspace_id,
                session_id: Some(top_level_session),
                worktree_id: WorktreeId::new(),
                runtime_id: AgentRuntimeId::new(),
                adapter_revision: 1,
            }
        }),
    );
    assert_eq!(refused_resume["error"]["code"], -32603, "{refused_resume}");
    assert!(has_permission_denied(&refused_resume), "{refused_resume}");
    assert!(
        mcp.workspace()
            .join(".usagi/sessions/existing-top-level")
            .exists()
    );
    let owned = mcp.tool(
        "session_create",
        &json!({"name":"caller-owned", "role":"coder"}),
    );
    assert!(owned.get("error").is_none(), "{owned}");
    let sessions = tool_text(&mcp.tool("session_list", &json!({})));
    let visible = sessions["sessions"].as_array().unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["name"], "caller-owned");
    assert_eq!(visible[0]["parent_session_name"], "mcp-caller");
    assert!(visible[0]["creator_continuation"].is_string());
    // The caller's parent session was created by a human, so its root
    // conversation is unknown even though this immediate creator is known.
    assert!(visible[0].get("director_continuation").is_none());
    assert!(visible[0].get("creator_agent_id").is_none());

    let dispatched = mcp.tool(
        "session_dispatch",
        &json!({
            "session":{"name":"caller-owned", "role":"coder"},
            "agent":{"runtime":"codex","model":"fixture-codex"},
            "prompt":"work in the caller-owned session"
        }),
    );
    assert!(dispatched.get("error").is_none(), "{dispatched}");
    let admission = tool_text(&dispatched);
    let agents = tool_text(&mcp.tool("agent_list", &json!({})));
    assert_eq!(agents["agents"].as_array().unwrap().len(), 1);
    assert_eq!(agents["agents"][0]["agent_id"], admission["agent_id"]);
    let provenance = &agents["agents"][0]["launch_provenance"];
    assert_eq!(provenance["created"]["source"], "mcp");
    assert_eq!(provenance["created"]["entrypoint"], "session_dispatch");
    assert_eq!(
        provenance["created"]["caller"]["agent_id"],
        tool_text(&mcp.tool("agent_peers", &json!({})))["self_agent_id"]
    );
    assert!(
        mcp.tool(
            "agent_get",
            &json!({"agent_id":admission["agent_id"].clone()}),
        )
        .get("error")
        .is_none()
    );

    let lifecycle: serde_json::Value = serde_json::from_slice(
        &fs::read(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap(),
    )
    .unwrap();
    let durable = lifecycle["state"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "caller-owned")
        .unwrap();
    assert!(durable["creator_agent_id"].is_string());
    assert_eq!(
        durable["creator_continuation"],
        visible[0]["creator_continuation"]
    );
    assert_eq!(
        durable["director_continuation"],
        visible[0]["director_continuation"]
    );
}

#[test]
fn production_peer_review_request_receives_a_correlated_cross_runtime_verdict() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let credential = mcp.launch_caller();
    mcp.restart_with_credential(&credential);
    let caller = tool_text(&mcp.tool("agent_peers", &json!({})))["self_agent_id"].clone();
    let request_id = OperationId::new();
    let verdict_id = OperationId::new();
    let review = json!({"base_sha":"a".repeat(40),"head_sha":"b".repeat(40)});
    let initialize = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"peer-reviewer","version":"1"}}});
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let read = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_messages","arguments":{"unread_only":true}}});
    let ack = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_message_ack","arguments":{"message_id":request_id}}});
    let reply = json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"agent_message","arguments":{"message_id":verdict_id,"to_agent_id":caller,"kind":"approved","body":"fixture review passed","in_reply_to":request_id,"review":review}}});
    // Wait for the actual peer wake before reading; the daemon must commit
    // the request before notifying this exact runtime. The fixture has no API key.
    mcp.replace_fixture_agent("claude", &format!(
        "#!/bin/sh\nif [ \"$1\" = auth ] && [ \"$2\" = status ]; then exit 0; fi\nIFS= read -r notice || exit 1\nprintf '%s\\n' '{initialize}' '{initialized}' '{read}' '{ack}' '{reply}' | \"$USAGI_E2E_USAGI\" mcp >> \"$USAGI_MCP_FIXTURE_LOG\"\n"
    ));
    let handoff = mcp.tool("agent_handoff", &json!({"agent":{"runtime":"claude","model":"fixture-claude"},"prompt":"await a peer review request"}));
    assert!(handoff.get("error").is_none(), "{handoff}");
    let reviewer = tool_text(&handoff)["agent_id"].clone();
    let request = mcp.tool("agent_message", &json!({"message_id":request_id,"to_agent_id":reviewer,"kind":"review_request","body":"review this diff","review":review}));
    assert!(request.get("error").is_none(), "{request}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let verdict = loop {
        let response = mcp.tool("agent_messages", &json!({"unread_only":true}));
        assert!(response.get("error").is_none(), "{response}");
        if let Some(verdict) = tool_text(&response)["messages"].as_array().unwrap().first() {
            break verdict.clone();
        }
        assert!(
            Instant::now() < deadline,
            "peer reply missing: {}",
            fs::read_to_string(mcp.fixture_log()).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(verdict["message_id"], json!(verdict_id));
    assert_eq!(verdict["from_agent_id"], reviewer);
    assert_eq!(verdict["kind"], "approved");
    assert_eq!(verdict["in_reply_to"], json!(request_id));
    assert_eq!(verdict["review"], review);
    assert!(
        mcp.tool("agent_message_ack", &json!({"message_id":verdict_id}))
            .get("error")
            .is_none()
    );
    let history = tool_text(&mcp.tool("agent_messages", &json!({})));
    assert!(
        history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|message| message["acknowledged"] == true)
    );
}

#[test]
fn production_same_session_handoff_and_messages_preserve_creator_authority() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let credential = mcp.launch_caller();
    mcp.restart_with_credential(&credential);
    let before = tool_text(&mcp.tool("agent_peers", &json!({})));
    let self_id = before["self_agent_id"].clone();
    assert_eq!(before["agents"].as_array().unwrap().len(), 1);
    assert_eq!(
        before["agents"][0]["launch_provenance"]["created"]["source"],
        "manual"
    );
    let handoff = mcp.tool(
        "agent_handoff",
        &json!({
            "agent":{"runtime":"claude","model":"fixture-claude"},
            "prompt":"review the committed diff without editing"
        }),
    );
    assert!(handoff.get("error").is_none(), "{handoff}");
    let admission = tool_text(&handoff);
    assert_eq!(admission["session"], "mcp-caller");
    assert_ne!(admission["agent_id"], self_id);
    let peers = tool_text(&mcp.tool("agent_peers", &json!({})));
    assert_eq!(peers["agents"].as_array().unwrap().len(), 2);
    let worker = peers["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|peer| peer["agent_id"] == admission["agent_id"])
        .unwrap();
    assert_eq!(worker["launch_provenance"]["created"]["source"], "mcp");
    assert_eq!(
        worker["launch_provenance"]["created"]["entrypoint"],
        "agent_handoff"
    );
    assert_eq!(
        worker["launch_provenance"]["created"]["caller"]["agent_id"],
        self_id
    );
    assert_eq!(
        tool_text(&mcp.tool("session_list", &json!({})))["sessions"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
    let denied = mcp.tool("session_get", &json!({"name":"mcp-caller"}));
    assert!(has_permission_denied(&denied), "{denied}");
    let message_id = OperationId::new();
    let request = json!({"message_id":message_id,"to_agent_id":admission["agent_id"],"kind":"review_request","body":"Review committed code only","review":{"base_sha":"a".repeat(40),"head_sha":"b".repeat(40)}});
    let sent = mcp.tool("agent_message", &request);
    assert!(sent.get("error").is_none(), "{sent}");
    assert_eq!(tool_text(&sent)["message"]["from_agent_id"], self_id);
    assert_eq!(
        tool_text(&mcp.tool("agent_message", &request)),
        tool_text(&sent)
    );
    let history = tool_text(&mcp.tool("agent_messages", &json!({"limit":1})));
    assert_eq!(history["next_cursor"], json!(message_id));
    assert_eq!(history["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        tool_text(&mcp.tool("agent_messages", &json!({"unread_only":true})))["messages"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert!(
        mcp.tool("agent_message_ack", &json!({"message_id":message_id}))
            .get("error")
            .is_some()
    );
    assert!(
        mcp.tool(
            "agent_handoff",
            &json!({"agent":{"id":self_id},"prompt":"self"})
        )
        .get("error")
        .is_some()
    );
    assert!(
        mcp.tool(
            "agent_handoff",
            &json!({"agent":{"id":admission["agent_id"]},"prompt":"duplicate"})
        )
        .get("error")
        .is_some()
    );
    assert_eq!(
        tool_text(&mcp.tool("agent_inbox", &json!({})))["messages"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
}

fn completion_fixture() -> McpHarness {
    use std::os::unix::fs::PermissionsExt as _;

    let mut mcp = McpHarness::start();
    // Keep automatic PR refresh local to this fixture.
    let gh = mcp.fixture_bin().join("gh");
    fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
    drop(mcp.launch_caller());
    mcp
}

#[test]
fn production_completion_retry_repairs_only_the_committed_pr() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = completion_fixture();
    let original = "https://github.com/fixture/report/pull/1";
    let replacement = "https://github.com/fixture/report/pull/2";

    // Refuse just the inventory write after the report has reached the inbox.
    let inventory = mcp.data_dir().join("daemon/pr-inventory.json");
    fs::create_dir(&inventory).unwrap();
    let failed = mcp.tool(
        "agent_complete",
        &json!({"summary":"done", "result":{"pr":original}}),
    );
    assert!(failed.get("error").is_some(), "{failed}");
    fs::remove_dir(&inventory).unwrap();

    // A conflicting failure must neither replace the outcome nor publish a PR.
    let conflict = tool_text(&mcp.tool("agent_fail", &json!({"summary":"conflict"})));
    assert_eq!(conflict["already_reported"], true);
    assert_eq!(
        tool_text(&mcp.tool("session_pr", &json!({})))["pr"],
        json!([])
    );

    for retry in [
        json!({"summary":"retry without result"}),
        json!({"summary":"retry with different PR", "result":{"pr":replacement}}),
    ] {
        let response = tool_text(&mcp.tool("agent_complete", &retry));
        assert_eq!(response["already_reported"], true);
        let session = tool_text(&mcp.tool("session_pr", &json!({})));
        assert_eq!(session["pr"].as_array().unwrap().len(), 1, "{session}");
        assert_eq!(session["pr"][0]["identity"], original);
    }
    let inbox = tool_text(&mcp.tool("agent_inbox", &json!({})));
    assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
    assert_eq!(inbox["messages"][0]["result"]["pr"], original);
}

#[test]
fn production_completion_retry_cannot_add_a_pr_to_a_report_without_one() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = completion_fixture();
    let first = tool_text(&mcp.tool("agent_complete", &json!({"summary":"done"})));
    assert_eq!(first["already_reported"], false);
    let retry = tool_text(&mcp.tool(
        "agent_complete",
        &json!({"summary":"retry", "result":{"pr":"https://github.com/fixture/report/pull/2"}}),
    ));
    assert_eq!(retry["already_reported"], true);
    assert_eq!(
        tool_text(&mcp.tool("session_pr", &json!({})))["pr"],
        json!([])
    );
}

#[test]
#[allow(clippy::too_many_lines)] // One process-spanning dispatch keeps completion and argv assertions together.
fn production_dispatch_worker_complete_reaches_the_caller_inbox() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let caller_credential = mcp.launch_caller();
    mcp.restart_with_credential(&caller_credential);
    write_session_role_catalog(&mcp, "coder", "Dispatch coder", "DISPATCH_ROLE_SECRET");
    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
mkdir -p artifacts
printf '%s\n' 'fixture green' > artifacts/verification.txt
printf '%s\n' '["verification.txt"]' > artifacts/.index.json
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"fixture-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"fixture completed","result":{"artifact":"verification.txt","verification":"fixture green"}}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );

    let dispatched = mcp.tool(
        "session_dispatch",
        &json!({
            "session":{"name":"mcp-worker", "role":"coder"},
            "agent":{"runtime":"codex","model":"fixture-codex"},
            "prompt":"complete through MCP"
        }),
    );
    assert!(dispatched.get("error").is_none(), "{dispatched}");
    let admission: serde_json::Value =
        serde_json::from_str(dispatched["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(admission["run_id"].is_string());
    assert!(admission["terminal"].is_object());
    let argv = wait_for_fixture_argv(
        &mcp,
        "codex",
        Some("complete through MCP"),
        "DISPATCH_ROLE_SECRET",
    );
    assert_shipping_role_argv(
        &argv,
        "coder",
        "DISPATCH_ROLE_SECRET",
        Some("complete through MCP"),
    );

    let session = tool_text(&mcp.tool("session_get", &json!({"name":"mcp-worker"})));
    assert_eq!(session["role_id"], "coder");
    assert_eq!(session["role_summary"], "Dispatch coder");
    let sessions = tool_text(&mcp.tool("session_list", &json!({})));
    let worker = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|session| session["name"] == "mcp-worker")
        .unwrap();
    assert_eq!(worker["parent_session_name"], "mcp-caller");
    assert_eq!(worker["organization_depth"], 2);
    assert_eq!(
        worker["organization_path"],
        json!(["Director", "mcp-caller", "mcp-worker"])
    );
    let lifecycle: serde_json::Value = serde_json::from_slice(
        &fs::read(support::daemon::lifecycle_state_path(&mcp.data_dir())).unwrap(),
    )
    .unwrap();
    let durable_sessions = lifecycle["state"]["sessions"].as_array().unwrap();
    let caller_id = durable_sessions
        .iter()
        .find(|session| session["name"] == "mcp-caller")
        .unwrap()["session_id"]
        .clone();
    let durable_worker = durable_sessions
        .iter()
        .find(|session| session["name"] == "mcp-worker")
        .unwrap();
    assert_eq!(durable_worker["parent_session_id"], caller_id);

    let deadline = Instant::now() + Duration::from_secs(10);
    let message = loop {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only":true}));
        assert!(inbox.get("error").is_none(), "{inbox}");
        let body: serde_json::Value =
            serde_json::from_str(inbox["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        if let Some(message) = body["messages"].as_array().and_then(|items| items.first()) {
            break message.clone();
        }
        assert!(
            Instant::now() < deadline,
            "completion did not reach caller inbox"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(message["run_id"], admission["run_id"]);
    assert_eq!(message["kind"], "completed");
    assert_eq!(message["summary"], "fixture completed");
    assert_eq!(message["result"]["commits"], json!([]));
    assert_eq!(message["result"]["changed_files"], json!([]));
    assert_eq!(message["result"]["verification"], "fixture green");
    assert_eq!(message["result"]["artifact"], "verification.txt");
    assert_eq!(
        std::fs::read_to_string(
            mcp.workspace()
                .join(".usagi/sessions/mcp-worker/artifacts/verification.txt")
        )
        .unwrap(),
        "fixture green\n"
    );
    let page = tool_text(&mcp.tool("agent_inbox", &json!({"unread_only":true,"limit":1})));
    let next_cursor = page["next_cursor"].as_u64().unwrap();
    let ack = mcp.tool("agent_inbox_ack", &json!({"cursor":next_cursor}));
    assert!(ack.get("error").is_none(), "{ack}");
    assert_eq!(tool_text(&ack)["acked_cursor"], next_cursor);
    assert_eq!(
        tool_text(&mcp.tool("agent_inbox", &json!({"unread_only":true})))["messages"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );

    for (tool, arguments) in [
        ("session_get", json!({"name":"mcp-worker"})),
        ("agent_list", json!({"session":"mcp-worker"})),
        ("agent_get", json!({"agent_id":admission["agent_id"]})),
    ] {
        let observed = mcp.tool(tool, &arguments);
        assert!(observed.get("error").is_none(), "{tool}: {observed}");
    }

    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"fixture-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_fail","arguments":{"summary":"fixture failed","error":"expected fixture error"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    let failed = mcp.tool(
        "session_dispatch",
        &json!({
            "session":{"name":"mcp-failing-worker"},
            "agent":{"runtime":"codex","model":"fixture-codex"},
            "prompt":"fail through MCP"
        }),
    );
    assert!(failed.get("error").is_none(), "{failed}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let inbox = mcp.tool("agent_inbox", &json!({}));
        let body: serde_json::Value =
            serde_json::from_str(inbox["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        if body["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["kind"] == "failed"
                    && message["summary"] == "fixture failed: expected fixture error"
            })
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "failure did not reach caller inbox"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let dispatch = fs::read_to_string(mcp.data_dir().join("daemon/dispatch.json")).unwrap();
    assert!(!dispatch.contains("DISPATCH_ROLE_SECRET"));
}

const BUILTIN_SESSION_ROLES: [&str; 6] = [
    "implementer",
    "manager",
    "planner",
    "reviewer",
    "tester",
    "worker",
];

fn director_with_reporting_leaves() -> McpHarness {
    let mut mcp = McpHarness::start();
    let director = mcp.launch_root_caller();
    let capture = mcp
        .fixture_argv()
        .into_iter()
        .find(|argv| argv.runtime == "codex")
        .expect("Director argv");
    let catalog = usagi_core::infrastructure::role_catalog::builtin_catalog();
    let id = RoleId::new("director").unwrap();
    let expected = usagi_core::domain::agent::prompt::launch_system_prompt(
        usagi_core::domain::agent::prompt::PromptScope::Root,
        Some(shipping_tool_families()),
        Some((&id, &catalog.roles[&id].instructions)),
    );
    assert_eq!(shipping_system_prompt(&capture), expected);
    mcp.restart_with_credential(&director);

    // Each Worker or Reviewer reports a distinct result from its own isolated checkout.
    mcp.replace_fixture_agent(
        "codex",
        r#"#!/bin/sh
if [ "$1" = login ] || [ "$1" = models ]; then exit 0; fi
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"done-'"${PWD##*/}"'"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    mcp
}

#[test]
fn production_manager_collects_two_workers_before_reporting_to_director() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = director_with_reporting_leaves();
    // Keep one authenticated MCP connection for the whole Manager run. Only
    // the Manager's own inbox responses can satisfy the two completion checks.
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"manager","version":"1"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_delegate_brief","arguments":{"role":"worker","name":"team-api","brief":"implement API","agent":{"runtime":"codex","model":"fixture-codex"}}}}' \
    '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"session_delegate_brief","arguments":{"role":"worker","name":"team-ui","brief":"implement UI","agent":{"runtime":"codex","model":"fixture-codex"}}}}'
  id=4
  until grep -q 'done-team-api' manager.log && grep -q 'done-team-ui' manager.log; do
    [ "$id" -lt 150 ] || exit 9
    printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"agent_inbox","arguments":{"unread_only":true}}}\n' "$id"
    id=$((id+1))
    sleep 0.1
  done
  printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"API and UI ready"}}}\n' "$id"
} | "$USAGI_E2E_USAGI" mcp > manager.log
"#,
    );

    let manager = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "team-feature",
            "role": "manager",
            "brief": "implement the feature",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    wait_until(|| {
        let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
        !page["messages"].as_array().unwrap().is_empty()
    });
    let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["run_id"], manager["run_id"]);
    assert_eq!(messages[0]["kind"], "completed");
    assert_eq!(messages[0]["summary"], "API and UI ready");
    let listed = tool_text(&mcp.tool("session_list", &json!({})));
    let visible = listed["sessions"].as_array().unwrap();
    assert_eq!(visible.len(), 1, "only the direct report is visible");
    assert_eq!(visible[0]["role_id"], "manager");

    let captures = mcp.fixture_argv();
    for (runtime, role, brief) in [
        ("claude", "manager", "implement the feature"),
        ("codex", "worker", "implement API"),
        ("codex", "worker", "implement UI"),
    ] {
        assert_delegated_role(&captures, runtime, role, brief);
    }
}

fn assert_delegated_role(captures: &[FixtureArgv], runtime: &str, role: &str, brief: &str) {
    let catalog = usagi_core::infrastructure::role_catalog::builtin_catalog();
    let policy = &catalog.roles[&RoleId::new(role).unwrap()].instructions;
    let argv = captures
        .iter()
        .find(|argv| {
            argv.runtime == runtime && argv.arguments.iter().any(|arg| arg.ends_with(brief))
        })
        .expect("the delegated brief reached the intended runtime");
    assert_shipping_role_argv(argv, role, policy, None);
}

#[test]
fn production_director_can_delegate_a_small_task_to_a_worker_without_any_role_settings() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = director_with_reporting_leaves();
    let tools = mcp.tools();
    let delegate = tools
        .iter()
        .find(|tool| tool["name"] == "session_delegate_brief")
        .unwrap();
    assert_eq!(
        delegate["inputSchema"]["properties"]["role"]["enum"],
        json!(BUILTIN_SESSION_ROLES)
    );
    let worker = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "quick-check", "brief": "check a link",
            "agent": {"runtime":"codex","model":"fixture-codex"}
        }),
    ));
    wait_until(|| {
        let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
        !page["messages"].as_array().unwrap().is_empty()
    });
    let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
    let report = &page["messages"][0];
    assert_eq!(report["run_id"], worker["run_id"]);
    assert_eq!(report["kind"], "completed");
    assert_eq!(report["summary"], "done-quick-check");
    assert_delegated_role(&mcp.fixture_argv(), "codex", "worker", "check a link");
}

#[test]
fn production_director_receives_only_its_managers_aggregate_reports() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = director_with_reporting_leaves();

    // Two Managers run the same script in separate checkouts. Each waits for
    // its own Worker's report before asking a fresh Reviewer for verification.
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
team=${PWD##*/}
{
  printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"manager","version":"1"}}}' \
    '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  id=2
  for role in worker reviewer; do
    child="$team-$role"
    printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"session_delegate_brief","arguments":{"role":"%s","name":"%s","brief":"%s","agent":{"runtime":"codex","model":"fixture-codex"}}}}\n' "$id" "$role" "$child" "$child"
    id=$((id+1))
    until grep -q "done-$child" manager.log; do
      [ "$id" -lt 150 ] || exit 9
      printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"agent_inbox","arguments":{"unread_only":true}}}\n' "$id"
      id=$((id+1))
      sleep 0.1
    done
  done
  printf '{"jsonrpc":"2.0","id":%s,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"verified-%s"}}}\n' "$id" "$team"
} | "$USAGI_E2E_USAGI" mcp > manager.log
"#,
    );
    let managers = ["backend", "frontend"].map(|team| {
        let accepted = tool_text(&mcp.tool(
            "session_delegate_brief",
            &json!({
                "name": team, "role": "manager", "brief": format!("implement {team}"),
                "agent": {"runtime":"claude","model":"fixture-claude"}
            }),
        ));
        (team, accepted["run_id"].clone())
    });
    wait_until(|| {
        let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
        page["messages"].as_array().unwrap().len() >= managers.len()
    });
    let page = tool_text(&mcp.tool("agent_inbox", &json!({})));
    let messages = page["messages"].as_array().unwrap();
    assert_eq!(messages.len(), managers.len());
    let listed = tool_text(&mcp.tool("session_list", &json!({})));
    let visible = listed["sessions"].as_array().unwrap();
    assert_eq!(visible.len(), managers.len());
    let captures = mcp.fixture_argv();
    for (team, run) in managers {
        let report = messages.iter().find(|msg| msg["run_id"] == run).unwrap();
        assert_eq!(report["kind"], "completed");
        assert_eq!(report["summary"], format!("verified-{team}"));
        assert!(
            visible
                .iter()
                .any(|s| s["name"] == team && s["role_id"] == "manager")
        );
        for (runtime, role, brief) in [
            ("claude", "manager", format!("implement {team}")),
            ("codex", "worker", format!("{team}-worker")),
            ("codex", "reviewer", format!("{team}-reviewer")),
        ] {
            assert_delegated_role(&captures, runtime, role, &brief);
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)] // End-to-end Director lifecycle scenario verifies create, implement, review, handoff, policy, sleep, and redispatch in one real daemon.
fn production_root_director_end_to_end_session_create_impl_review_and_sleep_redispatch() {
    let _guard = support::daemon::heavy_e2e_lock();

    let mut mcp = McpHarness::start();

    // Create an operator-owned session before switching to the root Director caller
    // so we can prove `session_list` and `session_sleep` never leak sibling sessions.
    let manual = mcp.tool("session_create", &json!({"name": "manual-other"}));
    assert!(manual.get("error").is_none(), "{manual}");
    let manual_sessions = tool_text(&mcp.tool("session_list", &json!({})));
    assert_eq!(manual_sessions["sessions"][0]["name"], "manual-other");
    assert!(manual_sessions["sessions"][0]["role_id"].is_null());

    let caller_credential = mcp.launch_root_caller();
    mcp.restart_with_credential(&caller_credential);

    // Root Director initialize instructions & tool list advertise orchestration tools including session_sleep
    // and the built-in session roles without any prior configuration.
    let instructions = mcp.initialize_result()["instructions"]
        .as_str()
        .expect("root Director receives instructions");
    assert!(instructions.contains("`session_delegate_brief`"));
    assert!(instructions.contains("`session_sleep`"));
    assert!(
        instructions.contains(&BUILTIN_SESSION_ROLES.join(", ")),
        "instructions must list effective session roles: {instructions}"
    );
    let tools = mcp.tools();
    let tool_names: std::collections::HashSet<String> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(tool_names.contains("session_sleep"));
    assert!(tool_names.contains("session_delegate_brief"));
    for (name, pointer) in [
        ("session_create", "/inputSchema/properties/role/enum"),
        (
            "session_delegate_brief",
            "/inputSchema/properties/role/enum",
        ),
        (
            "session_dispatch",
            "/inputSchema/properties/session/properties/role/enum",
        ),
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .expect("tool listed");
        assert_eq!(
            tool.pointer(pointer),
            Some(&json!(BUILTIN_SESSION_ROLES)),
            "{name} must advertise effective session roles"
        );
    }

    // 1. Direct session_create returns structured created_session & session_id alongside accepted operation line.
    let created = mcp.tool("session_create", &json!({"name": "impl-direct"}));
    assert!(created.get("error").is_none(), "{created}");
    let created_text = created["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        created_text.starts_with("accepted operation "),
        "{created_text}"
    );
    let created_json: serde_json::Value =
        serde_json::from_str(created_text.split_once('\n').unwrap().1).unwrap();
    assert_eq!(created_json["created_session"], "impl-direct");
    assert!(created_json["session_id"].is_string());

    let listed = tool_text(&mcp.tool("session_list", &json!({})));
    let direct = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "impl-direct")
        .expect("impl-direct listed for owning root Director");
    assert_eq!(direct["role_id"], "worker");
    assert_eq!(direct["organization_depth"], 1);
    assert_eq!(
        direct["organization_path"],
        json!(["Director", "impl-direct"])
    );

    // 2. Delegate implementation worker (`claude`) that completes, tries unauthorized
    // `session_create` (must be rejected under worker delegation.enabled=false),
    // and stays alive so we can verify live re-dispatch refusal + completed-run live
    // `session_prompt` refusal + `session_sleep` + re-dispatch.
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s' '{"session_id":"impl-brief-session","hook_event_name":"SessionStart"}' | "$USAGI_E2E_USAGI" agent-phase ready || exit 8
printf '%s\n%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"impl-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_create","arguments":{"name":"rogue-child"}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"impl ready"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
while IFS= read -r _line; do :; done
"#,
    );
    let delegated = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "impl-brief",
            "role": "worker",
            "brief": "implement feature widget",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    assert_eq!(delegated["name"], "impl-brief");
    assert!(delegated["run_id"].is_string());
    assert!(delegated["agent_id"].is_string());

    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == delegated["run_id"]
                            && msg["kind"] == "completed"
                            && msg["summary"] == "impl ready"
                    })
                })
    });
    let page = tool_text(&mcp.tool("agent_inbox", &json!({"unread_only": true})));
    let ack = mcp.tool("agent_inbox_ack", &json!({"cursor": page["next_cursor"]}));
    assert!(ack.get("error").is_none(), "{ack}");

    // Worker's unauthorized `session_create` must have been denied and no worktree created.
    let fixture_log = fs::read_to_string(mcp.fixture_log()).unwrap();
    assert!(
        fixture_log.contains("caller role is not allowed to delegate"),
        "worker session_create should be rejected by delegation policy: {fixture_log}"
    );
    assert!(!mcp.workspace().join(".usagi/sessions/rogue-child").exists());

    // 3. Re-dispatching or sending an authenticated live `session_prompt` to the already-completed
    // live worker must guide to `session_sleep` + `session_dispatch`, then `session_sleep` stops it
    // and `session_dispatch` (omitting role!) re-runs it cleanly.
    let live_prompt_after_complete = mcp.tool(
        "session_prompt",
        &json!({
            "name": "impl-brief",
            "mode": "live",
            "prompt": "start second task without sleeping"
        }),
    );
    let completed_prompt_err = live_prompt_after_complete["error"]["message"]
        .as_str()
        .expect("live session_prompt on completed delegated run must fail");
    assert!(
        completed_prompt_err.contains("RevisionConflict"),
        "{completed_prompt_err}"
    );
    assert!(
        completed_prompt_err.contains("session_sleep"),
        "{completed_prompt_err}"
    );
    assert!(
        completed_prompt_err.contains("session_dispatch"),
        "{completed_prompt_err}"
    );

    let live_redispatch = mcp.tool(
        "session_dispatch",
        &json!({
            "session": {"name": "impl-brief"},
            "agent": {"runtime": "claude", "model": "fixture-claude"},
            "prompt": "follow up while live"
        }),
    );
    let live_err = live_redispatch["error"]["message"]
        .as_str()
        .expect("live cross-session redispatch should fail");
    assert!(live_err.contains("session_prompt"), "{live_err}");
    assert!(live_err.contains("session_sleep"), "{live_err}");

    let slept = mcp.tool("session_sleep", &json!({"name": "impl-brief"}));
    assert!(slept.get("error").is_none(), "{slept}");
    let slept_body = tool_text(&slept);
    let slept_names: Vec<&str> = slept_body["sessions"]
        .as_array()
        .expect("session_sleep returns caller-scoped sessions")
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(
        slept_names.contains(&"impl-brief") && slept_names.contains(&"impl-direct"),
        "caller-owned sessions should appear in session_sleep response: {slept_body}"
    );
    assert!(
        !slept_names.contains(&"manual-other"),
        "session_sleep must never leak another caller's sessions: {slept_body}"
    );
    let sleep_other = mcp.tool("session_sleep", &json!({"name": "manual-other"}));
    assert!(
        sleep_other.get("error").is_some(),
        "authenticated caller must not be allowed to sleep another owner's session: {sleep_other}"
    );

    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"impl-worker-2","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"follow-up done"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    let redispatched = tool_text(&mcp.tool(
        "session_dispatch",
        &json!({
            "session": {"name": "impl-brief"},
            "agent": {"runtime": "claude", "model": "fixture-claude"},
            "prompt": "apply review fixes"
        }),
    ));
    assert_ne!(redispatched["run_id"], delegated["run_id"]);
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == redispatched["run_id"]
                            && msg["summary"] == "follow-up done"
                    })
                })
    });

    // 4. Built-in `reviewer` role delegation, PLUS
    // same-session peer `agent_handoff` inside the `reviewer` session (`delegation.enabled=false`).
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"reviewer-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_handoff","arguments":{"agent":{"runtime":"codex","model":"fixture-codex"},"prompt":"second opinion check"}}}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"review complete"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    let review = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "review-pass",
            "role": "reviewer",
            "brief": "review impl-brief diff",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    assert_eq!(review["name"], "review-pass");
    let review_session = tool_text(&mcp.tool("session_get", &json!({"name": "review-pass"})));
    assert_eq!(review_session["role_id"], "reviewer");

    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == review["run_id"] && msg["summary"] == "review complete"
                    })
                })
    });
    // Verify the same-session `agent_handoff` spawned a second peer agent in `review-pass`!
    let agents = tool_text(&mcp.tool("agent_list", &json!({"session": "review-pass"})));
    assert!(
        agents["agents"].as_array().unwrap().len() >= 2,
        "same-session peer agent_handoff must succeed even for non-delegating reviewer role: {agents}"
    );
}

#[test]
fn production_root_director_grandchild_wrapper_and_session_only_config() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    // Overwrite `.usagi/config.toml` with a `[session]`-only file (no `[agents]` table).
    fs::write(
        mcp.workspace().join(".usagi/config.toml"),
        "[session]\ncopy_files = [\"README.md\"]\n",
    )
    .unwrap();
    // Replace `codex` with a wrapper that spawns `usagi mcp` as a depth-2 grandchild.
    mcp.install_grandchild_mcp_wrapper("codex");
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"session-only-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"session-only ok"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );

    let caller_credential = mcp.launch_root_caller();
    mcp.restart_with_credential(&caller_credential);

    // Grandchild MCP child authenticated, `[session]`-only config preserves default allowlist,
    // and all built-in roles are available.
    let tools = mcp.tools();
    let brief_tool = tools
        .iter()
        .find(|t| t["name"] == "session_delegate_brief")
        .expect("default allowlist must remain active when [agents] is omitted");
    assert_eq!(
        brief_tool.pointer("/inputSchema/properties/role/enum"),
        Some(&json!(BUILTIN_SESSION_ROLES))
    );

    let delegated = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "session-only-child",
            "brief": "verify default allowlist",
            "agent": {"runtime": "claude", "model": "default"}
        }),
    ));
    assert_eq!(delegated["name"], "session-only-child");
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == delegated["run_id"] && msg["summary"] == "session-only ok"
                    })
                })
    });
}

#[test]
#[allow(clippy::too_many_lines)] // End-to-end Director autonomy scenarios share one live daemon harness to keep heavy E2E fast.
fn production_director_autonomy_unreported_turn_end_and_duplicate_report_signaling() {
    let _guard = support::daemon::heavy_e2e_lock();
    let mut mcp = McpHarness::start();
    let caller_credential = mcp.launch_root_caller();
    mcp.restart_with_credential(&caller_credential);

    // 1. Worker ends its 1st turn (`agent-phase ended`) without reporting, receives daemon's
    // PTY auto-reminder mentioning `agent_complete`, then calls `agent_complete` twice to verify
    // `already_reported: false` then `already_reported: true`. Also verifies delegate_brief
    // prompt wrapper explicitly names `agent_complete` / `agent_fail`.
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf 'ARGV:%s\n' "$*" >> "$USAGI_MCP_FIXTURE_LOG"
printf '%s' '{"hook_event_name":"Stop"}' | "$USAGI_E2E_USAGI" agent-phase ended || exit 8
while IFS= read -r line; do
  case "$line" in
    *agent_complete*)
      printf '%s\n%s\n%s\n%s\n' \
        '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"reminded-worker","version":"1"}}}' \
        '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
        '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"reported after reminder"}}}' \
        '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"duplicate report"}}}' \
        | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
      break
      ;;
  esac
done
"#,
    );
    let reminded = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "reminded-worker",
            "brief": "verify auto-reminder",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == reminded["run_id"]
                            && msg["kind"] == "completed"
                            && msg["summary"] == "reported after reminder"
                    })
                })
    });
    wait_until(|| {
        let log = fs::read_to_string(mcp.fixture_log()).unwrap_or_default();
        log.contains(r#"\"already_reported\":true"#)
    });
    let log = fs::read_to_string(mcp.fixture_log()).unwrap();
    assert!(
        log.contains("--permission-mode bypassPermissions"),
        "sandboxed delegated Claude worker must receive --permission-mode bypassPermissions: {log}"
    );
    assert!(
        log.contains("`agent_complete`") && log.contains("`agent_fail`"),
        "delegate_brief prompt wrapper must explicitly instruct agent_complete/agent_fail: {log}"
    );
    assert!(
        log.contains(r#"\"already_reported\":false"#)
            && log.contains(r#"\"already_reported\":true"#),
        "duplicate agent_complete must signal already_reported=true after already_reported=false: {log}"
    );

    // 2. Worker ignores the 1st reminder and emits a 2nd unreported `agent-phase ended` while staying alive:
    // daemon must commit `no_report` into Director's inbox so Director never stalls indefinitely.
    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s' '{"hook_event_name":"Stop"}' | "$USAGI_E2E_USAGI" agent-phase ended || exit 8
while IFS= read -r line; do
  case "$line" in
    *agent_complete*)
      printf '%s' '{"hook_event_name":"Stop"}' | "$USAGI_E2E_USAGI" agent-phase ended || exit 9
      break
      ;;
  esac
done
while IFS= read -r _line; do :; done
"#,
    );
    let silent = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "silent-worker",
            "brief": "ignore reporting reminder",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == silent["run_id"]
                            && msg["kind"] == "no_report"
                            && msg["summary"] == "worker ended its turn without a completion report"
                    })
                })
    });

    assert_custom_delegation_and_multiline_summary_e2e(&mut mcp, &caller_credential);
}

fn assert_custom_delegation_and_multiline_summary_e2e(
    mcp: &mut McpHarness,
    caller_credential: &str,
) {
    let advertised_roles = |mcp: &mut McpHarness| -> Vec<String> {
        let tools = mcp.tools();
        let brief_tool = tools
            .iter()
            .find(|t| t["name"] == "session_delegate_brief")
            .expect("session_delegate_brief must be listed");
        brief_tool
            .pointer("/inputSchema/properties/role/enum")
            .and_then(|v| v.as_array())
            .expect("role catalog must populate role enum")
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect()
    };

    // Explicit workspace limits narrow the Director's choices and the daemon
    // also rejects forbidden roles when a client ignores the advertised enum.
    let roles = mcp.workspace().join(".usagi/roles.toml");
    fs::write(
        &roles,
        r#"version = 1
[roles.director]
summary = "Director"
scopes = ["root"]
instructions = "Delegate planning"
[roles.director.delegation]
enabled = true
child_roles = ["planner"]
"#,
    )
    .unwrap();
    mcp.restart_with_credential(caller_credential);
    assert_eq!(advertised_roles(mcp), vec!["planner"]);
    let denied = mcp.tool(
        "session_create",
        &json!({"name":"restricted", "role":"worker"}),
    );
    assert!(
        denied["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("caller role may not delegate to role")),
        "{denied}"
    );
    assert!(!mcp.workspace().join(".usagi/sessions/restricted").exists());

    // Scoped MCP `session_list` must omit `root_agent_phase` (unscoped TUI/CLI snapshots only).
    let scoped_list = tool_text(&mcp.tool("session_list", &json!({})));
    assert!(
        scoped_list.get("root_agent_phase").is_none(),
        "scoped MCP session_list must omit root_agent_phase: {scoped_list}"
    );

    // A custom default takes precedence over the built-in worker fallback.
    fs::write(
        &roles,
        "version = 1\n[defaults]\nsession = \"qa-lead\"\n[roles.qa-lead]\nsummary = \"QA verification lead\"\nscopes = [\"session\"]\ninstructions = \"Verify quality.\"\n",
    )
    .unwrap();
    mcp.restart_with_credential(caller_credential);
    assert_eq!(
        advertised_roles(mcp),
        vec![
            "implementer",
            "manager",
            "planner",
            "qa-lead",
            "reviewer",
            "tester",
            "worker"
        ]
    );

    mcp.replace_fixture_agent(
        "claude",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then exit 0; fi
printf '%s\n%s\n%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"qa-worker","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agent_complete","arguments":{"summary":"line1\r\n\u0003\u001b[31mred\u001b[0m\nline2"}}}' \
  | "$USAGI_E2E_USAGI" mcp >> "$USAGI_MCP_FIXTURE_LOG"
"#,
    );
    let qa = tool_text(&mcp.tool(
        "session_delegate_brief",
        &json!({
            "name": "qa-custom-worker",
            "brief": "verify custom role and multiline summary",
            "agent": {"runtime": "claude", "model": "fixture-claude"}
        }),
    ));
    assert_eq!(qa["name"], "qa-custom-worker");
    let session = tool_text(&mcp.tool("session_get", &json!({"name":"qa-custom-worker"})));
    assert_eq!(session["role_id"], "qa-lead");
    wait_until(|| {
        let inbox = mcp.tool("agent_inbox", &json!({"unread_only": true}));
        inbox.get("error").is_none()
            && tool_text(&inbox)["messages"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter().any(|msg| {
                        msg["run_id"] == qa["run_id"]
                            && msg["kind"] == "completed"
                            && msg["summary"] == "line1\r\n\x03\x1b[31mred\x1b[0m\nline2"
                    })
                })
    });
}
