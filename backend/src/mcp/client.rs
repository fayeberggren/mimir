use super::protocol::{
    PROTOCOL_VERSION, client_meta, custom_headers, encode_header, header_bindings,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    collections::HashSet,
    process::Stdio,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex, RwLock},
};
use tokio_util::sync::CancellationToken;

struct StdioTransport {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    #[cfg(unix)]
    process_group: Option<i32>,
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        // Initialization can be dropped by a caller's timeout before async stop runs.
        #[cfg(unix)]
        if let Some(group) = self.process_group.take() {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(group),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}
enum Transport {
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
    Stdio(Box<Mutex<StdioTransport>>),
}
pub(super) struct Client {
    pub(super) name: String,
    pub(super) config: Value,
    transport: Transport,
    pub(super) tools: RwLock<Vec<Value>>,
    http: reqwest::Client,
    next_id: AtomicU64,
    pub(super) closed: AtomicBool,
    pub(super) shutdown: CancellationToken,
}

impl Client {
    pub(super) async fn new(
        name: String,
        config: Value,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        if shutdown.is_cancelled() {
            bail!("Application is closing");
        }
        let transport = if let Some(program) = config["command"].as_str() {
            let mut command = Command::new(program);
            if let Some(args) = config["args"].as_array() {
                for arg in args {
                    command.arg(
                        arg.as_str()
                            .context("MCP command arguments must be strings")?,
                    );
                }
            }
            if let Some(env) = config["env"].as_object() {
                for (key, value) in env {
                    command.env(
                        key,
                        value
                            .as_str()
                            .context("MCP environment values must be strings")?,
                    );
                }
            }
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true);
            #[cfg(unix)]
            command.as_std_mut().process_group(0);
            let mut child = command.spawn()?;
            #[cfg(unix)]
            let process_group = child.id().map(|pid| pid as i32);
            let input = child.stdin.take().context("Missing MCP child input")?;
            let output = BufReader::new(child.stdout.take().context("Missing MCP child output")?);
            Transport::Stdio(Box::new(Mutex::new(StdioTransport {
                child,
                input,
                output,
                #[cfg(unix)]
                process_group,
            })))
        } else {
            let url = config["url"]
                .as_str()
                .context("MCP server needs command or URL")?
                .to_string();
            let parsed = reqwest::Url::parse(&url)?;
            if !matches!(parsed.scheme(), "http" | "https") {
                bail!("MCP URL must use HTTP or HTTPS");
            }
            let mut headers = Vec::new();
            if let Some(config_headers) = config["headers"].as_object() {
                for (name, value) in config_headers {
                    headers.push((
                        name.clone(),
                        value
                            .as_str()
                            .context("MCP header values must be strings")?
                            .into(),
                    ));
                }
            }
            Transport::Http { url, headers }
        };
        let client = Self {
            name,
            config,
            transport,
            tools: RwLock::new(Vec::new()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(120))
                .build()?,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            shutdown,
        };
        let initialize = async {
            let discovery = client.request("server/discover", json!({}), &[]).await?;
            if !discovery["supportedVersions"]
                .as_array()
                .is_some_and(|versions| versions.iter().any(|v| v == PROTOCOL_VERSION))
            {
                bail!("MCP server does not support {PROTOCOL_VERSION}");
            }
            client.refresh_tools().await
        }
        .await;
        if let Err(error) = initialize {
            client.stop().await;
            return Err(error);
        }
        Ok(client)
    }
    async fn request(
        &self,
        method: &str,
        mut params: Value,
        headers: &[(String, String)],
    ) -> Result<Value> {
        if self.closed.load(Ordering::Relaxed) {
            bail!("MCP transport closed after an earlier failure");
        }
        params["_meta"] = client_meta();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let response = tokio::select! {
            _=self.shutdown.cancelled()=>Err(anyhow::anyhow!("MCP request cancelled")),
            result=tokio::time::timeout(Duration::from_secs(120),self.send(&request,headers))=>result.context("MCP request timed out").and_then(|value|value),
        };
        let response = match response {
            Ok(value) => value,
            Err(error) => {
                if matches!(&self.transport, Transport::Stdio(_)) {
                    self.closed.store(true, Ordering::Relaxed);
                    self.stop().await;
                }
                return Err(error);
            }
        };
        if response["id"] != id || response["jsonrpc"] != "2.0" {
            bail!("Mismatched MCP response ID or version");
        }
        if let Some(error) = response.get("error") {
            bail!(
                "MCP error: {}",
                error["message"]
                    .as_str()
                    .unwrap_or("Invalid server response")
            );
        }
        let result = response
            .get("result")
            .context("MCP response has no result")?;
        if result["resultType"] != "complete" {
            bail!("MCP request requires unsupported additional input");
        }
        Ok(result.clone())
    }
    async fn send(&self, request: &Value, custom_headers: &[(String, String)]) -> Result<Value> {
        match &self.transport {
            Transport::Http { url, headers } => {
                let method = request["method"].as_str().unwrap();
                let mut post = self
                    .http
                    .post(url)
                    .header("Accept", "application/json, text/event-stream");
                for (name, value) in headers {
                    post = post.header(name, value);
                }
                post = post
                    .header("MCP-Protocol-Version", PROTOCOL_VERSION)
                    .header("Mcp-Method", method);
                if matches!(method, "tools/call" | "prompts/get" | "resources/read") {
                    let key = if method == "resources/read" {
                        "uri"
                    } else {
                        "name"
                    };
                    post = post.header(
                        "Mcp-Name",
                        encode_header(
                            request["params"][key]
                                .as_str()
                                .context("MCP name missing")?,
                        ),
                    );
                }
                for (name, value) in custom_headers {
                    post = post.header(name, value);
                }
                let response = post.json(request).send().await?.error_for_status()?;
                let streaming = response
                    .headers()
                    .get("content-type")
                    .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
                if streaming {
                    use futures_util::StreamExt;
                    let mut stream = response.bytes_stream();
                    let mut buffer = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        buffer.extend_from_slice(&chunk?);
                        if buffer.len() > 8 * 1024 * 1024 {
                            bail!("MCP event exceeds response limit");
                        }
                        while let Some((index, length)) = find_event_end(&buffer) {
                            let event =
                                String::from_utf8(buffer.drain(..index + length).collect())?;
                            let data = event
                                .lines()
                                .filter_map(|line| {
                                    line.strip_prefix("data:")
                                        .map(|v| v.strip_prefix(' ').unwrap_or(v))
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            if data.is_empty() {
                                continue;
                            }
                            let response: Value = serde_json::from_str(&data)?;
                            if response.get("id") == request.get("id") {
                                return Ok(response);
                            }
                        }
                    }
                    bail!("MCP stream ended before its response")
                } else {
                    use futures_util::StreamExt;
                    let mut stream = response.bytes_stream();
                    let mut bytes = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        if bytes.len().saturating_add(chunk.len()) > 8 * 1024 * 1024 {
                            bail!("MCP response exceeds size limit");
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(serde_json::from_slice(&bytes)?)
                }
            }
            Transport::Stdio(transport) => {
                let mut transport = transport.lock().await;
                transport
                    .input
                    .write_all(&serde_json::to_vec(request)?)
                    .await?;
                transport.input.write_all(b"\n").await?;
                transport.input.flush().await?;
                loop {
                    let mut line = Vec::new();
                    loop {
                        let available = transport.output.fill_buf().await?;
                        if available.is_empty() {
                            bail!("MCP subprocess closed its output");
                        }
                        let newline = available.iter().position(|byte| *byte == b'\n');
                        let count = newline.map_or(available.len(), |index| index + 1);
                        if line.len().saturating_add(count) > 8 * 1024 * 1024 {
                            bail!("MCP response exceeds size limit");
                        }
                        line.extend_from_slice(&available[..count]);
                        transport.output.consume(count);
                        if newline.is_some() {
                            break;
                        }
                    }
                    let response: Value = serde_json::from_slice(&line)?;
                    if response.get("id") == request.get("id") {
                        return Ok(response);
                    }
                    if response.get("method").is_some() && response.get("id").is_none() {
                        continue;
                    }
                    bail!("Unexpected MCP subprocess response ID")
                }
            }
        }
    }
    async fn refresh_tools(&self) -> Result<()> {
        let mut tools = Vec::new();
        let mut cursor = String::new();
        let mut seen = HashSet::new();
        loop {
            let mut params = json!({});
            if !cursor.is_empty() {
                params["cursor"] = json!(cursor);
            }
            let result = self.request("tools/list", params, &[]).await?;
            for tool in result["tools"]
                .as_array()
                .context("MCP tools/list result must contain tools")?
            {
                if tool["name"].as_str().is_none_or(str::is_empty) {
                    bail!("MCP tool name missing");
                }
                header_bindings(&tool["inputSchema"])?;
                if tools.len() >= 10_000 {
                    bail!("MCP tool list exceeds size limit");
                }
                tools.push(tool.clone());
            }
            cursor = result["nextCursor"].as_str().unwrap_or_default().into();
            if cursor.is_empty() {
                break;
            }
            if !seen.insert(cursor.clone()) || seen.len() > 10_000 {
                bail!("MCP pagination did not terminate");
            }
        }
        *self.tools.write().await = tools;
        Ok(())
    }
    pub(super) async fn call(&self, name: &str, args: Value) -> Result<Value> {
        let tool = self
            .tools
            .read()
            .await
            .iter()
            .find(|t| t["name"] == name)
            .cloned()
            .context("Unknown MCP tool")?;
        let headers = custom_headers(&tool["inputSchema"], &args)?;
        let result = self
            .request(
                "tools/call",
                json!({"name":name,"arguments":args}),
                &headers,
            )
            .await?;
        if result["isError"] == true {
            bail!("MCP tool failed: {}", result["content"]);
        }
        Ok(result["content"].clone())
    }
    pub(super) async fn stop(&self) {
        if let Transport::Stdio(transport) = &self.transport {
            let mut transport = transport.lock().await;
            #[cfg(unix)]
            if let Some(group) = transport.process_group {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(group),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
            if tokio::time::timeout(Duration::from_secs(2), transport.child.wait())
                .await
                .is_err()
            {
                #[cfg(unix)]
                if let Some(group) = transport.process_group {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(group),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
                let _ = transport.child.kill().await;
            }
            // The leader may exit promptly while descendants ignore SIGTERM.
            #[cfg(unix)]
            if let Some(group) = transport.process_group.take() {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(group),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }
}
fn find_event_end(bytes: &[u8]) -> Option<(usize, usize)> {
    let lf = bytes.windows(2).position(|b| b == b"\n\n").map(|i| (i, 2));
    let crlf = bytes
        .windows(4)
        .position(|b| b == b"\r\n\r\n")
        .map(|i| (i, 4));
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(if a.0 < b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}
