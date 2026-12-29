//! Taking over "start at login" from the classic app (aw-qt).
//!
//! If both apps start at login, both sets of watchers write into the same
//! buckets and time is counted twice (ActivityWatch/aw-tauri#388). The app that
//! was switched on last owns the login entry, so once this app has registered
//! itself it removes the classic app's entry of the same user and profile on
//! Linux and Windows. macOS entries are left untouched: switching there is manual.
//!
//! An entry the user has switched off starts nothing and is left alone, and so
//! are the entries of other profiles. The names mirror `aw_qt/autostart.py`.

use tauri::AppHandle;

use crate::profile;

#[derive(Debug, PartialEq, Eq)]
struct ReleaseOutcome {
    released: bool,
    error: Option<String>,
}

impl From<Result<bool, String>> for ReleaseOutcome {
    fn from(result: Result<bool, String>) -> Self {
        match result {
            Ok(released) => Self {
                released,
                error: None,
            },
            Err(e) => Self {
                released: false,
                error: Some(e),
            },
        }
    }
}

/// Remove the classic app's login entry of the current profile, if it is
/// active, and tell the user. A failure is only logged: this app's own
/// registration has already succeeded.
pub fn take_over(app: &AppHandle) {
    let outcome = release(&profile::current_profile());
    match (outcome.released, outcome.error) {
        (true, None) => {
            log::info!("Removed the classic app's login entry; this app starts at login instead");
            notify(app, false);
        }
        (true, Some(e)) => {
            log::warn!("Partially removed the classic app's login entry; remaining error: {e}");
            notify(app, true);
        }
        (false, None) => {}
        (false, Some(e)) => log::warn!("Failed to remove the classic app's login entry: {e}"),
    }
}

const TAKEOVER_MESSAGE: &str =
    "This app starts at login instead. With both, your time would be counted twice. \
     To go back, turn off \"Start at login\" in this app, then turn on \"Start at login\" in the classic app.";

fn notify(app: &AppHandle, partial: bool) {
    use tauri_plugin_notification::NotificationExt;

    let (title, body) = if partial {
        (
            "Both ActivityWatch apps may still start at login",
            "Some classic app login entries could not be removed. Disable the classic \
             app's remaining entries in your system's startup settings to prevent both apps from starting.",
        )
    } else {
        (
            "The classic ActivityWatch no longer starts at login",
            TAKEOVER_MESSAGE,
        )
    };
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::warn!("Failed to show the login entry notification: {e}");
    }
}

/// Suffix of the classic app's entry names (`profile_suffix` in aw-qt).
#[cfg(target_os = "linux")]
fn suffix(profile: &str) -> String {
    if profile::is_default(profile) {
        String::new()
    } else {
        format!("-{profile}")
    }
}

