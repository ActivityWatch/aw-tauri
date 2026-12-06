//! Keep ActivityWatch running when the OS refuses the configured port.
//!
//! On Windows, Hyper-V/WSL/WinNAT can reserve a port range that covers 5600 (WSAEACCES,
//! 10013). Binding then fails with `PermissionDenied`, which used to stop tracking until the
//! user ran an elevated `netsh` command. This picks a port from a small fixed list instead and
//! remembers it, so a restart keeps the same port and the data does not scatter.
//!
//! Guard rails (each has a test):
//! - only a *refused* bind falls back; a port held by something else keeps the existing
//!   conflict message,
//! - an explicit `--port` (or `--testing`) is never overridden,
//! - a candidate held by a running ActivityWatch stops startup instead of starting a second
//!   server beside it,
//! - the list is fixed so a client (the browser extension) can probe the same ports.
use std::{io, path::Path, sync::OnceLock};

use crate::server_error::StartupError;

/// Fallback ports, tried in order after the saved one. Spread across the range because a
/// reservation covers a contiguous block (the reported one was 6799-6898), so neighbours of
/// 5600 are likely reserved too. Loopback only; no elevation needed. The browser extension
/// probes this same list.
pub(crate) const FALLBACK_PORTS: [u16; 5] = [5611, 15600, 25600, 35600, 45600];

const SAVED_PORT_FILE: &str = "port-fallback";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub port: u16,
    /// Set when `port` differs from the requested one: why, for the user.
    pub notice: Option<String>,
}

static NOTICE: OnceLock<String> = OnceLock::new();

/// The fallback notice for this run, if startup picked a different port.
pub(crate) fn notice() -> Option<&'static str> {
    NOTICE.get().map(String::as_str)
}

/// Resolve the port against the real OS and the saved choice in the config directory.
pub(crate) fn resolve_for_startup(
    requested: u16,
    explicit: bool,
) -> Result<Resolved, StartupError> {
    let saved_path = crate::dirs::get_config_dir()
        .ok()
        .map(|d| d.join(SAVED_PORT_FILE));
    let resolved = resolve(
        requested,
        explicit,
        saved_path.as_deref().and_then(read_saved),
        &crate::is_port_available,
        &crate::server_error::probe_activitywatch,
        &mut |port| {
            if let Some(path) = &saved_path {
                if let Err(e) = std::fs::write(path, port.to_string()) {
                    log::warn!("Could not remember fallback port {port}: {e}");
                }
            }
        },
    )?;
    if let Some(notice) = &resolved.notice {
        log::warn!("{notice}");
        let _ = NOTICE.set(notice.clone());
    }
    Ok(resolved)
}

fn read_saved(path: &Path) -> Option<u16> {
    let port: u16 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    FALLBACK_PORTS.contains(&port).then_some(port)
}

pub(crate) fn resolve(
    requested: u16,
    explicit: bool,
    saved: Option<u16>,
    can_bind: &dyn Fn(u16) -> io::Result<bool>,
    is_activitywatch: &dyn Fn(u16) -> bool,
    remember: &mut dyn FnMut(u16),
) -> Result<Resolved, StartupError> {
    let refused = match can_bind(requested) {
        Ok(true) => {
            return Ok(Resolved {
                port: requested,
                notice: None,
            })
        }
        Ok(false) => return Err(StartupError::port_conflict(requested)),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !explicit => e,
        Err(e) => return Err(StartupError::from_port_check(requested, &e)),
    };

    let candidates = saved
        .into_iter()
        .chain(FALLBACK_PORTS.into_iter().filter(|p| Some(*p) != saved));
    for port in candidates {
        match can_bind(port) {
            Ok(true) => {
                remember(port);
                return Ok(Resolved {
                    port,
                    notice: Some(notice_text(requested, port)),
                });
            }
            // Never start a second server beside a live ActivityWatch: it would split the data.
            Ok(false) if is_activitywatch(port) => {
                return Err(StartupError::activitywatch_running(port))
            }
            // Held by something else, or refused too: try the next one.
            Ok(false) | Err(_) => {}
        }
    }
    Err(StartupError::from_port_check(requested, &refused))
}

