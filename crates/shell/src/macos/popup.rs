//! A driven page's popups, shown by the shell (#15): Chromium draws a
//! `<select>`'s menu and a color picker in no frame, so the press answers
//! them and the shell shows an `NSMenu` over the select, or the shared
//! `NSColorPanel`, and sends the person's pick back as drive input.

use std::cell::{Cell, RefCell};
use std::thread::LocalKey;

use clast_browser_sdk::{DriveInput, Popup};
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSColor, NSColorPanel, NSColorSpace, NSControlStateValueOff, NSControlStateValueOn,
    NSImageView, NSMenu, NSMenuItem, NSView,
};
use objc2_foundation::{NSObjectProtocol, NSPoint, NSString};
use tokio::sync::{mpsc, oneshot};

use super::watch::DriveCommand;
use crate::drive::{MenuRow, color_components, color_value, menu_rows, view_rect};

type Due = RefCell<Option<Box<dyn FnOnce()>>>;

thread_local! {
    /// A page's menu to show next ([`show_soon`]).
    static DUE: Due = const { RefCell::new(None) };
    /// The shell's own menu to show next. [`dismiss`] leaves it: a page that
    /// goes away takes only its own popups along.
    static DUE_LIST: Due = const { RefCell::new(None) };
    /// The page's menu tracking the mouse now.
    static MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
    /// The color panel's target while it picks for a page: the panel
    /// holds it weakly.
    static COLOR: RefCell<Option<Retained<Picker>>> = const { RefCell::new(None) };
    /// Counts [`dismiss`]es: a menu shown before the last one picks for
    /// nothing.
    static DISMISSED: Cell<u64> = const { Cell::new(0) };
}

#[derive(Default)]
struct Ivars {
    /// The option index of the menu item the person chose.
    chosen: Cell<Option<u32>>,
    /// Where the color panel's colors go, and the popup they are for.
    drive: RefCell<Option<(mpsc::UnboundedSender<DriveCommand>, u64)>>,
}

define_class!(
    // SAFETY: NSObject permits subclassing. AppKit sends menu and color
    // panel actions on the main thread, where the picker stays.
    #[unsafe(super(NSObject))]
    #[name = "ClastBrowserPopupPicker"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Picker;

    unsafe impl NSObjectProtocol for Picker {}

    impl Picker {
        #[unsafe(method(pick:))]
        fn pick(&self, item: &NSMenuItem) {
            self.ivars().chosen.set(u32::try_from(item.tag()).ok());
        }

        #[unsafe(method(colorChanged:))]
        fn color_changed(&self, panel: &NSColorPanel) {
            let Some(rgb) = panel.color().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())
            else {
                return;
            };
            let value = color_value([rgb.redComponent(), rgb.greenComponent(), rgb.blueComponent()]);
            if let Some((drive, popup)) = &*self.ivars().drive.borrow() {
                let color = DriveInput::Color {
                    popup: *popup,
                    value,
                };
                let _ = drive.send(DriveCommand::Input(color));
            }
        }
    }
);

impl Picker {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Ivars::default());
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Shows `popup` for the page drawn in `view` (a viewport of `css` CSS
/// pixels); the person's pick goes to `drive`, unless [`dismiss`] came
/// first.
pub(super) fn show(
    popup: Popup,
    view: Retained<NSImageView>,
    css: [f64; 2],
    drive: mpsc::UnboundedSender<DriveCommand>,
) {
    match popup {
        Popup::Select {
            id,
            bounds,
            options,
            selected,
        } => {
            let rect = [bounds.x, bounds.y, bounds.width, bounds.height];
            let shown = DISMISSED.get();
            let menu = move || {
                let rows = menu_rows(&options, selected);
                let chosen = run_menu(&rows, &view, rect, css);
                // Dismissed while it showed: the drive it was for is over.
                if let Some(index) = chosen
                    && DISMISSED.get() == shown
                {
                    let choose = DriveInput::Choose { popup: id, index };
                    let _ = drive.send(DriveCommand::Input(choose));
                }
            };
            show_soon(&DUE, menu);
        }
        Popup::Color { id, value, .. } => show_colors(id, &value, drive),
    }
}

/// The corner of a [`show_list`] menu that sits at its point.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Corner {
    TopLeft,
    TopRight,
}

/// How far above its point AppKit draws a menu's edge: the first item is at
/// the point. Measured on macOS 27.3.
pub(super) const MENU_INSET: f32 = 5.;

/// Shows a menu of `items` (title, enabled) with its `corner` at `at` (from
/// the top left of `view`), over the page, which hides a GPUI popover.
/// `picked` gets the index the person chose once the menu closes, and
/// nothing when they dismissed it.
pub(super) fn show_list(
    items: Vec<(String, bool)>,
    view: Retained<NSView>,
    at: NSPoint,
    corner: Corner,
    picked: oneshot::Sender<usize>,
) {
    let menu = move || {
        let mtm = MainThreadMarker::new().expect("menus open on AppKit's thread");
        let picker = Picker::new(mtm);
        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        for (index, (title, enabled)) in items.iter().enumerate() {
            let item = menu_item(mtm, title);
            // SAFETY: `pick:` is the picker's own method, taking the item.
            unsafe {
                item.setAction(Some(sel!(pick:)));
                item.setTarget(Some(&picker));
            }
            item.setTag(index as isize);
            item.setEnabled(*enabled);
            menu.addItem(&item);
        }
        let x = match corner {
            Corner::TopLeft => at.x,
            Corner::TopRight => (at.x - menu.size().width).max(0.),
        };
        let y = if view.isFlipped() {
            at.y
        } else {
            view.bounds().size.height - at.y
        };
        menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(x, y), Some(&view));
        if let Some(index) = picker.ivars().chosen.get() {
            let _ = picked.send(index as usize);
        }
    };
    show_soon(&DUE_LIST, menu);
}

