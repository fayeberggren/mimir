use super::{
    protocol::{latest_only, validate_config},
    transport::{BoundedHttpClient, MAX_MESSAGE_BYTES, OwnedStdio},
};
use anyhow::{Context, Result, bail};
use rmcp::{
    ClientLifecycleMode, Peer, RoleClient,
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig,
        ClientRequest, ElicitationCapability, FormElicitationCapability, Implementation,
        ListToolsRequest, PaginatedRequestParams, ServerResult, Tool,
    },
    service::{PeerRequestOptions, RunningService, serve_client_with_lifecycle_and_ct},
    transport::{
        StreamableHttpClientTransport, Transport,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::{CancellationToken, DropGuard};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_TOOLS: usize = 10_000;

struct RequestCancellation {
    peer: Peer<RoleClient>,
    id: rmcp::model::RequestId,
    armed: bool,
}

impl Drop for RequestCancellation {
    fn drop(&mut self) {
        if self.armed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let peer = self.peer.clone();
            let id = self.id.clone();
            runtime.spawn(async move {
                let params = rmcp::model::CancelledNotificationParam::new(
                    Some(id),
                    Some("Mimir request dropped".into()),
                );
                let _ = tokio::time::timeout(Duration::from_secs(2), peer.notify_cancelled(params))
                    .await;
            });
        }
    }
}

pub struct Client {
    peer: Peer<RoleClient>,
    service: Mutex<Option<RunningService<RoleClient, ClientConfig>>>,
    tools: RwLock<Vec<Tool>>,
    shutdown: CancellationToken,
    _cancel_on_drop: DropGuard,
    closed: AtomicBool,
}

impl Client {
    pub async fn new(config: &Value, shutdown: CancellationToken) -> Result<Self> {
        validate_config(&json!({"mcpServers":{"external":config}}))?;
        let shutdown = shutdown.child_token();
        let guard = shutdown.clone().drop_guard();
        let result = if config.get("command").is_some() {
            Self::connect(OwnedStdio::spawn(config)?, shutdown.clone()).await
        } else {
            let mut headers = HashMap::new();
            if let Some(values) = config["headers"].as_object() {
                for (name, value) in values {
                    headers.insert(
                        reqwest::header::HeaderName::from_bytes(name.as_bytes())?,
                        reqwest::header::HeaderValue::from_str(value.as_str().unwrap())?,
                    );
                }
            }
            let transport_config =
                StreamableHttpClientTransportConfig::with_uri(config["url"].as_str().unwrap())
                    .custom_headers(headers)
                    .max_sse_event_size(MAX_MESSAGE_BYTES)
                    .reinit_on_expired_session(false);
            let http = BoundedHttpClient::new()?.with_cancellation_token(shutdown.clone());
            let transport = StreamableHttpClientTransport::with_client(http, transport_config);
            Self::connect(transport, shutdown.clone()).await
        };
        if result.is_ok() {
            // Client owns its own guard; this guard covers the transport bootstrap future.
            guard.disarm();
        }
        result
    }

