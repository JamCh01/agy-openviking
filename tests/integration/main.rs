//! End-to-end integration tests for `ov-agy` against a local mock `axum` `OpenViking` server.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::{self, JoinHandle};
use tokio::time::Instant;

mod capture_off;
mod event_tags;
mod forget;
mod host;
mod import;
mod known_credentials;
mod late_transcript;
mod learned;
mod mcp_workspace;
mod offline_notice;
mod platforms;
mod private_turns;
mod recall_on_error;
mod recall_preview;
mod redact_preview;
mod resource_index;
mod resume;
mod retry;
mod server_conf;
mod session_config;
mod skill_experience;
mod statusline;
mod updates;

fn ov_agy_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ov-agy"))
}

#[derive(Debug, Clone)]
struct ObservedAuth {
    authorization: String,
    api_key: String,
}

#[derive(Debug, Clone)]
struct CapturedSessionMessage {
    session_id: String,
    body: Value,
}

#[derive(Debug)]
struct CommandOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

#[derive(Debug)]
struct TestConfigPaths {
    ov_home: PathBuf,
    plugin_data: PathBuf,
    cli_conf: PathBuf,
}

#[derive(Default)]
struct MockServerState {
    search_hits: AtomicUsize,
    last_search_body: Mutex<Option<Value>>,
    /// How long the context search takes to answer, in milliseconds.
    search_delay_ms: AtomicUsize,
    /// Status and body every message write gets instead of success.
    messages_error: Mutex<Option<(u16, Value)>>,
    observed_peers: Mutex<Vec<String>>,
    observed_auth_headers: Mutex<Vec<ObservedAuth>>,
    fail_messages_503: AtomicBool,
    gateway_html_messages: AtomicBool,
    batch_enabled: AtomicBool,
    batch_calls: AtomicUsize,
    session_meta_enabled: AtomicBool,
    pending_tokens: AtomicUsize,
    meta_requests: AtomicUsize,
    /// `PATCH /api/v1/sessions/{id}/config` bodies, by session.
    session_configs: Mutex<Vec<(String, Value)>>,
    /// Answer the config endpoint with 404, as servers before 0.4.14 do.
    session_config_missing: AtomicBool,
    /// `/health` version; empty means the default mock version.
    health_version: Mutex<String>,
    captured_messages: Mutex<Vec<CapturedSessionMessage>>,
    committed_sessions: Mutex<Vec<String>>,
    mcp_initialize_calls: AtomicUsize,
    mcp_initialized_notif_calls: AtomicUsize,
    mcp_active_session: Mutex<String>,
    mcp_deleted_sessions: Mutex<Vec<String>>,
    mcp_return_403: AtomicBool,
}

struct SpawnedServer {
    addr: SocketAddr,
    _handle: JoinHandle<()>,
}

async fn spawn_mock_ov_server(state: Arc<MockServerState>) -> SpawnedServer {
    spawn_mock_ov_server_with(state, Router::new()).await
}

/// The mock server plus the routes only one group of tests needs. `extra` may add a method to
/// a path the mock already serves, but not a method it already answers.
async fn spawn_mock_ov_server_with(
    state: Arc<MockServerState>,
    extra: Router<Arc<MockServerState>>,
) -> SpawnedServer {
    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/api/v1/system/status", get(handle_system_status))
        .route("/api/v1/fs/ls", get(handle_fs_ls))
        .route("/api/v1/content/read", get(|Query(params): Query<HashMap<String,String>>| async move {
            Json(json!({"status":"ok", "result":format!("Profile for {}",params["uri"])}))
        }))
        .route("/api/v1/sessions/{session_id}/context", get(|AxumPath(id): AxumPath<String>| async move {
            Json(json!({"status":"ok", "result":{"latest_archive_overview":format!("archive of {id}")}}))
        }))
        .route("/api/v1/search/search", post(handle_search))
        .route("/api/v1/sessions", post(handle_create_session))
        .route(
            "/api/v1/sessions/{session_id}/messages",
            post(handle_add_message),
        )
        .route(
            "/api/v1/sessions/{session_id}/messages/batch",
            post(handle_batch_add_messages),
        )
        .route("/api/v1/sessions/{session_id}", get(handle_get_session))
        .route(
            "/api/v1/sessions/{session_id}/config",
            patch(handle_session_config),
        )
        .route(
            "/api/v1/sessions/{session_id}/commit",
            post(handle_commit_session),
        )
        .route("/mcp", post(handle_mcp_post).delete(handle_mcp_delete))
        .merge(extra)
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("ephemeral loopback port must bind");
    let addr = listener
        .local_addr()
        .expect("listener must report local socket address");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    SpawnedServer {
        addr,
        _handle: handle,
    }
}

fn record_common_headers(state: &MockServerState, headers: &HeaderMap) {
    if let Some(peer) = headers
        .get("x-openviking-actor-peer")
        .and_then(|v| v.to_str().ok())
    {
        state
            .observed_peers
            .lock()
            .expect("observed_peers mutex should not be poisoned")
            .push(peer.to_string());
    }
    let authorization = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !authorization.is_empty() || !api_key.is_empty() {
        state
            .observed_auth_headers
            .lock()
            .expect("observed_auth_headers mutex should not be poisoned")
            .push(ObservedAuth {
                authorization,
                api_key,
            });
    }
}

async fn handle_health(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    record_common_headers(&state, &headers);
    let version = state.health_version.lock().unwrap().clone();
    Json(json!({
        "status": "ok",
        "healthy": true,
        "version": if version.is_empty() { "0.5.0-mock".to_string() } else { version },
        "auth_mode": "api_key",
        "user_id": "alice"
    }))
}

async fn handle_system_status(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    record_common_headers(&state, &headers);
    Json(json!({
        "status": "ok",
        "result": {
            "initialized": true,
            "user": "alice"
        }
    }))
}

async fn handle_fs_ls(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    record_common_headers(&state, &headers);
    let uri = params.get("uri").map_or("", String::as_str);
    let entries = match uri {
        "viking://~/skills" => json!([
            {
                "name": "rust-audit",
                "uri": "viking://user/alice/skills/rust-audit",
                "isDir": true,
                "abstract": "Audit Rust crates for unsafe blocks and musl compatibility."
            }
        ]),
        "viking://~/memories/entities" => json!([
            {"rel_path":"repo/format.md","abstract":"Rust style fixture", "isDir": false},
            {"rel_path":"repo/hidden.md","abstract":"denied fixture", "access":"denied"}
        ]),
        "viking://agent/skills" => json!([
            {
                "name": "deploy-runbook",
                "uri": "viking://agent/skills/deploy-runbook",
                "isDir": true,
                "abstract": "Shared production rollout checklist."
            }
        ]),
        _ => json!([]),
    };
    Json(json!({
        "status": "ok",
        "result": entries
    }))
}

async fn handle_search(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    record_common_headers(&state, &headers);
    state.search_hits.fetch_add(1, Ordering::SeqCst);
    *state
        .last_search_body
        .lock()
        .expect("last_search_body mutex should not be poisoned") = Some(body.clone());
    let delay = state.search_delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay as u64)).await;
    }

    let query = body.get("query").and_then(Value::as_str).unwrap_or("");
    Json(json!({
        "status": "ok",
        "result": {
            "rendered": format!("<memory uri=\"viking://user/alice/memories/preferences/arch.md\" type=\"preferences\" score=\"0.91\">Recalled note for: {query}</memory>"),
            "digest": "",
            "entries": [
                {
                    "uri": "viking://user/alice/memories/preferences/arch.md",
                    "category": "preferences",
                    "detail": "abstract",
                    "score": 0.91,
                    "text": format!("Recalled note for: {query}")
                }
            ],
            "stats": {
                "candidates": 1,
                "returned": 1,
                "used_tokens": 32,
                "rewrite": "off"
            }
        }
    }))
}

async fn handle_create_session(Json(body): Json<Value>) -> impl IntoResponse {
    let sid = body
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("agy-unknown");
    Json(json!({
        "status": "ok",
        "result": {
            "session_id": sid
        }
    }))
}

async fn handle_add_message(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    record_common_headers(&state, &headers);
    let injected = state
        .messages_error
        .lock()
        .expect("messages_error mutex should not be poisoned")
        .clone();
    if let Some((status, body)) = injected {
        return (
            StatusCode::from_u16(status).expect("a valid status"),
            Json(body),
        )
            .into_response();
    }
    if state.fail_messages_503.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "error",
                "error": {
                    "code": "UNAVAILABLE",
                    "message": "Simulated 503 outage"
                }
            })),
        )
            .into_response();
    }
    if state.gateway_html_messages.load(Ordering::SeqCst) {
        return (
            StatusCode::OK,
            [("content-type", "text/html")],
            "<html><body>Sign in to continue</body></html>",
        )
            .into_response();
    }

    state
        .captured_messages
        .lock()
        .expect("captured_messages mutex should not be poisoned")
        .push(CapturedSessionMessage {
            session_id: session_id.clone(),
            body,
        });

    Json(json!({
        "status": "ok",
        "result": {
            "session_id": session_id,
            "message_count": 1
        }
    }))
    .into_response()
}

async fn handle_batch_add_messages(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    record_common_headers(&state, &headers);
    if !state.batch_enabled.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    state.batch_calls.fetch_add(1, Ordering::SeqCst);
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let mut captured = state.captured_messages.lock().unwrap();
    for message in &messages {
        captured.push(CapturedSessionMessage {
            session_id: session_id.clone(),
            body: message.clone(),
        });
    }
    Json(json!({"status": "ok", "result": {"added": messages.len()}})).into_response()
}

async fn handle_session_config(
    State(state): State<Arc<MockServerState>>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if state.session_config_missing.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    state
        .session_configs
        .lock()
        .unwrap()
        .push((session_id.clone(), body.clone()));
    Json(json!({"status": "ok", "result": {"session_id": session_id, "auto_commit_policy": body["auto_commit_policy"]}}))
        .into_response()
}

async fn handle_get_session(
    State(state): State<Arc<MockServerState>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    state.meta_requests.fetch_add(1, Ordering::SeqCst);
    if !state.session_meta_enabled.load(Ordering::SeqCst) {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(json!({"status": "ok", "result": {
        "session_id": session_id,
        "pending_tokens": state.pending_tokens.load(Ordering::SeqCst)
    }}))
    .into_response()
}

async fn handle_commit_session(
    State(state): State<Arc<MockServerState>>,
    AxumPath(session_id): AxumPath<String>,
    Json(_body): Json<Value>,
) -> impl IntoResponse {
    state
        .committed_sessions
        .lock()
        .expect("committed_sessions mutex should not be poisoned")
        .push(session_id.clone());
    Json(json!({
        "status": "ok",
        "result": {
            "session_id": session_id,
            "status": "accepted",
            "task_id": "task-mock-1",
            "archived": true
        }
    }))
}

async fn handle_mcp_post(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record_common_headers(&state, &headers);

    if state.mcp_return_403.load(Ordering::SeqCst) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "status": "error",
                "error": {
                    "code": "PERMISSION_DENIED",
                    "message": "ROOT API keys cannot access /mcp"
                }
            })),
        )
            .into_response();
    }

    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let req_id = body.get("id").cloned().unwrap_or(Value::Null);

    if method == "initialize" {
        let n = state.mcp_initialize_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let new_sid = format!("mcp-sess-{n}");
        state
            .mcp_active_session
            .lock()
            .expect("mcp_active_session mutex should not be poisoned")
            .clone_from(&new_sid);

        let mut resp = Json(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "openviking-mock", "version": "0.5.0" }
            }
        }))
        .into_response();
        resp.headers_mut().insert(
            "mcp-session-id",
            HeaderValue::from_str(&new_sid).expect("session ID must be valid ASCII header"),
        );
        return resp;
    }

    let incoming_sid = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected_sid = state
        .mcp_active_session
        .lock()
        .expect("mcp_active_session mutex should not be poisoned")
        .clone();
    if incoming_sid.is_empty() || incoming_sid != expected_sid {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({
                "status": "error",
                "error": { "code": "NOT_FOUND", "message": "Session expired or unknown" }
            })),
        )
            .into_response();
    }

    if method == "notifications/initialized" {
        state
            .mcp_initialized_notif_calls
            .fetch_add(1, Ordering::SeqCst);
        return StatusCode::ACCEPTED.into_response();
    }

    if method == "tools/list" {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    { "name": "search", "description": "Context search" },
                    { "name": "read", "description": "Read viking:// URI" }
                ]
            }
        });
        let serialized = serde_json::to_string(&payload).expect("tools/list JSON should serialize");
        let sse_body = format!(": keep-alive\n\nevent: message\ndata: {serialized}\n\n");
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("mcp-session-id", incoming_sid)
            .body(Body::from(sse_body))
            .expect("SSE response builder must succeed");
    }

    if method == "tools/call" {
        let tool_name = body
            .get("params")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Json(json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{ "type": "text", "text": format!("Executed {tool_name} under {incoming_sid}") }],
                "isError": false
            }
        }))
        .into_response();
    }

    Json(json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {}
    }))
    .into_response()
}

async fn handle_mcp_delete(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(sid) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        state
            .mcp_deleted_sessions
            .lock()
            .expect("mcp_deleted_sessions mutex should not be poisoned")
            .push(sid.to_string());
    }
    StatusCode::NO_CONTENT
}

/// This binary with `envs`, and without what the environment of the test run says.
fn ov_agy_cmd(args: &[&str], envs: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(ov_agy_bin());
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for key in [
        "OPENVIKING_MEMORY_ENABLED",
        "OPENVIKING_URL",
        "OPENVIKING_BASE_URL",
        "OPENVIKING_API_KEY",
        "OPENVIKING_BEARER_TOKEN",
        "OPENVIKING_CLI_CONFIG_FILE",
        "OPENVIKING_CONFIG_FILE",
        "OPENVIKING_PLUGIN_DATA",
        "OPENVIKING_HOME",
        "OPENVIKING_PEER_ID",
        "OPENVIKING_CREDENTIAL_SOURCE",
        "OPENVIKING_CA_CERTS",
        "NODE_EXTRA_CA_CERTS",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "PLUGIN_DATA",
    ] {
        cmd.env_remove(key);
    }

    // A detached sweep started by SessionStart would race the test's own workers; the sweep
    // test runs `ov-agy sweep` directly instead.
    cmd.env("OPENVIKING_IDLE_SWEEP", "0");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd
}

