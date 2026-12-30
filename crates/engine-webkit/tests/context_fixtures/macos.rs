use std::sync::mpsc;
use std::time::Duration;

use clast_browser_engine::Engine;
use clast_browser_engine_webkit::WebKitEngine;
use objc2::MainThreadMarker;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::NSRunLoop;

#[path = "bodies.rs"]
mod bodies;
#[path = "callbacks.rs"]
mod callbacks;
#[path = "console.rs"]
mod console;
#[path = "../../../../tests/support/cut_snapshot.rs"]
mod cut_snapshot;
#[path = "dialogs.rs"]
mod dialogs;
#[path = "../../../../tests/support/element_page.rs"]
mod element_page;
#[path = "element_shots.rs"]
mod element_shots;
#[path = "engine.rs"]
mod engine;
#[path = "files.rs"]
mod files;
#[path = "full_page.rs"]
mod full_page;
#[path = "../../../../tests/support/inspect.rs"]
mod inspect;
#[path = "network.rs"]
mod network;
#[path = "../../../../tests/support/parity.rs"]
mod parity;
#[path = "passwords.rs"]
mod passwords;
#[path = "pick.rs"]
mod pick;
#[path = "pointer.rs"]
mod pointer;
#[path = "select.rs"]
mod select;
#[path = "sign_in.rs"]
mod sign_in;
#[path = "../native_fixtures/support.rs"]
mod support;
#[path = "tabs.rs"]
mod tabs;
#[path = "upload.rs"]
mod upload;

use support::{
    assert_rendered_png, assert_unknown_tab, eval, exercise_hosted_page, fill, fixture_url, next,
    next_dialog_event, next_form, ref_of, run_on_worker, wait,
};

pub(super) fn run() {
    // A timeout on the async task alone cannot catch an AppKit call that
    // blocks the main thread.
    let (finished, completion) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if completion.recv_timeout(Duration::from_secs(120)) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            eprintln!("WebKit context fixtures exceeded their 120-second deadline");
            std::process::exit(1);
        }
    });

    autoreleasepool(|_| {
        let mtm = MainThreadMarker::new().expect("WKWebView needs the process main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        app.finishLaunching();
        let run_loop = NSRunLoop::currentRunLoop();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("start fixture test runtime");

        element_shots::exercise_element_shots(mtm, &runtime, &run_loop);
        callbacks::exercise_callbacks(mtm, &runtime, &run_loop);
        let engine = WebKitEngine::new(mtm);
        run_on_worker(&runtime, &run_loop, async move {
            tabs::exercise_tabs(&engine).await;
            select::select_option_chooses_by_value_or_label_with_change_events(&engine).await;
            upload::exercise_upload(&engine).await;
            files::exercise_files(&engine).await;
            dialogs::dialogs_block_the_page_until_answered(&engine).await;
            dialogs::a_pick_ends_under_a_dialog(&engine).await;
            console::the_console_is_recorded_as_on_chromium(&engine).await;
            passwords::a_page_that_copies_a_password_shows_it_nowhere(&engine).await;
            network::requests_are_recorded_as_on_chromium(&engine).await;
            network::an_unparented_view_caps_large_outgoing_request_bodies(&engine).await;
            bodies::response_bodies_are_read_without_asking_again(&engine).await;
            tabs::snapshots_read_and_act_like_every_other_engine(&engine).await;
            let context = engine.create_context().await.unwrap();
            inspect::assert_inspects(&context, &fixture_url("inspect.html")).await;
            println!("an_inspected_element_reads_like_in_every_other_engine passed");
            cut_snapshot::assert_says_when_it_is_cut(&context).await;
            println!("a_snapshot_says_when_it_is_cut passed");
            engine::exercise_engine(engine).await;
        });
        select::a_hidden_select_is_refused(mtm, &runtime, &run_loop);
        pick::exercise_pick(mtm, &runtime, &run_loop);
        pointer::exercise_pointer(mtm, &runtime, &run_loop);
        full_page::an_oversized_page_is_refused(mtm, &runtime, &run_loop);
        sign_in::exercise_sign_in(mtm, &runtime, &run_loop);
        dialogs::a_crashed_page_takes_its_dialog_with_it(mtm, &runtime, &run_loop);
        engine::an_unparented_view_is_driven(mtm, &runtime, &run_loop);
    });
    finished.send(()).expect("fixture watchdog");
    watchdog.join().expect("join fixture watchdog");
    println!("WebKit context fixtures passed");
}
