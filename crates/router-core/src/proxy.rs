//! Transparent pass-through proxy.
//!
//! The request body is forwarded exactly as received (no re-serialization), so
//! unknown or new fields and beta features reach Anthropic untouched. The
//! response is streamed back chunk by chunk while a copy of each chunk feeds
//! the usage parser ("tee").

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use futures::Stream;
use serde_json::{json, Value};

use crate::config::ProxyConfig;
use crate::features;
use crate::routing::{Engine, ROUTER_PREFIX};
use crate::store::{LogRecord, StoreHandle};
use crate::usage::{SseUsageParser, Usage};

/// Cap on the copy of a non-streaming response kept for usage parsing.
const MAX_JSON_COPY: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: ProxyConfig,
    http: reqwest::Client,
    store: StoreHandle,
    /// Present in shadow mode: decisions are computed and logged, not applied.
    engine: Option<Engine>,
}

impl AppState {
    pub fn new(
        cfg: ProxyConfig,
        store: StoreHandle,
        engine: Option<Engine>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            // No overall timeout: long streams are normal.
            .build()?;
        Ok(Self {
            inner: Arc::new(Inner {
                cfg,
                http,
                store,
                engine,
            }),
        })
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/_router/health", get(health))
        .fallback(forward)
        .with_state(state)
}

async fn health(State(s): State<AppState>) -> Json<Value> {
    let mode = if s.inner.engine.is_some() {
        "shadow"
    } else {
        "observe"
    };
    Json(json!({"status": "ok", "mode": mode, "upstream": s.inner.cfg.upstream}))
}

/// Hop-by-hop headers (RFC 9110 §7.6.1) plus those we must recompute.
fn is_hop_by_hop(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

fn header_str(h: &HeaderMap, name: &str) -> Option<String> {
    h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
}

fn auth_kind(h: &HeaderMap) -> &'static str {
    if h.contains_key("x-api-key") {
        "x-api-key"
    } else if h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("bearer "))
    {
        "bearer"
    } else {
        "none"
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn anthropic_error(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": kind, "message": message}})),
    )
        .into_response()
}

async fn forward(State(state): State<AppState>, req: Request) -> Response {
    let s = &state.inner;
    let started = Instant::now();
    let (parts, body) = req.into_parts();

    let body = match to_bytes(body, s.cfg.max_request_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return anthropic_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "request body exceeds the router limit",
            )
        }
    };

    let path = parts.uri.path().to_string();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| path.clone());

    // Features only for Messages endpoints; everything else is just logged.
    let feats = if path.starts_with("/v1/messages") && !body.is_empty() {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .map(|v| features::extract(&v, s.cfg.log_prompts))
    } else {
        None
    };

    // Shadow routing: compute what the router would choose, but forward unchanged.
    let shadow = match (&s.engine, &feats) {
        (Some(engine), Some(f))
            if parts.method == axum::http::Method::POST && path == "/v1/messages" =>
        {
            if f.model
                .as_deref()
                .is_some_and(|m| m.starts_with(ROUTER_PREFIX))
            {
                return anthropic_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "router/* models are only served in active mode; in shadow mode use a concrete model",
                );
            }
            Some(engine.decide(f))
        }
        _ => None,
    };

    let mut rec = LogRecord {
        id: uuid::Uuid::new_v4().to_string(),
        ts_ms: now_ms(),
        method: parts.method.to_string(),
        path: path.clone(),
        user_agent: header_str(&parts.headers, "user-agent"),
        auth_kind: auth_kind(&parts.headers).to_string(),
        anthropic_version: header_str(&parts.headers, "anthropic-version"),
        anthropic_beta: header_str(&parts.headers, "anthropic-beta"),
        request_bytes: body.len() as u64,
        features: feats,
        shadow,
        ..Default::default()
    };

    // Forward headers untouched, except hop-by-hop ones and accept-encoding:
    // asking upstream for identity encoding keeps the SSE stream parseable.
    let mut fwd_headers = HeaderMap::new();
    for (name, value) in parts.headers.iter() {
        if is_hop_by_hop(name) || name == header::ACCEPT_ENCODING {
            continue;
        }
        fwd_headers.append(name.clone(), value.clone());
    }

    let url = format!("{}{}", s.cfg.upstream, path_and_query);
    let upstream = s
        .http
        .request(parts.method.clone(), &url)
        .headers(fwd_headers)
        .body(body)
        .send()
        .await;

    let upstream = match upstream {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, %url, "upstream request failed");
            rec.status = 502;
            rec.total_ms = Some(started.elapsed().as_millis() as i64);
            rec.transport_error = Some(e.to_string());
            log_line(&rec);
            s.store.log(rec);
            return anthropic_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "llm-router could not reach the upstream API",
            );
        }
    };

    let status = upstream.status();
    rec.status = status.as_u16();
    let is_sse = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/event-stream"));

    let mut builder = Response::builder().status(status);
    if let Some(h) = builder.headers_mut() {
        for (name, value) in upstream.headers().iter() {
            if !is_hop_by_hop(name) {
                h.append(name.clone(), value.clone());
            }
        }
        h.insert(
            HeaderName::from_static("x-llm-router-request-id"),
            HeaderValue::from_str(&rec.id).unwrap_or(HeaderValue::from_static("invalid")),
        );
    }

    tracing::debug!(
        id = %rec.id, path = %path, status = rec.status,
        model = ?rec.features.as_ref().and_then(|f| f.model.clone()),
        "forwarding response"
    );

    let metered = MeteredStream {
        inner: Box::pin(upstream.bytes_stream()),
        obs: Some(Observer {
            rec,
            started,
            sse: is_sse.then(SseUsageParser::default),
            json_copy: (!is_sse).then(Vec::new),
            store: s.store.clone(),
        }),
    };

    builder
        .body(Body::from_stream(metered))
        .unwrap_or_else(|_| {
            anthropic_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "bad upstream response",
            )
        })
}

