mod api;
mod approval;
mod calculator;
mod catalog;
mod document;
mod draft;
mod execution;
pub mod external;
mod file_edit;
mod file_reader;
mod filesystem;
mod sandbox;
mod search;
mod validation;
mod workspace;

use crate::{Paths, config::Config, mcp::McpRegistry};
use anyhow::{Context, Result, bail};
pub use api::routes;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Definition {
    canonical: String,
    pack: String,
    id: String,
    name: String,
    title: String,
    description: String,
    executor: String,
    source: String,
    schema: Value,
    selection: Value,
    policy: Value,
    config: Value,
    always: bool,
    catalog: bool,
}
#[derive(Clone)]
struct Pack {
    manifest: Value,
    tools: BTreeSet<String>,
}
#[derive(Default, Clone)]
struct Registry {
    tools: BTreeMap<String, Definition>,
    packs: BTreeMap<String, Pack>,
    tooling: Value,
}
struct Session {
    chat_id: String,
    cwd: Mutex<PathBuf>,
    enabled: BTreeSet<String>,
    loaded: Mutex<BTreeSet<String>>,
    draft: Mutex<draft::Draft>,
    cancel: CancellationToken,
    events: broadcast::Sender<Value>,
    legacy_tools: Vec<Value>,
}
struct Approval {
    value: Mutex<Value>,
    decision: watch::Sender<Option<bool>>,
}
pub struct ExecutionResult {
    pub success: bool,
    pub model_output: String,
    pub tool_call: Value,
}
pub struct ToolSystem {
    paths: Paths,
    config: Arc<Config>,
    mcp: Arc<McpRegistry>,
    shutdown: CancellationToken,
    registry: Mutex<Registry>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    approvals: Mutex<BTreeMap<String, Arc<Approval>>>,
    chat_cwds: Mutex<BTreeMap<String, PathBuf>>,
    workspace: workspace::Workspace,
    files: file_edit::FileTools,
    search: Arc<search::SearchEngine>,
}

