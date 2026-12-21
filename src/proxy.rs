use axum::{
    body::{Body, to_bytes},
    extract::ws::{CloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade, close_code},
    http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header},
};
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, error, info, warn};

use super::{
    adapters::{
        AdapterError, RequestAdapter, ResponseAdapter, SseDecoder, SseEvent, StreamAdapter,
        StreamState, anthropic::AnthropicAdapter, openai_chat::OpenAiChatAdapter,
        openai_responses::OpenAiResponsesAdapter,
    },
    auth, codex,
    config::{Protocol, ProviderConfig, UpstreamConfig},
    lb,
    model::{LLMRequest, LLMResponse},
    models, openrouter,
    protocol::{
        InputFormat, UpstreamFormat, WebTool, detect_route, endpoint_for_input, is_transparent,
        upstream_for_input,
    },
    redact,
    server::AppState,
};

pub(crate) const MAX_JSON_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound on concurrently relayed WebSocket sessions. Each session pins
/// two sockets and a task, so an unbounded count is a cheap denial of service.
pub(crate) const MAX_WEBSOCKET_CONNECTIONS: usize = 128;
/// A session that carries no frame in either direction for this long is closed
/// so a client cannot pin resources by simply staying silent.
const WEBSOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;
const RESPONSE_MODE_HEADER: &str = "x-llmapi-response-mode";
/// Cap OpenRouter lookups per catalog request so a large upstream catalog
/// cannot turn `/models` into a multi-minute request.
const MAX_EXTERNAL_LOOKUPS: usize = 32;
/// Overall budget for enriching a catalog from OpenRouter. Enrichment is
/// best-effort: a slow third party must not stall the response.
const EXTERNAL_LOOKUP_BUDGET: Duration = Duration::from_secs(6);

/// How an upstream response becomes a client response.
enum ResponseMode {
    Models {
        codex_client: bool,
        allow_etag: bool,
        catalog: models::CatalogOptions,
    },
    /// Transparent same-protocol passthrough.
    Raw,
    /// Converted request with the original upstream response returned as-is.
    RawUpstream,
    Converted {
        input: InputFormat,
        upstream: UpstreamFormat,
    },
    Codex {
        input: InputFormat,
        stream: bool,
    },
}

/// Everything needed to send one attempt to a concrete upstream.
struct RequestPlan {
    protocol: Protocol,
    method: Method,
    url: String,
    query: Option<String>,
    api_key: Option<String>,
    client_headers: HeaderMap,
    derived_headers: HeaderMap,
    body: Bytes,
    mode: ResponseMode,
    conditional: bool,
    /// LB attempts disable redirects so one member attempt equals one request.
    follow_redirects: bool,
}

enum SendError {
    Timeout,
    Request(reqwest::Error),
    Discovery(String),
}

enum Attempt {
    Response(Response<Body>),
    /// The member cannot serve this request (transport, credentials, …).
    Switch(String),
    /// The member rejected the request itself (for example a disallowed model).
    Rejected(String),
}

enum LbRequest<'a> {
    Models {
        query: Option<&'a str>,
        codex_client: bool,
    },
    Tool {
        tool: WebTool,
        query: Option<&'a str>,
        body: Bytes,
    },
    Model {
        method: Method,
        query: Option<&'a str>,
        input: InputFormat,
        body: Bytes,
        upstream_raw: bool,
    },
}

impl LbRequest<'_> {
    fn input(&self) -> InputFormat {
        match self {
            Self::Models { .. } => InputFormat::Models,
            Self::Tool { tool, .. } => InputFormat::Tool(*tool),
            Self::Model { input, .. } => *input,
        }
    }
}

pub async fn handle(
    state: AppState,
    headers: HeaderMap,
    request: axum::http::Request<Body>,
) -> Response<Body> {
    handle_with_websocket(state, headers, request, None).await
}

pub async fn handle_with_websocket(
    state: AppState,
    headers: HeaderMap,
    request: axum::http::Request<Body>,
    websocket: Option<WebSocketUpgrade>,
) -> Response<Body> {
    let upstream_raw = wants_upstream_raw(request.uri(), &headers);
    let query = request.uri().query().map(ToString::to_string);
    let method = request.method().clone();
    let request_path = request.uri().path().to_string();
    let Some(route) = detect_route(&request_path) else {
        return response(
            StatusCode::NOT_FOUND,
            Bytes::from("unknown llmapi route"),
            "text/plain",
        );
    };
    if let Some(websocket) = websocket {
        if route.input != InputFormat::OpenAiResponses {
            return protocol_error_response(
                &route.input,
                StatusCode::METHOD_NOT_ALLOWED,
                "WebSocket is supported only for the Responses endpoint",
                "invalid_request_error",
            );
        }
        let (name, provider) = match state.config.route_provider(route.provider.as_deref()) {
            Ok((name, provider)) => (name.to_owned(), provider),
            Err(err) => {
                return protocol_error_response(
                    &route.input,
                    StatusCode::NOT_FOUND,
                    &err.to_string(),
                    "invalid_request_error",
                );
            }
        };
        let Some(upstream) = provider.as_upstream() else {
            return protocol_error_response(
                &route.input,
                StatusCode::BAD_REQUEST,
                "load balancer providers do not support WebSocket connections",
                "invalid_request_error",
            );
        };
        let (protocol, base_url) = endpoint_for_input(upstream, route.input);
        if !matches!(protocol, Protocol::OpenAiResponses | Protocol::Llmapi) {
            return protocol_error_response(
                &route.input,
                StatusCode::BAD_REQUEST,
                "WebSocket requires an openai-responses or llmapi provider",
                "invalid_request_error",
            );
        }
        let upstream = UpstreamConfig {
            protocol,
            base_url: base_url.to_owned(),
            ..upstream.clone()
        };
        let query = request.uri().query().map(ToString::to_string);
        let Ok(permit) = Arc::clone(&state.ws_permits).try_acquire_owned() else {
            return protocol_error_response(
                &route.input,
                StatusCode::SERVICE_UNAVAILABLE,
                "too many concurrent WebSocket sessions",
                "api_error",
            );
        };
        return websocket.on_upgrade(move |socket| {
            // Held for the lifetime of the session; dropping the future (or the
            // session ending) releases the slot.
            let _permit = permit;
            proxy_websocket(state, name, headers, upstream, query, socket)
        });
    }
    let expected_method = if route.input == InputFormat::Models {
        Method::GET
    } else {
        Method::POST
    };
    if method != expected_method {
        return protocol_error_response(
            &route.input,
            StatusCode::METHOD_NOT_ALLOWED,
            if expected_method == Method::GET {
                "llmapi models endpoint requires GET"
            } else {
                "llmapi endpoints require POST"
            },
            "invalid_request_error",
        );
    }
    let (provider_name, provider) = match state.config.route_provider(route.provider.as_deref()) {
        Ok((name, provider)) => (name.to_owned(), provider),
        Err(err) => {
            return protocol_error_response(
                &route.input,
                StatusCode::NOT_FOUND,
                &err.to_string(),
                "invalid_request_error",
            );
        }
    };
    let input = route.input;

    if input == InputFormat::Models {
        let codex_client = models::is_codex_client(&headers, query.as_deref());
        if let Some(lb_config) = provider.as_lb() {
            let members = state
                .lb
                .candidates(&provider_name)
                .unwrap_or_else(|| lb_config.members.clone());
            return lb_dispatch(
                state,
                &provider_name,
                &members,
                &headers,
                LbRequest::Models {
                    query: query.as_deref(),
                    codex_client,
                },
            )
            .await;
        }
        let upstream = provider
            .as_upstream()
            .expect("non-lb provider resolves to an upstream");
        if upstream.protocol == Protocol::Codex && state.codex_headers.is_none() {
            return protocol_error_response(
                &input,
                StatusCode::BAD_GATEWAY,
                "Codex ChatGPT credentials are unavailable",
                "api_error",
            );
        }
        let api_key = match upstream.api_key() {
            Ok(api_key) => api_key,
            Err(err) => {
                return protocol_error_response(
                    &input,
                    StatusCode::BAD_GATEWAY,
                    &err.to_string(),
                    "api_error",
                );
            }
        };
        let plan = plan_models(
            upstream,
            api_key,
            &headers,
            query.as_deref(),
            codex_client,
            true,
            true,
        );
        return match send_plan(&state, &provider_name, &plan, None).await {
            Ok(upstream_response) => {
                build_response(plan.mode, upstream_response, &state.client).await
            }
            Err(err) => send_error_response(&input, err, None),
        };
    }

    let body = match to_bytes(request.into_body(), MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            return protocol_error_response(
                &input,
                StatusCode::BAD_REQUEST,
                &err.to_string(),
                "invalid_request_error",
            );
        }
    };

    let query = query.as_deref();
    if let Some(lb_config) = provider.as_lb() {
        let members = state
            .lb
            .candidates(&provider_name)
            .unwrap_or_else(|| lb_config.members.clone());
        let request = if let InputFormat::Tool(tool) = input {
            LbRequest::Tool { tool, query, body }
        } else {
            LbRequest::Model {
                method,
                query,
                input,
                body,
                upstream_raw,
            }
        };
        return lb_dispatch(state, &provider_name, &members, &headers, request).await;
    }

    let upstream = provider
        .as_upstream()
        .expect("non-lb provider resolves to an upstream");
    if let InputFormat::Tool(tool) = input {
        if let Err(message) = tool.check_enabled(upstream.tools) {
            return protocol_error_response(
                &input,
                StatusCode::BAD_REQUEST,
                message,
                "invalid_request_error",
            );
        }
    } else if let Err(err) = check_request_model(upstream, input, &body) {
        return protocol_error_response(
            &input,
            StatusCode::BAD_REQUEST,
            err.message(),
            "invalid_request_error",
        );
    }
    if upstream.protocol == Protocol::Codex && state.codex_headers.is_none() {
        return protocol_error_response(
            &input,
            StatusCode::BAD_GATEWAY,
            "Codex ChatGPT credentials are unavailable",
            "api_error",
        );
    }
    let api_key = match upstream.api_key() {
        Ok(api_key) => api_key,
        Err(err) => {
            return protocol_error_response(
                &input,
                StatusCode::BAD_GATEWAY,
                &err.to_string(),
                "api_error",
            );
        }
    };
    if let InputFormat::Tool(tool) = input {
        let plan = plan_native_post(
            tool.path(),
            endpoint_for_input(upstream, input),
            api_key,
            &headers,
            query,
            body,
            true,
        );
        return match send_plan(&state, &provider_name, &plan, None).await {
            Ok(response) => raw_upstream_response(response),
            Err(err) => send_error_response(&input, err, None),
        };
    }
    let body = rewrite_model_alias(upstream, &body).unwrap_or(body);
    let plan = match plan_model_request(
        upstream,
        api_key,
        ModelRequest {
            input,
            client_headers: &headers,
            method,
            query,
            body: &body,
            upstream_raw,
            follow_redirects: true,
        },
    ) {
        Ok(plan) => plan,
        Err(response) => return *response,
    };
    let upstream_response = match send_plan(&state, &provider_name, &plan, None).await {
        Ok(upstream_response) => upstream_response,
        Err(err) => return send_error_response(&input, err, None),
    };
    info!(
        target: "llmapi",
        method = %plan.method,
        url = %redact::url(upstream_response.url().as_str()),
        status = %upstream_response.status(),
        "upstream response received"
    );
    let upstream_response = if input == InputFormat::AnthropicCountTokens {
        upstream_response
    } else {
        crate::usage::observe(&state.usage, &provider_name, &body, upstream_response)
    };
    build_response(plan.mode, upstream_response, &state.client).await
}

