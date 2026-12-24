//! The system's file panels, as sheets on the window. GPUI's own prompts
//! cannot be closed again, and a page can take its question back.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message as _};
use objc2_app_kit::{NSModalResponse, NSModalResponseOK, NSOpenPanel, NSSavePanel, NSWindow};
use objc2_foundation::{NSString, NSURL};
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

/// Shows the panel on `window` and returns what the person chose, or `None`
/// if they cancelled. It closes when `closed` resolves. Not to be called
/// inside an update of the app: AppKit calls back into the window at once.
pub(super) async fn ask(
    window: Retained<NSWindow>,
    ask: Ask,
    closed: impl Future<Output = ()>,
) -> Option<Chosen> {
    let mtm = MainThreadMarker::new().expect("panels open on AppKit's thread");
    let saving = matches!(ask, Ask::Save(..));
    let (panel, open): (Retained<NSSavePanel>, Option<Retained<NSOpenPanel>>) = match ask {
        Ask::Save(name, folder) => {
            let panel = NSSavePanel::savePanel(mtm);
            panel.setNameFieldStringValue(&NSString::from_str(&name));
            panel.setDirectoryURL(url(&folder).as_deref());
            panel.setCanCreateDirectories(true);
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
        let replace = saving && paths.iter().any(|path| agreed_to_replace(Path::new(path)));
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

/// The panel asks before it takes the name of a file that is there. One that
/// came just now came after that, and the person knows nothing of it.
fn agreed_to_replace(path: &Path) -> bool {
    let created = path.symlink_metadata().and_then(|file| file.created());
    let age = created.ok().and_then(|created| created.elapsed().ok());
    age.is_some_and(|age| age > Duration::from_secs(1))
}

pub(super) fn url(path: &Path) -> Option<Retained<NSURL>> {
    Some(NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?)))
}
