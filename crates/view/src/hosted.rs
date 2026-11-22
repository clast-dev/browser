use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::sync::{Arc, Mutex};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clast_browser_engine::{Capability, Context, EngineError, TabId, TabInfo};
use clast_browser_engine_webkit::WebKitContext;
use clast_browser_sdk::host::{
    HostCall, HostCalls, HostEvent, HostOp, HostResult, HostSender, ViewState,
};
use clast_browser_sdk::{Area, ErrorBody, ErrorCode, Tab};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::{Error, Result, ViewEvent, engine_error};

pub(super) struct SleepRequest {
    pub(super) tab: String,
    pub(super) reply: oneshot::Sender<Result<Vec<u8>>>,
}

enum ViewWork {
    Call(HostCall),
    Sleep(SleepRequest),
}

pub(super) struct HostedViews {
    pub(super) context: WebKitContext,
    tabs: Mutex<HashMap<String, HostedTab>>,
    events: broadcast::Sender<ViewEvent>,
}

#[derive(Clone)]
struct HostedTab {
    page: Option<TabId>,
    info: TabInfo,
    /// Offset from this view's native revision to the host's tab revision.
    base: u64,
}

struct Answer {
    state: Option<HostedTab>,
    outcome: HostResult,
    revision: u64,
}

impl Answer {
    fn live(tab: HostedTab, outcome: HostResult) -> Self {
        Self {
            revision: tab.info.revision,
            state: Some(tab),
            outcome,
        }
    }

    fn after_page_call(
        tab: &HostedTab,
        outcome: HostResult,
        captured: Option<u64>,
        info: clast_browser_engine::Result<TabInfo>,
    ) -> clast_browser_engine::Result<Self> {
        let mut info = match info {
            // Navigation and input already succeeded. Refresh metadata on a
            // later call if this lookup failed.
            Err(_) if matches!(outcome, HostResult::Done) => {
                return Ok(Self::live(tab.clone(), outcome));
            }
            result => result?,
        };
        info.revision += tab.base;
        Ok(Self {
            revision: captured.map_or(info.revision, |revision| revision + tab.base),
            state: Some(HostedTab {
                info,
                ..tab.clone()
            }),
            outcome,
        })
    }
}

impl HostedViews {
    pub(super) fn new(context: WebKitContext, events: broadcast::Sender<ViewEvent>) -> Self {
        Self {
            context,
            tabs: Mutex::default(),
            events,
        }
    }

    pub(super) fn page(&self, tab: &str) -> Result<TabId> {
        self.tab(tab)
            .and_then(|tab| tab.page)
            .ok_or_else(|| Error::NoView(tab.to_owned()))
    }

    fn tab(&self, id: &str) -> Option<HostedTab> {
        self.tabs.lock().unwrap().get(id).cloned()
    }