fn send_error_response(
    input: &InputFormat,
    err: SendError,
    member: Option<&str>,
) -> Response<Body> {
    let message = match err {
        SendError::Timeout => "upstream response header timeout".to_string(),
        SendError::Request(err) => redact::transport_error(err),
        SendError::Discovery(message) => message,
    };
    match member {
        Some(member) => {
            error!(target: "llmapi", member = %member, error = %message, "upstream request failed");
        }
        None => {
            error!(target: "llmapi", error = %message, "upstream request failed");
        }
    }
    protocol_error_response(input, StatusCode::BAD_GATEWAY, &message, "api_error")
}

async fn proxy_websocket(
    state: AppState,
    name: String,
    headers: HeaderMap,
    upstream: UpstreamConfig,
    query: Option<String>,
    mut client: WebSocket,
) {
    let provider_key = match upstream.api_key() {
        Ok(key) => key,
        Err(err) => {
            let _ = client
                .send(AxumMessage::Text(format!("{{\"error\":\"{err}\"}}").into()))
                .await;
            let _ = client.close().await;
            return;
        }
    };
    let extracted = if state.config.api_key.is_none() {
        auth::extract_api_key(&headers, query.as_deref())
    } else {
        None
    };
    let mut upstream_headers = HeaderMap::new();
    auth::apply_api_key(
        &mut upstream_headers,
        upstream.protocol,
        provider_key.as_deref(),
        extracted.as_deref(),
    );
    auth::apply_protocol_headers(&mut upstream_headers, upstream.protocol, &headers);
    let discovery = state
        .discovery
        .as_ref()
        .filter(|_| upstream.protocol == Protocol::Llmapi);
    let base_url = if let Some(discovery) = discovery {
        match discovery.current(&name, &upstream).await {
            Ok(base) => base,
            Err(error) => {
                warn!(%error, "llmapi WebSocket discovery failed");
                let _ = client.close().await;
                return;
            }
        }
    } else {
        upstream.base_url.clone()
    };
    let url = websocket_url(&base_url, "/responses", query.as_deref());
    let mut upstream_request = match url.into_client_request() {
        Ok(request) => request,
        Err(err) => {
            warn!(target: "llmapi", error = %err, "invalid upstream WebSocket URL");
            let _ = client.close().await;
            return;
        }
    };
    // Keep the generated WebSocket handshake headers and layer auth on top.
    for (name, value) in &upstream_headers {
        upstream_request.headers_mut().insert(name, value.clone());
    }
    let mut connection = tokio_tungstenite::connect_async(upstream_request.clone()).await;
    if matches!(
        &connection,
        Err(tokio_tungstenite::tungstenite::Error::Io(_))
    ) && let Some(discovery) = discovery
    {
        match discovery.recover(&name, &upstream, &base_url).await {
            Ok(base) => {
                let url = websocket_url(&base, "/responses", query.as_deref());
                *upstream_request.uri_mut() = url.parse().expect("validated upstream URL");
                let authority = upstream_request
                    .uri()
                    .authority()
                    .expect("WebSocket URL has authority")
                    .as_str()
                    .to_owned();
                upstream_request.headers_mut().insert(
                    header::HOST,
                    HeaderValue::from_str(&authority).expect("validated upstream authority"),
                );
                connection = tokio_tungstenite::connect_async(upstream_request).await;
            }
            Err(error) => warn!(%error, "llmapi WebSocket recovery failed"),
        }
    }
    let (upstream_socket, _) = match connection {
        Ok(connection) => connection,
        Err(err) => {
            warn!(target: "llmapi", error = %err, "upstream WebSocket connection failed");
            let _ = client.close().await;
            return;
        }
    };
    let (mut client_sink, mut client_stream) = client.split();
    let (mut upstream_sink, mut upstream_stream) = upstream_socket.split();
    let ending = tokio::select! {
        ending = async {
            loop {
                let message = match next_frame(&mut client_stream, WEBSOCKET_IDLE_TIMEOUT).await {
                    Next::Frame(Ok(message)) => message,
                    Next::Frame(Err(_)) | Next::Ended => return End::Client { closed: false },
                    Next::Idle => return End::Idle,
                };
                let payload = match &message {
                    AxumMessage::Text(text) => Some(text.as_bytes()),
                    AxumMessage::Binary(bytes) => Some(bytes.as_ref()),
                    _ => None,
                };
                if let Some(payload) = payload
                    && websocket_requires_model_check(payload)
                    && let Err(reason) = check_request_model(&upstream, InputFormat::OpenAiResponses, payload)
                {
                    return End::Policy(reason.message());
                }
                let message = match payload
                    .filter(|payload| websocket_requires_model_check(payload))
                    .and_then(|payload| rewrite_model_alias(&upstream, payload))
                {
                    Some(rewritten) => replace_websocket_payload(message, rewritten),
                    None => message,
                };
                let closed = matches!(message, AxumMessage::Close(_));
                let Some(message) = axum_to_tungstenite(message) else {
                    return End::Client { closed: false };
                };
                if upstream_sink.send(message).await.is_err() {
                    return End::Client { closed };
                }
                if closed {
                    return End::Client { closed: true };
                }
            }
        } => ending,
        ending = async {
            loop {
                let message = match next_frame(&mut upstream_stream, WEBSOCKET_IDLE_TIMEOUT).await {
                    Next::Frame(Ok(message)) => message,
                    Next::Frame(Err(_)) | Next::Ended => return End::Upstream { closed: false },
                    Next::Idle => return End::Idle,
                };
                let closed = matches!(message, tokio_tungstenite::tungstenite::Message::Close(_));
                let Some(message) = tungstenite_to_axum(message) else {
                    return End::Upstream { closed: false };
                };
                match &message {
                    AxumMessage::Text(text) => crate::usage::websocket(&state.usage, &name, text.as_bytes()),
                    AxumMessage::Binary(bytes) => crate::usage::websocket(&state.usage, &name, bytes),
                    _ => {}
                }
                if client_sink.send(message).await.is_err() {
                    return End::Upstream { closed };
                }
                if closed {
                    return End::Upstream { closed: true };
                }
            }
        } => ending,
    };
    // Half-close whichever side is still open, so the peer observes a clean
    // WebSocket close instead of a dropped connection that outlives this task.
    let (to_client, to_upstream): (Option<Option<CloseFrame>>, Option<Option<CloseFrame>>) =
        match ending {
            End::Policy(reason) => (
                Some(Some(CloseFrame {
                    code: close_code::POLICY,
                    reason: reason.into(),
                })),
                Some(None),
            ),
            End::Idle => (
                Some(Some(CloseFrame {
                    code: close_code::AWAY,
                    reason: "websocket idle timeout".into(),
                })),
                Some(None),
            ),
            End::Client { closed } => (None, (!closed).then_some(None)),
            End::Upstream { closed } => ((!closed).then_some(None), None),
        };
    if let Some(frame) = to_client {
        let _ = client_sink.send(AxumMessage::Close(frame)).await;
    }
    if let Some(frame) = to_upstream {
        let _ = upstream_sink
            .send(tokio_tungstenite::tungstenite::Message::Close(frame.map(
                |frame| tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: frame.code.into(),
                    reason: frame.reason.to_string().into(),
                },
            )))
            .await;
    }
    let _ = client_sink.close().await;
    let _ = upstream_sink.close().await;
}

