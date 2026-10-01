mod approval;
mod calculator;
mod dispatch;
mod document;
mod draft;
mod ecosystem;
mod file_edit;
mod file_reader;
mod filesystem;
mod internet;
mod sandbox;
pub mod schema;
mod search;
mod server;
mod validation;
mod weather;
mod workspace;

use crate::{Paths, config::Config};
use anyhow::{Result, bail};
use rmcp::model::Tool;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;

pub use crate::mcp::protocol::CONTEXT_META_KEY as CONTEXT_META;
pub const APPROVAL_META: &str = "org.codeberg.faevon.mimir/approval";
pub const KIND_META: &str = "org.codeberg.faevon.mimir/kind";

struct Context {
    chat_id: String,
    cwd: Mutex<PathBuf>,
    draft: Mutex<draft::Draft>,
    cancel: CancellationToken,
}

pub struct BuiltinTools {
    paths: Paths,
    config: Arc<Config>,
    shutdown: CancellationToken,
    definitions: Vec<Tool>,
    contexts: Mutex<BTreeMap<String, Arc<Context>>>,
    default_context: Arc<Context>,
    chat_cwds: Mutex<BTreeMap<String, PathBuf>>,
    pending: Mutex<BTreeMap<String, approval::Pending>>,
    workspace: workspace::Workspace,
    files: file_edit::FileTools,
    search: Arc<search::SearchEngine>,
    lifecycle: tokio::sync::Mutex<bool>,
}

impl BuiltinTools {
    pub fn new(paths: &Paths, config: Arc<Config>, shutdown: CancellationToken) -> Result<Self> {
        let configured = PathBuf::from(config.get_string("aiToolsDefaultWorkingDirectory"));
        let cwd = if configured.is_dir() {
            configured
        } else {
            std::env::current_dir()?
        };
        let default_context = Arc::new(Context {
            chat_id: "mcp".into(),
            cwd: Mutex::new(cwd),
            draft: Mutex::new(draft::Draft::default()),
            cancel: shutdown.child_token(),
        });
        let definitions = schema::tools()?;
        for tool in &definitions {
            jsonschema::validator_for(&serde_json::Value::Object((*tool.input_schema).clone()))?;
        }
        Ok(Self {
            paths: paths.clone(),
            config,
            search: Arc::new(search::SearchEngine::new(paths, shutdown.clone())?),
            shutdown,
            definitions,
            contexts: Mutex::new(BTreeMap::new()),
            default_context,
            chat_cwds: Mutex::new(BTreeMap::new()),
            pending: Mutex::new(BTreeMap::new()),
            workspace: workspace::Workspace::new(),
            files: file_edit::FileTools::new(),
            lifecycle: tokio::sync::Mutex::new(false),
        })
    }

    pub async fn initialize(&self) -> Result<()> {
        let mut initialized = self.lifecycle.lock().await;
        if self.shutdown.is_cancelled() {
            bail!("Built-in MCP server is closing");
        }
        if !*initialized {
            self.search.initialize().await?;
            *initialized = true;
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        for context in self.contexts.lock().unwrap().values() {
            context.cancel.cancel();
        }
        self.pending.lock().unwrap().clear();
        let mut initialized = self.lifecycle.lock().await;
        self.search.shutdown().await;
        *initialized = false;
    }

    pub fn open_context(&self, chat_id: &str, cancel: CancellationToken) -> String {
        let key = uuid::Uuid::new_v4().to_string();
        let configured = PathBuf::from(self.config.get_string("aiToolsDefaultWorkingDirectory"));
        let cwd = self
            .chat_cwds
            .lock()
            .unwrap()
            .get(chat_id)
            .filter(|path| path.is_dir())
            .cloned()
            .unwrap_or_else(|| {
                if configured.is_dir() {
                    configured
                } else {
                    self.default_context.cwd.lock().unwrap().clone()
                }
            });
        let context = Arc::new(Context {
            chat_id: chat_id.into(),
            cwd: Mutex::new(cwd),
            draft: Mutex::new(draft::Draft::default()),
            cancel: cancel.child_token(),
        });
        self.contexts.lock().unwrap().insert(key.clone(), context);
        key
    }

    pub fn close_context(&self, key: &str) {
        if let Some(context) = self.contexts.lock().unwrap().remove(key) {
            context.cancel.cancel();
            if !context.chat_id.is_empty() {
                self.chat_cwds
                    .lock()
                    .unwrap()
                    .insert(context.chat_id.clone(), context.cwd.lock().unwrap().clone());
            }
        }
        self.pending
            .lock()
            .unwrap()
            .retain(|_, pending| pending.context_key.as_deref() != Some(key));
    }

    fn context(&self, key: Option<&str>) -> Result<Arc<Context>> {
        let context = if let Some(key) = key {
            self.contexts
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown or closed MCP context"))?
        } else {
            self.default_context.clone()
        };
        if context.cancel.is_cancelled() || self.shutdown.is_cancelled() {
            bail!("Tool context is cancelled");
        }
        Ok(context)
    }

    pub fn default_names(&self) -> &'static [&'static str] {
        schema::DEFAULT_TOOL_NAMES
    }
    pub fn draft_names(&self) -> &'static [&'static str] {
        schema::DRAFT_TOOL_NAMES
    }
    pub fn definitions(&self) -> &[Tool] {
        &self.definitions
    }
}
