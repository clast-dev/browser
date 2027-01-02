//! The item in a Linux desktop's status area.

use std::sync::Arc;
use std::time::Duration;

use gpui::App;
use ksni::menu::StandardItem;
use ksni::{MenuItem, TrayMethods};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::{Instant, timeout};

use super::{Contents, Event, ICON_SIZE, PANEL_RESTART, icon};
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

/// Offers the item, which says what `says` has, for as long as the app runs.
pub(super) fn offer(
    events: mpsc::UnboundedSender<Event>,
    says: watch::Receiver<Contents>,
    tasks: &tokio::runtime::Handle,
    _: &mut App,
) {
    tasks.spawn(offer_item(events, says));
}

/// Each panel or session bus that comes gets a new item: the last one ended
/// with its own.
async fn offer_item(events: mpsc::UnboundedSender<Event>, mut says: watch::Receiver<Contents>) {
    let mut shown = false;
    let mut lost = Instant::now();
    loop {
        let gone = Arc::new(Notify::new());
        let (status, requests) = says.borrow_and_update().clone();
        let item = Item {
            status,
            requests,
            events: events.clone(),
            gone: gone.clone(),
        };
        let offered = timeout(PANEL_RESTART, async {
            // `ksni` does not say when the bus itself ends, but a connection
            // of our own does. Opened before the item's, it also ends when
            // the bus restarts between the two.
            let bus = zbus::Connection::session().await.ok()?;
            Some((item.spawn().await.ok()?, bus))
        });
        if let Ok(Some((item, bus))) = offered.await {
            if !shown {
                shown = true;
                events.send(Event::Item(true)).ok();
            }
            let filled = async {
                while says.changed().await.is_ok() {
                    let new = says.borrow_and_update().clone();
                    item.update(|item| (item.status, item.requests) = new).await;
                }
            };
            tokio::select! {
                () = gone.notified() => {}
                // Asked, not awaited: `ksni` may still wait for an answer
                // from the bus.
                () = bus.closed() => drop(item.shutdown()),
                () = filled => return,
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
    use std::process::Stdio;

    use ksni::Tray;
    use tokio::process::{Child, Command};

    use super::*;

    /// Tells each item's name.
    struct Panel(mpsc::UnboundedSender<String>);

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Panel {
        fn register_status_notifier_item(&self, name: String) {
            self.0.send(name).ok();
        }

        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            true
        }
    }

    /// The private bus of the test below, which replaces what is there.
    const TEST_BUS: &str = "CLAST_TEST_SESSION_BUS";
    const SOON: Duration = Duration::from_secs(20);

    async fn bus_with_panel(
        address: &str,
        items: &mpsc::UnboundedSender<String>,
    ) -> (Child, zbus::Connection) {
        let bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--address"])
            .arg(address)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("dbus-daemon is installed");
        let panel = timeout(SOON, async {
            loop {
                let panel = zbus::connection::Builder::session()
                    .name("org.kde.StatusNotifierWatcher")
                    .serve_at("/StatusNotifierWatcher", Panel(items.clone()));
                if let Ok(panel) = panel.build().await {
                    return panel;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        (bus, panel.await.expect("the bus starts"))
    }

    /// Reads the item's status as a panel does.
    async fn needs_attention(panel: &zbus::Connection, item: &str) -> bool {
        let status = panel
            .call_method(
                Some(item),
                "/StatusNotifierItem",
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &("org.kde.StatusNotifierItem", "Status"),
            )
            .await
            .expect("the item answers");
        let status: zbus::OwnedVariant = status.body().deserialize().unwrap();
        String::try_from(status).unwrap() == "NeedsAttention"
    }

    /// In a process of its own: `ksni` finds the bus by the environment.
    #[test]
    fn a_session_bus_that_comes_back_gets_the_item_again() {
        // A socket path has at most 107 bytes.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let address = format!("unix:path={}", dir.path().join("bus").display());
        let helper = module_path!().split_once("::").unwrap().1;
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact"])
            .arg(format!("{helper}::restarts_the_bus"))
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .env(TEST_BUS, &address)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&ran.stdout);
        assert!(
            ran.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&ran.stderr)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "the test above runs it on a private bus"]
    async fn restarts_the_bus() {
        // Run by hand it must not touch the person's own bus.
        let Ok(address) = std::env::var(TEST_BUS) else {
            return;
        };
        let used = std::env::var("DBUS_SESSION_BUS_ADDRESS");
        assert_eq!(used.as_ref(), Ok(&address), "{TEST_BUS} names another bus");
        let (panel, mut items) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let (listed, says) = watch::channel(Contents::default());
        let (mut bus, _panel) = bus_with_panel(&address, &panel).await;
        tokio::spawn(offer_item(events, says));
        let first = timeout(SOON, items.recv()).await;
        assert!(first.expect("the item is offered").is_some());
        let shown = timeout(SOON, received.recv()).await;
        assert!(matches!(shown, Ok(Some(Event::Item(true)))));

        bus.kill().await.unwrap();
        let (mut bus, panel_bus) = bus_with_panel(&address, &panel).await;
        let again = timeout(SOON, items.recv()).await;
        let name = again.expect("the item is offered again").unwrap();
        // The panel hears of an item before `offer_item` has it. One that
        // changes is there, and the events so far are not about its loss.
        let request = ("w1/r1".to_owned(), "Ab needs you: sign in".to_owned());
        listed.send((String::new(), vec![request])).unwrap();
        let changes = timeout(SOON, async {
            while !needs_attention(&panel_bus, &name).await {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        changes.await.expect("the new item changes");
        while received.try_recv().is_ok() {}

        bus.kill().await.unwrap();
        let lost = timeout(PANEL_RESTART + SOON, received.recv()).await;
        let lost = lost.expect("the app hears that the item is gone");
        assert!(matches!(lost, Some(Event::Item(false))));
    }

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
