use aw_server::{
    config::AWConfig,
    endpoints::{build_rocket, ServerState},
};
use lazy_static::lazy_static;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs::{create_dir_all, remove_file, OpenOptions};
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
#[cfg(target_os = "macos")]
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_updater::UpdaterExt;

#[cfg(target_os = "linux")]
mod appimage_copy;
mod autostart;
mod autostart_entry;
mod config_edit;
mod dirs;
mod downloads;
#[cfg(target_os = "linux")]
mod gnome_extension;
mod host_env;
mod logging;
mod manager;
mod mini;
mod module_alert_ui;
mod profile;
mod release_version;
mod server_error;
mod toast_identity;
mod update_channel;
mod updater_ui;
mod webkit_env;

#[cfg(target_os = "linux")]
pub use appimage_copy::continue_from_copy;
pub use autostart_entry::drop_foreign_appimage_env;
pub use profile::{export_profile, is_testing, resolve_profile, DEFAULT_PROFILE, TESTING_PROFILE};
pub use webkit_env::apply as apply_webkit_env_workarounds;

/// CLI arguments passed from main()
#[derive(Debug)]
pub struct CliArgs {
    pub testing: bool,
    pub verbose: bool,
    pub port: Option<u16>,
    pub daemon: bool,
    pub mini: bool,
    pub profile: String,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            testing: false,
            verbose: false,
            port: None,
            daemon: false,
            mini: false,
            profile: DEFAULT_PROFILE.to_string(),
        }
    }
}

static CLI_ARGS: OnceLock<CliArgs> = OnceLock::new();
static DAEMON_MODE: OnceLock<bool> = OnceLock::new();
static MINI_MODE: OnceLock<bool> = OnceLock::new();

/// Returns true when running in headless daemon mode (no Tauri/GUI).
pub(crate) fn is_daemon_mode() -> bool {
    DAEMON_MODE.get().copied().unwrap_or(false)
}

/// Returns true when running in mini mode (tray + server, no Tauri WebView).
pub(crate) fn is_mini_mode() -> bool {
    MINI_MODE.get().copied().unwrap_or(false)
}

/// Set CLI args before calling run(). Must be called at most once.
pub fn set_cli_args(args: CliArgs) {
    CLI_ARGS.set(args).expect("CLI args already set");
}

fn get_cli_args() -> &'static CliArgs {
    CLI_ARGS.get_or_init(CliArgs::default)
}

fn warn_if_custom_profile_shares_default_port(profile: &str, port: u16) {
    if !profile::is_default(profile) && !profile::is_testing(profile) && port == 5600 {
        warn!(
            "profile '{profile}' is using port 5600; set `port` in its config or pass --port so it can run alongside the default instance"
        );
    }
}

fn log_profile_startup(profile: &str, port: u16) {
    if profile::is_testing(profile) {
        info!("Running in testing mode (port {port})");
    } else if !profile::is_default(profile) {
        info!("Running with profile '{profile}' (port {port})");
    }
    warn_if_custom_profile_shares_default_port(profile, port);
}

/// Single-instance plugin keyed per profile so named instances can run next to
/// the default one. On Linux this is a D-Bus name suffix; on Windows/macOS the
/// plugin still keys off the bundle identifier, so named profiles share that
/// slot until the plugin grows an identifier override.
fn single_instance_plugin<R: tauri::Runtime>(profile: &str) -> tauri::plugin::TauriPlugin<R> {
    let lock_name = profile::lockfile_name(profile);
    let callback = move |app: &tauri::AppHandle<R>, _args: Vec<String>, _cwd: String| {
        let lock_path = get_runtime_path().join(&lock_name);
        if let Some(parent) = lock_path.parent() {
            if !parent.exists() {
                create_dir_all(parent).expect("Failed to create runtime dir");
            }
        }
        let _lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&lock_path)
            .expect("Failed to open lock file");
        info!("Another instance is running, quitting!");
        #[cfg(not(target_os = "linux"))]
        notify_already_running(app);
        #[cfg(target_os = "linux")]
        let _ = app;
    };

    #[cfg(target_os = "linux")]
    {
        tauri_plugin_single_instance::Builder::new()
            .callback(callback)
            .dbus_id(profile::single_instance_dbus_id(profile))
            .build()
    }

    #[cfg(not(target_os = "linux"))]
    {
        tauri_plugin_single_instance::init(callback)
    }
}

/// Tell the user why their launch did nothing: an instance is already running
/// and holds the single-instance slot, so the new process was closed.
///
/// Without this the second launch is silent, which is indistinguishable from
/// a broken install — the user has no way to learn that the running
/// instance is an older build (for example an old AppImage path) that they
/// should quit first.
#[cfg(not(target_os = "linux"))]
fn notify_already_running<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let version = aw_server::version::version_string();
    // `current_exe()` is a temporary mount for an AppImage run
    // (`/tmp/.mount_*/aw-tauri`), which says nothing about which build is
    // running; the registered path is the image the user launched.
    let executable = crate::autostart_entry::expected_registered_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(unknown path)".to_string());
    let body = already_running_message(&version, &executable);
    if let Err(e) = app
        .notification()
        .builder()
        .title("ActivityWatch is already running")
        .body(body)
        .show()
    {
        warn!("Failed to show the already-running notification: {e}");
    }
}

/// The body of the already-running notification.
///
/// It has to name the running version *and* the executable it runs from: when
/// a user launches a newer AppImage, the older instance keeps the slot, and
/// the executable path is what tells them which build is still in the way.
#[cfg(any(not(target_os = "linux"), test))]
fn already_running_message(version: &str, executable: &str) -> String {
    format!(
        "ActivityWatch {version} is already running.\n\nRunning from: {executable}\n\n\
         The instance you just started was closed. Quit the running one first \
         if you meant to start the new version."
    )
}

#[cfg(any(target_os = "linux", test))]
fn rejected_launch_message(executable: &str) -> String {
    format!(
        "Another ActivityWatch instance is already running.\n\nRequested launch: {executable}\n\n\
         Quit the running instance first if you meant to start this version."
    )
}

/// Warn from the new process: an older primary does not have our notification
/// callback. Leave arbitration and focus forwarding to the single-instance plugin.
#[cfg(target_os = "linux")]
fn warn_before_second_launch(profile: &str) {
    let owned = (|| -> Result<bool, Box<dyn std::error::Error>> {
        let connection = zbus::blocking::connection::Builder::session()?
            .method_timeout(std::time::Duration::from_secs(2))
            .build()?;
        let proxy = zbus::blocking::fdo::DBusProxy::new(&connection)?;
        let name = format!(
            "{}.SingleInstance",
            profile::single_instance_dbus_id(profile)
        );
        Ok(proxy.name_has_owner(name.as_str().try_into()?)?)
    })();
    if !matches!(owned, Ok(true)) {
        return;
    }
    let executable = autostart_entry::expected_registered_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "(unknown path)".to_string());
    let message = rejected_launch_message(&executable);
    warn!("{message}");
    if let Err(error) = notify_rust::Notification::new()
        .summary("ActivityWatch is already running")
        .body(&message)
        .show()
    {
        warn!("Failed to show the second-launch warning: {error}");
    }
}

use log::{error, info, trace, warn};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{TrayIconBuilder, TrayIconId},
    webview::WebviewWindowBuilder,
    AppHandle, Manager, Url,
};

// AppHandle is cheap to clone and safe to share across threads, so it isn't behind a Mutex:
// one would only serialize callers and be held across slow main-thread UI calls.
static HANDLE: OnceLock<AppHandle> = OnceLock::new();
lazy_static! {
    static ref HANDLE_CONDVAR: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
}
#[derive(Debug)]
pub struct TrayIdWrapper(TrayIconId);

impl Drop for TrayIdWrapper {
    fn drop(&mut self) {
        let (_lock, cvar) = &*TRAY_CONDVAR;
        cvar.notify_all();
    }
}

static TRAY_ID: OnceLock<TrayIdWrapper> = OnceLock::new();
lazy_static! {
    static ref TRAY_CONDVAR: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
}
static CONFIG: OnceLock<UserConfig> = OnceLock::new();
static FIRST_RUN: OnceLock<bool> = OnceLock::new();

fn init_app_handle(handle: AppHandle) {
    HANDLE.get_or_init(|| handle);
    let (lock, cvar) = &*HANDLE_CONDVAR;
    let mut started = lock.lock().expect("Failed to lock HANDLE_CONDVAR");
    *started = true;
    cvar.notify_all();
}

pub(crate) fn get_app_handle() -> &'static AppHandle {
    HANDLE.get().expect("HANDLE not initialized")
}

fn init_tray_id(id: TrayIconId) {
    TRAY_ID
        .set(TrayIdWrapper(id))
        .expect("failed to set TRAY_ID");
    let (lock, _cvar) = &*TRAY_CONDVAR;
    let mut initialized = lock.lock().expect("Failed to lock TRAY_CONDVAR");
    *initialized = true;
}

pub(crate) fn get_tray_id() -> &'static TrayIconId {
    let (lock, cvar) = &*TRAY_CONDVAR;
    let mut initialized = lock.lock().expect("Failed to lock TRAY_CONDVAR");
    while !*initialized {
        initialized = cvar.wait(initialized).expect("Failed to wait for TRAY_ID");
    }
    &TRAY_ID.get().expect("TRAY_ID not initialized").0
}

// Escapes a value for use inside a double-quoted TOML basic string.
fn toml_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\u{08}' => escaped.push_str("\\b"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\u{0c}' => escaped.push_str("\\f"),
            '\r' => escaped.push_str("\\r"),
            '\u{00}'..='\u{1f}' | '\u{7f}' => {
                escaped.push_str(&format!("\\u{:04X}", c as u32));
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

fn write_formatted_config(config: &UserConfig, path: &Path) -> Result<(), std::io::Error> {
    // Helper function to write the config prettier
    let mut output = String::new();

    output.push_str(&format!("port = {}\n", config.port));

    output.push_str("discovery_paths = [");
    if !config.discovery_paths.is_empty() {
        output.push('\n');
        for path in &config.discovery_paths {
            output.push_str(&format!(
                "  \"{}\",\n",
                toml_escape(path.to_str().unwrap_or_default())
            ));
        }
        output.push(']');
    } else {
        output.push_str("]\n");
    }
    output.push_str("\n\n");

    // Add autostart section
    output.push_str("[autostart]\n");
    output.push_str(&format!("enabled = {}\n", config.autostart.enabled));
    output.push_str(&format!("minimized = {}\n", config.autostart.minimized));

    // Only write `modules` when the config carries an explicit list. A file
    // with no list parses to today's platform defaults (`modules_defaulted`),
    // and a full rewrite must not materialise those: it would freeze the
    // defaults (e.g. keep the X11 watchers after an X11→Wayland switch) and
    // discard the user's comments. Leaving the key out keeps the lookup lazy.
    if !config.autostart.modules_defaulted {
        output.push_str("modules = [\n");
        for module in &config.autostart.modules {
            match module {
                ModuleEntry::Simple(name) => {
                    output.push_str(&format!("  \"{}\",\n", toml_escape(name)));
                }
                ModuleEntry::Full { name, args } => {
                    output.push_str(&format!(
                        "  {{ name = \"{}\", args = \"{}\" }},\n",
                        toml_escape(name),
                        toml_escape(args)
                    ));
                }
            }
        }

        if !config.autostart.modules.is_empty() {
            output.truncate(output.len() - 2); // Remove last comma and newline
            output.push('\n'); // Add back just the newline
        }
        output.push_str("]\n\n");
    }

    // Add updates section
    output.push_str("[updates]\n");
    output.push_str(&format!("check = {}\n", config.updates.check));
    output.push_str(&format!(
        "auto_download = {}\n",
        config.updates.auto_download
    ));
    output.push_str("# \"stable\", or \"beta\" to also receive prereleases\n");
    output.push_str(&format!(
        "channel = \"{}\"\n",
        config.updates.channel.as_str()
    ));

    // Add module_args section, for modules that aren't autostarted but still need args
    // when launched manually (e.g. from the tray menu) or restarted after a crash
    if !config.module_args.is_empty() {
        output.push_str("\n[module_args]\n");
        for (name, args) in &config.module_args {
            output.push_str(&format!(
                "\"{}\" = \"{}\"\n",
                toml_escape(name),
                toml_escape(args)
            ));
        }
    }

    config_edit::write_atomic(path, output)
}

/// When to run python aw-server's database import, as standalone
/// aw-server-rust does (`aw-server/src/main.rs`). `None`: don't.
/// `Some(force)`: import, with `force` bypassing the datastore's
/// "freshly created" check.
///
/// Default profile only, never in testing mode: the python database it
/// reads is the default one, so other profiles would copy in real data.
/// - Fresh database: the normal first-start import.
/// - Windows, database just migrated out of v0.14.0's Roaming location
///   (`aw_server::dirs::migrated_v0140_default_database`): v0.14.0 created
///   it while looking for the python database in the wrong place, so it
///   never imported anything. Run the import once now. Once-only because
///   the migration itself happens once; idempotent because events that are
///   already present are skipped.
fn legacy_import_mode(
    profile: &str,
    testing: bool,
    db_exists: bool,
    migrated_v0140: bool,
) -> Option<bool> {
    if !profile::is_default(profile) || testing {
        None
    } else if !db_exists {
        Some(false)
    } else if migrated_v0140 {
        Some(true)
    } else {
        None
    }
}

/// Whether opening the database may finish an import that was interrupted, by
/// a crash, a shutdown or an impatient user. The datastore knows from a marker
/// in the database whether there is one (ActivityWatch/aw-server-rust#964);
/// without that marker it leaves an existing database alone. Same rule as
/// [`legacy_import_mode`]: only the default profile, never in testing mode.
fn may_finish_legacy_import(profile: &str, testing: bool) -> bool {
    profile::is_default(profile) && !testing
}

/// Refuse to run on a database that can't be recorded into: every event would be
/// lost without a word (aw-server stops for the same two reasons). Returns once the
/// worker has opened the file, imports included.
fn check_datastore(
    ds: &aw_datastore::Datastore,
    db_path: &str,
) -> Result<(), server_error::StartupError> {
    let opened = ds.wait_until_open();
    // Asked first: the worker can also die of a write-protected file, and then
    // this is the reason to show.
    if ds.is_write_protected() {
        return Err(server_error::StartupError::database_write_protected(
            db_path,
        ));
    }
    if !opened {
        return Err(server_error::StartupError::database_not_open(db_path));
    }
    Ok(())
}

/// Run python aw-server's database import if [`legacy_import_mode`] says so.
/// Must run after `aw_server::dirs::db_path` (which does the v0.14.0
/// migration) and before anything else opens `db_path`: the unforced import
/// only happens when the file is created. At most once per process.
pub(crate) fn legacy_import_if_needed(db_path: &str, profile: &str, testing: bool) {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(force) = legacy_import_mode(
        profile,
        testing,
        Path::new(db_path).exists(),
        aw_server::dirs::migrated_v0140_default_database(),
    ) else {
        return;
    };
    if DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if force {
        info!(
            "Database was migrated from the v0.14.0 location; running the python \
             aw-server import that v0.14.0 skipped (if a python database exists)"
        );
    } else {
        info!("Fresh database, checking for a python aw-server database to import");
    }
    let ds = aw_datastore::Datastore::new_with_legacy_import_opts(
        db_path.to_string(),
        aw_datastore::LegacyImportOptions {
            enabled: true,
            force,
            ..Default::default()
        },
    );
    // The import runs in the worker before it serves requests; wait for it.
    // aw_datastore's own messages are filtered out at the default log level,
    // so report the outcome here.
    match ds.get_buckets() {
        Ok(buckets) => info!(
            "Database has {} buckets after the import check",
            buckets.len()
        ),
        Err(e) => warn!("Could not read buckets after import check: {e:?}"),
    }
    ds.close();
}

/// Read `aw-notify.enabled` from the settings datastore.
/// Uses the server worker so settings never compete with its SQLite writer.
/// Returns `false` on any error so aw-notify never autostarts by accident.
pub(crate) fn read_notify_enabled(ds: &aw_datastore::Datastore) -> bool {
    match ds.get_key_value("settings.aw-notify") {
        Ok(val) => serde_json::from_str::<serde_json::Value>(&val)
            .ok()
            .and_then(|v| v.get("enabled")?.as_bool())
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Read the honor-system `supporter` flag from the settings datastore.
///
/// aw-webui writes `POST /api/0/settings/supporter` with a bare boolean once the
/// user says they already support ActivityWatch, and skips the write while it is
/// false. A missing key, invalid JSON or any non-boolean-true value therefore all
/// mean "not a supporter", which keeps today's behaviour: show the support item.
pub(crate) fn read_supporter(ds: &aw_datastore::Datastore) -> bool {
    match ds.get_key_value("settings.supporter") {
        Ok(val) => serde_json::from_str::<serde_json::Value>(&val)
            .map(|v| v.as_bool() == Some(true))
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Write `aw-notify.enabled` to the settings datastore, preserving all other keys.
/// The field update runs inside the server worker, so a settings API write that
/// lands between a read and this write cannot be reverted by a stale snapshot.
/// Returns `true` once the write is committed, `false` on any datastore error.
pub(crate) fn write_notify_enabled(ds: &aw_datastore::Datastore, enabled: bool) -> bool {
    if let Err(e) = ds.set_json_field_and_commit(
        "settings.aw-notify",
        "enabled",
        serde_json::Value::Bool(enabled),
    ) {
        error!("Failed to write aw-notify.enabled: {:?}", e);
        false
    } else {
        true
    }
}

/// Switch off the web UI's own daily release check (the "Check for new releases"
/// setting), preserving its other fields. Returns `true` once committed.
fn disable_web_ui_release_check(ds: &aw_datastore::Datastore) -> bool {
    if let Err(e) = ds.set_json_field_and_commit(
        "settings.newReleaseCheckData",
        "isEnabled",
        serde_json::Value::Bool(false),
    ) {
        error!("Failed to switch off the web UI's release check: {:?}", e);
        false
    } else {
        true
    }
}

/// Flush the shared worker before exit, without trapping Quit behind another writer.
pub(crate) fn close_datastore(datastore: &aw_datastore::Datastore) -> bool {
    let datastore = datastore.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        datastore.close();
        let _ = tx.send(());
    });
    if let Err(err) = rx.recv_timeout(Duration::from_secs(5)) {
        error!("Database shutdown did not finish: {err}; pending writes may be lost");
        false
    } else {
        true
    }
}

pub fn is_port_available(port: u16) -> std::io::Result<bool> {
    let addr = format!("127.0.0.1:{}", port)
        .parse::<SocketAddr>()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;

    match TcpListener::bind(addr) {
        Ok(_) => Ok(true), // Port is available
        Err(e) => {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                Ok(false) // Port is in use
            } else {
                Err(e) // Other error occurred
            }
        }
    }
}

pub(crate) fn is_first_run() -> &'static bool {
    FIRST_RUN.get().expect("FIRST_RUN not initialized")
}

pub fn handle_first_run() {
    let first_run = is_first_run();
    if *first_run {
        thread::spawn(|| {
            let app = get_app_handle();
            app.notification()
                .builder()
                .title("Aw-Tauri")
                .body("Welcome to Aw-Tauri! Click on the tray icon to launch the dashboard")
                .show()
                .expect("Failed to show first run notification");
            if let Some(window) = app.webview_windows().get("main") {
                window.show().expect("Failed to show main window");
            }
        });
    }
}

/// Text for the "Update Available" dialog. The release notes come from the unsigned
/// `latest.json`, so they are untrusted input.
fn update_prompt_body(version: &str, notes: Option<&str>) -> String {
    dialog_text(format!(
        "Version {} is available.\n\nDownload and install this update?\n\nRelease notes:\n{}",
        version,
        notes.unwrap_or("No release notes available.")
    ))
}

/// Text for the "Export saved" dialog. The filename is chosen by the page (aw-webui puts
/// the bucket id in it), so it is untrusted input for the dialog.
fn export_saved_dialog_text(success: bool, path: Option<&std::path::Path>) -> Option<String> {
    downloads::saved_message(success, path).map(dialog_text)
}

/// Make dynamic text safe for a message dialog. rfd converts the description to a
/// `CString` with `.unwrap()`, so drop interior NULs. Its GTK3 backend (built for Linux and
/// the BSDs, mirroring rfd's own target list) also hands the description to
/// `gtk_message_dialog_format_secondary_text` as a printf format string, so every `%` must
/// be doubled to display literally.
fn dialog_text(text: String) -> String {
    let text = text.replace('\0', "");
    if cfg!(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )) {
        text.replace('%', "%%")
    } else {
        text
    }
}

