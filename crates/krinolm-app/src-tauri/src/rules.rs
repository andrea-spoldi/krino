//! Rule editor: read, validate, preview (replay) and save the router config.

use std::path::Path;

use krinolm_core::replay;
use krinolm_core::router_config::RouterConfig;
use krinolm_core::routing::Engine;
use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{AppHandle, Manager, State};

use crate::host::build_pricing;
use crate::{notify, AppState, CostRange, Notice};

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ConfigFile {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ConfigCheck {
    pub ok: bool,
    pub message: Option<String>,
    /// 1-based line of the problem, when known.
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub warnings: Vec<String>,
    pub profiles: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct CountRow {
    pub key: String,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct RouteRow {
    pub actual: String,
    pub decided: String,
    pub count: u32,
}

/// A request whose decision changes with the edited config.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ChangedDecision {
    pub ts_ms: f64,
    pub requested: String,
    pub actual: String,
    /// Decision under the config on disk (None if that config is invalid).
    pub current: Option<String>,
    pub edited: String,
    pub rule: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ConfigPreview {
    pub requests: u32,
    /// Edited config picks a model other than the one that served the request.
    pub changed_vs_actual: u32,
    /// Edited config decides differently from the config on disk.
    pub changed_vs_current: u32,
    pub session_switches: u32,
    pub priced_requests: u32,
    pub actual_cost_usd: Option<f64>,
    pub edited_cost_usd: Option<f64>,
    pub current_cost_usd: Option<f64>,
    /// Requests whose prompt text was not logged: keyword rules could not match them.
    pub missing_user_text: u32,
    pub system_rules_unevaluable: u32,
    pub by_rule: Vec<CountRow>,
    pub routes: Vec<RouteRow>,
    pub changes: Vec<ChangedDecision>,
}

fn u32c(v: i64) -> u32 {
    v.clamp(0, u32::MAX as i64) as u32
}

/// The config file as it is on disk (created from the example if missing).
#[tauri::command]
pub async fn read_config(state: State<'_, AppState>) -> Result<ConfigFile, String> {
    let s = state.settings.lock().await.clone();
    let path = Path::new(&s.config_path);
    crate::settings::ensure_config(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(ConfigFile {
        path: s.config_path,
        content,
    })
}

/// Validates YAML text with the same code the proxy uses.
#[tauri::command]
pub fn check_config(content: String) -> ConfigCheck {
    match RouterConfig::check(&content) {
        Ok(cfg) => ConfigCheck {
            ok: true,
            message: None,
            line: None,
            column: None,
            warnings: cfg.warnings(),
            profiles: cfg.profiles.keys().cloned().collect(),
        },
        Err(e) => ConfigCheck {
            ok: false,
            message: Some(e.message),
            line: e.line,
            column: e.column,
            warnings: vec![],
            profiles: vec![],
        },
    }
}

/// Replays the log with the edited config and with the config on disk.
#[tauri::command]
pub async fn preview_config(
    state: State<'_, AppState>,
    content: String,
    range: CostRange,
) -> Result<ConfigPreview, String> {
    let s = state.settings.lock().await.clone();
    tauri::async_runtime::spawn_blocking(move || {
        preview(&s.db_path, &s.config_path, &content, range)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn preview(
    db: &str,
    config_path: &str,
    content: &str,
    range: CostRange,
) -> Result<ConfigPreview, String> {
    let edited = RouterConfig::check(content).map_err(|e| e.message)?;
    let pricing = build_pricing(Some(&edited));
    let conn = krinolm_core::Store::open(Path::new(db)).map_err(|e| format!("{e:#}"))?;
    let (since, _) = crate::range_bounds(&conn, range)?;

    let run = |cfg: RouterConfig| -> Result<replay::ReplayReport, String> {
        let engine = Engine::new(cfg).map_err(|e| format!("{e:#}"))?;
        replay::run(&conn, &engine, since, Some(&pricing), 0).map_err(|e| format!("{e:#}"))
    };
    let new = run(edited)?;
    let current = RouterConfig::load(Path::new(config_path))
        .ok()
        .map(run)
        .transpose()?;

    let mut changes = Vec::new();
    let mut changed_vs_current = 0u32;
    for (i, d) in new.decisions.iter().enumerate() {
        let cur = current
            .as_ref()
            .and_then(|c| c.decisions.get(i))
            .map(|c| c.decided.clone());
        let differs = cur.as_ref().is_some_and(|c| *c != d.decided);
        if differs {
            changed_vs_current += 1;
        }
        if (differs || (current.is_none() && d.decided != d.actual)) && changes.len() < 25 {
            changes.push(ChangedDecision {
                ts_ms: d.ts_ms as f64,
                requested: d.requested.clone(),
                actual: d.actual.clone(),
                current: cur,
                edited: d.decided.clone(),
                rule: d.rule.clone(),
            });
        }
    }

    let e = &new.estimate;
    Ok(ConfigPreview {
        requests: u32c(new.replayed),
        changed_vs_actual: u32c(e.changed),
        changed_vs_current,
        session_switches: u32c(e.session_switches),
        priced_requests: u32c(e.priced_requests),
        actual_cost_usd: e.actual_cost_usd,
        edited_cost_usd: e.shadow_cost_usd,
        current_cost_usd: current.as_ref().and_then(|c| c.estimate.shadow_cost_usd),
        missing_user_text: u32c(new.missing_user_text),
        system_rules_unevaluable: u32c(new.system_rules_unevaluable),
        by_rule: e
            .by_rule
            .iter()
            .map(|r| CountRow {
                key: r.key.clone(),
                count: u32c(r.count),
            })
            .collect(),
        routes: e
            .matrix
            .iter()
            .map(|m| RouteRow {
                actual: m.actual.clone(),
                decided: m.shadow.clone(),
                count: u32c(m.count),
            })
            .collect(),
        changes,
    })
}

/// Validates, keeps a `.bak` of the previous file, writes atomically and
/// applies the new config without restarting the proxy.
#[tauri::command]
pub async fn save_config(
    app: AppHandle,
    state: State<'_, AppState>,
    content: String,
) -> Result<Notice, String> {
    RouterConfig::check(&content).map_err(|e| e.message)?;
    let s = state.settings.lock().await.clone();
    let path = Path::new(&s.config_path);
    write_with_backup(path, &content)?;
    // The watcher would see the new mtime and reload again: mark it as seen.
    crate::mark_config_seen(&state, &s.config_path);
    let notice = match state.host.reload(&s).await {
        Ok(message) => Notice {
            ok: true,
            message: format!("Saved. {message}"),
        },
        Err(message) => Notice { ok: false, message },
    };
    notify(&app, notice.ok, notice.message.clone());
    Ok(notice)
}

fn write_with_backup(path: &Path, content: &str) -> Result<(), String> {
    if path.exists() {
        let bak = path.with_extension("yaml.bak");
        std::fs::copy(path, &bak)
            .map_err(|e| format!("cannot write backup {}: {e}", bak.display()))?;
    }
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("cannot replace {}: {e}", path.display()))
}

fn git_cache(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|d| d.join("git"))
        .map_err(|e| format!("cannot find the app data folder: {e}"))
}

/// Reads router.yaml from the configured Git repository. Nothing is written:
/// the frontend loads it into the editor, where it is validated and saved
/// like any other edit.
#[tauri::command]
pub async fn git_import(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<crate::gitsync::Imported, String> {
    let src = state.settings.lock().await.git.clone();
    crate::gitsync::import(&src, &git_cache(&app)?).await
}

/// Commits the saved router.yaml (not unsaved edits) to the configured branch
/// and pushes it.
#[tauri::command]
pub async fn git_export(
    app: AppHandle,
    state: State<'_, AppState>,
    message: String,
) -> Result<crate::gitsync::Exported, String> {
    let s = state.settings.lock().await.clone();
    let content = std::fs::read_to_string(&s.config_path)
        .map_err(|e| format!("cannot read {}: {e}", s.config_path))?;
    RouterConfig::check(&content).map_err(|e| {
        format!(
            "the saved config is not valid, so it was not exported: {}",
            e.message
        )
    })?;
    crate::gitsync::export(&s.git, &git_cache(&app)?, &content, &message).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = include_str!("../../../../router.example.yaml");

    #[test]
    fn check_reports_errors_and_profiles() {
        let ok = check_config(EXAMPLE.to_string());
        assert!(ok.ok && ok.profiles.contains(&"bilanciato".to_string()));
        let bad = check_config(EXAMPLE.replace("default_tier: medium", "default_tier: nope"));
        assert!(!bad.ok);
        assert!(bad.message.unwrap().contains("nope"));
        assert!(bad.line.is_some());
    }

    #[test]
    fn save_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("krinolm-rules-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("router.yaml");
        std::fs::write(&p, "old").unwrap();
        write_with_backup(&p, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(dir.join("router.yaml.bak")).unwrap(),
            "old"
        );
        assert!(!dir.join("router.yaml.tmp").exists());
    }

    #[test]
    fn preview_compares_edited_and_current() {
        use krinolm_core::store::{insert, LogRecord, Store};
        let dir = std::env::temp_dir().join(format!("krinolm-prev-{}", uuid_like()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("log.db");
        let cfg = dir.join("router.yaml");
        std::fs::write(&cfg, EXAMPLE).unwrap();
        let conn = Store::open(&db).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        for i in 0..3 {
            let body = serde_json::json!({
                "model": "claude-opus-5-5", "max_tokens": 4000, "system": format!("s{i}"),
                "tools": [{"name": "t", "input_schema": {}}],
                "messages": [{"role": "user", "content": "hi"}]
            });
            let rec = LogRecord {
                id: format!("r{i}"),
                ts_ms: now - 1000 + i,
                method: "POST".into(),
                path: "/v1/messages".into(),
                status: 200,
                auth_kind: "x-api-key".into(),
                completed: true,
                features: Some(krinolm_core::features::extract(&body, false)),
                usage: krinolm_core::usage::Usage {
                    response_model: Some("claude-opus-5-5".into()),
                    input_tokens: Some(1000),
                    output_tokens: Some(100),
                    ..Default::default()
                },
                ..Default::default()
            };
            insert(&conn, &rec).unwrap();
        }
        // Current config: default tier medium (sonnet). Edited: small (haiku).
        let edited = EXAMPLE.replacen("default_tier: medium", "default_tier: small", 1);
        let p = preview(
            db.to_str().unwrap(),
            cfg.to_str().unwrap(),
            &edited,
            CostRange::Day,
        )
        .unwrap();
        assert_eq!(p.requests, 3);
        assert_eq!(p.changed_vs_actual, 3);
        assert_eq!(p.changed_vs_current, 3);
        assert_eq!(p.changes[0].current.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(p.changes[0].edited, "claude-haiku-5-5");
        assert!(p.edited_cost_usd.unwrap() < p.current_cost_usd.unwrap());
        assert!(p.current_cost_usd.unwrap() < p.actual_cost_usd.unwrap());
        assert_eq!(p.missing_user_text, 3, "prompts were not logged");
    }

    fn uuid_like() -> String {
        format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }
}

/// A price from the bundled price list (used for models without a `price`
/// in router.yaml).
#[derive(Debug, Clone, Serialize, Type)]
pub struct BundledPrice {
    /// Model-name prefix; the longest match wins.
    pub prefix: String,
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    /// Long-context band: (above_tokens, input, output, cache_write, cache_read).
    pub long_context: Option<LongContextBand>,
}

#[derive(Debug, Clone, Serialize, Type)]
pub struct LongContextBand {
    pub above_tokens: u32,
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

#[tauri::command]
pub fn bundled_prices() -> Vec<BundledPrice> {
    build_pricing(None)
        .models
        .into_iter()
        .map(|(prefix, p)| BundledPrice {
            prefix,
            input: p.input,
            output: p.output,
            cache_write: p.cache_write,
            cache_read: p.cache_read,
            long_context: p.long_context.map(|l| LongContextBand {
                above_tokens: u32::try_from(l.above_tokens).unwrap_or(u32::MAX),
                input: l.input,
                output: l.output,
                cache_write: l.cache_write,
                cache_read: l.cache_read,
            }),
        })
        .collect()
}
