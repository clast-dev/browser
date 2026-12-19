//! The Start at login setting over `SMAppService` and the bundle's launch
//! agents (`crate::login`). The system keeps which one is registered; the
//! shell stores nothing.

use objc2::rc::Retained;
use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};

use crate::login::{AtLogin, agents_dir};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum LoginItem {
    Set {
        choice: AtLogin,
        /// Registered, but the person has to allow it in System Settings.
        needs_approval: bool,
    },
    /// Not running from `Clast Browser.app`, so there is no agent to register.
    Unavailable,
}

/// The bundle's agent for `choice`; `None` for Off and outside the bundle.
fn agent(choice: AtLogin) -> Option<Retained<SMAppService>> {
    let plist = choice.agent()?;
    let exe = std::env::current_exe().ok()?;
    if !agents_dir(&exe)?.join(plist).is_file() {
        return None;
    }
    // SAFETY: a plain class constructor; the name is a plist the bundle has.
    Some(unsafe { SMAppService::agentServiceWithPlistName(&NSString::from_str(plist)) })
}

/// Whether `agent` waits for the person's approval; `None` when it is not
/// registered.
fn registered(agent: &SMAppService) -> Option<bool> {
    // SAFETY: reads the registration state; no arguments.
    match unsafe { agent.status() } {
        SMAppServiceStatus::Enabled => Some(false),
        SMAppServiceStatus::RequiresApproval => Some(true),
        // An agent the system has not seen yet can read as not found; its
        // plist is in the bundle, so it is off until registered.
        _ => None,
    }
}

pub(super) fn status() -> LoginItem {
    let mut available = false;
    // If a failed change left two registered, the later one starts more.
    for choice in AtLogin::ALL.into_iter().rev() {
        let Some(agent) = agent(choice) else {
            continue;
        };
        available = true;
        if let Some(needs_approval) = registered(&agent) {
            return LoginItem::Set {
                choice,
                needs_approval,
            };
        }
    }
    if available {
        LoginItem::Set {
            choice: AtLogin::Off,
            needs_approval: false,
        }
    } else {
        LoginItem::Unavailable
    }
}

/// Registers the agent of `choice`, then unregisters the others, so a
/// refusal leaves the earlier choice; the error is the system's message.
pub(super) fn set(choice: AtLogin) -> Result<(), String> {
    if choice != AtLogin::Off {
        let agent = agent(choice).ok_or("Start at login works in Clast Browser.app.")?;
        // SAFETY: takes no arguments and reports failure as an NSError.
        let done = unsafe { agent.registerAndReturnError() };
        // An agent that waits for approval is registered despite the error.
        if let Err(error) = done
            && registered(&agent).is_none()
        {
            return Err(error.localizedDescription().to_string());
        }
    }
    for other in AtLogin::ALL.into_iter().filter(|other| *other != choice) {
        if let Some(agent) = agent(other)
            && registered(&agent).is_some()
        {
            // SAFETY: takes no arguments and reports failure as an NSError.
            unsafe { agent.unregisterAndReturnError() }
                .map_err(|error| error.localizedDescription().to_string())?;
        }
    }
    Ok(())
}
