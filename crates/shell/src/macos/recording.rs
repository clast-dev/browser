//! Element recording in the Mac window: the buttons that start one, on the
//! window's own page or in a watched tab, and the shared bar.

use gpui::Subscription;

use super::*;
use crate::recording::{self, Recorder, Source};
use crate::ui::recording::{RecordingFailed, RecordingView};

pub(super) struct Request {
    tab: Tab,
    target: Target,
    recorder: Recorder,
}

enum Target {
    /// The element picked on the window's own page, and the page's revision.
    Own(String, u64),
    /// The one the person picks in the watched tab of this session.
    Watched(String),
}

impl Request {
    pub(super) async fn start(
        self,
        endpoint: &Endpoint,
        session: &mut Session,
        done: mpsc::UnboundedSender<Tab>,
    ) {
        let Self {
            tab,
            target,
            recorder,
        } = self;
        let (source, own) = match target {
            Target::Watched(session) => (Source::Watched(session), None),
            Target::Own(reference, revision) => {
                if let Err(error) = session.pause_annotation(&tab).await {
                    return recorder.refuse(error.to_string()).await;
                }
                let (_, token) = session.tabs.access();
                (Source::Own(token, reference, revision), Some(done))
            }
        };
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            recorder.run(&endpoint, &tab, source).await;
            if let Some(done) = own {
                let _ = done.send(tab);
            }
        });
    }
}

pub(super) struct RecordingUi {
    view: Entity<RecordingView>,
    /// It records a watched tab, not the window's own page.
    watched: bool,
    _subscriptions: [Subscription; 2],
}

impl RecordingUi {
    pub(super) fn new(cx: &mut Context<Shell>) -> Self {
        let view = cx.new(|_| RecordingView::default());
        let failed = cx.subscribe(&view, |shell, _, failed: &RecordingFailed, cx| {
            shell.error = Some(failed.0.clone());
            cx.notify();
        });
        // The toolbar's buttons follow it.
        let changed = cx.observe(&view, |_, _, cx| cx.notify());
        Self {
            view,
            watched: false,
            _subscriptions: [failed, changed],
        }
    }

    pub(super) fn is_open(&self, cx: &App) -> bool {
        self.view.read(cx).is_open()
    }

    pub(super) fn recording_local(&self, cx: &App) -> bool {
        !self.watched && self.view.read(cx).is_recording()
    }

    pub(super) fn stop(&self, cx: &mut App) {
        self.view.update(cx, RecordingView::stop);
    }

    pub(super) fn stop_local(&self, cx: &mut App) {
        if !self.watched {
            self.stop(cx);
        }
    }

    pub(super) fn bar(&self, cx: &App) -> Option<Entity<RecordingView>> {
        self.is_open(cx).then(|| self.view.clone())
    }
}

impl Shell {
    /// State observed by the native window tests after dispatching real input.
    #[doc(hidden)]
    pub fn clip_test_state<'a>(&self, cx: &'a App) -> (&'a str, usize, bool) {
        self.recording.view.read(cx).test_state()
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
            .disabled(!self.can_act() || self.recording.is_open(cx) || self.watched().is_some())
            .on_click(cx.listener(move |shell, _, _, cx| {
                let Some(PickerState::Picked {
                    reference,
                    revision,
                }) = shell.frame.notes().picker(&tab)
                else {
                    return;
                };
                let target = Target::Own(reference.clone(), *revision);
                shell.begin_clip(tab.clone(), target, cx);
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

    /// Whether the watched tab's browser can record: Firefox cannot, and a
    /// server's is not asked to.
    pub(super) fn records(&self, watch: &Watching, cx: &App) -> bool {
        let list = self.sessions.view.read(cx).list().unwrap_or_default();
        watch.server.is_none()
            && !list.iter().any(|session| {
                session.id == watch.session && session.engine.as_deref() == Some("firefox")
            })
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
            .disabled(watch.driving || self.annotating_watched() || self.recording.is_open(cx))
            .on_click(cx.listener(|shell, _, _, cx| {
                if let Some(watch) = &shell.watching {
                    let target = Target::Watched(watch.session.clone());
                    shell.begin_clip(watch.tab.clone(), target, cx);
                }
            }));
        hinted("pick-clip-hint", hint, Place::Toolbar, button)
    }

    fn begin_clip(&mut self, tab: Tab, target: Target, cx: &mut Context<Self>) {
        if self.recording.is_open(cx) {
            return;
        }
        let watched = matches!(target, Target::Watched(_));
        let (recorder, feed) = recording::channel();
        let request = Request {
            tab,
            target,
            recorder,
        };
        if !self.send(Command::Record(request), cx) {
            return;
        }
        self.recording.watched = watched;
        self.recording
            .view
            .update(cx, |view, cx| view.begin(watched, feed, cx));
    }
}
