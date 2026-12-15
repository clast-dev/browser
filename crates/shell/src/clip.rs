//! An in-memory animated PNG of cropped page frames. Frames are compressed
//! as they arrive, so stopping can finish a partial clip without keeping a
//! buffer of decoded screenshots or a private file on disk.

use std::{io::Cursor, time::Duration};

const MAX_SIDE: u32 = 2048;
const MAX_PIXELS: u64 = 2_073_600;
const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_FRAMES: usize = 600;
const MAX_DURATION: Duration = Duration::from_secs(60);
const LAST_FRAME_DELAY: Duration = Duration::from_millis(167);

struct Frame {
    png: Vec<u8>,
    elapsed: Duration,
}

#[derive(Default)]
pub(crate) struct Clip {
    size: Option<[u32; 2]>,
    frames: Vec<Frame>,
    bytes: usize,
}

impl Clip {
    pub(crate) fn push(
        &mut self,
        png: &[u8],
        pointer: Option<[f64; 3]>,
        elapsed: Duration,
    ) -> Result<(), String> {
        if self.frames.len() == MAX_FRAMES || elapsed >= MAX_DURATION {
            return Err("The clip reached its duration or frame limit.".into());
        }
        if self
            .frames
            .last()
            .is_some_and(|frame| frame.elapsed > elapsed)
        {
            return Err("The frame arrived out of order.".into());
        }
        let frame = decode(png)?;
        let size = self.size.unwrap_or(frame.size);
        let pixels = frame.compose(size, pointer);
        let mut png = Vec::new();
        let mut writer = encoder(&mut png, size).write_header().map_err(encoding)?;
        writer.write_image_data(&pixels).map_err(encoding)?;
        writer.finish().map_err(encoding)?;
        if self.bytes + png.len() > MAX_FRAME_BYTES {
            return Err("The clip reached its size limit.".into());
        }
        self.bytes += png.len();
        self.size = Some(size);
        self.frames.push(Frame { png, elapsed });
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.frames.len()
    }

    /// Full-canvas stills in playback order, with time relative to the start.
    pub(crate) fn frames(&self) -> impl ExactSizeIterator<Item = (&[u8], Duration)> {
        self.frames
            .iter()
            .map(|frame| (frame.png.as_slice(), frame.elapsed))
    }

    pub(crate) fn finish(&self) -> Result<Vec<u8>, String> {
        let Some(size) = self.size else {
            return Err("No frames were captured.".into());
        };
        let mut out = Vec::new();
        let mut encoder = encoder(&mut out, size);
        encoder
            .set_animated(self.frames.len() as u32, 0)
            .map_err(encoding)?;
        let mut writer = encoder.write_header().map_err(encoding)?;
        let mut frames = self.frames().peekable();
        while let Some((frame, elapsed)) = frames.next() {
            let delay = frames
                .peek()
                .map_or(LAST_FRAME_DELAY, |(_, next)| *next - elapsed);
            let milliseconds = delay.as_millis().clamp(1, u128::from(u16::MAX)) as u16;
            writer
                .set_frame_delay(milliseconds, 1000)
                .map_err(encoding)?;
            let decoded = decode(frame)?;
            writer.write_image_data(&decoded.pixels).map_err(encoding)?;
        }
        writer.finish().map_err(encoding)?;
        Ok(out)
    }
}

fn encoder<W: std::io::Write>(out: W, [width, height]: [u32; 2]) -> png::Encoder<'static, W> {
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_compression(png::Compression::Fast);
    encoder
}

fn encoding(error: png::EncodingError) -> String {
    format!("Could not encode the clip: {error}")
}

fn decoding(error: png::DecodingError) -> String {
    format!("Could not read the captured frame: {error}")
}

struct Image {
    size: [u32; 2],
    color: png::ColorType,
    pixels: Vec<u8>,
}

