use super::{APPROVAL_META, BuiltinTools, CONTEXT_META, Context, KIND_META, schema, validation};
use anyhow::{Result, bail};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities,
        ContentBlock, ElicitationCapability, FormElicitationCapability, Implementation, JsonObject,
        ListToolsResult, MetaObject, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
        ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use std::{borrow::Cow, path::Path, sync::Arc};
use tokio_util::sync::CancellationToken;

impl ServerHandler for BuiltinTools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
            .with_server_info(Implementation::new("Mimir", env!("CARGO_PKG_VERSION")))
            .with_instructions("Mimir provides local workspace tools, calculation, research, weather, and chat-scoped notes. File changes, risky commands, settings changes, and checkpoint rollback require approval.")
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![ProtocolVersion::V_2026_07_28])
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.definitions
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut result = ListToolsResult::with_all_items(self.definitions.clone())
            .with_ttl_ms(3_600_000)
            .with_cache_scope(CacheScope::Public);
        self.include_server_info(&mut result.meta);
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if self.get_tool(&request.name).is_none() {
            return Err(McpError::invalid_params(
                format!("Unknown tool {}", request.name),
                None,
            ));
        }
        let key = match context.meta.get(CONTEXT_META) {
            None => None,
            Some(Value::String(key)) => Some(key.as_str()),
            Some(_) => return Err(McpError::invalid_params("Invalid MCP context", None)),
        };
        let supports_form = context
            .client_capabilities()
            .and_then(|capabilities| capabilities.elicitation)
            .is_some_and(|elicitation| elicitation.form.is_some());
        let mut response = match self
            .handle_call(request, key, supports_form, context.ct.clone())
            .await
        {
            Ok(response) => response,
            Err(error) => {
                if let Some(error) = error.downcast_ref::<McpError>() {
                    return Err(error.clone());
                }
                complete(json!({"error":error.to_string()}), None, None).into()
            }
        };
        match &mut response {
            CallToolResponse::Complete(result) => self.include_server_info(&mut result.meta),
            CallToolResponse::InputRequired(result) => self.include_server_info(&mut result.meta),
            _ => {}
        }
        Ok(response)
    }
}

impl BuiltinTools {
    fn include_server_info(&self, metadata: &mut Option<MetaObject>) {
        metadata.get_or_insert_default().insert(
            "io.modelcontextprotocol/serverInfo".into(),
            serde_json::to_value(self.get_info().server_info)
                .expect("MCP server implementation serialization cannot fail"),
        );
    }

    async fn handle_call(
        &self,
        request: CallToolRequestParams,
        key: Option<&str>,
        supports_form: bool,
        request_cancel: CancellationToken,
    ) -> Result<CallToolResponse> {
        let context = self.context(key)?;
        if request_cancel.is_cancelled() {
            bail!("Tool execution cancelled");
        }
        let name = request.name.as_ref();
        let tool = self
            .definitions
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| anyhow::anyhow!("Unknown tool {name}"))?;
        let args = Value::Object(request.arguments.clone().unwrap_or_default());
        validation::validate(&Value::Object((*tool.input_schema).clone()), &args)?;
        let mut cwd = context.cwd.lock().unwrap().clone();
        let mut approval = None;
        if request.request_state.is_some() {
            let accepted = self.resume_approval(&request, key, &args)?;
            if !accepted.decision {
                return Ok(complete(json!({"error":if accepted.cancelled {"Tool execution cancelled"}else{"Tool execution denied by user"},
                    "status":if accepted.cancelled {"cancelled"}else{"denied"}}), Some(accepted.metadata), None).into());
            }
            cwd = accepted.cwd;
            approval = Some(accepted.metadata);
        } else {
            if request.input_responses.is_some() {
                bail!("Input responses require a server-issued approval continuation");
            }
            if let Some(result) = self.preflight(name, &args, &cwd)? {
                return Ok(complete(result, None, None).into());
            }
            if let Some(mut details) = self.approval_details(name, &args) {
                if !supports_form {
                    let mut required = ClientCapabilities::default();
                    required.elicitation = Some(
                        ElicitationCapability::new().with_form(FormElicitationCapability::new()),
                    );
                    return Err(McpError::missing_required_client_capability(required).into());
                }
                if name == "edit_file" {
                    details["preview"] = self.files.edit(&args, &cwd, false)?;
                }
                details["working_directory"] = json!(cwd);
                return Ok(self
                    .request_approval(key, context, name, args, details, cwd)?
                    .into());
            }
        }
        // Approved edits are checked against the live document again, after the
        // continuation has been consumed and immediately before dispatch.
        match self.preflight(name, &args, &cwd) {
            Ok(Some(result)) => return Ok(complete(result, approval, None).into()),
            Err(error) => {
                return Ok(complete(json!({"error":error.to_string()}), approval, None).into());
            }
            Ok(None) => {}
        }
        let result = self
            .run(&context, name, args, request_cancel, &cwd)
            .await
            .unwrap_or_else(|error| json!({"error":error.to_string()}));
        Ok(complete(
            result,
            approval,
            schema::DRAFT_TOOL_NAMES
                .contains(&name)
                .then_some("draft_editor"),
        )
        .into())
    }

    async fn run(
        &self,
        context: &Arc<Context>,
        name: &str,
        args: Value,
        request_cancel: CancellationToken,
        cwd: &Path,
    ) -> Result<Value> {
        let cancel = context.cancel.child_token();
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _guard = CancelOnDrop(cancel.clone());
        let execution = self.dispatch(context, name, args, cancel.clone(), cwd);
        tokio::pin!(execution);
        tokio::select! { biased;
            _ = request_cancel.cancelled() => { cancel.cancel(); execution.await },
            _ = context.cancel.cancelled() => { cancel.cancel(); execution.await },
            _ = self.shutdown.cancelled() => { cancel.cancel(); execution.await },
            result = &mut execution => result,
        }
    }
}

fn complete(output: Value, approval: Option<Value>, kind: Option<&str>) -> CallToolResult {
    let failed =
        output.get("error").is_some() || output["success"] == false || output["isError"] == true;
    let text = if failed {
        output["error"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| output.to_string())
    } else {
        output["output"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| output.to_string())
    };
    let mut result = if failed {
        CallToolResult::error(vec![ContentBlock::text(text)])
    } else {
        CallToolResult::success(vec![ContentBlock::text(text)])
    };
    result.structured_content = Some(output);
    let mut meta = JsonObject::new();
    if let Some(approval) = approval {
        meta.insert(APPROVAL_META.into(), approval);
    }
    if let Some(kind) = kind {
        meta.insert(KIND_META.into(), json!(kind));
    }
    if !meta.is_empty() {
        result.meta = Some(meta.into());
    }
    result
}
