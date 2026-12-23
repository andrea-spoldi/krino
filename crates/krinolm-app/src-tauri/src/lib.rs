//! KrinoLM desktop app.
//!
//! Like Ollama's desktop app: it lives in the menu bar, runs the proxy in
//! process, and launches Claude Code already pointed at it. Closing the window
//! keeps the app (and the proxy) running; Quit stops both.

mod gitsync;
mod host;
mod launcher;
mod quit;
mod rules;
mod settings;
mod tray;

use std::path::{Path, PathBuf};

use krinolm_core::events::RequestEvent;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent, Wry};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Mutex;

use host::{ProxyHost, ProxyState, ProxyStatus};
use settings::{AppSettings, LaunchModel};

pub struct AppState {
    host: ProxyHost,
    settings: Mutex<AppSettings>,
    settings_path: PathBuf,
    /// Last router config (path, mtime) the app has applied, shared by the
    /// file watcher and the rule editor so a save is not reloaded twice.
    config_seen: std::sync::Mutex<Option<(String, Option<std::time::SystemTime>)>>,
}

fn config_mtime(path: &str) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Records the current mtime of the config as already applied.
pub(crate) fn mark_config_seen(state: &AppState, path: &str) {
    *state.config_seen.lock().expect("config lock") = Some((path.to_string(), config_mtime(path)));
}

const STATUS_EVENT: &str = "proxy-status";
const REQUEST_EVENT: &str = "request";
const NOTICE_EVENT: &str = "notice";
/// A budget crossed a threshold (payload: its new `BudgetStatus`).
const BUDGET_EVENT: &str = "budget";
const SETTINGS_EVENT: &str = "settings-changed";
/// Recent folders kept in the settings.
const MAX_RECENT_DIRS: usize = 8;

/// A message for the UI (config reloads, launcher outcomes).
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct Notice {
    pub ok: bool,
    pub message: String,
}

/// Router profiles available to the launcher.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct ProfilesInfo {
    pub profiles: Vec<String>,
    pub default_profile: String,
}

pub(crate) fn notify(app: &AppHandle, ok: bool, message: String) {
    let _ = app.emit(NOTICE_EVENT, Notice { ok, message });
}

/// Updates the menu and tells the window.
pub(crate) fn publish(app: &AppHandle, st: &ProxyStatus) {
    tray::update(app, st);
    let _ = app.emit(STATUS_EVENT, st.clone());
}

pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Starts the proxy and, if it runs in this process, forwards its live events
/// (with cost estimates) to the window. The forwarder ends with the proxy.
/// A system notification for a crossed budget threshold (plus the in-app notice).
fn budget_notification(app: &AppHandle, ev: &krinolm_core::budget::BudgetEvent) {
    use tauri_plugin_notification::NotificationExt;
    let title = if ev.threshold >= 1.0 {
        format!("Budget '{}' used up", ev.status.name)
    } else {
        format!(
            "Budget '{}' at {:.0}%",
            ev.status.name,
            ev.threshold * 100.0
        )
    };
    let body = ev.message();
    if let Err(e) = app
        .notification()
        .builder()
        .title(&title)
        .body(&body)
        .show()
    {
        tracing::warn!(error = %e, "cannot show the budget notification");
    }
    notify(app, ev.threshold < 1.0, body);
}

pub(crate) async fn start_and_forward(app: &AppHandle, s: &AppSettings) -> ProxyStatus {
    let state = app.state::<AppState>();
    let st = state.host.start(s).await;
    if let Some(mut rx) = state.host.subscribe_budgets() {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        budget_notification(&app, &ev);
                        let _ = app.emit(BUDGET_EVENT, ev.status.clone());
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
        });
    }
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
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let state = app.state::<AppState>();
            let s = state.settings.lock().await.clone();
            let current = (s.config_path.clone(), config_mtime(&s.config_path));
            let changed = {
                let mut seen = state.config_seen.lock().expect("config lock");
                let changed =
                    matches!(&*seen, Some((path, old)) if *path == current.0 && *old != current.1);
                *seen = Some(current.clone());
                changed
            };
            if changed && current.1.is_some() {
                let (ok, message) = match state.host.reload(&s).await {
                    Ok(m) => (true, m),
                    Err(m) => (false, m),
                };
                tracing::info!(ok, %message, "router config changed on disk");
                notify(&app, ok, message);
            }
        }
    });
}

