#![cfg(unix)]

use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::json;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    process::{Child, Command},
    time::{sleep, timeout},
};

fn start(data: &Path, port: u16) -> Child {
    std::fs::create_dir_all(data).unwrap();
    std::fs::write(
        data.join("settings.json"),
        serde_json::to_vec(&json!({
            "host": "127.0.0.1", "port": port
        }))
        .unwrap(),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_mimir"))
        .env("MIMIR_DATA_DIR", data)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn available_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn ready(child: &mut Child, port: u16) {
    timeout(Duration::from_secs(10), async {
        loop {
            assert!(
                child.try_wait().unwrap().is_none(),
                "backend exited before serving"
            );
            if reqwest::get(format!("http://127.0.0.1:{port}/health"))
                .await
                .is_ok()
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("backend startup timed out");
}

#[tokio::test]
async fn process_closes_cleanly_on_interrupt_and_termination() {
    for signal in [Signal::SIGINT, Signal::SIGTERM] {
        let root = tempfile::tempdir().unwrap();
        let port = available_port();
        let mut child = start(&root.path().join("data"), port);
        ready(&mut child, port).await;
        kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{signal}: {status}");
    }
}

#[tokio::test]
async fn failed_startup_reports_an_error_instead_of_success() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("mcp.json"), b"{broken").unwrap();
    let mut child = start(&data, available_port());
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !status.success(),
        "invalid persisted configuration must fail startup"
    );
}

#[tokio::test]
async fn occupied_listening_port_fails_and_cleans_up() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut child = start(
        &root.path().join("data"),
        listener.local_addr().unwrap().port(),
    );
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !status.success(),
        "binding an occupied port must fail startup"
    );
}

#[tokio::test]
async fn settings_and_mcp_reload_while_legacy_tooling_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let legacy = data.join("tooling.json");
    std::fs::write(&legacy, b"{broken").unwrap();
    let port = available_port();
    let mut child = start(&data, port);
    ready(&mut child, port).await;
    assert_eq!(std::fs::read(&legacy).unwrap(), b"{broken");
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let setup: serde_json::Value = client
        .post(format!("{base}/api/auth/setup"))
        .header("Origin", &base)
        .json(&json!({"password":"reload-test-password"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = setup["sessionToken"].as_str().unwrap();
    sleep(Duration::from_millis(1100)).await;
    std::fs::write(
        data.join("settings.json"),
        serde_json::to_vec(&json!({
            "host":"127.0.0.1", "port":port, "temperature":0
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(&legacy, br#"{"disabledPackIds":["calculator"]}"#).unwrap();
    std::fs::write(
        data.join("mcp.json"),
        serde_json::to_vec(&json!({"mcpServers":{
            "Disabled fixture":{"command":"/bin/sh","args":["-c","exit 91"],"disabled":true}
        }}))
        .unwrap(),
    )
    .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let settings: serde_json::Value = client
                .get(format!("{base}/api/config/settings"))
                .header("Origin", &base)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let inventory: serde_json::Value = client
                .get(format!("{base}/api/mcp/servers"))
                .header("Origin", &base)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let servers = inventory["servers"].as_array().unwrap();
            let reloaded = servers.iter().any(|server| {
                server["id"] == "Disabled fixture"
                    && server["disabled"] == true
                    && server["available"] == false
                    && server["tools"] == json!([])
                    && server.get("error").is_none()
            });
            if settings["temperature"] == 0 && reloaded {
                let builtin = servers
                    .iter()
                    .find(|server| server["id"] == "builtin")
                    .unwrap();
                assert_eq!(builtin["available"], true);
                assert!(
                    builtin["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == "calculate")
                );
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("external configuration was not applied");
    assert_eq!(
        std::fs::read(&legacy).unwrap(),
        br#"{"disabledPackIds":["calculator"]}"#
    );
    kill(Pid::from_raw(child.id().unwrap() as i32), Signal::SIGTERM).unwrap();
    assert!(
        timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
