//! The dashboard window exists only while it is open.
//!
//! A hidden webview keeps its renderer and network processes (about 185 MB on
//! Linux), and most people leave the app in the tray for days. So the window is
//! built when somebody opens the dashboard and destroyed when it is closed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use tauri::{AppHandle, Manager, WebviewWindow, Window, WindowEvent};

pub const WINDOW_LABEL: &str = "main";

type Builder = Box<dyn Fn(&AppHandle) -> tauri::Result<WebviewWindow> + Send + Sync>;

static BUILDER: OnceLock<Builder> = OnceLock::new();
/// Two requests at once (a first run that also opens the window) build one window.
static OPENING: Mutex<()> = Mutex::new(());
/// Set from the close request until the old window is gone.
static CLOSING: AtomicBool = AtomicBool::new(false);
/// Where the exports that are being saved right now go.
static DOWNLOADS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// How to build the window. Nothing is built yet.
pub fn init(builder: Builder) {
    if BUILDER.set(builder).is_err() {
        warn!("The dashboard window was already set up");
    }
}

/// Show the dashboard and focus it, building its window if there is none.
///
/// Returns at once: building a window inside an event handler deadlocks on Windows.
pub fn open(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let _guard = OPENING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if CLOSING.load(Ordering::SeqCst) {
            // Showing the old window now would lose this request with it.
            let deadline = Instant::now() + Duration::from_secs(5);
            while app.get_webview_window(WINDOW_LABEL).is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            CLOSING.store(false, Ordering::SeqCst);
        }
        let window = match app.get_webview_window(WINDOW_LABEL) {
            Some(window) => window,
            None => {
                let Some(build) = BUILDER.get() else {
                    warn!("The dashboard was opened before the server was ready");
                    return;
                };
                // The last window took its downloads with it.
                downloads().clear();
                match build(&app) {
                    Ok(window) => {
                        info!("Opened the dashboard window");
                        window
                    }
                    Err(e) => {
                        warn!("Failed to create the dashboard window: {e}");
                        return;
                    }
                }
            }
        };
        if let Err(e) = window.show().and_then(|()| window.set_focus()) {
            warn!("Failed to show the dashboard window: {e}");
        }
    });
}

fn downloads() -> MutexGuard<'static, Vec<PathBuf>> {
    DOWNLOADS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn download_started(destination: &Path) {
    downloads().push(destination.to_path_buf());
}

/// Whether this is the first report that a download ended. Tell the user only then:
/// on Linux the handlers of windows closed earlier stay connected, so one download
/// is reported once for every time the dashboard was opened.
pub fn download_finished(path: Option<&Path>) -> bool {
    finish(&mut downloads(), path)
}

fn finish(active: &mut Vec<PathBuf>, path: Option<&Path>) -> bool {
    match path.and_then(|path| active.iter().position(|known| known == path)) {
        Some(index) => {
            active.remove(index);
            true
        }
        // A repeated report.
        None if path.is_some() && cfg!(target_os = "linux") => false,
        // A failed download has no path, and macOS never gives one.
        None => active.pop().is_some(),
    }
}

/// Let a close request destroy the window, unless an export is still being saved.
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != WINDOW_LABEL {
        return;
    }
    if let WindowEvent::CloseRequested { api, .. } = event {
        if !downloads().is_empty() {
            info!("An export is still being saved: hiding the dashboard instead of closing it");
            api.prevent_close();
            if let Err(e) = window.hide() {
                warn!("Failed to hide the dashboard window: {e}");
            }
        } else {
            CLOSING.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::finish;
    use std::path::{Path, PathBuf};

    #[cfg(target_os = "linux")]
    #[test]
    fn a_download_reported_by_every_earlier_window_counts_once() {
        let (a, b) = (Path::new("/d/a.json"), Path::new("/d/b.json"));
        let mut active = vec![a.to_path_buf(), b.to_path_buf()];
        assert!(finish(&mut active, Some(a)));
        assert!(!finish(&mut active, Some(a)));
        assert_eq!(
            active,
            [b.to_path_buf()],
            "the other one is still being saved"
        );
        assert!(finish(&mut active, Some(b)));
        assert!(active.is_empty());
    }

    #[test]
    fn a_download_without_a_path_still_ends() {
        let mut active = vec![PathBuf::from("/d/a.json")];
        assert!(finish(&mut active, None));
        assert!(!finish(&mut active, None));
    }
}
