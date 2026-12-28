//! User-facing control over "start at login".
//!
//! OS-level registration is performed by `tauri-plugin-autostart`; the desired
//! state is persisted as `[autostart] enabled` in the user config. Those two
//! must never disagree, so every mutation here goes through [`set_enabled`],
//! which applies the OS change, verifies it took effect, persists it, and rolls
//! the OS change back if persisting fails.

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use log::{error, info, warn};
use tauri::menu::CheckMenuItem;
use tauri::{AppHandle, Wry};
use tauri_plugin_autostart::ManagerExt;

use crate::profile;
use crate::{get_config, get_config_path, write_formatted_config, UserConfig};

/// Menu id of the tray "Start at login" item.
pub const MENU_ID: &str = "autostart";

/// The tray check item, kept so the checkmark can be restored when a toggle
/// fails and re-synced when the state changes from elsewhere (e.g. the
/// `set_autostart_enabled` command). Rebuilt whenever the tray menu is rebuilt.
static MENU_ITEM: Mutex<Option<CheckMenuItem<Wry>>> = Mutex::new(None);

/// Serializes read-modify-write cycles on the config file (here and in
/// `crate::config_edit::persist_module_autostart`) so two concurrent
/// toggles cannot interleave and lose one of the writes.
pub(crate) static PERSIST_LOCK: Mutex<()> = Mutex::new(());

/// Last autostart state read from or written to the OS. Querying the OS can be slow (the macOS
/// AppleScript launcher runs `osascript` against System Events), and the tray menu is rebuilt
/// several times during startup, so menu rebuilds read this instead.
static REGISTERED: Mutex<Option<bool>> = Mutex::new(None);

fn set_cached(registered: bool) {
    *REGISTERED.lock().unwrap_or_else(|e| e.into_inner()) = Some(registered);
}

/// Forget the cached state so the next read goes back to the OS.
fn clear_cached() {
    *REGISTERED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Whether the app is currently registered to start at login, according to the OS.
pub fn is_registered(app: &AppHandle) -> Result<bool, String> {
    let registered = app
        .autolaunch()
        .is_enabled()
        .map_err(|e| format!("Failed to read autostart state: {e}"))?;
    // The plugin only checks that the Linux entry exists. A startup manager
    // disables it in place (`Hidden=true`), and nothing starts at login then.
    let registered = registered && !entry_disabled_in_place(app);
    set_cached(registered);
    Ok(registered)
}

/// Like [`is_registered`], but answers from the cache when the OS has already been queried.
fn is_registered_cached(app: &AppHandle) -> Result<bool, String> {
    let cached = *REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
    match cached {
        Some(registered) => Ok(registered),
        None => is_registered(app),
    }
}

/// Registers or unregisters the app for autostart and persists the choice.
///
/// Returns the state as read back from the OS. Errors leave config and OS
/// agreeing on the *previous* value rather than a half-applied one.
pub fn set_enabled(app: &AppHandle, enabled: bool) -> Result<bool, String> {
    let manager = app.autolaunch();
    let previous = is_registered(app)?;

    let apply = |value: bool| -> Result<(), String> {
        let result = if value {
            manager.enable()
        } else {
            manager.disable()
        };
        result.map_err(|e| {
            format!(
                "Failed to {} autostart: {e}",
                if value { "enable" } else { "disable" }
            )
        })
    };

    // A failed call may still have changed something; re-read the OS next time.
    apply(enabled).inspect_err(|_| clear_cached())?;

    // Don't trust the call's Ok(()) — read the OS back so a silent no-op can't
    // be persisted as success.
    let actual = is_registered(app)?;
    if actual != enabled {
        return Err(format!(
            "Autostart is still {} after requesting {}",
            actual, enabled
        ));
    }

    if let Err(e) = persist_enabled(enabled) {
        // Config and OS would now disagree; undo the OS change so they don't.
        match apply(previous) {
            Ok(()) => set_cached(previous),
            Err(rollback_err) => {
                // The OS state is now unknown; make the next read go back to the OS.
                clear_cached();
                error!("Failed to roll back autostart after a failed config write: {rollback_err}");
            }
        }
        return Err(e);
    }

    finish_first_run(&get_config_path());
    info!("Autostart set to {} (config and OS in sync)", enabled);
    if enabled {
        crate::classic_autostart::take_over(app);
    }
    Ok(actual)
}

/// Marks the first-run login registration as still due.
///
/// The config file exists from the first start on, even if that start fails or
/// is cut off (port in use, app closed during a long import). Without the
/// marker the next start would not count as the first one and would never
/// register the app. [`finish_first_run`] removes it.
///
/// `--testing` creates the config file of the default profile too, so the first
/// start of the default profile is still to come and gets its marker as well.
pub fn begin_first_run() {
    if *crate::is_first_run() {
        begin_first_run_at(&profile::current_profile(), &get_config_path());
    }
}

fn begin_first_run_at(profile: &str, config_path: &Path) {
    let mut markers = vec![first_run_marker_of(profile, config_path)];
    if profile::is_testing(profile) {
        markers.push(first_run_marker_of(profile::DEFAULT_PROFILE, config_path));
    }
    for marker in markers {
        if let Err(e) = fs::write(&marker, "") {
            warn!("Failed to write {}: {e}", marker.display());
        }
    }
}

fn first_run_marker(config_path: &Path) -> std::path::PathBuf {
    first_run_marker_of(&profile::current_profile(), config_path)
}

/// `testing` shares the config file with the default profile but has its own
/// login entry, so it needs its own marker. Other profiles have their own file.
fn first_run_marker_of(profile: &str, config_path: &Path) -> std::path::PathBuf {
    config_path.with_extension(if profile::is_testing(profile) {
        "autostart-pending-testing"
    } else {
        "autostart-pending"
    })
}

/// Written into the pending marker after a verified OS mismatch so the next
/// launch retries once and then gives up.
const FIRST_RUN_MISMATCH_RETRY: &str = "mismatch";

fn first_run_pending(first_run: bool, config_path: &Path) -> bool {
    first_run || first_run_marker(config_path).exists()
}

fn first_run_mismatch_retried(config_path: &Path) -> bool {
    fs::read_to_string(first_run_marker(config_path))
        .map(|s| s.trim() == FIRST_RUN_MISMATCH_RETRY)
        .unwrap_or(false)
}

/// Whether to clear the first-run marker after an OS registration attempt.
///
/// `os_ok` is the plugin call returning `Ok`. `read_back_matches` is
/// `Some(true)` when the OS confirms the requested state, `Some(false)` when
/// it still disagrees (a silent no-op), and `None` when the OS could not be
/// read (the macOS AppleScript path). An unreadable OS is treated as done so
/// the marker cannot re-register a login item the user then removes. A
/// verified mismatch is retried once.
fn should_finish_first_run(
    os_ok: bool,
    read_back_matches: Option<bool>,
    mismatch_already_retried: bool,
) -> bool {
    if !os_ok {
        return false;
    }
    match read_back_matches {
        Some(true) | None => true,
        Some(false) => mismatch_already_retried,
    }
}

/// Whether the OS confirmed this app starts at login after first-run registration.
/// Unlike finishing the first run, removing another app's working entry requires
/// a successful read-back: leave the classic entry alone if the state is unknown.
fn owns_login_entry(config_enabled: bool, read_back: &Result<bool, String>) -> bool {
    config_enabled && matches!(read_back, Ok(true))
}

fn finish_first_run(config_path: &Path) {
    let marker = first_run_marker(config_path);
    match fs::remove_file(&marker) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            warn!("Failed to remove {}: {e}", marker.display())
        }
        _ => {}
    }
}

