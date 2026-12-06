//! Explain port conflicts without claiming that the info endpoint identifies a launcher.
use std::{fmt, io::Read, time::Duration};

#[derive(Debug)]
pub(crate) enum StartupError {
    PortConflict(String),
    /// The OS withheld `port`; `fallback` is a free port from [`FALLBACK_PORTS`].
    PortReserved {
        port: u16,
        fallback: Option<u16>,
    },
    Other(String),
}

/// Ports offered when the OS withholds the configured one. A fixed list, not a
/// random free port, so users and the browser extension can find the server.
/// Spread more than 100 apart: Windows reserves whole blocks (often 100 ports),
/// so a neighbour of 5600 is usually reserved too.
pub(crate) const FALLBACK_PORTS: [u16; 4] = [5710, 5820, 6600, 7600];

/// The first fallback port that binds right now, skipping `requested`.
fn find_fallback_port(requested: u16) -> Option<u16> {
    FALLBACK_PORTS
        .into_iter()
        .filter(|&port| port != requested)
        .find(|&port| matches!(crate::is_port_available(port), Ok(true)))
}

impl StartupError {
    pub(crate) fn port_conflict(port: u16) -> Self {
        // A blocking client's runtime cannot be dropped inside Tokio. A short
        // dedicated thread also makes this callable from both startup paths.
        let activitywatch = std::thread::spawn(move || probe_activitywatch(port))
            .join()
            .unwrap_or(false);
        Self::PortConflict(port_conflict_message(port, activitywatch))
    }

    /// The pre-flight bind failed for a reason other than "in use". A permission
    /// error means the OS withheld the port (on Windows, usually a range reserved
    /// by Hyper-V/WSL: WSAEACCES, 10013), so say that instead of a raw OS error.
    pub(crate) fn from_port_check(port: u16, error: &std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::PortReserved {
                port,
                fallback: find_fallback_port(port),
            }
        } else {
            Self::Other(format!("Failed to check port availability: {error}"))
        }
    }

    pub(crate) fn from_launch(port: u16, error: &rocket::Error) -> Self {
        match error.kind() {
            rocket::error::ErrorKind::Bind(error)
                if error.kind() == std::io::ErrorKind::AddrInUse =>
            {
                Self::port_conflict(port)
            }
            _ => Self::Other(format!("ActivityWatch server failed: {error}")),
        }
    }

    pub(crate) fn is_port_conflict(&self) -> bool {
        matches!(self, Self::PortConflict(_) | Self::PortReserved { .. })
    }

    /// `(reserved port, free fallback port)` when switching ports would let
    /// ActivityWatch start.
    pub(crate) fn reserved_fallback(&self) -> Option<(u16, u16)> {
        match self {
            Self::PortReserved {
                port,
                fallback: Some(fallback),
            } => Some((*port, *fallback)),
            _ => None,
        }
    }
}

impl From<String> for StartupError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PortConflict(message) | Self::Other(message) => formatter.write_str(message),
            Self::PortReserved { port, fallback } => {
                formatter.write_str(&port_reserved_message(*port, *fallback))
            }
        }
    }
}

fn port_reserved_message(port: u16, fallback: Option<u16>) -> String {
    let mut message = format!(
        "The operating system does not allow ActivityWatch to use port {port}. \
         On Windows this usually means Hyper-V or WSL reserved a port range that includes it \
         (run `netsh interface ipv4 show excludedportrange protocol=tcp` to check). \
         Start aw-tauri with another port using --port, or reserve {port} for ActivityWatch."
    );
    if let Some(fallback) = fallback {
        message.push_str(&format!(
            " Port {fallback} is free: set `port = {fallback}` in config.toml or pass --port {fallback}, \
             and set the same port in the browser extension."
        ));
    }
    message
}

fn port_conflict_message(port: u16, activitywatch: bool) -> String {
    if activitywatch {
        format!(
            "Another ActivityWatch server is already running on port {port} (for example, from aw-qt). \
             Quit the other ActivityWatch instance, then start aw-tauri again. \
             If this happens at login, disable one of the two ActivityWatch startup entries."
        )
    } else {
        format!(
            "Port {port} is already in use. Quit the application using it, \
             or choose another port for aw-tauri with --port, then try again."
        )
    }
}

