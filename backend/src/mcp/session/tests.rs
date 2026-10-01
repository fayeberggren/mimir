use super::*;
use crate::{Paths, config::Config};
use rmcp::{
    RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        InputRequiredResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use std::{
    borrow::Cow,
    sync::atomic::{AtomicUsize, Ordering},
};
use std::{fs, path::Path, time::Duration};

async fn hub(root: &Path) -> Arc<McpHub> {
    let paths = Paths {
        exec_dir: root.into(),
        data_dir: root.join("data"),
        libs_dir: root.join("libs"),
        logs_dir: root.join("logs"),
        build_cache_dir: root.join("cache"),
        models_dir: root.join("models"),
        settings_path: root.join("settings.json"),
        mcp_config_path: root.join("mcp.json"),
    };
    paths.initialize().unwrap();
    let config = Arc::new(Config::new(paths.settings_path.clone()).unwrap());
    config
        .update(json!({"aiToolsDefaultWorkingDirectory":root}))
        .unwrap();
    let hub = Arc::new(McpHub::new(&paths, config, CancellationToken::new()).unwrap());
    hub.initialize().await.unwrap();
    hub
}

fn scope(names: &[&str]) -> Value {
    json!({"useDefaultTools":false,"tools":names.iter().map(|name| json!({"server":"builtin","name":name})).collect::<Vec<_>>()})
}

async fn pending(events: &mut broadcast::Receiver<Value>) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["event"] == "approval_required" {
                return event["tool_call"]["approval"].clone();
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn all_selected_schemas_are_immediate_and_calls_cannot_expand_scope() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    hub.begin_task_session(
        "task",
        "chat",
        scope(&["calculate", "calculate_batch"]),
        false,
    )
    .await
    .unwrap();
    let functions = hub.functions("task");
    assert_eq!(functions.as_array().unwrap().len(), 2);
    assert!(
        functions
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "builtin__calculate_batch")
    );
    let result = hub
        .execute_call(
            "task",
            "builtin__calculate",
            "call",
            json!({"op":"add","args":[2,2]}),
        )
        .await
        .unwrap();
    assert!(result.success, "{}", result.tool_call);
    assert_eq!(result.tool_call["serverId"], "builtin");
    assert_eq!(result.tool_call["toolName"], "calculate");
    assert_eq!(result.tool_call["output"]["value"], 4.0);
    assert!(result.tool_call.get("packId").is_none());
    assert!(result.tool_call.get("executor").is_none());
    assert!(result.tool_call.get("canonicalId").is_none());
    assert_eq!(result.tool_call["mcpResult"]["resultType"], "complete");
    assert!(
        hub.execute_call(
            "task",
            "builtin__run_command",
            "call",
            json!({"command":"true"})
        )
        .await
        .is_err()
    );
    assert!(
        hub.execute_call("task", "load_tool_definitions", "call", json!({}))
            .await
            .is_err()
    );
    hub.end_task_session("task");
    hub.shutdown().await;
}

#[tokio::test]
async fn duplicate_sessions_and_empty_scope_preserve_the_active_selection() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    hub.begin_task_session("task", "chat", scope(&["calculate"]), false)
        .await
        .unwrap();
    assert!(
        hub.begin_task_session("task", "other", scope(&[]), false)
            .await
            .is_err()
    );
    assert_eq!(hub.functions("task").as_array().unwrap().len(), 1);
    hub.end_task_session("task");
    hub.begin_task_session("empty", "chat", scope(&[]), false)
        .await
        .unwrap();
    assert_eq!(hub.functions("empty"), json!([]));
    hub.end_task_session("empty");
    hub.begin_task_session("revision", "chat", scope(&[]), true)
        .await
        .unwrap();
    assert_eq!(hub.functions("revision").as_array().unwrap().len(), 6);
    hub.end_task_session("revision");
    hub.begin_task_session(
        "defaults",
        "chat",
        json!({"useDefaultTools":true,"tools":[{"server":"builtin","name":"get_config"}]}),
        false,
    )
    .await
    .unwrap();
    let functions = hub.functions("defaults");
    assert_eq!(
        functions.as_array().unwrap().len(),
        crate::mcp::builtin::schema::DEFAULT_TOOL_NAMES.len() + 1
    );
    assert!(
        functions
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "builtin__get_config")
    );
    assert!(
        functions
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "builtin__calculate")
    );
    hub.end_task_session("defaults");
    assert!(
        hub.begin_task_session(
            "old",
            "chat",
            json!({"enabledPackIds":["calculator"]}),
            false
        )
        .await
        .is_err()
    );
    hub.shutdown().await;
}