/// Reconciles the autostart state at application startup.
///
/// The OS is treated as authoritative once a config file exists.  If the OS
/// entry disagrees with the stored config value, the config is updated to match
/// what the OS says — not the other way around.  This means that disabling
/// autostart outside the app (Task Manager's `StartupApproved`, macOS Login
/// Items, a desktop startup manager) is respected on the next launch rather
/// than silently re-enabled.
///
/// On a fresh install, before any config file has been written, the default
/// config value (`enabled = true`) is applied to the OS to set up the initial
/// login entry.  After that first run the OS state takes precedence.  A first
/// run that did not get as far as registering is repeated on the next launch
/// (see [`begin_first_run`]).
///
/// A start from a folder every user may write to (`/tmp`) creates or changes no
/// login entry. The first-run marker stays, so a later start from elsewhere does.
pub fn sync_from_config(app: &AppHandle) {
    let shared_parent = shared_writable_parent();
    // migrate_legacy_* return Some(was_enabled) when they removed an owned legacy
    // entry: Some(true) = entry was active, Some(false) = entry was disabled in place.
    // Create the replacement only when the legacy entry was actually active so we do
    // not silently re-enable autostart that the user had turned off.
    let mut register = |enabled| {
        let manager = app.autolaunch();
        if enabled {
            if let Some(dir) = &shared_parent {
                return Err(format!("every user can write to {}", dir.display()));
            }
            manager.enable().map_err(|e| e.to_string())?;
        } else if manager.is_enabled().map_err(|e| e.to_string())? {
            manager.disable().map_err(|e| e.to_string())?;
        }
        if manager.is_enabled().map_err(|e| e.to_string())? != enabled {
            return Err(format!(
                "Replacement autostart entry did not reach enabled={enabled}"
            ));
        }
        set_cached(enabled);
        Ok(())
    };
    let migration =
        match migrate_legacy_named_profile_entry(&profile::current_profile(), &mut register) {
            Ok(migration) => migration,
            Err(e) => {
                clear_cached();
                warn!(
                    "Failed to migrate legacy autostart entry; keeping the original for retry: {e}"
                );
                return;
            }
        };

    // Named profiles must not migrate the default profile's LaunchAgent.
    #[cfg(target_os = "macos")]
    let migration = if migration.is_none() && profile::is_default(&profile::current_profile()) {
        match migrate_legacy_default_macos_launch_agent(&mut register) {
            Ok(migration) => migration,
            Err(e) => {
                clear_cached();
                warn!("Failed to migrate legacy LaunchAgent; keeping the original for retry: {e}");
                return;
            }
        }
    } else {
        migration
    };

    let config_enabled = get_config().autostart.enabled;
    let current = match is_registered(app) {
        Ok(current) => current,
        Err(e) => {
            warn!("Skipping autostart sync: {e}");
            return;
        }
    };

    if current {
        // The entry records the executable that registered it.  A moved install
        // (a new AppImage path) leaves it pointing at a binary that no longer
        // exists, so login would start nothing.  Rewrite it to point at this
        // build; the enabled state is untouched because we only refresh an
        // entry that is already registered.
        refresh_registered_path(app);
    }

    if current == config_enabled {
        info!("Registered for autostart: {current} (in sync)");
        finish_first_run(&get_config_path());
        return;
    }

    // OS and config disagree.  How to reconcile depends on whether this is the
    // first run (no config file on disk yet) or a subsequent launch:
    //
    // • First run — config file does not exist: apply the default config to the
    //   OS to complete initial setup.
    // • Subsequent launch — config file exists: the user may have changed
    //   autostart outside the app.  Treat OS as the source of truth and persist
    //   its state into config so the next launch sees them in sync.
    //
    // Use crate::is_first_run() rather than get_config_path().exists(): by the
    // time we reach this point get_config() has already been called, which
    // writes the config file on a fresh install.  Checking the path here would
    // always return false on a new machine (file was just created), preventing
    // the initial autostart registration from ever running.
    let is_first_run = first_run_pending(*crate::is_first_run(), &get_config_path());

    if apply_first_run_defaults(is_first_run, migration, entry_disabled_in_place(app)) {
        if let (true, Some(dir)) = (config_enabled, &shared_parent) {
            warn!(
                "Not starting at login: every user can write to {}. Move ActivityWatch \
                 elsewhere, or turn on \"Start at login\" in the tray menu",
                dir.display()
            );
            return;
        }
        let manager = app.autolaunch();
        let result = if config_enabled {
            manager.enable()
        } else {
            manager.disable()
        };
        if let Err(e) = result {
            // The call itself failed: keep the marker so the next start retries.
            warn!("Failed to set autostart to {config_enabled} on first run: {e}");
            clear_cached();
            return;
        }
        // Don't trust Ok(()): the plugin can silently do nothing. A verified
        // mismatch is retried once. An unreadable OS (macOS AppleScript) is
        // treated as done so the marker cannot re-register a login item the
        // user then removes.
        let read_back = is_registered(app);
        if owns_login_entry(config_enabled, &read_back) {
            crate::classic_autostart::take_over(app);
        }
        let read_back_matches = match read_back {
            Ok(actual) if actual == config_enabled => {
                info!("Registered for autostart: {config_enabled}");
                Some(true)
            }
            Ok(actual) => {
                warn!("Autostart is still {actual} after requesting {config_enabled}");
                Some(false)
            }
            Err(e) => {
                warn!("{e}");
                clear_cached();
                None
            }
        };
        let path = get_config_path();
        if should_finish_first_run(true, read_back_matches, first_run_mismatch_retried(&path)) {
            finish_first_run(&path);
        } else if let Err(e) = fs::write(first_run_marker(&path), FIRST_RUN_MISMATCH_RETRY) {
            warn!("Failed to record first-run mismatch retry: {e}");
            finish_first_run(&path);
        }
    } else {
        finish_first_run(&get_config_path());
        if profile::is_testing(&profile::current_profile()) {
            info!("OS autostart is {current} for the testing profile; leaving the shared config");
            return;
        }
        // OS wins: persist its state so config stays honest.
        info!(
            "OS autostart is {current} but config says {config_enabled}; \
             updating config to match OS (may have been changed outside the app)",
        );
        if let Err(e) = persist_enabled(current) {
            warn!("Failed to persist OS autostart state to config: {e}");
        }
    }
}

