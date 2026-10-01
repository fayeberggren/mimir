use super::{APPROVAL_META, BuiltinTools, Context, sandbox};
use anyhow::{Context as _, Result, bail, ensure};
use rmcp::model::{
    CallToolRequestParams, ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
    InputRequest, InputRequests, InputRequiredResult, JsonObject, RequestMetaObject,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 256;
const MAX_PENDING_PER_CONTEXT: usize = 32;
const EXPIRY: Duration = Duration::from_secs(600);

pub(super) struct Pending {
    pub(super) context_key: Option<String>,
    context: Arc<Context>,
    name: String,
    args: Value,
    created: Instant,
    metadata: Value,
    cwd: PathBuf,
}

pub(super) struct Approved {
    pub(super) metadata: Value,
    pub(super) decision: bool,
    pub(super) cancelled: bool,
    pub(super) cwd: PathBuf,
}

impl BuiltinTools {
    pub(super) fn approval_details(&self, name: &str, args: &Value) -> Option<Value> {
        let (risk, reason) = match name {
            "edit_file" => (
                "write",
                "This operation changes a workspace file and creates a rollback checkpoint.",
            ),
            "rollback_file_edit" => (
                "write",
                "This operation restores a file checkpoint or deletes a file created by that edit.",
            ),
            "set_config" => ("write", "This operation changes Mimir settings."),
            "run_command" => {
                let risk = sandbox::assess(args);
                if risk["requires_approval"] != true {
                    return None;
                }
                return Some(
                    json!({"title":"Run CLI Command","toolName":name,"input":args,
                    "riskTier":risk["risk_tier"],"reason":risk["reason"],"details":risk}),
                );
            }
            _ => return None,
        };
        let title = self
            .definitions
            .iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.title.as_deref())
            .unwrap_or(name);
        Some(json!({"title":title,"toolName":name,"input":args,"riskTier":risk,"reason":reason}))
    }

    pub(super) fn request_approval(
        &self,
        key: Option<&str>,
        context: Arc<Context>,
        name: &str,
        args: Value,
        metadata: Value,
        cwd: PathBuf,
    ) -> Result<InputRequiredResult> {
        ensure!(
            !context.cancel.is_cancelled() && !self.shutdown.is_cancelled(),
            "Tool context is cancelled"
        );
        let mut pending = self.pending.lock().unwrap();
        ensure!(
            !context.cancel.is_cancelled() && !self.shutdown.is_cancelled(),
            "Tool context is cancelled"
        );
        pending.retain(|_, item| {
            item.created.elapsed() < EXPIRY && !item.context.cancel.is_cancelled()
        });
        ensure!(
            pending.len() < MAX_PENDING,
            "Too many pending MCP approvals"
        );
        ensure!(
            pending
                .values()
                .filter(|item| item.context_key.as_deref() == key)
                .count()
                < MAX_PENDING_PER_CONTEXT,
            "Too many pending approvals for this context"
        );
        let state = uuid::Uuid::new_v4().to_string();
        pending.insert(
            state.clone(),
            Pending {
                context_key: key.map(str::to_owned),
                context,
                name: name.into(),
                args,
                created: Instant::now(),
                metadata: metadata.clone(),
                cwd,
            },
        );
        drop(pending);
        let mut meta = RequestMetaObject::new();
        meta.insert(APPROVAL_META.into(), metadata.clone());
        let mut inputs = InputRequests::new();
        inputs.insert("approval".into(), InputRequest::Elicitation(ElicitRequest::new(ElicitRequestParams::FormElicitationParams {
            meta: Some(meta),
            message: metadata["reason"].as_str().unwrap_or("Approve this operation?").into(),
            requested_schema: serde_json::from_value(json!({"type":"object","properties":{"approved":{"type":"boolean","title":"Approve this operation","default":false}},"required":["approved"]}))?,
        })));
        let mut result = InputRequiredResult::new(Some(inputs), Some(state));
        result.meta = Some(JsonObject::from_iter([(APPROVAL_META.into(), metadata)]).into());
        Ok(result)
    }

    pub(super) fn resume_approval(
        &self,
        request: &CallToolRequestParams,
        key: Option<&str>,
        args: &Value,
    ) -> Result<Approved> {
        let state = request
            .request_state
            .as_deref()
            .context("Approval continuation is required")?;
        let pending = self
            .pending
            .lock()
            .unwrap()
            .remove(state)
            .context("Approval continuation is unknown, expired, or already consumed")?;
        ensure!(
            pending.created.elapsed() < EXPIRY,
            "Approval continuation expired"
        );
        ensure!(
            !pending.context.cancel.is_cancelled() && !self.shutdown.is_cancelled(),
            "Tool context is cancelled"
        );
        ensure!(
            pending.context_key.as_deref() == key
                && pending.name == request.name
                && pending.args == *args,
            "Approval continuation does not match the original tool, arguments, or context"
        );
        let responses = request
            .input_responses
            .as_ref()
            .context("Approval response is required")?;
        ensure!(
            responses.len() == 1,
            "Exactly one approval response is required"
        );
        let response: ElicitResult = serde_json::from_value(
            responses
                .get("approval")
                .context("Approval response is missing")?
                .clone(),
        )?;
        let (decision, cancelled) = match response.action {
            ElicitationAction::Accept => {
                let content = response
                    .content
                    .as_ref()
                    .and_then(Value::as_object)
                    .context("Approval form content is required")?;
                ensure!(content.len() == 1, "Approval form only accepts approved");
                (
                    content
                        .get("approved")
                        .and_then(Value::as_bool)
                        .context("Approval decision must be a boolean")?,
                    false,
                )
            }
            ElicitationAction::Decline => (false, false),
            ElicitationAction::Cancel => (false, true),
            _ => bail!("Unsupported approval action"),
        };
        let mut metadata = pending.metadata;
        metadata["status"] = json!(if cancelled {
            "cancelled"
        } else if decision {
            "approved"
        } else {
            "denied"
        });
        metadata["resolvedAt"] = json!(crate::storage::now_ms());
        Ok(Approved {
            metadata,
            decision,
            cancelled,
            cwd: pending.cwd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Paths, config::Config};
    use tokio_util::sync::CancellationToken;

    fn fixture() -> (tempfile::TempDir, BuiltinTools) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let paths = Paths {
            exec_dir: root.path().into(),
            data_dir: data.clone(),
            libs_dir: data.join("libs"),
            logs_dir: data.join("logs"),
            build_cache_dir: data.join("build-cache"),
            models_dir: data.join("models"),
            settings_path: data.join("settings.json"),
            mcp_config_path: data.join("mcp.json"),
        };
        paths.initialize().unwrap();
        let config = Arc::new(Config::new(paths.settings_path.clone()).unwrap());
        let tools = BuiltinTools::new(&paths, config, CancellationToken::new()).unwrap();
        (root, tools)
    }

    fn request(tools: &BuiltinTools, key: &str) -> Result<InputRequiredResult> {
        let context = tools.context(Some(key))?;
        let cwd = context.cwd.lock().unwrap().clone();
        let args = json!({"temperature":0.5});
        let metadata = tools.approval_details("set_config", &args).unwrap();
        tools.request_approval(Some(key), context, "set_config", args, metadata, cwd)
    }

    #[test]
    fn expired_continuations_are_consumed_without_changing_settings() {
        let (_root, tools) = fixture();
        let key = tools.open_context("chat", CancellationToken::new());
        let required = request(&tools, &key).unwrap();
        let state = required.request_state.unwrap();
        tools
            .pending
            .lock()
            .unwrap()
            .get_mut(&state)
            .unwrap()
            .created = Instant::now() - EXPIRY - Duration::from_secs(1);
        let args = json!({"temperature":0.5});
        let mut resume = CallToolRequestParams::new("set_config")
            .with_arguments(args.as_object().unwrap().clone());
        resume.request_state = Some(state.clone());
        resume.input_responses = Some(
            serde_json::from_value(
                json!({"approval":{"action":"accept","content":{"approved":true}}}),
            )
            .unwrap(),
        );
        assert!(tools.resume_approval(&resume, Some(&key), &args).is_err());
        assert!(!tools.pending.lock().unwrap().contains_key(&state));
        assert_eq!(tools.config.snapshot()["temperature"], 0.7);
    }

    #[test]
    fn pending_approvals_are_bounded_pruned_and_cancelled_with_the_context() {
        let (_root, tools) = fixture();
        for index in 0..MAX_PENDING / MAX_PENDING_PER_CONTEXT {
            let key = tools.open_context(&format!("chat-{index}"), CancellationToken::new());
            for _ in 0..MAX_PENDING_PER_CONTEXT {
                request(&tools, &key).unwrap();
            }
            assert!(request(&tools, &key).is_err());
        }
        let extra = tools.open_context("extra", CancellationToken::new());
        assert!(request(&tools, &extra).is_err());
        assert_eq!(tools.pending.lock().unwrap().len(), MAX_PENDING);

        for pending in tools.pending.lock().unwrap().values_mut() {
            pending.created = Instant::now() - EXPIRY - Duration::from_secs(1);
        }
        request(&tools, &extra).unwrap();
        assert_eq!(tools.pending.lock().unwrap().len(), 1);
        let context = tools.context(Some(&extra)).unwrap();
        tools.close_context(&extra);
        assert!(context.cancel.is_cancelled());
        assert!(tools.pending.lock().unwrap().is_empty());
        assert!(request(&tools, &extra).is_err());
    }
}
