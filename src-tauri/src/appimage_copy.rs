//! Runs the AppImage from a copy on disk instead of its FUSE mount.
//!
//! An AppImage's files are served by a normal process, its runtime. To suspend, the
//! kernel freezes all processes. If it freezes the runtime first, one of ours that
//! needs a page from the mount waits for an answer that can't come, in a state that
//! can't be frozen. After 20 seconds the kernel gives up and the computer stays
//! awake (ActivityWatch/aw-tauri#446, ActivityWatch/activitywatch#1207).
//!
//! So a start from the mount unpacks the image once into the cache directory and
//! continues from there. The runtime stays, but nothing reads from it any more.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use crate::host_env;

/// What `--appimage-extract` calls the directory it creates.
const ROOT: &str = "squashfs-root";
/// Written last. Holds the size of the copy, to notice one that lost files since.
const COMPLETE: &str = "complete";
/// Marks a copy that is still being written; the process id follows.
const UNFINISHED: &str = "unfinished-";

/// The directory that holds the copies, one per image.
pub fn copies_dir() -> Option<PathBuf> {
    Some(::dirs::cache_dir()?.join("activitywatch/aw-tauri/appimage"))
}

/// Continues from a copy on disk if we run from an AppImage's mount. Returns if we
/// don't, or if there can be no copy (disk full, a cache directory that forbids
/// programs): the mount works too, apart from suspend.
pub fn continue_from_copy() {
    let Some((image, mount)) = mounted_image() else {
        return;
    };
    let result = copies_dir()
        .ok_or_else(|| io::Error::other("no cache directory"))
        .and_then(|copies| copy_of(&image, &copies))
        .and_then(|root| Err(enter(&root, &image, &mount)));
    if let Err::<(), _>(e) = result {
        eprintln!("aw-tauri keeps running from the AppImage's mount, which can prevent the computer from suspending: {e}");
    }
}

/// The image file and its mount, if this process runs from one.
fn mounted_image() -> Option<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let mount = exe.ancestors().find(|dir| {
        dir.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".mount_"))
    })?;
    let image = std::env::var_os("APPIMAGE").filter(|image| !image.is_empty())?;
    Some((image.into(), mount.to_path_buf()))
}

/// Replaces this process by the copy's `AppRun`. Returns only if that fails.
fn enter(root: &Path, image: &Path, mount: &Path) -> io::Error {
    let mut command = Command::new(root.join("AppRun"));
    // The first AppRun pointed the environment into the mount.
    host_env::leave_mount(&mut command, mount);
    for name in ["ARGV0", "OWD"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .args(std::env::args_os().skip(1))
        .env("APPIMAGE", image)
        .env("APPDIR", root)
        .exec()
}

/// The unpacked copy of `image` in `copies`, which is created if it isn't there.
fn copy_of(image: &Path, copies: &Path) -> io::Result<PathBuf> {
    let name = copy_name(image)?;
    let copy = copies.join(&name);
    let root = copy.join(ROOT);
    if !is_complete(&copy) {
        if copy.exists() {
            if in_use(&copy) {
                return Err(io::Error::other("the copy on disk is damaged and in use"));
            }
            fs::remove_dir_all(&copy)?;
        }
        remove_unused(copies, &name);
        unpack(image, copies, &copy)?;
    }
    Ok(root)
}

/// A different name for every version of the file, also when it is replaced in place.
fn copy_name(image: &Path) -> io::Result<OsString> {
    let meta = fs::metadata(image)?;
    let modified = meta.modified()?.duration_since(UNIX_EPOCH);
    let modified = modified.map_or(0, |time| time.as_nanos());
    Ok(format!("{:x}-{modified:x}", meta.len()).into())
}

fn unpack(image: &Path, copies: &Path, copy: &Path) -> io::Result<()> {
    let unfinished = copies.join(format!("{UNFINISHED}{}", std::process::id()));
    fs::create_dir_all(&unfinished)?;
    let result = unpack_into(image, &unfinished).and_then(|()| {
        // Another start may have been faster. Its copy is as good as ours.
        fs::rename(&unfinished, copy).or_else(|e| is_complete(copy).then_some(()).ok_or(e))
    });
    if unfinished.exists() {
        let _ = fs::remove_dir_all(&unfinished);
    }
    result
}

fn unpack_into(image: &Path, dir: &Path) -> io::Result<()> {
    let status = Command::new(image)
        .arg("--appimage-extract")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!("unpacking failed ({status})")));
    }
    if !dir.join(ROOT).join("AppRun").exists() {
        return Err(io::Error::other("the unpacked image has no AppRun"));
    }
    fs::write(dir.join(COMPLETE), size_of(&dir.join(ROOT))?)
}

fn is_complete(copy: &Path) -> bool {
    let recorded = fs::read_to_string(copy.join(COMPLETE));
    let actual = size_of(&copy.join(ROOT));
    matches!((recorded, actual), (Ok(recorded), Ok(actual)) if recorded == actual)
}

