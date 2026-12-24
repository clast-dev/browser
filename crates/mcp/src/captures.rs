use std::io::Read;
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
        .map_err(|e| coded(ErrorCode::BadRequest, e))?;
    let Some(diff) = diff else {
        return Ok(vec![text_item(result.to_string())]);
    };
    let mut items = vec![text_item(format!(
        "{result}\nfile: {}",
        diff.path.display()
    ))];
    if let Some(image) =
        inline_image(diff, result.total_pixels).map_err(|e| coded(ErrorCode::Engine, e))?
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
}