/// One human-readable line per completed request, at info level.
fn log_line(r: &LogRecord) {
    let f = r.features.as_ref();
    let u = &r.usage;
    let opt = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".into());
    let model = match (
        f.and_then(|f| f.model.as_deref()),
        u.response_model.as_deref(),
    ) {
        (Some(req), Some(resp)) if req != resp => format!("{req} -> {resp}"),
        (Some(m), _) | (None, Some(m)) => m.to_string(),
        (None, None) => "-".into(),
    };
    let prompt = f
        .and_then(|f| f.last_user_text.as_deref())
        .map(|t| {
            let one_line: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
            let short: String = one_line.chars().take(80).collect();
            if one_line.chars().count() > 80 {
                format!(" prompt=\"{short}…\"")
            } else {
                format!(" prompt=\"{short}\"")
            }
        })
        .unwrap_or_default();
    let problem = u
        .error_type
        .as_deref()
        .map(|e| format!(" error={e}"))
        .or_else(|| {
            r.transport_error
                .as_deref()
                .map(|e| format!(" transport_error=\"{e}\""))
        })
        .unwrap_or_default();
    let shadow = r
        .shadow
        .as_ref()
        .map(|d| {
            let actual = u
                .response_model
                .as_deref()
                .or(f.and_then(|f| f.model.as_deref()))
                .unwrap_or("");
            if d.model == actual {
                format!(" shadow== [{}]", d.rule)
            } else {
                format!(" shadow={} [{}]", d.model, d.rule)
            }
        })
        .unwrap_or_default();
    tracing::info!(
        "{} {} {} model={}{} in={} out={} cache_rd={} cache_wr={} ttfb={}ms total={}ms{}{}{}",
        r.method,
        r.path,
        r.status,
        model,
        shadow,
        opt(u.input_tokens),
        opt(u.output_tokens),
        opt(u.cache_read_input_tokens),
        opt(u.cache_creation_input_tokens),
        r.ttfb_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        r.total_ms
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        if r.completed { "" } else { " INCOMPLETE" },
        problem,
        prompt,
    );
}

type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

struct Observer {
    rec: LogRecord,
    started: Instant,
    sse: Option<SseUsageParser>,
    json_copy: Option<Vec<u8>>,
    store: StoreHandle,
}

impl Observer {
    fn on_chunk(&mut self, chunk: &Bytes) {
        if self.rec.ttfb_ms.is_none() {
            self.rec.ttfb_ms = Some(self.started.elapsed().as_millis() as i64);
        }
        self.rec.response_bytes += chunk.len() as u64;
        if let Some(p) = &mut self.sse {
            p.feed(chunk);
        }
        if let Some(buf) = &mut self.json_copy {
            if buf.len() + chunk.len() <= MAX_JSON_COPY {
                buf.extend_from_slice(chunk);
            }
        }
    }

    fn finish(mut self, completed: bool) {
        self.rec.completed = completed;
        self.rec.total_ms = Some(self.started.elapsed().as_millis() as i64);
        self.rec.usage = if let Some(mut p) = self.sse.take() {
            p.finish();
            p.usage
        } else if let Some(buf) = self.json_copy.take() {
            Usage::from_json_body(&buf)
        } else {
            Usage::default()
        };
        log_line(&self.rec);
        self.store.log(self.rec);
    }
}

/// Wraps the upstream byte stream: forwards every chunk unchanged and logs the
/// record when the stream ends, fails, or is dropped by a disconnecting client.
struct MeteredStream {
    inner: ByteStream,
    obs: Option<Observer>,
}

impl Stream for MeteredStream {
    type Item = reqwest::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.inner.as_mut().poll_next(cx);
        match &polled {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(o) = self.obs.as_mut() {
                    o.on_chunk(chunk);
                }
            }
            Poll::Ready(Some(Err(e))) => {
                if let Some(mut o) = self.obs.take() {
                    o.rec.transport_error = Some(e.to_string());
                    o.finish(false);
                }
            }
            Poll::Ready(None) => {
                if let Some(o) = self.obs.take() {
                    o.finish(true);
                }
            }
            Poll::Pending => {}
        }
        polled
    }
}

impl Drop for MeteredStream {
    fn drop(&mut self) {
        if let Some(mut o) = self.obs.take() {
            o.rec.transport_error = Some("client disconnected before end of response".into());
            o.finish(false);
        }
    }
}
