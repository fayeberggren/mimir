use super::commands::{jobs_for_resources, parse_build_progress};
use super::{
    BackendBuilder, BuildRecord, LLAMA_VERSION, cmake_flags, install_staged, is_official_version,
    recover_install, server_name, stage_runtime,
};
use std::{sync::Arc, time::Duration};
use tokio::{fs, process::Command, sync::Mutex};
use tokio_util::sync::CancellationToken;

#[test]
fn release_tags_reject_snapshots_and_path_injection() {
    for version in ["v0.5.0", "v1.0.1"] {
        assert!(is_official_version(version));
    }
    for version in [
        "b10330",
        "master",
        "v0.5.0-dev",
        "v0.5",
        "v0.5.0/../",
        "v0.5.0$(true)",
    ] {
        assert!(!is_official_version(version), "accepted {version}");
    }
}

#[test]
fn compilation_parallelism_respects_small_hosts() {
    assert_eq!(jobs_for_resources(1, Some(512)), 1);
    assert_eq!(jobs_for_resources(32, Some(3000)), 1);
    assert_eq!(jobs_for_resources(64, Some(64 * 1024)), 16);
}

#[test]
fn progress_accepts_make_and_ninja_without_overflow() {
    assert_eq!(parse_build_progress("[ 41%] Compiling"), Some(41));
    assert_eq!(parse_build_progress("[2/8] Compiling"), Some(25));
    assert_eq!(parse_build_progress("[0/0] Compiling"), None);
    assert_eq!(
        parse_build_progress("[18446744073709551615/1] Compiling"),
        Some(100)
    );
    assert_eq!(parse_build_progress("[download 2% complete]"), None);
}

#[tokio::test]
async fn interrupted_install_restores_previous_runtime() {
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("cpu");
    let backup = root.path().join(".cpu.backup");
    fs::create_dir(&backup).await.unwrap();
    fs::write(backup.join(server_name()), b"previous")
        .await
        .unwrap();
    recover_install(&output, &backup).await.unwrap();
    assert_eq!(
        fs::read(output.join(server_name())).await.unwrap(),
        b"previous"
    );
    recover_install(&output, &backup).await.unwrap();
    assert!(output.exists());
}

#[tokio::test]
async fn failed_install_keeps_existing_runtime() {
    let root = tempfile::tempdir().unwrap();
    let output = root.path().join("cpu");
    let backup = root.path().join(".cpu.backup");
    let staging = root.path().join(".cpu.install");
    fs::create_dir(&output).await.unwrap();
    fs::write(output.join(server_name()), b"previous")
        .await
        .unwrap();
    assert!(install_staged(&staging, &output, &backup).await.is_err());
    assert_eq!(
        fs::read(output.join(server_name())).await.unwrap(),
        b"previous"
    );
    assert!(!backup.exists());
}

#[tokio::test]
async fn staging_keeps_versioned_shared_libraries() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("bin");
    let staging = root.path().join("install");
    fs::create_dir(&source).await.unwrap();
    fs::create_dir(&staging).await.unwrap();
    fs::write(source.join(server_name()), b"server")
        .await
        .unwrap();
    fs::write(source.join("libllama.so.0.5.0"), b"library")
        .await
        .unwrap();
    stage_runtime(&source, &staging, LLAMA_VERSION)
        .await
        .unwrap();
    assert_eq!(
        fs::read(staging.join("libllama.so.0.5.0")).await.unwrap(),
        b"library"
    );
    assert_eq!(
        fs::read_to_string(staging.join(".mimir-version"))
            .await
            .unwrap(),
        LLAMA_VERSION
    );
}

#[test]
fn official_build_flags_use_current_hip_option() {
    let flags = cmake_flags("rocm");
    assert!(flags.iter().any(|flag| flag == "-DLLAMA_BUILD_IS_DEV=OFF"));
    assert!(flags.iter().any(|flag| flag == "-DGGML_HIP=ON"));
    assert!(!flags.iter().any(|flag| flag.contains("HIPBLAS")));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelling_build_command_stops_compiler_process_group() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("build.log");
    let cancel = CancellationToken::new();
    let builder = Arc::new(BackendBuilder {
        libs_dir: root.path().join("libs"),
        cache_dir: root.path().join("cache"),
        logs_dir: root.path().join("logs"),
        client: reqwest::Client::new(),
        record: Mutex::new(BuildRecord::default()),
        worker: Mutex::new(None),
        shutdown: cancel.clone(),
    });
    let worker_log = log.clone();
    let worker = tokio::spawn(async move {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & echo child=$!; wait"]);
        builder.run_command(command, &worker_log, false).await
    });
    let child_pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let contents = fs::read_to_string(&log).await.unwrap_or_default();
            if let Some(pid) = contents
                .lines()
                .find_map(|line| line.strip_prefix("child=")?.parse::<u32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let status = fs::read_to_string(format!("/proc/{child_pid}/status")).await;
            if status.is_err()
                || status.is_ok_and(|status| {
                    status
                        .lines()
                        .any(|line| line.starts_with("State:") && line.contains('Z'))
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