#[tokio::test]
async fn chat_notes_and_working_directories_survive_sessions_without_crossing_chats() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("work");
    fs::create_dir(&directory).unwrap();
    let hub = hub(temp.path()).await;
    let selection = scope(&[
        "chat_notes",
        "change_working_directory",
        "get_working_directory",
    ]);
    hub.begin_task_session("first", "chat", selection.clone(), false)
        .await
        .unwrap();
    let result = hub
        .execute_call(
            "first",
            "builtin__chat_notes",
            "set",
            json!({"action":"set_plan","content":"Plan"}),
        )
        .await
        .unwrap();
    assert!(result.success);
    let result = hub
        .execute_call(
            "first",
            "builtin__change_working_directory",
            "cwd",
            json!({"path":"work"}),
        )
        .await
        .unwrap();
    assert!(result.success);
    hub.end_task_session("first");
    hub.begin_task_session("second", "chat", selection.clone(), false)
        .await
        .unwrap();
    let result = hub
        .execute_call(
            "second",
            "builtin__chat_notes",
            "get",
            json!({"action":"list"}),
        )
        .await
        .unwrap();
    assert_eq!(result.tool_call["output"]["notes"][0]["content"], "Plan");
    let result = hub
        .execute_call("second", "builtin__get_working_directory", "cwd", json!({}))
        .await
        .unwrap();
    assert_eq!(
        result.tool_call["output"]["working_directory"],
        json!(directory)
    );
    hub.end_task_session("second");
    hub.begin_task_session("other", "other-chat", selection, false)
        .await
        .unwrap();
    let result = hub
        .execute_call(
            "other",
            "builtin__chat_notes",
            "get",
            json!({"action":"list"}),
        )
        .await
        .unwrap();
    assert_eq!(result.tool_call["output"]["count"], 0);
    let result = hub
        .execute_call("other", "builtin__get_working_directory", "cwd", json!({}))
        .await
        .unwrap();
    assert_eq!(
        result.tool_call["output"]["working_directory"],
        json!(temp.path())
    );
    hub.end_task_session("other");
    hub.shutdown().await;
}

#[tokio::test]
async fn ending_a_session_wakes_mcp_approval_and_prevents_the_edit() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    hub.begin_task_session("task", "chat", scope(&["edit_file"]), false)
        .await
        .unwrap();
    let mut events = hub.subscribe("task").unwrap();
    let worker_hub = hub.clone();
    let worker = tokio::spawn(async move {
        worker_hub.execute_call("task","builtin__edit_file","call",json!({"path":"note.txt","operation":"write","expected_version":"missing","content":"hello"})).await
    });
    let approval = pending(&mut events).await;
    assert_eq!(
        approval["requestedSchema"]["properties"]["approved"]["type"],
        "boolean"
    );
    hub.end_task_session("task");
    let result = tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.tool_call["status"], "cancelled");
    assert_eq!(result.tool_call["approval"]["status"], "cancelled");
    assert!(!temp.path().join("note.txt").exists());
    hub.shutdown().await;
}

#[tokio::test]
async fn host_denial_preserves_the_mcp_request_and_never_creates_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    hub.begin_task_session("task", "chat", scope(&["edit_file"]), false)
        .await
        .unwrap();
    let mut events = hub.subscribe("task").unwrap();
    let worker_hub = hub.clone();
    let worker = tokio::spawn(async move {
        worker_hub.execute_call("task","builtin__edit_file","call",json!({"path":"note.txt","operation":"write","expected_version":"missing","content":"hello"})).await
    });
    let approval = pending(&mut events).await;
    hub.resolve_approval(approval["id"].as_str().unwrap(), false, "Denied", None)
        .unwrap();
    let result = worker.await.unwrap().unwrap();
    assert!(!result.success);
    assert_eq!(result.tool_call["status"], "denied");
    assert_eq!(result.tool_call["approval"]["status"], "denied");
    assert_eq!(
        result.tool_call["mcpInputRequired"]["resultType"],
        "input_required"
    );
    assert!(result.tool_call.get("mcpResult").is_none());
    assert!(!temp.path().join("note.txt").exists());
    hub.end_task_session("task");
    hub.shutdown().await;
}

