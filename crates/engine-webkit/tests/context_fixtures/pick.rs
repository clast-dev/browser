//! The picker without a window: cancelling, what the page's scripts cannot
//! do to it, and a start dropped midway. `native_fixtures` picks with native
//! clicks.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context as TaskContext, Waker};
use std::time::Duration;

use clast_browser_engine::{Capability, Context, Engine, EngineError, TabEventKind, TabId};
use clast_browser_engine_webkit::{Mouse, WebKitContext, WebKitEngine};
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_foundation::NSRunLoop;
use objc2_web_kit::WKWebView;
use tokio::runtime::Runtime;
use tokio::sync::broadcast::Receiver;

use super::{eval, fixture_url, ref_of, run_on_worker, wait};

const HTML: &str = "document.documentElement.outerHTML";

pub(super) fn exercise_pick(mtm: MainThreadMarker, runtime: &Runtime, run_loop: &NSRunLoop) {
    let engine = WebKitEngine::new(mtm);
    run_on_worker(runtime, run_loop, picker_cancels_once(engine));
    let engine = WebKitEngine::new(mtm);
    let (context, tab) = run_on_worker(runtime, run_loop, async move {
        let context = engine.create_context().await.unwrap();
        let tab = context
            .open_tab(Some(&fixture_url("counter.html")))
            .await
            .unwrap();
        (Arc::new(context), tab)
    });
    let view = context.view(mtm, &tab).unwrap();
    let mut events = context.events().unwrap();
    let page = Page {
        runtime,
        run_loop,
        context: &context,
        tab: &tab,
        view: &view,
    };
    page.page_scripts_cannot_forge_a_pick(&mut events);
    page.a_start_dropped_midway_leaves_the_tab_usable(&mut events);
    assert!(view.window().is_none(), "the tab stays unparented");
}

async fn picker_cancels_once(engine: WebKitEngine) {
    let context = engine.create_context().await.unwrap();
    let tab = context
        .open_tab(Some(&fixture_url("counter.html")))
        .await
        .unwrap();
    context.pick_start(&tab).await.unwrap();
    let mut events = context.events().unwrap();
    assert!(engine.capabilities().contains(&Capability::Pick));
    assert!(matches!(
        context.pick_start(&tab).await,
        Err(EngineError::Busy(_))
    ));
    context.pick_cancel(&tab).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.tab, tab);
    assert_eq!(event.kind, TabEventKind::PickCancelled);
    context.pick_cancel(&tab).await.unwrap();
    assert!(events.try_recv().is_err());
    context.pick_start(&tab).await.unwrap();
    context
        .navigate(&tab, &fixture_url("other.html"))
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.tab, tab);
    assert_eq!(event.kind, TabEventKind::PickCancelled);
    assert!(events.try_recv().is_err());
    println!("picker_cancels_once passed (explicit cancel and navigation)");
}

struct Page<'a> {
    runtime: &'a Runtime,
    run_loop: &'a NSRunLoop,
    context: &'a Arc<WebKitContext>,
    tab: &'a TabId,
    view: &'a WKWebView,
}

type Events = Receiver<clast_browser_engine::TabEvent>;

impl Page<'_> {
    fn eval(&self, script: &str) -> String {
        eval(self.run_loop, self.view, script)
    }

    fn start_operation(&self) -> impl Future<Output = ()> + Send + 'static {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        async move { context.pick_start(&tab).await.unwrap() }
    }

    fn start(&self) {
        run_on_worker(self.runtime, self.run_loop, self.start_operation());
    }

    fn cancel(&self, events: &mut Events) {
        let (context, tab) = (self.context.clone(), self.tab.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            context.pick_cancel(&tab).await.unwrap();
        });
        self.cancelled(events);
    }

    fn cancelled(&self, events: &mut Events) {
        let event = wait(self.run_loop, || events.try_recv().ok());
        assert_eq!(&event.tab, self.tab);
        assert_eq!(event.kind, TabEventKind::PickCancelled);
    }

    fn page_scripts_cannot_forge_a_pick(&self, events: &mut Events) {
        let before = self.eval(HTML);
        self.start();
        assert_eq!(
            self.eval(
                r#"
                (() => {
                    const picker = globalThis.__clastPicker;
                    const handler = window.webkit?.messageHandlers?.clastPick;
                    picker?.cancel(1);
                    handler?.postMessage(JSON.stringify({
                        id: 1, result: { kind: 'pick', x: 1, y: 1, width: 10, height: 10 },
                        reference: 1
                    }));
                    document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }));
                    document.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
                    return typeof picker + ':' + typeof handler;
                })()
                "#
            ),
            "undefined:undefined"
        );
        assert!(events.try_recv().is_err(), "page scripts settled the pick");
        let during = self.eval(HTML);
        assert_ne!(during, before);
        self.eval("dispatchEvent(new Event('pagehide')); 'ok'");
        assert_eq!(
            self.eval(HTML),
            during,
            "synthetic pagehide removed the overlay"
        );
        self.cancel(events);
        assert_eq!(self.eval(HTML), before);
        println!("page_scripts_cannot_forge_a_pick passed");
    }

    fn a_start_dropped_midway_leaves_the_tab_usable(&self, events: &mut Events) {
        let before = self.eval(HTML);
        let start = queue_operation(self.runtime, self.start_operation());
        // The start block is already queued. Drop its receiver in the next
        // main-queue block, before WebKit can dispatch the evaluation reply.
        DispatchQueue::main().exec_async(move || drop(start));
        self.cancelled(events);
        assert_eq!(self.eval(HTML), before);

        // The next pick starts and a click picks.
        let (context, tab) = (self.context.clone(), self.tab.clone());
        let button = run_on_worker(self.runtime, self.run_loop, async move {
            let text = context.snapshot(&tab).await.unwrap().text;
            let line = text.lines().find(|line| line.contains("Add one"));
            ref_of(line.unwrap()).to_owned()
        });
        self.start();
        let (context, tab, reference) = (self.context.clone(), self.tab.clone(), button.clone());
        run_on_worker(self.runtime, self.run_loop, async move {
            let at = context
                .place(&tab, &reference, vec![[0.5, 0.5]], false, true, true)
                .await
                .unwrap()
                .points[0];
            context.mouse(&tab, Mouse::Down(at)).await.unwrap();
            context.mouse(&tab, Mouse::Up(at)).await.unwrap();
        });
        let event = wait(self.run_loop, || events.try_recv().ok());
        assert!(
            matches!(&event.kind, TabEventKind::Picked { r#ref, .. } if *r#ref == button),
            "{event:?}"
        );
        assert_eq!(self.eval(HTML), before);
        println!("a_start_dropped_midway_leaves_the_tab_usable passed");
    }
}

fn queue_operation<F: Future>(runtime: &Runtime, operation: F) -> std::pin::Pin<Box<F>> {
    let _tokio = runtime.enter();
    let mut operation = Box::pin(operation);
    let mut cx = TaskContext::from_waker(Waker::noop());
    assert!(operation.as_mut().poll(&mut cx).is_pending());
    operation
}
