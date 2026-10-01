use super::{BACKENDS, Endpoint, Inference, models::router_preset, protocol::raw_model_id};
use crate::storage;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::OwnedRwLockWriteGuard,
    time::{Instant, sleep, timeout},
};

pub(super) struct Runtime {
    child: Child,
    process_group_id: u32,
    endpoint: Endpoint,
    backend: String,
    signature: String,
    parallel_slots: u64,
    max_loaded_models: u64,
}

impl Inference {
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        if let Some(mut runtime) = self.runtime.lock().await.take()
            && let Err(error) = stop_runtime(&mut runtime).await
        {
            tracing::error!(%error, "Failed to stop llama.cpp router");
        }
    }

    pub async fn prepare_backend_install(
        &self,
        backend: &str,
    ) -> Result<OwnedRwLockWriteGuard<()>> {
        self.prepare_runtime_change(Some(backend)).await
    }

    pub(super) async fn prepare_model_change(&self) -> Result<OwnedRwLockWriteGuard<()>> {
        self.prepare_runtime_change(None).await
    }

    async fn prepare_runtime_change(
        &self,
        backend: Option<&str>,
    ) -> Result<OwnedRwLockWriteGuard<()>> {
        let guard = tokio::select! {biased;
            _ = self.shutdown.cancelled() => bail!("Application shutdown in progress"),
            guard = self.runtime_install.clone().write_owned() => guard,
        };
        let mut runtime = self.runtime.lock().await;
        if runtime
            .as_ref()
            .is_some_and(|runtime| backend.is_none_or(|backend| runtime.backend == backend))
            && let Some(mut runtime) = runtime.take()
        {
            stop_runtime(&mut runtime).await?;
        }
        Ok(guard)
    }

    pub async fn restart(&self) -> Result<()> {
        if let Some(mut runtime) = self.runtime.lock().await.take() {
            stop_runtime(&mut runtime).await?;
        }
        self.llama_endpoint().await?;
        Ok(())
    }

    pub fn available_backends(&self) -> Vec<String> {
        let version = self.config.get_string("llamacppTag");
        BACKENDS
            .into_iter()
            .filter(|backend| official_runtime_matches(&self.binary_path(backend), &version))
            .map(str::to_owned)
            .collect()
    }

    pub fn active_backend_preference(&self) -> String {
        resolve_backend(
            &self.config.get_string("llamacppBackend"),
            &self.available_backends(),
        )
    }

    fn binary_path(&self, backend: &str) -> PathBuf {
        self.paths.libs_dir.join(backend).join(if cfg!(windows) {
            "llama-server.exe"
        } else {
            "llama-server"
        })
    }

    pub(super) async fn llama_endpoint(&self) -> Result<Endpoint> {
        ensure!(
            !self.shutdown.is_cancelled(),
            "Application shutdown in progress"
        );
        let _runtime_install = tokio::select! {biased;
            _ = self.shutdown.cancelled() => bail!("Application shutdown in progress"),
            guard = self.runtime_install.read() => guard,
        };
        let settings = self.config.snapshot();
        let backend = resolve_backend(
            settings["llamacppBackend"].as_str().unwrap_or("auto"),
            &self.available_backends(),
        );
        ensure!(
            backend != "none",
            "No llama.cpp runtime for the configured official release is installed; rebuild a backend in Settings"
        );
        let models = self.local_models().await?;
        let preset = router_preset(&models)?;
        let options = startup_options(&settings, models.iter().any(|model| model.uses_mrope));
        let installed_version =
            fs::read_to_string(self.paths.libs_dir.join(&backend).join(".mimir-version"))
                .unwrap_or_default();
        let signature = format!(
            "{backend}\n{installed_version}\n{preset}\n{}",
            options.join("\n")
        );
        let mut guard = self.runtime.lock().await;
        ensure!(
            !self.shutdown.is_cancelled(),
            "Application shutdown in progress"
        );
        if let Some(runtime) = guard.as_mut()
            && runtime.signature == signature
            && runtime.child.try_wait()?.is_none()
        {
            return Ok(runtime.endpoint.clone());
        }
        if let Some(mut runtime) = guard.take() {
            stop_runtime(&mut runtime).await?;
        }
        fs::create_dir_all(&self.paths.logs_dir)?;
        let preset_path = self.paths.data_dir.join("llamacpp-router-models.ini");
        storage::atomic_write(&preset_path, preset.as_bytes())?;
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let log_path = self
            .paths
            .logs_dir
            .join(format!("llama-server-{backend}.log"));
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let binary = fs::canonicalize(self.binary_path(&backend))?;
        let mut command = Command::new(&binary);
        command
            .args([
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--models-preset",
                &preset_path.to_string_lossy(),
                "--no-ui",
                "--slots",
            ])
            .args(&options)
            .current_dir(binary.parent().context("Runtime has no parent directory")?)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }
        drop(listener);
        let child = command
            .spawn()
            .with_context(|| format!("Starting {}", binary.display()))?;
        let process_group_id = child.id().context("Spawned runtime has no process ID")?;
        let endpoint = Endpoint {
            url: format!("http://127.0.0.1:{port}"),
            cancel: self.shutdown.child_token(),
        };
        let mut runtime = Runtime {
            child,
            process_group_id,
            endpoint: endpoint.clone(),
            backend,
            signature,
            parallel_slots: effective_parallel_slots(&settings),
            max_loaded_models: settings["llamacppMaxLoadedModels"]
                .as_u64()
                .unwrap_or(2)
                .min(100),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        let ready = loop {
            if self.shutdown.is_cancelled() || Instant::now() >= deadline {
                break false;
            }
            if runtime.child.try_wait()?.is_some() {
                break false;
            }
            if self
                .request_json(
                    &endpoint,
                    self.client
                        .get(format!("{}/models", endpoint.url))
                        .timeout(Duration::from_secs(1)),
                )
                .await
                .is_ok()
            {
                break true;
            }
            tokio::select! { biased;
                _ = self.shutdown.cancelled() => break false,
                _ = sleep(Duration::from_millis(100)) => {}
            }
        };
        if !ready {
            stop_runtime(&mut runtime).await?;
            bail!(
                "llama.cpp router did not become ready; see {}",
                log_path.display()
            );
        }
        tracing::info!(backend = %runtime.backend, pid = runtime.child.id(), "Started llama.cpp router");
        *guard = Some(runtime);
        Ok(endpoint)
    }

    pub(super) async fn running_endpoint(&self) -> Result<Option<Endpoint>> {
        let mut guard = self.runtime.lock().await;
        let Some(runtime) = guard.as_mut() else {
            return Ok(None);
        };
        if runtime.endpoint.cancel.is_cancelled() || runtime.child.try_wait()?.is_some() {
            return Ok(None);
        }
        Ok(Some(runtime.endpoint.clone()))
    }

    pub async fn load_model(&self, model: &str) -> Result<()> {
        self.model_action(model, "load").await
    }

    pub async fn unload_model(&self, model: &str) -> Result<()> {
        self.model_action(model, "unload").await
    }

    async fn model_action(&self, model: &str, action: &str) -> Result<()> {
        ensure!(
            model.starts_with("llamacpp::"),
            "Model loading is available for local llama.cpp models"
        );
        let endpoint = self.llama_endpoint().await?;
        let target = if action == "load" {
            "loaded"
        } else {
            "unloaded"
        };
        let initial = self
            .router_model_state(&endpoint, raw_model_id(model))
            .await?;
        if initial["value"].as_str() == Some(target) {
            return Ok(());
        }
        if action != "load" || initial["value"].as_str() != Some("loading") {
            self.request_json(
                &endpoint,
                self.client
                    .post(format!("{}/models/{action}", endpoint.url))
                    .timeout(Duration::from_secs(120))
                    .json(&json!({"model":raw_model_id(model)})),
            )
            .await?;
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let status = self
                .router_model_state(&endpoint, raw_model_id(model))
                .await?;
            if status["value"].as_str() == Some(target) {
                return Ok(());
            }
            if status["failed"].as_bool() == Some(true) {
                bail!(
                    "llama.cpp model {action} failed (exit code {})",
                    status["exit_code"]
                );
            }
            ensure!(
                Instant::now() < deadline,
                "Timed out waiting for llama.cpp model to become {target}"
            );
            tokio::select! {biased;
                _ = endpoint.cancel.cancelled() => bail!("Inference runtime stopped"),
                _ = sleep(Duration::from_millis(100)) => {}
            }
        }
    }

    async fn router_model_state(&self, endpoint: &Endpoint, model: &str) -> Result<Value> {
        let models = self
            .request_json(
                endpoint,
                self.client
                    .get(format!("{}/models", endpoint.url))
                    .timeout(Duration::from_secs(5)),
            )
            .await?;
        let model = models["data"]
            .as_array()
            .and_then(|models| {
                models
                    .iter()
                    .find(|candidate| candidate["id"].as_str() == Some(model))
            })
            .context("Model is not present in the llama.cpp router")?;
        Ok(model["status"].clone())
    }

    pub async fn server_status(&self) -> Value {
        let models = self.router_models().await.unwrap_or(Value::Null);
        let mut loaded = Vec::new();
        if let Some(models) = models["data"].as_array() {
            for model in models {
                if model.pointer("/status/value").and_then(Value::as_str) == Some("loaded")
                    && let Some(id) = model["id"].as_str()
                {
                    loaded.push(format!("llamacpp::{id}"));
                }
            }
        }
        let mut guard = self.runtime.lock().await;
        let running = guard
            .as_mut()
            .is_some_and(|runtime| matches!(runtime.child.try_wait(), Ok(None)));
        let runtime = guard.as_ref();
        json!({"running":running,"ready":running && !loaded.is_empty(),
            "backend":runtime.map(|runtime|runtime.backend.clone()).unwrap_or_else(||self.active_backend_preference()),
            "pid":runtime.and_then(|runtime|runtime.child.id()).unwrap_or(0),
            "parallel_slots":runtime.map(|runtime|runtime.parallel_slots).unwrap_or(1),
            "max_loaded_models":runtime.map(|runtime|runtime.max_loaded_models).unwrap_or(0),
            "loaded_models":loaded.len(),"loaded_model_ids":loaded})
    }
}

