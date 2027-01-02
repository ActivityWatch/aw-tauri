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
    if let Some(notice) = crate::port_fallback::notice() {
        show_notification("ActivityWatch is using another port", notice);
    }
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
                    "open" => open_dashboard(dashboard_url.as_str()),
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
