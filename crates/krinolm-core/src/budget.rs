//! Spending and usage budgets.
//!
//! A budget counts what the requests in its scope cost (or how many there
//! were) over a calendar window in local time: day, week (Monday to Sunday)
//! or month. It notifies at the `warn_at` thresholds and when the limit is
//! reached; with `mode: enforce`, the routing engine also asks it before
//! sending a request (see [`BudgetGate`](crate::routing::BudgetGate)):
//!
//! - `on_exceed: downgrade`: new conversations go to `downgrade_to`; running
//!   ones keep their model (switching would rebuild the prompt cache);
//! - `on_exceed: block`: every request in scope is refused until the window
//!   resets.
//!
//! Costs are known only when a response ends, so a limit can be passed by the
//! request that crosses it and by requests already in flight. Counters are
//! rebuilt from the log at startup and on config reload, then updated as each
//! request is logged.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::report::Pricing;
use crate::router_config::{
    BudgetMetric, BudgetMode, BudgetScope, BudgetSpec, BudgetWindow, OnExceed, RouterConfig,
};
use crate::routing::{BudgetGate, GateVerdict};
use crate::store::LogRecord;

/// Where a budget stands, for UIs and logs. Times are ms since the epoch
/// (f64, so the type also works for the app's TypeScript bindings).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BudgetStatus {
    pub name: String,
    pub scope: BudgetScope,
    pub window: BudgetWindow,
    pub metric: BudgetMetric,
    pub limit: f64,
    pub used: f64,
    pub window_start_ms: f64,
    pub window_end_ms: f64,
    pub mode: BudgetMode,
    pub on_exceed: Option<OnExceed>,
    pub downgrade_to: Option<String>,
    pub level: BudgetLevel,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum BudgetLevel {
    Ok,
    /// At or above the lowest `warn_at` threshold.
    Warning,
    Exceeded,
}

/// A threshold crossed by a request.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct BudgetEvent {
    pub status: BudgetStatus,
    /// The `warn_at` fraction crossed, or 1.0 when the limit was reached.
    pub threshold: f64,
}

impl BudgetEvent {
    /// One line for logs and notifications.
    pub fn message(&self) -> String {
        let s = &self.status;
        let amount = |v: f64| match s.metric {
            BudgetMetric::CostUsd => format!("${v:.2}"),
            BudgetMetric::Requests => format!("{v:.0} requests"),
        };
        let period = match s.window {
            BudgetWindow::Day => "today",
            BudgetWindow::Week => "this week",
            BudgetWindow::Month => "this month",
        };
        if self.threshold >= 1.0 {
            let action = match (s.mode, s.on_exceed) {
                (BudgetMode::Enforce, Some(OnExceed::Block)) => {
                    "requests in its scope are now blocked".to_string()
                }
                (BudgetMode::Enforce, Some(OnExceed::Downgrade)) => format!(
                    "new conversations now go to tier '{}'",
                    s.downgrade_to.as_deref().unwrap_or("?")
                ),
                _ => "nothing is blocked (soft budget)".to_string(),
            };
            format!(
                "Budget '{}' used up: {} of {} {period}; {action}.",
                s.name,
                amount(s.used),
                amount(s.limit)
            )
        } else {
            format!(
                "Budget '{}' at {:.0}%: {} of {} {period}.",
                s.name,
                self.threshold * 100.0,
                amount(s.used),
                amount(s.limit)
            )
        }
    }
}

struct Entry {
    spec: BudgetSpec,
    start_ms: i64,
    end_ms: i64,
    used: f64,
    /// Thresholds (warn_at fractions and 1.0) already notified in this window.
    fired: Vec<f64>,
}

struct State {
    entries: Vec<Entry>,
    pricing: Pricing,
    /// For local-time window arithmetic (SQLite's date functions).
    clock: Connection,
}

pub struct BudgetTracker {
    db_path: PathBuf,
    state: Mutex<State>,
    events: tokio::sync::broadcast::Sender<BudgetEvent>,
}

/// One logged request, as far as budgets are concerned.
struct Usage<'a> {
    ts_ms: i64,
    ok: bool,
    model: Option<&'a str>,
    profile: Option<&'a str>,
    tier: Option<&'a str>,
    tokens: [i64; 4],
}

fn scope_matches(
    scope: &BudgetScope,
    model: Option<&str>,
    profile: Option<&str>,
    tier: Option<&str>,
) -> bool {
    let ok =
        |want: &Option<String>, got: Option<&str>| want.as_deref().is_none_or(|w| Some(w) == got);
    ok(&scope.model, model) && ok(&scope.profile, profile) && ok(&scope.tier, tier)
}

