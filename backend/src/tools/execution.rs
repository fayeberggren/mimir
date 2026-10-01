use super::catalog::catalog_results;
use super::{
    Definition, ExecutionResult, Session, ToolSystem, calculator, external, file_reader,
    filesystem, sandbox, validation,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

impl ToolSystem {
    pub async fn execute(&self, task_id: &str, name: &str, args: Value) -> Result<Value> {
        let result = self
            .execute_call(task_id, name, &uuid::Uuid::new_v4().to_string(), args)
            .await?;
        Ok(result.tool_call["output"].clone())
    }
    pub async fn execute_call(
        &self,
        task_id: &str,
        name: &str,
        call_id: &str,
        args: Value,
    ) -> Result<ExecutionResult> {
        let session = self.session(task_id)?;
        let tool = {
            let registry = self.registry.lock().unwrap();
            let loaded = session.loaded.lock().unwrap();
            registry
                .tools
                .values()
                .find(|t| {
                    t.name == name
                        && session.enabled.contains(&t.pack)
                        && (t.always || loaded.contains(&t.canonical))
                })
                .cloned()
                .context("Tool is not loaded in the active session")?
        };
        let mut call = json!({"id":call_id,"name":name,"canonicalId":tool.canonical,"title":tool.title,"packId":tool.pack,"executor":tool.executor,"riskTier":tool.policy["riskTier"],"approvalMode":tool.policy["approvalMode"],"input":args,"status":"queued"});
        if let Err(error) = validation::validate(&tool.schema, &args) {
            return Ok(finish(&session, call, json!({"error":error.to_string()})));
        }
        let cli = tool.executor == "native" && tool.config["handler"] == "cli_run_command";
        let risk = if cli {
            sandbox::assess(&args)
        } else {
            json!({})
        };
        let approval_required = tool.policy["approvalMode"] == "prompt"
            || (tool.policy["approvalMode"] == "conditional" && risk["requires_approval"] == true);
        if session.cancel.is_cancelled() {
            return Ok(finish(
                &session,
                call,
                json!({"error":"Tool execution cancelled"}),
            ));
        }
        if tool.config["handler"] == "filesystem_edit_file" {
            let cwd = session.cwd.lock().unwrap().clone();
            match self.files.edit(&args, &cwd, false) {
                Ok(result) if result["changed"] == false || result.get("error").is_some() => {
                    return Ok(finish(&session, call, result));
                }
                Err(error) => {
                    return Ok(finish(&session, call, json!({"error":error.to_string()})));
                }
                _ => {}
            }
        }
        if approval_required {
            let approved = self
                .await_approval(task_id, &session, &mut call, &risk)
                .await;
            if !approved {
                let cancelled = session.cancel.is_cancelled();
                call["status"] = json!(if cancelled { "cancelled" } else { "denied" });
                call["error"] = json!(if cancelled {
                    "Tool execution cancelled"
                } else {
                    "Tool execution denied by user"
                });
                call["modelOutput"] = call["error"].clone();
                emit(
                    &session,
                    if cancelled { "cancelled" } else { "denied" },
                    &call,
                );
                return Ok(ExecutionResult {
                    success: false,
                    model_output: call["error"].as_str().unwrap_or("").into(),
                    tool_call: call,
                });
            }
            call["status"] = json!("approved");
            emit(&session, "approved", &call);
        }
        call["status"] = json!("executing");
        emit(&session, "executing", &call);
        let result = self
            .dispatch(&session, &tool, args)
            .await
            .unwrap_or_else(|e| json!({"error":e.to_string()}));
        Ok(finish(&session, call, result))
    }
    async fn dispatch(
        &self,
        session: &Arc<Session>,
        tool: &Definition,
        args: Value,
    ) -> Result<Value> {
        if session.cancel.is_cancelled() {
            bail!("Tool execution cancelled");
        }
        match tool.executor.as_str() {
            "native" => {
                let handler = tool.config["handler"]
                    .as_str()
                    .context("Native tool is missing handler")?;
                let cwd = session.cwd.lock().unwrap().clone();
                match handler {
                    "search_tool_catalog" => {
                        let registry = self.registry.lock().unwrap();
                        Ok(
                            json!({"query":args["query"],"results":catalog_results(&registry,args["query"].as_str().unwrap_or(""),Some(&session.enabled),args["limit"].as_u64().unwrap_or(8) as usize)}),
                        )
                    }
                    "load_tool_definitions" => {
                        let registry = self.registry.lock().unwrap();
                        let mut loaded = session.loaded.lock().unwrap();
                        let mut new = vec![];
                        let mut skipped = vec![];
                        let mut rejected = vec![];
                        for id in args["tool_ids"]
                            .as_array()
                            .context("tool_ids must be an array")?
                            .iter()
                            .filter_map(Value::as_str)
                        {
                            if let Some(tool) = registry.tools.get(id).filter(|t| t.catalog) {
                                if !session.enabled.contains(&tool.pack) {
                                    rejected.push(json!({"tool_id":id,"reason":"out_of_scope"}));
                                } else if loaded.insert(id.into()) {
                                    new.push(id);
                                } else {
                                    skipped.push(id);
                                }
                            } else {
                                rejected.push(json!({"tool_id":id,"reason":"unknown_tool"}));
                            }
                        }
                        Ok(
                            json!({"loaded":new,"skipped":skipped,"rejected":rejected,"active_tools":loaded.len()}),
                        )
                    }
                    "calculator_calculate" => calculator::calculate(&args),
                    "calculator_calculate_batch" => {
                        sandbox::calculate_batch(&args, session.cancel.clone()).await
                    }
                    "websearch_search"
                    | "websearch_fetch_url"
                    | "websearch_open_result"
                    | "websearch_related_results"
                    | "websearch_status" => {
                        self.search
                            .execute(handler, args, session.cancel.clone())
                            .await
                    }
                    "file_reader_read_file" => file_reader::read_file(&args, &cwd),
                    "filesystem_list_directory" => filesystem::directory(&args, &cwd, false),
                    "filesystem_directory_tree" => filesystem::directory(&args, &cwd, true),
                    "filesystem_get_working_directory" => Ok(json!({"working_directory":cwd})),
                    "filesystem_change_working_directory" => {
                        let target = filesystem::resolve(
                            args["path"].as_str().context("path is required")?,
                            &cwd,
                        )?;
                        if !target.is_dir() {
                            bail!("Path is not a directory");
                        }
                        *session.cwd.lock().unwrap() = target.clone();
                        Ok(json!({"previous_working_directory":cwd,"working_directory":target}))
                    }
                    "filesystem_edit_file" => self.files.edit(&args, &cwd, true),
                    "assistant_workspace_chat_notes" | "assistant_workspace_todo_list" => {
                        self.workspace.execute(
                            &self.paths.data_dir.join("assistant-workspace"),
                            &session.chat_id,
                            handler,
                            &args,
                        )
                    }
                    "cli_run_command" => {
                        let risk = sandbox::assess(&args);
                        let config = json!({"command":args["command"],"allowNetwork":args["allow_network"].as_bool().unwrap_or(false),"timeoutMs":args["timeout_ms"].as_u64().unwrap_or(15000),"maxOutputBytes":args["max_output_chars"].as_u64().unwrap_or(20000)});
                        let mut result = sandbox::execute(
                            &config,
                            &cwd,
                            session.cancel.clone(),
                            risk["requires_approval"] != true,
                        )
                        .await?;
                        result["risk_assessment"] = risk;
                        Ok(result)
                    }
                    handler if handler.starts_with("draft_editor_") => {
                        session.draft.lock().unwrap().execute(handler, &args)
                    }
                    _ => {
                        external::execute(
                            handler,
                            args,
                            &self.config,
                            &self.paths,
                            session.cancel.clone(),
                        )
                        .await
                    }
                }
            }
            "sandbox" => {
                let config = interpolate(tool.config.clone(), &args);
                let cwd = config["workspaceRoot"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| session.cwd.lock().unwrap().clone());
                let mut config = config;
                if let Some(values) = config["args"].as_array() {
                    let mut command = config["command"].as_str().unwrap_or("").to_string();
                    for value in values {
                        if let Some(value) = value.as_str() {
                            command.push(' ');
                            command.push_str(&shell_quote(value));
                        }
                    }
                    config["command"] = json!(command);
                }
                sandbox::execute(&config, &cwd, session.cancel.clone(), false).await
            }
            "http" => {
                execute_http(
                    interpolate(tool.config.clone(), &args),
                    session.cancel.clone(),
                )
                .await
            }
            "mcp" => {
                let name = tool.config["toolName"]
                    .as_str()
                    .context("MCP tool name is missing")?;
                let server = tool.config["serverName"]
                    .as_str()
                    .context("MCP server name is missing")?;
                tokio::select! {_=session.cancel.cancelled()=>bail!("Tool execution cancelled"),result=self.mcp.call_bridged_tool(server,name,args)=>result}
            }
            _ => bail!("Unsupported executor: {}", tool.executor),
        }
    }
}

pub(super) fn emit(session: &Session, event: &str, call: &Value) {
    let _ = session
        .events
        .send(json!({"type":"tool_event","event":event,"tool_call":call}));
}
fn finish(session: &Session, mut call: Value, result: Value) -> ExecutionResult {
    let failed =
        result.get("error").is_some() || result["success"] == false || result["isError"] == true;
    let output = if failed {
        result["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| result.to_string())
    } else {
        result["output"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| result.to_string())
    };
    call["status"] = json!(if failed { "failed" } else { "completed" });
    call["output"] = result;
    if failed {
        call["error"] = call["output"]["error"].clone();
    }
    call["modelOutput"] = json!(output);
    emit(session, if failed { "failed" } else { "completed" }, &call);
    ExecutionResult {
        success: !failed,
        model_output: output,
        tool_call: call,
    }
}
fn interpolate(mut value: Value, args: &Value) -> Value {
    match &mut value {
        Value::String(s) => {
            let mut out = String::new();
            let mut tail = s.as_str();
            while let Some(start) = tail.find("{{") {
                out.push_str(&tail[..start]);
                let Some(end) = tail[start + 2..].find("}}") else {
                    out.push_str(&tail[start..]);
                    tail = "";
                    break;
                };
                let token = tail[start + 2..start + 2 + end].trim();
                if let Some(key) = token.strip_prefix("args.")
                    && let Some(value) = args.get(key)
                {
                    out.push_str(value.as_str().unwrap_or(&value.to_string()));
                }
                tail = &tail[start + end + 4..];
            }
            out.push_str(tail);
            *s = out;
        }
        Value::Array(a) => {
            for item in a {
                *item = interpolate(item.take(), args);
            }
        }
        Value::Object(o) => {
            for item in o.values_mut() {
                *item = interpolate(item.take(), args);
            }
        }
        _ => {}
    }
    value
}
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
async fn execute_http(config: Value, cancel: CancellationToken) -> Result<Value> {
    let timeout = config["timeoutMs"]
        .as_u64()
        .unwrap_or(15000)
        .clamp(1000, 60000);
    let url = config["url"]
        .as_str()
        .context("HTTP tool is missing http.url")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout))
        .build()?;
    let method = config["method"]
        .as_str()
        .unwrap_or("GET")
        .parse::<reqwest::Method>()?;
    let mut request = client.request(method, url);
    if let Some(headers) = config["headers"].as_object() {
        for (key, value) in headers {
            if let Some(value) = value.as_str() {
                request = request.header(key, value);
            }
        }
    }
    if let Some(body) = config.get("body").filter(|v| !v.is_null()) {
        request = if let Some(body) = body.as_str() {
            request.body(body.to_string())
        } else {
            request.json(body)
        };
    }
    let mut response = tokio::select! {_=cancel.cancelled()=>bail!("Tool execution cancelled"),response=request.send()=>response?};
    let status = response.status();
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! {_=cancel.cancelled()=>bail!("Tool execution cancelled"),chunk=response.chunk()=>chunk?};
        let Some(chunk) = chunk else { break };
        if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
            bail!("HTTP tool response exceeds 2 MiB");
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice::<Value>(&bytes)
        .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
    let mut output = &body;
    for part in config["responsePath"]
        .as_str()
        .unwrap_or("")
        .split('.')
        .filter(|s| !s.is_empty())
    {
        output = &output[part];
    }
    let mut result = json!({"http_status":status.as_u16(),"body":body,"output":output});
    if !status.is_success() {
        result["error"] = json!(format!("HTTP request failed with status {status}"));
    }
    Ok(result)
}
