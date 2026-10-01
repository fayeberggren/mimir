#![cfg(target_os = "linux")]

use std::{
    convert::Infallible,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use mimir::{
    Paths,
    mcp::{McpHub, PROTOCOL_VERSION},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    sync::Notify,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const ORIGINAL_TOOL: &str = "look up/æ";
const EXTERNAL_SERVER: &str = "Research Server";
const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_META: &str = "io.modelcontextprotocol/clientCapabilities";

fn paths(root: &Path) -> Paths {
    let data = root.join("data");
    Paths {
        exec_dir: root.into(),
        data_dir: data.clone(),
        libs_dir: data.join("libs"),
        logs_dir: data.join("logs"),
        build_cache_dir: data.join("build-cache"),
        models_dir: data.join("models"),
        settings_path: data.join("settings.json"),
        mcp_config_path: data.join("mcp.json"),
    }
}

fn hub(root: &Path, servers: Value, shutdown: CancellationToken) -> Arc<McpHub> {
    let paths = paths(root);
    fs::create_dir_all(&paths.data_dir).unwrap();
    mimir::storage::write_json(&paths.mcp_config_path, &json!({"mcpServers":servers})).unwrap();
    let config = Arc::new(mimir::config::Config::new(paths.settings_path.clone()).unwrap());
    Arc::new(McpHub::new(&paths, config, shutdown).unwrap())
}

async fn external_tools(hub: &McpHub) -> Vec<Value> {
    hub.available_tools()
        .await
        .unwrap()
        .into_iter()
        .filter(|available| available.server == EXTERNAL_SERVER)
        .map(|available| serde_json::to_value(available.tool).unwrap())
        .collect()
}

async fn assert_http_ready(hub: &McpHub, fixture: &HttpFixture) {
    let inventory = hub.server_info().await;
    let tools = external_tools(hub).await;
    let requests = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| json!({"headers":format!("{:?}",request.headers),"body":request.body}))
        .collect::<Vec<_>>();
    assert_eq!(
        tools.len(),
        2,
        "External HTTP inventory: {inventory}; requests: {}",
        json!(requests)
    );
    assert!(tools.iter().any(|tool| tool["name"] == ORIGINAL_TOOL));
    assert!(tools.iter().any(|tool| tool["name"] == "ping"));
}

async fn call(hub: &McpHub, arguments: Value) -> anyhow::Result<Value> {
    let params = rmcp::model::CallToolRequestParams::new(ORIGINAL_TOOL)
        .with_arguments(arguments.as_object().unwrap().clone());
    match hub
        .call_once(EXTERNAL_SERVER, params, &CancellationToken::new())
        .await?
    {
        rmcp::model::CallToolResponse::Complete(result) => {
            anyhow::ensure!(
                result.is_error != Some(true),
                "Fixture tool returned an MCP error"
            );
            Ok(serde_json::to_value(result.content)?)
        }
        result => anyhow::bail!("Unexpected MCP fixture response: {result:?}"),
    }
}

fn schema() -> Value {
    json!({"type":"object","properties":{
        "filter":{"type":"object","properties":{
            "region":{"type":"string","x-mcp-header":"Region"},
            "count":{"type":"integer","x-mcp-header":"Count"},
            "archived":{"type":"boolean","x-mcp-header":"Archived"}
        }},
        "optional":{"type":"string","x-mcp-header":"Optional"}
    }})
}

fn tool(name: &str, input_schema: Value) -> Value {
    json!({"name":name,"description":"Local transport fixture","inputSchema":input_schema})
}

fn complete(request: &Value, mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo":{"name":"Local MCP fixture","version":"1.0.0"}});
    if request["method"] == "tools/list" || request["method"] == "server/discover" {
        result["ttlMs"] = json!(0);
        result["cacheScope"] = json!("private");
    }
    json!({"jsonrpc":"2.0","id":request["id"],"result":result})
}

#[derive(Clone, Copy)]
enum HttpMode {
    Json,
    Sse,
    RepeatedCursor,
    TooManyTools,
    Oversized,
    Hang,
}

#[derive(Clone)]
struct RecordedRequest {
    headers: HeaderMap,
    body: Value,
}

struct HttpFixture {
    mode: HttpMode,
    requests: Mutex<Vec<RecordedRequest>>,
    called: Notify,
    override_tools: Mutex<Option<Vec<Value>>>,
    shutdown: CancellationToken,
}

async fn external_mcp(
    State(state): State<Arc<HttpFixture>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    state.requests.lock().unwrap().push(RecordedRequest {
        headers,
        body: request.clone(),
    });
    let method = request["method"].as_str().unwrap();
    let override_tools = state.override_tools.lock().unwrap().clone();
    let result = match method {
        "server/discover" => {
            json!({"supportedVersions":[PROTOCOL_VERSION],"capabilities":{"tools":{}}})
        }
        "tools/list" if override_tools.is_some() => {
            json!({"tools":override_tools.clone().unwrap()})
        }
        "tools/list" if matches!(state.mode, HttpMode::RepeatedCursor) => {
            json!({"tools":[],"nextCursor":"again"})
        }
        "tools/list" if matches!(state.mode, HttpMode::TooManyTools) => {
            json!({"tools":(0..10_001).map(|index| tool(&format!("tool_{index}"),json!({"type":"object"}))).collect::<Vec<_>>()})
        }
        "tools/list" if request["params"]["cursor"] == "page-two" => {
            json!({"tools":[tool("ping",json!({"type":"object","properties":{}}))]})
        }
        "tools/list" => json!({"tools":[tool(ORIGINAL_TOOL,schema())],"nextCursor":"page-two"}),
        "tools/call" => {
            state.called.notify_one();
            if matches!(state.mode, HttpMode::Hang) {
                state.shutdown.cancelled().await;
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            if matches!(state.mode, HttpMode::Oversized) {
                json!({"content":[{"type":"text","text":"x".repeat(8*1024*1024+1)}]})
            } else {
                json!({"content":[{"type":"text","text":request["params"]["name"]}],"isError":false})
            }
        }
        _ => panic!("Unexpected fixture method {method}"),
    };
    let response = complete(&request, result);
    if matches!(state.mode, HttpMode::Sse) && method == "tools/call" {
        let pretty = serde_json::to_string_pretty(&response).unwrap();
        let mut event = String::from(
            "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"fixture\",\"progress\":1}}\r\n\r\n",
        );
        for line in pretty.lines() {
            event.push_str("data: ");
            event.push_str(line);
            event.push_str("\r\n");
        }
        event.push_str("\r\n");
        let chunks = event
            .as_bytes()
            .chunks(7)
            .map(|chunk| Ok::<_, Infallible>(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        return Response::builder()
            .header("Content-Type", "text/event-stream")
            .body(Body::from_stream(futures_util::stream::iter(chunks)))
            .unwrap();
    }
    Json(response).into_response()
}

struct LocalServer {
    url: String,
    shutdown: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl LocalServer {
    async fn serve(router: Router, shutdown: CancellationToken) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let closing = shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(closing.cancelled_owned())
                .await
                .unwrap();
        });
        Self {
            url,
            shutdown,
            task: Some(task),
        }
    }

    async fn fixture(mode: HttpMode) -> (Self, Arc<HttpFixture>) {
        let shutdown = CancellationToken::new();
        let state = Arc::new(HttpFixture {
            mode,
            requests: Mutex::new(Vec::new()),
            called: Notify::new(),
            override_tools: Mutex::new(None),
            shutdown: shutdown.clone(),
        });
        let router = Router::new()
            .route("/mcp", post(external_mcp))
            .with_state(state.clone());
        (Self::serve(router, shutdown).await, state)
    }

    async fn stop(&mut self) {
        self.shutdown.cancel();
        if let Some(mut task) = self.task.take()
            && timeout(Duration::from_secs(3), &mut task).await.is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

fn http_servers(server: &LocalServer) -> Value {
    json!({"Research Server":{"url":format!("{}/mcp",server.url),"headers":{"X-Fixture":"configured"}}})
}

fn decode(value: &str) -> String {
    if let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|value| value.strip_suffix("?="))
    {
        String::from_utf8(STANDARD.decode(encoded).unwrap()).unwrap()
    } else {
        value.to_owned()
    }
}

#[tokio::test]
async fn http_pagination_recovers_original_names_and_sends_protocol_header_bindings() {
    let directory = tempfile::tempdir().unwrap();
    let (mut server, fixture) = LocalServer::fixture(HttpMode::Json).await;
    let registry = hub(
        directory.path(),
        http_servers(&server),
        CancellationToken::new(),
    );
    registry.initialize().await.unwrap();
    assert_http_ready(&registry, &fixture).await;
    let listed = external_tools(&registry).await;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["name"], ORIGINAL_TOOL);
    let region = "  Føroyar\n";
    let result = call(
        &registry,
        json!({"filter":{"region":region,"count":7,"archived":true},"optional":"provided"}),
    )
    .await
    .unwrap();
    assert_eq!(result, json!([{"type":"text","text":ORIGINAL_TOOL}]));
    let recorded = fixture.requests.lock().unwrap().clone();
    assert_eq!(
        recorded
            .iter()
            .filter(|request| request.body["method"] == "tools/list")
            .count(),
        2
    );
    assert!(
        recorded
            .iter()
            .any(|request| request.body["params"]["cursor"] == "page-two")
    );
    for request in &recorded {
        assert_eq!(request.headers["mcp-protocol-version"], PROTOCOL_VERSION);
        assert_eq!(
            request.headers["mcp-method"].to_str().unwrap(),
            request.body["method"]
        );
        assert_eq!(request.headers["x-fixture"], "configured");
        assert_eq!(
            request.body["params"]["_meta"][VERSION_META],
            PROTOCOL_VERSION
        );
        assert!(request.body["params"]["_meta"][CAPABILITIES_META].is_object());
    }
    let call = recorded
        .iter()
        .find(|request| request.body["method"] == "tools/call")
        .unwrap();
    assert_eq!(call.body["params"]["name"], ORIGINAL_TOOL);
    assert_eq!(
        decode(call.headers["mcp-name"].to_str().unwrap()),
        ORIGINAL_TOOL
    );
    assert_eq!(
        decode(call.headers["mcp-param-region"].to_str().unwrap()),
        region
    );
    assert_eq!(call.headers["mcp-param-count"], "7");
    assert_eq!(call.headers["mcp-param-archived"], "true");
    assert!(!call.headers.contains_key("region"));
    registry.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn explicit_reload_refreshes_tools_without_a_configuration_change() {
    let directory = tempfile::tempdir().unwrap();
    let (mut server, fixture) = LocalServer::fixture(HttpMode::Json).await;
    let hub = hub(
        directory.path(),
        http_servers(&server),
        CancellationToken::new(),
    );
    hub.initialize().await.unwrap();
    assert_http_ready(&hub, &fixture).await;
    assert_eq!(external_tools(&hub).await.len(), 2);
    let frozen = hub
        .available_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.server == EXTERNAL_SERVER && tool.tool.name == ORIGINAL_TOOL)
        .unwrap()
        .tool;
    let client = hub.client(EXTERNAL_SERVER).await.unwrap();
    let before = fixture.requests.lock().unwrap().len();
    *fixture.override_tools.lock().unwrap() = Some(vec![tool(
        ORIGINAL_TOOL,
        json!({"type":"object","properties":{"revision":{"type":"string"}},"required":["revision"]}),
    )]);
    hub.initialize().await.unwrap();
    let request = rmcp::model::CallToolRequestParams::new(ORIGINAL_TOOL).with_arguments(
        json!({"revision":"new schema"})
            .as_object()
            .unwrap()
            .clone(),
    );
    assert!(
        client
            .call_selected(&frozen, request, &CancellationToken::new())
            .await
            .is_err()
    );
    *fixture.override_tools.lock().unwrap() = Some(vec![tool(
        "replacement",
        json!({"type":"object","properties":{}}),
    )]);
    hub.initialize().await.unwrap();
    let tools = external_tools(&hub).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "replacement");
    assert!(call(&hub, json!({})).await.is_err());
    {
        let recorded = fixture.requests.lock().unwrap();
        assert!(
            recorded[before..]
                .iter()
                .any(|request| request.body["method"] == "tools/list")
        );
        assert!(
            !recorded[before..]
                .iter()
                .any(|request| request.body["method"] == "tools/call")
        );
    }
    hub.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn optional_header_bindings_are_omitted_and_unsafe_integers_never_reach_server() {
    let directory = tempfile::tempdir().unwrap();
    let (mut server, fixture) = LocalServer::fixture(HttpMode::Json).await;
    let registry = hub(
        directory.path(),
        http_servers(&server),
        CancellationToken::new(),
    );
    registry.initialize().await.unwrap();
    assert_http_ready(&registry, &fixture).await;
    call(&registry, json!({})).await.unwrap();
    call(&registry, json!({"filter":null,"optional":null}))
        .await
        .unwrap();
    for count in [9_007_199_254_740_992_i64, -9_007_199_254_740_992_i64] {
        assert!(
            call(&registry, json!({"filter":{"count":count}}))
                .await
                .is_err()
        );
    }
    let recorded = fixture.requests.lock().unwrap().clone();
    let calls = recorded
        .iter()
        .filter(|request| request.body["method"] == "tools/call")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    for call in calls {
        assert!(!call.headers.contains_key("mcp-param-region"));
        assert!(!call.headers.contains_key("mcp-param-count"));
        assert!(!call.headers.contains_key("mcp-param-optional"));
    }
    registry.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn streamed_http_responses_survive_fragmented_multiline_events_and_notifications() {
    let directory = tempfile::tempdir().unwrap();
    let (mut server, fixture) = LocalServer::fixture(HttpMode::Sse).await;
    let registry = hub(
        directory.path(),
        http_servers(&server),
        CancellationToken::new(),
    );
    registry.initialize().await.unwrap();
    assert_http_ready(&registry, &fixture).await;
    assert_eq!(
        call(&registry, json!({})).await.unwrap()[0]["text"],
        ORIGINAL_TOOL
    );
    registry.shutdown().await;
    server.stop().await;
}

#[tokio::test]
async fn repeated_cursors_and_oversized_tool_lists_are_rejected_during_discovery() {
    for mode in [HttpMode::RepeatedCursor, HttpMode::TooManyTools] {
        let directory = tempfile::tempdir().unwrap();
        let (mut server, fixture) = LocalServer::fixture(mode).await;
        let registry = hub(
            directory.path(),
            http_servers(&server),
            CancellationToken::new(),
        );
        registry.initialize().await.unwrap();
        assert!(external_tools(&registry).await.is_empty());
        if matches!(mode, HttpMode::RepeatedCursor) {
            assert_eq!(
                fixture
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|request| request.body["method"] == "tools/list")
                    .count(),
                2
            );
        }
        registry.shutdown().await;
        server.stop().await;
    }
}

#[tokio::test]
async fn oversized_json_responses_are_bounded_and_http_calls_cancel_promptly() {
    for mode in [HttpMode::Oversized, HttpMode::Hang] {
        let directory = tempfile::tempdir().unwrap();
        let (mut server, fixture) = LocalServer::fixture(mode).await;
        let closing = CancellationToken::new();
        let registry = hub(directory.path(), http_servers(&server), closing.clone());
        registry.initialize().await.unwrap();
        assert_http_ready(&registry, &fixture).await;
        let calling = registry.clone();
        let request = tokio::spawn(async move { call(&calling, json!({})).await });
        timeout(Duration::from_secs(5), fixture.called.notified())
            .await
            .unwrap();
        if matches!(mode, HttpMode::Hang) {
            closing.cancel();
        }
        let result = timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        registry.shutdown().await;
        server.stop().await;
    }
}

// The child runs this same test executable. FD 3 carries MCP frames while libtest
// output goes to /dev/null, so the transport sees real newline-delimited JSON.
#[tokio::test]
async fn stdio_server_fixture() {
    let Ok(mode) = std::env::var("MIMIR_MCP_STDIO_MODE") else {
        return;
    };
    let pid_path = PathBuf::from(std::env::var_os("MIMIR_MCP_STDIO_PIDS").unwrap());
    let mut descendant = None;
    if mode != "happy" {
        let ready = pid_path.with_extension("ready");
        let child = Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' TERM; printf ready > \"$MIMIR_MCP_READY\"; exec sleep 300",
            ])
            .env("MIMIR_MCP_READY", &ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        descendant = child.id();
        // Retain the process as a descendant until the transport kills the group.
        std::mem::forget(child);
        while !ready.exists() {
            sleep(Duration::from_millis(5)).await;
        }
    }
    fs::write(
        &pid_path,
        serde_json::to_vec(&json!({"leader":std::process::id(),"descendant":descendant})).unwrap(),
    )
    .unwrap();
    let file = fs::OpenOptions::new()
        .write(true)
        .open("/proc/self/fd/3")
        .unwrap();
    let mut output = tokio::fs::File::from_std(file);
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = input.next_line().await.unwrap() {
        let request: Value = serde_json::from_str(&line).unwrap();
        if mode == "hang" {
            std::future::pending::<()>().await;
        }
        let result = match request["method"].as_str().unwrap() {
            "server/discover" => {
                json!({"supportedVersions":[if mode=="unsupported" {"2025-03-26"} else {PROTOCOL_VERSION}],"capabilities":{"tools":{}}})
            }
            "tools/list" => {
                json!({"tools":[tool(ORIGINAL_TOOL,json!({"type":"object","properties":{}}))]})
            }
            "tools/call" => {
                json!({"content":[{"type":"text","text":request["params"]["name"]}],"isError":false})
            }
            method => panic!("Unexpected stdio method {method}"),
        };
        output
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"fixture\",\"progress\":1}}\n")
            .await
            .unwrap();
        output
            .write_all(&serde_json::to_vec(&complete(&request, result)).unwrap())
            .await
            .unwrap();
        output.write_all(b"\n").await.unwrap();
        output.flush().await.unwrap();
    }
}

