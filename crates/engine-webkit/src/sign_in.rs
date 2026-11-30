//! A person's sign-in on a page (#102), for the app to offer saving the
//! login, and login forms the app can fill with a saved one. A script in a
//! content world of its own reports the submitted password and the username
//! before it; the report stays in this process, on
//! [`WebKitContext::logins`](crate::WebKitContext::logins), and never
//! reaches the service or its agents. [`fill_login`] puts a saved login
//! into the page from that same world.

use std::fmt;

use clast_browser_engine::{Result, TabId};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSDictionary, NSString};
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};
use serde::Deserialize;
use tokio::sync::broadcast;

const BINDING: &str = "clastSignIn";
const BRIDGE: &str = include_str!("sign_in_bridge.js");

/// A password a person submitted. Its `Debug` output hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(..)")
    }
}

/// A sign-in the person submitted in a tab's top frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignIn {
    /// The frame's origin, such as `https://example.com:443`.
    pub origin: String,
    /// Empty when the form had no username before the password.
    pub username: String,
    pub password: Password,
    /// The page's address when the person submitted. A failed sign-in
    /// usually leaves the tab there; a successful one moves on.
    pub page: String,
}

/// A login form shown in a tab's top frame, which the app may offer to
/// fill with a saved login for its origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginForm {
    /// The frame's origin, as in [`SignIn::origin`].
    pub origin: String,
    /// The page's address when the form showed or went away.
    pub page: String,
    /// False once the form went away, as after a single-page app signed in.
    pub shown: bool,
}

/// What a tab's sign-in script reports to the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginEvent {
    SignedIn(SignIn),
    /// A login form showed or went away.
    Form(LoginForm),
}

/// What [`fill_login`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filled {
    Filled,
    /// The page is on another origin now; nothing was filled.
    OtherSite,
    /// The page shows no login form any more.
    NoForm,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum Report {
    SignIn {
        username: String,
        password: String,
        page: String,
    },
    Form {
        page: String,
        shown: bool,
    },
}

pub(super) struct SignInState {
    tab: TabId,
    logins: broadcast::WeakSender<(TabId, LoginEvent)>,
}

define_class!(
    // SAFETY: NSObject permits subclassing and WebKit delivers script
    // messages to this view's handler on the AppKit main thread.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SignInState]
    pub(super) struct SignInHandler;

    unsafe impl NSObjectProtocol for SignInHandler {}

    unsafe impl WKScriptMessageHandler for SignInHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message, its frame and the frame's origin belong to
            // WebKit and are read during this main-thread callback.
            let (frame, body) = unsafe { (message.frameInfo(), message.body()) };
            // SAFETY: as above.
            if !unsafe { frame.isMainFrame() } {
                return;
            }
            let Some(body) = body.downcast_ref::<NSString>() else {
                return;
            };
            let Ok(report) = serde_json::from_str::<Report>(&body.to_string()) else {
                return;
            };
            // SAFETY: as above.
            let origin = unsafe {
                let origin = frame.securityOrigin();
                origin_text(
                    &origin.protocol().to_string(),
                    &origin.host().to_string(),
                    origin.port(),
                )
            };
            let event = match report {
                Report::SignIn {
                    username,
                    password,
                    page,
                } => LoginEvent::SignedIn(SignIn {
                    origin,
                    username,
                    password: Password(password),
                    page,
                }),
                Report::Form { page, shown } => LoginEvent::Form(LoginForm {
                    origin,
                    page,
                    shown,
                }),
            };
            if let Some(logins) = self.ivars().logins.upgrade() {
                let _ = logins.send((self.ivars().tab.clone(), event));
            }
        }
    }
);

impl SignInHandler {
    /// Report sign-ins and login forms in the view built from `config` to
    /// `logins`.
    pub(super) fn install(
        config: &WKWebViewConfiguration,
        tab: TabId,
        logins: broadcast::WeakSender<(TabId, LoginEvent)>,
    ) {
        let mtm = config.mtm();
        let this = Self::alloc(mtm).set_ivars(SignInState { tab, logins });
        // SAFETY: the configuration is being built on the AppKit thread. The
        // script and its handler live in a world of their own, in the main
        // frame only; the controller retains the handler.
        unsafe {
            let handler: Retained<Self> = msg_send![super(this), init];
            let world = WKContentWorld::worldWithName(&NSString::from_str(BINDING), mtm);
            let controller = config.userContentController();
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                WKUserScript::alloc(mtm),
                &NSString::from_str(BRIDGE),
                WKUserScriptInjectionTime::AtDocumentStart,
                true,
                &world,
            );
            controller.addUserScript(&script);
            controller.addScriptMessageHandler_contentWorld_name(
                ProtocolObject::from_ref(&*handler),
                &world,
                &NSString::from_str(BINDING),
            );
        }
    }
}

/// Fill a saved login into the login form of `view`'s top frame, if the
/// frame is still on `origin` (as [`LoginForm::origin`] gives it). Call it
/// only for a login the person chose: the page sees the password.
pub fn fill_login(
    view: &WKWebView,
    origin: &str,
    username: &str,
    password: &str,
    finish: impl FnOnce(Result<Filled>) + 'static,
) {
    let keys = ["origin", "username", "password"].map(NSString::from_str);
    let values = [origin, username, password].map(NSString::from_str);
    let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    let values: Vec<&AnyObject> = values.iter().map(|value| value.as_ref()).collect();
    let arguments = NSDictionary::from_slices(&keys, &values);
    let body = NSString::from_str("return clastFillLogin(origin, username, password);");
    let callback = crate::page::script_callback(move |result| {
        finish(result.and_then(|outcome| match outcome.as_str() {
            "filled" => Ok(Filled::Filled),
            "other-site" => Ok(Filled::OtherSite),
            "no-form" => Ok(Filled::NoForm),
            other => Err(crate::page::engine(format!(
                "unexpected fill result {other}"
            ))),
        }));
    });
    // SAFETY: main-thread objects and a block WebKit copies. The function
    // runs in the bridge's own world, in the main frame, with the login as
    // arguments rather than script text.
    unsafe {
        let world = WKContentWorld::worldWithName(&NSString::from_str(BINDING), view.mtm());
        view.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
            &body,
            Some(&arguments),
            None,
            &world,
            Some(&callback),
        );
    }
}

/// `protocol://host:port`; WebKit gives port 0 for the scheme's default.
fn origin_text(protocol: &str, host: &str, port: isize) -> String {
    if port == 0 {
        format!("{protocol}://{host}")
    } else {
        format!("{protocol}://{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_port_is_left_out() {
        assert_eq!(
            origin_text("https", "example.com", 0),
            "https://example.com"
        );
        assert_eq!(
            origin_text("http", "localhost", 5173),
            "http://localhost:5173"
        );
    }

    #[test]
    fn debug_output_hides_the_password() {
        let sign_in = SignIn {
            origin: "https://example.com".into(),
            username: "ada".into(),
            password: Password("hunter2".into()),
            page: "https://example.com/login".into(),
        };
        assert!(!format!("{sign_in:?}").contains("hunter2"));
    }
}
