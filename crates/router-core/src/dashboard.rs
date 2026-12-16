//! Cost dashboard: totals, a time series and breakdowns over a time window.
//!
//! Every request is priced on its own (long-context bands apply per request).
//! "Requested" cost prices the same tokens at the model the client asked for;
//! `router/*` requests have no such baseline and are left out of it.
//! Numbers are `u32`/`f64` so the types map cleanly to TypeScript.

use std::collections::BTreeMap;

use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::report::Pricing;
use crate::routing::ROUTER_PREFIX;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct Totals {
    pub requests: u32,
    pub errors: u32,
    /// Served by a model other than the one requested.
    pub rerouted: u32,
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
    pub cache_write_tokens: f64,
    /// cache_read / (input + cache_write + cache_read)
    pub cache_hit_ratio: f64,
    /// Requests with a price for the model that served them.
    pub priced_requests: u32,
    pub cost_usd: f64,
    /// Requests priced on both the served and the requested model.
    pub compared_requests: u32,
    /// Cost of the compared requests on the model that served them.
    pub compared_cost_usd: f64,
    /// Cost of the compared requests on the requested model.
    pub requested_cost_usd: f64,
    /// Shadow-mode requests priced on both the actual and the decided model.
    pub shadow_requests: u32,
    pub shadow_actual_usd: f64,
    /// Same tokens on the model the router would have chosen (no cache
    /// rebuild penalty: see `replay` for the full estimate).
    pub shadow_decided_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct Bucket {
    pub start_ms: f64,
    pub requests: u32,
    pub cost_usd: f64,
    /// Compared requests only (see `Totals`).
    pub compared_cost_usd: f64,
    pub requested_cost_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct Breakdown {
    pub key: String,
    pub requests: u32,
    pub cost_usd: f64,
    pub compared_cost_usd: f64,
    pub requested_cost_usd: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct Dashboard {
    pub since_ms: f64,
    pub until_ms: f64,
    pub bucket_ms: f64,
    pub totals: Totals,
    /// Every bucket in the window, empty ones included.
    pub series: Vec<Bucket>,
    /// By the model that served the request, most expensive first.
    pub by_model: Vec<Breakdown>,
    /// By routing rule ("—" when no decision was logged).
    pub by_rule: Vec<Breakdown>,
    /// "requested → served".
    pub by_route: Vec<Breakdown>,
    /// Models seen without a price (their requests are not costed).
    pub unpriced_models: Vec<String>,
}

pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 24 * HOUR_MS;

/// Start of the bucket containing `ts`, aligned to local time
/// (`tz_offset_min` = minutes east of UTC, e.g. 60 for Rome in winter).
fn bucket_start(ts: i64, bucket_ms: i64, tz_offset_min: i32) -> i64 {
    let off = tz_offset_min as i64 * 60_000;
    (ts + off).div_euclid(bucket_ms) * bucket_ms - off
}

fn add(b: &mut Breakdown, cost: Option<f64>, compared: Option<(f64, f64)>) {
    b.requests += 1;
    b.cost_usd += cost.unwrap_or(0.0);
    if let Some((c, r)) = compared {
        b.compared_cost_usd += c;
        b.requested_cost_usd += r;
    }
}

fn sorted(m: BTreeMap<String, Breakdown>) -> Vec<Breakdown> {
    let mut v: Vec<Breakdown> = m.into_values().collect();
    v.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then(b.requests.cmp(&a.requests))
    });
    v
}

/// Builds the dashboard for `/v1/messages` requests in `[since_ms, until_ms)`.
pub fn build(
    conn: &Connection,
    since_ms: i64,
    until_ms: i64,
    bucket_ms: i64,
    tz_offset_min: i32,
    pricing: &Pricing,
) -> Result<Dashboard> {
    anyhow::ensure!(bucket_ms > 0 && until_ms > since_ms, "invalid time window");
    let mut stmt = conn.prepare(
        "SELECT ts_ms, status, requested_model,
                COALESCE(response_model, routed_model, requested_model),
                routing_mode, shadow_rule, shadow_model,
                COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
         FROM requests
         WHERE path = '/v1/messages' AND ts_ms >= ?1 AND ts_ms < ?2
         ORDER BY ts_ms",
    )?;
    type Row = (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
    );
    let rows: Vec<Row> = stmt
        .query_map(params![since_ms, until_ms], |r| {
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
                r.get(10)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    let first = bucket_start(since_ms, bucket_ms, tz_offset_min);
    let n_buckets = ((until_ms - first) + bucket_ms - 1) / bucket_ms;
    let mut series: Vec<Bucket> = (0..n_buckets.max(1))
        .map(|i| Bucket {
            start_ms: (first + i * bucket_ms) as f64,
            ..Default::default()
        })
        .collect();

    let mut t = Totals::default();
    let mut by_model: BTreeMap<String, Breakdown> = BTreeMap::new();
    let mut by_rule: BTreeMap<String, Breakdown> = BTreeMap::new();
    let mut by_route: BTreeMap<String, Breakdown> = BTreeMap::new();
    let mut unpriced: std::collections::BTreeSet<String> = Default::default();

    for (ts, status, requested, served, mode, rule, decided, inp, outp, cw, cr) in rows {
        t.requests += 1;
        if status >= 400 {
            t.errors += 1;
            continue; // failed requests carry no billable usage
        }
        let served = served.unwrap_or_else(|| "(unknown)".into());
        let requested = requested.unwrap_or_else(|| "(unknown)".into());
        if served != requested {
            t.rerouted += 1;
        }
        t.input_tokens += inp as f64;
        t.output_tokens += outp as f64;
        t.cache_write_tokens += cw as f64;
        t.cache_read_tokens += cr as f64;

        let cost = pricing.cost(&served, inp, outp, cw, cr);
        match cost {
            Some(c) => {
                t.priced_requests += 1;
                t.cost_usd += c;
            }
            None => {
                unpriced.insert(served.clone());
            }
        }
        let baseline = (!requested.starts_with(ROUTER_PREFIX))
            .then(|| pricing.cost(&requested, inp, outp, cw, cr))
            .flatten();
        let compared = cost.zip(baseline);
        if let Some((c, r)) = compared {
            t.compared_requests += 1;
            t.compared_cost_usd += c;
            t.requested_cost_usd += r;
        }
        if mode.as_deref() == Some("shadow") {
            if let (Some(c), Some(d)) = (
                cost,
                decided
                    .as_deref()
                    .and_then(|m| pricing.cost(m, inp, outp, cw, cr)),
            ) {
                t.shadow_requests += 1;
                t.shadow_actual_usd += c;
                t.shadow_decided_usd += d;
            }
        }

        let idx = ((bucket_start(ts, bucket_ms, tz_offset_min) - first) / bucket_ms) as usize;
        if let Some(b) = series.get_mut(idx) {
            b.requests += 1;
            b.cost_usd += cost.unwrap_or(0.0);
            if let Some((c, r)) = compared {
                b.compared_cost_usd += c;
                b.requested_cost_usd += r;
            }
        }
        add(
            by_model.entry(served.clone()).or_insert_with(|| Breakdown {
                key: served.clone(),
                ..Default::default()
            }),
            cost,
            compared,
        );
        let rule_key = rule.unwrap_or_else(|| "—".into());
        add(
            by_rule
                .entry(rule_key.clone())
                .or_insert_with(|| Breakdown {
                    key: rule_key,
                    ..Default::default()
                }),
            cost,
            compared,
        );
        let route_key = format!("{requested} → {served}");
        add(
            by_route
                .entry(route_key.clone())
                .or_insert_with(|| Breakdown {
                    key: route_key,
                    ..Default::default()
                }),
            cost,
            compared,
        );
    }

    let denom = t.input_tokens + t.cache_write_tokens + t.cache_read_tokens;
    t.cache_hit_ratio = if denom > 0.0 {
        t.cache_read_tokens / denom
    } else {
        0.0
    };

    Ok(Dashboard {
        since_ms: since_ms as f64,
        until_ms: until_ms as f64,
        bucket_ms: bucket_ms as f64,
        totals: t,
        series,
        by_model: sorted(by_model),
        by_rule: sorted(by_rule),
        by_route: sorted(by_route),
        unpriced_models: unpriced.into_iter().collect(),
    })
}

/// Hourly buckets up to two days, daily beyond.
pub fn bucket_for(since_ms: i64, until_ms: i64) -> i64 {
    if until_ms - since_ms <= 2 * DAY_MS {
        HOUR_MS
    } else {
        DAY_MS
    }
}

/// Timestamp of the oldest request in the log, if any.
pub fn first_request_ms(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn.query_row("SELECT MIN(ts_ms) FROM requests", [], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::Price;
    use crate::store::Store;

    #[allow(clippy::too_many_arguments)]
    fn insert(
        conn: &Connection,
        id: &str,
        ts: i64,
        status: i64,
        req: &str,
        served: &str,
        rule: Option<&str>,
        mode: Option<&str>,
        decided: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO requests (id, ts_ms, method, path, status, auth_kind, request_bytes, response_bytes, completed,
                requested_model, response_model, routing_mode, shadow_rule, shadow_model, input_tokens, output_tokens)
             VALUES (?1, ?2, 'POST', '/v1/messages', ?3, 'x-api-key', 1, 1, 1, ?4, ?5, ?6, ?7, ?8, 1000000, 0)",
            params![id, ts, status, req, served, mode, rule, decided],
        )
        .unwrap();
    }

    fn pricing() -> Pricing {
        let mut p = Pricing::default();
        for (m, input) in [("opus", 4.0), ("sonnet", 2.0), ("haiku", 0.1)] {
            p.models.insert(
                m.into(),
                Price {
                    input,
                    ..Default::default()
                },
            );
        }
        p
    }

    #[test]
    fn totals_series_and_breakdowns() {
        let db = std::env::temp_dir().join(format!("llm-router-dash-{}.db", uuid::Uuid::new_v4()));
        let conn = Store::open(&db).unwrap();
        let h = HOUR_MS;
        insert(
            &conn,
            "a",
            10 * h + 5,
            200,
            "opus",
            "haiku",
            Some("simple"),
            Some("active"),
            Some("haiku"),
        );
        insert(
            &conn,
            "b",
            10 * h + 9,
            200,
            "opus",
            "opus",
            Some("sticky"),
            Some("active"),
            Some("opus"),
        );
        insert(
            &conn,
            "c",
            12 * h,
            200,
            "router/x",
            "sonnet",
            Some("default"),
            Some("active"),
            Some("sonnet"),
        );
        insert(
            &conn,
            "d",
            12 * h + 1,
            529,
            "opus",
            "opus",
            None,
            None,
            None,
        );
        insert(
            &conn,
            "e",
            13 * h,
            200,
            "opus",
            "opus",
            Some("default"),
            Some("shadow"),
            Some("sonnet"),
        );
        insert(
            &conn,
            "f",
            13 * h + 2,
            200,
            "mystery",
            "mystery",
            None,
            None,
            None,
        );
        insert(&conn, "out", 20 * h, 200, "opus", "opus", None, None, None); // outside the window

        let d = build(&conn, 10 * h, 14 * h, h, 0, &pricing()).unwrap();
        let t = &d.totals;
        assert_eq!((t.requests, t.errors, t.rerouted), (6, 1, 2));
        assert_eq!(t.priced_requests, 4);
        assert!((t.cost_usd - (0.1 + 4.0 + 2.0 + 4.0)).abs() < 1e-9);
        // router/x has no baseline; mystery has no price.
        assert_eq!(t.compared_requests, 3);
        assert!((t.compared_cost_usd - 8.1).abs() < 1e-9);
        assert!((t.requested_cost_usd - 12.0).abs() < 1e-9);
        assert_eq!(
            (t.shadow_requests, t.shadow_actual_usd, t.shadow_decided_usd),
            (1, 4.0, 2.0)
        );
        assert_eq!(d.unpriced_models, vec!["mystery".to_string()]);

        assert_eq!(d.series.len(), 4, "10h..14h hourly, empty 11h included");
        assert_eq!(
            d.series.iter().map(|b| b.requests).collect::<Vec<_>>(),
            vec![2, 0, 1, 2]
        );
        assert!((d.series[0].requested_cost_usd - 8.0).abs() < 1e-9);

        assert_eq!(d.by_model[0].key, "opus");
        assert!(d
            .by_route
            .iter()
            .any(|r| r.key == "opus → haiku" && r.requests == 1));
        assert!(d.by_rule.iter().any(|r| r.key == "—"));
    }

    #[test]
    fn buckets_align_to_local_time() {
        // 23:30 UTC on day 0 is 00:30 on day 1 in UTC+1: it opens day 1's bucket.
        let ts = DAY_MS - 30 * 60_000;
        assert_eq!(bucket_start(ts, DAY_MS, 60), DAY_MS - HOUR_MS);
        assert_eq!(bucket_start(ts, DAY_MS, 0), 0);
        assert_eq!(bucket_for(0, DAY_MS), HOUR_MS);
        assert_eq!(bucket_for(0, 7 * DAY_MS), DAY_MS);
    }
}