fn run_hook_cmd(args: &[&str], stdin_json: &str, envs: &[(&str, &str)]) -> CommandOutput {
    let mut child = ov_agy_cmd(args, envs)
        .spawn()
        .expect("ov-agy binary must spawn");
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_json.as_bytes())
            .expect("writing hook JSON to stdin should succeed");
    }
    let output = child
        .wait_with_output()
        .expect("ov-agy process must finish");
    CommandOutput {
        exit_code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn active_wal_path(plugin_data: &Path) -> PathBuf {
    let paths: Vec<_> = fs::read_dir(plugin_data.join("wal"))
        .expect("WAL directory")
        .flatten()
        .map(|entry| entry.path().join("pending.jsonl"))
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(paths.len(), 1, "expected a single active WAL");
    paths[0].clone()
}

fn setup_test_ovcli(dir: &Path, base_url: &str, api_key: &str) -> TestConfigPaths {
    let ov_home = dir.join("ov-home");
    let plugin_data = dir.join("plugin-data");
    fs::create_dir_all(&ov_home).expect("ov-home directory should be created");
    fs::create_dir_all(&plugin_data).expect("plugin-data directory should be created");
    let cli_conf = ov_home.join("ovcli.conf");
    let config_body = serde_json::to_string_pretty(&json!({
        "url": base_url,
        "api_key": api_key,
        "plugin": {
            "antigravity": {
                "enabled": true
            }
        }
    }))
    .expect("ovcli.conf JSON must serialize");
    fs::write(&cli_conf, config_body).expect("ovcli.conf should be written");
    TestConfigPaths {
        ov_home,
        plugin_data,
        cli_conf,
    }
}

// ── Test 1: `PreToolUse` Guard ─────────────────────────────────────────────

#[test]
fn test_1_pre_tool_use_guard() {
    let temp_dir = TempDir::new().expect("tempdir should be created");
    let home = temp_dir
        .path()
        .to_str()
        .expect("tempdir path must be UTF-8");

    // 1. `viking://~/memories/foo.md` -> decision: "deny"
    let deny_res = run_hook_cmd(
        &["hook", "pre-tool"],
        r#"{"toolCall":{"id":"call_1","name":"view_file","args":{"AbsolutePath":"viking://~/memories/foo.md"}}}"#,
        &[("HOME", home)],
    );
    assert_eq!(deny_res.exit_code, 0, "pre-tool must exit 0 on deny");
    assert!(
        deny_res.stderr.is_empty(),
        "stderr must remain clean during normal hook execution, got: {}",
        deny_res.stderr
    );
    let deny_json: Value =
        serde_json::from_str(deny_res.stdout.trim()).expect("pre-tool stdout must be valid JSON");
    assert_eq!(
        deny_json["decision"], "deny",
        "viking:// URI must trigger decision=deny"
    );
    assert!(
        deny_json["reason"]
            .as_str()
            .unwrap_or("")
            .contains("viking://"),
        "deny reason must mention viking:// virtual filesystem"
    );

    // 2. Local `view_file` -> decision: "ask". The agy CLI before 1.5.30 denies a call
    //    answered with `{}`, as the desktop app may too, and `allow` would bypass the user's own
    //    permission rules, so reads are handed to the normal permission flow too.
    let read_res = run_hook_cmd(
        &["hook", "pre-tool"],
        r#"{"toolCall":{"id":"call_2","name":"view_file","args":{"AbsolutePath":"/Users/dev/project/README.md"}}}"#,
        &[("HOME", home)],
    );
    assert_eq!(read_res.exit_code, 0, "pre-tool must exit 0 on local reads");
    let read_json: Value =
        serde_json::from_str(read_res.stdout.trim()).expect("read output must be valid JSON");
    assert_eq!(
        read_json,
        json!({ "decision": "ask" }),
        "read-only view_file on local path must defer to the user's permission flow"
    );

    // 3. Local `write_to_file` -> decision: "ask" (never `{}`)
    let ask_res = run_hook_cmd(
        &["hook", "pre-tool"],
        r#"{"toolCall":{"id":"call_3","name":"write_to_file","args":{"TargetFile":"/Users/dev/project/src/lib.rs","CodeContent":"pub fn ok() {}"}}}"#,
        &[("HOME", home)],
    );
    assert_eq!(ask_res.exit_code, 0, "pre-tool must exit 0 on ask");
    assert_ne!(
        ask_res.stdout.trim(),
        "{}",
        "PreToolUse must never emit empty JSON object on write tools"
    );
    let ask_json: Value =
        serde_json::from_str(ask_res.stdout.trim()).expect("ask output must be valid JSON");
    assert_eq!(
        ask_json,
        json!({ "decision": "ask" }),
        "write_to_file on local path must return decision=ask"
    );
}

// ── Test 2: `PreInvocation` Loop Deduplication ─────────────────────────────

#[tokio::test]
async fn test_2_pre_invocation_loop_dedup() {
    let mock_state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock_state.clone()).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().expect("tempdir should be created");
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "user-key-valid-12345");

    let transcript_path = temp_dir.path().join("transcript.jsonl");
    fs::write(
        &transcript_path,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nHow should we structure rustls HTTP client timeouts?\n</USER_REQUEST>"}"#,
            "\n"
        ),
    )
    .expect("initial transcript should write");

    let envs_owned = vec![
        ("HOME".to_string(), temp_dir.path().display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
    ];

    // The initial (zero-based) invocation hits `/api/v1/search/search` once and returns `systemMessage.systemMessage`.
    let stdin_inv_1 = json!({
        "conversationId": "conv-loop-42",
        "workspacePaths": [temp_dir.path().display().to_string()],
        "transcriptPath": transcript_path.display().to_string(),
        "invocationNum": 0
    })
    .to_string();

    let out_inv_1 = task::spawn_blocking({
        let envs_clone = envs_owned.clone();
        move || {
            let refs: Vec<(&str, &str)> = envs_clone
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            run_hook_cmd(&["hook", "pre-invocation"], &stdin_inv_1, &refs)
        }
    })
    .await
    .expect("blocking task for invocation 1 should succeed");

    assert_eq!(out_inv_1.exit_code, 0, "pre-invocation 1 must exit 0");
    assert_eq!(
        mock_state.search_hits.load(Ordering::SeqCst),
        1,
        "first invocation of user turn must trigger exactly 1 search call"
    );

    let json_1: Value = serde_json::from_str(out_inv_1.stdout.trim())
        .expect("invocation 1 stdout must be valid JSON");
    assert!(
        json_1.get("decision").is_none(),
        "PreInvocation output must NEVER include a `decision` key"
    );
    assert!(
        !out_inv_1.stdout.contains("\"metadata\""),
        "PreInvocation output must NEVER include `metadata` (proto_utils.go panic hazard)"
    );
    let system_message = json_1["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("injectSteps[0].systemMessage.systemMessage must be present");
    assert!(
        system_message.contains("<openviking-context>"),
        "injected message must wrap recalled content in <openviking-context>"
    );
    assert!(
        system_message
            .contains("Recalled note for: How should we structure rustls HTTP client timeouts?"),
        "injected message must carry recalled server body"
    );

    let search_req = mock_state
        .last_search_body
        .lock()
        .expect("last_search_body mutex should not be poisoned")
        .clone()
        .expect("search body must have been recorded");
    assert_eq!(search_req["mode"], "context", "search mode must be context");
    assert_eq!(
        search_req["dedup_turns"], 5,
        "dedup_turns must default to 5"
    );
    assert_eq!(search_req["purpose"], "coding");
    assert!(search_req.get("quotas").is_none());
    assert_eq!(
        search_req["session_id"], "agy-conv-loop-42",
        "session_id must follow agy-<conversationId>"
    );

    let auth_hdrs = mock_state
        .observed_auth_headers
        .lock()
        .expect("observed_auth_headers mutex should not be poisoned")
        .clone();
    assert!(!auth_hdrs.is_empty(), "auth headers must be sent on search");
    assert_eq!(
        auth_hdrs[0].authorization, "Bearer user-key-valid-12345",
        "Authorization Bearer header must match configured key"
    );
    assert_eq!(
        auth_hdrs[0].api_key, "",
        "the key travels only as Bearer; X-API-Key would duplicate it"
    );

    // Append model tool-call step (same user turn) and invoke `invocationNum: 1`.
    let mut append_file = OpenOptions::new()
        .append(true)
        .open(&transcript_path)
        .expect("transcript file should open for append");
    writeln!(
        append_file,
        r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","content":"","tool_calls":[{{"name":"view_file"}}]}}"#
    )
    .expect("assistant step should append");
    drop(append_file);

    let stdin_inv_2 = json!({
        "conversationId": "conv-loop-42",
        "workspacePaths": [temp_dir.path().display().to_string()],
        "transcriptPath": transcript_path.display().to_string(),
        "invocationNum": 1
    })
    .to_string();

    let out_inv_2 = task::spawn_blocking({
        let envs_clone = envs_owned.clone();
        move || {
            let refs: Vec<(&str, &str)> = envs_clone
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            run_hook_cmd(&["hook", "pre-invocation"], &stdin_inv_2, &refs)
        }
    })
    .await
    .expect("blocking task for invocation 2 should succeed");

    assert_eq!(out_inv_2.exit_code, 0, "pre-invocation 2 must exit 0");
    assert_eq!(
        mock_state.search_hits.load(Ordering::SeqCst),
        1,
        "invocationNum 1 within same user turn must make ZERO network requests"
    );
    assert_eq!(
        out_inv_2.stdout.trim(),
        "{}",
        "deduplicated inner loop step must emit empty object `{{}}`"
    );

    // Append a new user turn -> search must fire again!
    let mut append_file = OpenOptions::new()
        .append(true)
        .open(&transcript_path)
        .expect("transcript file should open for second user turn");
    writeln!(
        append_file,
        r#"{{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nNow check SSE reconnection semantics\n</USER_REQUEST>"}}"#
    )
    .expect("second user turn should append");
    drop(append_file);

    let stdin_inv_3 = json!({
        "conversationId": "conv-loop-42",
        "workspacePaths": [temp_dir.path().display().to_string()],
        "transcriptPath": transcript_path.display().to_string(),
        "invocationNum": 0
    })
    .to_string();

    let out_inv_3 = task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = envs_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_hook_cmd(&["hook", "pre-invocation"], &stdin_inv_3, &refs)
    })
    .await
    .expect("blocking task for invocation 3 should succeed");

    assert_eq!(out_inv_3.exit_code, 0, "pre-invocation 3 must exit 0");
    assert_eq!(
        mock_state.search_hits.load(Ordering::SeqCst),
        2,
        "new user turn must trigger a second search request"
    );
    let json_3: Value = serde_json::from_str(out_inv_3.stdout.trim())
        .expect("invocation 3 stdout must be valid JSON");
    assert!(
        json_3["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .expect("invocation 3 systemMessage.systemMessage must be string")
            .contains("Now check SSE reconnection semantics"),
        "invocation 3 must inject recalled context for the new prompt"
    );
    let snapshot: Value = serde_json::from_str(
        &fs::read_to_string(paths.plugin_data.join("last-recall.json"))
            .expect("last-recall.json must live in the plugin data directory"),
    )
    .expect("last-recall.json must be JSON");
    assert_eq!(snapshot["outcome"], "injected");
    assert!(
        snapshot.get("query_preview").is_none(),
        "the snapshot must not keep prompt text"
    );
    assert!(
        !paths
            .ov_home
            .join("state")
            .join("last-recall.json")
            .exists(),
        "~/.openviking/state/last-recall.json belongs to the Claude Code plugin"
    );
}

// ── Test 3: Git Worktree Peer Normalization ────────────────────────────────

#[tokio::test]
async fn test_3_git_worktree_peer_normalization() {
    let mock_state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock_state.clone()).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().expect("tempdir should be created");
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "user-key-peer-test");

    let main_repo = temp_dir.path().join("repo-ssh");
    let main_git = main_repo.join(".git");
    let wt_admin = main_git.join("worktrees").join("subagent-wt-1");
    fs::create_dir_all(&wt_admin).expect("worktree git admin dir should be created");
    fs::write(
        main_git.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:AcmeOrg/CoreService.git\n",
    )
    .expect("main repo .git/config should write");

    let linked_wt = temp_dir.path().join("isolated-worktree-dir");
    let linked_wt_subdir = linked_wt.join("src").join("handlers");
    fs::create_dir_all(&linked_wt_subdir).expect("linked worktree subdir should be created");
    fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}\n", wt_admin.display()),
    )
    .expect("linked worktree .git pointer should write");
    fs::write(wt_admin.join("commondir"), "../..\n").expect("commondir file should write");

    let https_repo = temp_dir.path().join("repo-https");
    fs::create_dir_all(https_repo.join(".git")).expect("https repo .git dir should be created");
    fs::write(
        https_repo.join(".git").join("config"),
        "[remote \"origin\"]\n\turl = https://github.com/acmeorg/coreservice.git/\n",
    )
    .expect("https repo .git/config should write");

    let envs_vec = vec![
        ("HOME".to_string(), temp_dir.path().display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
    ];

    for (target_dir, expect_worktree) in [
        (&main_repo, false),
        (&linked_wt_subdir, true),
        (&https_repo, false),
    ] {
        let dir_str = target_dir.display().to_string();
        let envs_clone = envs_vec.clone();
        let doc_out = task::spawn_blocking(move || {
            let refs: Vec<(&str, &str)> = envs_clone
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            run_hook_cmd(
                &["doctor", "--json", "--offline", "--cwd", &dir_str],
                "",
                &refs,
            )
        })
        .await
        .expect("doctor blocking task should succeed");

        assert_eq!(doc_out.exit_code, 0, "doctor must exit 0");
        let report: Value = serde_json::from_str(doc_out.stdout.trim())
            .expect("doctor --json output must be valid JSON");
        assert_eq!(
            report["peer_id"], "github.com-acmeorg-coreservice",
            "main repo, worktree, and HTTPS clone must resolve to identical peer_id"
        );
        assert_eq!(
            report["git_is_worktree"],
            expect_worktree,
            "git_is_worktree mismatch for {}",
            target_dir.display()
        );
    }

    let start_stdin = json!({
        "conversationId": "conv-wt-check",
        "workspacePaths": [linked_wt_subdir.display().to_string()]
    })
    .to_string();
    let ss_out = task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = envs_vec
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_hook_cmd(&["hook", "session-start"], &start_stdin, &refs)
    })
    .await
    .expect("session-start blocking task should succeed");

    assert_eq!(ss_out.exit_code, 0, "session-start must exit 0");
    let ss_json: Value =
        serde_json::from_str(ss_out.stdout.trim()).expect("session-start stdout must be JSON");
    let ss_msg = ss_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("session-start must emit systemMessage.systemMessage");
    assert!(
        ss_msg.contains("<openviking-session>"),
        "session-start must include <openviking-session>"
    );
    assert!(
        ss_msg.contains("peer=github.com-acmeorg-coreservice"),
        "session-start banner must report normalized worktree peer"
    );
    assert!(
        ss_msg.contains("<available-skills>")
            && ss_msg.contains("rust-audit")
            && ss_msg.contains("deploy-runbook"),
        "session-start must inject remote skills from viking://~/skills and viking://agent/skills"
    );

    let peers = mock_state
        .observed_peers
        .lock()
        .expect("observed_peers mutex should not be poisoned")
        .clone();
    assert!(
        peers.iter().all(|p| p == "github.com-acmeorg-coreservice"),
        "every HTTP request from worktree must carry X-OpenViking-Actor-Peer=github.com-acmeorg-coreservice, got {peers:?}"
    );
}

// ── Test 4: `Worker` Sanitization & Offline WAL ────────────────────────────

#[tokio::test]
async fn test_4_worker_sanitization_and_offline_wal() {
    let mock_state = Arc::new(MockServerState::default());
    mock_state.fail_messages_503.store(true, Ordering::SeqCst);

    let server = spawn_mock_ov_server(mock_state.clone()).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().expect("tempdir should be created");
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "user-key-worker-999");

    let transcript_path = temp_dir.path().join("transcript.jsonl");
    fs::write(
        &transcript_path,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<openviking-context>\nsecret-old-memory\n</openviking-context>\n<openviking-session>banner</openviking-session>\n<USER_REQUEST>\nWe standardized on rustls-tls for static musl binaries.\n</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","content":"Confirmed: using rustls-tls with zero OpenSSL dependency.\n<available-skills>- stale-skill</available-skills>"}"#,
            "\n"
        ),
    )
    .expect("fixture transcript should write");

    let envs_vec = vec![
        ("HOME".to_string(), temp_dir.path().display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
        ("OPENVIKING_COMMIT_EVERY_TURNS".to_string(), "2".to_string()),
    ];

    // Phase 1: HTTP 503 -> sanitized turns must land in `wal/pending.jsonl`.
    let tp_str = transcript_path.display().to_string();
    let ws_str = temp_dir.path().display().to_string();
    let envs_clone = envs_vec.clone();
    let worker_1 = task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = envs_clone
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_hook_cmd(
            &[
                "worker",
                "--conversation-id",
                "conv-wal-1",
                "--transcript-path",
                &tp_str,
                "--cwd",
                &ws_str,
            ],
            "",
            &refs,
        )
    })
    .await
    .expect("worker phase 1 task should complete");
    assert_eq!(worker_1.exit_code, 0, "worker must exit 0 during HTTP 503");
    assert!(
        mock_state
            .captured_messages
            .lock()
            .expect("captured_messages mutex should not be poisoned")
            .is_empty(),
        "no messages should be recorded on server while returning 503"
    );

    let wal_path = active_wal_path(&paths.plugin_data);
    assert!(wal_path.is_file(), "WAL file must be created on HTTP 503");
    let wal_raw = fs::read_to_string(&wal_path).expect("WAL file should be readable");
    assert!(
        !wal_raw.contains("secret-old-memory"),
        "WAL must never persist unstripped <openviking-context> blocks"
    );
    assert!(
        wal_raw.contains("rustls-tls"),
        "WAL must contain the sanitized user message"
    );

    // Phase 2: Restore server (`200 OK`) and trigger `hook stop` (`fullyIdle: true`).
    mock_state.fail_messages_503.store(false, Ordering::SeqCst);

    let mut append_file = OpenOptions::new()
        .append(true)
        .open(&transcript_path)
        .expect("transcript should open for append");
    writeln!(
        append_file,
        r#"{{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"Also enable thin LTO in release profile."}}"#
    )
    .expect("third transcript line should append");
    drop(append_file);

    let stop_stdin = json!({
        "conversationId": "conv-wal-1",
        "workspacePaths": [temp_dir.path().display().to_string()],
        "transcriptPath": transcript_path.display().to_string(),
        "fullyIdle": true,
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();

    let stop_out = task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = envs_vec
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_hook_cmd(&["hook", "stop"], &stop_stdin, &refs)
    })
    .await
    .expect("stop hook blocking task should succeed");
    assert_eq!(stop_out.exit_code, 0, "stop hook must exit 0");
    assert_eq!(stop_out.stdout.trim(), "{}", "stop hook must emit `{{}}`");

    // The detached worker is a fresh process; under a loaded parallel run (or while macOS
    // scans a newly built binary) it can take several seconds to start.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let count = mock_state
            .captured_messages
            .lock()
            .expect("captured_messages mutex should not be poisoned")
            .len();
        if count >= 3 && !wal_path.exists() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for detached worker to replay WAL (captured={count}, wal_exists={})",
            wal_path.exists()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let captured = mock_state
        .captured_messages
        .lock()
        .expect("captured_messages mutex should not be poisoned")
        .clone();
    assert_eq!(
        captured.len(),
        3,
        "all 3 sanitized turns (2 from WAL + 1 new) must arrive in order"
    );
    for item in &captured {
        assert_eq!(
            item.session_id, "agy-conv-wal-1",
            "session ID must match agy-<conversationId>"
        );
        let serialized =
            serde_json::to_string(&item.body).expect("captured payload must serialize");
        assert!(
            !serialized.contains("secret-old-memory")
                && !serialized.contains("<openviking-context>")
                && !serialized.contains("<openviking-session>")
                && !serialized.contains("<available-skills>"),
            "captured payload must strip all injected XML blocks, got: {serialized}"
        );
    }
    assert_eq!(
        captured[0].body["parts"][0]["text"],
        "We standardized on rustls-tls for static musl binaries.",
        "first replayed turn text mismatch"
    );
    assert_eq!(
        captured[1].body["parts"][0]["text"],
        "Confirmed: using rustls-tls with zero OpenSSL dependency.",
        "second replayed turn text mismatch"
    );
    assert_eq!(
        captured[2].body["parts"][0]["text"], "Also enable thin LTO in release profile.",
        "new delta turn text mismatch"
    );

    // `OPENVIKING_COMMIT_EVERY_TURNS` is the server's message-count threshold now.
    let configs = mock_state.session_configs.lock().unwrap().clone();
    let policy = configs
        .iter()
        .find(|(session, _)| session == "agy-conv-wal-1")
        .map(|(_, body)| body["auto_commit_policy"].clone())
        .expect("the session's commit policy must be set once it exists");
    assert_eq!(policy["message_count_threshold"], 2);
    assert!(
        mock_state.committed_sessions.lock().unwrap().is_empty(),
        "between boundaries the server commits, not the plugin"
    );
    assert!(
        !wal_path.exists(),
        "pending.jsonl WAL file must be removed once fully replayed"
    );
}

// ── Test 5: `McpProxy` JSON + SSE + 404 Session Recovery + EOF DELETE ──────

