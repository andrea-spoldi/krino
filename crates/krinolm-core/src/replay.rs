//! Replay: re-runs a router config over the request log.
//!
//! Requests are replayed in time order through a fresh engine, with time
//! simulated from the logged timestamps, so sticky sessions and their TTL
//! behave as they would have. Each replayed decision is compared with the
//! model that actually served the request and with the decision logged at the
//! time (shadow or active), and priced with the same method as the shadow
//! report.
//!
//! Limits: the log keeps no system prompt text and keeps the last user message
//! only when the proxy ran with `--log-prompts`. Rules that read text are
//! evaluated against what is available, and the report says how many requests
//! were affected.

use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

use crate::features::RequestFeatures;
use crate::report::{estimate_decisions, DecisionRow, Pricing, ShadowReport};
use crate::routing::Engine;

#[derive(Debug, Clone, Serialize)]
pub struct ReplayExample {
    pub ts_ms: i64,
    pub requested: String,
    pub actual: String,
    pub logged: Option<String>,
    pub replayed: String,
    pub rule: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ReplayReport {
    /// /v1/messages requests in the window (successful ones).
    pub rows_read: i64,
    pub replayed: i64,
    /// Rows logged without features (should not happen for /v1/messages).
    pub skipped_no_features: i64,
    /// Rows whose profile has `last_user_message` rules but whose text was not
    /// logged (proxy ran without --log-prompts): those rules could not match.
    pub missing_user_text: i64,
    /// Rows whose profile has `system_prompt` rules: never evaluable, the
    /// system prompt is not logged.
    pub system_rules_unevaluable: i64,
    /// Rows that had a decision logged at the time.
    pub logged_decisions: i64,
    /// ...of which the replayed decision picks a different model.
    pub changed_vs_logged: i64,
    /// Replayed decisions vs the model that actually served each request.
    pub estimate: ShadowReport,
    pub examples: Vec<ReplayExample>,
    /// Every replayed decision, in log order (for comparing two configs).
    #[serde(skip)]
    pub decisions: Vec<ReplayedRequest>,
}

/// One replayed request.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayedRequest {
    pub ts_ms: i64,
    pub requested: String,
    pub actual: String,
    pub decided: String,
    pub rule: String,
}

type Row = (
    i64,            // ts_ms
    String,         // session
    Option<String>, // features_json
    Option<String>, // last_user_text
    String,         // actual model
    Option<String>, // logged decision model
    i64,
    i64,
    i64,
    i64,
);

