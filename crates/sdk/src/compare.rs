//! Exact comparison of local screenshot PNGs (feature `compare`).

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, Take, Write};
use std::path::Path;

use tempfile::NamedTempFile;

// A Chromium capture can be 16384 CSS px on either side at up to 4x.
const MAX_SIDE: u32 = 65_536;
// A page 8192 px wide at that height. A few MiB of PNG can claim far more,
// and would keep the decoder busy for minutes.
const MAX_PIXELS: u64 = 8192 * MAX_SIDE as u64;
const MAX_MIB: u64 = 512;
const MAX_BYTES: u64 = MAX_MIB * 1024 * 1024;
const CHANGED: [u8; 3] = [255, 0, 96];

type Rows<'a> = png::Reader<BufReader<Take<&'a mut File>>>;

/// The smallest box containing the changed pixels, in image pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChangedRectangle {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The result of comparing two equally sized PNGs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenshotComparison {
    pub width: u32,
    pub height: u32,
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub rectangle: Option<ChangedRectangle>,
}

impl ScreenshotComparison {
    pub fn proportion(&self) -> f64 {
        self.changed_pixels as f64 / self.total_pixels as f64
    }
}

impl fmt::Display for ScreenshotComparison {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(out, "size: {} {}", self.width, self.height)?;
        writeln!(
            out,
            "changed: {} {}",
            self.changed_pixels, self.total_pixels
        )?;
        writeln!(out, "proportion: {}", self.proportion())?;
        match self.rectangle {
            Some(r) => write!(out, "rectangle: {} {} {} {}", r.x, r.y, r.width, r.height),
            None => write!(out, "rectangle: none"),
        }
    }
}

/// Compares noninterlaced, still PNGs as 8-bit RGBA, decoding one row at a time.
/// A requested difference PNG is published privately at a new path only
/// after both inputs have been validated and at least one pixel differs.
/// An unusable input fails with [`io::ErrorKind::InvalidInput`].
pub fn compare_screenshots(
    before: &Path,
    after: &Path,
    diff: Option<&Path>,
) -> io::Result<ScreenshotComparison> {
    let (result, temp) = compare_with_output(before, after, diff)?;
    if let (Some(temp), Some(path)) = (temp, diff) {
        temp.persist_noclobber(path)
            .map_err(|e| output_error(path, e.error))?;
    }
    Ok(result)
}

/// Returns a difference as a temporary file beside `diff`, positioned at its
/// start. The caller persists it there.
pub(crate) fn compare_with_output(
    before: &Path,
    after: &Path,
    diff: Option<&Path>,
) -> io::Result<(ScreenshotComparison, Option<NamedTempFile>)> {
    let mut a = open(before)?;
    let mut b = open(after)?;
    if let Some(path) = diff {
        match path.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(output_error(path, e)),
            Ok(_) => return Err(output_error(path, "difference output already exists")),
        }
    }
    let result = compare((&mut a, before), (&mut b, after), None)?;
    let Some(path) = diff.filter(|_| result.changed_pixels > 0) else {
        return Ok((result, None));
    };

    // Validate before creating an output. Reuse the open files for the pass
    // that renders the difference, so a path replacement cannot swap inputs.
    a.rewind().map_err(|e| input_error(before, e))?;
    b.rewind().map_err(|e| input_error(after, e))?;
    let mut temp = crate::capture_store::temporary_file(path)?;
    let result = compare(
        (&mut a, before),
        (&mut b, after),
        Some((temp.as_file_mut(), path)),
    )?;
    if result.changed_pixels == 0 {
        return Ok((result, None));
    }
    temp.as_file_mut()
        .rewind()
        .map_err(|e| output_error(path, e))?;
    Ok((result, Some(temp)))
}

fn input_error(path: &Path, reason: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{path:?}: {reason}"))
}

fn output_error(path: &Path, reason: impl fmt::Display) -> io::Error {
    io::Error::other(format!("{path:?}: {reason}"))
}

fn open(path: &Path) -> io::Result<File> {
    let regular = |meta: &std::fs::Metadata| {
        if !meta.is_file() {
            return Err(input_error(path, "expected a regular file"));
        }
        if meta.len() > MAX_BYTES {
            return Err(input_error(
                path,
                format_args!("file exceeds {MAX_MIB} MiB"),
            ));
        }
        Ok(())
    };
    regular(&path.metadata().map_err(|e| input_error(path, e))?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    // A FIFO swapped in after the metadata check must not block open.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path).map_err(|e| input_error(path, e))?;
    regular(&file.metadata().map_err(|e| input_error(path, e))?)?;
    Ok(file)
}

fn rows<'a>(file: &'a mut File, path: &Path) -> io::Result<Rows<'a>> {
    let mut decoder = png::Decoder::new(BufReader::new(file.take(MAX_BYTES)));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(false);
    let header = decoder
        .read_header_info()
        .map_err(|e| input_error(path, e))?;
    if header.interlaced {
        return Err(input_error(path, "interlaced PNGs are unsupported"));
    }
    if header.width > MAX_SIDE || header.height > MAX_SIDE {
        return Err(input_error(
            path,
            format_args!("dimensions exceed {MAX_SIDE} px per side"),
        ));
    }
    if u64::from(header.width) * u64::from(header.height) > MAX_PIXELS {
        return Err(input_error(
            path,
            format_args!("the image exceeds {MAX_PIXELS} pixels"),
        ));
    }
    let reader = decoder.read_info().map_err(|e| input_error(path, e))?;
    if reader.info().animation_control.is_some() {
        return Err(input_error(path, "animated PNGs are unsupported"));
    }
    Ok(reader)
}

