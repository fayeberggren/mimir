use super::MAX_MESSAGE_BYTES;
use futures_util::{Stream, StreamExt, stream::BoxStream};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, WWW_AUTHENTICATE},
};
use rmcp::{
    model::{ClientJsonRpcMessage, JsonRpcMessage, ServerJsonRpcMessage},
    transport::{
        common::http_header::{
            EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_SESSION_ID, JSON_MIME_TYPE,
        },
        streamable_http_client::{
            AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
            StreamableHttpPostResponse,
        },
    },
};
use sse_stream::{Error as SseError, Sse, SseStream};
use std::{borrow::Cow, collections::HashMap, io, sync::Arc, time::Duration};
use tokio_util::{bytes::Bytes, sync::CancellationToken};

type HttpResult<T> = Result<T, StreamableHttpError<io::Error>>;

#[derive(Clone)]
pub struct BoundedHttpClient {
    client: Client,
    cancellation: CancellationToken,
}

impl BoundedHttpClient {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(120))
                .redirect(reqwest::redirect::Policy::none())
                .pool_max_idle_per_host(0)
                .build()?,
            cancellation: CancellationToken::new(),
        })
    }

    pub fn with_cancellation_token(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    async fn send(&self, request: RequestBuilder) -> HttpResult<Response> {
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(cancelled()),
            response = request.send() => response.map_err(http_error),
        }
    }

    async fn read_body(&self, mut response: Response) -> HttpResult<Vec<u8>> {
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MESSAGE_BYTES as u64)
        {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = self.cancellation.cancelled() => return Err(cancelled()),
                chunk = response.chunk() => chunk.map_err(http_error)?,
            };
            let Some(chunk) = chunk else { return Ok(bytes) };
            if chunk.len() > MAX_MESSAGE_BYTES.saturating_sub(bytes.len()) {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
    }

    fn event_stream(
        &self,
        response: Response,
        limit: usize,
    ) -> BoxStream<'static, Result<Sse, SseError>> {
        bounded_events(
            response.bytes_stream(),
            limit.min(MAX_MESSAGE_BYTES),
            self.cancellation.clone(),
        )
    }
}

fn http_error(error: reqwest::Error) -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::other(error))
}

fn cancelled() -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::new(
        io::ErrorKind::Interrupted,
        "MCP HTTP request cancelled",
    ))
}

fn too_large() -> StreamableHttpError<io::Error> {
    StreamableHttpError::Client(io::Error::new(
        io::ErrorKind::InvalidData,
        "MCP HTTP response exceeds 8 MiB",
    ))
}

fn headers(
    mut request: RequestBuilder,
    custom: HashMap<HeaderName, HeaderValue>,
) -> HttpResult<RequestBuilder> {
    for (name, value) in custom {
        if matches!(name.as_str(), "accept" | "mcp-session-id" | "last-event-id") {
            return Err(StreamableHttpError::ReservedHeaderConflict(
                name.to_string(),
            ));
        }
        request = request.header(name, value);
    }
    Ok(request)
}

fn check_authorization(response: &Response) -> HttpResult<()> {
    let status = response.status();
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
        && let Some(challenge) = response.headers().get(WWW_AUTHENTICATE)
    {
        let challenge = challenge
            .to_str()
            .map_err(|_| {
                StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(
                    "Invalid WWW-Authenticate header",
                ))
            })?
            .to_string();
        if status == StatusCode::UNAUTHORIZED {
            return Err(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                challenge,
            )));
        }
        let scope = scope_from_challenge(&challenge);
        return Err(StreamableHttpError::InsufficientScope(
            InsufficientScopeError::new(challenge, scope),
        ));
    }
    Ok(())
}

fn scope_from_challenge(challenge: &str) -> Option<String> {
    let lower = challenge.to_ascii_lowercase();
    let start = lower.find("scope=")? + "scope=".len();
    let value = &challenge[start..];
    if let Some(quoted) = value.strip_prefix('"') {
        Some(quoted[..quoted.find('"')?].to_string())
    } else {
        let scope = value.split([',', ';', ' ', '\t']).next()?;
        (!scope.is_empty()).then(|| scope.to_string())
    }
}

