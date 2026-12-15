use std::net::SocketAddr;
use std::path::PathBuf;

/// What the proxy does with routing decisions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RoutingMode {
    /// Forward and log only; no decisions.
    #[default]
    Observe,
    /// Compute and log decisions, forward requests unchanged.
    Shadow,
    /// Apply decisions: rewrite the model, adapt the request, fall back on errors.
    Active,
}

impl RoutingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoutingMode::Observe => "observe",
            RoutingMode::Shadow => "shadow",
            RoutingMode::Active => "active",
        }
    }
}

/// Runtime configuration of the proxy.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Address the proxy listens on. Keep it on loopback.
    pub listen: SocketAddr,
    /// Upstream base URL, without trailing slash (e.g. https://api.anthropic.com).
    pub upstream: String,
    /// SQLite database path.
    pub db_path: PathBuf,
    /// Store the text of the last user message (off by default: prompts may
    /// contain proprietary code).
    pub log_prompts: bool,
    /// Max request body accepted from clients, in bytes.
    pub max_request_bytes: usize,
    pub mode: RoutingMode,
    /// Max upstream attempts per request in active mode (first try included).
    pub max_attempts: u32,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".parse().expect("valid default addr"),
            upstream: "https://api.anthropic.com".to_string(),
            db_path: PathBuf::from("llm-router.db"),
            log_prompts: false,
            max_request_bytes: 64 * 1024 * 1024,
            mode: RoutingMode::Observe,
            max_attempts: 3,
        }
    }
}