/// How one half of a relayed WebSocket session finished.
enum End {
    /// The client closed or went away; `closed` records whether its close frame
    /// was already relayed upstream.
    Client { closed: bool },
    /// The upstream closed or went away; `closed` records whether its close
    /// frame was already relayed to the client.
    Upstream { closed: bool },
    /// The model allowlist rejected a client frame.
    Policy(&'static str),
    /// Neither side sent a frame for `WEBSOCKET_IDLE_TIMEOUT`.
    Idle,
}

/// Result of waiting for one frame: a frame, a silent peer, or a closed stream.
enum Next<T> {
    Frame(T),
    Idle,
    Ended,
}

/// Wait for the next frame, giving up after `idle` so a silent peer cannot pin
/// a relay task (and its connection slot) forever.
async fn next_frame<S>(stream: &mut S, idle: Duration) -> Next<S::Item>
where
    S: futures_util::Stream + Unpin,
{
    match tokio::time::timeout(idle, stream.next()).await {
        Ok(Some(frame)) => Next::Frame(frame),
        Ok(None) => Next::Ended,
        Err(_) => Next::Idle,
    }
}

/// Why a per-provider model allowlist check failed.
#[derive(Debug)]
enum ModelCheckError {
    /// The body is not an object with a string `model`: a client error, and
    /// never recoverable by retrying on another member.
    InvalidRequest(&'static str),
    /// The model is not allowed by this member: another member may allow it.
    NotAllowed(&'static str),
}

impl ModelCheckError {
    fn message(&self) -> &'static str {
        match self {
            Self::InvalidRequest(message) | Self::NotAllowed(message) => message,
        }
    }
}

/// Rewrite a client-facing model alias to the upstream model ID configured for
/// the provider. Returns `None` when the body names no configured alias.
fn rewrite_model_alias(upstream: &UpstreamConfig, body: &[u8]) -> Option<Bytes> {
    if upstream.model_aliases.is_empty() {
        return None;
    }
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let target = {
        let model = value.get("model")?.as_str()?;
        upstream.model_aliases.get(model)?.clone()
    };
    value
        .as_object_mut()?
        .insert("model".into(), Value::String(target));
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

fn check_request_model(
    upstream: &UpstreamConfig,
    input: InputFormat,
    body: &[u8],
) -> Result<(), ModelCheckError> {
    if input == InputFormat::AnthropicCountTokens
        && !matches!(
            endpoint_for_input(upstream, input).0,
            Protocol::Anthropic | Protocol::Llmapi
        )
    {
        return Err(ModelCheckError::NotAllowed(
            "count_tokens requires an Anthropic Messages or llmapi provider",
        ));
    }
    if upstream.models.is_empty() {
        return Ok(());
    }

    #[derive(serde::Deserialize)]
    struct RequestModel {
        model: String,
    }

    let request = serde_json::from_slice::<RequestModel>(body)
        .map_err(|_| ModelCheckError::InvalidRequest("request requires a valid model"))?;
    if !upstream.allows_model(&request.model) {
        return Err(ModelCheckError::NotAllowed(
            "model is not allowed by this provider",
        ));
    }
    Ok(())
}

/// Only the event that actually creates an upstream response carries a model.
/// Follow-up events (`conversation.item.create`, `input_text.delta`, …) must
/// pass through unchecked; otherwise an allowlisted WebSocket session dies on
/// its second frame.
fn websocket_requires_model_check(payload: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        // Not a JSON event (e.g. a binary audio frame): leave it alone.
        return false;
    };
    match value.get("type").and_then(Value::as_str) {
        Some(kind) => kind == "response.create",
        // Untyped frames only carry a model when they use the request shape;
        // control frames such as `{}` or `[]` must pass through untouched.
        None => value.get("model").and_then(Value::as_str).is_some(),
    }
}

/// Swap the payload of a WebSocket frame while keeping its text/binary kind.
fn replace_websocket_payload(message: AxumMessage, payload: Bytes) -> AxumMessage {
    match message {
        AxumMessage::Text(_) => {
            AxumMessage::Text(String::from_utf8_lossy(&payload).to_string().into())
        }
        AxumMessage::Binary(_) => AxumMessage::Binary(payload.to_vec().into()),
        other => other,
    }
}

fn axum_to_tungstenite(message: AxumMessage) -> Option<tokio_tungstenite::tungstenite::Message> {
    use tokio_tungstenite::tungstenite::Message;
    match message {
        AxumMessage::Text(text) => Some(Message::Text(text.to_string().into())),
        AxumMessage::Binary(bytes) => Some(Message::Binary(bytes.to_vec().into())),
        AxumMessage::Ping(bytes) => Some(Message::Ping(bytes.to_vec().into())),
        AxumMessage::Pong(bytes) => Some(Message::Pong(bytes.to_vec().into())),
        AxumMessage::Close(frame) => Some(Message::Close(frame.map(|frame| {
            tokio_tungstenite::tungstenite::protocol::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.to_string().into(),
            }
        }))),
    }
}

fn tungstenite_to_axum(message: tokio_tungstenite::tungstenite::Message) -> Option<AxumMessage> {
    use tokio_tungstenite::tungstenite::Message;
    match message {
        Message::Text(text) => Some(AxumMessage::Text(text.to_string().into())),
        Message::Binary(bytes) => Some(AxumMessage::Binary(bytes.to_vec().into())),
        Message::Ping(bytes) => Some(AxumMessage::Ping(bytes.to_vec().into())),
        Message::Pong(bytes) => Some(AxumMessage::Pong(bytes.to_vec().into())),
        Message::Close(frame) => Some(AxumMessage::Close(frame.map(|frame| {
            axum::extract::ws::CloseFrame {
                code: frame.code.into(),
                reason: frame.reason.to_string().into(),
            }
        }))),
        Message::Frame(_) => None,
    }
}

async fn models_response(
    upstream: reqwest::Response,
    codex_client: bool,
    allow_etag: bool,
    catalog: &models::CatalogOptions,
    client: &reqwest::Client,
) -> Response<Body> {
    let mut response = models_response_inner(upstream, codex_client, catalog, client).await;
    if !allow_etag {
        // The upstream validator does not describe this catalog.
        response.headers_mut().remove(header::ETAG);
    }
    response
}

async fn models_response_inner(
    upstream: reqwest::Response,
    codex_client: bool,
    catalog: &models::CatalogOptions,
    client: &reqwest::Client,
) -> Response<Body> {
    if !upstream.status().is_success() {
        let mut response = raw_upstream_response(upstream);
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("User-Agent"));
        return response;
    }
    let status = upstream.status();
    let headers = upstream.headers().clone();
    let body = match read_upstream_body(upstream, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            return protocol_error_response(
                &InputFormat::Models,
                StatusCode::BAD_GATEWAY,
                &err,
                "api_error",
            );
        }
    };
    let mut value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            return protocol_error_response(
                &InputFormat::Models,
                StatusCode::BAD_GATEWAY,
                &err.to_string(),
                "api_error",
            );
        }
    };
    let (desired_key, other_key) = if codex_client {
        ("models", "data")
    } else {
        ("data", "models")
    };
    let native = value.get(desired_key).and_then(Value::as_array).is_some()
        && value.get(other_key).is_none();
    let mut external = models::external_models(&value, catalog);
    external.truncate(MAX_EXTERNAL_LOOKUPS);
    let mut changed = false;
    if !external.is_empty() {
        let cards = tokio::time::timeout(EXTERNAL_LOOKUP_BUDGET, async {
            let mut cards = Vec::with_capacity(external.len());
            for batch in external.chunks(8) {
                cards.extend(
                    futures_util::future::join_all(
                        batch
                            .iter()
                            .map(|model| openrouter::lookup(client, &model.author, &model.slug)),
                    )
                    .await,
                );
            }
            cards
        })
        .await
        .unwrap_or_default();
        changed = models::apply_external_metadata(&mut value, &external, &cards);
    }
    changed |= match models::customize_catalog(&mut value, catalog) {
        Ok(changed) => changed,
        Err(err) => {
            return protocol_error_response(
                &InputFormat::Models,
                StatusCode::BAD_GATEWAY,
                err,
                "api_error",
            );
        }
    };
    // Every entry advertises a complete `cost` object, so a client can rely on
    // the field without feature detection; upstream values always win.
    changed |= models::ensure_cost(&mut value);
    if native && catalog.allowed.is_empty() && !changed && !catalog.is_customized() {
        let mut response = response(status, body, "application/json");
        copy_response_metadata_headers(&headers, response.headers_mut());
        if let Some(etag) = headers.get(header::ETAG) {
            response.headers_mut().insert(header::ETAG, etag.clone());
        }
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("User-Agent"));
        return response;
    }
    if !catalog.allowed.is_empty() {
        models::restrict_catalog(&mut value, &catalog.allowed, &catalog.aliases);
    }
    let output = match models::for_client(value, codex_client) {
        Ok(output) => output,
        Err(err) => {
            return protocol_error_response(
                &InputFormat::Models,
                StatusCode::BAD_GATEWAY,
                err,
                "api_error",
            );
        }
    };
    let mut response = response(
        status,
        Bytes::from(serde_json::to_vec(&output).unwrap()),
        "application/json",
    );
    copy_response_metadata_headers(&headers, response.headers_mut());
    // The body no longer matches the upstream representation, so its cache
    // directives (and the ETag above) must not be reused.
    response.headers_mut().remove(header::CACHE_CONTROL);
    response
        .headers_mut()
        .append(header::VARY, HeaderValue::from_static("User-Agent"));
    response
}

