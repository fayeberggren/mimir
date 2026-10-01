pub mod builtin;
mod client;
mod inbound;
pub mod migration;
pub mod protocol;
pub mod session;
mod transport;

pub use client::Client;
pub use inbound::{routes, serve_stdio};
pub use protocol::PROTOCOL_VERSION;
pub(crate) use session::validate_scope as validate_tool_scope;

use crate::{Paths, config::Config, storage};
use anyhow::{Context, Result, bail};
use builtin::BuiltinTools;
use rmcp::{
    RoleServer, ServiceExt,
    model::{CallToolRequestParams, CallToolResponse, Tool},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::{
    sync::{Mutex, RwLock},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use transport::BoundedIo;

#[derive(Clone)]
pub struct AvailableTool {
    pub server: String,
    pub tool: Tool,
    pub client: Arc<Client>,
}

#[derive(Clone)]
struct ExternalServer {
    config: Value,
    client: Option<Arc<Client>>,
    error: Option<String>,
}

pub struct McpHub {
    pub builtin: Arc<BuiltinTools>,
    path: PathBuf,
    builtin_client: RwLock<Option<Arc<Client>>>,
    builtin_worker: Mutex<Option<JoinHandle<Result<()>>>>,
    external: RwLock<BTreeMap<String, ExternalServer>>,
    lifecycle: Mutex<()>,
    shutdown: CancellationToken,
    sessions: session::Sessions,
}

impl McpHub {
    pub fn new(paths: &Paths, config: Arc<Config>, shutdown: CancellationToken) -> Result<Self> {
        let root = read_config(&paths.mcp_config_path)?;
        protocol::validate_config(&root)?;
        let external = root["mcpServers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(id, config)| {
                (
                    id.clone(),
                    ExternalServer {
                        config: config.clone(),
                        client: None,
                        error: None,
                    },
                )
            })
            .collect();
        Ok(Self {
            builtin: Arc::new(BuiltinTools::new(paths, config, shutdown.child_token())?),
            path: paths.mcp_config_path.clone(),
            builtin_client: RwLock::new(None),
            builtin_worker: Mutex::new(None),
            external: RwLock::new(external),
            lifecycle: Mutex::new(()),
            shutdown,
            sessions: session::Sessions::default(),
        })
    }

    pub async fn initialize(&self) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        if self.shutdown.is_cancelled() {
            bail!("Application is closing");
        }
        let path = self.path.clone();
        let config = tokio::task::spawn_blocking(move || read_config(&path)).await??;
        protocol::validate_config(&config)?;
        self.builtin.initialize().await?;
        self.initialize_builtin().await?;
        self.reload_external(&config).await
    }

    async fn initialize_builtin(&self) -> Result<()> {
        if self
            .builtin_client
            .read()
            .await
            .as_ref()
            .is_some_and(|client| !client.is_closed())
        {
            return Ok(());
        }
        let old = self.builtin_client.write().await.take();
        if let Some(old) = old {
            old.stop().await;
        }
        let worker = self.builtin_worker.lock().await.take();
        if let Some(worker) = worker {
            let _ = worker.await;
        }
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server = self.builtin.clone();
        let cancel = self.shutdown.child_token();
        let guard = cancel.clone().drop_guard();
        let server_cancel = cancel.clone();
        let worker = tokio::spawn(async move {
            let service = server
                .serve_with_ct(
                    BoundedIo::<RoleServer, _, _>::new(server_read, server_write),
                    server_cancel,
                )
                .await?;
            service.waiting().await?;
            Ok(())
        });
        match Client::connect(BoundedIo::new(client_read, client_write), cancel.clone()).await {
            Ok(client) => {
                *self.builtin_client.write().await = Some(Arc::new(client));
                *self.builtin_worker.lock().await = Some(worker);
                guard.disarm();
                Ok(())
            }
            Err(error) => {
                cancel.cancel();
                let _ = worker.await;
                Err(error).context("Cannot connect the built-in MCP server")
            }
        }
    }

    async fn reload_external(&self, root: &Value) -> Result<()> {
        let previous = self.external.read().await.clone();
        let mut next = BTreeMap::new();
        for (id, config) in root["mcpServers"].as_object().unwrap() {
            if self.shutdown.is_cancelled() {
                bail!("Application is closing");
            }
            if config["disabled"] == true {
                next.insert(
                    id.clone(),
                    ExternalServer {
                        config: config.clone(),
                        client: None,
                        error: None,
                    },
                );
                continue;
            }
            if let Some(old) = previous.get(id).filter(|old| {
                old.config == *config
                    && old
                        .client
                        .as_ref()
                        .is_some_and(|client| !client.is_closed())
            }) {
                let client = old.client.as_ref().unwrap();
                let refreshed = match client.refresh_tools().await {
                    Ok(()) => old.clone(),
                    Err(error) => ExternalServer {
                        config: config.clone(),
                        client: None,
                        error: Some(error.to_string()),
                    },
                };
                next.insert(id.clone(), refreshed);
                continue;
            }
            let (client, error) = match Client::new(config, self.shutdown.child_token()).await {
                Ok(client) => (Some(Arc::new(client)), None),
                Err(error) => {
                    tracing::warn!(server=%id,%error,"MCP server unavailable");
                    (None, Some(error.to_string()))
                }
            };
            next.insert(
                id.clone(),
                ExternalServer {
                    config: config.clone(),
                    client,
                    error,
                },
            );
        }
        if self.shutdown.is_cancelled() {
            for server in next.values() {
                if let Some(client) = &server.client {
                    client.stop().await;
                }
            }
            bail!("Application is closing");
        }
        *self.external.write().await = next.clone();
        for (id, old) in previous {
            if let Some(client) = old.client
                && !next
                    .get(&id)
                    .and_then(|server| server.client.as_ref())
                    .is_some_and(|new| Arc::ptr_eq(new, &client))
            {
                client.stop().await;
            }
        }
        Ok(())
    }

    pub async fn available_tools(&self) -> Result<Vec<AvailableTool>> {
        if self.shutdown.is_cancelled() {
            bail!("Application is closing");
        }
        let mut tools = Vec::new();
        let builtin = self.client("builtin").await?;
        for tool in builtin.tools().await {
            tools.push(AvailableTool {
                server: "builtin".into(),
                tool,
                client: builtin.clone(),
            });
        }
        let external = self.external.read().await.clone();
        for (server, connection) in external {
            if let Some(client) = connection.client.filter(|client| !client.is_closed()) {
                for tool in client.tools().await {
                    tools.push(AvailableTool {
                        server: server.clone(),
                        tool,
                        client: client.clone(),
                    });
                }
            }
        }
        Ok(tools)
    }

    pub async fn client(&self, server: &str) -> Result<Arc<Client>> {
        let client = if server == "builtin" {
            self.builtin_client.read().await.clone()
        } else {
            self.external
                .read()
                .await
                .get(server)
                .and_then(|server| server.client.clone())
        };
        client
            .filter(|client| !client.is_closed())
            .with_context(|| format!("MCP server unavailable: {server}"))
    }

    pub async fn call_once(
        &self,
        server: &str,
        params: CallToolRequestParams,
        cancel: &CancellationToken,
    ) -> Result<CallToolResponse> {
        self.client(server).await?.call_once(params, cancel).await
    }

    pub async fn server_ids(&self) -> Vec<String> {
        let mut ids = vec!["builtin".into()];
        ids.extend(self.external.read().await.keys().cloned());
        ids
    }

    pub async fn server_info(&self) -> Value {
        let builtin = self.builtin_client.read().await.clone();
        let mut servers = vec![
            json!({"id":"builtin","title":"Mimir","transport":"internal",
            "available":builtin.as_ref().is_some_and(|client| !client.is_closed()),
            "tools":match &builtin { Some(client)=>client.tools().await,None=>Vec::new() },
            "defaultTools":self.builtin.default_names()}),
        ];
        let external = self.external.read().await.clone();
        for (id, server) in external {
            let mut value = json!({"id":id,"title":id,"transport":if server.config.get("command").is_some(){"stdio"}else{"streamable-http"},
                "available":server.client.as_ref().is_some_and(|client| !client.is_closed()),
                "disabled":server.config["disabled"]==true,
                "tools":match &server.client {Some(client)=>client.tools().await,None=>Vec::new()},"defaultTools":[]});
            if let Some(error) = server.error {
                value["error"] = json!(error);
            }
            servers.push(value);
        }
        json!({"protocolVersion":PROTOCOL_VERSION,"servers":servers})
    }

    pub async fn config(&self) -> Result<Value> {
        let path = self.path.clone();
        let root = tokio::task::spawn_blocking(move || read_config(&path)).await??;
        protocol::validate_config(&root)?;
        Ok(root)
    }

    pub async fn update_config(&self, config: Value) -> Result<Value> {
        protocol::validate_config(&config)?;
        let _lifecycle = self.lifecycle.lock().await;
        if self.shutdown.is_cancelled() {
            bail!("Application is closing");
        }
        let path = self.path.clone();
        let saved = config.clone();
        tokio::task::spawn_blocking(move || storage::write_json(&path, &saved)).await??;
        self.reload_external(&config).await?;
        Ok(config)
    }

    pub async fn shutdown(&self) {
        self.sessions.cancel_all("Application shutting down");
        self.shutdown.cancel();
        let _lifecycle = self.lifecycle.lock().await;
        let external = std::mem::take(&mut *self.external.write().await);
        for server in external.into_values() {
            if let Some(client) = server.client {
                client.stop().await;
            }
        }
        let builtin = self.builtin_client.write().await.take();
        if let Some(client) = builtin {
            client.stop().await;
        }
        let worker = self.builtin_worker.lock().await.take();
        if let Some(worker) = worker
            && let Err(error) = worker.await
        {
            tracing::warn!(%error,"Built-in MCP worker failed to stop");
        }
        self.builtin.shutdown().await;
    }
}

fn read_config(path: &std::path::Path) -> Result<Value> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"mcpServers":{}}));
        }
        Err(error) => return Err(error).with_context(|| format!("Cannot read {}", path.display())),
    };
    serde_json::from_slice(&bytes).context("Invalid MCP configuration JSON")
}
