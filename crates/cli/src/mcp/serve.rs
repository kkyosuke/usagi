//! `usagi mcp` の stdio serve ループ。1 行 = 1 JSON-RPC 2.0 メッセージを読み、
//! `initialize` / `tools/list` / `tools/call` / `resources/list` / `resources/read` を
//! 処理して 1 行の応答を返す。
//!
//! 1 接続の lifecycle state と行単位の validation/routing を `handle_line_with_client` に閉じ込め、
//! `serve` は実 IO（stdin/stdout）の反復だけを担う。実 IO は合成ルートが注入するため、routing は
//! ユニットテストできる。`tools/call` は実装済み tool を対応する store / daemon 経路へ送り、
//! memory は接続時に固定した root の core store usecase、
//! session / agent / terminal 系は daemon client へ接続し、tool 個別または daemon のエラーを JSON-RPC エラーへ変換する。

use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use usagi_core::domain::agent::mcp_tools::McpToolFamilies;
use usagi_core::infrastructure::client::DaemonClient;
use usagi_core::infrastructure::ipc::{
    ClientError, DaemonReply, DaemonRequest, DispatchToolAction, McpCallerContext, SessionAction,
};
use usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV;
use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
use usagi_core::infrastructure::store::workspace::Storage;

use super::instructions::{self, CallerMode, InstructionsContext};
use super::protocol::{self, error_code};
use super::runtime_model::{
    ExecutableLocator, PathExecutableLocator, RuntimeModelSnapshot, WorkspaceAgentConfig,
};
use super::tool::{CallerPolicy, ToolDescriptor, ToolError, ToolRoute};
use super::tools::RegisteredTool;
use super::{resources, tools};

/// サーバが話せる MCP プロトコルバージョン。先頭が優先版である。
///
/// このサーバが実装するのは `initialize` / `ping` / `tools/*` / `resources/*` と
/// `notifications/initialized` だけで、この 3 版のいずれでも同じ形をしている。
/// 新しい版が足した機能（elicitation、structured output など）は使わないため、
/// 古い版を名乗るクライアントにも同じ tool 群をそのまま提供できる。
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// クライアントが名乗った版を話せないときに、代わりに提案する版。
const PREFERRED_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

/// Maximum JSON payload accepted from one stdio line, excluding its trailing LF.
pub const MAX_STDIO_MESSAGE_BYTES: usize = 1024 * 1024;

fn resolve_workspace_root(current_dir: PathBuf, configured_root: Option<PathBuf>) -> PathBuf {
    configured_root
        .filter(|root| !root.as_os_str().is_empty())
        .unwrap_or(current_dir)
}

fn runtime_model_snapshot(
    workspace_root: &Path,
    locator: &dyn ExecutableLocator,
) -> RuntimeModelSnapshot {
    RuntimeModelSnapshot::capture(&WorkspaceAgentConfig::read(workspace_root), locator)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServerState {
    AwaitingInitialize,
    AwaitingInitialized,
    Ready,
}

#[derive(Clone, Copy)]
struct ServerCapabilities<'a> {
    tools: &'a ServerTools<'a>,
    caller_credential: Option<&'a str>,
    memory_root: &'a Path,
}

/// One connection owns the validated registry and the schemas used by both
/// tools/list and tools/call. Runtime availability is fixed for that lifetime.
struct ServerTools<'a> {
    runtime_models: &'a RuntimeModelSnapshot,
    families: McpToolFamilies,
    session_roles: Vec<String>,
    entries: Vec<RegisteredTool>,
}

impl<'a> ServerTools<'a> {
    #[cfg(test)]
    fn new(runtime_models: &'a RuntimeModelSnapshot, families: McpToolFamilies) -> Self {
        Self::new_with_roles(runtime_models, families, Vec::new())
    }

    fn new_with_roles(
        runtime_models: &'a RuntimeModelSnapshot,
        families: McpToolFamilies,
        session_roles: Vec<String>,
    ) -> Self {
        let mut entries = tools::registry_with_families(families);
        for tool in &mut entries {
            if let Some(agent) = agent_selector_schema(runtime_models, tool.descriptor.route()) {
                tool.schema["properties"]["agent"] = agent;
            }
            if uses_runtime_schema(tool.descriptor.route()) {
                tool.schema["properties"]["runtime"] = RuntimeModelSnapshot::runtime_schema();
            }
        }
        Self {
            runtime_models,
            families,
            session_roles,
            entries,
        }
    }
}

fn canonical_or_owned(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Determines whether an authenticated MCP caller is operating in root scope.
///
/// Uses the daemon's authoritative `is_root` claim flag when available; on
/// compatibility daemons that omit it, only treats the caller as root when
/// `USAGI_WORKSPACE_ROOT` is explicitly set and resolves to the same path as
/// `store_root`.
fn infer_root_caller(
    authoritative: Option<bool>,
    store_root: &Path,
    configured_workspace_root: Option<&Path>,
) -> bool {
    if let Some(is_root) = authoritative {
        return is_root;
    }
    configured_workspace_root
        .filter(|root| !root.as_os_str().is_empty())
        .is_some_and(|workspace_root| {
            canonical_or_owned(store_root) == canonical_or_owned(workspace_root)
        })
}

/// Loads effective session-scoped role IDs in deterministic ascending order.
///
/// When serving an authenticated root caller whose resolved root role defines
/// a `delegation` policy, the advertised list mirrors the daemon's
/// `authorize_delegation` rules: `enabled = false` or empty `child_roles`
/// advertises no roles, while a root role without a `delegation` block keeps
/// all session-scoped roles. A malformed `roles.toml` logs a safe diagnostic
/// without file contents and degrades to an empty advertisement rather than
/// blocking MCP startup; the daemon remains the live fail-closed authority on
/// mutating calls.
fn load_session_roles(data_home: &Path, workspace_root: &Path, root_caller: bool) -> Vec<String> {
    let catalog =
        match usagi_core::infrastructure::role_catalog::load_effective(data_home, workspace_root) {
            Ok(catalog) => catalog,
            Err(error) => {
                usagi_core::infrastructure::error_log::ErrorLog::record_in(
                    data_home,
                    &format!(
                        "MCP startup could not load role catalog: {}",
                        error.safe_log_summary()
                    ),
                );
                return Vec::new();
            }
        };
    let root_policy = root_caller
        .then(|| {
            catalog
                .resolve(None, usagi_core::domain::role::RoleScope::Root)
                .ok()
                .flatten()
                .and_then(|id| catalog.roles.get(&id))
                .and_then(|role| role.delegation.as_ref())
        })
        .flatten();
    if let Some(policy) = root_policy {
        if !policy.enabled {
            return Vec::new();
        }
        return catalog
            .roles
            .iter()
            .filter(|(id, role)| {
                role.scopes
                    .contains(&usagi_core::domain::role::RoleScope::Session)
                    && policy.child_roles.contains(*id)
            })
            .map(|(id, _)| id.as_str().to_owned())
            .collect();
    }
    catalog
        .roles
        .iter()
        .filter(|(_, role)| {
            role.scopes
                .contains(&usagi_core::domain::role::RoleScope::Session)
        })
        .map(|(id, _)| id.as_str().to_owned())
        .collect()
}

#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=mcp_e2e
fn load_runtime_configuration(
    workspace_root: &Path,
    root_caller: bool,
) -> io::Result<(RuntimeModelSnapshot, McpToolFamilies, Vec<String>)> {
    let storage = Storage::open_default().map_err(configuration_io_error)?;
    let global = storage.load_settings().map_err(configuration_io_error)?;
    let local = WorkspaceSettingsStore::new(workspace_root)
        .load()
        .map_err(configuration_io_error)?;
    let families = McpToolFamilies::from_settings(&global.with_local(&local));
    let snapshot = runtime_model_snapshot(workspace_root, &PathExecutableLocator);
    let session_roles = load_session_roles(storage.dir(), workspace_root, root_caller);
    Ok((snapshot, families, session_roles))
}

#[allow(clippy::needless_pass_by_value)] // Result::map_err transfers ownership to this function pointer.
fn configuration_io_error(error: anyhow::Error) -> io::Error {
    io::Error::other(error.to_string())
}

/// stdin の JSON-RPC を行ごとに処理し、応答を stdout へ書く。EOF で正常終了する。
///
/// トップレベルの誤り処理: **上限内の不正入力 1 行でサーバを止めない**。非 UTF-8 は
/// parse error (`-32700`) に落とす。JSON payload は末尾 LF を除いて
/// [`MAX_STDIO_MESSAGE_BYTES`] bytes まで受け入れ、超過時は応答を生成せず fail-closed で
/// [`io::ErrorKind::InvalidData`] を返す。リクエスト単位のエラー
/// （不正 JSON・未知 method/tool・引数不正・tool 未実装）は `handle_line` が JSON-RPC
/// エラー応答に整形し、ループは継続する。
///
/// `version` は `initialize` の `serverInfo.version` に載せる配布 version（合成ルートが注入）。
///
/// # Errors
///
/// stdin の読み取り、`out` への書き込み、または入力行の上限超過時にエラーを返す。
#[cfg(test)]
fn serve(input: impl BufRead, out: &mut dyn Write, version: &str) -> io::Result<()> {
    let mut unavailable = UnavailableClient;
    serve_with_client(input, out, version, &mut unavailable)
}

/// Serves line-oriented JSON-RPC through the supplied daemon client until EOF.
/// Invalid bounded input receives a protocol error; oversized input stops the
/// server. The stdio server owns no session state and never falls back to a
/// local PTY when the client reports an error.
///
/// # Errors
///
/// Returns only stdin/stdout IO errors; daemon failures are encoded as
/// JSON-RPC responses so one failed tool call does not stop the server.
#[cfg(test)]
fn serve_with_client(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
) -> io::Result<()> {
    serve_with_client_and_memory_root(input, out, version, client, |_| Ok(None))
}

type ManualMemoryRoot = fn(&Path) -> io::Result<Option<PathBuf>>;

fn manual_memory_override(
    families: McpToolFamilies,
    root: &Path,
    resolve: ManualMemoryRoot,
) -> io::Result<Option<PathBuf>> {
    if families.memory {
        resolve(root)
    } else {
        Ok(None)
    }
}

/// Serve manual MCP, resolving the shared store only when Memory is enabled.
///
/// # Errors
///
/// Returns an error on configuration, enabled Memory migration, or stdio failure.
#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=default_serve_returns_a_structured_unavailable_error_for_session_tools
pub fn serve_with_client_and_memory_root(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    resolve: ManualMemoryRoot,
) -> io::Result<()> {
    let store_root = std::env::current_dir()?;
    let workspace_root = resolve_workspace_root(
        store_root,
        std::env::var_os(WORKSPACE_ROOT_ENV).map(PathBuf::from),
    );
    let (snapshot, families, session_roles) = load_runtime_configuration(&workspace_root, false)?;
    let memory_root = manual_memory_override(families, &workspace_root, resolve)?;
    serve_with_client_and_capabilities(
        input,
        out,
        version,
        client,
        ServerCapabilities {
            tools: &ServerTools::new_with_roles(&snapshot, families, session_roles),
            caller_credential: None,
            memory_root: memory_root.as_deref().unwrap_or(&workspace_root),
        },
    )
}

/// Authenticated caller metadata returned by the daemon's `McpChildClaim`.
#[derive(Clone, Copy, Debug)]
pub struct ClaimedMcpCaller<'a> {
    pub credential: &'a str,
    pub store_root: &'a Path,
    pub memory_root: Option<&'a Path>,
    pub is_root: Option<bool>,
}

/// Serves one daemon-claimed MCP child. The credential is held only in this
/// process's memory and is never read from or copied into its environment.
///
/// # Errors
///
/// Returns an I/O error when settings cannot be loaded or the MCP stream
/// cannot be served.
#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=mcp_e2e
pub fn serve_with_client_and_caller(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    caller_credential: &str,
) -> io::Result<()> {
    let store_root = std::env::current_dir()?;
    let configured_workspace = std::env::var_os(WORKSPACE_ROOT_ENV).map(PathBuf::from);
    let root_caller = infer_root_caller(None, &store_root, configured_workspace.as_deref());
    let workspace_root = resolve_workspace_root(store_root.clone(), configured_workspace);
    let (snapshot, families, session_roles) =
        load_runtime_configuration(&workspace_root, root_caller)?;
    serve_with_client_and_capabilities(
        input,
        out,
        version,
        client,
        ServerCapabilities {
            tools: &ServerTools::new_with_roles(&snapshot, families, session_roles),
            caller_credential: Some(caller_credential),
            memory_root: &store_root,
        },
    )
}

