use std::net::SocketAddr;
use std::path::PathBuf;

/// Runtime configuration of the observation proxy.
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
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".parse().expect("valid default addr"),
            upstream: "https://api.anthropic.com".to_string(),
            db_path: PathBuf::from("llm-router.db"),
            log_prompts: false,
            max_request_bytes: 64 * 1024 * 1024,
        }
    }
}
