use std::io::{ErrorKind, Read};
use std::path::Path;

use base64::Engine as _;
use clast_browser_sdk::{CaptureStore, Endpoint, Error, ErrorBody, ErrorCode, SavedDifference};
use serde_json::{Value, json};

use crate::text_item;

pub(super) const INLINE_BYTES: u64 = 256 * 1024;
pub(super) const INLINE_PIXELS: u64 = 4_000_000;

fn coded(code: ErrorCode, error: impl ToString) -> Error {
    Error::Service(ErrorBody {
        code,
        message: error.to_string(),
    })
}

pub(super) fn state_dir(endpoint: &Endpoint) -> Result<&Path, Error> {
    endpoint.state_dir.as_deref().ok_or_else(|| {
        coded(
            ErrorCode::BadRequest,
            "set CLAST_BROWSER_STATE_DIR to save screenshot evidence",
        )
    })
}

pub(super) async fn run(
    work: impl FnOnce() -> Result<Vec<Value>, Error> + Send + 'static,
) -> Result<Vec<Value>, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| coded(ErrorCode::Engine, format!("screenshot evidence: {e}")))?
}

pub(super) fn image(png: &[u8]) -> Value {
    json!({
        "type": "image",
        "mimeType": "image/png",
        "data": base64::engine::general_purpose::STANDARD.encode(png),
    })
}

fn store(state: &Path) -> Result<CaptureStore, Error> {
    CaptureStore::open(state).map_err(|e| coded(ErrorCode::Engine, e))
}

pub(super) fn save(state: &Path, png: &[u8]) -> Result<Vec<Value>, Error> {
    let saved = store(state)?
        .save(png)
        .map_err(|e| coded(ErrorCode::Engine, e))?;
    Ok(vec![text_item(format!(
        "size: {} {}\nbytes: {}\nfile: {}",
        saved.width,
        saved.height,
        png.len(),
        saved.path.display()
    ))])
}

pub(super) fn compare(state: &Path, before: &str, after: &str) -> Result<Vec<Value>, Error> {
    let (result, diff) = store(state)?
        .compare(Path::new(before), Path::new(after))
        .map_err(|e| {
            let code = match e.kind() {
                ErrorKind::InvalidInput => ErrorCode::BadRequest,
                _ => ErrorCode::Engine,
            };
            coded(code, e)
        })?;
    let Some(diff) = diff else {
        return Ok(vec![text_item(result.to_string())]);
    };
    let path = diff.path.clone();
    let mut items = vec![text_item(format!("{result}\nfile: {}", path.display()))];
    if let Some(image) = inline_image(diff, result.total_pixels)
        .map_err(|e| coded(ErrorCode::Engine, format!("{path:?}: {e}")))?
    {
        items.push(image);
    }
    Ok(items)
}

fn inline_image(diff: SavedDifference, pixels: u64) -> std::io::Result<Option<Value>> {
    if pixels > INLINE_PIXELS || diff.file.metadata()?.len() > INLINE_BYTES {
        return Ok(None);
    }
    let mut png = Vec::new();
    diff.file.take(INLINE_BYTES + 1).read_to_end(&mut png)?;
    Ok((png.len() as u64 <= INLINE_BYTES).then(|| image(&png)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_differences_stay_out_of_the_reply() {
        let diff = |size| {
            let file = tempfile::tempfile().unwrap();
            file.set_len(size).unwrap();
            SavedDifference {
                path: "diff.png".into(),
                file,
            }
        };
        assert!(inline_image(diff(1), INLINE_PIXELS).unwrap().is_some());
        assert!(inline_image(diff(1), INLINE_PIXELS + 1).unwrap().is_none());
        assert!(inline_image(diff(INLINE_BYTES + 1), 1).unwrap().is_none());
    }

    fn body(result: Result<Vec<Value>, Error>) -> ErrorBody {
        match result {
            Err(Error::Service(body)) => body,
            other => panic!("expected a service error, got {other:?}"),
        }
    }

    #[test]
    fn a_bad_input_is_the_callers_and_an_unusable_store_is_not() {
        let state = tempfile::tempdir().unwrap();
        let missing = state.path().join("missing.png");
        let missing = missing.to_str().unwrap();
        let error = body(compare(state.path(), missing, missing));
        assert_eq!(error.code, ErrorCode::BadRequest);
        assert!(error.message.contains("missing.png"), "{}", error.message);

        let state = tempfile::tempdir().unwrap();
        std::fs::write(state.path().join("captures"), []).unwrap();
        for result in [
            save(state.path(), &[]),
            compare(state.path(), missing, missing),
        ] {
            let error = body(result);
            assert_eq!(error.code, ErrorCode::Engine);
            assert!(error.message.contains("captures"), "{}", error.message);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_store_that_cannot_be_written_fails_a_comparison_like_a_save() {
        use std::os::unix::fs::PermissionsExt as _;
        let state = tempfile::tempdir().unwrap();
        // One black and one white pixel.
        let [before, after] = [
            ("before.png", "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=="),
            ("after.png", "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg=="),
        ]
        .map(|(name, png)| {
            let png = base64::engine::general_purpose::STANDARD.decode(png).unwrap();
            let path = state.path().join(name);
            std::fs::write(&path, &png).unwrap();
            (path.to_str().unwrap().to_owned(), png)
        });
        store(state.path()).unwrap();
        let captures = state.path().join("captures");
        std::fs::set_permissions(&captures, std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root writes there all the same.
        if std::fs::File::create(captures.join("probe")).is_ok() {
            return;
        }
        for result in [
            save(state.path(), &before.1),
            compare(state.path(), &before.0, &after.0),
        ] {
            let error = body(result);
            assert_eq!(error.code, ErrorCode::Engine);
            assert!(error.message.contains("captures"), "{}", error.message);
        }
    }
}