/// Serves one claimed MCP child with a canonical repository root for settings
/// and an optional daemon-owned, git-untracked root for cross-session memory.
///
/// Unlike manual `usagi mcp`, a claimed child never trusts `USAGI_WORKSPACE_ROOT`
/// from its environment and forces `families.memory = false` whenever the daemon
/// did not authorize a `memory_root`.
///
/// # Errors
///
/// Returns an I/O error when settings cannot be read or the stdio server fails.
#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=mcp_e2e
pub fn serve_with_client_and_caller_for_claimed_child(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    caller: ClaimedMcpCaller<'_>,
) -> io::Result<()> {
    let root_caller = caller.is_root.unwrap_or(false);
    let (snapshot, families, session_roles) =
        load_runtime_configuration(caller.store_root, root_caller)?;
    let families = apply_claimed_memory_policy(families, caller.memory_root.is_some());
    serve_with_client_and_capabilities(
        input,
        out,
        version,
        client,
        ServerCapabilities {
            tools: &ServerTools::new_with_roles(&snapshot, families, session_roles),
            caller_credential: Some(caller.credential),
            // When `memory_root` is `None`, `families.memory` is forced false so
            // no memory tool is registered or dispatchable.
            memory_root: caller.memory_root.unwrap_or(caller.store_root),
        },
    )
}

fn apply_claimed_memory_policy(
    mut families: McpToolFamilies,
    memory_enabled: bool,
) -> McpToolFamilies {
    if !memory_enabled {
        families.memory = false;
    }
    families
}

/// As [`serve_with_client`], with a pre-captured runtime/model snapshot.
/// This is the injection seam for embeddings and deterministic tests.
///
/// # Errors
///
/// Returns stdin/stdout IO errors; protocol and validation errors remain MCP
/// responses so serving continues.
#[cfg(test)]
fn serve_with_client_and_snapshot(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    snapshot: &RuntimeModelSnapshot,
) -> io::Result<()> {
    serve_with_client_and_features(
        input,
        out,
        version,
        client,
        snapshot,
        McpToolFamilies::all(),
    )
}

/// As [`serve_with_client_and_snapshot`], with feature availability captured for
/// the same server lifetime. Disabled families are absent from both
/// `tools/list` and `tools/call`.
///
/// # Errors
///
/// Returns stdin/stdout IO errors; protocol and validation errors remain MCP
/// responses so serving continues.
#[cfg(test)]
fn serve_with_client_and_features(
    input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    snapshot: &RuntimeModelSnapshot,
    families: McpToolFamilies,
) -> io::Result<()> {
    let store_root = std::env::current_dir()?;
    serve_with_client_and_capabilities(
        input,
        out,
        version,
        client,
        ServerCapabilities {
            tools: &ServerTools::new(snapshot, families),
            caller_credential: None,
            memory_root: &store_root,
        },
    )
}

fn serve_with_client_and_capabilities(
    mut input: impl BufRead,
    out: &mut dyn Write,
    version: &str,
    client: &mut dyn DaemonClient,
    capabilities: ServerCapabilities<'_>,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(MAX_STDIO_MESSAGE_BYTES + 1);
    let mut state = ServerState::AwaitingInitialize;
    loop {
        buf.clear();
        if read_bounded_line(&mut input, &mut buf)? == 0 {
            return Ok(()); // EOF
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            writeln!(
                out,
                "{}",
                protocol::error(Value::Null, error_code::PARSE_ERROR, "parse error")
            )?;
            continue;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(response) =
            handle_line_with_client(line, version, client, capabilities, &mut state)
        {
            writeln!(out, "{response}")?;
        }
    }
}

/// Read one LF-delimited message without allowing the destination to grow beyond
/// the payload limit plus the delimiter. Oversize input is not drained: the stdio
/// connection is closed by the caller so no unbounded work follows rejection.
fn read_bounded_line(input: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<usize> {
    let mut bounded = (&mut *input).take((MAX_STDIO_MESSAGE_BYTES + 1) as u64);
    let read = bounded.read_until(b'\n', buf)?;
    let has_lf = buf.last() == Some(&b'\n');
    if read > MAX_STDIO_MESSAGE_BYTES && !has_lf {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("MCP stdio message exceeds {MAX_STDIO_MESSAGE_BYTES} byte limit"),
        ));
    }
    Ok(read)
}

#[cfg(test)]
struct UnavailableClient;
#[cfg(test)]
impl DaemonClient for UnavailableClient {
    fn request(&mut self, _request: DaemonRequest) -> Result<DaemonReply, ClientError> {
        Err(ClientError::Unavailable(
            "managed daemon client is not configured".into(),
        ))
    }
}

/// 1 リクエスト行を処理して応答文字列を返す。通知（`id` 無し）は `None`。
#[cfg(test)]
fn handle_line(line: &str, version: &str) -> Option<String> {
    let mut unavailable = UnavailableClient;
    let mut state = ServerState::Ready;
    handle_line_with_client(
        line,
        version,
        &mut unavailable,
        ServerCapabilities {
            tools: &ServerTools::new(&RuntimeModelSnapshot::default(), McpToolFamilies::all()),
            caller_credential: None,
            memory_root: Path::new("."),
        },
        &mut state,
    )
}

fn handle_line_with_client(
    line: &str,
    version: &str,
    client: &mut dyn DaemonClient,
    capabilities: ServerCapabilities<'_>,
    state: &mut ServerState,
) -> Option<String> {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return Some(
            protocol::error(Value::Null, error_code::PARSE_ERROR, "parse error").to_string(),
        );
    };
    let Some(object) = request.as_object() else {
        return Some(
            protocol::error(Value::Null, error_code::INVALID_REQUEST, "invalid request")
                .to_string(),
        );
    };
    let is_notification = !object.contains_key("id");
    let response_id = match object.get("id") {
        Some(id) if valid_id(id) => id.clone(),
        Some(_) | None => Value::Null,
    };
    let invalid = |code, message: &str| {
        (!is_notification).then(|| protocol::error(response_id.clone(), code, message).to_string())
    };

    if object.get("jsonrpc") != Some(&Value::String(protocol::VERSION.to_owned())) {
        return invalid(error_code::INVALID_REQUEST, "jsonrpc must be \"2.0\"");
    }
    if object.contains_key("id") && !valid_id(&object["id"]) {
        return invalid(
            error_code::INVALID_REQUEST,
            "id must be a string or integer",
        );
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return invalid(error_code::INVALID_REQUEST, "method must be a string");
    };
    if object
        .get("params")
        .is_some_and(|params| !params.is_object())
    {
        return invalid(error_code::INVALID_PARAMS, "params must be an object");
    }

    if is_notification {
        handle_notification(method, state);
        return None;
    }

    Some(
        respond(
            method,
            response_id,
            object.get("params"),
            version,
            client,
            capabilities,
            state,
        )
        .to_string(),
    )
}

fn valid_id(id: &Value) -> bool {
    id.is_string() || id.as_i64().is_some() || id.as_u64().is_some()
}

fn handle_notification(method: &str, state: &mut ServerState) {
    if method == "notifications/initialized" && *state == ServerState::AwaitingInitialized {
        *state = ServerState::Ready;
    }
}

/// method 別に応答 `Value` を組み立てる。
fn respond(
    method: &str,
    id: Value,
    params: Option<&Value>,
    version: &str,
    client: &mut dyn DaemonClient,
    capabilities: ServerCapabilities<'_>,
    state: &mut ServerState,
) -> Value {
    if method == "initialize" {
        if *state != ServerState::AwaitingInitialize {
            return protocol::error(
                id,
                error_code::INVALID_REQUEST,
                "initialize is only allowed once at connection start",
            );
        }
        return match initialize_result(params, version, capabilities) {
            Ok(result) => {
                *state = ServerState::AwaitingInitialized;
                protocol::success(id, result)
            }
            Err(message) => protocol::error(id, error_code::INVALID_PARAMS, message),
        };
    }
    if method == "notifications/initialized" {
        return protocol::error(
            id,
            error_code::INVALID_REQUEST,
            "notifications/initialized must be a notification",
        );
    }
    if method != "ping" && *state != ServerState::Ready {
        return protocol::error(id, error_code::INVALID_REQUEST, "server is not initialized");
    }
    match method {
        "ping" => protocol::success(id, json!({})),
        "tools/list" => protocol::success(id, tools_list_result(capabilities.tools)),
        "tools/call" => tools_call(id, params, client, capabilities),
        "resources/list" => protocol::success(id, resources::list_result()),
        "resources/read" => resources_read(id, params),
        other => protocol::error(
            id,
            error_code::METHOD_NOT_FOUND,
            &format!("method not found: {other}"),
        ),
    }
}

/// `initialize` の結果（プロトコル版・capabilities・serverInfo・instructions）。
fn initialize_result(
    params: Option<&Value>,
    version: &str,
    capabilities: ServerCapabilities<'_>,
) -> Result<Value, &'static str> {
    let Some(protocol_version) = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str)
    else {
        return Err("missing protocolVersion");
    };
    // MCP は「話せない版を名乗られたら、話せる版を返す」ことを求めており、
    // 拒否は求めていない。ここで落とすと、まだ 2024-11-05 を送るクライアントが
    // 接続できず、tool を 1 つも使えないまま終わる。
    let negotiated = SUPPORTED_PROTOCOL_VERSIONS
        .iter()
        .find(|supported| **supported == protocol_version)
        .copied()
        .unwrap_or(PREFERRED_PROTOCOL_VERSION);
    let caller_mode = if capabilities.caller_credential.is_some() {
        CallerMode::AuthenticatedAgent
    } else {
        CallerMode::Manual
    };
    let instructions = instructions::build(InstructionsContext {
        families: capabilities.tools.families,
        can_create_agent: capabilities.tools.runtime_models.can_create_agent(),
        caller_mode,
        session_roles: &capabilities.tools.session_roles,
    });
    Ok(json!({
        "protocolVersion": negotiated,
        "capabilities": { "tools": {}, "resources": {} },
        "serverInfo": { "name": "usagi", "version": version },
        "instructions": instructions,
    }))
}

/// Enriches the advertised `role` field on `tools/list` with the live effective
/// session role catalog (or omission guidance when no roles are advertised).
///
/// Validation on `tools/call` keeps the static string schema so edits to
/// `roles.toml` take effect immediately on daemon calls without requiring an
/// MCP reconnect.
fn apply_session_role_schema(schema: &mut Value, route: ToolRoute, session_roles: &[String]) {
    let pointer = match route {
        ToolRoute::Session(SessionAction::Create | SessionAction::DelegateBrief) => {
            "/properties/role"
        }
        ToolRoute::Dispatch(DispatchToolAction::Dispatch) => "/properties/session/properties/role",
        _ => return,
    };
    let Some(role_schema) = schema.pointer_mut(pointer).and_then(Value::as_object_mut) else {
        return;
    };
    if session_roles.is_empty() {
        role_schema.insert(
            "description".to_owned(),
            json!(
                "Optional session role ID. No session roles are currently advertised. Omitting this field does not override delegation restrictions."
            ),
        );
    } else {
        role_schema.insert("enum".to_owned(), json!(session_roles));
        let candidates =
            instructions::inline_role_ids(session_roles).unwrap_or_else(|| "see enum".to_owned());
        role_schema.insert(
            "description".to_owned(),
            json!(format!(
                "Optional session role ID ({candidates}). Omit to keep an existing role or use the default on creation. Delegation restrictions still apply."
            )),
        );
    }
}

/// `tools/list` の結果（全 tool の name / description / inputSchema）。
fn tools_list_result(tools: &ServerTools<'_>) -> Value {
    let listed: Vec<Value> = tools
        .entries
        .iter()
        .filter(|tool| tool_is_available(tools.runtime_models, tool.descriptor.route()))
        .map(|tool| {
            let mut schema = tool.schema.clone();
            apply_session_role_schema(&mut schema, tool.descriptor.route(), &tools.session_roles);
            json!({
                "name": tool.descriptor.name(),
                "description": tool.descriptor.description(),
                "inputSchema": schema,
            })
        })
        .collect();
    json!({ "tools": listed })
}

/// `tools/call` を処理する。実装済み tool を store / daemon 経路へ送り、未実装 tool と
/// daemon の protocol error は JSON-RPC エラーとして返す。
fn tools_call(
    id: Value,
    params: Option<&Value>,
    client: &mut dyn DaemonClient,
    capabilities: ServerCapabilities<'_>,
) -> Value {
    let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
        return protocol::error(id, error_code::INVALID_PARAMS, "missing tool name");
    };
    if params
        .and_then(|params| params.get("arguments"))
        .is_some_and(|arguments| !arguments.is_object())
    {
        return protocol::error(
            id,
            error_code::INVALID_PARAMS,
            "arguments must be an object",
        );
    }
    let mut arguments = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let tools = capabilities.tools;
    let snapshot = tools.runtime_models;
    let Some(prepared) = tools
        .entries
        .iter()
        .find(|tool| tool.descriptor.name() == name)
    else {
        return protocol::error(
            id,
            error_code::METHOD_NOT_FOUND,
            &format!("unknown tool: {name}"),
        );
    };
    let descriptor = &prepared.descriptor;
    if !tool_is_available(snapshot, descriptor.route()) {
        return protocol::error(
            id,
            error_code::METHOD_NOT_FOUND,
            &format!(
                "{} is unavailable because no configured runtime is executable",
                descriptor.name()
            ),
        );
    }
    if let Some(agent) = arguments.get("agent")
        && let Err(message) = validate_agent_selector(snapshot, descriptor.route(), agent)
    {
        return protocol::error(id, error_code::INVALID_PARAMS, &message);
    }
    if let Err(ToolError::InvalidParams(message)) =
        descriptor.validate(&arguments, &prepared.schema)
    {
        return protocol::error(id, error_code::INVALID_PARAMS, &message);
    }
    if matches!(
        descriptor.route(),
        ToolRoute::Session(SessionAction::Create | SessionAction::DelegateBrief)
    ) && let Err(message) = validate_session_source_arguments(
        &arguments,
        descriptor.route() == ToolRoute::Session(SessionAction::Create),
    ) {
        return protocol::error(id, error_code::INVALID_PARAMS, message);
    }
    apply_caller_policy(
        descriptor.caller_policy(),
        &mut arguments,
        capabilities.caller_credential,
    );
    if uses_runtime_schema(descriptor.route())
        && let Err(message) = snapshot.normalize_legacy_agent(&mut arguments)
    {
        return protocol::error(id, error_code::INVALID_PARAMS, &message);
    }
    execute_tool(
        id,
        descriptor,
        arguments,
        client,
        capabilities.caller_credential,
        capabilities.memory_root,
    )
}