    pub(super) async fn connect<T>(transport: T, shutdown: CancellationToken) -> Result<Self>
    where
        T: Transport<RoleClient> + 'static,
    {
        let shutdown = shutdown.child_token();
        let guard = shutdown.clone().drop_guard();
        let deadline = tokio::time::Instant::now() + BOOTSTRAP_TIMEOUT;
        let mut capabilities = ClientCapabilities::default();
        capabilities.elicitation =
            Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
        let handler = ClientConfig::new(
            capabilities,
            Implementation::new("Mimir", env!("CARGO_PKG_VERSION")),
        );
        let service = tokio::time::timeout_at(
            deadline,
            serve_client_with_lifecycle_and_ct(
                handler,
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: latest_only(),
                },
                shutdown.clone(),
            ),
        )
        .await
        .context("MCP discovery timed out")??;
        let client = Self {
            peer: service.peer().clone(),
            service: Mutex::new(Some(service)),
            tools: RwLock::new(Vec::new()),
            shutdown,
            _cancel_on_drop: guard,
            closed: AtomicBool::new(false),
        };
        let tools = tokio::time::timeout_at(deadline, client.discover_tools())
            .await
            .context("MCP initial tool discovery timed out")
            .and_then(|result| result);
        if let Err(error) = tools {
            client.stop().await;
            return Err(error);
        }
        Ok(client)
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self.shutdown.is_cancelled()
            || self.peer.is_transport_closed()
    }

    pub async fn tools(&self) -> Vec<Tool> {
        self.tools.read().await.clone()
    }

    pub async fn call_once(
        &self,
        params: CallToolRequestParams,
        cancel: &CancellationToken,
    ) -> Result<CallToolResponse> {
        if !self
            .tools
            .read()
            .await
            .iter()
            .any(|tool| tool.name == params.name)
        {
            bail!("MCP tool is not available: {}", params.name);
        }
        self.dispatch_call(params, cancel).await
    }

    pub async fn call_selected(
        &self,
        expected: &Tool,
        params: CallToolRequestParams,
        cancel: &CancellationToken,
    ) -> Result<CallToolResponse> {
        let current = self
            .tools
            .read()
            .await
            .iter()
            .find(|tool| tool.name == params.name)
            .cloned();
        if params.name != expected.name || current.as_ref() != Some(expected) {
            bail!(
                "Selected MCP tool definition changed or is unavailable: {}",
                params.name
            );
        }
        self.dispatch_call(params, cancel).await
    }

    async fn dispatch_call(
        &self,
        params: CallToolRequestParams,
        cancel: &CancellationToken,
    ) -> Result<CallToolResponse> {
        let response = self
            .request(
                ClientRequest::CallToolRequest(CallToolRequest::new(params)),
                cancel,
            )
            .await?;
        match response {
            ServerResult::CallToolResult(result) => Ok(CallToolResponse::Complete(result)),
            ServerResult::InputRequiredResult(result) => {
                Ok(CallToolResponse::InputRequired(result))
            }
            _ => bail!("MCP server returned an unexpected tool response"),
        }
    }

    async fn request(
        &self,
        request: ClientRequest,
        cancel: &CancellationToken,
    ) -> Result<ServerResult> {
        if self.is_closed() || cancel.is_cancelled() {
            bail!("MCP connection is closed or request was cancelled");
        }
        let handle = tokio::select! {
            result = self.peer.send_cancellable_request(request, PeerRequestOptions::with_timeout(REQUEST_TIMEOUT)) => result?,
            _ = self.shutdown.cancelled() => bail!("MCP connection closed"),
            _ = cancel.cancelled() => bail!("MCP request cancelled"),
        };
        let id = handle.id.clone();
        let mut cancellation = RequestCancellation {
            peer: self.peer.clone(),
            id: id.clone(),
            armed: true,
        };
        let result = tokio::select! {
            result=handle.await_response()=>result.map_err(Into::into),
            _=self.shutdown.cancelled()=>Err(anyhow::anyhow!("MCP connection closed")),
            _=cancel.cancelled()=>{
                // SDK maps cancellation to the negotiated transport semantics.
                let params = rmcp::model::CancelledNotificationParam::new(Some(id),Some("Mimir request cancelled".into()));
                let _ = tokio::time::timeout(Duration::from_secs(2), self.peer.notify_cancelled(params)).await;
                Err(anyhow::anyhow!("MCP request cancelled"))
            },
        };
        cancellation.armed = false;
        result
    }

    pub async fn refresh_tools(&self) -> Result<()> {
        tokio::time::timeout(BOOTSTRAP_TIMEOUT, self.discover_tools())
            .await
            .context("MCP tool discovery timed out")?
    }

    async fn discover_tools(&self) -> Result<()> {
        let mut cursor = None;
        let mut cursors = HashSet::new();
        let mut names = HashSet::new();
        let mut tools = Vec::new();
        loop {
            let mut params = PaginatedRequestParams::default();
            params.cursor = cursor;
            let request = ListToolsRequest::with_param(params);
            let ServerResult::ListToolsResult(result) =
                self.request(request.into(), &self.shutdown).await?
            else {
                bail!("MCP server returned an unexpected tools list");
            };
            for tool in result.tools {
                if tools.len() >= MAX_TOOLS {
                    bail!("MCP tool list exceeds {MAX_TOOLS} tools");
                }
                if tool.name.is_empty() || !names.insert(tool.name.clone()) {
                    bail!("MCP tool names must be nonempty and unique");
                }
                tools.push(tool);
            }
            cursor = result.next_cursor;
            let Some(next) = &cursor else { break };
            if !cursors.insert(next.clone()) || cursors.len() >= MAX_TOOLS {
                bail!("MCP pagination cursor repeated or exceeded the page limit");
            }
        }
        *self.tools.write().await = tools;
        Ok(())
    }

    pub async fn stop(&self) {
        self.closed.store(true, Ordering::Release);
        self.shutdown.cancel();
        let service = self.service.lock().await.take();
        if let Some(mut service) = service
            && let Err(error) = service.close().await
        {
            tracing::warn!(%error, "MCP transport cleanup failed");
        }
    }
}
