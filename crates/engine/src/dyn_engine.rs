//! [`Engine`] and [`Context`] behind a pointer, so code that works with any
//! engine is compiled once instead of once for each engine. Every call goes
//! to the engine it wraps, which keeps its own defaults and overrides; an
//! async call costs one boxed future.

use std::any::Any;
use std::pin::Pin;

use super::*;

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Any [`Engine`], with its type erased.
pub struct DynEngine {
    engine: Box<dyn ErasedEngine>,
    /// [`Engine::forget_cookies`] of the wrapped engine, which has no
    /// receiver to reach it through.
    forget_cookies: fn(&mut SiteData, &[CookieKey]),
}

impl DynEngine {
    /// Wraps `engine`; one that is wrapped already stays as it is.
    pub fn new<E: Engine>(engine: E) -> Self {
        let mut engine = Some(engine);
        let wrapped = (&mut engine as &mut dyn Any)
            .downcast_mut::<Option<Self>>()
            .and_then(Option::take);
        match (wrapped, engine) {
            (Some(wrapped), _) => wrapped,
            (None, Some(engine)) => Self {
                engine: Box::new(engine),
                forget_cookies: E::forget_cookies,
            },
            (None, None) => unreachable!("only a wrapped engine is taken"),
        }
    }

    /// [`Engine::forget_cookies`] of the wrapped engine, to call also once
    /// the engine is gone. The trait's own function has no receiver, so on
    /// this type it does nothing.
    pub fn forget_cookies_fn(&self) -> fn(&mut SiteData, &[CookieKey]) {
        self.forget_cookies
    }
}

trait ErasedEngine: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn capabilities(&self) -> &'static [Capability];
    fn listening_ports(&self) -> &[u16];
    fn create_context(&self) -> Boxed<'_, Result<DynContext>>;
    fn exited(&self) -> bool;
    fn close(&self) -> Boxed<'_, ()>;
    fn process_stats(&self) -> Boxed<'_, Result<Vec<ProcessStats>>>;
}

impl<E: Engine> ErasedEngine for E {
    fn name(&self) -> &'static str {
        Engine::name(self)
    }

    fn capabilities(&self) -> &'static [Capability] {
        Engine::capabilities(self)
    }

    fn listening_ports(&self) -> &[u16] {
        Engine::listening_ports(self)
    }

    fn create_context(&self) -> Boxed<'_, Result<DynContext>> {
        Box::pin(async { Ok(DynContext(Box::new(Engine::create_context(self).await?))) })
    }

    fn exited(&self) -> bool {
        Engine::exited(self)
    }

    fn close(&self) -> Boxed<'_, ()> {
        Box::pin(Engine::close(self))
    }

    fn process_stats(&self) -> Boxed<'_, Result<Vec<ProcessStats>>> {
        Box::pin(Engine::process_stats(self))
    }
}

// Clippy names a method that is missing here. It would compile and run the
// trait's default, never the engine's own.
#[deny(clippy::missing_trait_methods)]
impl Engine for DynEngine {
    type Context = DynContext;

    fn name(&self) -> &'static str {
        self.engine.name()
    }

    fn capabilities(&self) -> &'static [Capability] {
        self.engine.capabilities()
    }

    fn listening_ports(&self) -> &[u16] {
        self.engine.listening_ports()
    }

    fn create_context(&self) -> impl Future<Output = Result<DynContext>> + Send {
        self.engine.create_context()
    }

    fn exited(&self) -> bool {
        self.engine.exited()
    }

    fn close(&self) -> impl Future<Output = ()> + Send {
        self.engine.close()
    }

    fn process_stats(&self) -> impl Future<Output = Result<Vec<ProcessStats>>> + Send {
        self.engine.process_stats()
    }

    /// Does nothing: [`DynEngine::forget_cookies_fn`] has the wrapped engine's.
    fn forget_cookies(_data: &mut SiteData, _keys: &[CookieKey]) {}
}

/// A [`Context`] of any engine, with its type erased.
pub struct DynContext(Box<dyn ErasedContext>);

