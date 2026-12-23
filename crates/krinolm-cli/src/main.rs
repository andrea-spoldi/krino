use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use krinolm_core::budget::BudgetTracker;
use krinolm_core::config::RoutingMode;
use krinolm_core::report::{self, Pricing};
use krinolm_core::router_config::RouterConfig;
use krinolm_core::routing::Engine;
use krinolm_core::server::{self, PortState};
use krinolm_core::{features, ProxyConfig, Store};

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Mode {
    /// Forward and log only.
    Observe,
    /// Also compute and log what the router would choose (not applied).
    Shadow,
    /// Apply the router's decisions: rewrite the model, fall back on errors.
    Active,
}

impl From<Mode> for RoutingMode {
    fn from(m: Mode) -> Self {
        match m {
            Mode::Observe => RoutingMode::Observe,
            Mode::Shadow => RoutingMode::Shadow,
            Mode::Active => RoutingMode::Active,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "krino",
    version,
    about = "KrinoLM: the right model for every task"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the transparent proxy and log every request.
    Serve {
        /// Listen address (keep it on loopback).
        #[arg(long, env = "KRINOLM_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// Upstream Anthropic API base URL.
        #[arg(
            long,
            env = "KRINOLM_UPSTREAM",
            default_value = "https://api.anthropic.com"
        )]
        upstream: String,
        /// SQLite database path.
        #[arg(long, env = "KRINOLM_DB", default_value = "krinolm.db")]
        db: PathBuf,
        /// Also store the text of the last user message (off by default).
        #[arg(long, env = "KRINOLM_LOG_PROMPTS")]
        log_prompts: bool,
        /// Allow listening on a non-loopback address.
        #[arg(long)]
        allow_remote: bool,
        /// observe = log only; shadow = log the router's decision; active = apply it.
        #[arg(long, env = "KRINOLM_MODE", value_enum, default_value_t = Mode::Observe)]
        mode: Mode,
        /// Router config (required in shadow and active mode).
        #[arg(long, env = "KRINOLM_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Re-run a router config over the request log and compare the outcome.
    Replay {
        #[arg(long, env = "KRINOLM_DB", default_value = "krinolm.db")]
        db: PathBuf,
        #[arg(long, env = "KRINOLM_CONFIG", default_value = "router.yaml")]
        config: PathBuf,
        /// Only include the last N hours (0 = everything).
        #[arg(long, default_value_t = 0)]
        since_hours: u64,
        /// JSON pricing file; prices in the config are used too.
        #[arg(long)]
        pricing: Option<PathBuf>,
        /// How many changed decisions to list.
        #[arg(long, default_value_t = 10)]
        examples: usize,
        /// Output JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Validate a router config and print its profiles.
    CheckConfig {
        #[arg(long, env = "KRINOLM_CONFIG", default_value = "router.yaml")]
        config: PathBuf,
    },
    /// Show the decision the router would take for a request body (JSON file).
    Explain {
        #[arg(long, env = "KRINOLM_CONFIG", default_value = "router.yaml")]
        config: PathBuf,
        /// Path to an Anthropic /v1/messages request body.
        body: PathBuf,
    },
    /// Summarize the request log.
    Report {
        #[arg(long, env = "KRINOLM_DB", default_value = "krinolm.db")]
        db: PathBuf,
        /// Only include the last N hours (0 = everything).
        #[arg(long, default_value_t = 0)]
        since_hours: u64,
        /// JSON pricing file (USD per million tokens, by model prefix).
        #[arg(long)]
        pricing: Option<PathBuf>,
        /// Router config: prices from its model catalog are used too.
        #[arg(long, env = "KRINOLM_CONFIG")]
        config: Option<PathBuf>,
        /// Output JSON instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,krinolm_core=info".into()),
        )
        .init();

    match Cli::parse().cmd {
        Cmd::Serve {
            listen,
            upstream,
            db,
            log_prompts,
            allow_remote,
            mode,
            config,
        } => {
            if !listen.ip().is_loopback() && !allow_remote {
                bail!("refusing to listen on {listen}: not a loopback address (use --allow-remote to override)");
            }
            let cfg = ProxyConfig {
                listen,
                upstream: upstream.trim_end_matches('/').to_string(),
                db_path: db,
                log_prompts,
                mode: mode.into(),
                ..Default::default()
            };
            let reload_path = config.clone().filter(|_| mode != Mode::Observe);
            let mut budgets = None;
            let engine = match (mode, config) {
                (Mode::Observe, _) => None,
                (_, Some(path)) => {
                    let rc = RouterConfig::load(&path)?;
                    tracing::info!(
                        config = %path.display(), default_profile = %rc.default_profile,
                        mode = cfg.mode.as_str(), "routing enabled"
                    );
                    if !rc.budgets.is_empty() {
                        let t = BudgetTracker::new(&rc, config_pricing(&rc), &cfg.db_path)?;
                        for b in t.status() {
                            tracing::info!(
                                budget = %b.name, used = b.used, limit = b.limit,
                                mode = ?b.mode, level = ?b.level, "budget"
                            );
                        }
                        budgets = Some(std::sync::Arc::new(t));
                    }
                    Some(Engine::new(rc)?)
                }
                (_, None) => bail!("--mode {} needs --config <router.yaml>", cfg.mode.as_str()),
            };
            match server::probe(cfg.listen).await {
                PortState::Free => {}
                PortState::Router { mode, upstream } => bail!(
                    "another KrinoLM ({mode}, upstream {upstream}) is already listening on {}",
                    cfg.listen
                ),
                PortState::Busy => bail!("{} is already in use by another program", cfg.listen),
            }
            let srv = server::start_with_budgets(cfg.clone(), engine, budgets.clone()).await?;
            tracing::info!(
                listen = %srv.addr, upstream = %cfg.upstream, db = %cfg.db_path.display(),
                log_prompts = cfg.log_prompts, mode = cfg.mode.as_str(), "KrinoLM listening"
            );
            tracing::info!(
                "point Claude Code at it: export ANTHROPIC_BASE_URL=http://{}",
                srv.addr
            );
            wait_for_shutdown(&srv, reload_path.as_deref(), budgets.as_deref()).await?;
            tracing::info!("shutting down");
            srv.stop(std::time::Duration::from_secs(5)).await?;
        }
        Cmd::Replay {
            db,
            config,
            since_hours,
            pricing,
            examples,
            json,
        } => {
            let rc = RouterConfig::load(&config)?;
            let mut prices = pricing
                .map(|p| Pricing::load(&p))
                .transpose()?
                .unwrap_or_default();
            prices.merge_router_config(&rc);
            let prices = (!prices.models.is_empty()).then_some(prices);
            let engine = Engine::new(rc)?;
            let conn = Store::open(&db)?;
            let rep = krinolm_core::replay::run(
                &conn,
                &engine,
                since_ms(since_hours)?,
                prices.as_ref(),
                examples,
            )?;
            if json {
                println!("{}", serde_json_pretty(&rep)?);
            } else {
                print!("{}", krinolm_core::replay::render(&rep));
            }
        }
        Cmd::CheckConfig { config } => {
            let rc = RouterConfig::load(&config)?;
            println!("{}: OK", config.display());
            println!("default profile: {}", rc.default_profile);
            for (name, p) in &rc.profiles {
                println!(
                    "  {name}: policy={:?} sticky={} escalation={} default_tier={} rules={}",
                    p.client_model_policy,
                    p.sticky,
                    p.allow_escalation,
                    p.default_tier,
                    p.rules.len()
                );
            }
            let unpriced: Vec<_> = rc
                .models
                .iter()
                .filter(|(_, m)| m.price.is_none())
                .map(|(n, _)| n.as_str())
                .collect();
            if !unpriced.is_empty() {
                println!(
                    "warning: no price for {} (shadow cost estimates will skip them)",
                    unpriced.join(", ")
                );
            }
        }
        Cmd::Explain { config, body } => {
            let engine = Engine::new(RouterConfig::load(&config)?)?;
            let raw = std::fs::read(&body)?;
            let v: serde_json::Value = serde_json::from_slice(&raw)?;
            let f = features::extract(&v, false);
            let d = engine.decide(&f);
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "decision": d,
                    "features": f,
                    "last_human_message": f.texts.last_human.chars().take(200).collect::<String>(),
                }))?
            );
        }
        Cmd::Report {
            db,
            since_hours,
            pricing,
            json,
            config,
        } => {
            let conn = Store::open(&db)?;
            let since_ms = since_ms(since_hours)?;
            let mut prices = pricing
                .map(|p| Pricing::load(&p))
                .transpose()?
                .unwrap_or_default();
            if let Some(c) = config {
                prices.merge_router_config(&RouterConfig::load(&c)?);
            }
            let prices = (!prices.models.is_empty()).then_some(prices);
            let rep = report::build(&conn, since_ms, prices.as_ref())?;
            if json {
                println!("{}", serde_json_pretty(&rep)?);
            } else {
                print!("{}", report::render(&rep));
            }
        }
    }
    Ok(())
}

