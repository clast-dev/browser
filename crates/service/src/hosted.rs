//! Per-workspace engine selection (#676): a workspace's context is either
//! the service's own engine's or a hosted one, whose tabs live in an app
//! that connects as the workspace's host. [`Ctx`] is that choice as a
//! [`Context`], so everything else in the service runs unchanged on either.

use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use clast_browser_engine::certificate_hosts::CertificateHostChange;
use clast_browser_engine::request_rules::RuleChange;
use clast_browser_engine::test_setup::SetupChange;
use clast_browser_engine::{
    AccessibilityReport, AnchorMatch, Area, Carried, CertificateHosts, Changes, Chord,
    ConsoleMessage, Context, Cookie, CookieCopy, CookieKey, Described, DeviceEmulation, Dialog,
    DriveInput, Driven, FrameStream, HeldKey, InspectOptions, InspectTarget, Inspected, Located,
    LoginBinding, MarkerPlacement, MarkerTarget, MediaFeatures, Messages, NetworkConditions,
    NetworkRequest, OverlayItem, OverlayPlacement, PageScriptValue, PageScripts, PageSnapshot,
    PointFrame, Pointer, Press, Recorded, Recording, RequestDetails, RequestRules, ResponseBody,
    Result, Screenshot, ScriptQuery, SelectedOption, ShownText, SignInState, TabEvent, TabId,
    TabInfo, TabObserver, TabStats, TestSetup, TraceSummary, Traffic, TrafficPoint, UploadFile,
    Usage, Viewport,
};
use clast_browser_engine_hosted::HostedContext;
use std::sync::Arc;
use tokio::sync::broadcast;

pub(crate) enum Ctx<C> {
    Local(C),
    Hosted(Arc<HostedContext>),
}

/// Forwards each listed async method to whichever context `self` holds.
macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(
            fn $name(&self, $($arg: $ty),*) -> impl Future<Output = Result<$ret>> + Send {
                async move {
                    match self {
                        Ctx::Local(c) => c.$name($($arg),*).await,
                        Ctx::Hosted(c) => c.$name($($arg),*).await,
                    }
                }
            }
        )*
    };
}

// Clippy names a method that is missing here. It would compile and run the
// trait's default, never the engine's own.
#[deny(clippy::missing_trait_methods)]
impl<C: Context> Context for Ctx<C> {
    fn observe_tabs(&self, observer: TabObserver) {
        match self {
            Ctx::Local(c) => c.observe_tabs(observer),
            Ctx::Hosted(c) => c.observe_tabs(observer),
        }
    }

    fn set_app_requests(&self, requests: Arc<dyn clast_browser_engine::AppRequests>) {
        if let Ctx::Local(c) = self {
            c.set_app_requests(requests);
        }
    }

    fn downloads_pending(&self) -> bool {
        matches!(self, Ctx::Local(c) if c.downloads_pending())
    }

