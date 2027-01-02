//! Explain port conflicts without claiming that the info endpoint identifies a launcher.
use std::{fmt, io::Read, time::Duration};

#[derive(Debug)]
pub(crate) enum StartupError {
    PortConflict(String),
    Other(String),
}

impl StartupError {
    pub(crate) fn port_conflict(port: u16) -> Self {
        Self::PortConflict(port_conflict_message(port, probe_activitywatch(port)))
    }

    /// A candidate port is held by a running ActivityWatch: starting a second server would
    /// split the data, so stop with the existing "already running" message.
    pub(crate) fn activitywatch_running(port: u16) -> Self {
        Self::PortConflict(port_conflict_message(port, true))
    }

    /// The pre-flight bind failed for a reason other than "in use". A permission
    /// error means the OS withheld the port (on Windows, usually a range reserved
    /// by Hyper-V/WSL: WSAEACCES, 10013), so say that instead of a raw OS error.
    pub(crate) fn from_port_check(port: u16, error: &std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::PortConflict(port_reserved_message(port))
        } else {
            Self::Other(format!("Failed to check port availability: {error}"))
        }
    }

    // Mini mode shows these two as a notification, which may be cut after a few
    // lines, so what to do comes before the path.
    pub(crate) fn database_not_open(path: &str) -> Self {
        Self::Other(format!(
            "ActivityWatch can't open its database. \
             Don't delete the file: your history may still be in it.\n\n{path}\n\n\
             Nothing would be recorded, so ActivityWatch did not start. \
             The file may be damaged, another program may be using it, the disk may be full, \
             or ActivityWatch may not be allowed to write to it or its folder. \
             If it is damaged, this page tells you how to rebuild it:\n\n\
             https://docs.activitywatch.net/en/latest/faq.html#recovering-a-corrupted-database"
        ))
    }

    pub(crate) fn database_write_protected(path: &str) -> Self {
        Self::Other(format!(
            "ActivityWatch can't write to its database. \
             Make the file and its folder writable for your user, then start ActivityWatch again.\n\n{path}\n\n\
             Nothing would be recorded, so ActivityWatch did not start. \
             If the file and its folder already are writable, the disk itself may be mounted read-only."
        ))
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
        matches!(self, Self::PortConflict(_))
    }

    /// Port conflicts happen at bind time. Other failures can fire after the
    /// server has already been running, so they must not say "could not start".
    pub(crate) fn notification_title(&self) -> &'static str {
        if self.is_port_conflict() {
            "ActivityWatch could not start"
        } else {
            "ActivityWatch Error"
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
        }
    }
}

fn port_reserved_message(port: u16) -> String {
    port_reserved_message_for_platform(port, cfg!(windows))
}

fn port_reserved_message_for_platform(port: u16, is_windows: bool) -> String {
    if is_windows {
        format!(
            "The operating system does not allow ActivityWatch to use port {port}. \
             On Windows this usually means Hyper-V or WSL reserved a port range that includes it \
             (run `netsh interface ipv4 show excludedportrange protocol=tcp` to check). \
             Start aw-tauri with another port using --port, or reserve {port} for ActivityWatch."
        )
    } else {
        format!(
            "The operating system does not allow ActivityWatch to use port {port}. \
             This port may be privileged (below 1024) or restricted by local system policy. \
             Start aw-tauri with an unprivileged port using --port."
        )
    }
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

/// Shape of a successful `/api/0/info` probe. `profile` is present on current
/// servers; older ones omit it and still count as ActivityWatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActivityWatchInfo {
    pub profile: Option<String>,
}

pub(crate) fn probe_activitywatch(port: u16) -> bool {
    probe_activitywatch_info(port).is_some()
}

pub(crate) fn probe_activitywatch_info(port: u16) -> Option<ActivityWatchInfo> {
    // A blocking client's runtime cannot be dropped inside Tokio. A short
    // dedicated thread makes every caller safe from both startup paths.
    std::thread::spawn(move || probe_blocking(port))
        .join()
        .ok()
        .flatten()
}

