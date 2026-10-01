mod api;
mod elicitation;
mod execution;
mod selection;

use super::{AvailableTool, McpHub};
use anyhow::{Context, Result, bail};
pub(super) use api::routes;
use rmcp::model::ElicitResult;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Sessions {
    active: Mutex<BTreeMap<String, Arc<Session>>>,
    approvals: Mutex<BTreeMap<String, Arc<Approval>>>,
}

struct Session {
    context: String,
    selected: BTreeMap<String, AvailableTool>,
    cancel: CancellationToken,
    events: broadcast::Sender<Value>,
}

struct Approval {
    value: Mutex<Value>,
    decision: watch::Sender<Option<ElicitResult>>,
}

pub struct ExecutionResult {
    pub success: bool,
    pub model_output: String,
    pub tool_call: Value,
}

pub(crate) fn validate_scope(scope: &Value) -> Result<()> {
    selection::validate_scope(scope)
}

impl McpHub {
    pub async fn begin_task_session(
        &self,
        task_id: &str,
        chat_id: &str,
        scope: Value,
        revision_mode: bool,
    ) -> Result<()> {
        if self.shutdown.is_cancelled() {
            bail!("Application is shutting down");
        }
        selection::validate_scope(&scope)?;
        for server in scope["servers"].as_array().into_iter().flatten() {
            let server = server.as_str().unwrap();
            self.client(server)
                .await
                .with_context(|| format!("Selected MCP server is unavailable: {server}"))?;
        }
        let selected = selection::select(self.available_tools().await?, &scope, revision_mode)?;
        let mut active = self.sessions.active.lock().unwrap();
        if self.shutdown.is_cancelled() {
            bail!("Application is shutting down");
        }
        if active.contains_key(task_id) {
            bail!("MCP task session already exists");
        }
        let cancel = self.shutdown.child_token();
        let context = self.builtin.open_context(chat_id, cancel.clone());
        let (events, _) = broadcast::channel(256);
        active.insert(
            task_id.to_owned(),
            Arc::new(Session {
                context,
                selected,
                cancel,
                events,
            }),
        );
        Ok(())
    }

    pub fn end_task_session(&self, task_id: &str) {
        let session = self.sessions.active.lock().unwrap().remove(task_id);
        if let Some(session) = session {
            session.cancel.cancel();
            self.builtin.close_context(&session.context);
        }
        self.sessions.cancel_approvals(Some(task_id), "Task ended");
    }

    pub fn cancel_task(&self, task_id: &str) {
        if let Some(session) = self.sessions.active.lock().unwrap().get(task_id) {
            session.cancel.cancel();
        }
        self.sessions
            .cancel_approvals(Some(task_id), "Task cancelled");
    }

    fn session(&self, task_id: &str) -> Result<Arc<Session>> {
        self.sessions
            .active
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .context("Unknown MCP task session")
    }

    pub fn functions(&self, task_id: &str) -> Value {
        self.session(task_id).map_or_else(
            |_| json!([]),
            |session| {
                json!(
                    session
                        .selected
                        .iter()
                        .map(|(name, available)| {
                            json!({"type":"function","function":{
                                "name":name,
                                "description":available.tool.description.as_deref().unwrap_or(""),
                                "parameters":available.tool.input_schema,
                            }})
                        })
                        .collect::<Vec<_>>()
                )
            },
        )
    }

    pub fn subscribe(&self, task_id: &str) -> Result<broadcast::Receiver<Value>> {
        Ok(self.session(task_id)?.events.subscribe())
    }
}

impl Sessions {
    pub(super) fn cancel_all(&self, reason: &str) {
        for session in self.active.lock().unwrap().values() {
            session.cancel.cancel();
        }
        self.cancel_approvals(None, reason);
    }
}

fn emit(session: &Session, event: &str, call: &Value) {
    let _ = session
        .events
        .send(json!({"type":"tool_event","event":event,"tool_call":call}));
}

#[cfg(test)]
mod tests;
