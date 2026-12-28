use super::control::view_navigation;
use super::*;
use clast_browser_view::personal::webkit::{LoadPhase, PrivatePage};
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct NativePage {
    page: Arc<PrivatePage>,
    view: Retained<NSView>,
    _updates: gpui::Task<()>,
    load: Option<tokio::task::JoinHandle<()>>,
    /// The id of the page's newest load.
    newest: u64,
    /// The load the person stopped. WebKit reports it as failed.
    stopped: Option<u64>,
}

impl Drop for NativePage {
    fn drop(&mut self) {
        if let Some(load) = self.load.take() {
            load.abort();
        }
        self.view.removeFromSuperview();
    }
}

#[derive(PartialEq)]
struct Source {
    tab: Tab,
    url: url::Url,
    chromium: bool,
}

fn transferable(address: &str) -> Option<url::Url> {
    let url = url::Url::parse(address).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

impl Shell {
    pub(super) fn focus_private_webkit(&self) -> bool {
        let Some(native) = self
            .personal
            .tabs
            .iter()
            .find(|p| Some(&p.tab) == self.personal_tab())
            .and_then(|p| p.webkit.as_ref())
        else {
            return false;
        };
        native
            .view
            .window()
            .is_some_and(|window| window.makeFirstResponder(Some(&native.view)))
    }

    pub(super) fn private_webkit_has_focus(&self, window: &Window) -> bool {
        self.private_webkit_view()
            .is_some_and(|page| page_slot::has_focus_within(window, &page))
    }

    /// The view of the personal WebKit page on screen, if one is.
    pub(super) fn private_webkit_view(&self) -> Option<Retained<NSView>> {
        let shown = self.personal_tab()?;
        let page = self.personal.page(shown)?;
        Some(page.webkit.as_ref()?.view.clone())
    }

    fn source_page(&self) -> Option<Source> {
        if self.personal.opening || !self.can_act() || self.settings_open() || self.history_open() {
            return None;
        }
        if let Some(tab) = self.personal_tab() {
            let page = self.personal.page(tab)?;
            return Some(Source {
                tab: tab.clone(),
                url: transferable(&page.row.as_ref()?.url)?,
                chromium: page.webkit.is_none(),
            });
        }
        let page = self.own_page()?;
        Some(Source {
            tab: page.tab.clone(),
            url: transferable(&page.url)?,
            chromium: false,
        })
    }

    pub(super) fn confirm_other_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source_page() else {
            self.error =
                Some("Choose a loaded HTTP or HTTPS page without embedded credentials.".into());
            cx.notify();
            return;
        };
        let engine = if source.chromium {
            "WebKit"
        } else {
            "Chromium"
        };
        let answer = window.prompt(gpui::PromptLevel::Warning,
            &format!("Open {} in {engine}?", source.url.origin().ascii_serialization()),
            Some("Your original tab stays open. The new tab has separate cookies and no agent access. It loads the full address, which may contain a private link or sign-in token. Forms won’t be resubmitted."),
            &["Cancel", &format!("Open in {engine}")], cx);
        cx.spawn_in(window, async move |shell, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let _ = cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    if shell.source_page().as_ref() != Some(&source) {
                        shell.error =
                            Some("The page changed. Choose Open in Other Engine again.".into());
                        cx.notify();
                    } else if source.chromium {
                        shell.open_private_webkit(source.url.into(), window, cx);
                    } else if shell
                        .send_personal(personal::Request::Isolated(source.url.into()), cx)
                    {
                        shell.personal.opening = true;
                    }
                })
            });
        })
        .detach();
    }

    fn open_private_webkit(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let mtm = MainThreadMarker::new().expect("shell runs on the main thread");
        let opening = cx.global::<Installed>().0.spawn(PrivatePage::open(mtm));
        self.personal.opening = true;
        cx.spawn_in(window, async move |shell, cx| {
            let result = opening
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
                .and_then(|page| {
                    page.view(mtm)
                        .map(|view| (page, view))
                        .map_err(|e| e.to_string())
                });
            let _ = cx.update(|window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.personal.opening = false;
                    match result {
                        Ok((page, view)) => {
                            shell.install_private_webkit(page, view, url, window, cx)
                        }
                        Err(error) => shell.error = Some(format!("Could not open WebKit: {error}")),
                    }
                    cx.notify();
                })
            });
        })
        .detach();
    }

    fn install_private_webkit(
        &mut self,
        page: PrivatePage,
        view: Retained<NSView>,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let tab = Tab(format!(
            "private-webkit-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut updates = page.updates();
        let id = tab.clone();
        let task = cx.spawn_in(window, async move |shell, cx| {
            loop {
                let state = match updates.recv().await {
                    Ok((_, state)) => state,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                };
                if cx
                    .update(|window, cx| {
                        shell.update(cx, |shell, cx| {
                            let (load, phase) = (state.load.id, state.load.phase);
                            let loading = phase == LoadPhase::Running;
                            let row = personal::row(id.clone(), state.info, loading);
                            shell.personal_changed(TabChange::Changed(row), window, cx);
                            let mut stopped = false;
                            if let Some(native) = shell.private_webkit(&id) {
                                native.newest = load;
                                stopped = native.stopped == Some(load);
                            }
                            if phase == LoadPhase::Failed && !stopped {
                                let why = "WebKit could not load this address.".to_owned();
                                let failed = TabChange::Failed(Some(id.clone()), why);
                                shell.personal_changed(failed, window, cx);
                            }
                        })
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut entry = personal::Page::new(tab.clone());
        entry.isolated = true;
        entry.webkit = Some(NativePage {
            page: Arc::new(page),
            view,
            _updates: task,
            load: None,
            newest: 0,
            stopped: None,
        });
        self.personal.tabs.push(entry);
        self.select_personal(tab.clone(), window, cx);
        self.load_private_webkit(&tab, Some(Load::Address(url)), cx);
    }

    fn private_webkit(&mut self, tab: &Tab) -> Option<&mut NativePage> {
        let mut pages = self.personal.tabs.iter_mut();
        pages.find(|page| page.tab == *tab)?.webkit.as_mut()
    }

    /// Starts `load` in a personal WebKit tab, or without one ends the load
    /// the tab has.
    pub(super) fn load_private_webkit(&mut self, tab: &Tab, load: Option<Load>, cx: &gpui::App) {
        self.error = None;
        let Some(native) = self.private_webkit(tab) else {
            return;
        };
        if let Some(load) = native.load.take() {
            load.abort();
        }
        if load.is_none() {
            native.stopped = Some(native.newest);
        }
        let page = native.page.clone();
        native.load = Some(cx.global::<Installed>().0.spawn(async move {
            // The page's updates say how it went.
            let _ = match load {
                Some(load) => page.navigate(view_navigation(load)).await,
                None => page.stop().await,
            };
        }));
    }

    pub(super) fn layout_private_webkit(
        &self,
        window: &Window,
        bounds: Bounds<gpui::Pixels>,
        covered: bool,
    ) {
        let Some(chrome) = chrome_view(window) else {
            return;
        };
        for page in &self.personal.tabs {
            let Some(native) = &page.webkit else { continue };
            let view = &native.view;
            let visible = !covered && self.personal_tab() == Some(&page.tab);
            view.setHidden(!visible);
            if visible {
                let frame = page_slot::slot_frame(bounds, chrome.bounds(), chrome.isFlipped());
                if view.frame() != frame {
                    view.setFrame(frame);
                }
                // SAFETY: Layout runs on AppKit's main thread.
                if unsafe { view.superview() }.as_deref() != Some(chrome) {
                    chrome.addSubview(view);
                    page_slot::round_corners(view, f64::from(f32::from(theme::RADIUS_MD)));
                }
            }
        }
    }
}

#[test]
fn only_web_addresses_without_credentials_can_cross_engines() {
    for unsupported in [
        "about:blank",
        "file:///tmp/test",
        "data:text/html,test",
        "https://user:pass@example.org",
        "example.org",
    ] {
        assert!(transferable(unsupported).is_none());
    }
    let url = transferable("https://example.org/a?token=secret#fragment").unwrap();
    assert_eq!(url.origin().ascii_serialization(), "https://example.org");
}
