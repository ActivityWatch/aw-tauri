//! Runs the AppImage from a copy on disk instead of its FUSE mount.
//!
//! An AppImage's files are served by a normal process, its runtime. To suspend, the
//! kernel freezes all processes. If it freezes the runtime first, one of ours that
//! needs a page from the mount waits for an answer that can't come, in a state that
//! can't be frozen. After 20 seconds the kernel gives up and the computer stays
//! awake (ActivityWatch/aw-tauri#446, ActivityWatch/activitywatch#1207).
//!
//! So a start from the mount unpacks the image once into the data directory and
//! continues from there. The runtime stays, but nothing reads from it any more.

use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

use crate::host_env;

/// What `--appimage-extract` calls the directory it creates.
const ROOT: &str = "squashfs-root";
/// Written last. Holds the size of the copy, to notice one that lost files since.
const COMPLETE: &str = "complete";
/// A copy that is still being written. Only the holder of `LOCK` touches it.
const UNFINISHED: &str = "unfinished";
/// Held while a start looks for its copy, makes it and removes old ones.
const LOCK: &str = "lock";

/// The directory that holds the copies, one per image. Not in `~/.cache`: people and
/// cleaning programs empty that while we run, and then a watcher that crashes can't be
/// started again.
pub fn copies_dir() -> Option<PathBuf> {
    Some(::dirs::data_local_dir()?.join("activitywatch/aw-tauri/appimage"))
}

/// Continues from a copy on disk if we run from an AppImage's mount. Returns if we
/// don't, or if there can be no copy (disk full, a data directory that forbids
/// programs): the mount works too, apart from suspend.
pub fn continue_from_copy() {
    let Some((image, mount)) = mounted_image() else {
        if let Some(copies) = copies_dir() {
            keep_lock_to_ourselves(&copies);
        }
        return;
    };
    let result = copies_dir()
        .ok_or_else(|| io::Error::other("no data directory"))
        .and_then(|copies| copy_of(&image, &copies))
        .and_then(|copy| Err(enter(&copy, &image, &mount)));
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
fn enter(copy: &Copy, image: &Path, mount: &Path) -> io::Error {
    let root = &copy.root;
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
        .env("APPDIR", root);
    exec_or_stay(&mut command)
}

/// Like `Command::exec`, but a failure leaves this process as it was. `exec` has already
/// moved to the command's working directory and set the default `SIGPIPE` and an empty
/// signal mask by then, and we go on running after a failure: a closed pipe on stderr
/// would kill us, and relative paths would mean something else.
fn exec_or_stay(command: &mut Command) -> io::Error {
    let directory = std::env::current_dir();
    // SAFETY: `signal` and `pthread_sigmask` only read and write this thread's state.
    let mask = unsafe {
        let mut mask = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
        mask
    };
    let error = command.exec();
    if let Ok(directory) = directory {
        let _ = std::env::set_current_dir(directory);
    }
    // SAFETY: as above. Rust's start-up ignores SIGPIPE, and `exec` put the default back.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
    }
    error
}

/// An unpacked image that no other start removes while this is open.
struct Copy {
    root: PathBuf,
    _in_use: File,
}

/// The unpacked copy of `image` in `copies`, which is created if it isn't there.
fn copy_of(image: &Path, copies: &Path) -> io::Result<Copy> {
    let name = copy_name(image)?;
    let copy = copies.join(&name);
    fs::create_dir_all(copies)?;
    // Two login entries can start us twice at the same moment. The second one waits.
    let lock = File::create(copies.join(LOCK))?;
    lock.lock()?;
    // At every start: the first one after an update is often started by the old version,
    // and then has its lock.
    for entry in fs::read_dir(copies)?.flatten() {
        if entry.path().is_dir() && entry.file_name() != name {
            remove_if_unused(&entry.path());
        }
    }
    if !is_complete(&copy) {
        if copy.exists() && !remove_if_unused(&copy) {
            return Err(io::Error::other("the copy on disk is damaged and in use"));
        }
        unpack(image, &copies.join(UNFINISHED), &copy)?;
    }
    Ok(Copy {
        root: copy.join(ROOT),
        _in_use: mark_in_use(&copy)?,
    })
}

/// Locks `copy` for this process and the program it turns into.
fn mark_in_use(copy: &Path) -> io::Result<File> {
    let dir = File::open(copy)?;
    dir.lock_shared()?;
    // So that `exec` keeps it open.
    set_descriptor_flags(dir.as_raw_fd(), 0)?;
    Ok(dir)
}

