//! A process manager for ActivityWatch
//!
//! Used to start, stop and manage the lifecycle modules like aw-watcher-afk and aw-watcher-window.
//! A module is a process that runs in the background and sends events to the ActivityWatch server.
//!
//! The manager is responsible for starting and stopping the modules, and for keeping track of
//! their state.
//!
//! If a module crashes, the manager will notify the user and ask if they want to restart it.

#[cfg(unix)]
use {
    nix::sys::signal::{self, Signal},
    nix::unistd::Pid,
    std::os::unix::fs::PermissionsExt,
};
#[cfg(windows)]
use {
    std::os::windows::process::CommandExt,
    std::ptr::null_mut,
    winapi::shared::minwindef::{DWORD, FALSE},
    winapi::um::handleapi::CloseHandle,
    winapi::um::jobapi2::{AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject},
    winapi::um::processthreadsapi::{OpenProcess, TerminateProcess},
    winapi::um::winbase::CREATE_NO_WINDOW,
    winapi::um::winnt::{
        JobObjectExtendedLimitInformation, HANDLE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, PROCESS_TERMINATE,
    },
};

use log::{debug, error, info, trace, warn};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{
    mpsc::{channel, Receiver, Sender},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use std::{env, fs, thread};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Wry};

use crate::{get_app_handle, get_config, get_tray_id, module_alert_ui, HANDLE_CONDVAR};
use std::io::{BufRead, BufReader, Read};
use tauri_plugin_notification::NotificationExt;

/// How long a module must run before a crash no longer counts toward the restart limit.
const STABLE_UPTIME: Duration = Duration::from_secs(60);

#[derive(Debug)]
enum ModuleMessage {
    Started {
        name: String,
        pid: u32,
        args: Option<Vec<String>>,
        generation: u64,
    },
    Stopped {
        name: String,
        pid: u32,
        output: std::process::Output,
    },
    /// The spawn requested by `start_module` failed before a process existed. `generation` is
    /// the start it answers, so a late failure from a replaced run is ignored.
    SpawnFailed {
        name: String,
        generation: u64,
    },
    Init {},
    /// Something outside the message loop changed module state (a tray click). Nothing needs
    /// handling; the loop rebuilds the snapshot after every message, which refreshes the
    /// checkmarks so they never disagree with what a click would do.
    Refresh {},
    Notification {
        title: String,
        message: String,
    },
}

/// What an exit the manager didn't ask for leads to, decided under the lock that accepted it.
#[derive(Debug, PartialEq)]
enum CrashPlan {
    /// The module was asked to stop; its exit is not a crash.
    Intentional,
    Restart {
        delay_secs: u64,
        restart_count: u32,
        generation: u64,
    },
    /// Out of automatic retries; the module is left stopped.
    LimitReached { generation: u64 },
}

/// The tray-visible state of one module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModuleView {
    /// The module belongs in the tray's started group: it has run (or a restart is queued),
    /// or a start is in flight.
    pub started: bool,
    /// The module is meant to be running now: running, starting, or queued to restart after a
    /// stop that already signalled the process. Drives the checkmark, so it always matches
    /// what a tray click would do (`handle_system_click` toggles the same value).
    pub requested: bool,
}

/// A lightweight, path-free view of every module's tray state, keyed by module name. This is
/// all the tray and mini-mode event loop need; it is cheap to build and shared via `Arc`
/// instead of cloning the full per-module state on every event.
pub(crate) type ModulesSnapshot = BTreeMap<String, ModuleView>;

#[derive(Debug, Clone)]
pub(crate) enum ManagerEvent {
    ModulesChanged { modules: Arc<ModulesSnapshot> },
    Notification { title: String, message: String },
}

/// Per-module lifecycle state. Replaces the parallel maps that were previously keyed by module
/// name (running/discovered/pid/restart_count/pending_shutdown/args), keeping a single source of
/// truth per module.
#[derive(Debug)]
struct Module {
    /// Path to the module binary (from `discover_modules`); fixed after startup.
    path: PathBuf,
    /// `None` = discovered but never started, `Some(true)` = running, `Some(false)` = started at
    /// least once and currently stopped. Drives the tray grouping (started modules first).
    run_state: Option<bool>,
    pid: Option<u32>,
    /// When the current run started, used to tell a crash loop from a crash after a long run.
    started_at: Option<Instant>,
    /// Automatic restarts since the module last ran stably or was started by hand.
    restart_count: u32,
    /// Incremented on every start request (not on the async `Started` message, which can lag),
    /// so a delayed restart can tell whether the module has been started, and possibly stopped
    /// again, since the crash it was scheduled for.
    generation: u64,
    pending_shutdown: bool,
    /// A spawn has been requested and neither `Started` nor `SpawnFailed` has been handled
    /// yet. `run_state` only changes on `Started`, so without this a second start in that
    /// window would spawn a duplicate process.
    starting: bool,
    /// A start arrived while `starting` and was served by the in-flight spawn. If that spawn
    /// fails, the request is retried once instead of being dropped with the failed attempt.
    start_coalesced: bool,
    /// A start arrived after a stop had already signalled the running process. `run_state`
    /// still reads "running" until that process exits, so the request is remembered and
    /// honoured when the exit arrives instead of being dropped.
    restart_after_exit: bool,
    /// Last-known or configured args, reused on manual or post-crash restart (#131).
    args: Option<Vec<String>>,
}

impl Module {
    /// Whether the module is meant to be running right now: running, starting, or queued to
    /// restart after a stop that already signalled the process. `run_state` alone lags a
    /// restart request (it stays `Some(false)` until the replacement reports `Started`), so
    /// the tray checkmark must use this to agree with `handle_system_click`.
    fn requested_running(&self) -> bool {
        !self.pending_shutdown
            && (self.run_state == Some(true) || self.starting || self.restart_after_exit)
    }

    /// The tray-visible view: whether it belongs in the started group, and whether it is
    /// meant to be running.
    fn view(&self) -> ModuleView {
        ModuleView {
            started: self.run_state.is_some() || self.starting || self.restart_after_exit,
            requested: self.requested_running(),
        }
    }
}

/// Automatic restarts allowed before a module is left stopped.
const MAX_AUTO_RESTARTS: u32 = 3;

/// Tray menu ID for the "Enable notifications" toggle.
pub(crate) const NOTIFY_TOGGLE_ID: &str = "notify_toggle";

/// Tray menu ID for the "Support ActivityWatch" link.
pub(crate) const SUPPORT_ID: &str = "support";
/// `src=tray` attributes the click on the website and at checkout.
pub(crate) const SUPPORT_URL: &str = "https://activitywatch.net/go/?src=tray";

/// Shared notify-enabled state for the tray rebuild path (set from ManagerState).
static NOTIFY_ENABLED_GLOBAL: AtomicBool = AtomicBool::new(false);

/// Shared supporter flag for the tray rebuild path. Set from the settings store
/// (`settings.supporter`, written by aw-webui) before the tray is first built.
static SUPPORTER_GLOBAL: AtomicBool = AtomicBool::new(false);

/// Record whether the user already supports ActivityWatch, so the tray leaves the
/// support item out. Read from the settings store by the caller, which owns the
/// datastore handle. A false value keeps today's behaviour: the item is shown.
pub(crate) fn set_supporter(supporter: bool) {
    SUPPORTER_GLOBAL.store(supporter, AtomicOrdering::Relaxed);
}

/// Whether the user already supports ActivityWatch, so a menu leaves the support
/// item out. Read by both tray builders (normal and `--mini`).
pub(crate) fn is_supporter() -> bool {
    SUPPORTER_GLOBAL.load(AtomicOrdering::Relaxed)
}

#[derive(Debug)]
pub struct ManagerState {
    tx: Sender<ModuleMessage>,
    pub server_port: u16,
    modules: BTreeMap<String, Module>,
    /// Whether aw-notify was started (or should be started) per the settings flag.
    notify_enabled: bool,
}

impl ManagerState {
    fn new(tx: Sender<ModuleMessage>, server_port: u16) -> ManagerState {
        // Seed one entry per discovered module, attaching any configured args. Modules that are
        // configured but not discovered are dropped: `start_module` only starts discovered ones.
        let mut configured_args = configured_modules_args();
        let modules = discover_modules()
            .into_iter()
            .map(|(name, path)| {
                let args = configured_args.remove(&name).flatten();
                let module = Module {
                    path,
                    run_state: None,
                    pid: None,
                    started_at: None,
                    restart_count: 0,
                    generation: 0,
                    pending_shutdown: false,
                    starting: false,
                    start_coalesced: false,
                    restart_after_exit: false,
                    args,
                };
                (name, module)
            })
            .collect();

        ManagerState {
            tx,
            server_port,
            modules,
            notify_enabled: false,
        }
    }

    /// A path-free view of each module's tray state for the tray and mini-mode event loop.
    pub(crate) fn modules_snapshot(&self) -> ModulesSnapshot {
        self.modules
            .iter()
            .map(|(name, module)| (name.clone(), module.view()))
            .collect()
    }

    /// Ask the message loop to refresh the tray/mini view. Called after a click changes state
    /// outside the loop, so the checkmark matches the click's intent at once instead of
    /// waiting for the next Started/Stopped message.
    fn refresh_ui(&self) {
        let _ = self.tx.send(ModuleMessage::Refresh {});
    }

    fn started_module(
        &mut self,
        name: &str,
        pid: u32,
        args: Option<Vec<String>>,
        generation: u64,
    ) -> bool {
        info!("Started module: {name}");
        if let Some(module) = self.modules.get_mut(name) {
            if module.generation != generation {
                // A replaced aw-notify run can still spawn its generic fallback. Do not
                // let it overwrite the replacement, but do stop the otherwise orphaned child.
                debug!("Stopping stale start of {name} (generation {generation})");
                if let Err(e) = send_sigterm(pid) {
                    error!("Failed to send SIGTERM to stale module {name}: {e}");
                }
                return false;
            }
            module.run_state = Some(true);
            module.pid = Some(pid);
            module.starting = false;
            module.start_coalesced = false;
            module.restart_after_exit = false;
            module.started_at = Some(Instant::now());
            module.args = args;
            if module.pending_shutdown {
                // The user stopped it while the spawn was in flight (stop_module had no pid
                // to signal). Stop it now; pending_shutdown stays set so it isn't restarted.
                info!("Stopping {name}: a stop was requested while it was starting");
                if let Err(e) = send_sigterm(pid) {
                    error!("Failed to send SIGTERM to module {name}: {e}");
                }
            }
        } else {
            warn!("Started unknown module {name}, not in discovered set");
            return false;
        }
        debug!("Modules: {:?}", self.modules);
        true
    }
    /// Records that process `pid` of module `name` exited. Returns `false` when the exit is
    /// stale (not the tracked process), in which case the caller must not treat it as a crash.
    fn stopped_module(&mut self, name: &str, pid: u32) -> bool {
        info!("Stopped module: {name} (pid {pid})");
        if let Some(module) = self.modules.get_mut(name) {
            // Drop Stopped messages from a process that is no longer the tracked one.
            // This prevents a delayed exit from an old process clobbering a replacement
            // that was started while the old one was shutting down (rapid toggle race).
            // Started always precedes Stopped from the same spawn thread, so an exit that
            // arrives while no pid is tracked belongs to a process already superseded
            // (set_notify_enabled clears the pid when it starts a replacement).
            if module.pid != Some(pid) {
                debug!(
                    "Ignoring stale Stopped for {name}: pid {pid} ≠ tracked {:?}",
                    module.pid
                );
                return false;
            }
            module.run_state = Some(false);
            module.pid = None;
            // A module that ran for a while before crashing isn't crash-looping, so give it the
            // full set of retries again instead of carrying old crashes forward forever.
            if module
                .started_at
                .take()
                .is_some_and(|t| t.elapsed() >= STABLE_UPTIME)
            {
                module.restart_count = 0;
            }
        }
        true
    }

    /// Decides what an exit of `name` (already accepted by `stopped_module`) leads to. The exit
    /// status doesn't matter: a module that returns 0 on its own (aw-awatcher on X11 when no
    /// window has focus at startup) is as dead as one that crashed. A stop request
    /// (`pending_shutdown`: tray toggle, quit) is the only thing that makes an exit expected.
    /// Runs under the same lock as `stopped_module`, so a start or stop that lands after the
    /// exit cannot change whether this exit counts as intentional or which run it belongs to.
    /// At the restart limit the module is marked stopped here rather than in the alert thread,
    /// so that thread never touches state a later start may own.
    fn plan_after_crash(&mut self, name: &str) -> CrashPlan {
        let Some(module) = self.modules.get_mut(name) else {
            return CrashPlan::Intentional;
        };
        if module.pending_shutdown {
            return CrashPlan::Intentional;
        }
        if module.restart_count < MAX_AUTO_RESTARTS {
            CrashPlan::Restart {
                // Exponential backoff: restart_count 0 -> 2s, 1 -> 4s, 2 -> 8s.
                delay_secs: 2u64.pow(module.restart_count + 1),
                restart_count: module.restart_count,
                generation: module.generation,
            }
        } else {
            module.pending_shutdown = true;
            CrashPlan::LimitReached {
                generation: module.generation,
            }
        }
    }

