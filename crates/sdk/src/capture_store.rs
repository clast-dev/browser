//! Private screenshot and difference files shared by clients of one state directory.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clast_browser_os::files::{self, Private as _};
use tempfile::NamedTempFile;

use crate::{ScreenshotComparison, compare::compare_with_output, new_action_id};

const SCREENSHOT: &str = "capture-";
const DIFFERENCE: &str = "diff-";
const TEMP: &str = ".capture-write-";
const TEMP_SUFFIX: &str = ".tmp";
const TEMP_RANDOM_LEN: usize = 16;
const TEMP_MAX_AGE: Duration = Duration::from_secs(3600);
// Some file systems keep dates in steps of up to 2 s.
const DATE_STEP: Duration = Duration::from_secs(2);

/// Private evidence files under a browser state directory.
pub struct CaptureStore {
    dir: PathBuf,
}

/// The dimensions and path of a saved screenshot.
pub struct SavedScreenshot {
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
}

/// A saved difference and an open file positioned at its start.
pub struct SavedDifference {
    pub path: PathBuf,
    pub file: File,
}

impl CaptureStore {
    /// Number of screenshots kept when pruning runs.
    pub const SCREENSHOTS_KEPT: usize = 64;
    /// Number of differences kept when pruning runs.
    pub const DIFFERENCES_KEPT: usize = 16;

    /// Opens or makes the private directory under `state`.
    pub fn open(state: &Path) -> io::Result<Self> {
        let dir = state.join("captures");
        let unusable = |e| at_path(&dir, e);
        files::create_private_dir(&dir).map_err(unusable)?;
        let own = files::is_own_dir(&dir).map_err(unusable)?;
        #[cfg(unix)]
        let own = {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = dir.symlink_metadata().map_err(unusable)?.permissions();
            own && mode.mode() & 0o077 == 0
        };
        if !own {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("capture directory {dir:?} must be accessible only to this user"),
            ));
        }
        Ok(Self {
            dir: dir.canonicalize().map_err(unusable)?,
        })
    }

    /// Saves a screenshot into the store.
    pub fn save(&self, png: &[u8]) -> io::Result<SavedScreenshot> {
        let mut decoder = png::Decoder::new(Cursor::new(png));
        let (width, height) = decoder
            .read_header_info()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .size();
        let path = self.path(SCREENSHOT);
        let mut temp = temporary_file(&path)?;
        temp.write_all(png).map_err(|e| at_path(&path, e))?;
        self.persist_newest(temp, SCREENSHOT, &path)?;
        self.prune(|p| p == path);
        Ok(SavedScreenshot {
            width,
            height,
            path,
        })
    }

    /// Compares local PNGs and saves a difference in the store if pixels changed.
    /// An unusable input fails with [`io::ErrorKind::InvalidInput`], a failure of
    /// the store with another kind.
    pub fn compare(
        &self,
        before: &Path,
        after: &Path,
    ) -> io::Result<(ScreenshotComparison, Option<SavedDifference>)> {
        let inputs = [before.canonicalize().ok(), after.canonicalize().ok()];
        let path = self.path(DIFFERENCE);
        let (stats, temp) = compare_with_output(before, after, Some(&path))?;
        let file = temp
            .map(|temp| self.persist_newest(temp, DIFFERENCE, &path))
            .transpose()?;
        self.prune(|p| p == path || inputs.iter().flatten().any(|input| input == p));
        Ok((stats, file.map(|file| SavedDifference { path, file })))
    }

    fn path(&self, prefix: &str) -> PathBuf {
        self.dir.join(format!("{prefix}{}.png", new_action_id()))
    }

    /// Persists `temp` with a date after every file of its kind. Pruning goes
    /// by date, and the clock can step back between two saves.
    fn persist_newest(&self, temp: NamedTempFile, prefix: &str, path: &Path) -> io::Result<File> {
        let newest = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| is_png(n, prefix))
            })
            .filter_map(|entry| entry.metadata().ok()?.modified().ok())
            .max();
        let now = SystemTime::now();
        let date = newest
            .filter(|newest| *newest >= now)
            .and_then(|newest| newest.checked_add(DATE_STEP))
            .unwrap_or(now);
        // The capture is complete, even if it cannot be dated.
        let _ = temp.as_file().set_modified(date);
        temp.persist_noclobber(path)
            .map_err(|e| at_path(path, e.error))
    }

    fn prune(&self, protected: impl Fn(&Path) -> bool) {
        // A busy or unusable lock must never hold up a completed capture.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .private()
            .open_no_follow(&self.dir.join("retention.lock"));
        let Ok(lock) = lock else { return };
        if !lock.metadata().is_ok_and(|m| m.is_file()) || lock.try_lock().is_err() {
            return;
        }
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let (mut screenshots, mut differences) = (Vec::new(), Vec::new());
        let now = SystemTime::now();
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            let path = entry.path();
            if is_png(name, SCREENSHOT) {
                screenshots.push((modified, path));
            } else if is_png(name, DIFFERENCE) {
                differences.push((modified, path));
            } else if has_id(name, TEMP, TEMP_SUFFIX, TEMP_RANDOM_LEN, |b| {
                b.is_ascii_alphanumeric()
            }) && now
                .duration_since(modified)
                .is_ok_and(|age| age > TEMP_MAX_AGE)
            {
                let _ = fs::remove_file(path);
            }
        }
        prune_oldest(screenshots, Self::SCREENSHOTS_KEPT, &protected);
        prune_oldest(differences, Self::DIFFERENCES_KEPT, &protected);
    }
}