/// Stops passing the lock on `mark_in_use` left us to the programs we start. A browser
/// opened from the dashboard would have it until the browser is closed.
fn keep_lock_to_ourselves(copies: &Path) {
    let Ok(copies) = copies.canonicalize() else {
        return;
    };
    for entry in fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name();
        let descriptor = name.to_str().and_then(|name| name.parse().ok());
        let target = fs::read_link(entry.path());
        if let (Some(descriptor), Ok(target)) = (descriptor, target) {
            if target.parent() == Some(&copies) {
                let _ = set_descriptor_flags(descriptor, libc::FD_CLOEXEC);
            }
        }
    }
}

fn set_descriptor_flags(descriptor: RawFd, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: only changes whether `exec` closes the descriptor.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Removes `copy` unless a program runs from it. Returns whether it is gone.
fn remove_if_unused(copy: &Path) -> bool {
    let Ok(dir) = File::open(copy) else {
        return false;
    };
    match dir.try_lock() {
        Ok(()) => fs::remove_dir_all(copy).is_ok(),
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => false,
    }
}

/// A different name for every version of the file, also when it is replaced in place.
fn copy_name(image: &Path) -> io::Result<OsString> {
    let meta = fs::metadata(image)?;
    let modified = meta.modified()?.duration_since(UNIX_EPOCH);
    let modified = modified.map_or(0, |time| time.as_nanos());
    Ok(format!("{:x}-{modified:x}", meta.len()).into())
}

fn unpack(image: &Path, unfinished: &Path, copy: &Path) -> io::Result<()> {
    fs::create_dir(unfinished)?;
    let result = unpack_into(image, unfinished).and_then(|()| fs::rename(unfinished, copy));
    if result.is_err() {
        let _ = fs::remove_dir_all(unfinished);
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
    let size = size_of(&dir.join(ROOT))?;
    // After a power cut, some file systems have the right length for a file whose content
    // was never written. So the content goes to disk before the record that it is complete.
    write_out(dir)?;
    let mut complete = File::create(dir.join(COMPLETE))?;
    complete.write_all(size.as_bytes())?;
    complete.sync_all()
}

/// Waits until the file system that has `dir` is written to disk.
fn write_out(dir: &Path) -> io::Result<()> {
    let dir = File::open(dir)?;
    // SAFETY: takes a descriptor that is open for the whole call.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn is_complete(copy: &Path) -> bool {
    let recorded = fs::read_to_string(copy.join(COMPLETE));
    let actual = size_of(&copy.join(ROOT));
    matches!((recorded, actual), (Ok(recorded), Ok(actual)) if recorded == actual)
}

/// Number of entries and bytes below `dir`. A copy that a cleaner went through differs.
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

#[cfg(test)]
mod tests {
    use super::*;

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
            // Written by another process: a test running beside this one could pass our
            // open file to its child, and then running the file fails with ETXTBSY.
            let status = Command::new("sh")
                .args(["-c", "printf %s \"$1\" > \"$2\" && chmod +x \"$2\"", "sh"])
                .arg(script)
                .arg(&image)
                .status();
            assert!(status.unwrap().success());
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
                .filter(|name| name != LOCK)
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
        let starts: Vec<_> = (0..4)
            .map(|_| (image.clone(), scratch.copies()))
            .map(|(image, copies)| std::thread::spawn(move || copy_of(&image, &copies).unwrap()))
            .collect();
        for start in starts {
            let root = start.join().unwrap().root;
            assert_eq!(fs::read_to_string(root.join("data")).unwrap(), "data\n");
        }
        assert_eq!(scratch.unpacked(), 1);
        assert_eq!(scratch.names().len(), 1);
    }

    #[test]
    fn a_damaged_copy_is_replaced_unless_it_is_in_use() {
        let scratch = Scratch::new("damaged");
        let image = scratch.image(IMAGE);
        let copy = copy_of(&image, &scratch.copies()).unwrap();
        let data = copy.root.join("data");
        fs::remove_file(&data).unwrap();
        assert!(copy_of(&image, &scratch.copies()).is_err());
        drop(copy);
        eventually(|| copy_of(&image, &scratch.copies()).is_ok());
        assert!(data.exists());
        // Emptied, as after a power cut.
        fs::write(&data, "").unwrap();
        eventually(|| copy_of(&image, &scratch.copies()).is_ok());
        assert_eq!(fs::read_to_string(&data).unwrap(), "data\n");
    }

    #[test]
    fn an_update_removes_the_old_copy_once_nothing_runs_from_it() {
        let scratch = Scratch::new("update");
        let old = copy_of(&scratch.image(IMAGE), &scratch.copies()).unwrap();
        let old_root = old.root.clone();
        // It gets the lock as the program does that we turn into.
        let mut running = Command::new(old.root.join("AppRun"))
            .arg("60")
            .spawn()
            .unwrap();
        drop(old);

        let image = scratch.image(&format!("{IMAGE}# 2\n"));
        let second = copy_of(&image, &scratch.copies()).unwrap();
        let kept = old_root.exists();
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(kept, "removed the copy of a running program");

        // The next start of the same version removes it.
        eventually(|| copy_of(&image, &scratch.copies()).is_ok() && !old_root.exists());
        assert!(second.root.exists());
        assert_eq!(scratch.unpacked(), 2);
    }

    #[test]
    fn programs_started_from_the_copy_do_not_keep_it() {
        let scratch = Scratch::new("browser");
        let copy = copy_of(&scratch.image(IMAGE), &scratch.copies()).unwrap();
        keep_lock_to_ourselves(&scratch.copies());
        let mut browser = Command::new("sleep").arg("60").spawn().unwrap();
        let dir = copy.root.parent().unwrap().to_path_buf();
        let kept = !remove_if_unused(&dir);
        drop(copy);
        let removed = std::panic::catch_unwind(|| eventually(|| remove_if_unused(&dir)));
        browser.kill().unwrap();
        browser.wait().unwrap();
        assert!(kept, "removed the copy we run from");
        assert!(removed.is_ok(), "the browser kept the copy");
    }

    #[test]
    fn a_failed_unpack_leaves_nothing_behind() {
        let scratch = Scratch::new("failed");
        for (script, reason) in [
            (
                "#!/bin/sh\nmkdir squashfs-root; exit 1\n",
                "unpacking failed",
            ),
            ("#!/bin/sh\nmkdir squashfs-root\n", "has no AppRun"),
        ] {
            let error = copy_of(&scratch.image(script), &scratch.copies()).err();
            assert!(error.unwrap().to_string().contains(reason));
            assert_eq!(scratch.names(), Vec::<String>::new());
        }
    }

    #[test]
    fn an_interrupted_unpack_does_not_stop_the_next_one() {
        let scratch = Scratch::new("interrupted");
        fs::create_dir_all(scratch.copies().join(UNFINISHED).join(ROOT)).unwrap();
        copy_of(&scratch.image(IMAGE), &scratch.copies()).unwrap();
        assert_eq!(scratch.names().len(), 1);
    }

    /// The working directory and the signal handling belong to the whole test process, so
    /// the failing `exec` runs in a copy of the test binary that prints what is left.
    #[test]
    fn the_copies_are_not_in_the_cache_directory() {
        assert!(!copies_dir()
            .unwrap()
            .starts_with(::dirs::cache_dir().unwrap()));
    }

    #[test]
    fn a_failed_exec_leaves_the_process_as_it_was() {
        const CHILD: &str = "AW_TEST_FAILED_EXEC_DIR";
        if let Some(elsewhere) = std::env::var_os(CHILD) {
            let before = std::env::current_dir().unwrap();
            let mut command = Command::new(Path::new(&elsewhere).join("not-a-program"));
            command.current_dir(&elsewhere);
            let error = exec_or_stay(&mut command);
            // SAFETY: only reads the current handler.
            let ignored = unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut action);
                action.sa_sigaction == libc::SIG_IGN
            };
            let same_dir = std::env::current_dir().unwrap() == before;
            println!(
                "result: {} {ignored} {same_dir}",
                error.kind() == io::ErrorKind::NotFound
            );
            return;
        }
        let scratch = Scratch::new("failed-exec");
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .arg("appimage_copy::tests::a_failed_exec_leaves_the_process_as_it_was")
            .env(CHILD, &scratch.0)
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.contains("result: true true true"),
            "the process was left changed: {output}"
        );
    }

    /// Repeats `step` until it succeeds. A test beside this one may have passed our lock
    /// to its child, which has it for a moment after we let go.
    fn eventually(step: impl Fn() -> bool) {
        for _ in 0..500 {
            if step() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("still in use after 5 seconds");
    }
}
