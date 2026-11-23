use std::sync::Arc;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSImage, NSImageScaling, NSImageView, NSView};
use objc2_foundation::NSData;

/// Decode only the selected tab's still. The host keeps the rest as PNGs.
#[derive(Default)]
pub(super) struct LastLook(Option<(Arc<[u8]>, Retained<NSImageView>)>);

impl LastLook {
    pub(super) fn show(&mut self, parent: &NSView, png: Arc<[u8]>) -> bool {
        if self
            .0
            .as_ref()
            .is_some_and(|(shown, _)| Arc::ptr_eq(shown, &png))
        {
            return true;
        }
        self.clear();
        let mtm = MainThreadMarker::new().expect("the page slot runs on AppKit");
        let Some(image) = NSImage::initWithData(mtm.alloc(), &NSData::with_bytes(&png)) else {
            return false;
        };
        let still = NSImageView::initWithFrame(mtm.alloc(), parent.bounds());
        still.setImage(Some(&image));
        still.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        still.setAutoresizingMask(super::page_slot::FILL);
        parent.addSubview(&still);
        self.0 = Some((png, still));
        true
    }

    pub(super) fn clear(&mut self) {
        if let Some((_, still)) = self.0.take() {
            still.removeFromSuperview();
        }
    }
}