fn is_png(name: &str, prefix: &str) -> bool {
    has_id(name, prefix, ".png", 32, |b| b.is_ascii_hexdigit())
}

fn has_id(name: &str, prefix: &str, suffix: &str, len: usize, digit: impl Fn(u8) -> bool) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .is_some_and(|id| id.len() == len && id.bytes().all(digit))
}

fn prune_oldest(
    mut files: Vec<(SystemTime, PathBuf)>,
    keep: usize,
    protected: impl Fn(&Path) -> bool,
) {
    let excess = files.len().saturating_sub(keep);
    files.sort_unstable();
    for (_, path) in files
        .into_iter()
        .filter(|(_, p)| !protected(p))
        .take(excess)
    {
        let _ = fs::remove_file(path);
    }
}

pub(crate) fn temporary_file(path: &Path) -> io::Result<NamedTempFile> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    let temp = tempfile::Builder::new()
        .prefix(TEMP)
        .suffix(TEMP_SUFFIX)
        .rand_bytes(TEMP_RANDOM_LEN)
        .tempfile_in(dir.unwrap_or_else(|| Path::new(".")))
        // tempfile adds the generated name to creation errors.
        .map_err(|e| at_path(path, e.kind().into()))?;
    files::check_private(temp.as_file()).map_err(|e| at_path(path, e))?;
    Ok(temp)
}

