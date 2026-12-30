// Based on wind-mask/aw-tauri@435b3b6c
// Lightweight mode: tray + server, no Tauri WebView (~400 MB saved on Linux).

use crate::manager;
use log::{error, info, warn};
use std::{
    collections::{BTreeSet, HashMap},
    io::Cursor,
    path::Path,
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder},
};
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
    Icon, TrayIcon, TrayIconBuilder,
};

/// Matches `identifier` in tauri.conf.json.
#[cfg(target_os = "macos")]
const MACOS_BUNDLE_ID: &str = "net.activitywatch.tauri";

enum MiniEvent {
    Menu(MenuEvent),
    Manager(manager::ManagerEvent),
    /// Rocket shut down cleanly, e.g. on SIGTERM.
    ServerStopped,
    ServerFailed {
        title: &'static str,
        message: String,
    },
}

impl MiniEvent {
    fn server_task_failed(join_error: tauri::Error) -> Self {
        let failure = crate::server_error::StartupError::from(format!(
            "ActivityWatch server stopped unexpectedly: {join_error}"
        ));
        Self::ServerFailed {
            title: failure.notification_title(),
            message: failure.to_string(),
        }
    }
}

pub fn run() {
    let cli_args = crate::get_cli_args();

    // Pick the notification sender up front. Otherwise notify-rust resolves one on the first
    // notification by running an AppleScript lookup for an app named "use_default", on the main
    // thread, which can spin at full CPU indefinitely and freeze the tray.
    #[cfg(target_os = "macos")]
    if let Err(e) = notify_rust::set_application(MACOS_BUNDLE_ID) {
        warn!("Failed to set notification sender to {MACOS_BUNDLE_ID}: {e}");
    }

    let user_config = crate::get_config();

    let (dashboard_url, server_state, aw_config, _) =
        match crate::prepare_aw_server(user_config, cli_args) {
            Ok(server) => server,
            Err(message) => {
                error!("{}", message);
                eprintln!("{}", message);
                show_notification("ActivityWatch could not start", &message.to_string());
                std::process::exit(1);
            }
        };
    let server_port = aw_config.port;
    let api_key = aw_config.auth.api_key.clone().filter(|key| !key.is_empty());
    let notify_datastore = server_state.datastore.clone();
    let notify_opt_in = crate::read_notify_enabled(&notify_datastore);
    manager::set_supporter(crate::read_supporter(&notify_datastore));
    let (bound_tx, bound_rx) = mpsc::channel();
    let rocket_handle =
        tauri::async_runtime::spawn(crate::run_server(server_state, aw_config, bound_tx));
    info!("{}", startup_message(&dashboard_url));

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<MiniEvent>::with_user_event().build();
    // Mini mode skips the Tauri `.setup()` hook that sets the Accessory policy, and tao's
    // event loop applies `Regular` when launching finishes, overriding `LSUIElement`. Without
    // this the tray-only app gets a Dock icon (#336). Must be set before `run`.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    let server_proxy = event_loop.create_proxy();
    tauri::async_runtime::spawn(async move {
        match rocket_handle.await {
            Ok(Err(e)) => {
                error!("Server exited with error: {e:?}");
                let failure = crate::server_error::StartupError::from_launch(server_port, &e);
                let _ = server_proxy.send_event(MiniEvent::ServerFailed {
                    title: failure.notification_title(),
                    message: failure.to_string(),
                });
            }
            Err(join_err) => {
                error!("Rocket task panicked: {join_err:?}");
                let _ = server_proxy.send_event(MiniEvent::server_task_failed(join_err));
            }
            Ok(Ok(_)) => {
                // Rocket handles SIGINT/SIGTERM (and SIGHUP on Unix) by shutting the server down.
                // If the user quit, the event loop is already gone and this send fails harmlessly.
                let _ = server_proxy.send_event(MiniEvent::ServerStopped);
            }
        }
    });
    let menu_proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |event| {
        let _ = menu_proxy.send_event(MiniEvent::Menu(event));
    }));

    let (manager_tx, manager_rx) = mpsc::channel();
    let manager_proxy = event_loop.create_proxy();
    thread::spawn(move || {
        for event in manager_rx {
            if manager_proxy.send_event(MiniEvent::Manager(event)).is_err() {
                break;
            }
        }
    });

    let listen_wait = crate::wait_for_listening(&bound_rx, crate::LISTEN_TIMEOUT);
    let manager_state = if listen_wait == crate::ListenWait::Failed {
        manager::idle_manager(server_port)
    } else {
        manager::start_manager_with_events(server_port, manager_tx, notify_opt_in)
    };
    let mut modules = {
        let state = manager_state
            .lock()
            .expect("Failed to acquire manager_state lock");
        Arc::new(state.modules_snapshot())
    };

    let mut tray: Option<MiniTray> = None;
    let mut first_run_notified = false;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::NewEvents(StartCause::Init) if tray.is_none() => {
                tray = Some(MiniTray::new(&modules));
                if !first_run_notified && *crate::is_first_run() {
                    show_notification(
                        "Aw-Tauri",
                        "Welcome to Aw-Tauri! Use the tray icon to open the dashboard.",
                    );
                    first_run_notified = true;
                }
            }
            Event::UserEvent(MiniEvent::Menu(event)) => {
                let id = event.id.0;
                match id.as_str() {
                    "open" => {
                        // Minting the code is a request to our own server; keep it off the
                        // event loop so a slow answer cannot freeze the tray.
                        let dashboard_url = dashboard_url.clone();
                        let api_key = api_key.clone();
                        thread::spawn(move || {
                            open_dashboard(
                                dashboard_target(&dashboard_url, api_key.as_deref()).as_str(),
                            )
                        });
                    }
                    "quit" => {
                        if let Ok(mut state) = manager_state.lock() {
                            state.stop_modules();
                        }
                        crate::close_datastore(&notify_datastore);
                        *control_flow = ControlFlow::Exit;
                    }
                    "config_folder" => {
                        let config_path = crate::get_config_path();
                        let config_dir = config_path.parent().unwrap_or(&config_path);
                        open_path(config_dir);
                    }
                    manager::SUPPORT_ID => open_url(manager::SUPPORT_URL),
                    "log_folder" => match crate::logging::get_log_path() {
                        Ok(log_path) => {
                            let log_dir = log_path.parent().unwrap_or(&log_path);
                            open_path(log_dir);
                        }
                        Err(e) => eprintln!("Failed to get log folder: {e}"),
                    },
                    _ => {
                        if let Some(module_name) = id.strip_prefix("module:") {
                            manager::handle_module_menu_click(
                                &manager_state,
                                &notify_datastore,
                                module_name,
                            );
                        }
                    }
                }
            }
            Event::UserEvent(MiniEvent::ServerStopped) => {
                info!("Server shut down, exiting");
                if let Ok(mut state) = manager_state.lock() {
                    state.stop_modules();
                }
                crate::close_datastore(&notify_datastore);
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(MiniEvent::ServerFailed { title, message }) => {
                show_notification(title, &message);
                if let Ok(mut state) = manager_state.lock() {
                    state.stop_modules();
                }
                crate::close_datastore(&notify_datastore);
                std::process::exit(1);
            }
            Event::UserEvent(MiniEvent::Manager(event)) => match event {
                manager::ManagerEvent::ModulesChanged { modules: changed } => {
                    modules = changed;
                    if let Some(tray) = &mut tray {
                        tray.update(&modules);
                    }
                }
                manager::ManagerEvent::Notification { title, message } => {
                    show_notification(&title, &message);
                }
            },
            _ => {}
        }
    });
}

