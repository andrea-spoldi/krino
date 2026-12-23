//! End-to-end: fake Anthropic upstream <- router proxy <- test client.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::StreamExt;
use krinolm_core::config::RoutingMode;
use krinolm_core::{build_router, AppState, ProxyConfig, Store};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<(HeaderMap, Bytes)>>>);

const SSE_EVENTS: &[&str] = &[
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s\",\"model\":\"claude-sonnet-5-5\",\"usage\":{\"input_tokens\":20,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":3000,\"output_tokens\":1}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":77}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
];

async fn fake_messages(State(seen): State<Seen>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    seen.0
        .lock()
        .unwrap()
        .push((parts.headers.clone(), body.clone()));
    let v: Value = serde_json::from_slice(&body).unwrap();

    // Test hooks: fail when the request reaches a given model.
    if v["model"].is_string() && v["force_400_on"] == v["model"] {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"type":"error","error":{"type":"invalid_request_error","message":"not supported for this model"}})),
        )
            .into_response();
    }
    let overloaded = v["overload_on"] == v["model"]
        || v["overload_on"]
            .as_array()
            .is_some_and(|a| a.contains(&v["model"]));
    if v["model"].is_string() && overloaded {
        return (
            StatusCode::from_u16(529).unwrap(),
            Json(
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            ),
        )
            .into_response();
    }

    if v["stream"].as_bool() == Some(true) {
        let slow = v["model"] == "slow";
        let stream = futures::stream::iter(SSE_EVENTS.iter().map(|s| s.to_string())).then(
            move |s| async move {
                tokio::time::sleep(Duration::from_millis(if slow { 300 } else { 5 })).await;
                Ok::<_, std::io::Error>(Bytes::from(s))
            },
        );
        return Response::builder()
            .header("content-type", "text/event-stream")
            .header("request-id", "req_fake_stream")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    if v["model"] == "overloaded" {
        return (
            StatusCode::from_u16(529).unwrap(),
            Json(
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            ),
        )
            .into_response();
    }
    (
        [("request-id", "req_fake_json")],
        Json(json!({
            "id": "msg_j", "type": "message", "role": "assistant",
            "model": "claude-haiku-5-5", "stop_reason": "end_turn",
            "content": [{"type":"text","text":"ok"}],
            "usage": {"input_tokens": 11, "output_tokens": 3}
        })),
    )
        .into_response()
}

async fn fake_count(State(seen): State<Seen>, req: Request) -> Json<Value> {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    seen.0.lock().unwrap().push((parts.headers, body));
    Json(json!({"input_tokens": 99}))
}

async fn fake_models() -> Json<Value> {
    Json(json!({"data": [{"id": "claude-haiku-5-5", "type": "model"}]}))
}

