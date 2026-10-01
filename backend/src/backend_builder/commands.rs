use super::{BackendBuilder, Stage, valid_backend};
use anyhow::{Context, Result, bail};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

impl BackendBuilder {
    pub(super) async fn run_command(
        &self,
        mut command: Command,
        log_path: &Path,
        compilation: bool,
    ) -> Result<()> {
        self.check_cancelled()?;
        append_log(
            log_path,
            &format!("[BackendBuilder] {:?}\n", command.as_std()),
        )
        .await?;
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context("Could not start build command")?;
        let pid = child.id();
        let mut process_group = ProcessGroup(pid);
        let stdout = child.stdout.take().context("Missing command stdout")?;
        let stderr = child.stderr.take().context("Missing command stderr")?;
        let mut stdout = BufReader::new(stdout).lines();
        let mut stderr = BufReader::new(stderr).lines();
        let mut out_done = false;
        let mut err_done = false;
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .await?;
        while !out_done || !err_done {
            let line = tokio::select! {
                _ = self.shutdown.cancelled() => {
                    kill_process_group(pid);
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    bail!("Build cancelled because the application is closing");
                },
                line = stdout.next_line(), if !out_done => match line? {
                    Some(line) => Some(line),
                    None => { out_done = true; None },
                },
                line = stderr.next_line(), if !err_done => match line? {
                    Some(line) => Some(line),
                    None => { err_done = true; None },
                },
            };
            if let Some(line) = line {
                log.write_all(line.as_bytes()).await?;
                log.write_all(b"\n").await?;
                if compilation && let Some(percent) = parse_build_progress(&line) {
                    self.progress(Stage::Compile, Some(percent)).await;
                }
            }
        }
        let status = tokio::select! {
            _ = self.shutdown.cancelled() => {
                kill_process_group(pid);
                let _ = child.start_kill();
                let _ = child.wait().await;
                bail!("Build cancelled because the application is closing");
            },
            status = child.wait() => status?,
        };
        if !status.success() {
            bail!("Build command exited with {status}");
        }
        process_group.0 = None;
        Ok(())
    }
}

struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        kill_process_group(self.0);
    }
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        use nix::{
            sys::signal::{Signal, killpg},
            unistd::Pid,
        };
        let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

pub(super) async fn append_log(path: &Path, line: &str) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    file.write_all(line.as_bytes()).await?;
    Ok(())
}

async fn has_command(command: &str) -> bool {
    let mut command = Command::new(command);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(5), command.status())
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

fn rocm_clang() -> Option<PathBuf> {
    ["/opt/rocm/llvm/bin/clang", "/opt/rocm/bin/clang"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

async fn hipconfig_path(argument: &str) -> Option<PathBuf> {
    let mut command = Command::new("hipconfig");
    command.arg(argument).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = PathBuf::from(path.trim());
    path.is_dir().then_some(path)
}

pub(super) async fn configure_rocm(command: &mut Command) {
    if std::env::var_os("HIPCXX").is_none() {
        let compiler = hipconfig_path("-l")
            .await
            .map(|path| path.join("clang"))
            .filter(|path| path.is_file())
            .or_else(rocm_clang);
        if let Some(compiler) = compiler {
            command.env("HIPCXX", compiler);
        }
    }
    if std::env::var_os("HIP_PATH").is_none()
        && let Some(path) = hipconfig_path("-R").await
    {
        command.env("HIP_PATH", path);
    }
}

pub async fn prerequisite_error(backend: &str) -> Option<String> {
    if !valid_backend(backend) {
        return Some("Backend must be cpu, cuda, rocm, or vulkan".into());
    }
    if !has_command("cmake").await {
        return Some("CMake is required to build llama.cpp".into());
    }
    if !has_command("c++").await && !has_command("clang++").await && !has_command("g++").await {
        return Some("A C++ compiler is required to build llama.cpp".into());
    }
    match backend {
        "cuda" if !has_command("nvcc").await => Some("NVIDIA CUDA toolkit is required. Install nvcc and the CUDA development libraries".into()),
        "rocm" if !has_command("hipcc").await => Some("ROCm HIP development tools are required. Install the ROCm HIP SDK".into()),
        "vulkan" if !has_command("glslc").await => Some("Vulkan builds require glslc, Vulkan development headers, and SPIRV-Headers. Install shaderc, Vulkan headers, and spirv-headers".into()),
        _ => None,
    }
}

pub(super) fn cmake_flags(backend: &str) -> Vec<String> {
    let mut flags = [
        "-DCMAKE_BUILD_TYPE=Release",
        "-DBUILD_SHARED_LIBS=ON",
        "-DLLAMA_BUILD_IS_DEV=OFF",
        "-DLLAMA_BUILD_SERVER=ON",
        "-DLLAMA_BUILD_COMMON=ON",
        "-DLLAMA_BUILD_TOOLS=ON",
        "-DLLAMA_BUILD_APP=OFF",
        "-DLLAMA_BUILD_TESTS=OFF",
        "-DLLAMA_BUILD_EXAMPLES=OFF",
        "-DLLAMA_BUILD_UI=OFF",
        "-DLLAMA_USE_PREBUILT_UI=OFF",
        "-DGGML_METAL=OFF",
        "-DGGML_OPENCL=OFF",
        "-DGGML_SYCL=OFF",
        "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    flags.push(format!(
        "-DCMAKE_INSTALL_RPATH={}",
        if cfg!(target_os = "macos") {
            "@loader_path"
        } else {
            "$ORIGIN"
        }
    ));
    for (name, selected) in [
        ("GGML_CUDA", "cuda"),
        ("GGML_HIP", "rocm"),
        ("GGML_VULKAN", "vulkan"),
    ] {
        flags.push(format!(
            "-D{name}={}",
            if backend == selected { "ON" } else { "OFF" }
        ));
    }
    flags
}

pub(super) fn optimal_jobs() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let memory = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|contents| {
            contents.lines().find_map(|line| {
                line.strip_prefix("MemAvailable:")
                    .and_then(|value| value.split_whitespace().next()?.parse::<usize>().ok())
            })
        })
        .map(|kb| kb / 1024);
    jobs_for_resources(cores, memory)
}

pub(super) fn jobs_for_resources(cores: usize, memory_mb: Option<usize>) -> usize {
    let cpu_jobs = cores.saturating_sub(1).max(1);
    let memory_jobs = memory_mb
        .map_or(2, |mb| mb.saturating_sub(2048) / 1500)
        .max(1);
    cpu_jobs.min(memory_jobs).min(16)
}

pub(super) fn parse_build_progress(line: &str) -> Option<u8> {
    let bracket = line.split_once('[')?.1.split_once(']')?.0.trim();
    if let Some(percent) = bracket.strip_suffix('%') {
        return percent
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|value| *value <= 100);
    }
    let (current, total) = bracket.split_once('/')?;
    let current = current.trim().parse::<u64>().ok()?;
    let total = total.trim().parse::<u64>().ok()?;
    (total > 0).then(|| {
        current
            .saturating_mul(100)
            .checked_div(total)
            .unwrap_or(0)
            .min(100) as u8
    })
}
