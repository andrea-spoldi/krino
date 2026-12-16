//! Aggregations over the request log, answering the Step 1 questions:
//! auth mode, endpoints and betas in use, models chosen by the client, where
//! the tokens (and money) go, cache effectiveness, and session identification.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// USD per million tokens. Fill from Anthropic's pricing page.
/// `cache_write` is the 5-minute cache write rate.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    /// Higher rates for requests whose prompt (input + cache writes + cache
    /// reads) exceeds a threshold, e.g. Claude Haiku 5.5 above 100k tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPrice>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LongContextPrice {
    pub above_tokens: u64,
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

impl Price {
    /// Cost in USD of one request. The long-context band is chosen per
    /// request, so callers must not pass aggregated token counts.
    pub fn request_cost(&self, input: i64, output: i64, cache_write: i64, cache_read: i64) -> f64 {
        let prompt = (input + cache_write + cache_read).max(0) as u64;
        let (i, o, cw, cr) = match self.long_context {
            Some(lc) if prompt > lc.above_tokens => {
                (lc.input, lc.output, lc.cache_write, lc.cache_read)
            }
            _ => (self.input, self.output, self.cache_write, self.cache_read),
        };
        (input as f64 * i + output as f64 * o + cache_write as f64 * cw + cache_read as f64 * cr)
            / 1_000_000.0
    }
}

/// Model-name prefix -> price. The longest matching prefix wins, so
/// "claude-opus-5" covers dated variants.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Pricing {
    pub models: BTreeMap<String, Price>,
}

impl Pricing {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading pricing file {}", path.display()))?;
        Ok(serde_json::from_str(&raw)?)
    }

    /// Adds the prices declared in the router config's model catalog.
    /// Entries already present (e.g. from a pricing file) take precedence.
    pub fn merge_router_config(&mut self, cfg: &crate::router_config::RouterConfig) {
        for (name, m) in &cfg.models {
            if let Some(p) = m.price {
                self.models.entry(name.clone()).or_insert(p);
            }
        }
    }

    /// Cost of one request (see [`Price::request_cost`]).
    pub fn cost(
        &self,
        model: &str,
        input: i64,
        output: i64,
        cache_write: i64,
        cache_read: i64,
    ) -> Option<f64> {
        self.lookup(model)
            .map(|p| p.request_cost(input, output, cache_write, cache_read))
    }

    pub fn lookup(&self, model: &str) -> Option<Price> {
        self.models
            .iter()
            .filter(|(prefix, _)| model.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, p)| *p)
    }
}