fn catalog_options(upstream: &UpstreamConfig) -> models::CatalogOptions {
    models::CatalogOptions {
        allowed: upstream.models.clone(),
        provider: Some(
            match upstream.protocol {
                Protocol::Codex => "openai-codex",
                Protocol::OpenAiChat | Protocol::OpenAiResponses | Protocol::Llmapi => "openai",
                Protocol::Anthropic => "anthropic",
            }
            .to_string(),
        ),
        aliases: upstream.model_aliases.clone(),
        metadata: upstream.model_metadata.clone(),
    }
}

fn plan_models(
    upstream: &UpstreamConfig,
    api_key: Option<String>,
    client_headers: &HeaderMap,
    query: Option<&str>,
    codex_client: bool,
    allow_etag: bool,
    follow_redirects: bool,
) -> RequestPlan {
    let catalog = catalog_options(upstream);
    let allow_etag = allow_etag && catalog.allowed.is_empty() && !catalog.is_customized();
    let mut url = upstream_url(&upstream.base_url, "/models", query);
    if upstream.protocol == Protocol::Codex && !has_client_version(query) {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("client_version=");
        url.push_str(codex::CLIENT_VERSION);
    }
    RequestPlan {
        protocol: upstream.protocol,
        method: Method::GET,
        url,
        query: query.map(ToString::to_string),
        api_key,
        client_headers: client_headers.clone(),
        derived_headers: HeaderMap::new(),
        body: Bytes::new(),
        mode: ResponseMode::Models {
            codex_client,
            allow_etag,
            catalog,
        },
        conditional: allow_etag,
        follow_redirects,
    }
}

fn plan_native_post(
    path: &str,
    (protocol, base_url): (Protocol, &str),
    api_key: Option<String>,
    client_headers: &HeaderMap,
    query: Option<&str>,
    body: Bytes,
    follow_redirects: bool,
) -> RequestPlan {
    let base = base_url.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    RequestPlan {
        protocol,
        method: Method::POST,
        url: upstream_url(base, path, query),
        query: query.map(ToString::to_string),
        api_key,
        client_headers: client_headers.clone(),
        derived_headers: HeaderMap::new(),
        body,
        mode: ResponseMode::Raw,
        conditional: false,
        follow_redirects,
    }
}

fn has_client_version(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| key == "client_version")
    })
}

struct ModelRequest<'a> {
    input: InputFormat,
    client_headers: &'a HeaderMap,
    method: Method,
    query: Option<&'a str>,
    body: &'a Bytes,
    upstream_raw: bool,
    follow_redirects: bool,
}

/// A request/conversion error that is returned to the client without failover.
type PlanFailure = Box<Response<Body>>;