#[tokio::test]
async fn mcp_form_validation_and_one_decision_guard_approved_versioned_edits() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    hub.begin_task_session("task", "chat", scope(&["edit_file"]), false)
        .await
        .unwrap();
    let mut events = hub.subscribe("task").unwrap();
    let worker_hub = hub.clone();
    let worker = tokio::spawn(async move {
        worker_hub.execute_call("task","builtin__edit_file","call",json!({"path":"note.txt","operation":"write","expected_version":"missing","content":"before"})).await
    });
    let approval = pending(&mut events).await;
    let id = approval["id"].as_str().unwrap();
    assert!(
        hub.resolve_approval(id, true, "", Some(json!({"approved":"yes"})))
            .is_err()
    );
    assert_eq!(hub.list_approvals("task")[0]["status"], "pending");
    hub.resolve_approval(id, true, "", Some(json!({"approved":true})))
        .unwrap();
    assert_eq!(
        hub.resolve_approval(id, false, "retry", None).unwrap()["status"],
        "approved"
    );
    let result = worker.await.unwrap().unwrap();
    assert!(result.success);
    assert_eq!(result.tool_call["approval"]["status"], "approved");
    assert_eq!(result.tool_call["output"]["rollback_available"], true);
    assert_eq!(
        fs::read_to_string(temp.path().join("note.txt")).unwrap(),
        "before"
    );
    while events.try_recv().is_ok() {}
    let expected = result.tool_call["output"]["version"].clone();
    let worker_hub = hub.clone();
    let edit = tokio::spawn(async move {
        worker_hub.execute_call("task","builtin__edit_file","stale",json!({"path":"note.txt","operation":"write","expected_version":expected,"content":"after"})).await
    });
    let approval = pending(&mut events).await;
    fs::write(temp.path().join("note.txt"), "newer").unwrap();
    hub.resolve_approval(
        approval["id"].as_str().unwrap(),
        true,
        "",
        Some(json!({"approved":true})),
    )
    .unwrap();
    let result = edit.await.unwrap().unwrap();
    assert!(!result.success);
    assert_eq!(result.tool_call["output"]["stale"], true);
    assert_eq!(result.tool_call["approval"]["status"], "approved");
    assert_eq!(
        fs::read_to_string(temp.path().join("note.txt")).unwrap(),
        "newer"
    );
    hub.end_task_session("task");
    hub.shutdown().await;
}

#[derive(Clone)]
struct FormServer {
    calls: Arc<AtomicUsize>,
    observed: Arc<Mutex<Vec<CallToolRequestParams>>>,
    empty_tools: bool,
}

impl FormServer {
    fn tool() -> Tool {
        Tool::new(
            "confirm",
            "Request two form inputs",
            json!({"type":"object","properties":{},"additionalProperties":false})
                .as_object()
                .unwrap()
                .clone(),
        )
    }
}

impl ServerHandler for FormServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
            .with_server_info(Implementation::new("Form fixture", "1"))
    }
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![ProtocolVersion::V_2026_07_28])
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        (!self.empty_tools && name == "confirm").then(Self::tool)
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let mut result = ListToolsResult::default();
        if !self.empty_tools {
            result.tools.push(Self::tool());
        }
        Ok(result)
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.observed.lock().unwrap().push(request.clone());
        if request.request_state.is_none() {
            let result: InputRequiredResult = serde_json::from_value(json!({
                "resultType":"input_required","requestState":"opaque-工具-state","inputRequests":{
                    "first":{"method":"elicitation/create","params":{"mode":"form","message":"Enter a label","requestedSchema":{"type":"object","properties":{"label":{"type":"string","minLength":2}},"required":["label"]}}},
                    "second":{"method":"elicitation/create","params":{"mode":"form","message":"Enable optional behavior","requestedSchema":{"type":"object","properties":{"enabled":{"type":"boolean"}},"required":["enabled"]}}},
                }
            })).unwrap();
            Ok(result.into())
        } else {
            let mut result = CallToolResult::success(vec![ContentBlock::text("done")]);
            result.structured_content = Some(json!({"done":true}));
            result.meta = Some(
                json!({"fixture/hostOnly":"private"})
                    .as_object()
                    .unwrap()
                    .clone()
                    .into(),
            );
            Ok(result.into())
        }
    }
}

async fn connect_forms(
    hub: &McpHub,
    empty_tools: bool,
) -> (FormServer, tokio::task::JoinHandle<()>) {
    let server = FormServer {
        calls: Arc::new(AtomicUsize::new(0)),
        observed: Arc::new(Mutex::new(vec![])),
        empty_tools,
    };
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, server_write) = tokio::io::split(server_io);
    let handler = server.clone();
    let worker = tokio::spawn(async move {
        let service = handler
            .serve_with_ct(
                crate::mcp::transport::BoundedIo::<RoleServer, _, _>::new(
                    server_read,
                    server_write,
                ),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        service.waiting().await.unwrap();
    });
    let client = Arc::new(
        crate::mcp::Client::connect(
            crate::mcp::transport::BoundedIo::new(client_read, client_write),
            CancellationToken::new(),
        )
        .await
        .unwrap(),
    );
    hub.external.write().await.insert(
        "forms".into(),
        crate::mcp::ExternalServer {
            config: json!({}),
            client: Some(client),
            error: None,
        },
    );
    (server, worker)
}