/// The erased trait, and any context as one: each async method of
/// [`context_methods`] with its references under the one lifetime `$a`,
/// which its boxed future borrows for.
macro_rules! erased {
    ($a:lifetime $(fn $name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {
        trait ErasedContext: Send + Sync + 'static {
            fn observe_tabs(&self, observer: TabObserver);
            fn set_app_requests(&self, requests: Arc<dyn AppRequests>);
            fn downloads_pending(&self) -> bool;
            fn input_path(&self) -> &'static str;
            fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()>;
            fn events(&self) -> Result<tokio::sync::broadcast::Receiver<TabEvent>>;
            $(fn $name<$a>(&$a self, $($arg: $ty),*) -> Boxed<$a, $out>;)*
        }

        impl<C: Context> ErasedContext for C {
            fn observe_tabs(&self, observer: TabObserver) {
                Context::observe_tabs(self, observer);
            }

            fn set_app_requests(&self, requests: Arc<dyn AppRequests>) {
                Context::set_app_requests(self, requests);
            }

            fn downloads_pending(&self) -> bool {
                Context::downloads_pending(self)
            }

            fn input_path(&self) -> &'static str {
                Context::input_path(self)
            }

            fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()> {
                Context::set_max_loaded_tabs(self, max)
            }

            fn events(&self) -> Result<tokio::sync::broadcast::Receiver<TabEvent>> {
                Context::events(self)
            }

            $(fn $name<$a>(&$a self, $($arg: $ty),*) -> Boxed<$a, $out> {
                Box::pin(Context::$name(self, $($arg),*))
            })*
        }
    };
}