fn rgba(pixel: &[u8]) -> [u8; 4] {
    match *pixel {
        [v] => [v, v, v, 255],
        [v, a] => [v, v, v, a],
        [r, g, b] => [r, g, b, 255],
        [r, g, b, a] => [r, g, b, a],
        _ => unreachable!("PNG decoder returns one to four channels"),
    }
}

fn compare(
    (before, before_path): (&mut File, &Path),
    (after, after_path): (&mut File, &Path),
    diff: Option<(&mut File, &Path)>,
) -> io::Result<ScreenshotComparison> {
    let (mut a, mut b) = (rows(before, before_path)?, rows(after, after_path)?);
    let (width, height) = a.info().size();
    let (bw, bh) = b.info().size();
    if (width, height) != (bw, bh) {
        return Err(input_error(
            after_path,
            format_args!("{bw}x{bh} does not match {width}x{height} in {before_path:?}"),
        ));
    }
    let channels = |r: &Rows<'_>| r.output_color_type().0.samples();
    let (ac, bc) = (channels(&a), channels(&b));
    let mut read = |writer: Option<(&mut dyn Write, &Path)>| {
        let mut writer = writer;
        let mut diff_row = Vec::new();
        let mut changed_pixels = 0;
        let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
        for y in 0..height {
            let ar = next_row(&mut a, before_path)?;
            let br = next_row(&mut b, after_path)?;
            for (x, (p, q)) in ar.chunks_exact(ac).zip(br.chunks_exact(bc)).enumerate() {
                let q = rgba(q);
                let changed = rgba(p) != q;
                if changed {
                    let x = x as u32;
                    changed_pixels += 1;
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x);
                    bottom = y;
                }
                if writer.is_some() {
                    let [r, g, b, alpha] = q.map(u32::from);
                    let gray = (77 * r + 150 * g + 29 * b) / 256;
                    let light = (255 - (255 - gray) * alpha / (4 * 255)) as u8;
                    diff_row.extend(if changed { CHANGED } else { [light; 3] });
                }
            }
            if let Some((writer, path)) = writer.as_mut() {
                writer
                    .write_all(&diff_row)
                    .map_err(|e| output_error(path, e))?;
                diff_row.clear();
            }
        }
        finish(&mut a, before_path)?;
        finish(&mut b, after_path)?;
        Ok(ScreenshotComparison {
            width,
            height,
            changed_pixels,
            total_pixels: u64::from(width) * u64::from(height),
            rectangle: (changed_pixels > 0).then(|| ChangedRectangle {
                x: left,
                y: top,
                width: right - left + 1,
                height: bottom - top + 1,
            }),
        })
    };
    let Some((file, path)) = diff else {
        return read(None);
    };
    let png_error = |e| output_error(path, e);
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    let mut png = encoder.write_header().map_err(png_error)?;
    let mut stream = png.stream_writer().map_err(png_error)?;
    let result = read(Some((&mut stream, path)))?;
    stream.finish().map_err(png_error)?;
    png.finish().map_err(png_error)?;
    Ok(result)
}

fn next_row<'a>(reader: &'a mut Rows<'_>, path: &Path) -> io::Result<&'a [u8]> {
    reader
        .next_row()
        .map_err(|e| input_error(path, e))?
        .map(|r| r.data())
        .ok_or_else(|| input_error(path, "missing PNG row"))
}

