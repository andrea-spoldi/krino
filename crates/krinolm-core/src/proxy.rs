//! The proxy.
//!
//! - observe / shadow: the request body is forwarded exactly as received (no
//!   re-serialization), so unknown fields and beta features reach Anthropic
//!   untouched.
//! - active: `/v1/messages` and `/v1/messages/count_tokens` are rewritten for
//!   the model the router picked (see `adapt`), with a safety net: a 400 on a
//!   rewritten request is retried as the client sent it, and 429 / 5xx / 529
//!   fall back to the model's `fallback_to` chain. Retries only happen before
//!   any byte has been sent to the client.
//!
//! In every mode the response is streamed back chunk by chunk while a copy of
//! each chunk feeds the usage parser ("tee").

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use futures::Stream;
use serde_json::{json, Value};

use crate::adapt;
use crate::config::{ProxyConfig, RoutingMode};
use crate::features;
use crate::routing::{Decision, Engine, ROUTER_PREFIX};
use crate::store::{LogRecord, StoreHandle};
use crate::usage::{SseUsageParser, Usage};

/// Cap on the copy of a non-streaming response kept for usage parsing.
const MAX_JSON_COPY: usize = 16 * 1024 * 1024;

/// Upstream statuses that trigger the fallback chain in active mode.
const FALLBACK_STATUSES: [u16; 6] = [429, 500, 502, 503, 504, 529];

#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: ProxyConfig,
    http: reqwest::Client,
    store: StoreHandle,
    /// Required in shadow and active mode.
    engine: Option<Engine>,
    /// Requests to models served by another provider (active mode).
    providers: crate::providers::Providers,
}

impl AppState {
    pub fn new(
        cfg: ProxyConfig,
        store: StoreHandle,
        engine: Option<Engine>,
    ) -> anyhow::Result<Self> {
        if cfg.mode != RoutingMode::Observe && engine.is_none() {
            anyhow::bail!("{} mode needs a router config", cfg.mode.as_str());
        }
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
                providers: Default::default(),
            }),
        })
    }
}

impl AppState {
    /// Live events for completed requests.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::events::RequestEvent> {
        self.inner.store.subscribe()
    }

    /// Replaces the router config without restarting. Sticky sessions are kept.
    pub fn reload_config(&self, cfg: crate::router_config::RouterConfig) -> anyhow::Result<()> {
        match &self.inner.engine {
            Some(e) => e.reload(cfg),
            None => anyhow::bail!("the proxy runs in observe mode: no router config is in use"),
        }
    }
}

impl Inner {
    /// The engine, when decisions are computed in the current mode.
    fn engine(&self) -> Option<&Engine> {
        match self.cfg.mode {
            RoutingMode::Observe => None,
            _ => self.engine.as_ref(),
        }
    }
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/_router/health", get(health))
        .fallback(forward)
        .with_state(state)
}

async fn health(State(s): State<AppState>) -> Json<Value> {
    Json(
        json!({"status": "ok", "mode": s.inner.cfg.mode.as_str(), "upstream": s.inner.cfg.upstream}),
    )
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

/// Why an upstream request could not be sent.
#[derive(Debug)]
enum SendError {
    /// Credentials or configuration of a provider (e.g. the AWS CLI failed).
    Provider(String),
    Http(reqwest::Error),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Provider(m) => f.write_str(m),
            SendError::Http(e) => write!(f, "{e}"),
        }
    }
}

fn anthropic_error(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": kind, "message": message}})),
    )
        .into_response()
}

fn router_model_entry(profile: &str) -> Value {
    json!({
        "type": "model",
        "id": format!("{ROUTER_PREFIX}{profile}"),
        "display_name": format!("Router: {profile}"),
        "created_at": "2026-12-15T00:00:00Z"
    })
}

/// One planned upstream call.
#[derive(Clone)]
struct Attempt {
    body: Bytes,
    model: String,
    changes: Vec<String>,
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