fn validate_session_source_arguments(
    arguments: &Value,
    require_identifier: bool,
) -> Result<(), &'static str> {
    use usagi_core::domain::github_source::{GitHubSourceKind, GitHubSourceRef};
    use usagi_core::domain::session_lifecycle::validate_session_name;

    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let pr = arguments
        .get("pr")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let issue = arguments
        .get("issue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let has_base_ref = arguments
        .get("base_ref")
        .is_some_and(|value| !value.is_null());

    if let Some(name) = name {
        validate_session_name(name).map_err(|_| "name must be a valid session name")?;
    }
    if pr.is_some() && issue.is_some() {
        return Err("pr and issue cannot both be specified");
    }
    if pr.is_some() && has_base_ref {
        return Err("base_ref cannot be combined with pr");
    }
    if let Some(raw) = pr {
        GitHubSourceRef::parse(GitHubSourceKind::PullRequest, raw)
            .map_err(|_| "pr must be a valid GitHub PR number or URL")?;
    }
    if let Some(raw) = issue {
        GitHubSourceRef::parse(GitHubSourceKind::Issue, raw)
            .map_err(|_| "issue must be a valid GitHub Issue number or URL")?;
    }
    if require_identifier && name.is_none() && pr.is_none() && issue.is_none() {
        return Err("one of name, pr, or issue is required");
    }
    Ok(())
}

fn execute_tool(
    id: Value,
    descriptor: &ToolDescriptor,
    arguments: Value,
    client: &mut dyn DaemonClient,
    caller_credential: Option<&str>,
    store_root: &Path,
) -> Value {
    match descriptor.route() {
        ToolRoute::AgentInventory => {
            let Some(workspace) = exact_workspace_id(&arguments) else {
                return protocol::error(
                    id,
                    error_code::INVALID_PARAMS,
                    "workspace_id must be a canonical resource ID",
                );
            };
            daemon_body_response(
                id,
                client.request(DaemonRequest::AgentInventory {
                    workspace,
                    caller_context: caller_credential.map(|credential| McpCallerContext {
                        credential: credential.to_owned(),
                    }),
                }),
            )
        }
        ToolRoute::AgentResume => {
            let operation_id = usagi_core::domain::id::OperationId::new().as_str();
            let Some(target) = arguments.get("target").cloned() else {
                return protocol::error(
                    id,
                    error_code::INVALID_PARAMS,
                    "target must be an exact Agent resume target",
                );
            };
            let Ok(target) = serde_json::from_value(target) else {
                return protocol::error(
                    id,
                    error_code::INVALID_PARAMS,
                    "target must be an exact Agent resume target",
                );
            };
            let caller_context = caller_credential.map(|credential| McpCallerContext {
                credential: credential.to_owned(),
            });
            let request = if let Some(prompt) = arguments.get("headless_prompt") {
                let Some(prompt) = prompt
                    .as_str()
                    .filter(|prompt| !prompt.trim().is_empty() && !prompt.contains('\0'))
                else {
                    return protocol::error(
                        id,
                        error_code::INVALID_PARAMS,
                        "headless_prompt must be a non-empty string without NUL",
                    );
                };
                DaemonRequest::ResumeAgentHeadless {
                    operation_id,
                    target,
                    prompt: prompt.to_owned(),
                    caller_context,
                }
            } else {
                DaemonRequest::ResumeAgent {
                    operation_id,
                    target,
                    caller_context,
                }
            };
            daemon_body_response(id, client.request(request))
        }
        ToolRoute::Session(action) => {
            let operation_id = usagi_core::domain::id::OperationId::new().as_str();
            session_tool_response(
                id,
                client.request(DaemonRequest::Session {
                    action,
                    operation_id,
                    payload: arguments,
                }),
            )
        }
        ToolRoute::Dispatch(action) => {
            let operation_id = usagi_core::domain::id::OperationId::new().as_str();
            daemon_body_response(
                id,
                client.request(DaemonRequest::DispatchTool {
                    action,
                    operation_id,
                    payload: arguments,
                    caller_context: caller_credential.map(|credential| McpCallerContext {
                        credential: credential.to_owned(),
                    }),
                }),
            )
        }
        ToolRoute::Store(_) => store_tool_call(id, descriptor, &arguments, store_root),
    }
}

/// The live `agent` selector schema this tool advertises, if it takes one.
///
/// `session_dispatch` targets an existing session, so it may name an Agent that
/// already belongs to it. `session_delegate_brief` creates the session it
/// dispatches into, so it advertises only the new-agent branches: an `agent.id`
/// there can never pass the daemon's ownership check, and rejecting it at the
/// schema keeps the composite operation from ever starting.
fn agent_selector_schema(snapshot: &RuntimeModelSnapshot, route: ToolRoute) -> Option<Value> {
    match route {
        ToolRoute::Dispatch(DispatchToolAction::Dispatch | DispatchToolAction::AgentHandoff) => {
            Some(snapshot.agent_schema())
        }
        ToolRoute::Session(SessionAction::DelegateBrief) => Some(snapshot.new_agent_schema()),
        _ => None,
    }
}

fn validate_agent_selector(
    snapshot: &RuntimeModelSnapshot,
    route: ToolRoute,
    agent: &Value,
) -> Result<(), String> {
    match route {
        ToolRoute::Session(SessionAction::DelegateBrief) => snapshot.validate_new_agent(agent),
        ToolRoute::Dispatch(DispatchToolAction::Dispatch | DispatchToolAction::AgentHandoff) => {
            snapshot.validate_agent(agent)
        }
        _ => Ok(()),
    }
}

fn tool_is_available(snapshot: &RuntimeModelSnapshot, route: ToolRoute) -> bool {
    !matches!(route, ToolRoute::Session(SessionAction::DelegateBrief))
        || snapshot.can_create_agent()
}

fn uses_runtime_schema(route: ToolRoute) -> bool {
    matches!(route, ToolRoute::Session(SessionAction::Create))
}

fn exact_workspace_id(arguments: &Value) -> Option<usagi_core::domain::id::WorkspaceId> {
    arguments
        .get("workspace_id")
        .and_then(Value::as_str)
        .and_then(|value| usagi_core::domain::id::WorkspaceId::parse(value).ok())
}

/// Renders one session-tool reply: an acceptance, a body, or an error that keeps
/// the daemon's machine-readable detail.
fn session_tool_response(id: Value, reply: Result<DaemonReply, ClientError>) -> Value {
    match reply {
        Ok(DaemonReply::Accepted {
            operation_id,
            revision,
            body,
        }) => {
            let summary = format!("accepted operation {operation_id} (revision {revision})");
            let text = if let Some(created_session) =
                body.get("created_session").and_then(Value::as_str)
            {
                let mut detail = serde_json::Map::new();
                detail.insert("created_session".to_owned(), json!(created_session));
                if let Some(session_id) = body
                    .get("sessions")
                    .and_then(Value::as_array)
                    .and_then(|sessions| {
                        sessions
                            .iter()
                            .find(|session| {
                                session.get("name").and_then(Value::as_str) == Some(created_session)
                            })
                            .and_then(|session| session.get("session_id"))
                    })
                    .cloned()
                {
                    detail.insert("session_id".to_owned(), session_id);
                }
                if let Some(source) = body.get("source").cloned() {
                    detail.insert("source".to_owned(), source);
                }
                format!("{summary}\n{}", Value::Object(detail))
            } else {
                summary
            };
            protocol::success(id, json!({"content":[{"type":"text","text":text}]}))
        }
        Ok(DaemonReply::Ok(value)) => protocol::success(
            id,
            json!({"content":[{"type":"text","text":value.to_string()}]}),
        ),
        Err(error) => protocol::error_with_data(
            id,
            error_code::INTERNAL_ERROR,
            &error.to_string(),
            daemon_error_data(&error),
        ),
    }
}

/// The daemon's machine-readable error detail, plus the side effect it reports,
/// as JSON-RPC `error.data`.
///
/// A message alone cannot tell a caller what to do next when a composite
/// operation failed part-way. `session_delegate_brief` is the case that needs it:
/// whether the session it created was rolled back decides whether the caller
/// retries or reconciles.
fn daemon_error_data(error: &ClientError) -> Option<Value> {
    let ClientError::Protocol(error) = error else {
        return None;
    };
    let details = error.details.clone()?;
    Some(json!({
        "side_effect": error.side_effect,
        "details": details,
    }))
}

fn daemon_body_response(id: Value, reply: Result<DaemonReply, ClientError>) -> Value {
    match reply {
        Ok(DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body)) => protocol::success(
            id,
            json!({"content":[{"type":"text","text":body.to_string()}]}),
        ),
        Err(error) => protocol::error(id, error_code::INTERNAL_ERROR, &error.to_string()),
    }
}

fn store_tool_call(
    id: Value,
    descriptor: &ToolDescriptor,
    arguments: &Value,
    store_root: &Path,
) -> Value {
    match descriptor.call_store(arguments, store_root) {
        Ok(result) => protocol::success(
            id,
            json!({"content":[{"type":"text","text":result}], "isError": false}),
        ),
        Err(ToolError::InvalidParams(message)) => {
            protocol::error(id, error_code::INVALID_PARAMS, &message)
        }
        Err(ToolError::Execution(message)) => {
            protocol::error(id, error_code::INTERNAL_ERROR, &message)
        }
        Err(ToolError::Unimplemented(name)) => protocol::error(
            id,
            error_code::INTERNAL_ERROR,
            &format!("tool not yet implemented: {name}"),
        ),
    }
}

#[cfg(test)]
fn normalize_caller_credential(credential: Option<String>) -> Option<String> {
    match credential {
        Some(credential) if !credential.is_empty() => Some(credential),
        Some(_) | None => None,
    }
}

fn apply_caller_policy(
    policy: CallerPolicy,
    arguments: &mut Value,
    caller_credential: Option<&str>,
) {
    if policy == CallerPolicy::SessionCredential {
        match caller_credential {
            Some(credential) => {
                arguments["_caller_credential"] = Value::String(credential.to_owned());
            }
            None => {
                arguments
                    .as_object_mut()
                    .and_then(|object| object.remove("_caller_credential"));
            }
        }
    }
}

