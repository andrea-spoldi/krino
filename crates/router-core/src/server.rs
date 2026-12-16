//! Start and stop the proxy from code (used by the CLI and the desktop app).

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::config::{ProxyConfig, RoutingMode};
use crate::proxy::{build_router, AppState};
use crate::routing::Engine;
use crate::store::{SqliteHistory, Store};

/// A proxy listening on a socket.
pub struct RunningServer {
    pub addr: SocketAddr,
    pub mode: RoutingMode,
    shutdown: Option<oneshot::Sender<()>>,
    join: JoinHandle<std::io::Result<()>>,
}

/// Binds the listener and starts serving in the background.
///
/// In active mode the engine is given access to the request log, so a
/// conversation keeps its model across restarts.
pub async fn start(cfg: ProxyConfig, engine: Option<Engine>) -> Result<RunningServer> {
    let engine = match (cfg.mode, engine) {
        (RoutingMode::Active, Some(e)) => {
            let ttl = e.config().session.ttl_minutes;
            Some(e.with_history(Box::new(SqliteHistory::open(&cfg.db_path, ttl)?)))
        }
        (_, e) => e,
    };
    let store = Store::spawn_writer(&cfg.db_path)?;
    let app = build_router(AppState::new(cfg.clone(), store, engine)?);
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .with_context(|| format!("binding {}", cfg.listen))?;
    let addr = listener.local_addr()?;
    let (tx, rx) = oneshot::channel::<()>();
    let join = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = rx.await;
            })
            .await
    });
    Ok(RunningServer {
        addr,
        mode: cfg.mode,
        shutdown: Some(tx),
        join,
    })
}

impl RunningServer {
    /// Stops accepting connections and waits up to `grace` for in-flight
    /// responses (long streams) to finish, then aborts them.
    pub async fn stop(mut self, grace: Duration) -> Result<()> {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        match tokio::time::timeout(grace, &mut self.join).await {
            Ok(res) => {
                res??;
            }
            Err(_) => self.join.abort(),
        }
        Ok(())
    }

    /// Waits until the server exits on its own (e.g. after an I/O error).
    pub async fn wait(self) -> Result<()> {
        self.join.await??;
        Ok(())
    }
}

/// What is listening on an address.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PortState {
    /// Nothing listening: the proxy can start here.
    Free,
    /// Another llm-router instance (e.g. `llm-router serve`) answers here.
    Router { mode: String, upstream: String },
    /// Something else holds the port.
    Busy,
}

/// Checks an address before starting, so a second instance is not started
/// on top of a running one.
pub async fn probe(addr: SocketAddr) -> PortState {
    let connect = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(addr),
    )
    .await;
    if !matches!(connect, Ok(Ok(_))) {
        return PortState::Free;
    }
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
    {
        Ok(c) => c,
        Err(_) => return PortState::Busy,
    };
    let health = client
        .get(format!("http://{addr}/_router/health"))
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success());
    let Some(resp) = health else {
        return PortState::Busy;
    };
    match resp.json::<serde_json::Value>().await {
        Ok(v) if v["status"] == "ok" => PortState::Router {
            mode: v["mode"].as_str().unwrap_or("?").to_string(),
            upstream: v["upstream"].as_str().unwrap_or("?").to_string(),
        },
        _ => PortState::Busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(listen: &str) -> ProxyConfig {
        ProxyConfig {
            listen: listen.parse().unwrap(),
            db_path: std::env::temp_dir()
                .join(format!("llm-router-srv-{}.db", uuid::Uuid::new_v4())),
            upstream: "http://127.0.0.1:9".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn start_probe_stop() {
        let srv = start(cfg("127.0.0.1:0"), None).await.unwrap();
        let addr = srv.addr;
        assert_eq!(
            probe(addr).await,
            PortState::Router {
                mode: "observe".into(),
                upstream: "http://127.0.0.1:9".into()
            }
        );
        srv.stop(Duration::from_secs(2)).await.unwrap();
        assert_eq!(probe(addr).await, PortState::Free);
    }

    #[tokio::test]
    async fn busy_port_is_detected() {
        // A plain TCP listener that is not llm-router.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                drop(s);
            }
        });
        assert_eq!(probe(addr).await, PortState::Busy);
        assert!(start(cfg(&addr.to_string()), None).await.is_err());
    }
}
