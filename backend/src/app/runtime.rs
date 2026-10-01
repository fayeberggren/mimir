use super::{routes::router, security::origin_from_url};
use crate::{
    AppState, Paths, auth::AuthStore, backend_builder::BackendBuilder, chats::ChatStore,
    config::Config, generation::TaskManager, inference::Inference, mcp::McpHub,
    models::ModelManager,
};
use anyhow::{Context, Result};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub async fn initialize(paths: Paths, shutdown: CancellationToken) -> Result<Arc<AppState>> {
    paths.initialize()?;
    let config = Arc::new(Config::new(paths.settings_path.clone())?);
    let host = config.get_string("host");
    let port = config.get_i64("port");
    let mut frontend_origins = vec![
        origin_from_url(&format!("http://127.0.0.1:{port}")).unwrap(),
        origin_from_url(&format!("http://localhost:{port}")).unwrap(),
    ];
    if !matches!(host.as_str(), "0.0.0.0" | "::") {
        let authority = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host.clone()
        };
        frontend_origins.push(
            origin_from_url(&format!("http://{authority}:{port}"))
                .context("Invalid server host")?,
        );
    }
    let builder = Arc::new(BackendBuilder::new(&paths, shutdown.child_token())?);
    let auth = Arc::new(AuthStore::new(paths.data_dir.join("auth.json"))?);
    let chats = Arc::new(ChatStore::new(
        paths.data_dir.join("chats"),
        auth.clone(),
        paths.data_dir.join("chats.json"),
    )?);
    let mcp = Arc::new(McpHub::new(&paths, config.clone(), shutdown.child_token())?);
    let inference = Arc::new(Inference::new(
        &paths,
        config.clone(),
        shutdown.child_token(),
    ));
    let tasks = Arc::new(TaskManager::new(shutdown.child_token()));
    let models = Arc::new(ModelManager::new(&paths, shutdown.child_token())?);
    let state = Arc::new(AppState {
        paths,
        config,
        auth,
        chats,
        inference,
        tasks,
        mcp,
        models,
        builder,
        shutdown,
        restart: AtomicBool::new(false),
        frontend_origins,
    });
    let ready = state.mcp.initialize().await;
    if let Err(error) = ready {
        self::shutdown(&state).await;
        return Err(error);
    }
    Ok(state)
}

pub async fn shutdown(state: &AppState) {
    state.shutdown.cancel();
    state.tasks.shutdown().await;
    state.models.shutdown().await;
    state.builder.shutdown().await;
    state.mcp.shutdown().await;
    state.inference.shutdown().await;
}

fn signal_listener() -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        Ok(Box::pin(async move {
            tokio::select! {_=interrupt.recv()=>{},_=terminate.recv()=>{}}
        }))
    }
    #[cfg(not(unix))]
    {
        Ok(Box::pin(async {
            let _ = tokio::signal::ctrl_c().await;
        }))
    }
}
pub async fn run() -> Result<()> {
    let cancel = CancellationToken::new();
    let signal = signal_listener()?;
    let signal_cancel = cancel.clone();
    let signal_worker = tokio::spawn(async move {
        signal.await;
        signal_cancel.cancel();
    });
    let delay = std::env::var("MIMIR_RESTART_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .min(30000);
    if delay > 0 {
        tokio::select! {
            _=tokio::time::sleep(Duration::from_millis(delay))=>{},
            _=cancel.cancelled()=>{signal_worker.abort();let _=signal_worker.await;return Ok(());}
        }
    }
    let paths = Paths::new()?;
    super::logging::initialize(&paths)?;
    let state = match initialize(paths, cancel.child_token()).await {
        Ok(state) => state,
        Err(error) => {
            signal_worker.abort();
            let _ = signal_worker.await;
            return if cancel.is_cancelled() {
                Ok(())
            } else {
                Err(error)
            };
        }
    };
    let cancel = state.shutdown.clone();
    let host = state.config.get_string("host");
    let port = state.config.get_i64("port");
    let listener = match tokio::net::TcpListener::bind((host.as_str(), port as u16)).await {
        Ok(listener) => listener,
        Err(error) => {
            shutdown(&state).await;
            signal_worker.abort();
            let _ = signal_worker.await;
            return Err(error).with_context(|| format!("Cannot listen on {host}:{port}"));
        }
    };
    tracing::info!(%host,port,llama_version=crate::backend_builder::LLAMA_VERSION,"Mimir ready");
    let app = router(state.clone());
    let serve_cancel = cancel.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                serve_cancel.cancelled().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            })
            .await
    });
    let watcher_state = state.clone();
    let watcher = tokio::spawn(super::watcher::watch_configuration(watcher_state));
    tokio::select! {_=cancel.cancelled()=>{},_=async{while !server.is_finished(){tokio::time::sleep(Duration::from_millis(100)).await;}}=>cancel.cancel()}
    signal_worker.abort();
    let _ = signal_worker.await;
    watcher.abort();
    let _ = watcher.await;
    shutdown(&state).await;
    let mut server = server;
    match tokio::time::timeout(Duration::from_secs(10), &mut server).await {
        Ok(result) => result??,
        Err(_) => {
            server.abort();
            let _ = server.await;
            tracing::warn!("Closed HTTP connections remaining after shutdown grace period");
        }
    }
    tracing::info!("Mimir stopped");
    if state.restart.load(Ordering::Relaxed) {
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(std::env::args_os().skip(1))
            .env("MIMIR_RESTART_DELAY_MS", "1500");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.spawn().context("Could not restart Mimir")?;
    }
    Ok(())
}

/// Serve the bundled tools as a standalone MCP process.
pub async fn run_mcp_server() -> Result<()> {
    let paths = Paths::new()?;
    paths.initialize()?;
    super::logging::initialize(&paths)?;
    let config = Arc::new(Config::new(paths.settings_path.clone())?);
    let cancel = CancellationToken::new();
    let signal = signal_listener()?;
    let signal_cancel = cancel.clone();
    let signal_worker = tokio::spawn(async move {
        signal.await;
        signal_cancel.cancel();
    });
    let builtin = Arc::new(crate::mcp::builtin::BuiltinTools::new(
        &paths,
        config,
        cancel.clone(),
    )?);
    let result = async {
        builtin.initialize().await?;
        crate::mcp::serve_stdio(builtin.clone(), cancel.clone()).await
    }
    .await;
    cancel.cancel();
    builtin.shutdown().await;
    signal_worker.abort();
    let _ = signal_worker.await;
    result
}
