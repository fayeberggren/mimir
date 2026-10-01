mod client;
mod inbound;
mod protocol;

pub use inbound::routes;
pub use protocol::PROTOCOL_VERSION;

use crate::Paths;
use anyhow::{Context, Result, bail};
use client::Client;
use protocol::{qualified_name, safe_name};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

pub struct McpRegistry {
    path: PathBuf,
    clients: RwLock<BTreeMap<String, Arc<Client>>>,
    lifecycle: Mutex<()>,
    shutdown: CancellationToken,
}
impl McpRegistry {
    pub fn new(paths: &Paths, shutdown: CancellationToken) -> Result<Self> {
        Ok(Self {
            path: paths.mcp_config_path.clone(),
            clients: RwLock::new(BTreeMap::new()),
            lifecycle: Mutex::new(()),
            shutdown,
        })
    }
    pub async fn initialize(&self) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        if self.shutdown.is_cancelled() {
            bail!("Application is closing");
        }
        let root: Value = serde_json::from_slice(&tokio::fs::read(&self.path).await?)?;
        let servers = root["mcpServers"]
            .as_object()
            .context("mcpServers must be an object")?;
        let old = self.clients.read().await.clone();
        let mut next = BTreeMap::new();
        for (name, config) in servers {
            if config["disabled"] == true {
                continue;
            }
            if let Some(client) = old
                .get(name)
                .filter(|c| c.config == *config && !c.closed.load(Ordering::Relaxed))
            {
                next.insert(name.clone(), client.clone());
                continue;
            }
            match Client::new(name.clone(), config.clone(), self.shutdown.child_token()).await {
                Ok(client) => {
                    next.insert(name.clone(), Arc::new(client));
                }
                Err(error) => tracing::warn!(server=%name,%error,"MCP server unavailable"),
            }
        }
        if self.shutdown.is_cancelled() {
            for client in next.values() {
                client.shutdown.cancel();
                client.stop().await;
            }
            bail!("Application is closing");
        }
        *self.clients.write().await = next.clone();
        for (name, client) in old {
            if !next.get(&name).is_some_and(|new| Arc::ptr_eq(new, &client)) {
                client.shutdown.cancel();
                client.stop().await;
            }
        }
        Ok(())
    }
    pub async fn list_tools(&self) -> Value {
        if self
            .clients
            .read()
            .await
            .values()
            .any(|client| client.closed.load(Ordering::Relaxed))
        {
            let _ = self.initialize().await;
        }
        let clients = self.clients.read().await.clone();
        let mut tools = Vec::new();
        let mut names = HashSet::new();
        for client in clients.values() {
            for tool in client.tools.read().await.iter() {
                let name = qualified_name(&client.name, tool["name"].as_str().unwrap_or_default());
                if !names.insert(name.clone()) {
                    continue;
                }
                tools.push(json!({"type":"function","function":{"name":name,"description":format!("[{}] {}",client.name,tool["description"].as_str().unwrap_or_default()),"parameters":tool["inputSchema"]}}));
            }
        }
        json!(tools)
    }
    pub async fn list_bridged_tools(&self) -> Value {
        let clients = self.clients.read().await.clone();
        let mut tools = Vec::new();
        for client in clients.values() {
            let pack = format!("mcp_{}", safe_name(&client.name));
            for tool in client.tools.read().await.iter() {
                let name = tool["name"].as_str().unwrap_or_default();
                tools.push(json!({"serverName":client.name,"toolName":name,"toolId":safe_name(name),"canonicalId":format!("{pack}/{}",safe_name(name)),"packId":pack,"packTitle":client.name,"packDescription":format!("MCP tools from {}",client.name),"title":name,"description":tool["description"],"inputSchema":tool["inputSchema"]}));
            }
        }
        json!(tools)
    }
    pub async fn call_tool(&self, name: &str, args: Value) -> Result<Value> {
        if self
            .clients
            .read()
            .await
            .values()
            .any(|client| client.closed.load(Ordering::Relaxed))
        {
            self.initialize().await?;
        }
        let clients = self.clients.read().await.clone();
        let mut matches = Vec::new();
        for client in clients.values() {
            for tool in client.tools.read().await.iter() {
                let original = tool["name"].as_str().unwrap_or_default();
                if qualified_name(&client.name, original) == name {
                    matches.push((client.clone(), original.to_string()));
                }
            }
        }
        if matches.len() != 1 {
            bail!("MCP tool name is missing or ambiguous: {name}");
        }
        let (client, original) = matches.pop().unwrap();
        client.call(&original, args).await
    }
    pub async fn call_bridged_tool(&self, server: &str, name: &str, args: Value) -> Result<Value> {
        if self
            .clients
            .read()
            .await
            .get(server)
            .is_some_and(|client| client.closed.load(Ordering::Relaxed))
        {
            self.initialize().await?;
        }
        let client = self
            .clients
            .read()
            .await
            .get(server)
            .cloned()
            .context("MCP server unavailable")?;
        client.call(name, args).await
    }
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let _lifecycle = self.lifecycle.lock().await;
        let clients = std::mem::take(&mut *self.clients.write().await);
        for client in clients.values() {
            client.stop().await;
        }
    }
}