fn probe_activitywatch(port: u16) -> bool {
    let probe = || -> Option<bool> {
        // Only inspect this loopback listener: never follow redirects or use
        // environment proxies. A failed/unauthorized probe stays generic.
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(750))
            .build()
            .ok()?;
        let response = client
            .get(format!("http://127.0.0.1:{port}/api/0/info"))
            .send()
            .ok()?;
        if !response.status().is_success() {
            return Some(false);
        }
        let mut bytes = Vec::new();
        response.take(4097).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 4096 {
            return Some(false);
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        Some(
            value["hostname"].is_string()
                && value["version"].is_string()
                && value["testing"].is_boolean(),
        )
    };
    probe().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener, thread};

    fn with_response(response: String, test: impl FnOnce(u16)) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 2048];
            let count = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..count]).starts_with("GET /api/0/info "));
            stream.write_all(response.as_bytes()).unwrap();
        });
        test(port);
        server.join().unwrap();
    }

    fn response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn identifies_activitywatch_and_explains_login_conflict() {
        with_response(
            response(r#"{"hostname":"local","version":"v0.14.0","testing":false}"#),
            |port| {
                let error = StartupError::port_conflict(port);
                assert!(error.is_port_conflict());
                let message = error.to_string();
                assert!(message.contains("Another ActivityWatch server"));
                assert!(message.contains("for example, from aw-qt"));
                assert!(message.contains("startup entries"));
                assert!(message.contains(&port.to_string()));
            },
        );
    }

    #[test]
    fn unrelated_or_unreadable_service_is_not_labelled_activitywatch() {
        for body in [
            "not json",
            r#"{"version":"other"}"#,
            r#"{"hostname":"x","version":"x","testing":"false"}"#,
        ] {
            with_response(response(body), |port| {
                let message = StartupError::port_conflict(port).to_string();
                assert!(message.contains("--port"));
                assert!(!message.contains("aw-qt"));
            });
        }
    }

    #[test]
    fn redirects_to_activitywatch_stay_generic() {
        let mut identified = false;
        with_response(
            response(r#"{"hostname":"local","version":"v0.14.0","testing":false}"#),
            |destination| {
                with_response(
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{destination}/api/0/info\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    |port| identified = probe_activitywatch(port),
                );
                if !identified {
                    // Consume the unused destination and verify that following
                    // the redirect really would identify an ActivityWatch server.
                    assert!(probe_activitywatch(destination));
                }
            },
        );
        assert!(!identified, "the probe must not follow redirects");
    }

    #[test]
    fn oversized_responses_stay_generic() {
        with_response(response(&"x".repeat(4097)), |port| {
            assert!(!probe_activitywatch(port));
        });
    }

    #[test]
    fn permission_denied_preflight_explains_reserved_port() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let failure = StartupError::from_port_check(5600, &denied);
        assert!(failure.is_port_conflict());
        let message = failure.to_string();
        assert!(message.contains("5600") && message.contains("excludedportrange"));
        assert!(!message.contains("os error"));
        let other = std::io::Error::from(std::io::ErrorKind::InvalidInput);
        assert!(!StartupError::from_port_check(5600, &other).is_port_conflict());
    }

    #[test]
    fn reserved_port_offers_a_free_fallback() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let failure = StartupError::from_port_check(5600, &denied);
        // CI may hold any one candidate; with all four busy there is no offer.
        if let Some((port, fallback)) = failure.reserved_fallback() {
            assert_eq!(port, 5600);
            assert!(FALLBACK_PORTS.contains(&fallback));
            assert!(failure.to_string().contains(&format!("--port {fallback}")));
        }
        let failure = StartupError::PortReserved {
            port: 5600,
            fallback: None,
        };
        assert_eq!(failure.reserved_fallback(), None);
        assert!(!failure.to_string().contains("is free"));
    }

    #[test]
    fn fallback_skips_busy_and_requested_ports() {
        let first = FALLBACK_PORTS[0];
        // Hold the first candidate (unless something else already does).
        let _held = std::net::TcpListener::bind(("127.0.0.1", first));
        let fallback = find_fallback_port(FALLBACK_PORTS[1]);
        assert_ne!(fallback, Some(first));
        assert_ne!(fallback, Some(FALLBACK_PORTS[1]));
    }

    #[test]
    fn late_bind_conflict_uses_same_notification_class() {
        with_response(response("{}"), |port| {
            let error: rocket::Error =
                rocket::error::ErrorKind::Bind(std::io::Error::from(std::io::ErrorKind::AddrInUse))
                    .into();
            assert!(StartupError::from_launch(port, &error).is_port_conflict());
        });
        let error: rocket::Error = rocket::error::ErrorKind::Bind(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        ))
        .into();
        assert!(!StartupError::from_launch(5600, &error).is_port_conflict());
    }

    #[test]
    fn competing_listener_after_preflight_produces_port_conflict() {
        let available = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = available.local_addr().unwrap().port();
        drop(available);
        assert!(crate::is_port_available(port).unwrap());
        let _competitor = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let server = rocket::build().configure(rocket::Config {
                address: std::net::Ipv4Addr::LOCALHOST.into(),
                port,
                ..rocket::Config::default()
            });
            let error = server.launch().await.unwrap_err();
            assert!(StartupError::from_launch(port, &error).is_port_conflict());
        });
    }

    #[test]
    fn slow_listener_is_bounded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let start = std::time::Instant::now();
        assert!(!probe_activitywatch(port));
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
