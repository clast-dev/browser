//! System notifications through UNUserNotificationCenter (#11). The
//! center needs a bundle id, so a development build reports itself as
//! unavailable and the window shows banners instead.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction,
    UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions,
    UNNotificationDefaultActionIdentifier, UNNotificationPresentationOptions,
    UNNotificationRequest, UNNotificationResponse, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use tokio::sync::mpsc;

use crate::alerts::{About, Alert, Permission};

/// The category of a join request's notification, and its actions.
const JOIN: &str = "join";
const ALLOW: &str = "allow";
const DENY: &str = "deny";

pub(super) enum NotifyEvent {
    Permission(Permission),
    /// The person clicked the notification with this [`Alert::id`].
    Clicked(String),
    /// The person chose Allow or Deny in the join request's notification.
    Answered {
        id: String,
        allow: bool,
    },
}

/// What choosing `action` in notification `id` asks for; dismissing it
/// answers nothing.
fn response(id: String, action: &str, default: &str) -> Option<NotifyEvent> {
    match action {
        ALLOW => Some(NotifyEvent::Answered { id, allow: true }),
        DENY => Some(NotifyEvent::Answered { id, allow: false }),
        _ if action == default => Some(NotifyEvent::Clicked(id)),
        _ => None,
    }
}

struct Ivars {
    events: mpsc::UnboundedSender<NotifyEvent>,
}

define_class!(
    // SAFETY: NSObject permits subclassing. The center calls its delegate
    // on any thread; the ivars are only a channel sender.
    #[unsafe(super(NSObject))]
    #[name = "ClastBrowserNotificationDelegate"]
    #[ivars = Ivars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Shows the banner while the app is in front too.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion: &block2::DynBlock<dyn Fn()>,
        ) {
            let id = response.notification().request().identifier().to_string();
            let action = response.actionIdentifier().to_string();
            // SAFETY: the framework's constant string.
            let default = unsafe { UNNotificationDefaultActionIdentifier }.to_string();
            if let Some(event) = self::response(id, &action, &default) {
                let _ = self.ivars().events.send(event);
            }
            completion.call(());
        }
    }
);

impl Delegate {
    fn new(events: mpsc::UnboundedSender<NotifyEvent>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { events });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Allow and Deny, neither of which brings the app forward. A locked Mac
/// asks for its password before Allow.
fn join_category() -> Retained<UNNotificationCategory> {
    let action = |id, title, options| {
        UNNotificationAction::actionWithIdentifier_title_options(
            &NSString::from_str(id),
            &NSString::from_str(title),
            options,
        )
    };
    UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(JOIN),
        &NSArray::from_retained_slice(&[
            action(
                ALLOW,
                "Allow",
                UNNotificationActionOptions::AuthenticationRequired,
            ),
            action(DENY, "Deny", UNNotificationActionOptions::empty()),
        ]),
        &NSArray::new(),
        UNNotificationCategoryOptions::empty(),
    )
}

/// The app's notification center and the delegate it holds weakly.
pub(super) struct Notifier {
    center: Retained<UNUserNotificationCenter>,
    events: mpsc::UnboundedSender<NotifyEvent>,
    _delegate: Retained<Delegate>,
}

impl Notifier {
    /// The center, or why the app cannot post notifications.
    pub(super) fn new(events: mpsc::UnboundedSender<NotifyEvent>) -> Result<Self, String> {
        // Without a bundle id the center raises an exception.
        if NSBundle::mainBundle().bundleIdentifier().is_none() {
            return Err("the app has no bundle id (a development build)".into());
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        // Notifications outlive the app, and a request may have ended while
        // it was not running. Start clean: the first session list posts
        // every request still open again.
        center.removeAllDeliveredNotifications();
        center.removeAllPendingNotificationRequests();
        center.setNotificationCategories(&NSSet::from_retained_slice(&[join_category()]));
        let delegate = Delegate::new(events.clone());
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Ok(Self {
            center,
            events,
            _delegate: delegate,
        })
    }

    /// Asks once; the answer arrives as [`NotifyEvent::Permission`].
    pub(super) fn ask(&self) {
        let events = self.events.clone();
        let answered = RcBlock::new(move |granted: Bool, error: *mut NSError| {
            let permission = if granted.as_bool() {
                Permission::Granted
            } else {
                // SAFETY: the center passes a valid error or null.
                let why = unsafe { error.as_ref() }
                    .map_or("the person turned notifications off".to_owned(), |e| {
                        e.localizedDescription().to_string()
                    });
                Permission::Unavailable(why)
            };
            let _ = events.send(NotifyEvent::Permission(permission));
        });
        self.center
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
                &answered,
            );
    }

    pub(super) fn post(&self, alert: &Alert) {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str("Clast Browser"));
        content.setBody(&NSString::from_str(&alert.text));
        if let About::Join { project, .. } = &alert.about {
            content.setCategoryIdentifier(&NSString::from_str(JOIN));
            if let Some(project) = project {
                content.setSubtitle(&NSString::from_str(&format!("Project: {project}")));
            }
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&alert.id()),
            &content,
            None,
        );
        let text = alert.text.clone();
        let posted = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: the center passes a valid error or null.
            if let Some(error) = unsafe { error.as_ref() } {
                eprintln!(
                    "could not post \"{text}\": {}",
                    error.localizedDescription()
                );
            }
        });
        self.center
            .addNotificationRequest_withCompletionHandler(&request, Some(&posted));
    }

    /// Removes the notification of a request that ended.
    pub(super) fn withdraw(&self, id: &str) {
        let ids = NSArray::from_retained_slice(&[NSString::from_str(id)]);
        self.center
            .removeDeliveredNotificationsWithIdentifiers(&ids);
        self.center
            .removePendingNotificationRequestsWithIdentifiers(&ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_allow_and_deny_answer_a_join() {
        let category = join_category();
        let offered: Vec<_> = category
            .actions()
            .iter()
            .map(|action| action.title().to_string())
            .collect();
        assert_eq!(offered, ["Allow", "Deny"]);
        let chosen = |action| response("join/w1/1".into(), action, "default");
        assert!(matches!(
            chosen(ALLOW),
            Some(NotifyEvent::Answered { id, allow: true }) if id == "join/w1/1"
        ));
        assert!(matches!(
            chosen(DENY),
            Some(NotifyEvent::Answered { allow: false, .. })
        ));
        assert!(matches!(chosen("default"), Some(NotifyEvent::Clicked(_))));
        assert!(chosen("dismiss").is_none());
    }
}
