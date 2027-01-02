//! Update checks, the tray "Receive beta updates" item and the About dialog.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use log::{error, info, warn};
use tauri::menu::CheckMenuItem;
use tauri::{AppHandle, Url, Wry};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

use crate::update_channel::{self, UpdateChannel};
use crate::{dialog_text, get_config, release_version};

/// Menu id of the tray "Receive beta updates" item.
pub const BETA_MENU_ID: &str = "beta_updates";
/// Menu id of the tray "About ActivityWatch" item.
pub const ABOUT_MENU_ID: &str = "about";

const ENABLE_BETA_TEXT: &str = "Beta versions come out before the stable release and may have \
more bugs. You will get stable releases too.\n\nIf you turn this off later, you keep the version \
you have until a newer stable release comes out.";

/// The channel chosen in the tray since launch; `None` means the one in the
/// config read at startup.
static CHOSEN: Mutex<Option<UpdateChannel>> = Mutex::new(None);

/// The tray check item of the current menu, replaced when the menu is rebuilt.
static BETA_ITEM: Mutex<Option<CheckMenuItem<Wry>>> = Mutex::new(None);

fn current_channel() -> UpdateChannel {
    CHOSEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .unwrap_or_else(|| get_config().updates.channel)
}

/// Why no update check runs, or `None` if checks are on.
fn checks_disabled() -> Option<&'static str> {
    if crate::updates_disabled_via_env() {
        Some("AW_DISABLE_AUTO_UPDATE")
    } else if !get_config().updates.check {
        Some("[updates] check = false")
    } else {
        None
    }
}

/// The update feeds this build was made with.
pub fn configured_endpoints(app: &AppHandle) -> Vec<Url> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|c| c.get("endpoints"))
        .and_then(|e| serde_json::from_value(e.clone()).ok())
        .unwrap_or_default()
}

/// Builds the "Receive beta updates" item, or `None` for a build that can't
/// switch channel (research builds and builds without a feed). It is greyed out
/// while update checks are off, since it would have no effect.
pub fn build_beta_item(app: &AppHandle) -> Option<CheckMenuItem<Wry>> {
    if !update_channel::can_switch(&configured_endpoints(app)) {
        return None;
    }
    let item = CheckMenuItem::with_id(
        app,
        BETA_MENU_ID,
        "Receive beta updates",
        checks_disabled().is_none(),
        current_channel() == UpdateChannel::Beta,
        None::<&str>,
    )
    .expect("Failed to create beta updates menu item");
    *BETA_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(item.clone());
    // A change made while the item was being created went to the previous one.
    sync_beta_item();
    Some(item)
}

/// Makes the checkmark show the channel in use.
fn sync_beta_item() {
    // Release the lock first: `set_checked` waits for the main thread, which
    // may itself be waiting for this lock to rebuild the menu.
    let item = BETA_ITEM.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(item) = item {
        // The channel can change while `set_checked` waits for the main thread.
        crate::manager::sync_checked(
            || current_channel() == UpdateChannel::Beta,
            |checked| {
                if let Err(e) = item.set_checked(checked) {
                    warn!("Failed to update the beta updates tray checkmark: {e}");
                }
            },
        );
    }
}

/// Handles a click on "Receive beta updates". Turning it on asks first.
pub fn handle_beta_click(app: &AppHandle) {
    // The click has already flipped the checkmark; it follows the saved
    // setting, not the click.
    sync_beta_item();
    if current_channel() == UpdateChannel::Beta {
        set_channel(app, UpdateChannel::Stable);
        return;
    }
    let handle = app.clone();
    app.dialog()
        .message(dialog_text(ENABLE_BETA_TEXT.to_string()))
        .title("Receive beta updates?")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Turn On".to_string(),
            "Cancel".to_string(),
        ))
        .show(move |approved| {
            if approved {
                set_channel(&handle, UpdateChannel::Beta);
            }
        });
}