async fn spawn(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

struct Harness {
    proxy: String,
    db: std::path::PathBuf,
    seen: Seen,
    client: reqwest::Client,
}

async fn harness() -> Harness {
    harness_with(None, RoutingMode::Observe).await
}

async fn harness_with(engine: Option<krinolm_core::routing::Engine>, mode: RoutingMode) -> Harness {
    let seen = Seen::default();
    let upstream = spawn(
        Router::new()
            .route("/v1/messages", post(fake_messages))
            .route("/v1/messages/count_tokens", post(fake_count))
            .route("/v1/models", get(fake_models))
            .with_state(seen.clone()),
    )
    .await;

    let db = std::env::temp_dir().join(format!("krinolm-test-{}.db", uuid::Uuid::new_v4()));
    let cfg = ProxyConfig {
        upstream,
        db_path: db.clone(),
        log_prompts: false,
        mode,
        ..Default::default()
    };
    let store = Store::spawn_writer(&db).unwrap();
    let proxy = spawn(build_router(AppState::new(cfg, store, engine).unwrap())).await;
    Harness {
        proxy,
        db,
        seen,
        client: reqwest::Client::new(),
    }
}

impl Harness {
    /// Waits for the async writer to persist `n` rows, then returns them.
    async fn rows(&self, n: usize) -> Vec<Value> {
        for _ in 0..100 {
            let conn = Store::open(&self.db).unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT path, status, auth_kind, anthropic_beta, requested_model, response_model,
                            input_tokens, output_tokens, cache_read_tokens, stop_reason, error_type,
                            completed, session_key, tool_count, last_user_text, stream
                     FROM requests ORDER BY ts_ms, rowid",
                )
                .unwrap();
            let rows: Vec<Value> = stmt
                .query_map([], |r| {
                    Ok(json!({
                        "path": r.get::<_, String>(0)?,
                        "status": r.get::<_, i64>(1)?,
                        "auth_kind": r.get::<_, String>(2)?,
                        "beta": r.get::<_, Option<String>>(3)?,
                        "requested_model": r.get::<_, Option<String>>(4)?,
                        "response_model": r.get::<_, Option<String>>(5)?,
                        "input": r.get::<_, Option<i64>>(6)?,
                        "output": r.get::<_, Option<i64>>(7)?,
                        "cache_read": r.get::<_, Option<i64>>(8)?,
                        "stop_reason": r.get::<_, Option<String>>(9)?,
                        "error_type": r.get::<_, Option<String>>(10)?,
                        "completed": r.get::<_, i64>(11)?,
                        "session_key": r.get::<_, Option<String>>(12)?,
                        "tool_count": r.get::<_, Option<i64>>(13)?,
                        "last_user_text": r.get::<_, Option<String>>(14)?,
                        "stream": r.get::<_, Option<i64>>(15)?,
                    }))
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            if rows.len() >= n {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {n} rows");
    }
}

/// A body with an unknown future field and odd formatting: must arrive upstream byte-identical.
const STREAM_BODY: &str = r#"{"model":"claude-sonnet-5-5",  "max_tokens":1024,"stream":true,
 "system":"You are helpful","tools":[{"name":"t","input_schema":{"type":"object"}}],
 "some_future_field":{"x":1},
 "messages":[{"role":"user","content":"secret prompt text"}]}"#;

#[tokio::test]
async fn streaming_passthrough_is_byte_identical_and_logged() {
    let h = harness().await;
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .header("x-api-key", "sk-test-123")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "some-beta-2026-01-01")
        .header("accept-encoding", "gzip")
        .header("content-type", "application/json")
        .body(STREAM_BODY)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["request-id"], "req_fake_stream");
    assert!(resp.headers().contains_key("x-krinolm-request-id"));
    let text = resp.text().await.unwrap();
    assert_eq!(
        text,
        SSE_EVENTS.concat(),
        "client must receive the upstream stream unchanged"
    );

    {
        let seen = h.seen.0.lock().unwrap();
        let (hdrs, body) = &seen[0];
        assert_eq!(
            body.as_ref(),
            STREAM_BODY.as_bytes(),
            "body must be forwarded byte-for-byte"
        );
        assert_eq!(hdrs["x-api-key"], "sk-test-123");
        assert_eq!(hdrs["anthropic-beta"], "some-beta-2026-01-01");
        assert_eq!(hdrs["anthropic-version"], "2023-06-01");
        assert!(
            !hdrs.contains_key("accept-encoding"),
            "accept-encoding must be stripped"
        );
    }

    let rows = h.rows(1).await;
    let r = &rows[0];
    assert_eq!(r["path"], "/v1/messages");
    assert_eq!(r["status"], 200);
    assert_eq!(r["auth_kind"], "x-api-key");
    assert_eq!(r["beta"], "some-beta-2026-01-01");
    assert_eq!(r["requested_model"], "claude-sonnet-5-5");
    assert_eq!(r["response_model"], "claude-sonnet-5-5");
    assert_eq!(r["input"], 20);
    assert_eq!(r["output"], 77);
    assert_eq!(r["cache_read"], 3000);
    assert_eq!(r["stop_reason"], "end_turn");
    assert_eq!(r["completed"], 1);
    assert_eq!(r["tool_count"], 1);
    assert_eq!(r["stream"], 1);
    assert!(r["session_key"].is_string());
    assert!(
        r["last_user_text"].is_null(),
        "prompt text must not be stored by default"
    );

    // The credential must never reach the database file.
    let raw = std::fs::read(&h.db).unwrap();
    let wal = std::fs::read(h.db.with_extension("db-wal")).unwrap_or_default();
    for bytes in [raw, wal] {
        assert!(!String::from_utf8_lossy(&bytes).contains("sk-test-123"));
        assert!(!String::from_utf8_lossy(&bytes).contains("secret prompt text"));
    }
}

#[tokio::test]
async fn json_error_count_tokens_and_models_are_logged() {
    let h = harness().await;
    let c = &h.client;

    let ok = c
        .post(format!("{}/v1/messages", h.proxy))
        .header("authorization", "Bearer oauth-token")
        .body(r#"{"model":"claude-haiku-5-5","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(
        ok.json::<Value>().await.unwrap()["usage"]["output_tokens"],
        3
    );

    let err = c
        .post(format!("{}/v1/messages", h.proxy))
        .body(
            r#"{"model":"overloaded","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(err.status().as_u16(), 529);

    let count = c
        .post(format!("{}/v1/messages/count_tokens", h.proxy))
        .body(r#"{"model":"claude-opus-5-5","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(count.json::<Value>().await.unwrap()["input_tokens"], 99);

    let models = c
        .get(format!("{}/v1/models?limit=5", h.proxy))
        .send()
        .await
        .unwrap();
    assert_eq!(models.status(), 200);

    let rows = h.rows(4).await;
    let by_path = |p: &str| {
        rows.iter()
            .filter(|r| r["path"] == p)
            .cloned()
            .collect::<Vec<_>>()
    };
    let msgs = by_path("/v1/messages");
    assert_eq!(msgs.len(), 2);
    let okr = msgs.iter().find(|r| r["status"] == 200).unwrap();
    assert_eq!(okr["auth_kind"], "bearer");
    assert_eq!(okr["response_model"], "claude-haiku-5-5");
    assert_eq!(okr["input"], 11);
    let errr = msgs.iter().find(|r| r["status"] == 529).unwrap();
    assert_eq!(errr["error_type"], "overloaded_error");
    assert_eq!(errr["auth_kind"], "none");
    assert_eq!(by_path("/v1/messages/count_tokens")[0]["input"], 99);
    assert_eq!(by_path("/v1/models").len(), 1);
}

#[tokio::test]
async fn client_disconnect_mid_stream_is_recorded_as_incomplete() {
    let h = harness().await;
    let resp = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(r#"{"model":"slow","max_tokens":10,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    let mut s = resp.bytes_stream();
    let first = s.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("message_start"));
    drop(s); // client goes away

    let rows = h.rows(1).await;
    assert_eq!(rows[0]["completed"], 0);
    assert_eq!(
        rows[0]["input"], 20,
        "usage seen before the disconnect is kept"
    );
}

#[tokio::test]
async fn unreachable_upstream_returns_anthropic_style_502() {
    let db = std::env::temp_dir().join(format!("krinolm-test-{}.db", uuid::Uuid::new_v4()));
    let cfg = ProxyConfig {
        upstream: "http://127.0.0.1:9".into(), // discard port: nothing listens
        db_path: db.clone(),
        ..Default::default()
    };
    let store = Store::spawn_writer(&db).unwrap();
    let proxy = spawn(build_router(AppState::new(cfg, store, None).unwrap())).await;
    let r = reqwest::Client::new()
        .post(format!("{proxy}/v1/messages"))
        .body(r#"{"model":"m","max_tokens":1,"messages":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
    assert_eq!(r.json::<Value>().await.unwrap()["type"], "error");
}

fn example_engine() -> krinolm_core::routing::Engine {
    let cfg = krinolm_core::router_config::RouterConfig::from_yaml(include_str!(
        "../../../router.example.yaml"
    ))
    .unwrap();
    krinolm_core::routing::Engine::new(cfg).unwrap()
}

#[tokio::test]
async fn shadow_mode_logs_decision_but_forwards_unchanged() {
    let h = harness_with(Some(example_engine()), RoutingMode::Shadow).await;
    let body = r#"{"model":"claude-opus-5-5","max_tokens":2000,"stream":true,"tools":[{"name":"t","input_schema":{"type":"object"}}],
        "system":"sys","messages":[{"role":"user","content":"Spiega cosa fa la funzione parse_config"}]}"#;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().await.unwrap();

    assert_eq!(
        h.seen.0.lock().unwrap()[0].1.as_ref(),
        body.as_bytes(),
        "shadow mode must not alter the request"
    );

    let conn = Store::open(&h.db).unwrap();
    let (model, rule): (String, String) = loop {
        let row = conn.query_row("SELECT shadow_model, shadow_rule FROM requests", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        });
        if let Ok(v) = row {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(model, "claude-haiku-5-5");
    assert_eq!(rule, "domande-semplici");

    let health: Value = h
        .client
        .get(format!("{}/_router/health", h.proxy))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["mode"], "shadow");
}

#[tokio::test]
async fn shadow_mode_rejects_router_models() {
    let h = harness_with(Some(example_engine()), RoutingMode::Shadow).await;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(r#"{"model":"router/risparmio","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(
        h.seen.0.lock().unwrap().is_empty(),
        "nothing must reach upstream"
    );
}

#[test]
fn step1_database_is_migrated() {
    let db = std::env::temp_dir().join(format!("krinolm-test-{}.db", uuid::Uuid::new_v4()));
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch("CREATE TABLE requests (id TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL, method TEXT NOT NULL, path TEXT NOT NULL,
            status INTEGER NOT NULL, user_agent TEXT, auth_kind TEXT NOT NULL, anthropic_version TEXT, anthropic_beta TEXT,
            request_bytes INTEGER NOT NULL, response_bytes INTEGER NOT NULL, ttfb_ms INTEGER, total_ms INTEGER, completed INTEGER NOT NULL,
            transport_error TEXT, requested_model TEXT, stream INTEGER, max_tokens INTEGER, message_count INTEGER, user_turns INTEGER,
            tool_count INTEGER, thinking_enabled INTEGER, thinking_budget INTEGER, est_input_tokens INTEGER, system_hash TEXT,
            session_key TEXT, client_user_hash TEXT, last_user_text TEXT, features_json TEXT, response_model TEXT, message_id TEXT,
            input_tokens INTEGER, output_tokens INTEGER, cache_creation_tokens INTEGER, cache_read_tokens INTEGER, stop_reason TEXT,
            error_type TEXT, error_message TEXT);
            INSERT INTO requests (id, ts_ms, method, path, status, auth_kind, request_bytes, response_bytes, completed)
            VALUES ('old', 1, 'POST', '/v1/messages', 200, 'x-api-key', 1, 1, 1);").unwrap();
    }
    let conn = Store::open(&db).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM requests WHERE shadow_model IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1, "old rows are kept and the new columns exist");
}

#[test]
fn shadow_cost_includes_session_switch_penalty() {
    use krinolm_core::report::{build, Price, Pricing};
    let db = std::env::temp_dir().join(format!("krinolm-test-{}.db", uuid::Uuid::new_v4()));
    let conn = Store::open(&db).unwrap();
    // One session, three turns on opus. Shadow: haiku, haiku, then sonnet (a switch).
    for (i, shadow) in ["claude-haiku-5-5", "claude-haiku-5-5", "claude-sonnet-5-5"]
        .iter()
        .enumerate()
    {
        conn.execute(
            "INSERT INTO requests (id, ts_ms, method, path, status, auth_kind, request_bytes, response_bytes, completed,
                session_key, requested_model, response_model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
                shadow_model, shadow_rule)
             VALUES (?1, ?2, 'POST', '/v1/messages', 200, 'x-api-key', 1, 1, 1, 's', 'claude-opus-5-5', 'claude-opus-5-5',
                     0, 0, 0, 1000000, ?3, 'r')",
            rusqlite::params![format!("r{i}"), i as i64 + 1, shadow],
        )
        .unwrap();
    }
    let mut p = Pricing::default();
    let price = |cr: f64, cw: f64| Price {
        input: 0.0,
        output: 0.0,
        cache_write: cw,
        cache_read: cr,
        long_context: None,
    };
    p.models
        .insert("claude-opus-5-5".into(), price(10.0, 100.0));
    p.models
        .insert("claude-sonnet-5-5".into(), price(5.0, 50.0));
    p.models.insert("claude-haiku-5-5".into(), price(1.0, 10.0));

    let sh = build(&conn, 0, Some(&p)).unwrap().shadow.unwrap();
    assert_eq!(sh.requests, 3);
    assert_eq!(sh.changed, 3);
    assert_eq!(sh.session_switches, 1);
    assert_eq!(sh.actual_cost_usd, Some(30.0)); // 3 x 1M cache reads at $10
                                                // haiku 1 + haiku 1 + sonnet re-writing the 1M cache at $50
    assert_eq!(sh.shadow_cost_usd, Some(52.0));
}

