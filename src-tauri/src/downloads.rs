//! Native download destinations; never fall back to the process working directory.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Destinations {
    // Keep reservations for the window lifetime: completion may have no path (macOS,
    // or failed transfers), and multiple transfers can share a URL. Never release
    // another transfer's reservation based on an ambiguous completion event.
    reserved: HashSet<String>,
    pending: HashSet<PathBuf>,
}

impl Destinations {
    /// Remove failed artifacts only at a path reserved for this pending download.
    /// A completion without a path cannot safely identify which file to remove.
    pub fn finish(&mut self, success: bool, path: Option<&Path>) -> Result<(), String> {
        let owned = path.is_some_and(|path| self.pending.remove(path));
        let empty = success && is_empty(path);
        if success && !empty {
            return Ok(());
        }
        let reason = if empty {
            "The exported file is empty: your data was not saved. The server could not finish the export; the reason is in the log (tray menu, \"Open log folder\")."
        } else {
            "The native downloader reported a failure. A complete backup could not be confirmed. Check available disk space before retrying."
        };
        let cleanup = match path {
            Some(path) if owned => match path.symlink_metadata() {
                Ok(metadata) if metadata.is_file() => match std::fs::remove_file(path) {
                    Ok(()) => "The failed download was removed.".to_string(),
                    Err(error) => format!(
                        "Could not remove the failed download at {}: {error}. Do not use it as a backup.",
                        path.display()
                    ),
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    "No failed download file remains.".to_string()
                }
                _ => format!(
                    "Could not confirm a regular download file at {}. Check Downloads; do not use a partial file as a backup.",
                    path.display()
                ),
            },
            _ => "Could not identify the failed download for cleanup. Check Downloads; do not use an empty or partial file as a backup.".to_string(),
        };
        Err(format!("{reason}\n\n{cleanup}"))
    }

    pub fn destination(&mut self, downloads: &Path, suggested: &Path) -> Result<PathBuf, String> {
        if !downloads.is_absolute() {
            return Err("Downloads directory must be absolute".into());
        }
        let filename = suggested
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .ok_or("Download has no filename")?;
        // A suggestion is a filename, not an arbitrary native path (including Windows ADS).
        if filename
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        {
            return Err("Download filename contains unsafe characters".into());
        }
        let basename = filename
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if filename.ends_with(['.', ' '])
            || matches!(basename.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (basename.len() == 4
                && (basename.starts_with("COM") || basename.starts_with("LPT"))
                && matches!(basename.as_bytes()[3], b'1'..=b'9'))
        {
            return Err("Download filename is reserved on Windows".into());
        }
        std::fs::create_dir_all(downloads).map_err(|error| error.to_string())?;
        let mut path = downloads.join(filename);
        let stem = Path::new(filename).file_stem().unwrap().to_string_lossy();
        let extension = Path::new(filename)
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        let mut index = 1u32;
        loop {
            // Conservatively reserve case variants on every platform, including
            // case-insensitive Windows/macOS Downloads filesystems. No file need
            // exist yet for an earlier transfer to own this filename.
            let key = path.file_name().unwrap().to_string_lossy().to_uppercase();
            // symlink_metadata also detects dangling symlinks. Only NotFound
            // means absence; permission/length errors must cancel the request.
            let exists = match path.symlink_metadata() {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.to_string()),
            };
            if !self.reserved.contains(&key) && !exists {
                self.reserved.insert(key);
                self.pending.insert(path.clone());
                return Ok(path);
            }
            let suffix = format!(" ({index}){extension}");
            // 255 UTF-8 bytes also fit Windows' 255 UTF-16-unit component
            // limit. Trim only the stem, at a character boundary, not the
            // extension or the collision number.
            let budget = 255usize
                .checked_sub(suffix.len())
                .ok_or("Download extension is too long")?;
            let mut end = stem.len().min(budget);
            while !stem.is_char_boundary(end) {
                end -= 1;
            }
            if end == 0 {
                return Err("Download filename has no room for a collision suffix".into());
            }
            path = downloads.join(format!("{}{suffix}", &stem[..end]));
            index = index.checked_add(1).ok_or("Too many existing downloads")?;
        }
    }
}

