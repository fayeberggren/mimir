use crate::{
    AppState, Paths,
    http::{ApiError, ApiResult},
};
use anyhow::{Context, Result, bail};
use axum::{Json, http::StatusCode};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{fs, process::Command, sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;

mod api;
mod commands;
mod install;
mod source;
#[cfg(test)]
mod tests;

pub use api::routes;
pub use commands::prerequisite_error;
use commands::{append_log, cmake_flags, configure_rocm, optimal_jobs};
use install::{
    install_staged, recover_install, remove_directory_if_exists, server_name, stage_runtime,
};
use source::unpack_source;

pub const LLAMA_VERSION: &str = "v0.5.0";
const STAGE_COUNT: u8 = 7;

#[derive(Clone, Copy)]
enum Stage {
    Prepare,
    Download,
    Extract,
    Source,
    Configure,
    Compile,
    Install,
    Complete,
}

impl Stage {
    fn details(self) -> (&'static str, &'static str, u8, u8, u8) {
        match self {
            Self::Prepare => ("prepare", "Preparing build", 1, 0, 5),
            Self::Download => ("download", "Downloading source", 2, 5, 25),
            Self::Extract => ("extract", "Extracting source", 3, 25, 35),
            Self::Source => ("source", "Preparing source tree", 4, 35, 45),
            Self::Configure => ("configure", "Configuring build", 5, 45, 60),
            Self::Compile => ("build", "Compiling llama.cpp", 6, 60, 95),
            Self::Install => ("install", "Installing runtime", 7, 95, 100),
            Self::Complete => ("complete", "Build complete", 7, 100, 100),
        }
    }
}

enum BuildOutcome {
    Idle,
    Running,
    Completed,
    Failed(String),
}

struct BuildRecord {
    outcome: BuildOutcome,
    backend: String,
    tag: String,
    log_path: PathBuf,
    stage: Stage,
    stage_percent: Option<u8>,
}

impl Default for BuildRecord {
    fn default() -> Self {
        Self {
            outcome: BuildOutcome::Idle,
            backend: String::new(),
            tag: String::new(),
            log_path: PathBuf::new(),
            stage: Stage::Prepare,
            stage_percent: None,
        }
    }
}

impl BuildRecord {
    fn json(&self) -> Value {
        let (stage, label, index, start, end) = self.stage.details();
        let idle = matches!(self.outcome, BuildOutcome::Idle);
        let overall = self.stage_percent.map_or(start as u32, |p| {
            start as u32 + (u32::from(end - start) * u32::from(p) + 50) / 100
        });
        let mut value = json!({
            "running": matches!(self.outcome, BuildOutcome::Running),
            "done": matches!(self.outcome, BuildOutcome::Completed | BuildOutcome::Failed(_)),
            "success": matches!(self.outcome, BuildOutcome::Completed),
            "backend": self.backend,
            "tag": self.tag,
            "logPath": self.log_path,
            "stage": if idle { "" } else { stage },
            "stageLabel": if idle { "" } else { label },
            "stageIndex": if idle { 0 } else { index },
            "stageCount": STAGE_COUNT,
            "stagePercent": self.stage_percent.map_or(-1, i32::from),
            "overallPercent": if idle { 0 } else { overall },
            "determinate": self.stage_percent.is_some(),
        });
        if let BuildOutcome::Failed(message) = &self.outcome {
            value["error"] = json!(message);
        }
        value
    }
}

pub struct BackendBuilder {
    libs_dir: PathBuf,
    cache_dir: PathBuf,
    logs_dir: PathBuf,
    client: reqwest::Client,
    record: Mutex<BuildRecord>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shutdown: CancellationToken,
}

impl BackendBuilder {
    pub fn new(paths: &Paths, shutdown: CancellationToken) -> Result<Self> {
        std::fs::create_dir_all(&paths.libs_dir)?;
        for backend in ["cpu", "cuda", "rocm", "vulkan"] {
            let output = paths.libs_dir.join(backend);
            let backup = paths.libs_dir.join(format!(".{backend}.backup"));
            if backup.try_exists()? {
                if output.try_exists()? {
                    std::fs::remove_dir_all(&backup)?;
                } else {
                    std::fs::rename(&backup, &output)?;
                }
            }
        }
        Ok(Self {
            libs_dir: paths.libs_dir.clone(),
            cache_dir: paths.build_cache_dir.clone(),
            logs_dir: paths.logs_dir.clone(),
            client: reqwest::Client::builder()
                .user_agent("Mimir")
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(120))
                .build()?,
            record: Mutex::new(BuildRecord::default()),
            worker: Mutex::new(None),
            shutdown,
        })
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        if let Some(worker) = self.worker.lock().await.take() {
            let _ = worker.await;
        }
    }

    pub async fn status(&self) -> Value {
        self.record.lock().await.json()
    }

    pub async fn is_running(&self) -> bool {
        matches!(self.record.lock().await.outcome, BuildOutcome::Running)
    }

    async fn progress(&self, stage: Stage, percent: Option<u8>) {
        let mut record = self.record.lock().await;
        record.stage = stage;
        record.stage_percent = percent.map(|p| p.min(100));
    }

    async fn start(
        self: &Arc<Self>,
        state: Arc<AppState>,
        backend: String,
        tag: String,
    ) -> ApiResult {
        if self.shutdown.is_cancelled() {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Application is closing",
            ));
        }
        let mut worker_slot = self.worker.lock().await;
        if worker_slot
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "A backend build is already running",
            ));
        }
        if let Some(worker) = worker_slot.take() {
            let _ = worker.await;
        }
        let log_path = self.logs_dir.join(format!("build_{backend}.log"));
        fs::create_dir_all(&self.logs_dir).await?;
        fs::write(
            &log_path,
            format!("[BackendBuilder] Building {backend} from official release {tag}\n"),
        )
        .await?;
        *self.record.lock().await = BuildRecord {
            outcome: BuildOutcome::Running,
            backend: backend.clone(),
            tag: tag.clone(),
            log_path: log_path.clone(),
            stage: Stage::Prepare,
            stage_percent: None,
        };
        let builder = Arc::clone(self);
        let task_backend = backend.clone();
        let task_tag = tag.clone();
        let task_log = log_path.clone();
        *worker_slot = Some(tokio::spawn(async move {
            let result = builder
                .build(&state, &task_backend, &task_tag, &task_log)
                .await;
            if let Err(error) = &result {
                let _ =
                    append_log(&task_log, &format!("[BackendBuilder] Failed: {error:#}\n")).await;
            }
            let mut record = builder.record.lock().await;
            record.outcome = match result {
                Ok(()) => {
                    record.stage = Stage::Complete;
                    record.stage_percent = Some(100);
                    BuildOutcome::Completed
                }
                Err(error) => {
                    record.stage_percent = None;
                    BuildOutcome::Failed(format!("{error:#}"))
                }
            };
        }));
        Ok(Json(
            json!({"started": true, "backend": backend, "tag": tag, "logPath": log_path}),
        ))
    }

    async fn build(&self, state: &AppState, backend: &str, tag: &str, log: &Path) -> Result<()> {
        let cache = self.cache_dir.join(backend);
        let source = cache.join("source");
        let build = cache.join("build");
        let build_marker = cache.join("build-in-progress");
        fs::create_dir_all(&cache).await?;
        fs::create_dir_all(&self.libs_dir).await?;
        if fs::try_exists(&build_marker).await? {
            remove_directory_if_exists(&build).await?;
            fs::remove_file(&build_marker).await?;
        }
        self.progress(Stage::Prepare, Some(100)).await;
        let current = fs::read_to_string(source.join(".mimir-version"))
            .await
            .unwrap_or_default()
            .trim()
            == tag
            && source.join("CMakeLists.txt").is_file();
        if current {
            self.progress(Stage::Download, Some(100)).await;
            self.progress(Stage::Extract, Some(100)).await;
        } else {
            let archive = cache.join(format!("llama.cpp-{tag}.tar.gz"));
            self.progress(Stage::Download, Some(0)).await;
            self.download_source(tag, &archive, log).await?;
            self.progress(Stage::Extract, None).await;
            let extracted = cache.join("extract");
            remove_directory_if_exists(&extracted).await?;
            fs::create_dir_all(&extracted).await?;
            let archive_path = archive.clone();
            let extraction_path = extracted.clone();
            let root =
                tokio::task::spawn_blocking(move || unpack_source(&archive_path, &extraction_path))
                    .await??;
            self.check_cancelled()?;
            remove_directory_if_exists(&source).await?;
            remove_directory_if_exists(&build).await?;
            fs::rename(root, &source).await?;
            fs::write(source.join(".mimir-version"), tag).await?;
            remove_directory_if_exists(&extracted).await?;
            self.progress(Stage::Extract, Some(100)).await;
        }
        self.progress(Stage::Source, Some(100)).await;
        self.check_cancelled()?;

        fs::write(&build_marker, tag).await?;
        self.progress(Stage::Configure, None).await;
        let mut configure = Command::new("cmake");
        configure
            .arg("-S")
            .arg(&source)
            .arg("-B")
            .arg(&build)
            .args(cmake_flags(backend));
        if backend == "rocm" {
            configure_rocm(&mut configure).await;
        }
        self.run_command(configure, log, false).await?;
        self.progress(Stage::Configure, Some(100)).await;
        self.progress(Stage::Compile, Some(0)).await;
        let jobs = optimal_jobs();
        append_log(
            log,
            &format!("[BackendBuilder] Compiling with {jobs} parallel jobs\n"),
        )
        .await?;
        let mut compile = Command::new("cmake");
        compile
            .arg("--build")
            .arg(&build)
            .args(["--target", "llama-server", "--parallel"])
            .arg(jobs.to_string());
        self.run_command(compile, log, true).await?;
        fs::remove_file(&build_marker).await?;
        self.progress(Stage::Compile, Some(100)).await;
        self.check_cancelled()?;

        self.progress(Stage::Install, Some(0)).await;
        let output = self.libs_dir.join(backend);
        let staging = self.libs_dir.join(format!(".{backend}.install"));
        let backup = self.libs_dir.join(format!(".{backend}.backup"));
        recover_install(&output, &backup).await?;
        remove_directory_if_exists(&staging).await?;
        fs::create_dir_all(&staging).await?;
        stage_runtime(&build.join("bin"), &staging, tag).await?;
        let mut verify = Command::new(staging.join(server_name()));
        verify.arg("--version");
        self.run_command(verify, log, false)
            .await
            .context("Built runtime failed to start")?;
        self.check_cancelled()?;
        self.progress(Stage::Install, Some(75)).await;
        let _runtime_install = state.inference.prepare_backend_install(backend).await?;
        install_staged(&staging, &output, &backup).await?;
        self.progress(Stage::Install, Some(100)).await;
        append_log(
            log,
            &format!("[BackendBuilder] Installed {}\n", output.display()),
        )
        .await?;
        Ok(())
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.shutdown.is_cancelled() {
            bail!("Build cancelled because the application is closing");
        }
        Ok(())
    }
}

pub fn valid_backend(backend: &str) -> bool {
    matches!(backend, "cpu" | "cuda" | "rocm" | "vulkan")
}

pub fn is_official_version(tag: &str) -> bool {
    tag.strip_prefix('v').is_some_and(|version| {
        let parts = version.split('.').collect::<Vec<_>>();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
    })
}
