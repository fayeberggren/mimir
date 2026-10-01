use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use mimir::Paths;
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn paths(root: &Path) -> Paths {
    let data = root.join("data");
    Paths {
        exec_dir: root.into(),
        data_dir: data.clone(),
        libs_dir: data.join("libs"),
        logs_dir: data.join("logs"),
        build_cache_dir: data.join("build-cache"),
        models_dir: data.join("models"),
        settings_path: data.join("settings.json"),
        mcp_config_path: data.join("mcp.json"),
        tooling_config_path: data.join("tooling.json"),
        system_toolpacks_dir: root.join("toolpacks"),
        user_toolpacks_dir: data.join("toolpacks"),
    }
}
async fn request(
    app: &axum::Router,
    method: Method,
    path: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("Origin", "http://127.0.0.1:8080")
        .header("Content-Type", "application/json");
    if !token.is_empty() {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn browser_auth_encrypted_chats_settings_and_stop_remain_compatible() {
    let directory = tempfile::tempdir().unwrap();
    let state = mimir::initialize(paths(directory.path()), CancellationToken::new())
        .await
        .unwrap();
    let app = mimir::router(state.clone());
    assert_eq!(
        request(&app, Method::GET, "/api/config/settings", "", Value::Null)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, setup) = request(
        &app,
        Method::POST,
        "/api/auth/setup",
        "",
        json!({"password":"test password"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{setup}");
    let token = setup["sessionToken"].as_str().unwrap();
    let (status, lifecycle) = request(
        &app,
        Method::GET,
        "/api/app/backend/status",
        token,
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(lifecycle["running"], true);
    assert_eq!(lifecycle["routerReady"], false);
    assert!(lifecycle["routerBackend"].is_string());
    assert_eq!(lifecycle["routerLoadedModels"], 0);
    let (status, unknown) =
        request(&app, Method::GET, "/api/does-not-exist", token, Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(unknown["error"].is_string());
    let (status, settings) = request(
        &app,
        Method::PUT,
        "/api/config/settings",
        token,
        json!({"temperature":0,"llamacppTag":"v0.5.0"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{settings}");
    assert_eq!(settings["temperature"], 0);
    assert_eq!(
        request(
            &app,
            Method::PUT,
            "/api/config/settings",
            token,
            json!({"llamacppTag":"master"})
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let chat = json!({"id":"browser-test","title":"Preserve me","graph":{"nodes":{"u":{"id":"u","role":"user","content":"hello","parentId":null,"children":[]}},"rootId":"u","selections":{}},"updatedAt":1,"createdAt":1});
    let (status, saved) = request(&app, Method::PUT, "/api/chats/browser-test", token, chat).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, loaded) = request(
        &app,
        Method::GET,
        "/api/chats/browser-test",
        token,
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{loaded}");
    assert_eq!(loaded["graph"]["nodes"]["u"]["content"], "hello");
    let index: Value = serde_json::from_slice(
        &std::fs::read(state.paths.data_dir.join("chats/index.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(index["_enc"], true);
    let response = request(
        &app,
        Method::POST,
        "/api/app/backend/stop",
        token,
        json!({}),
    )
    .await;
    assert_eq!(response.0, StatusCode::OK, "{}", response.1);
    assert!(state.shutdown.is_cancelled());
    mimir::shutdown(&state).await;
}

#[tokio::test]
async fn protected_routes_reject_foreign_origins_and_unknown_apis_are_json_404() {
    let directory = tempfile::tempdir().unwrap();
    let state = mimir::initialize(paths(directory.path()), CancellationToken::new())
        .await
        .unwrap();
    let app = mimir::router(state.clone());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/auth")
                .header("Origin", "https://example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("content-security-policy"));
    mimir::shutdown(&state).await;
}