// ---------------------------------------------------------------- active mode

async fn active() -> Harness {
    harness_with(Some(example_engine()), RoutingMode::Active).await
}

fn seen_models(h: &Harness) -> Vec<String> {
    h.seen
        .0
        .lock()
        .unwrap()
        .iter()
        .map(|(_, b)| {
            serde_json::from_slice::<Value>(b).unwrap()["model"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

async fn active_row(h: &Harness) -> Value {
    let conn = Store::open(&h.db).unwrap();
    for _ in 0..100 {
        let row = conn.query_row(
            "SELECT routing_mode, routed_model, adaptations, fallback, attempts, shadow_rule, status
             FROM requests WHERE path = '/v1/messages' ORDER BY ts_ms DESC LIMIT 1",
            [],
            |r| {
                Ok(json!({
                    "mode": r.get::<_, Option<String>>(0)?,
                    "routed": r.get::<_, Option<String>>(1)?,
                    "adaptations": r.get::<_, Option<String>>(2)?,
                    "fallback": r.get::<_, Option<String>>(3)?,
                    "attempts": r.get::<_, Option<i64>>(4)?,
                    "rule": r.get::<_, Option<String>>(5)?,
                    "status": r.get::<_, i64>(6)?,
                }))
            },
        );
        if let Ok(v) = row {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no active row");
}

const SIMPLE_Q: &str = r#"{"model":"claude-opus-5-5","max_tokens":2000,"zzz_future":{"k":1},"temperature":0.2,
 "thinking":{"type":"disabled"},"system":"sys","tools":[{"name":"t","input_schema":{"type":"object"}}],
 "messages":[{"role":"user","content":"Spiega cosa fa la funzione parse_config"}]}"#;

#[tokio::test]
async fn active_mode_rewrites_and_adapts_the_request() {
    let h = active().await;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(SIMPLE_Q)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-krinolm-model"], "claude-haiku-5-5");
    let _ = r.text().await.unwrap();

    let sent: Value = serde_json::from_slice(&h.seen.0.lock().unwrap()[0].1).unwrap();
    assert_eq!(sent["model"], "claude-haiku-5-5");
    assert!(
        sent.get("temperature").is_none(),
        "Haiku 5.5 rejects sampling params"
    );
    assert_eq!(
        sent["thinking"],
        json!({"type": "disabled"}),
        "Haiku 5.5 accepts disabled"
    );
    assert_eq!(
        sent["zzz_future"],
        json!({"k": 1}),
        "unknown fields survive the rewrite"
    );

    let row = active_row(&h).await;
    assert_eq!(row["mode"], "active");
    assert_eq!(row["routed"], "claude-haiku-5-5");
    assert_eq!(row["rule"], "domande-semplici");
    assert_eq!(row["attempts"], 1);
    let ad = row["adaptations"].as_str().unwrap();
    assert!(
        ad.contains("model:claude-opus-5-5->claude-haiku-5-5")
            && ad.contains("removed:temperature"),
        "{ad}"
    );
}

#[tokio::test]
async fn active_mode_keeps_unknown_conversations_byte_identical() {
    let h = active().await;
    let body = r#"{"model":"claude-opus-5-5","max_tokens":100,"system":"sys","messages":[
        {"role":"user","content":"primo"},{"role":"assistant","content":"ok"},{"role":"user","content":"spiega"}]}"#;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(h.seen.0.lock().unwrap()[0].1.as_ref(), body.as_bytes());
    assert_eq!(active_row(&h).await["rule"], "conversation_in_progress");
}

#[tokio::test]
async fn active_mode_retries_the_original_request_on_400() {
    let h = active().await;
    let body = SIMPLE_Q.replacen("{", r#"{"force_400_on":"claude-haiku-5-5","#, 1);
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "the retry must succeed");
    assert_eq!(r.headers()["x-krinolm-model"], "claude-opus-5-5");
    let _ = r.text().await;

    assert_eq!(seen_models(&h), vec!["claude-haiku-5-5", "claude-opus-5-5"]);
    assert_eq!(
        h.seen.0.lock().unwrap()[1].1.as_ref(),
        body.as_bytes(),
        "retry sends the client's original bytes"
    );
    let row = active_row(&h).await;
    assert_eq!(row["attempts"], 2);
    assert!(row["fallback"]
        .as_str()
        .unwrap()
        .starts_with("400(invalid_request_error):claude-haiku-5-5->claude-opus-5-5"));
}

#[tokio::test]
async fn active_mode_falls_back_when_overloaded() {
    let h = active().await;
    let body = SIMPLE_Q.replacen("{", r#"{"overload_on":"claude-haiku-5-5","#, 1);
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().await;
    assert_eq!(
        seen_models(&h),
        vec!["claude-haiku-5-5", "claude-sonnet-5-5"]
    );
    let row = active_row(&h).await;
    assert_eq!(row["routed"], "claude-sonnet-5-5");
    assert!(row["fallback"]
        .as_str()
        .unwrap()
        .starts_with("529(overloaded_error)"));
}

#[tokio::test]
async fn active_mode_gives_up_after_max_attempts() {
    let h = active().await;
    let all = r#"{"overload_on":["claude-haiku-5-5","claude-sonnet-5-5","claude-opus-5-5"],"#;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(SIMPLE_Q.replacen("{", all, 1))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        529,
        "the last upstream error reaches the client"
    );
    let err: Value = r.json().await.unwrap();
    assert_eq!(err["error"]["type"], "overloaded_error");
    assert_eq!(
        seen_models(&h),
        vec!["claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"]
    );
    assert_eq!(active_row(&h).await["attempts"], 3);
}

#[tokio::test]
async fn active_mode_serves_router_profiles() {
    let h = active().await;
    let models: Value = h
        .client
        .get(format!("{}/v1/models", h.proxy))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        &ids[..3],
        &["router/bilanciato", "router/qualita", "router/risparmio"]
    );
    assert!(
        ids.contains(&"claude-haiku-5-5"),
        "upstream models are kept"
    );

    let one = h
        .client
        .get(format!("{}/v1/models/router/risparmio", h.proxy))
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    let missing = h
        .client
        .get(format!("{}/v1/models/router/nope", h.proxy))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    // router/* requests are routed to a concrete model, count_tokens included.
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(r#"{"model":"router/qualita","max_tokens":10,"messages":[{"role":"user","content":"ciao"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().await;
    let c = h
        .client
        .post(format!("{}/v1/messages/count_tokens", h.proxy))
        .body(r#"{"model":"router/risparmio","messages":[{"role":"user","content":"ciao"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(c.status(), 200);
    assert_eq!(seen_models(&h), vec!["claude-opus-5-5", "claude-haiku-5-5"]);
}

#[tokio::test]
async fn active_report_compares_with_requested_models() {
    let h = active().await;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(SIMPLE_Q)
        .send()
        .await
        .unwrap();
    let _ = r.text().await;
    let _ = active_row(&h).await;
    let conn = Store::open(&h.db).unwrap();
    let pricing: krinolm_core::report::Pricing =
        serde_json::from_str(include_str!("../../../pricing.example.json")).unwrap();
    let rep = krinolm_core::report::build(&conn, 0, Some(&pricing)).unwrap();
    assert!(
        rep.shadow.is_none(),
        "active rows must not show up as shadow decisions"
    );
    let a = rep.active.as_ref().unwrap();
    assert_eq!((a.requests, a.rerouted), (1, 1));
    // The fake upstream reports 11 input / 3 output tokens on haiku.
    let expected_actual = (11.0 * 0.10 + 3.0 * 0.50) / 1e6;
    let expected_base = (11.0 * 4.0 + 3.0 * 20.0) / 1e6;
    assert!((a.actual_cost_usd.unwrap() - expected_actual).abs() < 1e-12);
    assert!((a.baseline_cost_usd.unwrap() - expected_base).abs() < 1e-12);
    assert!(krinolm_core::report::render(&rep).contains("-- active routing --"));
}

#[tokio::test]
async fn enforced_budget_blocks_in_active_mode() {
    let yaml = format!(
        "{}\nbudgets:\n  - {{ name: cap, window: day, metric: requests, limit: 1, mode: enforce, on_exceed: block }}\n",
        include_str!("../../../router.example.yaml")
    );
    let cfg = krinolm_core::router_config::RouterConfig::from_yaml(&yaml).unwrap();
    let seen = Seen::default();
    let upstream = spawn(
        Router::new()
            .route("/v1/messages", post(fake_messages))
            .with_state(seen.clone()),
    )
    .await;
    let db = std::env::temp_dir().join(format!("krinolm-test-{}.db", uuid::Uuid::new_v4()));
    let tracker =
        Arc::new(krinolm_core::budget::BudgetTracker::new(&cfg, Default::default(), &db).unwrap());
    let engine = krinolm_core::routing::Engine::new(cfg)
        .unwrap()
        .with_gate(tracker.clone());
    let t = tracker.clone();
    let store = Store::spawn_writer(&db)
        .unwrap()
        .with_observer(Arc::new(move |r| t.record(r)));
    let pcfg = ProxyConfig {
        upstream,
        db_path: db.clone(),
        mode: RoutingMode::Active,
        ..Default::default()
    };
    let proxy = spawn(build_router(
        AppState::new(pcfg, store, Some(engine)).unwrap(),
    ))
    .await;
    let h = Harness {
        proxy,
        db,
        seen,
        client: reqwest::Client::new(),
    };
    let body = r#"{"model":"claude-sonnet-5-5","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#;

    let first = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let _ = first.text().await;
    h.rows(1).await;

    let second = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 400);
    let err: Value = second.json().await.unwrap();
    assert_eq!(err["error"]["type"], "invalid_request_error");
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("budget 'cap'") && msg.contains("1 of 1 requests"),
        "{msg}"
    );
    assert_eq!(
        h.seen.0.lock().unwrap().len(),
        1,
        "the blocked request never reaches upstream"
    );
    let rows = h.rows(2).await;
    assert_eq!(rows[1]["error_type"], "budget_exceeded");
    assert_eq!(
        tracker.status()[0].used,
        1.0,
        "blocked requests do not count"
    );
}

/// Engine whose `large` tier is Opus served by a fake Bedrock at `bedrock`,
/// and whose Anthropic Opus falls back to it.
fn bedrock_engine(bedrock: &str, key_env: &str) -> krinolm_core::routing::Engine {
    let base = include_str!("../../../router.example.yaml")
        .replace(
            "    fallback_to: [claude-sonnet-5-5]\n    price: { input: 4.00",
            "    fallback_to: [claude-opus-5-5@bedrock]\n    price: { input: 4.00",
        )
        .replace(
            "  large:        { model: claude-opus-5-5, effort: high }",
            "  large:        { model: claude-opus-5-5@bedrock }",
        );
    let yaml = base.replace(
        "\n\n# Ranks for requested models",
        &format!(
            "\n  claude-opus-5-5@bedrock:\n    provider: bedrock\n    upstream_model: anthropic.claude-opus-5-5\n    rank: 3\n    context_window: 1000000\n    max_output: 128000\n    thinking_modes: [adaptive]\n    forced_tool_choice: false\n    sampling_params: false\n    price: {{ input: 4.00, output: 20.00, cache_write: 5.00, cache_read: 0.20 }}\n\nproviders:\n  bedrock: {{ kind: bedrock_mantle, region: eu-central-1, auth: bearer_env, bearer_env: {key_env}, endpoint: \"{bedrock}\" }}\n\n# Ranks for requested models"
        ),
    );
    let cfg = krinolm_core::router_config::RouterConfig::from_yaml(&yaml).unwrap();
    krinolm_core::routing::Engine::new(cfg).unwrap()
}

async fn bedrock_harness(key_env: &str) -> (Harness, Seen) {
    std::env::set_var(key_env, "bedrock-test-key");
    let bedrock_seen = Seen::default();
    let bedrock = spawn(
        Router::new()
            .route("/anthropic/v1/messages", post(fake_messages))
            .with_state(bedrock_seen.clone()),
    )
    .await;
    let h = harness_with(Some(bedrock_engine(&bedrock, key_env)), RoutingMode::Active).await;
    (h, bedrock_seen)
}

fn provider_rows(db: &std::path::Path) -> Vec<(Option<String>, Option<String>, Option<String>)> {
    let conn = Store::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT routed_model, response_model, provider FROM requests ORDER BY ts_ms, rowid",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn routes_to_bedrock_with_its_own_credentials() {
    let (h, bedrock_seen) = bedrock_harness("KRINOLM_E2E_BEDROCK_KEY_A").await;
    let r = h
        .client
        .post(format!("{}/v1/messages?beta=true", h.proxy))
        .header("x-api-key", "sk-ant-client-secret")
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"router/qualita","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-krinolm-model"], "claude-opus-5-5@bedrock");
    let _ = r.text().await;

    assert!(
        h.seen.0.lock().unwrap().is_empty(),
        "nothing went to Anthropic"
    );
    {
        let seen = bedrock_seen.0.lock().unwrap();
        let (headers, body) = &seen[0];
        let body: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(body["model"], "anthropic.claude-opus-5-5");
        assert_eq!(headers["authorization"], "Bearer bedrock-test-key");
        assert!(
            headers.get("x-api-key").is_none(),
            "the client's Anthropic key is not sent to Bedrock"
        );
        assert_eq!(headers["anthropic-version"], "2023-06-01");
    }

    h.rows(1).await;
    let rows = provider_rows(&h.db);
    assert_eq!(
        rows[0],
        (
            Some("claude-opus-5-5@bedrock".into()),
            Some("claude-opus-5-5@bedrock".into()),
            Some("bedrock".into())
        ),
        "the catalog name is recorded, so prices and budgets find it"
    );
}

