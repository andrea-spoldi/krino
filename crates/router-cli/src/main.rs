use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use router_core::config::RoutingMode;
use router_core::report::{self, Pricing};
use router_core::router_config::RouterConfig;
use router_core::routing::Engine;
use router_core::store::SqliteHistory;
use router_core::{build_router, features, AppState, ProxyConfig, Store};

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
    name = "llm-router",
    version,
    about = "Local LLM router — step 1: observation proxy"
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
        #[arg(long, env = "LLM_ROUTER_LISTEN", default_value = "127.0.0.1:8787")]
        listen: SocketAddr,
        /// Upstream Anthropic API base URL.
        #[arg(
            long,
            env = "LLM_ROUTER_UPSTREAM",
            default_value = "https://api.anthropic.com"
        )]
        upstream: String,
        /// SQLite database path.
        #[arg(long, env = "LLM_ROUTER_DB", default_value = "llm-router.db")]
        db: PathBuf,
        /// Also store the text of the last user message (off by default).
        #[arg(long, env = "LLM_ROUTER_LOG_PROMPTS")]
        log_prompts: bool,
        /// Allow listening on a non-loopback address.
        #[arg(long)]
        allow_remote: bool,
        /// observe = log only; shadow = log the router's decision; active = apply it.
        #[arg(long, env = "LLM_ROUTER_MODE", value_enum, default_value_t = Mode::Observe)]
        mode: Mode,
        /// Router config (required in shadow and active mode).
        #[arg(long, env = "LLM_ROUTER_CONFIG")]
        config: Option<PathBuf>,
    },
    /// Validate a router config and print its profiles.
    CheckConfig {
        #[arg(long, env = "LLM_ROUTER_CONFIG", default_value = "router.yaml")]
        config: PathBuf,
    },
    /// Show the decision the router would take for a request body (JSON file).
    Explain {
        #[arg(long, env = "LLM_ROUTER_CONFIG", default_value = "router.yaml")]
        config: PathBuf,
        /// Path to an Anthropic /v1/messages request body.
        body: PathBuf,
    },
    /// Summarize the request log.
    Report {
        #[arg(long, env = "LLM_ROUTER_DB", default_value = "llm-router.db")]
        db: PathBuf,
        /// Only include the last N hours (0 = everything).
        #[arg(long, default_value_t = 0)]
        since_hours: u64,
        /// JSON pricing file (USD per million tokens, by model prefix).
        #[arg(long)]
        pricing: Option<PathBuf>,
        /// Router config: prices from its model catalog are used too.
        #[arg(long, env = "LLM_ROUTER_CONFIG")]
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
                .unwrap_or_else(|_| "info,router_core=info".into()),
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
            let engine = match (mode, config) {
                (Mode::Observe, _) => None,
                (_, Some(path)) => {
                    let rc = RouterConfig::load(&path)?;
                    let ttl = rc.session.ttl_minutes;
                    tracing::info!(
                        config = %path.display(), default_profile = %rc.default_profile,
                        mode = cfg.mode.as_str(), "routing enabled"
                    );
                    let engine = Engine::new(rc)?;
                    Some(if mode == Mode::Active {
                        // Keeps conversations on their model across restarts.
                        engine.with_history(Box::new(SqliteHistory::open(&cfg.db_path, ttl)?))
                    } else {
                        engine
                    })
                }
                (_, None) => bail!("--mode {} needs --config <router.yaml>", cfg.mode.as_str()),
            };
            let store = Store::spawn_writer(&cfg.db_path)?;
            let app = build_router(AppState::new(cfg.clone(), store, engine)?);
            let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
            tracing::info!(
                listen = %cfg.listen, upstream = %cfg.upstream, db = %cfg.db_path.display(),
                log_prompts = cfg.log_prompts, mode = cfg.mode.as_str(), "llm-router listening"
            );
            tracing::info!(
                "point Claude Code at it: export ANTHROPIC_BASE_URL=http://{}",
                cfg.listen
            );
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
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
            let since_ms = if since_hours == 0 {
                0
            } else {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_millis() as i64;
                now - (since_hours as i64) * 3_600_000
            };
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

fn serde_json_pretty<T: serde::Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string_pretty(v)?)
}