#[tokio::test]
async fn test_5_mcp_proxy_json_sse_and_404_recovery() {
    let mock_state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock_state.clone()).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().expect("tempdir should be created");
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "user-key-mcp-777");

    let mut child = Command::new(ov_agy_bin())
        .arg("mcp-proxy")
        .env("HOME", temp_dir.path())
        .env("OPENVIKING_HOME", &paths.ov_home)
        .env("OPENVIKING_PLUGIN_DATA", &paths.plugin_data)
        .env("OPENVIKING_CLI_CONFIG_FILE", &paths.cli_conf)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("mcp-proxy child process must spawn");

    let mut child_stdin = child.stdin.take().expect("mcp-proxy stdin must be piped");
    let child_stdout = child.stdout.take().expect("mcp-proxy stdout must be piped");

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    thread::spawn(move || {
        let stdout_lines = BufReader::new(child_stdout).lines().map_while(Result::ok);
        for line in stdout_lines {
            let _ = tx.send(line);
        }
    });

    // 1. `initialize` -> `application/json` response + `mcp-session-id: mcp-sess-1`.
    writeln!(
        child_stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-03-26","capabilities":{{}},"clientInfo":{{"name":"agy","version":"1.5.13"}}}}}}"#
    )
    .expect("initialize frame should write to proxy stdin");
    child_stdin.flush().expect("proxy stdin should flush");

    let line1 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for initialize response")
        .expect("proxy stdout channel closed unexpectedly");
    let init_resp: Value =
        serde_json::from_str(&line1).expect("initialize stdout line must be valid JSON");
    assert_eq!(init_resp["id"], 1, "initialize response id must match");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"], "openviking-mock",
        "initialize response must preserve upstream payload"
    );
    assert_eq!(
        mock_state.mcp_initialize_calls.load(Ordering::SeqCst),
        1,
        "server should record 1 initialize call"
    );

    // 2. `notifications/initialized` (`202 Accepted` empty body -> zero stdout lines) + `tools/list` (`text/event-stream`).
    writeln!(
        child_stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .expect("initialized notification should write");
    writeln!(
        child_stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#
    )
    .expect("tools/list request should write");
    child_stdin.flush().expect("proxy stdin should flush");

    let line2 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for SSE tools/list response")
        .expect("proxy stdout channel closed unexpectedly");
    assert!(
        !line2.trim().is_empty(),
        "HTTP 202 notification must not emit blank lines to stdout"
    );
    let tools_resp: Value =
        serde_json::from_str(&line2).expect("SSE tools/list response must be single-line JSON");
    assert_eq!(tools_resp["id"], 2, "tools/list response id must be 2");
    assert_eq!(
        tools_resp["result"]["tools"][0]["name"], "search",
        "SSE data payload must be forwarded intact"
    );

    // 3. Invalidate `mcp-sess-1` (`404 Not Found`) -> proxy transparently re-initializes once (`mcp-sess-2`) and retries!
    *mock_state
        .mcp_active_session
        .lock()
        .expect("mcp_active_session mutex should not be poisoned") =
        "restarted-invalidated".to_string();

    writeln!(
        child_stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"read","arguments":{{"uri":"viking://resources/doc.md"}}}}}}"#
    )
    .expect("tools/call request should write");
    child_stdin.flush().expect("proxy stdin should flush");

    let line3 = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("timed out waiting for retried tools/call response")
        .expect("proxy stdout channel closed unexpectedly");
    let call_resp: Value =
        serde_json::from_str(&line3).expect("tools/call stdout frame must be valid JSON");
    assert_eq!(
        call_resp["id"], 3,
        "retried tools/call id must be preserved"
    );
    assert_eq!(
        call_resp["result"]["content"][0]["text"], "Executed read under mcp-sess-2",
        "retried tools/call must execute under newly recovered mcp-sess-2"
    );
    assert_eq!(
        mock_state.mcp_initialize_calls.load(Ordering::SeqCst),
        2,
        "proxy must replay initialize exactly once upon HTTP 404"
    );
    assert_eq!(
        mock_state
            .mcp_initialized_notif_calls
            .load(Ordering::SeqCst),
        2,
        "proxy must replay notifications/initialized during session recovery"
    );

    // 4. Close `stdin` (EOF) -> proxy must issue `DELETE /mcp` with `mcp-session-id: mcp-sess-2`.
    drop(child_stdin);
    let exit_status = task::spawn_blocking(move || child.wait().expect("child wait must succeed"))
        .await
        .expect("child wait task must join");
    assert!(exit_status.success(), "mcp-proxy must exit 0 on stdin EOF");

    let deleted = mock_state
        .mcp_deleted_sessions
        .lock()
        .expect("mcp_deleted_sessions mutex should not be poisoned")
        .clone();
    assert_eq!(
        deleted,
        vec!["mcp-sess-2".to_string()],
        "DELETE /mcp must clean up active mcp-sess-2 on shutdown"
    );
}

// ── Test 6: Root-Key 403 Guard & Offline Fail-Open Guarantee ───────────────

#[tokio::test]
async fn test_6_root_key_guard_and_fail_open_when_server_down() {
    let mock_state = Arc::new(MockServerState::default());
    mock_state.mcp_return_403.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock_state).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().expect("tempdir should be created");
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "root-admin-secret");
    let ov_conf = paths.ov_home.join("ov.conf");
    let ov_conf_body = serde_json::to_string_pretty(&json!({
        "server": {
            "port": server.addr.port(),
            "root_api_key": "root-admin-secret"
        }
    }))
    .expect("ov.conf JSON must serialize");
    fs::write(&ov_conf, ov_conf_body).expect("ov.conf should write");

    let envs_vec = [
        ("HOME".to_string(), temp_dir.path().display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
        (
            "OPENVIKING_CONFIG_FILE".to_string(),
            ov_conf.display().to_string(),
        ),
    ];

    let doc_out = task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = envs_vec
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_hook_cmd(&["doctor", "--json"], "", &refs)
    })
    .await
    .expect("doctor blocking task must succeed");

    assert_eq!(
        doc_out.exit_code, 0,
        "doctor must exit 0 even when /mcp 403s"
    );
    let doc: Value =
        serde_json::from_str(doc_out.stdout.trim()).expect("doctor stdout must be valid JSON");
    assert_eq!(
        doc["mcp_status_code"], 403,
        "doctor must report HTTP 403 on /mcp"
    );
    assert!(
        doc["root_key_warning"]
            .as_str()
            .unwrap_or("")
            .contains("ov config"),
        "doctor must surface remediation instructions via `ov config`"
    );
    assert!(
        !doc_out.stdout.contains("root-admin-secret"),
        "doctor output must mask raw API key"
    );

    // Fail-open check when server is unreachable.
    let home_str = temp_dir
        .path()
        .to_str()
        .expect("tempdir path must be UTF-8");
    let dead_envs = [
        ("HOME", home_str),
        ("OPENVIKING_MEMORY_ENABLED", "1"),
        ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
        ("OPENVIKING_URL", "http://127.0.0.1:9"),
        ("OPENVIKING_TIMEOUT_MS", "500"),
    ];
    let dead_out = run_hook_cmd(
        &["hook", "pre-invocation"],
        r#"{"conversationId":"dead-srv","lastUserInput":"test fail open"}"#,
        &dead_envs,
    );
    assert_eq!(
        dead_out.exit_code, 0,
        "hooks must exit 0 when OpenViking server is unreachable"
    );
    assert_eq!(
        dead_out.stdout.trim(),
        "{}",
        "unreachable server must emit safe no-op JSON `{{}}`"
    );
}