pub fn run(
    conn: &Connection,
    engine: &Engine,
    since_ms: i64,
    pricing: Option<&Pricing>,
    max_examples: usize,
) -> Result<ReplayReport> {
    let mut stmt = conn.prepare(
        "SELECT ts_ms, COALESCE(session_key, id), features_json, last_user_text,
                COALESCE(response_model, routed_model, requested_model, '(unknown)'),
                shadow_model,
                COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
         FROM requests
         WHERE ts_ms >= ?1 AND path = '/v1/messages' AND status < 400
         ORDER BY ts_ms, rowid",
    )?;
    let rows: Vec<Row> = stmt
        .query_map(params![since_ms], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut rep = ReplayReport::default();
    let base = Instant::now();
    let first_ts = rows.first().map(|r| r.0).unwrap_or(0);
    let mut decided: Vec<(i64, DecisionRow)> = Vec::with_capacity(rows.len());

    for (ts, session, features_json, user_text, actual, logged, inp, outp, cw, cr) in rows {
        rep.rows_read += 1;
        let Some(mut f) =
            features_json.and_then(|j| serde_json::from_str::<RequestFeatures>(&j).ok())
        else {
            rep.skipped_no_features += 1;
            continue;
        };
        let (user_rules, system_rules) = engine.text_rules(&f);
        if user_rules && user_text.is_none() {
            rep.missing_user_text += 1;
        }
        if system_rules {
            rep.system_rules_unevaluable += 1;
        }
        f.texts.last_human = user_text.unwrap_or_default();

        let at = base + Duration::from_millis((ts - first_ts).max(0) as u64);
        let d = engine.decide_at_instant(&f, at);
        rep.replayed += 1;

        let differs_from_logged = logged.as_ref().is_some_and(|l| *l != d.model);
        if logged.is_some() {
            rep.logged_decisions += 1;
            if differs_from_logged {
                rep.changed_vs_logged += 1;
            }
        }
        let interesting = differs_from_logged || (logged.is_none() && d.model != actual);
        if interesting && rep.examples.len() < max_examples {
            rep.examples.push(ReplayExample {
                ts_ms: ts,
                requested: f.model.clone().unwrap_or_default(),
                actual: actual.clone(),
                logged: logged.clone(),
                replayed: d.model.clone(),
                rule: d.rule.clone(),
                reason: d.reason.clone(),
            });
        }
        rep.decisions.push(ReplayedRequest {
            ts_ms: ts,
            requested: f.model.clone().unwrap_or_default(),
            actual: actual.clone(),
            decided: d.model.clone(),
            rule: d.rule.clone(),
        });
        decided.push((
            ts,
            DecisionRow {
                session,
                actual,
                decided: d.model,
                rule: d.rule,
                input: inp,
                output: outp,
                cache_write: cw,
                cache_read: cr,
            },
        ));
    }

    // The estimate needs rows grouped by session, in time order.
    decided.sort_by(|(ta, a), (tb, b)| a.session.cmp(&b.session).then(ta.cmp(tb)));
    rep.estimate = estimate_decisions(decided.into_iter().map(|(_, r)| r).collect(), pricing);
    Ok(rep)
}

pub fn render(rep: &ReplayReport) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    let e = &rep.estimate;
    let _ = writeln!(o, "== krino replay ==");
    let _ = writeln!(
        o,
        "requests replayed: {} of {}   different model than actually used: {} ({:.0}%)   switches inside sessions: {}",
        rep.replayed,
        rep.rows_read,
        e.changed,
        100.0 * e.changed as f64 / e.requests.max(1) as f64,
        e.session_switches
    );
    if rep.logged_decisions > 0 {
        let _ = writeln!(
            o,
            "vs decisions logged at the time: {} of {} would change",
            rep.changed_vs_logged, rep.logged_decisions
        );
    }
    match (e.actual_cost_usd, e.shadow_cost_usd) {
        (Some(a), Some(s)) => {
            let delta = if a > 0.0 { (s - a) / a * 100.0 } else { 0.0 };
            let _ = writeln!(
                o,
                "cost on {} priced requests: actual ${a:.4}  with this config ${s:.4}  ({delta:+.1}%)",
                e.priced_requests
            );
        }
        _ => {
            let _ = writeln!(
                o,
                "cost: add prices to the config (models.*.price) or pass --pricing"
            );
        }
    }
    if rep.missing_user_text > 0 {
        let _ = writeln!(
            o,
            "warning: {} requests had no logged prompt text, so `last_user_message` rules could not match them (run the proxy with --log-prompts to replay those rules)",
            rep.missing_user_text
        );
    }
    if rep.system_rules_unevaluable > 0 {
        let _ = writeln!(
            o,
            "warning: `system_prompt` rules cannot be replayed (the system prompt is not logged); affected requests: {}",
            rep.system_rules_unevaluable
        );
    }
    if rep.skipped_no_features > 0 {
        let _ = writeln!(
            o,
            "skipped (no features logged): {}",
            rep.skipped_no_features
        );
    }
    let _ = writeln!(o, "\nactual -> with this config:");
    for m in &e.matrix {
        let _ = writeln!(o, "{:>6}  {} -> {}", m.count, m.actual, m.shadow);
    }
    let _ = writeln!(o, "by rule:");
    for r in &e.by_rule {
        let _ = writeln!(o, "{:>6}  {}", r.count, r.key);
    }
    if !rep.examples.is_empty() {
        let _ = writeln!(o, "\nexamples of changed decisions:");
        for x in &rep.examples {
            let logged = x
                .logged
                .as_deref()
                .map(|l| format!(" logged={l}"))
                .unwrap_or_default();
            let _ = writeln!(
                o,
                "  ts={} requested={} actual={}{} -> {} [{}]",
                x.ts_ms, x.requested, x.actual, logged, x.replayed, x.rule
            );
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{self, Texts};
    use crate::router_config::RouterConfig;
    use crate::store::{insert, LogRecord, Store};
    use crate::usage::Usage;
    use serde_json::json;

    fn engine() -> Engine {
        Engine::new(RouterConfig::from_yaml(include_str!("../../../router.example.yaml")).unwrap())
            .unwrap()
    }

    fn rec(
        id: &str,
        ts: i64,
        body: serde_json::Value,
        logged_prompt: bool,
        shadow: Option<&str>,
    ) -> LogRecord {
        let f = features::extract(&body, logged_prompt);
        LogRecord {
            id: id.into(),
            ts_ms: ts,
            method: "POST".into(),
            path: "/v1/messages".into(),
            status: 200,
            auth_kind: "x-api-key".into(),
            completed: true,
            usage: Usage {
                response_model: f.model.clone(),
                input_tokens: Some(10),
                output_tokens: Some(10),
                cache_read_input_tokens: Some(1_000_000),
                ..Default::default()
            },
            decision: shadow.map(|m| crate::routing::Decision {
                profile: "bilanciato".into(),
                rule: "old".into(),
                tier: "-".into(),
                model: m.into(),
                effort: None,
                reason: String::new(),
                budget: None,
            }),
            routing_mode: shadow.map(|_| "shadow".into()),
            features: Some(RequestFeatures {
                texts: Texts::default(),
                ..f
            }),
            ..Default::default()
        }
    }

    fn opus(system: &str, msgs: serde_json::Value) -> serde_json::Value {
        json!({"model": "claude-opus-5-5", "max_tokens": 4000, "system": system,
               "tools": [{"name": "t", "input_schema": {}}], "messages": msgs})
    }

    #[test]
    fn replays_in_time_order_with_sticky_sessions() {
        let db = std::env::temp_dir().join(format!("krinolm-replay-{}.db", uuid::Uuid::new_v4()));
        let conn = Store::open(&db).unwrap();
        // Session A: starts with a simple question (prompt logged) -> haiku,
        // then a second turn stays pinned to haiku.
        let first = json!([{"role": "user", "content": "Spiega cosa fa la funzione parse"}]);
        let second = json!([
            {"role": "user", "content": "Spiega cosa fa la funzione parse"},
            {"role": "assistant", "content": "..."},
            {"role": "user", "content": "e questa?"}
        ]);
        insert(
            &conn,
            &rec(
                "a1",
                1_000,
                opus("A", first),
                true,
                Some("claude-sonnet-5-5"),
            ),
        )
        .unwrap();
        insert(&conn, &rec("a2", 2_000, opus("A", second), true, None)).unwrap();
        // Session B: no prompt logged -> keyword rules can't match -> default tier (sonnet).
        let b = json!([{"role": "user", "content": "Spiega cosa fa questo"}]);
        insert(&conn, &rec("b1", 3_000, opus("B", b), false, None)).unwrap();

        let mut pricing = Pricing::default();
        pricing.merge_router_config(&engine().config());
        let rep = run(&conn, &engine(), 0, Some(&pricing), 10).unwrap();

        assert_eq!((rep.rows_read, rep.replayed), (3, 3));
        assert_eq!(rep.missing_user_text, 1);
        assert_eq!(rep.system_rules_unevaluable, 0);
        assert_eq!((rep.logged_decisions, rep.changed_vs_logged), (1, 1));
        let rules: Vec<_> = rep
            .estimate
            .by_rule
            .iter()
            .map(|r| (r.key.as_str(), r.count))
            .collect();
        assert!(rules.contains(&("domande-semplici", 1)), "{rules:?}");
        assert!(rules.contains(&("sticky", 1)), "{rules:?}");
        assert!(rules.contains(&("default", 1)), "{rules:?}");
        assert_eq!(rep.estimate.changed, 3, "all three move off opus");
        assert_eq!(rep.estimate.session_switches, 0);
        // 3M cache reads on opus ($0.20) vs 2M on haiku ($0.01) + 1M on sonnet ($0.10).
        let s = rep.estimate.shadow_cost_usd.unwrap();
        let a = rep.estimate.actual_cost_usd.unwrap();
        assert!(s < a, "{s} vs {a}");
        assert!(!rep.examples.is_empty());
        assert_eq!(rep.decisions.len(), 3);
        assert_eq!(rep.decisions[0].decided, "claude-haiku-5-5");
        assert!(render(&rep).contains("warning: 1 requests had no logged prompt text"));
    }
}
