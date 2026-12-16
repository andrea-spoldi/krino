//! llm-router desktop app.
//!
//! Like Ollama's desktop app: it lives in the menu bar, runs the proxy in
//! process, and (from Slice 2) launches Claude Code already pointed at it.
//! Closing the window keeps the app (and the proxy) running; Quit stops both.

mod host;
mod settings;

use std::path::PathBuf;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent, Wry};
use tokio::sync::Mutex;

use host::{ProxyHost, ProxyState, ProxyStatus};
use router_core::events::RequestEvent;
use serde::{Deserialize, Serialize};
use settings::AppSettings;

pub struct AppState {
    host: ProxyHost,
    settings: Mutex<AppSettings>,
    settings_path: PathBuf,
}

/// Tray menu items whose text follows the proxy state.
struct TrayItems {
    status: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
}

const STATUS_EVENT: &str = "proxy-status";
const REQUEST_EVENT: &str = "request";
const CONFIG_EVENT: &str = "config-reloaded";

/// Outcome of a router config reload, for the UI.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct ConfigReload {
    pub ok: bool,
    pub message: String,
}

/// Starts the proxy and, if it runs in this process, forwards its live events
/// (with cost estimates) to the window. The forwarder ends with the proxy.
async fn start_and_forward(app: &AppHandle, s: &AppSettings) -> ProxyStatus {
    let state = app.state::<AppState>();
    let st = state.host.start(s).await;
    if let Some(mut rx) = state.host.subscribe().await {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match rx.recv().await {
                    Ok(mut ev) => {
                        ev.price(&app.state::<AppState>().host.pricing());
                        let _ = app.emit(REQUEST_EVENT, ev);
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }
    st
}

/// Reloads the router config when the file changes on disk (checked every
/// two seconds), so edits made in any editor apply without a restart.
fn watch_config(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last: Option<(String, Option<std::time::SystemTime>)> = None;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let state = app.state::<AppState>();
            let s = state.settings.lock().await.clone();
            let mtime = std::fs::metadata(&s.config_path)
                .and_then(|m| m.modified())
                .ok();
            let current = (s.config_path.clone(), mtime);
            let changed =
                matches!(&last, Some((path, old)) if *path == current.0 && *old != current.1);
            last = Some(current);
            if changed && mtime.is_some() {
                let outcome = match state.host.reload(&s).await {
                    Ok(message) => ConfigReload { ok: true, message },
                    Err(message) => ConfigReload { ok: false, message },
                };
                tracing::info!(ok = outcome.ok, message = %outcome.message, "router config changed on disk");
                let _ = app.emit(CONFIG_EVENT, outcome);
            }
        }
    });
}

fn status_line(st: &ProxyStatus) -> String {
    let mode = st.mode.as_deref().unwrap_or("-");
    match st.state {
        ProxyState::Running => format!("Proxy running ({mode}) on {}", st.listen),
        ProxyState::External => format!("External proxy ({mode}) on {}", st.listen),
        ProxyState::Stopped => "Proxy stopped".into(),
        ProxyState::Error => "Proxy error: open the window for details".into(),
    }
}

/// Updates the tray and tells the window.
fn publish(app: &AppHandle, st: &ProxyStatus) {
    if let Some(items) = app.try_state::<TrayItems>() {
        let _ = items.status.set_text(status_line(st));
        let running = matches!(st.state, ProxyState::Running);
        let _ = items
            .toggle
            .set_text(if running { "Stop proxy" } else { "Start proxy" });
        let _ = items.toggle.set_enabled(st.state != ProxyState::External);
    }
    let _ = app.emit(STATUS_EVENT, st.clone());
}

#[tauri::command]
async fn get_status(state: State<'_, AppState>) -> Result<ProxyStatus, String> {
    let s = state.settings.lock().await.clone();
    Ok(state.host.status(&s).await)
}

#[tauri::command]
async fn start_proxy(app: AppHandle, state: State<'_, AppState>) -> Result<ProxyStatus, String> {
    let s = state.settings.lock().await.clone();
    let st = start_and_forward(&app, &s).await;
    publish(&app, &st);
    Ok(st)
}

#[tauri::command]
async fn stop_proxy(app: AppHandle, state: State<'_, AppState>) -> Result<ProxyStatus, String> {
    let s = state.settings.lock().await.clone();
    let st = state.host.stop(&s).await?;
    publish(&app, &st);
    Ok(st)
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
    Ok(state.settings.lock().await.clone())
}

