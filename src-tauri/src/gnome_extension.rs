//! Say so when GNOME hides the user's windows from ActivityWatch.
//!
//! On Wayland, GNOME tells no program which window is active. aw-awatcher gets it
//! from a GNOME Shell extension that the user has to install. Without it, only
//! windows that run through XWayland are recorded, and nothing else says why.

use log::{debug, warn};
use std::sync::Once;
use std::time::Duration;

const EXTENSION_URL: &str = "https://extensions.gnome.org/extension/5592/focused-window-d-bus/";

/// About as long as aw-awatcher itself tries to reach the extension. Right after
/// login GNOME Shell may still be loading its extensions.
const GRACE_PERIOD: Duration = Duration::from_secs(10);

/// Check once per run, in the background. Call it when aw-awatcher has started.
pub(crate) fn check_in_background() {
    static CHECK: Once = Once::new();
    CHECK.call_once(|| {
        let var = |name| std::env::var(name).unwrap_or_default();
        if needs_extension(
            &var("XDG_CURRENT_DESKTOP"),
            &var("XDG_SESSION_TYPE"),
            &var("WAYLAND_DISPLAY"),
        ) {
            std::thread::spawn(|| match wait_and_check() {
                Ok(true) => tell_user(),
                Ok(false) => {
                    debug!("No sign that the GNOME extension for window titles is missing")
                }
                Err(e) => debug!("Could not check for the GNOME extension: {e}"),
            });
        }
    });
}

fn needs_extension(desktop: &str, session_type: &str, wayland_display: &str) -> bool {
    let is = |wanted: &str| desktop.split(':').any(|n| n.eq_ignore_ascii_case(wanted));
    // Phosh calls itself Phosh:GNOME, but tells aw-awatcher about windows without an extension
    is("gnome")
        && !is("phosh")
        && (session_type.eq_ignore_ascii_case("wayland") || !wayland_display.is_empty())
}

/// Returns whether the extension is missing.
fn wait_and_check() -> zbus::Result<bool> {
    let connection = zbus::blocking::connection::Builder::session()?
        .method_timeout(Duration::from_secs(10))
        .build()?;
    missing_while_unlocked(
        || extension_missing(&connection),
        || screen_locked(&connection),
        || std::thread::sleep(GRACE_PERIOD),
    )
}

/// GNOME switches extensions off while the screen is locked, and on again after the
/// unlocking. So "missing" counts only if the screen was unlocked before the wait and
/// still is after the call. Otherwise ask again later.
fn missing_while_unlocked(
    mut missing: impl FnMut() -> zbus::Result<bool>,
    mut locked: impl FnMut() -> bool,
    wait: impl Fn(),
) -> zbus::Result<bool> {
    let mut was_locked = locked();
    loop {
        wait();
        if !missing()? {
            return Ok(false);
        }
        let is_locked = locked();
        if !was_locked && !is_locked {
            return Ok(true);
        }
        was_locked = is_locked;
    }
}

fn screen_locked(connection: &zbus::blocking::Connection) -> bool {
    connection
        .call_method(
            Some("org.gnome.ScreenSaver"),
            "/org/gnome/ScreenSaver",
            Some("org.gnome.ScreenSaver"),
            "GetActive",
            &(),
        )
        .and_then(|reply| reply.body().deserialize::<bool>())
        .unwrap_or(false)
}

/// Makes the same call as aw-awatcher does to find out whether it can run.
fn extension_missing(connection: &zbus::blocking::Connection) -> zbus::Result<bool> {
    match connection.call_method(
        Some("org.gnome.Shell"),
        "/org/gnome/shell/extensions/FocusedWindow",
        Some("org.gnome.shell.extensions.FocusedWindow"),
        "Get",
        &(),
    ) {
        Ok(_) => Ok(false),
        Err(zbus::Error::MethodError(name, _, _)) => Ok(means_missing(name.as_str())),
        Err(e) => Err(e),
    }
}

/// Any other error (no answer in time, no GNOME Shell on the bus) doesn't say that
/// the extension is missing.
fn means_missing(error_name: &str) -> bool {
    matches!(
        error_name,
        "org.freedesktop.DBus.Error.UnknownMethod" | "org.freedesktop.DBus.Error.UnknownObject"
    )
}

fn tell_user() {
    warn!(
        "GNOME on Wayland without the Focused Window D-Bus extension: \
         most windows will not be recorded. Install it from {EXTENSION_URL}"
    );
    if crate::is_daemon_mode() {
        return;
    }
    // Plain GNOME shows no tray icon: so the click opens the page, and the text doesn't
    // say "restart ActivityWatch", which needs the tray menu.
    // GNOME cuts the banner off after about 60 characters, and the click closes it.
    let shown = notify_rust::Notification::new()
        .appname("ActivityWatch")
        .summary("ActivityWatch can't see your windows")
        .body("Click to get the missing GNOME extension, then log in again.")
        .action("default", "Install extension")
        .show();
    match shown {
        // Blocks this thread until the notification is clicked or closed.
        Ok(handle) => handle.wait_for_action(|action| {
            if action == "default" {
                if let Err(e) = crate::host_env::open_detached(EXTENSION_URL) {
                    warn!("Failed to open {EXTENSION_URL}: {e}");
                }
            }
        }),
        Err(e) => warn!("Failed to show the notification about the GNOME extension: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_gnome_on_wayland_needs_the_extension() {
        assert!(needs_extension("GNOME", "wayland", "wayland-0"));
        assert!(needs_extension("ubuntu:GNOME", "wayland", ""));
        assert!(needs_extension("GNOME", "", "wayland-0"));
        assert!(!needs_extension("GNOME", "x11", ""));
        assert!(!needs_extension("KDE", "wayland", "wayland-0"));
        assert!(!needs_extension("Phosh:GNOME", "wayland", "wayland-0"));
        assert!(!needs_extension("X-Cinnamon", "wayland", "wayland-0"));
        assert!(!needs_extension("", "", ""));
    }

    #[test]
    fn only_an_unknown_object_or_method_means_the_extension_is_missing() {
        assert!(means_missing("org.freedesktop.DBus.Error.UnknownMethod"));
        assert!(means_missing("org.freedesktop.DBus.Error.UnknownObject"));
        // No GNOME Shell on the bus
        assert!(!means_missing("org.freedesktop.DBus.Error.ServiceUnknown"));
        // A fault inside the extension
        assert!(!means_missing("org.gnome.gjs.JSError.Error"));
    }

    #[test]
    fn missing_counts_only_if_the_screen_stayed_unlocked() {
        // (locked at each look, missing at each call) -> the verdict
        let verdict = |locked: &[bool], missing: &[bool]| {
            let (mut locked, mut missing) = (locked.iter(), missing.iter());
            let verdict = missing_while_unlocked(
                || Ok(*missing.next().unwrap()),
                || *locked.next().unwrap(),
                || (),
            );
            assert!(locked.next().is_none() && missing.next().is_none());
            verdict.unwrap()
        };
        assert!(verdict(&[false, false], &[true]));
        assert!(!verdict(&[false], &[false]));
        // Unlocked right after the call: the extension comes back
        assert!(!verdict(&[true, false], &[true, false]));
        // Locked in between, and really missing
        assert!(verdict(&[false, true, false, false], &[true, true, true]));
    }
}
