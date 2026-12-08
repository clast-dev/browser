//! HTML drag and drop for the pointer input in [`crate::pointer`].
//!
//! When a page starts a drag, WebKit asks AppKit for a dragging session.
//! That session follows the window server's cursor, which agent input never
//! moves, so the page would see nothing after `dragstart`. A drag that began
//! with this engine's press therefore gets no AppKit session: [`begin`] keeps
//! it here, and the next pointer events reach the view as the dragging
//! destination and source calls AppKit would make.
//!
//! The person's drag pasteboard stays theirs: while a move of this engine's
//! may start a drag, WebKit's writes to it land on one of the drag's own.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clast_browser_engine::{EngineError, Result};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{
    ClassType as _, DefinedClass as _, MainThreadOnly, Message as _, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSDragOperation, NSDraggingContext, NSDraggingFormation, NSDraggingInfo, NSDraggingItem,
    NSDraggingItemEnumerationOptions, NSImage, NSPasteboard, NSPasteboardNameDrag,
    NSPasteboardReadingOptionKey, NSSpringLoadingHighlight, NSView, NSWindow,
};
use objc2_foundation::{NSArray, NSDictionary, NSInteger, NSPoint, NSString, NSURL};
use objc2_web_kit::WKWebView;

use crate::page::evaluate_script;
use crate::pointer::{SETTLE, address, in_window, person_presses};

/// A pasteboard only this module names.
struct Private(Retained<NSPasteboard>);

impl Private {
    fn new() -> Self {
        Self(NSPasteboard::pasteboardWithUniqueName())
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        // The pasteboard server keeps a named pasteboard past its last user.
        // SAFETY: no one else uses this one.
        unsafe { msg_send![&*self.0, releaseGlobally] }
    }
}

struct InfoState {
    view: Retained<WKWebView>,
    pasteboard: Private,
    /// Where the pointer is, in the window's coordinates.
    at: Cell<NSPoint>,
    /// The view has had `draggingEntered:`.
    entered: Cell<bool>,
    sequence: NSInteger,
    valid_items: Cell<NSInteger>,
}

define_class!(
    // SAFETY: NSObject permits subclassing, and the ivars stay on the main
    // thread with the view.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = InfoState]
    /// The drag as the view sees it: what AppKit's own sender would answer.
    struct DragInfo;

    unsafe impl NSObjectProtocol for DragInfo {}

    #[allow(non_snake_case)]
    unsafe impl NSDraggingInfo for DragInfo {
        #[unsafe(method_id(draggingDestinationWindow))]
        fn draggingDestinationWindow(&self) -> Option<Retained<NSWindow>> {
            self.ivars().view.window()
        }

        #[unsafe(method(draggingSourceOperationMask))]
        fn draggingSourceOperationMask(&self) -> NSDragOperation {
            // SAFETY: the view is the drag's source; WebKit answers without
            // reading the session.
            unsafe {
                msg_send![
                    &*self.ivars().view,
                    draggingSession: std::ptr::null::<AnyObject>(),
                    sourceOperationMaskForDraggingContext: NSDraggingContext::WithinApplication
                ]
            }
        }

        #[unsafe(method(draggingLocation))]
        fn draggingLocation(&self) -> NSPoint {
            self.ivars().at.get()
        }

        #[unsafe(method(draggedImageLocation))]
        fn draggedImageLocation(&self) -> NSPoint {
            self.ivars().at.get()
        }

        #[unsafe(method_id(draggedImage))]
        fn draggedImage(&self) -> Option<Retained<NSImage>> {
            None
        }

        #[unsafe(method_id(draggingPasteboard))]
        fn draggingPasteboard(&self) -> Retained<NSPasteboard> {
            self.ivars().pasteboard.0.clone()
        }

        #[unsafe(method_id(draggingSource))]
        fn draggingSource(&self) -> Option<Retained<AnyObject>> {
            Some(self.ivars().view.clone().into())
        }

        #[unsafe(method(draggingSequenceNumber))]
        fn draggingSequenceNumber(&self) -> NSInteger {
            self.ivars().sequence
        }

        #[unsafe(method(slideDraggedImageTo:))]
        fn slideDraggedImageTo(&self, _: NSPoint) {}

        #[unsafe(method_id(namesOfPromisedFilesDroppedAtDestination:))]
        fn namesOfPromisedFilesDroppedAtDestination(
            &self,
            _: &NSURL,
        ) -> Option<Retained<NSArray<NSString>>> {
            None
        }

        #[unsafe(method(draggingFormation))]
        fn draggingFormation(&self) -> NSDraggingFormation {
            NSDraggingFormation::Default
        }

        #[unsafe(method(setDraggingFormation:))]
        fn setDraggingFormation(&self, _: NSDraggingFormation) {}

        #[unsafe(method(animatesToDestination))]
        fn animatesToDestination(&self) -> bool {
            false
        }

        #[unsafe(method(setAnimatesToDestination:))]
        fn setAnimatesToDestination(&self, _: bool) {}

        #[unsafe(method(numberOfValidItemsForDrop))]
        fn numberOfValidItemsForDrop(&self) -> NSInteger {
            self.ivars().valid_items.get()
        }

        #[unsafe(method(setNumberOfValidItemsForDrop:))]
        fn setNumberOfValidItemsForDrop(&self, count: NSInteger) {
            self.ivars().valid_items.set(count);
        }

        #[unsafe(method(enumerateDraggingItemsWithOptions:forView:classes:searchOptions:usingBlock:))]
        unsafe fn enumerateDraggingItemsWithOptions_forView_classes_searchOptions_usingBlock(
            &self,
            _: NSDraggingItemEnumerationOptions,
            _: Option<&NSView>,
            _: &NSArray<AnyClass>,
            _: &NSDictionary<NSPasteboardReadingOptionKey, AnyObject>,
            _: &block2::DynBlock<
                dyn Fn(
                    std::ptr::NonNull<NSDraggingItem>,
                    NSInteger,
                    std::ptr::NonNull<objc2::runtime::Bool>,
                ),
            >,
        ) {
        }

        #[unsafe(method(springLoadingHighlight))]
        fn springLoadingHighlight(&self) -> NSSpringLoadingHighlight {
            NSSpringLoadingHighlight::None
        }

        #[unsafe(method(resetSpringLoading))]
        fn resetSpringLoading(&self) {}
    }
);

