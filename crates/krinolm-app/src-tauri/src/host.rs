//! Runs the proxy inside the app process.

use std::path::Path;
use std::time::Duration;

use krinolm_core::budget::{BudgetEvent, BudgetStatus, BudgetTracker};
use krinolm_core::config::{ProxyConfig, RoutingMode};
use krinolm_core::events::RequestEvent;
use krinolm_core::report::Pricing;
use krinolm_core::router_config::RouterConfig;
use krinolm_core::routing::Engine;
use krinolm_core::server::{self, PortState, RunningServer};
use serde::{Deserialize, Serialize};
use specta::Type;
use tokio::sync::Mutex;

use crate::settings::{ensure_config, AppSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ProxyState {
    Stopped,
    /// Started by this app.
    Running,
    /// Another KrinoLM (e.g. `krino serve`) owns the port: the app
    /// shows it but cannot stop it.
    External,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct ProxyStatus {
    pub state: ProxyState,
    pub mode: Option<String>,
    pub listen: String,
    pub message: Option<String>,
}

enum HostState {
    Stopped,
    Running {
        server: RunningServer,
        listen: String,
    },
    External {
        mode: String,
        upstream: String,
        listen: String,
    },
    Error {
        message: String,
        listen: String,
    },
}

pub struct ProxyHost {
    state: Mutex<HostState>,
    /// Prices used to estimate the cost of live events.
    pricing: std::sync::RwLock<Pricing>,
    /// Budgets of the proxy started by this app, while it runs.
    budgets: std::sync::Mutex<Option<std::sync::Arc<BudgetTracker>>>,
}

impl Default for ProxyHost {
    fn default() -> Self {
        Self {
            state: Mutex::new(HostState::Stopped),
            pricing: std::sync::RwLock::new(build_pricing(None)),
            budgets: std::sync::Mutex::new(None),
        }
    }
}

/// Prices from the router config, completed with the bundled price list
/// (which also covers older models a client may still request).
pub fn build_pricing(cfg: Option<&RouterConfig>) -> Pricing {
    let mut p = Pricing::default();
    if let Some(c) = cfg {
        p.merge_router_config(c);
    }
    let bundled: Pricing =
        serde_json::from_str(include_str!("../../../../pricing.example.json")).unwrap_or_default();
    for (model, price) in bundled.models {
        p.models.entry(model).or_insert(price);
    }
    p
}

/// Loads the router config, creating it from the example the first time.
pub fn load_config(path: &Path) -> Result<RouterConfig, String> {
    ensure_config(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    RouterConfig::load(path).map_err(|e| format!("{e:#}"))
}

fn status_of(state: &HostState, settings_listen: &str) -> ProxyStatus {
    match state {
        HostState::Stopped => ProxyStatus {
            state: ProxyState::Stopped,
            mode: None,
            listen: settings_listen.to_string(),
            message: None,
        },
        HostState::Running { server, listen } => ProxyStatus {
            state: ProxyState::Running,
            mode: Some(server.mode.as_str().to_string()),
            listen: listen.clone(),
            message: None,
        },
        HostState::External {
            mode,
            upstream,
            listen,
        } => ProxyStatus {
            state: ProxyState::External,
            mode: Some(mode.clone()),
            listen: listen.clone(),
            message: Some(format!(
                "Another KrinoLM is already running on this address (upstream {upstream}). \
                 The app uses it but cannot stop it."
            )),
        },
        HostState::Error { message, listen } => ProxyStatus {
            state: ProxyState::Error,
            mode: None,
            listen: listen.clone(),
            message: Some(message.clone()),
        },
    }
}

fn build_engine(s: &AppSettings, rc: Option<RouterConfig>) -> Result<Option<Engine>, String> {
    let mode: RoutingMode = s.mode.into();
    if mode == RoutingMode::Observe {
        return Ok(None);
    }
    let rc = match rc {
        Some(rc) => rc,
        None => load_config(Path::new(&s.config_path))?,
    };
    Engine::new(rc).map(Some).map_err(|e| format!("{e:#}"))
}

impl ProxyHost {
    pub async fn status(&self, s: &AppSettings) -> ProxyStatus {
        status_of(&*self.state.lock().await, &s.listen)
    }

    pub async fn start(&self, s: &AppSettings) -> ProxyStatus {
        let mut state = self.state.lock().await;
        if matches!(*state, HostState::Running { .. }) {
            return status_of(&state, &s.listen);
        }
        *state = match self.try_start(s).await {
            Ok(st) => st,
            Err(message) => HostState::Error {
                message,
                listen: s.listen.clone(),
            },
        };
        let st = status_of(&state, &s.listen);
        tracing::info!(state = ?st.state, mode = ?st.mode, listen = %st.listen, "proxy start");
        st
    }

    async fn try_start(&self, s: &AppSettings) -> Result<HostState, String> {
        s.validate()?;
        let listen = s
            .listen
            .parse()
            .map_err(|_| "invalid listen address".to_string())?;
        match server::probe(listen).await {
            PortState::Free => {}
            PortState::Router { mode, upstream } => {
                return Ok(HostState::External {
                    mode,
                    upstream,
                    listen: s.listen.clone(),
                })
            }
            PortState::Busy => {
                return Err(format!("{} is already in use by another program", s.listen))
            }
        }
        let cfg = ProxyConfig {
            listen,
            upstream: s.upstream.trim_end_matches('/').to_string(),
            db_path: s.db_path.clone().into(),
            log_prompts: s.log_prompts,
            mode: s.mode.into(),
            max_attempts: s.max_attempts,
            max_request_bytes: s.max_request_mb as usize * 1024 * 1024,
        };
        // In observe mode the config is only used for prices, so a broken
        // file must not stop the proxy.
        let rc = load_config(Path::new(&s.config_path));
        let mut budgets = None;
        if let Ok(rc) = &rc {
            *self.pricing.write().expect("pricing lock") = build_pricing(Some(rc));
            // Created even with no budgets, so adding some later only needs a reload.
            let t = BudgetTracker::new(rc, build_pricing(Some(rc)), Path::new(&s.db_path))
                .map_err(|e| format!("{e:#}"))?;
            budgets = Some(std::sync::Arc::new(t));
        }
        let engine = match (s.mode, rc) {
            (crate::settings::AppMode::Observe, _) => None,
            (_, Ok(rc)) => build_engine(s, Some(rc))?,
            (_, Err(e)) => return Err(e),
        };
        let server = server::start_with_budgets(cfg, engine, budgets.clone())
            .await
            .map_err(|e| format!("{e:#}"))?;
        *self.budgets.lock().expect("budgets lock") = budgets;
        Ok(HostState::Running {
            listen: server.addr.to_string(),
            server,
        })
    }

    pub async fn stop(&self, s: &AppSettings) -> Result<ProxyStatus, String> {
        let mut state = self.state.lock().await;
        match std::mem::replace(&mut *state, HostState::Stopped) {
            HostState::Running { server, .. } => {
                server
                    .stop(Duration::from_secs(5))
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                *self.budgets.lock().expect("budgets lock") = None;
            }
            ext @ HostState::External { .. } => {
                *state = ext;
                return Err(
                    "this proxy was started outside the app (e.g. `krino serve`): stop it there"
                        .into(),
                );
            }
            HostState::Stopped | HostState::Error { .. } => {}
        }
        tracing::info!("proxy stopped");
        Ok(status_of(&state, &s.listen))
    }

    /// Live events of the proxy started by this app, if any.
    pub async fn subscribe(&self) -> Option<tokio::sync::broadcast::Receiver<RequestEvent>> {
        match &*self.state.lock().await {
            HostState::Running { server, .. } => Some(server.subscribe()),
            _ => None,
        }
    }

    pub fn pricing(&self) -> Pricing {
        self.pricing.read().expect("pricing lock").clone()
    }

    /// Re-reads the router config and applies it without restarting.
    /// Returns a message for the UI; an invalid config keeps the previous one.
    pub async fn reload(&self, s: &AppSettings) -> Result<String, String> {
        let rc = load_config(Path::new(&s.config_path))?;
        *self.pricing.write().expect("pricing lock") = build_pricing(Some(&rc));
        if let Some(b) = self.budgets.lock().expect("budgets lock").clone() {
            b.reload(&rc, build_pricing(Some(&rc)));
        }
        match &*self.state.lock().await {
            HostState::Running { server, .. } if server.mode != RoutingMode::Observe => {
                server.reload_config(rc).map_err(|e| format!("{e:#}"))?;
                Ok("Router config reloaded.".into())
            }
            HostState::Running { .. } => {
                Ok("Config is valid. Prices updated; observe mode does not use rules.".into())
            }
            _ => Ok("Config is valid; it will be used when the proxy starts.".into()),
        }
    }

    /// Thresholds crossed by the proxy started by this app.
    pub fn subscribe_budgets(&self) -> Option<tokio::sync::broadcast::Receiver<BudgetEvent>> {
        self.budgets
            .lock()
            .expect("budgets lock")
            .as_ref()
            .map(|b| b.subscribe())
    }

    /// Where each budget stands. With the proxy running in the app its live
    /// counters; otherwise (stopped, or an external `krino serve`) counted
    /// from the log.
    pub fn budget_status(&self, s: &AppSettings) -> Result<Vec<BudgetStatus>, String> {
        if let Some(b) = self.budgets.lock().expect("budgets lock").clone() {
            return Ok(b.status());
        }
        let rc = load_config(Path::new(&s.config_path))?;
        let t = BudgetTracker::new(&rc, build_pricing(Some(&rc)), Path::new(&s.db_path))
            .map_err(|e| format!("{e:#}"))?;
        Ok(t.status())
    }

    pub async fn is_running(&self) -> bool {
        matches!(*self.state.lock().await, HostState::Running { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(listen: &str) -> AppSettings {
        let dir = std::env::temp_dir().join(format!(
            "krinolm-host-{}-{}",
            std::process::id(),
            listen.replace([':', '.'], "_")
        ));
        AppSettings {
            listen: listen.into(),
            upstream: "http://127.0.0.1:9".into(),
            db_path: dir.join("log.db").to_string_lossy().into_owned(),
            config_path: dir.join("router.yaml").to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    /// Minimal HTTP POST over a raw socket (the app does not depend on reqwest).
    async fn reqwest_free_post(listen: &str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = r#"{"model":"claude-opus-5-5","max_tokens":1,"messages":[]}"#;
        let mut sock = tokio::net::TcpStream::connect(listen).await.unwrap();
        let req = format!(
            "POST /v1/messages HTTP/1.1\r\nHost: {listen}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).await.unwrap();
        out.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    fn free_port() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    }

    #[tokio::test]
    async fn start_stop_and_external_detection() {
        let s = settings(&free_port());
        let host = ProxyHost::default();
        let st = host.start(&s).await;
        assert_eq!(st.state, ProxyState::Running, "{:?}", st.message);
        assert_eq!(st.mode.as_deref(), Some("shadow"));
        assert!(
            Path::new(&s.config_path).exists(),
            "example config written on first start"
        );

        // A second host on the same address sees the first one as external.
        let other = ProxyHost::default();
        assert_eq!(other.start(&s).await.state, ProxyState::External);
        assert!(
            other.stop(&s).await.is_err(),
            "cannot stop a proxy it does not own"
        );

        assert_eq!(host.stop(&s).await.unwrap().state, ProxyState::Stopped);
    }

    #[tokio::test]
    async fn reload_and_events() {
        let s = settings(&free_port());
        let host = ProxyHost::default();
        assert_eq!(host.start(&s).await.state, ProxyState::Running);
        let mut rx = host.subscribe().await.expect("running proxy has events");
        // Upstream is unreachable: the request still produces an event.
        let status = reqwest_free_post(&s.listen).await;
        assert_eq!(status, 502);
        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.requested_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(host.reload(&s).await.unwrap(), "Router config reloaded.");

        std::fs::write(&s.config_path, "nope: [").unwrap();
        assert!(host.reload(&s).await.is_err(), "invalid config is reported");
        host.stop(&s).await.unwrap();
        assert!(host.subscribe().await.is_none());
        // Bundled prices cover models outside the catalog.
        assert!(host.pricing().lookup("claude-sonnet-5").is_some());
    }

    #[tokio::test]
    async fn bad_config_is_reported_not_fatal() {
        let s = settings(&free_port());
        std::fs::create_dir_all(Path::new(&s.config_path).parent().unwrap()).unwrap();
        std::fs::write(
            &s.config_path,
            "default_profile: nope\nmodels: {}\ntiers: {}\nprofiles: {}\n",
        )
        .unwrap();
        let st = ProxyHost::default().start(&s).await;
        assert_eq!(st.state, ProxyState::Error);
        assert!(st.message.unwrap().contains("models"));
    }
}