/// Opens Claude Code in the configured terminal, pointed at the proxy.
pub(crate) async fn launch(
    app: &AppHandle,
    dir: String,
    choice: LaunchModel,
) -> Result<String, String> {
    let state = app.state::<AppState>();
    let s = state.settings.lock().await.clone();
    let st = state.host.status(&s).await;
    if !matches!(st.state, ProxyState::Running | ProxyState::External) {
        return Err("Start the proxy first: Claude Code would have nothing to connect to.".into());
    }
    let active = st.mode.as_deref() == Some("active");
    let model = match &choice {
        LaunchModel::ClientModel => None,
        LaunchModel::DefaultProfile if active => {
            let rc = host::load_config(Path::new(&s.config_path))?;
            Some(format!("router/{}", rc.default_profile))
        }
        // Outside active mode Claude Code keeps its own model.
        LaunchModel::DefaultProfile => None,
        LaunchModel::Profile { name } if active => Some(format!("router/{name}")),
        LaunchModel::Profile { .. } => {
            return Err(
                "Router profiles are served only in active mode. Switch the mode in Settings, or launch with the client's model."
                    .into(),
            )
        }
    };

    let path = PathBuf::from(&dir);
    if !path.is_dir() {
        return Err(format!("{dir} is not a folder"));
    }
    let base_url = format!("http://{}", st.listen);
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let overrides = launcher::find_overrides(&launcher::settings_files(&home, &path), &base_url);
    if !overrides.is_empty() {
        let list: Vec<String> = overrides
            .iter()
            .map(|o| format!("{} sets ANTHROPIC_BASE_URL={}", o.file.display(), o.value))
            .collect();
        return Err(format!(
            "Claude Code would bypass the proxy: {}. Settings files win over the terminal environment; remove that entry or point it to {base_url}.",
            list.join("; ")
        ));
    }

    let plans = launcher::plans(s.terminal, &path, &base_url, model.as_deref());
    let label = tauri::async_runtime::spawn_blocking(move || launcher::run(&plans))
        .await
        .map_err(|e| e.to_string())??;

    // Remember the folder and the model choice.
    let updated = {
        let mut cur = state.settings.lock().await;
        launcher::remember(&mut cur.recent_dirs, &dir, MAX_RECENT_DIRS);
        cur.launch_model = choice;
        cur.save(&state.settings_path)
            .map_err(|e| format!("cannot save settings: {e:#}"))?;
        cur.clone()
    };
    let _ = app.emit(SETTINGS_EVENT, updated);
    tray::rebuild(app).await;

    let model_note = model
        .map(|m| format!(" with model {m}"))
        .unwrap_or_default();
    Ok(format!("Claude Code opened in {label}{model_note}: {dir}"))
}