impl DragInfo {
    fn enter_or_update(&self) -> NSDragOperation {
        let view = &self.ivars().view;
        let sender: &ProtocolObject<dyn NSDraggingInfo> = ProtocolObject::from_ref(self);
        // SAFETY: WKWebView is a dragging destination; AppKit's own calls.
        unsafe {
            if self.ivars().entered.replace(true) {
                msg_send![&**view, draggingUpdated: sender]
            } else {
                msg_send![&**view, draggingEntered: sender]
            }
        }
    }

    /// Leaves the view without a drop, as a drag let go over nothing.
    fn exit(&self) {
        if self.ivars().entered.replace(false) {
            let sender: &ProtocolObject<dyn NSDraggingInfo> = ProtocolObject::from_ref(self);
            // SAFETY: as in `enter_or_update`.
            unsafe { msg_send![&*self.ivars().view, draggingExited: sender] }
        }
    }

    /// Tells the view, as the drag's source, that it ended: `dragend`.
    fn end(&self, operation: NSDragOperation) {
        let InfoState { view, at, .. } = self.ivars();
        let at = at.get();
        ENDED.with_borrow_mut(|e| e.insert(address(view)));
        let screen = view.window().map_or(at, |w| w.convertPointToScreen(at));
        // SAFETY: as for the operation mask, WebKit does not read the session.
        unsafe {
            let _: () = msg_send![
                &**view,
                draggingSession: std::ptr::null::<AnyObject>(),
                endedAtPoint: screen,
                operation: operation
            ];
        }
    }
}

thread_local! {
    /// The drag in progress in each view (its address).
    static DRAGS: RefCell<HashMap<usize, Retained<DragInfo>>> = RefCell::default();
    /// How many [`Starting`] there are.
    static STARTING: Cell<usize> = const { Cell::new(0) };
    /// Takes the data of the drag a move starts, in place of the person's
    /// drag pasteboard.
    static STAGED: RefCell<Option<Private>> = const { RefCell::new(None) };
    static SEQUENCE: Cell<NSInteger> = const { Cell::new(0) };
    /// The views (their addresses) with a drop the page has yet to run.
    static DROPPING: RefCell<HashSet<usize>> = RefCell::default();
    /// The views (their addresses) whose last press ended as a drag.
    static ENDED: RefCell<HashSet<usize>> = RefCell::default();
}