#[tokio::test]
async fn anthropic_overload_falls_back_to_bedrock() {
    let (h, bedrock_seen) = bedrock_harness("KRINOLM_E2E_BEDROCK_KEY_B").await;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .header("x-api-key", "sk-ant-client-secret")
        // A conversation already in progress keeps the client's model:
        // Anthropic Opus first, then the fallback to Opus on Bedrock.
        .body(r#"{"model":"claude-opus-5-5","max_tokens":10,"overload_on":"claude-opus-5-5","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"},{"role":"user","content":"go on"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let _ = r.text().await;
    assert_eq!(
        h.seen.0.lock().unwrap().len(),
        1,
        "Anthropic answered 529 once"
    );
    assert_eq!(
        bedrock_seen.0.lock().unwrap().len(),
        1,
        "then Bedrock served it"
    );
    h.rows(1).await;
    assert_eq!(provider_rows(&h.db)[0].2.as_deref(), Some("bedrock"));
}

#[tokio::test]
async fn missing_provider_credentials_are_reported_to_the_client() {
    let bedrock = "http://127.0.0.1:9";
    std::env::remove_var("KRINOLM_E2E_BEDROCK_KEY_MISSING");
    let h = harness_with(
        Some(bedrock_engine(bedrock, "KRINOLM_E2E_BEDROCK_KEY_MISSING")),
        RoutingMode::Active,
    )
    .await;
    let r = h
        .client
        .post(format!("{}/v1/messages", h.proxy))
        .body(r#"{"model":"router/qualita","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
    let err: Value = r.json().await.unwrap();
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(
        msg.contains("KRINOLM_E2E_BEDROCK_KEY_MISSING is not set"),
        "{msg}"
    );
}