fn decode(bytes: &[u8]) -> Result<Image, String> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err("The captured frame is too large.".into());
    }
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: 16 * 1024 * 1024,
        },
    );
    let header = decoder.read_header_info().map_err(decoding)?;
    let [width, height] = [header.width, header.height];
    if width.max(height) > MAX_SIDE || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err("The captured frame is too large.".into());
    }
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    let mut reader = decoder.read_info().map_err(decoding)?;
    if reader.info().animation_control.is_some() {
        return Err("The captured frame must be a still image.".into());
    }
    let Some(size) = reader.output_buffer_size() else {
        return Err("The captured frame is too large.".into());
    };
    let mut pixels = vec![0; size];
    let info = reader.next_frame(&mut pixels).map_err(decoding)?;
    Ok(Image {
        size: [width, height],
        color: info.color_type,
        pixels,
    })
}

impl Image {
    fn compose(self, [width, height]: [u32; 2], pointer: Option<[f64; 3]>) -> Vec<u8> {
        let [source_width, source_height] = self.size;
        let (w, h) = if width * source_height <= height * source_width {
            (width, (width * source_height / source_width).max(1))
        } else {
            ((height * source_width / source_height).max(1), height)
        };
        let (left, top) = ((width - w) / 2, (height - h) / 2);
        let mut out = if self.size == [width, height] && self.color == png::ColorType::Rgb {
            self.pixels
        } else {
            let mut out = vec![0; (width * height * 3) as usize];
            let channels = self.color.samples();
            for y in 0..h {
                let source_y = y * source_height / h;
                for x in 0..w {
                    let source_x = x * source_width / w;
                    let offset = (source_y * source_width + source_x) as usize * channels;
                    let pixel = &self.pixels[offset..offset + channels];
                    let rgb = match pixel {
                        [gray] => [*gray; 3],
                        [gray, a] => [alpha(*gray, *a); 3],
                        [r, g, b] => [*r, *g, *b],
                        [r, g, b, a] => [alpha(*r, *a), alpha(*g, *a), alpha(*b, *a)],
                        _ => unreachable!("normalized PNG colors have up to four channels"),
                    };
                    let offset = ((top + y) * width + left + x) as usize * 3;
                    out[offset..offset + 3].copy_from_slice(&rgb);
                }
            }
            out
        };
        if let Some([x, y, down]) = pointer
            && (0.0..f64::from(source_width)).contains(&x)
            && (0.0..f64::from(source_height)).contains(&y)
        {
            let x = (x * f64::from(w) / f64::from(source_width)) as u32;
            let y = (y * f64::from(h) / f64::from(source_height)) as u32;
            draw_pointer(&mut out, width, [left, top, w, h], [x, y], down >= 1.0);
        }
        out
    }
}

fn alpha(color: u8, alpha: u8) -> u8 {
    ((u16::from(color) * u16::from(alpha) + 127) / 255) as u8
}