fn plan_model_request(
    upstream: &UpstreamConfig,
    api_key: Option<String>,
    request: ModelRequest<'_>,
) -> Result<RequestPlan, PlanFailure> {
    let ModelRequest {
        input,
        client_headers,
        method,
        query,
        body,
        upstream_raw,
        follow_redirects,
    } = request;
    let (protocol, base_url) = endpoint_for_input(upstream, input);
    if input == InputFormat::AnthropicCountTokens {
        return Ok(plan_native_post(
            "/v1/messages/count_tokens",
            (protocol, base_url),
            api_key,
            client_headers,
            query,
            body.clone(),
            follow_redirects,
        ));
    }
    let (upstream_format, path) = upstream_for_input(protocol, input);
    // Anthropic SDK base URLs such as DeepSeek's /anthropic omit the version.
    let path = if protocol == Protocol::Anthropic
        && protocol != upstream.protocol
        && !base_url.ends_with("/v1")
        && !base_url.ends_with("/messages")
    {
        "/v1/messages"
    } else {
        path
    };
    let url = upstream_url(base_url, path, query);
    let make =
        |url: String, body: Bytes, derived_headers: HeaderMap, mode: ResponseMode| RequestPlan {
            protocol,
            method: method.clone(),
            url,
            query: query.map(ToString::to_string),
            api_key: api_key.clone(),
            client_headers: client_headers.clone(),
            derived_headers,
            body,
            mode,
            conditional: false,
            follow_redirects,
        };
    if protocol != Protocol::Codex && is_transparent(input, upstream_format) {
        debug!(target: "llmapi", path, "transparent proxy");
        let mut derived_headers = HeaderMap::new();
        if upstream_raw && protocol == Protocol::Llmapi {
            derived_headers.insert(
                RESPONSE_MODE_HEADER,
                HeaderValue::from_static("upstream_raw"),
            );
        }
        return Ok(make(url, body.clone(), derived_headers, ResponseMode::Raw));
    }

    debug!(target: "llmapi", ?input, ?upstream_format, "protocol adapter selected");
    let input_json: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(err) => {
            return Err(Box::new(protocol_error_response(
                &input,
                StatusCode::BAD_REQUEST,
                &err.to_string(),
                "invalid_request_error",
            )));
        }
    };
    let is_codex = protocol == Protocol::Codex;
    let client_stream = input_json["stream"].as_bool().unwrap_or(false);
    let mut upstream_json = if is_codex && input == InputFormat::OpenAiResponses {
        input_json
    } else {
        let llm_request = match input_to_llm(&input, input_json) {
            Ok(request) => request,
            Err(err) => {
                return Err(Box::new(protocol_error_response(
                    &input,
                    StatusCode::BAD_REQUEST,
                    &err.to_string(),
                    "invalid_request_error",
                )));
            }
        };
        debug!(
            target: "llmapi",
            source = ?llm_request.source,
            model = %llm_request.model,
            stream = llm_request.stream,
            messages = llm_request.messages.len(),
            tools = llm_request.tools.len(),
            "normalized LLM request"
        );
        match llm_to_upstream(upstream_format, &llm_request) {
            Ok(value) => value,
            Err(err) => {
                let (status, error_type) = if matches!(&err, AdapterError::Unsupported(_)) {
                    (StatusCode::BAD_REQUEST, "invalid_request_error")
                } else {
                    (StatusCode::BAD_GATEWAY, "api_error")
                };
                return Err(Box::new(protocol_error_response(
                    &input,
                    status,
                    &err.to_string(),
                    error_type,
                )));
            }
        }
    };
    if is_codex && let Err(err) = codex::prepare_request(&mut upstream_json) {
        return Err(Box::new(protocol_error_response(
            &input,
            StatusCode::BAD_REQUEST,
            &err.to_string(),
            "invalid_request_error",
        )));
    }

    let mut derived_headers = HeaderMap::new();
    if is_codex {
        // Use the cache key as a fallback for clients that omit session headers.
        if let Some(key) = upstream_json["prompt_cache_key"]
            .as_str()
            .and_then(|key| HeaderValue::from_str(key).ok())
        {
            for name in ["session-id", "thread-id"] {
                if !client_headers.contains_key(name) {
                    derived_headers.insert(name, key.clone());
                }
            }
        }
    }
    let mode = if upstream_raw {
        ResponseMode::RawUpstream
    } else if is_codex {
        ResponseMode::Codex {
            input,
            stream: client_stream,
        }
    } else {
        ResponseMode::Converted {
            input,
            upstream: upstream_format,
        }
    };
    Ok(make(
        url,
        Bytes::from(serde_json::to_vec(&upstream_json).unwrap()),
        derived_headers,
        mode,
    ))
}

