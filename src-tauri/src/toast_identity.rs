//! Windows toast identity for builds that have no installer shortcut.
//!
//! Windows drops a toast silently unless its sender has an AppUserModelID. The
//! installer's Start Menu shortcut carries `net.activitywatch.tauri`; the
//! portable zip creates no shortcut, so nothing registers it
//! (ActivityWatch/activitywatch#1649). A registry entry under
//! `HKCU\Software\Classes\AppUserModelId\<id>` gives the toast a name without one.

/// Matches `identifier` in tauri.conf.json and the installer shortcut's AppUserModelID.
#[cfg_attr(not(windows), allow(dead_code))]
const APP_USER_MODEL_ID: &str = "net.activitywatch.tauri";
#[cfg_attr(not(windows), allow(dead_code))]
const DISPLAY_NAME: &str = "ActivityWatch";

#[cfg_attr(not(windows), allow(dead_code))]
fn registry_path() -> String {
    format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}")
}

/// Registers the toast identity unless a `DisplayName` is already set, so a
/// value from the installer or from the user is never overwritten.
#[cfg(windows)]
pub fn ensure_registered() {
    use log::{info, warn};
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let path = registry_path();
    if let Ok(key) = hkcu.open_subkey(&path) {
        if key.get_value::<String, _>("DisplayName").is_ok() {
            return;
        }
    }
    match hkcu.create_subkey(&path) {
        Ok((key, _)) => match key.set_value("DisplayName", &DISPLAY_NAME) {
            Ok(()) => info!("Registered toast identity {APP_USER_MODEL_ID}"),
            Err(e) => warn!("Failed to set the toast display name: {e}"),
        },
        Err(e) => warn!("Failed to register the toast identity: {e}"),
    }
}

#[cfg(not(windows))]
pub fn ensure_registered() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// The installer shortcut's AppUserModelID is the `identifier` in
    /// tauri.conf.json, so the portable registration must use the same value.
    #[test]
    fn identity_matches_tauri_conf_identifier() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["identifier"].as_str(), Some(APP_USER_MODEL_ID));
    }

    #[test]
    fn registry_path_is_under_the_identity() {
        // Literal key, confirmed by hand on a portable install; deliberately not
        // rebuilt from the constants.
        assert_eq!(
            registry_path(),
            r"Software\Classes\AppUserModelId\net.activitywatch.tauri"
        );
    }
}