fn at_path(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{path:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn png(pixel: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut png = png::Encoder::new(&mut bytes, 1, 1).write_header().unwrap();
        png.write_image_data(&[pixel]).unwrap();
        png.finish().unwrap();
        bytes
    }

    fn store(state: &tempfile::TempDir) -> CaptureStore {
        CaptureStore::open(state.path()).unwrap()
    }

    fn count(store: &CaptureStore, prefix: &str) -> usize {
        fs::read_dir(&store.dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
            .count()
    }

    fn fill(store: &CaptureStore, prefix: &str, files: usize, modified: SystemTime) {
        for _ in 0..files {
            File::create(store.path(prefix))
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
    }

    /// Pruning is left out while the lock is busy. A process that another test
    /// starts has a copy of it until it runs its program.
    fn retry(again: impl Fn(), done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "never pruned");
            std::thread::sleep(Duration::from_millis(10));
            again();
        }
    }

    #[test]
    fn captures_survive_each_other_after_the_clock_steps_back() {
        let state = tempfile::tempdir().unwrap();
        let store = store(&state);
        let stamped = SystemTime::now() + Duration::from_secs(86_400);
        let unrelated = store.dir.join("other.png");
        fs::write(&unrelated, []).unwrap();
        fill(&store, SCREENSHOT, CaptureStore::SCREENSHOTS_KEPT, stamped);
        fill(&store, DIFFERENCE, CaptureStore::DIFFERENCES_KEPT, stamped);
        let saved = store.save(&png(0)).unwrap();
        let second = store.save(&png(255)).unwrap();
        let modified = |p: &Path| p.metadata().unwrap().modified().unwrap();
        assert!(modified(&second.path) >= modified(&saved.path) + DATE_STEP);
        let compare = || {
            let (_, diff) = store.compare(&saved.path, &second.path).unwrap();
            diff.unwrap().path
        };
        assert!([compare(), compare()].iter().all(|diff| diff.is_file()));
        retry(
            || assert!(compare().is_file()),
            || {
                count(&store, SCREENSHOT) == CaptureStore::SCREENSHOTS_KEPT
                    && count(&store, DIFFERENCE) == CaptureStore::DIFFERENCES_KEPT
            },
        );
        assert!(unrelated.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&store.dir), 0o700);
            assert_eq!(mode(&saved.path), 0o600);
        }
    }

    #[test]
    fn twenty_comparisons_keep_the_baseline_and_limit_differences() {
        let state = tempfile::tempdir().unwrap();
        let store = store(&state);
        let baseline = store.save(&png(0)).unwrap();
        let current = store.save(&png(255)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&baseline.path)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let compare = || {
            let (stats, diff) = store.compare(&baseline.path, &current.path).unwrap();
            assert_eq!(stats.changed_pixels, 1);
            assert!(diff.unwrap().path.is_file());
        };
        (0..20).for_each(|_| compare());
        let kept = CaptureStore::DIFFERENCES_KEPT;
        retry(compare, || count(&store, DIFFERENCE) == kept);
        assert_eq!(count(&store, SCREENSHOT), 2);
        assert!(baseline.path.is_file());
    }

    #[test]
    fn pruning_never_removes_the_current_inputs() {
        let state = tempfile::tempdir().unwrap();
        let store = store(&state);
        let before = store.path(SCREENSHOT);
        let after = store.path(SCREENSHOT);
        for (path, pixel) in [(&before, 0), (&after, 255)] {
            fs::write(path, png(pixel)).unwrap();
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH)
                .unwrap();
        }
        // A backlog can build up when another process holds the lock.
        for _ in 0..CaptureStore::SCREENSHOTS_KEPT {
            File::create(store.path(SCREENSHOT)).unwrap();
        }
        let compare = || drop(store.compare(&before, &after).unwrap());
        compare();
        let kept = CaptureStore::SCREENSHOTS_KEPT;
        retry(compare, || count(&store, SCREENSHOT) == kept);
        assert!(before.is_file() && after.is_file());
    }

    #[test]
    fn a_held_retention_lock_does_not_delay_a_save() {
        let state = tempfile::tempdir().unwrap();
        let store = store(&state);
        let lock = File::create(store.dir.join("retention.lock")).unwrap();
        lock.lock().unwrap();
        std::thread::scope(|scope| {
            let (done, reply) = std::sync::mpsc::channel();
            let store = &store;
            scope.spawn(move || {
                done.send(store.save(&png(0))).unwrap();
            });
            let result = reply.recv_timeout(Duration::from_secs(3));
            drop(lock);
            assert!(result.unwrap().unwrap().path.is_file());
        });
    }

    #[test]
    fn pruning_removes_only_stale_store_temporary_files() {
        let state = tempfile::tempdir().unwrap();
        let store = store(&state);
        let target = store.path(DIFFERENCE);
        let stale = temporary_file(&target).unwrap();
        stale.as_file().set_modified(UNIX_EPOCH).unwrap();
        let (_, stale) = stale.keep().unwrap();
        let (_, fresh) = temporary_file(&target).unwrap().keep().unwrap();
        let unrelated = store.dir.join("unrelated.tmp");
        File::create(&unrelated)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let save = || drop(store.save(&png(0)).unwrap());
        save();
        retry(save, || !stale.exists());
        assert!(fresh.is_file() && unrelated.is_file());
    }
}