/// The dashboard URL names the address the server listens on. `localhost` resolves to `::1`
/// first, which an IPv4 server leaves free: another user of the computer could listen there,
/// show their own page and receive the token. The same goes for `127.0.0.1` if the server is
/// set to one other address.
fn build_dashboard_url(address: &str, port: u16, api_key: Option<&str>) -> Url {
    let host = match address.parse() {
        Ok(IpAddr::V6(ip)) if ip.is_unspecified() => "[::1]".to_string(),
        Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
        Ok(IpAddr::V4(ip)) if !ip.is_unspecified() => ip.to_string(),
        _ => "127.0.0.1".to_string(),
    };
    let mut url =
        Url::parse(&format!("http://{host}:{port}/")).expect("Failed to parse dashboard url");

    if let Some(api_key) = api_key.filter(|key| !key.is_empty()) {
        url.query_pairs_mut().append_pair("token", api_key);
    }

    url
}

pub fn listen_for_lockfile() {
    let lock_name = profile::lockfile_name(&get_cli_args().profile);
    thread::spawn(move || {
        let runtime_path = get_runtime_path();
        loop {
            let watcher = match SpecificFileWatcher::new(&runtime_path, &lock_name) {
                Ok(w) => w,
                Err(e) => {
                    warn!("Failed to create file watcher: {}. Retrying in 2s...", e);
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            };

            loop {
                match watcher.wait_for_file() {
                    Ok(()) => {
                        // One lock file write usually produces several events (Create, then
                        // Modify). The first one removes the file; treat NotFound on the rest as
                        // already handled rather than panicking and killing this thread.
                        match remove_file(get_runtime_path().join(&lock_name)) {
                            Ok(()) => log::info!("Lock file detected"),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => warn!("Failed to remove lock file: {e}"),
                        }
                        let app = get_app_handle();
                        if let Some(window) = app.webview_windows().get("main") {
                            if let Err(e) = window.show().and_then(|()| window.set_focus()) {
                                warn!("Failed to show main window: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        warn!("File watcher exited: {}. Relaunching in 1s...", e);
                        thread::sleep(Duration::from_secs(1));
                        break;
                    }
                }
            }
        }
    });
}

pub struct SpecificFileWatcher {
    #[allow(dead_code)]
    watcher: RecommendedWatcher,
    rx: mpsc::Receiver<Result<Event, notify::Error>>,
    target_file: PathBuf,
}

impl SpecificFileWatcher {
    pub fn new<P: AsRef<Path>>(dir_path: P, filename: &str) -> Result<Self, notify::Error> {
        let (tx, rx) = mpsc::channel();

        let target_file = dir_path.as_ref().join(filename);

        // Configure the watcher with minimal overhead
        let config = Config::default().with_poll_interval(Duration::from_secs(1));

        // Create a watcher
        let mut watcher = RecommendedWatcher::new(tx, config)?;

        watcher.watch(dir_path.as_ref(), RecursiveMode::NonRecursive)?;

        Ok(Self {
            watcher,
            rx,
            target_file,
        })
    }

    pub fn wait_for_file(&self) -> Result<(), Box<dyn std::error::Error>> {
        for result in self.rx.iter() {
            match result {
                Ok(event) => match event.kind {
                    EventKind::Create(_) | EventKind::Modify(_)
                        if event.paths.iter().any(|p| p == &self.target_file) =>
                    {
                        return Ok(());
                    }
                    _ => {}
                },
                Err(e) => warn!("Watch error: {}", e),
            }
        }
        Err("Watcher channel closed".into())
    }
}

// Module representation that can be either a string or an object with name/args
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModuleEntry {
    Simple(String),
    Full {
        name: String,
        #[serde(default = "String::new")]
        args: String,
    },
}

impl ModuleEntry {
    pub fn name(&self) -> &str {
        match self {
            ModuleEntry::Simple(name) => name,
            ModuleEntry::Full { name, .. } => name,
        }
    }

    pub fn args(&self) -> &str {
        match self {
            ModuleEntry::Simple(_) => "",
            ModuleEntry::Full { args, .. } => args,
        }
    }
}

/// Read from the file through [`AutostartConfigFile`], so a missing
/// `[autostart]` table or key takes its default instead of failing the parse.
#[derive(Debug, Clone, Serialize)]
pub struct AutostartConfig {
    pub enabled: bool,
    pub minimized: bool,
    pub modules: Vec<ModuleEntry>,
    /// `modules` are the defaults looked up because the file listed none.
    #[serde(skip)]
    pub modules_defaulted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdatesConfig {
    /// When false, never contact the update server (no check at startup).
    #[serde(default = "default_true")]
    pub check: bool,
    /// When true, download updates as soon as they are found.
    /// When false, prompt the user before starting the download.
    #[serde(default = "default_auto_download")]
    pub auto_download: bool,
    /// `"stable"` (default) or `"beta"`. Beta also offers prereleases; see
    /// `update_channel`. Ignored by builds with their own feed (research).
    #[serde(default)]
    pub channel: update_channel::UpdateChannel,
}

fn default_auto_download() -> bool {
    true
}

fn default_true() -> bool {
    true
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            check: default_true(),
            auto_download: default_auto_download(),
            channel: update_channel::UpdateChannel::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "UserConfigFile")]
pub struct UserConfig {
    pub port: u16,
    pub discovery_paths: Vec<PathBuf>,
    pub autostart: AutostartConfig,
    /// Default args by module name, applied even if the module isn't autostarted.
    #[serde(default)]
    pub module_args: BTreeMap<String, String>,
    #[serde(default)]
    pub updates: UpdatesConfig,
}

fn default_port() -> u16 {
    5600
}

/// `UserConfig` as written in the file. Any missing key takes its default;
/// without this, deleting one line (`port`, `modules = [...]`) made the whole
/// file fail to parse and every other setting fell back to the defaults, which
/// turned update checks back on.
#[derive(Deserialize)]
struct UserConfigFile {
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "dirs::get_discovery_paths")]
    discovery_paths: Vec<PathBuf>,
    #[serde(default)]
    autostart: AutostartConfigFile,
    #[serde(default)]
    module_args: BTreeMap<String, String>,
    #[serde(default)]
    updates: UpdatesConfig,
}

/// `[autostart]` as written in the file. `modules` stays `None` when missing so
/// the default watchers are looked up only then, and in the file's own
/// `discovery_paths` (where the manager will look for them).
#[derive(Deserialize)]
#[serde(default)]
struct AutostartConfigFile {
    enabled: bool,
    minimized: bool,
    modules: Option<Vec<ModuleEntry>>,
}

impl Default for AutostartConfigFile {
    fn default() -> Self {
        AutostartConfigFile {
            enabled: true,
            minimized: true,
            modules: None,
        }
    }
}

impl From<UserConfigFile> for UserConfig {
    fn from(file: UserConfigFile) -> Self {
        let modules_defaulted = file.autostart.modules.is_none();
        let modules = file
            .autostart
            .modules
            .unwrap_or_else(|| default_autostart_modules(&file.discovery_paths));
        UserConfig {
            port: file.port,
            discovery_paths: file.discovery_paths,
            autostart: AutostartConfig {
                enabled: file.autostart.enabled,
                minimized: file.autostart.minimized,
                modules,
                modules_defaulted,
            },
            module_args: file.module_args,
            updates: file.updates,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many times this thread computed the default watchers (each one
    /// scans directories and `$PATH` on Linux).
    static DEFAULT_MODULE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Watchers the platform defaults can select on some platform or session.
///
/// A tray stop pins the file's `modules` list only when the stopped watcher is
/// one of these: any other name can never come back through the defaults, so
/// pinning for it would only freeze today's platform defaults.
pub(crate) fn is_possible_default_module(name: &str) -> bool {
    matches!(name, "aw-watcher-afk" | "aw-watcher-window" | "aw-awatcher")
}

/// The platform's first-run autostart watchers.
fn default_autostart_modules(discovery_paths: &[PathBuf]) -> Vec<ModuleEntry> {
    #[cfg(test)]
    DEFAULT_MODULE_LOOKUPS.with(|n| n.set(n.get() + 1));
    // Build default modules list based on platform
    #[cfg(target_os = "linux")]
    let modules = {
        let is_wayland = env::var("XDG_SESSION_TYPE")
            .map(|s| s == "wayland")
            .unwrap_or(false)
            || env::var("WAYLAND_DISPLAY").is_ok();
        // Check install-relative paths too: they're searched at runtime
        // even though they aren't persisted (see dirs::get_discovery_paths).
        let search: Vec<PathBuf> = discovery_paths
            .iter()
            .cloned()
            .chain(dirs::get_install_discovery_paths())
            .collect();
        default_linux_modules(module_available("aw-awatcher", &search), is_wayland)
    };
    // On non-Linux platforms, use traditional watchers
    #[cfg(not(target_os = "linux"))]
    let modules = {
        let _ = discovery_paths;
        vec!["aw-watcher-afk", "aw-watcher-window"]
    };
    modules
        .into_iter()
        .map(|name| ModuleEntry::Simple(name.to_string()))
        .collect()
}

#[cfg(test)]
mod config_default_tests {
    use super::{AutostartConfig, ModuleEntry, UserConfig};

    fn names(modules: &[ModuleEntry]) -> Vec<String> {
        modules.iter().map(|m| m.name().to_string()).collect()
    }

    fn module_names(config: &AutostartConfig) -> Vec<String> {
        names(&config.modules)
    }

    #[test]
    fn missing_autostart_modules_keeps_the_rest_of_the_config() {
        let config: UserConfig = toml::from_str(
            "port = 5666\ndiscovery_paths = []\n[autostart]\nenabled = false\nminimized = false\n",
        )
        .expect("a config without autostart.modules should parse");
        assert_eq!(config.port, 5666);
        assert!(!config.autostart.enabled);
        assert!(!config.autostart.minimized);
        assert_eq!(
            module_names(&config.autostart),
            names(&super::default_autostart_modules(&[]))
        );
    }

    #[test]
    fn missing_autostart_table_uses_default_autostart() {
        let config: UserConfig = toml::from_str("port = 5666\ndiscovery_paths = []\n")
            .expect("a config without [autostart] should parse");
        assert_eq!(config.port, 5666);
        assert!(config.autostart.enabled);
        assert!(config.autostart.minimized);
        assert_eq!(
            module_names(&config.autostart),
            names(&super::default_autostart_modules(&[]))
        );
    }

    #[test]
    fn missing_port_or_discovery_paths_keeps_the_rest_of_the_config() {
        let rest = "[autostart]\nenabled = false\nminimized = false\nmodules = [\"aw-watcher-afk\"]\n[updates]\ncheck = false\n";
        let custom = vec![std::path::PathBuf::from("custom-modules")];
        let default_paths = super::dirs::get_discovery_paths();
        for (top, port, paths) in [
            ("discovery_paths = [\"custom-modules\"]\n", 5600, &custom),
            ("port = 5666\n", 5666, &default_paths),
            ("", 5600, &default_paths),
        ] {
            let config = super::parse_config_bytes(format!("{top}{rest}").as_bytes())
                .expect("a missing key must not reject the user's config");
            assert_eq!(config.port, port, "{top}");
            assert_eq!(&config.discovery_paths, paths, "{top}");
            assert!(!config.autostart.enabled, "{top}");
            assert!(!config.autostart.minimized, "{top}");
            assert_eq!(module_names(&config.autostart), vec!["aw-watcher-afk"]);
            assert!(!config.updates.check, "update checks came back on: {top}");
        }
    }

    #[test]
    fn unknown_update_channel_preserves_user_config() {
        for channel in [
            r#""Beta""#,
            r#""nightly""#,
            r#""""#,
            "1",
            "true",
            r#"["beta"]"#,
            r#"{ value = "beta" }"#,
        ] {
            let source = format!(
                r#"
port = 5666
discovery_paths = ["custom-modules"]
[autostart]
enabled = false
minimized = false
modules = [{{ name = "aw-watcher-afk", args = "--custom" }}]
[module_args]
aw-server = "--no-gui"
[updates]
check = false
auto_download = false
channel = {channel}
"#
            );
            let config = super::parse_config_bytes(source.as_bytes())
                .expect("an unknown update channel must not reject the user's config");
            assert_eq!(config.port, 5666);
            assert_eq!(
                config.discovery_paths,
                vec![std::path::PathBuf::from("custom-modules")]
            );
            assert!(!config.autostart.enabled);
            assert!(!config.autostart.minimized);
            assert_eq!(module_names(&config.autostart), vec!["aw-watcher-afk"]);
            assert_eq!(config.autostart.modules[0].args(), "--custom");
            assert_eq!(config.module_args["aw-server"], "--no-gui");
            assert!(!config.updates.check);
            assert!(!config.updates.auto_download);
            assert_eq!(
                config.updates.channel,
                super::update_channel::UpdateChannel::Stable
            );
        }
    }

    #[test]
    fn update_channel_defaults_to_stable_and_round_trips() {
        use super::update_channel::UpdateChannel;
        let config: UserConfig = toml::from_str("port = 5666\ndiscovery_paths = []\n")
            .expect("a config without [updates] should parse");
        assert_eq!(config.updates.channel, UpdateChannel::Stable);

        let mut config: UserConfig =
            toml::from_str("port = 5666\ndiscovery_paths = []\n[updates]\nchannel = \"beta\"\n")
                .expect("config should parse");
        assert_eq!(config.updates.channel, UpdateChannel::Beta);

        let dir =
            std::env::temp_dir().join(format!("aw-tauri-update-channel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        for channel in [UpdateChannel::Stable, UpdateChannel::Beta] {
            config.updates.channel = channel;
            super::write_formatted_config(&config, &path).unwrap();
            let written = std::fs::read_to_string(&path).unwrap();
            let reread: UserConfig = toml::from_str(&written).expect("written config parses");
            assert_eq!(reread.updates.channel, channel, "{written}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listed_modules_skip_the_default_watcher_lookup() {
        let before = super::DEFAULT_MODULE_LOOKUPS.with(|n| n.get());
        let config: UserConfig = toml::from_str(
            "port = 5666\ndiscovery_paths = []\n[autostart]\nmodules = [\"aw-watcher-afk\"]\n",
        )
        .expect("config should parse");
        assert_eq!(module_names(&config.autostart), vec!["aw-watcher-afk"]);
        assert_eq!(
            super::DEFAULT_MODULE_LOOKUPS.with(|n| n.get()),
            before,
            "reading a config that lists its modules must not scan for default watchers"
        );
    }

    /// The fallback must search the file's own `discovery_paths`, which is
    /// where the manager looks, not the built-in default paths.
    #[cfg(target_os = "linux")]
    #[test]
    fn missing_modules_fallback_searches_the_configured_discovery_paths() {
        use std::os::unix::fs::PermissionsExt;

        let without = super::default_autostart_modules(&[]);
        if without.iter().any(|m| m.name() == "aw-awatcher") {
            // Wayland session or aw-awatcher on $PATH: nothing to tell apart.
            eprintln!("skipping: aw-awatcher is already the default here");
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "aw-tauri-test-fallback-discovery-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let module = dir.join("aw-awatcher");
        std::fs::write(&module, "").unwrap();
        std::fs::set_permissions(&module, std::fs::Permissions::from_mode(0o755)).unwrap();

        let source = format!(
            "port = 5666\ndiscovery_paths = [{}]\n",
            toml::Value::String(dir.display().to_string())
        );
        let config: UserConfig = toml::from_str(&source).expect("config should parse");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(module_names(&config.autostart), vec!["aw-awatcher"]);
    }

    /// `is_possible_default_module` gates whether a tray stop pins the file's
    /// defaults, so it must cover every watcher the defaults can pick.
    #[test]
    fn every_platform_default_is_a_possible_default_module() {
        for awatcher_available in [false, true] {
            for is_wayland in [false, true] {
                for name in super::default_linux_modules(awatcher_available, is_wayland) {
                    assert!(super::is_possible_default_module(name), "{name}");
                }
            }
        }
        for name in ["aw-watcher-afk", "aw-watcher-window"] {
            assert!(super::is_possible_default_module(name), "{name}");
        }
        assert!(!super::is_possible_default_module("aw-watcher-input"));
    }
}

impl Default for UserConfig {
    fn default() -> Self {
        let discovery_paths = dirs::get_discovery_paths();
        let modules = default_autostart_modules(&discovery_paths);

        UserConfig {
            port: default_port(),
            discovery_paths,
            autostart: AutostartConfig {
                enabled: true,
                minimized: true,
                modules,
                modules_defaulted: true,
            },
            module_args: BTreeMap::new(),
            updates: UpdatesConfig::default(),
        }
    }
}

/// First-run watchers on Linux. aw-awatcher (Rust, covers window + AFK on X11
/// and Wayland) is preferred when it's installed, e.g. bundled in a
/// self-contained deb/rpm/AppImage. Without it, keep the previous defaults so
/// installs that only have the Python watchers still record activity: the
/// Python window watcher can't see Wayland windows, so Wayland still gets
/// aw-awatcher.
#[cfg(any(target_os = "linux", test))]
fn default_linux_modules(awatcher_available: bool, is_wayland: bool) -> Vec<&'static str> {
    if awatcher_available || is_wayland {
        vec!["aw-awatcher"]
    } else {
        vec!["aw-watcher-afk", "aw-watcher-window"]
    }
}

/// Whether the module manager would find module `name` in `discovery_paths` or
/// `$PATH`, using the same search (including `aw-*` subdirectories).
#[cfg(all(unix, any(target_os = "linux", test)))]
fn module_available(name: &str, discovery_paths: &[PathBuf]) -> bool {
    let path_var = env::var_os("PATH").unwrap_or_default();
    let dirs = discovery_paths
        .iter()
        .cloned()
        .chain(env::split_paths(&path_var))
        .collect();
    manager::find_modules_in(dirs, &[]).contains_key(name)
}

fn get_config_path() -> PathBuf {
    dirs::get_config_path()
}

fn get_runtime_path() -> PathBuf {
    dirs::get_runtime_dir()
}

/// Parses the user config. Bytes that are not UTF-8 (e.g. a config re-saved as UTF-16 by
/// Windows Notepad) are a malformed config like any other, not a startup panic.
fn parse_config_bytes(bytes: &[u8]) -> Result<UserConfig, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("config is not valid UTF-8: {e}"))?;
    toml::from_str::<UserConfig>(text).map_err(|e| e.to_string())
}

fn load_existing_config(path: &Path, malformed: impl FnOnce()) -> UserConfig {
    let bytes = std::fs::read(path).expect("Failed to read config file");
    match parse_config_bytes(&bytes) {
        Ok(config) => config,
        Err(e) => {
            warn!("Failed to parse config file: {}. Using default config.", e);
            malformed();
            UserConfig::default()
        }
    }
}

/// Marker the Windows installer writes when the user unchecks
/// "Check for updates automatically" before first run (so we do not have to
/// pre-create `config.toml` and skip first-run defaults).
pub(crate) const INSTALLER_DISABLE_UPDATE_CHECK: &str = "disable-update-check";

/// What the installer marker becomes once `config.toml` holds the opt-out: the web
/// UI has its own release check, whose setting lives in the server's database, and
/// that is not open yet. A marker of its own, so a start that fails in between
/// loses neither half, and the config half is not applied a second time.
const WEB_UI_OPT_OUT_PENDING: &str = "disable-web-ui-update-check";

/// Honor the installer opt-out marker without replacing a missing config.
pub(crate) fn with_installer_update_opt_out(
    mut config: UserConfig,
    marker_present: bool,
) -> UserConfig {
    if marker_present {
        config.updates.check = false;
    }
    config
}

fn remove_installer_marker(marker_path: &Path) {
    if let Err(e) = std::fs::remove_file(marker_path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            warn!("Failed to remove installer marker {:?}: {}", marker_path, e);
        }
    }
}

/// Called once `config.toml` holds the opt-out; see [`WEB_UI_OPT_OUT_PENDING`].
fn hand_installer_marker_to_web_ui(marker_path: &Path) {
    let pending = marker_path.with_file_name(WEB_UI_OPT_OUT_PENDING);
    if let Err(e) = std::fs::rename(marker_path, pending) {
        if e.kind() != std::io::ErrorKind::NotFound {
            warn!("Failed to rename installer marker {marker_path:?}: {e}");
        }
    }
}

/// Applies the installer opt-out to the web UI's own release check. Must run before
/// the server listens, so that no page can load with the check still on.
///
/// One-shot like the config half: the user can switch the check on again in the web
/// UI's settings. A failed write keeps the marker for the next start. The original
/// marker still being there means `config.toml` could not be updated; the choice
/// holds here too, and that marker stays for the config.
///
/// The testing profile shares the config folder but has its own database, so a
/// `--testing` start honors the marker without using it up.
fn apply_installer_opt_out_to_web_ui(
    datastore: &aw_datastore::Datastore,
    config_path: &Path,
    testing: bool,
) {
    let pending = config_path.with_file_name(WEB_UI_OPT_OUT_PENDING);
    let marker = config_path.with_file_name(INSTALLER_DISABLE_UPDATE_CHECK);
    if (pending.is_file() || marker.is_file())
        && disable_web_ui_release_check(datastore)
        && !testing
    {
        remove_installer_marker(&pending);
    }
}

/// Writes the first-run `config.toml`. The installer marker seeds
/// `updates.check = false` here, and is consumed once that value is
/// persisted, so later edits to `config.toml` are never overridden by it.
fn write_first_run_config(config_path: &Path, marker_path: &Path) -> UserConfig {
    // First run records the resolved watchers explicitly so the new
    // file documents what will start. A later full rewrite preserves an
    // absent list instead (see `write_formatted_config`).
    let mut config = UserConfig::default();
    config.autostart.modules_defaulted = false;
    let config = with_installer_update_opt_out(config, marker_path.is_file());
    create_dir_all(config_path.parent().unwrap()).expect("Failed to create config dir");
    write_formatted_config(&config, config_path).expect("Failed to write config file");
    hand_installer_marker_to_web_ui(marker_path);
    config
}

/// Applies the installer marker to a config that already exists (the user
/// unchecked "Check for updates" while upgrading or reinstalling). The opt-out is
/// written into `config.toml` through `toml_edit` (comments and other keys stay)
/// and the marker is consumed, so it is a one-shot instruction: a later hand edit
/// of `check` sticks, and a stale marker cannot re-apply after a config reset.
/// A config that cannot be parsed or written is left untouched and keeps the
/// marker; the opt-out still holds for this run.
fn apply_installer_marker_to_existing_config(
    config_path: &Path,
    marker_path: &Path,
    config: UserConfig,
) -> UserConfig {
    if !marker_path.is_file() {
        return config;
    }
    let config = with_installer_update_opt_out(config, true);
    let persisted = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|source| source.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|mut doc| {
            let updates = doc
                .entry("updates")
                .or_insert_with(toml_edit::table)
                .as_table_like_mut()?;
            updates.insert("check", toml_edit::value(false));
            Some(doc.to_string())
        })
        .map(|edited| config_edit::write_atomic(config_path, edited).is_ok())
        .unwrap_or(false);
    if persisted {
        hand_installer_marker_to_web_ui(marker_path);
    } else {
        warn!(
            "Could not persist the installer update opt-out; keeping the marker for the next start"
        );
    }
    config
}

pub(crate) fn get_config() -> &'static UserConfig {
    CONFIG.get_or_init(|| {
        let config_path = get_config_path();
        let marker_path = config_path.with_file_name(INSTALLER_DISABLE_UPDATE_CHECK);
        if config_path.exists() {
            FIRST_RUN.set(false).expect("Failed to set FIRST_RUN");
            let config = load_existing_config(&config_path, || {
                if !is_daemon_mode() && !is_mini_mode() {
                    let app = get_app_handle();
                    app.dialog()
                        .message("Malformed config file. Using default config.")
                        .kind(MessageDialogKind::Error)
                        .title("Error")
                        .show(|_| {});
                }
            });
            apply_installer_marker_to_existing_config(&config_path, &marker_path, config)
        } else {
            FIRST_RUN.set(true).expect("failed to set FIRST_RUN");
            // Record that the login registration is still due *before* the config
            // file exists. A first start that fails (aw-qt holds the port, app
            // closed during the import) must still count as the first one next
            // time, and the marker may not be lost if only one of the two writes
            // lands. No GUI, no login item to register.
            if !is_daemon_mode() && !is_mini_mode() {
                create_dir_all(config_path.parent().unwrap()).expect("Failed to create config dir");
                autostart::begin_first_run();
            }
            write_first_run_config(&config_path, &marker_path)
        }
    })
}

/// Run without a GUI: start the server and module manager, block until a signal
/// is received, then cleanly stop all modules.
fn run_daemon() {
    let cli_args = get_cli_args();
    let testing = cli_args.testing;

    let config = get_config();
    let port = cli_args
        .port
        .unwrap_or(if testing { 5666 } else { config.port });

    match is_port_available(port) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("{}", server_error::StartupError::port_conflict(port));
            std::process::exit(1);
        }
        Err(error) => {
            eprintln!(
                "{}",
                server_error::StartupError::from_port_check(port, &error)
            );
            std::process::exit(1);
        }
    }

    let mut aw_config = aw_server::config::create_config(&cli_args.profile, None);
    aw_config.port = port;

    let db_path = match aw_server::dirs::db_path(&cli_args.profile) {
        Ok(path) => match path.to_str() {
            Some(s) => s.to_string(),
            None => {
                eprintln!("Error: database path is not valid UTF-8");
                std::process::exit(1);
            }
        },
        Err(_) => {
            eprintln!("Error: failed to get db path");
            std::process::exit(1);
        }
    };
    legacy_import_if_needed(&db_path, &cli_args.profile, testing);
    let datastore = aw_datastore::Datastore::new(
        db_path.clone(),
        may_finish_legacy_import(&cli_args.profile, testing),
    );
    if let Err(failure) = check_datastore(&datastore, &db_path) {
        error!("{failure}");
        eprintln!("{failure}");
        std::process::exit(1);
    }
    apply_installer_opt_out_to_web_ui(&datastore, &get_config_path(), testing);
    let daemon_notify_enabled = read_notify_enabled(&datastore);
    // The tray leaves out its support item once the user says they already support us.
    manager::set_supporter(read_supporter(&datastore));
    let device_id = aw_server::device_id::get_device_id();

    let asset_path_opt = match std::env::var("AW_WEBUI_DIR") {
        Ok(path_str) => {
            let asset_path = PathBuf::from(&path_str);
            if asset_path.exists() {
                info!("Using webui path: {}", path_str);
                Some(asset_path)
            } else {
                panic!("Path set via AW_WEBUI_DIR does not exist");
            }
        }
        Err(_) => {
            info!("Using bundled assets");
            None
        }
    };

    let shutdown_datastore = datastore.clone();
    let server_state = ServerState::new(
        datastore,
        aw_server::endpoints::AssetResolver::new(asset_path_opt),
        device_id,
    );

    log_profile_startup(&cli_args.profile, port);
    info!("Starting aw-tauri in daemon mode on port {port}");

    // Build Tokio runtime first so we can spawn Rocket before starting modules
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build Tokio runtime");

    // Spawn Rocket first so it begins binding the port before watchers start
    // connecting — matches the GUI path ordering (spawn then start_manager)
    let (bound_tx, bound_rx) = mpsc::channel();
    let rocket_handle = rt.spawn(run_server(server_state, aw_config, bound_tx));

    // Start module manager once the server is listening.
    // Pass the CLI-computed port so --testing and --port are respected.
    let manager_state = if wait_for_listening(&bound_rx, LISTEN_TIMEOUT) == ListenWait::Failed {
        manager::idle_manager(port)
    } else {
        manager::start_manager_with_notify(port, daemon_notify_enabled)
    };

    // Wait for server shutdown (Rocket handles SIGINT/SIGTERM cleanly)
    // Use match instead of expect so that stop_modules() always runs —
    // even if the Rocket task panics, we clean up watcher child processes.
    // Track whether the exit was abnormal so we can propagate a non-zero
    // exit code after cleanup — required for systemd/Docker restart policies.
    let exit_error = match rt.block_on(rocket_handle) {
        Ok(Err(e)) => {
            error!("Server exited with error: {:?}", e);
            true
        }
        Err(join_err) => {
            error!("Rocket task panicked: {:?}", join_err);
            true
        }
        Ok(Ok(_)) => {
            info!("Server shutdown cleanly");
            false
        }
    };

    info!("Server stopped, shutting down modules");
    manager_state
        .lock()
        .expect("Failed to lock manager state")
        .stop_modules();

    close_datastore(&shutdown_datastore);

    if exit_error {
        std::process::exit(1);
    }
}

const COULD_NOT_START: &str = "ActivityWatch could not start";

/// How the app ends once the server task has: `Ok` with the exit code after a
/// shutdown somebody asked for, `Err` with a dialog title and the reason if the
/// server failed.
fn server_outcome<T>(
    port: u16,
    ended: Result<Result<T, rocket::Error>, impl std::fmt::Debug + std::fmt::Display>,
) -> Result<i32, (&'static str, server_error::StartupError)> {
    use rocket::{error::ErrorKind, futures::FutureExt};

    let error = match ended {
        Ok(Ok(_)) => {
            info!("Server shut down, exiting");
            return Ok(0);
        }
        Ok(Err(e)) => e,
        Err(join_err) => {
            error!("Rocket task panicked: {join_err:?}");
            let reason = format!("ActivityWatch server stopped unexpectedly: {join_err}");
            return Err(("ActivityWatch Error", reason.into()));
        }
    };
    error!("Server exited with error: {error:?}");
    // Rocket reports every error after launch as `Shutdown`, also when a requested
    // shutdown only ran out of time with a connection still busy. Waiting for a
    // click then would hold up a logout.
    let title = match error.kind() {
        ErrorKind::Shutdown(server, _) if server.shutdown().now_or_never().is_some() => {
            return Ok(1);
        }
        ErrorKind::Shutdown(..) => "ActivityWatch Error",
        _ => COULD_NOT_START,
    };
    Err((title, server_error::StartupError::from_launch(port, &error)))
}

/// Show why the server failed in a dialog, and exit once it is dismissed.
///
/// Not a notification: somebody who just started the app must see the reason, and
/// a notification can be missed or switched off.
fn show_server_error(app: &AppHandle, title: &str, failure: server_error::StartupError) {
    error!("{failure}");
    let app = app.clone();
    app.clone()
        .dialog()
        .message(dialog_text(failure.to_string()))
        .kind(MessageDialogKind::Error)
        .title(title)
        .show(move |_| app.exit(1));
}

/// Prepare the aw-server state, config, and dashboard URL.
/// Shared by mini mode and the Tauri GUI mode.
pub(crate) fn prepare_aw_server(
    user_config: &UserConfig,
    cli_args: &CliArgs,
) -> Result<(Url, ServerState, AWConfig, String), server_error::StartupError> {
    let testing = cli_args.testing;

    // Port priority: CLI flag > testing default (5666) > config file
    let port = cli_args
        .port
        .unwrap_or(if testing { 5666 } else { user_config.port });

    // Check port availability before opening the datastore — opening the SQLite
    // store acquires a lock, so bail on a busy port first (matches run_daemon's order).
    if !is_port_available(port)
        .map_err(|e| server_error::StartupError::from_port_check(port, &e))?
    {
        return Err(server_error::StartupError::port_conflict(port));
    }

    let mut aw_config = aw_server::config::create_config(&cli_args.profile, None);
    aw_config.port = port;

    let db_path = aw_server::dirs::db_path(&cli_args.profile)
        .map_err(|_| "Failed to get db path".to_string())?
        .to_str()
        .ok_or_else(|| "Database path is not valid UTF-8".to_string())?
        .to_string();
    legacy_import_if_needed(&db_path, &cli_args.profile, testing);
    let device_id = aw_server::device_id::get_device_id();

    let webui_var = std::env::var("AW_WEBUI_DIR");

    let asset_path_opt = if let Ok(path_str) = &webui_var {
        let asset_path = PathBuf::from(path_str);
        if asset_path.exists() {
            info!("Using webui path: {}", path_str);
            Some(asset_path)
        } else {
            return Err("Path set via env var AW_WEBUI_DIR does not exist"
                .to_string()
                .into());
        }
    } else {
        info!("Using bundled assets");
        None
    };

    let datastore = aw_datastore::Datastore::new(
        db_path.clone(),
        may_finish_legacy_import(&cli_args.profile, testing),
    );
    check_datastore(&datastore, &db_path)?;
    apply_installer_opt_out_to_web_ui(&datastore, &get_config_path(), testing);
    let server_state = ServerState::new(
        datastore,
        aw_server::endpoints::AssetResolver::new(asset_path_opt),
        device_id,
    );
    log_profile_startup(&cli_args.profile, port);
    let dashboard_api_key = aw_config
        .auth
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty());
    if dashboard_api_key.is_some() {
        info!("Bootstrapping aw-webui API token into dashboard URL");
    }
    let dashboard_url = build_dashboard_url(&aw_config.address, port, dashboard_api_key);
    Ok((dashboard_url, server_state, aw_config, db_path))
}

/// Run the server, reporting on `bound` once it is actually listening.
///
/// `prepare_aw_server` only checks that the port is free, and it can spend a long
/// time importing data before this runs, so aw-qt may take the port in between.
/// `ignite` does not bind either — Rocket binds inside `launch`, and only reaches
/// `on_liftoff` once the listener is bound. That is the first moment a start can
/// be called successful, so the signal comes from there.
#[allow(clippy::result_large_err)] // the type is Rocket's, and this runs once
async fn run_server(
    server_state: ServerState,
    aw_config: AWConfig,
    bound: mpsc::Sender<()>,
) -> Result<(), rocket::Error> {
    // A fairing closure must be `Sync`, and `mpsc::Sender` is not, hence the lock.
    let bound = std::sync::Arc::new(Mutex::new(bound));
    let rocket = build_rocket(server_state, aw_config).attach(rocket::fairing::AdHoc::on_liftoff(
        "server is listening",
        move |_rocket| {
            let bound = bound.clone();
            Box::pin(async move {
                if let Ok(tx) = bound.lock() {
                    let _ = tx.send(());
                }
            })
        },
    ));
    rocket.launch().await.map(|_| ())
}

/// How long startup waits for the server to listen before it goes on without knowing.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Result of waiting for the server to bind its listener.
#[derive(Debug, PartialEq, Eq)]
enum ListenWait {
    Listening,
    Failed,
    TimedOut,
}

/// Whether the server got as far as listening on its port.
fn wait_for_listening(bound: &mpsc::Receiver<()>, timeout: Duration) -> ListenWait {
    match bound.recv_timeout(timeout) {
        Ok(()) => ListenWait::Listening,
        // Bind failed: leave the login item alone and keep the first-run marker.
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            error!("Server exited before it started listening");
            ListenWait::Failed
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            warn!("Server did not start listening within {timeout:?}");
            ListenWait::TimedOut
        }
    }
}