/// Waits for Ctrl-C. On Unix, SIGHUP reloads the router config in place
/// (sticky sessions are kept); an invalid config is reported and ignored.
async fn wait_for_shutdown(
    srv: &server::RunningServer,
    config: Option<&std::path::Path>,
    budgets: Option<&BudgetTracker>,
) -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut hup = signal(SignalKind::hangup())?;
        loop {
            tokio::select! {
                r = tokio::signal::ctrl_c() => return Ok(r?),
                _ = hup.recv() => match config {
                    Some(path) => match RouterConfig::load(path).and_then(|rc| {
                        if let Some(b) = budgets {
                            b.reload(&rc, config_pricing(&rc));
                        }
                        srv.reload_config(rc)
                    }) {
                        Ok(()) => tracing::info!(config = %path.display(), "router config reloaded"),
                        Err(e) => tracing::error!(error = %format!("{e:#}"), "reload failed; keeping the previous config"),
                    },
                    None => tracing::warn!("SIGHUP ignored: observe mode has no router config"),
                },
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (srv, config, budgets);
        Ok(tokio::signal::ctrl_c().await?)
    }
}

/// Prices declared in the router config (used to count budgets).
fn config_pricing(rc: &RouterConfig) -> Pricing {
    let mut p = Pricing::default();
    p.merge_router_config(rc);
    p
}

/// Start of the time window, in ms since the epoch (0 = everything).
fn since_ms(since_hours: u64) -> Result<i64> {
    if since_hours == 0 {
        return Ok(0);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    Ok(now - since_hours as i64 * 3_600_000)
}

fn serde_json_pretty<T: serde::Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(v)?)
}
