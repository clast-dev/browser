//! System notifications through UNUserNotificationCenter (#11). The
//! center needs a bundle id, so a development build reports itself as
//! unavailable and the window shows banners instead.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
    UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse,
    UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use tokio::sync::mpsc;

use crate::alerts::{Alert, Permission};

pub(super) enum NotifyEvent {
    Permission(Permission),
    /// The person clicked the notification with this [`Alert::id`].
    Clicked(String),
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
            let _ = self.ivars().events.send(NotifyEvent::Clicked(id));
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