/// Permissions for a dashboard at the server's own address. The bundled
/// `remote-external-links` capability covers only `127.0.0.1`, and a wildcard
/// host there would give the same commands to every other server.
fn dashboard_capability(dashboard_url: &Url) -> Option<String> {
    let host = dashboard_url.host_str()?;
    if host == "127.0.0.1" {
        return None;
    }
    let mut capability: serde_json::Value =
        serde_json::from_str(include_str!("../capabilities/remote-external-links.json"))
            .expect("the bundled capability is valid JSON");
    let port = dashboard_url.port_or_known_default()?;
    // A bare colon starts a named group in a URL pattern.
    let host = host.replace(':', "\\:");
    capability["identifier"] = "remote-external-links-own-address".into();
    capability["remote"]["urls"] = serde_json::json!([format!("http://{host}:{port}/*")]);
    Some(capability.to_string())
}

/// What the main window loads. If our server failed to start, another program may
/// have the port: it must not get the dashboard URL, which can carry the API key,
/// nor show its page in our window. The app then only explains itself and exits.
fn main_window_url(listen_wait: &ListenWait, dashboard_url: Url) -> Url {
    match listen_wait {
        ListenWait::Failed => Url::parse("about:blank").expect("about:blank is a valid URL"),
        ListenWait::Listening | ListenWait::TimedOut => dashboard_url,
    }
}

