use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
};

use clast_browser_engine::{
    Bounds, EngineError, MAX_ANCHOR, MarkerPlacement, MarkerTarget, PickedRefs, Result, TabEvent,
    TabEventKind, TabId, anchor_expression, picker_expression,
};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, Message, define_class, msg_send};
use objc2_app_kit::{NSEvent, NSEventModifierFlags};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};
use serde::Deserialize;
use tokio::sync::{broadcast, oneshot};

use crate::passwords::PasswordHandler;
use crate::{kept, markers::Markers, page};

const BINDING: &str = "clastPick";
const MARKERS_BINDING: &str = "clastMarkers";
const BRIDGE: &str = include_str!("picker_bridge.js");

#[derive(Clone, Copy)]
struct Active {
    id: u64,
    revision: u64,
    /// The anchor shows passwords.
    reveals: bool,
}

pub(super) struct PickerState {
    tab: TabId,
    events: broadcast::WeakSender<TabEvent>,
    active: Cell<Option<Active>>,
    /// The person's buttons that are down for a pick, each with its pick. It
    /// has none for a later press of the click that ended one.
    pressed: RefCell<Vec<(isize, Option<u64>)>>,
    keys: RefCell<HashSet<u16>>,
    /// The newest press was such a one.
    took: Cell<bool>,
    picked: RefCell<PickedRefs>,
    markers: Markers,
    passwords: Retained<PasswordHandler>,
}

#[derive(Deserialize)]
struct Report {
    id: u64,
    result: Outcome,
    reference: Option<u64>,
    #[serde(default)]
    anchor: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Outcome {
    Pick {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        #[serde(default)]
        extend: bool,
        #[serde(default)]
        in_row: bool,
    },
    Cancel,
}

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = PickerState]
    pub(super) struct Picker;

    unsafe impl NSObjectProtocol for Picker {}

    unsafe impl WKScriptMessageHandler for Picker {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message and its frame, body and view belong to WebKit
            // and are accessed during this main-thread callback.
            let (frame, body, view) =
                unsafe { (message.frameInfo(), message.body(), message.webView()) };
            // SAFETY: frame is retained from the message on the AppKit thread.
            if !unsafe { frame.isMainFrame() } {
                return;
            }
            let (Some(body), Some(view)) = (body.downcast_ref::<NSString>(), view) else {
                return;
            };
            // SAFETY: the message name belongs to this main-thread callback.
            if unsafe { message.name() }.to_string() == MARKERS_BINDING {
                if self.ivars().markers.update(&view, &body.to_string()) {
                    self.emit(TabEventKind::NoteAnchorLost);
                }
            } else if let Ok(report) = serde_json::from_str(&body.to_string()) {
                self.report(&view, report);
            }
        }
    }
);