fn stdio_servers(root: &Path, mode: &str) -> (Value, PathBuf) {
    let pids = root.join("stdio-pids.json");
    let config = json!({"Research Server":{
        "command":"/bin/sh",
        "args":["-c","exec 3>&1; exec \"$MIMIR_MCP_TEST_BINARY\" --exact stdio_server_fixture --nocapture >/dev/null"],
        "env":{"MIMIR_MCP_TEST_BINARY":std::env::current_exe().unwrap(),"MIMIR_MCP_STDIO_MODE":mode,"MIMIR_MCP_STDIO_PIDS":pids}
    }});
    (config, pids)
}

struct ProcessGroup {
    leader: i32,
    descendant: Option<i32>,
}

impl ProcessGroup {
    async fn wait_for_file(path: &Path) -> Self {
        let value = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(bytes) = tokio::fs::read(path).await
                    && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
                {
                    break value;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        Self {
            leader: value["leader"].as_i64().unwrap() as i32,
            descendant: value["descendant"].as_i64().map(|pid| pid as i32),
        }
    }

    async fn assert_stopped(&self) {
        let result = timeout(Duration::from_secs(3), async {
            while running(self.leader) || self.descendant.is_some_and(running) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "MCP process group survived cleanup: leader {}, descendant {:?}",
            self.leader,
            self.descendant
        );
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(self.leader),
            nix::sys::signal::Signal::SIGKILL,
        );
        if let Some(pid) = self.descendant {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

fn running(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .is_some_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state != "Z")
        })
}

#[tokio::test]
async fn stdio_recovers_original_names_and_shutdown_is_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let (servers, pids) = stdio_servers(directory.path(), "happy");
    let registry = hub(directory.path(), servers, CancellationToken::new());
    registry.initialize().await.unwrap();
    let process = ProcessGroup::wait_for_file(&pids).await;
    assert_eq!(external_tools(&registry).await[0]["name"], ORIGINAL_TOOL);
    assert_eq!(
        call(&registry, json!({})).await.unwrap()[0]["text"],
        ORIGINAL_TOOL
    );
    registry.shutdown().await;
    registry.shutdown().await;
    process.assert_stopped().await;
}