fn official_runtime_matches(binary: &Path, expected_version: &str) -> bool {
    if !binary.is_file() {
        return false;
    }
    let Some(directory) = binary.parent() else {
        return false;
    };
    let Ok(version) = fs::read_to_string(directory.join(".mimir-version")) else {
        return false;
    };
    let version = version.trim();
    version == expected_version && crate::backend_builder::is_official_version(version)
}

async fn stop_runtime(runtime: &mut Runtime) -> Result<()> {
    runtime.endpoint.cancel.cancel();
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::Pid,
        };
        let group = Pid::from_raw(i32::try_from(runtime.process_group_id)?);
        match killpg(group, Signal::SIGTERM) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => return Err(error.into()),
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let exited = runtime.child.try_wait()?.is_some();
            let group_alive = !matches!(killpg(group, None), Err(nix::errno::Errno::ESRCH));
            if exited && !group_alive {
                break;
            }
            if Instant::now() >= deadline {
                match killpg(group, Signal::SIGKILL) {
                    Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
                    Err(error) => return Err(error.into()),
                }
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
    #[cfg(not(unix))]
    runtime.child.start_kill()?;
    timeout(Duration::from_secs(5), runtime.child.wait())
        .await
        .context("llama.cpp process did not exit after termination")??;
    Ok(())
}

