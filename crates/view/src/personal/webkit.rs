//! A single personal WebKit tab outside the hosted workspace.
use super::*;
pub use clast_browser_engine_webkit::{LoadPhase, TabMetadata};
use clast_browser_engine_webkit::{WebKitContext, WebKitEngine};
use objc2::{MainThreadMarker, rc::Retained};
use objc2_app_kit::NSView;

pub struct PrivatePage {
    context: Arc<WebKitContext>,
    tab: TabId,
    dialogs: tokio::task::JoinHandle<()>,
}

impl Drop for PrivatePage {
    fn drop(&mut self) {
        self.dialogs.abort();
    }
}

impl PrivatePage {
    pub fn open(mtm: MainThreadMarker) -> impl Future<Output = EngineResult<Self>> + Send {
        let engine = WebKitEngine::new(mtm);
        async move {
            let context = Arc::new(engine.create_context().await?);
            // One page and no tab strip: a page's new window has no place.
            context.refuse_popups();
            let tab = context.open_tab(None).await?;
            // This personal view has no dialog sheet. Refuse prompts so the
            // renderer never waits indefinitely for an answer.
            let mut events = context.events()?;
            let weak = Arc::downgrade(&context);
            let dialogs = tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(TabEvent {
                            tab,
                            kind: TabEventKind::DialogOpened(..),
                        }) => {
                            let Some(context) = weak.upgrade() else { break };
                            let _ = context.answer_dialog(&tab, false, None).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        _ => {}
                    }
                }
            });
            Ok(Self {
                context,
                tab,
                dialogs,
            })
        }
    }

    pub fn view(&self, mtm: MainThreadMarker) -> EngineResult<Retained<NSView>> {
        self.context.view(mtm, &self.tab).map(Retained::into_super)
    }

    pub fn updates(&self) -> tokio::sync::broadcast::Receiver<(TabId, TabMetadata)> {
        self.context.tab_updates()
    }

    pub async fn navigate(&self, action: crate::ViewNavigation) -> EngineResult<()> {
        match action {
            crate::ViewNavigation::Address(url) => self.context.navigate(&self.tab, &url).await,
            crate::ViewNavigation::Back => self.context.back(&self.tab).await,
            crate::ViewNavigation::Forward => self.context.forward(&self.tab).await,
            crate::ViewNavigation::Reload => self.context.reload(&self.tab).await,
        }
    }

    pub async fn stop(&self) -> EngineResult<()> {
        self.context.stop(&self.tab).await
    }
}
