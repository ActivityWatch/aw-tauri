//! Starts programs that don't belong to our AppImage with the user's own environment.
//!
//! The AppImage's `AppRun` points `LD_LIBRARY_PATH`, `PYTHONHOME`, `GTK_PATH` and
//! some twenty other variables into the image, and every program we start inherits
//! them. With that `PYTHONHOME` no Python program starts at all, so a watcher the
//! user installed could never run, and a browser opened by us loaded our libraries.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::autostart_entry::runs_from_appimage;

/// Set by the AppImage's start scripts, to values that name no path inside it.
const APPIMAGE_ONLY: [&str; 5] = [
    "APPIMAGE",
    "ARGV0",
    "OWD",
    "GTK_THEME",
    "PYTHONDONTWRITEBYTECODE",
];

/// The directory our AppImage is mounted or unpacked at, if we run from one.
struct AppDir {
    path: PathBuf,
    /// `AppRun` resolves links for some variables and not for others.
    resolved: PathBuf,
}

impl AppDir {
    fn own() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let path = std::env::var_os("APPDIR").map(PathBuf::from)?;
        runs_from_appimage(&exe).then(|| Self::new(path))
    }

    fn new(path: PathBuf) -> Self {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.clone());
        Self { path, resolved }
    }

    fn contains(&self, path: &Path) -> bool {
        self.holds(path) || in_a_copy(path)
    }

    fn holds(&self, path: &Path) -> bool {
        path.starts_with(&self.path) || path.starts_with(&self.resolved)
    }
}

/// Whether `path` is in an unpacked copy of our AppImage. After an update the new
/// version starts with variables that still name the old version's copy.
fn in_a_copy(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    return crate::appimage_copy::copies_dir().is_some_and(|dir| AppDir::new(dir).holds(path));
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

/// `value` without the entries inside `appdir`: `None` if it has no such entry,
/// `Some(None)` if nothing else is left.
fn without_appdir(value: &OsStr, appdir: &AppDir) -> Option<Option<OsString>> {
    let entries: Vec<_> = std::env::split_paths(value).collect();
    if !entries.iter().any(|entry| appdir.contains(entry)) {
        return None;
    }
    let kept: Vec<_> = entries
        .into_iter()
        .filter(|entry| !entry.as_os_str().is_empty() && !appdir.contains(entry))
        .collect();
    if kept.is_empty() {
        return Some(None);
    }
    Some(std::env::join_paths(kept).ok())
}

fn clean(
    command: &mut Command,
    appdir: &AppDir,
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) {
    for (key, value) in vars {
        if APPIMAGE_ONLY.iter().any(|name| key == *name) {
            command.env_remove(key);
            continue;
        }
        match without_appdir(&value, appdir) {
            // AppRun puts /usr/share in front of the user's value. Alone it means that
            // there was none, and the default has /usr/local/share too.
            Some(Some(rest)) if key == "XDG_DATA_DIRS" && rest == "/usr/share" => {
                command.env_remove(key)
            }
            Some(Some(rest)) => command.env(key, rest),
            Some(None) => command.env_remove(key),
            None => continue,
        };
    }
}

/// Prepares `command` to run outside the AppImage. `AppRun` changed into the
/// image, which is gone once we exit, so start where the user started us.
fn leave_appimage(command: &mut Command, appdir: &AppDir) {
    clean(command, appdir, std::env::vars_os());
    let started_in = std::env::var_os("OWD").map(PathBuf::from);
    if let Some(dir) = started_in
        .filter(|dir| dir.is_dir())
        .or_else(::dirs::home_dir)
    {
        command.current_dir(dir);
    }
}

/// Prepares `command` to run outside the AppImage mounted at `mount`.
#[cfg(target_os = "linux")]
pub fn leave_mount(command: &mut Command, mount: &Path) {
    leave_appimage(command, &AppDir::new(mount.to_path_buf()));
}

/// A command for the module at `program`, with the user's environment if it is not
/// part of our AppImage. The modules we bundle keep ours: they may need its libraries.
pub fn command(program: &Path) -> Command {
    match AppDir::own() {
        Some(appdir) => command_from_appimage(program, &appdir),
        None => Command::new(program),
    }
}

fn command_from_appimage(program: &Path, appdir: &AppDir) -> Command {
    // A relative path was found from our directory, and the child starts in another.
    let program = std::path::absolute(program).unwrap_or_else(|_| program.to_path_buf());
    let mut command = Command::new(&program);
    // Resolved, because `<image>/../aw-custom` is not in the image.
    let resolved = program.canonicalize().unwrap_or(program);
    if !appdir.contains(&resolved) {
        leave_appimage(&mut command, appdir);
    }
    command
}

/// Opens a URL or path with the user's default program, like `open::that_detached`.
pub fn open_detached(target: impl AsRef<OsStr>) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(appdir) = AppDir::own() {
        return open_from_appimage(target.as_ref(), &appdir);
    }
    open::that_detached(target)
}