#[test]
fn test_7_marketplace_layout_and_launcher_contract() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    assert!(
        !manifest_dir.join("bin").exists(),
        "legacy bin/ directory must be removed"
    );

    let launcher_script = manifest_dir.join("scripts").join("ov-agy");
    assert!(
        launcher_script.is_file(),
        "scripts/ov-agy launcher must exist"
    );

    let fetch_script = manifest_dir.join("scripts").join("fetch-binary.sh");
    assert!(
        fetch_script.is_file(),
        "scripts/fetch-binary.sh helper must exist"
    );

    let launcher_content =
        fs::read_to_string(&launcher_script).expect("scripts/ov-agy should be readable");
    assert!(
        launcher_content.contains("$PLUGIN_ROOT_RESOLVED/scripts/fetch-binary.sh"),
        "scripts/ov-agy must invoke scripts/fetch-binary.sh via PLUGIN_ROOT_RESOLVED"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&launcher_script)
            .expect("scripts/ov-agy metadata should be readable")
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0, "scripts/ov-agy must be executable (0755)");

        let version_out = Command::new(&launcher_script)
            .arg("--version")
            .current_dir(&manifest_dir)
            .output()
            .expect("scripts/ov-agy --version should execute");
        assert!(
            version_out.status.success(),
            "scripts/ov-agy --version must exit 0"
        );
    }

    let legacy_launcher = concat!("bin/", "ov-agy");
    let hooks_raw =
        fs::read_to_string(manifest_dir.join("hooks.json")).expect("hooks.json must be readable");
    assert!(
        hooks_raw.contains("./scripts/ov-agy hook "),
        "hooks.json must invoke ./scripts/ov-agy via relative path"
    );
    assert!(
        !hooks_raw.contains(legacy_launcher) && !hooks_raw.contains("${"),
        "hooks.json must not reference legacy bin launcher or unexpanded shell variables"
    );

    let mcp_raw = fs::read_to_string(manifest_dir.join("mcp_config.json"))
        .expect("mcp_config.json must be readable");
    assert!(
        mcp_raw.contains("${PLUGIN_ROOT}/scripts/ov-agy"),
        "mcp_config.json must reference ${{PLUGIN_ROOT}}/scripts/ov-agy"
    );
    assert!(
        !mcp_raw.contains(legacy_launcher),
        "mcp_config.json must not reference legacy bin launcher"
    );

    let plugin_raw =
        fs::read_to_string(manifest_dir.join(".antigravity-plugin").join("plugin.json"))
            .expect("plugin.json must be readable");
    let plugin_val: Value =
        serde_json::from_str(&plugin_raw).expect("plugin.json must parse as valid JSON");

    assert_eq!(
        plugin_val.get("logo").and_then(Value::as_str),
        Some("assets/logo.svg"),
        "plugin.json must point logo to assets/logo.svg"
    );
    let logo_svg = fs::read_to_string(manifest_dir.join("assets").join("logo.svg"))
        .expect("assets/logo.svg must exist and be readable");
    assert!(
        logo_svg.contains("width=\"128\"")
            && logo_svg.contains("height=\"128\"")
            && logo_svg.contains("viewBox=\"0 0 128 128\""),
        "assets/logo.svg must be a 128x128 1:1 square SVG"
    );

    let desc_len = plugin_val
        .get("description")
        .and_then(Value::as_str)
        .expect("plugin.json must contain description")
        .chars()
        .count();
    assert!(
        (120..=160).contains(&desc_len),
        "plugin.json description length ({desc_len}) must be between 120 and 160 characters"
    );

    let author_present = plugin_val
        .get("author")
        .and_then(|author| {
            author
                .as_str()
                .or_else(|| author.get("name").and_then(Value::as_str))
        })
        .is_some_and(|name| !name.trim().is_empty());
    assert!(author_present, "plugin.json must include non-empty author");

    let rule_raw = fs::read_to_string(manifest_dir.join("rules").join("openviking-context.md"))
        .expect("rules/openviking-context.md must be readable");
    assert!(
        rule_raw.starts_with("---\ntrigger: always_on\n"),
        "rules/openviking-context.md frontmatter must declare trigger: always_on"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_8_cold_start_concurrent_fetch_and_sha256_guard() {
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;

    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return; // A release has nothing to download for an Intel Mac.
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let temp_dir = TempDir::new().expect("cold-start tempdir must create");

    // 1. Set up a synthetic plugin root WITHOUT target/{release,debug}/ov-agy and with
    //    a distinct version ("9.8.7") in .antigravity-plugin/plugin.json to verify dynamic parsing.
    let fake_plugin_root = temp_dir.path().join("plugin-root");
    let fake_manifest_dir = fake_plugin_root.join(".antigravity-plugin");
    let fake_scripts_dir = fake_plugin_root.join("scripts");
    fs::create_dir_all(&fake_manifest_dir).expect("fake manifest dir must create");
    fs::create_dir_all(&fake_scripts_dir).expect("fake scripts dir must create");

    let fake_manifest_body = serde_json::to_string_pretty(&json!({
        "name": "openviking",
        "version": "9.8.7",
        "description": "Synthetic manifest version for cold-start download verification"
    }))
    .expect("fake plugin.json must serialize");
    fs::write(fake_manifest_dir.join("plugin.json"), fake_manifest_body)
        .expect("fake plugin.json must write");

    for script_name in ["ov-agy", "fetch-binary.sh"] {
        let src = manifest_dir.join("scripts").join(script_name);
        let dst = fake_scripts_dir.join(script_name);
        fs::copy(&src, &dst).expect("launcher script must copy");
        let mut perms = fs::metadata(&dst)
            .expect("copied script metadata must read")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).expect("copied script must be chmod 0755");
    }

    // 2. Determine expected target triple matching scripts/fetch-binary.sh on this host.
    let expected_target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        (os, arch) => panic!("unsupported unix test host {os}/{arch}"),
    };
    let archive_name = format!("ov-agy-v9.8.7-{expected_target}.tar.gz");

    // 3. Package flat `ov-agy` archive identically to .github/workflows/release.yml.
    let stage_dist = temp_dir.path().join("dist");
    fs::create_dir_all(&stage_dist).expect("dist staging dir must create");
    let staged_bin = stage_dist.join("ov-agy");
    fs::copy(ov_agy_bin(), &staged_bin).expect("compiled ov-agy binary must copy to dist");
    let mut bin_perms = fs::metadata(&staged_bin)
        .expect("staged binary metadata must read")
        .permissions();
    bin_perms.set_mode(0o755);
    fs::set_permissions(&staged_bin, bin_perms).expect("staged binary must be executable");

    let archive_path = temp_dir.path().join(&archive_name);
    let tar_status = Command::new("tar")
        .arg("-C")
        .arg(&stage_dist)
        .arg("-czf")
        .arg(&archive_path)
        .arg("ov-agy")
        .status()
        .expect("system tar must execute");
    assert!(tar_status.success(), "tar archive creation must succeed");

    let archive_bytes = fs::read(&archive_path).expect("created tar.gz must be readable");
    let archive_sha256 = hex::encode(sha2::Sha256::digest(&archive_bytes));
    let good_checksums = format!("{archive_sha256}  {archive_name}\n");

    // 4. Spawn a local HTTP release server with a brief delay to force concurrent overlap.
    let archive_route = format!("/{archive_name}");
    let archive_bytes_shared = Arc::new(archive_bytes);
    let checksums_shared = Arc::new(Mutex::new(good_checksums));
    let archive_downloads = Arc::new(AtomicUsize::new(0));

    let dl_bytes = Arc::clone(&archive_bytes_shared);
    let dl_hits = Arc::clone(&archive_downloads);
    let cs_state = Arc::clone(&checksums_shared);

    let release_router = Router::new()
        .route(
            &archive_route,
            get(move || {
                let bytes = Arc::clone(&dl_bytes);
                let hits = Arc::clone(&dl_hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    (StatusCode::OK, (*bytes).clone())
                }
            }),
        )
        .route(
            "/checksums.txt",
            get(move || {
                let cs = cs_state
                    .lock()
                    .expect("checksums mutex should not be poisoned")
                    .clone();
                async move { (StatusCode::OK, cs) }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("release server listener must bind");
    let release_addr = listener
        .local_addr()
        .expect("release server addr must resolve");
    let release_base_url = format!("http://{release_addr}/");
    let release_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, release_router).await;
    });

    // 5. Launch TWO concurrent cold-start invocations (simulating mcp-proxy + SessionStart).
    let plugin_data_dir = temp_dir.path().join("plugin-data-good");
    let home_dir = temp_dir.path().join("empty-home");
    fs::create_dir_all(&home_dir).expect("empty home dir must create");

    let launcher_a = fake_scripts_dir.join("ov-agy");
    let root_a = fake_plugin_root.clone();
    let data_a = plugin_data_dir.clone();
    let home_a = home_dir.clone();
    let url_a = release_base_url.clone();

    let task_a = task::spawn_blocking(move || {
        let child = Command::new(&launcher_a)
            .arg("--version")
            .env("PLUGIN_ROOT", &root_a)
            .env("OPENVIKING_PLUGIN_DATA", &data_a)
            .env("OPENVIKING_RELEASE_BASE_URL", &url_a)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("HOME", &home_a)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("concurrent cold-start process A should spawn");
        let out = child
            .wait_with_output()
            .expect("concurrent cold-start process A should finish");
        CommandOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    });

    let launcher_b = fake_scripts_dir.join("ov-agy");
    let root_b = fake_plugin_root.clone();
    let data_b = plugin_data_dir.clone();
    let home_b = home_dir.clone();
    let url_b = release_base_url.clone();

    let task_b = task::spawn_blocking(move || {
        let mut child = Command::new(&launcher_b)
            .args(["hook", "session-start"])
            .env("PLUGIN_ROOT", &root_b)
            .env("OPENVIKING_PLUGIN_DATA", &data_b)
            .env("OPENVIKING_RELEASE_BASE_URL", &url_b)
            .env("OPENVIKING_MEMORY_ENABLED", "0")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("HOME", &home_b)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("concurrent cold-start process B should spawn");
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(br#"{"conversationId":"cold-start-race"}"#)
                .expect("session-start stdin write should succeed");
        }
        let out = child
            .wait_with_output()
            .expect("concurrent cold-start process B should finish");
        CommandOutput {
            exit_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        }
    });

    let (out_a, out_b) = tokio::join!(task_a, task_b);
    let out_a = out_a.expect("task A join must succeed");
    let out_b = out_b.expect("task B join must succeed");

    assert_eq!(
        out_a.exit_code, 0,
        "process A cold start failed: stderr={}",
        out_a.stderr
    );
    assert!(
        out_a.stdout.contains("ov-agy"),
        "process A stdout should report version, got: {}",
        out_a.stdout
    );

    assert_eq!(
        out_b.exit_code, 0,
        "process B cold start failed: stderr={}",
        out_b.stderr
    );
    assert_eq!(
        out_b.stdout.trim(),
        "{}",
        "download progress must stay on stderr so hook stdout remains pure JSON"
    );
    assert!(
        archive_downloads.load(Ordering::SeqCst) >= 1,
        "cold start must fetch archive from OPENVIKING_RELEASE_BASE_URL"
    );
    // A hook that raced process A may have started a background fetch; let it finish.
    let fetch_lock = plugin_data_dir.join("locks").join("fetch-v9.8.7.lock");
    let lock_deadline = std::time::Instant::now() + Duration::from_secs(30);
    while fetch_lock.exists() && std::time::Instant::now() < lock_deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !fetch_lock.exists(),
        "background fetch must release its lock"
    );

    let cached_bin = plugin_data_dir.join("bin").join("ov-agy-v9.8.7");
    assert!(
        cached_bin.is_file(),
        "versioned binary ov-agy-v9.8.7 (from plugin.json) must be installed atomically"
    );

    let bin_entries: Vec<String> = fs::read_dir(plugin_data_dir.join("bin"))
        .expect("cached bin dir must read")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        bin_entries,
        vec!["ov-agy-v9.8.7".to_string()],
        "no temporary staging files (.ov-agy.tmp.*) may remain after atomic mv -f"
    );

    // 5b. Verify Marketplace bundle layout where .antigravity-plugin/plugin.json is promoted
    //     to root plugin.json (with no .antigravity-plugin/ directory).
    let promoted_root = temp_dir.path().join("plugin-root-promoted");
    let promoted_scripts = promoted_root.join("scripts");
    fs::create_dir_all(&promoted_scripts).expect("promoted scripts dir must create");
    fs::write(
        promoted_root.join("plugin.json"),
        serde_json::to_string_pretty(&json!({
            "name": "openviking",
            "version": "9.8.7",
            "description": "Promoted root plugin.json layout for Marketplace bundles"
        }))
        .expect("promoted plugin.json must serialize"),
    )
    .expect("promoted root plugin.json must write");
    for script_name in ["ov-agy", "fetch-binary.sh"] {
        let src = manifest_dir.join("scripts").join(script_name);
        let dst = promoted_scripts.join(script_name);
        fs::copy(&src, &dst).expect("promoted script must copy");
        let mut perms = fs::metadata(&dst)
            .expect("promoted script metadata must read")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).expect("promoted script must be chmod 0755");
    }

    let promoted_data = temp_dir.path().join("plugin-data-promoted");
    let promoted_scripts_run = promoted_scripts.clone();
    let promoted_root_run = promoted_root.clone();
    let promoted_data_run = promoted_data.clone();
    let promoted_url = release_base_url.clone();
    let promoted_home = home_dir.clone();
    let promoted_out = task::spawn_blocking(move || {
        Command::new(promoted_scripts_run.join("ov-agy"))
            .arg("--version")
            .env("PLUGIN_ROOT", &promoted_root_run)
            .env("OPENVIKING_PLUGIN_DATA", &promoted_data_run)
            .env("OPENVIKING_RELEASE_BASE_URL", &promoted_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("HOME", &promoted_home)
            .output()
            .expect("promoted root plugin.json cold start must execute")
    })
    .await
    .expect("promoted cold-start blocking task must join");
    assert!(
        promoted_out.status.success(),
        "promoted root plugin.json cold start failed: stderr={}",
        String::from_utf8_lossy(&promoted_out.stderr)
    );
    assert!(
        promoted_data.join("bin").join("ov-agy-v9.8.7").is_file(),
        "promoted root plugin.json must resolve version 9.8.7 and install binary"
    );

    let direct_fetch_data = temp_dir.path().join("plugin-data-direct-fetch");
    let direct_url = release_base_url.clone();
    let direct_home = home_dir.clone();
    let direct_fetch_out = task::spawn_blocking(move || {
        Command::new(promoted_scripts.join("fetch-binary.sh"))
            .env("PLUGIN_ROOT", &promoted_root)
            .env("OPENVIKING_PLUGIN_DATA", &direct_fetch_data)
            .env("OPENVIKING_RELEASE_BASE_URL", &direct_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("HOME", &direct_home)
            .output()
            .expect("direct fetch-binary.sh fallback must execute")
    })
    .await
    .expect("direct fetch-binary.sh task must join");
    assert!(
        direct_fetch_out.status.success(),
        "fetch-binary.sh root plugin.json fallback failed: stderr={}",
        String::from_utf8_lossy(&direct_fetch_out.stderr)
    );

    // 5c. A cold PreToolUse must answer at once: agy fails the tool call when the hook times
    //     out or prints no decision, and a download cannot fit in the hook budget.
    let unreachable_data = temp_dir.path().join("plugin-data-unreachable");
    let cold_root = fake_plugin_root.clone();
    let cold_scripts = fake_scripts_dir.clone();
    let cold_data = unreachable_data.clone();
    let cold_home = home_dir.clone();
    let (cold_out, cold_elapsed) = task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let mut child = Command::new(cold_scripts.join("ov-agy"))
            .args(["hook", "pre-tool"])
            .env("PLUGIN_ROOT", &cold_root)
            .env("OPENVIKING_PLUGIN_DATA", &cold_data)
            .env(
                "OPENVIKING_RELEASE_BASE_URL",
                "http://127.0.0.1:9/unreachable",
            )
            .env("HOME", &cold_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cold pre-tool launcher must spawn");
        child
            .stdin
            .take()
            .expect("stdin must be piped")
            .write_all(br#"{"toolCall":{"id":"1","name":"read_file","args":{"Path":"/tmp/x"}}}"#)
            .expect("pre-tool stdin write must succeed");
        let out = child.wait_with_output().expect("cold pre-tool must finish");
        (out, started.elapsed())
    })
    .await
    .expect("cold pre-tool task must join");
    assert!(cold_out.status.success(), "cold pre-tool must exit 0");
    assert_eq!(
        String::from_utf8_lossy(&cold_out.stdout).trim(),
        r#"{"decision":"ask"}"#,
        "cold pre-tool must defer to the user's permission flow instead of blocking"
    );
    assert!(
        cold_elapsed < Duration::from_secs(2),
        "cold pre-tool must not wait for the download, took {cold_elapsed:?}"
    );
    let cold_lock = unreachable_data.join("locks").join("fetch-v9.8.7.lock");
    let lock_deadline = std::time::Instant::now() + Duration::from_secs(30);
    while cold_lock.exists() && std::time::Instant::now() < lock_deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !cold_lock.exists(),
        "a failed background fetch must release its lock so the next hook retries"
    );
    assert!(
        !unreachable_data.join("bin").join("ov-agy-v9.8.7").exists(),
        "an unreachable release must not leave a binary behind"
    );

    // 5d. agy asks for the status line several times a second, so a cold start prints nothing and
    //     leaves the download to the background fetch. This release holds the archive back until
    //     the command has returned.
    let returned = Arc::new(tokio::sync::Semaphore::new(0));
    let (held, held_bytes) = (Arc::clone(&returned), Arc::clone(&archive_bytes_shared));
    let held_checksums = checksums_shared.lock().unwrap().clone();
    let held_release = Router::new()
        .route(
            &archive_route,
            get(move || async move {
                let _permit = held.acquire().await;
                (*held_bytes).clone()
            }),
        )
        .route("/checksums.txt", get(move || async move { held_checksums }));
    let held_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let held_url = format!("http://{}", held_listener.local_addr().unwrap());
    let held_handle = tokio::spawn(async move {
        let _ = axum::serve(held_listener, held_release).await;
    });
    let line_data = temp_dir.path().join("plugin-data-statusline");
    let mut line_cmd = Command::new(fake_scripts_dir.join("ov-agy"));
    line_cmd
        .arg("statusline")
        .env("PLUGIN_ROOT", &fake_plugin_root)
        .env("OPENVIKING_PLUGIN_DATA", &line_data)
        .env("OPENVIKING_RELEASE_BASE_URL", &held_url)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("HOME", &home_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut status_line = move || {
        let mut child = line_cmd.spawn().unwrap();
        // More than a pipe holds: the write fails when the command exits without reading it.
        let input = vec![b' '; 1 << 20];
        let read = child.stdin.take().unwrap().write_all(&input).is_ok();
        (read, child.wait_with_output().unwrap())
    };
    let (read, cold, status_line) = task::spawn_blocking(move || {
        let (read, out) = status_line();
        (read, out, status_line)
    })
    .await
    .unwrap();
    assert!(cold.status.success(), "a cold status line must exit 0");
    assert!(
        cold.stdout.is_empty() && cold.stderr.is_empty(),
        "a cold status line must print nothing: {cold:?}"
    );
    assert!(read, "agy's input must be read to the end");
    let line_bin = line_data.join("bin").join("ov-agy-v9.8.7");
    assert!(!line_bin.exists(), "the archive is still held back");
    returned.add_permits(1);
    let line_lock = line_data.join("locks").join("fetch-v9.8.7.lock");
    let install_deadline = std::time::Instant::now() + Duration::from_secs(60);
    while (!line_bin.exists() || line_lock.exists()) && std::time::Instant::now() < install_deadline
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(line_bin.exists(), "the background fetch must install it");
    let (_, warm) = task::spawn_blocking(status_line).await.unwrap();
    let line = String::from_utf8_lossy(&warm.stdout);
    assert!(
        line.starts_with("OpenViking"),
        "the next one runs the binary: {line:?}"
    );
    held_handle.abort();

    // 6. Verify SHA-256 mismatch aborts before placing any binary.
    *checksums_shared
        .lock()
        .expect("checksums mutex should not be poisoned") = format!(
        "0000000000000000000000000000000000000000000000000000000000000000  {archive_name}\n"
    );

    let bad_data_dir = temp_dir.path().join("plugin-data-tampered");
    let bad_scripts_dir = fake_scripts_dir.clone();
    let bad_plugin_root = fake_plugin_root.clone();
    let bad_data_dir_clone = bad_data_dir.clone();
    let bad_url = release_base_url.clone();
    let bad_home = home_dir.clone();
    let bad_out = task::spawn_blocking(move || {
        Command::new(bad_scripts_dir.join("ov-agy"))
            .arg("--version")
            .env("PLUGIN_ROOT", &bad_plugin_root)
            .env("OPENVIKING_PLUGIN_DATA", &bad_data_dir_clone)
            .env("OPENVIKING_RELEASE_BASE_URL", &bad_url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("HOME", &bad_home)
            .output()
            .expect("tampered cold-start process should execute")
    })
    .await
    .expect("tampered cold-start blocking task should join");
    assert!(
        !bad_out.status.success(),
        "SHA-256 mismatch must fail closed"
    );
    assert!(
        !bad_data_dir.join("bin").join("ov-agy-v9.8.7").exists(),
        "tampered archive must never be written to destination binary path"
    );

    release_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_9_review_regressions_hooks_mcp_and_auth_wal() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let hooks_raw =
        fs::read_to_string(manifest_dir.join("hooks.json")).expect("hooks.json must be readable");
    let hooks: Value = serde_json::from_str(&hooks_raw).expect("hooks.json must be JSON");
    let matcher = hooks["openviking"]["PreToolUse"][0]["matcher"]
        .as_str()
        .expect("PreToolUse needs a matcher");
    let matcher = regex::Regex::new(&format!("^(?:{matcher})$")).expect("matcher must compile");
    for required_tool in [
        "view_file",
        "read_file",
        "write_to_file",
        "write_file",
        "replace_file_content",
        "multi_replace_file_content",
        "edit_file",
        "sed_file",
        "notebook_edit",
        "list_dir",
        "grep_search",
        "find_by_name",
    ] {
        assert!(
            matcher.is_match(required_tool),
            "hooks.json PreToolUse matcher must cover {required_tool}"
        );
    }
    for skipped in ["run_command", "call_mcp_tool", "command_status"] {
        assert!(
            !matcher.is_match(skipped),
            "{skipped} needs no URI guard; the hook would only cost time"
        );
    }

    // 1. Verify mcp-proxy never hangs on 200 OK non-JSON gateway HTML, premature SSE close,
    //    and forwards JSON-RPC 2.0 batch arrays cleanly.
    let mcp_router = Router::new().route(
        "/mcp",
        post(|body: Json<Value>| async move {
            let payload = body.0;
            if let Some(arr) = payload.as_array() {
                let mut batch_replies = Vec::new();
                for item in arr {
                    if let Some(id) = item.get("id") {
                        batch_replies.push(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "batch_ok": true }
                        }));
                    }
                }
                return (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    serde_json::to_string(&batch_replies).expect("batch reply must serialize"),
                )
                    .into_response();
            }

            let req_id = payload.get("id").and_then(Value::as_str).unwrap_or("");
            match req_id {
                "html-200" => (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    "<html><body>SSO Login Required</body></html>".to_string(),
                )
                    .into_response(),
                "sse-empty" => (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    ": keepalive\n\n".to_string(),
                )
                    .into_response(),
                _ => Json(json!({
                    "jsonrpc": "2.0",
                    "id": payload.get("id").cloned().unwrap_or(Value::Null),
                    "result": { "ok": true }
                }))
                .into_response(),
            }
        }),
    );

    let mcp_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("custom mcp test listener must bind");
    let mcp_addr = mcp_listener
        .local_addr()
        .expect("custom mcp test addr must resolve");
    let mcp_handle = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_router).await;
    });

    let temp_dir = TempDir::new().expect("regression tempdir must create");
    let mcp_base_url = format!("http://{mcp_addr}");
    let paths = setup_test_ovcli(temp_dir.path(), &mcp_base_url, "user-key-valid");

    let home_root = temp_dir.path().to_path_buf();
    let ov_home_path = paths.ov_home.clone();
    let pdata_path = paths.plugin_data.clone();
    let cliconf_path = paths.cli_conf.clone();

    let proxy_lines = task::spawn_blocking(move || {
        let mut child = Command::new(ov_agy_bin())
            .arg("mcp-proxy")
            .env("HOME", &home_root)
            .env("OPENVIKING_HOME", &ov_home_path)
            .env("OPENVIKING_PLUGIN_DATA", &pdata_path)
            .env("OPENVIKING_CLI_CONFIG_FILE", &cliconf_path)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("mcp-proxy process must spawn");

        let mut stdin = child.stdin.take().expect("mcp-proxy stdin must open");
        let stdout = child.stdout.take().expect("mcp-proxy stdout must open");
        let mut reader = BufReader::new(stdout);

        let mut results = Vec::new();
        for frame in [
            r#"{"jsonrpc":"2.0","id":"html-200","method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":"sse-empty","method":"tools/call"}"#,
            r#"[{"jsonrpc":"2.0","id":"batch-1","method":"ping"}]"#,
        ] {
            writeln!(stdin, "{frame}").expect("request frame write must succeed");
            stdin.flush().expect("request frame flush must succeed");

            let mut reply_line = String::new();
            reader
                .read_line(&mut reply_line)
                .expect("mcp-proxy must emit a response line without hanging");
            results.push(reply_line);
        }

        drop(stdin);
        let _ = child.wait();
        results
    })
    .await
    .expect("mcp-proxy blocking task must join");

    let html_err: Value = serde_json::from_str(proxy_lines[0].trim())
        .expect("HTML 200 fallback must be valid JSON-RPC");
    assert_eq!(
        html_err.get("id").and_then(Value::as_str),
        Some("html-200"),
        "HTML 200 error frame must preserve request id"
    );
    assert!(
        html_err.get("error").is_some(),
        "HTML 200 response must translate into a JSON-RPC error object"
    );

    let sse_err: Value = serde_json::from_str(proxy_lines[1].trim())
        .expect("empty SSE stream fallback must be valid JSON-RPC");
    assert_eq!(
        sse_err.get("id").and_then(Value::as_str),
        Some("sse-empty"),
        "empty SSE error frame must preserve request id"
    );
    assert!(
        sse_err.get("error").is_some(),
        "premature SSE close must emit a JSON-RPC error object"
    );

    let batch_ok: Value = serde_json::from_str(proxy_lines[2].trim())
        .expect("batch JSON-RPC reply must parse as JSON");
    assert!(
        batch_ok.is_array(),
        "JSON-RPC batch array must receive batch array response, got: {batch_ok}"
    );

    mcp_handle.abort();

    // 2. Verify HTTP 403 Forbidden during worker capture preserves turns in offline WAL
    //    and replays cleanly once credentials are fixed.
    let reject_403 = Arc::new(AtomicBool::new(true));
    let saved_msgs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let flag_403 = Arc::clone(&reject_403);
    let saved_clone = Arc::clone(&saved_msgs);
    let capture_router = Router::new()
        .route(
            "/api/v1/sessions/{session_id}/messages",
            post(move |body: Json<Value>| {
                let flag = Arc::clone(&flag_403);
                let store = Arc::clone(&saved_clone);
                async move {
                    if flag.load(Ordering::SeqCst) {
                        (
                            StatusCode::FORBIDDEN,
                            Json(json!({
                                "status": "error",
                                "error": { "code": "FORBIDDEN", "message": "Root key forbidden" }
                            })),
                        )
                            .into_response()
                    } else {
                        store
                            .lock()
                            .expect("saved_msgs mutex should not be poisoned")
                            .push(body.0);
                        Json(json!({ "status": "ok", "result": {} })).into_response()
                    }
                }
            }),
        )
        .route(
            "/api/v1/sessions/{session_id}/commit",
            post(|| async { Json(json!({ "status": "ok", "result": {} })) }),
        );

    let cap_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("capture test listener must bind");
    let cap_addr = cap_listener
        .local_addr()
        .expect("capture test addr must resolve");
    let cap_handle = tokio::spawn(async move {
        let _ = axum::serve(cap_listener, capture_router).await;
    });

    let auth_temp = TempDir::new().expect("auth wal tempdir must create");
    let cap_paths = setup_test_ovcli(
        auth_temp.path(),
        &format!("http://{cap_addr}"),
        "bad-root-key",
    );
    let transcript_file = auth_temp.path().join("transcript.jsonl");
    fs::write(
        &transcript_file,
        r#"{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"Important decision while key is 403"}
"#,
    )
    .expect("transcript should write");

    let run_worker_once =
        |root: PathBuf, ovh: PathBuf, pdata: PathBuf, clic: PathBuf, tp: PathBuf| {
            task::spawn_blocking(move || {
                Command::new(ov_agy_bin())
                    .args([
                        "worker",
                        "--conversation-id",
                        "conv-auth-403",
                        "--transcript-path",
                        tp.to_str().expect("transcript path must be UTF-8"),
                    ])
                    .env("HOME", &root)
                    .env("OPENVIKING_HOME", &ovh)
                    .env("OPENVIKING_PLUGIN_DATA", &pdata)
                    .env("OPENVIKING_CLI_CONFIG_FILE", &clic)
                    .env("NO_PROXY", "127.0.0.1,localhost")
                    .env("no_proxy", "127.0.0.1,localhost")
                    .status()
                    .expect("worker command must execute")
            })
        };

    let status_first = run_worker_once(
        auth_temp.path().to_path_buf(),
        cap_paths.ov_home.clone(),
        cap_paths.plugin_data.clone(),
        cap_paths.cli_conf.clone(),
        transcript_file.clone(),
    )
    .await
    .expect("first worker task must join");
    assert!(status_first.success(), "worker on 403 must exit 0");

    let wal_file = active_wal_path(&cap_paths.plugin_data);
    assert!(
        wal_file.is_file(),
        "HTTP 403 during capture must preserve turn in its scoped WAL"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wal_mode = fs::metadata(&wal_file)
            .expect("wal file metadata must read")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(wal_mode, 0o600, "the pending WAL must have 0600 mode");
    }

    reject_403.store(false, Ordering::SeqCst);
    let original = fs::read_to_string(&cap_paths.cli_conf).unwrap();
    fs::write(
        &cap_paths.cli_conf,
        original.replace("bad-root-key", "other-tenant"),
    )
    .unwrap();
    let legacy = cap_paths.plugin_data.join("wal/pending.jsonl");
    let queued = fs::read(&wal_file).unwrap();
    fs::write(&legacy, &queued).unwrap();
    let other = run_worker_once(
        auth_temp.path().to_owned(),
        cap_paths.ov_home.clone(),
        cap_paths.plugin_data.clone(),
        cap_paths.cli_conf.clone(),
        transcript_file.clone(),
    )
    .await
    .unwrap();
    assert!(other.success());
    assert!(saved_msgs.lock().unwrap().is_empty());
    assert_eq!(fs::read(&wal_file).unwrap(), queued);
    fs::write(&cap_paths.cli_conf, original).unwrap();
    let status_second = run_worker_once(
        auth_temp.path().to_path_buf(),
        cap_paths.ov_home.clone(),
        cap_paths.plugin_data.clone(),
        cap_paths.cli_conf.clone(),
        transcript_file,
    )
    .await
    .expect("second worker task must join");
    assert!(
        status_second.success(),
        "worker replay after 403 fix must exit 0"
    );
    assert!(
        !wal_file.exists(),
        "the scoped WAL must be drained and removed once credentials succeed"
    );
    assert_eq!(
        saved_msgs
            .lock()
            .expect("saved_msgs mutex should not be poisoned")
            .len(),
        1,
        "queued 403 turn must be replayed exactly once"
    );

    assert_eq!(fs::read(legacy).unwrap(), queued);
    cap_handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_uses_pending_user_input_once_and_skips_model_wakeups() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    let mut steps = String::from("{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"Previous prompt\"}\n{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"Previous reply\"}\n");
    fs::write(&transcript, &steps).unwrap();
    let ask = |text: &str, initial_steps, invocation| {
        let input = json!({"conversationId":"pending","cwd":temp.path(),"transcriptPath":transcript,
            "initialNumSteps":initial_steps,"invocationNum":invocation,"lastUserInput":text});
        run_hook_cmd(
            &["hook", "pre-invocation"],
            &input.to_string(),
            &[
                ("HOME", temp.path().to_str().unwrap()),
                (
                    "OPENVIKING_CLI_CONFIG_FILE",
                    paths.cli_conf.to_str().unwrap(),
                ),
                ("OPENVIKING_RECALL_LIMIT", "10"),
                ("OPENVIKING_RECALL_MAX_TOKENS", "900"),
                ("OPENVIKING_RECALL_REWRITE", "server"),
            ],
        )
        .stdout
    };
    assert_eq!(ask("Previous prompt", 2, 0).trim(), "{}");
    assert!(ask("New question", 3, 0).contains("New question"));
    let body = mock.last_search_body.lock().unwrap().clone().unwrap();
    assert_eq!(
        body["quotas"],
        json!({"events":1,"entities":2,"preferences":1,"experiences":1,"resources":3,"skills":2})
    );
    assert_eq!(body["max_tokens"], 900);
    assert_eq!(body["rewrite"], true);
    steps.push_str("{\"step_index\":2,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"New question\"}\n");
    fs::write(&transcript, &steps).unwrap();
    assert_eq!(ask("New question", 3, 0).trim(), "{}");
    assert_eq!(ask("New question", 3, 1).trim(), "{}");
    steps.push_str("{\"step_index\":3,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"content\":\"New question\"}\n");
    fs::write(&transcript, steps).unwrap();
    assert!(ask("New question", 4, 0).contains("New question"));
    assert_eq!(mock.search_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_migrates_the_cursor_and_waits_for_finished_steps() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let short = temp.path().join("transcript.jsonl");
    let full = temp.path().join("transcript_full.jsonl");
    let run = |file: &Path| {
        let out = run_hook_cmd(
            &[
                "worker",
                "--conversation-id",
                "migration",
                "--transcript-path",
                file.to_str().unwrap(),
                "--cwd",
                temp.path().to_str().unwrap(),
            ],
            "",
            &[
                ("HOME", temp.path().to_str().unwrap()),
                (
                    "OPENVIKING_CLI_CONFIG_FILE",
                    paths.cli_conf.to_str().unwrap(),
                ),
                (
                    "OPENVIKING_PLUGIN_DATA",
                    paths.plugin_data.to_str().unwrap(),
                ),
                ("OPENVIKING_COMMIT_EVERY_TURNS", "9"),
            ],
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    };
    let user =
        json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","content":"first"});
    fs::write(&short, format!("{user}\n")).unwrap();
    run(&short);
    let mut complete_user = user;
    complete_user["content"] =
        json!("first message, originally shortened in the summary transcript");
    let canceled = json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"CANCELED","content":"canceled draft"});
    let internal = json!({"step_index":2,"type":"USER_INPUT","source":"SYSTEM_SDK","status":"WAITING","content":"internal reminder"});
    let mut answer =
        json!({"step_index":3,"type":"PLANNER_RESPONSE","status":"GENERATING","content":"draft"});
    let prefix = format!("{complete_user}\n{canceled}\n{internal}\n");
    fs::write(&full, format!("{prefix}{answer}\n")).unwrap();
    run(&short);
    assert_eq!(mock.captured_messages.lock().unwrap().len(), 1);
    // A version predating the transcript marker could already have read the full file.
    let state_path = paths.plugin_data.join("state/migration.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("transcript_full");
    fs::write(&state_path, saved.to_string()).unwrap();
    answer["status"] = json!("DONE");
    answer["content"] = json!("finished answer");
    fs::write(&full, format!("{prefix}{answer}\n")).unwrap();
    run(&full);
    run(&short);
    let messages = mock.captured_messages.lock().unwrap();
    let text: Vec<_> = messages
        .iter()
        .map(|msg| msg.body["parts"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(text, ["first", "finished answer"]);
    assert!(
        mock.committed_sessions.lock().unwrap().is_empty(),
        "two short messages stay below the token threshold; the idle sweep commits them later"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_profiles_indexes_and_archive_respect_auto_inject() {
    let state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(state).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "test-key");
    let run = |disabled| {
        let out = run_hook_cmd(
            &["hook", "session-start"],
            &json!({"conversationId":"resume","cwd":temp.path()}).to_string(),
            &[
                ("HOME", temp.path().to_str().unwrap()),
                (
                    "OPENVIKING_CLI_CONFIG_FILE",
                    paths.cli_conf.to_str().unwrap(),
                ),
                ("OPENVIKING_PEER_ID", "project"),
                ("OPENVIKING_NO_AUTO_INJECT", disabled),
                (
                    "OPENVIKING_PLUGIN_DATA",
                    paths.plugin_data.to_str().unwrap(),
                ),
            ],
        );
        let body: Value = serde_json::from_str(&out.stdout).unwrap();
        body["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let enabled = run("0");
    for expected in [
        "<openviking-context source=\"startup\">",
        "<user-profile uri=\"viking://~/memories/profile.md\">",
        "<user-profile uri=\"viking://~/peers/project/memories/profile.md\">",
        "<available-memories>",
        "  viking://~/memories/entities/",
        "    - repo/format.md — Rust style fixture",
        "<available-skills>",
        "    - rust-audit — Audit Rust crates",
        "    - deploy-runbook — Shared production rollout checklist.",
    ] {
        assert!(enabled.contains(expected), "{expected}\n{enabled}");
    }
    assert!(!enabled.contains("denied fixture"));
    assert!(
        !enabled.contains("archive of"),
        "a new conversation has no archive, so SessionStart does not ask for one"
    );
    let audit = fs::read_to_string(paths.plugin_data.join("last-inject.md"))
        .expect("the injected context is kept for audits");
    assert!(audit.contains("source=startup") && audit.contains("repo/format.md"));
    let disabled = run("1");
    assert!(disabled.contains("<openviking-session>"));
    for absent in ["profile.md", "Rust style fixture", "rust-audit"] {
        assert!(!disabled.contains(absent), "{absent}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_changed_roots_replace_the_stateful_upstream_session() {
    let state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(state.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "test-key");
    let mut child = Command::new(ov_agy_bin())
        .arg("mcp-proxy")
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", temp.path())
        .env("PLUGIN_ROOT", temp.path())
        .env("OPENVIKING_CLI_CONFIG_FILE", paths.cli_conf)
        // The proxy names the peer only for actor-scoped recall.
        .env("OPENVIKING_RECALL_PEER_SCOPE", "actor")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |frame: Value| writeln!(input, "{frame}").unwrap();
    let mut read = || serde_json::from_str::<Value>(&output.next().unwrap().unwrap()).unwrap();
    send(
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"capabilities":{"roots":{"listChanged":true}}}}),
    );
    assert_eq!(read()["id"], 0);
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    for peer in ["one", "two"] {
        let work = temp.path().join(format!("repo {peer}"));
        fs::create_dir_all(work.join(".openviking")).unwrap();
        fs::write(
            work.join(".openviking/config.json"),
            json!({"peer":{"id":peer}}).to_string(),
        )
        .unwrap();
        send(json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}));
        send(json!({"jsonrpc":"2.0","id":peer,"method":"tools/call","params":{"name":"read"}}));
        let roots = read();
        assert_eq!(roots["method"], "roots/list");
        let uri = url::Url::from_directory_path(&work).unwrap();
        send(json!({"jsonrpc":"2.0","id":roots["id"],"result":{"roots":[{"uri":uri.as_str()}]}}));
        let result = read();
        assert_eq!(result["id"], peer);
        assert_eq!(result["result"]["isError"], false);
        assert_eq!(state.observed_peers.lock().unwrap().last().unwrap(), peer);
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert_eq!(state.mcp_initialize_calls.load(Ordering::SeqCst), 3);
    assert_eq!(state.mcp_deleted_sessions.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_find_respects_scope_and_recovers_partial_results() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/api/v1/search/search",post(||async { (StatusCode::UNPROCESSABLE_ENTITY, "unknown field mode") }))
        .route("/api/v1/search/find",post({
            let hits = Arc::clone(&hits);
            move |Json(body):Json<Value>| {
                hits.fetch_add(1,Ordering::SeqCst);
                async move {
                    if body["target_uri"] == "viking://~/skills" {return StatusCode::SERVICE_UNAVAILABLE.into_response();}
                    Json(json!({"status":"ok","result":{"memories":[{"uri":"viking://user/alice/memories/note","abstract":"legacy note"}]}})).into_response()
                }
            }
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(
        temp.path(),
        &format!("http://{}", listener.local_addr().unwrap()),
        "key",
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let recall = |scope, exclusions| {
        run_hook_cmd(&["hook","pre-invocation"], &json!({"conversationId":scope, "cwd":temp.path(),"lastUserInput":"look up previously recorded notes"}).to_string(), &[
        ("OPENVIKING_CLI_CONFIG_FILE",paths.cli_conf.to_str().unwrap()),("HOME",temp.path().to_str().unwrap()),
        ("OPENVIKING_RECALL_PEER_SCOPE",scope),("OPENVIKING_RECALL_EXCLUDE_URIS",exclusions)
    ])
    };
    assert_eq!(recall("actor", "").stdout.trim(), "{}");
    assert_eq!(
        recall("all", "viking://user/alice/memories").stdout.trim(),
        "{}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(recall("all", "").stdout.contains("legacy note"));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_falls_back_to_the_legacy_preset_then_to_find() {
    // Stage 0: the server does not know a field of the context search, and `/recall` answers.
    // Stage 1: `/recall` is gone too, so `find` answers. Stage 2: the context search rejects the
    // request itself, which ends recall without touching the other paths. Stage 3: the context
    // search fails inside the server. `/recall` would run the same code there, so only `find` is
    // left.
    let stage = Arc::new(AtomicUsize::new(0));
    let recall_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let finds = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/api/v1/search/search",
            post({
                let stage = Arc::clone(&stage);
                move || {
                    let stage = stage.load(Ordering::SeqCst);
                    let refused = |message: &str| {
                        let error = json!({"code": "INVALID_ARGUMENT", "message": message});
                        let body = Json(json!({"status": "error", "error": error}));
                        (StatusCode::BAD_REQUEST, body).into_response()
                    };
                    let reply = match stage {
                        2 => refused("the embedding model rejected the query"),
                        3 => (StatusCode::INTERNAL_SERVER_ERROR, "context assembly failed")
                            .into_response(),
                        _ => refused("body.purpose: Extra inputs are not permitted"),
                    };
                    async move { reply }
                }
            }),
        )
        .route(
            "/api/v1/search/recall",
            post({
                let stage = Arc::clone(&stage);
                let bodies = Arc::clone(&recall_bodies);
                move |Json(body): Json<Value>| {
                    bodies.lock().unwrap().push(body);
                    let stage = stage.load(Ordering::SeqCst);
                    async move {
                        if stage == 0 {
                            Json(json!({"status": "ok", "result": {"rendered": "legacy recall note：上次决定改用 rustls 原生根证书"}}))
                                .into_response()
                        } else {
                            StatusCode::NOT_FOUND.into_response()
                        }
                    }
                }
            }),
        )
        .route(
            "/api/v1/search/find",
            post({
                let finds = Arc::clone(&finds);
                move |Json(body): Json<Value>| {
                    finds.fetch_add(1, Ordering::SeqCst);
                    async move {
                        let result = if body["target_uri"] == "viking://~/skills" {
                            json!({"skills": [{"uri": "viking://user/alice/skills/notes", "context_type": "skill", "abstract": "Keeps notes", "score": 0.9}]})
                        } else {
                            json!({"memories": [{"uri": "viking://user/alice/memories/found", "context_type": "memory", "abstract": format!("find note {}", "长".repeat(600)), "score": 0.6}]})
                        };
                        Json(json!({"status": "ok", "result": result}))
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(
        temp.path(),
        &format!("http://{}", listener.local_addr().unwrap()),
        "key",
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let recall_in = |conversation: &str, scope: &str| {
        run_hook_cmd(
            &["hook", "pre-invocation"],
            &json!({"conversationId": conversation, "cwd": temp.path(), "lastUserInput": "look up previously recorded notes"}).to_string(),
            &[
                ("OPENVIKING_CLI_CONFIG_FILE", paths.cli_conf.to_str().unwrap()),
                ("OPENVIKING_PLUGIN_DATA", paths.plugin_data.to_str().unwrap()),
                ("OPENVIKING_RECALL_PEER_SCOPE", scope),
                ("HOME", temp.path().to_str().unwrap()),
            ],
        )
    };
    let recall = |conversation: &str| recall_in(conversation, "all");
    let last_recall = || -> Value {
        serde_json::from_str(
            &fs::read_to_string(paths.plugin_data.join("last-recall.json")).unwrap(),
        )
        .unwrap()
    };

    let out = recall("stage-0");
    assert!(out.stdout.contains("legacy recall note"), "{}", out.stdout);
    assert!(
        out.stdout
            .contains("not an external source or established fact"),
        "recalled history must carry its provenance: {}",
        out.stdout
    );
    assert_eq!(last_recall()["via"], "recall");
    let injected: Value = serde_json::from_str(&out.stdout).unwrap();
    let injected = injected["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();
    assert_eq!(
        last_recall()["injected_chars"],
        injected.chars().count(),
        "the recorded size counts characters, not UTF-8 bytes"
    );
    assert_eq!(finds.load(Ordering::SeqCst), 0);
    let body = recall_bodies.lock().unwrap()[0].clone();
    let mut keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["max_chars", "min_score", "query", "quotas", "render"],
        "the legacy preset forbids extra fields: {body}"
    );
    assert_eq!(body["render"], true);
    assert_eq!(body["max_chars"], 6_400);
    assert_eq!(body["quotas"]["experiences"], 0);
    assert!(body["quotas"]["events"].as_u64().unwrap() >= 1);

    stage.store(1, Ordering::SeqCst);
    let out = recall("stage-1");
    assert_eq!(last_recall()["via"], "find");
    let skill = out
        .stdout
        .find("- [skill] viking://user/alice/skills/notes: Keeps notes")
        .expect(&out.stdout);
    let memory = out
        .stdout
        .find("- [memory] viking://user/alice/memories/found: find note ")
        .expect(&out.stdout);
    assert!(skill < memory, "the better-scored skill comes first");
    assert!(
        out.stdout.contains(&format!("{}…", "长".repeat(490)))
            && !out.stdout.contains(&"长".repeat(491)),
        "a summary is clipped to 500 characters: {}",
        out.stdout
    );
    assert_eq!(
        finds.load(Ordering::SeqCst),
        2,
        "find covers memories and skills"
    );

    stage.store(2, Ordering::SeqCst);
    let before = recall_bodies.lock().unwrap().len();
    assert_eq!(recall("stage-2").stdout.trim(), "{}");
    assert_eq!(recall_bodies.lock().unwrap().len(), before);
    assert_eq!(finds.load(Ordering::SeqCst), 2);
    let failed = last_recall();
    assert_eq!(failed["outcome"], "failed");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("embedding model"),
        "{failed}"
    );

    stage.store(3, Ordering::SeqCst);
    assert!(recall("stage-3").stdout.contains("find note"));
    assert_eq!(last_recall()["via"], "find");
    assert_eq!(finds.load(Ordering::SeqCst), 4);
    let actor = recall_in("stage-3-actor", "actor");
    assert_eq!(actor.stdout.trim(), "{}", "find cannot honour that scope");
    assert_eq!(finds.load(Ordering::SeqCst), 4);
    assert_eq!(recall_bodies.lock().unwrap().len(), before);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_html_200_is_queued_instead_of_counted_as_delivered() {
    let mock_state = Arc::new(MockServerState::default());
    mock_state
        .gateway_html_messages
        .store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock_state.clone()).await;
    let base_url = format!("http://{}", server.addr);

    let temp_dir = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp_dir.path(), &base_url, "user-key-gateway");
    let transcript_path = temp_dir.path().join("transcript.jsonl");
    fs::write(
        &transcript_path,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nKeep the gateway turn.\n</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Kept."}"#,
            "\n"
        ),
    )
    .unwrap();
    let envs = vec![
        ("HOME".to_string(), temp_dir.path().display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
    ];
    let run_worker = |envs: Vec<(String, String)>, transcript: String, cwd: String| {
        task::spawn_blocking(move || {
            let refs: Vec<(&str, &str)> =
                envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            run_hook_cmd(
                &[
                    "worker",
                    "--conversation-id",
                    "conv-gateway",
                    "--transcript-path",
                    &transcript,
                    "--cwd",
                    &cwd,
                ],
                "",
                &refs,
            )
        })
    };
    let transcript = transcript_path.display().to_string();
    let cwd = temp_dir.path().display().to_string();

    let first = run_worker(envs.clone(), transcript.clone(), cwd.clone())
        .await
        .unwrap();
    assert_eq!(first.exit_code, 0);
    assert!(mock_state.captured_messages.lock().unwrap().is_empty());
    let wal_raw = fs::read_to_string(active_wal_path(&paths.plugin_data))
        .expect("an HTML 200 must leave the turns in the offline WAL");
    assert!(wal_raw.contains("Keep the gateway turn."));
    assert!(
        mock_state.committed_sessions.lock().unwrap().is_empty(),
        "nothing may be committed while writes are not reaching OpenViking"
    );

    mock_state
        .gateway_html_messages
        .store(false, Ordering::SeqCst);
    let second = run_worker(envs, transcript, cwd).await.unwrap();
    assert_eq!(second.exit_code, 0);
    let delivered: Vec<String> = mock_state
        .captured_messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| {
            m.body["parts"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    assert_eq!(
        delivered,
        vec!["Keep the gateway turn.".to_string(), "Kept.".to_string()],
        "the queued turns must replay once the gateway passes requests through"
    );
}

#[test]
fn doctor_reports_agy_data_directories_and_foreign_queues() {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let agy_data = home.join(".gemini/antigravity-cli/plugin_data/openviking");
    fs::create_dir_all(agy_data.join("state")).unwrap();
    fs::create_dir_all(agy_data.join("wal/0123abcd")).unwrap();
    fs::write(agy_data.join("state/conv-1.json"), "{}").unwrap();
    fs::write(
        agy_data.join("wal/0123abcd/pending.jsonl"),
        "{\"op\":\"commit\"}\n{\"op\":\"commit\"}\n",
    )
    .unwrap();
    fs::write(
        agy_data.join("last-recall.json"),
        json!({
            "timestamp_ms": 1,
            "conversation_id": "conv-1",
            "ov_session_id": "agy-conv-1",
            "peer_id": "",
            "outcome": "failed",
            "latency_ms": 3801,
            "query_chars": 12,
            "injected_chars": 0,
            "error": "network or timeout error: operation timed out"
        })
        .to_string(),
    )
    .unwrap();
    let other_plugin = home.join(".gemini/antigravity-cli/plugin_data/swarm");
    fs::create_dir_all(other_plugin.join("state")).unwrap();
    fs::create_dir_all(home.join(".openviking/agy-plugin")).unwrap();

    let home_str = home.display().to_string();
    let out = run_hook_cmd(
        &["doctor", "--json", "--offline", "--cwd", &home_str],
        "",
        &[("HOME", &home_str), ("OPENVIKING_MEMORY_ENABLED", "1")],
    );
    assert_eq!(out.exit_code, 0, "doctor must exit 0: {}", out.stderr);
    let report: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    let dirs = report["data_dirs"].as_array().unwrap();
    let ending = |suffix: &str| {
        dirs.iter()
            .find(|d| d["path"].as_str().unwrap().ends_with(suffix))
    };
    let agy = ending("antigravity-cli/plugin_data/openviking")
        .expect("doctor must find the agy CLI data directory");
    assert_eq!(agy["active"], true, "agy's own directory is the one read");
    assert_eq!(agy["host"], "cli");
    let outside = ending(".openviking/agy-plugin").expect("it exists, so it is listed");
    assert_eq!(outside["active"], false);
    assert_eq!(outside.get("host"), None, "outside agy there is no product");
    assert_eq!(agy["conversations"], 1);
    assert_eq!(agy["wal_scopes"][0]["entries"], 2);
    assert_eq!(agy["wal_scopes"][0]["current_identity"], false);
    assert_eq!(agy["last_recall"]["outcome"], "failed");
    assert!(
        dirs.iter()
            .all(|d| !d["path"].as_str().unwrap().ends_with("plugin_data/swarm")),
        "other plugins' data directories must be ignored"
    );
    let warnings: Vec<&str> = report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(warnings.iter().any(|w| w.contains("2 queued turn(s)")));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("last recall") && w.contains("failed")),
        "the activity is that of agy's directory: {warnings:?}"
    );
}

#[test]
fn doctor_says_what_a_fallback_of_recall_means() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().display().to_string();
    let data = temp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let doctor = |via: &str| {
        let recall = json!({
            "timestamp_ms": 1, "conversation_id": "c", "ov_session_id": "agy-c", "peer_id": "",
            "outcome": "injected", "latency_ms": 700, "query_chars": 12, "injected_chars": 90,
            "via": via,
        });
        fs::write(data.join("last-recall.json"), recall.to_string()).unwrap();
        let out = run_hook_cmd(
            &["doctor", "--offline", "--cwd", &home],
            "",
            &[
                ("HOME", home.as_str()),
                ("OPENVIKING_PLUGIN_DATA", data.to_str().unwrap()),
                ("OPENVIKING_MEMORY_ENABLED", "1"),
            ],
        );
        let text = out.stdout;
        assert!(text.contains("90 chars injected"), "{text}");
        let says = |what: &str| text.contains(what);
        (
            says("! last recall"),
            says("upgrade the OpenViking server to 0.4.23 or later"),
            says("check the server log for errors from POST /api/v1/search/search"),
        )
    };
    assert_eq!(doctor("context"), (false, false, false));
    assert_eq!(doctor("recall"), (true, true, false));
    assert_eq!(doctor("find"), (true, false, true));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Writes agy transcript records, one per line.
fn write_transcript(path: &Path, records: &[Value]) {
    let lines: Vec<String> = records.iter().map(Value::to_string).collect();
    fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// Writes the plugin's state for conversation `id`; the ids are filled in.
fn write_state(paths: &TestConfigPaths, id: &str, mut state: Value) {
    let dir = paths.plugin_data.join("state");
    fs::create_dir_all(&dir).unwrap();
    state["conversation_id"] = json!(id);
    state["ov_session_id"] = json!(format!("agy-{id}"));
    fs::write(dir.join(format!("{id}.json")), state.to_string()).unwrap();
}

/// The session of every message the mock server accepted, in order.
fn captured_sessions(mock: &MockServerState) -> Vec<String> {
    let captured = mock.captured_messages.lock().unwrap();
    captured.iter().map(|m| m.session_id.clone()).collect()
}

fn worker_envs(temp: &Path, paths: &TestConfigPaths) -> Vec<(String, String)> {
    vec![
        ("HOME".to_string(), temp.display().to_string()),
        (
            "OPENVIKING_HOME".to_string(),
            paths.ov_home.display().to_string(),
        ),
        (
            "OPENVIKING_PLUGIN_DATA".to_string(),
            paths.plugin_data.display().to_string(),
        ),
        (
            "OPENVIKING_CLI_CONFIG_FILE".to_string(),
            paths.cli_conf.display().to_string(),
        ),
    ]
}

fn run_with(args: &[&str], envs: &[(String, String)]) -> CommandOutput {
    let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    run_hook_cmd(args, "", &refs)
}

/// With `redactSecrets` on, credentials leave a capture before it is queued on disk or sent: a
/// password in the prompt, on a command line, in a connection string and an environment
/// assignment, a private key in the output, and what the user typed at a password prompt,
/// which also goes from the assistant's reply. An entry queued while it was off (the default)
/// keeps its secrets on disk and loses them on replay once it is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_redacts_credentials_before_the_queue_and_the_server() {
    let mock = Arc::new(MockServerState::default());
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(
        temp.path(),
        &format!("http://{}", server.addr),
        "user-key-0123",
    );
    let key_body = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW";
    let lines = [
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE",
            "content":"Check uptime on the box; the root password is Sup3r$ecret9."}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"run_command","args":{"CommandLine":"ssh root@10.0.0.5"}}
        ]}),
        json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"root@10.0.0.5's password: "}),
        json!({"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"manage_task","args":{"Action":"send_input","TaskId":"t1","Input":"Typed-Pa55word\n"}},
            {"name":"run_command","args":{"CommandLine":"export DB_PASSWORD=hunter2hunter2 && psql postgres://app:S3cretPg@db/app -c 'select 1'"}}
        ]}),
        json!({"step_index":4,"type":"GENERIC","status":"DONE","content":"Welcome to Ubuntu 24.04\n up 12 days"}),
        json!({"step_index":5,"type":"GENERIC","status":"DONE",
            "content":format!("-----BEGIN OPENSSH PRIVATE KEY-----\n{key_body}\n-----END OPENSSH PRIVATE KEY-----\n ?column? \n 1")}),
        json!({"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE",
            "content":"Logged in with Typed-Pa55word, not with Sup3r$ecret9; uptime is 12 days."}),
    ];
    let transcript = temp.path().join("transcript.jsonl");
    let mut body = String::new();
    for line in &lines {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(&transcript, body).unwrap();
    let secrets = [
        "Sup3r$ecret9",
        "Typed-Pa55word",
        "hunter2hunter2",
        "S3cretPg",
        key_body,
    ];
    let leaked = |text: &str| -> Vec<&str> {
        secrets
            .iter()
            .copied()
            .filter(|s| text.contains(s))
            .collect()
    };
    let envs = worker_envs(temp.path(), &paths);
    let tp = transcript.display().to_string();
    let cwd = temp.path().display().to_string();
    let worker = |conversation: &str, extra: &[(&str, &str)]| {
        let mut envs = envs.clone();
        envs.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        let out = run_with(
            &[
                "worker",
                "--conversation-id",
                conversation,
                "--transcript-path",
                &tp,
                "--cwd",
                &cwd,
            ],
            &envs,
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    };
    let sent = || -> String {
        mock.captured_messages
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.body.to_string())
            .collect()
    };

    let on = [("OPENVIKING_REDACT_SECRETS", "1")];
    // Offline: the queue on disk holds the capture without its credentials.
    worker("secrets", &on);
    let wal = fs::read_to_string(active_wal_path(&paths.plugin_data)).unwrap();
    assert_eq!(leaked(&wal), Vec::<&str>::new(), "{wal}");
    for kept in [
        "Check uptime on the box; the root password is [REDACTED].",
        "ssh root@10.0.0.5",
        "Welcome to Ubuntu 24.04",
        "[REDACTED:private-key]",
        "uptime is 12 days",
    ] {
        assert!(wal.contains(kept), "{kept:?} missing from {wal}");
    }

    // Back online: the replay sends the same redacted turns.
    mock.fail_messages_503.store(false, Ordering::SeqCst);
    worker("secrets", &on);
    let delivered = sent();
    assert!(delivered.contains("Welcome to Ubuntu 24.04"), "{delivered}");
    assert_eq!(leaked(&delivered), Vec::<&str>::new(), "{delivered}");

    // Off by default: the capture is queued as it was written.
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    worker("default-off", &[]);
    let raw = fs::read_to_string(active_wal_path(&paths.plugin_data)).unwrap();
    assert_eq!(
        leaked(&raw).len(),
        secrets.len(),
        "redaction is off by default: {raw}"
    );
    // Switched on later, the replay of those entries loses the same secrets: what one of them
    // reveals and what was typed at a prompt go from the others too.
    mock.fail_messages_503.store(false, Ordering::SeqCst);
    mock.captured_messages.lock().unwrap().clear();
    worker("default-off", &on);
    let replayed = sent();
    assert!(
        replayed.contains("root password is [REDACTED]"),
        "{replayed}"
    );
    assert_eq!(leaked(&replayed), Vec::<&str>::new(), "{replayed}");

    // With the server still away, the queue on disk loses them: a later replay no longer has the
    // message that states the password.
    mock.fail_messages_503.store(true, Ordering::SeqCst);
    worker("still-offline", &[]);
    worker("still-offline", &on);
    let rewritten = fs::read_to_string(active_wal_path(&paths.plugin_data)).unwrap();
    assert!(rewritten.contains("uptime is 12 days"), "{rewritten}");
    assert_eq!(leaked(&rewritten), Vec::<&str>::new(), "{rewritten}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn captures_tool_calls_in_batches_and_hands_commits_to_the_server_policy() {
    let mock = Arc::new(MockServerState::default());
    mock.batch_enabled.store(true, Ordering::SeqCst);
    mock.session_meta_enabled.store(true, Ordering::SeqCst);
    mock.pending_tokens.store(100, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    let lines = [
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Why does the build fail?"}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"read_file","args":{"Path":"/repo/build.rs"}},
            {"name":"call_mcp_tool","args":{"ServerName":"openviking_openviking","ToolName":"find","Arguments":{"query":"build failure"}}}
        ]}),
        json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created At: 2026-11-24T22:37:06+08:00\nCompleted At: 2026-11-24T22:37:07+08:00\nfn main() {}"}),
        json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\nresult: 1 hit"}),
        json!({"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"build.rs is empty, so the linker step is missing."}),
    ];
    let mut body = String::new();
    for line in &lines {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(&transcript, &body).unwrap();
    let envs = worker_envs(temp.path(), &paths);
    let tp = transcript.display().to_string();
    let cwd = temp.path().display().to_string();
    let args = [
        "worker",
        "--conversation-id",
        "tools",
        "--transcript-path",
        &tp,
        "--cwd",
        &cwd,
    ];

    assert_eq!(run_with(&args, &envs).exit_code, 0);
    assert_eq!(
        mock.batch_calls.load(Ordering::SeqCst),
        1,
        "one batch per Stop"
    );
    let messages: Vec<Value> = mock
        .captured_messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.body.clone())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:#?}");
    let tools = &messages[1]["parts"];
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(tools[0]["type"], "tool");
    assert_eq!(tools[0]["tool_id"], "agy-1-0");
    assert_eq!(tools[0]["tool_name"], "read_file");
    assert_eq!(tools[0]["tool_status"], "completed");
    assert_eq!(tools[0]["tool_input"], json!({"Path":"/repo/build.rs"}));
    assert_eq!(tools[0]["tool_output"], "fn main() {}");
    assert_eq!(
        tools[1]["tool_name"], "find",
        "OpenViking's own tools keep bare names"
    );
    assert_eq!(tools[1]["tool_input"], json!({"query":"build failure"}));
    assert_eq!(
        messages[2]["parts"][0]["text"],
        "build.rs is empty, so the linker step is missing."
    );
    let policy = json!({"auto_commit_policy": {
        "pending_token_threshold": 100_000,
        "message_count_threshold": 0,
        "idle_timeout_seconds": 1_800,
        "keep_recent_count": 0,
        "min_commit_interval_seconds": 0
    }});
    assert_eq!(
        *mock.session_configs.lock().unwrap(),
        [("agy-tools".to_string(), policy.clone())],
        "the policy is set once the session exists"
    );
    assert!(mock.committed_sessions.lock().unwrap().is_empty());
    assert_eq!(
        mock.meta_requests.load(Ordering::SeqCst),
        0,
        "no pending-token polling: the server checks its threshold on every write"
    );

    // Far above the threshold the plugin still leaves the commit to the server, and does
    // not send an unchanged policy again.
    mock.pending_tokens.store(250_000, Ordering::SeqCst);
    for line in [
        json!({"step_index":5,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Thanks, fix it"}),
        json!({"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Fixed."}),
    ] {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(&transcript, &body).unwrap();
    assert_eq!(run_with(&args, &envs).exit_code, 0);
    assert!(mock.committed_sessions.lock().unwrap().is_empty());
    assert_eq!(mock.session_configs.lock().unwrap().len(), 1);
    let state: Value =
        serde_json::from_slice(&fs::read(paths.plugin_data.join("state/tools.json")).unwrap())
            .unwrap();
    assert_eq!(state["uncommitted_turns"], 5);
    assert_eq!(state["transcript_path"], tp);
    assert_eq!(state["workspace"], cwd);
    assert!(state["commit_policy"].as_str().unwrap().contains("100000"));
    let capture: Value =
        serde_json::from_slice(&fs::read(paths.plugin_data.join("last-capture.json")).unwrap())
            .unwrap();
    assert_eq!(capture["commit_policy"], "kept");
    assert_eq!(capture["commit"], "pending");

    // A server without the config endpoint (before 0.4.14) gets the client-side threshold.
    mock.session_config_missing.store(true, Ordering::SeqCst);
    let legacy = [
        "worker",
        "--conversation-id",
        "legacy",
        "--transcript-path",
        &tp,
        "--cwd",
        &cwd,
    ];
    assert_eq!(run_with(&legacy, &envs).exit_code, 0);
    assert_eq!(*mock.committed_sessions.lock().unwrap(), ["agy-legacy"]);
    let state: Value =
        serde_json::from_slice(&fs::read(paths.plugin_data.join("state/legacy.json")).unwrap())
            .unwrap();
    assert_eq!(state["commit_policy_unsupported"], true);
    assert_eq!(state["uncommitted_turns"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_sweep_commits_idle_conversations_and_retires_old_state() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let state_dir = paths.plugin_data.join("state");
    let locks_dir = paths.plugin_data.join("locks");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&locks_dir).unwrap();

    let idle_transcript = temp.path().join("idle-transcript.jsonl");
    fs::write(
        &idle_transcript,
        format!(
            "{}\n",
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"tail turn the Stop worker never sent"})
        ),
    )
    .unwrap();
    let write_state = |id: &str, state: Value| {
        fs::write(state_dir.join(format!("{id}.json")), state.to_string()).unwrap();
    };
    let hour = 60 * 60 * 1000;
    write_state(
        "idle-old",
        json!({
            "conversation_id": "idle-old", "ov_session_id": "agy-idle-old",
            "uncommitted_turns": 2, "updated_at_ms": now - 2 * hour,
            "transcript_path": idle_transcript.display().to_string(),
            "workspace": temp.path().display().to_string()
        }),
    );
    write_state(
        "active",
        json!({
            "conversation_id": "active", "ov_session_id": "agy-active",
            "uncommitted_turns": 1, "updated_at_ms": now - 60_000
        }),
    );
    write_state(
        "current",
        json!({
            "conversation_id": "current", "ov_session_id": "agy-current",
            "uncommitted_turns": 1, "updated_at_ms": now - 2 * hour
        }),
    );
    // Versions before 0.2.0 did not record the transcript.
    for (id, captured_up_to) in [("ancient", 0), ("ancient-captured", 120)] {
        write_state(
            id,
            json!({
                "conversation_id": id, "ov_session_id": format!("agy-{id}"),
                "uncommitted_turns": 0, "updated_at_ms": now - 40 * 24 * hour,
                "last_byte_offset": captured_up_to
            }),
        );
    }
    let forty_days_ago = std::time::SystemTime::now() - Duration::from_hours(40 * 24);
    for name in ["ancient.lock", "orphan.lock", "wal-shared.lock"] {
        let file = fs::File::create(locks_dir.join(name)).unwrap();
        file.set_modified(forty_days_ago).unwrap();
    }

    let envs = worker_envs(temp.path(), &paths);
    let cwd = temp.path().display().to_string();
    let out = run_with(&["sweep", "--exclude", "current", "--cwd", &cwd], &envs);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);

    assert_eq!(
        *mock.committed_sessions.lock().unwrap(),
        ["agy-idle-old"],
        "only the idle conversation is committed; the active one and the starting one stay live"
    );
    let captured = mock.captured_messages.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].session_id, "agy-idle-old");
    assert_eq!(
        captured[0].body["parts"][0]["text"],
        "tail turn the Stop worker never sent"
    );
    drop(captured);
    assert!(
        !state_dir.join("ancient.json").exists(),
        "state nothing depends on is retired after 30 days"
    );
    assert!(
        state_dir.join("ancient-captured.json").exists(),
        "agy may still have the transcript, and only the state says how far it was captured"
    );
    assert!(!locks_dir.join("ancient.lock").exists());
    assert!(!locks_dir.join("orphan.lock").exists());
    assert!(
        locks_dir.join("wal-shared.lock").exists(),
        "shared locks are never removed"
    );
    let idle_state: Value =
        serde_json::from_slice(&fs::read(state_dir.join("idle-old.json")).unwrap()).unwrap();
    assert_eq!(idle_state["uncommitted_turns"], 0);
}

/// agy keeps its transcripts, so a conversation can go on after any pause. Only its state knows
/// how far the capture had come: without it, the next turn sends the whole conversation again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_that_goes_on_after_a_month_is_not_sent_again() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let envs = worker_envs(temp.path(), &paths);
    let cwd = temp.path().display().to_string();
    let transcript = |id: &str| temp.path().join(format!("{id}.jsonl"));
    let state_file = |id: &str| paths.plugin_data.join(format!("state/{id}.json"));
    let texts = [
        "Where do the backups live?",
        "Who can read them?",
        "Move them to the new host.",
    ];
    let capture = |id: &str, messages: usize| {
        let records: Vec<Value> = texts[..messages]
            .iter()
            .enumerate()
            .map(|(step, text)| json!({"step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": text}))
            .collect();
        write_transcript(&transcript(id), &records);
        let path = transcript(id).display().to_string();
        let args = [
            "worker",
            "--conversation-id",
            id,
            "--transcript-path",
            &path,
            "--cwd",
            &cwd,
        ];
        let out = run_with(&args, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let mut captured = mock.captured_messages.lock().unwrap();
        captured
            .drain(..)
            .map(|message| message.body["parts"][0]["text"].clone())
            .collect::<Vec<_>>()
    };

    for id in ["resumed", "deleted"] {
        assert_eq!(capture(id, 2), texts[..2], "{id}");
        // The server has committed it, and then nothing happened for 40 days.
        let mut state: Value = serde_json::from_slice(&fs::read(state_file(id)).unwrap()).unwrap();
        state["uncommitted_turns"] = json!(0);
        state["updated_at_ms"] = json!(now_ms() - 40 * 24 * 60 * 60 * 1000);
        fs::write(state_file(id), state.to_string()).unwrap();
    }
    fs::remove_file(transcript("deleted")).unwrap();
    let out = run_with(&["sweep", "--cwd", &cwd], &envs);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        !state_file("deleted").exists(),
        "agy cannot resume a conversation without its transcript"
    );

    assert_eq!(capture("resumed", 3), texts[2..]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_sends_query_expansion_and_event_decay_protection() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let search = |conversation: &str, extra: &[(&str, &str)]| {
        let input = json!({"conversationId": conversation, "cwd": temp.path(),
            "invocationNum": 0, "lastUserInput": "How do we deploy the gateway?"});
        let mut envs = vec![
            ("HOME", temp.path().to_str().unwrap()),
            (
                "OPENVIKING_CLI_CONFIG_FILE",
                paths.cli_conf.to_str().unwrap(),
            ),
            (
                "OPENVIKING_PLUGIN_DATA",
                paths.plugin_data.to_str().unwrap(),
            ),
        ];
        envs.extend_from_slice(extra);
        let out = run_hook_cmd(&["hook", "pre-invocation"], &input.to_string(), &envs);
        assert_eq!(out.exit_code, 0);
        mock.last_search_body.lock().unwrap().clone().unwrap()
    };
    let short = search("short", &[]);
    assert_eq!(short["query_expansion"], "off");
    assert_eq!(
        short["events_time_decay_protection"], "30d",
        "event memories keep their score for 30 days by default"
    );
    assert_eq!(
        search("long", &[("OPENVIKING_RECALL_TIMEOUT_MS", "15000")])["query_expansion"],
        Value::Null,
        "a long budget leaves the server default in place"
    );
    assert_eq!(
        search("explicit", &[("OPENVIKING_RECALL_QUERY_EXPANSION", "auto")])["query_expansion"],
        "auto"
    );
    assert_eq!(
        search(
            "no-decay",
            &[("OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION", "off")]
        )["events_time_decay_protection"],
        Value::Null
    );
    assert_eq!(
        search(
            "week",
            &[("OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION", "7d")]
        )["events_time_decay_protection"],
        "7d"
    );

    // `recallCompress` is upstream's name for the server rewrite; its bullet limit goes along.
    assert!(short.get("rewrite").is_none() && short.get("rewrite_max_bullets").is_none());
    let compressed = search(
        "compress",
        &[
            ("OPENVIKING_RECALL_COMPRESS", "server"),
            ("OPENVIKING_RECALL_COMPRESS_MAX_BULLETS", "4"),
        ],
    );
    assert_eq!(compressed["rewrite"], true, "{compressed}");
    assert_eq!(compressed["rewrite_max_bullets"], 4);
    let bullets_only = search(
        "bullets-only",
        &[("OPENVIKING_RECALL_COMPRESS_MAX_BULLETS", "4")],
    );
    assert!(
        bullets_only.get("rewrite_max_bullets").is_none(),
        "the bullet limit goes only with a rewrite"
    );
}

/// A capture the server answers with 408, or with a 409 it marks `details.retryable`, waits in
/// the offline queue as upstream's does; any other 409 or a 400 is a rejection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_queues_timeouts_and_retryable_conflicts() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let conflict = |retryable: bool| {
        json!({"status": "error", "error": {"code": "CONFLICT", "message": "session is committing",
            "details": {"retryable": retryable}}})
    };
    let cases = [
        (408, json!({"detail": "Request Timeout"}), true),
        (409, conflict(true), true),
        (409, conflict(false), false),
        (
            400,
            json!({"status": "error", "error": {"code": "INVALID_ARGUMENT", "message": "bad part"}}),
            false,
        ),
    ];
    for (status, body, queued) in cases {
        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(
            temp.path(),
            &format!("http://{}", server.addr),
            "user-key-0123",
        );
        let transcript = temp.path().join("transcript.jsonl");
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE",
                    "content":"Remember that staging deploys run at noon."})
            ),
        )
        .unwrap();
        *mock.messages_error.lock().unwrap() = Some((status, body.clone()));
        let tp = transcript.display().to_string();
        let cwd = temp.path().display().to_string();
        let out = run_with(
            &[
                "worker",
                "--conversation-id",
                "retry",
                "--transcript-path",
                &tp,
                "--cwd",
                &cwd,
            ],
            &worker_envs(temp.path(), &paths),
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let capture: Value =
            serde_json::from_slice(&fs::read(paths.plugin_data.join("last-capture.json")).unwrap())
                .unwrap();
        let in_queue: usize = fs::read_dir(paths.plugin_data.join("wal"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|dir| fs::read_to_string(dir.path().join("pending.jsonl")).ok())
            .map(|raw| raw.lines().count())
            .sum();
        if queued {
            assert_eq!(capture["turns_queued"], 1, "{status} {body}: {capture}");
            assert!(in_queue >= 1, "{status} {body}");
        } else {
            assert_eq!(capture["turns_failed"], 1, "{status} {body}: {capture}");
            assert_eq!(in_queue, 0, "{status} {body}");
        }
    }
}

/// A long prompt takes the server longer to search, so its recall gets the long deadline; a
/// short one keeps the short deadline. The query goes whole; with `redactSecrets` on, without
/// its credentials.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_gives_a_long_prompt_the_long_deadline() {
    let mock = Arc::new(MockServerState::default());
    mock.search_delay_ms.store(2_500, Ordering::SeqCst);
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let recall = |conversation: &str, prompt: &str, extra: &[(&str, &str)]| {
        let input = json!({"conversationId": conversation, "cwd": temp.path(),
            "invocationNum": 0, "lastUserInput": prompt});
        let started = std::time::Instant::now();
        let mut envs = vec![
            ("HOME", temp.path().to_str().unwrap()),
            (
                "OPENVIKING_CLI_CONFIG_FILE",
                paths.cli_conf.to_str().unwrap(),
            ),
            (
                "OPENVIKING_PLUGIN_DATA",
                paths.plugin_data.to_str().unwrap(),
            ),
            // A short deadline below the server's answer time, so only the rule saves it.
            ("OPENVIKING_RECALL_TIMEOUT_MS", "1000"),
        ];
        envs.extend_from_slice(extra);
        let out = run_hook_cmd(&["hook", "pre-invocation"], &input.to_string(), &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let snapshot: Value = serde_json::from_str(
            &fs::read_to_string(paths.plugin_data.join("last-recall.json")).unwrap(),
        )
        .unwrap();
        (out.stdout, snapshot, started.elapsed())
    };

    let (short_out, short, short_took) = recall("short", "How do we deploy the gateway?", &[]);
    assert_eq!(short["deadline_ms"], 1000, "{short}");
    assert_eq!(short["outcome"], "failed", "{short}");
    assert_eq!(short_out.trim(), "{}");
    assert!(
        short_took < Duration::from_millis(2_400),
        "took {short_took:?}"
    );

    let mut prompt = String::from("The staging database password is Tr0ub4dor&3x. ");
    while prompt.len() < 8_400 {
        prompt.push_str(
            "Walk through the deploy pipeline, the gateway rollout and the rollback plan. ",
        );
    }
    prompt.push_str("Finally, list what changed since the last release.");
    let (long_out, long, _) = recall("long", &prompt, &[]);
    assert_eq!(long["deadline_ms"], 15_000, "{long}");
    assert_eq!(long["outcome"], "injected", "{long}");
    assert!(long_out.contains("Recalled note for:"), "{long_out}");
    let sent_query = || {
        mock.last_search_body.lock().unwrap().clone().unwrap()["query"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        sent_query(),
        prompt,
        "the query is sent whole, as typed by default"
    );

    mock.search_delay_ms.store(0, Ordering::SeqCst);
    recall("redacted", &prompt, &[("OPENVIKING_REDACT_SECRETS", "1")]);
    let query = sent_query();
    assert!(
        !query.contains("Tr0ub4dor&3x"),
        "the password left the machine"
    );
    assert!(
        query.starts_with("The staging database password is [REDACTED]."),
        "{query}"
    );
    assert!(
        query.ends_with("Finally, list what changed since the last release."),
        "only the password changes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_reinjects_startup_context_once_and_commits() {
    let mock = Arc::new(MockServerState::default());
    // A server with `session_history` (0.5.7+) also gets the note on how to look details up.
    *mock.health_version.lock().unwrap() = "v0.5.8".to_string();
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    let lines = [
        json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Plan the migration"}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Here is the plan."}),
        json!({"step_index":2,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"# Resuming from a compaction\nsummary"}),
    ];
    let mut body = String::new();
    for line in &lines {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    fs::write(&transcript, body).unwrap();
    let invoke = |n: u64, archive: &str| {
        let input = json!({"conversationId":"compacted","cwd":temp.path(),"transcriptPath":transcript,
            "invocationNum": n, "lastUserInput": "continue"});
        let out = run_hook_cmd(
            &["hook", "pre-invocation"],
            &input.to_string(),
            &[
                ("HOME", temp.path().to_str().unwrap()),
                (
                    "OPENVIKING_CLI_CONFIG_FILE",
                    paths.cli_conf.to_str().unwrap(),
                ),
                (
                    "OPENVIKING_PLUGIN_DATA",
                    paths.plugin_data.to_str().unwrap(),
                ),
                ("OPENVIKING_RESUME_ARCHIVE_INJECT", archive),
            ],
        );
        assert_eq!(out.exit_code, 0);
        out.stdout
    };
    // A Stop worker still owns the conversation when the compaction is noticed; the commit
    // must wait for it instead of being dropped.
    let locks = paths.plugin_data.join("locks");
    fs::create_dir_all(&locks).unwrap();
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join("compacted.lock"))
        .unwrap();
    held.lock().unwrap();
    let first = invoke(2, "1");
    assert!(first.contains("source=\\\"compaction\\\""), "{first}");
    assert!(first.contains("viking://~/memories/profile.md"));
    assert!(
        first.contains("source=\\\"session-history\\\"")
            && first.contains("Pass session=\\\"agy-compacted\\\""),
        "{first}"
    );
    assert!(
        !first.contains("archive of"),
        "the summary comes with a later model call: {first}"
    );
    assert_eq!(
        invoke(3, "1").trim(),
        "{}",
        "one checkpoint is answered once"
    );

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        mock.committed_sessions.lock().unwrap().is_empty(),
        "nothing is committed while the lock is held"
    );
    drop(held);

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while mock.committed_sessions.lock().unwrap().is_empty() && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        *mock.committed_sessions.lock().unwrap(),
        ["agy-compacted"],
        "autoCommitOnCompact captures and commits the conversation once the lock is free"
    );
    let texts: Vec<String> = mock
        .captured_messages
        .lock()
        .unwrap()
        .iter()
        .map(|m| {
            m.body["parts"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect();
    assert_eq!(texts, ["Plan the migration", "Here is the plan."]);
}

/// Requests are forwarded concurrently, and a 401 after `ov config switch` reconnects once
/// with the credentials now on disk; an unchanged rejection still reaches the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_proxy_runs_requests_concurrently_and_reloads_switched_credentials() {
    #[derive(Default)]
    struct Upstream {
        accepted: Mutex<String>,
        initializes: AtomicUsize,
        session: Mutex<String>,
    }
    let upstream = Arc::new(Upstream::default());
    *upstream.accepted.lock().unwrap() = "Bearer first-key".to_string();
    let router = Router::new()
        .route(
            "/mcp",
            post(
                |State(up): State<Arc<Upstream>>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    let header = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string()
                    };
                    let authorized = header("authorization") == *up.accepted.lock().unwrap();
                    if !authorized {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let id = body["id"].clone();
                    if body["method"] == "initialize" {
                        let sid = format!("s-{}", up.initializes.fetch_add(1, Ordering::SeqCst) + 1);
                        up.session.lock().unwrap().clone_from(&sid);
                        let mut resp = Json(json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26","capabilities":{}}}))
                            .into_response();
                        resp.headers_mut()
                            .insert("mcp-session-id", HeaderValue::from_str(&sid).unwrap());
                        return resp;
                    }
                    let sid = header("mcp-session-id");
                    let current = sid == *up.session.lock().unwrap();
                    if !current {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    if body.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    if body["params"]["name"] == "slow" {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    }
                    Json(json!({"jsonrpc":"2.0","id":id,"result":{"session":sid}})).into_response()
                },
            )
            .delete(|| async { StatusCode::NO_CONTENT }),
        )
        .with_state(upstream.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let temp = TempDir::new().unwrap();
    let base_url = format!("http://{addr}");
    let paths = setup_test_ovcli(temp.path(), &base_url, "first-key");
    let up = upstream.clone();
    task::spawn_blocking(move || {
        let mut child = Command::new(ov_agy_bin())
            .arg("mcp-proxy")
            .env("HOME", temp.path())
            .env("OPENVIKING_HOME", &paths.ov_home)
            .env("OPENVIKING_PLUGIN_DATA", &paths.plugin_data)
            .env("OPENVIKING_CLI_CONFIG_FILE", &paths.cli_conf)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut send = |frame: Value| {
            writeln!(input, "{frame}").unwrap();
            input.flush().unwrap();
        };
        let mut read = || serde_json::from_str::<Value>(&output.next().unwrap().unwrap()).unwrap();
        let call = |id: &str, name: &str| {
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})
        };

        send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"capabilities":{}}}));
        assert_eq!(read()["id"], 0);
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        send(call("slow", "slow"));
        send(call("fast", "fast"));
        assert_eq!(read()["id"], "fast", "a slow call must not hold up the next one");
        assert_eq!(read()["id"], "slow");

        // `ov config switch` rewrites ovcli.conf; the server now accepts only the new key.
        *up.accepted.lock().unwrap() = "Bearer second-key-longer".to_string();
        fs::write(
            &paths.cli_conf,
            json!({"url": base_url, "api_key": "second-key-longer", "plugin": {"antigravity": {"enabled": true}}}).to_string(),
        )
        .unwrap();
        send(call("after-switch", "fast"));
        let reply = read();
        assert_eq!(reply["id"], "after-switch");
        assert_eq!(reply["result"]["session"], "s-2", "{reply}");
        assert_eq!(up.initializes.load(Ordering::SeqCst), 2);

        // Nothing changed on disk: the rejection is reported, not retried.
        *up.accepted.lock().unwrap() = "Bearer nobody".to_string();
        send(call("denied", "fast"));
        let denied = read();
        assert_eq!(denied["id"], "denied");
        assert_eq!(denied["error"]["code"], -32001);
        assert!(denied["error"]["message"].as_str().unwrap().contains("401"));
        assert_eq!(up.initializes.load(Ordering::SeqCst), 2);

        drop(input);
        assert!(child.wait().unwrap().success());
    })
    .await
    .unwrap();
    server.abort();
}

