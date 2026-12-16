//! Menu bar icon and menu. The menu is rebuilt when the recent folders change.

use std::path::Path;
use std::sync::Mutex;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};
use tauri_plugin_dialog::DialogExt;

use crate::host::{ProxyState, ProxyStatus};
use crate::AppState;

const TRAY_ID: &str = "main";
/// Recent folders shown in the menu.
const MENU_RECENTS: usize = 6;

/// Items whose text follows the proxy state.
struct Items {
    status: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
}

#[derive(Default)]
pub struct Tray(Mutex<Option<Items>>);

fn status_line(st: &ProxyStatus) -> String {
    let mode = st.mode.as_deref().unwrap_or("-");
    match st.state {
        ProxyState::Running => format!("Proxy running ({mode}) on {}", st.listen),
        ProxyState::External => format!("External proxy ({mode}) on {}", st.listen),
        ProxyState::Stopped => "Proxy stopped".into(),
        ProxyState::Error => "Proxy error: open the window for details".into(),
    }
}

/// "…/parent/name" for menu labels.
fn short_dir(d: &str) -> String {
    let parts: Vec<_> = Path::new(d).components().rev().take(2).collect();
    let tail: std::path::PathBuf = parts.into_iter().rev().collect();
    format!("…/{}", tail.display())
}

fn build_menu(app: &AppHandle, recent: &[String]) -> tauri::Result<(Menu<Wry>, Items)> {
    let status = MenuItem::with_id(app, "status", "Proxy stopped", false, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Start proxy", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open llm-router", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit llm-router", true, None::<&str>)?;

    let launch = Submenu::with_id(app, "launch", "Launch Claude Code", true)?;
    for (i, d) in recent.iter().take(MENU_RECENTS).enumerate() {
        launch.append(&MenuItem::with_id(
            app,
            format!("launch:{i}"),
            short_dir(d),
            true,
            None::<&str>,
        )?)?;
    }
    if !recent.is_empty() {
        launch.append(&PredefinedMenuItem::separator(app)?)?;
    }
    launch.append(&MenuItem::with_id(
        app,
        "launch:pick",
        "Choose folder…",
        true,
        None::<&str>,
    )?)?;

    let menu = Menu::with_items(
        app,
        &[
            &status,
            &PredefinedMenuItem::separator(app)?,
            &toggle,
            &launch,
            &open,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;
    Ok((menu, Items { status, toggle }))
}

pub fn create(app: &AppHandle, recent: &[String]) -> tauri::Result<()> {
    let (menu, items) = build_menu(app, recent)?;
    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon_templated(icon)
        .tooltip("llm-router")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .build(app)?;
    app.manage(Tray(Mutex::new(Some(items))));
    Ok(())
}

/// Rebuilds the menu (e.g. after the recent folders changed).
pub async fn rebuild(app: &AppHandle) {
    let state = app.state::<AppState>();
    let s = state.settings.lock().await.clone();
    let st = state.host.status(&s).await;
    let Ok((menu, items)) = build_menu(app, &s.recent_dirs) else {
        return;
    };
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_menu(Some(menu));
    }
    if let Some(t) = app.try_state::<Tray>() {
        *t.0.lock().expect("tray lock") = Some(items);
    }
    update(app, &st);
}

/// Follows the proxy state in the menu.
pub fn update(app: &AppHandle, st: &ProxyStatus) {
    let Some(t) = app.try_state::<Tray>() else {
        return;
    };
    let guard = t.0.lock().expect("tray lock");
    let Some(items) = guard.as_ref() else { return };
    let _ = items.status.set_text(status_line(st));
    let running = st.state == ProxyState::Running;
    let _ = items
        .toggle
        .set_text(if running { "Stop proxy" } else { "Start proxy" });
    let _ = items.toggle.set_enabled(st.state != ProxyState::External);
}

fn on_menu(app: &AppHandle, id: &str) {
    let app = app.clone();
    match id {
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
                    crate::start_and_forward(&app, &s).await
                };
                crate::publish(&app, &st);
            });
        }
        "open" => crate::show_main_window(&app),
        "quit" => {
            tauri::async_runtime::spawn(async move {
                let state = app.state::<AppState>();
                let s = state.settings.lock().await.clone();
                let _ = state.host.stop(&s).await;
                app.exit(0);
            });
        }
        "launch:pick" => {
            let handle = app.clone();
            app.dialog()
                .file()
                .set_title("Open Claude Code in…")
                .pick_folder(move |picked| {
                    let Some(dir) = picked.and_then(|p| p.into_path().ok()) else {
                        return;
                    };
                    let dir = dir.to_string_lossy().into_owned();
                    tauri::async_runtime::spawn(
                        async move { launch_from_menu(&handle, dir).await },
                    );
                });
        }
        other => {
            if let Some(i) = other
                .strip_prefix("launch:")
                .and_then(|i| i.parse::<usize>().ok())
            {
                tauri::async_runtime::spawn(async move {
                    let dir = app
                        .state::<AppState>()
                        .settings
                        .lock()
                        .await
                        .recent_dirs
                        .get(i)
                        .cloned();
                    if let Some(dir) = dir {
                        launch_from_menu(&app, dir).await;
                    }
                });
            }
        }
    }
}

/// Launches with the last model choice; on failure, shows the window with the reason.
async fn launch_from_menu(app: &AppHandle, dir: String) {
    let choice = app
        .state::<AppState>()
        .settings
        .lock()
        .await
        .launch_model
        .clone();
    if let Err(message) = crate::launch(app, dir, choice).await {
        crate::show_main_window(app);
        crate::notify(app, false, message);
    }
}