fn notice_text(requested: u16, port: u16) -> String {
    format!(
        "The operating system does not allow port {requested}, so ActivityWatch is using port {port} instead. \
         Open http://localhost:{port} for the web UI. The browser extension needs this port too."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    fn denied() -> io::Error {
        io::Error::from(io::ErrorKind::PermissionDenied)
    }

    /// Per-port bind outcome: absent = free.
    #[derive(Default)]
    struct Os {
        refused: HashSet<u16>,
        in_use: HashSet<u16>,
        aw: HashSet<u16>,
        other_err: HashMap<u16, io::ErrorKind>,
    }

    fn run(
        os: &Os,
        requested: u16,
        explicit: bool,
        saved: Option<u16>,
    ) -> (Result<Resolved, StartupError>, Vec<u16>) {
        let remembered = RefCell::new(Vec::new());
        let result = resolve(
            requested,
            explicit,
            saved,
            &|p| {
                if os.refused.contains(&p) {
                    Err(denied())
                } else if let Some(k) = os.other_err.get(&p) {
                    Err(io::Error::from(*k))
                } else {
                    Ok(!os.in_use.contains(&p))
                }
            },
            &|p| os.aw.contains(&p),
            &mut |p| remembered.borrow_mut().push(p),
        );
        (result, remembered.into_inner())
    }

    #[test]
    fn free_port_is_used_untouched() {
        let (r, saved) = run(&Os::default(), 5600, false, None);
        let r = r.unwrap();
        assert_eq!((r.port, r.notice), (5600, None));
        assert!(saved.is_empty());
    }

    #[test]
    fn refused_port_falls_back_remembers_and_explains() {
        let os = Os {
            refused: [5600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        let r = r.unwrap();
        assert_eq!(r.port, FALLBACK_PORTS[0]);
        let notice = r.notice.unwrap();
        assert!(
            notice.contains("5600")
                && notice.contains("5611")
                && notice.contains("browser extension")
        );
        assert_eq!(saved, vec![FALLBACK_PORTS[0]]);
    }

    #[test]
    fn restart_reuses_the_saved_port_first() {
        let os = Os {
            refused: [5600].into(),
            ..Default::default()
        };
        let (r, _) = run(&os, 5600, false, Some(25600));
        assert_eq!(r.unwrap().port, 25600);
    }

    #[test]
    fn explicit_port_is_never_overridden() {
        let os = Os {
            refused: [5600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, true, None);
        assert!(r.unwrap_err().is_port_conflict());
        assert!(saved.is_empty());
    }

    #[test]
    fn a_busy_port_is_a_conflict_not_a_fallback() {
        let os = Os {
            in_use: [5600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        assert!(r.unwrap_err().is_port_conflict());
        assert!(saved.is_empty());
    }

    #[test]
    fn other_bind_errors_do_not_fall_back() {
        let os = Os {
            other_err: [(5600, io::ErrorKind::AddrNotAvailable)].into(),
            ..Default::default()
        };
        let (r, _) = run(&os, 5600, false, None);
        assert!(!r.unwrap_err().is_port_conflict());
    }

    #[test]
    fn a_live_activitywatch_on_the_saved_port_stops_startup() {
        let os = Os {
            refused: [5600].into(),
            in_use: [5611].into(),
            aw: [5611].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, Some(5611));
        let message = r.unwrap_err().to_string();
        assert!(
            message.contains("already running") && message.contains("5611"),
            "{message}"
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn skips_candidates_held_by_other_programs_or_refused() {
        let os = Os {
            refused: [5600, 5611].into(),
            in_use: [15600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        assert_eq!(r.unwrap().port, 25600);
        assert_eq!(saved, vec![25600]);
    }

    #[test]
    fn all_candidates_unusable_reports_the_reserved_requested_port() {
        let mut os = Os {
            refused: [5600].into(),
            ..Default::default()
        };
        os.refused.extend(FALLBACK_PORTS);
        let (r, _) = run(&os, 5600, false, None);
        let message = r.unwrap_err().to_string();
        assert!(
            message.contains("does not allow") && message.contains("5600"),
            "{message}"
        );
    }

    #[test]
    fn saved_port_must_be_on_the_fixed_list() {
        let dir = std::env::temp_dir().join(format!("aw-port-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(SAVED_PORT_FILE);
        std::fs::write(&file, "25600\n").unwrap();
        assert_eq!(read_saved(&file), Some(25600));
        std::fs::write(&file, "80").unwrap();
        assert_eq!(read_saved(&file), None);
        std::fs::write(&file, "junk").unwrap();
        assert_eq!(read_saved(&file), None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
