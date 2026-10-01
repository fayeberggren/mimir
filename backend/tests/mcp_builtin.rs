#![cfg(target_os = "linux")]

use mimir::{
    AppState, Paths,
    mcp::{
        McpHub, PROTOCOL_VERSION,
        builtin::{APPROVAL_META, CONTEXT_META},
    },
};
use rmcp::model::{CallToolRequestParams, CallToolResponse};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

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

struct Fixture {
    _root: tempfile::TempDir,
    state: Arc<AppState>,
    workspace: PathBuf,
}

impl Fixture {
    async fn new(port: u16) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let paths = paths(root.path());
        mimir::storage::write_json(
            &paths.settings_path,
            &json!({
                "host":"127.0.0.1", "port":port, "aiToolsDefaultWorkingDirectory":workspace,
            }),
        )
        .unwrap();
        let state = mimir::initialize(paths, CancellationToken::new())
            .await
            .unwrap();
        Self {
            _root: root,
            state,
            workspace,
        }
    }

    fn context(&self, chat: &str, cancel: CancellationToken) -> String {
        self.state.mcp.builtin.open_context(chat, cancel)
    }

    async fn call(&self, params: CallToolRequestParams) -> anyhow::Result<CallToolResponse> {
        self.state
            .mcp
            .call_once("builtin", params, &CancellationToken::new())
            .await
    }

    async fn stop(&self) {
        mimir::shutdown(&self.state).await;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.state.shutdown.cancel();
    }
}

fn params(name: &str, arguments: Value, context: Option<&str>) -> CallToolRequestParams {
    let mut request = json!({"name":name,"arguments":arguments,"_meta":{
        "io.modelcontextprotocol/protocolVersion":PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}},
    }});
    if let Some(context) = context {
        request["_meta"][CONTEXT_META] = json!(context);
    }
    serde_json::from_value(request).unwrap()
}

fn complete(response: CallToolResponse) -> Value {
    match response {
        CallToolResponse::Complete(result) => {
            assert_ne!(result.is_error, Some(true), "{result:?}");
            let value = serde_json::to_value(result).unwrap();
            assert_server_info(&value);
            value
        }
        response => panic!("Expected completed MCP call, got {response:?}"),
    }
}

