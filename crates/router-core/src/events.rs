//! Live request events, published when a request completes.
//!
//! Numbers are `u32`/`f64` so the type maps cleanly to TypeScript (no BigInt).

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::report::Pricing;
use crate::store::LogRecord;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RequestEvent {
    pub id: String,
    /// Milliseconds since the Unix epoch.
    pub ts_ms: f64,
    pub method: String,
    pub path: String,
    pub status: u16,
    /// Model in the client's request (may be `router/<profile>`).
    pub requested_model: Option<String>,
    /// Model that answered.
    pub served_model: Option<String>,
    /// "shadow" or "active" when a routing decision was computed.
    pub routing_mode: Option<String>,
    pub rule: Option<String>,
    /// Model picked by the routing decision.
    pub decision_model: Option<String>,
    pub fallback: Option<String>,
    pub adaptations: Vec<String>,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cache_read_tokens: Option<u32>,
    pub cache_write_tokens: Option<u32>,
    pub ttfb_ms: Option<u32>,
    pub total_ms: Option<u32>,
    pub completed: bool,
    pub error: Option<String>,
    /// Estimated cost on the served model (needs prices).
    pub cost_usd: Option<f64>,
    /// Estimated cost had the requested model served it (same tokens).
    pub requested_cost_usd: Option<f64>,
}

fn u32_of(v: Option<u64>) -> Option<u32> {
    v.map(|n| n.min(u32::MAX as u64) as u32)
}

fn ms(v: Option<i64>) -> Option<u32> {
    v.map(|n| n.clamp(0, u32::MAX as i64) as u32)
}

impl From<&LogRecord> for RequestEvent {
    fn from(r: &LogRecord) -> Self {
        let requested = r.features.as_ref().and_then(|f| f.model.clone());
        let u = &r.usage;
        RequestEvent {
            id: r.id.clone(),
            ts_ms: r.ts_ms as f64,
            method: r.method.clone(),
            path: r.path.clone(),
            status: r.status,
            served_model: u
                .response_model
                .clone()
                .or_else(|| r.routed_model.clone())
                .or_else(|| requested.clone()),
            requested_model: requested,
            routing_mode: r.routing_mode.clone(),
            rule: r.decision.as_ref().map(|d| d.rule.clone()),
            decision_model: r.decision.as_ref().map(|d| d.model.clone()),
            fallback: r.fallback.clone(),
            adaptations: r.adaptations.clone(),
            input_tokens: u32_of(u.input_tokens),
            output_tokens: u32_of(u.output_tokens),
            cache_read_tokens: u32_of(u.cache_read_input_tokens),
            cache_write_tokens: u32_of(u.cache_creation_input_tokens),
            ttfb_ms: ms(r.ttfb_ms),
            total_ms: ms(r.total_ms),
            completed: r.completed,
            error: u.error_type.clone().or_else(|| r.transport_error.clone()),
            cost_usd: None,
            requested_cost_usd: None,
        }
    }
}

impl RequestEvent {
    /// Fills the cost estimates from a price list.
    pub fn price(&mut self, p: &Pricing) {
        let t = |v: Option<u32>| v.unwrap_or(0) as i64;
        let (i, o, cw, cr) = (
            t(self.input_tokens),
            t(self.output_tokens),
            t(self.cache_write_tokens),
            t(self.cache_read_tokens),
        );
        if i + o + cw + cr == 0 {
            return;
        }
        self.cost_usd = self
            .served_model
            .as_deref()
            .and_then(|m| p.cost(m, i, o, cw, cr));
        self.requested_cost_usd = self
            .requested_model
            .as_deref()
            .and_then(|m| p.cost(m, i, o, cw, cr));
    }
}

/// The most recent requests in the log, newest first.
pub fn recent(conn: &Connection, limit: u32) -> anyhow::Result<Vec<RequestEvent>> {
    let mut stmt = conn.prepare(
        "SELECT id, ts_ms, method, path, status, requested_model,
                COALESCE(response_model, routed_model, requested_model),
                routing_mode, shadow_rule, shadow_model, fallback, adaptations,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                ttfb_ms, total_ms, completed, COALESCE(error_type, transport_error)
         FROM requests ORDER BY ts_ms DESC, rowid DESC LIMIT ?1",
    )?;
    let rows = stmt
        .query_map(params![limit], |r| {
            let tok = |i: usize| -> rusqlite::Result<Option<u32>> {
                Ok(r.get::<_, Option<i64>>(i)?
                    .map(|v| v.clamp(0, u32::MAX as i64) as u32))
            };
            Ok(RequestEvent {
                id: r.get(0)?,
                ts_ms: r.get::<_, i64>(1)? as f64,
                method: r.get(2)?,
                path: r.get(3)?,
                status: r.get::<_, i64>(4)? as u16,
                requested_model: r.get(5)?,
                served_model: r.get(6)?,
                routing_mode: r.get(7)?,
                rule: r.get(8)?,
                decision_model: r.get(9)?,
                fallback: r.get(10)?,
                adaptations: r
                    .get::<_, Option<String>>(11)?
                    .map(|a| a.split(',').map(str::to_owned).collect())
                    .unwrap_or_default(),
                input_tokens: tok(12)?,
                output_tokens: tok(13)?,
                cache_read_tokens: tok(14)?,
                cache_write_tokens: tok(15)?,
                ttfb_ms: tok(16)?,
                total_ms: tok(17)?,
                completed: r.get::<_, i64>(18)? != 0,
                error: r.get(19)?,
                cost_usd: None,
                requested_cost_usd: None,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{insert, Store};
    use crate::usage::Usage;

    #[test]
    fn recent_matches_live_event_and_prices() {
        let db = std::env::temp_dir().join(format!("llm-router-ev-{}.db", uuid::Uuid::new_v4()));
        let conn = Store::open(&db).unwrap();
        let body = serde_json::json!({"model": "claude-opus-5-5", "messages": [{"role": "user", "content": "hi"}]});
        let rec = LogRecord {
            id: "e1".into(),
            ts_ms: 42,
            method: "POST".into(),
            path: "/v1/messages".into(),
            status: 200,
            auth_kind: "x-api-key".into(),
            completed: true,
            routing_mode: Some("active".into()),
            routed_model: Some("claude-haiku-5-5".into()),
            adaptations: vec![
                "model:claude-opus-5-5->claude-haiku-5-5".into(),
                "removed:temperature".into(),
            ],
            features: Some(crate::features::extract(&body, false)),
            usage: Usage {
                response_model: Some("claude-haiku-5-5".into()),
                input_tokens: Some(1_000_000),
                output_tokens: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        insert(&conn, &rec).unwrap();
        let live = RequestEvent::from(&rec);
        let stored = recent(&conn, 10).unwrap();
        assert_eq!(stored, vec![live.clone()]);

        let mut p = Pricing::default();
        p.models.insert(
            "claude-opus-5-5".into(),
            crate::report::Price {
                input: 4.0,
                ..Default::default()
            },
        );
        p.models.insert(
            "claude-haiku-5-5".into(),
            crate::report::Price {
                input: 0.1,
                ..Default::default()
            },
        );
        let mut ev = live;
        ev.price(&p);
        assert_eq!((ev.cost_usd, ev.requested_cost_usd), (Some(0.1), Some(4.0)));
    }
}