#[tokio::test]
async fn external_forms_validate_both_inputs_echo_state_and_preserve_raw_results() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    let (server, server_worker) = connect_forms(&hub, false).await;
    hub.begin_task_session(
        "task",
        "chat",
        json!({"useDefaultTools":false,"servers":["forms"]}),
        false,
    )
    .await
    .unwrap();
    let name = selection::model_name("forms", "confirm");
    let mut events = hub.subscribe("task").unwrap();
    let worker_hub = hub.clone();
    let worker = tokio::spawn(async move {
        worker_hub
            .execute_call("task", &name, "call", json!({}))
            .await
    });
    let first = pending(&mut events).await;
    assert!(
        hub.resolve_approval(
            first["id"].as_str().unwrap(),
            true,
            "",
            Some(json!({"label":"x"}))
        )
        .is_err()
    );
    hub.resolve_approval(
        first["id"].as_str().unwrap(),
        true,
        "",
        Some(json!({"label":"yes"})),
    )
    .unwrap();
    let second = pending(&mut events).await;
    hub.resolve_approval(
        second["id"].as_str().unwrap(),
        true,
        "",
        Some(json!({"enabled":false})),
    )
    .unwrap();
    let result = worker.await.unwrap().unwrap();
    assert!(result.success, "{}", result.tool_call);
    assert_eq!(server.calls.load(Ordering::SeqCst), 2);
    let requests = server.observed.lock().unwrap().clone();
    assert_eq!(
        requests[1].request_state.as_deref(),
        Some("opaque-工具-state")
    );
    assert_eq!(requests[1].arguments, requests[0].arguments);
    assert_eq!(
        requests[1].input_responses.as_ref().unwrap()["first"]["content"],
        json!({"label":"yes"})
    );
    assert_eq!(
        requests[1].input_responses.as_ref().unwrap()["second"]["content"],
        json!({"enabled":false})
    );
    assert_eq!(
        result.tool_call["elicitations"].as_array().unwrap().len(),
        2
    );
    assert_eq!(result.tool_call["mcpResult"]["content"][0]["text"], "done");
    assert_eq!(
        result.tool_call["mcpResult"]["structuredContent"],
        json!({"done":true})
    );
    assert_eq!(
        result.tool_call["mcpResult"]["_meta"]["fixture/hostOnly"],
        "private"
    );
    assert!(!result.model_output.contains("hostOnly"));
    hub.end_task_session("task");
    hub.shutdown().await;
    server_worker.await.unwrap();
}

#[tokio::test]
async fn denying_an_external_form_never_retries_the_tool() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    let (server, server_worker) = connect_forms(&hub, false).await;
    hub.begin_task_session(
        "task",
        "chat",
        json!({"useDefaultTools":false,"servers":["forms"]}),
        false,
    )
    .await
    .unwrap();
    let name = selection::model_name("forms", "confirm");
    let mut events = hub.subscribe("task").unwrap();
    let worker_hub = hub.clone();
    let worker = tokio::spawn(async move {
        worker_hub
            .execute_call("task", &name, "call", json!({}))
            .await
    });
    let approval = pending(&mut events).await;
    hub.resolve_approval(approval["id"].as_str().unwrap(), false, "", None)
        .unwrap();
    let result = worker.await.unwrap().unwrap();
    assert_eq!(result.tool_call["status"], "denied");
    assert!(!result.success);
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    assert!(result.tool_call.get("mcpResult").is_none());
    hub.end_task_session("task");
    hub.shutdown().await;
    server_worker.await.unwrap();
}

#[tokio::test]
async fn selected_empty_servers_are_valid_and_unavailable_servers_still_fail() {
    let temp = tempfile::tempdir().unwrap();
    let hub = hub(temp.path()).await;
    let (server, worker) = connect_forms(&hub, true).await;
    hub.begin_task_session(
        "empty",
        "chat",
        json!({"useDefaultTools":false,"servers":["forms"]}),
        false,
    )
    .await
    .unwrap();
    assert_eq!(hub.functions("empty"), json!([]));
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    hub.end_task_session("empty");
    assert!(
        hub.begin_task_session(
            "missing-tool",
            "chat",
            json!({"useDefaultTools":false,"tools":[{"server":"forms","name":"confirm"}]}),
            false
        )
        .await
        .is_err()
    );
    assert!(
        hub.begin_task_session(
            "missing-server",
            "chat",
            json!({"useDefaultTools":false,"servers":["missing"]}),
            false
        )
        .await
        .is_err()
    );
    hub.client("forms").await.unwrap().stop().await;
    let error = hub
        .begin_task_session(
            "closed",
            "chat",
            json!({"useDefaultTools":false,"servers":["forms"]}),
            false,
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Selected MCP server is unavailable: forms")
    );
    hub.shutdown().await;
    worker.await.unwrap();
}
