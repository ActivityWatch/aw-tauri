//! Shows that the first launch is busy while it imports the history of python
//! aw-server. With years of data that takes minutes, and neither the server nor
//! the dashboard can start before it is done. (ActivityWatch/aw-tauri#387)

use crate::server_error::StartupError;
use crate::{prepare_aw_server, profile, show_server_error, CliArgs, PreparedServer, UserConfig};
use aw_datastore::{LegacyImportProgress, LegacyImportProgressCallback};
use log::{info, warn};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

const TRAY_ID: &str = "legacy-import";
/// Not "quit": that one's handler needs the server and the module manager.
const QUIT_ID: &str = "quit_import";

enum Startup {
    Importing(LegacyImportProgress),
    Prepared(Box<Result<PreparedServer, StartupError>>),
}

fn percent(progress: &LegacyImportProgress) -> u64 {
    (progress.events_done * 100)
        .checked_div(progress.events_total)
        .unwrap_or(100)
        .min(100)
}

fn menu_text(progress: &LegacyImportProgress) -> String {
    format!(
        "Importing your ActivityWatch history: {}% of {} events",
        percent(progress),
        progress.events_total
    )
}

/// Whether to log this progress: at the start, then once per 10%.
/// `next` is the percentage the next message is due at.
fn log_is_due(next: &AtomicU64, percent: u64) -> bool {
    if percent < next.load(Ordering::Relaxed) {
        return false;
    }
    next.store(percent / 10 * 10 + 10, Ordering::Relaxed);
    true
}

/// Adds messages in the app's log to a progress callback. aw_datastore's own
/// go to the server's log.
pub(crate) fn logged(
    on_progress: impl Fn(LegacyImportProgress) + Send + Sync + 'static,
) -> LegacyImportProgressCallback {
    let next = AtomicU64::new(0);
    Arc::new(move |progress| {
        if log_is_due(&next, percent(&progress)) {
            info!(
                "Importing the python aw-server database: {} of {} events",
                progress.events_done, progress.events_total
            );
        }
        on_progress(progress);
    })
}

/// Prepare the server, then call `start` with it.
///
/// Without an import, `start` has run when this returns. With one, this puts up
/// a tray icon that shows the progress and returns, so that the event loop can
/// run; `start` is then called from another thread.
pub(crate) fn prepare_then_start(
    app: &AppHandle,
    user_config: &'static UserConfig,
    cli_args: &'static CliArgs,
    start: impl FnOnce(&AppHandle, PreparedServer) + Send + 'static,
) {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let progress_tx = tx.clone();
        let prepared = prepare_aw_server(user_config, cli_args, move |progress| {
            if progress.events_total > 0 {
                let _ = progress_tx.send(Startup::Importing(progress));
            }
        });
        let _ = tx.send(Startup::Prepared(Box::new(prepared)));
    });

    match rx.recv() {
        Ok(Startup::Importing(progress)) => {
            let item = show_tray(app, cli_args, &progress)
                .inspect_err(|e| warn!("Failed to show the import in the tray: {e}"))
                .ok();
            let app = app.clone();
            thread::spawn(move || {
                notify(&app);
                let mut shown = percent(&progress);
                let prepared = loop {
                    match rx.recv() {
                        Ok(Startup::Importing(progress)) => {
                            if percent(&progress) == shown {
                                continue;
                            }
                            shown = percent(&progress);
                            if let Some(item) = &item {
                                let _ = item.set_text(menu_text(&progress));
                            }
                        }
                        Ok(Startup::Prepared(prepared)) => break *prepared,
                        Err(_) => break Err(panicked()),
                    }
                };
                // On the main thread a panic ends the app. Here it would only end this
                // thread, and leave a tray icon that says "Importing" for good.
                let finished = catch_unwind(AssertUnwindSafe(|| finish(&app, prepared, start)));
                if finished.is_err() {
                    show_server_error(
                        &app,
                        StartupError::from(
                            "ActivityWatch could not start after the import. Your history is imported; please start it again."
                                .to_string(),
                        ),
                    );
                }
            });
        }
        Ok(Startup::Prepared(prepared)) => finish(app, *prepared, start),
        Err(_) => finish(app, Err(panicked()), start),
    }
}

fn panicked() -> StartupError {
    StartupError::from(
        "ActivityWatch could not open its database. The log file has the details.".to_string(),
    )
}

fn finish(
    app: &AppHandle,
    prepared: Result<PreparedServer, StartupError>,
    start: impl FnOnce(&AppHandle, PreparedServer),
) {
    match prepared {
        Ok(server) => start(app, server),
        // Exit only once the dialog is dismissed. Panicking here, as before,
        // killed the process before the dialog ever appeared.
        Err(failure) => show_server_error(app, failure),
    }
}

fn show_tray(
    app: &AppHandle,
    cli_args: &CliArgs,
    progress: &LegacyImportProgress,
) -> tauri::Result<MenuItem<tauri::Wry>> {
    let item = MenuItem::new(app, menu_text(progress), false, None::<&str>)?;
    // Safe at any point: the next launch goes on with the import.
    let quit = MenuItem::with_id(app, QUIT_ID, "Quit ActivityWatch", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&item, &quit])?;
    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .show_menu_on_left_click(true)
        .tooltip(profile::tray_tooltip(&cli_args.profile));
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    app.on_menu_event(|app, event| {
        if event.id().0 == QUIT_ID {
            info!("Quit during the import; the next launch continues it");
            app.exit(0);
        }
    });
    Ok(item)
}

/// The tray icon that showed the import, if there was one, now with `menu`.
pub(crate) fn take_over_tray(app: &AppHandle, menu: &Menu<tauri::Wry>) -> Option<TrayIcon> {
    let tray = app.tray_by_id(TRAY_ID)?;
    if let Err(e) = tray.set_menu(Some(menu.clone())) {
        warn!("Failed to replace the import's tray menu: {e}");
    }
    Some(tray)
}

fn notify(app: &AppHandle) {
    if let Err(e) = app
        .notification()
        .builder()
        .title("ActivityWatch")
        .body("Importing your ActivityWatch history. Tracking starts when that is done; the tray icon shows the progress.")
        .show()
    {
        warn!("Failed to show the import notification: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(events_done: u64, events_total: u64) -> LegacyImportProgress {
        LegacyImportProgress {
            buckets_done: 0,
            buckets_total: 1,
            events_done,
            events_total,
        }
    }

    #[test]
    fn menu_text_shows_share_and_size() {
        assert_eq!(
            menu_text(&progress(500, 2000)),
            "Importing your ActivityWatch history: 25% of 2000 events"
        );
        // Neither an empty database nor a miscount may break it.
        assert_eq!(percent(&progress(0, 0)), 100);
        assert_eq!(percent(&progress(11, 10)), 100);
    }

    #[test]
    fn logs_the_start_and_every_tenth() {
        let next = AtomicU64::new(0);
        let logged: Vec<u64> = (0..=1000)
            .map(|i| percent(&progress(i, 1000)))
            .filter(|p| log_is_due(&next, *p))
            .collect();
        assert_eq!(logged, [0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100]);
    }
}