async fn send_plan(
    state: &AppState,
    provider_name: &str,
    plan: &RequestPlan,
    timeout: Option<std::time::Duration>,
) -> Result<reqwest::Response, SendError> {
    let extracted = if state.config.api_key.is_none() {
        auth::extract_api_key(&plan.client_headers, plan.query.as_deref())
    } else {
        None
    };
    let mut headers = HeaderMap::new();
    auth::apply_api_key(
        &mut headers,
        plan.protocol,
        plan.api_key.as_deref(),
        extracted.as_deref(),
    );
    auth::apply_protocol_headers(&mut headers, plan.protocol, &plan.client_headers);
    for (name, value) in &plan.derived_headers {
        headers.insert(name.clone(), value.clone());
    }
    if plan.protocol == Protocol::Codex
        && let Some(auth) = &state.codex_headers
    {
        codex::apply_headers(&mut headers, auth, plan.method == Method::POST);
    }
    if plan.conditional
        && let Some(etag) = plan.client_headers.get(header::IF_NONE_MATCH)
    {
        headers.insert(header::IF_NONE_MATCH, etag.clone());
    }
    let client = if plan.follow_redirects {
        &state.client
    } else {
        &state.lb_client
    };
    let send = |url: String| {
        client
            .request(plan.method.clone(), url)
            .headers(headers.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(plan.body.clone())
            .send()
    };
    let attempt = async {
        let relay = state
            .discovery
            .as_ref()
            .filter(|_| plan.protocol == Protocol::Llmapi)
            .zip(
                state
                    .config
                    .providers
                    .get(provider_name)
                    .and_then(ProviderConfig::as_upstream),
            );
        let mut url = plan.url.clone();
        let base = if let Some((discovery, upstream)) = relay {
            let base = discovery
                .current(provider_name, upstream)
                .await
                .map_err(|err| SendError::Discovery(err.to_string()))?;
            url = crate::discovery::relocate(&url, &base)
                .map_err(|err| SendError::Discovery(err.to_string()))?;
            Some(base)
        } else {
            None
        };
        match send(url).await {
            Err(error) if error.is_connect() && relay.is_some() => {
                let (discovery, upstream) = relay.unwrap();
                let base = discovery
                    .recover(provider_name, upstream, base.as_deref().unwrap())
                    .await
                    .map_err(|err| SendError::Discovery(err.to_string()))?;
                let url = crate::discovery::relocate(&plan.url, &base)
                    .map_err(|err| SendError::Discovery(err.to_string()))?;
                send(url).await.map_err(SendError::Request)
            }
            result => result.map_err(SendError::Request),
        }
    };
    match timeout {
        Some(limit) => match tokio::time::timeout(limit, attempt).await {
            Ok(result) => result,
            Err(_) => Err(SendError::Timeout),
        },
        None => attempt.await,
    }
}

async fn build_response(
    mode: ResponseMode,
    upstream: reqwest::Response,
    client: &reqwest::Client,
) -> Response<Body> {
    match mode {
        ResponseMode::Models {
            codex_client,
            allow_etag,
            catalog,
        } => models_response(upstream, codex_client, allow_etag, &catalog, client).await,
        ResponseMode::Raw | ResponseMode::RawUpstream => raw_upstream_response(upstream),
        ResponseMode::Converted {
            input,
            upstream: format,
        } => convert_response_back(upstream, &input, format).await,
        ResponseMode::Codex { input, stream } => codex_response(upstream, &input, stream).await,
    }
}

async fn lb_dispatch(
    state: AppState,
    name: &str,
    members: &[String],
    client_headers: &HeaderMap,
    request: LbRequest<'_>,
) -> Response<Body> {
    let input = request.input();
    let mut failures = Vec::new();
    let mut rejected = 0usize;
    let mut rejection = None;
    for (index, member) in members.iter().enumerate() {
        match attempt_member(&state, member, client_headers, &request).await {
            Attempt::Response(response) => return response,
            Attempt::Rejected(reason) => {
                warn!(
                    target: "llmapi",
                    lb = %name,
                    member = %member,
                    attempt = index + 1,
                    reason = %reason,
                    "load balancer member rejected the request; trying next member"
                );
                rejected += 1;
                rejection = Some(reason.clone());
                failures.push(format!("{member}: {reason}"));
            }
            Attempt::Switch(reason) => {
                warn!(
                    target: "llmapi",
                    lb = %name,
                    member = %member,
                    attempt = index + 1,
                    reason = %reason,
                    "load balancer member unavailable; trying next member"
                );
                failures.push(format!("{member}: {reason}"));
            }
        }
    }
    let summary = if failures.is_empty() {
        "no members attempted".to_string()
    } else {
        failures.join("; ")
    };
    // Every member refused the request itself: that is a client error, not an
    // availability problem.
    if rejected == members.len()
        && let Some(rejection) = rejection
    {
        return protocol_error_response(
            &input,
            StatusCode::BAD_REQUEST,
            &rejection,
            "invalid_request_error",
        );
    }
    protocol_error_response(
        &input,
        StatusCode::SERVICE_UNAVAILABLE,
        &format!(
            "load balancer `{name}` has no available member after {} attempt(s): {summary}",
            members.len()
        ),
        "api_error",
    )
}

async fn attempt_member(
    state: &AppState,
    member: &str,
    client_headers: &HeaderMap,
    request: &LbRequest<'_>,
) -> Attempt {
    let Some(upstream) = state
        .config
        .providers
        .get(member)
        .and_then(ProviderConfig::as_upstream)
    else {
        return Attempt::Switch("provider is not configured".into());
    };
    if let LbRequest::Tool { tool, .. } = request
        && let Err(message) = tool.check_enabled(upstream.tools)
    {
        return Attempt::Rejected(message.into());
    }
    if let LbRequest::Model { body, input, .. } = request
        && let Err(err) = check_request_model(upstream, *input, body)
    {
        return match err {
            // A malformed body is not member-specific: fail it immediately
            // instead of replaying it against every member and reporting 503.
            ModelCheckError::InvalidRequest(message) => Attempt::Response(protocol_error_response(
                &request.input(),
                StatusCode::BAD_REQUEST,
                message,
                "invalid_request_error",
            )),
            ModelCheckError::NotAllowed(message) => Attempt::Rejected(message.into()),
        };
    }
    if upstream.protocol == Protocol::Codex && state.codex_headers.is_none() {
        return Attempt::Switch("Codex credentials are unavailable".into());
    }
    let api_key = match upstream.api_key() {
        Ok(api_key) => api_key,
        Err(err) => return Attempt::Switch(format!("credentials unavailable: {err}")),
    };
    let rewritten_body = match request {
        LbRequest::Model { body, .. } => rewrite_model_alias(upstream, body),
        LbRequest::Models { .. } | LbRequest::Tool { .. } => None,
    };
    let plan = match request {
        LbRequest::Models {
            query,
            codex_client,
        } => plan_models(
            upstream,
            api_key,
            client_headers,
            *query,
            *codex_client,
            false,
            false,
        ),
        LbRequest::Tool { tool, query, body } => plan_native_post(
            tool.path(),
            endpoint_for_input(upstream, request.input()),
            api_key,
            client_headers,
            *query,
            body.clone(),
            false,
        ),
        LbRequest::Model {
            method,
            query,
            input,
            body,
            upstream_raw,
        } => {
            let body = rewritten_body.as_ref().unwrap_or(body);
            match plan_model_request(
                upstream,
                api_key,
                ModelRequest {
                    input: *input,
                    client_headers,
                    method: method.clone(),
                    query: *query,
                    body,
                    upstream_raw: *upstream_raw,
                    follow_redirects: false,
                },
            ) {
                Ok(plan) => plan,
                // Recognized request/conversion errors are final: never replayed.
                Err(response) => return Attempt::Response(*response),
            }
        }
    };
    let timeout = state.lb_header_timeout;
    // A request whose body has already been delivered must not be replayed on a
    // different member: a generation is billable and non-idempotent. Fail over
    // on transport errors only for bodyless methods or genuine pre-request
    // (connect) failures, mirroring the discovery path in `send_plan`.
    let replayable = matches!(plan.method, Method::GET | Method::HEAD);
    let upstream_response = match send_plan(state, member, &plan, Some(timeout)).await {
        Ok(response) => response,
        Err(SendError::Timeout) if replayable => {
            return Attempt::Switch(format!(
                "response header timeout after {}ms",
                timeout.as_millis()
            ));
        }
        Err(SendError::Timeout) => {
            return Attempt::Response(protocol_error_response(
                &request.input(),
                StatusCode::GATEWAY_TIMEOUT,
                "upstream response header timeout; the request was already sent and is not replayed",
                "api_error",
            ));
        }
        Err(SendError::Request(err)) if replayable || err.is_connect() => {
            return Attempt::Switch(redact::transport_error(err));
        }
        Err(SendError::Request(err)) => {
            return Attempt::Response(protocol_error_response(
                &request.input(),
                StatusCode::BAD_GATEWAY,
                &redact::transport_error(err),
                "api_error",
            ));
        }
        Err(SendError::Discovery(message)) => return Attempt::Switch(message),
    };
    // Fetch uses 403 for a URL denied by policy. Do not replay it elsewhere.
    let status = upstream_response.status();
    if lb::is_retryable_status(status)
        && !(status == StatusCode::FORBIDDEN
            && request.input() == InputFormat::Tool(WebTool::Fetch))
    {
        return Attempt::Switch(format!("upstream status {}", upstream_response.status()));
    }
    info!(
        target: "llmapi",
        member = %member,
        method = %plan.method,
        url = %redact::url(upstream_response.url().as_str()),
        status = %upstream_response.status(),
        "load balancer member responded"
    );
    let upstream_response = match request {
        LbRequest::Model {
            input: InputFormat::AnthropicCountTokens,
            ..
        } => upstream_response,
        LbRequest::Model { body, .. } => crate::usage::observe(
            &state.usage,
            member,
            rewritten_body.as_deref().unwrap_or(body),
            upstream_response,
        ),
        LbRequest::Models { .. } | LbRequest::Tool { .. } => upstream_response,
    };
    Attempt::Response(build_response(plan.mode, upstream_response, &state.client).await)
}

pub fn response(status: StatusCode, body: Bytes, content_type: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap()
}
async fn codex_response(
    upstream: reqwest::Response,
    input: &InputFormat,
    stream: bool,
) -> Response<Body> {
    if !upstream.status().is_success() {
        return converted_error_response(upstream, input).await;
    }
    if stream {
        return if *input == InputFormat::OpenAiResponses {
            raw_upstream_response(upstream)
        } else {
            converted_sse_response(upstream, *input, UpstreamFormat::OpenAiResponses)
        };
    }
    let headers = upstream.headers().clone();
    match collect_codex_response(upstream).await {
        Ok(value) if *input == InputFormat::OpenAiResponses => {
            let mut result = response(
                StatusCode::OK,
                Bytes::from(value.to_string()),
                "application/json",
            );
            copy_response_metadata_headers(&headers, result.headers_mut());
            result
        }
        Ok(value) => {
            converted_json_response(value, input, UpstreamFormat::OpenAiResponses, &headers)
        }
        Err(err) => {
            let mut result =
                protocol_error_response(input, StatusCode::BAD_GATEWAY, &err, "api_error");
            copy_response_metadata_headers(&headers, result.headers_mut());
            result
        }
    }
}

async fn collect_codex_response(upstream: reqwest::Response) -> Result<Value, String> {
    let mut stream = upstream.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut size = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(redact::transport_error)?;
        size += chunk.len();
        if size > MAX_JSON_BODY_BYTES {
            return Err("Codex response exceeds the buffered response limit".into());
        }
        for event in decoder.push(&chunk).map_err(|err| err.to_string())? {
            if let Some(response) = codex_terminal_response(&event)? {
                return Ok(response);
            }
        }
    }
    for event in decoder.finish().map_err(|err| err.to_string())? {
        if let Some(response) = codex_terminal_response(&event)? {
            return Ok(response);
        }
    }
    Err("Codex stream ended before a terminal event".into())
}

fn codex_terminal_response(event: &SseEvent) -> Result<Option<Value>, String> {
    if event.data.is_empty() || event.data == "[DONE]" {
        return Ok(None);
    }
    let mut value: Value = serde_json::from_str(&event.data).map_err(|err| err.to_string())?;
    match value["type"].as_str().or(event.event.as_deref()) {
        Some("response.completed" | "response.incomplete") => {
            if !value["response"].is_object() {
                return Err("Codex terminal event has no response object".into());
            }
            Ok(Some(value["response"].take()))
        }
        Some("response.failed" | "error") => Err(value["response"]["error"]["message"]
            .as_str()
            .or_else(|| value["error"]["message"].as_str())
            .or_else(|| value["message"].as_str())
            .unwrap_or("Codex response failed")
            .to_owned()),
        _ => Ok(None),
    }
}

