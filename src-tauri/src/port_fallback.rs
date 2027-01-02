//! Keep ActivityWatch running when the OS refuses the configured port.
//!
//! On Windows, Hyper-V/WSL/WinNAT can reserve a port range that covers 5600 (WSAEACCES,
//! 10013). Binding then fails with `PermissionDenied`, which used to stop tracking until the
//! user ran an elevated `netsh` command. This picks a port from a small fixed list instead and
//! remembers it, so a restart keeps the same port and the data does not scatter.
//!
//! Guard rails (each has a test):
//! - only a *refused* bind picks a fallback; a port held by something else keeps the existing
//!   conflict message, unless a fallback was already chosen for it earlier,
//! - an explicit `--port` (or `--testing`) is never overridden,
//! - a candidate held by the same profile's ActivityWatch stops startup instead of starting
//!   a second server beside it; another profile is skipped so both can run,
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
    /// Set when the port is not the one clients were last pointed at: why, for the user.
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
    let current_profile = crate::profile::current_profile();
    let resolved = resolve(
        requested,
        explicit,
        saved_path
            .as_deref()
            .and_then(|path| read_saved(path, requested)),
        &current_profile,
        &crate::is_port_available,
        &|port| {
            crate::server_error::probe_activitywatch_info(port).map(|info| {
                info.profile
                    .unwrap_or_else(|| crate::profile::DEFAULT_PROFILE.to_string())
            })
        },
        &mut |port| {
            if let Some(path) = &saved_path {
                if let Err(e) = std::fs::write(path, format!("{requested} {port}")) {
                    log::warn!("Could not remember fallback port {port}: {e}");
                }
            }
        },
    )?;
    if let Some(notice) = &resolved.notice {
        log::warn!("{notice}");
        let _ = NOTICE.set(notice.clone());
    } else if resolved.port != requested {
        log::info!(
            "Using port {} chosen earlier instead of {requested}",
            resolved.port
        );
    }
    Ok(resolved)
}

/// The file holds `<requested> <fallback>`, so a choice only applies to the port it was made for.
fn read_saved(path: &Path, requested: u16) -> Option<u16> {
    let text = std::fs::read_to_string(path).ok()?;
    let (for_port, port) = text.trim().split_once(' ')?;
    let port: u16 = port.parse().ok()?;
    (for_port.parse() == Ok(requested) && FALLBACK_PORTS.contains(&port)).then_some(port)
}

pub(crate) fn resolve(
    requested: u16,
    explicit: bool,
    saved: Option<u16>,
    current_profile: &str,
    can_bind: &dyn Fn(u16) -> io::Result<bool>,
    live_profile: &dyn Fn(u16) -> Option<String>,
    remember: &mut dyn FnMut(u16),
) -> Result<Resolved, StartupError> {
    let same_profile = |port: u16| live_profile(port).as_deref() == Some(current_profile);
    let refused = match can_bind(requested) {
        Ok(free) => {
            if !free && same_profile(requested) {
                return Err(StartupError::activitywatch_running(requested));
            }
            // A fallback chosen earlier for this port stays in use, whether the port is
            // free again or taken by another program: clients (the browser extension) were
            // pointed at the fallback. Never start beside a live ActivityWatch of this same
            // profile on it. When something else holds it, only the requested port is left,
            // and the user is told, because the port changes for this run.
            let mut notice = None;
            if let Some(port) = saved.filter(|_| !explicit) {
                match can_bind(port) {
                    Ok(true) => return Ok(Resolved { port, notice: None }),
                    // PermissionDenied (Windows exclusive bind) is the same
                    // duplicate as Ok(false): probe, don't silently return to
                    // the requested port and start a second server.
                    _ if same_profile(port) => {
                        return Err(StartupError::activitywatch_running(port))
                    }
                    _ => notice = Some(saved_unavailable_text(port, requested)),
                }
            }
            return if free {
                Ok(Resolved {
                    port: requested,
                    notice,
                })
            } else {
                Err(StartupError::port_conflict(requested))
            };
        }
        // Windows: SO_EXCLUSIVEADDRUSE also yields PermissionDenied (WSAEACCES),
        // same as a Hyper-V reservation. Probe before treating it as reserved so
        // a live same-profile server is a duplicate, not a second instance.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !explicit => {
            if same_profile(requested) {
                return Err(StartupError::activitywatch_running(requested));
            }
            e
        }
        Err(e) => return Err(StartupError::from_port_check(requested, &e)),
    };

    let candidates = saved
        .into_iter()
        .chain(FALLBACK_PORTS.into_iter().filter(|p| Some(*p) != saved));
    // Look at every candidate before taking the first free one: this profile's server may
    // already run on a later one (started with `--port`, or before an earlier one was freed).
    let mut first_free = None;
    for port in candidates {
        match can_bind(port) {
            Ok(true) => {
                first_free.get_or_insert(port);
            }
            // Same profile on this port is a duplicate and would split the data.
            // A different profile is skipped so both instances can run. An older
            // server with no profile field is treated as "default".
            // Windows SO_EXCLUSIVEADDRUSE is PermissionDenied, same as a
            // reservation, so probe Err the same way as Ok(false).
            Ok(false) | Err(_) if same_profile(port) => {
                return Err(StartupError::activitywatch_running(port))
            }
            // Held by something else, another profile, or refused: try the next one.
            Ok(false) | Err(_) => {}
        }
    }
    match first_free {
        Some(port) if Some(port) == saved => Ok(Resolved { port, notice: None }),
        Some(port) => {
            remember(port);
            Ok(Resolved {
                port,
                notice: Some(notice_text(requested, port)),
            })
        }
        None => Err(StartupError::from_port_check(requested, &refused)),
    }
}