/// Saves settings. A running proxy is restarted so they take effect.
#[tauri::command]
async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: AppSettings,
) -> Result<ProxyStatus, String> {
    settings.validate()?;
    settings
        .save(&state.settings_path)
        .map_err(|e| format!("cannot save settings: {e:#}"))?;
    *state.settings.lock().await = settings.clone();
    let st = if state.host.is_running().await {
        state.host.stop(&settings).await?;
        start_and_forward(&app, &settings).await
    } else {
        state.host.status(&settings).await
    };
    publish(&app, &st);
    Ok(st)
}

/// The latest requests from the log (newest first), with cost estimates.
#[tauri::command]
async fn recent_requests(
    state: State<'_, AppState>,
    limit: u32,
) -> Result<Vec<RequestEvent>, String> {
    let s = state.settings.lock().await.clone();
    let pricing = state.host.pricing();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = router_core::Store::open(std::path::Path::new(&s.db_path))
            .map_err(|e| format!("{e:#}"))?;
        let mut events =
            router_core::events::recent(&conn, limit.min(1000)).map_err(|e| format!("{e:#}"))?;
        for ev in &mut events {
            ev.price(&pricing);
        }
        Ok(events)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Re-reads the router config and applies it without restarting the proxy.
#[tauri::command]
async fn reload_config(app: AppHandle, state: State<'_, AppState>) -> Result<ConfigReload, String> {
    let s = state.settings.lock().await.clone();
    let outcome = match state.host.reload(&s).await {
        Ok(message) => ConfigReload { ok: true, message },
        Err(message) => ConfigReload { ok: false, message },
    };
    let _ = app.emit(CONFIG_EVENT, outcome.clone());
    Ok(outcome)
}

pub fn specta_builder() -> tauri_specta::Builder<Wry> {
    tauri_specta::Builder::<Wry>::new().commands(tauri_specta::collect_commands![
        get_status,
        start_proxy,
        stop_proxy,
        get_settings,
        save_settings,
        recent_requests,
        reload_config
    ])
}

/// Writes the TypeScript bindings used by the frontend.
pub fn export_bindings(path: &str) -> anyhow::Result<()> {
    specta_builder()
        .export(
            specta_typescript::Typescript::default()
                .header("// Generated by tauri-specta: do not edit. Run `cargo test -p router-app export_bindings`.\n"),
            path,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let status = MenuItem::with_id(app, "status", "Proxy stopped", false, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Start proxy", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open llm-router", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit llm-router", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &toggle,
            &open,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id("main")
        .icon_templated(icon)
        .tooltip("llm-router")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| {
            let app = app.clone();
            match event.id().as_ref() {
                "toggle" => {
                    tauri::async_runtime::spawn(async move {
                        let state = app.state::<AppState>();
                        let s = state.settings.lock().await.clone();
                        let st = if state.host.is_running().await {
                            state
                                .host
                                .stop(&s)
                                .await
                                .unwrap_or_else(|message| ProxyStatus {
                                    state: ProxyState::Error,
                                    mode: None,
                                    listen: s.listen.clone(),
                                    message: Some(message),
                                })
                        } else {
                            start_and_forward(&app, &s).await
                        };
                        publish(&app, &st);
                    });
                }
                "open" => show_main_window(&app),
                "quit" => {
                    tauri::async_runtime::spawn(async move {
                        let state = app.state::<AppState>();
                        let s = state.settings.lock().await.clone();
                        let _ = state.host.stop(&s).await;
                        app.exit(0);
                    });
                }
                _ => {}
            }
        })
        .build(app)?;
    app.manage(TrayItems { status, toggle });
    Ok(())
}

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,router_core=info,router_app_lib=info".into()),
        )
        .try_init();

    let builder = specta_builder();
    tauri::Builder::default()
        .invoke_handler(builder.invoke_handler())
        .setup(move |app| {
            builder.mount_events(app)?;
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            let settings = AppSettings::load(&settings_path);
            let autostart = settings.autostart_proxy;
            app.manage(AppState {
                host: ProxyHost::default(),
                settings: Mutex::new(settings),
                settings_path,
            });
            build_tray(app.handle())?;
            watch_config(app.handle().clone());
            if autostart {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let s = handle.state::<AppState>().settings.lock().await.clone();
                    let st = start_and_forward(&handle, &s).await;
                    publish(&handle, &st);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window keeps the app (and the proxy) in the menu bar.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running llm-router");
}

#[cfg(test)]
mod tests {
    /// Regenerates `src/bindings.ts` for the frontend.
    #[test]
    fn export_bindings() {
        super::export_bindings("../src/bindings.ts").unwrap();
    }
}
