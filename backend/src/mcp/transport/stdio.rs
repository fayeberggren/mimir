use super::MAX_MESSAGE_BYTES;
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, ServiceRole, TxJsonRpcMessage},
    transport::{Transport, async_rw::JsonRpcMessageCodec},
};
use serde_json::Value;
use std::{io, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};
use tokio_util::{
    codec::{FramedRead, FramedWrite},
    sync::CancellationToken,
};

type Writer<Role, W> = FramedWrite<W, JsonRpcMessageCodec<TxJsonRpcMessage<Role>>>;

pub struct BoundedIo<Role: ServiceRole, R: AsyncRead, W: AsyncWrite> {
    read: FramedRead<R, JsonRpcMessageCodec<RxJsonRpcMessage<Role>>>,
    write: Arc<Mutex<Option<Writer<Role, W>>>>,
    closed: CancellationToken,
}

impl<Role, R, W> BoundedIo<Role, R, W>
where
    Role: ServiceRole,
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    pub fn new(read: R, write: W) -> Self {
        Self {
            read: FramedRead::new(
                read,
                JsonRpcMessageCodec::new_with_max_length(MAX_MESSAGE_BYTES),
            ),
            write: Arc::new(Mutex::new(Some(FramedWrite::new(
                write,
                JsonRpcMessageCodec::new_with_max_length(MAX_MESSAGE_BYTES),
            )))),
            closed: CancellationToken::new(),
        }
    }
}

impl<Role, R, W> Transport<Role> for BoundedIo<Role, R, W>
where
    Role: ServiceRole,
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    type Error = io::Error;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<Role>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let writer = self.write.clone();
        let closed = self.closed.clone();
        async move {
            tokio::select! {
                biased;
                _ = closed.cancelled() => Err(io::Error::new(io::ErrorKind::NotConnected, "MCP transport is closed")),
                result = async {
                    let mut writer = writer.lock().await;
                    let writer = writer.as_mut().ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "MCP transport is closed"))?;
                    writer.send(message).await.map_err(io::Error::other)
                } => result,
            }
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<Role>> {
        tokio::select! {
            biased;
            _ = self.closed.cancelled() => None,
            message = self.read.next() => match message {
                Some(Ok(message)) => Some(message),
                Some(Err(error)) => {
                    tracing::warn!(%error, "MCP input is invalid or exceeds the message limit");
                    self.closed.cancel();
                    None
                }
                None => None,
            },
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        self.closed.cancel();
        self.write.lock().await.take();
        Ok(())
    }
}

struct ChildOwner {
    child: Child,
    #[cfg(unix)]
    process_group: Option<i32>,
}

impl ChildOwner {
    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        if let Some(group) = self.process_group {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal);
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGTERM);
        let graceful = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGKILL);
        let result = match graceful {
            Ok(result) => result.map(|_| ()),
            Err(_) => self.child.kill().await,
        };
        #[cfg(unix)]
        if result.is_ok() {
            self.process_group = None;
        }
        result
    }
}

impl Drop for ChildOwner {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGKILL);
        let _ = self.child.start_kill();
    }
}

pub struct OwnedStdio {
    owner: ChildOwner,
    io: BoundedIo<RoleClient, ChildStdout, ChildStdin>,
}

impl OwnedStdio {
    pub fn spawn(config: &Value) -> Result<Self> {
        let program = config["command"]
            .as_str()
            .context("MCP command is missing")?;
        let mut command = Command::new(program);
        if let Some(directory) = config.get("cwd") {
            command.current_dir(
                directory
                    .as_str()
                    .context("MCP working directory must be a string")?,
            );
        }
        if let Some(args) = config.get("args") {
            for arg in args
                .as_array()
                .context("MCP command arguments must be an array")?
            {
                command.arg(
                    arg.as_str()
                        .context("MCP command arguments must be strings")?,
                );
            }
        }
        if let Some(env) = config.get("env") {
            for (key, value) in env
                .as_object()
                .context("MCP environment must be an object")?
            {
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
        command.process_group(0);
        let child = command
            .spawn()
            .with_context(|| format!("Cannot start MCP server {program}"))?;
        #[cfg(unix)]
        let process_group = child.id().map(|pid| pid as i32);
        let mut owner = ChildOwner {
            child,
            #[cfg(unix)]
            process_group,
        };
        let input = owner
            .child
            .stdin
            .take()
            .context("MCP child input is missing")?;
        let output = owner
            .child
            .stdout
            .take()
            .context("MCP child output is missing")?;
        Ok(Self {
            owner,
            io: BoundedIo::new(output, input),
        })
    }
}

impl Transport<RoleClient> for OwnedStdio {
    type Error = io::Error;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.io.send(message)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.io.receive()
    }

    async fn close(&mut self) -> io::Result<()> {
        self.io.close().await?;
        self.owner.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn oversized_unterminated_input_closes_the_transport() {
        let (mut peer, reader) = tokio::io::duplex(4096);
        let writer = tokio::spawn(async move {
            let block = [b'x'; 4096];
            for _ in 0..MAX_MESSAGE_BYTES / block.len() + 1 {
                peer.write_all(&block).await?;
            }
            Ok::<(), io::Error>(())
        });
        let mut transport = BoundedIo::<RoleClient, _, _>::new(reader, tokio::io::sink());
        assert!(
            tokio::time::timeout(Duration::from_secs(3), transport.receive())
                .await
                .unwrap()
                .is_none()
        );
        transport.close().await.unwrap();
        writer.abort();
    }

    #[tokio::test]
    async fn closing_interrupts_a_blocked_send_and_is_repeatable() {
        let (writer, _peer) = tokio::io::duplex(1);
        let mut transport = BoundedIo::<RoleClient, _, _>::new(tokio::io::empty(), writer);
        let message =
            serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
                .unwrap();
        let send = tokio::spawn(transport.send(message));
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(1), transport.close())
            .await
            .unwrap()
            .unwrap();
        assert!(send.await.unwrap().is_err());
        transport.close().await.unwrap();
    }
}