impl ToolSystem {
    pub fn new(
        paths: &Paths,
        config: Arc<Config>,
        mcp: Arc<McpRegistry>,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        Ok(Self {
            paths: paths.clone(),
            config,
            mcp,
            search: Arc::new(search::SearchEngine::new(paths, shutdown.clone())?),
            shutdown,
            registry: Mutex::new(Registry::default()),
            sessions: Mutex::new(BTreeMap::new()),
            approvals: Mutex::new(BTreeMap::new()),
            chat_cwds: Mutex::new(BTreeMap::new()),
            workspace: workspace::Workspace::new(),
            files: file_edit::FileTools::new(),
        })
    }
    pub async fn initialize(&self) -> Result<()> {
        self.search.initialize().await?;
        self.reload().await
    }
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let sessions = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for session in sessions {
            session.cancel.cancel();
        }
        self.cancel_pending_approvals(None, "Application shutting down");
        self.search.shutdown().await;
    }
    pub fn begin_task_session(
        &self,
        task_id: &str,
        chat_id: &str,
        scope: Value,
        legacy: Value,
        revision_mode: bool,
    ) -> Result<()> {
        if self.shutdown.is_cancelled() {
            bail!("Application is shutting down");
        }
        let registry = self.registry.lock().unwrap();
        let explicit = scope["enabledPackIds"].is_array();
        let defaults = scope["useDefaultPacks"].as_bool().unwrap_or(!explicit);
        let mut enabled = if defaults {
            registry
                .packs
                .iter()
                .filter(|(_, p)| {
                    p.manifest["defaultEnabled"] == true && p.manifest["sourceType"] != "mcp"
                })
                .map(|(id, _)| id.clone())
                .collect::<BTreeSet<_>>()
        } else {
            scope["enabledPackIds"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|id| registry.packs.contains_key(*id))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        if !enabled.is_empty() {
            enabled.insert("system-control".into());
        }
        if revision_mode {
            enabled.insert("draft_editor".into());
        }
        let configured = PathBuf::from(self.config.get_string("aiToolsDefaultWorkingDirectory"));
        let fallback = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or(std::env::current_dir()?);
        let cwd = self
            .chat_cwds
            .lock()
            .unwrap()
            .get(chat_id)
            .filter(|p| p.is_dir())
            .cloned()
            .unwrap_or_else(|| {
                if configured.is_dir() {
                    configured
                } else {
                    fallback
                }
            });
        let (events, _) = broadcast::channel(256);
        let session = Arc::new(Session {
            chat_id: chat_id.into(),
            cwd: Mutex::new(cwd),
            enabled,
            loaded: Mutex::new(BTreeSet::new()),
            draft: Mutex::new(draft::Draft::default()),
            cancel: self.shutdown.child_token(),
            events,
            legacy_tools: legacy.as_array().cloned().unwrap_or_default(),
        });
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.contains_key(task_id) {
            bail!("Tool session already exists");
        }
        sessions.insert(task_id.into(), session);
        Ok(())
    }
    pub fn end_task_session(&self, task_id: &str) {
        if let Some(session) = self.sessions.lock().unwrap().remove(task_id) {
            session.cancel.cancel();
            let cwd = session.cwd.lock().unwrap().clone();
            if !session.chat_id.is_empty() {
                self.chat_cwds
                    .lock()
                    .unwrap()
                    .insert(session.chat_id.clone(), cwd);
            }
        }
        self.cancel_pending_approvals(Some(task_id), "Task cancelled");
    }
    pub fn cancel_task(&self, task_id: &str) {
        if let Some(session) = self.sessions.lock().unwrap().get(task_id) {
            session.cancel.cancel();
        }
        self.cancel_pending_approvals(Some(task_id), "Task cancelled");
    }
    fn session(&self, task_id: &str) -> Result<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .context("Unknown tool session")
    }
    pub fn subscribe(&self, task_id: &str) -> Result<broadcast::Receiver<Value>> {
        Ok(self.session(task_id)?.events.subscribe())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, time::Duration};
    fn paths(root: &std::path::Path) -> Paths {
        Paths {
            exec_dir: root.into(),
            data_dir: root.join("data"),
            libs_dir: root.join("libs"),
            logs_dir: root.join("logs"),
            build_cache_dir: root.join("cache"),
            models_dir: root.join("models"),
            settings_path: root.join("settings.json"),
            mcp_config_path: root.join("mcp.json"),
            tooling_config_path: root.join("tooling.json"),
            system_toolpacks_dir: root.join("system-packs"),
            user_toolpacks_dir: root.join("user-packs"),
        }
    }
    async fn system(root: &std::path::Path) -> Arc<ToolSystem> {
        let paths = paths(root);
        let shutdown = CancellationToken::new();
        let config = Arc::new(Config::new(paths.settings_path.clone()).unwrap());
        config
            .update(json!({"aiToolsDefaultWorkingDirectory":root}))
            .unwrap();
        let mcp = Arc::new(McpRegistry::new(&paths, shutdown.clone()).unwrap());
        let tools = Arc::new(ToolSystem::new(&paths, config, mcp, shutdown).unwrap());
        tools.initialize().await.unwrap();
        tools
    }
    #[tokio::test]
    async fn shutdown_wakes_approval_without_invalidating_running_session() {
        let temp = tempfile::tempdir().unwrap();
        let tools = system(temp.path()).await;
        tools
            .begin_task_session(
                "task",
                "chat",
                json!({"enabledPackIds":["filesystem"]}),
                json!([]),
                false,
            )
            .unwrap();
        let mut events = tools.subscribe("task").unwrap();
        let worker_tools = tools.clone();
        let worker = tokio::spawn(async move {
            worker_tools.execute_call("task","filesystem__edit_file","call",json!({"path":"note.txt","operation":"write","expected_version":"missing","content":"hello"})).await
        });
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event["event"], "approval_required");
        tools.end_task_session("task");
        let result = tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result.tool_call["status"], "cancelled");
        assert!(!temp.path().join("note.txt").exists());
        tools.shutdown().await;
    }
    #[tokio::test]
    async fn deferred_loading_and_chat_notes_preserve_scope() {
        let temp = tempfile::tempdir().unwrap();
        let tools = system(temp.path()).await;
        tools
            .begin_task_session(
                "task",
                "chat",
                json!({"enabledPackIds":["calculator","assistant_workspace"]}),
                json!([]),
                false,
            )
            .unwrap();
        let loaded = tools
            .execute(
                "task",
                "load_tool_definitions",
                json!({"tool_ids":["calculator/calculate_batch","cli/run_command"]}),
            )
            .await
            .unwrap();
        assert_eq!(loaded["loaded"], json!(["calculator/calculate_batch"]));
        assert_eq!(loaded["rejected"][0]["reason"], "out_of_scope");
        tools
            .execute(
                "task",
                "assistant_workspace__chat_notes",
                json!({"action":"set_plan","content":"Plan"}),
            )
            .await
            .unwrap();
        tools.end_task_session("task");
        tools
            .begin_task_session(
                "second",
                "chat",
                json!({"enabledPackIds":["assistant_workspace"]}),
                json!([]),
                false,
            )
            .unwrap();
        let notes = tools
            .execute(
                "second",
                "assistant_workspace__chat_notes",
                json!({"action":"list"}),
            )
            .await
            .unwrap();
        assert_eq!(notes["notes"][0]["content"], "Plan");
        tools.end_task_session("second");
        tools
            .begin_task_session(
                "isolated",
                "other",
                json!({"enabledPackIds":["assistant_workspace"]}),
                json!([]),
                false,
            )
            .unwrap();
        let notes = tools
            .execute(
                "isolated",
                "assistant_workspace__chat_notes",
                json!({"action":"list"}),
            )
            .await
            .unwrap();
        assert_eq!(notes["count"], 0);
        tools.end_task_session("isolated");
        tools.shutdown().await;
    }
    #[tokio::test]
    async fn duplicate_task_does_not_replace_a_live_session() {
        let temp = tempfile::tempdir().unwrap();
        let tools = system(temp.path()).await;
        tools
            .begin_task_session(
                "task",
                "chat",
                json!({"enabledPackIds":["calculator"]}),
                json!([]),
                false,
            )
            .unwrap();
        assert!(
            tools
                .begin_task_session(
                    "task",
                    "other",
                    json!({"enabledPackIds":[]}),
                    json!([]),
                    false
                )
                .is_err()
        );
        assert!(
            tools
                .functions("task")
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v["function"]["name"] == "calculator__calculate")
        );
        tools.end_task_session("task");
        tools.shutdown().await;
    }
    #[tokio::test]
    async fn approved_edits_checkpoint_changes_and_reject_versions_changed_while_waiting() {
        let temp = tempfile::tempdir().unwrap();
        let tools = system(temp.path()).await;
        tools
            .begin_task_session(
                "task",
                "chat",
                json!({"enabledPackIds":["filesystem"]}),
                json!([]),
                false,
            )
            .unwrap();
        let mut events = tools.subscribe("task").unwrap();
        let worker_tools = tools.clone();
        let create = tokio::spawn(async move {
            worker_tools.execute_call("task","filesystem__edit_file","create",json!({"path":"note.txt","operation":"write","expected_version":"missing","content":"before"})).await
        });
        let approval = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        tools
            .resolve_approval(
                approval["tool_call"]["approval"]["id"].as_str().unwrap(),
                true,
                "",
            )
            .unwrap();
        let retried = tools
            .resolve_approval(
                approval["tool_call"]["approval"]["id"].as_str().unwrap(),
                false,
                "retry",
            )
            .unwrap();
        assert_eq!(retried["status"], "approved");
        let result = create.await.unwrap().unwrap();
        assert!(result.success);
        assert_eq!(result.tool_call["output"]["rollback_available"], true);
        assert_eq!(
            fs::read_to_string(temp.path().join("note.txt")).unwrap(),
            "before"
        );
        while events.try_recv().is_ok() {}
        let worker_tools = tools.clone();
        let edit = tokio::spawn(async move {
            worker_tools.execute_call("task","filesystem__edit_file","stale",json!({"path":"note.txt","operation":"write","expected_version":document::version(b"before"),"content":"after"})).await
        });
        let approval = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        fs::write(temp.path().join("note.txt"), "newer").unwrap();
        tools
            .resolve_approval(
                approval["tool_call"]["approval"]["id"].as_str().unwrap(),
                true,
                "",
            )
            .unwrap();
        let result = edit.await.unwrap().unwrap();
        assert!(!result.success);
        assert_eq!(result.tool_call["output"]["stale"], true);
        assert_eq!(
            fs::read_to_string(temp.path().join("note.txt")).unwrap(),
            "newer"
        );
        tools.end_task_session("task");
        tools.shutdown().await;
    }
}
