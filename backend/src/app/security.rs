use crate::{AppState, http::ApiError};
use axum::{
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

fn allowed_origin(state: &AppState, origin: &str) -> bool {
    state
        .frontend_origins
        .iter()
        .any(|allowed| allowed == origin)
}
pub(super) fn origin_from_url(value: &str) -> Option<String> {
    reqwest::Url::parse(value)
        .ok()
        .map(|url| url.origin().ascii_serialization())
}
pub(super) async fn security(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let protected = path.starts_with("/api/") || path == "/mcp" || path.starts_with("/mcp/");
    let origin = request
        .headers()
        .get("Origin")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let frontend_allowed = if let Some(origin) = &origin {
        allowed_origin(&state, origin)
    } else {
        request
            .headers()
            .get("Referer")
            .and_then(|v| v.to_str().ok())
            .and_then(origin_from_url)
            .is_some_and(|origin| allowed_origin(&state, &origin))
    };
    let origin_allowed = if path == "/mcp" {
        origin
            .as_ref()
            .is_none_or(|origin| allowed_origin(&state, origin))
    } else {
        frontend_allowed
    };
    let public = matches!(
        path,
        "/api/auth" | "/api/auth/setup" | "/api/auth/login" | "/api/auth/validate"
    );
    let mut response = if protected && state.shutdown.is_cancelled() {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "Application is closing").into_response()
    } else if protected && !origin_allowed {
        ApiError::new(StatusCode::FORBIDDEN, "Blocked by frontend origin policy").into_response()
    } else if request.method() == Method::OPTIONS {
        StatusCode::OK.into_response()
    } else {
        if protected && !public {
            if request.headers().get("Authorization").is_none()
                && let Some(token) = request
                    .uri()
                    .query()
                    .and_then(|query| {
                        reqwest::Url::parse(&format!("http://localhost/?{query}")).ok()
                    })
                    .and_then(|url| {
                        url.query_pairs()
                            .find(|(key, _)| key == "token")
                            .map(|(_, value)| value.into_owned())
                    })
                && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}"))
            {
                request.headers_mut().insert("Authorization", value);
            }
            if let Err(error) = state.auth.require_session(request.headers()) {
                return add_headers(error.into_response(), origin.as_deref(), &state);
            }
        }
        next.run(request).await
    };
    response = add_headers(response, origin.as_deref(), &state);
    response
}
fn add_headers(mut response: Response, origin: Option<&str>, state: &AppState) -> Response {
    let headers = response.headers_mut();
    for (name, value) in [
        ("X-Frame-Options", "DENY"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "strict-origin-when-cross-origin"),
        (
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval' https://cdn.jsdelivr.net; style-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; img-src 'self' data: blob: https:; font-src 'self' https://cdn.jsdelivr.net; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
        ),
        (
            "Access-Control-Allow-Methods",
            "GET, POST, PUT, DELETE, OPTIONS",
        ),
        (
            "Access-Control-Allow-Headers",
            "Authorization, Content-Type, MCP-Protocol-Version, Mcp-Method, Mcp-Name, X-Chunk-Offset, X-Panel-Reauth-Token",
        ),
        ("Access-Control-Max-Age", "86400"),
    ] {
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_static(value),
        );
    }
    if let Some(origin) = origin.filter(|origin| allowed_origin(state, origin))
        && let Ok(value) = HeaderValue::from_str(origin)
    {
        headers.insert("Access-Control-Allow-Origin", value);
        headers.insert("Vary", HeaderValue::from_static("Origin"));
    }
    response
}
