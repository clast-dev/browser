//! The Start at login setting over `SMAppService` and the bundle's launch
//! agent (`crate::login`). The system keeps whether it is on; the shell
//! stores nothing.

use objc2::rc::Retained;
use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

use crate::login::{AGENT_PLIST, agent_plist};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LoginItem {
    On,
    Off,
    /// Registered, but the person has to allow it in System Settings.
    NeedsApproval,
    /// Not running from `Clast Browser.app`, so there is no agent to register.
    Unavailable,
}

fn agent() -> Option<Retained<SMAppService>> {
    let exe = std::env::current_exe().ok()?;
    if !agent_plist(&exe)?.is_file() {
        return None;
    }
    // SAFETY: a plain class constructor; the name is a plist the bundle has.
    Some(unsafe { SMAppService::agentServiceWithPlistName(&NSString::from_str(AGENT_PLIST)) })
}

pub(super) fn status() -> LoginItem {
    let Some(agent) = agent() else {
        return LoginItem::Unavailable;
    };
    // SAFETY: reads the registration state; no arguments.
    match unsafe { agent.status() } {
        SMAppServiceStatus::Enabled => LoginItem::On,
        SMAppServiceStatus::RequiresApproval => LoginItem::NeedsApproval,
        // An agent the system has not seen yet can read as not found; its
        // plist is in the bundle, so it is off until registered.
        _ => LoginItem::Off,
    }
}

/// Registers or unregisters the agent; the error is the system's message.
pub(super) fn set(on: bool) -> Result<(), String> {
    let agent = agent().ok_or("Start at login works in Clast Browser.app.")?;
    // SAFETY: both calls take no arguments and report failure as an NSError.
    let done = unsafe {
        if on {
            agent.registerAndReturnError()
        } else {
            agent.unregisterAndReturnError()
        }
    };
    done.map_err(|error| error.localizedDescription().to_string())
}
