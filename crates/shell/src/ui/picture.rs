//! A picture as the window keeps and draws it: a page, a clip or the capture
//! of a note.
//!
//! GPUI keeps every image in a shared texture and reads between its pixels.
//! At the edge of an image drawn larger than it is, that mixes in what lies
//! beside it in the texture: nothing, or a page shown before (#1077). So the
//! picture has its own edge around it once more, and only the rest is drawn.

use std::sync::Arc;

use gpui::{
    App, Asset, Bounds, Corners, DevicePixels, Div, Edges, Image, ObjectFit, Pixels, RenderImage,
    Size, SvgRenderer, Window, canvas, div, prelude::*,
};

/// `picture` with its outermost pixels repeated around it.
pub(crate) fn with_edge(picture: &RenderImage) -> Arc<RenderImage> {
    let size = picture.size(0).map(u32::from);
    let line = size.width as usize * 4;
    let pixels = picture.as_bytes(0).unwrap_or_default();
    let edge = size.map(edge_of);
    let (width, height) = (size.width + 2 * edge.width, size.height + 2 * edge.height);
    let mut edged = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        let y = y.saturating_sub(edge.height).min(size.height - 1) as usize;
        let row = &pixels[y * line..][..line];
        let beside = edge.width as usize * 4;
        edged.extend_from_slice(&row[..beside]);
        edged.extend_from_slice(row);
        edged.extend_from_slice(&row[line - beside..]);
    }
    let edged = image::RgbaImage::from_raw(width, height, edged).expect("a pixel for each place");
    Arc::new(RenderImage::new([image::Frame::new(edged)]))
}

/// How much edge a `side` gets at each end. The longest side of a texture is
/// 8192 or 16384 on most systems. A picture as long as that has its outermost
/// pixels for an edge, and is drawn without them.
fn edge_of(side: u32) -> u32 {
    let too_long = |limit| side <= limit && side + 2 > limit;
    u32::from(![8192, 16384].into_iter().any(too_long))
}

/// `image` with its edge.
pub(crate) fn decode(image: &Image, renderer: SvgRenderer) -> Option<Arc<RenderImage>> {
    let picture = image.to_image_data(renderer).ok()?;
    Some(with_edge(&picture))
}

/// [`decode`] for an image that GPUI keeps ([`Window::use_asset`]).
pub(crate) enum Decoded {}

impl Asset for Decoded {
    type Source = Arc<Image>;
    type Output = Option<Arc<RenderImage>>;

    fn load(
        image: Self::Source,
        cx: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move { decode(&image, renderer) }
    }
}

/// The size `picture`, which comes from [`with_edge`], has without its edge.
pub(crate) fn size(picture: &RenderImage) -> Size<DevicePixels> {
    picture.size(0).map(|side| side - DevicePixels(2))
}

/// `picture`, which comes from [`with_edge`], as large as it fits.
pub(crate) fn picture(picture: Arc<RenderImage>) -> Div {
    div().child(
        canvas(
            |_, _, _| {},
            move |area, (), window, _| paint(area, picture, Corners::default(), window),
        )
        .size_full(),
    )
}

/// Draws a [`picture`] into `area`.
pub(crate) fn paint(
    area: Bounds<Pixels>,
    picture: Arc<RenderImage>,
    corners: Corners<Pixels>,
    window: &mut Window,
) {
    let [shown, whole] = places(area, size(&picture));
    // Fails only without room for another texture.
    window
        .paint_image(shown, whole, corners, picture, 0, false)
        .ok();
}

/// Where in `area` a picture of `size` goes, and where it would with its edge.
/// GPUI draws the part of the second that is in the first: the picture alone,
/// and what it reads beside that is the edge.
fn places(area: Bounds<Pixels>, size: Size<DevicePixels>) -> [Bounds<Pixels>; 2] {
    let fitted = ObjectFit::Contain.get_bounds(area, size);
    let [x, y] = [
        fitted.size.width / u32::from(size.width) as f32,
        fitted.size.height / u32::from(size.height) as f32,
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
    use gpui::{point, px};

    use super::*;

    #[test]
    fn the_edge_repeats_the_outermost_pixels() {
        let pixels = (1..=6).flat_map(|n| [n; 4]).collect();
        let page = image::RgbaImage::from_raw(3, 2, pixels).unwrap();
        let edged = with_edge(&RenderImage::new([image::Frame::new(page)]));
        assert_eq!(edged.size(0), gpui::size(5.into(), 4.into()));
        assert_eq!(size(&edged), gpui::size(3.into(), 2.into()));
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

    #[test]
    fn an_edge_makes_no_picture_longer_than_a_texture_can_be() {
        for (side, edged) in [
            (8190, 8192),
            (8191, 8191),
            (8192, 8192),
            (8193, 8195),
            (16382, 16384),
            (16384, 16384),
        ] {
            for turned in [false, true] {
                let turn = |[a, b]: [u32; 2]| if turned { [b, a] } else { [a, b] };
                let [width, height] = turn([side, 1]);
                let picture = image::RgbaImage::new(width, height);
                let picture = with_edge(&RenderImage::new([image::Frame::new(picture)]));
                let [width, height] = turn([edged, 3]).map(|side| DevicePixels(side as i32));
                assert_eq!(picture.size(0), gpui::size(width, height));
            }
        }
    }

    /// Takes the part of the picture as GPUI's `paint_image` does.
    #[test]
    fn the_window_draws_the_picture_and_never_its_edge() {
        for [width, height] in [
            [1280, 720],
            [760, 589],
            [300, 900],
            [3840, 2160],
            [16382, 256],
            [1, 1],
        ] {
            let picture = gpui::size(width, height).map(DevicePixels);
            for step in 0..4000 {
                let step = step as f32;
                let area = Bounds::new(
                    point(px(200. + step / 7.), px(44.7)),
                    gpui::size(px(20. + step / 1.5), px(20. + step / 3.)),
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