/// Run the lightweight mini mode: tray + server, no Tauri WebView.
pub fn run_mini() {
    MINI_MODE.set(true).expect("MINI_MODE already set");
    mini::run();
}

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[tauri::command]
fn open_external(url: String) {
    open_external_with(&url, |url| {
        if let Err(e) = host_env::open_detached(url) {
            warn!("Failed to open URL in browser: {}", e);
        }
    });
}

/// Longest text `show_message` displays, in characters.
const MESSAGE_MAX_CHARS: usize = 4000;

/// The page's `window.alert`. The dialog plugin's own replacement (`plugin:dialog|message`)
/// is not granted to the page: rfd 0.17 hands its text to GTK as a printf format string,
/// so a page-chosen `%n` crashes the app. This command goes through `dialog_text` like
/// every other dialog.
#[tauri::command]
fn show_message(text: String, app: tauri::AppHandle) {
    app.dialog()
        .message(message_text(&text))
        .title("ActivityWatch")
        .show(|_| {});
}

/// The text of a page message: bounded in length, safe for the dialog.
fn message_text(text: &str) -> String {
    let text: String = text.chars().take(MESSAGE_MAX_CHARS).collect();
    dialog_text(text)
}

/// The Rust opener API does not apply the plugin's scope. Validate before the
/// handoff and pass exactly the parsed URL to the OS, including normalization.
fn open_external_with(url: &str, opener: impl FnOnce(&str)) {
    let parsed = match Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https" | "mailto") => parsed,
        _ => {
            warn!("Refusing to open non-web URL with the OS opener: {}", url);
            return;
        }
    };
    info!("Opening external URL in browser: {}", parsed);
    opener(parsed.as_str());
}

/// The updater for `channel`: the build's configured feed, or the beta feed
/// when a standard build opts in (see `update_channel`).
fn build_updater(
    handle: &AppHandle,
    channel: update_channel::UpdateChannel,
) -> tauri_plugin_updater::Result<tauri_plugin_updater::Updater> {
    let configured: Vec<tauri::Url> = handle
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|c| c.get("endpoints"))
        .and_then(|e| serde_json::from_value(e.clone()).ok())
        .unwrap_or_default();
    let mut builder = handle
        .updater_builder()
        .version_comparator(|current, release| {
            update_channel::is_newer(&current, &release.version)
        });
    match update_channel::endpoint_override(&configured, channel) {
        Some(endpoints) => {
            info!("Using beta update feed: {}", endpoints[0]);
            builder = builder.endpoints(endpoints)?;
        }
        None if channel == update_channel::UpdateChannel::Beta => {
            info!("Beta channel ignored: this build has its own update feed");
        }
        None => {}
    }
    builder.build()
}

