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
    pub shadow: Option<Decision>,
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
        std::thread::Builder::new()
            .name("llm-router-store".into())
            .spawn(move || {
                while let Some(rec) = rx.blocking_recv() {
                    if let Err(e) = insert(&conn, &rec) {
                        tracing::error!(error = %e, id = %rec.id, "failed to write log record");
                    }
                }
            })?;
        Ok(StoreHandle { tx })
    }
}

#[derive(Clone)]
pub struct StoreHandle {
    tx: mpsc::UnboundedSender<LogRecord>,
}

impl StoreHandle {
    pub fn log(&self, rec: LogRecord) {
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
    let d = r.shadow.as_ref();
    conn.execute(
        r#"INSERT INTO requests (
            id, ts_ms, method, path, status, user_agent, auth_kind, anthropic_version, anthropic_beta,
            request_bytes, response_bytes, ttfb_ms, total_ms, completed, transport_error,
            requested_model, stream, max_tokens, message_count, user_turns, tool_count,
            thinking_enabled, thinking_budget, est_input_tokens, system_hash, session_key,
            client_user_hash, last_user_text, features_json,
            response_model, message_id, input_tokens, output_tokens, cache_creation_tokens,
            cache_read_tokens, stop_reason, error_type, error_message,
            shadow_profile, shadow_rule, shadow_tier, shadow_model, shadow_thinking_budget, shadow_reason
        ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,?39,?40,?41,?42,?43,?44)"#,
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
            d.and_then(|d| d.thinking_budget.map(|v| v as i64)),
            d.map(|d| d.reason.clone()),
        ],
    )?;
    Ok(())
}