/// Saves the channel and uses it from now on, without a restart.
fn set_channel(app: &AppHandle, channel: UpdateChannel) {
    if let Err(e) = crate::config_edit::persist_update_channel(channel) {
        error!("{e}");
        app.dialog()
            .message(dialog_text(format!(
                "Could not change the beta updates setting.\n\n{e}"
            )))
            .kind(MessageDialogKind::Error)
            .title("Beta updates")
            .show(|_| {});
        return;
    }
    *CHOSEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(channel);
    info!("Update channel set to {}", channel.as_str());
    sync_beta_item();
    if channel == UpdateChannel::Beta {
        tauri::async_runtime::spawn(check_for_updates(app.clone()));
    }
}

/// Shows the version and where updates come from.
pub fn show_about(app: &AppHandle) {
    let version = match release_version::bundle_version() {
        Some(version) => version.to_string(),
        None => format!("{} (development build)", app.package_info().version),
    };
    let updates = updates_line(
        &configured_endpoints(app),
        checks_disabled().is_none(),
        current_channel(),
    );
    app.dialog()
        .message(dialog_text(format!("Version: {version}\n{updates}")))
        .kind(MessageDialogKind::Info)
        .title("About ActivityWatch")
        .show(|_| {});
}

fn updates_line(endpoints: &[Url], checks_on: bool, channel: UpdateChannel) -> String {
    if endpoints.is_empty() {
        return "Updates: not available in this build".into();
    }
    let channel = if update_channel::can_switch(endpoints) {
        channel.as_str()
    } else {
        "specific to this build"
    };
    let suffix = if checks_on { "" } else { " (checks are off)" };
    format!("Update channel: {channel}{suffix}")
}

/// Set while an update is being looked for, offered or installed, and after one
/// was installed, so that turning beta on can't start a second download.
static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy(&'static AtomicBool);

impl Busy {
    fn begin(flag: &'static AtomicBool) -> Option<Self> {
        // `then`, not `then_some`: a guard built for a refused attempt would
        // free the flag when dropped.
        (!flag.swap(true, Ordering::SeqCst)).then(|| Busy(flag))
    }

    /// Stay busy until the app restarts.
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Looks for an update on the current channel and offers or downloads it,
/// depending on `[updates] auto_download`.
pub async fn check_for_updates(handle: AppHandle) {
    if let Some(reason) = checks_disabled() {
        info!("Update check disabled via {reason}");
        return;
    }
    loop {
        let Some(busy) = Busy::begin(&BUSY) else {
            info!("An update check or update is already in progress");
            return;
        };
        let channel = current_channel();
        info!("Checking for updates (channel: {})...", channel.as_str());
        let found = match crate::build_updater(&handle, channel) {
            Ok(updater) => updater.check().await,
            Err(e) => Err(e),
        };
        // The channel was changed in the tray meanwhile: this answer is about
        // the wrong feed.
        if current_channel() != channel {
            continue;
        }
        match found {
            Ok(Some(update)) => {
                offer_update(handle, update, busy, channel);
                return;
            }
            Ok(None) => info!("App is up to date."),
            Err(e) => warn!("Failed to check for updates: {}", e),
        }
        // A change between the comparison above and this point found the check
        // still running and left it to this loop.
        drop(busy);
        if current_channel() == channel {
            return;
        }
    }
}

/// Whether an offer made on `offered` still matches the channel in use.
fn offer_is_current(offered: UpdateChannel) -> bool {
    current_channel() == offered
}

/// Ends an offer made on `channel` that didn't lead to an update. If the channel
/// was changed meanwhile, that check was skipped, so it runs now.
fn end_offer(handle: AppHandle, busy: Busy, channel: UpdateChannel) {
    drop(busy);
    if current_channel() != channel {
        tauri::async_runtime::spawn(check_for_updates(handle));
    }
}

fn offer_update(
    handle: AppHandle,
    update: tauri_plugin_updater::Update,
    busy: Busy,
    channel: UpdateChannel,
) {
    if get_config().updates.auto_download {
        info!(
            "Update available: {}. Downloading and installing automatically...",
            update.version
        );
        match handle
            .notification()
            .builder()
            .title("ActivityWatch Update")
            .body(format!(
                "Downloading update v{}… You will be asked to restart when it is ready.",
                update.version
            ))
            .show()
        {
            Ok(_) => info!("Update notification sent."),
            Err(e) => warn!("Failed to send update notification: {}", e),
        }
        tauri::async_runtime::spawn(install(handle, update, busy, channel));
        return;
    }

    info!(
        "Update available: {}. Prompting user via dialog...",
        update.version
    );
    let body = crate::update_prompt_body(&update.version, update.body.as_deref());
    let app = handle.clone();
    handle
        .dialog()
        .message(body)
        .title("Update Available")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Download".to_string(),
            "Not Now".to_string(),
        ))
        .show(move |approved| {
            if approved {
                info!(
                    "User approved download of update v{}. Starting download...",
                    update.version
                );
                tauri::async_runtime::spawn(install(app, update, busy, channel));
            } else {
                info!("User declined download of update v{}.", update.version);
                end_offer(app, busy, channel);
            }
        });
}

