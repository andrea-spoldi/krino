//! Runs the proxy inside the app process.

use std::path::Path;
use std::time::Duration;

use router_core::config::{ProxyConfig, RoutingMode};
use router_core::router_config::RouterConfig;
use router_core::routing::Engine;
use router_core::server::{self, PortState, RunningServer};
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
    /// Another llm-router (e.g. `llm-router serve`) owns the port: the app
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
}

impl Default for ProxyHost {
    fn default() -> Self {
        Self {
            state: Mutex::new(HostState::Stopped),
        }
    }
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
                "Another llm-router is already running on this address (upstream {upstream}). \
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

fn build_engine(s: &AppSettings) -> Result<Option<Engine>, String> {
    let mode: RoutingMode = s.mode.into();
    if mode == RoutingMode::Observe {
        return Ok(None);
    }
    let path = Path::new(&s.config_path);
    ensure_config(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    let rc = RouterConfig::load(path).map_err(|e| format!("{e:#}"))?;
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
        *state = match Self::try_start(s).await {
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

    async fn try_start(s: &AppSettings) -> Result<HostState, String> {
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
            ..Default::default()
        };
        let engine = build_engine(s)?;
        let server = server::start(cfg, engine)
            .await
            .map_err(|e| format!("{e:#}"))?;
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
            }
            ext @ HostState::External { .. } => {
                *state = ext;
                return Err("this proxy was started outside the app (e.g. `llm-router serve`): stop it there".into());
            }
            HostState::Stopped | HostState::Error { .. } => {}
        }
        tracing::info!("proxy stopped");
        Ok(status_of(&state, &s.listen))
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
            "llm-router-host-{}-{}",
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