/// The mini-mode tray icon plus what's needed to update its menu in place.
struct MiniTray {
    icon: TrayIcon,
    /// Check items for modules in the running group, keyed by module name.
    module_items: HashMap<String, CheckMenuItem>,
    /// Modules that had been started at least once when the menu was last built. The menu only
    /// needs rebuilding when this changes; otherwise only checkmarks change.
    running_keys: BTreeSet<String>,
}

impl MiniTray {
    fn new(modules: &manager::ModulesSnapshot) -> Self {
        let (menu, module_items) =
            build_tray_menu(modules).expect("Failed to create mini tray menu");
        MiniTray {
            icon: create_tray_icon(menu),
            module_items,
            running_keys: running_keys(modules),
        }
    }

    fn update(&mut self, modules: &manager::ModulesSnapshot) {
        let running_keys = running_keys(modules);
        if running_keys == self.running_keys {
            // Same running group, so the menu order is unchanged: only sync checkmarks.
            for (name, run_state) in modules {
                if let (Some(item), Some(running)) = (self.module_items.get(name), run_state) {
                    item.set_checked(*running);
                }
            }
            return;
        }
        match build_tray_menu(modules) {
            Ok((menu, module_items)) => {
                self.icon.set_menu(Some(Box::new(menu)));
                self.module_items = module_items;
                self.running_keys = running_keys;
            }
            Err(e) => error!("Failed to update mini tray menu: {e}"),
        }
    }
}

