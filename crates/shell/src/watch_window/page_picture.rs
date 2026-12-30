//! The picture of a page, as the window keeps and draws it.
//!
//! GPUI keeps every image in a shared texture and reads between its pixels.
//! At the edge of an image drawn larger than it is, that mixes in what lies
//! beside it in the texture: nothing, or a page shown before (#1077). So the
//! picture has its own edge around it once more, and only the page is drawn.

use std::sync::Arc;

use gpui::{
    Bounds, Corners, DevicePixels, Div, Edges, ObjectFit, Pixels, RenderImage, Size, canvas, div,
    prelude::*,
};

/// `picture` with its outermost pixels repeated around it.
pub(super) fn with_edge(picture: &RenderImage) -> Arc<RenderImage> {
    let size = picture.size(0).map(u32::from);
    let line = size.width as usize * 4;
    let pixels = picture.as_bytes(0).unwrap_or_default();
    let (width, height) = (size.width + 2, size.height + 2);
    let mut edged = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        let y = y.saturating_sub(1).min(size.height - 1) as usize;
        let row = &pixels[y * line..][..line];
        edged.extend_from_slice(&row[..4]);
        edged.extend_from_slice(row);
        edged.extend_from_slice(&row[line - 4..]);
    }
    let edged = image::RgbaImage::from_raw(width, height, edged).expect("a pixel for each place");
    Arc::new(RenderImage::new([image::Frame::new(edged)]))
}

/// The page, drawn where `point_on_frame` looks for it. `picture` comes from
/// [`with_edge`].
pub(super) fn page_picture(picture: Arc<RenderImage>) -> Div {
    div().absolute().top_0().left_0().size_full().child(
        canvas(
            |_, _, _| {},
            move |area, (), window, _| {
                let [page, whole] = places(area, picture.size(0));
                // Fails only without room for another texture.
                window
                    .paint_image(page, whole, Corners::default(), picture, 0, false)
                    .ok();
            },
        )
        .size_full(),
    )
}

/// Where in `area` the page goes, and where its picture with the edge would.
/// GPUI draws the part of the second that is in the first: the page alone,
/// and what it reads beside that is the edge.
fn places(area: Bounds<Pixels>, picture: Size<DevicePixels>) -> [Bounds<Pixels>; 2] {
    let page = picture.map(|side| side - DevicePixels(2));
    let fitted = ObjectFit::Contain.get_bounds(area, page);
    let [x, y] = [
        fitted.size.width / u32::from(page.width) as f32,
        fitted.size.height / u32::from(page.height) as f32,
    ];
    let whole = fitted.extend(Edges {
        top: y,
        right: x,
        bottom: y,
        left: x,
    });
    [fitted, whole]
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size};

    use super::*;

    #[test]
    fn the_edge_repeats_the_outermost_pixels() {
        let pixels = (1..=6).flat_map(|n| [n; 4]).collect();
        let page = image::RgbaImage::from_raw(3, 2, pixels).unwrap();
        let edged = with_edge(&RenderImage::new([image::Frame::new(page)]));
        assert_eq!(edged.size(0), size(5.into(), 4.into()));
        let bytes = edged.as_bytes(0).unwrap();
        assert!(bytes.chunks(4).all(|pixel| pixel == [pixel[0]; 4]));
        let shown: Vec<_> = bytes.chunks(4).map(|pixel| pixel[0]).collect();
        #[rustfmt::skip]
        assert_eq!(shown, [
            1, 1, 2, 3, 3,
            1, 1, 2, 3, 3,
            4, 4, 5, 6, 6,
            4, 4, 5, 6, 6,
        ]);
    }

    /// Takes the part of the picture as GPUI's `paint_image` does.
    #[test]
    fn the_window_draws_the_page_and_never_its_edge() {
        for [width, height] in [[1280, 720], [760, 589], [300, 900], [3840, 2160], [1, 1]] {
            let picture = size(width + 2, height + 2).map(DevicePixels);
            for step in 0..4000 {
                let step = step as f32;
                let area = Bounds::new(
                    point(px(200. + step / 7.), px(44.7)),
                    size(px(20. + step / 1.5), px(20. + step / 3.)),
                );
                let [page, whole] = places(area, picture);
                let drawn = page.intersect(&whole);
                let part = |start: Pixels, length: Pixels, of: Pixels, pixels: i32| {
                    [start / of, length / of].map(|share| (share * pixels as f32).round() as i32)
                };
                let [from, to] = [drawn.origin - whole.origin, drawn.size.into()];
                let x = part(from.x, to.x, whole.size.width, width + 2);
                let y = part(from.y, to.y, whole.size.height, height + 2);
                assert_eq!([x, y], [[1, width], [1, height]], "{area:?}");
            }
        }
    }
}
