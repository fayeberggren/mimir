use super::super::builtin::CONTEXT_META;
use super::{ExecutionResult, McpHub, Session, emit};
use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, DEFAULT_MRTR_MAX_ROUNDS,
    RequestMetaObject,
};
use serde_json::{Value, json};

impl McpHub {
    pub async fn execute_call(
        &self,
        task_id: &str,
        name: &str,
        call_id: &str,
        args: Value,
    ) -> Result<ExecutionResult> {
        let session = self.session(task_id)?;
        let selected = session
            .selected
            .get(name)
            .context("MCP tool is outside the active task scope")?;
        let mut call = json!({"id":call_id,"name":name,"serverId":selected.server,"toolName":selected.tool.name,
            "title":selected.tool.title.as_deref().unwrap_or(&selected.tool.name),"input":args,"status":"queued"});
        emit(&session, "queued", &call);
        let result = async {
            let arguments = args
                .as_object()
                .context("MCP tool arguments must be an object")?
                .clone();
            let schema = serde_json::to_value(&selected.tool.input_schema)?;
            let validator =
                jsonschema::validator_for(&schema).context("MCP tool input schema is invalid")?;
            validator.validate(&args).map_err(|error| {
                anyhow!(
                    "MCP tool arguments do not match its input schema at {}: {error}",
                    error.instance_path
                )
            })?;
            let mut params = CallToolRequestParams::new(selected.tool.name.to_string())
                .with_arguments(arguments);
            if selected.server == "builtin" {
                let mut meta = RequestMetaObject::new();
                meta.insert(CONTEXT_META.to_owned(), json!(session.context));
                params.meta = Some(meta);
            }
            for _ in 0..DEFAULT_MRTR_MAX_ROUNDS {
                if session.cancel.is_cancelled() {
                    bail!("Tool execution cancelled");
                }
                call["status"] = json!("executing");
                emit(&session, "executing", &call);
                match selected
                    .client
                    .call_selected(&selected.tool, params.clone(), &session.cancel)
                    .await?
                {
                    CallToolResponse::Complete(result) => return Ok(result),
                    CallToolResponse::InputRequired(result) => {
                        call["mcpInputRequired"] = serde_json::to_value(&result)?;
                        let Some(responses) = self
                            .fulfill_inputs(task_id, &session, &mut call, &result)
                            .await?
                        else {
                            bail!("Tool execution denied by user");
                        };
                        params.input_responses = (!responses.is_empty()).then_some(responses);
                        params.request_state = result.request_state;
                    }
                    _ => bail!("MCP tool returned an unsupported result type"),
                }
            }
            bail!("MCP tool exceeded the input round limit")
        }
        .await;
        Ok(match result {
            Ok(result) => finish(&session, call, result),
            Err(error) => {
                let status = if session.cancel.is_cancelled() {
                    "cancelled"
                } else if call["approval"]["status"] == "denied" {
                    "denied"
                } else {
                    "failed"
                };
                finish_error(&session, call, status, &error.to_string())
            }
        })
    }
}

fn finish(session: &Session, mut call: Value, result: CallToolResult) -> ExecutionResult {
    let success = result.is_error != Some(true);
    let denied = call["approval"]["status"] == "denied";
    let status = if session.cancel.is_cancelled() {
        "cancelled"
    } else if denied {
        "denied"
    } else if success {
        "completed"
    } else {
        "failed"
    };
    let raw = serde_json::to_value(&result).expect("MCP result serialization cannot fail");
    call["output"] = result
        .structured_content
        .clone()
        .unwrap_or_else(|| json!({"content":result.content}));
    call["mcpResult"] = raw.clone();
    // MCP metadata belongs to the host UI and must not be exposed to the model.
    let mut model_result = raw;
    model_result.as_object_mut().unwrap().remove("_meta");
    let model_output = model_result.to_string();
    call["modelOutput"] = json!(model_output);
    call["status"] = json!(status);
    if !success {
        call["error"] = result
            .content
            .iter()
            .find_map(|content| {
                let content = serde_json::to_value(content).ok()?;
                content["text"].as_str().map(str::to_owned)
            })
            .map_or_else(|| call["output"].clone(), |text| json!(text));
    }
    emit(session, status, &call);
    ExecutionResult {
        success: success && !denied && !session.cancel.is_cancelled(),
        model_output,
        tool_call: call,
    }
}

fn finish_error(session: &Session, mut call: Value, status: &str, error: &str) -> ExecutionResult {
    let output = json!({"error":error});
    let model_output = output.to_string();
    call["status"] = json!(status);
    call["output"] = output;
    call["error"] = json!(error);
    call["modelOutput"] = json!(model_output);
    emit(session, status, &call);
    ExecutionResult {
        success: false,
        model_output,
        tool_call: call,
    }
}
