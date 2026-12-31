//! Pointer input in a hosted tab (#817): the host maps points in an
//! element's frame to viewport points ([`wire::HostOp::Place`]) and sends one
//! native mouse event per call ([`wire::HostOp::Mouse`]). The gesture runs
//! here, so a caller that stops it (a takeover, a pick) stops it between two
//! events, and the button is released where the pointer was.

use clast_browser_engine::geometry::{Frame, SETTLE_TRIES, interpolate, refused};
use clast_browser_engine::{Capability, EngineError, PointFrame, Pointer, Refusal, Result, TabId};
use clast_browser_protocol as wire;
use wire::MouseEvent;

use crate::{HostedContext, Queued, unexpected};

/// The input path every refusal and result names.
pub(crate) const INPUT: &str = "native";

/// One [`wire::HostOp::Place`] answer.
struct Placed {
    points: Vec<[f64; 2]>,
    frame: Frame,
    revision: u64,
}

/// Queues cleanup ahead of later input when a gesture, release or key press
/// is dropped. Explicit holds use the host's last dispatched position.
pub(crate) struct Release<'a> {
    ctx: &'a HostedContext,
    tab: &'a TabId,
    cleanup: Option<Cleanup>,
}

pub(crate) enum Cleanup {
    Gesture([f64; 2]),
    Hold,
    /// The key a `key_down` may have left down.
    Key(String),
    /// Every held key.
    Keys,
}

impl<'a> Release<'a> {
    pub(crate) fn new(ctx: &'a HostedContext, tab: &'a TabId, cleanup: Cleanup) -> Self {
        Self {
            ctx,
            tab,
            cleanup: Some(cleanup),
        }
    }

    pub(crate) fn disarm(mut self) {
        self.cleanup = None;
    }
}

impl Drop for Release<'_> {
    fn drop(&mut self) {
        let op = match self.cleanup.take() {
            Some(Cleanup::Gesture(pressed)) => {
                let mut st = self.ctx.shared.lock();
                if st.host.as_ref().is_some_and(|host| host.pointer_hold) {
                    // Also ends an HTML drag, which an `Up` would drop.
                    wire::HostOp::ReleasePointer
                } else {
                    let written = st.tab(self.tab).ok().and_then(|t| t.pointer_at);
                    let [x, y] = written.unwrap_or(pressed);
                    mouse(MouseEvent::Up { x, y })
                }
            }
            Some(Cleanup::Hold) => wire::HostOp::ReleasePointer,
            Some(Cleanup::Key(key)) => wire::HostOp::KeyUp { key },
            Some(Cleanup::Keys) => wire::HostOp::ReleaseKeys,
            None => return,
        };
        self.ctx.release_soon(self.tab, op);
    }
}

fn mouse(event: MouseEvent) -> wire::HostOp {
    wire::HostOp::Mouse { event }
}

fn moved([x, y]: [f64; 2], held: bool) -> wire::HostOp {
    mouse(MouseEvent::Move { x, y, held })
}

pub(crate) fn reattached() -> EngineError {
    EngineError::StaleRevision("the host reattached during pointer input (input: native)".into())
}

impl HostedContext {
    /// Waits for a queued release, which `cleanup` repeats if it is dropped
    /// or fails.
    pub(crate) async fn wait_for_release(
        &self,
        tab: &TabId,
        queued: Queued,
        cleanup: Cleanup,
    ) -> Result<()> {
        let release = Release::new(self, tab, cleanup);
        self.wait(queued, None).await?;
        release.disarm();
        Ok(())
    }

    /// An `up` opened a dialog. One that opened before the release went out
    /// left the button down on a page that cannot see it go up yet.
    pub(crate) fn finish_up(&self, tab: &TabId) {
        let held = self
            .shared
            .lock()
            .tab(tab)
            .is_ok_and(|t| std::mem::take(&mut t.pointer_held));
        if held {
            self.release_soon(tab, wire::HostOp::ReleasePointer);
        }
    }