#[tokio::test]
async fn failed_stdio_initialization_kills_descendants_that_ignore_sigterm() {
    let directory = tempfile::tempdir().unwrap();
    let (servers, pids) = stdio_servers(directory.path(), "unsupported");
    let registry = hub(directory.path(), servers, CancellationToken::new());
    registry.initialize().await.unwrap();
    let process = ProcessGroup::wait_for_file(&pids).await;
    assert!(external_tools(&registry).await.is_empty());
    process.assert_stopped().await;
    registry.shutdown().await;
}

#[tokio::test]
async fn cancellation_and_caller_timeout_during_stdio_initialization_kill_process_groups() {
    for cancel_token in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let (servers, pids) = stdio_servers(directory.path(), "hang");
        let closing = CancellationToken::new();
        let registry = hub(directory.path(), servers, closing.clone());
        let mut initializing = Box::pin(registry.initialize());
        let process = tokio::select! {
            process = ProcessGroup::wait_for_file(&pids) => process,
            result = &mut initializing => panic!("Hung fixture initialized unexpectedly: {result:?}"),
        };
        if cancel_token {
            closing.cancel();
            assert!(
                timeout(Duration::from_secs(3), &mut initializing)
                    .await
                    .unwrap()
                    .is_err()
            );
        } else {
            assert!(
                timeout(Duration::from_millis(50), initializing)
                    .await
                    .is_err()
            );
        }
        process.assert_stopped().await;
        registry.shutdown().await;
    }
}