/// A held move on its way to a page, which may start a drag with it.
pub(crate) struct Starting(());

impl Starting {
    pub(crate) fn new() -> Self {
        STARTING.set(STARTING.get() + 1);
        Self(())
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        let last = STARTING.try_with(|s| s.replace(s.get() - 1) == 1);
        if last == Ok(true) {
            // Data of a drag the page gave up before it began.
            let _ = STAGED.try_with(RefCell::take);
        }
    }
}

/// WebKit ran the drop in `view`'s page, whichever process its frame is in.
pub(crate) fn performed(view: &WKWebView) {
    DROPPING.with_borrow_mut(|d| d.remove(&address(view)));
}

/// Whether a drag ended in `view` with no press since.
pub(crate) fn unpressed_since(view: &WKWebView) -> bool {
    ENDED.with_borrow(|e| e.contains(&address(view)))
}

/// `view` gets a new press, or goes away.
pub(crate) fn pressed(view: &WKWebView) {
    let _ = ENDED.try_with(|e| e.borrow_mut().remove(&address(view)));
}

fn current(view: &WKWebView) -> Option<Retained<DragInfo>> {
    DRAGS.with_borrow(|d| d.get(&address(view)).cloned())
}

fn take(view: &WKWebView) -> Option<Retained<DragInfo>> {
    // A tab can outlive this thread's storage when the process ends.
    DRAGS
        .try_with(|d| d.borrow_mut().remove(&address(view)))
        .ok()
        .flatten()
}

/// Whether the page in `view` is dragging with this engine's pointer.
pub(crate) fn active(view: &WKWebView) -> bool {
    current(view).is_some()
}

/// WebKit starts a drag that this engine's press began. `held_at` is where
/// the button is down. With it up again, or the drag's data not staged here,
/// the drag ends at once: `false`.
pub(crate) fn begin(view: &WKWebView, held_at: Option<[f64; 2]>) -> bool {
    let staged = STAGED.take();
    let at = held_at.and_then(|at| in_window(view, at).ok());
    // The person pressed meanwhile: the data went to their pasteboard.
    let keep = staged.is_some() && at.is_some() && !person_presses();
    let sequence = SEQUENCE.get() + 1;
    SEQUENCE.set(sequence);
    let info = DragInfo::alloc(view.mtm()).set_ivars(InfoState {
        view: view.retain(),
        pasteboard: staged.unwrap_or_else(Private::new),
        at: Cell::new(at.unwrap_or(NSPoint::ZERO)),
        entered: Cell::new(false),
        sequence,
        valid_items: Cell::new(1),
    });
    // SAFETY: NSObject's initializer.
    let info: Retained<DragInfo> = unsafe { msg_send![super(info), init] };
    if keep {
        DRAGS.with_borrow_mut(|d| d.insert(address(view), info));
    } else {
        info.end(NSDragOperation::None);
    }
    keep
}

fn stopped() -> EngineError {
    EngineError::Interrupted("the drag ended before the pointer event (input: native)".into())
}

/// Moves the drag to viewport point `at`. WebKit tells a new target of the
/// drag with `dragenter` alone and asks it with the next update's `dragover`
/// whether it takes the drop, so each move updates twice, as AppKit's
/// periodic updates do.
pub(crate) fn step(
    view: &Retained<WKWebView>,
    at: [f64; 2],
    done: impl FnOnce(Result<()>) + 'static,
) {
    let Some(info) = current(view) else {
        return done(Err(stopped()));
    };
    match in_window(view, at) {
        Ok(point) => info.ivars().at.set(point),
        Err(e) => return done(Err(e)),
    }
    info.enter_or_update();
    let view = view.clone();
    evaluate_script(&view.clone(), SETTLE, move |settled| {
        if let Err(e) = settled {
            return done(Err(e));
        }
        let Some(info) = current(&view) else {
            return done(Err(stopped()));
        };
        info.enter_or_update();
        evaluate_script(&view, SETTLE, move |r| done(r.map(drop)));
    });
}