    // Forward headers untouched, except hop-by-hop ones and accept-encoding:
    // asking upstream for identity encoding keeps the SSE stream parseable.
    let mut fwd_headers = HeaderMap::new();
    for (name, value) in parts.headers.iter() {
        if is_hop_by_hop(name) || name == header::ACCEPT_ENCODING {
            continue;
        }
        fwd_headers.append(name.clone(), value.clone());
    }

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
        ..Default::default()
    };

    let active = s.cfg.mode == RoutingMode::Active;
    if active && parts.method == Method::GET {
        if let Some(p) = path
            .strip_prefix("/v1/models/")
            .and_then(|r| r.strip_prefix(ROUTER_PREFIX))
        {
            let engine = s.engine.as_ref().expect("active mode has an engine");
            return if engine.config().profiles.contains_key(p) {
                Json(router_model_entry(p)).into_response()
            } else {
                anthropic_error(
                    StatusCode::NOT_FOUND,
                    "not_found_error",
                    "unknown router profile",
                )
            };
        }
    }

    // Features only for Messages endpoints; everything else is just logged.
    let is_messages = parts.method == Method::POST && path == "/v1/messages";
    let is_count = parts.method == Method::POST && path == "/v1/messages/count_tokens";
    let feats = if (is_messages || is_count) && !body.is_empty() {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .map(|v| features::extract(&v, s.cfg.log_prompts))
    } else {
        None
    };

    // Routing decision.
    let decision: Option<Decision> = match (s.engine(), &feats) {
        (Some(engine), Some(f)) if is_messages || (is_count && active) => {
            let router_model = f
                .model
                .as_deref()
                .is_some_and(|m| m.starts_with(ROUTER_PREFIX));
            if router_model && !active {
                return anthropic_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "router/* models are only served in active mode; in shadow mode use a concrete model",
                );
            }
            Some(if is_count {
                engine.peek(f)
            } else {
                engine.decide(f)
            })
        }
        _ => None,
    };
    rec.routing_mode = decision.as_ref().map(|_| s.cfg.mode.as_str().to_string());

    // An enforced budget refused the request (active mode only: in shadow
    // mode the decision is just logged).
    if active && is_messages {
        if let Some(d) = decision
            .as_ref()
            .filter(|d| d.budget.as_deref().is_some_and(|b| b.starts_with("block:")))
        {
            rec.status = 400;
            rec.total_ms = Some(started.elapsed().as_millis() as i64);
            rec.usage.error_type = Some("budget_exceeded".into());
            rec.usage.error_message = Some(d.reason.clone());
            let message = d.reason.clone();
            rec.features = feats;
            rec.decision = decision;
            log_line(&rec);
            s.store.log(rec);
            return anthropic_error(StatusCode::BAD_REQUEST, "invalid_request_error", &message);
        }
    }
    let requested_model = feats
        .as_ref()
        .and_then(|f| f.model.clone())
        .unwrap_or_default();

    // The provider serving an attempt's model, if not Anthropic (active mode).
    let provider_of = |model: &str| -> Option<(String, crate::router_config::ProviderSpec)> {
        if !active {
            return None;
        }
        let cfg = s.engine.as_ref()?.config();
        let name = cfg.models.get(model)?.provider.clone()?;
        let spec = cfg.providers.get(&name)?.clone();
        Some((name, spec))
    };
    // Plan the first attempt.
    let original = Attempt {
        body: body.clone(),
        model: requested_model.clone(),
        changes: vec![],
    };
    let mut attempt = original.clone();
    // count_tokens stays with Anthropic: providers may not serve it, and the
    // count for the same model is the same.
    let count_elsewhere = is_count
        && decision
            .as_ref()
            .is_some_and(|d| provider_of(&d.model).is_some());
    if active && !count_elsewhere {
        if let (Some(d), Some(engine)) = (&decision, s.engine.as_ref()) {
            match adapt::rewrite(
                &body,
                &d.model,
                engine.config().models.get(&d.model),
                d.effort,
            ) {
                Ok(r) if !r.changes.is_empty() => {
                    attempt = Attempt {
                        body: Bytes::from(r.body),
                        model: d.model.clone(),
                        changes: r.changes,
                    };
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "could not rewrite request; forwarding as is"),
            }
        }
    }
    rec.features = feats;
    rec.decision = decision;

    let url = format!("{}{}", s.cfg.upstream, path_and_query);
    let send = |a: &Attempt| {
        let provider = provider_of(&a.model);
        let method = parts.method.clone();
        let body = a.body.clone();
        let (url, fwd_headers, path_and_query) = (&url, &fwd_headers, &path_and_query);
        async move {
            let (target, headers) = match &provider {
                None => (url.clone(), fwd_headers.clone()),
                Some((name, spec)) => {
                    let p = s
                        .providers
                        .prepare(
                            name,
                            spec,
                            method.as_str(),
                            path_and_query,
                            fwd_headers,
                            &body,
                        )
                        .await
                        .map_err(SendError::Provider)?;
                    (p.url, p.headers)
                }
            };
            s.http
                .request(method, &target)
                .headers(headers)
                .body(body)
                .send()
                .await
                .map_err(SendError::Http)
        }
    };

    let mut tried_models: Vec<String> = vec![attempt.model.clone()];
    let mut fallback_notes: Vec<String> = vec![];
    let mut attempts = 0u32;
    let upstream = loop {
        attempts += 1;
        let resp = match send(&attempt).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, %url, "upstream request failed");
                rec.status = 502;
                rec.total_ms = Some(started.elapsed().as_millis() as i64);
                rec.transport_error = Some(e.to_string());
                rec.attempts = attempts;
                rec.routed_model = active.then(|| attempt.model.clone());
                rec.provider = provider_of(&attempt.model).map(|(n, _)| n);
                let message = match &e {
                    SendError::Provider(m) => format!("KrinoLM: {m}"),
                    SendError::Http(_) => "KrinoLM could not reach the upstream API".to_string(),
                };
                log_line(&rec);
                s.store.log(rec);
                return anthropic_error(StatusCode::BAD_GATEWAY, "api_error", &message);
            }
        };
        let status = resp.status().as_u16();
        // Rejected credentials: ask the AWS CLI again next time.
        if status == 401 || status == 403 {
            if let Some((name, _)) = provider_of(&attempt.model) {
                s.providers.invalidate(&name).await;
            }
        }
        if !active || rec.decision.is_none() || attempts >= s.cfg.max_attempts {
            break resp;
        }
        let engine = s.engine.as_ref().expect("active mode has an engine");

        // A rewritten request rejected as invalid: retry as close as possible
        // to what the client sent (model renamed only for router/* requests).
        let next = if status == 400 && !attempt.changes.is_empty() {
            let retry = if requested_model.starts_with(ROUTER_PREFIX) {
                adapt::rewrite(&body, &attempt.model, None, None)
                    .ok()
                    .map(|r| Attempt {
                        body: Bytes::from(r.body),
                        model: attempt.model.clone(),
                        changes: r.changes,
                    })
            } else {
                Some(original.clone())
            };
            retry.filter(|r| r.body != attempt.body).map(|r| ("400", r))
        } else if FALLBACK_STATUSES.contains(&status) {
            engine
                .config()
                .models
                .get(&attempt.model)
                .and_then(|m| m.fallback_to.iter().find(|f| !tried_models.contains(f)))
                .and_then(|fb| {
                    adapt::rewrite(&body, fb, engine.config().models.get(fb), None)
                        .ok()
                        .map(|r| Attempt {
                            body: Bytes::from(r.body),
                            model: fb.clone(),
                            changes: r.changes,
                        })
                })
                .map(|a| (if status == 529 { "529" } else { "5xx/429" }, a))
        } else {
            None
        };
        let Some((why, next)) = next else { break resp };

        let err_body = resp.bytes().await.unwrap_or_default();
        let err = Usage::from_json_body(&err_body);
        tracing::warn!(
            status, error = ?err.error_type, message = ?err.error_message,
            from = %attempt.model, to = %next.model, "retrying upstream request"
        );
        fallback_notes.push(format!(
            "{why}({}):{}->{}",
            err.error_type.as_deref().unwrap_or(&status.to_string()),
            attempt.model,
            next.model
        ));
        tried_models.push(next.model.clone());
        attempt = next;
    };

    rec.attempts = attempts;
    rec.routed_model = active
        .then(|| attempt.model.clone())
        .filter(|m| !m.is_empty());
    rec.provider = provider_of(&attempt.model).map(|(n, _)| n);
    rec.adaptations = attempt.changes.clone();
    rec.fallback = (!fallback_notes.is_empty()).then(|| fallback_notes.join(";"));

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
            HeaderName::from_static("x-krinolm-request-id"),
            HeaderValue::from_str(&rec.id).unwrap_or(HeaderValue::from_static("invalid")),
        );
        if let Some(m) = rec
            .routed_model
            .as_deref()
            .and_then(|m| HeaderValue::from_str(m).ok())
        {
            h.insert(HeaderName::from_static("x-krinolm-model"), m);
        }
    }

    // Active mode: add router profiles to the first page of /v1/models, so
    // clients that list models (e.g. Claude Code's /model picker) offer them.
    let first_models_page = active
        && parts.method == Method::GET
        && path == "/v1/models"
        && !path_and_query.contains("after_id")
        && !path_and_query.contains("before_id");
    if first_models_page && status.is_success() {
        let raw = upstream.bytes().await.unwrap_or_default();
        let engine = s.engine.as_ref().expect("active mode has an engine");
        let out = match serde_json::from_slice::<Value>(&raw) {
            Ok(mut v) => {
                if let Some(data) = v.get_mut("data").and_then(Value::as_array_mut) {
                    let entries: Vec<Value> = engine
                        .config()
                        .profiles
                        .keys()
                        .map(|p| router_model_entry(p))
                        .collect();
                    data.splice(0..0, entries);
                }
                serde_json::to_vec(&v).unwrap_or_else(|_| raw.to_vec())
            }
            Err(_) => raw.to_vec(),
        };
        rec.completed = true;
        rec.response_bytes = out.len() as u64;
        rec.total_ms = Some(started.elapsed().as_millis() as i64);
        log_line(&rec);
        s.store.log(rec);
        return builder.body(Body::from(out)).unwrap_or_else(|_| {
            anthropic_error(
                StatusCode::BAD_GATEWAY,
                "api_error",
                "bad upstream response",
            )
        });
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
    let requested = f.and_then(|f| f.model.as_deref());
    let model = match (requested, u.response_model.as_deref()) {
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
    let routing = match (r.routing_mode.as_deref(), &r.decision) {
        (Some("active"), Some(d)) => {
            let routed = r.routed_model.as_deref().unwrap_or("-");
            let mut s = if Some(routed) == requested {
                format!(" routed== [{}]", d.rule)
            } else {
                format!(" routed={routed} [{}]", d.rule)
            };
            if let Some(p) = &r.provider {
                s.push_str(&format!(" via={p}"));
            }
            if let Some(fb) = &r.fallback {
                s.push_str(&format!(" fallback={fb}"));
            }
            s
        }
        (Some(_), Some(d)) => {
            let actual = u.response_model.as_deref().or(requested).unwrap_or("");
            if d.model == actual {
                format!(" shadow== [{}]", d.rule)
            } else {
                format!(" shadow={} [{}]", d.model, d.rule)
            }
        }
        _ => String::new(),
    };
    tracing::info!(
        "{} {} {} model={}{} in={} out={} cache_rd={} cache_wr={} ttfb={}ms total={}ms{}{}{}",
        r.method,
        r.path,
        r.status,
        model,
        routing,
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
        // A provider answers with its own model id (e.g. anthropic.claude-opus-5-5):
        // record the catalog name, so prices, budgets and sessions find it.
        if self.rec.provider.is_some() {
            if let Some(m) = &self.rec.routed_model {
                self.rec.usage.response_model = Some(m.clone());
            }
        }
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