/// Repair an already-registered login entry without creating one.
///
/// A slow bind must not skip path refresh for a moved AppImage, but first-run
/// registration and legacy migration still wait for a start that listened.
/// Those retry on the next launch (pending marker / leftover legacy file).
pub fn refresh_if_registered(app: &AppHandle) {
    match is_registered(app) {
        Ok(true) => {
            refresh_registered_path(app);
        }
        Ok(false) => {}
        Err(e) => warn!("Skipping autostart path refresh: {e}"),
    }
}

/// Rewrite the OS autostart entry when it points at a different executable.
///
/// The registered command names the binary that created the entry.  Linux
/// AppImage users download a new image to a new path, so the entry keeps
/// running the old (now deleted) image and login starts nothing.  When the
/// registered command does not match the executable this build would register
/// now, the entry is rewritten in place.
///
/// Only an already-registered entry is refreshed, so the enabled bit is kept.
/// An entry the user disabled in place (XDG `Hidden=true`) is left alone.
///
/// The entry also stays as it is when this build runs from a folder every user
/// may write to.
///
/// Returns `true` when the entry was rewritten.
pub fn refresh_registered_path(app: &AppHandle) -> bool {
    let Some(expected) = crate::autostart_entry::expected_registered_path() else {
        return false;
    };
    let Some(executable) =
        crate::autostart_entry::registered_executable(&autostart_entry_name(app))
    else {
        // Unknown (unsupported platform, hidden entry, unreadable file): there
        // is nothing to compare against, so leave the entry alone.
        return false;
    };
    if crate::autostart_entry::executable_matches_path(&executable, &expected) {
        return false;
    }
    if let Some(dir) = crate::autostart_entry::shared_writable_parent(&expected) {
        warn!(
            "Autostart entry still runs '{executable}': every user can write to {}",
            dir.display()
        );
        return false;
    }
    info!(
        "Autostart entry runs '{executable}' but this build is '{}'; re-registering",
        expected.display()
    );
    match crate::autostart_entry::refresh_executable(&autostart_entry_name(app), &expected) {
        Ok(()) => {
            set_cached(true);
            info!("Autostart entry now runs '{}'", expected.display());
            true
        }
        Err(e) => {
            warn!("Failed to refresh the autostart entry: {e}");
            false
        }
    }
}

/// The folder that makes this build's path unfit for an automatic login entry.
fn shared_writable_parent() -> Option<std::path::PathBuf> {
    crate::autostart_entry::expected_registered_path()
        .and_then(|path| crate::autostart_entry::shared_writable_parent(&path))
}

/// Name of the OS autostart entry, matching the one the plugin registered.
fn autostart_entry_name(app: &AppHandle) -> String {
    profile::autostart_app_name(&profile::current_profile())
        .unwrap_or_else(|| app.package_info().name.clone())
}

/// Migrate the default profile's pre-b7d5832 LaunchAgent to Login Items.
/// Keep the LaunchAgent until its replacement is registered and verified.
#[cfg(target_os = "macos")]
fn migrate_legacy_default_macos_launch_agent(
    register: &mut impl FnMut(bool) -> Result<(), String>,
) -> Result<Option<bool>, String> {
    let Some(path) = legacy_macos_launch_agent_path() else {
        return Ok(None);
    };
    let contents = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
    };
    if contents.contains("--profile") {
        return Ok(None);
    }
    finish_legacy_migration(true, register, || {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove {}: {e}", path.display()))
    })
    .map(Some)
}

/// Migrate an owned shared-name login entry to this profile's identity.
/// `Some(false)` preserves a disabled legacy entry's intent; `None` means
/// no owned legacy entry. Failures retain the original and must stop sync.
fn migrate_legacy_named_profile_entry(
    profile: &str,
    register: &mut impl FnMut(bool) -> Result<(), String>,
) -> Result<Option<bool>, String> {
    if profile::is_default(profile) {
        return Ok(None);
    }

    #[cfg(target_os = "linux")]
    if let Some(path) = legacy_linux_desktop_path() {
        if let Some(was_enabled) = migrate_legacy_file_if_owned(&path, profile, register)? {
            return Ok(Some(was_enabled));
        }
    }

    #[cfg(target_os = "macos")]
    if let Some(path) = legacy_macos_launch_agent_path() {
        if migrate_legacy_file_if_owned(&path, profile, register)?.is_some() {
            // A macOS LaunchAgent plist has no in-place "disabled" state;
            // its presence means the entry was active.
            return Ok(Some(true));
        }
    }

    #[cfg(windows)]
    {
        return migrate_legacy_windows_run_value(
            profile,
            profile::LEGACY_AUTOSTART_APP_NAME,
            register,
        );
    }

    #[cfg(not(windows))]
    Ok(None)
}

#[cfg(target_os = "linux")]
fn legacy_linux_desktop_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| {
        home.join(".config/autostart")
            .join(format!("{}.desktop", profile::LEGACY_AUTOSTART_APP_NAME))
    })
}

#[cfg(target_os = "macos")]
fn legacy_macos_launch_agent_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| {
        home.join("Library/LaunchAgents")
            .join(format!("{}.plist", profile::LEGACY_AUTOSTART_APP_NAME))
    })
}

/// An entry the user disabled in place (e.g. GNOME Startup Applications) is
/// intent too: a reset config must not re-enable it.
fn apply_first_run_defaults(
    first_run: bool,
    migration: Option<bool>,
    entry_disabled_in_place: bool,
) -> bool {
    first_run && migration.is_none() && !entry_disabled_in_place
}

/// Match and verify the replacement state before removing the old entry.
/// A failed registration leaves the original available on the next launch.
fn finish_legacy_migration(
    was_enabled: bool,
    register: &mut impl FnMut(bool) -> Result<(), String>,
    remove: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    register(was_enabled)?;
    remove()?;
    Ok(was_enabled)
}