/// Modules that have been started at least once, i.e. the tray's top group.
fn running_keys(modules: &manager::ModulesSnapshot) -> BTreeSet<String> {
    modules
        .iter()
        .filter(|(_, run_state)| run_state.is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

fn create_tray_icon(menu: Menu) -> TrayIcon {
    let icon = load_tray_icon().expect("Failed to load mini tray icon");

    #[allow(unused_mut)] // only reassigned on Linux, below
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip(crate::profile::tray_tooltip(&crate::get_cli_args().profile))
        .with_menu_on_left_click(true);

    #[cfg(target_os = "linux")]
    {
        builder = builder.with_temp_dir_path(crate::dirs::get_runtime_dir().join("tray-icon"));
    }

    builder.build().expect("Failed to create mini tray")
}

type ModuleItems = HashMap<String, CheckMenuItem>;

fn build_tray_menu(
    modules: &manager::ModulesSnapshot,
) -> Result<(Menu, ModuleItems), Box<dyn std::error::Error>> {
    let menu = Menu::new();
    let open = MenuItem::with_id("open", "Open Dashboard", true, None);
    menu.append(&open)?;
    menu.append(&PredefinedMenuItem::separator())?;

    let mut module_items = HashMap::new();
    let modules_submenu = Submenu::with_id("modules", "Modules", true);
    // Started modules first, alphabetically, each with a checkbox.
    for (module, run_state) in modules {
        if let Some(running) = run_state {
            let module_menu =
                CheckMenuItem::with_id(module_menu_id(module), module, true, *running, None);
            modules_submenu.append(&module_menu)?;
            module_items.insert(module.clone(), module_menu);
        }
    }
    // Then discovered modules that have never been started, alphabetically.
    for (module, run_state) in modules {
        if run_state.is_none() {
            let module_menu = MenuItem::with_id(module_menu_id(module), module, true, None);
            modules_submenu.append(&module_menu)?;
        }
    }
    menu.append(&modules_submenu)?;
    menu.append(&PredefinedMenuItem::separator())?;

    let config_folder = MenuItem::with_id("config_folder", "Open config folder", true, None);
    let log_folder = MenuItem::with_id("log_folder", "Open log folder", true, None);
    menu.append(&config_folder)?;
    menu.append(&log_folder)?;
    menu.append(&PredefinedMenuItem::separator())?;

    if !manager::is_supporter() {
        let support = MenuItem::with_id(manager::SUPPORT_ID, "Support ActivityWatch", true, None);
        menu.append(&support)?;
    }
    let quit = MenuItem::with_id("quit", "Quit ActivityWatch", true, None);
    menu.append(&quit)?;

    Ok((menu, module_items))
}

fn module_menu_id(module: &str) -> String {
    format!("module:{module}")
}

fn load_tray_icon() -> Result<Icon, Box<dyn std::error::Error>> {
    let icon_bytes = include_bytes!("../icons/32x32.png");
    let decoder = png::Decoder::new(Cursor::new(icon_bytes));
    let mut reader = decoder.read_info()?;
    let mut buffer = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer)?;
    let rgba = buffer[..info.buffer_size()].to_vec();

    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return Err("mini tray icon must be an 8-bit RGBA PNG".into());
    }

    Ok(Icon::from_rgba(rgba, info.width, info.height)?)
}

