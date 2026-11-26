use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSNotification, NSNotificationCenter};

pub fn focus_tests_enabled() -> bool {
    std::env::var("CLAST_NATIVE_FOCUS_TESTS").as_deref() == Ok("1")
}

pub struct ActivationWatch {
    center: Retained<NSNotificationCenter>,
    observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    activated: Arc<AtomicBool>,
}

impl ActivationWatch {
    pub fn start() -> Self {
        let pid = std::process::id() as i32;
        let activated = Arc::new(AtomicBool::new(false));
        let seen = activated.clone();
        let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            // SAFETY: AppKit passes a live notification and owns the userInfo key.
            let app = unsafe { notification.as_ref() }
                .userInfo()
                .and_then(|info| info.objectForKey(unsafe { NSWorkspaceApplicationKey }))
                .and_then(|app| app.downcast::<NSRunningApplication>().ok());
            if app.is_some_and(|app| app.processIdentifier() == pid) {
                seen.store(true, Ordering::Relaxed);
            }
        });
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: The workspace owns the notification name. The block captures
        // only sendable state and runs synchronously on the posting thread.
        let observer = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidActivateApplicationNotification),
                None,
                None,
                &block,
            )
        };
        Self {
            center,
            observer,
            activated,
        }
    }

    pub fn assert_inactive(&self) {
        assert!(
            !self.activated.load(Ordering::Relaxed),
            "native test process became the frontmost app"
        );
        println!("ok no workspace activation of the native test process");
    }
}

impl Drop for ActivationWatch {
    fn drop(&mut self) {
        // SAFETY: This token was registered with this notification center.
        unsafe { self.center.removeObserver((*self.observer).as_ref()) };
    }
}