fn migrate_legacy_file_if_owned(
    path: &Path,
    profile: &str,
    register: &mut impl FnMut(bool) -> Result<(), String>,
) -> Result<Option<bool>, String> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
    };
    if !profile::command_targets_profile(&contents, profile) {
        return Ok(None);
    }
    let was_enabled = !is_entry_hidden(&contents);
    finish_legacy_migration(was_enabled, register, || {
        fs::remove_file(path).map_err(|e| format!("Failed to remove {}: {e}", path.display()))
    })
    .map(Some)
}

/// Whether this profile's autostart entry exists but a startup manager has
/// disabled it in place. Always `false` off Linux.
fn entry_disabled_in_place(app: &AppHandle) -> bool {
    #[cfg(target_os = "linux")]
    {
        dirs::home_dir()
            .is_some_and(|home| linux_entry_hidden_in(&home, &autostart_entry_name(app)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        false
    }
}

/// Whether the XDG autostart entry of `app_name` below `home` exists and is
/// disabled in place. An unreadable entry counts as not hidden.
#[cfg(target_os = "linux")]
fn linux_entry_hidden_in(home: &Path, app_name: &str) -> bool {
    let path = home
        .join(".config/autostart")
        .join(format!("{app_name}.desktop"));
    fs::read_to_string(path).is_ok_and(|contents| is_entry_hidden(&contents))
}

/// Returns `true` when the file contents indicate the entry has been disabled
/// in place via an XDG desktop `Hidden=true` line.  macOS plists and Windows
/// registry values do not use this convention, so this always returns `false`
/// for those formats.
pub(crate) fn is_entry_hidden(contents: &str) -> bool {
    contents
        .lines()
        .filter_map(|line| line.trim().split_once('='))
        .any(|(key, value)| {
            let (key, value) = (key.trim(), value.trim());
            (key.eq_ignore_ascii_case("hidden") && value.eq_ignore_ascii_case("true"))
                // GNOME "Startup Applications" disables an entry this way instead.
                || (key == "X-GNOME-Autostart-enabled" && value.eq_ignore_ascii_case("false"))
        })
}

#[cfg(windows)]
fn migrate_legacy_windows_run_value(
    profile: &str,
    name: &str,
    register: &mut impl FnMut(bool) -> Result<(), String>,
) -> Result<Option<bool>, String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
    use winreg::RegKey;

    const RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_SET_VALUE) {
        Ok(key) => key,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to open legacy Windows Run key: {e}")),
    };
    let value = match key.get_value::<String, _>(name) {
        Ok(value) => value,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Failed to read legacy Windows Run value: {e}")),
    };
    if !profile::command_targets_profile(&value, profile) {
        return Ok(None);
    }
    // Use the same Run + StartupApproved semantics as the autostart plugin.
    // Checking Run presence alone re-enables entries disabled in Task Manager.
    let was_enabled = auto_launch::AutoLaunch::new(name, "", &[] as &[&str])
        .is_enabled()
        .map_err(|e| format!("Failed to read legacy Windows autostart state: {e}"))?;
    finish_legacy_migration(was_enabled, register, || {
        key.delete_value(name)
            .map_err(|e| format!("Failed to remove legacy Windows Run value: {e}"))
    })
    .map(Some)
}

/// Builds the tray "Start at login" item, checked to match the current OS state.
pub fn build_menu_item(app: &AppHandle) -> CheckMenuItem<Wry> {
    let checked = is_registered_cached(app).unwrap_or_else(|e| {
        warn!("{e}; falling back to the configured value for the tray checkmark");
        get_config().autostart.enabled
    });
    let item = CheckMenuItem::with_id(app, MENU_ID, "Start at login", true, checked, None::<&str>)
        .expect("Failed to create autostart menu item");
    *MENU_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(item.clone());
    item
}

/// Points the tray checkmark at `checked`, if the tray menu has been built.
pub fn sync_menu_item(checked: bool) {
    if let Some(item) = MENU_ITEM.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if let Err(e) = item.set_checked(checked) {
            warn!("Failed to update the autostart tray checkmark: {e}");
        }
    }
}

/// Undoes the checkmark flip that a click performs before the event is handled.
fn revert_menu_item() {
    let guard = MENU_ITEM.lock().unwrap_or_else(|e| e.into_inner());
    let Some(item) = guard.as_ref() else { return };
    match item.is_checked() {
        Ok(checked) => {
            if let Err(e) = item.set_checked(!checked) {
                warn!("Failed to restore the autostart tray checkmark: {e}");
            }
        }
        Err(e) => warn!("Failed to read the autostart tray checkmark: {e}"),
    }
}

/// Handles a click on the tray "Start at login" item.
///
/// The new value is derived from the OS state rather than from the check item,
/// since the item has already flipped itself by the time this runs.
pub fn handle_menu_click(app: &AppHandle) {
    let desired = match is_registered(app) {
        Ok(current) => !current,
        Err(e) => {
            error!("{e}");
            revert_menu_item();
            report_failure(app, &e);
            return;
        }
    };

    match set_enabled(app, desired) {
        Ok(actual) => sync_menu_item(actual),
        Err(e) => {
            error!("{e}");
            // The click already flipped the checkmark; put it back.
            sync_menu_item(!desired);
            report_failure(app, &e);
        }
    }
}

fn report_failure(app: &AppHandle, message: &str) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

    app.dialog()
        .message(crate::dialog_text(format!(
            "Could not change the start-at-login setting.\n\n{message}"
        )))
        .kind(MessageDialogKind::Error)
        .title("Autostart")
        .show(|_| {});
}

/// Writes `enabled` to the `[autostart]` section of the config file.
///
/// The file is re-read from disk rather than reusing the config loaded at
/// startup, so a toggle doesn't revert edits made in the meantime.
///
/// `testing` shares the file with the default profile, so its choice is kept in
/// its login entry only. Written here it would read as the default profile's.
fn persist_enabled(enabled: bool) -> Result<(), String> {
    if profile::is_testing(&profile::current_profile()) {
        return Ok(());
    }
    let _guard = PERSIST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    persist_enabled_at(&get_config_path(), enabled)
}

