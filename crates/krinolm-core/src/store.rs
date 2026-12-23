//! SQLite log store. Writes happen on a dedicated thread fed by a channel, so
//! the request path never blocks on disk I/O.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use tokio::sync::mpsc;

use crate::features::RequestFeatures;
use crate::routing::Decision;
use crate::usage::Usage;

#[derive(Debug, Clone, Default, Serialize)]
pub struct LogRecord {
    pub id: String,
    pub ts_ms: i64,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub user_agent: Option<String>,
    /// "x-api-key" | "bearer" | "none" — never the credential itself.
    pub auth_kind: String,
    pub anthropic_version: Option<String>,
    pub anthropic_beta: Option<String>,
    pub request_bytes: u64,
    pub response_bytes: u64,
    pub ttfb_ms: Option<i64>,
    pub total_ms: Option<i64>,
    /// false if the client disconnected or the upstream stream failed mid-way.
    pub completed: bool,
    pub transport_error: Option<String>,
    pub features: Option<RequestFeatures>,
    /// Shadow routing decision (what the router would have chosen).
    /// Routing decision (shadow: logged only; active: applied).
    pub decision: Option<Decision>,
    /// "shadow" or "active" when a decision was computed.
    pub routing_mode: Option<String>,
    /// Model of the request actually sent upstream (last attempt), active mode.
    pub routed_model: Option<String>,
    /// Changes made to the request body (active mode).
    pub adaptations: Vec<String>,
    /// Fallback taken, e.g. "529:claude-opus-5-5->claude-sonnet-5-5".
    pub fallback: Option<String>,
    /// Upstream attempts made (1 without fallback).
    pub attempts: u32,
    /// Provider that served the request when not Anthropic (e.g. "bedrock").
    pub provider: Option<String>,
    pub usage: Usage,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS requests (
    id                      TEXT PRIMARY KEY,
    ts_ms                   INTEGER NOT NULL,
    method                  TEXT NOT NULL,
    path                    TEXT NOT NULL,
    status                  INTEGER NOT NULL,
    user_agent              TEXT,
    auth_kind               TEXT NOT NULL,
    anthropic_version       TEXT,
    anthropic_beta          TEXT,
    request_bytes           INTEGER NOT NULL,
    response_bytes          INTEGER NOT NULL,
    ttfb_ms                 INTEGER,
    total_ms                INTEGER,
    completed               INTEGER NOT NULL,
    transport_error         TEXT,
    -- request features
    requested_model         TEXT,
    stream                  INTEGER,
    max_tokens              INTEGER,
    message_count           INTEGER,
    user_turns              INTEGER,
    tool_count              INTEGER,
    thinking_enabled        INTEGER,
    thinking_budget         INTEGER,
    est_input_tokens        INTEGER,
    system_hash             TEXT,
    session_key             TEXT,
    client_user_hash        TEXT,
    last_user_text          TEXT,
    features_json           TEXT,
    -- response usage
    response_model          TEXT,
    message_id              TEXT,
    input_tokens            INTEGER,
    output_tokens           INTEGER,
    cache_creation_tokens   INTEGER,
    cache_read_tokens       INTEGER,
    stop_reason             TEXT,
    error_type              TEXT,
    error_message           TEXT
);
CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests(ts_ms);
CREATE INDEX IF NOT EXISTS idx_requests_session ON requests(session_key);
"#;

pub struct Store;

impl Store {
    /// Opens (or creates) the database and applies the schema.
    pub fn open(path: &Path) -> Result<Connection> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating database directory {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(conn)
    }

    /// Starts the writer thread and returns a cheap, cloneable handle.
    pub fn spawn_writer(path: &Path) -> Result<StoreHandle> {
        let conn = Self::open(path)?;
        let (tx, mut rx) = mpsc::unbounded_channel::<LogRecord>();
        let (events, _) = tokio::sync::broadcast::channel(256);
        std::thread::Builder::new()
            .name("krinolm-store".into())
            .spawn(move || {
                while let Some(rec) = rx.blocking_recv() {
                    if let Err(e) = insert(&conn, &rec) {
                        tracing::error!(error = %e, id = %rec.id, "failed to write log record");
                    }
                }
            })?;
        Ok(StoreHandle {
            tx,
            events,
            observer: None,
        })
    }
}

/// Reads the model a conversation was last served by, so the router can keep
/// a conversation on the same model across restarts.
pub struct SqliteHistory {
    conn: std::sync::Mutex<Connection>,
    ttl_ms: i64,
}

impl SqliteHistory {
    pub fn open(path: &Path, ttl_minutes: u64) -> Result<Self> {
        let conn = Store::open(path)?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
            ttl_ms: ttl_minutes as i64 * 60_000,
        })
    }
}

impl crate::routing::SessionHistory for SqliteHistory {
    fn last_model(&self, session_key: &str) -> Option<String> {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis() as i64
            - self.ttl_ms;
        let conn = self.conn.lock().ok()?;
        conn.query_row(
            "SELECT COALESCE(response_model, routed_model) FROM requests
             WHERE session_key = ?1 AND routing_mode = 'active' AND status < 400
               AND path = '/v1/messages' AND ts_ms >= ?2
             ORDER BY ts_ms DESC LIMIT 1",
            params![session_key, since],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
    }
}

/// Called synchronously for every record logged (e.g. budget counters).
pub type RecordObserver = std::sync::Arc<dyn Fn(&LogRecord) + Send + Sync>;

#[derive(Clone)]
pub struct StoreHandle {
    tx: mpsc::UnboundedSender<LogRecord>,
    events: tokio::sync::broadcast::Sender<crate::events::RequestEvent>,
    observer: Option<RecordObserver>,
}

impl StoreHandle {
    /// Live events for completed requests. A slow subscriber skips events
    /// (`RecvError::Lagged`) rather than slowing the proxy down.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<crate::events::RequestEvent> {
        self.events.subscribe()
    }