/// Returns whether an active entry was removed.
#[cfg(target_os = "linux")]
fn release(profile: &str) -> ReleaseOutcome {
    let env_path = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let Some(config_home) = env_path("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
    else {
        return Err("home directory unavailable".to_string()).into();
    };
    let system = env_path("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    let system: Vec<_> = std::env::split_paths(&system)
        .filter(|path| path.is_absolute())
        .collect();
    release_linux(&config_home, &system, profile).into()
}

/// The user's file wins over the system-wide one. That one can't be deleted, so
/// it is masked with a user file, as aw-qt does when it is switched off.
#[cfg(target_os = "linux")]
fn release_linux(
    config_home: &std::path::Path,
    system_dirs: &[std::path::PathBuf],
    profile: &str,
) -> Result<bool, String> {
    let name = format!("autostart/aw-qt{}.desktop", suffix(profile));
    let user = config_home.join(&name);
    let system = system_dirs
        .iter()
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file());

    let Some(active) = user.is_file().then_some(&user).or(system.as_ref()) else {
        return Ok(false);
    };
    let contents = std::fs::read(active).map_err(|e| format!("{}: {e}", active.display()))?;
    if crate::autostart::is_entry_hidden(&String::from_utf8_lossy(&contents)) {
        return Ok(false);
    }

    let result = (|| {
        if system.is_none() {
            return std::fs::remove_file(&user);
        }
        std::fs::create_dir_all(config_home.join("autostart"))?;
        // Prepare the mask before replacing the entry, so a failed write leaves
        // it untouched. Rename replaces a symlink, without changing its target.
        use std::io::Write;
        let mut mask = tempfile::NamedTempFile::new_in(config_home.join("autostart"))?;
        mask.write_all(b"[Desktop Entry]\nHidden=true\n")?;
        mask.as_file().sync_all()?;
        mask.persist(&user).map_err(|e| e.error)?;
        Ok(())
    })();
    result.map_err(|e| format!("{}: {e}", user.display()))?;
    Ok(true)
}

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const EXPLORER_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer";

#[cfg(windows)]
fn release(profile: &str) -> ReleaseOutcome {
    let (run_value, shortcut) = if profile::is_default(profile) {
        // The installer's shortcut belongs to the default profile.
        (
            "ActivityWatch".to_string(),
            startup_folder().map(|dir| Some(dir.join("ActivityWatch.lnk"))),
        )
    } else {
        (format!("ActivityWatch ({profile})"), Ok(None))
    };
    release_windows(
        &run_value,
        shortcut
            .as_ref()
            .map(|path| path.as_deref())
            .map_err(String::as_str),
    )
}

#[cfg(windows)]
fn startup_folder() -> Result<std::path::PathBuf, String> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(format!(r"{EXPLORER_KEY}\Shell Folders"))
        .and_then(|key| key.get_value::<String, _>("Startup"))
        .map(Into::into)
        .map_err(|e| format!("Windows Startup folder lookup: {e}"))
}

/// Whether Task Manager has switched the entry off (an odd first byte).
#[cfg(windows)]
fn switched_off(kind: &str, name: &str) -> bool {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};

    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(format!(r"{EXPLORER_KEY}\StartupApproved\{kind}"))
        .and_then(|key| key.get_raw_value(name))
        .is_ok_and(|value| value.bytes.first().is_some_and(|byte| byte % 2 == 1))
}

#[cfg(windows)]
fn release_windows(
    run_value: &str,
    shortcut: Result<Option<&std::path::Path>, &str>,
) -> ReleaseOutcome {
    use std::io::ErrorKind::NotFound;
    use winreg::{
        enums::{HKEY_CURRENT_USER, KEY_SET_VALUE},
        RegKey,
    };

    let mut released = false;
    let mut errors = Vec::new();
    let shortcut = match shortcut {
        Ok(path) => path,
        Err(e) => {
            errors.push(e.to_string());
            None
        }
    };
    if !switched_off("Run", run_value) {
        let deleted = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.delete_value(run_value));
        match deleted {
            Ok(()) => released = true,
            Err(e) if e.kind() == NotFound => {}
            Err(e) => errors.push(format!("Run value {run_value}: {e}")),
        }
    }
    if let Some(shortcut) = shortcut {
        let name = shortcut.file_name().unwrap_or_default().to_string_lossy();
        if !switched_off("StartupFolder", &name) {
            match std::fs::remove_file(shortcut) {
                Ok(()) => released = true,
                Err(e) if e.kind() == NotFound => {}
                Err(e) => errors.push(format!("{}: {e}", shortcut.display())),
            }
        }
    }
    ReleaseOutcome {
        released,
        error: (!errors.is_empty()).then(|| errors.join("; ")),
    }
}

