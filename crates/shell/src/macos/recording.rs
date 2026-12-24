//! A clip belongs to this window. Only Save writes it to disk.
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use clast_browser_sdk::Area;
use gpui::{Image, ImageFormat, RenderImage, Task, img};

use super::*;
use crate::clip::Clip;

pub(super) struct Request {
    tab: Tab,
    watched: Option<String>,
    target: Option<(String, u64)>,
    stop: oneshot::Receiver<()>,
    progress: mpsc::Sender<Progress>,
}

enum Progress {
    Status(String),
    Preview(Vec<u8>),
    Done(Clip, String),
}

impl Request {
    pub(super) async fn start(
        mut self,
        endpoint: &Endpoint,
        session: &mut Session,
        done: mpsc::UnboundedSender<Tab>,
    ) {
        let local = self.watched.is_none();
        if local && let Err(error) = session.pause_annotation(&self.tab).await {
            let _ = self
                .progress
                .send(Progress::Done(Clip::default(), error.to_string()))
                .await;
            return;
        }
        let endpoint = endpoint.clone();
        let (_, token) = session.tabs.access();
        tokio::spawn(async move {
            let mut clip = Clip::default();
            let reason = tokio::select! {
                biased;
                _ = &mut self.stop => "Stopped".to_string(),
                result = record(&endpoint, &token, &self.tab, self.watched.as_deref(),
                    self.target, &self.progress, &mut clip) => result,
            };
            if local {
                let _ = done.send(self.tab);
            }
            let _ = self.progress.send(Progress::Done(clip, reason)).await;
        });
    }
}