fn input_to_llm(input: &InputFormat, value: Value) -> Result<LLMRequest, AdapterError> {
    match input {
        InputFormat::OpenAiChat => OpenAiChatAdapter::to_llm_request(value),
        InputFormat::OpenAiResponses => OpenAiResponsesAdapter::to_llm_request(value),
        InputFormat::AnthropicMessages => AnthropicAdapter::to_llm_request(value),
        InputFormat::Models | InputFormat::AnthropicCountTokens | InputFormat::Tool(_) => {
            unreachable!("native requests are forwarded before conversion")
        }
    }
}

fn llm_to_upstream(upstream: UpstreamFormat, request: &LLMRequest) -> Result<Value, AdapterError> {
    match upstream {
        UpstreamFormat::OpenAiChat => OpenAiChatAdapter::from_llm_request(request),
        UpstreamFormat::OpenAiResponses => OpenAiResponsesAdapter::from_llm_request(request),
        UpstreamFormat::AnthropicMessages => AnthropicAdapter::from_llm_request(request),
    }
}

pub(crate) fn upstream_url(base_url: &str, path: &str, query: Option<&str>) -> String {
    let base_url = base_url.trim_end_matches('/');
    let endpoint = if base_url.ends_with(path) {
        base_url.to_string()
    } else {
        format!("{base_url}{path}")
    };
    match query.and_then(forwarded_query) {
        Some(query) => format!("{endpoint}?{query}"),
        None => endpoint,
    }
}

fn websocket_url(base_url: &str, path: &str, query: Option<&str>) -> String {
    let http_url = upstream_url(base_url, path, query);
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url
    }
}

fn forwarded_query(query: &str) -> Option<String> {
    let values: Vec<_> = url::form_urlencoded::parse(query.as_bytes())
        // Strip every query parameter that can carry a credential, so a key is
        // never both consumed for authentication and relayed upstream.
        .filter(|(key, _)| {
            key != "llmapi_response_mode"
                && !crate::auth::API_KEY_QUERY_KEYS.contains(&key.as_ref())
        })
        .collect();
    if values.is_empty() {
        return None;
    }
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.extend_pairs(values);
    Some(serializer.finish())
}

async fn convert_response_back(
    upstream_response: reqwest::Response,
    input: &InputFormat,
    upstream: UpstreamFormat,
) -> Response<Body> {
    let status = upstream_response.status();
    let content_type = upstream_response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let response_headers = upstream_response.headers().clone();
    if !status.is_success() {
        return converted_error_response(upstream_response, input).await;
    }

    if content_type.contains("text/event-stream") {
        return converted_sse_response(upstream_response, *input, upstream);
    }

    let body = match read_upstream_body(upstream_response, MAX_JSON_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            let mut response =
                protocol_error_response(input, StatusCode::BAD_GATEWAY, &err, "api_error");
            copy_response_metadata_headers(&response_headers, response.headers_mut());
            return response;
        }
    };
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(err) => {
            return protocol_error_response(
                input,
                StatusCode::BAD_GATEWAY,
                &err.to_string(),
                "api_error",
            );
        }
    };
    converted_json_response(value, input, upstream, &response_headers)
}

fn converted_json_response(
    value: Value,
    input: &InputFormat,
    upstream: UpstreamFormat,
    response_headers: &HeaderMap,
) -> Response<Body> {
    let llm = match upstream_to_llm(upstream, value) {
        Ok(value) => value,
        Err(err) => {
            return protocol_error_response(
                input,
                StatusCode::BAD_GATEWAY,
                &err.to_string(),
                "api_error",
            );
        }
    };
    debug!(
        target: "llmapi",
        source = ?llm.source,
        id = llm.id.as_deref(),
        model = llm.model.as_deref(),
        choices = llm.choices.len(),
        has_usage = llm.usage.is_some(),
        "normalized LLM response"
    );
    let output = match llm_to_input(input, &llm) {
        Ok(value) => value,
        Err(err) => {
            return protocol_error_response(
                input,
                StatusCode::BAD_GATEWAY,
                &err.to_string(),
                "api_error",
            );
        }
    };

    let mut response = response(
        StatusCode::OK,
        Bytes::from(serde_json::to_vec(&output).unwrap()),
        "application/json",
    );
    copy_response_metadata_headers(response_headers, response.headers_mut());
    response
}

fn raw_upstream_response(upstream: reqwest::Response) -> Response<Body> {
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = upstream.headers().clone();
    let mut builder = Response::builder().status(status);
    copy_response_headers(&headers, builder.headers_mut().unwrap());
    builder
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap()
}

async fn converted_error_response(
    upstream: reqwest::Response,
    input: &InputFormat,
) -> Response<Body> {
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = upstream.headers().clone();
    let body = match read_upstream_body(upstream, MAX_ERROR_BODY_BYTES).await {
        Ok(body) => body,
        Err(err) => {
            let mut response = protocol_error_response(input, status, &err, "api_error");
            copy_response_metadata_headers(&headers, response.headers_mut());
            return response;
        }
    };
    let value = serde_json::from_slice::<Value>(&body).ok();
    let error = value.as_ref().and_then(|value| value.get("error"));
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .as_ref()
                .and_then(|value| value.get("message"))
                .and_then(Value::as_str)
        })
        .unwrap_or_else(|| upstream_error_message(&body));
    let error_type = error
        .and_then(|error| error.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("api_error");
    let mut response = protocol_error_response(input, status, message, error_type);
    copy_response_metadata_headers(&headers, response.headers_mut());
    response
}

/// Upstream failures sometimes answer with HTML (gateway and proxy error
/// pages). Relaying that would leak the upstream's internals into the client
/// error payload, so only short plain-text bodies are used as the message.
fn upstream_error_message(body: &[u8]) -> &str {
    const MAX_MESSAGE_BYTES: usize = 512;
    let Ok(text) = std::str::from_utf8(body) else {
        return "upstream request failed";
    };
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_MESSAGE_BYTES || text.contains('<') {
        return "upstream request failed";
    }
    text
}