/// Runs `menu` from AppKit's own run loop, outside GPUI's update: a menu
/// tracks the mouse in a loop of its own until it closes.
fn show_soon(due: &'static LocalKey<Due>, menu: impl FnOnce() + 'static) {
    due.set(Some(Box::new(menu)));
    DispatchQueue::main().exec_async(|| {
        if let Some(menu) = due.take() {
            menu();
        }
    });
}

/// The menu for `rows` over the select at `rect` (CSS pixels) of the page
/// drawn in `view`, as a Mac pop-up button opens one: the chosen option
/// over the select. Returns once it closes: the option index chosen, or
/// `None` when the person dismissed it.
fn run_menu(rows: &[MenuRow], view: &NSImageView, rect: [f64; 4], css: [f64; 2]) -> Option<u32> {
    let mtm = MainThreadMarker::new().expect("menus open on AppKit's thread");
    let picker = Picker::new(mtm);
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    let mut positioned = None;
    for row in rows {
        let item = match row {
            MenuRow::Group(label) => {
                let item = menu_item(mtm, label);
                item.setEnabled(false);
                item
            }
            MenuRow::Option {
                title,
                index,
                enabled,
                chosen,
                grouped,
            } => {
                let item = menu_item(mtm, title);
                // SAFETY: `pick:` is the picker's own method, taking the item.
                unsafe {
                    item.setAction(Some(sel!(pick:)));
                    item.setTarget(Some(&picker));
                }
                item.setTag(*index as isize);
                item.setEnabled(*enabled);
                item.setIndentationLevel(isize::from(*grouped));
                item.setState(if *chosen {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
                if *chosen {
                    positioned = Some(item.clone());
                }
                item
            }
        };
        menu.addItem(&item);
    }
    let bounds = view.bounds();
    let size = [bounds.size.width, bounds.size.height];
    let [x, y, width, height] = view_rect(rect, size, css)?;
    menu.setMinimumWidth(width);
    // The chosen option over the select's top; with none, below it.
    let top = if positioned.is_some() { y } else { y + height };
    let top = match view.isFlipped() {
        true => bounds.origin.y + top,
        false => bounds.origin.y + size[1] - top,
    };
    let at = NSPoint::new(bounds.origin.x + x, top);
    MENU.set(Some(menu.clone()));
    menu.popUpMenuPositioningItem_atLocation_inView(positioned.as_deref(), at, Some(view));
    MENU.set(None);
    picker.ivars().chosen.get()
}

fn menu_item(mtm: MainThreadMarker, title: &str) -> Retained<NSMenuItem> {
    // SAFETY: an item without an action.
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            None,
            &NSString::new(),
        )
    }
}

/// Opens the color panel at `value`; its colors go to `drive` for the
/// popup `id` until [`dismiss`].
fn show_colors(id: u64, value: &str, drive: mpsc::UnboundedSender<DriveCommand>) {
    let mtm = MainThreadMarker::new().expect("panels open on AppKit's thread");
    let panel = NSColorPanel::sharedColorPanel(mtm);
    // SAFETY: detached first, so setting the start color sends nothing.
    unsafe { panel.setTarget(None) };
    if let Some([r, g, b]) = color_components(value) {
        panel.setColor(&NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0));
    }
    let picker = COLOR.with_borrow_mut(|c| c.get_or_insert_with(|| Picker::new(mtm)).clone());
    picker.ivars().drive.replace(Some((drive, id)));
    panel.setShowsAlpha(false);
    panel.setContinuous(true);
    // SAFETY: `colorChanged:` is the picker's own method, taking the panel.
    unsafe {
        panel.setTarget(Some(&picker));
        panel.setAction(Some(sel!(colorChanged:)));
    }
    panel.orderFront(None);
}

/// How many [`dismiss`]es there have been: a popup answering an input sent
/// at an older count is stale.
pub(super) fn dismissed() -> u64 {
    DISMISSED.get()
}

/// Closes what shows a popup for a page, as its input is gone, handed
/// back or failed, or the person pressed elsewhere: a menu not yet shown
/// never shows, one tracking now closes and picks nothing, and the color
/// panel closes if it picks for a page.
pub(super) fn dismiss() {
    DISMISSED.set(DISMISSED.get() + 1);
    DUE.take();
    if let Some(menu) = MENU.take() {
        menu.cancelTracking();
    }
    let Some(picker) = COLOR.with_borrow(Clone::clone) else {
        return;
    };
    if picker.ivars().drive.take().is_none() {
        return;
    }
    let mtm = MainThreadMarker::new().expect("panels close on AppKit's thread");
    if NSColorPanel::sharedColorPanelExists(mtm) {
        let panel = NSColorPanel::sharedColorPanel(mtm);
        // SAFETY: detaching the target sends nothing.
        unsafe { panel.setTarget(None) };
        panel.orderOut(None);
    }
}
