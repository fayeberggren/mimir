use super::{
    chat::{build_messages, str_field, validate_request},
    output::parse_output,
    phases::{run_research, run_revision},
    stream::generate,
};
use crate::{AppState, http::ApiError};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskStatus {
    Pending,
    Running,
    WaitingApproval,
    Completed,
    Cancelled,
    Failed,
}

impl TaskStatus {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

pub(super) struct TaskState {
    pub(super) status: TaskStatus,
    pub(super) chunks: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) result: Option<Value>,
    pub(super) finalized: bool,
    pub(super) updated: Instant,
}

pub(super) struct Task {
    pub(super) id: String,
    pub(super) request: Value,
    pub(super) created: Instant,
    pub(super) cancel: CancellationToken,
    pub(super) notify: Notify,
    pub(super) state: Mutex<TaskState>,
    persist_chat: bool,
}

impl Task {
    pub(super) fn emit(&self, event: Value) {
        let mut state = self.state.lock().unwrap();
        let terminal_event = matches!(
            str_field(&event["tool_call"], "status"),
            "completed" | "failed" | "denied" | "cancelled"
        ) || (event["type"] == "revision_model_output"
            && matches!(
                str_field(&event, "status"),
                "completed" | "failed" | "cancelled"
            ));
        if self.cancel.is_cancelled() && !terminal_event {
            return;
        }
        if !state.status.terminal()
            && str_field(&event["tool_call"], "status") == "waiting_approval"
        {
            state.status = TaskStatus::WaitingApproval;
        } else if event.get("tool_call").is_some() && !state.status.terminal() {
            state.status = TaskStatus::Running;
        }
        state.chunks.push(format!("data: {event}\n\n"));
        state.updated = Instant::now();
        drop(state);
        self.notify.notify_waiters();
    }

    pub(super) fn snapshot(&self) -> Value {
        let state = self.state.lock().unwrap();
        let mut value = json!({
            "id": self.id, "status": state.status.name(),
            "finalized": state.finalized, "chunkCount": state.chunks.len(),
        });
        if let Some(kind) = self.request.get("job_type") {
            value["type"] = kind.clone();
        }
        if let Some(research) = self.request.get("research") {
            value["research"] = research.clone();
        }
        if let Some(error) = &state.error {
            value["error"] = json!(error);
        }
        if state.finalized
            && let Some(result) = &state.result
        {
            value["result"] = result.clone();
        }
        value
    }

    pub(super) fn cancel(&self) {
        self.cancel.cancel();
        let mut state = self.state.lock().unwrap();
        if !state.status.terminal() {
            state.status = TaskStatus::Cancelled;
            state.updated = Instant::now();
        }
        drop(state);
        self.notify.notify_waiters();
    }
}

struct TaskRegistry {
    tasks: HashMap<String, Arc<Task>>,
    pre_cancelled: HashMap<String, Instant>,
    workers: Vec<JoinHandle<()>>,
}

pub struct TaskManager {
    shutdown: CancellationToken,
    registry: Mutex<TaskRegistry>,
}

impl TaskManager {
    pub fn new(shutdown: CancellationToken) -> Self {
        Self {
            shutdown,
            registry: Mutex::new(TaskRegistry {
                tasks: HashMap::new(),
                pre_cancelled: HashMap::new(),
                workers: vec![],
            }),
        }
    }

    fn create(&self, request: Value, persist_chat: bool) -> Result<Arc<Task>> {
        let mut registry = self.registry.lock().unwrap();
        if self.shutdown.is_cancelled() {
            bail!("Application shutdown in progress");
        }
        let retention = Duration::from_secs(300);
        registry.tasks.retain(|_, task| {
            let state = task.state.lock().unwrap();
            !state.finalized || state.updated.elapsed() < retention
        });
        registry
            .pre_cancelled
            .retain(|_, at| at.elapsed() < retention);
        registry.workers.retain(|worker| !worker.is_finished());
        let mut id = str_field(&request, "task_id").to_owned();
        if id.is_empty() || registry.tasks.contains_key(&id) {
            id = format!("task_{}", uuid::Uuid::new_v4());
        }
        let cancelled = registry.pre_cancelled.remove(&id).is_some();
        let cancel = self.shutdown.child_token();
        if cancelled {
            cancel.cancel();
        }
        let created = Instant::now();
        let task = Arc::new(Task {
            id: id.clone(),
            request,
            created,
            cancel,
            notify: Notify::new(),
            state: Mutex::new(TaskState {
                status: if cancelled {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Pending
                },
                chunks: vec![],
                error: None,
                result: None,
                finalized: cancelled,
                updated: created,
            }),
            persist_chat,
        });
        registry.tasks.insert(id, task.clone());
        Ok(task)
    }

    pub(super) fn find(&self, id: &str) -> Option<Arc<Task>> {
        self.registry.lock().unwrap().tasks.get(id).cloned()
    }

    pub(super) fn snapshots(&self) -> Vec<Value> {
        self.registry
            .lock()
            .unwrap()
            .tasks
            .values()
            .map(|task| task.snapshot())
            .collect()
    }