async fn record(
    endpoint: &Endpoint,
    token: &str,
    tab: &Tab,
    watched: Option<&str>,
    target: Option<(String, u64)>,
    progress: &mpsc::Sender<Progress>,
    clip: &mut Clip,
) -> String {
    let connection = if watched.is_some() {
        endpoint.driver().await
    } else {
        Client::connect(&endpoint.socket, token).await
    };
    let Ok(mut client) = connection else {
        return "Browser connection lost".into();
    };
    let (reference, revision) = match (watched, target) {
        (Some(session), None) => match client.browser().pick_clip(session, tab).await {
            Ok(pick) => pick,
            Err(_) => {
                return "Pick cancelled or unavailable. Hand back control before picking.".into();
            }
        },
        (None, Some(pick)) => pick,
        _ => return "No recording target".into(),
    };
    let start = Instant::now();
    let mut timer = tokio::time::interval(Duration::from_millis(167));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if start.elapsed() >= Duration::from_secs(60) {
            return "Reached the one-minute limit".into();
        }
        let read = async {
            match watched {
                Some(session) => client.browser().clip_frame(session, tab, &reference).await,
                None => {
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

#[derive(Default)]
pub(super) struct Ui {
    picking: bool,
    preview: Option<Arc<RenderImage>>,
    status: String,
    stop: Option<oneshot::Sender<()>>,
    watched: bool,
    clip: Option<Arc<Clip>>,
    texture: Option<Arc<RenderImage>>,
    playback: Option<Task<()>>,
    saving: bool,
}

impl Ui {
    pub(super) fn status(&self) -> &str {
        &self.status
    }

    pub(super) fn recording_local(&self) -> bool {
        !self.watched && self.stop.is_some()
    }

    pub(super) fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
            self.status = "Finishing clip…".into();
        }
    }

    pub(super) fn stop_local(&mut self) {
        if !self.watched {
            self.stop();
        }
    }

    fn release(&mut self, window: &mut Window, cx: &mut Context<Shell>) {
        if let Some(texture) = self.texture.take() {
            cx.drop_image(texture, Some(window));
        }
    }
}

impl Shell {
    /// State observed by the native window tests after dispatching real input.
    #[doc(hidden)]
    pub fn clip_test_state(&self) -> (&str, usize, bool) {
        let ui = &self.recording;
        (
            &ui.status,
            ui.clip.as_ref().map_or(0, |clip| clip.len()),
            ui.texture.is_some(),
        )
    }

    pub(super) fn record_button(&self, tab: Tab, cx: &mut Context<Self>) -> Stateful<Div> {
        let text = self.toolbar_fits_text();
        let button = Button::new("record-element")
            .map(|button| {
                if text {
                    button.small().label("Record element")
                } else {
                    button
                        .ghost()
                        .size(theme::ui(sidebar::TOOLBAR_BUTTON))
                        .icon(IconName::Video)
                        .accessibility_label("Record element")
                }
            })
            .disabled(
                !self.can_act() || !self.recording.status.is_empty() || self.watched().is_some(),
            )
            .on_click(cx.listener(move |shell, _, _, cx| {
                let Some(PickerState::Picked {
                    reference,
                    revision,
                }) = shell.frame.notes().picker(&tab)
                else {
                    return;
                };
                let target = (reference.clone(), *revision);
                shell.begin_clip(tab.clone(), None, Some(target), cx);
            }));
        hinted(
            "record-element-hint",
            if text {
                "Private MOV or animated PNG · no audio · up to 60 seconds"
            } else {
                "Record element: private MOV or animated PNG · no audio · up to 60 seconds"
            },
            Place::Toolbar,
            button,
        )
    }

    pub(super) fn clip_picker(&self, watch: &Watching, cx: &mut Context<Self>) -> Stateful<Div> {
        let hint = if watch.driving {
            "Hand back control before picking"
        } else {
            "Pick an element to record privately for up to 60 seconds"
        };
        let button = Button::new("pick-clip")
            .ghost()
            .size(theme::ui(sidebar::TOOLBAR_BUTTON))
            .icon(IconName::Video)
            .accessibility_label("Pick element to record")
            .disabled(
                watch.driving || self.annotating_watched() || !self.recording.status.is_empty(),
            )
            .on_click(cx.listener(|shell, _, _, cx| {
                if let Some(watch) = &shell.watching {
                    shell.begin_clip(watch.tab.clone(), Some(watch.session.clone()), None, cx);
                }
            }));
        hinted("pick-clip-hint", hint, Place::Toolbar, button)
    }

    fn begin_clip(
        &mut self,
        tab: Tab,
        watched: Option<String>,
        target: Option<(String, u64)>,
        cx: &mut Context<Self>,
    ) {
        if !self.recording.status.is_empty() {
            return;
        }
        let (stop, receiver) = oneshot::channel();
        let (progress, mut events) = mpsc::channel(2);
        let remote = watched.is_some();
        let request = Request {
            tab,
            watched,
            target,
            progress,
            stop: receiver,
        };
        if !self.send(Command::Record(request), cx) {
            return;
        }
        self.recording = Ui {
            picking: remote,
            watched: remote,
            status: if remote {
                "Pick an element to start recording"
            } else {
                "Starting recording…"
            }
            .into(),
            stop: Some(stop),
            ..Ui::default()
        };
        let renderer = cx.svg_renderer();
        cx.spawn(async move |shell, cx| {
            while let Some(event) = events.recv().await {
                if let Progress::Preview(bytes) = event {
                    let renderer = renderer.clone();
                    let preview = cx
                        .background_executor()
                        .spawn(async move {
                            Image::from_bytes(ImageFormat::Png, bytes)
                                .to_image_data(renderer)
                                .ok()
                        })
                        .await;
                    if shell
                        .update(cx, |shell, cx| {
                            if let Some(old) =
                                std::mem::replace(&mut shell.recording.preview, preview)
                            {
                                cx.drop_image(old, None);
                            }
                            cx.notify();
                        })
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
                let finished = matches!(&event, Progress::Done(..));
                if shell
                    .update(cx, |shell, cx| {
                        let ui = &mut shell.recording;
                        match event {
                            Progress::Status(status) if ui.stop.is_some() => {
                                ui.picking = false;
                                ui.status = status;
                            }
                            Progress::Status(_) | Progress::Preview(_) => {}
                            Progress::Done(clip, reason) => {
                                if let Some(old) = ui.preview.take() {
                                    cx.drop_image(old, None);
                                }
                                ui.stop = None;
                                if clip.len() == 0 {
                                    shell.error = Some(format!("{reason} · no frames saved"));
                                    *ui = Ui::default();
                                } else {
                                    ui.status = format!(
                                        "{reason} · {} frames · MOV or PNG, no audio",
                                        clip.len()
                                    );
                                    ui.clip = Some(Arc::new(clip));
                                }
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                    || finished
                {
                    return;
                }
            }
            let _ = shell.update(cx, |shell, cx| {
                if let Some(old) = shell.recording.preview.take() {
                    cx.drop_image(old, None);
                }
                shell.recording = Ui::default();
                shell.error = Some("Recording interrupted by disconnect".into());
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clip_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ui = &self.recording;
        if ui.status.is_empty() {
            return None;
        }
        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .bg(cx.theme().muted)
            .text_sm()
            .child(div().flex_1().child(ui.status.clone()));
        if let Some(preview) = &ui.preview {
            bar = bar.child(
                img(preview.clone())
                    .w(theme::ui(88.))
                    .h(theme::ui(24.))
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        if ui.stop.is_some() {
            bar = bar
                .when(!ui.picking, |bar| {
                    bar.child(div().text_color(cx.theme().danger).child("● REC"))
                })
                .child(
                    Button::new("stop-clip")
                        .small()
                        .label(if ui.picking { "Cancel" } else { "Stop" })
                        .on_click(cx.listener(|shell, _, _, cx| {
                            shell.recording.stop();
                            cx.notify();
                        })),
                );
        }
        if let Some(texture) = &ui.texture {
            bar = bar.child(
                img(texture.clone())
                    .w(theme::ui(224.))
                    .h(theme::ui(128.))
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        if ui.clip.is_some() {
            bar = bar
                .child(
                    Button::new("play-clip")
                        .small()
                        .label("Play")
                        .on_click(cx.listener(|shell, _, window, cx| shell.play_clip(window, cx))),
                )
                .child(
                    Button::new("save-clip")
                        .small()
                        .primary()
                        .label("Save…")
                        .disabled(ui.saving)
                        .on_click(cx.listener(|shell, _, _, cx| shell.save_clip(cx))),
                )
                .child(
                    Button::new("discard-clip")
                        .small()
                        .label("Discard")
                        .disabled(ui.saving)
                        .on_click(cx.listener(|shell, _, window, cx| {
                            shell.recording.release(window, cx);
                            shell.recording = Ui::default();
                            cx.notify();
                        })),
                );
        }
        Some(bar.into_any_element())
    }

    fn play_clip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.recording.clip.clone() else {
            return;
        };
        let renderer = cx.svg_renderer();
        self.recording.playback = Some(cx.spawn_in(window, async move |shell, cx| {
            let start = Instant::now();
            let mut first = None;
            for (bytes, at) in clip.frames() {
                let due = at.saturating_sub(*first.get_or_insert(at));
                let image = Image::from_bytes(ImageFormat::Png, bytes.to_vec());
                let renderer = renderer.clone();
                let decoded = cx
                    .background_executor()
                    .spawn(async move { image.to_image_data(renderer).ok() })
                    .await;
                cx.background_executor()
                    .timer(due.saturating_sub(start.elapsed()))
                    .await;
                if cx
                    .update(|window, cx| {
                        shell.update(cx, |shell, cx| {
                            shell.recording.release(window, cx);
                            shell.recording.texture = decoded;
                            cx.notify();
                        })
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn save_clip(&mut self, cx: &mut Context<Self>) {
        let Some(clip) = self.recording.clip.clone() else {
            return;
        };
        let Some(home) = std::env::var_os("HOME") else {
            self.error = Some("Home folder unavailable".into());
            return;
        };
        let path = cx.prompt_for_new_path(Path::new(&home), Some("Element.mov"));
        self.recording.saving = true;
        cx.spawn(async move |shell, cx| {
            let result = match path.await {
                Ok(Ok(Some(path))) => Some(
                    cx.background_executor()
                        .spawn(async move { save(&path, &clip) })
                        .await,
                ),
                Ok(Ok(None)) => None,
                _ => Some(Err("Could not open Save dialog".into())),
            };
            let _ = shell.update(cx, |shell, cx| {
                shell.recording.saving = false;
                match result {
                    Some(Ok(())) => shell.recording.status = "Clip saved".into(),
                    Some(Err(reason)) => shell.error = Some(reason),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn save(path: &Path, clip: &Clip) -> Result<(), String> {
    let bytes = match path.extension().and_then(|ext| ext.to_str()) {
        Some("mov") => clast_browser_movie::png_movie(clip.frames(), Duration::from_millis(167))
            .map_err(|e| e.to_string())?,
        Some("png") => clip.finish()?,
        _ => return Err("Choose .mov for video or .png for an animated image".into()),
    };
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("Choose a new file name. {e}"))?;
    if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(format!("Could not save clip. {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn save_is_private_preserves_existing_files_and_keeps_the_clip_for_replay() {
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
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("demo.mov");
        save(&path, &clip).unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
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