fn persist_enabled_at(path: &Path, enabled: bool) -> Result<(), String> {
    if let Some(updated) = read_and_patch(path, enabled) {
        return crate::config_edit::write_atomic(path, updated)
            .map_err(|e| format!("Failed to write config file {}: {e}", path.display()));
    }

    // Surgical patch unavailable (an `enabled` key the line patcher can't
    // reach, or the patched result didn't parse). Re-read the on-disk config for a full
    // rewrite. If the file exists but is malformed we return an error rather
    // than silently overwriting it with the startup-cached values — that would
    // discard edits the user made to unrelated fields after startup.
    let mut config = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // New install: no file yet, safe to seed from startup defaults.
            get_config().clone()
        }
        Err(e) => {
            return Err(format!(
                "Failed to read config file {}: {e}",
                path.display()
            ));
        }
        Ok(s) => {
            let config = toml::from_str::<UserConfig>(&s).map_err(|e| {
                format!(
                    "Config file {} is malformed and cannot be updated safely: {e}",
                    path.display()
                )
            })?;
            // Prefer a document edit: re-serializing UserConfig would drop comments and
            // any key the app doesn't model.
            if let Some(updated) = edit_autostart_enabled(&s, enabled) {
                return crate::config_edit::write_atomic(path, updated)
                    .map_err(|e| format!("Failed to write config file {}: {e}", path.display()));
            }
            config
        }
    };
    config.autostart.enabled = enabled;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create config dir {}: {e}", parent.display()))?;
    }
    write_formatted_config(&config, path)
        .map_err(|e| format!("Failed to write config file {}: {e}", path.display()))
}

/// Sets `autostart.enabled` through `toml_edit`, keeping every other key and comment.
/// Returns `None` unless the result parses as a config with the requested value.
fn edit_autostart_enabled(source: &str, enabled: bool) -> Option<String> {
    let mut doc = source.parse::<toml_edit::DocumentMut>().ok()?;
    if !doc
        .get("autostart")
        .is_none_or(toml_edit::Item::is_table_like)
    {
        return None;
    }
    let item = &mut doc["autostart"]["enabled"];
    let mut value = toml_edit::Value::from(enabled);
    if let Some(old) = item.as_value() {
        *value.decor_mut() = old.decor().clone();
    }
    *item = toml_edit::Item::Value(value);
    let updated = doc.to_string();
    let parsed = toml::from_str::<UserConfig>(&updated).ok()?;
    (parsed.autostart.enabled == enabled).then_some(updated)
}

/// Reads the config file and returns it with `[autostart] enabled` set to
/// `enabled`, or `None` if the file can't be read or patched safely.
fn read_and_patch(path: &Path, enabled: bool) -> Option<String> {
    let source = std::fs::read_to_string(path).ok()?;
    // The line patcher can match text inside a multi-line string, so accept an
    // edit only if `autostart.enabled` is the one value it changed.
    let mut expected: toml::Value = toml::from_str(&source).ok()?;
    expected
        .as_table_mut()?
        .entry("autostart")
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()?
        .insert("enabled".into(), toml::Value::Boolean(enabled));
    let only_flag_changed = |patched: &String| {
        toml::from_str::<toml::Value>(patched).is_ok_and(|v| same_toml(&v, &expected))
    };
    let patched = patch_autostart_enabled(&source, enabled)
        .filter(only_flag_changed)
        .or_else(|| insert_missing_autostart_enabled(&source, enabled).filter(only_flag_changed))?;
    // Only accept the surgical edit if the result still parses and actually
    // holds the requested value; otherwise let the caller rewrite the file.
    match toml::from_str::<UserConfig>(&patched) {
        Ok(config) if config.autostart.enabled == enabled => Some(patched),
        Ok(_) => None,
        Err(e) => {
            warn!("Patched config did not parse ({e}); rewriting it instead");
            None
        }
    }
}

/// Rewrites the `enabled` key of the `[autostart]` table, preserving every
/// other byte of the document — comments and hand-formatting included.
///
/// Handles both section-style (`[autostart]\nenabled = …`) and dotted-key style
/// (`autostart.enabled = …`) so valid TOML written either way is patched in
/// place rather than falling through to the full-rewrite path.
///
/// Returns `None` when there is no such key to replace.
fn patch_autostart_enabled(source: &str, enabled: bool) -> Option<String> {
    let mut out = String::with_capacity(source.len() + 8);
    let mut in_autostart = false;
    let mut replaced = false;

    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();

        if trimmed.starts_with('[') {
            let header = match trimmed.find(']') {
                Some(end) => trimmed[..=end].trim(),
                None => trimmed.trim_end(),
            };
            in_autostart = header == "[autostart]";
        } else if !replaced {
            // Section-style: inside [autostart], match `enabled = …`
            let matched_key = if in_autostart {
                trimmed
                    .split_once('=')
                    .filter(|(k, _)| k.trim_end() == "enabled")
                    .map(|_| "enabled")
            } else {
                // Dotted-key style: `autostart.enabled = …` at file scope.
                // `toml` accepts this as an equivalent form; the patcher must
                // recognise it so comments and other fields survive the toggle.
                is_dotted_autostart_enabled(trimmed).then_some("autostart.enabled")
            };

            if let Some(key) = matched_key {
                let indent = &line[..line.len() - trimmed.len()];
                let newline = if line.ends_with("\r\n") {
                    "\r\n"
                } else if line.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                // Keep anything after the old boolean (e.g. a trailing `# comment`).
                let value = trimmed
                    .split_once('=')
                    .map_or("", |(_, v)| v)
                    .trim_end_matches(['\r', '\n']);
                let rest = value.trim_start();
                let suffix = ["true", "false"]
                    .iter()
                    .find_map(|b| rest.strip_prefix(b))
                    .unwrap_or("");
                out.push_str(indent);
                out.push_str(&format!("{key} = {enabled}{suffix}{newline}"));
                replaced = true;
                continue;
            }
        }

        out.push_str(line);
    }

    replaced.then_some(out)
}

/// TOML equality where `nan` equals `nan`, so a float setting like
/// `threshold = nan` doesn't make every edit look like it changed the file.
fn same_toml(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value::{Array, Float, Table};
    match (a, b) {
        (Float(x), Float(y)) => x == y || (x.is_nan() && y.is_nan()),
        (Array(x), Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_toml(x, y)),
        (Table(x), Table(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_toml(v, w)))
        }
        _ => a == b,
    }
}

/// Adds `enabled` to `[autostart]` (creating the table if needed) when the file
/// has no such key, which is valid since it defaults to `true`. Everything else
/// is kept byte for byte. Returns `None` if the key exists (e.g. under a header
/// the line patcher doesn't recognise) or the file isn't valid TOML.
fn insert_missing_autostart_enabled(source: &str, enabled: bool) -> Option<String> {
    let mut doc: toml_edit::DocumentMut = source.parse().ok()?;
    let autostart = doc
        .entry("autostart")
        .or_insert(toml_edit::table())
        .as_table_like_mut()?;
    if autostart.contains_key("enabled") {
        return None;
    }
    autostart.insert("enabled", toml_edit::value(enabled));
    Some(doc.to_string())
}