pub(crate) async fn read_upstream_body(
    upstream: reqwest::Response,
    limit: usize,
) -> Result<Bytes, String> {
    if upstream
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("upstream response body exceeds {limit} bytes"));
    }
    let mut stream = upstream.bytes_stream();
    let mut body = BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| {
            format!(
                "read upstream response body: {}",
                redact::transport_error(err)
            )
        })?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(format!("upstream response body exceeds {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

fn protocol_error_response(
    input: &InputFormat,
    status: StatusCode,
    message: &str,
    error_type: &str,
) -> Response<Body> {
    let value = match input {
        InputFormat::AnthropicMessages | InputFormat::AnthropicCountTokens => json!({
            "type": "error",
            "error": {"type": error_type, "message": message}
        }),
        InputFormat::OpenAiChat
        | InputFormat::OpenAiResponses
        | InputFormat::Models
        | InputFormat::Tool(_) => json!({
            "error": {"message": message, "type": error_type, "param": null, "code": null}
        }),
    };
    response(
        status,
        Bytes::from(serde_json::to_vec(&value).unwrap()),
        "application/json",
    )
}

fn copy_response_headers(source: &HeaderMap, target: &mut HeaderMap) {
    for (name, value) in source {
        let name_text = name.as_str();
        if name == header::CONTENT_TYPE
            || name == header::CACHE_CONTROL
            || name == header::ETAG
            || name == header::VARY
            || name == header::RETRY_AFTER
            || name == header::LOCATION
            || matches!(
                name_text,
                "x-request-id" | "request-id" | "anthropic-request-id" | "openai-processing-ms"
            )
            || name_text.starts_with("x-ratelimit-")
        {
            target.insert(name.clone(), value.clone());
        }
    }
}

fn copy_response_metadata_headers(source: &HeaderMap, target: &mut HeaderMap) {
    for (name, value) in source {
        let name_text = name.as_str();
        if name == header::CACHE_CONTROL
            || name == header::VARY
            || name == header::RETRY_AFTER
            || name == header::LOCATION
            || matches!(
                name_text,
                "x-request-id" | "request-id" | "anthropic-request-id" | "openai-processing-ms"
            )
            || name_text.starts_with("x-ratelimit-")
        {
            target.insert(name.clone(), value.clone());
        }
    }
}

fn upstream_to_llm(upstream: UpstreamFormat, value: Value) -> Result<LLMResponse, AdapterError> {
    match upstream {
        UpstreamFormat::OpenAiChat => OpenAiChatAdapter::to_llm_response(value),
        UpstreamFormat::OpenAiResponses => OpenAiResponsesAdapter::to_llm_response(value),
        UpstreamFormat::AnthropicMessages => AnthropicAdapter::to_llm_response(value),
    }
}

fn llm_to_input(input: &InputFormat, response: &LLMResponse) -> Result<Value, AdapterError> {
    match input {
        InputFormat::OpenAiChat => OpenAiChatAdapter::from_llm_response(response),
        InputFormat::OpenAiResponses => OpenAiResponsesAdapter::from_llm_response(response),
        InputFormat::AnthropicMessages => AnthropicAdapter::from_llm_response(response),
        InputFormat::Models | InputFormat::AnthropicCountTokens | InputFormat::Tool(_) => {
            unreachable!("native responses are forwarded before conversion")
        }
    }
}

fn parse_stream_event(
    upstream: UpstreamFormat,
    event: &SseEvent,
    state: &mut StreamState,
) -> Result<Vec<super::model::LLMStreamEvent>, AdapterError> {
    match upstream {
        UpstreamFormat::OpenAiChat => OpenAiChatAdapter::parse_stream_event(event, state),
        UpstreamFormat::OpenAiResponses => OpenAiResponsesAdapter::parse_stream_event(event, state),
        UpstreamFormat::AnthropicMessages => AnthropicAdapter::parse_stream_event(event, state),
    }
}

fn format_stream_events(
    input: &InputFormat,
    events: &[super::model::LLMStreamEvent],
    state: &mut StreamState,
) -> Result<Vec<SseEvent>, AdapterError> {
    match input {
        InputFormat::OpenAiChat => OpenAiChatAdapter::format_stream_events(events, state),
        InputFormat::OpenAiResponses => OpenAiResponsesAdapter::format_stream_events(events, state),
        InputFormat::AnthropicMessages => AnthropicAdapter::format_stream_events(events, state),
        InputFormat::Models | InputFormat::AnthropicCountTokens | InputFormat::Tool(_) => {
            unreachable!("native responses are forwarded before conversion")
        }
    }
}

fn converted_sse_response(
    upstream_response: reqwest::Response,
    input: InputFormat,
    upstream: UpstreamFormat,
) -> Response<Body> {
    let upstream_headers = upstream_response.headers().clone();
    let stream = upstream_response.bytes_stream();
    let converted = async_stream::stream! {
        let mut stream = stream;
        let mut decoder = SseDecoder::default();
        let mut source_state = StreamState::default();
        let mut target_state = StreamState::default();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    let message = redact::transport_error(err);
                    for output in stream_error_events(&input, &mut target_state, message) {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                    }
                    return;
                }
            };
            let events = match decoder.push(&chunk) {
                Ok(events) => events,
                Err(err) => {
                    warn!(target: "llmapi", error = %err, "stream decoding failed");
                    for output in stream_error_events(&input, &mut target_state, err.to_string()) {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                    }
                    return;
                }
            };
            for event in events {
                match convert_sse_event(&event, &input, upstream, &mut source_state, &mut target_state) {
                    Ok(outputs) => for output in outputs {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                    },
                    Err(err) => {
                        warn!(target: "llmapi", error = %err, "stream event conversion failed");
                        for output in stream_error_events(&input, &mut target_state, err.to_string()) {
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                        }
                        return;
                    }
                }
            }
        }
        match decoder.finish() {
            Ok(events) => for event in events {
                match convert_sse_event(&event, &input, upstream, &mut source_state, &mut target_state) {
                    Ok(outputs) => for output in outputs {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                    },
                    Err(err) => {
                        for output in stream_error_events(&input, &mut target_state, err.to_string()) {
                            yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                        }
                        return;
                    }
                }
            },
            Err(err) => {
                for output in stream_error_events(&input, &mut target_state, err.to_string()) {
                    yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
                }
                return;
            }
        }
        if !source_state.ended {
            for output in stream_error_events(&input, &mut target_state, "upstream stream ended before a terminal event".into()) {
                yield Ok::<Bytes, std::io::Error>(Bytes::from(output.encode()));
            }
        }
    };

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(converted))
        .unwrap();
    copy_response_metadata_headers(&upstream_headers, response.headers_mut());
    response
}

fn convert_sse_event(
    event: &SseEvent,
    input: &InputFormat,
    upstream: UpstreamFormat,
    source_state: &mut StreamState,
    target_state: &mut StreamState,
) -> Result<Vec<SseEvent>, AdapterError> {
    let events = parse_stream_event(upstream, event, source_state)?;
    format_stream_events(input, &events, target_state)
}

fn stream_error_events(
    input: &InputFormat,
    state: &mut StreamState,
    message: String,
) -> Vec<SseEvent> {
    let events = [super::model::LLMStreamEvent::Error {
        message,
        metadata: Default::default(),
    }];
    format_stream_events(input, &events, state).unwrap_or_default()
}

fn wants_upstream_raw(uri: &axum::http::Uri, headers: &HeaderMap) -> bool {
    if headers
        .get(RESPONSE_MODE_HEADER)
        .and_then(|value| value.to_str().ok())
        == Some("upstream_raw")
    {
        return true;
    }

    uri.query()
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .any(|(key, value)| key == "llmapi_response_mode" && value == "upstream_raw")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_request_frames_require_a_model_check() {
        assert!(!websocket_requires_model_check(b"{}"));
        assert!(!websocket_requires_model_check(b"[]"));
        assert!(!websocket_requires_model_check(b"not json"));
        assert!(!websocket_requires_model_check(
            br#"{"type":"response.cancel"}"#
        ));
        assert!(websocket_requires_model_check(
            br#"{"type":"response.create","model":"m"}"#
        ));
        assert!(websocket_requires_model_check(br#"{"model":"m"}"#));
        assert!(!websocket_requires_model_check(
            br#"{"conversation_id":"c"}"#
        ));
    }

    #[test]
    fn upstream_error_pages_do_not_leak_into_client_errors() {
        assert_eq!(
            upstream_error_message(b"<html><body>502 Bad Gateway</body></html>"),
            "upstream request failed"
        );
        assert_eq!(upstream_error_message(b"   "), "upstream request failed");
        assert_eq!(
            upstream_error_message(&[0xff, 0xfe]),
            "upstream request failed"
        );
        assert_eq!(
            upstream_error_message(b"  quota exceeded  "),
            "quota exceeded"
        );
    }

    #[test]
    fn removes_auth_and_internal_query_parameters_from_upstream_url() {
        assert_eq!(
            upstream_url(
                "https://api.example.test/v1",
                "/responses",
                Some("key=sk-secret&beta=true&llmapi_response_mode=upstream_raw"),
            ),
            "https://api.example.test/v1/responses?beta=true"
        );
    }

    #[test]
    fn accepts_base_url_that_already_contains_endpoint() {
        assert_eq!(
            upstream_url("https://api.anthropic.test/v1/messages", "/messages", None),
            "https://api.anthropic.test/v1/messages"
        );
        assert_eq!(
            upstream_url("https://api.openai.test/v1", "/responses", None),
            "https://api.openai.test/v1/responses"
        );
    }

    #[test]
    fn builds_websocket_url_and_filters_client_secrets() {
        assert_eq!(
            websocket_url(
                "https://api.openai.test/v1",
                "/responses",
                Some("key=sk-secret&stream=true&llmapi_response_mode=upstream_raw"),
            ),
            "wss://api.openai.test/v1/responses?stream=true"
        );
        assert_eq!(
            websocket_url("http://127.0.0.1:9000", "/responses", None),
            "ws://127.0.0.1:9000/responses"
        );
    }

    #[tokio::test]
    async fn bounds_buffered_upstream_response_bodies() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/", axum::routing::get(|| async { "12345" })),
            )
            .await
            .unwrap();
        });
        let upstream = reqwest::get(format!("http://{address}")).await.unwrap();

        let error = read_upstream_body(upstream, 4).await.unwrap_err();
        assert!(error.contains("exceeds 4 bytes"));
    }
}