/// Downloads and installs an update, showing a progress dialog.
/// Logs progress in 10% increments (rather than on every chunk) to avoid
/// flooding the log file. Does **not** restart automatically — the user must
/// click "Restart Now" in the progress dialog after install succeeds.
async fn download_and_install_update(handle: AppHandle, update: tauri_plugin_updater::Update) {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    let update_version = update.version.clone();
    let progress_window = updater_ui::show_progress_window(&handle, &update_version);

    let downloaded = AtomicUsize::new(0);
    let last_logged_percent = AtomicU64::new(u64::MAX);
    let last_ui_percent = AtomicU64::new(u64::MAX);
    let last_status_bytes = AtomicUsize::new(0);
    let window_for_progress = progress_window.clone();

    let install_result = update
        .download_and_install(
            move |chunk_length, total_length| {
                let current = downloaded.fetch_add(chunk_length, Ordering::Relaxed) + chunk_length;
                if let Some(total) = total_length {
                    let percent = (current as f64 / total as f64) * 100.0;
                    let bucket = (percent as u64).min(100) / 10 * 10;
                    let last = last_logged_percent.swap(bucket, Ordering::Relaxed);
                    if last == u64::MAX || bucket > last {
                        info!("Update progress: {}/{} bytes ({}%)", current, total, bucket);
                    }

                    // Update the dialog roughly once per percent to keep UI responsive
                    // without flooding eval calls on tiny chunks.
                    let ui_bucket = (percent as u64).min(100);
                    let last_ui = last_ui_percent.swap(ui_bucket, Ordering::Relaxed);
                    if last_ui == u64::MAX || ui_bucket > last_ui {
                        if let Some(ref window) = window_for_progress {
                            updater_ui::set_progress(window, percent, current, Some(total));
                        }
                    }
                } else if let Some(ref window) = window_for_progress {
                    // Unknown total size — keep indeterminate bar; refresh status every ~256 KiB.
                    let last = last_status_bytes.load(Ordering::Relaxed);
                    if current == chunk_length || current.saturating_sub(last) >= 256 * 1024 {
                        last_status_bytes.store(current, Ordering::Relaxed);
                        updater_ui::set_status(
                            window,
                            &format!("Downloading… {} bytes", current),
                            None,
                        );
                    }
                }
            },
            {
                let window_for_done = progress_window.clone();
                let version_for_done = update_version.clone();
                move || {
                    info!(
                        "Update download finished. Installing update v{}...",
                        version_for_done
                    );
                    if let Some(ref window) = window_for_done {
                        updater_ui::set_installing(window);
                    }
                }
            },
        )
        .await;

    match install_result {
        Ok(()) => {
            info!(
                "Update v{} installed. Waiting for user to restart.",
                update_version
            );
            if let Some(ref window) = progress_window {
                updater_ui::set_ready(window);
            } else {
                // Fallback if the progress window could not be created.
                let app = handle.clone();
                handle
                    .dialog()
                    .message(format!(
                        "Update v{} has been installed.\n\nRestart ActivityWatch now to apply it?",
                        update_version
                    ))
                    .title("Update Ready")
                    .show(move |confirmed| {
                        if confirmed {
                            info!("User confirmed restart after update install.");
                            restart_app(app);
                        } else {
                            info!("User deferred restart after update install.");
                        }
                    });
            }
        }
        Err(e) => {
            warn!("Failed to install update: {}", e);
            if let Some(ref window) = progress_window {
                updater_ui::set_error(window, &format!("Update failed: {}", e));
            } else {
                handle
                    .dialog()
                    .message(dialog_text(format!("Failed to install update:\n\n{}", e)))
                    .kind(MessageDialogKind::Error)
                    .title("Update Failed")
                    .show(|_| {});
            }
        }
    }
}

