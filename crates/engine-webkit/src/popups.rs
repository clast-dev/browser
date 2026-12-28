//! Hears of the windows a page's scripts were refused.
//!
//! WebKit's popup blocker refuses a window that no click or key press opens
//! without a word to the app. Its switch would pass them all on, but then a
//! form a script submits to a new window ends the page's own navigation
//! before the app can refuse the window. So the blocker stays on, and a
//! script wraps the page's `window.open` to see which calls got no window. A
//! link or form that a script follows without a click stays unheard.

use std::cell::OnceCell;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSString, NSUUID};
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebViewConfiguration,
};

use crate::dialog::DialogDelegate;

const BINDING: &str = "clastPopup";
const BRIDGE: &str = include_str!("popup_bridge.js");

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = OnceCell<Weak<DialogDelegate>>]
    pub(super) struct PopupHandler;

    unsafe impl NSObjectProtocol for PopupHandler {}

    unsafe impl WKScriptMessageHandler for PopupHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message's body belongs to WebKit and is read during
            // this main-thread callback.
            let body = unsafe { message.body() };
            let dialogs = self.ivars().get().and_then(Weak::load);
            let (Some(told), Some(dialogs)) = (body.downcast_ref::<NSString>(), dialogs) else {
                return;
            };
            match told.to_string().as_str() {
                "call" => dialogs.open_called(),
                "none" => dialogs.open_returned_none(),
                _ => {}
            }
        }
    }
);

impl PopupHandler {
    /// Hears of `window.open` in every frame of the view built from `config`.
    pub(super) fn install(config: &WKWebViewConfiguration) -> Retained<Self> {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(OnceCell::new());
        let bridge = BRIDGE.trim_end().trim_end_matches(';');
        let channel = NSUUID::new().UUIDString();
        // SAFETY: the configuration is being built on the AppKit thread. The
        // handler exists only in the bridge's own world; the controller
        // retains it.
        unsafe {
            let handler: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::worldWithName(&NSString::from_str(BINDING), mtm);
            let controller = config.userContentController();
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &world,
                &NSString::from_str(BINDING),
            );
            for (in_page, world) in [(false, world), (true, WKContentWorld::pageWorld(mtm))] {
                let source = format!("({bridge})({in_page}, '{channel}');");
                let script =
                    WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                        WKUserScript::alloc(mtm),
                        &NSString::from_str(&source),
                        WKUserScriptInjectionTime::AtDocumentStart,
                        false,
                        &world,
                    );
                controller.addUserScript(&script);
            }
            handler
        }
    }

    /// Tells `dialogs`, which decides about the windows WebKit asks for.
    pub(super) fn report_to(&self, dialogs: &Retained<DialogDelegate>) {
        let _ = self.ivars().set(Weak::from_retained(dialogs));
    }
}