async fn install(
    handle: AppHandle,
    update: tauri_plugin_updater::Update,
    busy: Busy,
    channel: UpdateChannel,
) {
    // The offer was made on `channel`; if the tray changed it since, this update
    // is from the wrong feed and must not be installed.
    if !offer_is_current(channel) {
        info!(
            "Discarding the offer of update v{}: the channel changed",
            update.version
        );
        end_offer(handle, busy, channel);
        return;
    }
    if crate::download_and_install_update(handle.clone(), update).await {
        busy.keep();
    } else {
        end_offer(handle, busy, channel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_channel::STABLE_ENDPOINT;

    #[test]
    fn about_names_the_channel_the_build_really_uses() {
        let standard = [Url::parse(STABLE_ENDPOINT).unwrap()];
        let research = [Url::parse("https://example.com/latest-research.json").unwrap()];
        let line = updates_line;

        assert_eq!(
            line(&standard, true, UpdateChannel::Stable),
            "Update channel: stable"
        );
        assert_eq!(
            line(&standard, true, UpdateChannel::Beta),
            "Update channel: beta"
        );
        assert_eq!(
            line(&standard, false, UpdateChannel::Beta),
            "Update channel: beta (checks are off)"
        );
        // A research build ignores `channel = "beta"`, so About must not say beta.
        assert_eq!(
            line(&research, true, UpdateChannel::Beta),
            "Update channel: specific to this build"
        );
        assert_eq!(
            line(&[], true, UpdateChannel::Beta),
            "Updates: not available in this build"
        );
    }

    #[test]
    fn an_offer_from_a_changed_channel_is_not_installed() {
        // Beta offer open, beta turned off, "Download" clicked: `install` asks
        // this before downloading. (`install` itself needs a running app.)
        *CHOSEN.lock().unwrap() = Some(UpdateChannel::Beta);
        assert!(offer_is_current(UpdateChannel::Beta));
        *CHOSEN.lock().unwrap() = Some(UpdateChannel::Stable);
        assert!(!offer_is_current(UpdateChannel::Beta));
        assert!(offer_is_current(UpdateChannel::Stable));
        *CHOSEN.lock().unwrap() = None;
    }

    #[test]
    fn only_one_update_at_a_time() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let first = Busy::begin(&FLAG).expect("free at first");
        // Twice: a refused attempt must not free the flag for the next one.
        assert!(Busy::begin(&FLAG).is_none());
        assert!(Busy::begin(&FLAG).is_none());
        drop(first);
        // An installed update waits for the restart; nothing may replace it.
        Busy::begin(&FLAG).expect("free again").keep();
        assert!(Busy::begin(&FLAG).is_none());
        assert!(Busy::begin(&FLAG).is_none());
    }
}