    /// Whether the alert for a crash of run `generation` still describes the module: no start
    /// has superseded that run and, unless the module was left stopped at the limit, no stop
    /// was requested. Alert threads run after the lock that planned them is released, so
    /// they check this before showing "restarting" or "left stopped".
    fn crash_alert_current(&self, name: &str, generation: u64, left_stopped: bool) -> bool {
        self.modules
            .get(name)
            .is_some_and(|m| m.generation == generation && (left_stopped || !m.pending_shutdown))
    }

    /// Runs the automatic restart planned by `plan_after_crash`, unless the module was started
    /// (and maybe stopped again) since that crash. Returns whether a restart was requested.
    fn restart_after_crash(&mut self, name: &str, restart_count: u32, generation: u64) -> bool {
        let Some(module) = self.modules.get_mut(name) else {
            return false;
        };
        if module.generation != generation || module.pending_shutdown {
            debug!("Skipping automatic restart of {name}: state changed during backoff");
            return false;
        }
        module.restart_count = restart_count + 1;
        // start_module falls back to the args this module was last started with
        self.start_module(name, None);
        true
    }

    /// Records that the spawn requested for `name` failed, so a later start can retry it.
    /// A start coalesced into the failed attempt is retried once now (unless a stop came
    /// after it): the failure may already have happened when that start arrived.
    fn spawn_failed(&mut self, name: &str, generation: u64) {
        let retry = match self.modules.get_mut(name) {
            Some(module) if module.generation != generation => {
                // A replaced run's spawn (e.g. aw-notify's fallback after a re-enable) failed
                // late: the current start is still in flight, so leave its state alone.
                debug!("Ignoring stale spawn failure of {name} (generation {generation})");
                false
            }
            Some(module) => {
                // aw-notify's fallback can fail after Started was reported for its
                // now-reaped --output-only child. No Stopped follows that path, so
                // clear the dead pid here rather than leave the tray running and
                // allow a later stop to signal a potentially recycled pid.
                // Only a module that had started is marked stopped: a first spawn that
                // never produced a child stays "never started", so the tray does not
                // report a run that never existed.
                if module.run_state.is_some() {
                    module.run_state = Some(false);
                }
                module.pid = None;
                module.started_at = None;
                module.starting = false;
                let retry = module.start_coalesced && !module.pending_shutdown;
                module.start_coalesced = false;
                retry
            }
            None => false,
        };
        if retry {
            info!("Retrying {name}: a start was requested while the failed spawn was in flight");
            self.start_module(name, None);
        }
    }

    pub fn start_module(&mut self, name: &str, args: Option<&Vec<String>>) {
        if self.is_module_running(name) {
            // A stop may already have signalled the running process (the start landed
            // between that stop and the exit). `run_state` still reads "running" until the
            // signalled child actually exits, so remember the request and honour it there
            // instead of dropping it as a duplicate start.
            if let Some(module) = self.modules.get_mut(name) {
                if module.pending_shutdown {
                    module.pending_shutdown = false;
                    module.restart_after_exit = true;
                    if args.is_some() {
                        module.args = args.cloned();
                    }
                    debug!("Not starting {name}: it is stopping, will restart on exit");
                }
            }
        } else {
            if let Some(module) = self.modules.get_mut(name) {
                if module.starting {
                    // The in-flight spawn serves this start. It still supersedes a stop made
                    // since that spawn began, or started_module would stop the new process.
                    module.pending_shutdown = false;
                    module.start_coalesced = true;
                    debug!("Not starting {name}: a spawn is already in flight");
                    return;
                }
                module.starting = true;
                module.generation += 1;
                // An explicit start supersedes an earlier stop; a stop requested after this
                // point (before Started is handled) is honoured in started_module.
                module.pending_shutdown = false;
                // Fall back to the last known (or configured) args for this module, so manual
                // tray restarts and post-crash restarts don't silently drop them (#131).
                let effective_args = args.cloned().or_else(|| module.args.clone());
                start_module_thread(
                    name.to_string(),
                    module.path.clone(),
                    effective_args,
                    self.server_port,
                    self.tx.clone(),
                    module.generation,
                );
            } else {
                error!("Module {name} not found in PATH");
            }
        }
    }
    pub fn stop_module(&mut self, name: &str) {
        if let Some(module) = self.modules.get_mut(name) {
            // Mark pending_shutdown unconditionally so a module in backoff (no pid yet)
            // does not restart after its delay expires.
            module.pending_shutdown = true;
            // A start that was waiting for the signalled process to exit is superseded by
            // this stop; otherwise the exit would start a process the user just stopped.
            module.restart_after_exit = false;
            if let Some(pid) = module.pid {
                if let Err(e) = send_sigterm(pid) {
                    error!("Failed to send SIGTERM to module {name}: {e}");
                } else {
                    debug!("Sent SIGTERM to module: {name}");
                }
            }
        }
    }
    /// Stops every module, including pid-less ones: a module waiting out its crash-restart
    /// backoff has no pid, and `stop_module` must mark it so the backoff thread doesn't
    /// respawn it during shutdown. Only modules with a pid get a SIGTERM.
    pub fn stop_modules(&mut self) {
        let names: Vec<String> = self.modules.keys().cloned().collect();
        for name in names {
            self.stop_module(&name);
        }
    }
    /// Honours a start that landed while the module was already being stopped, now that
    /// the signalled process has exited. Returns whether a new run was started.
    fn restart_after_stop_if_requested(&mut self, name: &str) -> bool {
        let requested = self
            .modules
            .get_mut(name)
            .is_some_and(|module| std::mem::take(&mut module.restart_after_exit));
        if requested {
            info!("Restarting {name}: a start was requested while it was stopping");
            self.start_module(name, None);
        }
        requested
    }

    /// Toggles module `name` from a tray click. Returns whether it is now meant to
    /// be running, or `None` if `name` isn't a discovered module.
    pub fn handle_system_click(&mut self, name: &str) -> Option<bool> {
        let Some(module) = self.modules.get(name) else {
            warn!("Ignoring tray click for unknown module {name}");
            return None;
        };
        // Toggle the requested state, not just the last reported process state: an
        // in-flight spawn or queued restart is on, while a pending stop is off even
        // before its process exits. This also makes repeated clicks during startup
        // alternate instead of coalescing every click into another start request.
        // The tray checkmark uses the same value (`ModuleView::requested`).
        if module.requested_running() {
            self.stop_module(name);
            Some(false)
        } else {
            // A manual start is a fresh start: re-arm automatic restarts (even after the limit
            // was hit) and don't report it as a crash recovery.
            if let Some(module) = self.modules.get_mut(name) {
                module.restart_count = 0;
            }
            self.start_module(name, None);
            Some(true)
        }
    }
    fn is_module_running(&self, name: &str) -> bool {
        self.modules
            .get(name)
            .is_some_and(|module| module.run_state == Some(true))
    }

    /// Whether the module is meant to be running right now — the same value the tray
    /// checkmark renders (`ModuleView::requested`). Tray toggles must start from this, not
    /// from `is_module_running`, or a click disagrees with the checkmark while a start or a
    /// stop is still in flight and persists the opposite of what the user saw.
    fn requested_running(&self, name: &str) -> bool {
        self.modules
            .get(name)
            .is_some_and(|module| module.requested_running())
    }

    pub(crate) fn is_notify_enabled(&self) -> bool {
        self.notify_enabled
    }

    /// Apply a new aw-notify opt-in (already written to the settings store by the caller):
    /// update the tray CheckMenuItem, and start/stop aw-notify.
    pub(crate) fn set_notify_enabled(&mut self, enabled: bool) {
        self.notify_enabled = enabled;
        NOTIFY_ENABLED_GLOBAL.store(enabled, AtomicOrdering::Relaxed);
        // Sync the tray checkmark via the cached item
        if let Ok(cache) = TRAY_MENU_CACHE.lock() {
            if let Some(c) = cache.as_ref() {
                if let Some(item) = c.notify_item.as_ref() {
                    let _ = item.set_checked(enabled);
                }
            }
        }
        // Start or stop the module immediately
        if enabled {
            if let Some(module) = self.modules.get_mut("aw-notify") {
                module.restart_count = 0;
                module.pending_shutdown = false;
                // Force into a stopped state so start_module does not treat a
                // process that is still shutting down as "running" and skip the
                // spawn.  aw-notify only connects outward (no owned port), so a
                // brief overlap while the old process exits is harmless.
                module.run_state = Some(false);
                module.pid = None;
            }
            self.start_module("aw-notify", None);
        } else {
            self.stop_module("aw-notify");
        }
    }
}

struct TrayMenuCache {
    // Per-module check items for the running group, keyed by module name, so later events can
    // sync checked-state in place instead of rebuilding the whole tray menu, which previously
    // happened on every Started/Stopped message.
    module_items: HashMap<String, CheckMenuItem<Wry>>,
    // Names of modules in the running group (those started at least once) when the menu was last
    // built. The menu only needs rebuilding when this set changes (a module starts for the first
    // time and must move into the top group); crash-restart loops keep the module in the set and
    // only toggle its checked state, so they take the cheap sync path.
    running_keys: BTreeSet<String>,
    // The notify toggle CheckMenuItem so set_notify_enabled can sync its checked state in-place.
    notify_item: Option<CheckMenuItem<Wry>>,
}

static TRAY_MENU_CACHE: Mutex<Option<TrayMenuCache>> = Mutex::new(None);

fn update_tray_menu(modules: ModulesSnapshot, event_tx: &Option<Sender<ManagerEvent>>) {
    // In mini mode, forward state to the mini event loop instead of Tauri
    if let Some(tx) = event_tx {
        let _ = tx.send(ManagerEvent::ModulesChanged {
            modules: Arc::new(modules),
        });
        return;
    }
    let modules = &modules;
    if crate::is_daemon_mode() {
        return;
    }
    {
        // Wait until setup has stored the app handle; release the lock before building the menu.
        let (lock, cvar) = &*HANDLE_CONDVAR;
        let mut initialized = lock.lock().expect("Failed to lock HANDLE_CONDVAR");
        debug!("Attempting to get app handle");
        while !*initialized {
            initialized = cvar
                .wait(initialized)
                .expect("Failed to wait on condition variable");
        }
    }
    let app = get_app_handle();
    debug!("App handle acquired");

    // Running group = modules that have been started at least once, or whose start is in flight.
    let running_keys: BTreeSet<String> = modules
        .iter()
        .filter(|(_, view)| view.started)
        .map(|(name, _)| name.clone())
        .collect();
    let mut cache = TRAY_MENU_CACHE
        .lock()
        .expect("Failed to lock tray menu cache");
    match cache.as_ref() {
        // Same running group as last build: ordering is unchanged, so only sync checked state.
        Some(c) if c.running_keys == running_keys => {
            for (name, view) in modules.iter() {
                if let Some(item) = c.module_items.get(name) {
                    if let Err(e) = item.set_checked(view.requested) {
                        error!("Failed to update tray checked state for {name}: {e}");
                    }
                }
            }
            trace!("synced tray menu state");
        }
        // First build, or a module joined the running group: rebuild to reorder the menu.
        _ => {
            let (module_items, notify_item) = build_tray_menu(app, modules);
            *cache = Some(TrayMenuCache {
                module_items,
                running_keys,
                notify_item,
            });
            trace!("built tray menu");
        }
    }
}