macro_rules! forwarded {
    ($a:lifetime $(fn $name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {
        #[deny(clippy::missing_trait_methods)]
        impl Context for DynContext {
            fn observe_tabs(&self, observer: TabObserver) {
                self.0.observe_tabs(observer);
            }

            fn set_app_requests(&self, requests: Arc<dyn AppRequests>) {
                self.0.set_app_requests(requests);
            }

            fn downloads_pending(&self) -> bool {
                self.0.downloads_pending()
            }

            fn input_path(&self) -> &'static str {
                self.0.input_path()
            }

            fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()> {
                self.0.set_max_loaded_tabs(max)
            }

            fn events(&self) -> Result<tokio::sync::broadcast::Receiver<TabEvent>> {
                self.0.events()
            }

            $(fn $name(&self, $($arg: $ty),*) -> impl Future<Output = $out> + Send {
                // The boxed future borrows for one lifetime no argument
                // names; the block holds the arguments themselves.
                async move { self.0.$name($($arg),*).await }
            })*
        }
    };
}

/// Each async method of [`Context`], handed to the macro `$then` with `$a`
/// as the lifetime of its references. A method left out here would fall
/// back to the trait's default on [`DynContext`] and never reach the
/// engine's own, so Clippy refuses that (`missing_trait_methods`).
macro_rules! context_methods {
    ($then:ident, $a:lifetime) => { $then! { $a
    fn open_tab(url: Option<&$a str>) -> Result<TabId>;
    fn tab_info(tab: &$a TabId) -> Result<TabInfo>;
    fn list_tabs() -> Result<Vec<(TabId, TabInfo)>>;
    fn close_tab(tab: &$a TabId) -> Result<()>;
    fn navigate(tab: &$a TabId, url: &$a str) -> Result<()>;
    fn set_viewport(tab: &$a TabId, viewport: Option<Viewport>) -> Result<()>;
    fn emulate_media(tab: &$a TabId, features: MediaFeatures) -> Result<()>;
    fn change_certificate_hosts(
        change: crate::certificate_hosts::CertificateHostChange
    ) -> Result<std::result::Result<crate::CertificateHosts, String>>;
    fn run_page_script(
        tab: &$a TabId,
        source: &$a str,
        timeout: Duration
    ) -> Result<(String, PageScriptValue)>;
    fn wait_page_script_idle(tab: &$a TabId) -> Result<()>;
    fn change_request_rules(
        tab: &$a TabId,
        change: crate::request_rules::RuleChange
    ) -> Result<std::result::Result<RequestRules, String>>;
    fn emulate_device(tab: &$a TabId, size: Option<Viewport>, device: DeviceEmulation) -> Result<()>;
    fn emulate_network(tab: &$a TabId, conditions: NetworkConditions) -> Result<()>;
    fn change_setup(
        tab: &$a TabId,
        change: crate::test_setup::SetupChange
    ) -> Result<std::result::Result<TestSetup, String>>;
    fn back(tab: &$a TabId) -> Result<()>;
    fn forward(tab: &$a TabId) -> Result<()>;
    fn reload(tab: &$a TabId) -> Result<()>;
    fn stop(tab: &$a TabId) -> Result<()>;
    fn snapshot(tab: &$a TabId) -> Result<PageSnapshot>;
    fn snapshot_root(tab: &$a TabId, r: &$a str) -> Result<PageSnapshot>;
    fn snapshot_with_revealed_passwords(
        tab: &$a TabId,
        root: Option<&$a str>
    ) -> Result<PageSnapshot>;
    fn snapshot_and_hidden(
        tab: &$a TabId,
        root: Option<&$a str>
    ) -> Result<(PageSnapshot, Vec<String>)>;
    fn click(tab: &$a TabId, r: &$a str) -> Result<()>;
    fn type_text(tab: &$a TabId, r: &$a str, text: &$a str) -> Result<()>;
    fn press(tab: &$a TabId, r: Option<&$a str>, key: &$a Chord) -> Result<()>;
    fn key_down(tab: &$a TabId, key: &$a HeldKey) -> Result<()>;
    fn key_up(tab: &$a TabId, key: &$a HeldKey) -> Result<()>;
    fn release_keys(tab: &$a TabId) -> Result<()>;
    fn select_tab(tab: &$a TabId) -> Result<()>;
    fn fill(tab: &$a TabId, r: &$a str, text: &$a str) -> Result<String>;
    fn bind_login(tab: &$a TabId, r: &$a str) -> Result<LoginBinding>;
    fn fill_login(tab: &$a TabId, binding: &$a str, username: &$a str) -> Result<()>;
    fn select_option(tab: &$a TabId, r: &$a str, option: &$a str) -> Result<SelectedOption>;
    fn paste(tab: &$a TabId, r: Option<&$a str>, text: &$a str) -> Result<()>;
    fn upload(tab: &$a TabId, r: &$a str, files: &$a [UploadFile]) -> Result<()>;
    fn pointer(
        tab: &$a TabId,
        r: &$a str,
        pointer: &$a Pointer,
        frame: PointFrame
    ) -> Result<()>;
    fn drive(tab: &$a TabId, input: &$a DriveInput) -> Result<Driven>;
    fn undo(tab: &$a TabId, input: &$a DriveInput) -> Result<Driven>;
    fn drive_popups(tab: &$a TabId, input: &$a DriveInput) -> Result<Driven>;
    fn drive_press(
        tab: &$a TabId,
        input: &$a DriveInput,
        press: Press,
        popups: bool
    ) -> Result<Driven>;
    fn frames(tab: &$a TabId) -> Result<FrameStream>;
    fn changes(tab: &$a TabId) -> Result<Changes>;
    fn viewport(tab: &$a TabId) -> Result<[f64; 2]>;
    fn dialog(tab: &$a TabId) -> Result<Option<Dialog>>;
    fn opening(tab: &$a TabId) -> Result<bool>;
    fn loading(tab: &$a TabId) -> Result<bool>;
    fn crashed(tab: &$a TabId) -> Result<bool>;
    fn opened_behind(tab: &$a TabId) -> Result<bool>;
    fn identified_dialog(tab: &$a TabId) -> Result<Option<(u64, Dialog)>>;
    fn answer_identified_dialog(
        tab: &$a TabId,
        id: u64,
        accept: bool,
        text: Option<&$a str>
    ) -> Result<()>;
    fn answer_dialog(tab: &$a TabId, accept: bool, text: Option<&$a str>) -> Result<()>;
    fn screenshot(tab: &$a TabId, area: &$a Area) -> Result<Screenshot>;
    fn watch_frame(tab: &$a TabId) -> Result<Screenshot>;
    fn note_viewport(tab: &$a TabId) -> Result<Screenshot>;
    fn console(tab: &$a TabId) -> Result<Recorded<ConsoleMessage>>;
    fn network(tab: &$a TabId) -> Result<Recorded<NetworkRequest>>;
    fn unload_idle(idle: Duration) -> Result<Vec<TabId>>;
    fn freeze_idle(idle: Duration) -> Result<Vec<TabId>>;
    fn wake(tab: &$a TabId) -> Result<()>;
    fn carry() -> Result<Carried>;
    fn adopt_unloaded(carried: Carried) -> Result<()>;
    fn copy_cookies(cookies: &$a [Cookie]) -> Result<CookieCopy>;
    fn delete_cookies(keys: &$a [CookieKey]) -> Result<()>;
    fn save_sign_in(origins: &$a [String]) -> Result<SignInState>;
    fn restore_sign_in(state: &$a SignInState) -> Result<std::result::Result<(), String>>;
    fn pick_start(tab: &$a TabId) -> Result<()>;
    fn pick_start_with_revealed_passwords(tab: &$a TabId) -> Result<()>;
    fn pick_cancel(tab: &$a TabId) -> Result<()>;
    fn picking(tab: &$a TabId) -> Result<bool>;
    fn has_picked_ref(tab: &$a TabId, reference: &$a str, revision: u64) -> Result<bool>;
    fn picked_anchor(
        tab: &$a TabId,
        reference: &$a str,
        revision: u64
    ) -> Result<Option<String>>;
    fn find_anchor(tab: &$a TabId, anchor: &$a str) -> Result<Option<String>>;
    fn lookup_anchor(tab: &$a TabId, anchor: &$a str) -> Result<AnchorMatch>;
    fn set_overlay(
        tab: &$a TabId,
        layer: &$a str,
        revision: u64,
        items: &$a [OverlayItem]
    ) -> Result<OverlayPlacement>;
    fn clear_overlay(tab: &$a TabId, layer: &$a str) -> Result<()>;
    fn set_markers(
        tab: &$a TabId,
        revision: Option<u64>,
        markers: &$a [MarkerTarget]
    ) -> Result<MarkerPlacement>;
    fn set_note_markers(
        tab: &$a TabId,
        revision: Option<u64>,
        markers: &$a [MarkerTarget],
        unresolved: bool
    ) -> Result<MarkerPlacement>;
    fn usage() -> Result<Usage>;
    fn tab_stats() -> Result<Vec<(TabId, TabStats)>>;
    fn locate(tab: &$a TabId, selector: &$a str) -> Result<Option<Located>>;
    fn frame_of(tab: &$a TabId, r: &$a str) -> Result<Option<String>>;
    fn is_visible(tab: &$a TabId, r: &$a str) -> Result<bool>;
    fn describe(tab: &$a TabId, r: &$a str) -> Result<Described>;
    fn inspect(
        tab: &$a TabId,
        target: &$a InspectTarget,
        options: &$a InspectOptions
    ) -> Result<Option<Inspected>>;
    fn check_accessibility(tab: &$a TabId) -> Result<AccessibilityReport>;
    fn live_selector_count(
        tab: &$a TabId,
        selector: &$a str,
        origin: &$a str
    ) -> Result<Option<u32>>;
    fn hold_live_tab(tab: &$a TabId) -> Result<Option<Box<dyn Send>>>;
    fn forget_refs(tab: &$a TabId) -> Result<()>;
    fn still_open(tab: &$a TabId) -> Result<()>;
    fn response_body(tab: &$a TabId, request: &$a str, max_bytes: usize) -> Result<ResponseBody>;
    fn request_details(tab: &$a TabId, request: &$a str) -> Result<RequestDetails>;
    fn scripts(
        tab: &$a TabId,
        query: &$a ScriptQuery,
        until: std::time::Instant
    ) -> Result<PageScripts>;
    fn traffic_point(tab: &$a TabId) -> Result<TrafficPoint>;
    fn network_since(tab: &$a TabId, since: Option<TrafficPoint>) -> Result<Traffic>;
    fn brief_traffic(tab: &$a TabId, credential_header: fn(&str) -> bool) -> Result<BriefTraffic>;
    fn network_messages(
        tab: &$a TabId,
        request: &$a str,
        since: Option<TrafficPoint>
    ) -> Result<Messages>;
    fn hidden_by_app(
        tab: &$a TabId,
        texts: &$a [ShownText]
    ) -> Result<Option<Vec<String>>>;
    fn typed_passwords(tab: &$a TabId) -> Result<Vec<String>>;
    fn trace_start(tab: &$a TabId) -> Result<()>;
    fn trace_stop(tab: &$a TabId, out: &$a Path) -> Result<TraceSummary>;
    fn record_start(tab: &$a TabId, out: &$a Path) -> Result<()>;
    fn record_stop(tab: &$a TabId) -> Result<Recording>;
    } };
}

context_methods!(erased, 'a);
context_methods!(forwarded, '_);

#[cfg(test)]
mod tests {
    use crate::*;

    struct Native;
    struct NativeContext;

    async fn unsupported<T>() -> Result<T> {
        Err(EngineError::Unsupported(Capability::Stats))
    }

    impl Engine for Native {
        type Context = NativeContext;

        fn name(&self) -> &'static str {
            "native"
        }

        fn capabilities(&self) -> &'static [Capability] {
            &[Capability::Stats]
        }

        async fn create_context(&self) -> Result<NativeContext> {
            Ok(NativeContext)
        }

        fn forget_cookies(data: &mut SiteData, _keys: &[CookieKey]) {
            data.cookies.clear();
        }
    }

    impl Context for NativeContext {
        fn open_tab(&self, _url: Option<&str>) -> impl Future<Output = Result<TabId>> + Send {
            unsupported()
        }

        fn tab_info(&self, _tab: &TabId) -> impl Future<Output = Result<TabInfo>> + Send {
            unsupported()
        }

        async fn list_tabs(&self) -> Result<Vec<(TabId, TabInfo)>> {
            Ok(Vec::new())
        }

        fn close_tab(&self, _tab: &TabId) -> impl Future<Output = Result<()>> + Send {
            unsupported()
        }

        fn navigate(&self, _tab: &TabId, _url: &str) -> impl Future<Output = Result<()>> + Send {
            unsupported()
        }

        fn snapshot(&self, _tab: &TabId) -> impl Future<Output = Result<PageSnapshot>> + Send {
            unsupported()
        }

        fn click(&self, _tab: &TabId, _r: &str) -> impl Future<Output = Result<()>> + Send {
            unsupported()
        }

        fn type_text(
            &self,
            _tab: &TabId,
            _r: &str,
            _text: &str,
        ) -> impl Future<Output = Result<()>> + Send {
            unsupported()
        }

        fn screenshot(
            &self,
            _tab: &TabId,
            _area: &Area,
        ) -> impl Future<Output = Result<Screenshot>> + Send {
            unsupported()
        }

        // Overrides of defaults: the wrapper must reach these, not the
        // trait's own.
        fn input_path(&self) -> &'static str {
            "native"
        }

        fn unload_idle(&self, _idle: Duration) -> impl Future<Output = Result<Vec<TabId>>> + Send {
            unsupported()
        }
    }

    #[tokio::test]
    async fn a_wrapped_engine_answers_as_itself_however_often_it_is_wrapped() {
        let engine = DynEngine::new(DynEngine::new(Native));
        assert_eq!(engine.name(), "native");
        assert_eq!(engine.capabilities(), &[Capability::Stats]);

        let mut data = SiteData {
            cookies: vec![serde_json::Value::Null],
            ..SiteData::default()
        };
        engine.forget_cookies_fn()(&mut data, &[]);
        assert!(data.cookies.is_empty());

        let context = engine.create_context().await.unwrap();
        assert_eq!(context.input_path(), "native");
        assert!(context.list_tabs().await.unwrap().is_empty());
        assert!(context.unload_idle(Duration::ZERO).await.is_err());
        // A default the engine left alone still answers as the default.
        assert!(
            context
                .freeze_idle(Duration::ZERO)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