#[cfg(target_os = "linux")]
fn open_from_appimage(target: &OsStr, appdir: &AppDir) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut result = Err(io::ErrorKind::NotFound.into());
    for mut command in open::commands(target) {
        leave_appimage(&mut command, appdir);
        // A session of its own, as `open` does it: closing our terminal must not
        // close the browser. SAFETY: setsid() is async-signal-safe.
        unsafe {
            command.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(Into::into));
        }
        let spawned = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                // The opener can live as long as the browser. Collect its exit status.
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
            Err(e) => result = Err(e),
        }
    }
    result
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const APPDIR: &str = "/tmp/.mount_actiAB";

    /// What a program started with `vars` in our environment gets to see of them.
    fn cleaned(vars: &[(&str, &str)]) -> HashMap<String, String> {
        let mut command = Command::new("true");
        let vars_os = vars.iter().map(|(k, v)| (k.into(), v.into()));
        clean(&mut command, &AppDir::new(APPDIR.into()), vars_os);
        let mut env: HashMap<_, _> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        for (key, value) in command.get_envs() {
            let key = key.to_str().unwrap().to_string();
            match value {
                Some(value) => env.insert(key, value.to_str().unwrap().to_string()),
                None => env.remove(&key),
            };
        }
        env
    }

    #[test]
    fn variables_that_only_point_into_the_appimage_are_removed() {
        let env = cleaned(&[
            ("PYTHONHOME", "/tmp/.mount_actiAB/usr/"),
            ("GTK_PATH", "/tmp/.mount_actiAB//usr/lib/gtk-3.0"),
            // AppRun appends the user's value, which is usually empty.
            ("PYTHONPATH", "/tmp/.mount_actiAB/usr/share/pyshared/:"),
            ("APPDIR", APPDIR),
            ("APPIMAGE", "/home/me/ActivityWatch.AppImage"),
            ("GTK_THEME", "Adwaita:light"),
        ]);
        assert_eq!(env, HashMap::new());
    }

    #[test]
    fn the_users_own_entries_stay_in_order() {
        let env = cleaned(&[
            (
                "PATH",
                "/tmp/.mount_actiAB/usr/bin/:/home/me/bin:/usr/bin:/bin",
            ),
            (
                "LD_LIBRARY_PATH",
                "/tmp/.mount_actiAB/usr/lib/:/opt/cuda/lib",
            ),
        ]);
        assert_eq!(env["PATH"], "/home/me/bin:/usr/bin:/bin");
        assert_eq!(env["LD_LIBRARY_PATH"], "/opt/cuda/lib");
    }

    #[test]
    fn entries_of_an_older_versions_copy_are_removed() {
        let copies = crate::appimage_copy::copies_dir().unwrap();
        // The cache directory can be behind a link.
        let resolved = copies.canonicalize().unwrap_or_else(|_| copies.clone());
        let [old, old_resolved] =
            [copies, resolved].map(|dir| dir.join("1-2/squashfs-root/usr/lib"));
        let value = format!(
            "/tmp/.mount_actiAB/usr/lib:{}:{}:/opt/lib",
            old.display(),
            old_resolved.display()
        );
        let env = cleaned(&[("LD_LIBRARY_PATH", &value)]);
        assert_eq!(env["LD_LIBRARY_PATH"], "/opt/lib");
    }

    #[test]
    fn xdg_data_dirs_falls_back_to_the_default_if_the_user_had_none() {
        let ours = "/tmp/.mount_actiAB/usr/share/:/tmp/.mount_actiAB/usr/share:/usr/share:";
        assert_eq!(cleaned(&[("XDG_DATA_DIRS", ours)]), HashMap::new());
        let with_theirs = format!("{ours}/home/me/share:/usr/share");
        let env = cleaned(&[("XDG_DATA_DIRS", &with_theirs)]);
        assert_eq!(env["XDG_DATA_DIRS"], "/usr/share:/home/me/share:/usr/share");
    }

    #[test]
    fn an_appdir_behind_a_link_is_recognized_by_both_paths() {
        let root = std::env::temp_dir().join(format!("aw-host-env-{}", std::process::id()));
        let (real, link) = (root.join("real"), root.join("link"));
        std::fs::create_dir_all(&real).unwrap();
        // The temporary directory can be a link itself.
        let real = real.canonicalize().unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let appdir = AppDir::new(link.clone());
        let known = [&real, &link].map(|dir| appdir.contains(&dir.join("usr/lib")));
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(known, [true, true]);
    }

    #[test]
    fn a_watcher_found_through_a_relative_path_starts() {
        // Below the current directory, so that the path leads nowhere from the home directory.
        let root = PathBuf::from(format!("host-env-test-{}", std::process::id()));
        let image = root.join("image");
        std::fs::create_dir_all(&image).unwrap();
        // A link, not a script: running a file just written can fail with ETXTBSY.
        std::os::unix::fs::symlink("/bin/sh", root.join("aw-custom")).unwrap();
        let program = image.join("../aw-custom");
        let appdir = AppDir::new(std::path::absolute(&image).unwrap());

        let mut command = command_from_appimage(&program, &appdir);
        let left_the_image = command.get_current_dir().is_some();
        let status = command.args(["-c", "exit 0"]).status();
        std::fs::remove_dir_all(&root).unwrap();

        assert!(left_the_image);
        assert!(status.unwrap().success());
    }

    #[test]
    fn variables_without_an_appimage_path_are_left_alone() {
        let vars = [
            ("AW_PROFILE", "testing"),
            ("NO_PROXY", "localhost,::1"),
            ("LS_COLORS", "di=01;34::ln=01;36:"),
            // Another AppImage, whose name only starts like ours.
            ("OTHER", "/tmp/.mount_actiABC/usr/lib"),
        ];
        assert_eq!(cleaned(&vars).len(), vars.len());
        for (key, value) in vars {
            assert_eq!(cleaned(&vars)[key], value);
        }
    }
}