fn build_tray_menu(
    app: &AppHandle,
    modules: &ModulesSnapshot,
) -> (
    HashMap<String, CheckMenuItem<Wry>>,
    Option<CheckMenuItem<Wry>>,
) {
    let open = MenuItem::with_id(app, "open", "Open Dashboard", true, None::<&str>)
        .expect("failed to create open menu item");
    // Hidden once the user says they already support ActivityWatch. The flag is read
    // from the settings store before the first tray build, so this is start-up state.
    let support = if is_supporter() {
        None
    } else {
        Some(
            MenuItem::with_id(app, SUPPORT_ID, "Support ActivityWatch", true, None::<&str>)
                .expect("failed to create support menu item"),
        )
    };
    let quit = MenuItem::with_id(app, "quit", "Quit ActivityWatch", true, None::<&str>)
        .expect("failed to create quit menu item");

    let mut module_items = HashMap::new();
    let mut modules_submenu_builder = SubmenuBuilder::new(app, "Modules");
    // Started modules first, alphabetically (BTreeMap iterates in key order), each with a checkbox.
    for (module, view) in modules.iter() {
        if view.started {
            let module_menu =
                CheckMenuItem::with_id(app, module, module, true, view.requested, None::<&str>)
                    .expect("Failed to create module menu item");
            modules_submenu_builder = modules_submenu_builder.item(&module_menu);
            module_items.insert(module.clone(), module_menu);
        }
    }

    // Then discovered modules that have never been started, alphabetically.
    for (module, view) in modules.iter() {
        if !view.started {
            let module_menu = MenuItem::with_id(app, module, module, true, None::<&str>)
                .expect("Failed to create module menu item");
            modules_submenu_builder = modules_submenu_builder.item(&module_menu);
        }
    }

    let module_submenu = modules_submenu_builder
        .build()
        .expect("Failed to create module submenu");
    let config_folder = MenuItem::with_id(
        app,
        "config_folder",
        "Open config folder",
        true,
        None::<&str>,
    )
    .expect("Failed to create config folder menu item");

    let log_folder = MenuItem::with_id(app, "log_folder", "Open log folder", true, None::<&str>)
        .expect("Failed to create log folder menu item");
    let autostart_item = crate::autostart::build_menu_item(app);
    let notify_checked = NOTIFY_ENABLED_GLOBAL.load(AtomicOrdering::Relaxed);
    let notify_toggle_item = CheckMenuItem::with_id(
        app,
        NOTIFY_TOGGLE_ID,
        "Enable notifications",
        true,
        notify_checked,
        None::<&str>,
    )
    .expect("Failed to create notify toggle menu item");
    let separator = PredefinedMenuItem::separator(app).expect("Failed to create separator");
    let mut items: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = vec![
        &open,
        &separator,
        &module_submenu,
        &separator,
        &notify_toggle_item,
        &autostart_item,
        &config_folder,
        &log_folder,
        &separator,
    ];
    if let Some(support) = support.as_ref() {
        items.push(support);
    }
    items.push(&quit);

    let menu = Menu::with_items(app, &items).expect("Failed to create tray menu");

    let tray_id = get_tray_id();
    app.tray_by_id(tray_id)
        .expect("Failed to get tray by id")
        .set_menu(Some(menu))
        .expect("Failed to set tray menu");

    (module_items, Some(notify_toggle_item))
}

#[cfg(unix)]
fn send_sigterm(pid: u32) -> Result<(), nix::Error> {
    let pid = Pid::from_raw(pid as i32);
    let res = signal::kill(pid, Signal::SIGTERM);
    if let Err(e) = res {
        Err(e)
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn send_sigterm(pid: u32) -> Result<(), std::io::Error> {
    let pid = pid as DWORD;

    // Open the process with terminate permission
    let process_handle = unsafe { OpenProcess(PROCESS_TERMINATE, FALSE, pid) };

    if process_handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }

    // Terminate the process with exit code 1
    let result = unsafe { TerminateProcess(process_handle, 1) };

    // Close the process handle
    unsafe { CloseHandle(process_handle) };

    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn create_job_object() -> Result<HANDLE, std::io::Error> {
    unsafe {
        // Create a new job object
        let job_handle = CreateJobObjectW(null_mut(), null_mut());
        if job_handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }

        // Set job object to kill all associated processes when it's closed
        let mut job_info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        job_info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let result = SetInformationJobObject(
            job_handle,
            JobObjectExtendedLimitInformation,
            &mut job_info as *mut _ as *mut _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
        );

        if result == 0 {
            CloseHandle(job_handle);
            return Err(std::io::Error::last_os_error());
        }

        Ok(job_handle)
    }
}

/// Have the kernel send SIGTERM to the module if aw-tauri dies.
///
/// PDEATHSIG fires when the *thread* that spawned the child exits, not the process. That holds
/// here because each module thread blocks on its child until the child exits.
///
/// On macOS see the watchdog-based version below; on Windows the job object covers this.
#[cfg(target_os = "linux")]
fn kill_on_parent_death(command: &mut Command) {
    use nix::sys::prctl;
    use std::os::unix::process::CommandExt;

    let parent = nix::unistd::getpid();
    // SAFETY: prctl and getppid are async-signal-safe syscalls and the closure doesn't allocate.
    unsafe {
        command.pre_exec(move || {
            prctl::set_pdeathsig(Signal::SIGTERM)?;
            // aw-tauri may have died between fork and prctl, in which case no signal will come.
            if nix::unistd::getppid() != parent {
                return Err(std::io::Error::other(
                    "aw-tauri exited before module started",
                ));
            }
            Ok(())
        });
    }
}

/// Have modules receive SIGTERM if aw-tauri dies, including by crash, Force Quit or SIGKILL.
///
/// macOS has no PDEATHSIG, so every module joins a process group led by a small watchdog shell.
/// The watchdog polls aw-tauri's pid once a second and, once it's gone, sends SIGTERM to the whole
/// group, which also covers helper processes the modules started themselves.
#[cfg(target_os = "macos")]
fn kill_on_parent_death(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    use std::sync::OnceLock;

    static WATCHDOG_GROUP: OnceLock<Option<i32>> = OnceLock::new();
    let group = *WATCHDOG_GROUP.get_or_init(|| match spawn_watchdog(std::process::id()) {
        Ok(watchdog) => Some(watchdog.id() as i32),
        Err(e) => {
            error!("Failed to start module watchdog; modules may outlive a crash: {e}");
            None
        }
    });
    let Some(group) = group else { return };
    // Joining a group that no longer exists (watchdog killed, no modules left) would make the
    // spawn itself fail, so only join a live one.
    if signal::killpg(Pid::from_raw(group), None).is_ok() {
        command.process_group(group);
    } else {
        warn!("Module watchdog is gone; this module won't be stopped if aw-tauri crashes");
    }
}

/// Spawns the watchdog as the leader of a new process group. It ignores SIGTERM itself so the
/// final `kill -TERM 0` (every process in its group) reaches the modules and then lets it exit.
#[cfg(target_os = "macos")]
fn spawn_watchdog(parent: u32) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let script =
        format!("trap '' TERM; while kill -0 {parent} 2>/dev/null; do sleep 1; done; kill -TERM 0");
    // Long-lived like the modules, so it must not inherit their pipes either.
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    Command::new("/bin/sh")
        .args(["-c", &script])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

// Splits a configured args string, warning (and falling back to no args) on malformed
// quoting instead of silently dropping the args without a diagnostic. On Windows a backslash
// is a path separator, not an escape, so POSIX splitting would turn `C:\Users\me` into
// `C:Usersme` (#343).
fn split_module_args(module_name: &str, args_str: &str) -> Vec<String> {
    let parsed = if cfg!(windows) {
        split_args_literal_backslash(args_str)
    } else {
        shell_words::split(args_str).map_err(|e| e.to_string())
    };
    parsed.unwrap_or_else(|e| {
        warn!("Failed to parse args for module {module_name} ({args_str:?}): {e}");
        Vec::new()
    })
}

// Splits on whitespace, honouring single and double quotes, with backslashes kept literally.
fn split_args_literal_backslash(args_str: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut quote: Option<char> = None;
    for c in args_str.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_arg = true;
            }
            None if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            None => {
                current.push(c);
                in_arg = true;
            }
        }
    }
    if quote.is_some() {
        return Err("missing closing quote".to_string());
    }
    if in_arg {
        args.push(current);
    }
    Ok(args)
}

// Builds the baseline args used whenever a module is started without explicit args (manual
// tray click, or restart after a crash), sourced from both `module_args` and `autostart.modules`
// entries, so modules don't need to be autostarted to get default args (#131). Where a module
// appears in both, the inline args on its `autostart.modules` entry win, since they're the more
// specific setting.
fn configured_modules_args() -> HashMap<String, Option<Vec<String>>> {
    let config = get_config();
    let mut modules_args = HashMap::new();

    for (name, args_str) in config.module_args.iter() {
        if !args_str.is_empty() {
            modules_args.insert(name.clone(), Some(split_module_args(name, args_str)));
        }
    }

    for module_entry in config.autostart.modules.iter() {
        let args_str = module_entry.args();
        if !args_str.is_empty() {
            modules_args.insert(
                module_entry.name().to_string(),
                Some(split_module_args(module_entry.name(), args_str)),
            );
        }
    }

    modules_args
}

#[allow(dead_code)]
pub fn start_manager() -> Arc<Mutex<ManagerState>> {
    start_manager_inner(get_config().port, None, false)
}

#[allow(dead_code)]
pub(crate) fn start_manager_with_port(server_port: u16) -> Arc<Mutex<ManagerState>> {
    start_manager_inner(server_port, None, false)
}

/// Start the manager, honoring the `aw-notify.enabled` flag read from the settings store.
/// When `notify_opt_in` is false, aw-notify is skipped at autostart even if it is listed in
/// `autostart.modules`.
pub(crate) fn start_manager_with_notify(
    server_port: u16,
    notify_opt_in: bool,
) -> Arc<Mutex<ManagerState>> {
    start_manager_inner(server_port, None, notify_opt_in)
}

pub(crate) fn start_manager_with_events(
    server_port: u16,
    event_tx: Sender<ManagerEvent>,
    notify_opt_in: bool,
) -> Arc<Mutex<ManagerState>> {
    start_manager_inner(server_port, Some(event_tx), notify_opt_in)
}

/// The aw-notify module, whose autostart is governed by the `settings.aw-notify.enabled`
/// opt-in flag (shared with aw-webui and the other managers) rather than by `[autostart]`.
pub(crate) const NOTIFY_MODULE: &str = "aw-notify";

/// Modules to start at launch: those listed in `[autostart] modules`, except that aw-notify
/// follows its opt-in flag alone. It is skipped when the flag is off, even if listed, and
/// started when the flag is on and it is installed, even if not listed (so enabling
/// notifications from the tray or the webui sticks across restarts).
fn autostart_names<'a>(
    listed: &[&'a str],
    notify_opt_in: bool,
    notify_discovered: bool,
) -> Vec<&'a str> {
    let mut names: Vec<&'a str> = Vec::new();
    for &name in listed {
        // A repeated entry must not spawn a second process: run_state is only set once
        // the Started message is handled, after this loop.
        if name != NOTIFY_MODULE && !names.contains(&name) {
            names.push(name);
        }
    }
    if notify_opt_in && (notify_discovered || listed.contains(&NOTIFY_MODULE)) {
        names.push(NOTIFY_MODULE);
    }
    names
}

/// Handles a click on a module in the tray's Modules menu (GUI and mini mode).
///
/// aw-notify is routed through its opt-in flag, exactly like the "Enable notifications"
/// toggle: the flag is written to the settings store and the module started/stopped, and
/// `[autostart]` is not touched. Other modules are toggled and the change is saved to
/// `[autostart] modules` in the config file.
pub(crate) fn handle_module_menu_click(
    state: &Mutex<ManagerState>,
    datastore: &aw_datastore::Datastore,
    name: &str,
) {
    let mut s = state.lock().expect("Failed to acquire manager_state lock");
    if name == NOTIFY_MODULE {
        if !s.modules.contains_key(name) {
            warn!("Ignoring tray click for unknown module {name}");
            return;
        }
        // Toggle the requested state the checkmark shows, not the last reported process
        // state: aw-notify stopping still reads running, and aw-notify starting reads
        // stopped, so `is_module_running` would flip the opposite of the visible toggle.
        let enable = !s.requested_running(name);
        if crate::write_notify_enabled(datastore, enable) {
            s.set_notify_enabled(enable);
            s.refresh_ui();
        } else {
            error!("aw-notify toggle aborted: datastore write failed; state unchanged");
        }
        return;
    }
    // Save while still holding the manager lock, so the order of saves always matches
    // the order of toggles (lock order: manager state, then the config PERSIST_LOCK;
    // nothing takes them the other way round).
    if let Some(enabled) = s.handle_system_click(name) {
        crate::config_edit::persist_module_click(name, enabled);
        s.refresh_ui();
    }
}

fn start_manager_inner(
    server_port: u16,
    event_tx: Option<Sender<ManagerEvent>>,
    notify_opt_in: bool,
) -> Arc<Mutex<ManagerState>> {
    let (tx, rx) = channel();
    let state = Arc::new(Mutex::new(ManagerState::new(tx.clone(), server_port)));
    {
        let mut s = state.lock().expect("Failed to acquire manager_state lock");
        s.notify_enabled = notify_opt_in;
    }
    NOTIFY_ENABLED_GLOBAL.store(notify_opt_in, AtomicOrdering::Relaxed);

    // Start the modules. Args come from the baseline computed in ManagerState::new().
    let config = get_config();
    let listed: Vec<&str> = config.autostart.modules.iter().map(|m| m.name()).collect();
    if listed.contains(&NOTIFY_MODULE) && !notify_opt_in {
        info!("Skipping aw-notify autostart: aw-notify.enabled is not true in settings");
    }
    {
        let mut s = state.lock().expect("Failed to acquire manager_state lock");
        let notify_discovered = s.modules.contains_key(NOTIFY_MODULE);
        for name in autostart_names(&listed, notify_opt_in, notify_discovered) {
            s.start_module(name, None);
        }
    }

    // Force an initial tray build even if no modules autostart (no Started message would arrive).
    tx.send(ModuleMessage::Init {})
        .expect("Failed to send \"Module Init\" message");

    let state_clone = Arc::clone(&state);
    thread::spawn(move || {
        handle(rx, state_clone, event_tx);
    });
    state
}