fn content_type(response: &Response) -> Option<String> {
    response
        .headers()
        .get(CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

fn session_id(response: &Response) -> HttpResult<Option<String>> {
    response
        .headers()
        .get(HEADER_SESSION_ID)
        .map(|value| {
            value.to_str().map(str::to_owned).map_err(|_| {
                StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(
                    "Invalid MCP session header",
                ))
            })
        })
        .transpose()
}

fn response_preview(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(256)]).into_owned()
}

impl StreamableHttpClient for BoundedHttpClient {
    type Error = io::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<StreamableHttpPostResponse> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            MAX_MESSAGE_BYTES,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> HttpResult<StreamableHttpPostResponse> {
        let mut request = headers(
            self.client
                .post(uri.as_ref())
                .header(ACCEPT, "application/json, text/event-stream"),
            custom_headers,
        )?;
        if let Some(auth) = auth_header {
            request = request.bearer_auth(auth);
        }
        if let Some(session) = &session {
            request = request.header(HEADER_SESSION_ID, session.as_ref());
        }
        let response = self.send(request.json(&message)).await?;
        check_authorization(&response)?;
        let status = response.status();
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session.is_some() {
            return Err(StreamableHttpError::SessionExpired);
        }
        let session = session_id(&response)?;
        let kind = content_type(&response);
        let requires_response = matches!(message, ClientJsonRpcMessage::Request(_));
        if status.is_success() && !requires_response && response.content_length() == Some(0) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if !status.is_success() {
            let body = self.read_body(response).await?;
            if kind
                .as_deref()
                .is_some_and(|kind| kind.starts_with(JSON_MIME_TYPE))
                && let Ok(message @ JsonRpcMessage::Error(_)) =
                    serde_json::from_slice::<ServerJsonRpcMessage>(&body)
            {
                return Ok(StreamableHttpPostResponse::Json(message, session));
            }
            return Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("HTTP {status}: {}", response_preview(&body)),
            )));
        }
        match kind.as_deref() {
            Some(kind) if kind.starts_with(EVENT_STREAM_MIME_TYPE) => {
                Ok(StreamableHttpPostResponse::Sse(
                    self.event_stream(response, max_sse_event_size),
                    session,
                ))
            }
            Some(kind) if kind.starts_with(JSON_MIME_TYPE) => {
                let body = self.read_body(response).await?;
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(message) => Ok(StreamableHttpPostResponse::Json(message, session)),
                    Err(_) if !requires_response => Ok(StreamableHttpPostResponse::Accepted),
                    Err(error) => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                        format!(
                            "Invalid MCP JSON response: {error}: {}",
                            response_preview(&body)
                        ),
                    ))),
                }
            }
            _ => Err(StreamableHttpError::UnexpectedContentType(kind)),
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<BoxStream<'static, Result<Sse, SseError>>> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            MAX_MESSAGE_BYTES,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> HttpResult<BoxStream<'static, Result<Sse, SseError>>> {
        let mut request = headers(
            self.client
                .get(uri.as_ref())
                .header(ACCEPT, "application/json, text/event-stream"),
            custom_headers,
        )?;
        if let Some(session) = session_id {
            request = request.header(HEADER_SESSION_ID, session.as_ref());
        }
        if let Some(event) = last_event_id {
            request = request.header(HEADER_LAST_EVENT_ID, event);
        }
        if let Some(auth) = auth_header {
            request = request.bearer_auth(auth);
        }
        let response = self.send(request).await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        check_authorization(&response)?;
        let status = response.status();
        let kind = content_type(&response);
        if !status.is_success() {
            let body = self.read_body(response).await?;
            return Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("HTTP {status}: {}", response_preview(&body)),
            )));
        }
        if !kind
            .as_deref()
            .is_some_and(|kind| kind.starts_with(EVENT_STREAM_MIME_TYPE))
        {
            return Err(StreamableHttpError::UnexpectedContentType(kind));
        }
        Ok(self.event_stream(response, max_sse_event_size))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> HttpResult<()> {
        let mut request = headers(
            self.client
                .delete(uri.as_ref())
                .header(HEADER_SESSION_ID, session_id.as_ref()),
            custom_headers,
        )?;
        if let Some(auth) = auth_header {
            request = request.bearer_auth(auth);
        }
        let response = self.send(request).await?;
        if response.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(());
        }
        check_authorization(&response)?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = self.read_body(response).await?;
        Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
            format!("HTTP {status}: {}", response_preview(&body)),
        )))
    }
}