fn notice_text(requested: u16, port: u16) -> String {
    format!(
        "The operating system does not allow port {requested}, so ActivityWatch is using port {port} instead. \
         Open http://localhost:{port} for the web UI. The browser extension needs this port too."
    )
}

fn saved_unavailable_text(saved: u16, port: u16) -> String {
    format!(
        "Port {saved}, which ActivityWatch used before, is not available, so it is using port {port} this time. \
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
        /// Profile reported by `/api/0/info`. Ports in `aw` default to "default".
        aw_profile: HashMap<u16, String>,
        other_err: HashMap<u16, io::ErrorKind>,
    }

    fn run(
        os: &Os,
        requested: u16,
        explicit: bool,
        saved: Option<u16>,
    ) -> (Result<Resolved, StartupError>, Vec<u16>) {
        run_profile(os, requested, explicit, saved, "default")
    }

    fn run_profile(
        os: &Os,
        requested: u16,
        explicit: bool,
        saved: Option<u16>,
        current_profile: &str,
    ) -> (Result<Resolved, StartupError>, Vec<u16>) {
        let remembered = RefCell::new(Vec::new());
        let result = resolve(
            requested,
            explicit,
            saved,
            current_profile,
            &|p| {
                if os.refused.contains(&p) {
                    Err(denied())
                } else if let Some(k) = os.other_err.get(&p) {
                    Err(io::Error::from(*k))
                } else {
                    Ok(!os.in_use.contains(&p))
                }
            },
            &|p| {
                os.aw.contains(&p).then(|| {
                    os.aw_profile
                        .get(&p)
                        .cloned()
                        .unwrap_or_else(|| "default".into())
                })
            },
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
        let (r, saved) = run(&os, 5600, false, Some(25600));
        let r = r.unwrap();
        // Told once when it was chosen; a reuse stays quiet and rewrites nothing.
        assert_eq!((r.port, r.notice), (25600, None));
        assert!(saved.is_empty());
    }

    #[test]
    fn saved_port_outlives_the_reservation() {
        // 5600 is free again, but clients were moved to 5611: keep serving there.
        let (r, saved) = run(&Os::default(), 5600, false, Some(5611));
        let r = r.unwrap();
        assert_eq!((r.port, r.notice), (5611, None));
        assert!(saved.is_empty());
    }

    #[test]
    fn saved_port_is_not_used_beside_a_live_activitywatch_or_when_held_by_others() {
        let live = Os {
            in_use: [5611].into(),
            aw: [5611].into(),
            ..Default::default()
        };
        let message = run(&live, 5600, false, Some(5611))
            .0
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("already running") && message.contains("5611"),
            "{message}"
        );

        let held = Os {
            in_use: [5611].into(),
            ..Default::default()
        };
        let (r, saved) = run(&held, 5600, false, Some(5611));
        let r = r.unwrap();
        assert_eq!(r.port, 5600);
        // The port changes for this run, so the user hears about it.
        let notice = r.notice.unwrap();
        assert!(
            notice.contains("5611") && notice.contains("localhost:5600"),
            "{notice}"
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn explicit_port_ignores_the_saved_fallback() {
        assert_eq!(
            run(&Os::default(), 5600, true, Some(5611)).0.unwrap().port,
            5600
        );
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
    fn exclusive_same_profile_on_requested_port_is_a_duplicate_not_a_fallback() {
        // Windows SO_EXCLUSIVEADDRUSE maps to PermissionDenied, same as a
        // reservation. Probe requested before falling back so a live same-profile
        // server is not split onto 5611.
        let os = Os {
            refused: [5600].into(),
            aw: [5600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        let message = r.unwrap_err().to_string();
        assert!(
            message.contains("already running") && message.contains("5600"),
            "{message}"
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn exclusive_other_profile_on_requested_port_still_falls_back() {
        let os = Os {
            refused: [5600].into(),
            aw: [5600].into(),
            aw_profile: [(5600, "research".into())].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        let r = r.unwrap();
        assert_eq!(r.port, FALLBACK_PORTS[0]);
        assert_eq!(saved, vec![FALLBACK_PORTS[0]]);
    }

    #[test]
    fn exclusive_same_profile_on_saved_fallback_is_a_duplicate_not_a_new_port() {
        // P1: requested 5600 is reserved; the earlier instance holds saved
        // 5611 with SO_EXCLUSIVEADDRUSE (PermissionDenied, not Ok(false)).
        // Skipping without a same-profile probe would pick 15600, overwrite
        // the saved file, and split the data.
        let os = Os {
            refused: [5600, 5611].into(),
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
    fn exclusive_same_profile_on_unsaved_fallback_candidate_is_a_duplicate() {
        let os = Os {
            refused: [5600, 5611].into(),
            aw: [5611].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        let message = r.unwrap_err().to_string();
        assert!(
            message.contains("already running") && message.contains("5611"),
            "{message}"
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn same_profile_on_a_later_candidate_is_a_duplicate_even_when_an_earlier_one_is_free() {
        // Started with `--port 15600`, then started normally while 5600 is reserved.
        let os = Os {
            refused: [5600].into(),
            in_use: [15600].into(),
            aw: [15600].into(),
            ..Default::default()
        };
        for saved_port in [None, Some(5611)] {
            let (r, saved) = run(&os, 5600, false, saved_port);
            let message = r.unwrap_err().to_string();
            assert!(
                message.contains("already running") && message.contains("15600"),
                "{message}"
            );
            assert!(saved.is_empty());
        }
        // Another profile there does not matter: the first free port is used.
        let r = run_profile(&os, 5600, false, None, "research").0.unwrap();
        assert_eq!(r.port, 5611);
    }

    #[test]
    fn exclusive_same_profile_on_saved_port_when_requested_is_free_is_a_duplicate() {
        // Requested 5600 binds; saved 5611 is exclusive-held by this profile.
        // Returning to 5600 would start a second server beside the first.
        let os = Os {
            refused: [5611].into(),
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
    fn exclusive_other_profile_on_fallback_candidate_is_skipped() {
        let os = Os {
            refused: [5600, 5611].into(),
            aw: [5611].into(),
            aw_profile: [(5611, "research".into())].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, Some(5611));
        let r = r.unwrap();
        assert_eq!(r.port, 15600);
        assert_eq!(saved, vec![15600]);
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
    fn saved_port_is_kept_when_another_program_takes_the_requested_one() {
        // The reservation is gone and an unrelated server now holds 5600. ActivityWatch
        // would have used 5611 anyway, so tracking must not stop.
        let busy = Os {
            in_use: [5600].into(),
            ..Default::default()
        };
        let (r, saved) = run(&busy, 5600, false, Some(5611));
        let r = r.unwrap();
        assert_eq!((r.port, r.notice), (5611, None));
        assert!(saved.is_empty());
        // An explicit --port still wins, and still reports the conflict.
        let (r, _) = run(&busy, 5600, true, Some(5611));
        assert!(r.unwrap_err().is_port_conflict());
    }

    #[test]
    fn busy_requested_port_never_starts_a_second_server_beside_this_profile() {
        for (in_use, aw) in [(vec![5600], 5600), (vec![5600, 5611], 5611)] {
            let os = Os {
                in_use: in_use.into_iter().collect(),
                aw: [aw].into(),
                ..Default::default()
            };
            let message = run(&os, 5600, false, Some(5611)).0.unwrap_err().to_string();
            assert!(
                message.contains("already running") && message.contains(&aw.to_string()),
                "{message}"
            );
        }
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
    fn named_profile_skips_fallback_port_held_by_another_activitywatch() {
        let os = Os {
            refused: [5601].into(),
            in_use: [5611].into(),
            aw: [5611].into(),
            ..Default::default()
        };
        let (r, saved) = run_profile(&os, 5601, false, None, "research");
        let r = r.unwrap();
        assert_eq!(r.port, 15600);
        assert_eq!(saved, vec![15600]);
    }

    #[test]
    fn named_profile_still_aborts_when_its_own_saved_port_has_the_same_profile() {
        let os = Os {
            refused: [5601].into(),
            in_use: [5611].into(),
            aw: [5611].into(),
            aw_profile: [(5611, "research".into())].into(),
            ..Default::default()
        };
        let (r, saved) = run_profile(&os, 5601, false, Some(5611), "research");
        let message = r.unwrap_err().to_string();
        assert!(
            message.contains("already running") && message.contains("5611"),
            "{message}"
        );
        assert!(saved.is_empty());
    }

    #[test]
    fn default_profile_skips_fallback_held_by_a_named_profile() {
        // P2: research already fell back to 5611; default's first candidate is 5611.
        let os = Os {
            refused: [5600].into(),
            in_use: [5611].into(),
            aw: [5611].into(),
            aw_profile: [(5611, "research".into())].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, None);
        let r = r.unwrap();
        assert_eq!(r.port, 15600);
        assert_eq!(saved, vec![15600]);
    }

    #[test]
    fn named_profile_skips_its_saved_port_when_another_profile_holds_it() {
        let os = Os {
            refused: [5601].into(),
            in_use: [5611].into(),
            aw: [5611].into(),
            ..Default::default()
        };
        let (r, saved) = run_profile(&os, 5601, false, Some(5611), "research");
        let r = r.unwrap();
        assert_eq!(r.port, 15600);
        assert_eq!(saved, vec![15600]);
    }

    #[test]
    fn saved_port_held_by_another_profile_returns_to_the_free_requested_port() {
        let os = Os {
            in_use: [5611].into(),
            aw: [5611].into(),
            aw_profile: [(5611, "research".into())].into(),
            ..Default::default()
        };
        let (r, saved) = run(&os, 5600, false, Some(5611));
        let r = r.unwrap();
        assert_eq!(r.port, 5600);
        assert!(r.notice.unwrap().contains("localhost:5600"));
        assert!(saved.is_empty());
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
    fn saved_choice_applies_only_to_its_port_and_the_fixed_list() {
        let dir = std::env::temp_dir().join(format!("aw-port-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(SAVED_PORT_FILE);
        std::fs::write(&file, "5600 25600\n").unwrap();
        assert_eq!(read_saved(&file, 5600), Some(25600));
        assert_eq!(read_saved(&file, 5700), None, "made for another port");
        for bad in ["5600 80", "5600", "junk", "25600"] {
            std::fs::write(&file, bad).unwrap();
            assert_eq!(read_saved(&file, 5600), None, "{bad}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