/// Number of entries and bytes below `dir`. A copy that a cleaner went through, or
/// that was not written out before a power cut, differs.
fn size_of(dir: &Path) -> io::Result<String> {
    let (mut entries, mut bytes) = (0u64, 0u64);
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?; // does not follow links
            entries += 1;
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                bytes += meta.len();
            }
        }
    }
    Ok(format!("{entries} {bytes}"))
}

/// Removes the copies of other versions, except those a process still runs from.
fn remove_unused(copies: &Path, keep: &OsStr) {
    for entry in fs::read_dir(copies).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let writer = name
            .to_str()
            .and_then(|name| name.strip_prefix(UNFINISHED))
            .map(|pid| Path::new("/proc").join(pid));
        let needed = match writer {
            Some(process) => process.exists(),
            None => name == keep || in_use(&entry.path()),
        };
        if !needed {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether a process runs a program from `copy`.
fn in_use(copy: &Path) -> bool {
    let copy = copy.canonicalize().unwrap_or_else(|_| copy.to_path_buf());
    fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|process| {
            fs::read_link(process.path().join("exe")).is_ok_and(|exe| exe.starts_with(&copy))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Stands in for an AppImage: unpacks a program and a data file.
    const IMAGE: &str = "#!/bin/sh
[ \"$1\" = --appimage-extract ] || exit 9
echo run >> \"$0.runs\"
mkdir squashfs-root && cp /bin/sleep squashfs-root/AppRun && echo data > squashfs-root/data
";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("aw-copy-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn image(&self, script: &str) -> PathBuf {
            let image = self.0.join("aw.AppImage");
            fs::write(&image, script).unwrap();
            fs::set_permissions(&image, fs::Permissions::from_mode(0o755)).unwrap();
            image
        }

        fn copies(&self) -> PathBuf {
            self.0.join("copies")
        }

        fn unpacked(&self) -> usize {
            let runs = fs::read_to_string(self.0.join("aw.AppImage.runs"));
            runs.map_or(0, |runs| runs.lines().count())
        }

        fn names(&self) -> Vec<String> {
            let entries = fs::read_dir(self.copies()).into_iter().flatten().flatten();
            entries
                .map(|entry| entry.file_name().into_string().unwrap())
                .collect()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn an_image_is_unpacked_once() {
        let scratch = Scratch::new("once");
        let image = scratch.image(IMAGE);
        let root = copy_of(&image, &scratch.copies()).unwrap();
        assert_eq!(fs::read_to_string(root.join("data")).unwrap(), "data\n");
        assert_eq!(copy_of(&image, &scratch.copies()).unwrap(), root);
        assert_eq!(scratch.unpacked(), 1);
        assert_eq!(scratch.names().len(), 1);
    }

    #[test]
    fn a_copy_that_lost_a_file_is_replaced() {
        let scratch = Scratch::new("damaged");
        let image = scratch.image(IMAGE);
        let root = copy_of(&image, &scratch.copies()).unwrap();
        fs::remove_file(root.join("data")).unwrap();
        copy_of(&image, &scratch.copies()).unwrap();
        assert!(root.join("data").exists());
        // Emptied, as after a power cut.
        fs::write(root.join("data"), "").unwrap();
        copy_of(&image, &scratch.copies()).unwrap();
        assert_eq!(fs::read_to_string(root.join("data")).unwrap(), "data\n");
    }

    #[test]
    fn an_update_removes_the_old_copy_once_nothing_runs_from_it() {
        let scratch = Scratch::new("update");
        let old = copy_of(&scratch.image(IMAGE), &scratch.copies()).unwrap();
        let mut running = Command::new(old.join("AppRun")).arg("60").spawn().unwrap();

        let second = scratch.image(&format!("{IMAGE}# 2\n"));
        let second = copy_of(&second, &scratch.copies()).unwrap();
        let kept = old.exists();
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(kept, "removed the copy of a running program");
        assert_ne!(old, second);

        copy_of(
            &scratch.image(&format!("{IMAGE}# third\n")),
            &scratch.copies(),
        )
        .unwrap();
        assert!(!old.exists() && !second.exists());
    }

    #[test]
    fn a_failed_unpack_leaves_nothing_behind() {
        let scratch = Scratch::new("failed");
        for script in [
            "#!/bin/sh\nmkdir squashfs-root; exit 1\n",
            "#!/bin/sh\nmkdir squashfs-root\n",
        ] {
            assert!(copy_of(&scratch.image(script), &scratch.copies()).is_err());
            assert_eq!(scratch.names(), Vec::<String>::new());
        }
    }

    #[test]
    fn only_the_leftovers_of_a_dead_process_are_removed() {
        let scratch = Scratch::new("leftovers");
        let ours = format!("{UNFINISHED}{}", std::process::id());
        // Larger than any process id Linux gives out.
        let dead = format!("{UNFINISHED}4194305");
        for name in [&ours, &dead] {
            fs::create_dir_all(scratch.copies().join(name)).unwrap();
        }
        remove_unused(&scratch.copies(), OsStr::new("current"));
        assert_eq!(scratch.names(), vec![ours]);
    }
}