    pub(super) fn find_chat(&self, chat_id: &str) -> Option<Arc<Task>> {
        self.registry
            .lock()
            .unwrap()
            .tasks
            .values()
            .filter(|task| task.persist_chat && str_field(&task.request, "chat_id") == chat_id)
            .max_by_key(|task| task.created)
            .cloned()
    }

    pub fn cancel_task(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let mut registry = self.registry.lock().unwrap();
        if let Some(task) = registry.tasks.get(id) {
            task.cancel();
        } else {
            registry.pre_cancelled.insert(id.to_owned(), Instant::now());
        }
    }

    pub fn active_count(&self) -> usize {
        self.registry
            .lock()
            .unwrap()
            .tasks
            .values()
            .filter(|task| !task.state.lock().unwrap().finalized)
            .count()
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let workers = {
            let mut registry = self.registry.lock().unwrap();
            for task in registry.tasks.values() {
                task.cancel();
            }
            std::mem::take(&mut registry.workers)
        };
        for worker in workers {
            if let Err(error) = worker.await {
                tracing::error!(%error, "Generation worker failed during shutdown");
            }
        }
    }
}

pub(super) fn start_task(
    state: Arc<AppState>,
    body: Value,
    persist_chat: bool,
) -> Result<Arc<Task>, ApiError> {
    validate_request(&body)?;
    let task = state.tasks.create(body, persist_chat)?;
    if task.cancel.is_cancelled() {
        return Ok(task);
    }
    task.state.lock().unwrap().status = TaskStatus::Running;
    // Register the worker while holding the same lock used by shutdown. This
    // prevents a task from escaping the shutdown join when submit races close.
    let mut registry = state.tasks.registry.lock().unwrap();
    if state.shutdown.is_cancelled() {
        task.cancel();
        task.state.lock().unwrap().finalized = true;
        return Ok(task);
    }
    let worker_state = state.clone();
    let worker_task = task.clone();
    registry.workers.push(tokio::spawn(async move {
        run_task(worker_state, worker_task).await;
    }));
    drop(registry);
    Ok(task)
}

async fn run_task(state: Arc<AppState>, task: Arc<Task>) {
    let result = run_generation(&state, &task).await;
    state.mcp.end_task_session(&task.id);
    finalize_task(&state, &task, result).await;
}

async fn run_generation(state: &AppState, task: &Task) -> Result<()> {
    tokio::select! {
        _ = task.cancel.cancelled() => bail!("Generation cancelled"),
        result = state.mcp.begin_task_session(
            &task.id, str_field(&task.request, "chat_id"),
            task.request.get("tool_scope").cloned().unwrap_or_else(|| json!({})),
            task.request["revision_mode"] == true,
        ) => result?,
    }
    if task.cancel.is_cancelled() {
        bail!("Generation cancelled");
    }
    if task.request["job_type"] == "research" {
        run_research(state, task).await
    } else if task.request["revision_mode"] == true {
        run_revision(state, task).await
    } else {
        generate(
            state,
            task,
            build_messages(&task.request),
            task.request["max_tokens"].as_i64().unwrap_or(8192),
            None,
        )
        .await
        .map(|_| ())
    }
}

async fn finalize_task(state: &AppState, task: &Task, result: Result<()>) {
    let mut output = {
        let mut data = task.state.lock().unwrap();
        if let Err(error) = result
            && !task.cancel.is_cancelled()
        {
            let message = error.to_string();
            data.chunks
                .push(format!("data: {}\n\n", json!({"error": message})));
            data.error = Some(message);
            data.status = TaskStatus::Failed;
        }
        parse_output(&data.chunks)
    };
    let chat_id = str_field(&task.request, "chat_id");
    if task.persist_chat && !chat_id.is_empty() && has_output(&output) {
        let mut message = output.clone();
        message["tokenLogprobs"] = message["logprobs"].clone();
        if let Some(research) = task
            .request
            .get("research")
            .filter(|value| value.is_object())
        {
            let status = if task.cancel.is_cancelled() {
                "cancelled"
            } else if task.state.lock().unwrap().error.is_some() {
                "failed"
            } else {
                "completed"
            };
            let research = research_part(research, status);
            let mut parts = vec![research];
            if let Some(existing) = message["parts"]
                .as_array()
                .filter(|parts| !parts.is_empty())
            {
                parts.extend(existing.iter().cloned());
            } else if !str_field(&message, "content").is_empty() {
                parts.push(json!({"type": "text", "content": message["content"]}));
            }
            message["parts"] = json!(parts);
        }
        let chats = state.chats.clone();
        let chat_id = chat_id.to_owned();
        let parent = str_field(&task.request, "parent_user_node_id").to_owned();
        match tokio::task::spawn_blocking(move || {
            chats.append_assistant_message(&chat_id, &parent, &message)
        })
        .await
        {
            Ok(Ok(_)) => {}
            error => {
                let message = format!("Could not persist generation result: {error:?}");
                let mut data = task.state.lock().unwrap();
                data.chunks
                    .push(format!("data: {}\n\n", json!({"error": message})));
                data.error = Some(message);
                data.status = TaskStatus::Failed;
            }
        }
    }
    if !has_output(&output) {
        output = Value::Null;
    }
    let mut data = task.state.lock().unwrap();
    data.result = (!output.is_null()).then_some(output);
    if task.cancel.is_cancelled() {
        data.status = TaskStatus::Cancelled;
    } else if !data.status.terminal() {
        data.status = TaskStatus::Completed;
    }
    // Publish DONE only after persistence and final status are visible.
    data.chunks.push("data: [DONE]\n\n".to_owned());
    data.finalized = true;
    data.updated = Instant::now();
    drop(data);
    task.notify.notify_waiters();
}