/// The startup log line for mini mode. The dashboard URL carries the API token in its
/// query (`?token=`), and the log file is often attached to bug reports, so log the URL
/// without its query.
fn startup_message(dashboard_url: &tauri::Url) -> String {
    let mut shown = dashboard_url.clone();
    shown.set_query(None);
    format!("Running aw-tauri mini mode at {}", shown.as_str())
}

/// What the browser is sent to. With an API key set, `?token=<key>` would sit in the
/// browser's argv (readable by other processes) and its history for good, so ask the
/// server for a single-use code and open `#code=<code>` instead. The server can be an
/// older one without the endpoint: retain the token URL only in that case. Other
/// failures open the dashboard without a key, so its normal key prompt can recover.
fn dashboard_target(dashboard_url: &tauri::Url, api_key: Option<&str>) -> tauri::Url {
    let Some(api_key) = api_key else {
        return dashboard_url.clone();
    };
    match mint_code_with_retry(dashboard_url, api_key, mint_one_time_code, MINT_RETRY_DELAY) {
        Ok(code) => code_dashboard_url(dashboard_url, &code),
        Err(CodeError::Unsupported) => {
            warn!("Server has no one-time code endpoint; opening the dashboard with the API key in the address");
            dashboard_url.clone()
        }
        Err(_) => {
            warn!("Could not get a one-time code; opening the dashboard with its API key prompt");
            let mut url = dashboard_url.clone();
            url.set_query(None);
            url
        }
    }
}

/// A click can arrive before our server has bound its port: `wait_for_listening`
/// gives up after 30s, while Rocket may still be importing data then. The app
/// already holds the key, so wait a moment for the listener instead of sending
/// the user to the key prompt.
const MINT_ATTEMPTS: u32 = 5;
const MINT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Ask for a code, waiting out a port that is not open yet.
///
/// Only a refused connection is retried. A server that answered badly is not
/// asked again: that would just multiply a real failure.
fn mint_code_with_retry(
    dashboard_url: &tauri::Url,
    api_key: &str,
    mint: impl Fn(&tauri::Url, &str) -> Result<String, CodeError>,
    delay: Duration,
) -> Result<String, CodeError> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        match mint(dashboard_url, api_key) {
            Ok(code) => return Ok(code),
            Err(CodeError::NotListening) if attempts < MINT_ATTEMPTS => thread::sleep(delay),
            Err(e) => return Err(e),
        }
    }
}

fn code_dashboard_url(dashboard_url: &tauri::Url, code: &str) -> tauri::Url {
    let mut url = dashboard_url.clone();
    url.set_query(None);
    url.set_fragment(Some(&format!("code={code}")));
    url
}

#[derive(Debug)]
enum CodeError {
    Unsupported,
    /// Nothing accepted the connection: the listener is not bound (yet).
    NotListening,
    Failed,
}

/// Whether the request was refused before it could be sent, which is what a port
/// that is not bound yet looks like.
fn connection_refused(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            return io_error.kind() == std::io::ErrorKind::ConnectionRefused;
        }
        source = cause.source();
    }
    false
}

fn mint_one_time_code(dashboard_url: &tauri::Url, api_key: &str) -> Result<String, CodeError> {
    // Keep the address chosen by build_dashboard_url: it names our listener,
    // including IPv6 and non-default bind addresses. Never use proxies or redirects.
    let mut endpoint = dashboard_url.clone();
    endpoint.set_path("/api/0/auth/code");
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .map_err(|_| CodeError::Failed)?;
    let response = client
        .post(endpoint)
        .bearer_auth(api_key)
        .send()
        .map_err(|e| {
            if connection_refused(&e) {
                CodeError::NotListening
            } else {
                CodeError::Failed
            }
        })?;
    if matches!(response.status().as_u16(), 404 | 405) {
        return Err(CodeError::Unsupported);
    }
    if !response.status().is_success() {
        return Err(CodeError::Failed);
    }
    parse_minted_code(&response.text().map_err(|_| CodeError::Failed)?).ok_or(CodeError::Failed)
}