#[derive(Debug, Default, Serialize)]
pub struct ModelRow {
    pub model: String,
    pub requests: i64,
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    /// cache_read / (input + cache_write + cache_read)
    pub cache_hit_ratio: f64,
    pub avg_ttfb_ms: Option<f64>,
    pub avg_total_ms: Option<f64>,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct CountRow {
    pub key: String,
    pub count: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct SessionRow {
    pub session_key: String,
    pub requests: i64,
    pub models: i64,
    pub total_tokens: i64,
    pub first_ts_ms: i64,
    pub last_ts_ms: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct MatrixRow {
    pub actual: String,
    pub shadow: String,
    pub count: i64,
}

/// Shadow routing outcome: what the router would have done, and at what cost.
#[derive(Debug, Default, Serialize)]
pub struct ShadowReport {
    pub requests: i64,
    /// Requests where the shadow model differs from the model actually used.
    pub changed: i64,
    pub matrix: Vec<MatrixRow>,
    pub by_rule: Vec<CountRow>,
    /// Times the shadow model changed inside a session (each costs a cache rewrite).
    pub session_switches: i64,
    /// Requests where both the actual and the shadow model have a price.
    pub priced_requests: i64,
    pub actual_cost_usd: Option<f64>,
    pub shadow_cost_usd: Option<f64>,
}

/// Active routing outcome: what was actually done and what it saved.
#[derive(Debug, Default, Serialize)]
pub struct ActiveReport {
    pub requests: i64,
    /// Served by a model other than the one the client asked for.
    pub rerouted: i64,
    pub retries_after_400: i64,
    pub fallbacks: i64,
    /// requested -> served
    pub matrix: Vec<MatrixRow>,
    pub by_rule: Vec<CountRow>,
    /// Kind of change made to request bodies (model, removed, thinking, effort, max_tokens).
    pub adaptations: Vec<CountRow>,
    pub priced_requests: i64,
    pub actual_cost_usd: Option<f64>,
    /// Same tokens priced at the requested model.
    pub baseline_cost_usd: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub since_ms: i64,
    pub total_requests: i64,
    pub errors: i64,
    pub incomplete: i64,
    pub by_model: Vec<ModelRow>,
    pub by_path: Vec<CountRow>,
    pub by_client: Vec<CountRow>,
    pub by_auth: Vec<CountRow>,
    pub betas: Vec<CountRow>,
    pub stop_reasons: Vec<CountRow>,
    pub error_types: Vec<CountRow>,
    pub distinct_sessions: i64,
    pub sessions_with_model_switch: i64,
    pub top_sessions: Vec<SessionRow>,
    pub total_cost_usd: Option<f64>,
    pub shadow: Option<ShadowReport>,
    pub active: Option<ActiveReport>,
}

fn counts(conn: &Connection, sql: &str, since: i64) -> Result<Vec<CountRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(params![since], |r| {
            Ok(CountRow {
                key: r
                    .get::<_, Option<String>>(0)?
                    .unwrap_or_else(|| "(none)".into()),
                count: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn build(conn: &Connection, since_ms: i64, pricing: Option<&Pricing>) -> Result<Report> {
    let mut rep = Report {
        since_ms,
        ..Default::default()
    };

    (rep.total_requests, rep.errors, rep.incomplete) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(status >= 400),0), COALESCE(SUM(completed = 0),0)
         FROM requests WHERE ts_ms >= ?1",
        params![since_ms],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;

    // Only Messages calls carry token usage worth aggregating.
    let mut stmt = conn.prepare(
        "SELECT COALESCE(response_model, requested_model, '(unknown)') AS m,
                COUNT(*),
                COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
                COALESCE(SUM(cache_creation_tokens),0), COALESCE(SUM(cache_read_tokens),0),
                AVG(ttfb_ms), AVG(total_ms)
         FROM requests
         WHERE ts_ms >= ?1 AND path = '/v1/messages'
         GROUP BY m ORDER BY COUNT(*) DESC",
    )?;
    rep.by_model = stmt
        .query_map(params![since_ms], |r| {
            Ok(ModelRow {
                model: r.get(0)?,
                requests: r.get(1)?,
                input: r.get(2)?,
                output: r.get(3)?,
                cache_write: r.get(4)?,
                cache_read: r.get(5)?,
                avg_ttfb_ms: r.get(6)?,
                avg_total_ms: r.get(7)?,
                ..Default::default()
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Costs are computed request by request: long-context price bands apply
    // per request, so pricing aggregated totals would be wrong.
    let mut costs: BTreeMap<String, f64> = BTreeMap::new();
    if let Some(p) = pricing {
        let mut stmt = conn.prepare(
            "SELECT COALESCE(response_model, requested_model, '(unknown)'),
                    COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                    COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
             FROM requests WHERE ts_ms >= ?1 AND path = '/v1/messages'",
        )?;
        let mut rows = stmt.query(params![since_ms])?;
        while let Some(r) = rows.next()? {
            let model: String = r.get(0)?;
            if let Some(c) = p.cost(&model, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?) {
                *costs.entry(model).or_default() += c;
            }
        }
    }
    for row in &mut rep.by_model {
        let denom = (row.input + row.cache_write + row.cache_read) as f64;
        row.cache_hit_ratio = if denom > 0.0 {
            row.cache_read as f64 / denom
        } else {
            0.0
        };
        row.cost_usd = costs.get(&row.model).copied();
    }
    rep.total_cost_usd = (!costs.is_empty()).then(|| costs.values().sum());

    rep.by_path = counts(conn,
        "SELECT method || ' ' || path, COUNT(*) FROM requests WHERE ts_ms >= ?1 GROUP BY 1 ORDER BY 2 DESC", since_ms)?;
    rep.by_client = counts(conn,
        "SELECT user_agent, COUNT(*) FROM requests WHERE ts_ms >= ?1 GROUP BY 1 ORDER BY 2 DESC LIMIT 10", since_ms)?;
    rep.by_auth = counts(
        conn,
        "SELECT auth_kind, COUNT(*) FROM requests WHERE ts_ms >= ?1 GROUP BY 1 ORDER BY 2 DESC",
        since_ms,
    )?;
    rep.betas = counts(conn,
        "SELECT anthropic_beta, COUNT(*) FROM requests WHERE ts_ms >= ?1 AND anthropic_beta IS NOT NULL GROUP BY 1 ORDER BY 2 DESC", since_ms)?;
    rep.stop_reasons = counts(conn,
        "SELECT stop_reason, COUNT(*) FROM requests WHERE ts_ms >= ?1 AND path = '/v1/messages' GROUP BY 1 ORDER BY 2 DESC", since_ms)?;
    rep.error_types = counts(conn,
        "SELECT COALESCE(error_type, 'http_' || status), COUNT(*) FROM requests WHERE ts_ms >= ?1 AND status >= 400 GROUP BY 1 ORDER BY 2 DESC", since_ms)?;

    (rep.distinct_sessions, rep.sessions_with_model_switch) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(n_models > 1),0) FROM (
             SELECT session_key, COUNT(DISTINCT COALESCE(response_model, requested_model)) AS n_models
             FROM requests WHERE ts_ms >= ?1 AND session_key IS NOT NULL AND path = '/v1/messages'
             GROUP BY session_key)",
        params![since_ms],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let mut stmt = conn.prepare(
        "SELECT session_key, COUNT(*),
                COUNT(DISTINCT COALESCE(response_model, requested_model)),
                COALESCE(SUM(COALESCE(input_tokens,0) + COALESCE(output_tokens,0)
                           + COALESCE(cache_creation_tokens,0) + COALESCE(cache_read_tokens,0)),0) AS tot,
                MIN(ts_ms), MAX(ts_ms)
         FROM requests
         WHERE ts_ms >= ?1 AND session_key IS NOT NULL AND path = '/v1/messages'
         GROUP BY session_key ORDER BY tot DESC LIMIT 10",
    )?;
    rep.top_sessions = stmt
        .query_map(params![since_ms], |r| {
            Ok(SessionRow {
                session_key: r.get(0)?,
                requests: r.get(1)?,
                models: r.get(2)?,
                total_tokens: r.get(3)?,
                first_ts_ms: r.get(4)?,
                last_ts_ms: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    rep.shadow = shadow(conn, since_ms, pricing)?;
    rep.active = active(conn, since_ms, pricing)?;
    Ok(rep)
}

/// Estimates the cost the shadow decisions would have had.
///
/// Token counts are taken from the real response and priced at the shadow
/// model's rates (assumes a similar output length). When the shadow model
/// changes inside a session, that request's cache reads are priced as cache
/// writes, because the new model would have had to rebuild the cache.
fn shadow(
    conn: &Connection,
    since_ms: i64,
    pricing: Option<&Pricing>,
) -> Result<Option<ShadowReport>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(session_key, id), COALESCE(response_model, requested_model, '(unknown)'),
                shadow_model, COALESCE(shadow_rule, '?'),
                COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
         FROM requests
         WHERE ts_ms >= ?1 AND path = '/v1/messages' AND shadow_model IS NOT NULL AND status < 400
               AND (routing_mode IS NULL OR routing_mode = 'shadow')
         ORDER BY COALESCE(session_key, id), ts_ms",
    )?;
    type Row = (String, String, String, String, i64, i64, i64, i64);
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
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    let rows = rows
        .into_iter()
        .map(
            |(session, actual, decided, rule, input, output, cache_write, cache_read)| {
                DecisionRow {
                    session,
                    actual,
                    decided,
                    rule,
                    input,
                    output,
                    cache_write,
                    cache_read,
                }
            },
        )
        .collect();
    Ok(Some(estimate_decisions(rows, pricing)))
}

/// One logged request with the model actually used and the model a routing
/// decision picked.
#[derive(Debug, Clone)]
pub struct DecisionRow {
    pub session: String,
    pub actual: String,
    pub decided: String,
    pub rule: String,
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
}

/// Compares decisions with what actually happened. `rows` must be ordered by
/// session, then time: a change of decided model inside a session prices that
/// request's cache reads as cache writes (the new model rebuilds the cache).
pub fn estimate_decisions(rows: Vec<DecisionRow>, pricing: Option<&Pricing>) -> ShadowReport {
    let mut out = ShadowReport::default();
    let mut matrix: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut rules: BTreeMap<String, i64> = BTreeMap::new();
    let (mut actual_cost, mut shadow_cost) = (0.0, 0.0);
    let mut prev: Option<(String, String)> = None; // (session, decided model)

    for r in rows {
        out.requests += 1;
        if r.decided != r.actual {
            out.changed += 1;
        }
        *matrix
            .entry((r.actual.clone(), r.decided.clone()))
            .or_default() += 1;
        *rules.entry(r.rule.clone()).or_default() += 1;

        let switched = matches!(&prev, Some((s, m)) if *s == r.session && *m != r.decided);
        if switched {
            out.session_switches += 1;
        }
        let (s_cw, s_cr) = if switched {
            (r.cache_write + r.cache_read, 0)
        } else {
            (r.cache_write, r.cache_read)
        };
        if let Some(p) = pricing {
            if let (Some(a), Some(sc)) = (
                p.cost(&r.actual, r.input, r.output, r.cache_write, r.cache_read),
                p.cost(&r.decided, r.input, r.output, s_cw, s_cr),
            ) {
                out.priced_requests += 1;
                actual_cost += a;
                shadow_cost += sc;
            }
        }
        prev = Some((r.session, r.decided));
    }

    out.matrix = matrix
        .into_iter()
        .map(|((actual, shadow), count)| MatrixRow {
            actual,
            shadow,
            count,
        })
        .collect();
    out.matrix.sort_by_key(|m| std::cmp::Reverse(m.count));
    out.by_rule = rules
        .into_iter()
        .map(|(key, count)| CountRow { key, count })
        .collect();
    out.by_rule.sort_by_key(|r| std::cmp::Reverse(r.count));
    if out.priced_requests > 0 {
        out.actual_cost_usd = Some(actual_cost);
        out.shadow_cost_usd = Some(shadow_cost);
    }
    out
}

/// Summarizes requests served in active mode. The baseline prices the same
/// tokens at the model the client asked for (a `router/*` request has no
/// baseline and is left out of the cost comparison).
fn active(
    conn: &Connection,
    since_ms: i64,
    pricing: Option<&Pricing>,
) -> Result<Option<ActiveReport>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(requested_model, '(unknown)'),
                COALESCE(response_model, routed_model, '(unknown)'),
                COALESCE(shadow_rule, '?'), adaptations, fallback,
                COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
         FROM requests
         WHERE ts_ms >= ?1 AND path = '/v1/messages' AND routing_mode = 'active' AND status < 400",
    )?;
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
    );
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
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut out = ActiveReport::default();
    let mut matrix: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut rules: BTreeMap<String, i64> = BTreeMap::new();
    let mut kinds: BTreeMap<String, i64> = BTreeMap::new();
    let (mut actual_cost, mut baseline_cost) = (0.0, 0.0);
    for (requested, served, rule, adaptations, fallback, inp, outp, cw, cr) in rows {
        out.requests += 1;
        if served != requested {
            out.rerouted += 1;
        }
        if let Some(fb) = &fallback {
            for step in fb.split(';') {
                if step.starts_with("400") {
                    out.retries_after_400 += 1;
                } else {
                    out.fallbacks += 1;
                }
            }
        }
        for a in adaptations.iter().flat_map(|a| a.split(',')) {
            let kind = a.split(':').next().unwrap_or(a).to_string();
            *kinds.entry(kind).or_default() += 1;
        }
        *matrix
            .entry((requested.clone(), served.clone()))
            .or_default() += 1;
        *rules.entry(rule).or_default() += 1;
        if let Some(p) = pricing {
            if let (Some(a), Some(b)) = (
                p.cost(&served, inp, outp, cw, cr),
                p.cost(&requested, inp, outp, cw, cr),
            ) {
                out.priced_requests += 1;
                actual_cost += a;
                baseline_cost += b;
            }
        }
    }
    out.matrix = matrix
        .into_iter()
        .map(|((actual, shadow), count)| MatrixRow {
            actual,
            shadow,
            count,
        })
        .collect();
    out.matrix.sort_by_key(|m| std::cmp::Reverse(m.count));
    let to_rows = |m: BTreeMap<String, i64>| {
        let mut v: Vec<CountRow> = m
            .into_iter()
            .map(|(key, count)| CountRow { key, count })
            .collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.count));
        v
    };
    out.by_rule = to_rows(rules);
    out.adaptations = to_rows(kinds);
    if out.priced_requests > 0 {
        out.actual_cost_usd = Some(actual_cost);
        out.baseline_cost_usd = Some(baseline_cost);
    }
    Ok(Some(out))
}

/// Human-readable rendering for the terminal.
pub fn render(rep: &Report) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    let _ = writeln!(o, "== llm-router report ==");
    let _ = writeln!(
        o,
        "requests: {}   errors (>=400): {}   incomplete: {}",
        rep.total_requests, rep.errors, rep.incomplete
    );
    if let Some(c) = rep.total_cost_usd {
        let _ = writeln!(o, "estimated cost: ${c:.4}");
    }

    let _ = writeln!(o, "\n-- /v1/messages by model --");
    let _ = writeln!(
        o,
        "{:<32} {:>6} {:>11} {:>10} {:>11} {:>12} {:>6} {:>8} {:>9} {:>10}",
        "model",
        "reqs",
        "input",
        "output",
        "cache_wr",
        "cache_rd",
        "hit%",
        "ttfb_ms",
        "total_ms",
        "cost$"
    );
    for m in &rep.by_model {
        let _ = writeln!(
            o,
            "{:<32} {:>6} {:>11} {:>10} {:>11} {:>12} {:>5.1}% {:>8} {:>9} {:>10}",
            truncate(&m.model, 32),
            m.requests,
            m.input,
            m.output,
            m.cache_write,
            m.cache_read,
            m.cache_hit_ratio * 100.0,
            m.avg_ttfb_ms
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into()),
            m.avg_total_ms
                .map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "-".into()),
            m.cost_usd
                .map(|v| format!("{v:.4}"))
                .unwrap_or_else(|| "-".into()),
        );
    }

    let sections: [(&str, &Vec<CountRow>); 6] = [
        ("endpoints", &rep.by_path),
        ("clients (user-agent)", &rep.by_client),
        ("auth kind", &rep.by_auth),
        ("anthropic-beta values", &rep.betas),
        ("stop reasons", &rep.stop_reasons),
        ("errors", &rep.error_types),
    ];
    for (title, rows) in sections {
        let _ = writeln!(o, "\n-- {title} --");
        if rows.is_empty() {
            let _ = writeln!(o, "(none)");
        }
        for r in rows {
            let _ = writeln!(o, "{:>6}  {}", r.count, truncate(&r.key, 110));
        }
    }

    let _ = writeln!(
        o,
        "\n-- sessions --\ndistinct session keys: {}   with >1 model: {}",
        rep.distinct_sessions, rep.sessions_with_model_switch
    );
    for srow in &rep.top_sessions {
        let mins = (srow.last_ts_ms - srow.first_ts_ms) as f64 / 60_000.0;
        let _ = writeln!(
            o,
            "{}  reqs={:<5} models={} tokens={:<10} span={:.1}min",
            srow.session_key, srow.requests, srow.models, srow.total_tokens, mins
        );
    }
    if let Some(a) = &rep.active {
        let _ = writeln!(o, "\n-- active routing --");
        let _ = writeln!(
            o,
            "requests: {}   served by another model: {} ({:.0}%)   retries after 400: {}   fallbacks: {}",
            a.requests,
            a.rerouted,
            100.0 * a.rerouted as f64 / a.requests.max(1) as f64,
            a.retries_after_400,
            a.fallbacks
        );
        match (a.actual_cost_usd, a.baseline_cost_usd) {
            (Some(act), Some(base)) => {
                let delta = if base > 0.0 {
                    (act - base) / base * 100.0
                } else {
                    0.0
                };
                let _ = writeln!(
                    o,
                    "cost on {} priced requests: actual ${act:.4}  on requested models ${base:.4}  ({delta:+.1}%)",
                    a.priced_requests
                );
            }
            _ => {
                let _ = writeln!(
                    o,
                    "cost: add prices to router.yaml (models.*.price) or pass --pricing"
                );
            }
        }
        let _ = writeln!(o, "requested -> served:");
        for m in &a.matrix {
            let _ = writeln!(o, "{:>6}  {} -> {}", m.count, m.actual, m.shadow);
        }
        let _ = writeln!(o, "by rule:");
        for r in &a.by_rule {
            let _ = writeln!(o, "{:>6}  {}", r.count, r.key);
        }
        if !a.adaptations.is_empty() {
            let _ = writeln!(o, "request changes:");
            for r in &a.adaptations {
                let _ = writeln!(o, "{:>6}  {}", r.count, r.key);
            }
        }
    }
    if let Some(sh) = &rep.shadow {
        let _ = writeln!(o, "\n-- shadow routing --");
        let _ = writeln!(
            o,
            "requests: {}   would change model: {} ({:.0}%)   switches inside sessions: {}",
            sh.requests,
            sh.changed,
            100.0 * sh.changed as f64 / sh.requests.max(1) as f64,
            sh.session_switches
        );
        match (sh.actual_cost_usd, sh.shadow_cost_usd) {
            (Some(a), Some(s)) => {
                let delta = if a > 0.0 { (s - a) / a * 100.0 } else { 0.0 };
                let _ = writeln!(
                    o,
                    "cost on {} priced requests: actual ${a:.4}  shadow ${s:.4}  ({delta:+.1}%)",
                    sh.priced_requests
                );
            }
            _ => {
                let _ = writeln!(
                    o,
                    "cost: add prices to router.yaml (models.*.price) or pass --pricing"
                );
            }
        }
        let _ = writeln!(o, "actual -> shadow:");
        for m in &sh.matrix {
            let _ = writeln!(o, "{:>6}  {} -> {}", m.count, m.actual, m.shadow);
        }
        let _ = writeln!(o, "by rule:");
        for r in &sh.by_rule {
            let _ = writeln!(o, "{:>6}  {}", r.count, r.key);
        }
    }
    o
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_context_band_is_applied_per_request() {
        let p = Price {
            input: 0.10,
            output: 0.50,
            cache_write: 0.125,
            cache_read: 0.01,
            long_context: Some(LongContextPrice {
                above_tokens: 100_000,
                input: 0.50,
                output: 2.50,
                cache_write: 0.625,
                cache_read: 0.05,
            }),
        };
        // 100k prompt tokens exactly: base band.
        assert!((p.request_cost(100_000, 0, 0, 0) - 0.01).abs() < 1e-12);
        // Cache reads count toward the threshold: 10k input + 95k cache read -> long band.
        let c = p.request_cost(10_000, 1_000, 0, 95_000);
        let expected = (10_000.0 * 0.50 + 1_000.0 * 2.50 + 95_000.0 * 0.05) / 1e6;
        assert!((c - expected).abs() < 1e-12, "{c} vs {expected}");
    }

    #[test]
    fn example_pricing_file_loads() {
        let p: Pricing =
            serde_json::from_str(include_str!("../../../pricing.example.json")).unwrap();
        let opus = p.lookup("claude-opus-5-5").unwrap();
        assert_eq!((opus.input, opus.cache_read), (4.0, 0.20));
        // "claude-opus-5" must not shadow the longer "claude-opus-5-5" entry.
        assert_eq!(p.lookup("claude-opus-5-5-20260922").unwrap().input, 4.0);
        assert_eq!(p.lookup("claude-opus-5").unwrap().input, 5.0);
        assert!(p.lookup("claude-haiku-5-5").unwrap().long_context.is_some());
    }

    #[test]
    fn longest_prefix_wins() {
        let mut p = Pricing::default();
        p.models.insert(
            "claude-opus".into(),
            Price {
                input: 1.0,
                ..Default::default()
            },
        );
        p.models.insert(
            "claude-opus-5-5".into(),
            Price {
                input: 2.0,
                ..Default::default()
            },
        );
        assert_eq!(p.lookup("claude-opus-5-5-20260101").unwrap().input, 2.0);
        assert_eq!(p.lookup("claude-opus-4").unwrap().input, 1.0);
        assert!(p.lookup("claude-haiku-5-5").is_none());
    }
}