fn pending(response: CallToolResponse) -> Value {
    match response {
        CallToolResponse::InputRequired(result) => {
            let value = serde_json::to_value(result).unwrap();
            assert_server_info(&value);
            assert_eq!(value["resultType"], "input_required");
            assert!(
                value["requestState"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
            let request = &value["inputRequests"]["approval"];
            assert_eq!(request["method"], "elicitation/create");
            assert_eq!(request["params"]["mode"], "form");
            assert_eq!(
                request["params"]["requestedSchema"]["properties"]["approved"]["type"],
                "boolean"
            );
            value
        }
        response => panic!("Expected MCP form elicitation, got {response:?}"),
    }
}

fn resume(
    mut request: CallToolRequestParams,
    required: &Value,
    approved: bool,
) -> CallToolRequestParams {
    request.request_state = Some(required["requestState"].as_str().unwrap().to_owned());
    request.input_responses = Some(
        serde_json::from_value(json!({"approval":{
            "action":"accept", "content":{"approved":approved},
        }}))
        .unwrap(),
    );
    request
}

fn failed_complete(response: CallToolResponse) -> Value {
    match response {
        CallToolResponse::Complete(result) => {
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let value = serde_json::to_value(result).unwrap();
            assert_server_info(&value);
            value
        }
        response => panic!("Expected a completed MCP tool error, got {response:?}"),
    }
}

fn assert_server_info(result: &Value) {
    let info = &result["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(info["name"], "Mimir", "MCP result: {result}");
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
}

fn assert_failed(response: anyhow::Result<CallToolResponse>) {
    match response {
        Err(_) => {}
        Ok(CallToolResponse::Complete(result)) => {
            assert_eq!(result.is_error, Some(true), "{result:?}")
        }
        response => panic!("Expected an MCP failure, got {response:?}"),
    }
}

#[tokio::test]
async fn builtin_sdk_discovery_lists_real_tools_and_enforces_schemas() {
    let fixture = Fixture::new(8080).await;
    let inventory = fixture.state.mcp.server_info().await;
    assert_eq!(inventory["protocolVersion"], PROTOCOL_VERSION);
    assert!(
        inventory["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server["id"] == "builtin" && server["available"] == true)
    );
    let tools = fixture.state.mcp.available_tools().await.unwrap();
    let names = tools
        .iter()
        .filter(|tool| tool.server == "builtin")
        .map(|tool| tool.tool.name.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 28, "Builtin MCP inventory: {names:?}");
    for name in [
        "calculate",
        "chat_notes",
        "todo_list",
        "read_file",
        "edit_file",
        "run_command",
        "search_web",
        "create_draft",
        "rollback_file_edit",
    ] {
        assert!(
            names.contains(&name),
            "Missing builtin MCP tool {name}: {names:?}"
        );
    }
    for removed in ["search_tool_catalog", "load_tool_definitions"] {
        assert!(!names.contains(&removed));
    }
    let result = complete(
        fixture
            .call(params(
                "calculate",
                json!({"op":"multiply","args":[6,7]}),
                None,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["structuredContent"]["value"].as_f64(), Some(42.0));
    assert_eq!(result["structuredContent"]["output"], "42");
    assert_failed(
        fixture
            .call(params(
                "calculate",
                json!({"op":"multiply","args":[6,7],"approved":true}),
                None,
            ))
            .await,
    );
    let default_notes = complete(
        fixture
            .call(params("chat_notes", json!({"action":"list"}), None))
            .await
            .unwrap(),
    );
    assert_eq!(default_notes["structuredContent"]["chat_id"], "mcp");
    assert_failed(
        fixture
            .call(params(
                "chat_notes",
                json!({"action":"upsert","content":"forged","chat_id":"other"}),
                None,
            ))
            .await,
    );
    fixture.stop().await;
}

#[tokio::test]
async fn notes_and_working_directories_follow_server_owned_chat_contexts() {
    let fixture = Fixture::new(8080).await;
    let alpha = fixture.context("alpha", CancellationToken::new());
    let beta = fixture.context("beta", CancellationToken::new());
    let alpha_result = complete(
        fixture
            .call(params(
                "chat_notes",
                json!({"action":"upsert","note_id":"decision","content":"alpha only"}),
                Some(&alpha),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(alpha_result["structuredContent"]["chat_id"], "alpha");
    let beta_result = complete(
        fixture
            .call(params("chat_notes", json!({"action":"list"}), Some(&beta)))
            .await
            .unwrap(),
    );
    assert_eq!(beta_result["structuredContent"]["notes"], json!([]));
    let subdirectory = fixture.workspace.join("subdirectory");
    fs::create_dir(&subdirectory).unwrap();
    complete(
        fixture
            .call(params(
                "change_working_directory",
                json!({"path":"subdirectory"}),
                Some(&alpha),
            ))
            .await
            .unwrap(),
    );
    let beta_cwd = complete(
        fixture
            .call(params("get_working_directory", json!({}), Some(&beta)))
            .await
            .unwrap(),
    );
    assert_eq!(
        beta_cwd["structuredContent"]["working_directory"],
        json!(fixture.workspace)
    );
    fixture.state.mcp.builtin.close_context(&alpha);
    assert_failed(
        fixture
            .call(params("chat_notes", json!({"action":"list"}), Some(&alpha)))
            .await,
    );
    let reopened = fixture.context("alpha", CancellationToken::new());
    let restored = complete(
        fixture
            .call(params(
                "chat_notes",
                json!({"action":"list"}),
                Some(&reopened),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(
        restored["structuredContent"]["notes"][0]["content"],
        "alpha only"
    );
    let cwd = complete(
        fixture
            .call(params("get_working_directory", json!({}), Some(&reopened)))
            .await
            .unwrap(),
    );
    assert_eq!(
        cwd["structuredContent"]["working_directory"],
        json!(subdirectory)
    );
    fixture.stop().await;
}

#[tokio::test]
async fn file_edit_approvals_cannot_be_forged_denied_or_replayed() {
    let fixture = Fixture::new(8080).await;
    let context = fixture.context("edits", CancellationToken::new());
    let mut original = params(
        "edit_file",
        json!({"path":"created.txt","operation":"write","expected_version":"missing","content":"approved contents"}),
        Some(&context),
    );
    let mut meta = serde_json::to_value(&original).unwrap();
    meta["_meta"][APPROVAL_META] = json!({"approved":true});
    original = serde_json::from_value(meta).unwrap();
    let mut unsolicited = original.clone();
    unsolicited.input_responses = Some(
        serde_json::from_value(json!({"approval":{"action":"accept","content":{"approved":true}}}))
            .unwrap(),
    );
    assert_failed(fixture.call(unsolicited).await);
    assert!(!fixture.workspace.join("created.txt").exists());
    let denied = pending(fixture.call(original.clone()).await.unwrap());
    assert!(!fixture.workspace.join("created.txt").exists());
    let denied_request = resume(original.clone(), &denied, false);
    assert_failed(fixture.call(denied_request.clone()).await);
    assert_failed(fixture.call(denied_request).await);
    assert!(!fixture.workspace.join("created.txt").exists());

    let tamper = pending(fixture.call(original.clone()).await.unwrap());
    let mut altered = resume(original.clone(), &tamper, true);
    altered
        .arguments
        .as_mut()
        .unwrap()
        .insert("content".into(), json!("unapproved changes"));
    assert_failed(fixture.call(altered).await);
    assert!(!fixture.workspace.join("created.txt").exists());

    let approved = pending(fixture.call(original.clone()).await.unwrap());
    let approved_request = resume(original, &approved, true);
    let output = complete(fixture.call(approved_request.clone()).await.unwrap());
    assert!(output["structuredContent"]["checkpoint"]["id"].is_string());
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("created.txt")).unwrap(),
        "approved contents"
    );
    assert_failed(fixture.call(approved_request).await);
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("created.txt")).unwrap(),
        "approved contents"
    );
    fixture.stop().await;
}

#[tokio::test]
async fn approval_revalidates_file_versions_and_cannot_cross_contexts() {
    let fixture = Fixture::new(8080).await;
    let alpha = fixture.context("alpha", CancellationToken::new());
    let beta = fixture.context("beta", CancellationToken::new());
    let target = fixture.workspace.join("note.txt");
    fs::write(&target, "before").unwrap();
    let read = complete(
        fixture
            .call(params(
                "read_file",
                json!({"path":"note.txt"}),
                Some(&alpha),
            ))
            .await
            .unwrap(),
    );
    let request = params(
        "edit_file",
        json!({"path":"note.txt","operation":"write","expected_version":read["structuredContent"]["version"],"content":"after"}),
        Some(&alpha),
    );
    let required = pending(fixture.call(request.clone()).await.unwrap());
    let mut foreign = serde_json::to_value(resume(request.clone(), &required, true)).unwrap();
    foreign["_meta"][CONTEXT_META] = json!(beta);
    assert_failed(fixture.call(serde_json::from_value(foreign).unwrap()).await);
    assert_eq!(fs::read_to_string(&target).unwrap(), "before");
    let stale = pending(fixture.call(request.clone()).await.unwrap());
    fs::write(&target, "independent newer contents").unwrap();
    let stale_failure = failed_complete(
        fixture
            .call(resume(request.clone(), &stale, true))
            .await
            .unwrap(),
    );
    assert_eq!(stale_failure["_meta"][APPROVAL_META]["status"], "approved");
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "independent newer contents"
    );
    fs::write(&target, "before").unwrap();
    let invalid_utf8 = pending(fixture.call(request.clone()).await.unwrap());
    fs::write(&target, [0xff, 0xfe]).unwrap();
    let invalid_failure = failed_complete(
        fixture
            .call(resume(request, &invalid_utf8, true))
            .await
            .unwrap(),
    );
    assert_eq!(
        invalid_failure["_meta"][APPROVAL_META]["status"],
        "approved"
    );
    assert_eq!(fs::read(&target).unwrap(), vec![0xff, 0xfe]);

    let captured = params(
        "edit_file",
        json!({"path":"captured.txt","operation":"write","expected_version":"missing","content":"original working directory"}),
        Some(&alpha),
    );
    let required = pending(fixture.call(captured.clone()).await.unwrap());
    let newer_cwd = fixture.workspace.join("newer-cwd");
    fs::create_dir(&newer_cwd).unwrap();
    complete(
        fixture
            .call(params(
                "change_working_directory",
                json!({"path":"newer-cwd"}),
                Some(&alpha),
            ))
            .await
            .unwrap(),
    );
    complete(
        fixture
            .call(resume(captured, &required, true))
            .await
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("captured.txt")).unwrap(),
        "original working directory"
    );
    assert!(!newer_cwd.join("captured.txt").exists());
    fixture.stop().await;
}

#[tokio::test]
async fn cancelling_a_context_stops_an_approved_cli_command_before_its_next_write() {
    let fixture = Fixture::new(8080).await;
    let cancel = CancellationToken::new();
    let context = fixture.context("cli", cancel.clone());
    let request = params(
        "run_command",
        json!({"command":"printf running > started.txt; sleep 2; printf survived > survived.txt","timeout_ms":5000}),
        Some(&context),
    );
    let required = pending(fixture.call(request.clone()).await.unwrap());
    let state = fixture.state.clone();
    let approved = resume(request, &required, true);
    let running = tokio::spawn(async move {
        state
            .mcp
            .call_once("builtin", approved, &CancellationToken::new())
            .await
    });
    timeout(Duration::from_secs(3), async {
        while !fixture.workspace.join("started.txt").exists() {
            assert!(!running.is_finished(), "CLI exited before starting");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let response = timeout(Duration::from_secs(2), running)
        .await
        .unwrap()
        .unwrap();
    assert_failed(response);
    sleep(Duration::from_millis(2200)).await;
    assert!(!fixture.workspace.join("survived.txt").exists());
    fixture.stop().await;
}

struct Server {
    shutdown: CancellationToken,
    worker: JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.worker.abort();
    }
}

async fn external_client(root: &Path, servers: Value) -> Arc<McpHub> {
    let paths = paths(root);
    mimir::storage::write_json(&paths.mcp_config_path, &json!({"mcpServers":servers})).unwrap();
    let config = Arc::new(mimir::config::Config::new(paths.settings_path.clone()).unwrap());
    let hub = Arc::new(McpHub::new(&paths, config, CancellationToken::new()).unwrap());
    hub.initialize().await.unwrap();
    hub
}

#[tokio::test]
async fn authenticated_http_and_standalone_stdio_expose_the_same_builtin_sdk_tools() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = Fixture::new(address.port()).await;
    let auth = fixture.state.auth.clone();
    tokio::task::spawn_blocking(move || auth.setup_password("MCP interoperability fixture"))
        .await
        .unwrap()
        .unwrap();
    let token = fixture.state.auth.create_session().unwrap();
    let cancel = CancellationToken::new();
    let shutdown = cancel.clone();
    let router = mimir::router(fixture.state.clone());
    let server = Server {
        shutdown: cancel,
        worker: tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .unwrap();
        }),
    };
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    assert_eq!(
        client
            .post(format!("{base}/mcp"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    for (path, post) in [("catalog", false), ("packs", false), ("reload", true)] {
        let url = format!("{base}/api/tools/{path}");
        let request = if post {
            client.post(url)
        } else {
            client.get(url)
        };
        let response = request
            .header("Origin", &base)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        assert!(response.json::<Value>().await.unwrap()["error"].is_string());
    }
    for method in ["server/discover", "tools/list"] {
        let response = client
            .post(format!("{base}/mcp"))
            .bearer_auth(&token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", PROTOCOL_VERSION)
            .header("Mcp-Method", method)
            .json(
                &json!({"jsonrpc":"2.0","id":71,"method":method,"params":{"_meta":{
                    "io.modelcontextprotocol/protocolVersion":PROTOCOL_VERSION,
                    "io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}},
                }}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["id"], 71);
        assert_eq!(body["result"]["resultType"], "complete");
        assert!(body["result"]["ttlMs"].as_u64().is_some());
        assert!(matches!(
            body["result"]["cacheScope"].as_str(),
            Some("public" | "private")
        ));
        assert_eq!(
            body["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "Mimir",
            "{method} response: {body}"
        );
        if method == "server/discover" {
            assert_eq!(
                body["result"]["supportedVersions"],
                json!([PROTOCOL_VERSION])
            );
            assert!(body["result"]["capabilities"]["tools"].is_object());
        } else {
            assert_eq!(body["result"]["ttlMs"], 3_600_000);
            assert_eq!(body["result"]["cacheScope"], "public");
            let tools = body["result"]["tools"].as_array().unwrap();
            assert!(
                tools
                    .iter()
                    .any(|tool| tool["name"] == "calculate"
                        && tool["inputSchema"]["type"] == "object")
            );
            assert!(
                tools
                    .iter()
                    .all(|tool| tool.get("executor").is_none() && tool.get("packId").is_none())
            );
        }
    }
    let response = client
        .post(format!("{base}/mcp"))
        .bearer_auth(&token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL_VERSION)
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", "edit_file")
        .json(&json!({"jsonrpc":"2.0","id":72,"method":"tools/call","params":{
            "name":"edit_file","arguments":{
                "path":"no-form.txt","operation":"write","expected_version":"missing","content":"must not write",
            },"_meta":{
                "io.modelcontextprotocol/protocolVersion":PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities":{},
            },
        }}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["id"], 72);
    assert_eq!(error["error"]["code"], -32021, "{error}");
    assert_eq!(
        error["error"]["data"]["requiredCapabilities"]["elicitation"]["form"],
        json!({})
    );
    assert!(!fixture.workspace.join("no-form.txt").exists());
    let remote = tempfile::tempdir().unwrap();
    let http=external_client(remote.path(),json!({"Mimir HTTP":{"url":format!("{base}/mcp"),"headers":{"Authorization":format!("Bearer {token}")}}})).await;
    let standalone = tempfile::tempdir().unwrap();
    let standalone_paths = paths(standalone.path());
    mimir::storage::write_json(
        &standalone_paths.settings_path,
        &json!({"aiToolsDefaultWorkingDirectory":fixture.workspace}),
    )
    .unwrap();
    let stdio_root = tempfile::tempdir().unwrap();
    let stdio=external_client(stdio_root.path(),json!({"Mimir stdio":{"command":env!("CARGO_BIN_EXE_mimir"),"args":["mcp-server"],"env":{"MIMIR_DATA_DIR":standalone_paths.data_dir}}})).await;
    let expected_tools = fixture
        .state
        .mcp
        .available_tools()
        .await
        .unwrap()
        .into_iter()
        .filter(|tool| tool.server == "builtin")
        .map(|tool| tool.tool.name.into_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(expected_tools.len(), 28);
    for (hub, name) in [(&http, "Mimir HTTP"), (&stdio, "Mimir stdio")] {
        let tools = hub.available_tools().await.unwrap();
        let actual_tools = tools
            .into_iter()
            .filter(|tool| tool.server == name)
            .map(|tool| tool.tool.name.into_owned())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(actual_tools, expected_tools, "{name} tool inventory");
        let output = complete(
            hub.call_once(
                name,
                params("calculate", json!({"op":"multiply","args":[6,7]}), None),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(output["structuredContent"]["value"].as_f64(), Some(42.0));
        assert_eq!(output["resultType"], "complete");
        let path = fixture
            .workspace
            .join(format!("{}-denied.txt", name.replace(' ', "-")));
        let edit = params(
            "edit_file",
            json!({"path":path,"operation":"write","expected_version":"missing","content":"must not write"}),
            None,
        );
        let required = pending(
            hub.call_once(name, edit.clone(), &CancellationToken::new())
                .await
                .unwrap(),
        );
        assert!(!path.exists());
        let denied = failed_complete(
            hub.call_once(
                name,
                resume(edit, &required, false),
                &CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(denied["_meta"][APPROVAL_META]["status"], "denied");
        assert!(!path.exists());
    }
    http.shutdown().await;
    stdio.shutdown().await;
    fixture.stop().await;
    drop(server);
}