/// Lets the drag go at viewport point `at`: a drop when the page accepts
/// one there, then `dragend`.
pub(crate) fn release(
    view: Retained<WKWebView>,
    at: [f64; 2],
    done: impl FnOnce(Result<()>) + 'static,
) {
    step(&view.clone(), at, move |stepped| {
        if let Err(e) = stepped {
            cancel(&view);
            return done(Err(e));
        }
        // Taken before the drop: its handler may open a dialog, and the
        // release that interrupts must not cancel a drag that dropped.
        let Some(info) = take(&view) else {
            return done(Err(stopped()));
        };
        // The answer to the updates before this one.
        let operation = info.enter_or_update();
        let sender: &ProtocolObject<dyn NSDraggingInfo> = ProtocolObject::from_ref(&*info);
        if operation != NSDragOperation::None {
            DROPPING.with_borrow_mut(|d| d.insert(address(&view)));
        }
        // SAFETY: AppKit's own calls to a dragging destination.
        let dropped = operation != NSDragOperation::None
            && unsafe {
                msg_send![&*view, prepareForDragOperation: sender]
                    && msg_send![&*view, performDragOperation: sender]
            };
        if !dropped {
            performed(&view);
            info.exit();
        }
        let deadline = Instant::now() + DROP;
        after_drop(view.clone(), deadline, move |settled| {
            info.end(if dropped {
                operation
            } else {
                NSDragOperation::None
            });
            match settled {
                Ok(()) => evaluate_script(&view, SETTLE, move |r| done(r.map(drop))),
                Err(e) => done(Err(e)),
            }
        });
    });
}

/// How long the page has to run a drop.
const DROP: Duration = Duration::from_secs(5);

/// Answers once WebKit says the page ran the drop ([`performed`]). Past
/// `deadline` it may still run.
fn after_drop(
    view: Retained<WKWebView>,
    deadline: Instant,
    done: impl FnOnce(Result<()>) + 'static,
) {
    evaluate_script(&view.clone(), SETTLE, move |settled| {
        let waiting = DROPPING.with_borrow(|d| d.contains(&address(&view)));
        if settled.is_ok() && waiting && Instant::now() < deadline {
            return after_drop(view, deadline, done);
        }
        performed(&view);
        done(match settled {
            Ok(_) if waiting => Err(EngineError::OutcomeUnknown(
                "the page did not confirm the drop (input: native)".into(),
            )),
            settled => settled.map(drop),
        });
    });
}

/// Ends the drag in `view`, if any, without a drop; the page gets `dragend`.
/// Whether there was one.
pub(crate) fn cancel(view: &WKWebView) -> bool {
    let Some(info) = take(view) else {
        return false;
    };
    info.exit();
    info.end(NSDragOperation::None);
    true
}

/// `+[NSPasteboard pasteboardWithName:]` before [`keep_pasteboard`]
/// replaced it.
static NAMED: OnceLock<Imp> = OnceLock::new();

/// WebKit looks the drag pasteboard up by name in this process to write a
/// drag's data, before it asks for the session, and does not say for which
/// view. From the first press on, that name finds a pasteboard of the drag's
/// own while a held move is on its way ([`Starting`]), as in WebKit's own
/// test harness. At any other time it is the person's, and always while they
/// hold the button in a page.
pub(crate) fn keep_pasteboard() {
    type Named = unsafe extern "C-unwind" fn(&AnyClass, Sel, &NSString) -> *mut NSPasteboard;
    unsafe extern "C-unwind" fn named(
        class: &AnyClass,
        sel: Sel,
        name: &NSString,
    ) -> *mut NSPasteboard {
        // SAFETY: AppKit initializes this immutable constant.
        let drag = unsafe { NSPasteboardNameDrag };
        // Other threads have no moves, so they always get the original.
        if name == drag && STARTING.try_with(Cell::get).is_ok_and(|n| n > 0) && !person_presses() {
            let staged = STAGED.with_borrow_mut(|s| s.get_or_insert_with(Private::new).0.clone());
            return Retained::autorelease_return(staged);
        }
        let original = NAMED.get().expect("installed before use");
        // SAFETY: the method's own implementation, with its own signature.
        unsafe { std::mem::transmute::<Imp, Named>(*original)(class, sel, name) }
    }
    NAMED.get_or_init(|| {
        let method = NSPasteboard::class()
            .class_method(sel!(pasteboardWithName:))
            .expect("NSPasteboard has pasteboardWithName:");
        // SAFETY: the replacement has the method's signature and returns an
        // autoreleased pasteboard, as it does.
        unsafe { method.set_implementation(std::mem::transmute::<Named, Imp>(named)) }
    });
}
