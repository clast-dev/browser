//! Records one element of a page for the window: samples it until the person
//! stops or the page ends it, and saves the clip where the person says.

use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_os::files::Private as _;
#[cfg(target_os = "macos")]
use clast_browser_sdk::{Area, Client};
use clast_browser_sdk::{Error, ErrorCode, LocalEndpoint, Tab};
use tokio::sync::{mpsc, oneshot};

use crate::clip::Clip;

/// How long the service has to get the request for a pick before the window
/// says that a click picks. Once it has the request, it arms the picker before
/// it lets a person take the tab, so the picker gets the click, not the page.
/// Nothing in the protocol says that the picker is armed.
const ARM_WITHIN: Duration = Duration::from_millis(100);

const SAMPLE_EVERY: Duration = Duration::from_millis(167);

pub(crate) enum Progress {
    /// The next click in the page picks the element.
    Armed,
    Status(String),
    Preview(Vec<u8>),
    /// The end: what was recorded, and why it ended.
    Done(Clip, String),
}

/// The task's side of a recording.
pub(crate) struct Recorder {
    stop: oneshot::Receiver<()>,
    progress: mpsc::Sender<Progress>,
}

/// The window's side of a recording. Dropping it ends the recording.
pub(crate) struct Feed {
    pub stop: oneshot::Sender<()>,
    pub progress: mpsc::Receiver<Progress>,
}

pub(crate) fn channel() -> (Recorder, Feed) {
    let (stop, stopped) = oneshot::channel();
    let (send, progress) = mpsc::channel(2);
    let recorder = Recorder {
        stop: stopped,
        progress: send,
    };
    (recorder, Feed { stop, progress })
}

impl Recorder {
    /// Ends a recording that could not start.
    #[cfg(target_os = "macos")]
    pub async fn refuse(self, reason: String) {
        let _ = self
            .progress
            .send(Progress::Done(Clip::default(), reason))
            .await;
    }

    /// Records the element in `tab` until the person stops it, or the page
    /// ends it. For a watched tab, `endpoint` is for its session alone.
    pub async fn run(mut self, endpoint: &LocalEndpoint, tab: &Tab, source: Source) {
        let mut clip = Clip::default();
        let reason = tokio::select! {
            biased;
            _ = &mut self.stop => "Stopped".to_string(),
            reason = record(endpoint, tab, source, &self.progress, &mut clip) => reason,
        };
        let _ = self.progress.send(Progress::Done(clip, reason)).await;
    }
}

/// Where the element is.
pub(crate) enum Source {
    /// In a watched tab of this session, once the person picks it.
    Watched(String),
    /// On the window's own page, already picked: the window's token for the
    /// session, the element's reference and the page's revision.
    #[cfg(target_os = "macos")]
    Own(String, String, u64),
}

