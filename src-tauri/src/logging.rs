use fern::colors::{Color, ColoredLevelConfig};
use log::LevelFilter;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const MAX_LOG_SIZE: u64 = 32 * 1024 * 1024; // 32MB
const MAX_ROTATED_LOGS: usize = 5; // Keep last 5 rotated logs

/// Log file for the embedded aw-server-rust, next to `aw-tauri.log`.
const SERVER_LOG_NAME: &str = "aw-server-rust.log";

/// Log targets of the embedded aw-server-rust. aw-qt runs the server as its own process, which
/// writes its own log; aw-tauri runs it in-process, so its records need routing to a file of their
/// own (ActivityWatch/activitywatch#1610). Rocket's indented targets are module-qualified too
/// (for example `rocket::server::_` and `rocket::launch::_`).
const SERVER_CRATES: &[&str] = &[
    "aw_server",
    "aw_datastore",
    "aw_query",
    "aw_transform",
    "aw_models",
];
const SERVER_EXTRA_TARGETS: &[&str] = &["rocket", "rocket_cors"];

fn is_server_target(target: &str) -> bool {
    SERVER_CRATES
        .iter()
        .chain(SERVER_EXTRA_TARGETS)
        .any(|name| {
            target
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        })
}

/// Rotate log file if it exceeds MAX_LOG_SIZE
pub fn rotate_log_if_needed() -> Result<(), std::io::Error> {
    rotate_if_larger_than(&get_log_path()?, MAX_LOG_SIZE)
}

/// Log file path, or an I/O error when its directory cannot be created, so
/// startup and tray actions can continue without a log file.
pub fn get_log_path() -> Result<PathBuf, std::io::Error> {
    crate::dirs::get_log_path().map_err(|()| std::io::Error::other("log directory is unavailable"))
}

fn rotate_if_larger_than(log_path: &Path, max_size: u64) -> Result<(), std::io::Error> {
    // Check if log file exists and get its size
    if !log_path.exists() {
        return Ok(());
    }

    let metadata = fs::metadata(log_path)?;
    let file_size = metadata.len();

    // Only rotate if file exceeds the size limit
    if file_size <= max_size {
        return Ok(());
    }

    // Create rotated filename with timestamp
    let timestamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let log_dir = log_path.parent().expect("Failed to get log dir");
    let log_name = log_path.file_stem().expect("Failed to get log filename");
    let rotated_name = format!("{}.{}.log", log_name.to_string_lossy(), timestamp);
    let rotated_path = log_dir.join(rotated_name);

    // Rename current log file
    fs::rename(log_path, &rotated_path)?;

    // Clean up old rotated logs, keeping only MAX_ROTATED_LOGS most recent
    cleanup_old_logs(log_dir, log_name.to_string_lossy().as_ref())?;

    Ok(())
}

/// Only names produced by `rotate_if_larger_than` (`<log_name>.<%Y-%m-%d_%H-%M-%S>.log`)
/// count as rotated logs, so files a user saves next to them are never deleted.
fn is_rotated_log_name(file_name: &str, log_name: &str) -> bool {
    file_name
        .strip_prefix(log_name)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.strip_suffix(".log"))
        .is_some_and(|stamp| {
            chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H-%M-%S").is_ok()
        })
}

