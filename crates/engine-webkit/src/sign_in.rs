//! A person's sign-in on a page (#102), for the app to offer saving the
//! login, and login forms the app can fill with a saved one. A script in a
//! content world of its own reports the submitted password and the username
//! before it; the report stays in this process, on
//! [`WebKitContext::logins`](crate::WebKitContext::logins), and never
//! reaches the service or its agents. [`fill_login`] puts a saved login
//! into the page from that same world.

use std::cell::RefCell;
use std::fmt;
use std::time::{Duration, Instant};

use clast_browser_engine::{LoginField, Result, TabId};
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

/// The saved logins an agent's fill reads, kept by the app (its Keychain).
/// `origin` is a page's origin, such as `https://example.com`. The engine
/// asks for a password only at the moment it fills it into the page.
pub trait SavedLogins: Send + Sync + 'static {
    /// The usernames saved for `origin`, sorted.
    fn usernames(&self, origin: &str) -> Vec<String>;
    /// The registrable domain of `origin`.
    fn site(&self, origin: &str) -> String;
    /// The password saved for `username` on `origin`.
    fn password(&self, origin: &str, username: &str) -> Option<String>;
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
    /// An agent's input on this engine typed the password, not the person
    /// (#149).
    pub by_agent: bool,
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
    /// A password field still shows, usable or not. A sign-in that keeps
    /// its address has finished once none does (#149).
    pub password_field: bool,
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
        agent: bool,
    },
    Form {
        page: String,
        shown: bool,
        password: bool,
    },
    /// The username of a two-step sign-in's first step.
    Identifier { username: String },
}

/// How long a two-step sign-in's username waits for its password step.
const FIRST_STEP_KEPT: Duration = Duration::from_secs(10 * 60);

pub(super) struct SignInState {
    tab: TabId,
    logins: broadcast::WeakSender<(TabId, LoginEvent)>,
    /// The tab's last first step (#149). It stays in this process, as the
    /// sign-in does.
    first_step: RefCell<Option<FirstStep>>,
}

/// The username a person typed on a two-step sign-in's first step.
struct FirstStep {
    origin: String,
    username: String,
    at: Instant,
    /// The password page that used it, once one did.
    used_on: Option<String>,
}

impl SignInState {
    /// The username for a sign-in on `origin`'s `page` whose form had none:
    /// the first step's on the same origin, if recent. It serves one
    /// password page, retries there included, and no later sign-in.
    fn first_step_username(&self, origin: &str, page: &str) -> Option<String> {
        let mut first_step = self.first_step.borrow_mut();
        let step = first_step.as_mut().filter(|step| {
            step.origin == origin
                && step.at.elapsed() < FIRST_STEP_KEPT
                && step.used_on.as_deref().is_none_or(|used| used == page)
        })?;
        step.used_on = Some(page.to_owned());
        Some(step.username.clone())
    }