fn has_output(output: &Value) -> bool {
    !str_field(output, "content").is_empty()
        || !str_field(output, "reasoning").is_empty()
        || output["toolCalls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty())
        || output["revisionTrace"]
            .as_object()
            .is_some_and(|trace| !trace.is_empty())
}

fn research_part(research: &Value, status: &str) -> Value {
    let mut part = research.clone();
    part["type"] = json!("research");
    part["status"] = json!(status);
    for (alias, canonical) in [
        ("header", "title"),
        ("steps", "tasks"),
        ("source_classes", "sourceClasses"),
    ] {
        if part.get(canonical).is_none()
            && let Some(value) = part.get(alias).cloned()
        {
            part[canonical] = value;
        }
        part.as_object_mut().unwrap().remove(alias);
    }
    part
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_retains_terminal_tool_and_phase_events_without_reopening_task() {
        let manager = TaskManager::new(CancellationToken::new());
        let task = manager.create(json!({}), true).unwrap();
        task.emit(json!({"type":"tool_event","tool_call":{"id":"call","status":"waiting_approval","approval":{"id":"approval","status":"pending"}}}));
        task.cancel();
        task.emit(
            json!({"type":"tool_event","tool_call":{"id":"call","status":"waiting_approval"}}),
        );
        task.emit(json!({"type":"tool_event","tool_call":{"id":"call","status":"cancelled","approval":{"id":"approval","status":"cancelled"}}}));
        task.emit(
            json!({"type":"revision_model_output","phase_id":"evidence","status":"cancelled"}),
        );
        task.emit(json!({"choices":[{"delta":{"content":"late text"}}]}));
        assert_eq!(task.snapshot()["status"], "cancelled");
        let state = task.state.lock().unwrap();
        assert_eq!(state.chunks.len(), 3);
        let output = parse_output(&state.chunks);
        assert_eq!(output["toolCalls"][0]["status"], "cancelled");
        assert_eq!(output["toolCalls"][0]["approval"]["status"], "cancelled");
        assert_eq!(
            output["revisionTrace"]["modelOutputs"][0]["status"],
            "cancelled"
        );
        assert_eq!(output["content"], "");
    }

    #[test]
    fn legacy_stream_identity_and_research_aliases_are_preserved() {
        let manager = TaskManager::new(CancellationToken::new());
        let task = manager
            .create(json!({"chat_id":"legacy-chat"}), false)
            .unwrap();
        assert_eq!(task.request["chat_id"], "legacy-chat");
        assert!(!task.persist_chat);
        assert!(manager.find_chat("legacy-chat").is_none());
        let part = research_part(
            &json!({"header":"Research title","steps":[{"label":"Verify"}],"source_classes":["web"]}),
            "completed",
        );
        assert_eq!(part["title"], "Research title");
        assert_eq!(part["tasks"][0]["label"], "Verify");
        assert_eq!(part["sourceClasses"], json!(["web"]));
        assert_eq!(part["status"], "completed");
        assert!(part.get("steps").is_none());
    }

    #[test]
    fn cancellation_before_submit_and_shutdown_are_preserved() {
        let shutdown = CancellationToken::new();
        let manager = TaskManager::new(shutdown.clone());
        manager.cancel_task("cancelled");
        let task = manager
            .create(json!({"task_id": "cancelled"}), true)
            .unwrap();
        assert!(task.cancel.is_cancelled());
        assert_eq!(task.snapshot()["finalized"], true);
        shutdown.cancel();
        assert!(manager.create(json!({}), true).is_err());
    }

    #[tokio::test]
    async fn shutdown_joins_a_worker_once_and_can_be_repeated() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let shutdown = CancellationToken::new();
        let manager = TaskManager::new(shutdown.clone());
        let completed = Arc::new(AtomicUsize::new(0));
        let worker_completed = completed.clone();
        manager
            .registry
            .lock()
            .unwrap()
            .workers
            .push(tokio::spawn(async move {
                shutdown.cancelled().await;
                worker_completed.fetch_add(1, Ordering::SeqCst);
            }));
        manager.shutdown().await;
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert!(manager.create(json!({}), true).is_err());
        assert!(manager.registry.lock().unwrap().workers.is_empty());
        manager.shutdown().await;
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }
}