/// The code is opaque, but it goes into a URL fragment unescaped: accept only a plain
/// token so a misbehaving server cannot smuggle extra fragment or path characters.
fn parse_minted_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = value["code"].as_str()?;
    (!code.is_empty() && code.len() <= 128 && code.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| code.to_string())
}

fn open_dashboard(url: &str) {
    if let Err(e) = crate::host_env::open_detached(url) {
        warn!("Failed to open dashboard: {e}");
    }
}

fn open_url(url: &str) {
    if let Err(e) = crate::host_env::open_detached(url) {
        warn!("Failed to open {url}: {e}");
    }
}

fn open_path(path: &Path) {
    if let Err(e) = crate::host_env::open_detached(path) {
        warn!("Failed to open path {}: {e}", path.display());
    }
}

fn show_notification(title: &str, message: &str) {
    if let Err(e) = notify_rust::Notification::new()
        .summary(title)
        .body(message)
        .show()
    {
        warn!("Failed to show notification: {e}");
    }
}

#[cfg(test)]
mod one_time_code_tests {
    use super::{
        code_dashboard_url, connection_refused, dashboard_target, mint_code_with_retry,
        parse_minted_code, CodeError, MINT_ATTEMPTS,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    /// One-shot loopback server: answers a single request with `response`, and sends
    /// the raw request text back through the channel.
    fn serve_once(response: &'static str) -> (u16, std::sync::mpsc::Receiver<String>) {
        serve("127.0.0.1:0", vec![response])
    }

    fn serve(
        address: &str,
        responses: Vec<&'static str>,
    ) -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind(address).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.ends_with(b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                tx.send(String::from_utf8(request).unwrap()).ok();
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (port, rx)
    }

    #[test]
    fn the_code_goes_in_the_fragment() {
        assert_eq!(
            code_dashboard_url(
                &crate::build_dashboard_url("127.0.0.1", 5600, Some("s3cret")),
                "abc123"
            )
            .as_str(),
            "http://127.0.0.1:5600/#code=abc123"
        );
    }

    #[test]
    fn the_code_opens_the_host_the_dashboard_url_names() {
        // The browser must be sent to a host it can reach, so a wildcard bind
        // address becomes loopback. Spell out the hosts rather than comparing two
        // URLs built from the same input: comparing origins would hold even if host
        // selection itself regressed.
        for (address, expected) in [
            ("127.0.0.1", "http://127.0.0.1:5666/#code=abc123"),
            ("127.0.0.2", "http://127.0.0.2:5666/#code=abc123"),
            ("0.0.0.0", "http://127.0.0.1:5666/#code=abc123"),
            ("::1", "http://[::1]:5666/#code=abc123"),
            ("::", "http://[::1]:5666/#code=abc123"),
            ("192.168.1.10", "http://192.168.1.10:5666/#code=abc123"),
        ] {
            let dashboard = crate::build_dashboard_url(address, 5666, Some("s3cret"));
            let coded = code_dashboard_url(&dashboard, "abc123");
            assert_eq!(coded.as_str(), expected, "{address}");
            assert_eq!(coded.query(), None);
        }
    }

    #[test]
    fn the_mint_request_goes_to_the_host_the_dashboard_opens() {
        // A wildcard bind address is neither what the browser opens nor where the
        // code is minted: both follow the host build_dashboard_url picked.
        let (port, request) = serve_once(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 17\r\n\r\n{\"code\":\"abc123\"}",
        );
        let dashboard = crate::build_dashboard_url("0.0.0.0", port, Some("s3cret"));
        let coded = dashboard_target(&dashboard, Some("s3cret"));
        assert_eq!(
            coded.as_str(),
            format!("http://127.0.0.1:{port}/#code=abc123")
        );
        let request = request.recv().unwrap();
        assert!(
            request.contains(&format!("host: 127.0.0.1:{port}\r\n")),
            "{request}"
        );
    }

    #[test]
    fn a_mint_waits_for_a_listener_that_is_not_bound_yet() {
        let url = crate::build_dashboard_url("127.0.0.1", 5600, Some("s3cret"));
        let calls = std::cell::Cell::new(0);
        let code = mint_code_with_retry(
            &url,
            "s3cret",
            |_, _| {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    Err(CodeError::NotListening)
                } else {
                    Ok("abc123".to_string())
                }
            },
            Duration::ZERO,
        )
        .expect("the third attempt succeeds");
        assert_eq!(code, "abc123");
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn a_mint_that_was_answered_is_not_retried() {
        // An old server without the endpoint must not be asked five times.
        let url = crate::build_dashboard_url("127.0.0.1", 5600, Some("s3cret"));
        let calls = std::cell::Cell::new(0);
        let result = mint_code_with_retry(
            &url,
            "s3cret",
            |_, _| {
                calls.set(calls.get() + 1);
                Err(CodeError::Unsupported)
            },
            Duration::ZERO,
        );
        assert!(matches!(result, Err(CodeError::Unsupported)));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn the_retry_budget_is_finite() {
        let url = crate::build_dashboard_url("127.0.0.1", 5600, Some("s3cret"));
        let calls = std::cell::Cell::new(0);
        let result = mint_code_with_retry(
            &url,
            "s3cret",
            |_, _| {
                calls.set(calls.get() + 1);
                Err(CodeError::NotListening)
            },
            Duration::ZERO,
        );
        assert!(matches!(result, Err(CodeError::NotListening)));
        assert_eq!(calls.get(), MINT_ATTEMPTS);
    }

    #[test]
    fn a_refused_connection_is_recognized() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        // Windows can take longer than the mint's 2s deadline to report a refusal.
        // Give the OS time to report it when testing the error-chain classifier;
        // a request timeout correctly takes the clean-dashboard fallback instead.
        let error = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
            .post(format!("http://127.0.0.1:{port}/api/0/auth/code"))
            .bearer_auth("s3cret")
            .send()
            .unwrap_err();
        assert!(connection_refused(&error), "{error:?}");
    }

    #[test]
    fn a_closed_port_opens_without_the_key() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let dashboard = crate::build_dashboard_url("127.0.0.1", port, Some("s3cret"));
        // Exercise the real 2s mint deadline and retry policy. Whether the OS
        // reports a refusal or the deadline expires first, neither leaks the key.
        assert_eq!(
            dashboard_target(&dashboard, Some("s3cret")),
            crate::build_dashboard_url("127.0.0.1", port, None)
        );
    }

    #[test]
    fn only_a_plain_token_is_accepted_as_a_code() {
        assert_eq!(
            parse_minted_code(r#"{"code":"abc123","expires_in_secs":30}"#).as_deref(),
            Some("abc123")
        );
        for bad in [
            r#"{"code":"a#b"}"#,
            r#"{"code":"a/b"}"#,
            r#"{"code":""}"#,
            r#"{"nope":1}"#,
            "not json",
        ] {
            assert_eq!(parse_minted_code(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_minted_code_replaces_the_key_in_the_address() {
        let (port, request) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 38\r\n\r\n{\"code\":\"abc123\",\"expires_in_secs\":30}",
        );
        let dashboard = crate::build_dashboard_url("127.0.0.1", port, Some("s3cret"));
        let url = dashboard_target(&dashboard, Some("s3cret"));
        assert_eq!(
            url.as_str(),
            format!("http://127.0.0.1:{port}/#code=abc123")
        );
        let request = request.recv().unwrap();
        assert!(request.starts_with("POST /api/0/auth/code "), "{request}");
        assert!(
            request.contains("authorization: Bearer s3cret"),
            "{request}"
        );
    }

    #[test]
    fn a_server_without_the_endpoint_falls_back_to_the_token_url() {
        for response in [
            "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ] {
            let (port, _) = serve_once(response);
            let fallback = crate::build_dashboard_url("127.0.0.1", port, Some("s3cret"));
            assert_eq!(dashboard_target(&fallback, Some("s3cret")), fallback);
        }
    }

    #[test]
    fn every_open_mints_a_fresh_code_at_the_configured_address() {
        // Linux routes 127/8 to loopback; macOS requires an alias for 127.0.0.2.
        // Exercise the non-default address where it is available without setup.
        let address = if cfg!(target_os = "linux") {
            "127.0.0.2"
        } else {
            "127.0.0.1"
        };
        let (port, requests) = serve(&format!("{address}:0"), vec![
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 17\r\n\r\n{\"code\":\"first1\"}",
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 17\r\n\r\n{\"code\":\"second\"}",
        ]);
        let dashboard = crate::build_dashboard_url(address, port, Some("s3cret"));
        for code in ["first1", "second"] {
            let target = dashboard_target(&dashboard, Some("s3cret"));
            assert_eq!(target.origin(), dashboard.origin());
            assert_eq!(target.query(), None);
            assert_eq!(target.fragment(), Some(format!("code={code}").as_str()));
            let request = requests
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(request.starts_with("POST /api/0/auth/code HTTP/1.1\r\n"));
            assert!(
                request.contains(&format!("host: {address}:{port}\r\n")),
                "{request}"
            );
        }
    }

    #[test]
    fn refused_redirected_or_invalid_code_responses_open_without_the_key() {
        for response in [
            "HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}",
        ] {
            let (port, _) = serve_once(response);
            let dashboard = crate::build_dashboard_url("127.0.0.1", port, Some("s3cret"));
            assert_eq!(
                dashboard_target(&dashboard, Some("s3cret")),
                crate::build_dashboard_url("127.0.0.1", port, None)
            );
        }
    }

    #[test]
    fn without_a_key_the_plain_url_is_used() {
        let plain = crate::build_dashboard_url("127.0.0.1", 1, None);
        assert_eq!(dashboard_target(&plain, None), plain);
    }
}

#[cfg(test)]
mod log_tests {
    use super::{startup_message, MiniEvent};

    #[test]
    fn server_task_failure_explains_that_tracking_stopped() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let join_error = runtime.block_on(async {
            tauri::async_runtime::JoinHandle::Tokio(tokio::spawn(async {
                panic!("test server panic")
            }))
            .await
            .unwrap_err()
        });
        let MiniEvent::ServerFailed { title, message } = MiniEvent::server_task_failed(join_error)
        else {
            panic!("task failure must produce a server failure notification");
        };
        assert_eq!(title, "ActivityWatch Error");
        assert!(
            message.starts_with("ActivityWatch server stopped unexpectedly: "),
            "{message}"
        );
        assert!(message.contains("test server panic"), "{message}");
    }

    #[test]
    fn startup_message_does_not_log_the_api_token() {
        let url = crate::build_dashboard_url("127.0.0.1", 5600, Some("s3cret-api-key"));
        let message = startup_message(&url);
        assert!(
            !message.contains("s3cret-api-key"),
            "mini-mode startup log line leaks the API token: {message}"
        );
        assert!(message.contains("http://127.0.0.1:5600/"), "{message}");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use tao::platform::unix::EventLoopBuilderExtUnix;

    #[test]
    #[ignore = "requires a display; run with xvfb-run and --ignored"]
    fn supporter_choice_controls_mini_menu() {
        let _event_loop = EventLoopBuilder::<()>::with_user_event()
            .with_any_thread(true)
            .build();
        let modules = manager::ModulesSnapshot::new();
        for supporter in [false, true, false] {
            manager::set_supporter(supporter);
            let (menu, _) = build_tray_menu(&modules).unwrap();
            let ids: Vec<_> = menu
                .items()
                .iter()
                .map(|item| item.id().0.clone())
                .collect();
            assert_eq!(
                ids.iter().any(|id| id == manager::SUPPORT_ID),
                !supporter,
                "mini support item must honour supporter={supporter}"
            );
            assert_eq!(ids.last().map(String::as_str), Some("quit"));
        }
    }
}