fn draw_pointer(
    pixels: &mut [u8],
    stride: u32,
    [left, top, width, height]: [u32; 4],
    [x, y]: [u32; 2],
    down: bool,
) {
    let radius = if down { 9 } else { 5 };
    for row in y.saturating_sub(radius)..=(y + radius).min(height - 1) {
        for column in x.saturating_sub(radius)..=(x + radius).min(width - 1) {
            let distance = x.abs_diff(column).pow(2) + y.abs_diff(row).pow(2);
            let color = match distance {
                0..=9 => [0, 204, 255],
                10..=16 => [255, 255, 255],
                17..=25 => [0, 0, 0],
                49..=81 if down => [0, 204, 255],
                _ => continue,
            };
            let offset = ((top + row) * stride + left + column) as usize * 3;
            pixels[offset..offset + 3].copy_from_slice(&color);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn image(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&color.repeat((width * height) as usize))
            .unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn static_pixels_keep_cursor_only_updates_and_click_cue() {
        let still = image(40, 30, [100, 30, 70]);
        let mut clip = Clip::default();
        clip.push(&still, Some([10., 15., 0.]), Duration::ZERO)
            .unwrap();
        clip.push(&still, Some([29., 15., 1.]), Duration::from_millis(233))
            .unwrap();
        assert_eq!(clip.len(), 2);
        let times = clip
            .frames()
            .map(|(_, elapsed)| elapsed)
            .collect::<Vec<_>>();
        assert_eq!(times, [Duration::ZERO, Duration::from_millis(233)]);

        let bytes = clip.finish().unwrap();
        assert_eq!(clip.frames().count(), 2);
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        assert_eq!(reader.info().animation_control.unwrap().num_frames, 2);
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let at = |x: usize, y: usize| (y * 40 + x) * 3..(y * 40 + x) * 3 + 3;
        reader.next_frame(&mut pixels).unwrap();
        let first = reader.info().frame_control.unwrap();
        assert_eq!((first.delay_num, first.delay_den), (233, 1000));
        assert_eq!(&pixels[at(0, 0)], &[100, 30, 70]);
        assert_ne!(&pixels[at(10, 15)], &[100, 30, 70]);
        assert_eq!(&pixels[at(29, 15)], &[100, 30, 70]);
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(&pixels[at(10, 15)], &[100, 30, 70]);
        assert_ne!(&pixels[at(29, 15)], &[100, 30, 70]);
        assert_ne!(&pixels[at(37, 15)], &[100, 30, 70]);
    }

    #[test]
    fn a_resized_frame_is_centered_and_never_draws_the_pointer_in_padding() {
        let mut clip = Clip::default();
        clip.push(&image(16, 16, [40, 30, 20]), None, Duration::ZERO)
            .unwrap();
        clip.push(
            &image(16, 8, [90, 80, 70]),
            Some([8., 0., 1.]),
            Duration::from_millis(170),
        )
        .unwrap();
        clip.push(
            &image(16, 8, [90, 80, 70]),
            Some([8., -1., 1.]),
            Duration::from_millis(340),
        )
        .unwrap();
        let bytes = clip.finish().unwrap();
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        assert_eq!((reader.info().width, reader.info().height), (16, 16));
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let at = |x: usize, y: usize| (y * 16 + x) * 3..(y * 16 + x) * 3 + 3;
        reader.next_frame(&mut pixels).unwrap();
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(&pixels[at(8, 3)], &[0; 3]);
        assert_eq!(&pixels[at(8, 12)], &[0; 3]);
        assert_eq!(&pixels[at(8, 4)], &[0, 204, 255]);
        assert_eq!(&pixels[at(0, 11)], &[90, 80, 70]);
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(&pixels[at(8, 4)], &[90, 80, 70]);
    }

    #[test]
    fn a_rejected_frame_preserves_the_clip_so_far() {
        let mut clip = Clip::default();
        assert!(
            clip.push(&image(2049, 1, [1; 3]), None, Duration::ZERO)
                .is_err()
        );
        assert!(
            clip.push(&image(2048, 1013, [1; 3]), None, Duration::ZERO)
                .is_err()
        );
        assert_eq!(clip.len(), 0);

        let good = image(16, 16, [40, 30, 20]);
        clip.push(&good, None, Duration::from_millis(170)).unwrap();
        assert!(clip.push(&good, None, Duration::ZERO).is_err());
        assert!(
            clip.push(b"broken PNG", None, Duration::from_millis(180))
                .is_err()
        );
        assert!(clip.push(&good, None, Duration::from_secs(60)).is_err());
        assert_eq!(clip.len(), 1);

        let bytes = clip.finish().unwrap();
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        assert_eq!(reader.info().animation_control.unwrap().num_frames, 1);
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut pixels).unwrap();
        assert_eq!(&pixels[..3], &[40, 30, 20]);
        assert!(Clip::default().finish().is_err());
    }
}