/// Whether a finished download is an empty file, which no export is: a JSON export has at
/// least its braces, and a CSV export its header line.
///
/// WebKitGTK reports such a download as successful. The server breaks off the connection
/// when an export fails, but libsoup takes a connection closed between two chunks for the
/// end of the answer.
pub fn is_empty(path: Option<&Path>) -> bool {
    path.and_then(|path| path.metadata().ok())
        .is_some_and(|file| file.is_file() && file.len() == 0)
}

/// Message confirming a saved export, or `None` when success cannot be confirmed.
///
/// Only a native `success=true` completion that names its path counts: file
/// existence is not proof (a failed transfer can leave a partial file), and
/// some backends (macOS) report no path, so they get no confirmation.
pub fn saved_message(success: bool, path: Option<&Path>) -> Option<String> {
    let path = path.filter(|_| success)?;
    Some(format!("Export saved to:\n\n{}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion_fixture(name: &str) -> (PathBuf, Destinations, PathBuf) {
        let dir = std::env::temp_dir().join(format!("aw-finish-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut destinations = Destinations::default();
        let path = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        (dir, destinations, path)
    }

    #[test]
    fn empty_success_removes_the_failed_export() {
        let (dir, mut destinations, path) = completion_fixture("empty");
        std::fs::write(&path, "").unwrap();
        let error = destinations.finish(true, Some(&path)).unwrap_err();
        assert!(error.contains("empty"), "{error}");
        assert!(
            !path.exists(),
            "a failed export must not remain as a backup"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_failure_removes_a_partial_export() {
        let (dir, mut destinations, path) = completion_fixture("partial");
        std::fs::write(&path, r#"{"buckets":{"#).unwrap();
        assert!(destinations.finish(false, Some(&path)).is_err());
        assert!(!path.exists(), "a partial backup must not remain either");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn successful_export_survives_a_later_failed_download() {
        let (dir, mut destinations, first) = completion_fixture("healthy");
        std::fs::write(&first, r#"{"buckets":{}}"#).unwrap();
        destinations.finish(true, Some(&first)).unwrap();
        let second = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        std::fs::write(&second, "").unwrap();
        assert!(destinations.finish(true, Some(&second)).is_err());
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            r#"{"buckets":{}}"#
        );
        assert!(!second.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_file_still_reports_the_native_failure() {
        let (dir, mut destinations, path) = completion_fixture("missing");
        let error = destinations.finish(false, Some(&path)).unwrap_err();
        assert!(error.contains("No failed download file remains"), "{error}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_path_does_not_guess_between_overlapping_downloads() {
        let (dir, mut destinations, first) = completion_fixture("no-path");
        let second = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        std::fs::write(&first, "first").unwrap();
        std::fs::write(&second, "second").unwrap();
        let error = destinations.finish(false, None).unwrap_err();
        assert!(error.contains("Could not identify"), "{error}");
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
        assert!(destinations.finish(true, None).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unreserved_path_or_duplicate_completion_does_not_delete_a_file() {
        let (dir, mut destinations, path) = completion_fixture("ownership");
        let other_dir = dir.join("other");
        std::fs::create_dir(&other_dir).unwrap();
        let other = other_dir.join("export.json");
        std::fs::write(&other, "unrelated").unwrap();
        assert!(destinations.finish(false, Some(&other)).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "unrelated");

        std::fs::write(&path, "complete").unwrap();
        destinations.finish(true, Some(&path)).unwrap();
        assert!(destinations.finish(false, Some(&path)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "complete");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_directory_is_not_deleted_as_a_failed_download() {
        let (dir, mut destinations, path) = completion_fixture("directory");
        std::fs::create_dir(&path).unwrap();
        let error = destinations.finish(false, Some(&path)).unwrap_err();
        assert!(error.contains("Could not confirm"), "{error}");
        assert!(path.is_dir());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_not_followed_for_cleanup() {
        let (dir, mut destinations, path) = completion_fixture("symlink");
        let target = dir.join("keep.json");
        std::fs::write(&target, "original").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(destinations.finish(false, Some(&path)).is_err());
        assert!(path.is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_cleanup_names_the_file_that_remains() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut destinations, path) = completion_fixture("permission");
        std::fs::write(&path, "partial").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root or a permission-bypassing capability can still write here.
        if std::fs::write(dir.join("writable-probe"), "").is_ok() {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let error = destinations.finish(false, Some(&path)).unwrap_err();
        // Restore access before any assertion so even a failed test can be cleaned up.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(error.contains("Could not remove"), "{error}");
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "partial");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_message_requires_native_success_and_a_path() {
        let path = Path::new("/home/u/Downloads/aw-buckets-export (1).json");
        let message = saved_message(true, Some(path)).unwrap();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert_eq!(saved_message(true, None), None);
        assert_eq!(saved_message(false, Some(path)), None);
        assert_eq!(saved_message(false, None), None);
    }

    #[test]
    fn only_an_existing_file_without_content_is_empty() {
        let dir = std::env::temp_dir().join(format!("aw-empty-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("aw-buckets-export.json");
        assert!(!is_empty(Some(&file)), "a file that isn't there");
        std::fs::write(&file, "").unwrap();
        assert!(is_empty(Some(&file)));
        std::fs::write(&file, r#"{"buckets":{}}"#).unwrap();
        assert!(!is_empty(Some(&file)));
        assert!(!is_empty(Some(&dir)));
        assert!(!is_empty(None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn creates_downloads_and_preserves_existing_export() {
        let dir = std::env::temp_dir().join(format!("aw-download-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut destinations = Destinations::default();
        let first = destinations
            .destination(&dir, Path::new("/unwanted/cwd/aw-bucket-export.json"))
            .unwrap();
        assert_eq!(first, dir.join("aw-bucket-export.json"));
        std::fs::write(&first, "original").unwrap();
        let second = destinations
            .destination(&dir, Path::new("aw-bucket-export.json"))
            .unwrap();
        assert_eq!(second, dir.join("aw-bucket-export (1).json"));
        assert_eq!(std::fs::read_to_string(first).unwrap(), "original");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overlapping_requests_do_not_share_a_destination() {
        let dir = std::env::temp_dir().join(format!("aw-overlap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut destinations = Destinations::default();
        let first = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        // Neither native transfer has created its file yet.
        let second = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        assert_ne!(first, second);
        assert!(!first.exists());
        assert!(!second.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn case_variant_requests_do_not_share_a_destination() {
        let dir = std::env::temp_dir().join(format!("aw-case-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut destinations = Destinations::default();
        let first = destinations
            .destination(&dir, Path::new("export.json"))
            .unwrap();
        let second = destinations
            .destination(&dir, Path::new("EXPORT.json"))
            .unwrap();
        assert_ne!(
            first.to_string_lossy().to_uppercase(),
            second.to_string_lossy().to_uppercase()
        );
        assert!(!first.exists());
        assert!(!second.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn long_collision_names_remain_writable() {
        let dir = std::env::temp_dir().join(format!("aw-long-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut destinations = Destinations::default();
        for stem in ["a".repeat(250), "日".repeat(83)] {
            let name = format!("{stem}.json");
            let first = destinations.destination(&dir, Path::new(&name)).unwrap();
            std::fs::write(&first, "original").unwrap();
            let second = destinations.destination(&dir, Path::new(&name)).unwrap();
            std::fs::write(&second, "copy").unwrap();
            assert_ne!(first, second);
            assert!(second.file_name().unwrap().to_str().unwrap().len() <= 255);
            assert!(second
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with(" (1).json"));
            assert_eq!(std::fs::read_to_string(first).unwrap(), "original");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_errors_do_not_return_a_destination() {
        let dir = std::env::temp_dir().join(format!("aw-metadata-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut destinations = Destinations::default();
        let name = format!("{}.json", "a".repeat(256));
        assert!(destinations.destination(&dir, Path::new(&name)).is_err());
        assert!(destinations.reserved.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_relative_directory_and_unsafe_names() {
        let mut destinations = Destinations::default();
        assert!(destinations
            .destination(Path::new("relative"), Path::new("export.json"))
            .is_err());
        for name in [
            "..",
            "bad:stream.json",
            "bad\nname.json",
            "NUL.json",
            "COM1.csv",
            "trailing.",
            "trailing ",
        ] {
            assert!(
                destinations
                    .destination(&std::env::temp_dir(), Path::new(name))
                    .is_err(),
                "accepted unsafe filename: {name:?}"
            );
        }
        // Backslash is a filename character on Unix, but a directory separator
        // on Windows: file_name() must strip it there, just like a forward slash.
        let dir = std::env::temp_dir().join(format!("aw-unsafe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let result = destinations.destination(&dir, Path::new("bad\\name.json"));
        #[cfg(not(windows))]
        assert!(result.is_err());
        #[cfg(windows)]
        assert_eq!(result.unwrap(), dir.join("name.json"));
        if dir.exists() {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}
