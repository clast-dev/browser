//! The icon in the notification area of the Windows taskbar.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clast_browser_sdk::SessionInfo;
use gpui::App;
use tokio::sync::{mpsc, watch};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GUI_INMENUMODE, GUITHREADINFO, GetGUIThreadInfo,
};
use windows_sys::w;

use super::{Event, ICON_SIZE, PANEL_RESTART, contents, icon};

const OPEN: &str = "open";
const QUIT: &str = "quit";
/// Before a request's [`crate::alerts::Alert::id`].
const REQUEST: &str = "request:";

/// How soon after the menu closes what it held back shows.
const MENU_CHECK: Duration = Duration::from_millis(100);

type Contents = (String, Vec<(String, String)>);

/// Offers the icon for as long as the app runs, filled from `sessions`. The
/// app's thread owns it: Windows sends an icon's clicks to the thread that
/// made it.
pub(super) fn offer(
    events: mpsc::UnboundedSender<Event>,
    mut sessions: watch::Receiver<Option<Vec<SessionInfo>>>,
    _: &tokio::runtime::Handle,
    cx: &mut App,
) {
    let mut filled = contents(None);
    let item = match build(&filled) {
        Ok(item) => Rc::new(RefCell::new(Some(item))),
        Err(error) => {
            eprintln!("starting without a taskbar icon: {error}");
            return;
        }
    };
    let clicked = events.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            clicked.send(Event::Show(None)).ok();
        }
    }));
    let chosen = events.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if let Some(event) = choice(event.id().as_ref()) {
            chosen.send(event).ok();
        }
    })));
    // An icon whose process ended without this stays until the pointer
    // passes over it.
    let quit = item.clone();
    cx.on_app_quit(move |_| {
        quit.take();
        async {}
    })
    .detach();
    cx.spawn(async move |cx| {
        let mut shown = false;
        let mut seen = Instant::now();
        while sessions.changed().await.is_ok() {
            // A new menu would close the one the person has open.
            while menu_open() {
                seen = Instant::now();
                cx.background_executor().timer(MENU_CHECK).await;
            }
            let new = contents(sessions.borrow_and_update().as_deref());
            let item = item.borrow();
            let Some(item) = item.as_ref() else { return };
            // The icon adds itself to a taskbar that starts anew. Its place
            // is no sign of it: a hidden icon may have none.
            if taskbar() {
                seen = Instant::now();
                if !shown {
                    shown = true;
                    events.send(Event::Item(true)).ok();
                }
            } else if shown && seen.elapsed() >= PANEL_RESTART {
                shown = false;
                events.send(Event::Item(false)).ok();
            }
            if new != filled {
                match fill(item, &new) {
                    Ok(()) => filled = new,
                    Err(error) => eprintln!("could not update the taskbar icon: {error}"),
                }
            }
        }
    })
    .detach();
}

fn build(contents: &Contents) -> Result<TrayIcon, Box<dyn std::error::Error>> {
    Ok(TrayIconBuilder::new()
        .with_icon(picture(contents)?)
        .with_tooltip(tooltip(contents))
        .with_menu(Box::new(menu(contents)?))
        .with_menu_on_left_click(false)
        .build()?)
}

fn fill(item: &TrayIcon, contents: &Contents) -> Result<(), Box<dyn std::error::Error>> {
    item.set_menu(Some(Box::new(menu(contents)?)));
    item.set_tooltip(Some(tooltip(contents)))?;
    item.set_icon(Some(picture(contents)?))?;
    Ok(())
}

fn picture((_, requests): &Contents) -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(icon(!requests.is_empty()), ICON_SIZE, ICON_SIZE)
}

fn tooltip((status, requests): &Contents) -> String {
    match requests.first() {
        Some((_, text)) => text.clone(),
        None => format!("Clast Browser: {status}"),
    }
}

fn menu((status, requests): &Contents) -> tray_icon::menu::Result<Menu> {
    let menu = Menu::new();
    menu.append(&MenuItem::new(status, false, None))?;
    for (id, text) in requests {
        // An ampersand marks an access key; two show as one.
        let label = text.replace('&', "&&");
        let id = format!("{REQUEST}{id}");
        menu.append(&MenuItem::with_id(id, label, true, None))?;
    }
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id(OPEN, "Open Browser", true, None))?;
    menu.append(&MenuItem::with_id(QUIT, "Quit Clast Browser", true, None))?;
    Ok(menu)
}

/// What the menu entry with this id asks for.
fn choice(id: &str) -> Option<Event> {
    match id {
        OPEN => Some(Event::Show(None)),
        QUIT => Some(Event::Quit),
        id => Some(Event::Show(Some(id.strip_prefix(REQUEST)?.to_owned()))),
    }
}

/// Whether the desktop has a taskbar, which is what shows the icon.
fn taskbar() -> bool {
    // SAFETY: a NUL-terminated class name and no title.
    !unsafe { FindWindowW(w!("Shell_TrayWnd"), std::ptr::null()) }.is_null()
}

/// Whether a menu of this thread is open.
fn menu_open() -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is valid and says its size. The call reads this
    // thread's state.
    let known = unsafe {
        GetGUIThreadInfo(
            windows_sys::Win32::System::Threading::GetCurrentThreadId(),
            &mut info,
        )
    } != 0;
    known && info.flags & GUI_INMENUMODE != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_lists_each_request_and_opens_it() {
        let requests = vec![("w1/r1".to_owned(), "Ab R&D needs you: sign in".to_owned())];
        let menu = menu(&("1 active, 0 settled".into(), requests)).unwrap();
        let entries: Vec<_> = menu
            .items()
            .iter()
            .filter_map(|entry| entry.as_menuitem().cloned())
            .collect();
        let labels: Vec<_> = entries
            .iter()
            .map(|entry| (entry.text(), entry.is_enabled()))
            .collect();
        let label = |text: &str, enabled| (text.to_owned(), enabled);
        assert_eq!(
            labels,
            [
                label("1 active, 0 settled", false),
                label("Ab R&&D needs you: sign in", true),
                label("Open Browser", true),
                label("Quit Clast Browser", true),
            ]
        );
        let chosen = |at: usize| choice(entries[at].id().as_ref());
        assert!(chosen(0).is_none());
        assert!(matches!(chosen(1), Some(Event::Show(Some(id))) if id == "w1/r1"));
        assert!(matches!(chosen(2), Some(Event::Show(None))));
        assert!(matches!(chosen(3), Some(Event::Quit)));
    }
}
