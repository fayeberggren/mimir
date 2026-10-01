use super::super::builtin::APPROVAL_META;
use super::{Approval, McpHub, Session, Sessions, emit};
use crate::storage::now_ms;
use anyhow::{Context, Result, anyhow, bail};
use rmcp::model::{
    ElicitRequestParams, ElicitResult, ElicitationAction, InputRequest, InputRequiredResult,
    InputResponses,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

impl McpHub {
    pub(super) async fn fulfill_inputs(
        &self,
        task_id: &str,
        session: &Session,
        call: &mut Value,
        result: &InputRequiredResult,
    ) -> Result<Option<InputResponses>> {
        let mut responses = InputResponses::new();
        let details = result
            .meta
            .as_ref()
            .and_then(|meta| meta.get(APPROVAL_META))
            .cloned()
            .unwrap_or_else(|| json!({}));
        for (input_id, request) in result.input_requests.as_ref().into_iter().flatten() {
            let InputRequest::Elicitation(request) = request else {
                bail!(
                    "MCP server requested unsupported client input; only form elicitation is available"
                );
            };
            let ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } = &request.params
            else {
                bail!("MCP URL elicitation is unsupported; the tool was not resumed");
            };
            let schema = serde_json::to_value(requested_schema)?;
            jsonschema::validator_for(&schema)
                .context("MCP server provided an invalid elicitation schema")?;
            let id = format!("elicitation_{}", uuid::Uuid::new_v4());
            let (decision, mut receiver) = watch::channel(None);
            let approval = Arc::new(Approval {
                value: Mutex::new(json!({
                    "id":id,"taskId":task_id,"toolCallId":call["id"],
                    "serverId":call["serverId"],"toolName":call["toolName"],"name":call["name"],
                    "title":details.get("title").unwrap_or(&call["title"]),
                    "message":message,"requestedSchema":schema,"inputRequest":request,
                    "inputRequestId":input_id,"riskTier":details["riskTier"],
                    "reason":details.get("reason").unwrap_or(&json!(message)),"details":details,
                    "input":call["input"],"status":"pending","note":"","createdAt":now_ms(),"resolvedAt":0,
                })),
                decision,
            });
            {
                let mut approvals = self.sessions.approvals.lock().unwrap();
                let cutoff = now_ms().saturating_sub(300_000);
                approvals.retain(|_, approval| {
                    let value = approval.value.lock().unwrap();
                    value["status"] == "pending"
                        || value["resolvedAt"].as_i64().unwrap_or(0) >= cutoff
                });
                approvals.insert(id, approval.clone());
            }
            record_approval(call, &approval);
            call["status"] = json!("waiting_approval");
            emit(session, "approval_required", call);
            let response = loop {
                let response = receiver.borrow_and_update().clone();
                if let Some(response) = response {
                    break response;
                }
                tokio::select! {
                    _ = session.cancel.cancelled() => {
                        self.sessions.cancel_approvals(Some(task_id), "Task cancelled");
                        break ElicitResult::new(ElicitationAction::Cancel);
                    },
                    changed = receiver.changed() => {
                        if changed.is_err() { bail!("MCP elicitation response channel closed"); }
                    },
                }
            };
            record_approval(call, &approval);
            if session.cancel.is_cancelled() {
                bail!("Tool execution cancelled");
            }
            if !matches!(response.action, ElicitationAction::Accept) {
                // Deny in the host UI aborts the tool, so an external server
                // never receives another request after the user's rejection.
                return Ok(None);
            }
            call["status"] = json!("approved");
            emit(session, "approved", call);
            responses.insert(input_id.clone(), serde_json::to_value(response)?);
        }
        Ok(Some(responses))
    }

    pub fn list_approvals(&self, task_id: &str) -> Value {
        json!(
            self.sessions
                .approvals
                .lock()
                .unwrap()
                .values()
                .filter_map(|approval| {
                    let value = approval.value.lock().unwrap();
                    (task_id.is_empty() || value["taskId"] == task_id).then(|| value.clone())
                })
                .collect::<Vec<_>>()
        )
    }

    pub fn resolve_approval(
        &self,
        id: &str,
        approved: bool,
        note: &str,
        content: Option<Value>,
    ) -> Result<Value> {
        let approval = self
            .sessions
            .approvals
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .context("MCP elicitation not found")?;
        let mut value = approval.value.lock().unwrap();
        if value["status"] != "pending" {
            return Ok(value.clone());
        }
        let response = if approved {
            let content = content
                .or_else(|| {
                    (value["serverId"] == "builtin"
                        && value["requestedSchema"]["properties"]["approved"]["type"] == "boolean")
                        .then(|| json!({"approved":true}))
                })
                .context("MCP form content is required")?;
            let validator = jsonschema::validator_for(&value["requestedSchema"])
                .context("Invalid MCP elicitation schema")?;
            validator.validate(&content).map_err(|error| {
                anyhow!("Invalid MCP form input at {}: {error}", error.instance_path)
            })?;
            if content["approved"] == false && value["serverId"] == "builtin" {
                ElicitResult::new(ElicitationAction::Decline)
            } else {
                ElicitResult::new(ElicitationAction::Accept).with_content(content)
            }
        } else {
            ElicitResult::new(ElicitationAction::Decline)
        };
        value["status"] = json!(if matches!(response.action, ElicitationAction::Accept) {
            "approved"
        } else {
            "denied"
        });
        value["resolvedAt"] = json!(now_ms());
        value["note"] = json!(note);
        value["response"] = serde_json::to_value(&response)?;
        approval.decision.send_replace(Some(response));
        Ok(value.clone())
    }
}

fn record_approval(call: &mut Value, approval: &Approval) {
    let value = approval.value.lock().unwrap().clone();
    call["approval"] = value.clone();
    let records = call
        .as_object_mut()
        .unwrap()
        .entry("elicitations")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .unwrap();
    if let Some(record) = records
        .iter_mut()
        .find(|record| record["id"] == value["id"])
    {
        *record = value;
    } else {
        records.push(value);
    }
}

impl Sessions {
    pub(super) fn cancel_approvals(&self, task_id: Option<&str>, note: &str) {
        for approval in self.approvals.lock().unwrap().values() {
            let mut value = approval.value.lock().unwrap();
            if task_id.is_none_or(|id| value["taskId"] == id) && value["status"] == "pending" {
                value["status"] = json!("cancelled");
                value["resolvedAt"] = json!(now_ms());
                value["note"] = json!(note);
                approval
                    .decision
                    .send_replace(Some(ElicitResult::new(ElicitationAction::Cancel)));
            }
        }
    }
}
