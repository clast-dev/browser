use std::cell::Cell;

use clast_browser_engine::{
    Bounds, EngineError, Result, TabEvent, TabEventKind, TabId, picker_expression,
};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, Message, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};
use serde::Deserialize;
use tokio::sync::{broadcast, oneshot};

use crate::page;

const BINDING: &str = "clastPick";
const BRIDGE: &str = include_str!("picker_bridge.js");

#[derive(Clone, Copy)]
struct Active {
    id: u64,
    revision: u64,
}

pub(super) struct PickerState {
    tab: TabId,
    events: broadcast::WeakSender<TabEvent>,
    active: Cell<Option<Active>>,
}

#[derive(Deserialize)]
struct Report {
    id: u64,
    result: Outcome,
    reference: Option<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Outcome {
    Pick {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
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
            if let Ok(report) = serde_json::from_str(&body.to_string()) {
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
    ) -> Retained<Self> {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(PickerState {
            tab,
            events,
            active: Cell::new(None),
        });
        let bridge = BRIDGE.trim_end().trim_end_matches(';');
        let project = page::DOM.trim_end().trim_end_matches(';');
        let source = NSString::from_str(&format!(
            "({bridge})(({}), ({project}))",
            picker_expression(),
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
            picker
        }
    }

    pub(super) fn start(
        &self,
        view: &WKWebView,
        revision: u64,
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
        active.set(Some(Active { id, revision }));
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

    pub(super) fn cancel(&self, view: &WKWebView, reply: oneshot::Sender<Result<()>>) {
        let Some(active) = self.ivars().active.get() else {
            let _ = reply.send(Ok(()));
            return;
        };
        let picker = self.retain();
        page::evaluate_script(view, &cancel_script(active.id), move |result| {
            picker.cancel_id(active.id);
            let _ = reply.send(result.map(|_| ()));
        });
    }

    pub(super) fn invalidate(&self, view: &WKWebView) {
        if let Some(active) = self.ivars().active.get() {
            self.cancel_id(active.id);
            self.clear_overlay(view, active.id);
        }
    }

    pub(super) fn close(&self, view: &WKWebView) {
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
                },
                Some(reference),
            ) => {
                if reference == active.id {
                    page::remember(view, reference..reference + 1);
                }
                TabEventKind::Picked {
                    r#ref: format!("e{reference}"),
                    bounds: Bounds {
                        x,
                        y,
                        width,
                        height,
                    },
                    revision: active.revision,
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
