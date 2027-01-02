//! The dashboard window exists only while it is open.
//!
//! A hidden webview keeps its renderer and network processes (about 185 MB on
//! Linux), and most people leave the app in the tray for days. So the window is
//! built when somebody opens the dashboard and destroyed when it is closed.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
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
/// Exports the page is still fetching from the server. The web UI holds the whole
/// file before it starts the download, so until then the app sees no download.
static FETCHING: AtomicUsize = AtomicUsize::new(0);
/// A close that hid the dashboard until its exports finish.
static CLOSE_AFTER_DOWNLOADS: AtomicBool = AtomicBool::new(false);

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
        let mut deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let existing = app.get_webview_window(WINDOW_LABEL);
            if CLOSING.load(Ordering::SeqCst) && existing.is_some() {
                // Never clear the flag while the dying window is still registered.
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let window = match existing {
                Some(window) => window,
                None => {
                    CLOSING.store(false, Ordering::SeqCst);
                    FETCHING.store(0, Ordering::SeqCst);
                    let Some(build) = BUILDER.get() else {
                        warn!("The dashboard was opened before the server was ready");
                        return;
                    };
                    match build(&app) {
                        Ok(window) => {
                            info!("Opened the dashboard window");
                            // A slow build must not use up the time to show the window.
                            deadline = Instant::now() + Duration::from_secs(5);
                            window
                        }
                        Err(e) => {
                            warn!("Failed to create the dashboard window: {e}");
                            return;
                        }
                    }
                }
            };
            // CloseRequested runs on the main thread. Check and show together
            // there so a close between the lookup and show makes us retry.
            let (send, receive) = mpsc::channel();
            if let Err(e) = app.run_on_main_thread(move || {
                let result = if CLOSING.load(Ordering::SeqCst) {
                    Ok(false)
                } else {
                    CLOSE_AFTER_DOWNLOADS.store(false, Ordering::SeqCst);
                    window.show().map(|()| {
                        if let Err(e) = window.set_focus() {
                            warn!("The dashboard is visible but could not be focused: {e}");
                        }
                        true
                    })
                };
                let _ = send.send(result);
            }) {
                warn!("Failed to schedule opening the dashboard: {e}");
                return;
            }
            match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(true)) => return,
                Ok(Ok(false)) => std::thread::sleep(Duration::from_millis(10)),
                Ok(Err(e)) => {
                    warn!("Failed to show the dashboard window: {e}");
                    if app.get_webview_window(WINDOW_LABEL).is_some()
                        && !CLOSING.load(Ordering::SeqCst)
                    {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        warn!("Timed out waiting to open the dashboard window");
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

    /// The user was told already. WebKitGTK still reports a refused download as failed.
    pub fn refused(&self) {
        if cfg!(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        )) {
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

/// Whether closing the window now would lose an export.
fn exporting() -> bool {
    SAVING.load(Ordering::SeqCst) > 0 || FETCHING.load(Ordering::SeqCst) > 0
}

/// Tells the app how many exports the page is fetching. An export counts until the
/// page clicked its download link and the download had time to start. Preparing a
/// large file takes the page a while after the last byte arrived.
pub const EXPORT_SCRIPT: &str = r#"
(function () {
    if (window.top !== window) { return; }
    var fetching = 0;
    var unclicked = [];
    function tell() {
        window.__TAURI_INTERNALS__.invoke('exports_fetching', { count: fetching }).catch(function () {});
    }
    function settle(entry) {
        if (entry.settled) { return; }
        entry.settled = true;
        unclicked = unclicked.filter(function (other) { return other !== entry; });
        setTimeout(function () { fetching -= 1; tell(); }, 5000);
    }
    document.addEventListener('click', function (e) {
        if (!e.target.closest || !e.target.closest('a[download]')) { return; }
        // The link can only belong to an export that finished loading.
        var loaded = unclicked.filter(function (entry) { return entry.request.readyState === 4; });
        if (loaded.length) { settle(loaded[0]); }
    }, true);
    var open = XMLHttpRequest.prototype.open;
    var send = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
        var path = new URL(url, location.href).pathname;
        this.__awExport = /^\/api\/0\/(buckets\/[^/]+\/)?export(\/|$)/.test(path);
        return open.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
        if (this.__awExport) {
            this.__awExport = false;
            fetching += 1;
            tell();
            // Before loadend: the web UI hears that first and may click at once.
            var entry = { settled: false, request: this };
            unclicked.push(entry);
            this.addEventListener('loadend', function () {
                if (this.status !== 200) { settle(entry); return; }
                // Should the page never offer the file, don't keep it forever.
                setTimeout(function () { settle(entry); }, 300000);
            }, { once: true });
        }
        return send.apply(this, arguments);
    };
    // A reload ends the exports of the page before it.
    window.addEventListener('DOMContentLoaded', tell);
})();
"#;

/// Called by [`EXPORT_SCRIPT`]. Runs on the main thread, like the window events.
#[tauri::command]
pub fn exports_fetching(app: AppHandle, count: usize) {
    FETCHING.store(count, Ordering::SeqCst);
    downloads_finished(&app);
}

fn take_pending_close() -> bool {
    let close = !exporting() && CLOSE_AFTER_DOWNLOADS.swap(false, Ordering::SeqCst);
    if close {
        // close() queues CloseRequested; block a show before that event arrives.
        CLOSING.store(true, Ordering::SeqCst);
    }
    close
}

fn defer_close() {
    CLOSE_AFTER_DOWNLOADS.store(true, Ordering::SeqCst);
    CLOSING.store(false, Ordering::SeqCst);
}

/// Release a hidden dashboard after the last export, unless it was reopened.
pub fn downloads_finished(app: &AppHandle) {
    if take_pending_close() {
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            if let Err(e) = window.close() {
                CLOSING.store(false, Ordering::SeqCst);
                warn!("Failed to close the dashboard after its exports: {e}");
            }
        }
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
        if exporting() {
            info!("An export is still being saved: hiding the dashboard instead of closing it");
            api.prevent_close();
            defer_close();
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
    use super::{
        defer_close, resume, take_pending_close, Downloads, CLOSE_AFTER_DOWNLOADS, CLOSING,
        FETCHING, SAVING,
    };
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

        // A hidden close waits for all exports, and is consumed only once.
        asked.started();
        asked.started();
        CLOSE_AFTER_DOWNLOADS.store(true, Ordering::SeqCst);
        assert!(asked.finished(false));
        assert!(!take_pending_close());
        assert!(asked.finished(true));
        assert!(take_pending_close());
        assert!(
            CLOSING.load(Ordering::SeqCst),
            "queued close must block a racing show"
        );
        assert!(!take_pending_close());
        // Another export started before the queued CloseRequested arrived.
        asked.started();
        defer_close();
        assert!(
            !CLOSING.load(Ordering::SeqCst),
            "a prevented close must allow reopening"
        );
        assert!(!take_pending_close());
        assert!(asked.finished(true));
        assert!(take_pending_close());
        CLOSING.store(false, Ordering::SeqCst);

        // The page still fetches an export: no download has started yet.
        FETCHING.store(1, Ordering::SeqCst);
        defer_close();
        assert!(!take_pending_close());
        // The download starts before the page stops counting.
        asked.started();
        FETCHING.store(0, Ordering::SeqCst);
        assert!(!take_pending_close());
        assert!(asked.finished(true));
        assert!(take_pending_close());
        CLOSING.store(false, Ordering::SeqCst);

        // A refused download does not settle one that is being saved.
        #[cfg(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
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