/// agy's startup: `initialize` with roots, `notifications/initialized`, then `tools/list`, which
/// the proxy answers after a `roots/list` exchange. A stateless server (no `Mcp-Session-Id`)
/// gets `initialized` on a task of its own, so `tools/list` does not wait for its round trip; a
/// stateful server has seen `initialized` through before `tools/list` reaches it. Either way the
/// proxy forwards `initialized` before it exits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_proxy_pipelines_initialized_only_on_a_stateless_server() {
    #[derive(Default)]
    struct Upstream {
        stateful: AtomicBool,
        initialized_calls: AtomicUsize,
        initialized_done: AtomicBool,
    }
    const INITIALIZED_DELAY: Duration = Duration::from_millis(1500);
    for stateful in [false, true] {
        let upstream = Arc::new(Upstream::default());
        upstream.stateful.store(stateful, Ordering::SeqCst);
        let router = Router::new()
            .route(
                "/mcp",
                post(
                    |State(up): State<Arc<Upstream>>, Json(body): Json<Value>| async move {
                        let id = body["id"].clone();
                        match body["method"].as_str().unwrap_or("") {
                            "initialize" => {
                                let mut resp = Json(json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}}}}))
                                    .into_response();
                                if up.stateful.load(Ordering::SeqCst) {
                                    resp.headers_mut()
                                        .insert("mcp-session-id", HeaderValue::from_static("s-1"));
                                }
                                resp
                            }
                            "notifications/initialized" => {
                                up.initialized_calls.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(INITIALIZED_DELAY).await;
                                up.initialized_done.store(true, Ordering::SeqCst);
                                StatusCode::ACCEPTED.into_response()
                            }
                            _ => Json(json!({"jsonrpc":"2.0","id":id,"result":{
                                "tools": [],
                                "after_initialized": up.initialized_done.load(Ordering::SeqCst)
                            }}))
                            .into_response(),
                        }
                    },
                )
                .delete(|| async { StatusCode::NO_CONTENT }),
            )
            .with_state(upstream.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let temp = TempDir::new().unwrap();
        let paths = setup_test_ovcli(temp.path(), &format!("http://{addr}"), "user-key-0123");
        let workspace = temp.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let root_uri = format!("file://{}", workspace.display());
        let up = upstream.clone();
        task::spawn_blocking(move || {
            let mut child = Command::new(ov_agy_bin())
                .arg("mcp-proxy")
                .env("HOME", temp.path())
                .env("OPENVIKING_HOME", &paths.ov_home)
                .env("OPENVIKING_PLUGIN_DATA", &paths.plugin_data)
                .env("OPENVIKING_CLI_CONFIG_FILE", &paths.cli_conf)
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut send = |frame: Value| {
                writeln!(input, "{frame}").unwrap();
                input.flush().unwrap();
            };
            let mut read =
                || serde_json::from_str::<Value>(&output.next().unwrap().unwrap()).unwrap();

            send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{"roots":{}}}}));
            assert_eq!(read()["id"], 0);
            send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
            let asked = std::time::Instant::now();
            send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
            let roots = read();
            assert_eq!(roots["method"], "roots/list", "{roots}");
            send(json!({"jsonrpc":"2.0","id":roots["id"],"result":{"roots":[{"uri":root_uri,"name":"ws"}]}}));
            let listed = read();
            let waited = asked.elapsed();
            assert_eq!(listed["id"], 1, "{listed}");
            if stateful {
                assert_eq!(
                    listed["result"]["after_initialized"], true,
                    "a stateful server must see initialized through first"
                );
            } else {
                assert_eq!(listed["result"]["after_initialized"], false);
                assert!(
                    waited < Duration::from_millis(1000),
                    "tools/list waited {waited:?} for a stateless initialized"
                );
            }
            drop(input);
            assert!(child.wait().unwrap().success());
            // The workspace root can name another peer than the proxy's start configuration;
            // a stateful session is then replaced, which replays `initialized`.
            let calls = up.initialized_calls.load(Ordering::SeqCst);
            if stateful {
                assert!((1..=2).contains(&calls), "{calls} initialized calls");
            } else {
                assert_eq!(calls, 1);
            }
            assert!(
                up.initialized_done.load(Ordering::SeqCst),
                "the proxy exits only after initialized went through"
            );
        })
        .await
        .unwrap();
        server.abort();
    }
}