fn handle(
    rx: Receiver<ModuleMessage>,
    state: Arc<Mutex<ManagerState>>,
    event_tx: Option<Sender<ManagerEvent>>,
) {
    loop {
        let msg = rx.recv().expect("Failed to receive Module message");
        let state_clone = Arc::clone(&state);

        // aw-notify notifications are forwarded directly without touching tray state
        if let ModuleMessage::Notification { title, message } = msg {
            route_notification(&event_tx, &title, &message);
            continue;
        }

        let event_tx_for_restart = event_tx.clone();
        let snapshot = {
            let mut state_guard = state.lock().expect("Failed to acquire manager_state lock");
            match msg {
                ModuleMessage::Started {
                    name,
                    pid,
                    args,
                    generation,
                } => {
                    // Capture whether this start follows a crash restart before clearing state.
                    let was_recovery = state_guard
                        .modules
                        .get(&name)
                        .is_some_and(|m| m.restart_count > 0 && !m.pending_shutdown);
                    let current = state_guard.started_module(&name, pid, args, generation);
                    if current && was_recovery {
                        // Module came back after a crash — update the open alert window in place.
                        show_module_recovered(&event_tx, &name);
                    }
                }
                ModuleMessage::Stopped { name, pid, output } => {
                    let current = state_guard.stopped_module(&name, pid);
                    let name_clone = name.clone();
                    let exited_zero = output.status.success();
                    // Exit status only changes how loudly we log. Whether to restart depends on
                    // whether a stop was requested (see `ManagerState::plan_after_crash`).
                    if exited_zero {
                        info!("Module {name} exited with status 0");
                    } else {
                        // Restart path logs up to 3 attempt lines; keep this at debug to avoid spam.
                        debug!("Module {name} exited with error status");
                    }
                    if !current {
                        // A superseded process exiting is neither a crash nor a clean stop.
                    } else if state_guard.restart_after_stop_if_requested(&name) {
                        // A start landed while this process was being stopped; it is
                        // running again, so the exit is neither a crash nor a final stop.
                    } else {
                        let plan = state_guard.plan_after_crash(&name);
                        match plan {
                            CrashPlan::Intentional => {}
                            CrashPlan::Restart {
                                delay_secs: secs,
                                restart_count,
                                generation,
                            } => {
                                thread::spawn(move || {
                                    let current = state_clone
                                        .lock()
                                        .expect("Failed to acquire manager_state lock")
                                        .crash_alert_current(&name_clone, generation, false);
                                    if !current {
                                        debug!("Skipping crash alert for {name_clone}: stopped or restarted since");
                                        return;
                                    }
                                    let attempt = restart_count + 1;
                                    // One log line per restart attempt (max 3 total with limit case).
                                    let how = if exited_zero { "exited" } else { "crashed" };
                                    error!(
                                        "Module {name_clone} {how} unexpectedly (attempt {attempt} of {MAX_AUTO_RESTARTS}); restarting in {secs}s"
                                    );
                                    show_module_warning(
                                        &event_tx_for_restart,
                                        &name_clone,
                                        &format!(
                                            "Stopped unexpectedly. Restarting in {secs} seconds…\n\
                                             Automatic retry {attempt} of {MAX_AUTO_RESTARTS} — you don’t need to do anything yet."
                                        ),
                                        module_alert_ui::StatusKind::Warning,
                                    );

                                    thread::sleep(Duration::from_secs(secs));

                                    // The user may have started the module during the backoff (and
                                    // maybe stopped it again, or it crashed and scheduled its own
                                    // retry). Any start since the crash supersedes this retry.
                                    state_clone
                                        .lock()
                                        .expect("Failed to acquire manager_state lock")
                                        .restart_after_crash(
                                            &name_clone,
                                            restart_count,
                                            generation,
                                        );
                                });
                            }
                            CrashPlan::LimitReached { generation } => {
                                // Restart limit reached — update UI; no 4th log line (cap is 3).
                                thread::spawn(move || {
                                    let current = state_clone
                                        .lock()
                                        .expect("Failed to acquire manager_state lock")
                                        .crash_alert_current(&name_clone, generation, true);
                                    if !current {
                                        debug!("Skipping restart-limit alert for {name_clone}: started since");
                                        return;
                                    }
                                    show_module_warning(
                                        &event_tx_for_restart,
                                        &name_clone,
                                        &format!(
                                            "Couldn’t restart after several tries, so it was left stopped.\n\n\
                                             Open the ActivityWatch tray menu and choose Open log folder, \
                                             then check the log for “{name_clone}” for the error details."
                                        ),
                                        module_alert_ui::StatusKind::Warning,
                                    );
                                });
                            }
                        }
                    }
                    debug!(
                        "Module {name} stdout: {}",
                        String::from_utf8_lossy(&output.stdout)
                    );
                    if exited_zero {
                        debug!(
                            "Module {name} stderr: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    } else {
                        error!(
                            "Module {name} stderr: {}",
                            String::from_utf8_lossy(&output.stderr)
                        );
                    }
                }
                ModuleMessage::SpawnFailed { name, generation } => {
                    state_guard.spawn_failed(&name, generation)
                }
                ModuleMessage::Init {} | ModuleMessage::Refresh {} => {}
                // Already handled above via early-continue
                ModuleMessage::Notification { .. } => unreachable!(),
            }

            // Build the snapshot only if something will consume it: the mini event loop
            // (event_tx) or the Tauri tray (GUI mode). In --daemon mode nobody does, so skip it.
            if event_tx.is_some() || !crate::is_daemon_mode() {
                Some(state_guard.modules_snapshot())
            } else {
                None
            }
        };
        if let Some(snapshot) = snapshot {
            update_tray_menu(snapshot, &event_tx);
        }
    }
}

fn start_module_thread(
    name: String,
    path: PathBuf,
    custom_args: Option<Vec<String>>,
    server_port: u16,
    tx: Sender<ModuleMessage>,
    generation: u64,
) {
    // Special handling for aw-notify module
    if name == "aw-notify" {
        info!("Using special aw-notify handler for module: {name}");
        start_notify_module_thread(name, path, custom_args, server_port, tx, generation);
        return;
    }

    start_generic_module_thread(name, path, custom_args, server_port, tx, generation);
}

fn start_generic_module_thread(
    name: String,
    path: PathBuf,
    custom_args: Option<Vec<String>>,
    server_port: u16,
    tx: Sender<ModuleMessage>,
    generation: u64,
) {
    thread::spawn(move || {
        // Create job object on Windows to ensure child dies with parent
        #[cfg(windows)]
        let job_handle = match create_job_object() {
            Ok(handle) => Some(handle),
            Err(e) => {
                error!("Failed to create job object for {name}: {e}");
                None
            }
        };

        // Start the child process
        let mut command = Command::new(&path);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        kill_on_parent_death(&mut command);

        // Use custom args if provided, otherwise only pass port arg if it's not the default (5600)
        if let Some(ref args) = custom_args {
            command.args(args);
        } else if server_port != 5600 {
            command.args(["--port", server_port.to_string().as_str()]);
        }

        // Set creation flags on Windows to hide console window
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);

        // Pipe stderr too: it's where modules report why they crashed, and when inherited it went
        // to aw-tauri's own stderr, which is /dev/null for a GUI app.
        let child = {
            let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
        };

        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                error!("Failed to start module {name}: {e}");
                let _ = tx.send(ModuleMessage::SpawnFailed {
                    name: name.clone(),
                    generation,
                });
                #[cfg(windows)]
                if let Some(handle) = job_handle {
                    unsafe {
                        CloseHandle(handle);
                    }
                }
                return;
            }
        };

        let child_pid = child.id();

        // On Windows, assign child to job object
        #[cfg(windows)]
        if let Some(handle) = job_handle {
            use std::os::windows::io::AsRawHandle;
            let child_handle = child.as_raw_handle() as HANDLE;
            unsafe {
                if AssignProcessToJobObject(handle, child_handle) == 0 {
                    error!(
                        "Failed to assign child process to job object: {:?}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }

        // Send a message to the manager that the module has started
        tx.send(ModuleMessage::Started {
            name: name.to_string(),
            pid: child_pid,
            args: custom_args,
            generation,
        })
        .expect("Failed to send Module Started message");

        // Drain both pipes on their own threads, keeping only a bounded tail of each for the crash
        // log. wait_with_output() would buffer everything a module prints for its whole run,
        // which for a watcher can be weeks.
        let stdout = child.stdout.take().expect("Failed to get stdout");
        let stdout_reader = thread::spawn(move || read_tail(stdout, OUTPUT_TAIL_BYTES));
        let stderr = child.stderr.take().expect("Failed to get stderr");
        let stderr_reader = thread::spawn(move || read_tail(stderr, OUTPUT_TAIL_BYTES));

        // Wait for the child to exit
        let status = child.wait().expect("Failed to wait on child process");
        let output = std::process::Output {
            status,
            stdout: stdout_reader.join().unwrap_or_default(),
            stderr: stderr_reader.join().unwrap_or_default(),
        };

        // Clean up job handle on Windows
        #[cfg(windows)]
        if let Some(handle) = job_handle {
            unsafe {
                CloseHandle(handle);
            }
        }

        // Send the process output to the manager
        tx.send(ModuleMessage::Stopped {
            name: name.to_string(),
            pid: child_pid,
            output,
        })
        .expect("Failed to send module stopped message");
    });
}

fn start_notify_module_thread(
    name: String,
    path: PathBuf,
    custom_args: Option<Vec<String>>,
    server_port: u16,
    tx: Sender<ModuleMessage>,
    generation: u64,
) {
    thread::spawn(move || {
        // Create job object on Windows to ensure child dies with parent
        #[cfg(windows)]
        let job_handle = match create_job_object() {
            Ok(handle) => Some(handle),
            Err(e) => {
                error!("Failed to create job object for {name}: {e}");
                None
            }
        };

        // Start the child process with --output-only flag
        let mut command = Command::new(&path);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        kill_on_parent_death(&mut command);

        // Always add --output-only flag for aw-notify
        let mut args = vec!["--output-only".to_string()];

        // Add port argument if not default (5600)
        if server_port != 5600 {
            args.push("--port".to_string());
            args.push(server_port.to_string());
        }

        // Add any custom args
        if let Some(ref custom) = custom_args {
            args.extend_from_slice(custom);
        }

        command.args(&args);

        // Set creation flags on Windows to hide console window
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);

        let child = {
            let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
        };
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                // An unsupported --output-only is detected after exit (below), not here: spawn
                // errors are OS errors and never contain the child's usage message.
                error!("Failed to start module {name}: {e}");
                let _ = tx.send(ModuleMessage::SpawnFailed {
                    name: name.clone(),
                    generation,
                });
                #[cfg(windows)]
                if let Some(handle) = job_handle {
                    unsafe {
                        CloseHandle(handle);
                    }
                }
                return;
            }
        };

        // On Windows, assign child to job object
        #[cfg(windows)]
        if let Some(handle) = job_handle {
            use std::os::windows::io::AsRawHandle;
            let child_handle = child.as_raw_handle() as HANDLE;
            unsafe {
                if AssignProcessToJobObject(handle, child_handle) == 0 {
                    error!(
                        "Failed to assign child process to job object: {:?}",
                        std::io::Error::last_os_error()
                    );
                }
            }
        }

        // Report the caller-provided args, NOT the internally-expanded `args`: the
        // `--output-only`/`--port` flags are re-added on every start, so storing the expanded
        // command line would re-inject them and compound across a stop/start or restart (the
        // module would be relaunched with duplicated flags and fail to come back up).
        let child_pid = child.id();
        tx.send(ModuleMessage::Started {
            name: name.to_string(),
            pid: child_pid,
            args: custom_args.clone(),
            generation,
        })
        .expect("Failed to send module started message");

        // Drain stderr concurrently: aw-notify logs there, and if nothing reads the pipe it fills
        // up (~64 KiB) and the child blocks on its next log write while we wait on stdout.
        let stderr = child.stderr.take().expect("Failed to get stderr");
        let stderr_reader = thread::spawn(move || read_tail(stderr, OUTPUT_TAIL_BYTES));

        let stdout = child.stdout.take().expect("Failed to get stdout");
        let reader = BufReader::new(stdout);

        for line in reader.lines() {
            match line {
                Ok(line_str) => {
                    info!("aw-notify output: {}", line_str);
                    if line_str.starts_with("{") {
                        if let Ok(notification) =
                            serde_json::from_str::<serde_json::Value>(&line_str)
                        {
                            info!("aw-notify notification: {}", notification);
                            if let (Some(title), Some(message)) = (
                                notification.get("title").and_then(|t| t.as_str()),
                                notification.get("message").and_then(|m| m.as_str()),
                            ) {
                                tx.send(ModuleMessage::Notification {
                                    title: title.to_string(),
                                    message: message.to_string(),
                                })
                                .expect("Failed to send notification message");
                                info!(
                                    "Parsed JSON notification: title='{}', message length={}",
                                    title,
                                    message.len()
                                );
                            } else {
                                debug!("JSON notification missing title or message fields");
                            }
                        } else {
                            debug!("Failed to parse JSON line: {}", line_str);
                        }
                    }
                }
                Err(e) => {
                    error!("Failed to read line from aw-notify: {}", e);
                }
            }
        }

        // Wait for the child to exit
        let status = child.wait().expect("Failed to wait on child");
        let output = std::process::Output {
            status,
            // stdout was consumed line by line above
            stdout: Vec::new(),
            stderr: stderr_reader.join().unwrap_or_default(),
        };

        // Check if the process failed due to unsupported --output-only flag
        // Exit code 2 is commonly used by clap/click for argument errors
        if output.status.code() == Some(2) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("No such option: --output-only") {
                info!("aw-notify module doesn't support --output-only, falling back to default behavior");

                // Clean up job handle before fallback
                #[cfg(windows)]
                if let Some(handle) = job_handle {
                    unsafe {
                        CloseHandle(handle);
                    }
                }
                // Fallback to generic module handler
                start_generic_module_thread(name, path, custom_args, server_port, tx, generation);
                return;
            }
        }

        // Clean up job handle on Windows
        #[cfg(windows)]
        if let Some(handle) = job_handle {
            unsafe {
                CloseHandle(handle);
            }
        }

        // Send the process output to the manager
        tx.send(ModuleMessage::Stopped {
            name: name.to_string(),
            pid: child_pid,
            output,
        })
        .expect("Failed to send module stopped message");
    });
}