/// Adds the element to the clip several times a second. Returns why it ended.
async fn record(
    endpoint: &LocalEndpoint,
    tab: &Tab,
    source: Source,
    progress: &mpsc::Sender<Progress>,
    clip: &mut Clip,
) -> String {
    let connection = match &source {
        Source::Watched(_) => endpoint.driver().await,
        #[cfg(target_os = "macos")]
        Source::Own(token, ..) => Client::connect(&endpoint.endpoint().socket, token).await,
    };
    let mut client = match connection {
        Ok(client) => client,
        Err(error) if error.code() == Some(ErrorCode::UnknownSession) => {
            return "The session ended".into();
        }
        Err(_) => return "Browser connection lost".into(),
    };
    let (reference, revision) = match &source {
        Source::Watched(session) => {
            let mut pick = std::pin::pin!(client.browser().pick_clip(session, tab));
            let picked = match tokio::time::timeout(ARM_WITHIN, &mut pick).await {
                Ok(picked) => picked,
                Err(_) => {
                    let _ = progress.send(Progress::Armed).await;
                    pick.await
                }
            };
            match picked {
                Ok(picked) => picked,
                Err(error) => {
                    return match error.code() {
                        Some(ErrorCode::Timeout) => "Nothing was picked in time",
                        Some(ErrorCode::UnderHumanControl) => "Hand back control before picking",
                        _ => "The pick ended",
                    }
                    .into();
                }
            }
        }
        #[cfg(target_os = "macos")]
        Source::Own(_, reference, revision) => (reference.clone(), *revision),
    };
    let start = Instant::now();
    let mut timer = tokio::time::interval(SAMPLE_EVERY);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if start.elapsed() >= Duration::from_secs(60) {
            return "Reached the one-minute limit".into();
        }
        let read = async {
            match &source {
                Source::Watched(session) => {
                    client.browser().clip_frame(session, tab, &reference).await
                }
                #[cfg(target_os = "macos")]
                Source::Own(..) => {
                    client
                        .screenshot_of(tab, Area::Recording(reference.clone()))
                        .await
                }
            }
        };
        let shot = match tokio::time::timeout(Duration::from_secs(3), read).await {
            Ok(Ok(shot)) if shot.revision == revision => shot,
            Ok(Ok(_)) => return "Page changed".into(),
            Ok(Err(Error::Service(e)))
                if e.code == ErrorCode::NotInteractable && e.message.ends_with("dragging") =>
            {
                let _ = progress.try_send(Progress::Status(
                    "Paused · release the pointer to resume".into(),
                ));
                continue;
            }
            Ok(Err(Error::Service(e)))
                if e.code == ErrorCode::NotInteractable
                    && (e.message.ends_with("offscreen") || e.message.ends_with("moving")) =>
            {
                let _ = progress.try_send(Progress::Status(
                    "Paused · bring the whole element into view".into(),
                ));
                continue;
            }
            Ok(Err(Error::Service(e))) if e.code == ErrorCode::Busy => {
                return "Tab busy · capture interrupted".into();
            }
            Err(_) => return "Capture timed out".into(),
            _ => return "Target lost or capture unavailable".into(),
        };
        let Some(element) = shot.element else {
            return "Target geometry unavailable".into();
        };
        if let Err(reason) = clip.push(&shot.png, element.pointer, start.elapsed()) {
            return reason;
        }
        let _ = progress.try_send(Progress::Status(format!(
            "Recording · {} s / 60 s",
            start.elapsed().as_secs()
        )));
        // Keep the selected region visible without queuing a second video.
        if clip.len() % 3 == 1
            && let Ok(slot) = progress.try_reserve()
        {
            slot.send(Progress::Preview(shot.png));
        }
    }
}

/// Writes the clip to a new file at `path`, as its extension says.
pub(crate) fn save(path: &Path, clip: &Clip) -> Result<(), String> {
    let bytes = match path.extension().and_then(|ext| ext.to_str()) {
        Some("mov") => clast_browser_movie::png_movie(clip.frames(), SAMPLE_EVERY)
            .map_err(|e| e.to_string())?,
        Some("png") => clip.finish()?,
        _ => return Err("Choose .mov for video or .png for an animated image".into()),
    };
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .private()
        .open(path)
        .map_err(|e| format!("Choose a new file name. {e}"))?;
    if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(format!("Could not save clip. {e}"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A clip of two frames.
    pub(crate) fn clip() -> Clip {
        let mut clip = Clip::default();
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 32, 24);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&[40; 32 * 24 * 3]).unwrap();
        writer.finish().unwrap();
        clip.push(&png, None, Duration::ZERO).unwrap();
        clip.push(&png, Some([12., 10., 1.]), Duration::from_millis(210))
            .unwrap();
        clip
    }

    #[test]
    fn save_is_private_preserves_existing_files_and_keeps_the_clip_for_replay() {
        let clip = clip();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("demo.mov");
        save(&path, &clip).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let movie = std::fs::read(&path).unwrap();
        assert_eq!(&movie[4..8], b"ftyp");
        assert!(movie.windows(4).any(|tag| tag == b"png "));
        let mut offset = 28;
        for (frame, _) in clip.frames() {
            assert_eq!(&movie[offset..offset + frame.len()], frame);
            offset += frame.len();
        }
        assert_eq!(&movie[offset + 4..offset + 8], b"moov");
        assert!(save(&path, &clip).is_err());
        assert_eq!(movie, std::fs::read(path).unwrap());
        assert!(save(&folder.path().join("demo.mp4"), &clip).is_err());
        save(&folder.path().join("demo.png"), &clip).unwrap();
        assert_eq!(clip.len(), 2);
    }
}