    fn input_path(&self) -> &'static str {
        match self {
            Ctx::Local(c) => c.input_path(),
            Ctx::Hosted(c) => c.input_path(),
        }
    }

    forward! {
        open_tab(url: Option<&str>) -> TabId;
        tab_info(tab: &TabId) -> TabInfo;
        list_tabs() -> Vec<(TabId, TabInfo)>;
        close_tab(tab: &TabId) -> ();
        navigate(tab: &TabId, url: &str) -> ();
        set_viewport(tab: &TabId, viewport: Option<Viewport>) -> ();
        emulate_media(tab: &TabId, features: MediaFeatures) -> ();
        change_certificate_hosts(change: CertificateHostChange) -> std::result::Result<CertificateHosts, String>;
        run_page_script(tab: &TabId, source: &str, timeout: Duration) -> (String, PageScriptValue);
        wait_page_script_idle(tab: &TabId) -> ();
        emulate_device(tab: &TabId, size: Option<Viewport>, device: DeviceEmulation) -> ();
        emulate_network(tab: &TabId, conditions: NetworkConditions) -> ();
        change_setup(tab: &TabId, change: SetupChange) -> std::result::Result<TestSetup, String>;
        change_request_rules(tab: &TabId, change: RuleChange) -> std::result::Result<RequestRules, String>;
        back(tab: &TabId) -> ();
        forward(tab: &TabId) -> ();
        reload(tab: &TabId) -> ();
        stop(tab: &TabId) -> ();
        snapshot(tab: &TabId) -> PageSnapshot;
        snapshot_root(tab: &TabId, r: &str) -> PageSnapshot;
        snapshot_with_revealed_passwords(tab: &TabId, root: Option<&str>) -> PageSnapshot;
        snapshot_and_hidden(tab: &TabId, root: Option<&str>) -> (PageSnapshot, Vec<String>);
        click(tab: &TabId, r: &str) -> ();
        type_text(tab: &TabId, r: &str, text: &str) -> ();
        press(tab: &TabId, r: Option<&str>, key: &Chord) -> ();
        fill(tab: &TabId, r: &str, text: &str) -> String;
        bind_login(tab: &TabId, r: &str) -> LoginBinding;
        fill_login(tab: &TabId, binding: &str, username: &str) -> ();
        select_option(tab: &TabId, r: &str, option: &str) -> SelectedOption;
        paste(tab: &TabId, r: Option<&str>, text: &str) -> ();
        upload(tab: &TabId, r: &str, files: &[UploadFile]) -> ();
        pointer(tab: &TabId, r: &str, pointer: &Pointer, frame: PointFrame) -> ();
        dialog(tab: &TabId) -> Option<Dialog>;
        answer_dialog(tab: &TabId, accept: bool, text: Option<&str>) -> ();
        identified_dialog(tab: &TabId) -> Option<(u64, Dialog)>;
        opening(tab: &TabId) -> bool;
        loading(tab: &TabId) -> bool;
        crashed(tab: &TabId) -> bool;
        opened_behind(tab: &TabId) -> bool;
        answer_identified_dialog(tab: &TabId, id: u64, accept: bool, text: Option<&str>) -> ();
        key_down(tab: &TabId, key: &HeldKey) -> ();
        key_up(tab: &TabId, key: &HeldKey) -> ();
        release_keys(tab: &TabId) -> ();
        select_tab(tab: &TabId) -> ();
        screenshot(tab: &TabId, area: &Area) -> Screenshot;
        watch_frame(tab: &TabId) -> Screenshot;
        note_viewport(tab: &TabId) -> Screenshot;
        console(tab: &TabId) -> Recorded<ConsoleMessage>;
        network(tab: &TabId) -> Recorded<NetworkRequest>;
        unload_idle(idle: Duration) -> Vec<TabId>;
        freeze_idle(idle: Duration) -> Vec<TabId>;
        wake(tab: &TabId) -> ();
        pick_start(tab: &TabId) -> ();
        pick_start_with_revealed_passwords(tab: &TabId) -> ();
        pick_cancel(tab: &TabId) -> ();
        picking(tab: &TabId) -> bool;
        has_picked_ref(tab: &TabId, reference: &str, revision: u64) -> bool;
        picked_anchor(tab: &TabId, reference: &str, revision: u64) -> Option<String>;
        find_anchor(tab: &TabId, anchor: &str) -> Option<String>;
        lookup_anchor(tab: &TabId, anchor: &str) -> AnchorMatch;
        set_overlay(tab: &TabId, layer: &str, revision: u64, items: &[OverlayItem]) -> OverlayPlacement;
        clear_overlay(tab: &TabId, layer: &str) -> ();
        set_markers(tab: &TabId, revision: Option<u64>, markers: &[MarkerTarget]) -> MarkerPlacement;
        set_note_markers(tab: &TabId, revision: Option<u64>, markers: &[MarkerTarget], unresolved: bool) -> MarkerPlacement;
        usage() -> Usage;
        tab_stats() -> Vec<(TabId, TabStats)>;
        carry() -> Carried;
        adopt_unloaded(carried: Carried) -> ();
        copy_cookies(cookies: &[Cookie]) -> CookieCopy;
        delete_cookies(keys: &[CookieKey]) -> ();
        save_sign_in(origins: &[String]) -> SignInState;
        restore_sign_in(state: &SignInState) -> std::result::Result<(), String>;
        locate(tab: &TabId, selector: &str) -> Option<Located>;
        is_visible(tab: &TabId, r: &str) -> bool;
        describe(tab: &TabId, r: &str) -> Described;
        frame_of(tab: &TabId, r: &str) -> Option<String>;
        inspect(tab: &TabId, target: &InspectTarget, options: &InspectOptions) -> Option<Inspected>;
        check_accessibility(tab: &TabId) -> AccessibilityReport;
        live_selector_count(tab: &TabId, selector: &str, origin: &str) -> Option<u32>;
        hold_live_tab(tab: &TabId) -> Option<Box<dyn Send>>;
        forget_refs(tab: &TabId) -> ();
        still_open(tab: &TabId) -> ();
        response_body(tab: &TabId, request: &str, max_bytes: usize) -> ResponseBody;
        request_details(tab: &TabId, request: &str) -> RequestDetails;
        traffic_point(tab: &TabId) -> TrafficPoint;
        network_since(tab: &TabId, since: Option<TrafficPoint>) -> Traffic;
        brief_traffic(tab: &TabId, credential_header: fn(&str) -> bool) -> clast_browser_engine::BriefTraffic;
        network_messages(tab: &TabId, request: &str, since: Option<TrafficPoint>) -> Messages;
        scripts(tab: &TabId, query: &ScriptQuery, until: Instant) -> PageScripts;
        hidden_by_app(tab: &TabId, texts: &[ShownText]) -> Option<Vec<String>>;
        typed_passwords(tab: &TabId) -> Vec<String>;
        trace_start(tab: &TabId) -> ();
        trace_stop(tab: &TabId, out: &Path) -> TraceSummary;
        record_start(tab: &TabId, out: &Path) -> ();
        record_stop(tab: &TabId) -> Recording;
        drive(tab: &TabId, input: &DriveInput) -> Driven;
        undo(tab: &TabId, input: &DriveInput) -> Driven;
        drive_popups(tab: &TabId, input: &DriveInput) -> Driven;
        drive_press(tab: &TabId, input: &DriveInput, press: Press, popups: bool) -> Driven;
        frames(tab: &TabId) -> FrameStream;
        changes(tab: &TabId) -> Changes;
        viewport(tab: &TabId) -> [f64; 2];
    }

    fn set_max_loaded_tabs(&self, max: Option<usize>) -> Result<()> {
        match self {
            Ctx::Local(c) => c.set_max_loaded_tabs(max),
            Ctx::Hosted(c) => c.set_max_loaded_tabs(max),
        }
    }

    fn events(&self) -> Result<broadcast::Receiver<TabEvent>> {
        match self {
            Ctx::Local(c) => c.events(),
            Ctx::Hosted(c) => c.events(),
        }
    }
}