/// `setup` checks the key against the server, then merges it into `ovcli.conf` with a 0600
/// backup of the old file; `doctor` then passes against that server, and fails (exit 1, human
/// output) once the server is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_writes_verified_credentials_and_doctor_reports_the_server() {
    let state = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(state.clone()).await;
    let base_url = format!("http://{}", server.addr);
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), "http://old.invalid:1933", "old-key");
    fs::write(
        &paths.cli_conf,
        json!({"url": "http://old.invalid:1933", "api_key": "old-key", "plugin": {"antigravity": {"recall": {"limit": 4}}}}).to_string(),
    )
    .unwrap();
    let home = temp.path().display().to_string();
    let ov_home = paths.ov_home.display().to_string();
    let cli_conf = paths.cli_conf.display().to_string();
    let data = paths.plugin_data.display().to_string();
    let envs = [
        ("HOME", home.as_str()),
        ("OPENVIKING_HOME", ov_home.as_str()),
        ("OPENVIKING_CLI_CONFIG_FILE", cli_conf.as_str()),
        ("OPENVIKING_PLUGIN_DATA", data.as_str()),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ];

    // The mock serves from the runtime's worker threads while these calls block.
    let out = run_hook_cmd(
        &["setup", "--url", &base_url, "--api-key-stdin", "--yes"],
        "fresh-user-key-0123456789\n",
        &envs,
    );
    assert_eq!(out.exit_code, 0, "setup failed: {}", out.stderr);
    assert!(
        !out.stderr.contains("fresh-user-key"),
        "setup must not echo the key"
    );
    let written: Value =
        serde_json::from_str(&fs::read_to_string(&paths.cli_conf).unwrap()).unwrap();
    assert_eq!(written["url"], base_url);
    assert_eq!(written["api_key"], "fresh-user-key-0123456789");
    assert_eq!(
        written["plugin"]["antigravity"]["recall"]["limit"], 4,
        "other settings survive"
    );
    let backups: Vec<PathBuf> = fs::read_dir(&paths.ov_home)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ovcli.conf.bak-")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert!(fs::read_to_string(&backups[0]).unwrap().contains("old-key"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in [&paths.cli_conf, &backups[0]] {
            let mode = fs::metadata(file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must be private", file.display());
        }
    }

    let report = run_hook_cmd(&["doctor", "--json"], "", &envs);
    assert_eq!(report.exit_code, 0, "{}", report.stderr);
    let doc: Value = serde_json::from_str(report.stdout.trim()).unwrap();
    assert_eq!(doc["health_ok"], true, "{doc:#}");
    assert_eq!(doc["mcp_tool_count"], 2);
    assert_eq!(doc["ok"], true, "{doc:#}");
    let titles: Vec<String> = doc["sections"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["findings"].as_array().unwrap().clone())
        .map(|f| f["title"].as_str().unwrap().to_string())
        .collect();
    assert!(
        titles
            .iter()
            .any(|t| t.starts_with("MCP tools missing: find, list, tree, grep, glob")),
        "{titles:?}"
    );
    assert!(
        !report.stdout.contains("fresh-user-key-0123456789"),
        "doctor must mask the key"
    );

    drop(server);
    fs::write(
        &paths.cli_conf,
        json!({"url": "http://127.0.0.1:9", "api_key": "fresh-user-key-0123456789"}).to_string(),
    )
    .unwrap();
    let human = run_hook_cmd(&["doctor", "--timeout-ms", "500"], "", &envs);
    assert_eq!(
        human.exit_code, 1,
        "a failed check must exit 1:\n{}",
        human.stdout
    );
    assert!(
        human.stdout.contains("server unreachable"),
        "{}",
        human.stdout
    );
}

