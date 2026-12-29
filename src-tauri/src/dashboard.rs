//! The dashboard window exists only while it is open.
//!
//! A hidden webview keeps its renderer and network processes (about 185 MB on
//! Linux), and most people leave the app in the tray for days. So the window is
//! built when somebody opens the dashboard and destroyed when it is closed.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use log::{info, warn};
use tauri::{AppHandle, Manager, Url, WebviewWindow, Window, WindowEvent};

pub const WINDOW_LABEL: &str = "main";

type Builder = Box<dyn Fn(&AppHandle) -> tauri::Result<WebviewWindow> + Send + Sync>;

static BUILDER: OnceLock<Builder> = OnceLock::new();
/// Two requests at once (a first run that also opens the window) build one window.
static OPENING: Mutex<()> = Mutex::new(());
/// Set from the close request until the old window is gone.
static CLOSING: AtomicBool = AtomicBool::new(false);
/// The address shown when the window was closed.
static LAST_PAGE: Mutex<Option<Url>> = Mutex::new(None);
/// Exports that are being saved right now.
static SAVING: AtomicUsize = AtomicUsize::new(0);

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

/// The dashboard's address, on the page the user closed it on.
pub fn last_page(dashboard: &Url) -> Url {
    let last = LAST_PAGE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    resume(dashboard, last.as_ref())
}

/// The web UI keeps its page in the fragment. Nothing else is taken over, and nothing
/// at all from another address: the dashboard's own one can carry the API key.
fn resume(dashboard: &Url, last: Option<&Url>) -> Url {
    let mut url = dashboard.clone();
    if let Some(last) = last.filter(|last| last.origin() == dashboard.origin()) {
        url.set_fragment(last.fragment());
    }
    url
}

/// The downloads that one window's handler let through.
///
/// On Linux the handlers of windows closed earlier stay connected. A download asks one
/// of them where to go, but tells all of them that it ended, failed ones without a path.
/// So only the handler that was asked may count it and tell the user.
#[derive(Default)]
pub struct Downloads {
    saving: AtomicUsize,
    refused: AtomicUsize,
}

impl Downloads {
    pub fn started(&self) {
        self.saving.fetch_add(1, Ordering::SeqCst);
        SAVING.fetch_add(1, Ordering::SeqCst);
    }

    /// The user was told already. Linux still reports a refused download as failed.
    pub fn refused(&self) {
        if cfg!(target_os = "linux") {
            self.refused.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Whether to tell the user how this download ended.
    pub fn finished(&self, success: bool) -> bool {
        if !success && take(&self.refused) {
            return false;
        }
        take(&self.saving) && take(&SAVING)
    }
}

/// Count one down, unless nothing is left.
fn take(count: &AtomicUsize) -> bool {
    // Handlers run on the event loop only, so nothing changes the count in between.
    let left = count.load(Ordering::SeqCst);
    if left > 0 {
        count.store(left - 1, Ordering::SeqCst);
    }
    left > 0
}

/// Let a close request destroy the window, unless an export is still being saved.
pub fn on_window_event(window: &Window, event: &WindowEvent) {
    if window.label() != WINDOW_LABEL {
        return;
    }
    if let WindowEvent::CloseRequested { api, .. } = event {
        if SAVING.load(Ordering::SeqCst) > 0 {
            info!("An export is still being saved: hiding the dashboard instead of closing it");
            api.prevent_close();
            if let Err(e) = window.hide() {
                warn!("Failed to hide the dashboard window: {e}");
            }
        } else {
            CLOSING.store(true, Ordering::SeqCst);
            let page = window
                .get_webview_window(WINDOW_LABEL)
                .and_then(|window| window.url().ok());
            *LAST_PAGE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = page;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{resume, Downloads, SAVING};
    use std::sync::atomic::Ordering;
    use tauri::Url;

    #[test]
    fn the_dashboard_opens_on_the_page_it_was_closed_on() {
        let url = |s: &str| Url::parse(s).unwrap();
        let dashboard = url("http://127.0.0.1:5600/?token=secret");
        assert_eq!(resume(&dashboard, None), dashboard);
        assert_eq!(
            resume(&dashboard, Some(&url("http://127.0.0.1:5600/#/timeline"))),
            url("http://127.0.0.1:5600/?token=secret#/timeline")
        );
        for other in [
            "http://127.0.0.1:5601/#/x",
            "https://example.com/#/x",
            "about:blank",
        ] {
            assert_eq!(resume(&dashboard, Some(&url(other))), dashboard);
        }
        // The server failed to start: the window explains nothing and gets no address.
        let blank = url("about:blank");
        assert_eq!(resume(&blank, Some(&dashboard)), blank);
    }

    // One test, because the count is shared by the whole app.
    #[test]
    fn only_the_handler_that_was_asked_settles_a_download() {
        let saving = || SAVING.load(Ordering::SeqCst);
        let (asked, stale) = (Downloads::default(), Downloads::default());
        asked.started();
        asked.started();
        // The first one fails and the second is saved; both handlers hear of both.
        assert!(!stale.finished(false));
        assert!(asked.finished(false));
        assert_eq!(saving(), 1, "the second one is still being saved");
        assert!(asked.finished(true));
        assert!(!stale.finished(true));
        assert_eq!(saving(), 0);

        // A refused download does not settle one that is being saved.
        #[cfg(target_os = "linux")]
        {
            asked.started();
            asked.refused();
            assert!(!asked.finished(false));
            assert_eq!(saving(), 1);
            assert!(asked.finished(true));
            assert_eq!(saving(), 0);
        }
    }
}