    pub(super) async fn serve(
        self: Arc<Self>,
        mut calls: HostCalls,
        sender: HostSender,
        mut sleep: mpsc::Receiver<SleepRequest>,
    ) -> clast_browser_sdk::Result<()> {
        let mut running = JoinSet::new();
        // A queue exists only while its tab has a job in flight. Sleep and
        // forwarded calls both change the same view, so they share its queue.
        let mut pending = HashMap::<String, VecDeque<ViewWork>>::new();
        loop {
            let (tab, work) = tokio::select! {
                call = calls.next_call() => {
                    let Some(call) = call? else { return Ok(()) };
                    (call.tab.clone(), ViewWork::Call(call))
                }
                request = sleep.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    (request.tab.clone(), ViewWork::Sleep(request))
                }
                finished = running.join_next(), if !running.is_empty() => {
                    let (tab, result) = finished.unwrap()
                        .map_err(|error| clast_browser_sdk::Error::Protocol(error.to_string()))?;
                    result?;
                    if let Some(work) = pending.get_mut(&tab).unwrap().pop_front() {
                        self.start(&mut running, &sender, tab, work);
                    } else {
                        pending.remove(&tab);
                    }
                    continue;
                }
            };
            match pending.entry(tab.clone()) {
                Entry::Occupied(mut queue) => queue.get_mut().push_back(work),
                Entry::Vacant(queue) => {
                    queue.insert(VecDeque::new());
                    self.start(&mut running, &sender, tab, work);
                }
            }
        }
    }

    fn start(
        self: &Arc<Self>,
        running: &mut JoinSet<(String, clast_browser_sdk::Result<()>)>,
        sender: &HostSender,
        tab: String,
        work: ViewWork,
    ) {
        let views = self.clone();
        let sender = sender.clone();
        running.spawn(async move {
            let result = match work {
                ViewWork::Call(call) if !call.expired() => views.answer(call, &sender).await,
                ViewWork::Call(_) => Ok(()),
                ViewWork::Sleep(request) => views.sleep(request, &sender).await,
            };
            (tab, result)
        });
    }

    async fn answer(&self, call: HostCall, sender: &HostSender) -> clast_browser_sdk::Result<()> {
        let previous = self.tab(&call.tab);
        let result = self.run(&call, previous.as_ref()).await;
        match result {
            Ok(Answer {
                state,
                outcome,
                revision,
            }) => {
                if let Some(state) = state {
                    let ready = state.page.is_some()
                        && previous.as_ref().is_none_or(|tab| tab.page != state.page);
                    self.publish_tab(sender, &call.tab, state, previous.as_ref())
                        .await?;
                    if ready {
                        let _ = self.events.send(ViewEvent::Ready(Tab(call.tab)));
                    }
                } else {
                    self.tabs.lock().unwrap().remove(&call.tab);
                }
                sender.reply(call.id, revision, Ok(outcome)).await
            }
            Err(error) => sender.reply(call.id, 0, Err(error_body(error))).await,
        }
    }

    async fn run(
        &self,
        call: &HostCall,
        tab: Option<&HostedTab>,
    ) -> clast_browser_engine::Result<Answer> {
        let ctx = &self.context;
        if let HostOp::OpenTab { url } = &call.call {
            return Ok(Answer::live(
                self.open(url.as_deref(), 0).await?,
                HostResult::Done,
            ));
        }
        let tab = tab.ok_or_else(|| EngineError::UnknownTab(call.tab.clone()))?;
        if matches!(&call.call, HostOp::CloseTab) {
            if let Some(page) = &tab.page {
                ctx.close_tab(page).await?;
            }
            return Ok(Answer {
                state: None,
                outcome: HostResult::Done,
                revision: tab.info.revision,
            });
        }
        if matches!(&call.call, HostOp::Wake) {
            if tab.page.is_some() {
                return Ok(Answer::live(tab.clone(), HostResult::Done));
            }
            let awake = self.open(Some(&tab.info.url), tab.info.revision).await?;
            let url = awake.info.url.clone();
            return Ok(Answer::live(awake, HostResult::Reloaded { url }));
        }
        let page = tab.page.as_ref().ok_or_else(|| {
            EngineError::HostUnavailable("view went to sleep before the call ran".into())
        })?;
        if let Some(expected) = call.revision
            && ctx.tab_info(page).await?.revision + tab.base != expected
        {
            return Err(EngineError::StaleRevision("the page changed".into()));
        }
        if call.expired() {
            return Err(EngineError::HostUnavailable(
                "the call expired before it ran".into(),
            ));
        }
        let mut captured = None;
        let outcome = match &call.call {
            HostOp::Navigate { url } => {
                ctx.navigate(page, url).await?;
                HostResult::Done
            }
            HostOp::Snapshot => {
                let snapshot = ctx.snapshot(page).await?;
                captured = Some(snapshot.revision);
                HostResult::Snapshot {
                    url: snapshot.url,
                    content: snapshot.text,
                }
            }
            HostOp::Click { r#ref } => {
                ctx.click(page, r#ref).await?;
                HostResult::Done
            }
            HostOp::Type { r#ref, text } => {
                ctx.type_text(page, r#ref, text).await?;
                HostResult::Done
            }
            HostOp::Screenshot { area } => {
                let area = match area {
                    Area::Viewport => clast_browser_engine::Area::Viewport,
                    Area::FullPage => clast_browser_engine::Area::FullPage,
                    Area::Element(reference) => {
                        clast_browser_engine::Area::Element(reference.clone())
                    }
                };
                let screenshot = ctx.screenshot(page, &area).await?;
                captured = Some(screenshot.revision);
                HostResult::Screenshot {
                    png_base64: STANDARD.encode(screenshot.png),
                }
            }
            HostOp::Back | HostOp::Forward | HostOp::Reload | HostOp::Stop => {
                return Err(EngineError::Unsupported(Capability::History));
            }
            HostOp::Console => return Err(EngineError::Unsupported(Capability::Console)),
            HostOp::Network => return Err(EngineError::Unsupported(Capability::Network)),
            HostOp::PickStart | HostOp::PickCancel => {
                return Err(EngineError::Unsupported(Capability::Pick));
            }
            HostOp::OpenTab { .. } | HostOp::CloseTab | HostOp::Wake => unreachable!(),
        };
        Answer::after_page_call(tab, outcome, captured, ctx.tab_info(page).await)
    }

    async fn open(&self, url: Option<&str>, base: u64) -> clast_browser_engine::Result<HostedTab> {
        let page = self.context.open_tab(url).await?;
        let mut info = match self.context.tab_info(&page).await {
            Ok(info) => info,
            Err(error) => {
                let _ = self.context.close_tab(&page).await;
                return Err(error);
            }
        };
        info.revision += base;
        Ok(HostedTab {
            page: Some(page),
            base,
            info,
        })
    }

    async fn sleep(
        &self,
        request: SleepRequest,
        sender: &HostSender,
    ) -> clast_browser_sdk::Result<()> {
        if request.reply.is_closed() {
            return Ok(());
        }
        let result = async {
            let previous = self
                .tab(&request.tab)
                .ok_or_else(|| Error::NoView(request.tab.clone()))?;
            let page = previous
                .page
                .as_ref()
                .ok_or_else(|| Error::NoView(request.tab.clone()))?;
            let still = self
                .context
                .screenshot(page, &clast_browser_engine::Area::Viewport)
                .await
                .map_err(engine_error)?;
            let mut info = self.context.tab_info(page).await.map_err(engine_error)?;
            if info.revision != still.revision {
                return Err(engine_error(EngineError::StaleRevision(
                    "page changed while capturing the still".into(),
                )));
            }
            self.context.close_tab(page).await.map_err(engine_error)?;
            info.revision += previous.base;
            Ok((
                HostedTab {
                    page: None,
                    info,
                    base: previous.base,
                },
                previous,
                still.png,
            ))
        }
        .await;
        match result {
            Ok((asleep, previous, png)) => {
                self.publish_tab(sender, &request.tab, asleep, Some(&previous))
                    .await?;
                sender
                    .event(
                        &request.tab,
                        HostEvent::View {
                            state: ViewState::Asleep,
                        },
                    )
                    .await?;
                let _ = self.events.send(ViewEvent::Slept(Tab(request.tab)));
                let _ = request.reply.send(Ok(png));
            }
            Err(error) => {
                let _ = request.reply.send(Err(error));
            }
        }
        Ok(())
    }

    async fn publish_tab(
        &self,
        sender: &HostSender,
        id: &str,
        tab: HostedTab,
        previous: Option<&HostedTab>,
    ) -> clast_browser_sdk::Result<()> {
        let info = tab.info.clone();
        self.tabs.lock().unwrap().insert(id.to_owned(), tab);
        publish(sender, id, &info, previous.map(|tab| &tab.info)).await
    }
}

async fn publish(
    sender: &HostSender,
    tab: &str,
    info: &TabInfo,
    previous: Option<&TabInfo>,
) -> clast_browser_sdk::Result<()> {
    if previous.is_none_or(|p| p.revision != info.revision) {
        sender
            .event(
                tab,
                HostEvent::Committed {
                    url: info.url.clone(),
                    revision_hint: info.revision,
                    can_go_back: info.can_go_back,
                    can_go_forward: info.can_go_forward,
                },
            )
            .await?;
    } else if previous.is_some_and(|p| p.url != info.url) {
        sender
            .event(
                tab,
                HostEvent::UrlChanged {
                    url: info.url.clone(),
                },
            )
            .await?;
    }
    if previous.is_none_or(|p| p.title != info.title) {
        sender
            .event(
                tab,
                HostEvent::Title {
                    url: info.url.clone(),
                    title: info.title.clone(),
                },
            )
            .await?;
    }
    Ok(())
}

fn error_body(error: EngineError) -> ErrorBody {
    let code = match error {
        EngineError::UnknownTab(_) => ErrorCode::UnknownTab,
        EngineError::UnknownRef(_) => ErrorCode::UnknownRef,
        EngineError::StaleRef(_) => ErrorCode::StaleRef,
        EngineError::StaleRevision(_) => ErrorCode::StaleRevision,
        EngineError::NotInteractable(..) => ErrorCode::NotInteractable,
        EngineError::NavigationFailed(_) => ErrorCode::NavigationFailed,
        EngineError::HostUnavailable(_) => ErrorCode::HostUnavailable,
        EngineError::Unsupported(_) => ErrorCode::Unsupported,
        EngineError::Timeout(_) => ErrorCode::Timeout,
        _ => ErrorCode::Engine,
    };
    ErrorBody {
        code,
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_mutation_survives_failed_metadata_refresh() {
        let tab = HostedTab {
            page: Some(TabId("view-1".into())),
            info: TabInfo {
                url: "about:blank".into(),
                title: "Before navigation".into(),
                revision: 7,
                can_go_back: false,
                can_go_forward: false,
            },
            base: 4,
        };
        let answer = Answer::after_page_call(
            &tab,
            HostResult::Done,
            None,
            Err(EngineError::Timeout("read tab info".into())),
        )
        .unwrap();
        assert!(matches!(answer.outcome, HostResult::Done));
        assert_eq!(answer.revision, 7);
        let state = answer.state.unwrap();
        assert_eq!(state.page, tab.page);
        assert_eq!(state.info.title, tab.info.title);
    }
}