impl Picker {
    pub(super) fn install(
        config: &WKWebViewConfiguration,
        tab: TabId,
        events: broadcast::WeakSender<TabEvent>,
        passwords: Retained<PasswordHandler>,
    ) -> Retained<Self> {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(PickerState {
            tab,
            events,
            active: Cell::new(None),
            pressed: RefCell::default(),
            keys: RefCell::default(),
            took: Cell::default(),
            picked: RefCell::default(),
            markers: Markers::default(),
            passwords,
        });
        let bridge = BRIDGE.trim_end().trim_end_matches(';');
        let project = page::DOM.trim_end().trim_end_matches(';');
        let source = NSString::from_str(&format!(
            "({bridge})(({}), ({project}), ({}))",
            picker_expression(),
            anchor_expression(),
        ));
        // SAFETY: the configuration is being built on the AppKit thread.
        // Register only in the client world, and inject only in the main frame.
        unsafe {
            let picker: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::defaultClientWorld(mtm);
            let controller = config.userContentController();
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                WKUserScript::alloc(mtm),
                &source,
                WKUserScriptInjectionTime::AtDocumentStart,
                true,
                &world,
            );
            controller.addUserScript(&script);
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*picker),
                &world,
                &NSString::from_str(BINDING),
            );
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*picker),
                &world,
                &NSString::from_str(MARKERS_BINDING),
            );
            picker
        }
    }

    pub(super) fn start(
        &self,
        view: &WKWebView,
        revision: u64,
        reveals: bool,
        reply: oneshot::Sender<Result<()>>,
    ) {
        let active = &self.ivars().active;
        if active.get().is_some() {
            let _ = reply.send(Err(EngineError::Busy("tab is picking".into())));
            return;
        }
        let id = match page::reserve_refs(1) {
            Ok(id) => id,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        active.set(Some(Active {
            id,
            revision,
            reveals,
        }));
        let picker = self.retain();
        let weak_view = Weak::new(view);
        page::evaluate_script(view, &format!("__clastPicker.start({id})"), move |result| {
            let failed = result.is_err();
            let abandoned = reply.send(result.map(|_| ())).is_err();
            if (failed || abandoned || !picker.matches(id))
                && let Some(view) = weak_view.load()
            {
                picker.clear_overlay(&view, id);
            }
            if failed {
                picker.take(id);
            }
        });
    }

    /// Takes a button the person presses while a pick runs: neither the page
    /// nor a page in one of its frames hears of the press. With `again`, it
    /// belongs to the click before, which may have ended the pick.
    pub(super) fn takes_press(&self, button: isize, again: bool) -> bool {
        let state = self.ivars();
        let pick = state.active.get().map(|active| active.id);
        let taken = pick.is_some() || again && state.took.get();
        state.took.set(taken);
        let mut pressed = state.pressed.borrow_mut();
        pressed.retain(|(down, _)| *down != button);
        if taken {
            pressed.push((button, pick));
        }
        taken
    }

    pub(super) fn has_press(&self, button: isize) -> bool {
        let pressed = self.ivars().pressed.borrow();
        pressed.iter().any(|(down, _)| *down == button)
    }

    /// Takes the release of such a press, with the pick it was for.
    pub(super) fn takes_release(&self, button: isize) -> Option<Option<u64>> {
        let mut pressed = self.ivars().pressed.borrow_mut();
        let at = pressed.iter().position(|(down, _)| *down == button)?;
        Some(pressed.remove(at).1)
    }

    /// Has pick `id` pick what is at the viewport point, unless it is over.
    pub(super) fn pick(&self, view: &WKWebView, id: u64, [x, y]: [f64; 2], extend: bool) {
        if self.matches(id) {
            let script =
                format!("globalThis.__clastPicker?.pick({id}, {x}, {y}, {extend}) ?? 'ok'");
            page::evaluate_script(view, &script, |_| {});
        }
    }

    pub(super) fn key_down(&self, view: &WKWebView, event: &NSEvent) -> bool {
        let state = self.ivars();
        let mut keys = state.keys.borrow_mut();
        let code = event.keyCode();
        // Held arrows walk on. What the pick ended with is over.
        let walks = state.active.get().is_some() && (123..=126).contains(&code);
        if event.isARepeat() && keys.contains(&code) && !walks {
            return true;
        }
        keys.remove(&code);
        let Some(active) = state.active.get() else {
            return false;
        };
        let flags = event.modifierFlags();
        if flags.intersects(
            NSEventModifierFlags::Command
                | NSEventModifierFlags::Control
                | NSEventModifierFlags::Option,
        ) {
            return false;
        }
        let name = match code {
            36 | 76 => "Enter",
            123 => "ArrowLeft",
            124 => "ArrowRight",
            125 => "ArrowDown",
            126 => "ArrowUp",
            _ => return false,
        };
        // SAFETY: the live WebKit view implements NSTextInputClient on the main thread.
        let composing: bool = unsafe { msg_send![view, hasMarkedText] };
        if composing {
            return false;
        }
        keys.insert(code);
        let id = active.id;
        let extend = flags.contains(NSEventModifierFlags::Shift);
        let script = format!("globalThis.__clastPicker?.key({id}, '{name}', {extend}) ?? 'ok'");
        page::evaluate_script(view, &script, |_| {});
        true
    }

    pub(super) fn key_up(&self, event: &NSEvent) -> bool {
        self.ivars().keys.borrow_mut().remove(&event.keyCode())
    }

    pub(super) fn invalidate(&self, view: &WKWebView) {
        self.ivars().picked.borrow_mut().clear();
        self.end(view);
    }

    /// Ends the pick now, if one runs. The page takes its overlay away when it
    /// can.
    pub(super) fn end(&self, view: &WKWebView) -> bool {
        let Some(active) = self.ivars().active.get() else {
            return false;
        };
        self.cancel_id(active.id);
        self.clear_overlay(view, active.id);
        true
    }

    pub(super) fn has_picked_ref(&self, reference: &str, revision: u64) -> bool {
        self.ivars().picked.borrow().contains(revision, reference)
    }

    pub(super) fn picked_anchor(&self, reference: &str, revision: u64) -> Option<String> {
        self.ivars().picked.borrow().anchor(revision, reference)
    }

    pub(super) fn observe_outline(&self, observer: std::rc::Weak<dyn Fn([f64; 4])>) {
        self.ivars().markers.observer.replace(Some(observer));
    }

    pub(super) fn clear_markers(&self) {
        self.ivars().markers.clear();
    }

    /// Takes the badges away now, and has the page stop following their
    /// elements when it can.
    pub(super) fn remove_markers(&self, view: &WKWebView) {
        let markers = &self.ivars().markers;
        markers.clear();
        markers.replace(view, &[], |_, _, _| {});
    }

    pub(super) fn set_markers(
        &self,
        view: &WKWebView,
        markers: &[MarkerTarget],
        reply: oneshot::Sender<Result<MarkerPlacement>>,
    ) {
        let picker = self.retain();
        self.ivars()
            .markers
            .replace(view, markers, move |view, generation, result| {
                let markers = &picker.ivars().markers;
                let result = match result {
                    Ok(report) => markers.apply(view, report),
                    Err(error) => {
                        // The page already stopped following the old set.
                        if let Some(generation) = generation {
                            markers.discard(generation);
                        }
                        Err(error)
                    }
                };
                let _ = reply.send(result);
            });
    }

    pub(super) fn close(&self, view: &WKWebView) {
        self.clear_markers();
        if let Some(active) = self.ivars().active.take() {
            self.clear_overlay(view, active.id);
        }
    }

    fn clear_overlay(&self, view: &WKWebView, id: u64) {
        let picker = self.retain();
        page::evaluate_script(view, &cancel_script(id), move |_| picker.cancel_id(id));
    }

    fn matches(&self, id: u64) -> bool {
        self.ivars()
            .active
            .get()
            .is_some_and(|active| active.id == id)
    }

    fn take(&self, id: u64) -> Option<Active> {
        if self.matches(id) {
            return self.ivars().active.take();
        }
        None
    }

    fn cancel_id(&self, id: u64) {
        if self.take(id).is_some() {
            self.emit(TabEventKind::PickCancelled);
        }
    }

    fn report(&self, view: &WKWebView, report: Report) {
        let Some(active) = self.take(report.id) else {
            return;
        };
        let kind = match (report.result, report.reference) {
            (
                Outcome::Pick {
                    x,
                    y,
                    width,
                    height,
                    extend,
                    in_row,
                },
                Some(reference),
            ) => {
                if reference == active.id {
                    page::remember(view, reference..reference + 1);
                }
                let r#ref = format!("e{reference}");
                let anchor = report.anchor.filter(|a| a.len() <= MAX_ANCHOR).map(|dom| {
                    if active.reveals {
                        return dom;
                    }
                    let held = self.ivars().passwords.held().values();
                    // SAFETY: the view belongs to this main-thread callback.
                    let url = unsafe { view.URL() }.and_then(|url| url.absoluteString());
                    kept::anchor(&held, &url.map_or_else(String::new, |u| u.to_string()), dom)
                });
                self.ivars().picked.borrow_mut().record(
                    active.revision,
                    r#ref.clone(),
                    anchor.clone(),
                );
                TabEventKind::Picked {
                    r#ref,
                    bounds: Bounds {
                        x,
                        y,
                        width,
                        height,
                    },
                    revision: active.revision,
                    anchor,
                    extend,
                    in_row,
                }
            }
            _ => TabEventKind::PickCancelled,
        };
        self.emit(kind);
    }

    fn emit(&self, kind: TabEventKind) {
        if let Some(events) = self.ivars().events.upgrade() {
            let _ = events.send(TabEvent {
                tab: self.ivars().tab.clone(),
                kind,
            });
        }
    }
}

fn cancel_script(id: u64) -> String {
    format!("globalThis.__clastPicker?.cancel({id}) ?? 'ok'")
}