/// Serializes module spawns. On macOS, std creates a child's stdio pipes with pipe() and only then
/// marks them close-on-exec, so a module spawned at the same moment from another thread can
/// inherit them. The pipe then stays open after its module exits, the reader never sees EOF, and
/// the Stopped message is delayed until the other module exits too.
static SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// How much of a module's stdout/stderr to keep for crash diagnostics.
const OUTPUT_TAIL_BYTES: usize = 64 * 1024;

/// Reads `reader` to EOF, keeping only the last `max` bytes so a chatty module can't grow memory
/// without bound over a long run.
fn read_tail(mut reader: impl Read, max: usize) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > max {
                    tail.drain(..tail.len() - max);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                warn!("Failed to read module output: {e}");
                break;
            }
        }
    }
    tail
}

/// Route a notification: send via ManagerEvent channel (mini mode) or Tauri (GUI mode).
fn route_notification(event_tx: &Option<Sender<ManagerEvent>>, title: &str, message: &str) {
    if let Some(tx) = event_tx {
        let _ = tx.send(ManagerEvent::Notification {
            title: title.to_string(),
            message: message.to_string(),
        });
        return;
    }
    send_tauri_notification(title, message);
}

/// Compact one-line text for tray notifications (no multi-line body).
fn notification_summary(module_name: &str, message: &str) -> String {
    let first_line = message.lines().next().unwrap_or(message).trim();
    format!("{module_name}: {first_line}")
}

/// Route a module crash warning: mini → notification, daemon → log, GUI → replaceable webview.
fn show_module_warning(
    event_tx: &Option<Sender<ManagerEvent>>,
    module_name: &str,
    message: &str,
    kind: module_alert_ui::StatusKind,
) {
    if let Some(tx) = event_tx {
        let _ = tx.send(ManagerEvent::Notification {
            title: "ActivityWatch".to_string(),
            message: notification_summary(module_name, message),
        });
        return;
    }
    if crate::is_daemon_mode() {
        warn!("{module_name}: {message}");
        return;
    }
    let app = get_app_handle();
    module_alert_ui::show_or_update(app, module_name, message, kind);
}

/// Update the module-alert UI when a module comes back after a crash restart.
/// Does not open a new window if the user already dismissed it.
fn show_module_recovered(event_tx: &Option<Sender<ManagerEvent>>, module_name: &str) {
    let message = "Back up and running again.";
    if let Some(tx) = event_tx {
        let _ = tx.send(ManagerEvent::Notification {
            title: "ActivityWatch".to_string(),
            message: format!("{module_name}: running again"),
        });
        return;
    }
    if crate::is_daemon_mode() {
        info!("{module_name}: recovered and running again");
        return;
    }
    let app = get_app_handle();
    module_alert_ui::update_if_open(app, module_name, message, module_alert_ui::StatusKind::Ok);
}

fn send_tauri_notification(title: &str, message: &str) {
    if crate::is_daemon_mode() {
        info!(
            "Notification (suppressed in daemon mode): {} — {}",
            title, message
        );
        return;
    }
    let result = get_app_handle()
        .notification()
        .builder()
        .title(title)
        .body(message)
        .show();

    match result {
        Ok(_) => {
            trace!(
                "Sent notification: title='{}', message preview='{}'",
                title,
                message.lines().next().unwrap_or("")
            );
        }
        Err(e) => {
            error!("Failed to send notification: {}", e);
        }
    }
}

#[cfg(unix)]
fn discover_modules() -> BTreeMap<String, PathBuf> {
    let excluded = [
        "aw-tauri",
        "aw-client",
        "aw-cli",
        "aw-qt",
        "aw-server",
        "aw-server-rust",
        "aw-watcher-window-macos",
    ];
    let config = crate::get_config();

    let path = env::var_os("PATH").unwrap_or_default();
    let mut paths = env::split_paths(&path).collect::<Vec<_>>();

    // Always include install-relative paths at runtime (not only those snapshotted into
    // config.toml on first run) so upgrades find bundled modules. Prepend so they beat PATH.
    // Config discovery_paths are prepended after this and take higher priority.
    for path in crate::dirs::get_install_discovery_paths() {
        if !paths.contains(&path) {
            paths.insert(0, path);
        }
    }

    // check each path in discovery_paths and add it to the start of the paths list if it's not already there
    for path in config.discovery_paths.iter() {
        if !paths.contains(path) {
            paths.insert(0, path.to_owned());
        }
    }

    // Create new PATH-like string
    let new_paths = env::join_paths(paths).unwrap_or_default();

    // Search starting with PATH entries
    let found_modules = find_modules_in(env::split_paths(&new_paths).collect(), &excluded);

    debug!(
        "Discovered modules: {:?}",
        found_modules.keys().collect::<Vec<_>>()
    );
    found_modules
}

/// Searches `dirs_to_search`, and any `aw-*` subdirectories, for executable `aw-*` modules.
#[cfg(unix)]
pub(crate) fn find_modules_in(roots: Vec<PathBuf>, excluded: &[&str]) -> BTreeMap<String, PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let mut found_modules = BTreeMap::new();
    // Use (device, inode) pairs for cycle detection (works across filesystems)
    let mut visited_inodes = HashSet::new();

    // `roots` is in priority order (as for find_windows_modules_in): search them in that
    // order, depth-first within each, and keep the first find of a name. A directory that
    // is reachable from several roots is then attributed to the highest-priority one.
    for root in roots {
        let mut dirs_to_search = vec![root];
        while let Some(dir) = dirs_to_search.pop() {
            // Use (device, inode) tuple to detect cycles (works across different filesystems)
            if let Ok(metadata) = fs::metadata(&dir) {
                let id = (metadata.dev(), metadata.ino());
                if !visited_inodes.insert(id) {
                    continue; // Already visited this directory
                }
            } else {
                continue; // Can't access directory
            }

            // Look for aw-* executables in this directory
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.filter_map(Result::ok) {
                    // Filter by name before touching metadata: PATH holds thousands of entries and
                    // only a handful are aw-*, so this skips a stat call for almost all of them.
                    let file_name = match entry.file_name().into_string() {
                        Ok(name) if name.starts_with("aw-") => name,
                        _ => continue,
                    };
                    let path = entry.path();

                    // Follow symlinks: a symlink's own mode is always 0o777 on Linux, so checking it
                    // (as entry.metadata() would) accepted any aw-* link, even one to a
                    // non-executable or missing file, and never descended into linked directories.
                    let metadata = match fs::metadata(&path) {
                        Ok(m) => m,
                        Err(_) => continue, // broken symlink or unreadable
                    };

                    // If it's a directory starting with "aw-", add to search stack
                    if metadata.is_dir() {
                        dirs_to_search.push(path);
                    }
                    // If it's an executable file
                    else if metadata.is_file() {
                        // Skip if has extension or is excluded
                        if file_name.contains('.') || excluded.contains(&file_name.as_str()) {
                            continue;
                        }

                        // Check if executable
                        let is_executable = metadata.permissions().mode() & 0o111 != 0;
                        if is_executable {
                            found_modules.entry(file_name).or_insert(path);
                        }
                    }
                }
            }
        }
    }

    found_modules
}

#[cfg(windows)]
fn discover_modules() -> BTreeMap<String, PathBuf> {
    let excluded = [
        "aw-tauri",
        "aw-client",
        "aw-cli",
        "aw-qt",
        "aw-server",
        "aw-server-rust",
    ];
    let config = crate::get_config();

    let path = env::var_os("PATH").unwrap_or_default();
    let mut paths = env::split_paths(&path).collect::<Vec<_>>();

    // check each path in discovery_paths and add it to the start of the paths list if it's not already there
    for path in config.discovery_paths.iter() {
        if !paths.contains(path) {
            paths.insert(0, path.to_owned());
        }
    }

    // Always include install-relative paths at runtime (see unix discover_modules),
    // and give them the highest priority. Otherwise a same-named watcher in another
    // discovery path wins over the one bundled with this aw-tauri, e.g. a stale
    // classic (aw-qt) install in Programs\ActivityWatch, which is in the default
    // discovery_paths (and in every config.toml written on first run).
    for path in crate::dirs::get_install_discovery_paths() {
        paths.retain(|p| p != &path);
        paths.insert(0, path);
    }

    find_windows_modules_in(&paths, &excluded)
}