fn probe_blocking(port: u16) -> Option<ActivityWatchInfo> {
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
        return None;
    }
    let mut bytes = Vec::new();
    response.take(4097).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    if !(value["hostname"].is_string()
        && value["version"].is_string()
        && value["testing"].is_boolean())
    {
        return None;
    }
    Some(ActivityWatchInfo {
        profile: value["profile"].as_str().map(str::to_string),
    })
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
    fn probe_is_safe_to_call_inside_a_tokio_runtime() {
        // The GUI path reaches the probe from code that may already be inside
        // a runtime; a blocking reqwest client panics there if built on that thread.
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        with_response(
            response(r#"{"hostname":"local","version":"v0.14.0","testing":false}"#),
            |port| {
                runtime.block_on(async {
                    assert!(probe_activitywatch_info(port).is_some());
                });
            },
        );
    }

    #[test]
    fn probe_reads_profile_when_present_and_stays_activitywatch_without_it() {
        with_response(
            response(
                r#"{"hostname":"local","version":"v0.14.0","testing":false,"profile":"research"}"#,
            ),
            |port| {
                let info = probe_activitywatch_info(port).expect("identified");
                assert_eq!(info.profile.as_deref(), Some("research"));
            },
        );
        with_response(
            response(r#"{"hostname":"local","version":"v0.14.0","testing":false}"#),
            |port| {
                let info = probe_activitywatch_info(port).expect("identified");
                assert_eq!(info.profile, None);
            },
        );
    }

    #[test]
    fn oversized_responses_stay_generic() {
        // First 4097 bytes must themselves be valid ActivityWatch JSON so a
        // missing `bytes.len() > 4096` check still fails even when take(4097)
        // remains. Pad hostname until the object is exactly 4097 bytes.
        let prefix = r#"{"hostname":""#;
        let suffix = r#"","version":"v0.14.0","testing":false}"#;
        let hostname_len = 4097 - prefix.len() - suffix.len();
        let body = format!("{prefix}{}{suffix}", "x".repeat(hostname_len));
        assert_eq!(body.len(), 4097);
        with_response(response(&body), |port| {
            assert!(!probe_activitywatch(port));
        });
    }

    #[test]
    fn permission_denied_preflight_explains_reserved_port() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let failure = StartupError::from_port_check(5600, &denied);
        assert!(failure.is_port_conflict());
        let message = failure.to_string();
        assert!(message.contains("5600") && message.contains("--port"));
        assert!(!message.contains("os error"));
        if cfg!(windows) {
            assert!(message.contains("excludedportrange"));
        } else {
            assert!(!message.contains("excludedportrange"));
            assert!(!message.contains("Hyper-V"));
            assert!(message.contains("privileged"));
        }
        let other = std::io::Error::from(std::io::ErrorKind::InvalidInput);
        assert!(!StartupError::from_port_check(5600, &other).is_port_conflict());
    }

    #[test]
    fn port_reserved_message_is_platform_specific() {
        let windows = port_reserved_message_for_platform(5600, true);
        assert!(windows.contains("5600"));
        assert!(windows.contains("Hyper-V"));
        assert!(windows.contains("excludedportrange"));
        assert!(windows.contains("--port"));

        let unix = port_reserved_message_for_platform(80, false);
        assert!(unix.contains("80"));
        assert!(unix.contains("privileged"));
        assert!(unix.contains("--port"));
        assert!(!unix.contains("Windows"));
        assert!(!unix.contains("Hyper-V"));
        assert!(!unix.contains("netsh"));
        assert!(!unix.contains("sudo"));
    }

    #[test]
    fn late_bind_conflict_uses_same_notification_class() {
        with_response(response("{}"), |port| {
            let error: rocket::Error =
                rocket::error::ErrorKind::Bind(std::io::Error::from(std::io::ErrorKind::AddrInUse))
                    .into();
            let failure = StartupError::from_launch(port, &error);
            assert!(failure.is_port_conflict());
            assert_eq!(
                failure.notification_title(),
                "ActivityWatch could not start"
            );
        });
        let error: rocket::Error = rocket::error::ErrorKind::Bind(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        ))
        .into();
        let other = StartupError::from_launch(5600, &error);
        assert!(!other.is_port_conflict());
        assert_eq!(other.notification_title(), "ActivityWatch Error");
        assert_eq!(
            StartupError::from("task panicked".to_string()).notification_title(),
            "ActivityWatch Error"
        );
    }

    #[test]
    fn competing_listener_after_preflight_produces_port_conflict() {
        // Other tests in this process bind ephemeral ports too, so one can take
        // the freed port before the competitor binds it. Retry on a fresh port.
        let (port, _competitor) = (0..20)
            .find_map(|_| {
                let available = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = available.local_addr().unwrap().port();
                drop(available);
                if !crate::is_port_available(port).ok()? {
                    return None;
                }
                let competitor = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).ok()?;
                Some((port, competitor))
            })
            .expect("no free port after preflight in 20 tries");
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