/// A server behind a private CA is rejected on the bundled roots alone, and trusted through
/// `OPENVIKING_CA_CERTS` or through a trust store that `SSL_CERT_FILE` names, which the client
/// turns to after the bundled roots fail. `doctor` names the cause and the fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_ca_is_trusted_through_the_ca_bundle_or_the_trust_store() {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "ov-agy test CA");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let server_key = KeyPair::generate().unwrap();
    let server_cert =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&server_key, &ca_cert, &ca_key)
            .unwrap();
    let tls_config = tokio_rustls::rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![server_cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(stream).await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let (status, body) = if request.starts_with(b"GET /health") {
                    (
                        "200 OK",
                        r#"{"status":"ok","healthy":true,"version":"tls-test","auth_mode":"api_key","account_id":"acme","user_id":"alice","role":"user"}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"status":"error"}"#)
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tls.write_all(reply.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });

    let temp = TempDir::new().unwrap();
    let ca_pem = temp.path().join("ca.pem");
    fs::write(&ca_pem, ca_cert.pem()).unwrap();
    let ca = ca_pem.display().to_string();
    let home = temp.path().display().to_string();
    let data = temp.path().join("data").display().to_string();
    let url = format!("https://127.0.0.1:{port}");
    let base = [
        ("HOME", home.as_str()),
        ("OPENVIKING_CREDENTIAL_SOURCE", "env"),
        ("OPENVIKING_URL", url.as_str()),
        ("OPENVIKING_API_KEY", "tls-key"),
        ("OPENVIKING_MEMORY_ENABLED", "1"),
        ("OPENVIKING_PLUGIN_DATA", data.as_str()),
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
    ];
    let run = |args: &[&str], extra: &[(&str, &str)]| {
        let envs: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
        let out = run_hook_cmd(args, "", &envs);
        serde_json::from_str::<Value>(out.stdout.trim())
            .unwrap_or_else(|err| panic!("{err}: {}\n{}", out.stdout, out.stderr))
    };
    let findings = |report: &Value| -> Vec<Value> {
        report["sections"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["findings"].as_array().unwrap().clone())
            .collect()
    };

    // Neither the bundled roots nor this machine's store know the test CA.
    let rejected = run(&["status", "--json"], &[]);
    assert_eq!(rejected["server"]["reachable"], false, "{rejected}");
    let trusted = run(&["status", "--json"], &[("OPENVIKING_CA_CERTS", &ca)]);
    assert_eq!(trusted["server"]["reachable"], true, "{trusted}");
    assert_eq!(trusted["server"]["user"], "alice");
    let via_store = run(&["status", "--json"], &[("SSL_CERT_FILE", &ca)]);
    assert_eq!(via_store["server"]["reachable"], true, "{via_store}");

    let doctor = ["doctor", "--json", "--timeout-ms", "2000"];
    let report = run(&doctor, &[]);
    assert_eq!(report["health_ok"], false);
    let unreachable = findings(&report)
        .into_iter()
        .find(|f| {
            f["title"]
                .as_str()
                .unwrap()
                .starts_with("server unreachable")
        })
        .expect("the TLS failure must be reported");
    assert!(
        unreachable["detail"].as_str().unwrap().starts_with("tls:"),
        "{unreachable}"
    );
    assert!(unreachable["fix"]
        .as_str()
        .unwrap()
        .contains("OPENVIKING_CA_CERTS"));

    let report = run(&doctor, &[("OPENVIKING_CA_CERTS", &ca)]);
    assert_eq!(report["health_ok"], true, "{report:#}");
    assert!(findings(&report).iter().any(|f| f["title"]
        .as_str()
        .unwrap()
        .ends_with(&format!("+ 1 from {ca}"))));

    let report = run(&doctor, &[("OPENVIKING_CA_CERTS", "/missing/ca.pem")]);
    assert!(findings(&report)
        .iter()
        .any(|f| f["level"] == "fail" && f["title"] == "the extra CA bundle cannot be used"));
    server.abort();
}

/// agy 1.5.22+ runs hooks inside subagents. A subagent gets no startup block and no recall;
/// its capture follows `skipSubagentSessions` and its state records the root conversation.
/// The sweep leaves a quiet conversation alone once the server has committed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagents_skip_injection_and_the_sweep_trusts_server_commits() {
    let mock = Arc::new(MockServerState::default());
    let server = spawn_mock_ov_server(mock.clone()).await;
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(temp.path(), &format!("http://{}", server.addr), "key");
    let transcript = temp.path().join("transcript.jsonl");
    let steps = [
        json!({"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"Task from the parent"}),
        json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Subagent findings."}),
    ];
    fs::write(
        &transcript,
        steps.iter().fold(String::new(), |mut out, step| {
            out.push_str(&step.to_string());
            out.push('\n');
            out
        }),
    )
    .unwrap();
    let home = temp.path().to_str().unwrap();
    let cli = paths.cli_conf.to_str().unwrap();
    let data = paths.plugin_data.to_str().unwrap();
    let base = [
        ("HOME", home),
        ("OPENVIKING_CLI_CONFIG_FILE", cli),
        ("OPENVIKING_PLUGIN_DATA", data),
    ];
    let input = |own: &str, root: &str| {
        json!({"conversationId": own, "rootConversationId": root, "cwd": temp.path(),
            "transcriptPath": transcript, "invocationNum": 0,
            "lastUserInput": "Review the design for gaps",
            "fullyIdle": true, "terminationReason": "NO_TOOL_CALL"})
        .to_string()
    };
    let hook = |event: &str, stdin: &str, extra: &[(&str, &str)]| {
        let envs: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
        let out = run_hook_cmd(&["hook", event], stdin, &envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        out.stdout.trim().to_string()
    };

    assert!(
        hook("session-start", &input("root-1", "root-1"), &[]).contains("injectSteps"),
        "the conversation itself still gets the startup block"
    );
    assert_eq!(hook("session-start", &input("sub-1", "root-1"), &[]), "{}");
    let searches = mock.search_hits.load(Ordering::SeqCst);
    assert_eq!(hook("pre-invocation", &input("sub-1", "root-1"), &[]), "{}");
    assert_eq!(
        mock.search_hits.load(Ordering::SeqCst),
        searches,
        "no recall"
    );

    let state_file = paths.plugin_data.join("state/sub-1.json");
    hook(
        "stop",
        &input("sub-1", "root-1"),
        &[("OPENVIKING_SKIP_SUBAGENT_SESSIONS", "1")],
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !state_file.exists(),
        "skipSubagentSessions captures nothing"
    );

    hook("stop", &input("sub-1", "root-1"), &[]);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !state_file.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let state: Value = serde_json::from_slice(&fs::read(&state_file).unwrap()).unwrap();
    assert_eq!(state["root_conversation_id"], "root-1");
    assert!(
        mock.captured_messages
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.session_id == "agy-sub-1"
                && m.body["parts"][0]["text"] == "Subagent findings.")
    );

    // A quiet conversation whose session the server already committed: nothing is pending
    // there, so the sweep only clears its own counter.
    mock.session_meta_enabled.store(true, Ordering::SeqCst);
    mock.pending_tokens.store(0, Ordering::SeqCst);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    fs::write(
        paths.plugin_data.join("state/quiet.json"),
        json!({"conversation_id": "quiet", "ov_session_id": "agy-quiet",
            "uncommitted_turns": 3, "total_captured_turns": 3,
            "updated_at_ms": now - 3 * 3_600_000})
        .to_string(),
    )
    .unwrap();
    let envs: Vec<(&str, &str)> = base.to_vec();
    let out = run_hook_cmd(&["sweep", "--exclude", "root-1"], "", &envs);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        !mock
            .committed_sessions
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "agy-quiet"),
        "the server had already committed it"
    );
    let quiet: Value =
        serde_json::from_slice(&fs::read(paths.plugin_data.join("state/quiet.json")).unwrap())
            .unwrap();
    assert_eq!(quiet["uncommitted_turns"], 0);
    let capture: Value =
        serde_json::from_slice(&fs::read(paths.plugin_data.join("last-capture.json")).unwrap())
            .unwrap();
    assert_eq!(capture["commit"], "skipped");
}

