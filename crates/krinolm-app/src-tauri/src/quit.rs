//! Quitting: every way out (tray "Quit", Cmd+Q, the app menu) goes through
//! `request_quit`, which asks first when Claude Code sessions are likely
//! still using the proxy. Without the proxy those sessions fail until the
//! app is started again.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::AppState;

/// Requests within this window count as "in use".
pub const RECENT_MS: i64 = 30 * 60 * 1000;

/// Set once the user has confirmed (or nothing needed confirming), so the
/// exit that follows is not intercepted again.
static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn is_quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activity {
    pub requests: u32,
    pub last_ms: Option<i64>,
}

/// Requests the proxy logged since `since_ms` (read-only; errors mean "no data").
pub fn activity(db_path: &Path, since_ms: i64) -> Activity {
    let none = Activity {
        requests: 0,
        last_ms: None,
    };
    let Ok(conn) = krinolm_core::rusqlite::Connection::open_with_flags(
        db_path,
        krinolm_core::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return none;
    };
    conn.query_row(
        "SELECT COUNT(*), MAX(ts_ms) FROM requests WHERE ts_ms >= ?1",
        [since_ms],
        |r| {
            Ok(Activity {
                requests: r.get::<_, i64>(0)?.try_into().unwrap_or(u32::MAX),
                last_ms: r.get(1)?,
            })
        },
    )
    .unwrap_or(none)
}

/// The confirmation text, or `None` when quitting needs no confirmation.
pub fn warning(activity: Activity, now_ms: i64) -> Option<String> {
    let last = activity.last_ms?;
    if activity.requests == 0 || now_ms - last > RECENT_MS {
        return None;
    }
    let minutes = ((now_ms - last).max(0) / 60_000) as u64;
    let when = match minutes {
        0 => "less than a minute ago".to_string(),
        1 => "1 minute ago".to_string(),
        m => format!("{m} minutes ago"),
    };
    let n = activity.requests;
    let requests = if n == 1 {
        "1 request".to_string()
    } else {
        format!("{n} requests")
    };
    Some(format!(
        "The proxy handled {requests} in the last 30 minutes, the last one {when}.\n\n\
         Claude Code sessions started through KrinoLM will fail until you open it again."
    ))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Quits, asking first if the in-process proxy was used recently.
pub fn request_quit(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let s = state.settings.lock().await.clone();
        let message = if s.confirm_quit && state.host.is_running().await {
            let db = s.db_path.clone();
            let since = now_ms() - RECENT_MS;
            let act = tokio::task::spawn_blocking(move || activity(Path::new(&db), since))
                .await
                .unwrap_or(Activity {
                    requests: 0,
                    last_ms: None,
                });
            warning(act, now_ms())
        } else {
            None
        };
        match message {
            None => quit_now(app).await,
            Some(text) => {
                let handle = app.clone();
                app.dialog()
                    .message(text)
                    .title("Quit KrinoLM?")
                    .kind(MessageDialogKind::Warning)
                    .buttons(MessageDialogButtons::OkCancelCustom(
                        "Quit".into(),
                        "Cancel".into(),
                    ))
                    .show(move |quit| {
                        if quit {
                            tauri::async_runtime::spawn(quit_now(handle));
                        }
                    });
            }
        }
    });
}

async fn quit_now(app: AppHandle) {
    QUITTING.store(true, Ordering::SeqCst);
    let state = app.state::<AppState>();
    let s = state.settings.lock().await.clone();
    let _ = state.host.stop(&s).await;
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn warns_only_after_recent_requests() {
        let idle = Activity {
            requests: 0,
            last_ms: None,
        };
        assert_eq!(warning(idle, NOW), None);

        let old = Activity {
            requests: 4,
            last_ms: Some(NOW - RECENT_MS - 1),
        };
        assert_eq!(warning(old, NOW), None);

        let busy = Activity {
            requests: 12,
            last_ms: Some(NOW - 3 * 60_000),
        };
        let text = warning(busy, NOW).unwrap();
        assert!(text.contains("12 requests"), "{text}");
        assert!(text.contains("3 minutes ago"), "{text}");

        let one = Activity {
            requests: 1,
            last_ms: Some(NOW - 10_000),
        };
        let text = warning(one, NOW).unwrap();
        assert!(
            text.contains("1 request in") && text.contains("less than a minute"),
            "{text}"
        );
    }

    #[test]
    fn activity_reads_the_log_and_tolerates_a_missing_db() {
        let missing = std::env::temp_dir().join("krinolm-quit-missing.db");
        let _ = std::fs::remove_file(&missing);
        assert_eq!(activity(&missing, 0).requests, 0);

        let path = std::env::temp_dir().join(format!("krinolm-quit-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = krinolm_core::rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE requests (id TEXT PRIMARY KEY, ts_ms INTEGER NOT NULL);
                 INSERT INTO requests VALUES ('a', 100), ('b', 200), ('c', 300);",
            )
            .unwrap();
        }
        assert_eq!(
            activity(&path, 150),
            Activity {
                requests: 2,
                last_ms: Some(300)
            }
        );
        let _ = std::fs::remove_file(&path);
    }
}