/// Finds `aw-*.exe` modules in `roots` and their `aw-*` subdirectories.
///
/// `roots` is in priority order: when two roots provide the same module, the
/// one from the earlier root wins. Roots are searched in that order and the
/// first find of a name is kept, so a directory reachable from several roots
/// (e.g. a bundled watcher dir that is also on `%PATH%`) is attributed to the
/// highest-priority one.
#[cfg(any(windows, test))]
fn find_windows_modules_in(roots: &[PathBuf], excluded: &[&str]) -> BTreeMap<String, PathBuf> {
    let mut found_modules = BTreeMap::new();
    let mut visited_dirs = HashSet::new();

    for root in roots {
        // Depth-first within each root
        let mut dirs_to_search = vec![root.clone()];
        while let Some(dir) = dirs_to_search.pop() {
            // Skip if already visited (from this or a higher-priority root)
            if !visited_dirs.insert(dir.clone()) {
                continue;
            }

            // Look for aw-* executables in this directory
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                // Filter by name before touching metadata: PATH holds thousands of entries and
                // only a handful are aw-*, so this skips a stat call for almost all of them.
                let file_name = match entry.file_name().into_string() {
                    Ok(name) if name.starts_with("aw-") => name,
                    _ => continue,
                };
                let path = entry.path();

                let Ok(metadata) = fs::metadata(&path) else {
                    continue;
                };
                // If it's a directory starting with "aw-", add to search stack
                if metadata.is_dir() {
                    dirs_to_search.push(path);
                }
                // If it's an executable file
                else if metadata.is_file() {
                    // Extract name without .exe suffix
                    let Some(name) = file_name.strip_suffix(".exe") else {
                        continue;
                    };
                    let name = name.to_lowercase();

                    // Skip if excluded
                    if excluded.contains(&name.as_str()) {
                        continue;
                    }

                    found_modules.entry(name).or_insert(path);
                }
            }
        }
    }

    found_modules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_backslash_split_keeps_windows_paths() {
        assert_eq!(
            split_args_literal_backslash(r"--dir C:\Users\me\x").unwrap(),
            vec!["--dir".to_string(), r"C:\Users\me\x".to_string()]
        );
    }

    #[test]
    fn literal_backslash_split_honours_quotes() {
        assert_eq!(
            split_args_literal_backslash(r#"--dir "C:\Program Files\aw" --name 'a b' """#).unwrap(),
            vec![
                "--dir".to_string(),
                r"C:\Program Files\aw".to_string(),
                "--name".to_string(),
                "a b".to_string(),
                String::new(),
            ]
        );
        assert!(split_args_literal_backslash(r#"--dir "C:\x"#).is_err());
        assert!(split_args_literal_backslash("  ").unwrap().is_empty());
    }

    #[test]
    fn literal_backslash_split_migration_examples() {
        // POSIX escapes are deliberately not interpreted on Windows.
        assert_eq!(
            split_args_literal_backslash(r"--name a\ b").unwrap(),
            ["--name", r"a\", "b"]
        );
        assert_eq!(
            split_args_literal_backslash(r#"--name "a b""#).unwrap(),
            ["--name", "a b"]
        );
        assert_eq!(
            split_args_literal_backslash(r#"--format '{"a": 1}' "#).unwrap(),
            ["--format", r#"{"a": 1}"#]
        );
        // Adjacent quoted segments allow both quote types in the same argument.
        assert_eq!(
            split_args_literal_backslash(r#"'it'"'"'s "quoted"'"#).unwrap(),
            [r#"it's "quoted""#]
        );
    }

    fn state_with_module(
        name: &str,
        restart_count: u32,
        started_at: Option<Instant>,
    ) -> ManagerState {
        let module = Module {
            path: PathBuf::from("/nonexistent"),
            run_state: Some(true),
            pid: Some(1234),
            started_at,
            restart_count,
            generation: 1,
            pending_shutdown: false,
            starting: false,
            start_coalesced: false,
            restart_after_exit: false,
            args: None,
        };
        ManagerState {
            tx: channel().0,
            server_port: 5600,
            modules: BTreeMap::from([(name.to_string(), module)]),
            notify_enabled: false,
        }
    }

    #[test]
    fn crash_after_stable_run_resets_restart_count() {
        let mut state =
            state_with_module("aw-watcher", 3, Instant::now().checked_sub(STABLE_UPTIME));
        state.stopped_module("aw-watcher", 1234);
        assert_eq!(state.modules["aw-watcher"].restart_count, 0);
    }

    #[test]
    fn manual_start_resets_restart_count() {
        let mut state = state_with_module("aw-watcher", 3, None);
        state.stopped_module("aw-watcher", 1234);
        state.stop_module("aw-watcher");
        assert_eq!(state.handle_system_click("aw-watcher"), Some(true));
        assert_eq!(state.modules["aw-watcher"].restart_count, 0);
        assert!(!state.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    fn stale_restart_limit_does_not_cancel_manual_start() {
        let mut state = state_with_module("aw-watcher", 3, None);
        state.stopped_module("aw-watcher", 1234);
        // The limit decision is made under the exit handler's lock, before a manual
        // start can arrive. Its later alert must not describe the replacement.
        let CrashPlan::LimitReached { generation } = state.plan_after_crash("aw-watcher") else {
            panic!("expected restart limit");
        };
        assert_eq!(state.handle_system_click("aw-watcher"), Some(true));

        assert!(!state.crash_alert_current("aw-watcher", generation, true));
        let module = &state.modules["aw-watcher"];
        assert!(!module.pending_shutdown);
        assert_eq!(module.restart_count, 0);
    }

    #[test]
    fn restart_limit_does_not_warn_after_stop() {
        let mut state = state_with_module("aw-watcher", 3, None);
        state.stopped_module("aw-watcher", 1234);
        state.stop_modules();
        assert!(matches!(
            state.plan_after_crash("aw-watcher"),
            CrashPlan::Intentional
        ));
        assert!(state.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    fn restart_limit_stops_current_generation() {
        let mut state = state_with_module("aw-watcher", 3, None);
        state.stopped_module("aw-watcher", 1234);
        let generation = state.modules["aw-watcher"].generation;
        assert!(matches!(
            state.plan_after_crash("aw-watcher"),
            CrashPlan::LimitReached { generation: g } if g == generation
        ));
        assert!(state.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    fn notify_click_toggles_the_state_the_checkmark_shows() {
        let datastore = aw_datastore::Datastore::new_in_memory(false);

        // Stopping: the process has been signalled but has not exited, so the checkmark
        // reads "off". A click must turn aw-notify back on instead of persisting the
        // watcher as disabled and re-sending SIGTERM.
        let mut stopping = state_with_module("aw-notify", 0, None);
        stopping
            .modules
            .get_mut("aw-notify")
            .unwrap()
            .pending_shutdown = true;
        let state = Mutex::new(stopping);
        handle_module_menu_click(&state, &datastore, "aw-notify");
        assert!(
            crate::read_notify_enabled(&datastore),
            "a click on a stopping aw-notify must persist it as enabled"
        );
        {
            let s = state.lock().unwrap();
            assert!(s.modules["aw-notify"].requested_running());
        }

        // Starting: a spawn is in flight, so the checkmark reads "on". A click must turn
        // it off instead of persisting it as enabled and coalescing into that spawn.
        let mut starting = state_with_module("aw-notify", 0, None);
        {
            let module = starting.modules.get_mut("aw-notify").unwrap();
            module.run_state = None;
            module.pid = None;
            module.starting = true;
        }
        let state = Mutex::new(starting);
        handle_module_menu_click(&state, &datastore, "aw-notify");
        assert!(
            !crate::read_notify_enabled(&datastore),
            "a click on a starting aw-notify must persist it as disabled"
        );
        {
            let s = state.lock().unwrap();
            assert!(s.modules["aw-notify"].pending_shutdown);
        }

        datastore.close();
    }

    #[test]
    fn autostart_names_follow_notify_opt_in() {
        let listed = ["aw-awatcher", "aw-notify", "aw-sync"];
        // Listed but not opted in: skipped.
        assert_eq!(
            autostart_names(&listed, false, true),
            ["aw-awatcher", "aw-sync"]
        );
        // Opted in: started once, whether listed or not.
        assert_eq!(
            autostart_names(&listed, true, true),
            ["aw-awatcher", "aw-sync", "aw-notify"]
        );
        assert_eq!(
            autostart_names(&["aw-awatcher"], true, true),
            ["aw-awatcher", "aw-notify"]
        );
        // Opted in but not installed (and not listed): nothing to start.
        assert_eq!(
            autostart_names(&["aw-awatcher"], true, false),
            ["aw-awatcher"]
        );
        assert_eq!(
            autostart_names(&["aw-awatcher"], false, true),
            ["aw-awatcher"]
        );
    }

    /// Waits up to five seconds for `child` to exit and returns how it exited.
    #[cfg(unix)]
    fn wait_with_timeout(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("try_wait") {
                return Some(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn stop_modules_marks_pidless_module_in_backoff() {
        // A crashed module waiting out its restart backoff has no pid. Quit must still
        // mark it, or the backoff thread wakes and respawns it during shutdown.
        let mut state = state_with_module("aw-watcher", 2, None);
        state.modules.get_mut("aw-watcher").unwrap().pid = None;
        state.stop_modules();
        assert!(
            state.modules["aw-watcher"].pending_shutdown,
            "a module in crash backoff must not restart after quit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stop_modules_terminates_late_started_module() {
        let mut state = state_with_module("aw-watcher", 2, None);
        state.modules.get_mut("aw-watcher").unwrap().pid = None;
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();

        // The spawn happened, but its Started message is still queued when Quit runs.
        state.stop_modules();
        state.started_module(
            "aw-watcher",
            child.id(),
            None,
            state.modules["aw-watcher"].generation,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        assert!(status.is_some(), "late-started module survived shutdown");
        assert!(state.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    #[cfg(unix)]
    fn stop_requested_while_starting_is_not_lost() {
        use std::os::unix::process::ExitStatusExt;
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None); // spawn requested (/nonexistent fails in its thread)
        s.stop_module("aw-watcher"); // user stops it before Started is handled: no pid to signal

        // Stand-in for the process that in-flight spawn produced. Killed on drop, so a failing
        // assertion below does not leak a `sleep` process.
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = KillOnDrop(
            Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep"),
        );
        s.started_module(
            "aw-watcher",
            child.0.id(),
            None,
            s.modules["aw-watcher"].generation,
        ); // the in-flight Started arrives
        assert!(
            s.modules["aw-watcher"].pending_shutdown,
            "a stop requested before Started was handled must stick"
        );
        let status = wait_with_timeout(&mut child.0);
        assert_eq!(
            status.and_then(|st| st.signal()),
            Some(Signal::SIGTERM as i32),
            "Started must send SIGTERM to the reported pid"
        );
    }

    #[test]
    fn exit_after_a_stop_is_intentional_and_a_reenable_starts_one_new_run() {
        // Notifications off: aw-notify is signalled and exits non-zero. The exit is classified
        // under the lock that accepted it, so it counts as the stop it was; turning
        // notifications back on afterwards starts exactly one new run of its own.
        let mut s = state_with_module("aw-notify", 0, Some(Instant::now()));
        s.modules.get_mut("aw-notify").unwrap().pid = Some(999_999_997);
        s.stop_module("aw-notify");
        assert!(s.stopped_module("aw-notify", 999_999_997));
        assert_eq!(s.plan_after_crash("aw-notify"), CrashPlan::Intentional);
        let stopped_generation = s.modules["aw-notify"].generation;
        s.set_notify_enabled(true);
        let m = &s.modules["aw-notify"];
        assert!(
            m.starting && !m.pending_shutdown,
            "the re-enable must start it"
        );
        assert_eq!(m.generation, stopped_generation + 1);
    }

    #[test]
    fn start_after_a_stop_while_starting_keeps_the_module_running() {
        // start, stop, start, all before the first spawn's Started is handled: the latest
        // request is to run, so Started must not stop the process that spawn produced.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.stop_module("aw-watcher");
        s.start_module("aw-watcher", None);
        assert_eq!(
            s.modules["aw-watcher"].generation, 2,
            "still a single spawn"
        );
        assert!(
            !s.modules["aw-watcher"].pending_shutdown,
            "the later start must supersede the stop"
        );
        s.started_module(
            "aw-watcher",
            999_999_999,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert!(!s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.modules["aw-watcher"].run_state, Some(true));
    }

    #[test]
    fn start_after_a_stop_that_already_signalled_the_process_restarts_it() {
        // start, stop, Started (SIGTERM sent), then start again before the signalled child
        // exits. `run_state` still reads "running", so the start must not be dropped: the
        // exit starts a fresh run instead of being treated as the stop's own exit.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.stop_module("aw-watcher");
        s.started_module(
            "aw-watcher",
            999_999_991,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert!(s.modules["aw-watcher"].pending_shutdown);
        let before = s.modules["aw-watcher"].generation;
        s.start_module("aw-watcher", None);
        assert!(
            s.modules["aw-watcher"].restart_after_exit,
            "the start must be remembered while the signalled process exits"
        );
        assert!(!s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.modules["aw-watcher"].generation, before, "no spawn yet");
        assert!(s.stopped_module("aw-watcher", 999_999_991));
        assert!(s.restart_after_stop_if_requested("aw-watcher"));
        let m = &s.modules["aw-watcher"];
        assert_eq!(m.generation, before + 1, "the exit must start a fresh run");
        assert!(m.starting);
        assert!(!m.restart_after_exit);
    }

    #[test]
    fn a_second_click_while_the_watcher_is_stopping_queues_a_restart() {
        // off then on through the tray before the signalled process exits: the second
        // click must queue the restart and report "enabled", not send a second stop and
        // persist the watcher as disabled.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.started_module(
            "aw-watcher",
            999_999_991,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
        assert!(s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(
            s.handle_system_click("aw-watcher"),
            Some(true),
            "the second click is a start request"
        );
        assert!(s.modules["aw-watcher"].restart_after_exit);
        assert!(!s.modules["aw-watcher"].pending_shutdown);
        assert!(s.stopped_module("aw-watcher", 999_999_991));
        assert!(s.restart_after_stop_if_requested("aw-watcher"));
        assert_eq!(s.modules["aw-watcher"].run_state, Some(false));
        assert!(s.modules["aw-watcher"].starting);
    }

    #[test]
    fn third_tray_click_stops_the_replacement_even_while_it_is_starting() {
        for old_exited in [false, true] {
            let mut s = state_with_module("aw-watcher", 0, None);
            s.started_module(
                "aw-watcher",
                999_999_991,
                None,
                s.modules["aw-watcher"].generation,
            );
            assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
            assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
            if old_exited {
                assert!(s.stopped_module("aw-watcher", 999_999_991));
                assert!(s.restart_after_stop_if_requested("aw-watcher"));
                assert!(s.modules["aw-watcher"].starting);
            }
            assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
            assert!(s.modules["aw-watcher"].pending_shutdown);
            assert!(!s.modules["aw-watcher"].restart_after_exit);
            if old_exited {
                // The replacement reports Started after the off click. It must still stop.
                s.started_module(
                    "aw-watcher",
                    999_999_992,
                    None,
                    s.modules["aw-watcher"].generation,
                );
                assert!(s.modules["aw-watcher"].pending_shutdown);
                assert!(s.stopped_module("aw-watcher", 999_999_992));
            } else {
                assert!(s.stopped_module("aw-watcher", 999_999_991));
            }
            assert!(!s.restart_after_stop_if_requested("aw-watcher"));
            assert_eq!(s.plan_after_crash("aw-watcher"), CrashPlan::Intentional);
            assert!(!s.modules["aw-watcher"].starting);
        }
    }

    #[test]
    fn tray_checkmark_follows_the_request_while_a_restart_is_in_flight() {
        // off → on while the stopped process is still exiting leaves run_state at Some(false)
        // until the replacement reports Started. The checkmark must show the requested state:
        // otherwise it reads "off" while a click on it (the same requested state) stops the
        // replacement and saves the watcher as disabled for the next launch.
        let mut s = state_with_module("aw-watcher", 0, None);
        s.started_module(
            "aw-watcher",
            999_999_991,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        assert!(s.stopped_module("aw-watcher", 999_999_991));
        assert!(s.restart_after_stop_if_requested("aw-watcher"));
        assert_eq!(s.modules["aw-watcher"].run_state, Some(false));
        let view = s.modules_snapshot()["aw-watcher"];
        assert!(
            view.started,
            "a queued restart keeps it in the started group"
        );
        assert!(view.requested, "the checkmark must show the queued restart");
        // A click on the item as shown toggles it off, exactly as the checkmark said.
        assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
        assert!(!s.modules_snapshot()["aw-watcher"].requested);
    }

    #[test]
    fn failed_first_spawn_leaves_the_module_never_started() {
        // A first spawn that fails before a child exists was never a run: the module must
        // stay in the tray's never-started group instead of reporting "started, now stopped".
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = None;
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        assert_eq!(s.modules["aw-watcher"].run_state, None);
        let view = s.modules_snapshot()["aw-watcher"];
        assert!(!view.started);
        assert!(!view.requested);
    }

    #[test]
    fn tray_clicks_toggle_an_initial_spawn_before_started_arrives() {
        let mut s = state_with_module("aw-watcher", 0, None);
        s.stopped_module("aw-watcher", 1234);
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        let generation = s.modules["aw-watcher"].generation;
        assert_eq!(s.handle_system_click("aw-watcher"), Some(false));
        assert!(s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        assert!(!s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.modules["aw-watcher"].generation, generation);
        s.started_module(
            "aw-watcher",
            999_999_991,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert!(!s.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    fn stop_after_a_restart_waits_for_the_exit_cancels_it() {
        // The same sequence, but a stop lands after the start that was waiting for the
        // exit: the later stop wins, so the exit is the stop's own and nothing restarts.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.stop_module("aw-watcher");
        s.started_module(
            "aw-watcher",
            999_999_991,
            None,
            s.modules["aw-watcher"].generation,
        );
        s.start_module("aw-watcher", None);
        s.stop_module("aw-watcher");
        assert!(!s.modules["aw-watcher"].restart_after_exit);
        assert!(s.stopped_module("aw-watcher", 999_999_991));
        assert!(!s.restart_after_stop_if_requested("aw-watcher"));
        assert_eq!(s.plan_after_crash("aw-watcher"), CrashPlan::Intentional);
        assert!(!s.modules["aw-watcher"].starting);
    }

    #[test]
    fn restart_planned_before_a_manual_start_is_dropped() {
        let mut s = state_with_module("aw-watcher", 0, Some(Instant::now()));
        assert!(s.stopped_module("aw-watcher", 1234));
        let CrashPlan::Restart {
            restart_count,
            generation,
            ..
        } = s.plan_after_crash("aw-watcher")
        else {
            panic!("an unrequested exit below the limit must plan a restart");
        };
        // The user starts it by hand during the backoff.
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        let after_manual = s.modules["aw-watcher"].generation;
        assert!(
            !s.restart_after_crash("aw-watcher", restart_count, generation),
            "a retry for an older run must not act on the new one"
        );
        assert_eq!(s.modules["aw-watcher"].generation, after_manual);
        assert_eq!(s.modules["aw-watcher"].restart_count, 0);
    }

    #[test]
    fn restart_after_crash_restarts_the_same_run() {
        let mut s = state_with_module("aw-watcher", 1, Some(Instant::now()));
        assert!(s.stopped_module("aw-watcher", 1234));
        let CrashPlan::Restart {
            delay_secs,
            restart_count,
            generation,
        } = s.plan_after_crash("aw-watcher")
        else {
            panic!("expected a restart plan");
        };
        assert_eq!(delay_secs, 4);
        assert!(s.restart_after_crash("aw-watcher", restart_count, generation));
        assert_eq!(s.modules["aw-watcher"].restart_count, 2);
        assert_eq!(s.modules["aw-watcher"].generation, generation + 1);
    }

    #[test]
    fn crash_alert_is_skipped_once_stopped_or_restarted() {
        let crash = |restart_count| {
            let mut s = state_with_module("aw-watcher", restart_count, Some(Instant::now()));
            assert!(s.stopped_module("aw-watcher", 1234));
            let generation = match s.plan_after_crash("aw-watcher") {
                CrashPlan::Restart { generation, .. } | CrashPlan::LimitReached { generation } => {
                    generation
                }
                CrashPlan::Intentional => panic!("expected a crash plan"),
            };
            (s, generation)
        };

        // "Restarting in Ns": shown only while the crashed run is still current and not stopped.
        let (s, generation) = crash(0);
        assert!(s.crash_alert_current("aw-watcher", generation, false));
        let (mut s, generation) = crash(0);
        s.stop_module("aw-watcher");
        assert!(!s.crash_alert_current("aw-watcher", generation, false));
        let (mut s, generation) = crash(0);
        s.start_module("aw-watcher", None);
        assert!(!s.crash_alert_current("aw-watcher", generation, false));

        // "Left stopped": pending_shutdown is set by the plan itself; only a later start voids it.
        let (s, generation) = crash(3);
        assert!(s.crash_alert_current("aw-watcher", generation, true));
        let (mut s, generation) = crash(3);
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        assert!(!s.crash_alert_current("aw-watcher", generation, true));
    }

    #[test]
    fn restart_limit_leaves_a_later_start_alone() {
        // At the limit the module is marked stopped when the exit is handled, so a start the
        // user makes afterwards is never stopped by the old crash's alert path.
        let mut s = state_with_module("aw-watcher", 3, Some(Instant::now()));
        assert!(s.stopped_module("aw-watcher", 1234));
        assert!(matches!(
            s.plan_after_crash("aw-watcher"),
            CrashPlan::LimitReached { .. }
        ));
        assert!(s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        assert!(!s.modules["aw-watcher"].pending_shutdown);
    }

    #[test]
    fn start_requested_while_starting_spawns_once() {
        // A second start (tray double-click, autostart racing a manual start) that lands
        // before the first spawn's Started is handled must not spawn a duplicate process.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.start_module("aw-watcher", None);
        assert_eq!(
            s.modules["aw-watcher"].generation, 2,
            "the second start must not request another spawn"
        );
        s.started_module(
            "aw-watcher",
            999_999_999,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert!(!s.modules["aw-watcher"].starting);
    }

    #[cfg(unix)]
    #[test]
    fn stale_notify_fallback_is_terminated_without_changing_the_replacement() {
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        for replacement_started in [false, true] {
            let mut s = state_with_module("aw-notify", 0, None);
            let old_generation = s.modules["aw-notify"].generation;
            // The old --output-only child exited; off/on has requested a new run
            // while the old generic fallback was still spawning.
            {
                let m = s.modules.get_mut("aw-notify").unwrap();
                m.generation = old_generation + 1;
                m.run_state = Some(replacement_started);
                m.pid = replacement_started.then_some(999_999_992);
                m.starting = !replacement_started;
                m.start_coalesced = !replacement_started;
                m.args = Some(vec!["--replacement".into()]);
            }
            let before = format!("{:?}", s.modules["aw-notify"]);
            let mut stale = KillOnDrop(Command::new("sleep").arg("30").spawn().unwrap());
            assert!(!s.started_module(
                "aw-notify",
                stale.0.id(),
                Some(vec!["--old".into()]),
                old_generation
            ));
            assert_eq!(
                format!("{:?}", s.modules["aw-notify"]),
                before,
                "a stale Started must not overwrite the replacement or its in-flight flags"
            );
            assert!(
                wait_with_timeout(&mut stale.0).is_some(),
                "ignoring stale state must also terminate the otherwise orphaned child"
            );
        }
    }

    #[test]
    fn failed_notify_fallback_clears_the_reaped_process_and_allows_a_retry() {
        let mut s = state_with_module("aw-notify", 0, None);
        // The --output-only child was reported Started, then reaped with exit 2.
        // Its generic fallback fails to spawn, so there will be no Stopped message.
        s.started_module(
            "aw-notify",
            999_999_991,
            None,
            s.modules["aw-notify"].generation,
        );
        let generation = s.modules["aw-notify"].generation;
        s.spawn_failed("aw-notify", generation);
        let m = &s.modules["aw-notify"];
        assert_eq!(m.run_state, Some(false));
        assert_eq!(m.pid, None, "never signal the reaped child's recycled pid");
        assert!(m.started_at.is_none());
        assert!(!m.starting);
        assert_eq!(s.handle_system_click("aw-notify"), Some(true));
        assert_eq!(s.modules["aw-notify"].generation, generation + 1);
        assert!(s.modules["aw-notify"].starting);
    }

    #[test]
    fn failed_spawn_does_not_block_a_later_start() {
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        s.start_module("aw-watcher", None);
        assert_eq!(
            s.modules["aw-watcher"].generation, 3,
            "a start after a failed spawn must spawn again"
        );
    }

    #[test]
    fn start_coalesced_into_a_spawn_that_fails_is_retried_once() {
        // The spawn fails (e.g. the executable was briefly missing) and a second start lands
        // before its SpawnFailed is handled. The second start was coalesced into the failed
        // attempt, so the failure must launch one replacement rather than drop the request.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.start_module("aw-watcher", None);
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        assert_eq!(
            s.modules["aw-watcher"].generation, 3,
            "the coalesced start must be retried after the failure"
        );
        assert!(s.modules["aw-watcher"].starting);
        // The retry fails too: no coalesced start this time, so nothing more is launched.
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        assert_eq!(s.modules["aw-watcher"].generation, 3);
        assert!(!s.modules["aw-watcher"].starting);
    }

    #[test]
    fn stop_after_a_coalesced_start_cancels_the_retry() {
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.start_module("aw-watcher", None);
        s.stop_module("aw-watcher");
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        assert_eq!(
            s.modules["aw-watcher"].generation, 2,
            "a stop after the coalesced start must win"
        );
        assert!(!s.modules["aw-watcher"].starting);
    }

    #[test]
    fn spawn_failure_of_a_replaced_run_is_ignored() {
        // An older run's spawn (aw-notify's fallback after off/on) fails while the
        // replacement, with a coalesced start, is still launching: no second copy.
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.start_module("aw-watcher", None);
        s.spawn_failed("aw-watcher", 1);
        let m = &s.modules["aw-watcher"];
        assert_eq!(
            m.generation, 2,
            "a stale failure must not launch a replacement"
        );
        assert!(m.starting, "the current start is still in flight");
        assert!(m.start_coalesced);
    }

    #[test]
    fn quit_cancels_the_retry_of_a_starting_module() {
        let mut s = state_with_module("aw-watcher", 0, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
        }
        s.start_module("aw-watcher", None);
        s.start_module("aw-watcher", None);
        s.stop_modules();
        assert!(s.modules["aw-watcher"].pending_shutdown);
        s.spawn_failed("aw-watcher", s.modules["aw-watcher"].generation);
        assert_eq!(
            s.modules["aw-watcher"].generation, 2,
            "Quit must not be followed by a new spawn"
        );
    }

    #[test]
    fn late_exit_of_a_replaced_notify_process_is_stale() {
        // Notifications off then on before the old aw-notify (pid 999_999_998) exited:
        // its late Stopped must not be taken for the replacement crashing (which would
        // raise "Stopped unexpectedly" and burn a restart attempt).
        let mut s = state_with_module("aw-notify", 0, Some(Instant::now()));
        s.modules.get_mut("aw-notify").unwrap().pid = Some(999_999_998);
        s.set_notify_enabled(false);
        s.set_notify_enabled(true);
        assert!(
            !s.stopped_module("aw-notify", 999_999_998),
            "exit must be stale"
        );
        assert_eq!(
            s.modules["aw-notify"].run_state,
            Some(false),
            "state unchanged by the stale exit"
        );
        assert!(
            s.modules["aw-notify"].started_at.is_some(),
            "a stale exit must not touch the replacement's bookkeeping"
        );
    }

    #[test]
    fn manual_start_after_restart_limit_clears_pending_shutdown() {
        let mut s = state_with_module("aw-watcher", 3, None);
        {
            let m = s.modules.get_mut("aw-watcher").unwrap();
            m.run_state = Some(false);
            m.pid = None;
            m.pending_shutdown = true; // left stopped after the restart limit
        }
        assert_eq!(s.handle_system_click("aw-watcher"), Some(true));
        s.started_module(
            "aw-watcher",
            999_999_999,
            None,
            s.modules["aw-watcher"].generation,
        );
        assert!(!s.modules["aw-watcher"].pending_shutdown);
        assert_eq!(s.modules["aw-watcher"].run_state, Some(true));
    }

    #[test]
    fn autostart_names_start_a_repeated_module_once() {
        // A module listed twice (e.g. once bare and once with args) must not be spawned
        // twice: run_state is only set once the Started message is handled, so the
        // start loop's is_module_running guard cannot catch the second entry.
        assert_eq!(
            autostart_names(
                &["aw-watcher-afk", "aw-sync", "aw-watcher-afk"],
                false,
                false
            ),
            ["aw-watcher-afk", "aw-sync"]
        );
    }

    #[test]
    fn tray_click_on_unknown_module_is_ignored() {
        let mut state = state_with_module("aw-watcher", 0, None);
        assert_eq!(state.handle_system_click("aw-not-discovered"), None);
    }

    #[test]
    fn crash_loop_keeps_restart_count() {
        let mut state = state_with_module("aw-watcher", 2, Some(Instant::now()));
        state.stopped_module("aw-watcher", 1234);
        assert_eq!(state.modules["aw-watcher"].restart_count, 2);
    }

    /// aw-awatcher on X11 exits 0 right after startup when no window has focus. The exit status
    /// never reaches the restart decision, so the same plan applies to it as to a crash.
    #[test]
    fn unrequested_exit_is_restarted_with_capped_backoff() {
        for (count, secs) in [(0, 2), (1, 4), (2, 8)] {
            let mut state = state_with_module("aw-awatcher", count, Some(Instant::now()));
            assert!(state.stopped_module("aw-awatcher", 1234));
            assert_eq!(
                state.plan_after_crash("aw-awatcher"),
                CrashPlan::Restart {
                    delay_secs: secs,
                    restart_count: count,
                    generation: 1,
                }
            );
        }
        let mut state = state_with_module("aw-awatcher", MAX_AUTO_RESTARTS, Some(Instant::now()));
        state.stopped_module("aw-awatcher", 1234);
        assert_eq!(
            state.plan_after_crash("aw-awatcher"),
            CrashPlan::LimitReached { generation: 1 }
        );
    }

    #[test]
    fn requested_stop_is_not_restarted() {
        let mut state = state_with_module("aw-awatcher", 0, Some(Instant::now()));
        // stop_module sends a real SIGTERM to the tracked pid, and the fixture's 1234 may belong
        // to an unrelated process. Track a pid-less module instead (a stop still marks it).
        state.modules.get_mut("aw-awatcher").unwrap().pid = None;
        state.stop_module("aw-awatcher"); // tray toggle or quit
        assert!(state.modules["aw-awatcher"].pending_shutdown);
        state.modules.get_mut("aw-awatcher").unwrap().pid = Some(1234);
        assert!(state.stopped_module("aw-awatcher", 1234));
        assert_eq!(
            state.plan_after_crash("aw-awatcher"),
            CrashPlan::Intentional
        );
    }

    #[test]
    fn stale_exit_is_not_accepted() {
        // Rapid toggle: the replacement (pid 1234) is already tracked when the old process's
        // exit arrives.
        let mut state = state_with_module("aw-awatcher", 0, Some(Instant::now()));
        assert!(!state.stopped_module("aw-awatcher", 999));
        assert_eq!(state.modules["aw-awatcher"].pid, Some(1234));
    }

    /// aw-notify disabled and re-enabled before the old process's exit is processed:
    /// `set_notify_enabled(true)` clears the pid and the replacement hasn't reported Started, so
    /// the old process's exit 0 arrives with no tracked pid. It must not be accepted.
    #[test]
    fn stale_exit_with_no_tracked_pid_is_not_accepted() {
        let mut state = state_with_module("aw-notify", 0, Some(Instant::now()));
        let module = state.modules.get_mut("aw-notify").unwrap();
        module.pid = None;
        module.run_state = Some(false);
        assert!(!state.stopped_module("aw-notify", 999));
        assert_eq!(state.modules["aw-notify"].restart_count, 0);
    }

    #[test]
    fn unknown_module_exit_is_ignored() {
        let mut state = state_with_module("aw-awatcher", 0, None);
        assert_eq!(state.plan_after_crash("aw-other"), CrashPlan::Intentional);
    }

    /// The exit-0 case through the real spawn path: the pid and exit that `handle` receives from a
    /// spawned module that exits 0 on its own are fed to the same decision `handle` makes.
    #[cfg(unix)]
    #[test]
    fn module_exiting_zero_by_itself_gets_restart_plan() {
        let (pid, output) = run_generic_module("exit 0");
        assert!(output.status.success());
        let mut state = state_with_module("sh", 0, Some(Instant::now()));
        assert!(state.started_module("sh", pid, None, 1));
        assert!(state.stopped_module("sh", pid));
        assert!(matches!(
            state.plan_after_crash("sh"),
            CrashPlan::Restart { delay_secs: 2, .. }
        ));
    }

    /// Runs `script` through the generic module path and returns the pid and output of its
    /// Stopped message.
    #[cfg(unix)]
    fn run_generic_module(script: &str) -> (u32, std::process::Output) {
        let (tx, rx) = channel();
        let args = vec!["-c".to_string(), script.to_string()];
        start_generic_module_thread("sh".into(), "/bin/sh".into(), Some(args), 5600, tx, 1);
        loop {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(ModuleMessage::Stopped { pid, output, .. }) => return (pid, output),
                Ok(_) => continue,
                Err(e) => panic!("module never stopped: {e}"),
            }
        }
    }

    /// Starting modules concurrently must not leak one module's output pipes into another:
    /// if a long-running module inherits them, the short one never reports Stopped.
    #[cfg(unix)]
    #[test]
    fn concurrent_spawns_dont_delay_stopped() {
        let (tx, rx) = channel();
        let sh = |script: &str, tx: &Sender<ModuleMessage>| {
            let args = vec!["-c".to_string(), script.to_string()];
            start_generic_module_thread(
                "sh".into(),
                "/bin/sh".into(),
                Some(args),
                5600,
                tx.clone(),
                1,
            );
        };
        const QUICK: usize = 40;
        for _ in 0..QUICK {
            sh("sleep 20; : aw-tauri-spawn-test", &tx);
            sh("exit 0", &tx);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stopped = 0;
        while stopped < QUICK {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(ModuleMessage::Stopped { .. }) => stopped += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        // Clean up the sleepers.
        let _ = Command::new("pkill")
            .args(["-f", "aw-tauri-spawn-test"])
            .status();
        assert_eq!(
            stopped, QUICK,
            "some short-lived modules never reported Stopped"
        );
    }

    #[cfg(unix)]
    #[test]
    fn generic_module_captures_stderr() {
        let (_, output) = run_generic_module("echo boom >&2; exit 3");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stderr, b"boom\n");
    }

    #[cfg(unix)]
    #[test]
    fn generic_module_keeps_only_output_tail() {
        // ~1 MiB on stdout, then a marker that must survive in the tail.
        let (_, output) =
            run_generic_module("head -c 1048576 /dev/zero | tr '\\0' x; echo; echo tail-marker");
        assert!(output.status.success());
        assert!(output.stdout.len() <= OUTPUT_TAIL_BYTES);
        assert!(output.stdout.ends_with(b"tail-marker\n"));
    }

    #[test]
    fn windows_discovery_prefers_earlier_roots() {
        let dir = env::temp_dir().join(format!("aw-tauri-win-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bundled = dir.join("ActivityWatch-Tauri");
        let classic = dir.join("ActivityWatch");
        for root in [&bundled, &classic] {
            for watcher in ["aw-watcher-window", "aw-watcher-afk"] {
                fs::create_dir_all(root.join(watcher)).unwrap();
                fs::write(root.join(watcher).join(format!("{watcher}.exe")), "").unwrap();
            }
        }
        fs::create_dir_all(classic.join("aw-watcher-input")).unwrap();
        fs::write(
            classic
                .join("aw-watcher-input")
                .join("aw-watcher-input.exe"),
            "",
        )
        .unwrap();
        fs::write(bundled.join("aw-tauri.exe"), "").unwrap();

        // The bundled watcher dir is also reachable as its own (lower-priority)
        // root, e.g. via %PATH%: it must still count as bundled.
        let roots = vec![
            bundled.clone(),
            classic.clone(),
            bundled.join("aw-watcher-window"),
        ];
        let found = find_windows_modules_in(&roots, &["aw-tauri"]);
        assert_eq!(
            found,
            BTreeMap::from([
                (
                    "aw-watcher-afk".to_string(),
                    bundled.join("aw-watcher-afk").join("aw-watcher-afk.exe")
                ),
                (
                    "aw-watcher-input".to_string(),
                    classic
                        .join("aw-watcher-input")
                        .join("aw-watcher-input.exe")
                ),
                (
                    "aw-watcher-window".to_string(),
                    bundled
                        .join("aw-watcher-window")
                        .join("aw-watcher-window.exe")
                ),
            ])
        );

        // Reversed priority picks the classic copies instead.
        let found = find_windows_modules_in(&[classic.clone(), bundled.clone()], &["aw-tauri"]);
        assert_eq!(
            found["aw-watcher-window"],
            classic
                .join("aw-watcher-window")
                .join("aw-watcher-window.exe")
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn find_modules_attributes_a_shared_dir_to_the_earlier_root() {
        // Same case #284 fixed for Windows: the bundled watcher dir is also reachable as its
        // own lower-priority root (e.g. via $PATH), with a classic install in between.
        let dir = env::temp_dir().join(format!("aw-tauri-discover-prio-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bundled = dir.join("bundled");
        let classic = dir.join("classic");
        fs::create_dir_all(bundled.join("aw-watcher-window")).unwrap();
        fs::create_dir_all(classic.join("aw-watcher-window")).unwrap();
        for path in [
            bundled.join("aw-watcher-window").join("aw-watcher-window"),
            classic.join("aw-watcher-window").join("aw-watcher-window"),
        ] {
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let roots = vec![
            bundled.clone(),
            classic.clone(),
            bundled.join("aw-watcher-window"),
        ];
        let found = find_modules_in(roots, &[]);
        let reversed = find_modules_in(vec![classic.clone(), bundled.clone()], &[]);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            found["aw-watcher-window"],
            bundled.join("aw-watcher-window").join("aw-watcher-window")
        );
        assert_eq!(
            reversed["aw-watcher-window"],
            classic.join("aw-watcher-window").join("aw-watcher-window")
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_modules_follows_symlinks_to_their_targets() {
        use std::os::unix::fs::symlink;

        let dir = env::temp_dir().join(format!("aw-tauri-discover-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let nested = dir.join("nested");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&nested).unwrap();

        let make = |path: PathBuf, mode: u32| {
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let exec = make(dir.join("real-exec"), 0o755);
        let plain = make(dir.join("real-plain"), 0o644);
        make(nested.join("aw-nested"), 0o755);

        symlink(&exec, bin.join("aw-good")).unwrap();
        symlink(&plain, bin.join("aw-not-executable")).unwrap();
        symlink(dir.join("missing"), bin.join("aw-broken")).unwrap();
        symlink(&nested, bin.join("aw-linked-dir")).unwrap();

        let found = find_modules_in(vec![bin], &[]);
        assert_eq!(
            found.keys().map(String::as_str).collect::<Vec<_>>(),
            ["aw-good", "aw-nested"]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn watchdog_terminates_group_when_parent_dies() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let mut parent = Command::new("sleep").arg("60").spawn().unwrap();
        let mut watchdog = spawn_watchdog(parent.id()).unwrap();
        let mut module = Command::new("sleep")
            .arg("60")
            .process_group(watchdog.id() as i32)
            .spawn()
            .unwrap();

        // Still running while the parent is alive.
        thread::sleep(Duration::from_millis(1500));
        assert!(module.try_wait().unwrap().is_none());

        parent.kill().unwrap();
        parent.wait().unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = module.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = module.kill();
                panic!("module outlived its parent");
            }
            thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(status.signal(), Some(Signal::SIGTERM as i32));
        watchdog.wait().unwrap();
    }

    #[test]
    fn read_tail_keeps_everything_under_the_limit() {
        assert_eq!(read_tail(&b"hello"[..], 64), b"hello");
    }

    #[test]
    fn read_tail_keeps_only_the_last_bytes() {
        let input: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(read_tail(&input[..], 1000), &input[input.len() - 1000..]);
    }
}