    /// Forget the first step once its flow is over: a sign-in names an
    /// account itself, or the tab left the password page that used it.
    /// A password page that hides its form while it checks keeps it, so a
    /// retry there still names the account.
    fn end_first_step(&self, page: &str, named: bool) {
        let mut first_step = self.first_step.borrow_mut();
        let over = first_step
            .as_ref()
            .is_some_and(|step| named || step.used_on.as_deref().is_some_and(|used| used != page));
        if over {
            *first_step = None;
        }
    }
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
            let state = self.ivars();
            let event = match report {
                Report::SignIn {
                    username,
                    password,
                    page,
                    agent,
                } => LoginEvent::SignedIn(SignIn {
                    by_agent: agent,
                    username: if username.is_empty() {
                        state
                            .first_step_username(&origin, &page)
                            .unwrap_or_default()
                    } else {
                        state.end_first_step(&page, true);
                        username
                    },
                    origin,
                    password: Password(password),
                    page,
                }),
                Report::Form {
                    page,
                    shown,
                    password,
                } => {
                    state.end_first_step(&page, false);
                    LoginEvent::Form(LoginForm {
                        origin,
                        page,
                        shown,
                        password_field: password,
                    })
                }
                Report::Identifier { username } => {
                    *state.first_step.borrow_mut() = Some(FirstStep {
                        origin,
                        username,
                        at: Instant::now(),
                        used_on: None,
                    });
                    return;
                }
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
        let this = Self::alloc(mtm).set_ivars(SignInState {
            tab,
            logins,
            first_step: RefCell::new(None),
        });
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

/// Calls `function` in the bridge's world, in the main frame, with
/// `arguments` as values rather than script text; the script's string
/// result goes to `finish`.
fn call_bridge(
    view: &WKWebView,
    function: &str,
    arguments: &[(&str, &str)],
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let keys: Vec<Retained<NSString>> = arguments
        .iter()
        .map(|(k, _)| NSString::from_str(k))
        .collect();
    let values: Vec<Retained<NSString>> = arguments
        .iter()
        .map(|(_, v)| NSString::from_str(v))
        .collect();
    let keys: Vec<&NSString> = keys.iter().map(|key| &**key).collect();
    let values: Vec<&AnyObject> = values.iter().map(|value| value.as_ref()).collect();
    let arguments = NSDictionary::from_slices(&keys, &values);
    let body = NSString::from_str(&format!("return {function};"));
    let callback = crate::page::script_callback(finish);
    // SAFETY: main-thread objects and a block WebKit copies. The function
    // runs in the bridge's own world with its arguments as values.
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
    call_bridge(
        view,
        "clastFillLogin(origin, username, password)",
        &[
            ("origin", origin),
            ("username", username),
            ("password", password),
        ],
        move |result| {
            finish(result.and_then(|outcome| match outcome.as_str() {
                "filled" => Ok(Filled::Filled),
                "other-site" => Ok(Filled::OtherSite),
                "no-form" => Ok(Filled::NoForm),
                other => Err(crate::page::engine(format!(
                    "unexpected fill result {other}"
                ))),
            }));
        },
    );
}

/// Marks the start (`acting`) or end of an agent's text input in `view`:
/// a password typed meanwhile is the agent's, and the app offers nothing
/// to save for it (#149).
pub(crate) fn mark_agent_input(
    view: &WKWebView,
    acting: bool,
    finish: impl FnOnce(Result<String>) + 'static,
) {
    let acting = if acting { "true" } else { "false" };
    call_bridge(
        view,
        "clastAgentInput(acting)",
        &[("acting", acting)],
        finish,
    );
}

/// The first step of binding a password field for an agent's fill: the
/// bridge listens for one event named with a nonce only it and the caller
/// know, and answers the nonce, which then names the binding.
pub(crate) fn arm_bind(view: &WKWebView, finish: impl FnOnce(Result<String>) + 'static) {
    call_bridge(view, "clastArmBind()", &[], finish);
}

#[derive(Deserialize)]
struct BoundField {
    origin: String,
    field: String,
}

/// The last step of binding: the origin of the document the bridge took the
/// field in under `binding` and the kind of field it is, or `None` when it
/// took none (the field is gone, or the origin is opaque).
pub(crate) fn bound_field(
    view: &WKWebView,
    binding: &str,
    finish: impl FnOnce(Result<Option<(String, LoginField)>>) + 'static,
) {
    call_bridge(
        view,
        "clastBound(binding)",
        &[("binding", binding)],
        move |result| {
            finish(result.and_then(|json| {
                if json.is_empty() {
                    return Ok(None);
                }
                let bound: BoundField = serde_json::from_str(&json).map_err(|e| {
                    crate::page::engine(format!("unexpected bound field {json}: {e}"))
                })?;
                let field = match bound.field.as_str() {
                    "password" => LoginField::Password,
                    "username" => LoginField::Username,
                    other => {
                        return Err(crate::page::engine(format!(
                            "unexpected field kind {other}"
                        )));
                    }
                };
                Ok(Some((bound.origin, field)))
            }));
        },
    );
}

/// Fill the field bound under `binding` and drop the binding: the login's
/// password into a password field (with the username into the form's
/// username field), only the username into a username field, whose call
/// carries an empty `password`. The password goes to the page in this call
/// and nowhere else. Answers whether it filled: the field is the same one,
/// still connected, of the bound kind, in a document on `origin`.
pub(crate) fn fill_bound(
    view: &WKWebView,
    (binding, origin): (&str, &str),
    (username, password): (&str, &str),
    finish: impl FnOnce(Result<bool>) + 'static,
) {
    call_bridge(
        view,
        "clastFillBound(binding, origin, username, password)",
        &[
            ("binding", binding),
            ("origin", origin),
            ("username", username),
            ("password", password),
        ],
        move |result| {
            finish(result.and_then(|outcome| match outcome.as_str() {
                "filled" => Ok(true),
                "stale" => Ok(false),
                other => Err(crate::page::engine(format!(
                    "unexpected fill result {other}"
                ))),
            }));
        },
    );
}

/// `protocol://host:port`; WebKit gives port 0 for the scheme's default.
pub(crate) fn origin_text(protocol: &str, host: &str, port: isize) -> String {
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
            by_agent: false,
        };
        assert!(!format!("{sign_in:?}").contains("hunter2"));
    }
}