// ---------------------------------------------------------------- commands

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
/// Launcher state (recent folders, model choice) is owned by the app and kept.
#[tauri::command]
async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    settings: AppSettings,
) -> Result<ProxyStatus, String> {
    settings.validate()?;
    let settings = {
        let mut cur = state.settings.lock().await;
        let merged = AppSettings {
            recent_dirs: cur.recent_dirs.clone(),
            launch_model: cur.launch_model.clone(),
            appearance: cur.appearance,
            ..settings
        };
        merged
            .save(&state.settings_path)
            .map_err(|e| format!("cannot save settings: {e:#}"))?;
        *cur = merged.clone();
        merged
    };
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
        let conn =
            krinolm_core::Store::open(Path::new(&s.db_path)).map_err(|e| format!("{e:#}"))?;
        let mut events =
            krinolm_core::events::recent(&conn, limit.min(1000)).map_err(|e| format!("{e:#}"))?;
        for ev in &mut events {
            ev.price(&pricing);
        }
        Ok(events)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Time window for the cost dashboard.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum CostRange {
    Day,
    Week,
    Month,
    /// Since the first request in the log.
    All,
}

/// `(since, now)` in ms for a range; `All` starts at the first logged request.
pub(crate) fn range_bounds(
    conn: &krinolm_core::rusqlite::Connection,
    range: CostRange,
) -> Result<(i64, i64), String> {
    use krinolm_core::dashboard::{first_request_ms, DAY_MS};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis() as i64;
    let since = match range {
        CostRange::Day => now - DAY_MS,
        CostRange::Week => now - 7 * DAY_MS,
        CostRange::Month => now - 30 * DAY_MS,
        CostRange::All => first_request_ms(conn)
            .map_err(|e| format!("{e:#}"))?
            .unwrap_or(now - DAY_MS)
            .min(now - DAY_MS),
    };
    Ok((since, now))
}

/// Costs, a time series and breakdowns for the selected window.
/// `tz_offset_min`: minutes east of UTC, to align buckets to local time.
#[tauri::command]
async fn cost_dashboard(
    state: State<'_, AppState>,
    range: CostRange,
    tz_offset_min: i32,
) -> Result<krinolm_core::dashboard::Dashboard, String> {
    use krinolm_core::dashboard::{bucket_for, build};
    let s = state.settings.lock().await.clone();
    let pricing = state.host.pricing();
    tauri::async_runtime::spawn_blocking(move || {
        let conn =
            krinolm_core::Store::open(Path::new(&s.db_path)).map_err(|e| format!("{e:#}"))?;
        let (since, now) = range_bounds(&conn, range)?;
        let until = now + 1;
        build(
            &conn,
            since,
            until,
            bucket_for(since, until),
            tz_offset_min,
            &pricing,
        )
        .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Re-reads the router config and applies it without restarting the proxy.
#[tauri::command]
async fn reload_config(app: AppHandle, state: State<'_, AppState>) -> Result<Notice, String> {
    let s = state.settings.lock().await.clone();
    let notice = match state.host.reload(&s).await {
        Ok(message) => Notice { ok: true, message },
        Err(message) => Notice { ok: false, message },
    };
    notify(&app, notice.ok, notice.message.clone());
    Ok(notice)
}

/// Profiles defined in the router config.
#[tauri::command]
async fn list_profiles(state: State<'_, AppState>) -> Result<ProfilesInfo, String> {
    let s = state.settings.lock().await.clone();
    let rc = host::load_config(Path::new(&s.config_path))?;
    Ok(ProfilesInfo {
        profiles: rc.profiles.keys().cloned().collect(),
        default_profile: rc.default_profile.clone(),
    })
}

/// Native folder picker. Resolves to None if the user cancels.
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Open Claude Code in…")
        .pick_folder(move |picked| {
            let _ = tx.send(picked.and_then(|p| p.into_path().ok()));
        });
    Ok(rx
        .await
        .ok()
        .flatten()
        .map(|p| p.to_string_lossy().into_owned()))
}

/// Opens Claude Code in `dir`, pointed at the proxy.
#[tauri::command]
async fn launch_claude_code(
    app: AppHandle,
    dir: String,
    model: LaunchModel,
) -> Result<String, String> {
    launch(&app, dir, model).await
}

/// Whether the app opens at login (a LaunchAgent pointing at this copy of the app).
#[tauri::command]
fn get_login_item(app: AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_login_item(app: AppHandle, enabled: bool) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    let al = app.autolaunch();
    let res = if enabled { al.enable() } else { al.disable() };
    res.map_err(|e| format!("cannot change the login item: {e}"))?;
    al.is_enabled().map_err(|e| e.to_string())
}

/// Applies the appearance to the main window: the webview's
/// `prefers-color-scheme` follows it, so the CSS needs no changes.
pub(crate) fn apply_appearance(app: &AppHandle, appearance: settings::Appearance) {
    if let Some(w) = app.get_webview_window("main") {
        if let Err(e) = w.set_theme(appearance.theme()) {
            tracing::warn!("cannot set the window theme: {e}");
        }
    }
}

/// Sets light, dark or system appearance, saves it and applies it at once.
#[tauri::command]
async fn set_appearance(
    app: AppHandle,
    state: State<'_, AppState>,
    appearance: settings::Appearance,
) -> Result<(), String> {
    {
        let mut cur = state.settings.lock().await;
        let next = AppSettings {
            appearance,
            ..cur.clone()
        };
        next.save(&state.settings_path)
            .map_err(|e| format!("cannot save settings: {e:#}"))?;
        *cur = next;
    }
    apply_appearance(&app, appearance);
    Ok(())
}

/// Where each budget in router.yaml stands.
#[tauri::command]
async fn budget_status(
    state: State<'_, AppState>,
) -> Result<Vec<krinolm_core::budget::BudgetStatus>, String> {
    let s = state.settings.lock().await.clone();
    state.host.budget_status(&s)
}

/// Argument the login item passes: start in the menu bar, window hidden.
const HIDDEN_ARG: &str = "--hidden";

pub fn specta_builder() -> tauri_specta::Builder<Wry> {
    tauri_specta::Builder::<Wry>::new().commands(tauri_specta::collect_commands![
        get_status,
        start_proxy,
        stop_proxy,
        get_settings,
        save_settings,
        recent_requests,
        cost_dashboard,
        reload_config,
        list_profiles,
        pick_folder,
        launch_claude_code,
        rules::read_config,
        rules::check_config,
        rules::preview_config,
        rules::save_config,
        rules::bundled_prices,
        get_login_item,
        budget_status,
        set_login_item,
        set_appearance,
        rules::git_import,
        rules::git_export
    ])
}

/// Writes the TypeScript bindings used by the frontend.
pub fn export_bindings(path: &str) -> anyhow::Result<()> {
    specta_builder()
        .export(
            specta_typescript::Typescript::default()
                .header("// Generated by tauri-specta: do not edit. Run `npm run bindings`.\n"),
            path,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,krinolm_core=info,krinolm_app_lib=info".into()),
        )
        .try_init();

    let builder = specta_builder();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![HIDDEN_ARG]),
        ))
        .invoke_handler(builder.invoke_handler())
        .setup(move |app| {
            builder.mount_events(app)?;
            let settings_path = app.path().app_config_dir()?.join("settings.json");
            let settings = AppSettings::load(&settings_path);
            let autostart = settings.autostart_proxy;
            let recent = settings.recent_dirs.clone();
            let appearance = settings.appearance;
            app.manage(AppState {
                host: ProxyHost::default(),
                settings: Mutex::new(settings),
                settings_path,
                config_seen: std::sync::Mutex::new(None),
            });
            tray::create(app.handle(), &recent)?;
            apply_appearance(app.handle(), appearance);
            // At login the app starts in the menu bar only; otherwise show the window.
            if !std::env::args().any(|a| a == HIDDEN_ARG) {
                show_main_window(app.handle());
            }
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
        .build(tauri::generate_context!())
        .expect("error while building KrinoLM")
        .run(|app, event| {
            // Cmd+Q and the app menu end up here too: route them through the
            // same confirmation as the tray's "Quit".
            match event {
                tauri::RunEvent::ExitRequested { api, .. } if !quit::is_quitting() => {
                    api.prevent_exit();
                    quit::request_quit(app);
                }
                // Clicking the Dock icon brings the hidden window back.
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => show_main_window(app),
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    /// Regenerates `src/bindings.ts` for the frontend.
    #[test]
    fn export_bindings() {
        super::export_bindings("../src/bindings.ts").unwrap();
    }
}