fn finish(reader: &mut Rows<'_>, path: &Path) -> io::Result<()> {
    // Read through the end of IDAT, including its checksum, then through IEND.
    reader.next_row().map_err(|e| input_error(path, e))?;
    reader.finish().map_err(|e| input_error(path, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use png::ColorType;
    use std::{fs, io::Cursor};

    fn image(path: &Path, size: (u32, u32), color: ColorType, pixels: &[u8]) {
        let mut png = png::Encoder::new(File::create(path).unwrap(), size.0, size.1);
        png.set_color(color);
        if color == ColorType::Indexed {
            png.set_palette([0, 0, 0, 100, 100, 100].as_slice());
        }
        let mut png = png.write_header().unwrap();
        png.write_image_data(pixels).unwrap();
        png.finish().unwrap();
    }

    #[test]
    fn decoded_color_types_compare_equally() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.png");
        let after = dir.path().join("after.png");
        let diff = dir.path().join("diff.png");
        image(&before, (2, 1), ColorType::Grayscale, &[0, 100]);
        for (color, pixels) in [
            (ColorType::Grayscale, &[0, 100][..]),
            (ColorType::Rgb, &[0, 0, 0, 100, 100, 100]),
            (ColorType::Rgba, &[0, 0, 0, 255, 100, 100, 100, 255]),
            (ColorType::GrayscaleAlpha, &[0, 255, 100, 255]),
            (ColorType::Indexed, &[0, 1]),
        ] {
            image(&after, (2, 1), color, pixels);
            let result = compare_screenshots(&before, &after, Some(&diff)).unwrap();
            assert_eq!(result.changed_pixels, 0, "{color:?}");
            assert_eq!(result.rectangle, None);
            assert!(!diff.exists());
        }
    }

    #[test]
    fn counts_a_changed_rectangle_and_draws_the_difference_privately() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.png");
        let after = dir.path().join("after.png");
        let diff = dir.path().join("diff.png");
        image(&before, (5, 4), ColorType::Grayscale, &[0; 20]);
        let mut changed = [0; 20];
        changed[6..9].fill(200);
        changed[11..14].fill(200);
        image(&after, (5, 4), ColorType::Grayscale, &changed);
        let result = compare_screenshots(&before, &after, Some(&diff)).unwrap();
        assert_eq!((result.width, result.height), (5, 4));
        assert_eq!((result.changed_pixels, result.total_pixels), (6, 20));
        assert_eq!(result.proportion(), 0.3);
        assert_eq!(
            result.rectangle,
            Some(ChangedRectangle {
                x: 1,
                y: 1,
                width: 3,
                height: 2
            })
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(diff.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let mut png = png::Decoder::new(Cursor::new(fs::read(diff).unwrap()))
            .read_info()
            .unwrap();
        let mut pixels = [0; 60];
        png.next_frame(&mut pixels).unwrap();
        for (&q, &pixel) in changed.iter().zip(pixels.as_chunks::<3>().0) {
            assert_eq!(pixel, if q == 0 { [192; 3] } else { CHANGED });
        }
    }

    #[test]
    fn bad_inputs_leave_no_difference_file() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before.png");
        let after = dir.path().join("bad.png");
        let diff = dir.path().join("diff.png");
        image(&before, (2, 1), ColorType::Grayscale, &[0, 100]);
        let error = |path: &Path| {
            let err = compare_screenshots(&before, path, Some(&diff)).unwrap_err();
            assert!(err.to_string().contains(&format!("{path:?}")), "{err}");
            assert!(!diff.exists());
            err.to_string()
        };
        assert!(error(dir.path()).contains("regular file"));
        let huge = File::create(&after).unwrap();
        huge.set_len(MAX_BYTES + 1).unwrap();
        assert!(error(&after).contains("512 MiB"));
        drop(huge);
        png::Encoder::new(File::create(&after).unwrap(), MAX_SIDE + 1, MAX_SIDE + 1)
            .write_header()
            .unwrap();
        assert!(error(&after).contains("65536 px"));
        png::Encoder::new(File::create(&after).unwrap(), MAX_SIDE, 8193)
            .write_header()
            .unwrap();
        assert!(error(&after).contains("536870912 pixels"));

        // A 1x1 RGB IHDR with Adam7 interlacing.
        fs::write(
            &after,
            b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\x01\xe7\x70\x63\x48",
        )
        .unwrap();
        assert!(error(&after).contains("interlaced"));
        image(&after, (1, 2), ColorType::Grayscale, &[0, 0]);
        assert!(error(&after).contains("1x2 does not match 2x1"));
        image(&after, (2, 1), ColorType::Grayscale, &[200, 200]);
        let mut data = fs::read(&after).unwrap();
        let iend = data.len() - 12;
        fs::write(&after, &data[..iend]).unwrap();
        error(&after);
        // The last byte of the IDAT CRC, before IEND.
        data[iend - 1] ^= 0xff;
        fs::write(&after, &data).unwrap();
        error(&after);
    }

    #[test]
    fn existing_output_never_overwrites_an_input() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        image(&a, (1, 1), ColorType::Grayscale, &[1]);
        image(&b, (1, 1), ColorType::Grayscale, &[2]);
        let original = fs::read(&a).unwrap();
        let err = compare_screenshots(&a, &b, Some(&a)).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read(&a).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_fifo_input_and_a_symlink_output() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt as _, fs::symlink},
        };
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        let fifo = dir.path().join("pipe.png");
        let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: name points to a null-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        image(&a, (1, 1), ColorType::Grayscale, &[1]);
        let err = compare_screenshots(&a, &fifo, None).unwrap_err();
        assert!(err.to_string().contains("regular file"));
        image(&b, (1, 1), ColorType::Grayscale, &[2]);
        let target = dir.path().join("missing");
        let diff = dir.path().join("diff.png");
        symlink(&target, &diff).unwrap();
        let err = compare_screenshots(&a, &b, Some(&diff)).unwrap_err();
        assert!(err.to_string().contains("already exists"));
        assert_eq!(fs::read_link(diff).unwrap(), target);
        assert!(!target.exists());
    }
}
