//! The item in a Linux desktop's status area.

use std::sync::Arc;
use std::time::Duration;

use clast_browser_sdk::SessionInfo;
use gpui::App;
use ksni::menu::StandardItem;
use ksni::{MenuItem, TrayMethods};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, timeout};

use super::{Event, ICON_SIZE, PANEL_RESTART, contents, icon};
use crate::sessions::POLL_EVERY;

/// The item in the status area.
struct Item {
    status: String,
    /// Each open request's [`crate::alerts::Alert::id`] and text.
    requests: Vec<(String, String)>,
    events: mpsc::UnboundedSender<Event>,
    /// Told when the panel is gone.
    gone: Arc<Notify>,
}

impl Item {
    fn entry(label: &str, event: fn() -> Event) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            activate: Box::new(move |item: &mut Self, _| {
                item.events.send(event()).ok();
            }),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "clast-browser".into()
    }

    fn title(&self) -> String {
        "Clast Browser".into()
    }

    fn status(&self) -> ksni::Status {
        match self.requests.is_empty() {
            true => ksni::Status::Active,
            false => ksni::Status::NeedsAttention,
        }
    }

    // Some panels ignore the status, so the icon itself changes.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mut data = icon(!self.requests.is_empty());
        for pixel in data.as_chunks_mut::<4>().0 {
            // The status area takes ARGB.
            pixel.rotate_right(1);
        }
        let size = ICON_SIZE as i32;
        vec![ksni::Icon {
            width: size,
            height: size,
            data,
        }]
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn activate(&mut self, _: i32, _: i32, _: Option<String>) {
        self.events.send(Event::Show(None)).ok();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let status = StandardItem {
            label: self.status.clone(),
            enabled: false,
            ..Default::default()
        };
        let mut menu = vec![status.into()];
        menu.extend(self.requests.iter().map(|(id, text)| {
            let id = id.clone();
            StandardItem {
                // An underscore marks an access key; two show as one.
                label: text.replace('_', "__"),
                activate: Box::new(move |item: &mut Self, _| {
                    item.events.send(Event::Show(Some(id.clone()))).ok();
                }),
                ..Default::default()
            }
            .into()
        }));
        menu.push(MenuItem::Separator);
        menu.push(Self::entry("Open Browser", || Event::Show(None)));
        menu.push(Self::entry("Quit Clast Browser", || Event::Quit));
        menu
    }

    fn tray_unavailable(&self, _: ksni::Error) -> bool {
        self.gone.notify_one();
        false
    }
}

/// Offers the item for as long as the app runs, filled from `sessions`.
pub(super) fn offer(
    events: mpsc::UnboundedSender<Event>,
    sessions: watch::Receiver<Option<Vec<SessionInfo>>>,
    tasks: &tokio::runtime::Handle,
    _: &mut App,
) {
    tasks.spawn(offer_item(events, sessions));
}

/// Each panel that comes gets a new item: only a start checks that a panel
/// shows it.
async fn offer_item(
    events: mpsc::UnboundedSender<Event>,
    mut sessions: watch::Receiver<Option<Vec<SessionInfo>>>,
) {
    let mut shown = false;
    let mut lost = Instant::now();
    loop {
        let gone = Arc::new(Notify::new());
        let (status, requests) = contents(sessions.borrow_and_update().as_deref());
        let item = Item {
            status,
            requests,
            events: events.clone(),
            gone: gone.clone(),
        };
        if let Ok(Ok(item)) = timeout(PANEL_RESTART, item.spawn()).await {
            if !shown {
                shown = true;
                events.send(Event::Item(true)).ok();
            }
            loop {
                tokio::select! {
                    () = gone.notified() => break,
                    listed = sessions.changed() => {
                        if listed.is_err() {
                            return;
                        }
                        let new = contents(sessions.borrow_and_update().as_deref());
                        item.update(|item| (item.status, item.requests) = new).await;
                    }
                }
            }
            lost = Instant::now();
        } else if shown && lost.elapsed() >= PANEL_RESTART {
            shown = false;
            events.send(Event::Item(false)).ok();
        }
        let wait = if shown {
            Duration::from_secs(1)
        } else {
            POLL_EVERY
        };
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use ksni::Tray;

    use super::*;

    fn item(requests: &[(&str, &str)]) -> (Item, mpsc::UnboundedReceiver<Event>) {
        let (events, received) = mpsc::unbounded_channel();
        let requests = requests
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect();
        let item = Item {
            status: "1 active, 0 settled".into(),
            requests,
            events,
            gone: Arc::default(),
        };
        (item, received)
    }

    #[test]
    fn the_menu_lists_each_request_and_opens_it() {
        let (mut item, mut received) = item(&[("w1/r1", "Ab my_app needs you: sign in")]);
        let entries: Vec<_> = item
            .menu()
            .into_iter()
            .filter_map(|entry| match entry {
                MenuItem::Standard(entry) => Some(entry),
                _ => None,
            })
            .collect();
        let labels: Vec<_> = entries
            .iter()
            .map(|entry| (entry.label.as_str(), entry.enabled))
            .collect();
        assert_eq!(
            labels,
            [
                ("1 active, 0 settled", false),
                ("Ab my__app needs you: sign in", true),
                ("Open Browser", true),
                ("Quit Clast Browser", true),
            ]
        );
        (entries[1].activate)(&mut item, None);
        assert!(matches!(received.try_recv(), Ok(Event::Show(Some(id))) if id == "w1/r1"));
        (entries[2].activate)(&mut item, None);
        assert!(matches!(received.try_recv(), Ok(Event::Show(None))));
        (entries[3].activate)(&mut item, None);
        assert!(matches!(received.try_recv(), Ok(Event::Quit)));
    }

    #[test]
    fn a_request_changes_the_status_and_the_icon() {
        let (quiet, _) = item(&[]);
        let (asking, _) = item(&[("w1/r1", "Ab needs you: sign in")]);
        assert!(matches!(quiet.status(), ksni::Status::Active));
        assert!(matches!(asking.status(), ksni::Status::NeedsAttention));
        let (quiet, asking) = (quiet.icon_pixmap(), asking.icon_pixmap());
        // The left edge of the disc, in ARGB.
        let edge = 4 * (16 * 32 + 1);
        assert_eq!(quiet[0].data[edge..edge + 4], [0xff, 0x37, 0x7d, 0xc8]);
        assert_eq!(asking[0].data[edge..edge + 4], [0xff, 0xe6, 0x9f, 0x00]);
    }
}