fn resolve_backend(preference: &str, available: &[String]) -> String {
    let has = |backend: &str| available.iter().any(|candidate| candidate == backend);
    if preference != "auto" && has(preference) {
        return preference.to_owned();
    }
    if preference == "cpu" {
        return "none".to_owned();
    }
    ["cuda", "rocm", "vulkan", "cpu"]
        .into_iter()
        .find(|backend| has(backend))
        .unwrap_or("none")
        .to_owned()
}

fn effective_parallel_slots(settings: &Value) -> u64 {
    if settings["llamacppConcurrentGeneration"]
        .as_bool()
        .unwrap_or(true)
    {
        settings["llamacppMaxConcurrentInstances"]
            .as_u64()
            .unwrap_or(4)
            .clamp(1, 100)
    } else {
        1
    }
}

fn startup_options(settings: &Value, has_mrope: bool) -> Vec<String> {
    let mut args = vec![
        "--parallel".into(),
        effective_parallel_slots(settings).to_string(),
        "--models-max".into(),
        settings["llamacppMaxLoadedModels"]
            .as_u64()
            .unwrap_or(2)
            .min(100)
            .to_string(),
        "--reasoning-format".into(),
        "deepseek".into(),
        "--flash-attn".into(),
        if settings["llamacppFlashAttn"].as_bool().unwrap_or(true) {
            "on"
        } else {
            "off"
        }
        .into(),
        if settings["llamacppKvCacheReuse"].as_bool().unwrap_or(true) && !has_mrope {
            "--cache-prompt"
        } else {
            "--no-cache-prompt"
        }
        .into(),
    ];
    for (key, flag) in [
        ("llamacppCtxSize", "--ctx-size"),
        ("llamacppEvalBatchSize", "--batch-size"),
        ("llamacppGpuLayers", "--n-gpu-layers"),
        ("llamacppThreads", "--threads"),
        ("llamacppThreadsBatch", "--threads-batch"),
    ] {
        if let Some(value) = settings[key].as_u64().filter(|value| *value > 0) {
            args.extend([flag.to_owned(), value.to_string()]);
        }
    }
    if let Some(cache_type) = settings["llamacppKvCacheType"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        args.extend([
            "--cache-type-k".into(),
            cache_type.into(),
            "--cache-type-v".into(),
            cache_type.into(),
        ]);
    }
    if let Some(minutes) = settings["llamacppModelKeepAlive"].as_u64() {
        args.extend([
            "--sleep-idle-seconds".into(),
            minutes.saturating_mul(60).to_string(),
        ]);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn installed_runtime_requires_matching_official_release_marker() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("llama-server");
        let marker = directory.path().join(".mimir-version");
        fs::write(&binary, b"runtime fixture").unwrap();
        assert!(!official_runtime_matches(&binary, "v0.5.0"));
        for nightly in ["b10330", "nightly", "v0.5.0-dev"] {
            fs::write(&marker, nightly).unwrap();
            assert!(!official_runtime_matches(&binary, nightly));
            assert!(!official_runtime_matches(&binary, "v0.5.0"));
        }
        fs::write(&marker, "v0.4.0").unwrap();
        assert!(!official_runtime_matches(&binary, "v0.5.0"));
        fs::write(&marker, "v0.5.0\n").unwrap();
        assert!(official_runtime_matches(&binary, "v0.5.0"));
        fs::remove_file(binary.clone()).unwrap();
        assert!(!official_runtime_matches(&binary, "v0.5.0"));
    }

    #[tokio::test]
    async fn model_file_mutation_blocks_runtime_start_until_files_are_stable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let paths = crate::Paths {
            exec_dir: root.into(),
            data_dir: root.into(),
            libs_dir: root.join("libs"),
            logs_dir: root.join("logs"),
            build_cache_dir: root.join("build-cache"),
            models_dir: root.join("models"),
            settings_path: root.join("settings.json"),
            mcp_config_path: root.join("mcp.json"),
            tooling_config_path: root.join("tooling.json"),
            system_toolpacks_dir: root.join("toolpacks"),
            user_toolpacks_dir: root.join("user-toolpacks"),
        };
        let config =
            std::sync::Arc::new(crate::config::Config::new(paths.settings_path.clone()).unwrap());
        let inference = Inference::new(&paths, config, CancellationToken::new());
        let mutation = inference.prepare_model_change().await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), inference.llama_endpoint())
                .await
                .is_err()
        );
        drop(mutation);
        let result = timeout(Duration::from_secs(1), inference.llama_endpoint())
            .await
            .unwrap();
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("No llama.cpp runtime")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_terminates_and_reaps_owned_process_group() {
        use std::os::unix::process::CommandExt;
        use tokio::io::AsyncBufReadExt;
        let mut command = Command::new("sh");
        command.arg("-c").arg("trap 'kill \"$worker\" 2>/dev/null; wait \"$worker\"; exit 0' TERM; sleep 30 & worker=$!; printf '%s\\n' \"$worker\"; wait \"$worker\"")
            .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        command.as_std_mut().process_group(0);
        let mut child = command.spawn().unwrap();
        let process_group_id = child.id().unwrap();
        let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap());
        let mut worker = String::new();
        timeout(Duration::from_secs(5), output.read_line(&mut worker))
            .await
            .unwrap()
            .unwrap();
        let worker = worker.trim().parse::<i32>().unwrap();
        let mut runtime = Runtime {
            child,
            process_group_id,
            endpoint: Endpoint {
                url: String::new(),
                cancel: CancellationToken::new(),
            },
            backend: "test".into(),
            signature: String::new(),
            parallel_slots: 1,
            max_loaded_models: 1,
        };
        stop_runtime(&mut runtime).await.unwrap();
        assert!(runtime.endpoint.cancel.is_cancelled());
        assert!(runtime.child.try_wait().unwrap().is_some());
        assert_eq!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(worker), None),
            Err(nix::errno::Errno::ESRCH)
        );
    }
}