#[tokio::test]
async fn inbound_mcp_rejects_missing_or_mismatched_protocol_routing_headers() {
    let directory = tempfile::tempdir().unwrap();
    let state = mimir::initialize(paths(directory.path()), CancellationToken::new())
        .await
        .unwrap();
    let auth = state.auth.clone();
    tokio::task::spawn_blocking(move || auth.setup_password("transport fixture password"))
        .await
        .unwrap()
        .unwrap();
    let token = state.auth.create_session().unwrap();
    let mut server =
        LocalServer::serve(mimir::router(state.clone()), CancellationToken::new()).await;
    let client = reqwest::Client::new();
    let mut request = json!({"jsonrpc":"2.0","id":9,"method":"tools/list","params":{"_meta":{
        VERSION_META:PROTOCOL_VERSION,CAPABILITIES_META:{}}}});
    for (version, method) in [
        (None, Some("tools/list")),
        (Some(PROTOCOL_VERSION), None),
        (Some("unsupported"), Some("tools/list")),
        (Some(PROTOCOL_VERSION), Some("tools/call")),
    ] {
        let mut post = client
            .post(format!("{}/mcp", server.url))
            .bearer_auth(&token)
            .header("Accept", "application/json, text/event-stream");
        if let Some(value) = version {
            post = post.header("MCP-Protocol-Version", value);
        }
        if let Some(value) = method {
            post = post.header("Mcp-Method", value);
        }
        let response = post.json(&request).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["code"], -32020);
        assert_eq!(error["id"], 9);
    }
    let response = client
        .post(format!("{}/mcp", server.url))
        .bearer_auth(&token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL_VERSION)
        .header("Mcp-Method", "tools/list")
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["result"]["resultType"], "complete");
    assert!(
        result["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "calculate")
    );
    request["method"] = json!("tools/call");
    request["params"]["name"] = json!("get_config");
    request["params"]["arguments"] = json!({});
    for name in [None, Some("wrong"), Some("=?base64?%%%?=")] {
        let mut post = client
            .post(format!("{}/mcp", server.url))
            .bearer_auth(&token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .header("Mcp-Method", "tools/call");
        if let Some(name) = name {
            post = post.header("Mcp-Name", name);
        }
        let response = post.json(&request).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.json::<Value>().await.unwrap()["error"]["code"],
            -32020
        );
    }
    mimir::shutdown(&state).await;
    server.stop().await;
}
