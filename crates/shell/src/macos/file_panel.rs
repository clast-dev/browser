//! The system's file panels, as sheets on the window. GPUI's own prompts
//! cannot be closed again, and a page can take its question back.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message as _, define_class, msg_send};
use objc2_app_kit::{
    NSModalResponse, NSModalResponseOK, NSOpenPanel, NSOpenSavePanelDelegate, NSSavePanel, NSWindow,
};
use objc2_foundation::{NSObjectProtocol, NSString, NSURL};
use tokio::sync::oneshot;

/// What a panel asks for.
pub(super) enum Ask {
    /// Where to save a file of this name, starting in this folder.
    Save(String, PathBuf),
    /// Files to open, several if `multiple`.
    Open { message: String, multiple: bool },
}

/// The paths the person chose. For [`Ask::Save`] it is one, and whether they
/// agreed to replace a file there.
pub(super) struct Chosen {
    pub(super) paths: Vec<String>,
    pub(super) replace: bool,
}

define_class!(
    // SAFETY: NSObject permits subclassing. AppKit calls a panel's delegate
    // on the main thread, where it stays.
    #[unsafe(super(NSObject))]
    #[name = "ClastBrowserSaveAsk"]
    #[thread_kind = MainThreadOnly]
    #[ivars = Cell<bool>]
    /// Notes whether a file had the name when the person clicked Save, which
    /// is when the panel asks about replacing it. One that comes later was
    /// not asked about.
    struct SaveAsk;

    unsafe impl NSObjectProtocol for SaveAsk {}

    unsafe impl NSOpenSavePanelDelegate for SaveAsk {
        #[unsafe(method_id(panel:userEnteredFilename:confirmed:))]
        fn entered(
            &self,
            sender: &AnyObject,
            name: &NSString,
            confirmed: bool,
        ) -> Option<Retained<NSString>> {
            if confirmed && let Some(panel) = sender.downcast_ref::<NSSavePanel>() {
                let there = panel.URL().and_then(|url| url.path());
                let there = there.is_some_and(|path| Path::new(&path.to_string()).exists());
                self.ivars().set(there);
            }
            Some(name.retain())
        }
    }
);

impl SaveAsk {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Cell::new(false));
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

/// Shows the panel on `window` and returns what the person chose, or `None`
/// if they cancelled. It closes when `closed` resolves. Not to be called
/// inside an update of the app: AppKit calls back into the window at once.
pub(super) async fn ask(
    window: Retained<NSWindow>,
    ask: Ask,
    closed: impl Future<Output = ()>,
) -> Option<Chosen> {
    let mtm = MainThreadMarker::new().expect("panels open on AppKit's thread");
    let asked = SaveAsk::new(mtm);
    let (panel, open): (Retained<NSSavePanel>, Option<Retained<NSOpenPanel>>) = match ask {
        Ask::Save(name, folder) => {
            let panel = NSSavePanel::savePanel(mtm);
            panel.setNameFieldStringValue(&NSString::from_str(&name));
            panel.setDirectoryURL(url(&folder).as_deref());
            panel.setCanCreateDirectories(true);
            panel.setExtensionHidden(false);
            // SAFETY: the panel holds it weakly, and `done` keeps it.
            unsafe { panel.setDelegate(Some(ProtocolObject::from_ref(&*asked))) };
            (panel, None)
        }
        Ask::Open { message, multiple } => {
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setMessage(Some(&NSString::from_str(&message)));
            panel.setAllowsMultipleSelection(multiple);
            (panel.clone().into_super(), Some(panel))
        }
    };
    let (chosen, answer) = oneshot::channel();
    let chosen = RefCell::new(Some(chosen));
    let picked = panel.retain();
    let done = RcBlock::new(move |response: NSModalResponse| {
        let Some(chosen) = chosen.take() else { return };
        if response != NSModalResponseOK {
            return;
        }
        let urls = match &open {
            Some(open) => open.URLs().to_vec(),
            None => picked.URL().into_iter().collect(),
        };
        let paths: Vec<String> = (urls.iter())
            .filter_map(|url| url.path().map(|path| path.to_string()))
            .collect();
        let replace = asked.ivars().get();
        let _ = chosen.send(Chosen { paths, replace });
    });
    panel.beginSheetModalForWindow_completionHandler(&window, &done);
    tokio::pin!(closed);
    tokio::pin!(answer);
    tokio::select! {
        chosen = &mut answer => chosen.ok(),
        () = &mut closed => {
            // SAFETY: the action takes any sender, also none.
            unsafe { panel.cancel(None) };
            None
        }
    }
}

pub(super) fn url(path: &Path) -> Option<Retained<NSURL>> {
    Some(NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?)))
}