/// Start and end (ms) of the window containing `ts_ms`, in local time.
fn window_bounds(clock: &Connection, window: BudgetWindow, ts_ms: i64) -> (i64, i64) {
    let (start, step) = match window {
        BudgetWindow::Day => ("'start of day'", "'+1 day'"),
        // 'weekday 0' moves forward to Sunday; 6 days back is Monday.
        BudgetWindow::Week => ("'start of day', 'weekday 0', '-6 days'", "'+7 days'"),
        BudgetWindow::Month => ("'start of month'", "'+1 month'"),
    };
    let sql = format!(
        "SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime', {start}, 'utc') AS INTEGER),
                CAST(strftime('%s', ?1, 'unixepoch', 'localtime', {start}, {step}, 'utc') AS INTEGER)"
    );
    let secs = ts_ms.div_euclid(1000);
    clock
        .query_row(&sql, [secs], |r| {
            Ok((r.get::<_, i64>(0)? * 1000, r.get::<_, i64>(1)? * 1000))
        })
        // Fallback (never expected): a UTC day.
        .unwrap_or_else(|_| {
            let day = 86_400_000;
            let s = ts_ms.div_euclid(day) * day;
            (s, s + day)
        })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Entry {
    fn amount(&self, u: &Usage, pricing: &Pricing) -> f64 {
        match self.spec.metric {
            BudgetMetric::Requests => {
                if u.ok {
                    1.0
                } else {
                    0.0
                }
            }
            BudgetMetric::CostUsd => u
                .model
                .and_then(|m| pricing.cost(m, u.tokens[0], u.tokens[1], u.tokens[2], u.tokens[3]))
                .unwrap_or(0.0),
        }
    }

    /// Moves to the window containing `ts_ms` if it is a later one.
    fn roll(&mut self, clock: &Connection, ts_ms: i64) {
        if ts_ms >= self.end_ms {
            let (s, e) = window_bounds(clock, self.spec.window, ts_ms);
            self.start_ms = s;
            self.end_ms = e;
            self.used = 0.0;
            self.fired.clear();
        }
    }

    fn thresholds(&self) -> Vec<f64> {
        let mut t = self.spec.warn_at.clone();
        t.push(1.0);
        t.sort_by(f64::total_cmp);
        t.dedup();
        t
    }

    fn exceeded(&self) -> bool {
        self.used >= self.spec.limit
    }

    fn status(&self) -> BudgetStatus {
        let lowest_warn = self
            .spec
            .warn_at
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        let level = if self.exceeded() {
            BudgetLevel::Exceeded
        } else if self.used >= lowest_warn * self.spec.limit {
            BudgetLevel::Warning
        } else {
            BudgetLevel::Ok
        };
        BudgetStatus {
            name: self.spec.name.clone(),
            scope: self.spec.scope.clone(),
            window: self.spec.window,
            metric: self.spec.metric,
            limit: self.spec.limit,
            used: self.used,
            window_start_ms: self.start_ms as f64,
            window_end_ms: self.end_ms as f64,
            mode: self.spec.mode,
            on_exceed: self.spec.on_exceed,
            downgrade_to: self.spec.downgrade_to.clone(),
            level,
        }
    }
}

impl BudgetTracker {
    /// Budgets from `cfg`, counted with `pricing`, rebuilt from the log at `db_path`.
    pub fn new(cfg: &RouterConfig, pricing: Pricing, db_path: &Path) -> anyhow::Result<Self> {
        let clock = Connection::open_in_memory()?;
        let (events, _) = tokio::sync::broadcast::channel(64);
        let tracker = Self {
            db_path: db_path.to_path_buf(),
            state: Mutex::new(State {
                entries: vec![],
                pricing: Pricing::default(),
                clock,
            }),
            events,
        };
        tracker.reload(cfg, pricing);
        Ok(tracker)
    }

    /// Replaces budgets and prices and recounts from the log. Thresholds
    /// already passed in the current window are not notified again.
    pub fn reload(&self, cfg: &RouterConfig, pricing: Pricing) {
        self.reload_at(cfg, pricing, now_ms());
    }

    fn reload_at(&self, cfg: &RouterConfig, pricing: Pricing, now: i64) {
        let mut st = self.state.lock().expect("budget lock");
        let mut entries: Vec<Entry> = cfg
            .budgets
            .iter()
            .map(|spec| {
                let (start_ms, end_ms) = window_bounds(&st.clock, spec.window, now);
                Entry {
                    spec: spec.clone(),
                    start_ms,
                    end_ms,
                    used: 0.0,
                    fired: vec![],
                }
            })
            .collect();
        if let Some(since) = entries.iter().map(|e| e.start_ms).min() {
            if let Err(e) = self.load_usage(&mut entries, &pricing, since, now) {
                tracing::warn!(error = %e, "could not read the log for budgets; counting from zero");
            }
        }
        for e in &mut entries {
            let passed: Vec<f64> = e
                .thresholds()
                .into_iter()
                .filter(|t| e.used >= t * e.spec.limit)
                .collect();
            e.fired = passed;
        }
        st.entries = entries;
        st.pricing = pricing;
    }

    fn load_usage(
        &self,
        entries: &mut [Entry],
        pricing: &Pricing,
        since: i64,
        now: i64,
    ) -> anyhow::Result<()> {
        if !self.db_path.exists() {
            return Ok(());
        }
        let conn = Connection::open_with_flags(&self.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt = conn.prepare(
            "SELECT ts_ms, status, COALESCE(response_model, routed_model, requested_model),
                    shadow_profile, shadow_tier,
                    COALESCE(input_tokens,0), COALESCE(output_tokens,0),
                    COALESCE(cache_creation_tokens,0), COALESCE(cache_read_tokens,0)
             FROM requests
             WHERE path = '/v1/messages' AND ts_ms >= ?1 AND ts_ms <= ?2",
        )?;
        let mut rows = stmt.query([since, now])?;
        while let Some(r) = rows.next()? {
            let model: Option<String> = r.get(2)?;
            let profile: Option<String> = r.get(3)?;
            let tier: Option<String> = r.get(4)?;
            let status: i64 = r.get(1)?;
            let u = Usage {
                ts_ms: r.get(0)?,
                ok: (200..300).contains(&status),
                model: model.as_deref(),
                profile: profile.as_deref(),
                tier: tier.as_deref(),
                tokens: [r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?],
            };
            for e in entries.iter_mut() {
                if u.ts_ms >= e.start_ms && scope_matches(&e.spec.scope, u.model, u.profile, u.tier)
                {
                    e.used += e.amount(&u, pricing);
                }
            }
        }
        Ok(())
    }

    /// Counts a logged request and notifies thresholds it crosses.
    pub fn record(&self, rec: &LogRecord) {
        if rec.path != "/v1/messages" || rec.method != "POST" {
            return;
        }
        let model = rec
            .usage
            .response_model
            .as_deref()
            .or(rec.routed_model.as_deref())
            .or(rec.features.as_ref().and_then(|f| f.model.as_deref()));
        let u = Usage {
            ts_ms: rec.ts_ms,
            ok: (200..300).contains(&rec.status),
            model,
            profile: rec.decision.as_ref().map(|d| d.profile.as_str()),
            tier: rec.decision.as_ref().map(|d| d.tier.as_str()),
            tokens: [
                rec.usage.input_tokens.unwrap_or(0) as i64,
                rec.usage.output_tokens.unwrap_or(0) as i64,
                rec.usage.cache_creation_input_tokens.unwrap_or(0) as i64,
                rec.usage.cache_read_input_tokens.unwrap_or(0) as i64,
            ],
        };
        let mut fired = vec![];
        {
            let mut st = self.state.lock().expect("budget lock");
            let State {
                entries,
                pricing,
                clock,
            } = &mut *st;
            for e in entries.iter_mut() {
                if !scope_matches(&e.spec.scope, u.model, u.profile, u.tier) {
                    continue;
                }
                e.roll(clock, u.ts_ms);
                if u.ts_ms < e.start_ms {
                    continue;
                }
                let amount = e.amount(&u, pricing);
                if amount == 0.0 {
                    continue;
                }
                e.used += amount;
                // Only the highest threshold newly passed is notified.
                let crossed = e
                    .thresholds()
                    .into_iter()
                    .filter(|t| e.used >= t * e.spec.limit && !e.fired.contains(t))
                    .collect::<Vec<_>>();
                if let Some(top) = crossed.last().copied() {
                    e.fired.extend(crossed);
                    fired.push(BudgetEvent {
                        status: e.status(),
                        threshold: top,
                    });
                }
            }
        }
        for ev in fired {
            tracing::warn!(budget = %ev.status.name, "{}", ev.message());
            let _ = self.events.send(ev);
        }
    }

    /// Current state of every budget, in config order.
    pub fn status(&self) -> Vec<BudgetStatus> {
        self.status_at(now_ms())
    }

    fn status_at(&self, now: i64) -> Vec<BudgetStatus> {
        let mut st = self.state.lock().expect("budget lock");
        let State { entries, clock, .. } = &mut *st;
        entries
            .iter_mut()
            .map(|e| {
                e.roll(clock, now);
                e.status()
            })
            .collect()
    }

    /// Thresholds crossed from now on.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<BudgetEvent> {
        self.events.subscribe()
    }

    fn verdict_at(&self, profile: &str, tier: &str, model: &str, now: i64) -> GateVerdict {
        let mut st = self.state.lock().expect("budget lock");
        let State { entries, clock, .. } = &mut *st;
        let mut downgrade = None;
        for e in entries.iter_mut() {
            if e.spec.mode != BudgetMode::Enforce
                || !scope_matches(&e.spec.scope, Some(model), Some(profile), Some(tier))
            {
                continue;
            }
            e.roll(clock, now);
            if !e.exceeded() {
                continue;
            }
            match (e.spec.on_exceed, &e.spec.downgrade_to) {
                (Some(OnExceed::Block), _) => {
                    return GateVerdict::Block {
                        budget: e.spec.name.clone(),
                        message: block_message(&e.status()),
                    }
                }
                (Some(OnExceed::Downgrade), Some(t)) if downgrade.is_none() => {
                    downgrade = Some(GateVerdict::Downgrade {
                        budget: e.spec.name.clone(),
                        tier: t.clone(),
                    });
                }
                _ => {}
            }
        }
        downgrade.unwrap_or(GateVerdict::Allow)
    }
}

/// What the client sees when a request is blocked.
fn block_message(s: &BudgetStatus) -> String {
    let used = match s.metric {
        BudgetMetric::CostUsd => format!("${:.2} of ${:.2}", s.used, s.limit),
        BudgetMetric::Requests => format!("{:.0} of {:.0} requests", s.used, s.limit),
    };
    let until = match s.window {
        BudgetWindow::Day => "until tomorrow",
        BudgetWindow::Week => "until next week",
        BudgetWindow::Month => "until next month",
    };
    format!(
        "KrinoLM budget '{}' is used up ({used}): requests in its scope are blocked {until}. \
         Raise the limit or change the budget in KrinoLM, or switch to another model with /model.",
        s.name
    )
}

impl BudgetGate for BudgetTracker {
    fn verdict(&self, profile: &str, tier: &str, model: &str) -> GateVerdict {
        self.verdict_at(profile, tier, model, now_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Decision;
    use crate::usage;

    const YAML: &str = include_str!("../../../router.example.yaml");

    fn cfg(budgets: &str) -> RouterConfig {
        RouterConfig::from_yaml(&format!("{YAML}\nbudgets:\n{budgets}")).unwrap()
    }

    fn pricing(c: &RouterConfig) -> Pricing {
        let mut p = Pricing::default();
        p.merge_router_config(c);
        p
    }

    fn rec(ts_ms: i64, model: &str, tier: &str, output: u64) -> LogRecord {
        LogRecord {
            id: format!("r{ts_ms}"),
            ts_ms,
            method: "POST".into(),
            path: "/v1/messages".into(),
            status: 200,
            decision: Some(Decision {
                profile: "bilanciato".into(),
                rule: "default".into(),
                tier: tier.into(),
                model: model.into(),
                effort: None,
                reason: String::new(),
                budget: None,
            }),
            usage: usage::Usage {
                response_model: Some(model.into()),
                output_tokens: Some(output),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn missing_db() -> PathBuf {
        std::env::temp_dir().join("krinolm-budget-none.db")
    }

    #[test]
    fn windows_are_contiguous_calendar_periods() {
        let clock = Connection::open_in_memory().unwrap();
        let t = 1_797_600_000_000; // 2026-12-19
        for w in [BudgetWindow::Day, BudgetWindow::Week, BudgetWindow::Month] {
            let (s, e) = window_bounds(&clock, w, t);
            assert!(s <= t && t < e, "{w:?}: {s} <= {t} < {e}");
            let (s2, _) = window_bounds(&clock, w, e);
            assert_eq!(s2, e, "{w:?}: the next window starts where this one ends");
            let len_h = (e - s) / 3_600_000;
            match w {
                BudgetWindow::Day => assert!((23..=25).contains(&len_h)),
                BudgetWindow::Week => assert!((167..=169).contains(&len_h)),
                BudgetWindow::Month => assert!((671..=745).contains(&len_h)),
            }
        }
    }

    #[test]
    fn counts_in_scope_and_notifies_each_threshold_once() {
        let c = cfg(
            "  - { name: opus, scope: { model: claude-opus-5-5 }, window: day, limit: 1.0, warn_at: [0.5] }\n",
        );
        let t = BudgetTracker::new(&c, pricing(&c), &missing_db()).unwrap();
        let mut rx = t.subscribe();
        let now = now_ms();
        // Opus output: $20 per MTok, so 30k tokens = $0.60.
        t.record(&rec(now, "claude-opus-5-5", "large", 30_000));
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.threshold, 0.5);
        assert!(
            ev.message().contains("60%") || ev.message().contains("50%"),
            "{}",
            ev.message()
        );
        // Out of scope: not counted.
        t.record(&rec(now, "claude-haiku-5-5", "small", 1_000_000));
        assert!(rx.try_recv().is_err());
        // Crossing 1.0 notifies once, then nothing more in this window.
        t.record(&rec(now, "claude-opus-5-5", "large", 30_000));
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.threshold, 1.0);
        assert!(ev.message().contains("used up"), "{}", ev.message());
        t.record(&rec(now, "claude-opus-5-5", "large", 30_000));
        assert!(rx.try_recv().is_err());
        let s = &t.status()[0];
        assert_eq!(s.level, BudgetLevel::Exceeded);
        assert!((s.used - 1.8).abs() < 1e-9, "{}", s.used);
    }

    #[test]
    fn a_new_window_starts_from_zero() {
        let c = cfg("  - { name: day, window: day, metric: requests, limit: 2 }\n");
        let t = BudgetTracker::new(&c, pricing(&c), &missing_db()).unwrap();
        let now = now_ms();
        t.record(&rec(now, "claude-haiku-5-5", "small", 1));
        t.record(&rec(now, "claude-haiku-5-5", "small", 1));
        assert_eq!(t.status_at(now)[0].level, BudgetLevel::Exceeded);
        let tomorrow = now + 25 * 3_600_000;
        let s = &t.status_at(tomorrow)[0];
        assert_eq!((s.used, s.level), (0.0, BudgetLevel::Ok));
    }

    #[test]
    fn verdicts_follow_mode_and_action() {
        let c = cfg(concat!(
            "  - { name: soft, scope: { model: claude-opus-5-5 }, window: day, metric: requests, limit: 1 }\n",
            "  - { name: opus-down, scope: { model: claude-opus-5-5 }, window: day, metric: requests, limit: 1, mode: enforce, on_exceed: downgrade, downgrade_to: medium }\n",
            "  - { name: all-block, window: day, metric: requests, limit: 3, mode: enforce, on_exceed: block }\n",
        ));
        let t = BudgetTracker::new(&c, pricing(&c), &missing_db()).unwrap();
        let now = now_ms();
        let v = |model: &str, tier: &str| t.verdict_at("bilanciato", tier, model, now);
        assert_eq!(v("claude-opus-5-5", "large"), GateVerdict::Allow);
        t.record(&rec(now, "claude-opus-5-5", "large", 1));
        assert!(
            matches!(v("claude-opus-5-5", "large"), GateVerdict::Downgrade { ref tier, .. } if tier == "medium")
        );
        assert_eq!(v("claude-sonnet-5-5", "medium"), GateVerdict::Allow);
        t.record(&rec(now, "claude-sonnet-5-5", "medium", 1));
        t.record(&rec(now, "claude-sonnet-5-5", "medium", 1));
        match v("claude-sonnet-5-5", "medium") {
            GateVerdict::Block { budget, message } => {
                assert_eq!(budget, "all-block");
                assert!(message.contains("3 of 3 requests"), "{message}");
            }
            other => panic!("expected block, got {other:?}"),
        }
    }

    #[test]
    fn rebuilds_counters_from_the_log() {
        let dir = std::env::temp_dir().join(format!("krinolm-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("log.db");
        let now = now_ms();
        {
            let conn = crate::store::Store::open(&db).unwrap();
            crate::store::insert(&conn, &rec(now - 1000, "claude-opus-5-5", "large", 50_000))
                .unwrap();
            crate::store::insert(
                &conn,
                &rec(now - 40 * 86_400_000, "claude-opus-5-5", "large", 50_000),
            )
            .unwrap();
        }
        let c =
            cfg("  - { name: opus, scope: { model: claude-opus-5-5 }, window: day, limit: 5 }\n");
        let t = BudgetTracker::new(&c, pricing(&c), &db).unwrap();
        let s = &t.status()[0];
        assert!(
            (s.used - 1.0).abs() < 1e-9,
            "only today's request counts: {}",
            s.used
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