#[derive(Default)]
struct EventLimit {
    retained: usize,
    line: usize,
    comment: bool,
    previous_cr: bool,
}

impl EventLimit {
    fn observe(&mut self, chunk: &[u8], limit: usize) -> io::Result<()> {
        for &byte in chunk {
            if self.previous_cr {
                self.previous_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if matches!(byte, b'\r' | b'\n') {
                if self.line == 0 {
                    self.retained = 0;
                } else if !self.comment {
                    self.retained = self.retained.saturating_add(self.line).saturating_add(1);
                }
                self.line = 0;
                self.comment = false;
                self.previous_cr = byte == b'\r';
            } else {
                if self.line == 0 {
                    self.comment = byte == b':';
                }
                self.line = self.line.saturating_add(1);
            }
            if self.line > limit
                || (!self.comment && self.retained.saturating_add(self.line) > limit)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MCP SSE event exceeds {limit} bytes"),
                ));
            }
        }
        Ok(())
    }
}

fn bounded_events<S, E>(
    source: S,
    limit: usize,
    cancellation: CancellationToken,
) -> BoxStream<'static, Result<Sse, SseError>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let bytes: BoxStream<'static, Result<Bytes, io::Error>> = async_stream::try_stream! {
        futures_util::pin_mut!(source);
        let mut size = EventLimit::default();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                chunk = source.next() => chunk,
            };
            let Some(chunk) = chunk else { break };
            let chunk = chunk.map_err(io::Error::other)?;
            size.observe(&chunk, limit)?;
            yield chunk;
        }
    }
    .boxed();
    SseStream::from_bytes_stream(bytes).boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_limit_counts_split_crlf_and_resets_only_at_blank_lines() {
        let mut size = EventLimit::default();
        size.observe(b"data: x\r", 8).unwrap();
        size.observe(b"\n:ok\r\n", 8).unwrap();
        assert!(size.observe(b"data: y", 8).is_err());
        let mut size = EventLimit::default();
        size.observe(b"data: x\r\n\r", 8).unwrap();
        size.observe(b"\ndata: y\n\n", 8).unwrap();
    }

    #[tokio::test]
    async fn official_sse_parser_handles_fragmentation_and_bounded_errors() {
        let source = futures_util::stream::iter([
            Ok::<_, io::Error>(Bytes::from_static(b"data: one\r")),
            Ok(Bytes::from_static(b"\ndata: two\r\n\r\n")),
        ]);
        let mut events = bounded_events(source, 32, CancellationToken::new());
        assert_eq!(
            events.next().await.unwrap().unwrap().data.as_deref(),
            Some("one\ntwo")
        );
        assert!(events.next().await.is_none());
        let source =
            futures_util::stream::iter([Ok::<_, io::Error>(Bytes::from_static(b"data: too long"))]);
        let mut events = bounded_events(source, 8, CancellationToken::new());
        assert!(events.next().await.unwrap().is_err());
    }

    #[tokio::test]
    async fn cancelled_sse_source_does_not_wait_for_the_peer() {
        let token = CancellationToken::new();
        let mut events = bounded_events(
            futures_util::stream::pending::<Result<Bytes, io::Error>>(),
            8,
            token.clone(),
        );
        token.cancel();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), events.next())
                .await
                .unwrap()
                .is_none()
        );
    }
}
