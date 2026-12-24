use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use clast_browser_os::files::{self, Private as _};
use clast_browser_sdk::{
    Endpoint, Error, ErrorBody, ErrorCode, compare_screenshots, new_action_id,
};
use serde_json::{Value, json};

use crate::text_item;

pub(super) const KEEP: usize = 16;
pub(super) const INLINE_BYTES: u64 = 256 * 1024;
pub(super) const INLINE_PIXELS: u64 = 4_000_000;

pub(super) fn state_dir(endpoint: &Endpoint) -> Result<&Path, Error> {
    endpoint.state_dir.as_deref().ok_or_else(|| {
        Error::Protocol("set CLAST_BROWSER_STATE_DIR to save screenshot evidence".into())
    })
}

pub(super) async fn run(
    work: impl FnOnce() -> Result<Vec<Value>, Error> + Send + 'static,
) -> Result<Vec<Value>, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Protocol(format!("screenshot evidence: {e}")))?
}

pub(super) fn image(png: &[u8]) -> Value {
    json!({
        "type": "image",
        "mimeType": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(png),
    })
}

pub(super) fn save(state: &Path, png: &[u8]) -> Result<Vec<Value>, Error> {
    let mut decoder = png::Decoder::new(Cursor::new(png));
    let (width, height) = decoder
        .read_header_info()
        .map_err(|e| Error::Protocol(format!("screenshot PNG: {e}")))?
        .size();
    let dir = directory(state)?;
    let path = capture_path(&dir);
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    files::check_private(temp.as_file())?;
    temp.write_all(png)?;
    temp.persist_noclobber(&path).map_err(|e| e.error)?;
    prune(&dir, &path)?;
    Ok(vec![text_item(format!(
        "size: {width} {height}\nbytes: {}\nfile: {}",
        png.len(),
        path.display()
    ))])
}

pub(super) fn compare(state: &Path, before: &str, after: &str) -> Result<Vec<Value>, Error> {
    let dir = directory(state)?;
    let path = capture_path(&dir);
    let result =
        compare_screenshots(Path::new(before), Path::new(after), Some(&path)).map_err(|e| {
            Error::Service(ErrorBody {
                code: ErrorCode::BadRequest,
                message: e.to_string(),
            })
        })?;
    let mut text = result.to_string();
    if result.changed_pixels == 0 {
        return Ok(vec![text_item(text)]);
    }

    use std::fmt::Write as _;
    write!(text, "\nfile: {}", path.display()).expect("writing to a string");
    let mut items = vec![text_item(text)];
    if result.total_pixels <= INLINE_PIXELS {
        let file = OpenOptions::new().read(true).open_no_follow(&path)?;
        if file.metadata()?.len() <= INLINE_BYTES {
            let mut png = Vec::new();
            file.take(INLINE_BYTES + 1).read_to_end(&mut png)?;
            if png.len() as u64 <= INLINE_BYTES {
                items.push(image(&png));
            }
        }
    }
    prune(&dir, &path)?;
    Ok(items)
}

fn directory(state: &Path) -> io::Result<PathBuf> {
    let dir = state.join("captures");
    files::create_private_dir(&dir)?;
    let own = files::is_own_dir(&dir)?;
    #[cfg(unix)]
    let own = {
        use std::os::unix::fs::PermissionsExt as _;
        own && dir.symlink_metadata()?.permissions().mode() & 0o077 == 0
    };
    if !own {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("capture directory {dir:?} must be accessible only to this user"),
        ));
    }
    dir.canonicalize()
}

fn capture_path(dir: &Path) -> PathBuf {
    dir.join(format!("capture-{}.png", new_action_id()))
}

fn prune(dir: &Path, newest: &Path) -> io::Result<()> {
    // Independent MCP processes share this directory. Serialize pruning and
    // skip temporary files so an in-progress write never ages out.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .private()
        .open_no_follow(&dir.join("retention.lock"))?;
    lock.lock()?;
    let mut captures: Vec<_> = fs::read_dir(dir)?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name();
            let id = name
                .to_str()?
                .strip_prefix("capture-")?
                .strip_suffix(".png")?;
            if id.len() != 32
                || !id.bytes().all(|c| c.is_ascii_hexdigit())
                || !entry.file_type().ok()?.is_file()
            {
                return None;
            }
            let path = entry.path();
            Some((
                entry.metadata().ok()?.modified().ok()?,
                path == newest,
                path,
            ))
        })
        .collect();
    captures.sort_unstable();
    let old = captures.len().saturating_sub(KEEP);
    for (_, _, path) in captures.into_iter().take(old) {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_png(out: impl Write, width: u32, height: u32, color: u8) {
        let mut png = png::Encoder::new(out, width, height)
            .write_header()
            .unwrap();
        png.write_image_data(&vec![color; (width * height) as usize])
            .unwrap();
        png.finish().unwrap();
    }

    #[test]
    fn keeps_only_the_newest_captures() {
        let state = tempfile::tempdir().unwrap();
        let mut png = Vec::new();
        write_png(&mut png, 1, 1, 0);
        let dir = directory(state.path()).unwrap();
        let unrelated = dir.join("other.png");
        fs::write(&unrelated, []).unwrap();
        let first = capture_path(&dir);
        let file = fs::File::create(&first).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        drop(file);
        for _ in 0..KEEP {
            save(state.path(), &png).unwrap();
        }
        assert!(!first.exists());
        assert!(unrelated.exists());
        assert_eq!(
            fs::read_dir(dir).unwrap().count(),
            KEEP + 2,
            "includes the lock and unrelated file"
        );
    }

    #[test]
    fn a_large_difference_has_a_path_without_inline_image_data() {
        let state = tempfile::tempdir().unwrap();
        let before = state.path().join("before.png");
        let after = state.path().join("after.png");
        write_png(fs::File::create(&before).unwrap(), 2001, 2000, 0);
        write_png(fs::File::create(&after).unwrap(), 2001, 2000, 255);
        let reply = compare(
            state.path(),
            before.to_str().unwrap(),
            after.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(reply.len(), 1);
        let text = reply[0]["text"].as_str().unwrap();
        let path = Path::new(
            text.lines()
                .find_map(|line| line.strip_prefix("file: "))
                .unwrap(),
        );
        assert!(path.is_file());
        assert!(
            path.metadata().unwrap().len() <= INLINE_BYTES,
            "pixel count alone limits this image"
        );
    }
}