// macOS approval state and launchd overrides need native validation before we
// can safely remove another app's login entry. Leave it alone on that platform.
#[cfg(not(any(target_os = "linux", windows)))]
fn release(_profile: &str) -> ReleaseOutcome {
    ReleaseOutcome {
        released: false,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn notification_explains_switching_back_to_shipped_classic_app() {
        // Shipped aw-qt does not remove this app's entry when enabled. The
        // notification must describe both switches, not just enabling aw-qt.
        assert!(TAKEOVER_MESSAGE.contains("turn off \"Start at login\" in this app"));
        assert!(TAKEOVER_MESSAGE.contains("turn on \"Start at login\" in the classic app"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ignores_relative_xdg_paths() {
        // Run the real environment-reading entry point in a child, so HOME and
        // the working directory cannot affect other tests or the user's files.
        if std::env::var_os("AW_TAURI_TEST_RELATIVE_XDG").is_some() {
            assert_eq!(
                release("default"),
                ReleaseOutcome {
                    released: false,
                    error: None,
                }
            );
            assert!(Path::new("relative-home/autostart/aw-qt.desktop").is_file());
            assert!(Path::new("relative-system/autostart/aw-qt.desktop").is_file());
            assert!(Path::new("autostart/aw-qt.desktop").is_file());
            return;
        }
        let root = TempDir::new("relative-xdg");
        std::fs::create_dir_all(root.0.join("home")).unwrap();
        for dir in ["relative-home", "relative-system", ""] {
            let autostart = root.0.join(dir).join("autostart");
            std::fs::create_dir_all(&autostart).unwrap();
            std::fs::write(
                autostart.join("aw-qt.desktop"),
                "[Desktop Entry]\nExec=aw-qt\n",
            )
            .unwrap();
        }
        // First exercise a relative user directory; then exercise an absolute
        // user directory with relative/empty system search-path elements.
        for config_home in [PathBuf::from("relative-home"), root.0.join("home/.config")] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "classic_autostart::tests::ignores_relative_xdg_paths",
                ])
                .current_dir(&root.0)
                .env("HOME", root.0.join("home"))
                .env("XDG_CONFIG_HOME", config_home)
                .env("XDG_CONFIG_DIRS", ":relative-system")
                .env("AW_TAURI_TEST_RELATIVE_XDG", "1")
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "aw-tauri-classic-autostart-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        std::fs::write(path, contents).expect("write");
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;

        const ACTIVE: &str = "[Desktop Entry]\nExec=/opt/activitywatch/aw-qt\nHidden=false\n";
        const HIDDEN: &str = "[Desktop Entry]\nHidden=true\n";

        #[test]
        fn failed_mask_write_preserves_the_original_entry() {
            if let Some(root) = std::env::var_os("AW_TAURI_TEST_MASK_WRITE_FAILURE") {
                let root = PathBuf::from(root);
                // Restrict only this child: force a real write failure after
                // successful file creation, as on a full filesystem.
                let mut original = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                unsafe {
                    assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut original), 0);
                    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                    let limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: original.rlim_max,
                    };
                    assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
                }
                let result = release_linux(&root.join("home"), &[root.join("xdg")], "default");
                // Restore before the test harness writes to a redirected log.
                unsafe {
                    assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &original), 0);
                }
                assert!(result.is_err());
                assert_eq!(
                    std::fs::read_to_string(root.join("home/autostart/aw-qt.desktop")).unwrap(),
                    ACTIVE
                );
                assert_eq!(
                    std::fs::read_dir(root.join("home/autostart"))
                        .unwrap()
                        .count(),
                    1
                );
                return;
            }
            let tmp = TempDir::new("mask-write-failure");
            write(&tmp.0.join("home/autostart/aw-qt.desktop"), ACTIVE);
            write(&tmp.0.join("xdg/autostart/aw-qt.desktop"), ACTIVE);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "classic_autostart::tests::linux::failed_mask_write_preserves_the_original_entry"])
                .env("AW_TAURI_TEST_MASK_WRITE_FAILURE", &tmp.0)
                .status()
                .unwrap();
            assert!(status.success());
        }

        #[test]
        fn removes_the_users_entry_and_only_of_this_profile() {
            let tmp = TempDir::new("user");
            let entry = tmp.0.join("autostart/aw-qt.desktop");
            let research = tmp.0.join("autostart/aw-qt-research.desktop");
            write(&entry, ACTIVE);
            write(&research, ACTIVE);

            assert_eq!(release_linux(&tmp.0, &[], "default"), Ok(true));
            assert!(!entry.exists());
            assert!(research.exists());
            assert_eq!(release_linux(&tmp.0, &[], "default"), Ok(false));

            write(&entry, ACTIVE);
            assert_eq!(release_linux(&tmp.0, &[], "research"), Ok(true));
            assert!(!research.exists());
            assert!(entry.exists());
        }

        #[test]
        fn leaves_an_entry_that_is_switched_off() {
            let tmp = TempDir::new("hidden");
            let (home, system) = (tmp.0.join("home"), tmp.0.join("xdg"));
            let entry = home.join("autostart/aw-qt.desktop");
            write(&entry, HIDDEN);
            assert_eq!(release_linux(&home, &[], "default"), Ok(false));
            // The user's file also switches off the package's entry.
            write(&system.join("autostart/aw-qt.desktop"), ACTIVE);
            assert_eq!(release_linux(&home, &[system], "default"), Ok(false));
            assert_eq!(std::fs::read_to_string(&entry).unwrap(), HIDDEN);
        }

        #[test]
        fn masks_the_packages_entry() {
            let tmp = TempDir::new("system");
            let (home, system) = (tmp.0.join("home"), tmp.0.join("xdg"));
            let entry = home.join("autostart/aw-qt.desktop");
            let packaged = system.join("autostart/aw-qt.desktop");
            write(&packaged, ACTIVE);
            let dirs = [tmp.0.join("absent"), system];

            assert_eq!(release_linux(&home, &dirs, "default"), Ok(true));
            assert_eq!(std::fs::read_to_string(&entry).unwrap(), HIDDEN);
            assert!(packaged.exists());
            assert_eq!(release_linux(&home, &dirs, "default"), Ok(false));

            // An active user file next to it must be masked too, not deleted.
            write(&entry, ACTIVE);
            assert_eq!(release_linux(&home, &dirs, "default"), Ok(true));
            assert_eq!(std::fs::read_to_string(&entry).unwrap(), HIDDEN);

            let target = tmp.0.join("shared.desktop");
            write(&target, ACTIVE);
            std::fs::remove_file(&entry).unwrap();
            std::os::unix::fs::symlink(&target, &entry).unwrap();
            assert_eq!(release_linux(&home, &dirs, "default"), Ok(true));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), ACTIVE);
            assert!(!std::fs::symlink_metadata(&entry)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(std::fs::read_to_string(&entry).unwrap(), HIDDEN);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_takeover_leaves_classic_entries_untouched() {
        // Exercise the real environment-reading entry point in a child with
        // an isolated home, never the developer's LaunchAgents directory.
        if std::env::var_os("AW_TAURI_TEST_MACOS_NO_TAKEOVER").is_some() {
            let home = dirs::home_dir().expect("isolated home");
            for profile in ["default", "research"] {
                assert_eq!(
                    release(profile),
                    ReleaseOutcome {
                        released: false,
                        error: None,
                    }
                );
            }
            for name in ["aw-qt", "aw-qt-research"] {
                let entry = home.join(format!(
                    "Library/LaunchAgents/net.activitywatch.{name}.plist"
                ));
                assert_eq!(std::fs::read_to_string(entry).unwrap(), "unchanged");
            }
            return;
        }
        let tmp = TempDir::new("macos-no-takeover");
        for name in ["aw-qt", "aw-qt-research"] {
            write(
                &tmp.0.join(format!(
                    "Library/LaunchAgents/net.activitywatch.{name}.plist"
                )),
                "unchanged",
            );
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "classic_autostart::tests::macos_takeover_leaves_classic_entries_untouched",
            ])
            .env("HOME", &tmp.0)
            .env("AW_TAURI_TEST_MACOS_NO_TAKEOVER", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Deletes the test's registry values, also when an assertion fails.
    #[cfg(windows)]
    struct RegistryCleanup(Vec<(String, String)>);
    #[cfg(windows)]
    impl Drop for RegistryCleanup {
        fn drop(&mut self) {
            use winreg::enums::{HKEY_CURRENT_USER, KEY_SET_VALUE};
            for (path, value) in &self.0 {
                let _ = winreg::RegKey::predef(HKEY_CURRENT_USER)
                    .open_subkey_with_flags(path, KEY_SET_VALUE)
                    .and_then(|key| key.delete_value(value));
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn removes_run_value_and_shortcut_unless_switched_off() {
        use winreg::{
            enums::{RegType::REG_BINARY, HKEY_CURRENT_USER},
            RegKey, RegValue,
        };

        let tmp = TempDir::new("windows");
        let name = format!("aw-tauri-test-classic-{}", std::process::id());
        let shortcut = tmp.0.join(format!("{name}.lnk"));
        let lnk_name = format!("{name}.lnk");
        let approved = |kind: &str| format!(r"{EXPLORER_KEY}\StartupApproved\{kind}");
        let _cleanup = RegistryCleanup(vec![
            (RUN_KEY.into(), name.clone()),
            (approved("Run"), name.clone()),
            (approved("StartupFolder"), lnk_name.clone()),
        ]);
        let create = |path: &str| {
            RegKey::predef(HKEY_CURRENT_USER)
                .create_subkey(path)
                .expect("create key")
                .0
        };
        // Task Manager's switch: 3 is off, 2 is on.
        let switch = |first_byte: u8| {
            for (kind, value) in [("Run", &name), ("StartupFolder", &lnk_name)] {
                let mut bytes = vec![0; 12];
                bytes[0] = first_byte;
                let vtype = REG_BINARY;
                create(&approved(kind))
                    .set_raw_value(value, &RegValue { bytes, vtype })
                    .expect("set switch");
            }
        };
        let run = create(RUN_KEY);
        run.set_value(&name, &"aw-qt.exe").expect("set Run value");
        write(&shortcut, "lnk");

        switch(3);
        assert_eq!(
            release_windows(&name, Ok(Some(&shortcut))),
            ReleaseOutcome {
                released: false,
                error: None,
            }
        );
        assert!(run.get_value::<String, _>(&name).is_ok());
        assert!(shortcut.exists());

        switch(2);
        assert_eq!(
            release_windows(&name, Ok(Some(&shortcut))),
            ReleaseOutcome {
                released: true,
                error: None,
            }
        );
        assert!(run.get_value::<String, _>(&name).is_err());
        assert!(!shortcut.exists());
        assert_eq!(
            release_windows(&name, Ok(Some(&shortcut))),
            ReleaseOutcome {
                released: false,
                error: None,
            }
        );

        // Partial success: deleting the Run value still reports released=true
        // when removing the shortcut fails with a non-NotFound error.
        run.set_value(&name, &"aw-qt.exe").expect("set Run value");
        let dir_shortcut = tmp.0.join(format!("{name}-dir.lnk"));
        std::fs::create_dir(&dir_shortcut).expect("create dir");
        let partial = release_windows(&name, Ok(Some(&dir_shortcut)));
        assert!(partial.released);
        assert!(partial.error.is_some());
        assert!(run.get_value::<String, _>(&name).is_err());

        // An unreadable Startup folder is a failed cleanup, not proof that
        // there was no shortcut. The Run value can still be removed.
        run.set_value(&name, &"aw-qt.exe").expect("set Run value");
        let partial = release_windows(&name, Err("Startup folder lookup denied"));
        assert!(partial.released);
        assert_eq!(
            partial.error.as_deref(),
            Some("Startup folder lookup denied")
        );
        assert!(run.get_value::<String, _>(&name).is_err());
    }
}
