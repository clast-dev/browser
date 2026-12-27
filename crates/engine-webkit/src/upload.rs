//! Files for a file input, sent to the page in chunks. The isolated client
//! world keeps the chunks, out of the page's reach, until a commit builds
//! the files there and sets the input, so nothing is written to disk and no
//! file picker opens. One upload at a time per page: the first chunk of
//! another drops what an abandoned one left.

use std::ops::Deref as _;

use clast_browser_engine::{EngineError, Result};
use objc2::MainThreadOnly as _;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSString, ns_string};
use objc2_web_kit::{WKContentWorld, WKWebView};
use serde::Serialize;

use crate::page::{evaluate_script, input_result, ref_number, script_callback, was_issued};

/// A file of an upload as its commit names it; its bytes came in chunks.
#[derive(Debug, Clone, Serialize)]
pub struct UploadMeta {
    pub name: String,
    /// Empty for none.
    #[serde(rename = "type")]
    pub mime: String,
    /// The bytes its chunks must add up to.
    pub size: u64,
}

/// Why the element cannot take `count` files, or null: the same checks as
/// the Chromium engine's `UPLOAD_CHECK`.
const CHECK: &str = "(node, count) => {
    const fail = (reason) => JSON.stringify({ status: 'rejected', reason });
    if (!node?.isConnected) return JSON.stringify({ status: 'stale' });
    if (!(node instanceof HTMLInputElement) || node.type !== 'file') {
        return fail('not a file input');
    }
    // Also disabled by an enclosing disabled fieldset.
    if (node.matches(':disabled')) return fail('the file input is disabled');
    if (count > 1 && !node.multiple) return fail('the file input takes one file');
    return null;
}";

const CHUNK: &str = "(ref, upload, count, file, data) => {
    const refused = (CHECK)(globalThis.__clastPage?.nodes.get(ref), count);
    if (refused) return refused;
    const text = atob(data);
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i++) bytes[i] = text.charCodeAt(i);
    if (globalThis.__clastUpload?.upload !== upload) {
        globalThis.__clastUpload = { upload, files: [] };
    }
    (globalThis.__clastUpload.files[file] ??= []).push(bytes);
    return JSON.stringify({ status: 'ok' });
}";

const COMMIT: &str = "(ref, upload, files, asked) => {
    const staged = globalThis.__clastUpload;
    delete globalThis.__clastUpload;
    const node = globalThis.__clastPage?.nodes.get(ref);
    const refused = (CHECK)(node, files.length);
    if (refused) return refused;
    const chunks = staged?.upload === upload ? staged.files : [];
    const transfer = new DataTransfer();
    files.forEach((f, i) => {
        const file = new File(chunks[i] ?? [], f.name, { type: f.type });
        if (file.size !== f.size) throw new Error('incomplete upload');
        transfer.items.add(file);
    });
    node.files = transfer.files;
    // The app closes the panel that a click opened. The files are the page's
    // answer: a cancel after them could make it drop them.
    if (asked) {
        // Ahead of the page's own; the event does not leave a shadow root.
        const tree = node.getRootNode();
        const root = tree === document ? window : tree;
        const quiet = (e) => {
            if (e.target !== node) return;
            e.stopImmediatePropagation();
            root.removeEventListener('cancel', quiet, true);
        };
        root.addEventListener('cancel', quiet, true);
        setTimeout(() => root.removeEventListener('cancel', quiet, true), 2000);
    }
    node.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    node.dispatchEvent(new Event('change', { bubbles: true }));
    return JSON.stringify({ status: 'ok' });
}";

/// Keeps `data`, base64, as the next bytes of file `file` of `upload`, which
/// sets `count` files on the input behind `reference`.
pub(crate) fn chunk(
    view: &WKWebView,
    reference: String,
    upload: u64,
    (count, file): (usize, usize),
    data: &str,
    finish: impl FnOnce(Result<()>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let issued = was_issued(view, number);
    let function = CHUNK.replace("CHECK", CHECK);
    // The bytes go as an argument: in the source, WebKit would parse and
    // may cache them as a script.
    let body = NSString::from_str(&format!(
        "return ({function})({number}, {upload}, {count}, {file}, data)"
    ));
    let data = NSString::from_str(data);
    let value: &AnyObject = data.deref();
    let arguments = NSDictionary::from_slices(&[ns_string!("data")], &[value]);
    let callback =
        script_callback(move |r| finish(r.and_then(|json| input_result(&json, reference, issued))));
    // SAFETY: main-thread objects, a string argument and a block WebKit
    // copies, in the main frame's isolated world.
    unsafe {
        let world = WKContentWorld::defaultClientWorld(view.mtm());
        view.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
            &body,
            Some(&arguments),
            None,
            &world,
            Some(&callback),
        );
    }
}

/// Builds `files` from `upload`'s chunks and sets the input behind
/// `reference` to them, with `input` and `change`.
pub(crate) fn commit(
    view: &WKWebView,
    reference: String,
    upload: u64,
    files: &[UploadMeta],
    finish: impl FnOnce(Result<()>) + 'static,
) {
    let Some(number) = ref_number(&reference) else {
        finish(Err(EngineError::UnknownRef(reference)));
        return;
    };
    let issued = was_issued(view, number);
    let function = COMMIT.replace("CHECK", CHECK);
    let files = serde_json::to_string(files).expect("file names serialize");
    // Not an async call: a `change` handler that navigates would end one
    // before it answers, and the commit that ran would count as failed.
    let asked = crate::navigation::asks_for_files(view);
    let script = format!("({function})({number}, {upload}, {files}, {asked})");
    evaluate_script(view, &script, move |r| {
        finish(r.and_then(|json| input_result(&json, reference, issued)));
    });
}

/// Frees what `upload` sent, and nothing another upload did.
pub(crate) fn discard(view: &WKWebView, upload: u64) {
    let script = format!(
        "if (globalThis.__clastUpload?.upload === {upload}) delete globalThis.__clastUpload; ''"
    );
    evaluate_script(view, &script, |_| {});
}
