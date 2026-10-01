use super::execution::emit;
use super::{Approval, Session, ToolSystem};
use crate::storage::now_ms;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

impl ToolSystem {
    pub(super) fn cancel_pending_approvals(&self, task_id: Option<&str>, note: &str) {
        let approvals = self
            .approvals
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for approval in approvals {
            let mut value = approval.value.lock().unwrap();
            if task_id.is_none_or(|id| value["taskId"] == id) && value["status"] == "pending" {
                value["status"] = json!("cancelled");
                value["resolvedAt"] = json!(now_ms());
                value["note"] = json!(note);
                approval.decision.send_replace(Some(false));
            }
        }
    }
    pub(super) async fn await_approval(
        &self,
        task_id: &str,
        session: &Session,
        call: &mut Value,
        risk: &Value,
    ) -> bool {
        let id = format!("approval_{}", uuid::Uuid::new_v4());
        let (decision, mut receiver) = watch::channel(None);
        let risk_tier = risk["risk_tier"]
            .as_str()
            .unwrap_or(call["riskTier"].as_str().unwrap_or("write"))
            .to_string();
        let reason = risk["reason"].as_str().unwrap_or("");
        let approval = Arc::new(Approval {
            value: Mutex::new(json!({
                "id":id,"taskId":task_id,"toolCallId":call["id"],"toolName":call["name"],
                "canonicalToolId":call["canonicalId"],"title":call["title"],"packId":call["packId"],
                "executor":call["executor"],"riskTier":risk_tier,"reason":reason,"details":risk,
                "input":call["input"],"status":"pending","note":"","createdAt":now_ms(),"resolvedAt":0
            })),
            decision,
        });
        self.approvals
            .lock()
            .unwrap()
            .insert(id.clone(), approval.clone());
        call["riskTier"] = json!(risk_tier);
        call["approval"] = json!({"id":id,"status":"pending","reason":reason,"details":risk});
        call["status"] = json!("waiting_approval");
        emit(session, "approval_required", call);
        let approved = loop {
            let decision = *receiver.borrow_and_update();
            if let Some(approved) = decision {
                break approved;
            }
            tokio::select! {
                _=session.cancel.cancelled()=>{
                    self.cancel_pending_approvals(Some(task_id), "Task cancelled");
                    break false;
                },
                changed=receiver.changed()=>if changed.is_err(){break false;},
            }
        };
        call["approval"] = approval.value.lock().unwrap().clone();
        approved
    }
    pub fn list_approvals(&self, task_id: &str) -> Value {
        json!(
            self.approvals
                .lock()
                .unwrap()
                .values()
                .filter_map(|a| {
                    let v = a.value.lock().unwrap();
                    if task_id.is_empty() || v["taskId"] == task_id {
                        Some(v.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
        )
    }
    pub fn resolve_approval(&self, id: &str, approved: bool, note: &str) -> Result<Value> {
        let approval = self
            .approvals
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .context("Approval not found")?;
        let mut value = approval.value.lock().unwrap();
        if value["status"] != "pending" {
            return Ok(value.clone());
        }
        value["status"] = json!(if approved { "approved" } else { "denied" });
        value["resolvedAt"] = json!(now_ms());
        value["note"] = json!(note);
        approval.decision.send_replace(Some(approved));
        Ok(value.clone())
    }
}