    /// [`clast_browser_engine::Context::pointer`] for a hosted tab.
    pub(crate) async fn point(
        &self,
        tab: &TabId,
        r: &str,
        pointer: &Pointer,
        frame: PointFrame,
    ) -> Result<()> {
        // The pin [`HostedContext::place`] sets ends with the gesture.
        struct Unpin<'a>(&'a HostedContext, &'a TabId);
        impl Drop for Unpin<'_> {
            fn drop(&mut self) {
                if let Ok(t) = self.0.shared.lock().tab(self.1) {
                    t.gesture_document = None;
                }
            }
        }
        let _unpin = Unpin(self, tab);
        self.lacks(Capability::Pointer)?;
        if matches!(pointer, Pointer::Down(_))
            && self
                .shared
                .lock()
                .host
                .as_ref()
                .is_some_and(|host| !host.pointer_hold)
        {
            return Err(EngineError::Unsupported(Capability::Pointer));
        }
        let points: Vec<[f64; 2]> = match pointer {
            Pointer::Click(p)
            | Pointer::Hover(p)
            | Pointer::Wheel(p, _)
            | Pointer::Down(p)
            | Pointer::Move(p)
            | Pointer::Up(p) => vec![*p],
            Pointer::Drag(path) if path.len() >= 2 => path.clone(),
            Pointer::Drag(_) => {
                return Err(EngineError::Engine("a drag needs two points".into()));
            }
            Pointer::ScrollIntoView => vec![],
        };
        // First, before any scroll or mapping: points read off an image of
        // another frame shape are refused as that. Checked again after the
        // scroll and after the hover move, which can resize the element too.
        let observed = frame.observed;
        let stale = |now: &Placed| {
            observed.is_some_and(|o| now.frame.observation(&tab.0, r, now.revision) != o)
        };
        let unobserved = |ran: &str| {
            refused(
                r,
                Refusal::GeometryChanged,
                format!(
                    "the element's frame no longer matches the observation the points \
                     were read from; {ran}"
                ),
                INPUT,
            )
        };
        if observed.is_some()
            && stale(
                &self
                    .place(tab, r, &[], frame, false)
                    .await
                    .map_err(EngineError::before_input)?,
            )
        {
            return Err(unobserved("no event was sent"));
        }
        let placed = self
            .place(tab, r, &points, frame, true)
            .await
            .map_err(EngineError::before_input)?;
        if stale(&placed) {
            return Err(unobserved("only the scroll ran, no pointer event was sent"));
        }
        if matches!(pointer, Pointer::ScrollIntoView) {
            return Ok(());
        }
        let first = placed.points[0];
        let held = self.shared.lock().tab(tab)?.pointer_held;
        if let Err(error) = self.input_call(tab, moved(first, held)).await {
            if held && matches!(error, EngineError::Interrupted(_)) {
                self.shared.lock().tab(tab)?.pointer_held = false;
            }
            return Err(error);
        }
        // The move ran: a host lost from here on leaves the gesture partly
        // done, which is no refusal (#812 "Host loss").
        let rest: Result<()> = async {
            match pointer {
                Pointer::Hover(_) | Pointer::Move(_) => return Ok(()),
                Pointer::Up(_) => {
                    let [x, y] = first;
                    let up = self.input_call(tab, mouse(MouseEvent::Up { x, y })).await;
                    // A release whose handler opened a dialog ran too.
                    if matches!(
                        up,
                        Ok(_) | Err(EngineError::Interrupted(_) | EngineError::DialogOpened(_))
                    ) {
                        self.shared.lock().tab(tab)?.pointer_held = false;
                    }
                    return up.map(drop);
                }
                _ => {}
            }
            let placed = self.settle(tab, r, &points, frame, first).await?;
            if stale(&placed) {
                return Err(unobserved("only the move ran, nothing was pressed"));
            }
            let [x, y] = placed.points[0];
            match pointer {
                Pointer::Wheel(_, [delta_x, delta_y]) => {
                    let wheel = MouseEvent::Wheel {
                        x,
                        y,
                        delta_x: *delta_x,
                        delta_y: *delta_y,
                    };
                    self.input_call(tab, mouse(wheel)).await.map(drop)
                }
                Pointer::Click(_) | Pointer::Down(_) => {
                    let release = Release {
                        ctx: self,
                        tab,
                        cleanup: Some(Cleanup::Gesture([x, y])),
                    };
                    let press = self
                        .input_call(tab, mouse(MouseEvent::Down { x, y }))
                        .await?;
                    if matches!(pointer, Pointer::Down(_)) {
                        let mut st = self.shared.lock();
                        let tab = st.tab(tab)?;
                        if tab.ref_epoch != press.epoch {
                            return Err(reattached());
                        }
                        tab.pointer_held = true;
                        release.disarm();
                        return Ok(());
                    }
                    // Armed until the release is through: one dropped before it
                    // left is taken back, and the guard queues another.
                    let up = self.input_call(tab, mouse(MouseEvent::Up { x, y })).await;
                    if up.is_ok() {
                        release.disarm();
                    }
                    up.map(drop)
                }
                Pointer::Drag(_) => self.drag(tab, r, frame, placed).await,
                _ => Ok(()),
            }
        }
        .await;
        rest.map_err(|e| match e {
            EngineError::HostUnavailable(why) => EngineError::OutcomeUnknown(format!(
                "{why}; an earlier event of this gesture reached the page"
            )),
            // The dialog refused this event, not the gesture.
            EngineError::DialogOpen(dialog) => EngineError::DialogOpened(dialog),
            e => e,
        })
    }

    /// The pointer moved to `hovered`, which may have changed the page (a
    /// hover style that lifts the element): maps the points again and
    /// follows the element until the first one holds still under the
    /// pointer. A point it can no longer reach is refused; the move ran.
    async fn settle(
        &self,
        tab: &TabId,
        r: &str,
        points: &[[f64; 2]],
        frame: PointFrame,
        mut hovered: [f64; 2],
    ) -> Result<Placed> {
        let changed = |detail: String| {
            refused(
                r,
                Refusal::GeometryChanged,
                format!("after the pointer moved there, {detail}; only the move ran"),
                INPUT,
            )
        };
        let suffix = format!(" (input: {INPUT})");
        for _ in 0..SETTLE_TRIES {
            let placed = match self.place(tab, r, points, frame, false).await {
                Err(EngineError::PointRefused(_, _, detail)) => {
                    return Err(changed(detail.trim_end_matches(&suffix).to_owned()));
                }
                placed => placed?,
            };
            let now = placed.points[0];
            if (now[0] - hovered[0]).hypot(now[1] - hovered[1]) <= 0.5 {
                return Ok(placed);
            }
            self.input_call(tab, moved(now, false)).await?;
            hovered = now;
        }
        Err(changed(format!(
            "the element kept moving under it ({SETTLE_TRIES} tries)"
        )))
    }

    /// Presses at the first placed point, moves along the path in short
    /// steps and releases at its end. Every point was mapped with one
    /// reading of the element; before each move it must still hold. A
    /// navigation to another document stops the drag.
    async fn drag(&self, tab: &TabId, r: &str, frame: PointFrame, placed: Placed) -> Result<()> {
        let navigated = || {
            EngineError::Interrupted(format!(
                "the page navigated to another document during the drag; it stopped after \
                 the event in flight and the button was released where the pointer was. \
                 Take a new snapshot before retrying (input: {INPUT})"
            ))
        };
        let [x, y] = placed.points[0];
        let release = Release {
            ctx: self,
            tab,
            cleanup: Some(Cleanup::Gesture([x, y])),
        };
        let changed = |detail: &str| {
            refused(
                r,
                Refusal::GeometryChanged,
                format!("{detail} during the drag; the button was released"),
                INPUT,
            )
        };
        let suffix = format!(" (input: {INPUT})");
        self.input_call(tab, mouse(MouseEvent::Down { x, y }))
            .await?;
        let mut last = [x, y];
        for p in interpolate(&placed.points) {
            let now = match self.place(tab, r, &[], frame, false).await {
                // The refs, and so the element, belong to the old document.
                Err(EngineError::StaleRef(_)) => return Err(navigated()),
                // The press ran, so this is no refusal before any event.
                Err(EngineError::PointRefused(_, _, detail)) => {
                    return Err(changed(detail.trim_end_matches(&suffix)));
                }
                now => now?,
            };
            if now.frame.changed_from(&placed.frame) {
                return Err(changed("the element moved, resized or changed shape"));
            }
            match self.input_call(tab, moved(p, true)).await {
                Err(EngineError::StaleRevision(_)) => return Err(navigated()),
                moved => moved?,
            };
            last = p;
        }
        let [x, y] = last;
        // Armed until the release is through, as for a click.
        let up = self.input_call(tab, mouse(MouseEvent::Up { x, y })).await;
        if up.is_ok() {
            release.disarm();
        }
        up.map(drop)
    }

    /// One [`wire::HostOp::Place`] of `points` in the element behind `r`.
    async fn place(
        &self,
        tab: &TabId,
        r: &str,
        points: &[[f64; 2]],
        frame: PointFrame,
        scroll: bool,
    ) -> Result<Placed> {
        let op = wire::HostOp::Place {
            r#ref: r.to_owned(),
            points: points.to_vec(),
            border: frame.border,
            frac: frame.frac,
            scroll,
        };
        let answer = self.input_call(tab, op).await?;
        // The gesture's mouse events go to the document this answered from.
        let mut st = self.shared.lock();
        let t = st.tab(tab)?;
        if answer.epoch != t.ref_epoch {
            return Err(reattached());
        }
        t.gesture_document = Some((answer.epoch, answer.revision.saturating_sub(t.base)));
        match answer.result {
            wire::HostResult::Placed {
                points: placed,
                rect,
                style,
            } if placed.len() == points.len() => Ok(Placed {
                points: placed,
                frame: Frame { rect, style },
                revision: answer.revision,
            }),
            other => Err(unexpected(&other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use clast_browser_engine::{Area, Context, HeldKey};

    use super::*;
    use crate::{HostSession, Timing, ref_suffix};

    fn result(r: wire::HostResult) -> wire::HostOutcome {
        wire::HostOutcome::Result(r)
    }

    fn error(code: wire::ErrorCode, message: &str) -> wire::HostOutcome {
        wire::HostOutcome::Error(wire::ErrorBody {
            code,
            message: message.into(),
        })
    }

    /// A context whose host declares `pointer`, with one open tab and the
    /// scoped ref of element `e1` in it.
    async fn with_tab() -> (Arc<HostedContext>, HostSession, TabId, String) {
        with_tab_on(&["open", "pointer", "pointer_hold", "screenshot"]).await
    }

    async fn with_tab_on(declared: &[&str]) -> (Arc<HostedContext>, HostSession, TabId, String) {
        let ctx = Arc::new(HostedContext::new(Timing::default()));
        let declared: Vec<_> = declared.iter().map(|&c| c.into()).collect();
        let mut session = ctx.attach("webkit", &declared).unwrap();
        let opening = tokio::spawn({
            let ctx = ctx.clone();
            async move { ctx.open_tab(Some("http://a/")).await }
        });
        let call = session.next_call().await.unwrap();
        session.reply(call.id, 1, result(wire::HostResult::Done));
        let tab = opening.await.unwrap().unwrap();
        let r = {
            let mut st = ctx.shared.lock();
            let t = st.tab(&tab).unwrap();
            format!("e1{}", ref_suffix(t.ref_epoch, t.revision))
        };
        (ctx, session, tab, r)
    }

    fn placed(points: Vec<[f64; 2]>) -> wire::HostOutcome {
        result(wire::HostResult::Placed {
            points,
            rect: [10.0, 10.0, 100.0, 100.0],
            style: "0px".into(),
        })
    }

    /// Answers the next call with `outcome` and returns what it asked.
    async fn answer(session: &mut HostSession, outcome: wire::HostOutcome) -> wire::HostOp {
        let call = tokio::time::timeout(Duration::from_secs(5), session.next_call())
            .await
            .expect("a call")
            .expect("a live host");
        // Written as the host's writer does, so the call counts as sent.
        drop(call.begin().expect("a call still wanted"));
        session.reply(call.id, 1, outcome);
        call.call
    }

    fn done() -> wire::HostOutcome {
        result(wire::HostResult::Done)
    }

    #[tokio::test]
    async fn a_resized_screenshot_frame_refuses_pointer_before_any_mouse_event() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let screenshot = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move { ctx.screenshot(&tab, &Area::Element(r)).await }
        });
        let rect = [10.0, 10.0, 120.0, 100.0];
        let style = "0px".to_owned();
        let content = [0.0, 0.0, 120.0, 100.0];
        let op = answer(
            &mut session,
            result(wire::HostResult::Screenshot {
                png_base64: "QUJD".into(),
                element: Some(wire::HostElementShot {
                    pointer: None,
                    rect,
                    style: style.clone(),
                    content,
                }),
                geometry: Some(wire::CaptureGeometry {
                    viewport: [800.0, 600.0],
                    crop: rect,
                    scale: 1.0,
                }),
            }),
        )
        .await;
        assert_eq!(
            op,
            wire::HostOp::Screenshot {
                area: wire::Area::Element("e1".into())
            }
        );
        let shot = screenshot.await.unwrap().unwrap();
        let observation = Frame { rect, style }.observation(&tab.0, &r, shot.revision);
        assert_eq!(shot.png, b"ABC");
        assert_eq!(
            shot.geometry,
            Some(clast_browser_engine::CaptureGeometry {
                viewport: [800.0, 600.0],
                crop: rect,
                scale: 1.0,
            }),
        );
        assert_eq!(
            shot.element,
            Some(clast_browser_engine::ElementShot {
                pointer: None,
                scale: 1.0,
                content,
                observation
            })
        );
        let click = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                let frame = PointFrame {
                    observed: Some(observation),
                    ..PointFrame::default()
                };
                ctx.pointer(&tab, &r, &Pointer::Click([20.0, 20.0]), frame)
                    .await
            }
        });
        let op = answer(&mut session, placed(vec![])).await;
        assert!(
            matches!(op, wire::HostOp::Place { points, scroll: false, .. } if points.is_empty())
        );
        assert!(matches!(
            click.await.unwrap(),
            Err(EngineError::PointRefused(_, Refusal::GeometryChanged, detail))
                if detail.contains("no event was sent") && detail.contains("input: native")
        ));
        let next = tokio::time::timeout(Duration::from_millis(50), session.next_call()).await;
        assert!(next.is_err(), "no mouse event is queued");
    }

    #[tokio::test]
    async fn a_click_places_its_point_then_moves_presses_and_releases_there() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let frame = PointFrame {
            frac: true,
            ..PointFrame::default()
        };
        let click = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Click([0.5, 0.5]), frame)
                    .await
            }
        });
        let first = answer(&mut session, placed(vec![[60.0, 60.0]])).await;
        assert_eq!(
            first,
            wire::HostOp::Place {
                r#ref: "e1".into(),
                points: vec![[0.5, 0.5]],
                border: false,
                frac: true,
                scroll: true,
            }
        );
        let moved = answer(&mut session, done()).await;
        assert_eq!(
            moved,
            wire::HostOp::Mouse {
                event: MouseEvent::Move {
                    x: 60.0,
                    y: 60.0,
                    held: false
                }
            }
        );
        // Placed again after the move, without a scroll: still there.
        let settled = answer(&mut session, placed(vec![[60.0, 60.0]])).await;
        assert!(matches!(settled, wire::HostOp::Place { scroll: false, .. }));
        let down = answer(&mut session, done()).await;
        assert!(matches!(
            down,
            wire::HostOp::Mouse {
                event: MouseEvent::Down { x: 60.0, y: 60.0 }
            }
        ));
        let up = answer(&mut session, done()).await;
        assert!(matches!(
            up,
            wire::HostOp::Mouse {
                event: MouseEvent::Up { x: 60.0, y: 60.0 }
            }
        ));
        click.await.unwrap().unwrap();
        assert_eq!(ctx.input_path(), "native");
    }

    #[tokio::test]
    async fn a_refused_point_names_its_cause_and_sends_no_event() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let click = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Click([1.0, 1.0]), PointFrame::default())
                    .await
            }
        });
        let message = "div#cover covers the point (input: native)";
        answer(&mut session, error(wire::ErrorCode::Covered, message)).await;
        match click.await.unwrap() {
            Err(EngineError::PointRefused(subject, Refusal::Covered, m)) => {
                assert_eq!(subject, r);
                assert_eq!(m, message);
            }
            other => panic!("{other:?}"),
        }
        let next = tokio::time::timeout(Duration::from_millis(50), session.next_call()).await;
        assert!(next.is_err(), "no event after a refusal: {next:?}");
    }

    /// Runs a drag of `[[0, 0], [16, 0]]` up to its press and first move.
    async fn drag_to_first_move(
        ctx: &Arc<HostedContext>,
        session: &mut HostSession,
        tab: &TabId,
        r: &str,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let drag = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.to_owned());
            async move {
                let path = Pointer::Drag(vec![[0.0, 0.0], [16.0, 0.0]]);
                ctx.pointer(&tab, &r, &path, PointFrame::default()).await
            }
        });
        let points = vec![[10.0, 10.0], [26.0, 10.0]];
        answer(session, placed(points.clone())).await; // place, scrolled
        answer(session, done()).await; // move there
        answer(session, placed(points)).await; // settled
        answer(session, done()).await; // press
        answer(session, placed(vec![])).await; // frame still holds
        drag
    }

    /// The host knows where its pointer is, and ends an HTML drag there
    /// without the drop an `Up` would be.
    #[tokio::test]
    async fn a_drag_dropped_part_way_is_let_go_by_the_host() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        // The first step's move is in flight: the release comes after it.
        let step = session.next_call().await.unwrap();
        assert_eq!(step.call, moved([18.0, 10.0], true));
        let writing = step.begin().unwrap();
        drag.abort();
        let _ = drag.await;
        drop(writing);
        session.reply(step.id, 1, done());
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
    }

    /// The host let the button go: the next press is not a second one.
    #[tokio::test]
    async fn an_interrupted_up_ends_the_hold() {
        let (ctx, mut session, tab, r) = with_tab().await;
        hold_at(&ctx, &mut session, &tab, &r).await;
        let up = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Up([80.0, 70.0]), PointFrame::default())
                    .await
            }
        });
        answer(&mut session, placed(vec![[90.0, 80.0]])).await;
        answer(&mut session, done()).await; // the held move
        let gone = error(wire::ErrorCode::Interrupted, "its drag ended");
        answer(&mut session, gone).await;
        assert!(matches!(
            up.await.unwrap(),
            Err(EngineError::Interrupted(_))
        ));
        assert!(!ctx.shared.lock().tab(&tab).unwrap().pointer_held);
    }

    fn alert() -> wire::HostEvent {
        wire::HostEvent::DialogOpened {
            dialog: wire::HostDialog {
                kind: wire::DialogKind::Alert,
                message: "Stop".into(),
                default_prompt: None,
                url: None,
                id: None,
            },
        }
    }

    /// The person may answer before the host's reply is in: the `up` still
    /// opened that dialog, and the button goes up at once.
    #[tokio::test]
    async fn an_up_whose_dialog_is_already_answered_ends_the_hold() {
        let (ctx, mut session, tab, r) = with_tab().await;
        hold_at(&ctx, &mut session, &tab, &r).await;
        let up = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Up([80.0, 70.0]), PointFrame::default())
                    .await
            }
        });
        answer(&mut session, placed(vec![[90.0, 80.0]])).await;
        let step = session.next_call().await.unwrap();
        assert_eq!(step.call, moved([90.0, 80.0], true));
        drop(step.begin().unwrap());
        session.event(&tab.0, alert());
        session.event(&tab.0, wire::HostEvent::DialogClosed);
        let open = error(wire::ErrorCode::DialogOpen, "an alert is open");
        session.reply(step.id, 1, open);
        assert!(matches!(
            up.await.unwrap(),
            Err(EngineError::DialogOpened(_))
        ));
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
        assert!(!ctx.shared.lock().tab(&tab).unwrap().pointer_held);
    }

    #[tokio::test]
    async fn a_drag_stopped_by_its_own_dialog_is_let_go_after_the_answer() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        let step = session.next_call().await.unwrap();
        drop(step.begin().unwrap());
        session.event(&tab.0, alert());
        let open = error(wire::ErrorCode::DialogOpen, "an alert is open");
        session.reply(step.id, 1, open);
        assert!(matches!(
            drag.await.unwrap(),
            Err(EngineError::DialogOpened(_))
        ));
        let early = tokio::time::timeout(Duration::from_millis(50), session.next_call()).await;
        assert!(early.is_err(), "the blocked page would miss it: {early:?}");
        session.event(&tab.0, wire::HostEvent::DialogClosed);
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
    }

    #[tokio::test]
    async fn without_pointer_hold_a_drag_dropped_part_way_releases_where_the_pointer_was() {
        let (ctx, mut session, tab, r) = with_tab_on(&["open", "pointer"]).await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        // The first step's move is in flight: the caller stops the drag.
        let step = session.next_call().await.unwrap();
        assert!(matches!(
            step.call,
            wire::HostOp::Mouse {
                event: MouseEvent::Move { held: true, .. }
            }
        ));
        let writing = step.begin().unwrap();
        drag.abort();
        let _ = drag.await;
        drop(writing);
        session.reply(step.id, 1, done());
        let release = answer(&mut session, done()).await;
        assert_eq!(
            release,
            wire::HostOp::Mouse {
                event: MouseEvent::Up { x: 18.0, y: 10.0 }
            },
            "released where the move in flight went"
        );
    }

    #[tokio::test]
    async fn without_pointer_hold_a_drag_dropped_before_its_move_left_releases_where_it_pressed() {
        let (ctx, mut session, tab, r) = with_tab_on(&["open", "pointer"]).await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        // The first step's move is queued, not yet written: it is taken back.
        let step = session.next_call().await.unwrap();
        drag.abort();
        let _ = drag.await;
        assert!(step.begin().is_none(), "a cancelled move is not written");
        let release = answer(&mut session, done()).await;
        assert_eq!(
            release,
            wire::HostOp::Mouse {
                event: MouseEvent::Up { x: 10.0, y: 10.0 }
            },
            "released at the press, the last point the page saw"
        );
    }

    #[tokio::test]
    async fn a_point_refused_after_the_press_is_a_geometry_change() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        // The press turned the element: the next placement refuses it.
        answer(&mut session, done()).await; // first step's move
        answer(
            &mut session,
            error(wire::ErrorCode::Transformed, "the element is rotated"),
        )
        .await;
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
        match drag.await.unwrap() {
            Err(EngineError::PointRefused(_, Refusal::GeometryChanged, m)) => {
                assert!(m.contains("button was released"), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// The host refuses the second move for a dialog: the press and the
    /// first move ran, so the drag as a whole was not refused.
    #[tokio::test]
    async fn a_dialog_that_refuses_a_later_event_ends_a_gesture_that_ran() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        answer(&mut session, done()).await;
        answer(&mut session, placed(vec![])).await;
        let step = session.next_call().await.unwrap();
        assert!(step.begin().is_some());
        let dialog = wire::HostDialog {
            kind: wire::DialogKind::Alert,
            message: "hi".into(),
            default_prompt: None,
            url: None,
            id: None,
        };
        session.event(&tab.0, wire::HostEvent::DialogOpened { dialog });
        let refused = error(wire::ErrorCode::DialogOpen, "open");
        session.answer(step.id, 1, true, refused);
        let ended = drag.await.unwrap();
        assert!(
            matches!(ended, Err(EngineError::DialogOpened(_))),
            "{ended:?}"
        );
    }

    #[tokio::test]
    async fn a_drag_whose_page_navigates_is_interrupted_and_released() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let drag = drag_to_first_move(&ctx, &mut session, &tab, &r).await;
        answer(
            &mut session,
            error(wire::ErrorCode::StaleRevision, "the page changed"),
        )
        .await;
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
        match drag.await.unwrap() {
            Err(EngineError::Interrupted(m)) => assert!(m.contains("input: native"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_click_cancelled_before_its_release_left_releases_again() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let click = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Click([1.0, 1.0]), PointFrame::default())
                    .await
            }
        });
        answer(&mut session, placed(vec![[11.0, 11.0]])).await;
        answer(&mut session, done()).await; // move
        answer(&mut session, placed(vec![[11.0, 11.0]])).await;
        answer(&mut session, done()).await; // press
        // The release is queued; the caller goes before the host takes it.
        tokio::time::sleep(Duration::from_millis(20)).await;
        click.abort();
        let _ = click.await;
        let release = answer(&mut session, done()).await;
        assert_eq!(release, wire::HostOp::ReleasePointer);
    }

    #[tokio::test]
    async fn a_press_goes_to_the_document_its_point_was_placed_in() {
        let (ctx, mut session, tab, r) = with_tab().await;
        let click = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(&tab, &r, &Pointer::Click([1.0, 1.0]), PointFrame::default())
                    .await
            }
        });
        answer(&mut session, placed(vec![[11.0, 11.0]])).await;
        answer(&mut session, done()).await; // move
        let settle = session.next_call().await.unwrap();
        session.reply(settle.id, 1, placed(vec![[11.0, 11.0]]));
        // A new document is reported before the press is queued.
        session.event(
            &tab.0,
            wire::HostEvent::Committed {
                url: "http://b/".into(),
                revision_hint: 2,
                can_go_back: true,
                can_go_forward: false,
                initiator: None,
            },
        );
        let press = session.next_call().await.unwrap();
        assert!(matches!(
            press.call,
            wire::HostOp::Mouse {
                event: MouseEvent::Down { .. }
            }
        ));
        assert_eq!(press.revision, Some(1), "pinned to the placed document");
        click.abort();
    }

    async fn hold_at(ctx: &Arc<HostedContext>, session: &mut HostSession, tab: &TabId, r: &str) {
        let mut down = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.to_owned());
            async move {
                ctx.pointer(
                    &tab,
                    &r,
                    &Pointer::Down([20.0, 30.0]),
                    PointFrame::default(),
                )
                .await
            }
        });
        tokio::select! {
            call = session.next_call() => {
                let call = call.unwrap();
                assert!(matches!(call.call, wire::HostOp::Place { .. }));
                drop(call.begin().unwrap());
                session.reply(call.id, 1, placed(vec![[30.0, 40.0]]));
            }
            result = &mut down => panic!("down returned before placing its point: {result:?}"),
        }
        assert_eq!(answer(session, done()).await, moved([30.0, 40.0], false));
        answer(session, placed(vec![[30.0, 40.0]])).await;
        assert_eq!(
            answer(session, done()).await,
            mouse(MouseEvent::Down { x: 30.0, y: 40.0 })
        );
        down.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_held_move_goes_straight_to_its_point_and_cleanup_releases() {
        let (ctx, mut session, tab, r) = with_tab().await;
        hold_at(&ctx, &mut session, &tab, &r).await;

        let drag = tokio::spawn({
            let (ctx, tab, r) = (ctx.clone(), tab.clone(), r.clone());
            async move {
                ctx.pointer(
                    &tab,
                    &r,
                    &Pointer::Move([80.0, 70.0]),
                    PointFrame::default(),
                )
                .await
            }
        });
        answer(&mut session, placed(vec![[90.0, 80.0]])).await;
        assert_eq!(
            answer(&mut session, done()).await,
            moved([90.0, 80.0], true)
        );
        drag.await.unwrap().unwrap();

        let release = tokio::spawn(async move { ctx.release_keys(&tab).await });
        let call = session.next_call().await.unwrap();
        assert_eq!(call.call, wire::HostOp::ReleasePointer);
        assert_eq!(call.revision, None);
        drop(call.begin().unwrap());
        session.reply(call.id, 1, done());
        release.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn held_keys_are_released_after_the_button_and_a_failed_press_is_undone() {
        let caps = ["open", "pointer", "pointer_hold", "key_hold"];
        let (ctx, mut session, tab, r) = with_tab_on(&caps).await;
        let shift = HeldKey::parse("Shift", 0).unwrap();
        let down = tokio::spawn({
            let (ctx, tab, shift) = (ctx.clone(), tab.clone(), shift.clone());
            async move { ctx.key_down(&tab, &shift).await }
        });
        assert_eq!(
            answer(&mut session, done()).await,
            wire::HostOp::KeyDown {
                key: "Shift".into()
            }
        );
        down.await.unwrap().unwrap();
        hold_at(&ctx, &mut session, &tab, &r).await;

        let release = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), tab.clone());
            async move { ctx.release_keys(&tab).await }
        });
        assert_eq!(
            answer(&mut session, done()).await,
            wire::HostOp::ReleasePointer
        );
        assert_eq!(
            answer(&mut session, done()).await,
            wire::HostOp::ReleaseKeys
        );
        release.await.unwrap().unwrap();
        // Confirmed released: nothing more is sent.
        ctx.release_keys(&tab).await.unwrap();

        let failing = tokio::spawn({
            let (ctx, tab) = (ctx.clone(), tab.clone());
            async move { ctx.key_down(&tab, &shift).await }
        });
        let failed = wire::HostOutcome::Error(wire::ErrorBody {
            code: wire::ErrorCode::Engine,
            message: "no key event".into(),
        });
        answer(&mut session, failed).await;
        failing.await.unwrap().unwrap_err();
        assert_eq!(
            answer(&mut session, done()).await,
            wire::HostOp::KeyUp {
                key: "Shift".into()
            }
        );

        // A replacement host releases before it reopens.
        drop(session);
        let declared: Vec<_> = caps.iter().map(|&c| c.into()).collect();
        let mut replacement = ctx.attach("webkit", &declared).unwrap();
        assert_eq!(
            replacement.next_call().await.unwrap().call,
            wire::HostOp::ReleaseKeys
        );
    }

    #[tokio::test]
    async fn a_replacement_host_gets_release_before_reopen_even_if_cleanup_ran_offline() {
        let (ctx, mut session, tab, r) = with_tab().await;
        hold_at(&ctx, &mut session, &tab, &r).await;
        drop(session);
        let _ = ctx.release_keys(&tab).await;

        let mut replacement = ctx
            .attach(
                "webkit",
                &["open".into(), "pointer".into(), "pointer_hold".into()],
            )
            .unwrap();
        let call = replacement.next_call().await.unwrap();
        assert_eq!(call.call, wire::HostOp::ReleasePointer);
        assert_eq!(call.revision, None);
        drop(call.begin().unwrap());
        replacement.reply(call.id, 0, done());
        assert!(matches!(
            answer(&mut replacement, done()).await,
            wire::HostOp::OpenTab { .. }
        ));
        assert!(ctx.shared.lock().tab(&tab).is_ok(), "cleanup kept the tab");
    }

    #[tokio::test]
    async fn a_move_placed_by_a_lost_host_cannot_run_on_the_replacement() {
        let (ctx, mut session, tab, r) = with_tab().await;
        hold_at(&ctx, &mut session, &tab, &r).await;
        let moving = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                ctx.pointer(
                    &tab,
                    &r,
                    &Pointer::Move([80.0, 70.0]),
                    PointFrame::default(),
                )
                .await
            }
        });
        assert!(matches!(
            answer(&mut session, placed(vec![[90.0, 80.0]])).await,
            wire::HostOp::Place { .. }
        ));
        drop(session);
        let mut replacement = ctx
            .attach(
                "webkit",
                &["open".into(), "pointer".into(), "pointer_hold".into()],
            )
            .unwrap();
        assert_eq!(
            answer(&mut replacement, done()).await,
            wire::HostOp::ReleasePointer
        );
        assert!(matches!(
            answer(&mut replacement, done()).await,
            wire::HostOp::OpenTab { .. }
        ));
        assert!(matches!(
            moving.await.unwrap(),
            Err(EngineError::StaleRevision(_))
        ));
    }
}