/// Returns true if the user has opted out of update checks via
/// `AW_DISABLE_AUTO_UPDATE` (truthy values: 1, true, yes, on).
fn updates_disabled_via_env() -> bool {
    env::var("AW_DISABLE_AUTO_UPDATE")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

struct RestartState {
    manager: std::sync::Arc<Mutex<manager::ManagerState>>,
    datastore: aw_datastore::Datastore,
}

fn restart_with_shutdown(
    datastore: &aw_datastore::Datastore,
    stop_modules: impl FnOnce() + Send + 'static,
    restart: impl FnOnce() + Send + 'static,
) {
    let datastore = datastore.clone();
    // A module warning can hold the manager lock while waiting for the UI thread
    // to create its window. Never wait for that lock (or SQLite) on the UI thread.
    thread::spawn(move || {
        stop_modules();
        close_datastore(&datastore);
        restart();
    });
}

#[tauri::command]
fn restart_app(app: AppHandle) {
    info!("Restart requested after update install.");
    let state = app.state::<RestartState>();
    let manager = state.manager.clone();
    restart_with_shutdown(
        &state.datastore,
        move || {
            manager
                .lock()
                .expect("Failed to acquire manager_state lock")
                .stop_modules();
        },
        {
            let app = app.clone();
            move || app.restart()
        },
    );
}

#[tauri::command]
fn close_update_progress(app: AppHandle) {
    info!("Closing update progress dialog without restarting.");
    updater_ui::close_progress_window(&app);
}

/// Whether the app is registered to start at login, according to the OS.
#[tauri::command]
fn get_autostart_enabled(app: AppHandle) -> Result<bool, String> {
    autostart::is_registered(&app)
}

/// Registers or unregisters the app for autostart and persists the choice to
/// the config file. Returns the state read back from the OS.
#[tauri::command]
fn set_autostart_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let actual = autostart::set_enabled(&app, enabled)?;
    autostart::sync_menu_item(actual);
    Ok(actual)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Apply the bundle identity before GUI, mini or headless server startup.
    if let Some(version) = release_version::bundle_version() {
        aw_server::version::set_version_override(version);
    }

    // Rotate log if needed (before initializing logging)
    if let Err(e) = logging::rotate_log_if_needed() {
        eprintln!("Failed to rotate log: {}", e);
    }

    let cli_args = get_cli_args();

    // Set verbose env var before logging init so it picks it up
    if cli_args.verbose {
        std::env::set_var("AW_DEBUG", "1");
    }
    manager::bypass_proxy_for_local_server();

    // Initialize logging
    if let Err(e) = logging::setup_logging() {
        // Can't use log here since logging isn't initialized yet
        eprintln!("Failed to initialize logging: {}", e);
    }
    webkit_env::log_applied();

    // Portable builds have no shortcut to give toasts a name; without one Windows drops
    // them silently. Daemon and mini mode start aw-notify too, and return before the
    // Tauri setup below, so register here rather than in `.setup()`.
    toast_identity::ensure_registered();

    if cli_args.daemon {
        DAEMON_MODE.set(true).expect("DAEMON_MODE already set");
        run_daemon();
        return;
    }

    if cli_args.mini {
        run_mini();
        return;
    }

    #[cfg(target_os = "linux")]
    warn_before_second_launch(&cli_args.profile);

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin({
            // AppleScript login items silently drop extra arguments; LaunchAgent
            // writes a plist with ProgramArguments so --profile survives relogin.
            let mut builder = tauri_plugin_autostart::Builder::new();
            if let Some(app_name) = profile::autostart_app_name(&cli_args.profile) {
                builder = builder
                    .app_name(app_name)
                    .args(["--profile", cli_args.profile.as_str()]);
            }
            #[cfg(target_os = "macos")]
            {
                builder = builder.macos_launcher(if profile::is_default(&cli_args.profile) {
                    MacosLauncher::AppleScript
                } else {
                    MacosLauncher::LaunchAgent
                });
            }
            builder.build()
        })
        .plugin(single_instance_plugin(&cli_args.profile))
        // Serve the module-alert HTML with a valid Origin for the webview.
        .register_uri_scheme_protocol(module_alert_ui::URI_SCHEME, |_ctx, _request| {
            tauri::http::Response::builder()
                .status(200)
                .header("Content-Type", "text/html; charset=utf-8")
                .body(module_alert_ui::ALERT_HTML.as_bytes().to_vec())
                .unwrap()
        })
        // Serve the update progress HTML with a valid Origin so IPC invoke works
        // (data: URLs fail with "Origin header is not a valid url").
        .register_uri_scheme_protocol(updater_ui::URI_SCHEME, |_ctx, _request| {
            tauri::http::Response::builder()
                .status(200)
                .header("Content-Type", "text/html; charset=utf-8")
                .body(updater_ui::PROGRESS_HTML.as_bytes().to_vec())
                .unwrap()
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            {
                //TODO: Some of this setup could run concurrently. Could slash a few 100ms in startup?
                init_app_handle(app.handle().clone());
                let user_config = get_config();

                let (dashboard_url, server_state, aw_config, _) =
                    match prepare_aw_server(user_config, cli_args) {
                        Ok(server) => server,
                        Err(message) => {
                            // Exit only once the dialog is dismissed. Panicking here killed
                            // the process before the dialog ever appeared.
                            show_server_error(
                                app.handle(),
                                COULD_NOT_START,
                                message,
                            );
                            return Ok(());
                        }
                    };
                // Keep a handle to the server worker for startup and tray settings.
                // A missing key / invalid JSON / any error → false so
                // aw-notify never autostarts unless the user explicitly enables it.
                let notify_datastore = server_state.datastore.clone();
                let notify_enabled = read_notify_enabled(&notify_datastore);
                // Seed the tray's support-item visibility before the first menu build.
                manager::set_supporter(read_supporter(&notify_datastore));
                // Capture port before aw_config is moved into build_rocket so the
                // manager uses the CLI-computed port (--port / --testing) rather
                // than the raw config-file default from get_config().port.
                let server_port = aw_config.port;
                // Register for login only once the server is listening. `prepare_aw_server`
                // only checked that the port was free, and it can spend minutes importing,
                // so aw-qt can take the port in between (see `run_server`). A slow bind
                // past 30 s still repairs an existing login path (moved AppImage) before
                // the tray is built; first-run registration waits for the next start so
                // a late sync cannot override a tray toggle against the startup config
                // snapshot.
                let (bound_tx, bound_rx) = mpsc::channel();
                let rocket_handle =
                    tauri::async_runtime::spawn(run_server(server_state, aw_config, bound_tx));
                let listen_wait = wait_for_listening(&bound_rx, LISTEN_TIMEOUT);
                match listen_wait {
                    ListenWait::Listening => autostart::sync_from_config(app.handle()),
                    ListenWait::Failed => {}
                    ListenWait::TimedOut => autostart::refresh_if_registered(app.handle()),
                }
                // Create main window programmatically to attach initialization script.
                // The script intercepts clicks on external links and opens them in the system
                // browser via the open_external Tauri command. This approach works reliably for
                // SPA-generated links where on_navigation (which only fires for top-level
                // webview navigations) would miss JS-driven internal route changes.
                let download_destinations = Mutex::new(downloads::Destinations::default());
                // Compare effective ports: HTTP and HTTPS both omit their default
                // port from URL.port, but those defaults are different services.
                let dashboard_host = dashboard_url.host_str().unwrap_or_default().to_string();
                if let Some(capability) = dashboard_capability(&dashboard_url) {
                    app.add_capability(capability)?;
                }
                let dashboard_port = dashboard_url
                    .port_or_known_default()
                    .expect("Dashboard HTTP URL must have a port")
                    .to_string();
                let _main_window = WebviewWindowBuilder::new(
                    app,
                    "main",
                    tauri::WebviewUrl::External(main_window_url(&listen_wait, dashboard_url)),
                )
                .title(profile::window_title(&cli_args.profile))
                .inner_size(800.0, 600.0)
                .zoom_hotkeys_enabled(true)
                .visible(false)
                .on_download(move |webview, event| {
                    match event {
                        tauri::webview::DownloadEvent::Requested { destination, .. } => {
                            // Without ~/.config/user-dirs.dirs (Linux without xdg-user-dirs)
                            // no download folder is known: save to ~/Downloads.
                            let paths = webview.app_handle().path();
                            let resolved = paths.download_dir()
                                .or_else(|_| paths.home_dir().map(|home| home.join("Downloads")))
                                .map_err(|error| error.to_string())
                                .and_then(|dir| download_destinations.lock()
                                    .map_err(|_| "Download destination tracking unavailable".to_string())?
                                    .destination(&dir, destination));
                            match resolved {
                                Ok(path) => {
                                    info!("Saving download to {}", path.display());
                                    *destination = path;
                                    true
                                }
                                Err(error) => {
                                    warn!("Cannot save download: {error}");
                                    webview.app_handle().dialog()
                                        .message(dialog_text(format!("Cannot save export to Downloads: {error}")))
                                        .kind(MessageDialogKind::Error)
                                        .title("Export failed")
                                        .show(|_| {});
                                    false
                                }
                            }
                        }
                        tauri::webview::DownloadEvent::Finished { path, success, .. } => {
                            info!("Download finished: success={success} path={path:?}");
                            if success && downloads::is_empty(path.as_deref()) {
                                warn!("The downloaded file is empty");
                                webview.app_handle().dialog()
                                    .message("The exported file is empty: your data was not saved. The server could not finish the export; the reason is in the log (tray menu, \"Open log folder\").")
                                    .kind(MessageDialogKind::Error)
                                    .title("Export failed")
                                    .show(|_| {});
                            } else if let Some(message) = export_saved_dialog_text(success, path.as_deref()) {
                                webview.app_handle().dialog()
                                    .message(message)
                                    .kind(MessageDialogKind::Info)
                                    .title("Export saved")
                                    .show(|_| {});
                            } else if !success {
                                webview.app_handle().dialog()
                                    .message("The native downloader reported a failure. A complete backup could not be confirmed. Check Downloads and available disk space before retrying.")
                                    .kind(MessageDialogKind::Error)
                                    .title("Export failed")
                                    .show(|_| {});
                            }
                            true
                        }
                        _ => true,
                    }
                })
                .initialization_script(
                    r#"
                    document.addEventListener('click', function(e) {
                        var el = e.target;
                        while (el && el.tagName !== 'A') { el = el.parentElement; }
                        if (!el || !el.href) { return; }
                        // Blob exports belong to the webview's native download handler,
                        // not the OS URL opener (which cannot resolve webview blob URLs).
                        if (el.href.startsWith('blob:') && el.hasAttribute('download')) { return; }
                        // javascript: pseudo-links are not real navigation targets; let
                        // the page's own handlers run instead of handing them to the OS opener.
                        if (el.protocol === 'javascript:') { return; }
                        // Only the dashboard's own host and port stay here, not localhost,
                        // which can be another program (see build_dashboard_url). Parsed
                        // hosts, not a URL prefix: localhost.example.com and
                        // localhost@evil.example are external. Parsed port too: no other
                        // local service is reachable from a dashboard link, so a stray
                        // http://localhost:9999/ belongs in the browser.
                        var effectivePort = el.port || (el.protocol === 'https:' ? '443' : '80');
                        var localHttp = (el.protocol === 'http:' || el.protocol === 'https:') &&
                            el.hostname === '__AW_DASHBOARD_HOST__' &&
                            effectivePort === '__AW_DASHBOARD_PORT__';
                        if (!localHttp && el.protocol !== 'tauri:' && el.protocol !== 'about:') {
                            e.preventDefault();
                            e.stopPropagation();
                            window.__TAURI_INTERNALS__.invoke('open_external', { url: el.href });
                        }
                    }, true);
                    // The dialog plugin's alert needs a permission the page does not
                    // have (see show_message). Messages go through our own command.
                    window.alert = function(message) {
                        window.__TAURI_INTERNALS__.invoke('show_message', { text: String(message) });
                    };
                    "#
                    .replace("__AW_DASHBOARD_PORT__", &dashboard_port)
                    .replace("__AW_DASHBOARD_HOST__", &dashboard_host),
                )
                .build()
                .expect("Failed to create main window");
                let manager_state = if listen_wait == ListenWait::Failed {
                    manager::idle_manager(server_port)
                } else {
                    manager::start_manager_with_notify(server_port, notify_enabled)
                };
                app.manage(RestartState {
                    manager: manager_state.clone(),
                    datastore: notify_datastore.clone(),
                });

                // Rocket handles SIGINT/SIGTERM (and SIGHUP on Unix) by shutting the server down.
                // Nothing else would end the app then, so stop the modules and exit with it.
                let server_manager_state = manager_state.clone();
                let server_app = app.handle().clone();
                let shutdown_datastore = notify_datastore.clone();
                tauri::async_runtime::spawn(async move {
                    let outcome = server_outcome(server_port, rocket_handle.await);
                    if let Ok(mut state) = server_manager_state.lock() {
                        state.stop_modules();
                    }
                    close_datastore(&shutdown_datastore);
                    match outcome {
                        Ok(code) => server_app.exit(code),
                        // Any failure, not only a taken port: the app must not
                        // vanish without a word.
                        Err((title, failure)) => show_server_error(&server_app, title, failure),
                    }
                });

                let open = MenuItem::with_id(app, "open", "Open Dashboard", true, None::<&str>)
                    .expect("Failed to create open menu item");
                let quit = MenuItem::with_id(app, "quit", "Quit ActivityWatch", true, None::<&str>)
                    .expect("Failed to create quit menu item");
                let autostart_item = autostart::build_menu_item(app.handle());

                // Placeholder tray menu, replaced by manager::build_tray_menu once
                // modules are discovered. Kept in sync with it so the toggle is
                // available even if no modules are ever found.
                let menu = Menu::with_items(app, &[&open, &autostart_item, &quit])
                    .expect("Failed to create tray menu");

                #[cfg(not(target_os = "windows"))]
                let tray_builder = TrayIconBuilder::new()
                    .icon(
                        app.default_window_icon()
                            .expect("Failed to get window icon")
                            .clone(),
                    )
                    .menu(&menu)
                    .show_menu_on_left_click(true)
                    .tooltip(profile::tray_tooltip(&cli_args.profile));

                #[cfg(target_os = "windows")]
                let tray_builder = TrayIconBuilder::new()
                    .icon(
                        app.default_window_icon()
                            .expect("Failed to get window icon")
                            .clone(),
                    )
                    .menu(&menu)
                    .show_menu_on_left_click(true)
                    .tooltip(profile::tray_tooltip(&cli_args.profile));
                let tray = tray_builder.build(app).expect("Failed to create tray");

                init_tray_id(tray.id().clone());
                app.on_menu_event(move |app, event| {
                    if event.id().0 == "open" {
                        trace!("system tray received a open click");
                        let windows = app.webview_windows();
                        let window = windows.get("main").expect("Main window not found");
                        window.show().expect("Failed to show window");
                        window.set_focus().expect("Failed to focus window");
                    } else if event.id().0 == "quit" {
                        trace!("quit clicked!");
                        let mut state = manager_state
                            .lock()
                            .expect("Failed to acquire manager_state lock");
                        state.stop_modules();
                        drop(state);
                        close_datastore(&notify_datastore);
                        app.exit(0);
                    } else if event.id().0 == "config_folder" {
                        let config_path = get_config_path();
                        let config_dir = config_path.parent().unwrap_or(&config_path);
                        if let Err(e) = app.opener().reveal_item_in_dir(config_dir) {
                            warn!("Failed to open config folder: {e}");
                        }
                    } else if event.id().0 == "log_folder" {
                        match logging::get_log_path() {
                            Ok(log_path) => {
                                let log_dir = log_path.parent().unwrap_or(&log_path);
                                if let Err(e) = app.opener().reveal_item_in_dir(log_dir) {
                                    eprintln!("Failed to open log folder: {e}");
                                }
                            }
                            Err(e) => eprintln!("Failed to get log folder: {e}"),
                        }
                    } else if event.id().0 == manager::SUPPORT_ID {
                        if let Err(e) = host_env::open_detached(manager::SUPPORT_URL) {
                            warn!("Failed to open support page: {}", e);
                        }
                    } else if event.id().0 == autostart::MENU_ID {
                        autostart::handle_menu_click(app);
                    } else if event.id().0 == manager::NOTIFY_TOGGLE_ID {
                        let mut state = manager_state
                            .lock()
                            .expect("Failed to acquire manager_state lock");
                        let now_enabled = !state.is_notify_enabled();
                        if write_notify_enabled(&notify_datastore, now_enabled) {
                            state.set_notify_enabled(now_enabled);
                        } else {
                            error!("Notify toggle aborted: datastore write failed; state unchanged");
                        }
                    } else {
                        // Modules menu clicks
                        manager::handle_module_menu_click(
                            &manager_state,
                            &notify_datastore,
                            &event.id().0,
                        );
                    }
                });
                if user_config.autostart.enabled && !user_config.autostart.minimized {
                    if let Some(window) = app.webview_windows().get("main") {
                        window.show().expect("Failed to show main window");
                    }
                }
            }

            handle_first_run();
            listen_for_lockfile();

            // Check for updates in the background
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                if updates_disabled_via_env() {
                    info!("Update check disabled via AW_DISABLE_AUTO_UPDATE");
                    return;
                }
                if !get_config().updates.check {
                    info!("Update check disabled via [updates] check = false");
                    return;
                }
                info!("Checking for updates...");
                info!(
                    "Autoupdate configuration: auto_download = {}",
                    get_config().updates.auto_download
                );
                let channel = get_config().updates.channel;
                info!("Update channel: {}", channel.as_str());
                match build_updater(&handle, channel) {
                    Ok(updater) => match updater.check().await {
                        Ok(Some(update)) => {
                            let auto_download = get_config().updates.auto_download;
                            if auto_download {
                                info!(
                                    "Update available: {}. Downloading and installing automatically...",
                                    update.version
                                );
                                let handle2 = handle.clone();
                                info!("Sending update notification for v{}...", update.version);
                                match handle2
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
                                tauri::async_runtime::spawn(download_and_install_update(
                                    handle2, update,
                                ));
                            } else {
                                info!(
                                    "Update available: {}. Prompting user via dialog...",
                                    update.version
                                );
                                let app_handle = handle.clone();
                                let body =
                                    update_prompt_body(&update.version, update.body.as_deref());
                                app_handle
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
                                            let handle2 = handle.clone();
                                            let update2 = update.clone();
                                            tauri::async_runtime::spawn(
                                                download_and_install_update(handle2, update2),
                                            );
                                        } else {
                                            info!(
                                                "User declined download of update v{}.",
                                                update.version
                                            );
                                        }
                                    });
                            }
                        }
                        Ok(None) => info!("App is up to date."),
                        Err(e) => warn!("Failed to check for updates: {}", e),
                    },
                    Err(e) => warn!("Failed to get updater: {}", e),
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = &event {
                    api.prevent_close();
                    window.hide().expect("Failed to hide main window");
                }
            }
        })
        .plugin(tauri_plugin_shell::init())
        .invoke_handler(tauri::generate_handler![
            greet,
            open_external,
            show_message,
            restart_app,
            close_update_progress,
            get_autostart_enabled,
            set_autostart_enabled
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::{
        already_running_message, apply_installer_marker_to_existing_config, build_dashboard_url,
        default_linux_modules, export_saved_dialog_text, load_existing_config, message_text,
        open_external_with, parse_config_bytes, rejected_launch_message, run_server,
        server_outcome, update_prompt_body, wait_for_listening, with_installer_update_opt_out,
        write_first_run_config, AWConfig, ListenWait, ServerState, UserConfig,
    };
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn installer_opt_out_marker_disables_update_check_without_touching_other_fields() {
        let on = UserConfig::default();
        assert!(on.updates.check);
        let off = with_installer_update_opt_out(on.clone(), true);
        assert!(!off.updates.check);
        assert_eq!(off.updates.auto_download, on.updates.auto_download);
        assert_eq!(off.port, on.port);
        let kept = with_installer_update_opt_out(on.clone(), false);
        assert!(kept.updates.check);
    }

    fn marker_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aw-tauri-marker-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn first_run_with_marker_writes_check_false_and_consumes_marker() {
        let dir = marker_test_dir("present");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(&marker, "").unwrap();

        let config = write_first_run_config(&config_path, &marker);

        assert!(!config.updates.check);
        assert!(!marker.exists(), "marker must be consumed once persisted");
        let reloaded = load_existing_config(&config_path, || panic!("config must parse"));
        assert!(
            !reloaded.updates.check,
            "opt-out must be persisted in config.toml"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn web_ui_release_check(ds: &aw_datastore::Datastore) -> Option<serde_json::Value> {
        let stored = ds.get_key_value("settings.newReleaseCheckData").ok()?;
        Some(serde_json::from_str(&stored).unwrap())
    }

    #[test]
    fn installer_opt_out_reaches_the_web_ui_once_even_after_a_failed_start() {
        let dir = marker_test_dir("web-ui");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(&marker, "").unwrap();

        // The first start writes the config, then fails before opening the database.
        write_first_run_config(&config_path, &marker);
        // The next one finds the config, with checks switched on again by hand.
        let edited = std::fs::read_to_string(&config_path)
            .unwrap()
            .replace("check = false", "check = true");
        std::fs::write(&config_path, edited).unwrap();
        let loaded = load_existing_config(&config_path, || panic!("config must parse"));
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);
        assert!(config.updates.check, "the config half applies only once");

        // A `--testing` start has another database and leaves the marker in place.
        let testing_ds = aw_datastore::Datastore::new_in_memory(false);
        super::apply_installer_opt_out_to_web_ui(&testing_ds, &config_path, true);
        assert_eq!(
            web_ui_release_check(&testing_ds),
            Some(serde_json::json!({"isEnabled": false}))
        );
        testing_ds.close();

        let ds = aw_datastore::Datastore::new_in_memory(false);
        ds.set_key_value(
            "settings.newReleaseCheckData",
            r#"{"isEnabled":true,"timesChecked":3}"#,
        )
        .unwrap();
        super::apply_installer_opt_out_to_web_ui(&ds, &config_path, false);
        assert_eq!(
            web_ui_release_check(&ds),
            Some(serde_json::json!({"isEnabled": false, "timesChecked": 3}))
        );

        // Switched on again in the web UI: later starts leave it alone.
        ds.set_key_value("settings.newReleaseCheckData", r#"{"isEnabled":true}"#)
            .unwrap();
        super::apply_installer_opt_out_to_web_ui(&ds, &config_path, false);
        assert_eq!(
            web_ui_release_check(&ds),
            Some(serde_json::json!({"isEnabled": true}))
        );
        ds.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_ui_release_check_is_untouched_without_an_installer_opt_out() {
        let dir = marker_test_dir("web-ui-absent");
        let config_path = dir.join("config.toml");
        write_first_run_config(
            &config_path,
            &dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK),
        );
        let ds = aw_datastore::Datastore::new_in_memory(false);
        super::apply_installer_opt_out_to_web_ui(&ds, &config_path, false);
        assert_eq!(web_ui_release_check(&ds), None);
        ds.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn web_ui_opt_out_holds_while_the_config_cannot_be_updated() {
        let dir = marker_test_dir("web-ui-bad-config");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(&config_path, "port = [broken").unwrap();
        std::fs::write(&marker, "").unwrap();
        let loaded = load_existing_config(&config_path, || {});
        apply_installer_marker_to_existing_config(&config_path, &marker, loaded);

        let ds = aw_datastore::Datastore::new_in_memory(false);
        super::apply_installer_opt_out_to_web_ui(&ds, &config_path, false);
        assert_eq!(
            web_ui_release_check(&ds),
            Some(serde_json::json!({"isEnabled": false}))
        );
        assert!(marker.exists(), "the config half is still due");
        ds.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_run_without_marker_keeps_update_check_on() {
        let dir = marker_test_dir("absent");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);

        let config = write_first_run_config(&config_path, &marker);

        assert!(config.updates.check);
        let reloaded = load_existing_config(&config_path, || panic!("config must parse"));
        assert!(reloaded.updates.check);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_config_gets_marker_persisted_once_then_hand_edit_sticks() {
        let dir = marker_test_dir("existing");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(
            &config_path,
            "# my notes\nport = 5601\ndiscovery_paths = []\n\n[autostart]\nenabled = true\nminimized = false\n\n[updates]\ncheck = true\n",
        )
        .unwrap();
        // Upgrade or reinstall over an existing install, user opted out.
        std::fs::write(&marker, "").unwrap();

        let loaded = load_existing_config(&config_path, || panic!("config must parse"));
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);

        assert!(!config.updates.check);
        assert!(!marker.exists(), "marker must be consumed once persisted");
        let on_disk = std::fs::read_to_string(&config_path).unwrap();
        assert!(on_disk.contains("# my notes"), "{on_disk}");
        assert!(on_disk.contains("check = false"), "{on_disk}");

        // The user re-enables checks by hand; with the marker gone it sticks.
        std::fs::write(
            &config_path,
            on_disk.replace("check = false", "check = true"),
        )
        .unwrap();
        let loaded = load_existing_config(&config_path, || panic!("config must parse"));
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);
        assert!(config.updates.check);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_config_without_updates_table_gets_one() {
        let dir = marker_test_dir("no-updates-table");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(
            &config_path,
            "port = 5601\ndiscovery_paths = []\n\n[autostart]\nenabled = true\nminimized = false\n",
        )
        .unwrap();
        std::fs::write(&marker, "").unwrap();

        let loaded = load_existing_config(&config_path, || panic!("config must parse"));
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);

        assert!(!config.updates.check);
        let reloaded = load_existing_config(&config_path, || panic!("config must parse"));
        assert!(!reloaded.updates.check);
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_config_without_marker_is_left_unchanged() {
        let dir = marker_test_dir("existing-no-marker");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        let original = "port = 5601\ndiscovery_paths = []\n\n[autostart]\nenabled = true\nminimized = false\n\n[updates]\ncheck = true\n";
        std::fs::write(&config_path, original).unwrap();

        let loaded = load_existing_config(&config_path, || panic!("config must parse"));
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);

        assert!(config.updates.check);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_config_keeps_marker_and_file_but_opts_out_for_this_run() {
        let dir = marker_test_dir("malformed");
        let config_path = dir.join("config.toml");
        let marker = dir.join(super::INSTALLER_DISABLE_UPDATE_CHECK);
        std::fs::write(&config_path, "port = [oops").unwrap();
        std::fs::write(&marker, "").unwrap();

        let mut flagged = false;
        let loaded = load_existing_config(&config_path, || flagged = true);
        assert!(flagged);
        let config = apply_installer_marker_to_existing_config(&config_path, &marker, loaded);

        assert!(!config.updates.check);
        assert!(marker.exists(), "marker kept until it can be persisted");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "port = [oops"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_external_only_hands_web_links_to_the_os() {
        for url in [
            "https://activitywatch.net/",
            "http://example.com/a?b=c",
            "mailto:someone@example.com",
        ] {
            let mut opened = Vec::new();
            open_external_with(url, |value| opened.push(value.to_owned()));
            assert_eq!(opened, [url], "{url}");
        }
        // A link in tracked data (e.g. a web.tab.current URL shown in Search) must not
        // launch a local file or a custom protocol handler via the OS opener.
        for url in [
            "file:///C:/Users/Public/payload.exe",
            "file://attacker.example/share/payload.exe",
            "smb://host/share/x.exe",
            "ms-msdt:/id x",
            "not a url",
        ] {
            open_external_with(url, |_| panic!("OS opener called for {url}"));
        }
    }

    #[test]
    fn open_external_hands_the_validated_url_to_the_os() {
        let mut opened = Vec::new();
        open_external_with(" \tHtTpS://Example.COM/a\n", |value| {
            opened.push(value.to_owned());
        });
        assert_eq!(opened, ["https://example.com/a"]);
    }

    #[test]
    fn non_utf8_config_is_malformed_not_a_panic() {
        // UTF-16LE "port = 5600" with a BOM, as Windows Notepad's "Unicode" encoding writes it.
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("port = 5600\n".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert!(parse_config_bytes(&utf16).is_err());
        assert!(parse_config_bytes(b"port = 5600\n\xff").is_err());
    }

    #[test]
    fn occupied_port_explains_how_to_recover() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let args = crate::CliArgs {
            port: Some(listener.local_addr().unwrap().port()),
            profile: format!("port-conflict-test-{}", std::process::id()),
            ..crate::CliArgs::default()
        };
        let error = match crate::prepare_aw_server(&UserConfig::default(), &args) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("occupied port was accepted"),
        };
        assert!(error.contains("Quit"), "no recovery advice: {error}");
    }

    #[test]
    fn a_database_that_cannot_be_recorded_into_stops_the_start() {
        let dir = marker_test_dir("db-open");
        let check = |name: &str| {
            let path = dir.join(name);
            let path = path.to_str().unwrap();
            let ds = aw_datastore::Datastore::new(path.to_string(), false);
            let result = crate::check_datastore(&ds, path).map_err(|e| e.to_string());
            ds.close();
            result
        };

        assert_eq!(check("new.db"), Ok(()));

        let text = "not a database, but somebody's file\n".repeat(200);
        std::fs::write(dir.join("damaged.db"), &text).unwrap();
        let error = check("damaged.db").unwrap_err();
        assert!(error.contains("damaged.db"), "no path: {error}");
        assert!(error.contains("https://"), "no way out: {error}");
        let after = std::fs::read_to_string(dir.join("damaged.db")).unwrap();
        assert_eq!(after, text, "the file must stay as it was");

        // The worker survives the first file and dies of the second, where it has
        // to create the tables.
        std::fs::write(dir.join("empty.db"), "").unwrap();
        for name in ["new.db", "empty.db"] {
            let file = dir.join(name);
            let mut permissions = std::fs::metadata(&file).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&file, permissions.clone()).unwrap();
            // root may write to it all the same
            if std::fs::OpenOptions::new().write(true).open(&file).is_err() {
                let error = check(name).unwrap_err();
                assert!(
                    error.contains("can't write"),
                    "{name}, wrong reason: {error}"
                );
            } else {
                eprintln!("SKIPPED: {name} stays writable for this user (root?)");
            }
            // Windows can't delete a read-only file with the folder
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&file, permissions).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_server_failure_is_explained() {
        type Ended = Result<Result<(), rocket::Error>, String>;
        let launch: Ended = Ok(Err(rocket::error::ErrorKind::Io(std::io::Error::other(
            "too many open files",
        ))
        .into()));
        let (title, failure) = server_outcome(5600, launch).unwrap_err();
        assert_eq!(title, "ActivityWatch could not start");
        assert!(failure.to_string().contains("too many open files"));

        // It may have been running for hours: not "could not start".
        let panicked: Ended = Err("task 7 panicked".to_string());
        let (title, failure) = server_outcome(5600, panicked).unwrap_err();
        assert_eq!(title, "ActivityWatch Error");
        assert!(failure.to_string().contains("task 7 panicked"));
    }

    #[test]
    fn a_requested_shutdown_never_waits_for_a_dialog() {
        use rocket::fairing::AdHoc;
        type Ended<T> = Result<Result<T, rocket::Error>, String>;

        let clean: Ended<()> = Ok(Ok(()));
        assert_eq!(server_outcome(5600, clean).ok(), Some(0));

        // A request that is still busy when the grace period is over makes
        // Rocket report the shutdown as failed.
        let mut config = rocket::Config {
            port: 0,
            log_level: rocket::config::LogLevel::Off,
            ..rocket::Config::debug_default()
        };
        config.shutdown.grace = 0;
        config.shutdown.mercy = 0;
        let server = rocket::custom(config)
            .attach(AdHoc::on_liftoff("client", |rocket| {
                let port = rocket.config().port;
                Box::pin(async move {
                    std::thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                        client
                            .write_all(b"GET / HTTP/1.1\r\nHost: a\r\n\r\n")
                            .unwrap();
                        let _ = client.read(&mut [0]);
                    });
                })
            }))
            .attach(AdHoc::on_request("busy", |request, _| {
                request.rocket().shutdown().notify();
                std::thread::sleep(Duration::from_secs(3));
                Box::pin(async {})
            }));
        let ended = rocket::execute(server.launch());
        assert!(matches!(
            ended.as_ref().map_err(|e| e.kind()),
            Err(rocket::error::ErrorKind::Shutdown(..))
        ));
        let ended: Ended<_> = Ok(ended);
        assert_eq!(server_outcome(5600, ended).ok(), Some(1));
    }

    #[test]
    fn startup_file_read_uses_defaults_for_utf16_and_loads_utf8() {
        let mut config = UserConfig::default();
        config.port = 5699;
        let source = toml::to_string(&config).unwrap();
        for utf16 in [false, true] {
            let bytes: Vec<u8> = if utf16 {
                [0xFF, 0xFE]
                    .into_iter()
                    .chain(source.encode_utf16().flat_map(u16::to_le_bytes))
                    .collect()
            } else {
                source.as_bytes().to_vec()
            };
            let path = std::env::temp_dir().join(format!(
                "aw-tauri-config-{}-{}-{utf16}.toml",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::write(&path, &bytes).unwrap();
            let mut malformed = false;
            let loaded = load_existing_config(&path, || malformed = true);
            let preserved = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(malformed, utf16);
            assert_eq!(loaded.port, if utf16 { 5600 } else { 5699 });
            assert_eq!(preserved, bytes, "loading must not rewrite the user's file");
        }
    }

    fn test_server_state(name: &str) -> (ServerState, std::path::PathBuf) {
        let db = std::env::temp_dir().join(format!(
            "aw-tauri-{name}-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let state = ServerState::new(
            aw_datastore::Datastore::new(db.to_str().unwrap().to_string(), false),
            aw_server::endpoints::AssetResolver::new(None),
            "test-device".to_string(),
        );
        (state, db)
    }

    fn remove_temp_db(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{path}-wal", path = path.display()));
        let _ = std::fs::remove_file(format!("{path}-shm", path = path.display()));
    }

    /// A start that cannot listen must not look like one that worked. This is the
    /// aw-qt case: `prepare_aw_server` saw the port free, aw-qt took it during the
    /// import, and Rocket's bind fails. Registration for login hangs off this
    /// signal, so it must be Failed here.
    #[test]
    fn a_server_that_cannot_bind_the_port_does_not_count_as_listening() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = occupied.local_addr().unwrap().port();
        let mut aw_config = AWConfig::default();
        aw_config.port = port;

        let (tx, rx) = mpsc::channel();
        let (state, db) = test_server_state("bound-fail");
        let handle = tauri::async_runtime::spawn(run_server(state, aw_config, tx));
        assert_eq!(
            wait_for_listening(&rx, Duration::from_secs(30)),
            ListenWait::Failed,
            "a port already in use must not report a listening server"
        );
        let outcome = tauri::async_runtime::block_on(handle).expect("server task must not panic");
        let error = outcome.expect_err("the bind failure must be reported");
        assert!(
            crate::server_error::StartupError::from_launch(port, &error).is_port_conflict(),
            "the dialog must be able to name the port conflict: {error}"
        );
        drop(occupied);
        remove_temp_db(&db);
    }

    #[test]
    fn a_failed_server_start_never_opens_the_dashboard() {
        let dashboard = build_dashboard_url("127.0.0.1", 5600, Some("secret"));
        assert_eq!(
            super::main_window_url(&ListenWait::Failed, dashboard.clone()).as_str(),
            "about:blank"
        );
        for wait in [ListenWait::Listening, ListenWait::TimedOut] {
            assert_eq!(super::main_window_url(&wait, dashboard.clone()), dashboard);
        }
    }

    /// The other half of the same signal: a server that does bind reports it, so
    /// the caller can go on to register. Retries if another test grabs the
    /// ephemeral port between `drop` and Rocket's bind. Aborts the task and
    /// removes the temp DB so the test is hermetic.
    #[test]
    fn a_server_that_binds_reports_listening() {
        for attempt in 0..8 {
            let free = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = free.local_addr().unwrap().port();
            drop(free);
            let mut aw_config = AWConfig::default();
            aw_config.port = port;

            let (tx, rx) = mpsc::channel();
            let (state, db) = test_server_state("bound-ok");
            let handle = tauri::async_runtime::spawn(run_server(state, aw_config, tx));
            let outcome = wait_for_listening(&rx, Duration::from_secs(30));
            handle.abort();
            let _ = tauri::async_runtime::block_on(handle);
            remove_temp_db(&db);
            match outcome {
                ListenWait::Listening => return,
                ListenWait::Failed if attempt < 7 => continue,
                other => panic!(
                    "a server that binds the port must report listening (attempt {attempt}: {other:?})"
                ),
            }
        }
    }

    #[test]
    fn wait_for_listening_times_out_when_the_server_has_not_bound() {
        let (_tx, rx) = mpsc::channel();
        assert_eq!(
            wait_for_listening(&rx, Duration::from_millis(20)),
            ListenWait::TimedOut
        );
        assert_ne!(ListenWait::TimedOut, ListenWait::Failed);
    }

    #[test]
    fn already_running_message_names_the_version_and_the_executable() {
        let message = already_running_message("v0.14.0 (rust)", "/home/u/aw-v0.14.0.AppImage");
        assert!(message.contains("v0.14.0 (rust)"), "{message}");
        assert!(message.contains("/home/u/aw-v0.14.0.AppImage"), "{message}");
    }

    #[test]
    fn second_launch_warning_does_not_claim_the_new_version_is_running() {
        let message = rejected_launch_message("/home/u/aw-v0.14.0.AppImage");
        assert!(message.contains("/home/u/aw-v0.14.0.AppImage"));
        assert!(message.contains("Quit the running instance"));
        assert!(message.contains("Requested launch: /home/u/aw-v0.14.0.AppImage"));
        assert!(!message.contains("/home/u/aw-v0.14.0.AppImage is already running"));
    }

    fn remove_database_after_close(path: &std::path::Path) {
        // Close acknowledges the final commit before the worker drops its SQLite
        // connection. Windows will not unlink the file until that handle is gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::fs::remove_file(path) {
                Ok(()) => return,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!("failed to remove closed test database: {err}"),
            }
        }
    }

    fn notify_settings_with_live_server(write: bool) {
        let path = std::env::temp_dir().join(format!(
            "aw-tauri-notify-settings-{}-{}-{}.db",
            std::process::id(),
            write,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path_string = path.to_str().unwrap().to_string();
        let server = aw_datastore::Datastore::new(path_string, false);
        server
            .set_key_value_and_commit(
                "settings.aw-notify",
                r#"{"enabled":true,"other":"preserved"}"#,
            )
            .unwrap();
        let settings = server.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = if write {
                super::write_notify_enabled(&settings, false)
            } else {
                super::read_notify_enabled(&settings)
            };
            let _ = tx.send(result);
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("notification settings blocked behind the server datastore"));
        worker.join().unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&server.get_key_value("settings.aw-notify").unwrap()).unwrap();
        assert_eq!(value["enabled"], !write);
        assert_eq!(value["other"], "preserved");
        if write {
            let reader =
                aw_datastore::Datastore::open_reader(path.to_str().unwrap().to_string()).unwrap();
            let durable: serde_json::Value =
                serde_json::from_str(&reader.get_key_value("settings.aw-notify").unwrap()).unwrap();
            assert_eq!(
                durable, value,
                "toggle must commit before reporting success"
            );
            reader.close();
        }
        // A settings helper must not close the shared server worker.
        assert!(server.get_buckets().is_ok());
        server.close();
        remove_database_after_close(&path);
    }

    #[test]
    fn restart_flushes_pending_writes_before_restarting() {
        let path = std::env::temp_dir().join(format!(
            "aw-tauri-restart-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let datastore = aw_datastore::Datastore::new(path.to_str().unwrap().to_string(), false);
        // Settings writes commit before they are acknowledged
        // (ActivityWatch/aw-server-rust#828), so the pending write here is an event:
        // inserts stay in the open batch for up to the 15 s commit interval.
        let bucket: aw_models::Bucket = serde_json::from_value(serde_json::json!({
            "id": "aw-tauri-restart-test",
            "type": "test",
            "client": "aw-tauri-test",
            "hostname": "test",
        }))
        .unwrap();
        datastore.create_bucket(&bucket).unwrap();
        let event = aw_models::Event::new(
            chrono::Utc::now(),
            chrono::Duration::seconds(1),
            serde_json::Map::new(),
        );
        datastore
            .insert_events("aw-tauri-restart-test", &[event])
            .unwrap();
        let count = |ds: &aw_datastore::Datastore| {
            ds.get_event_count("aw-tauri-restart-test", None, None)
                .unwrap()
        };
        let reader =
            aw_datastore::Datastore::open_reader(path.to_str().unwrap().to_string()).unwrap();
        assert_eq!(count(&reader), 0, "the insert must still be uncommitted");
        let caller = std::thread::current().id();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (restart_tx, restart_rx) = std::sync::mpsc::channel();
        let writer = datastore.clone();

        super::restart_with_shutdown(
            &datastore,
            move || {
                // Model a manager worker waiting for the UI thread to create an alert.
                assert_ne!(std::thread::current().id(), caller);
                assert_eq!(count(&writer), 1);
                stop_tx.send(()).unwrap();
                resume_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap();
            },
            move || {
                assert_ne!(std::thread::current().id(), caller);
                assert_eq!(count(&reader), 1, "restart must flush the pending insert");
                reader.close();
                restart_tx.send(()).unwrap();
            },
        );
        // The UI caller must return even while shutdown is waiting for it.
        stop_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        assert!(restart_rx.try_recv().is_err());
        resume_tx.send(()).unwrap();
        restart_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        remove_database_after_close(&path);
    }

    #[test]
    fn supporter_setting_reads_only_boolean_true() {
        let path = std::env::temp_dir().join(format!(
            "aw-tauri-supporter-setting-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path_string = path.to_str().unwrap().to_string();
        let server = aw_datastore::Datastore::new(path_string, false);

        // Missing key: the web UI skips writing while it is false, so unset must
        // mean "not a supporter" — the tray keeps its support item.
        let settings = server.clone();
        let missing = super::read_supporter(&settings);
        assert!(!missing, "an unset supporter key is not a supporter");

        // The web UI stores a bare boolean, not an object.
        server
            .set_key_value_and_commit("settings.supporter", "true")
            .unwrap();
        let settings = server.clone();
        assert!(super::read_supporter(&settings));

        // Anything else keeps the item visible: no string matching, no coercion.
        for value in [r#""true""#, "1", r#"{"supporter":true}"#] {
            server
                .set_key_value_and_commit("settings.supporter", value)
                .unwrap();
            let settings = server.clone();
            assert!(
                !super::read_supporter(&settings),
                "{value} must not count as a supporter flag"
            );
        }

        // A settings helper must not close the shared server worker.
        assert!(server.get_buckets().is_ok());
        server.close();
        remove_database_after_close(&path);
    }

    #[test]
    fn notify_settings_shutdown_is_bounded_under_write_contention() {
        let path = std::env::temp_dir().join(format!(
            "aw-tauri-notify-shutdown-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let writer = aw_datastore::Datastore::new(path.to_str().unwrap().to_string(), false);
        writer
            .set_key_value("test", "holds the write lock")
            .unwrap();
        let blocked = aw_datastore::Datastore::new(path.to_str().unwrap().to_string(), false);
        let blocked_probe = blocked.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let closer = std::thread::spawn(move || {
            let _ = tx.send(super::close_datastore(&blocked));
        });
        assert!(!rx
            .recv_timeout(std::time::Duration::from_secs(8))
            .expect("shutdown must return even when the worker cannot acquire its writer"));
        writer.close();
        closer.join().unwrap();
        // The bounded caller can return before its detached close thread runs.
        // Wait for that close to reach the worker after releasing the writer.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while blocked_probe.get_key_value("test").is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "datastore must eventually reject requests after close"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        remove_database_after_close(&path);
    }

    #[test]
    fn notify_settings_invalid_values_stay_disabled() {
        let datastore = aw_datastore::Datastore::new_in_memory(false);
        assert!(!super::read_notify_enabled(&datastore));
        for value in [
            "invalid json",
            "{}",
            r#"{"enabled":"true"}"#,
            r#"{"enabled":false}"#,
        ] {
            datastore
                .set_key_value("settings.aw-notify", value)
                .unwrap();
            assert!(!super::read_notify_enabled(&datastore));
        }
        datastore.close();
    }

    #[test]
    fn notify_settings_read_with_live_server() {
        notify_settings_with_live_server(false);
    }

    #[test]
    fn notify_settings_write_with_live_server() {
        notify_settings_with_live_server(true);
    }

    #[test]
    fn notify_toggle_preserves_pending_settings_api_write() {
        let datastore = aw_datastore::Datastore::new_in_memory(false);
        datastore
            .set_key_value_and_commit("settings.aw-notify", r#"{"enabled":true,"interval":60}"#)
            .unwrap();
        // The settings endpoint writes through the same worker without committing.
        datastore
            .set_key_value(
                "settings.aw-notify",
                r#"{"enabled":true,"interval":120,"sound":"quiet"}"#,
            )
            .unwrap();
        assert!(super::write_notify_enabled(&datastore, false));
        let value: serde_json::Value =
            serde_json::from_str(&datastore.get_key_value("settings.aw-notify").unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"enabled": false, "interval": 120, "sound": "quiet"})
        );
        datastore.close();
    }

    #[test]
    fn notify_toggle_replaces_malformed_settings_with_an_object() {
        let datastore = aw_datastore::Datastore::new_in_memory(false);
        for stored in [None, Some("invalid json"), Some("[1,2]")] {
            if let Some(stored) = stored {
                datastore
                    .set_key_value("settings.aw-notify", stored)
                    .unwrap();
            }
            assert!(super::write_notify_enabled(&datastore, true));
            assert!(super::read_notify_enabled(&datastore));
            let value: serde_json::Value =
                serde_json::from_str(&datastore.get_key_value("settings.aw-notify").unwrap())
                    .unwrap();
            assert_eq!(value, serde_json::json!({"enabled": true}));
        }
        datastore.close();
    }

    #[test]
    fn toml_escape_roundtrips_all_control_characters() {
        let original: String = (0u8..=0x1f)
            .chain(std::iter::once(0x7f))
            .map(char::from)
            .collect();
        let source = format!("value = \"{}\"", super::toml_escape(&original));
        let parsed: toml::Value = toml::from_str(&source).expect("escaped controls must parse");
        assert_eq!(parsed["value"].as_str(), Some(original.as_str()));
    }

    #[test]
    fn default_linux_modules_prefers_awatcher_when_installed() {
        assert_eq!(default_linux_modules(true, false), vec!["aw-awatcher"]);
        assert_eq!(default_linux_modules(true, true), vec!["aw-awatcher"]);
    }

    #[test]
    fn default_linux_modules_falls_back_without_awatcher() {
        // X11 without aw-awatcher keeps the Python watchers
        assert_eq!(
            default_linux_modules(false, false),
            vec!["aw-watcher-afk", "aw-watcher-window"]
        );
        // Wayland has no working Python window watcher, so stay on aw-awatcher
        assert_eq!(default_linux_modules(false, true), vec!["aw-awatcher"]);
    }

    #[cfg(unix)]
    #[test]
    fn module_available_matches_manager_discovery() {
        use super::module_available;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "aw-tauri-test-module-available-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let write_module = |path: &std::path::Path, mode: u32| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        write_module(&dir.join("aw-test-flat-xyz"), 0o755);
        write_module(
            &dir.join("aw-test-dir-xyz").join("aw-test-nested-xyz"),
            0o755,
        );
        write_module(&dir.join("aw-test-noexec-xyz"), 0o644);

        let paths = std::slice::from_ref(&dir);
        assert!(module_available("aw-test-flat-xyz", paths));
        // modules in aw-* subdirectories are found, like the manager does
        assert!(module_available("aw-test-nested-xyz", paths));
        assert!(!module_available("aw-test-noexec-xyz", paths));
        assert!(!module_available("aw-test-missing-xyz", paths));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_dashboard_url_omits_token_when_auth_disabled() {
        assert_eq!(
            build_dashboard_url("127.0.0.1", 5600, None).as_str(),
            "http://127.0.0.1:5600/"
        );
    }

    #[test]
    fn build_dashboard_url_names_an_address_the_server_owns() {
        for (address, host) in [
            ("127.0.0.1", "127.0.0.1"),
            ("0.0.0.0", "127.0.0.1"),
            ("192.168.1.10", "192.168.1.10"),
            ("::1", "[::1]"),
            ("2001:db8::5", "[2001:db8::5]"),
        ] {
            let url = build_dashboard_url(address, 5600, Some("secret"));
            assert_eq!(url.host_str(), Some(host), "{address}");
        }
    }

    /// The dashboard's own origin must be able to open external links and set its zoom.
    #[test]
    fn remote_capability_covers_the_dashboard_origin() {
        let capability = include_str!("../capabilities/remote-external-links.json");
        assert!(capability.contains("\"http://127.0.0.1:*/*\""));
        assert!(!capability.contains("//localhost"));

        let own_address =
            |address| super::dashboard_capability(&build_dashboard_url(address, 5600, None));
        assert_eq!(own_address("127.0.0.1"), None);
        assert_eq!(own_address("0.0.0.0"), None);
        let own: serde_json::Value =
            serde_json::from_str(&own_address("192.168.1.10").unwrap()).unwrap();
        assert_eq!(
            own["remote"]["urls"],
            serde_json::json!(["http://192.168.1.10:5600/*"])
        );
        for address in ["192.168.1.10", "2001:db8::5", "::1", "::"] {
            let own: serde_json::Value =
                serde_json::from_str(&own_address(address).unwrap()).unwrap();
            let pattern: tauri::utils::acl::RemoteUrlPattern =
                own["remote"]["urls"][0].as_str().unwrap().parse().unwrap();
            assert!(pattern.test(&build_dashboard_url(address, 5600, Some("secret"))));
            assert!(!pattern.test(&build_dashboard_url("192.168.1.11", 5600, None)));
            assert!(!pattern.test(&build_dashboard_url("2001:db8::6", 5600, None)));
        }
        let bundled: serde_json::Value = serde_json::from_str(capability).unwrap();
        assert_eq!(own["permissions"], bundled["permissions"]);
        // The plugin's `window.alert` calls `plugin:dialog|message`, which formats the
        // text with GTK printf on Linux (rfd#343). The page must not hold any
        // `dialog:` permission; its messages go through `show_message`.
        let permissions = bundled["permissions"].as_array().unwrap();
        assert!(permissions.contains(&serde_json::json!("allow-show-message")));
        assert!(
            !permissions
                .iter()
                .any(|p| p.as_str().unwrap().starts_with("dialog:")),
            "{permissions:?}"
        );
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    #[test]
    fn page_message_escapes_printf_directives() {
        let body = message_text("%s%s%s%s%s%s%s%s%n%n%n");
        assert_eq!(body, "%%s%%s%%s%%s%%s%%s%%s%%s%%n%%n%%n");
    }

    #[test]
    fn page_message_is_bounded_and_has_no_nul() {
        let body = message_text(&format!("a\0{}", "b".repeat(100_000)));
        assert!(!body.contains('\0'));
        assert!(body.chars().count() <= super::MESSAGE_MAX_CHARS);
        // Multi-byte text is cut on a character, not a byte.
        let body = message_text(&"ä".repeat(100_000));
        assert_eq!(body.chars().count(), super::MESSAGE_MAX_CHARS);
    }

    /// rfd 0.17 reads the text as a printf format string on GTK, which is why
    /// `dialog_text` doubles `%` (PolyMeilex/rfd#343). rfd 0.18 (tauri-plugin-dialog 2.9)
    /// fixed that, and then the doubling would show "50%%". This fails on that bump:
    /// stop doubling `%` in `dialog_text` and update the tests that expect it.
    #[test]
    fn dialog_text_percent_doubling_matches_the_rfd_version() {
        let lock = include_str!("../Cargo.lock");
        let version = lock
            .split("[[package]]")
            .find(|package| package.trim_start().starts_with("name = \"rfd\""))
            .and_then(|package| package.lines().find_map(|l| l.strip_prefix("version = ")))
            .expect("rfd is in Cargo.lock")
            .trim_matches('"');
        assert!(
            version == "0.17.2",
            "rfd is now {version}: if it no longer treats the text as a printf format string \
             on GTK, remove the `%` doubling from `dialog_text`"
        );
    }

    #[test]
    fn build_dashboard_url_ignores_empty_api_keys() {
        assert_eq!(
            build_dashboard_url("127.0.0.1", 5600, Some("")).as_str(),
            "http://127.0.0.1:5600/"
        );
    }

    /// rfd's GTK3 backend passes the dialog description to
    /// `gtk_message_dialog_format_secondary_text` as the printf format string, so a `%s`
    /// in release notes reads garbage off the stack (and `%n` writes through it).
    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    #[test]
    fn export_saved_dialog_escapes_printf_directives_in_the_filename() {
        let path = std::path::Path::new("/home/u/Downloads/aw-bucket-export-x%s%n.json");
        let body = export_saved_dialog_text(true, Some(path)).unwrap();
        assert!(body.contains("x%%s%%n.json"), "{body}");
        assert!(!body.replace("%%", "").contains('%'), "{body}");
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    #[test]
    fn update_prompt_escapes_printf_directives_in_release_notes() {
        let body = update_prompt_body("0.15.0", Some("50% faster %s%s%n"));
        assert!(body.contains("50%% faster %%s%%s%%n"), "{body}");
        assert!(!body.replace("%%", "").contains('%'), "{body}");
    }

    /// rfd builds a `CString` from the description with `.unwrap()`, so an interior NUL
    /// (valid in JSON as `\u0000`) in the release notes panics when the dialog opens.
    #[test]
    fn update_prompt_drops_nul_bytes_from_release_notes() {
        let body = update_prompt_body("0.15.0", Some("fixes\0more"));
        assert!(!body.contains('\0'), "{body:?}");
        assert!(body.contains("fixesmore"), "{body:?}");
    }

    #[test]
    fn build_dashboard_url_appends_encoded_token() {
        assert_eq!(
            build_dashboard_url("127.0.0.1", 5600, Some("secret+ /?=&")).as_str(),
            "http://127.0.0.1:5600/?token=secret%2B+%2F%3F%3D%26"
        );
    }

    #[test]
    fn test_user_config_parsing() {
        use super::UserConfig;

        let toml_str = r#"
            port = 5600
            discovery_paths = []
            [autostart]
            enabled = true
            minimized = false
            modules = []
            [updates]
            auto_download = true
        "#;
        let config: UserConfig = toml::from_str(toml_str).unwrap();
        assert!(config.updates.auto_download);
    }
}

#[cfg(test)]
mod legacy_import_tests {
    use super::{legacy_import_if_needed, legacy_import_mode, may_finish_legacy_import};

    #[test]
    fn legacy_import_mode_rules() {
        // Fresh default-profile database: normal first-start import.
        assert_eq!(
            legacy_import_mode("default", false, false, false),
            Some(false)
        );
        // Database migrated from v0.14.0's Roaming location: forced, once.
        assert_eq!(legacy_import_mode("default", false, true, true), Some(true));
        // Existing database, nothing migrated: no import (restarts).
        assert_eq!(legacy_import_mode("default", false, true, false), None);
        // Never for named profiles or testing mode, migrated or not.
        for (db_exists, migrated) in [(false, false), (true, true)] {
            assert_eq!(
                legacy_import_mode("research", false, db_exists, migrated),
                None
            );
            assert_eq!(
                legacy_import_mode("testing", false, db_exists, migrated),
                None
            );
            assert_eq!(
                legacy_import_mode("default", true, db_exists, migrated),
                None
            );
        }
    }

    #[test]
    fn only_the_default_profile_finishes_an_interrupted_import() {
        assert!(may_finish_legacy_import("default", false));
        assert!(!may_finish_legacy_import("default", true));
        assert!(!may_finish_legacy_import("testing", false));
        assert!(!may_finish_legacy_import("research", false));
    }

    #[test]
    fn legacy_import_skips_named_profiles_and_testing() {
        let dir = std::env::temp_dir().join(format!("aw-tauri-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sqlite.db");
        let db = db.to_str().unwrap();
        legacy_import_if_needed(db, "research", false);
        legacy_import_if_needed(db, "default", true);
        assert!(
            !std::path::Path::new(db).exists(),
            "must not create (and so import into) a non-default profile's DB"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
