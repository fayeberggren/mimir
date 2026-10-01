use crate::http::ApiError;
use axum::{
    body::Body,
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use include_dir::{Dir, include_dir};

static FRONTEND: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../frontend");

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or_default() {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "xpi" => "application/x-xpinstall",
        _ => "application/octet-stream",
    }
}
pub(super) async fn frontend(uri: Uri, method: Method) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") || path == "mcp" {
        return ApiError::not_found("Route not found").into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = if path.is_empty() { "index.html" } else { path };
    let file = FRONTEND.get_file(path).or_else(|| {
        if !path.contains('.') {
            FRONTEND.get_file("index.html")
        } else {
            None
        }
    });
    match file {
        Some(file) => {
            let body = if method == Method::HEAD {
                Body::empty()
            } else {
                Body::from(file.contents())
            };
            Response::builder()
                .header("Content-Type", mime(&file.path().to_string_lossy()))
                .body(body)
                .unwrap()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