fn rule_search_result() -> Value {
    json!({
        "rules": [{
            "atomic_id": "wire-1",
            "revision": 2,
            "scenario_id": "api",
            "probability": 0.91,
            "uri": "viking://user/alice/rules/wire-1.md",
            "content": "Keep JSON field names stable."
        }],
        "scenarios": ["api"],
        "rendered": "# Applicable OpenViking Rules\n\nMatched 1 active Rule(s).\n\n## [wire-1] Stable wire format\n\nConstraint:\nKeep JSON field names stable.\n\nApplies when: Every situation, except as stated below.\n\nCompiled Rule URI: viking://user/alice/rules/wire-1.md",
        "delivery": {"complete": true, "rule_count": 1, "rendered_chars": 210},
        "scenario_selection": {"mode": "judge"},
        "judge": "pass",
        "warning": "every candidate scored 1.0"
    })
}

/// `rule-search` posts the trimmed task with the plugin's key, without credentials when
/// `redactSecrets` is on and with the threshold only when one is given. It prints the rendered
/// Rules with the delivery facts, or the whole result as JSON; refuses input the server would
/// refuse without sending it; and says why a search did not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rule_search_posts_the_task_and_explains_failures() {
    let requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let reply = Arc::new(Mutex::new(None::<(u16, String)>));
    let app = Router::new().route(
        "/api/v1/rules/search",
        post({
            let requests = Arc::clone(&requests);
            let reply = Arc::clone(&reply);
            move |headers: HeaderMap, Json(body): Json<Value>| {
                let authorization = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                requests.lock().unwrap().push((authorization, body));
                let reply = reply.lock().unwrap().clone();
                async move {
                    match reply {
                        Some((status, body)) => {
                            (StatusCode::from_u16(status).unwrap(), body).into_response()
                        }
                        None => Json(json!({"status": "ok", "result": rule_search_result()}))
                            .into_response(),
                    }
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let temp = TempDir::new().unwrap();
    let paths = setup_test_ovcli(
        temp.path(),
        &format!("http://{}", listener.local_addr().unwrap()),
        "rule-key-0123",
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let envs = worker_envs(temp.path(), &paths);
    let mut refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let cwd = temp.path().display().to_string();
    let token = format!("ghp_{}", "a1B2c3D4e5".repeat(4));

    // The task arrives on stdin and loses the token on the way out.
    refs.push(("OPENVIKING_REDACT_SECRETS", "1"));
    let task = format!("\n  Goal: rename a field in the public API, pushed with {token}.\n\n");
    let out = run_hook_cmd(&["rule-search", "--cwd", &cwd], &task, &refs);
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert!(out.stderr.is_empty(), "stderr: {}", out.stderr);
    assert!(out.stdout.starts_with("# Applicable OpenViking Rules"));
    assert!(out.stdout.ends_with(
        "Compiled Rule URI: viking://user/alice/rules/wire-1.md\n\n---\nDelivery: complete, 1 \
         Rule.\nJudge: pass\nWarning: every candidate scored 1.0\n"
    ));
    {
        let requests = requests.lock().unwrap();
        let (authorization, body) = &requests[0];
        assert_eq!(authorization, "Bearer rule-key-0123");
        let sent = body["task_context"].as_str().unwrap();
        assert!(sent.starts_with("Goal: rename a field in the public API, pushed with "));
        assert!(!sent.contains(&token), "the token left the machine: {sent}");
        assert!(sent.ends_with('.'), "the context was not trimmed: {sent:?}");
        assert!(body.get("rule_probability_threshold").is_none());
        assert_eq!(
            body.as_object().unwrap().len(),
            1,
            "unexpected fields: {body}"
        );
    }
    refs.pop();

    // A flag carries the task; the threshold goes along, and --json prints the whole result.
    let out = run_hook_cmd(
        &[
            "rule-search",
            "--task-context",
            "Goal: bump a dependency",
            "--threshold",
            "0.4",
            "--json",
        ],
        "",
        &refs,
    );
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    assert_eq!(
        serde_json::from_str::<Value>(&out.stdout).unwrap(),
        rule_search_result()
    );
    assert_eq!(
        requests.lock().unwrap()[1].1,
        json!({"task_context": "Goal: bump a dependency", "rule_probability_threshold": 0.4})
    );

    // Input the server would refuse never leaves the machine.
    for args in [
        &["rule-search", "--task-context", " \n "][..],
        &[
            "rule-search",
            "--task-context",
            "Goal: x",
            "--threshold",
            "1.5",
        ][..],
    ] {
        let out = run_hook_cmd(args, "", &refs);
        assert_eq!(out.exit_code, 2, "{args:?}: {}", out.stderr);
        assert_eq!(out.stdout, "");
    }
    let out = run_hook_cmd(&["rule-search"], &"y".repeat(64_001), &refs);
    assert_eq!(out.exit_code, 2);
    assert!(out.stderr.contains("64001 characters"), "{}", out.stderr);
    assert_eq!(requests.lock().unwrap().len(), 2);

    // The limit counts what is sent: `[REDACTED]` is longer than the six-character password,
    // so a task at the limit goes over it once redaction is on.
    let tail = " then mysql -pS3c9xy";
    let at_limit = format!("{}{tail}", "x".repeat(64_000 - tail.chars().count()));
    refs.push(("OPENVIKING_REDACT_SECRETS", "1"));
    let out = run_hook_cmd(&["rule-search"], &at_limit, &refs);
    refs.pop();
    assert_eq!(out.exit_code, 2, "{}", out.stderr);
    assert!(out.stderr.contains("64004 characters"), "{}", out.stderr);
    assert_eq!(requests.lock().unwrap().len(), 2);
    let out = run_hook_cmd(&["rule-search"], &at_limit, &refs);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        requests.lock().unwrap()[2].1["task_context"]
            .as_str()
            .map(|sent| sent.chars().count()),
        Some(64_000)
    );

    // Failures say why the check did not run.
    let failures = [
        (
            400,
            r#"{"status":"error","error":{"code":"INVALID_ARGUMENT","message":"task_context must not be empty"}}"#,
            "OpenViking answered HTTP 400 INVALID_ARGUMENT: task_context must not be empty",
        ),
        (
            404,
            r#"{"status":"error","error":{"code":"NOT_FOUND","message":"Not Found"}}"#,
            "This server has no rule search (POST /api/v1/rules/search).",
        ),
        (
            401,
            r#"{"status":"error","error":{"code":"UNAUTHENTICATED","message":"Invalid API key"}}"#,
            "Check the credentials with `ov-agy doctor`.",
        ),
        (
            200,
            "<html>Sign in</html>",
            "HTTP 200 without an OpenViking JSON envelope",
        ),
        (
            200,
            r#"{"status":"error","error":{"code":"INTERNAL","message":"judge failed"}}"#,
            "OpenViking answered HTTP 200 INTERNAL: judge failed",
        ),
    ];
    for (status, body, expected) in failures {
        *reply.lock().unwrap() = Some((status, body.to_string()));
        let out = run_hook_cmd(&["rule-search", "--task-context", "Goal: x"], "", &refs);
        assert_eq!(out.exit_code, 1, "HTTP {status}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "HTTP {status}: {}", out.stdout);
        assert!(
            out.stderr.contains(expected),
            "HTTP {status}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("The Rule check did not run"),
            "HTTP {status}: {}",
            out.stderr
        );
    }
    server.abort();
}