/// Remove old rotated logs, keeping only the most recent MAX_ROTATED_LOGS.
fn cleanup_old_logs(log_dir: &std::path::Path, log_name: &str) -> Result<(), std::io::Error> {
    let mut rotated_logs: Vec<_> = fs::read_dir(log_dir)?
        .filter_map(|entry| entry.ok())
        .filter(|entry| is_rotated_log_name(&entry.file_name().to_string_lossy(), log_name))
        .collect();

    // Sort by modification time (newest first)
    rotated_logs.sort_by_key(|entry| {
        entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    rotated_logs.reverse();

    // Remove logs beyond MAX_ROTATED_LOGS
    for log_to_remove in rotated_logs.iter().skip(MAX_ROTATED_LOGS) {
        fs::remove_file(log_to_remove.path())?;
    }

    Ok(())
}

/// Set up logging configuration - only capture log calls, suppress all other output
pub fn setup_logging() -> Result<(), fern::InitError> {
    // Check environment variables for verbose logging
    let aw_trace = std::env::var("AW_TRACE").is_ok();
    let aw_debug = std::env::var("AW_DEBUG").is_ok();

    let log_path = get_log_path()?;
    let log_dir = log_path.parent().expect("Failed to get log dir");
    std::fs::create_dir_all(log_dir)?;

    // Configure colors for log levels
    let colors = ColoredLevelConfig::new()
        .error(Color::Red)
        .warn(Color::Yellow)
        .info(Color::Green)
        .debug(Color::Blue)
        .trace(Color::BrightBlue);

    // Base configuration
    let base_config = fern::Dispatch::new().format(move |out, message, record| {
        out.finish(format_args!(
            "[{timestamp}][{level}][{target}] {message}",
            timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            level = colors.color(record.level()),
            target = record.target(),
            message = message,
        ))
    });
    // Configure output to file
    let server_log_path = log_dir.join(SERVER_LOG_NAME);
    let file: Box<dyn Write + Send> = Box::new(RotatingFile::open(log_path, MAX_LOG_SIZE)?);
    // If the server log can't be opened, its records stay in aw-tauri.log rather than being lost.
    let server_file = match RotatingFile::open(server_log_path, MAX_LOG_SIZE) {
        Ok(server_file) => Some(Box::new(server_file) as Box<dyn Write + Send>),
        Err(e) => {
            eprintln!("Unable to open {SERVER_LOG_NAME}, logging the server to aw-tauri.log: {e}");
            None
        }
    };

    // Build the final dispatcher
    // Sanitize before the timestamp/level formatter, rather than replacing that formatter.
    with_levels(fern::Dispatch::new(), aw_debug, aw_trace)
        .chain(base_config.chain(file_output(file.into(), server_file.map(Into::into))))
        .apply()?;

    log::info!("Logging initialized");
    Ok(())
}

/// The log files: capped at Info, with embedded-server records split off when `server` is given.
fn file_output(app: fern::Output, server: Option<fern::Output>) -> fern::Dispatch {
    fern::Dispatch::new()
        .level(LevelFilter::Info)
        .chain(split_server_output(app, server))
}

/// Send embedded-server records to `server`, everything else to `app`. Without a server output,
/// everything goes to `app`.
fn split_server_output(app: fern::Output, server: Option<fern::Output>) -> fern::Dispatch {
    match server {
        Some(server) => fern::Dispatch::new()
            .chain(
                fern::Dispatch::new()
                    .filter(|meta| !is_server_target(meta.target()))
                    .chain(app),
            )
            .chain(
                fern::Dispatch::new()
                    .filter(|meta| is_server_target(meta.target()))
                    .chain(server),
            ),
        None => fern::Dispatch::new().chain(app),
    }
}

/// Level filters: our own code at the configured level, other crates quieter.
fn with_levels(dispatch: fern::Dispatch, aw_debug: bool, aw_trace: bool) -> fern::Dispatch {
    // Determine log levels based on environment variables
    let logging_level = if aw_trace {
        LevelFilter::Trace
    } else if aw_debug {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    };

    let module_logging_level = if aw_debug || aw_trace {
        LevelFilter::Info
    } else {
        LevelFilter::Error
    };

    let dispatch = dispatch
        .level(module_logging_level) // Default level based on environment variables
        // Set specific log levels for modules - only show our own code
        .level_for("aw_tauri", LevelFilter::Debug)
        .level_for("aw_tauri_lib", logging_level);
    // The embedded server logs at Info, like aw-server-rust run on its own, so its warnings
    // (failed imports, rejected events) reach its log instead of being dropped. Info, not
    // `logging_level`: `file_output` caps the files at Info, so Debug would never reach them.
    SERVER_CRATES
        .iter()
        .fold(dispatch, |dispatch, krate| {
            dispatch.level_for(*krate, LevelFilter::Info)
        })
        // Rocket logs every request line, query included, at Info. The dashboard is first loaded
        // with `?token=<api key>`, so cap Rocket at Warn without raising the normal Error level (#340).
        .level_for("rocket", module_logging_level.min(LevelFilter::Warn))
        // Warn/Error diagnostics can also include the full URI (e.g. unmatched routes).
        // Omit everything from the query delimiter onwards, including any styled URI suffix.
        .format(|out, message, record| {
            let target = record.target();
            if target == "rocket" || target.starts_with("rocket::") {
                let message = message.to_string();
                if let Some((prefix, _)) = message.split_once('?') {
                    out.finish(format_args!("{prefix}?[query omitted]"));
                } else {
                    out.finish(format_args!("{message}"));
                }
            } else {
                out.finish(*message);
            }
        })
}

/// Log file that rotates itself once it passes `max_size`.
///
/// Rotating only at startup isn't enough: aw-tauri usually runs for weeks, so the log could grow
/// far past the limit in between. fern flushes after every record, so rotating in `flush` never
/// splits a line across files.
struct RotatingFile {
    path: PathBuf,
    max_size: u64,
    /// `None` only if reopening after a rotation failed; the next write retries.
    file: Option<File>,
    size: u64,
}

impl RotatingFile {
    fn open(path: PathBuf, max_size: u64) -> io::Result<Self> {
        let file = fern::log_file(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            max_size,
            file: Some(file),
            size,
        })
    }

    fn file(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            let file = fern::log_file(&self.path)?;
            self.size = file.metadata()?.len();
            self.file = Some(file);
        }
        Ok(self.file.as_mut().expect("log file was just opened"))
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Close the file first: Windows can't rename a file that is still open.
        self.file = None;
        let rotated = rotate_if_larger_than(&self.path, self.max_size);
        self.file()?;
        rotated
    }
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.file()?.write(buf)?;
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file()?.flush()?;
        if self.size > self.max_size {
            self.rotate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn unavailable_log_path_does_not_panic() {
        const CHILD: &str = "AW_TAURI_TEST_UNAVAILABLE_LOG_PATH";
        if std::env::var_os(CHILD).is_some() {
            assert!(rotate_log_if_needed().is_err());
            assert!(setup_logging().is_err());
            assert!(get_log_path().is_err());
            return;
        }

        // Isolate XDG_CACHE_HOME in a child so parallel tests keep their own paths.
        let dir = std::env::temp_dir().join(format!("aw-tauri-log-path-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("not-a-directory");
        fs::write(&blocker, b"file in the way").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "logging::tests::unavailable_log_path_does_not_panic",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_CACHE_HOME", &blocker)
            .status()
            .unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(status.success(), "unavailable log path panicked in child");
    }

    #[test]
    fn rotating_file_rotates_once_past_max_size() {
        let dir = std::env::temp_dir().join(format!("aw-tauri-log-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("aw-tauri.log");

        let mut file = RotatingFile::open(path.clone(), 100).unwrap();
        file.write_all(&[b'a'; 60]).unwrap();
        file.flush().unwrap();
        file.write_all(&[b'b'; 60]).unwrap();
        file.flush().unwrap();
        file.write_all(b"after").unwrap();
        file.flush().unwrap();

        let rotated: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path() != path)
            .collect();
        assert_eq!(rotated.len(), 1);
        assert_eq!(fs::metadata(rotated[0].path()).unwrap().len(), 120);
        assert_eq!(fs::read(&path).unwrap(), b"after");

        fs::remove_dir_all(&dir).unwrap();
    }
    fn passes(target: &str, level: log::Level, aw_debug: bool) -> bool {
        passes_message(target, level, aw_debug, false, "ordinary diagnostic")
    }

    fn passes_message(
        target: &str,
        level: log::Level,
        aw_debug: bool,
        aw_trace: bool,
        message: &str,
    ) -> bool {
        captured_message(target, level, aw_debug, aw_trace, message).is_some()
    }

    fn captured_message(
        target: &str,
        level: log::Level,
        aw_debug: bool,
        aw_trace: bool,
        message: &str,
    ) -> Option<String> {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let (_, logger) = with_levels(fern::Dispatch::new(), aw_debug, aw_trace)
            .chain(tx)
            .into_log();
        logger.log(
            &log::Record::builder()
                .target(target)
                .level(level)
                .args(format_args!("{message}"))
                .build(),
        );
        rx.try_recv().ok()
    }

    #[test]
    fn server_targets_match_whole_crate_names() {
        for target in [
            "aw_server",
            "aw_server::endpoints::import",
            "aw_datastore::worker",
            "aw_query::functions",
            "rocket::server::_",
            "rocket::launch::_",
        ] {
            assert!(is_server_target(target), "{target}");
        }
        for target in [
            "aw_tauri_lib",
            "aw_tauri",
            "aw_serverx",
            "aw_server_extra::x",
            "_",
            "launch_",
            "tao",
            "",
        ] {
            assert!(!is_server_target(target), "{target}");
        }
    }

    /// A record through the same chain `setup_logging` builds: level filters, then `file_output`.
    /// Returns what reached (aw-tauri.log, aw-server-rust.log).
    fn route(
        server_log: bool,
        target: &str,
        level: log::Level,
        aw_debug: bool,
    ) -> (Option<String>, Option<String>) {
        let (app_tx, app_rx) = std::sync::mpsc::channel::<String>();
        let (server_tx, server_rx) = std::sync::mpsc::channel::<String>();
        let server_output = server_log.then(|| fern::Output::from(server_tx));
        let (_, logger) = with_levels(fern::Dispatch::new(), aw_debug, false)
            .chain(file_output(app_tx.into(), server_output))
            .into_log();
        logger.log(
            &log::Record::builder()
                .target(target)
                .level(level)
                .args(format_args!("hello"))
                .build(),
        );
        (app_rx.try_recv().ok(), server_rx.try_recv().ok())
    }

    #[test]
    fn embedded_server_warnings_reach_the_server_log() {
        // These were filtered at Error, so failed imports left nothing in any log (#1610).
        for aw_debug in [false, true] {
            for (target, level) in [
                ("aw_server::endpoints::import", log::Level::Warn),
                ("aw_server", log::Level::Info),
                ("aw_datastore::worker", log::Level::Info),
            ] {
                assert_eq!(
                    route(true, target, level, aw_debug),
                    (None, Some("hello\n".into())),
                    "{target} {level} debug={aw_debug}"
                );
            }
            // Server crates are pinned at Info by with_levels, even under AW_DEBUG.
            assert_eq!(
                route(true, "aw_server", log::Level::Debug, aw_debug),
                (None, None)
            );
        }
        // Other crates stay quiet.
        assert_eq!(
            route(true, "tao::platform_impl", log::Level::Warn, false),
            (None, None)
        );
    }

    #[test]
    fn file_output_caps_app_debug_even_when_enabled() {
        // Unlike server Debug, this passes with_levels and exercises the downstream file cap.
        assert!(passes("aw_tauri_lib", log::Level::Debug, true));
        for server_log in [false, true] {
            assert_eq!(
                route(server_log, "aw_tauri_lib", log::Level::Debug, true),
                (None, None)
            );
        }
    }

    #[test]
    fn app_records_stay_in_the_app_log() {
        assert_eq!(
            route(true, "aw_tauri_lib::manager", log::Level::Warn, false),
            (Some("hello\n".into()), None)
        );
    }

    #[test]
    fn server_records_fall_back_to_the_app_log() {
        // Without a server log, the server's records go to aw-tauri.log rather than nowhere.
        assert_eq!(
            route(
                false,
                "aw_server::endpoints::import",
                log::Level::Warn,
                false
            ),
            (Some("hello\n".into()), None)
        );
    }

    #[test]
    fn rocket_filter_never_raises_the_default_level() {
        for (aw_debug, aw_trace) in [(false, false), (true, false), (false, true), (true, true)] {
            for target in [
                "rocket",
                "rocket::launch",
                "rocket::launch::_",
                "rocket::server::_",
            ] {
                for level in [
                    log::Level::Error,
                    log::Level::Warn,
                    log::Level::Info,
                    log::Level::Debug,
                    log::Level::Trace,
                ] {
                    let expected = level == log::Level::Error
                        || (level == log::Level::Warn && (aw_debug || aw_trace));
                    assert_eq!(
                        passes_message(target, level, aw_debug, aw_trace, "ordinary diagnostic"),
                        expected,
                        "{target} {level} debug={aw_debug} trace={aw_trace}"
                    );
                }
            }
        }
    }

    #[test]
    fn rocket_query_values_never_reach_the_log() {
        for (aw_debug, aw_trace) in [(false, false), (true, false), (false, true)] {
            for (target, level, message) in [
                ("rocket::server", log::Level::Info, "GET /?token=s3cret:"),
                (
                    "rocket::launch::_",
                    log::Level::Warn,
                    "Launch diagnostic: /?token=s3cret",
                ),
                (
                    "rocket::server::_",
                    log::Level::Error,
                    "No matching routes for GET /missing?token=s3cret.",
                ),
                (
                    "rocket::server::_",
                    log::Level::Warn,
                    "Dispatching salvaged request to catcher: GET /?token=s3cret.",
                ),
                (
                    "rocket::request::request",
                    log::Level::Warn,
                    "Hyper/Rocket URI validity discord: /?token=s3cret",
                ),
            ] {
                let captured = captured_message(target, level, aw_debug, aw_trace, message);
                if level == log::Level::Info
                    || (level == log::Level::Warn && !aw_debug && !aw_trace)
                {
                    assert!(captured.is_none());
                } else {
                    let captured = captured.expect("enabled warnings and errors remain visible");
                    assert!(!captured.contains("s3cret"), "token leaked: {captured}");
                    assert!(captured.contains("?[query omitted]"));
                }
            }
            assert!(passes_message(
                "rocket::server::_",
                log::Level::Error,
                aw_debug,
                aw_trace,
                "A handler panicked."
            ));
            assert_eq!(
                passes_message(
                    "rocket::server::_",
                    log::Level::Warn,
                    aw_debug,
                    aw_trace,
                    "Failed to write response."
                ),
                aw_debug || aw_trace
            );
        }
        // The extra formatter must preserve diagnostics from other crates verbatim.
        for (aw_debug, aw_trace) in [(false, false), (true, false), (false, true)] {
            let message = "Could not open config? Check permissions.";
            let captured = captured_message(
                "aw_tauri_lib",
                log::Level::Error,
                aw_debug,
                aw_trace,
                message,
            )
            .expect("application diagnostics remain visible");
            assert_eq!(captured.trim_end_matches('\n'), message);
        }
    }

    #[test]
    fn query_redaction_preserves_the_downstream_log_format() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let output = fern::Dispatch::new()
            .format(|out, message, record| {
                out.finish(format_args!(
                    "[{}][{}] {message}",
                    record.level(),
                    record.target()
                ))
            })
            .chain(tx);
        let (_, logger) = with_levels(fern::Dispatch::new(), true, false)
            .chain(output)
            .into_log();
        logger.log(
            &log::Record::builder()
                .target("rocket::server::_")
                .level(log::Level::Error)
                .args(format_args!("No matching routes for GET /?token=s3cret."))
                .build(),
        );
        assert_eq!(
            rx.try_recv().unwrap().trim(),
            "[ERROR][rocket::server::_] No matching routes for GET /?[query omitted]"
        );
    }

    #[test]
    fn debug_logging_keeps_rocket_request_lines_with_the_token_out() {
        // Rocket logs each request line, query included, at Info; the dashboard is first
        // loaded with `?token=<api key>`.
        assert!(!passes("rocket::server", log::Level::Info, false));
        assert!(!passes("rocket::server", log::Level::Info, true));
        assert!(passes("rocket::server", log::Level::Warn, true));
        assert!(passes("aw_tauri_lib", log::Level::Debug, true));
        assert!(passes("aw_server::endpoints", log::Level::Info, true));
    }

    #[test]
    fn rotated_log_name_requires_rotation_timestamp() {
        assert!(is_rotated_log_name(
            "aw-tauri.2026-01-02_03-04-05.log",
            "aw-tauri"
        ));
        assert!(!is_rotated_log_name("aw-tauri.log", "aw-tauri"));
        assert!(!is_rotated_log_name("aw-tauri.bugreport.log", "aw-tauri"));
        assert!(!is_rotated_log_name("aw-tauri.2026-01-02.log", "aw-tauri"));
        assert!(!is_rotated_log_name(
            "aw-tauri-x.2026-01-02_03-04-05.log",
            "aw-tauri"
        ));
    }

    #[test]
    fn cleanup_keeps_user_saved_logs() {
        let dir = std::env::temp_dir().join(format!("aw-tauri-cleanup-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let keep = dir.join("aw-tauri.bugreport.log");
        fs::write(&keep, "user saved").unwrap();
        let oldest =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        File::options()
            .write(true)
            .open(&keep)
            .unwrap()
            .set_modified(oldest)
            .unwrap();
        for i in 0..=MAX_ROTATED_LOGS {
            let path = dir.join(format!("aw-tauri.2026-01-{:02}_00-00-00.log", i + 1));
            fs::write(&path, "x").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(oldest + std::time::Duration::from_secs((i as u64 + 1) * 10))
                .unwrap();
        }

        cleanup_old_logs(&dir, "aw-tauri").unwrap();

        assert!(keep.exists());
        // The oldest rotated log is pruned; the newest MAX_ROTATED_LOGS remain.
        assert!(!dir.join("aw-tauri.2026-01-01_00-00-00.log").exists());
        let rotated = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_rotated_log_name(&e.file_name().to_string_lossy(), "aw-tauri"))
            .count();
        assert_eq!(rotated, MAX_ROTATED_LOGS);

        fs::remove_dir_all(&dir).unwrap();
    }
}