/// `resources/read` を処理する。`uri` を取り出して resource レジストリを引き、本文を
/// `contents` に包んで返す。`uri` 欠落は `INVALID_PARAMS`、未知 URI は resource が無い旨の
/// `INVALID_PARAMS` を返す。
fn resources_read(id: Value, params: Option<&Value>) -> Value {
    let Some(uri) = params.and_then(|p| p.get("uri")).and_then(Value::as_str) else {
        return protocol::error(id, error_code::INVALID_PARAMS, "missing resource uri");
    };
    match resources::read_result(uri) {
        Some(result) => protocol::success(id, result),
        None => protocol::error(
            id,
            error_code::INVALID_PARAMS,
            &format!("unknown resource: {uri}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_STDIO_MESSAGE_BYTES, PREFERRED_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS,
        ServerCapabilities, ServerState, ServerTools, agent_selector_schema, apply_caller_policy,
        apply_claimed_memory_policy, configuration_io_error, daemon_error_data, execute_tool,
        handle_line, handle_line_with_client, normalize_caller_credential, read_bounded_line,
        resolve_workspace_root, runtime_model_snapshot, serve, serve_with_client_and_caller,
        serve_with_client_and_features, serve_with_client_and_snapshot, session_tool_response,
        tools_call, tools_list_result,
    };

    #[test]
    fn disabled_manual_memory_skips_migration_even_if_the_store_is_unavailable() {
        let failed_migration: super::ManualMemoryRoot =
            |_| Err(std::io::Error::other("migration failed"));
        let root = Path::new("workspace");
        let disabled = McpToolFamilies { memory: false };
        assert!(
            super::manual_memory_override(disabled, root, failed_migration)
                .unwrap()
                .is_none()
        );
        assert!(
            super::manual_memory_override(McpToolFamilies::all(), root, failed_migration).is_err()
        );
        let resolved = super::manual_memory_override(McpToolFamilies::all(), root, |path| {
            Ok(Some(path.join("shared")))
        })
        .unwrap();
        assert_eq!(resolved, Some(root.join("shared")));
    }

    #[test]
    fn claimed_memory_policy_forces_memory_off_when_daemon_omits_memory_root() {
        let all = McpToolFamilies::all();
        assert!(apply_claimed_memory_policy(all, true).memory);
        let disabled = apply_claimed_memory_policy(all, false);
        assert!(!disabled.memory);
    }
    use crate::mcp::runtime_model::{
        ExecutableLocator, RuntimeModelSnapshot, WorkspaceAgentConfig,
    };
    use crate::mcp::tool::{CallerPolicy, Tool, ToolDescriptor, ToolError, ToolRoute};
    use crate::mcp::tools::registry;
    use serde_json::Value;
    use std::io::{BufReader, Cursor, ErrorKind, Write};
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;
    use usagi_core::domain::agent::mcp_tools::McpToolFamilies;
    use usagi_core::infrastructure::client::DaemonClient;
    use usagi_core::infrastructure::ipc::{ClientError, DaemonReply, DaemonRequest};

    struct RecordingClient {
        reply: Result<DaemonReply, ClientError>,
        requests: Vec<DaemonRequest>,
    }

    struct ErrorTool(fn() -> ToolError);
    impl Tool for ErrorTool {
        fn name(&self) -> &'static str {
            "error_fixture"
        }

        fn description(&self) -> &'static str {
            "error mapping fixture"
        }

        fn input_schema(&self) -> &'static str {
            r#"{"type":"object","properties":{}}"#
        }

        fn call(&self, _params: &str, _store_root: &Path) -> Result<String, ToolError> {
            Err((self.0)())
        }
    }

    struct FakeServeLocator(&'static [&'static str]);
    impl ExecutableLocator for FakeServeLocator {
        fn is_available(&self, executable: &str) -> bool {
            self.0.contains(&executable)
        }
    }
    impl DaemonClient for RecordingClient {
        fn request(&mut self, request: DaemonRequest) -> Result<DaemonReply, ClientError> {
            self.requests.push(request);
            self.reply.clone()
        }
    }

    #[test]
    fn configuration_failure_keeps_its_message_at_the_stdio_boundary() {
        let error = configuration_io_error(anyhow::anyhow!("workspace settings are malformed"));
        assert_eq!(error.kind(), ErrorKind::Other);
        assert_eq!(error.to_string(), "workspace settings are malformed");
    }

    /// 1 行を処理して応答 `Value` を得る（通知は `None`）。
    fn call(line: &str) -> Option<Value> {
        handle_line(line, "9.9.9").map(|s| serde_json::from_str(&s).unwrap())
    }

    fn valid_arguments(name: &str, snapshot: &RuntimeModelSnapshot) -> Value {
        fn value(schema: &Value) -> Value {
            if let Some(value) = schema.get("const") {
                return value.clone();
            }
            if let Some(value) = schema
                .get("enum")
                .and_then(Value::as_array)
                .and_then(|values| values.first())
            {
                return value.clone();
            }
            if let Some(schema) = schema
                .get("oneOf")
                .and_then(Value::as_array)
                .and_then(|schemas| schemas.first())
            {
                return value(schema);
            }
            match schema.get("type").and_then(Value::as_str) {
                Some("object") => {
                    let mut result = serde_json::Map::new();
                    let properties = schema["properties"].as_object().unwrap();
                    for key in schema
                        .get("required")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        result.insert(key.to_owned(), value(&properties[key]));
                    }
                    Value::Object(result)
                }
                Some("array") => serde_json::json!([]),
                Some("string") => serde_json::json!("value"),
                Some("integer") => schema
                    .get("minimum")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!(0)),
                Some("number") => serde_json::json!(0),
                Some("boolean") => serde_json::json!(false),
                _ => Value::Null,
            }
        }

        // Exercise the generic fixture builder's branches even when no current
        // required field uses these schema types.
        assert_eq!(value(&serde_json::json!({"type":"number"})), 0);
        assert_eq!(value(&serde_json::json!({"type":"boolean"})), false);
        assert_eq!(value(&serde_json::json!({})), Value::Null);

        let tools = ServerTools::new(snapshot, McpToolFamilies::all());
        let tool = tools
            .entries
            .iter()
            .find(|tool| tool.descriptor.name() == name)
            .unwrap();
        let mut generated = value(&tool.schema);
        if name == "session_create"
            && let Some(object) = generated.as_object_mut()
        {
            object.insert("name".to_owned(), serde_json::json!("value"));
        }
        generated
    }

    fn initialize_with(
        line: &str,
        snapshot: &RuntimeModelSnapshot,
        families: McpToolFamilies,
        caller_credential: Option<&str>,
    ) -> Value {
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        let mut state = ServerState::AwaitingInitialize;
        serde_json::from_str(
            &handle_line_with_client(
                line,
                "9.9.9",
                &mut client,
                ServerCapabilities {
                    tools: &ServerTools::new(snapshot, families),
                    caller_credential,
                    memory_root: Path::new("."),
                },
                &mut state,
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn initialize(line: &str) -> Value {
        initialize_with(
            line,
            &RuntimeModelSnapshot::default(),
            McpToolFamilies::all(),
            None,
        )
    }

    fn initialized_input(request: &str) -> String {
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"{PREFERRED_PROTOCOL_VERSION}\"}}}}\n{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n{request}"
        )
    }

    fn last_response(output: &[u8]) -> Value {
        serde_json::from_str(std::str::from_utf8(output).unwrap().lines().last().unwrap()).unwrap()
    }

    #[test]
    fn initialize_negotiates_supported_protocol_and_reports_server_version() {
        let v = initialize(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        );
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(v["result"]["serverInfo"]["name"], "usagi");
        assert_eq!(v["result"]["serverInfo"]["version"], "9.9.9");
        assert!(v["result"]["capabilities"]["tools"].is_object());
        assert!(v["result"]["capabilities"]["resources"].is_object());
        let instructions = v["result"]["instructions"]
            .as_str()
            .expect("initialize returns instructions");
        assert!(instructions.contains("usagi://guides/orchestration"));
    }

    #[test]
    fn initialize_instructions_reflect_effective_families_runtime_and_caller_mode() {
        let request = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let workspace = tempdir().unwrap();
        std::fs::create_dir(workspace.path().join(".usagi")).unwrap();
        std::fs::write(
            workspace.path().join(".usagi/config.toml"),
            "[agents.codex]\nmodels = [\"gpt-5\"]\n",
        )
        .unwrap();
        let with_runtime = runtime_model_snapshot(workspace.path(), &FakeServeLocator(&["codex"]));
        let without_runtime = RuntimeModelSnapshot::default();
        let secret = "secret-caller-bearer-do-not-leak";

        let manual_with_memory =
            initialize_with(request, &with_runtime, McpToolFamilies::all(), None);
        let manual_text = manual_with_memory["result"]["instructions"]
            .as_str()
            .unwrap();
        assert!(manual_text.contains("`session_create`"));
        assert!(manual_text.contains("`memory_search`"));
        assert!(!manual_text.contains("session_delegate_brief"));
        assert!(!manual_text.contains("user_decision_request"));

        let manual_without_memory = initialize_with(
            request,
            &with_runtime,
            McpToolFamilies { memory: false },
            None,
        );
        let manual_no_mem_text = manual_without_memory["result"]["instructions"]
            .as_str()
            .unwrap();
        assert!(!manual_no_mem_text.contains("memory"));

        let auth_full =
            initialize_with(request, &with_runtime, McpToolFamilies::all(), Some(secret));
        let auth_full_text = auth_full["result"]["instructions"].as_str().unwrap();
        assert!(auth_full_text.contains("`session_delegate_brief`"));
        assert!(auth_full_text.contains("`user_decision_request`"));
        assert!(auth_full_text.contains("`artifact_publish`"));
        assert!(auth_full_text.contains("`memory_search`"));
        assert!(!auth_full_text.contains(secret));

        let auth_minimal = initialize_with(
            request,
            &without_runtime,
            McpToolFamilies { memory: false },
            Some(secret),
        );
        let auth_minimal_text = auth_minimal["result"]["instructions"].as_str().unwrap();
        assert!(auth_minimal_text.contains("`session_dispatch`"));
        assert!(!auth_minimal_text.contains("session_delegate_brief"));
        assert!(!auth_minimal_text.contains("memory"));
        assert!(!auth_minimal_text.contains(secret));
    }

    #[test]
    fn runtime_models_are_read_from_the_trusted_workspace_root() {
        let workspace = tempdir().unwrap();
        let session_worktree = tempdir().unwrap();
        std::fs::create_dir(workspace.path().join(".usagi")).unwrap();
        std::fs::write(
            workspace.path().join(".usagi/config.toml"),
            "[agents.codex]\nmodels = [\"gpt-5\"]\n",
        )
        .unwrap();

        let workspace_root = resolve_workspace_root(
            session_worktree.path().to_path_buf(),
            Some(workspace.path().to_path_buf()),
        );
        let snapshot = runtime_model_snapshot(&workspace_root, &FakeServeLocator(&["codex"]));
        let schema = snapshot.agent_schema();
        let branches = schema["oneOf"].as_array().unwrap();

        assert_eq!(branches.len(), 2);
        assert_eq!(branches[1]["properties"]["runtime"]["const"], "codex");
        assert_eq!(
            branches[1]["properties"]["model"]["enum"],
            serde_json::json!(["gpt-5"])
        );
        assert_eq!(
            resolve_workspace_root(session_worktree.path().to_path_buf(), Some(PathBuf::new())),
            session_worktree.path()
        );
    }

    #[test]
    fn initialize_rejects_a_missing_protocol_version() {
        let missing = initialize(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);
        assert_eq!(missing["error"]["code"], -32602);
        let not_a_string = initialize(
            r#"{"jsonrpc":"2.0","id":"v","method":"initialize","params":{"protocolVersion":7}}"#,
        );
        assert_eq!(not_a_string["id"], "v");
        assert_eq!(not_a_string["error"]["code"], -32602);
    }

    /// MCP requires the server to answer with a version it speaks rather than
    /// to refuse. A client pinned to an older revision must still reach the
    /// tools, so every version this server speaks is echoed back verbatim.
    #[test]
    fn initialize_echoes_every_protocol_version_this_server_speaks() {
        for version in SUPPORTED_PROTOCOL_VERSIONS {
            let accepted = initialize(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{version}"}}}}"#
            ));
            assert!(accepted.get("error").is_none(), "{version}: {accepted}");
            assert_eq!(accepted["result"]["protocolVersion"], *version);
            assert!(accepted["result"]["capabilities"]["tools"].is_object());
            assert!(
                accepted["result"]["instructions"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "{version}: missing instructions"
            );
        }
    }

    /// An unknown version is answered with the preferred one — the counter-offer
    /// the protocol asks for — and the client decides whether to continue.
    #[test]
    fn initialize_counter_offers_its_preferred_version_for_an_unknown_one() {
        let unknown = initialize(
            r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        );
        assert!(unknown.get("error").is_none(), "{unknown}");
        assert_eq!(
            unknown["result"]["protocolVersion"],
            PREFERRED_PROTOCOL_VERSION
        );
        assert!(
            unknown["result"]["instructions"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
    }

    #[test]
    fn ping_returns_empty_result() {
        let v = call(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).unwrap();
        assert!(v["result"].is_object());
        assert_eq!(v["id"], 2);
        let large = call(r#"{"jsonrpc":"2.0","id":18446744073709551615,"method":"ping"}"#).unwrap();
        assert_eq!(large["id"], serde_json::json!(u64::MAX));
    }

    #[test]
    fn tools_list_returns_every_tool_with_schema() {
        let v = call(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#).unwrap();
        let tools = v["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 45);
        assert!(tools.iter().any(|tool| tool["name"] == "session_sleep"));
        assert!(tools.iter().any(|tool| tool["name"] == "user_decision_ack"));
        // 各要素が name / description / inputSchema(object) を持つ。
        for tool in tools {
            assert!(tool["name"].as_str().is_some());
            assert!(tool["description"].as_str().is_some());
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn session_tool_response_preserves_created_session_and_source_metadata() {
        let reply = session_tool_response(
            serde_json::json!(7),
            Ok(DaemonReply::Accepted {
                operation_id: "op-create".to_owned(),
                revision: 9,
                body: serde_json::json!({
                    "created_session": "pr-42-fix-director",
                    "sessions": [{"name": "pr-42-fix-director", "session_id": "sid-42"}],
                    "source": {"kind": "pr", "number": 42, "title": "Fix director"}
                }),
            }),
        );
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("accepted operation op-create (revision 9)\n"));
        let detail: Value = serde_json::from_str(text.split_once('\n').unwrap().1).unwrap();
        assert_eq!(detail["created_session"], "pr-42-fix-director");
        assert_eq!(detail["session_id"], "sid-42");
        assert_eq!(detail["source"]["number"], 42);

        let minimal = session_tool_response(
            serde_json::json!(8),
            Ok(DaemonReply::Accepted {
                operation_id: "op-plain".to_owned(),
                revision: 10,
                body: serde_json::json!({
                    "created_session": "plain-session"
                }),
            }),
        );
        let minimal_text = minimal["result"]["content"][0]["text"].as_str().unwrap();
        let minimal_detail: Value =
            serde_json::from_str(minimal_text.split_once('\n').unwrap().1).unwrap();
        assert_eq!(
            minimal_detail,
            serde_json::json!({"created_session": "plain-session"})
        );
    }

    #[test]
    fn session_delegate_brief_validates_source_combinations_before_daemon_call() {
        let input = initialized_input(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_delegate_brief\",\"arguments\":{\"brief\":\"x\",\"pr\":\"42\",\"issue\":\"7\",\"agent\":{\"runtime\":\"codex\",\"model\":\"default\"}}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"session_delegate_brief\",\"arguments\":{\"brief\":\"x\",\"pr\":\"42\",\"base_ref\":\"main\",\"agent\":{\"runtime\":\"codex\",\"model\":\"default\"}}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"session_delegate_brief\",\"arguments\":{\"brief\":\"x\",\"agent\":{\"runtime\":\"codex\",\"model\":\"default\"}}}}\n",
        ));
        let mut out = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"name": "triage-1"}))),
            requests: vec![],
        };
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_allowlists(vec![], vec!["default".into()]),
            &FakeServeLocator(&["codex"]),
        );
        serve_with_client_and_features(
            input.as_bytes(),
            &mut out,
            "9.9.9",
            &mut client,
            &snapshot,
            McpToolFamilies::all(),
        )
        .unwrap();

        let responses = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            responses[1]["error"]["code"],
            super::error_code::INVALID_PARAMS
        );
        assert_eq!(
            responses[2]["error"]["code"],
            super::error_code::INVALID_PARAMS
        );
        assert!(responses[3].get("error").is_none(), "{}", responses[3]);
        assert_eq!(client.requests.len(), 1);
    }

    #[test]
    fn disabled_tool_families_are_neither_listed_nor_callable() {
        let input = initialized_input(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"memory_search\",\"arguments\":{}}}\n",
        ));
        let mut out = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"unexpected": true}))),
            requests: vec![],
        };
        serve_with_client_and_features(
            input.as_bytes(),
            &mut out,
            "9.9.9",
            &mut client,
            &RuntimeModelSnapshot::default(),
            McpToolFamilies { memory: false },
        )
        .unwrap();

        let responses = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        let names = responses[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names.len(), 41);
        assert!(names.contains(&"session_sleep"));
        assert!(names.contains(&"user_decision_ack"));
        assert!(names.iter().all(|name| !name.starts_with("memory_")));
        for response in &responses[2..] {
            assert_eq!(response["error"]["code"], -32601);
        }
        assert_eq!(
            client.requests,
            [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]
        );
    }

    #[test]
    fn delegation_is_hidden_when_no_new_worker_selector_is_executable() {
        let snapshot =
            RuntimeModelSnapshot::capture(&WorkspaceAgentConfig::empty(), &FakeServeLocator(&[]));
        let tools = ServerTools::new(&snapshot, McpToolFamilies::all());
        let listed = tools_list_result(&tools);
        assert!(
            listed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| { tool["name"] != "session_delegate_brief" })
        );

        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"unexpected": true}))),
            requests: Vec::new(),
        };
        let params = serde_json::json!({
            "name": "session_delegate_brief",
            "arguments": {"name":"worker", "brief":"work", "agent":{"runtime":"claude", "model":"default"}}
        });
        let response = tools_call(
            serde_json::json!(1),
            Some(&params),
            &mut client,
            ServerCapabilities {
                tools: &tools,
                caller_credential: Some("credential"),
                memory_root: Path::new("."),
            },
        );
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(
            client.requests,
            [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]
        );
    }

    #[test]
    fn connection_schema_is_stable_across_rejected_and_successful_calls() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
            &FakeServeLocator(&["claude"]),
        );
        let input = initialized_input(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"session_dispatch\",\"arguments\":{\"session\":{\"name\":\"worker\"},\"agent\":{\"runtime\":\"claude\",\"model\":\"unknown\"},\"prompt\":\"work\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"terminal_list\",\"arguments\":{\"agent\":null}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{\"name\":\"session_dispatch\",\"arguments\":{\"session\":{\"name\":\"worker\"},\"agent\":{\"runtime\":\"claude\",\"model\":\"sonnet\"},\"prompt\":\"work\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/list\"}\n",
        ));
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"accepted":true}))),
            requests: Vec::new(),
        };
        let mut output = Vec::new();
        serve_with_client_and_snapshot(
            input.as_bytes(),
            &mut output,
            "9.9.9",
            &mut client,
            &snapshot,
        )
        .unwrap();
        let responses = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(responses.len(), 6);
        assert_eq!(responses[2]["error"]["code"], -32602);
        assert!(
            responses[2]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not allowed")
        );
        assert_eq!(responses[3]["error"]["code"], -32602);
        assert!(
            responses[3]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("unknown property")
        );
        assert!(responses[4].get("result").is_some());
        assert_eq!(client.requests.len(), 1);
        assert_eq!(responses[1]["result"], responses[5]["result"]);
    }

    #[test]
    fn memory_tools_write_under_the_memory_root() {
        let memory_root = tempdir().unwrap();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: Vec::new(),
        };
        let params = serde_json::json!({
            "name": "memory_save",
            "arguments": {"name":"dispatch-lessons", "title":"Dispatch lessons", "body":"poll durable state"}
        });

        let response = tools_call(
            serde_json::json!(1),
            Some(&params),
            &mut client,
            ServerCapabilities {
                tools: &ServerTools::new(&RuntimeModelSnapshot::default(), McpToolFamilies::all()),
                caller_credential: Some("credential"),
                memory_root: memory_root.path(),
            },
        );

        assert!(response.get("result").is_some(), "{response}");
        assert!(
            memory_root
                .path()
                .join(".usagi/memory/dispatch-lessons.md")
                .exists()
        );
        assert_eq!(
            client.requests,
            [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]
        );
    }

    #[test]
    fn tools_call_store_tool_returns_content() {
        let v = call(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_get","arguments":{"name":"no-such-memory-fixture"}}}"#).unwrap();
        assert_eq!(v["result"]["content"][0]["text"], "null");
        assert_eq!(v["result"]["isError"], false);
    }

    #[test]
    fn tools_call_store_tool_maps_invalid_arguments() {
        let invalid = call(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_get","arguments":{}}}"#).unwrap();
        assert_eq!(invalid["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_unknown_tool_is_method_not_found() {
        for name in [
            "nope",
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
        ] {
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {"name": name}
            });
            let response = call(&request.to_string()).unwrap();
            assert_eq!(response["error"]["code"], -32601, "{name}");
        }
    }

    #[test]
    fn tools_call_without_name_is_invalid_params() {
        let v = call(r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{}}"#).unwrap();
        assert_eq!(v["error"]["code"], -32602);
        let arguments = call(
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"session_list","arguments":[]}}"#,
        )
        .unwrap();
        assert_eq!(arguments["error"]["code"], -32602);
    }

    #[test]
    fn direct_initialized_request_and_legacy_migration_conflict_are_rejected() {
        let initialized_request =
            call(r#"{"jsonrpc":"2.0","id":1,"method":"notifications/initialized"}"#).unwrap();
        assert_eq!(initialized_request["error"]["code"], -32600);

        let conflict = call(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"session_create","arguments":{"name":"one","agent_cli":"claude","runtime":"codex","model":"gpt-5"}}}"#,
        )
        .unwrap();
        assert_eq!(conflict["error"]["code"], -32602);
        assert!(
            conflict["error"]["message"]
                .as_str()
                .unwrap()
                .contains("cannot be combined")
        );
    }

    #[test]
    fn exact_route_validation_maps_protocol_errors() {
        let invalid_workspace = call(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"agent_resume_inventory","arguments":{"workspace_id":"not-a-resource-id"}}}"#,
        )
        .unwrap();
        assert_eq!(invalid_workspace["error"]["code"], -32602);

        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        let registry = registry();
        let resume = registry
            .iter()
            .map(|tool| &tool.descriptor)
            .find(|descriptor| descriptor.name() == "session_resume")
            .unwrap();
        let invalid_target = execute_tool(
            serde_json::json!(2),
            resume,
            serde_json::json!({"target":{"continuation": 7}}),
            &mut client,
            None,
            Path::new("."),
        );
        assert_eq!(invalid_target["error"]["code"], -32602);
        let missing_target = execute_tool(
            serde_json::json!(2),
            resume,
            serde_json::json!({}),
            &mut client,
            None,
            Path::new("."),
        );
        assert_eq!(missing_target["error"]["code"], -32602);
    }

    #[test]
    fn store_error_variants_and_caller_policies_keep_their_mapping() {
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        for (tool, expected) in [
            (
                ErrorTool(|| ToolError::Unimplemented("later")),
                crate::mcp::protocol::error_code::INTERNAL_ERROR,
            ),
            (
                ErrorTool(|| ToolError::InvalidParams("invalid".into())),
                crate::mcp::protocol::error_code::INVALID_PARAMS,
            ),
            (
                ErrorTool(|| ToolError::Execution("failed".into())),
                crate::mcp::protocol::error_code::INTERNAL_ERROR,
            ),
        ] {
            let descriptor = ToolDescriptor::memory_store(tool);
            assert_eq!(descriptor.name(), "error_fixture");
            assert_eq!(descriptor.description(), "error mapping fixture");
            assert!(descriptor.input_schema().contains("object"));
            let response = execute_tool(
                serde_json::json!(1),
                &descriptor,
                serde_json::json!({}),
                &mut client,
                None,
                Path::new("."),
            );
            assert_eq!(response["error"]["code"], expected);
        }

        for policy in [CallerPolicy::Public, CallerPolicy::AgentCredential] {
            let mut arguments = serde_json::json!({});
            apply_caller_policy(policy, &mut arguments, Some("secret"));
            assert!(arguments.get("_caller_credential").is_none());
        }
        let mut arguments = serde_json::json!({});
        apply_caller_policy(CallerPolicy::SessionCredential, &mut arguments, None);
        assert!(arguments.get("_caller_credential").is_none());
        apply_caller_policy(
            CallerPolicy::SessionCredential,
            &mut arguments,
            Some("secret"),
        );
        assert_eq!(arguments["_caller_credential"], "secret");

        let registry = registry();
        let dispatch = registry
            .iter()
            .map(|tool| &tool.descriptor)
            .find(|descriptor| descriptor.name() == "session_get")
            .unwrap();
        let response = execute_tool(
            serde_json::json!(2),
            dispatch,
            serde_json::json!({"name":"one"}),
            &mut client,
            Some("secret"),
            Path::new("."),
        );
        assert!(response.get("result").is_some());
        assert!(matches!(
            client.requests.last(),
            Some(DaemonRequest::DispatchTool { caller_context: Some(context), .. })
                if context.credential == "secret"
        ));

        assert_eq!(normalize_caller_credential(None), None);
        assert_eq!(normalize_caller_credential(Some(String::new())), None);
        assert_eq!(
            normalize_caller_credential(Some("secret".into())),
            Some("secret".into())
        );
    }

    #[test]
    fn unknown_method_is_method_not_found() {
        let v = call(r#"{"jsonrpc":"2.0","id":7,"method":"resources/subscribe"}"#).unwrap();
        assert_eq!(v["error"]["code"], -32601);
    }

    #[test]
    fn resources_list_returns_the_orchestration_guide() {
        let v = call(r#"{"jsonrpc":"2.0","id":10,"method":"resources/list"}"#).unwrap();
        let resources = v["result"]["resources"].as_array().unwrap();
        assert!(
            resources
                .iter()
                .any(|r| r["uri"] == "usagi://guides/orchestration")
        );
        for resource in resources {
            assert!(resource["uri"].as_str().is_some());
            assert!(resource["name"].as_str().is_some());
            assert!(resource["mimeType"].as_str().is_some());
        }
    }

    #[test]
    fn resources_read_returns_the_guide_body_for_a_known_uri() {
        let v = call(r#"{"jsonrpc":"2.0","id":11,"method":"resources/read","params":{"uri":"usagi://guides/orchestration"}}"#).unwrap();
        let contents = v["result"]["contents"].as_array().unwrap();
        assert_eq!(contents[0]["uri"], "usagi://guides/orchestration");
        assert_eq!(contents[0]["mimeType"], "text/markdown");
        assert!(
            contents[0]["text"]
                .as_str()
                .unwrap()
                .contains("orchestration")
        );
    }

    #[test]
    fn resources_read_unknown_uri_is_invalid_params() {
        let v = call(r#"{"jsonrpc":"2.0","id":12,"method":"resources/read","params":{"uri":"usagi://guides/nope"}}"#).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[test]
    fn resources_read_without_uri_is_invalid_params() {
        let v = call(r#"{"jsonrpc":"2.0","id":13,"method":"resources/read","params":{}}"#).unwrap();
        assert_eq!(v["error"]["code"], -32602);
    }

    #[test]
    fn invalid_json_is_parse_error_with_null_id() {
        let v = call("not json").unwrap();
        assert_eq!(v["error"]["code"], -32700);
        assert_eq!(v["id"], Value::Null);
    }

    #[test]
    fn request_without_method_is_invalid_request() {
        let v = call(r#"{"jsonrpc":"2.0","id":8}"#).unwrap();
        assert_eq!(v["error"]["code"], -32600);
    }

    #[test]
    fn notification_without_id_has_no_response() {
        assert!(call(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn malformed_without_method_or_id_is_ignored() {
        assert!(call(r#"{"jsonrpc":"2.0"}"#).is_none());
    }

    #[test]
    fn raw_stdio_validates_json_rpc_envelopes_and_preserves_error_ids() {
        let input = concat!(
            "not json\n",
            "[]\n",
            "1\n",
            "{\"id\":1,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"1.0\",\"id\":2,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1.5,\"method\":\"ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":7}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"p\",\"method\":\"ping\",\"params\":[]}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":7}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":[]}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"}\n",
        );
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output, "9.9.9").unwrap();
        let responses: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(responses.len(), 10);
        assert_eq!(responses[0]["error"]["code"], -32700);
        assert_eq!(responses[0]["id"], Value::Null);
        for response in &responses[1..8] {
            assert_eq!(response["error"]["code"], -32600);
        }
        assert_eq!(responses[1]["id"], Value::Null);
        assert_eq!(responses[3]["id"], 1);
        assert_eq!(responses[4]["id"], 2);
        assert_eq!(responses[5]["id"], Value::Null);
        assert_eq!(responses[6]["id"], Value::Null);
        assert_eq!(responses[7]["id"], 3);
        assert_eq!(responses[8]["error"]["code"], -32602);
        assert_eq!(responses[8]["id"], "p");
        assert_eq!(responses[9]["result"], serde_json::json!({}));
    }

    #[test]
    fn bounded_stdio_reader_accepts_payload_at_limit_and_rejects_limit_plus_one() {
        for payload_len in [MAX_STDIO_MESSAGE_BYTES - 1, MAX_STDIO_MESSAGE_BYTES] {
            let mut input = vec![b' '; payload_len];
            input.push(b'\n');
            let mut reader = Cursor::new(input);
            let mut buf = Vec::new();
            assert_eq!(
                read_bounded_line(&mut reader, &mut buf).unwrap(),
                payload_len + 1
            );
            assert_eq!(buf.len(), payload_len + 1);
        }

        let mut input = vec![b' '; MAX_STDIO_MESSAGE_BYTES + 1];
        input.push(b'\n');
        let mut reader = Cursor::new(input);
        let mut buf = Vec::new();
        let error = read_bounded_line(&mut reader, &mut buf).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(buf.len(), MAX_STDIO_MESSAGE_BYTES + 1);
    }

    #[test]
    fn boundary_sized_notifications_have_zero_effects_and_oversize_fails_closed() {
        let notification =
            b"{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\",\"arguments\":{}}}";
        for payload_len in [
            MAX_STDIO_MESSAGE_BYTES - 1,
            MAX_STDIO_MESSAGE_BYTES,
            MAX_STDIO_MESSAGE_BYTES + 1,
        ] {
            let mut input = notification.to_vec();
            input.resize(payload_len, b' ');
            input.push(b'\n');
            let mut output = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"effect": true}))),
                requests: vec![],
            };
            let result = serve_with_client_and_snapshot(
                input.as_slice(),
                &mut output,
                "9.9.9",
                &mut client,
                &RuntimeModelSnapshot::default(),
            );
            if payload_len <= MAX_STDIO_MESSAGE_BYTES {
                assert!(result.is_ok());
            } else {
                assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
            }
            assert_eq!(output, [] as [u8; 0]);
            assert_eq!(
                client.requests,
                [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]
            );
        }
    }

    #[test]
    fn unterminated_multichunk_oversize_input_fails_closed_with_bounded_buffer() {
        let input = vec![b'x'; MAX_STDIO_MESSAGE_BYTES + 4096];
        let mut reader = BufReader::with_capacity(17, Cursor::new(input));
        let mut buf = Vec::new();
        let error = read_bounded_line(&mut reader, &mut buf).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(buf.len(), MAX_STDIO_MESSAGE_BYTES + 1);
    }

    #[test]
    fn oversize_invalid_utf8_request_and_notification_have_zero_effects() {
        for prefix in [
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\",\"arguments\":{}}}".as_slice(),
            b"{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\",\"arguments\":{}}}".as_slice(),
        ] {
            let mut input = prefix.to_vec();
            input.resize(MAX_STDIO_MESSAGE_BYTES + 1, 0xff);
            input.push(b'\n');
            let mut output = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"effect": true}))),
                requests: vec![],
            };
            let error = serve_with_client_and_snapshot(
                BufReader::with_capacity(31, Cursor::new(input)),
                &mut output,
                "9.9.9",
                &mut client,
                &RuntimeModelSnapshot::default(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(output, [] as [u8; 0]);
            assert_eq!(client.requests, [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]);
        }
    }

    #[test]
    fn raw_stdio_negotiates_version_and_enforces_lifecycle_without_effects() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"session_list\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
        );
        let mut output = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"effect":true}))),
            requests: vec![],
        };
        serve_with_client_and_snapshot(
            input.as_bytes(),
            &mut output,
            "9.9.9",
            &mut client,
            &RuntimeModelSnapshot::default(),
        )
        .unwrap();
        let responses: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();

        assert_eq!(responses.len(), 7);
        assert_eq!(responses[0]["error"]["code"], -32600);
        assert_eq!(responses[1]["error"]["code"], -32602);
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[2]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(responses[3]["error"]["code"], -32600);
        assert_eq!(responses[4]["error"]["code"], -32600);
        assert!(
            responses[5]["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("effect")
        );
        assert_eq!(responses[6]["error"]["code"], -32600);
        assert_eq!(client.requests.len(), 1);
    }

    #[test]
    fn serve_reads_lines_skips_blanks_and_writes_responses() {
        let input = "\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out, "9.9.9").unwrap();
        let text = String::from_utf8(out).unwrap();
        // ping には 1 応答、空行と通知には応答なし＝出力は 1 行。
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("\"id\":1"));
    }

    #[test]
    fn serve_survives_non_utf8_line_and_keeps_serving() {
        // 非 UTF-8 の行 → パースエラーで返し、続く正常な ping にも応答する（サーバは落ちない）。
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#);
        input.push(b'\n');

        let mut out = Vec::new();
        serve(input.as_slice(), &mut out, "9.9.9").unwrap();
        let text = String::from_utf8(out).unwrap();

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let parse_error: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parse_error["error"]["code"], -32700);
        let ping: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(ping["id"], 9);
    }

    #[test]
    fn non_utf8_parse_error_propagates_output_failure() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::new(ErrorKind::BrokenPipe, "closed"))
            }
        }

        let mut writer = FailingWriter;
        assert_eq!(writer.flush().unwrap_err().kind(), ErrorKind::BrokenPipe);
        let error = serve([0xff, b'\n'].as_slice(), &mut writer, "9.9.9").unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn managed_session_tools_use_the_injected_daemon_client() {
        for (name, reply) in [
            (
                "session_create",
                Ok(DaemonReply::Accepted {
                    operation_id: "op".into(),
                    revision: 3,
                    body: serde_json::json!(null),
                }),
            ),
            (
                "session_remove",
                Ok(DaemonReply::Ok(serde_json::json!({"removed":true}))),
            ),
            (
                "session_prompt",
                Ok(DaemonReply::Accepted {
                    operation_id: "op".into(),
                    revision: 3,
                    body: serde_json::json!(null),
                }),
            ),
        ] {
            let snapshot = RuntimeModelSnapshot::default();
            let arguments = valid_arguments(name, &snapshot);
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply,
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &RuntimeModelSnapshot::default(),
            )
            .unwrap();
            assert_eq!(client.requests.len(), 1);
            assert!(String::from_utf8(out).unwrap().contains("content"));
        }
    }

    #[test]
    fn session_create_validates_pr_issue_and_name_at_mcp_boundary() {
        for (invalid_args, expected_message) in [
            (
                serde_json::json!({}),
                "one of name, pr, or issue is required",
            ),
            (
                serde_json::json!({"name": "   "}),
                "one of name, pr, or issue is required",
            ),
            (
                serde_json::json!({"name": "bad/name"}),
                "name must be a valid session name",
            ),
            (
                serde_json::json!({"pr": "1", "issue": "2"}),
                "pr and issue cannot both be specified",
            ),
            (
                serde_json::json!({"pr": "1", "base_ref": "refs/heads/main"}),
                "base_ref cannot be combined with pr",
            ),
            (
                serde_json::json!({"pr": "not-a-pr"}),
                "pr must be a valid GitHub PR number or URL",
            ),
            (
                serde_json::json!({"issue": "https://github.com/o/r/pull/1"}),
                "issue must be a valid GitHub Issue number or URL",
            ),
        ] {
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"session_create","arguments":{invalid_args}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Accepted {
                    operation_id: "op".into(),
                    revision: 1,
                    body: serde_json::json!(null),
                }),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &RuntimeModelSnapshot::default(),
            )
            .unwrap();
            assert!(
                client.requests.is_empty(),
                "invalid args {invalid_args} must be rejected before calling daemon"
            );
            let output = String::from_utf8(out).unwrap();
            let response: Value = serde_json::from_str(output.lines().last().unwrap()).unwrap();
            assert_eq!(
                response["error"]["code"],
                super::error_code::INVALID_PARAMS,
                "expected INVALID_PARAMS for {invalid_args}: {response}"
            );
            let message = response["error"]["message"].as_str().unwrap_or("");
            assert!(
                message.contains(expected_message),
                "expected {expected_message:?} in {message:?} for {invalid_args}"
            );
        }
    }

    #[test]
    fn session_create_accepts_valid_pr_issue_and_name_variants_at_mcp_boundary() {
        assert!(
            super::validate_session_source_arguments(
                &serde_json::json!({"pr": "#42", "base_ref": null}),
                true,
            )
            .is_ok()
        );
        for valid_args in [
            serde_json::json!({"pr": "#42"}),
            serde_json::json!({"issue": "9"}),
            serde_json::json!({"name": "  valid-name  "}),
            serde_json::json!({"issue": "9", "base_ref": "refs/heads/main", "name": "custom"}),
        ] {
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"session_create","arguments":{valid_args}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Accepted {
                    operation_id: "op".into(),
                    revision: 4,
                    body: serde_json::json!(null),
                }),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &RuntimeModelSnapshot::default(),
            )
            .unwrap();
            assert_eq!(
                client.requests.len(),
                1,
                "expected forwarding for {valid_args}"
            );
            assert!(
                String::from_utf8(out)
                    .unwrap()
                    .contains("accepted operation op")
            );
        }
    }

    #[test]
    fn agent_resume_tools_forward_safe_exact_wire_requests() {
        use usagi_core::domain::{
            agent::AgentResumeTarget,
            id::{
                AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId, SessionId, WorkspaceId,
                WorktreeId,
            },
        };

        let workspace = WorkspaceId::new();
        let target = AgentResumeTarget {
            continuation: AgentContinuationRef::new(),
            source: AgentResumeSourceId::new(),
            workspace_id: workspace,
            session_id: Some(SessionId::new()),
            worktree_id: WorktreeId::new(),
            runtime_id: AgentRuntimeId::new(),
            adapter_revision: 1,
        };
        for (name, arguments) in [
            (
                "agent_resume_inventory",
                serde_json::json!({"workspace_id": workspace}),
            ),
            ("session_resume", serde_json::json!({"target": target})),
            (
                "session_resume",
                serde_json::json!({"target": target,"headless_prompt":"--version\n次の turn"}),
            ),
        ] {
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"safe":true}))),
                requests: vec![],
            };
            serve_with_client_and_caller(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                "resume-secret",
            )
            .unwrap();
            assert_eq!(client.requests.len(), 1);
            let actual = &client.requests[0];
            assert!(
                (name == "agent_resume_inventory"
                    && matches!(actual, DaemonRequest::AgentInventory { workspace: actual, caller_context: Some(context) } if *actual == workspace && context.credential == "resume-secret"))
                    || (arguments.get("target").is_some()
                        && arguments.get("headless_prompt").is_none()
                        && matches!(actual, DaemonRequest::ResumeAgent { target: actual, caller_context: Some(context), .. } if actual == &target && context.credential == "resume-secret"))
                    || (arguments.get("headless_prompt").is_some()
                        && matches!(actual, DaemonRequest::ResumeAgentHeadless {target: actual,prompt,caller_context:Some(context),..} if actual==&target && prompt=="--version\n次の turn" && context.credential=="resume-secret"))
            );
            assert!(String::from_utf8(out).unwrap().contains("safe"));
        }
        for invalid in [
            serde_json::json!(null),
            serde_json::json!(3),
            serde_json::json!(""),
            serde_json::json!(" \n"),
            serde_json::json!("bad\0turn"),
        ] {
            let call = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"session_resume","arguments":{"target":target,"headless_prompt":invalid}}});
            let input = initialized_input(&format!("{call}\n"));
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
                requests: vec![],
            };
            serve_with_client_and_caller(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                "resume-secret",
            )
            .unwrap();
            assert_eq!(
                client.requests,
                [] as [usagi_core::infrastructure::ipc::DaemonRequest; 0]
            );
            let text = String::from_utf8(out).unwrap();
            let response: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
            assert_eq!(response["error"]["code"], super::error_code::INVALID_PARAMS);
        }
    }

    #[test]
    fn observation_scratchpad_and_delegate_tools_route_to_the_daemon() {
        for name in [
            "session_list",
            "session_status",
            "session_complete",
            "session_pr",
            "session_note_get",
            "session_note_update",
            "session_todo_list",
            "session_todo_add",
            "session_todo_update",
            "session_todo_remove",
            "session_decision_list",
            "session_decision_log",
            "session_delegate_brief",
        ] {
            // `session_delegate_brief` advertises only runtime/model selectors,
            // so its arguments are satisfiable only against a snapshot that has
            // at least one available runtime.
            let snapshot = RuntimeModelSnapshot::capture(
                &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
                &FakeServeLocator(&["claude"]),
            );
            let arguments = valid_arguments(name, &snapshot);
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"connected":true}))),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &snapshot,
            )
            .unwrap();
            assert_eq!(client.requests.len(), 1, "{name}");
            assert!(String::from_utf8(out).unwrap().contains("connected"));
        }
    }

    #[test]
    fn delegate_brief_requires_one_validated_agent_selector() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
            &FakeServeLocator(&["claude"]),
        );
        for arguments in [
            r#"{"brief":"triage"}"#,
            r#"{"brief":"triage","agent":{"id":"a","runtime":"claude","model":"sonnet"}}"#,
            r#"{"brief":"triage","agent":{"runtime":"claude"}}"#,
            // A lone existing-agent selector is refused too: the session this
            // call creates cannot already own an Agent, so admitting it would
            // build a worktree only to reject it afterwards (#611).
            r#"{"brief":"triage","agent":{"id":"existing"}}"#,
        ] {
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"session_delegate_brief","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"unexpected":true}))),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &snapshot,
            )
            .unwrap();
            assert_eq!(client.requests.len(), 0);
            assert_eq!(last_response(&out)["error"]["code"], -32602);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One table exercises every authenticated dispatch route.
    fn dispatch_tools_use_the_injected_daemon_client() {
        for (name, action) in [
            (
                "agent_handoff",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentHandoff,
            ),
            (
                "agent_peers",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentPeers,
            ),
            (
                "agent_message",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentMessage,
            ),
            (
                "agent_messages",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentMessages,
            ),
            (
                "agent_message_ack",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentMessageAck,
            ),
            (
                "session_dispatch",
                usagi_core::infrastructure::ipc::DispatchToolAction::Dispatch,
            ),
            (
                "session_get",
                usagi_core::infrastructure::ipc::DispatchToolAction::SessionGet,
            ),
            (
                "agent_list",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentList,
            ),
            (
                "agent_get",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentGet,
            ),
            (
                "terminal_list",
                usagi_core::infrastructure::ipc::DispatchToolAction::TerminalList,
            ),
            (
                "terminal_read",
                usagi_core::infrastructure::ipc::DispatchToolAction::TerminalRead,
            ),
            (
                "agent_complete",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentComplete,
            ),
            (
                "agent_fail",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentFail,
            ),
            (
                "agent_inbox",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentInbox,
            ),
            (
                "agent_inbox_ack",
                usagi_core::infrastructure::ipc::DispatchToolAction::AgentInboxAck,
            ),
            (
                "user_decision_request",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionRequest,
            ),
            (
                "user_decision_get",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionGet,
            ),
            (
                "user_decision_ack",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionAck,
            ),
            (
                "user_decision_list",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionList,
            ),
            (
                "user_decision_resolve",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionResolve,
            ),
            (
                "user_decision_cancel",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionCancel,
            ),
            (
                "user_decision_expire",
                usagi_core::infrastructure::ipc::DispatchToolAction::UserDecisionExpire,
            ),
        ] {
            let snapshot = RuntimeModelSnapshot::capture(
                &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
                &FakeServeLocator(&["claude"]),
            );
            let arguments = valid_arguments(name, &snapshot);
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Ok(DaemonReply::Ok(serde_json::json!({"ok":true}))),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &snapshot,
            )
            .unwrap();
            assert!(String::from_utf8(out).unwrap().contains("ok"));
            assert!(
                matches!(&client.requests[0], DaemonRequest::DispatchTool { action: actual, .. } if *actual == action)
            );
        }
    }

    #[test]
    fn unimplemented_daemon_tools_return_json_rpc_errors() {
        for name in [
            "session_dispatch",
            "session_get",
            "agent_list",
            "agent_get",
            "terminal_list",
            "terminal_read",
            "agent_complete",
            "agent_fail",
            "agent_inbox",
        ] {
            let snapshot = RuntimeModelSnapshot::capture(
                &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
                &FakeServeLocator(&["claude"]),
            );
            let arguments = valid_arguments(name, &snapshot);
            let request = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
            ) + "\n";
            let input = initialized_input(&request);
            let mut out = Vec::new();
            let mut client = RecordingClient {
                reply: Err(ClientError::Protocol(
                    usagi_core::infrastructure::ipc::ProtocolError::new(
                        usagi_core::infrastructure::ipc::ErrorCode::InvalidArgument,
                        "daemon tool action is not implemented",
                    ),
                )),
                requests: vec![],
            };
            serve_with_client_and_snapshot(
                input.as_bytes(),
                &mut out,
                "9.9.9",
                &mut client,
                &snapshot,
            )
            .unwrap();
            let response = last_response(&out);
            assert_eq!(response["error"]["code"], -32603, "{name}");
            assert!(
                response["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("not implemented")),
                "{name}"
            );
            assert_eq!(client.requests.len(), 1, "{name}");
        }
    }

    #[test]
    fn dispatch_schema_and_parser_use_the_captured_snapshot() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::empty(),
            &FakeServeLocator(&["claude"]),
        );
        // An empty config never publishes a runtime even when its executable exists.
        let input = initialized_input("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        let mut out = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        serve_with_client_and_snapshot(input.as_bytes(), &mut out, "9.9.9", &mut client, &snapshot)
            .unwrap();
        let listed = last_response(&out);
        let dispatch = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "session_dispatch")
            .unwrap();
        assert_eq!(
            dispatch["inputSchema"]["properties"]["agent"]["oneOf"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
            &FakeServeLocator(&["claude"]),
        );
        let input = initialized_input(
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"session_dispatch\",\"arguments\":{\"session\":{\"name\":\"a\"},\"agent\":{\"runtime\":\"claude\",\"model\":\"opus\"},\"prompt\":\"p\"}}}\n",
        );
        let mut out = Vec::new();
        serve_with_client_and_snapshot(input.as_bytes(), &mut out, "9.9.9", &mut client, &snapshot)
            .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("not allowed"));
    }

    /// A composite operation that failed part-way must reach the caller with the
    /// state it needs to act on, not just a sentence (#611).
    #[test]
    fn a_partial_daemon_failure_reaches_the_caller_as_error_data() {
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, SideEffect};

        let mut protocol =
            ProtocolError::new(ErrorCode::OwnershipUnknown, "could not be completed");
        protocol.side_effect = SideEffect::PartialOrUnknown;
        protocol.details = Some(serde_json::json!({"reconcile":"retained"}));
        let data = daemon_error_data(&ClientError::Protocol(protocol.clone())).unwrap();
        assert_eq!(data["side_effect"], "partial_or_unknown");
        assert_eq!(data["details"]["reconcile"], "retained");

        // The rendered session-tool response carries it as JSON-RPC `error.data`.
        let rendered = session_tool_response(
            serde_json::json!(1),
            Err(ClientError::Protocol(protocol.clone())),
        );
        assert_eq!(
            rendered["error"]["code"],
            crate::mcp::protocol::error_code::INTERNAL_ERROR
        );
        assert_eq!(
            rendered["error"]["data"]["details"]["reconcile"],
            "retained"
        );

        // An error the daemon did not annotate carries no data, and a transport
        // failure has nothing to reconcile at all.
        protocol.details = None;
        assert!(daemon_error_data(&ClientError::Protocol(protocol)).is_none());
        assert!(daemon_error_data(&ClientError::Unavailable("down".into())).is_none());
        assert!(
            session_tool_response(
                serde_json::json!(1),
                Err(ClientError::Unavailable("down".into()))
            )["error"]
                .get("data")
                .is_none()
        );
    }

    /// The two success shapes a session tool answers with: an acceptance line for
    /// a durably admitted operation, and the body for a completed one.
    #[test]
    fn session_tool_responses_render_acceptance_and_body() {
        let accepted = session_tool_response(
            serde_json::json!(1),
            Ok(DaemonReply::Accepted {
                operation_id: "op".into(),
                revision: 4,
                body: serde_json::json!({}),
            }),
        );
        assert_eq!(
            accepted["result"]["content"][0]["text"],
            "accepted operation op (revision 4)"
        );

        let body = session_tool_response(
            serde_json::json!(1),
            Ok(DaemonReply::Ok(serde_json::json!({"name":"one"}))),
        );
        assert_eq!(body["result"]["content"][0]["text"], r#"{"name":"one"}"#);
    }

    /// The two dispatching tools do not share one `agent` schema: only
    /// `session_dispatch` can honour an existing Agent (#611).
    #[test]
    fn tools_list_publishes_an_existing_agent_branch_only_where_it_can_be_honoured() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_allowlists(vec!["sonnet".into()], vec![]),
            &FakeServeLocator(&["claude"]),
        );
        let input = initialized_input("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        let mut out = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        serve_with_client_and_snapshot(input.as_bytes(), &mut out, "9.9.9", &mut client, &snapshot)
            .unwrap();
        let tools = last_response(&out)["result"]["tools"]
            .as_array()
            .unwrap()
            .clone();
        let branches = |name: &str| {
            tools.iter().find(|tool| tool["name"] == name).unwrap()["inputSchema"]["properties"]
                    ["agent"]["oneOf"]
                    .as_array()
                    .unwrap()
                    .clone()
        };

        let dispatch = branches("session_dispatch");
        assert_eq!(dispatch.len(), 2);
        assert_eq!(dispatch[0]["required"], serde_json::json!(["id"]));

        let delegate = branches("session_delegate_brief");
        assert_eq!(delegate.len(), 1);
        assert_eq!(
            delegate[0]["required"],
            serde_json::json!(["runtime", "model"])
        );

        // A tool that takes no agent selector is left untouched.
        assert!(
            agent_selector_schema(
                &snapshot,
                ToolRoute::Session(usagi_core::infrastructure::ipc::SessionAction::Create),
            )
            .is_none(),
            "only the dispatching tools carry an agent selector"
        );
    }

    #[test]
    fn tools_list_exposes_agy_for_dispatch_and_legacy_session_creation() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_runtime_allowlists([("agy", vec!["gemini-model".into()])]),
            &FakeServeLocator(&["agy"]),
        );
        let input = initialized_input("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        let mut out = Vec::new();
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        serve_with_client_and_snapshot(input.as_bytes(), &mut out, "9.9.9", &mut client, &snapshot)
            .unwrap();
        let listed = last_response(&out);
        let tools = listed["result"]["tools"].as_array().unwrap();
        let dispatch = tools
            .iter()
            .find(|tool| tool["name"] == "session_dispatch")
            .unwrap();
        assert_eq!(
            dispatch["inputSchema"]["properties"]["agent"]["oneOf"][1]["properties"]["runtime"]["const"],
            "agy"
        );
        let create = tools
            .iter()
            .find(|tool| tool["name"] == "session_create")
            .unwrap();
        assert_eq!(
            create["inputSchema"]["properties"]["runtime"]["enum"],
            serde_json::json!(["claude", "codex", "agy"])
        );
    }

    #[test]
    fn default_serve_returns_a_structured_unavailable_error_for_session_tools() {
        let input = initialized_input(
            "\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"session_create\",\"arguments\":{\"name\":\"a\"}}}\n",
        );
        let mut out = Vec::new();
        serve(input.as_bytes(), &mut out, "9.9.9").unwrap();
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("managed daemon client is not configured"));

        let mut spoofed = serde_json::json!({
            "name": "a",
            "_caller_credential": "forged-credential"
        });
        apply_caller_policy(CallerPolicy::SessionCredential, &mut spoofed, None);
        assert!(spoofed.get("_caller_credential").is_none());
    }

    const BUILTIN_SESSION_ROLES: [&str; 6] = [
        "implementer",
        "manager",
        "planner",
        "reviewer",
        "tester",
        "worker",
    ];

    #[test]
    fn load_session_roles_advertises_all_builtins_and_applies_explicit_root_restrictions() {
        let root = tempdir().unwrap();
        let data_home = root.path().join("data");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&data_home).unwrap();
        std::fs::create_dir_all(workspace.join(".usagi")).unwrap();
        let empty: [&str; 0] = [];
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, false),
            BUILTIN_SESSION_ROLES
        );
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            BUILTIN_SESSION_ROLES
        );

        // Both manual/session and root callers also see custom session roles.
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            "version = 1\n[roles.qa-lead]\nsummary = \"QA\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
        )
        .unwrap();
        let expected = [
            "implementer",
            "manager",
            "planner",
            "qa-lead",
            "reviewer",
            "tester",
            "worker",
        ];
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, false),
            expected
        );
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            expected
        );

        // Root policy with `child_roles` listing both a session role and a root-only role
        // advertises only the session-scoped role.
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            concat!(
                "version = 1\n[defaults]\nroot = \"lead\"\n",
                "[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.lead.delegation]\nenabled = true\nchild_roles = [\"lead\", \"worker\"]\n",
                "[roles.worker]\nsummary = \"Worker\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
                "[roles.other]\nsummary = \"Other\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        )
        .unwrap();
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            ["worker"]
        );
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, false),
            [
                "implementer",
                "manager",
                "other",
                "planner",
                "reviewer",
                "tester",
                "worker"
            ]
        );

        // Root policy with `delegation.enabled = false` advertises no session roles to root caller.
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            concat!(
                "version = 1\n[defaults]\nroot = \"lead\"\n",
                "[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.lead.delegation]\nenabled = false\n",
                "[roles.worker]\nsummary = \"Worker\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        )
        .unwrap();
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            empty
        );

        // Root policy with `delegation.enabled = true` and empty `child_roles` is fail-closed (matches daemon `authorize_delegation`).
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            concat!(
                "version = 1\n[defaults]\nroot = \"lead\"\n",
                "[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.lead.delegation]\nenabled = true\n",
                "[roles.worker]\nsummary = \"Worker\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        )
        .unwrap();
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            empty
        );
    }

    #[test]
    fn load_session_roles_keeps_legacy_unrestricted_root_and_logs_safe_diagnostic_on_error() {
        let root = tempdir().unwrap();
        let data_home = root.path().join("data");
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&data_home).unwrap();
        std::fs::create_dir_all(workspace.join(".usagi")).unwrap();
        let empty: [&str; 0] = [];

        // Root role with NO `[roles.<id>.delegation]` block preserves legacy permissive behavior.
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            concat!(
                "version = 1\n[defaults]\nroot = \"lead\"\n",
                "[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"x\"\n",
                "[roles.worker]\nsummary = \"Worker\"\nscopes = [\"session\"]\ninstructions = \"x\"\n",
            ),
        )
        .unwrap();
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, true),
            BUILTIN_SESSION_ROLES
        );

        // Malformed workspace roles.toml -> degrades to empty and logs a safe diagnostic under `data_home/logs` without leaking instructions.
        let sentinel = "ROLE_SECRET_DO_NOT_LOG";
        std::fs::write(
            workspace.join(".usagi/roles.toml"),
            format!(
                "version = 1\n[roles.worker]\nsummary = \"W\"\nscopes = [\"session\"]\ninstructions = \"{sentinel}\\q\"\n"
            ),
        )
        .unwrap();
        assert_eq!(
            super::load_session_roles(&data_home, &workspace, false),
            empty
        );
        let log_contents = std::fs::read_dir(data_home.join("logs"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .collect::<String>();
        assert!(
            log_contents
                .contains("MCP startup could not load role catalog: malformed role catalog"),
            "{log_contents}"
        );
        assert!(!log_contents.contains(sentinel), "{log_contents}");
    }

    #[test]
    fn infer_root_caller_prefers_authoritative_flag_and_requires_explicit_workspace_root_on_fallback()
     {
        let root = tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let session = workspace.join(".usagi/sessions/s1");
        std::fs::create_dir_all(&session).unwrap();

        // Authoritative daemon flag always wins regardless of paths or env.
        assert!(super::infer_root_caller(Some(true), &session, None));
        assert!(!super::infer_root_caller(
            Some(false),
            &workspace,
            Some(&workspace)
        ));

        // Legacy compat fallback (authoritative == None): never classifies as root when env is absent or empty.
        assert!(!super::infer_root_caller(None, &workspace, None));
        assert!(!super::infer_root_caller(
            None,
            &workspace,
            Some(Path::new(""))
        ));
        assert!(!super::infer_root_caller(None, &session, Some(&workspace)));
        assert!(super::infer_root_caller(None, &workspace, Some(&workspace)));
        assert!(super::infer_root_caller(
            None,
            &workspace.join("."),
            Some(&workspace)
        ));

        // Non-existent paths fall back to raw path comparison without panicking.
        let missing = root.path().join("missing");
        assert!(super::infer_root_caller(None, &missing, Some(&missing)));
    }

    const SESSION_ROLE_SCHEMAS: [(&str, &str); 3] = [
        ("session_create", "/inputSchema/properties/role"),
        ("session_delegate_brief", "/inputSchema/properties/role"),
        (
            "session_dispatch",
            "/inputSchema/properties/session/properties/role",
        ),
    ];

    #[test]
    fn large_role_catalog_keeps_all_choices_in_the_enum_without_repeating_them() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_runtime_allowlists([("claude", vec!["sonnet".into()])]),
            &FakeServeLocator(&["claude"]),
        );
        let roles: Vec<_> = (0..100).map(|i| format!("qa-{i:02}")).collect();
        let tools = ServerTools::new_with_roles(&snapshot, McpToolFamilies::all(), roles.clone());
        let listed = tools_list_result(&tools);
        let entries = listed["tools"].as_array().unwrap();
        for (name, pointer) in SESSION_ROLE_SCHEMAS {
            let tool = entries.iter().find(|entry| entry["name"] == name).unwrap();
            let schema = tool.pointer(pointer).unwrap();
            assert_eq!(schema["enum"], serde_json::json!(roles), "{name}");
            let description = schema["description"].as_str().unwrap();
            assert!(description.contains("see enum"));
            assert!(!description.contains("qa-"));
        }
    }

    #[test]
    fn tools_list_and_initialize_advertise_configured_and_empty_session_roles() {
        let snapshot = RuntimeModelSnapshot::capture(
            &WorkspaceAgentConfig::from_runtime_allowlists([("claude", vec!["sonnet".into()])]),
            &FakeServeLocator(&["claude"]),
        );
        let roles = vec![
            "manager".to_owned(),
            "reviewer".to_owned(),
            "worker".to_owned(),
        ];
        let tools_with_roles =
            ServerTools::new_with_roles(&snapshot, McpToolFamilies::all(), roles.clone());
        let listed = tools_list_result(&tools_with_roles);
        let entries = listed["tools"].as_array().unwrap();

        for (name, pointer) in SESSION_ROLE_SCHEMAS {
            let tool = entries.iter().find(|entry| entry["name"] == name).unwrap();
            let role_schema = tool.pointer(pointer).unwrap();
            assert_eq!(role_schema["enum"], serde_json::json!(roles), "{name}");
            assert!(
                role_schema["description"]
                    .as_str()
                    .unwrap()
                    .contains("manager, reviewer, worker"),
                "{name}"
            );
        }

        let tools_without_roles = ServerTools::new(&snapshot, McpToolFamilies::all());
        let listed_empty = tools_list_result(&tools_without_roles);
        let empty_entries = listed_empty["tools"].as_array().unwrap();
        for (name, pointer) in SESSION_ROLE_SCHEMAS {
            let tool = empty_entries
                .iter()
                .find(|entry| entry["name"] == name)
                .unwrap();
            let role_schema = tool.pointer(pointer).unwrap();
            assert!(role_schema.get("enum").is_none(), "{name}");
            assert!(
                role_schema["description"]
                    .as_str()
                    .unwrap()
                    .contains("No session roles are currently advertised"),
                "{name}"
            );
        }

        // Defensive guard when a schema object lacks the role pointer.
        let mut bare = serde_json::json!({});
        super::apply_session_role_schema(
            &mut bare,
            ToolRoute::Session(usagi_core::infrastructure::ipc::SessionAction::Create),
            &roles,
        );
        assert_eq!(bare, serde_json::json!({}));

        // initialize.instructions reflects configured session roles via ServerCapabilities.
        let mut state = ServerState::AwaitingInitialize;
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        let init_reply = handle_line_with_client(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "9.9.9",
            &mut client,
            ServerCapabilities {
                tools: &tools_with_roles,
                caller_credential: Some("cred"),
                memory_root: Path::new("."),
            },
            &mut state,
        )
        .unwrap();
        let init_json: Value = serde_json::from_str(&init_reply).unwrap();
        assert!(
            init_json["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("manager, reviewer, worker")
        );
    }

    #[test]
    fn session_sleep_and_agent_inventory_enforce_caller_context_and_reject_spoofed_fields() {
        let valid_sleep = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"session_sleep","arguments":{"name":"alpha"}}}"#;
        let mut client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"slept": 1}))),
            requests: vec![],
        };
        let input = initialized_input(&format!("{valid_sleep}\n"));
        let mut out = Vec::new();
        serve_with_client_and_caller(
            input.as_bytes(),
            &mut out,
            "9.9.9",
            &mut client,
            "real-caller-token",
        )
        .unwrap();
        assert_eq!(client.requests.len(), 1);
        assert!(matches!(
            &client.requests[0],
            DaemonRequest::Session {
                action: usagi_core::infrastructure::ipc::SessionAction::Sleep,
                payload,
                ..
            } if payload["name"] == "alpha" && payload["_caller_credential"] == "real-caller-token"
        ));

        // Client-supplied `_caller_credential` is rejected at schema validation.
        let spoofed = r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"session_sleep","arguments":{"name":"alpha","_caller_credential":"spoofed"}}}"#;
        let mut spoof_client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        let mut spoof_out = Vec::new();
        serve_with_client_and_caller(
            initialized_input(&format!("{spoofed}\n")).as_bytes(),
            &mut spoof_out,
            "9.9.9",
            &mut spoof_client,
            "real-caller-token",
        )
        .unwrap();
        assert_eq!(spoof_client.requests.len(), 0);
        assert!(String::from_utf8(spoof_out).unwrap().contains("-32602"));

        // Without caller credential, session_sleep forwards without `_caller_credential`.
        let mut unauth_client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"slept": 0}))),
            requests: vec![],
        };
        let mut unauth_out = Vec::new();
        super::serve_with_client(
            input.as_bytes(),
            &mut unauth_out,
            "9.9.9",
            &mut unauth_client,
        )
        .unwrap();
        assert_eq!(unauth_client.requests.len(), 1);
        assert!(matches!(
            &unauth_client.requests[0],
            DaemonRequest::Session {
                action: usagi_core::infrastructure::ipc::SessionAction::Sleep,
                payload,
                ..
            } if payload["name"] == "alpha" && payload.get("_caller_credential").is_none()
        ));
    }

    #[test]
    fn agent_resume_inventory_enforces_caller_context_and_workspace_id() {
        let workspace = usagi_core::domain::id::WorkspaceId::new();
        let inv_req = format!(
            r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{{"name":"agent_resume_inventory","arguments":{{"workspace_id":"{workspace}"}}}}}}"#
        );
        let inv_input = initialized_input(&format!("{inv_req}\n"));
        let mut auth_inv = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"runtimes": []}))),
            requests: vec![],
        };
        let mut auth_inv_out = Vec::new();
        serve_with_client_and_caller(
            inv_input.as_bytes(),
            &mut auth_inv_out,
            "9.9.9",
            &mut auth_inv,
            "inv-token",
        )
        .unwrap();
        assert!(matches!(
            &auth_inv.requests[0],
            DaemonRequest::AgentInventory {
                workspace: actual,
                caller_context: Some(ctx),
            } if *actual == workspace && ctx.credential == "inv-token"
        ));

        let mut unauth_inv = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({"runtimes": []}))),
            requests: vec![],
        };
        let mut unauth_inv_out = Vec::new();
        super::serve_with_client(
            inv_input.as_bytes(),
            &mut unauth_inv_out,
            "9.9.9",
            &mut unauth_inv,
        )
        .unwrap();
        assert!(matches!(
            &unauth_inv.requests[0],
            DaemonRequest::AgentInventory {
                workspace: actual,
                caller_context: None,
            } if *actual == workspace
        ));

        let bad_inv_req = r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"agent_resume_inventory","arguments":{"workspace_id":"not-a-uuid"}}}"#;
        let mut bad_inv_client = RecordingClient {
            reply: Ok(DaemonReply::Ok(serde_json::json!({}))),
            requests: vec![],
        };
        let mut bad_inv_out = Vec::new();
        super::serve_with_client(
            initialized_input(&format!("{bad_inv_req}\n")).as_bytes(),
            &mut bad_inv_out,
            "9.9.9",
            &mut bad_inv_client,
        )
        .unwrap();
        assert_eq!(bad_inv_client.requests.len(), 0);
        assert!(String::from_utf8(bad_inv_out).unwrap().contains("-32602"));
    }
}