    /// Also hands every record to `observer` before it is written.
    pub fn with_observer(mut self, observer: RecordObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn log(&self, rec: LogRecord) {
        if let Some(o) = &self.observer {
            o(&rec);
        }
        // No subscribers is the normal case for the CLI: ignore the error.
        let _ = self.events.send(crate::events::RequestEvent::from(&rec));
        if self.tx.send(rec).is_err() {
            tracing::error!("store writer is gone; dropping log record");
        }
    }
}

/// Columns added after the first release, applied to existing databases.
const ADDED_COLUMNS: &[(&str, &str)] = &[
    ("shadow_profile", "TEXT"),
    ("shadow_rule", "TEXT"),
    ("shadow_tier", "TEXT"),
    ("shadow_model", "TEXT"),
    ("shadow_thinking_budget", "INTEGER"),
    ("shadow_reason", "TEXT"),
    ("routing_mode", "TEXT"),
    ("decision_effort", "TEXT"),
    ("routed_model", "TEXT"),
    ("adaptations", "TEXT"),
    ("fallback", "TEXT"),
    ("attempts", "INTEGER"),
    ("provider", "TEXT"),
];

fn migrate(conn: &Connection) -> Result<()> {
    let existing: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('requests')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for (col, ty) in ADDED_COLUMNS {
        if !existing.iter().any(|c| c == col) {
            conn.execute_batch(&format!("ALTER TABLE requests ADD COLUMN {col} {ty}"))?;
        }
    }
    Ok(())
}

fn b(v: bool) -> i64 {
    v as i64
}

pub fn insert(conn: &Connection, r: &LogRecord) -> Result<()> {
    let f = r.features.clone().unwrap_or_default();
    let has_f = r.features.is_some();
    let features_json = match &r.features {
        Some(f) => {
            // Never duplicate prompt text into the JSON blob.
            let mut f = f.clone();
            f.last_user_text = None;
            Some(serde_json::to_string(&f)?)
        }
        None => None,
    };
    let u = &r.usage;
    let d = r.decision.as_ref();
    conn.execute(
        r#"INSERT INTO requests (
            id, ts_ms, method, path, status, user_agent, auth_kind, anthropic_version, anthropic_beta,
            request_bytes, response_bytes, ttfb_ms, total_ms, completed, transport_error,
            requested_model, stream, max_tokens, message_count, user_turns, tool_count,
            thinking_enabled, thinking_budget, est_input_tokens, system_hash, session_key,
            client_user_hash, last_user_text, features_json,
            response_model, message_id, input_tokens, output_tokens, cache_creation_tokens,
            cache_read_tokens, stop_reason, error_type, error_message,
            shadow_profile, shadow_rule, shadow_tier, shadow_model, shadow_thinking_budget, shadow_reason,
            routing_mode, decision_effort, routed_model, adaptations, fallback, attempts, provider
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44,?45,?46,?47,?48,?49,?50,?51)"#,
        params![
            r.id,
            r.ts_ms,
            r.method,
            r.path,
            r.status,
            r.user_agent,
            r.auth_kind,
            r.anthropic_version,
            r.anthropic_beta,
            r.request_bytes as i64,
            r.response_bytes as i64,
            r.ttfb_ms,
            r.total_ms,
            b(r.completed),
            r.transport_error,
            f.model,
            has_f.then(|| b(f.stream)),
            f.max_tokens.map(|v| v as i64),
            has_f.then_some(f.message_count as i64),
            has_f.then_some(f.user_turns as i64),
            has_f.then_some(f.tool_count as i64),
            has_f.then(|| b(f.thinking_enabled)),
            f.thinking_budget.map(|v| v as i64),
            has_f.then_some(f.est_input_tokens as i64),
            f.system_hash,
            f.session_key,
            f.client_user_hash,
            f.last_user_text,
            features_json,
            u.response_model,
            u.message_id,
            u.input_tokens.map(|v| v as i64),
            u.output_tokens.map(|v| v as i64),
            u.cache_creation_input_tokens.map(|v| v as i64),
            u.cache_read_input_tokens.map(|v| v as i64),
            u.stop_reason,
            u.error_type,
            u.error_message,
            d.map(|d| d.profile.clone()),
            d.map(|d| d.rule.clone()),
            d.map(|d| d.tier.clone()),
            d.map(|d| d.model.clone()),
            None::<i64>,
            d.map(|d| d.reason.clone()),
            r.routing_mode,
            d.and_then(|d| d.effort.map(|e| e.as_str())),
            r.routed_model,
            (!r.adaptations.is_empty()).then(|| r.adaptations.join(",")),
            r.fallback,
            (r.attempts > 0).then_some(r.attempts as i64),
            r.provider,
        ],
    )?;
    Ok(())
}