/// Returns `true` when `trimmed` is a dotted-key assignment for
/// `autostart.enabled`, i.e., matches `autostart[ws].[ws]enabled[ws]=…`.
fn is_dotted_autostart_enabled(trimmed: &str) -> bool {
    (|| -> Option<()> {
        let rest = trimmed.strip_prefix("autostart")?;
        let rest = rest.trim_start().strip_prefix('.')?;
        let rest = rest.trim_start().strip_prefix("enabled")?;
        rest.trim_start().strip_prefix('=')?;
        Some(())
    })()
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::{
        apply_first_run_defaults, begin_first_run_at, finish_first_run, first_run_marker,
        first_run_marker_of, first_run_mismatch_retried, first_run_pending, is_entry_hidden,
        migrate_legacy_file_if_owned, owns_login_entry, patch_autostart_enabled,
        persist_enabled_at, read_and_patch, should_finish_first_run, FIRST_RUN_MISMATCH_RETRY,
    };
    use std::fs;

    const CONFIG: &str = r#"port = 5600
discovery_paths = []

[autostart]
# should I start with the system?
enabled = true
minimized = true
modules = [
  "aw-watcher-afk",
]

[updates]
auto_download = true
"#;

    #[test]
    fn fallback_keeps_comments_and_unmodelled_keys() {
        // A spaced table header is valid TOML the line patcher doesn't recognise.
        let source = "# my notes\nport = 5600\ndiscovery_paths = []\nexperimental = true\n\n[ autostart ]\nenabled = true # start at login\nminimized = true # keep quiet\nmodules = []\n";
        let path = write_temp_entry("config-fallback-unknown", source);
        assert!(
            read_and_patch(&path, false).is_none(),
            "must exercise fallback"
        );
        persist_enabled_at(&path, false).expect("persist through fallback");
        let out = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let value: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(value["experimental"], toml::Value::Boolean(true), "{out}");
        assert_eq!(
            value["autostart"]["enabled"],
            toml::Value::Boolean(false),
            "{out}"
        );
        assert!(
            out.contains("# my notes")
                && out.contains("# keep quiet")
                && out.contains("# start at login"),
            "{out}"
        );
    }

    #[test]
    fn fallback_preserves_escaped_control_characters() {
        let source = r#"port = 5601
discovery_paths = ["/tmp/a\tb"]

["autostart"]
enabled = true
minimized = false
modules = ["aw-watcher-afk", { name = "aw-test", args = "--label='one\ntwo'" }]

[updates]
check = false
auto_download = false

[module_args]
"aw-test" = "--label='one\ntwo' --path='C:\\Data\\\"quoted\"'"
"aw-\ntest" = "\b\t\n\f\r\u0000\u001F\u007F café 🦀"
"#;
        let path = write_temp_entry("config-fallback", source);
        let mut expected: toml::Value = toml::from_str(source).expect("valid original TOML");
        assert!(
            read_and_patch(&path, false).is_none(),
            "must exercise fallback"
        );

        persist_enabled_at(&path, false).expect("persist through full rewrite");
        let rewritten = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let actual: toml::Value = toml::from_str(&rewritten).expect("rewritten config must parse");
        expected["autostart"]["enabled"] = toml::Value::Boolean(false);
        assert_eq!(actual, expected, "only autostart.enabled may change");
    }

    #[test]
    fn full_rewrite_keeps_a_defaulted_modules_list_out_of_the_file() {
        // A quoted header defeats both patchers, forcing the full rewrite. The
        // file has no `modules` key, so the rewrite must not materialise the
        // platform defaults: that would freeze them (e.g. keep the X11 watchers
        // after an X11→Wayland switch) and drop the user's comments.
        let source =
            "port = 5600\ndiscovery_paths = []\n\n[\"autostart\"]\nenabled = true\nminimized = false\n";
        let path = write_temp_entry("config-defaulted-modules", source);
        assert!(
            read_and_patch(&path, false).is_none(),
            "must exercise fallback"
        );

        persist_enabled_at(&path, false).expect("persist through full rewrite");
        let rewritten = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let actual: toml::Value = toml::from_str(&rewritten).expect("rewritten config must parse");
        assert_eq!(
            actual["autostart"]["enabled"],
            toml::Value::Boolean(false),
            "the toggle must land: {rewritten}"
        );
        assert!(
            !rewritten.contains("modules"),
            "a defaulted list must stay implicit: {rewritten}"
        );
    }

    #[test]
    fn missing_enabled_key_is_inserted_in_place() {
        let in_table = "port = 5600\ndiscovery_paths = []\n# top comment\nunknown_key = 1\n\n[autostart]\n# keep\nminimized = false\nmodules = []\n";
        let no_table = "port = 5600\ndiscovery_paths = []\n# top comment\nunknown_key = 1\n";
        for source in [in_table, no_table] {
            let path = write_temp_entry("config-missing-enabled", source);
            persist_enabled_at(&path, false).expect("persist");
            let written = fs::read_to_string(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert!(
                written.starts_with(source),
                "existing text must be kept, only the key appended: {written}"
            );
            let mut expected: toml::Value = toml::from_str(source).unwrap();
            let autostart = expected
                .as_table_mut()
                .unwrap()
                .entry("autostart")
                .or_insert_with(|| toml::Value::Table(Default::default()));
            autostart
                .as_table_mut()
                .unwrap()
                .insert("enabled".into(), toml::Value::Boolean(false));
            let actual: toml::Value = toml::from_str(&written).unwrap();
            assert_eq!(actual, expected, "only autostart.enabled may change");
        }
    }

    #[test]
    fn nan_setting_does_not_force_a_full_rewrite() {
        let source = "port = 5600\ndiscovery_paths = []\n# keep\nthreshold = nan\n\n[autostart]\nenabled = true\n";
        let path = write_temp_entry("config-nan", source);
        persist_enabled_at(&path, false).expect("persist");
        let written = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(
            written,
            source.replace("enabled = true", "enabled = false"),
            "only the flag may change"
        );
    }

    #[test]
    fn missing_enabled_key_never_edits_a_look_alike_line_in_a_string() {
        let source = "port = 5600\ndiscovery_paths = []\n\n[module_args]\naw-watcher-x = \"\"\"\nautostart.enabled = false\n\"\"\"\n";
        let path = write_temp_entry("config-lookalike", source);
        persist_enabled_at(&path, true).expect("persist");
        let written = fs::read_to_string(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let mut expected: toml::Value = toml::from_str(source).unwrap();
        let mut autostart = toml::map::Map::new();
        autostart.insert("enabled".into(), toml::Value::Boolean(true));
        expected
            .as_table_mut()
            .unwrap()
            .insert("autostart".into(), toml::Value::Table(autostart));
        let actual: toml::Value = toml::from_str(&written).unwrap();
        assert_eq!(
            actual, expected,
            "only autostart.enabled may change: {written}"
        );
    }

    #[test]
    fn patch_flips_the_value_and_keeps_everything_else() {
        let patched = patch_autostart_enabled(CONFIG, false).expect("should patch");
        assert!(patched.contains("enabled = false"));
        assert!(patched.contains("# should I start with the system?"));
        assert!(patched.contains("minimized = true"));
        assert!(patched.contains("auto_download = true"));
        assert_eq!(patched.lines().count(), CONFIG.lines().count());
    }

    #[test]
    fn patch_only_touches_the_autostart_table() {
        let source = "[updates]\nenabled = true\n\n[autostart]\nenabled = true\n";
        let patched = patch_autostart_enabled(source, false).expect("should patch");
        assert_eq!(
            patched,
            "[updates]\nenabled = true\n\n[autostart]\nenabled = false\n"
        );
    }

    #[test]
    fn patch_handles_indentation_and_a_commented_header() {
        let source = "[autostart] # tray toggle writes here\n  enabled   =   false\n";
        let patched = patch_autostart_enabled(source, true).expect("should patch");
        assert_eq!(
            patched,
            "[autostart] # tray toggle writes here\n  enabled = true\n"
        );
    }

    #[test]
    fn patch_reports_a_missing_key() {
        assert!(patch_autostart_enabled("[autostart]\nminimized = true\n", true).is_none());
        assert!(patch_autostart_enabled("port = 5600\n", true).is_none());
    }

    #[test]
    fn patch_handles_dotted_key_syntax() {
        // TOML allows `autostart.enabled = true` as an alternative to the
        // section-header form; the patcher must handle it in place so comments
        // and other fields are not lost through the full-rewrite fallback.
        let source = "port = 5600\n# comment\nautostart.enabled = false\n";
        let patched = patch_autostart_enabled(source, true).expect("should patch dotted-key form");
        assert!(patched.contains("autostart.enabled = true"), "{patched}");
        assert!(
            patched.contains("port = 5600"),
            "other fields preserved: {patched}"
        );
        assert!(
            patched.contains("# comment"),
            "comment preserved: {patched}"
        );
        assert_eq!(patched.lines().count(), source.lines().count());
    }

    #[test]
    fn patch_handles_dotted_key_with_spaces_around_dot() {
        let source = "autostart . enabled = true\n";
        let patched =
            patch_autostart_enabled(source, false).expect("should patch spaced dotted-key");
        assert!(patched.contains("autostart.enabled = false"), "{patched}");
    }

    #[test]
    fn patch_preserves_crlf_line_endings() {
        let patched =
            patch_autostart_enabled("[autostart]\r\nenabled = true\r\n", false).expect("patch");
        assert_eq!(patched, "[autostart]\r\nenabled = false\r\n");
    }

    fn write_temp_entry(name: &str, contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aw-tauri-legacy-autostart-{}-{}-{name}.desktop",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, contents).expect("write temp autostart entry");
        path
    }

    /// Started with `--testing` first, the default profile was never registered for login: the
    /// config file existed, so its own first start did not count as one.
    #[test]
    fn first_start_with_testing_leaves_the_default_profile_due() {
        let config = write_temp_entry("testing-first-config.toml", "");
        let testing = first_run_marker_of("testing", &config);
        let default = first_run_marker_of("default", &config);
        begin_first_run_at("testing", &config);
        assert!(testing.exists() && default.exists());

        fs::remove_file(&testing).unwrap(); // the testing start registered
        assert!(first_run_pending(false, &config));
        finish_first_run(&config);

        begin_first_run_at("default", &config);
        assert!(default.exists() && !testing.exists());
        finish_first_run(&config);
        fs::remove_file(&config).unwrap();
    }

    #[test]
    fn first_run_stays_due_until_it_is_finished() {
        let config = write_temp_entry("first-run-config.toml", "");
        assert!(first_run_pending(true, &config));
        assert!(!first_run_pending(false, &config));

        // The first start wrote the config file and then failed.
        fs::write(first_run_marker(&config), "").unwrap();
        assert!(first_run_pending(false, &config));

        finish_first_run(&config);
        assert!(!first_run_pending(false, &config));
        finish_first_run(&config); // nothing left to remove
        fs::remove_file(&config).unwrap();
    }

    #[test]
    fn first_run_marker_survives_os_errors_and_one_verified_mismatch() {
        assert!(!should_finish_first_run(false, None, false));
        assert!(!should_finish_first_run(false, Some(false), true));
        assert!(should_finish_first_run(true, Some(true), false));
        assert!(should_finish_first_run(true, None, false));
        assert!(!should_finish_first_run(true, Some(false), false));
        assert!(should_finish_first_run(true, Some(false), true));
    }

    #[test]
    fn first_run_owns_the_login_entry_only_after_os_confirmation() {
        assert!(owns_login_entry(true, &Ok(true)));
        assert!(!owns_login_entry(
            true,
            &Err("Failed to read autostart state: osascript".into())
        ));
        assert!(!owns_login_entry(true, &Ok(false)));
        assert!(!owns_login_entry(false, &Ok(false)));
        assert!(!owns_login_entry(false, &Err("osascript".into())));
    }

    #[test]
    fn first_run_verified_mismatch_is_retried_once() {
        let config = write_temp_entry("first-run-mismatch.toml", "");
        fs::write(first_run_marker(&config), "").unwrap();
        assert!(!first_run_mismatch_retried(&config));
        assert!(!should_finish_first_run(
            true,
            Some(false),
            first_run_mismatch_retried(&config)
        ));

        fs::write(first_run_marker(&config), FIRST_RUN_MISMATCH_RETRY).unwrap();
        assert!(first_run_pending(false, &config));
        assert!(first_run_mismatch_retried(&config));
        assert!(should_finish_first_run(
            true,
            Some(false),
            first_run_mismatch_retried(&config)
        ));

        finish_first_run(&config);
        assert!(!first_run_pending(false, &config));
        fs::remove_file(&config).unwrap();
    }

    #[test]
    fn migration_failure_keeps_legacy_entry_for_retry() {
        let source = "Exec=/usr/bin/aw-tauri --profile research\nName=aw-tauri\n";
        let path = write_temp_entry("retry", source);
        let result = migrate_legacy_file_if_owned(&path, "research", &mut |_| {
            Err("registration failed".into())
        });
        let retained = fs::read_to_string(&path);
        assert!(result.is_err());
        assert_eq!(
            retained.unwrap(),
            source,
            "failed registration must retain the original"
        );
        let result = migrate_legacy_file_if_owned(&path, "research", &mut |_| {
            assert!(
                path.exists(),
                "original must remain until replacement is ready"
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(result, Some(true));
        assert!(!path.exists(), "successful retry removes the legacy entry");
    }

    #[test]
    fn migration_disabled_legacy_suppresses_first_run_defaults() {
        let path = write_temp_entry(
            "disabled-first-run",
            "Exec=aw-tauri --profile research\nHidden=true\n",
        );
        let migration = migrate_legacy_file_if_owned(&path, "research", &mut |enabled| {
            assert!(!enabled, "must not enable a disabled entry");
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(migration, Some(false));
        assert!(
            !apply_first_run_defaults(true, migration, false),
            "disabled legacy intent must beat the first-run enabled default"
        );
    }

    #[test]
    fn first_run_defaults_do_not_re_enable_an_entry_disabled_in_place() {
        // ActivityWatch/aw-tauri#384 review: config reset + Hidden=true entry.
        // `is_registered` reports false there, so sync_from_config reaches the
        // first-run branch with config_enabled = true and no migration.
        assert!(apply_first_run_defaults(true, None, false));
        assert!(!apply_first_run_defaults(true, None, true));
        assert!(!apply_first_run_defaults(false, None, false));
    }

    #[test]
    fn migrate_removes_legacy_entry_owned_by_this_profile() {
        let path = write_temp_entry(
            "owned",
            "Exec=/usr/bin/aw-tauri --profile research\nName=aw-tauri\n",
        );
        assert_eq!(
            migrate_legacy_file_if_owned(&path, "research", &mut |_| Ok(())).unwrap(),
            Some(true),
            "owned enabled entry should be removed and report was_enabled=true"
        );
        assert!(!path.exists(), "owned leftover should be deleted");
    }

    #[test]
    fn migrate_keeps_legacy_entry_owned_by_default_or_other_profile() {
        let default_path = write_temp_entry("default", "Exec=/usr/bin/aw-tauri\nName=aw-tauri\n");
        let other_path = write_temp_entry(
            "other",
            "Exec=/usr/bin/aw-tauri --profile testing\nName=aw-tauri\n",
        );
        assert_eq!(
            migrate_legacy_file_if_owned(&default_path, "research", &mut |_| Ok(())).unwrap(),
            None
        );
        assert_eq!(
            migrate_legacy_file_if_owned(&other_path, "research", &mut |_| Ok(())).unwrap(),
            None
        );
        assert!(
            default_path.exists(),
            "default identity must be left intact"
        );
        assert!(
            other_path.exists(),
            "other named leftover must be left intact"
        );
        let _ = fs::remove_file(&default_path);
        let _ = fs::remove_file(&other_path);
    }

    #[test]
    fn migrate_preserves_disabled_state_from_hidden_desktop_entry() {
        let path = write_temp_entry(
            "hidden",
            "Exec=/usr/bin/aw-tauri --profile research\nName=aw-tauri\nHidden=true\n",
        );
        assert_eq!(
            migrate_legacy_file_if_owned(&path, "research", &mut |_| Ok(())).unwrap(),
            Some(false),
            "owned disabled entry should be removed and report was_enabled=false"
        );
        assert!(!path.exists(), "disabled leftover should still be deleted");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_entry_hidden_in_reads_the_named_entry() {
        let home = std::env::temp_dir().join(format!("awt-hidden-375-{}", std::process::id()));
        let dir = home.join(".config/autostart");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("aw-tauri.desktop");

        // Missing entry: not hidden (the plugin reports it unregistered anyway).
        assert!(!super::linux_entry_hidden_in(&home, "aw-tauri"));

        fs::write(&file, "[Desktop Entry]\nExec=/usr/bin/aw-tauri\n").unwrap();
        assert!(!super::linux_entry_hidden_in(&home, "aw-tauri"));

        // ActivityWatch/aw-tauri#375: a startup manager disabled it in place.
        fs::write(
            &file,
            "[Desktop Entry]\nExec=/usr/bin/aw-tauri\nHidden=true\n",
        )
        .unwrap();
        assert!(super::linux_entry_hidden_in(&home, "aw-tauri"));
        // Another profile's entry is not consulted.
        assert!(!super::linux_entry_hidden_in(&home, "aw-tauri-work"));

        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn is_entry_hidden_detects_xdg_hidden_field() {
        assert!(is_entry_hidden("Hidden=true\n"));
        assert!(is_entry_hidden("Exec=aw-tauri\nHidden=true\n"));
        assert!(is_entry_hidden("Exec=aw-tauri\nhidden=true\n")); // case-insensitive
        assert!(!is_entry_hidden("Exec=aw-tauri\nName=aw-tauri\n"));
        assert!(!is_entry_hidden("Hidden=false\n"));
        assert!(!is_entry_hidden("")); // macOS plist, Windows value: no Hidden field
    }

    #[test]
    fn is_entry_hidden_honours_gnome_autostart_disable() {
        // GNOME "Startup Applications" disables an entry by writing this key, not Hidden.
        assert!(is_entry_hidden(
            "Exec=aw-tauri\nX-GNOME-Autostart-enabled=false\n"
        ));
        assert!(!is_entry_hidden(
            "Exec=aw-tauri\nX-GNOME-Autostart-enabled=true\n"
        ));
    }

    #[test]
    fn patch_keeps_a_trailing_comment_on_the_enabled_line() {
        assert_eq!(
            patch_autostart_enabled("[autostart]\nenabled = true  # start at login\n", false)
                .as_deref(),
            Some("[autostart]\nenabled = false  # start at login\n")
        );
        assert_eq!(
            patch_autostart_enabled("autostart.enabled=false#x\r\n", true).as_deref(),
            Some("autostart.enabled = true#x\r\n")
        );
    }

    #[test]
    fn is_entry_hidden_ignores_spaces_around_equals() {
        // The Desktop Entry spec ignores whitespace around '=' (as desktop_line_key_is does).
        assert!(is_entry_hidden("Exec=aw-tauri\nHidden = true\n"));
        assert!(is_entry_hidden("Exec=aw-tauri\nHidden= true\n"));
        assert!(!is_entry_hidden("Exec=aw-tauri\nHidden = false\n"));
    }
}

#[cfg(all(test, windows))]
#[path = "autostart_windows_tests.rs"]
mod windows_tests;
