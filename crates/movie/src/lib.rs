//! QuickTime movies with JPEG or PNG frames. JPEGs are written while the
//! frames arrive. Chromium's screencast sends a frame only when the page
//! paints, so each frame lasts until the next one: the movie keeps the real
//! timing without repeating frames, and a still page costs nothing.
//!
//! Layout: `ftyp`, then `mdat` with the frames as they come (its 64-bit size
//! is patched at the end), then `moov` with the sample tables. QuickTime
//! Player, VLC, mpv and ffmpeg play it; browsers do not play JPEG video.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Movie and media time units per second: milliseconds.
const TIMESCALE: u32 = 1000;

/// What a finished movie holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub duration_ms: u64,
    pub frames: u64,
    /// The size limit was reached; the movie ends there.
    pub truncated: bool,
}

struct Sample {
    offset: u64,
    size: u32,
    /// Since the recording started.
    at: Duration,
}

/// A movie being written to a temporary file beside `path`, readable by
/// this user only. [`Movie::finish`] renames it into place; dropping it
/// unfinished deletes it.
pub struct Movie {
    file: Option<BufWriter<File>>,
    partial: PathBuf,
    /// Set once the finished movie is at `path`; until then dropping the
    /// movie deletes `partial`, also after a failed finish.
    renamed: bool,
    path: PathBuf,
    /// Offset of the `mdat` header and the end of the data written so far.
    mdat: u64,
    end: u64,
    samples: Vec<Sample>,
    /// Width and height of the first frame, in pixels.
    size: (u16, u16),
    limit: u64,
    /// When a frame would have passed `limit`; the movie ends there.
    full: Option<Duration>,
}

impl Movie {
    /// Starts a movie that will be at most about `limit` bytes.
    pub fn create(path: &Path, limit: u64) -> io::Result<Self> {
        use clast_browser_os::files::Private as _;
        let partial = path.with_extension("partial");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(&partial)?;
        let mut movie = Self {
            file: Some(BufWriter::new(file)),
            partial,
            renamed: false,
            path: path.to_owned(),
            mdat: 0,
            end: 0,
            samples: Vec::new(),
            size: (0, 0),
            limit,
            full: None,
        };
        let ftyp = atom(
            b"ftyp",
            &[b"qt  ", &0x200u32.to_be_bytes()[..], b"qt  "].concat(),
        );
        movie.write(&ftyp)?;
        movie.mdat = movie.end;
        // Size 1: the real size follows as 64 bits, patched by `finish`.
        movie.write(&[&1u32.to_be_bytes()[..], b"mdat", &[0; 8]].concat())?;
        Ok(movie)
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().expect("open until finished");
        file.write_all(bytes)?;
        self.end += bytes.len() as u64;
        Ok(())
    }

    /// Adds a JPEG frame shown from `at` (since the recording started)
    /// until the next one. Returns false, keeping nothing, once the movie is
    /// full; a frame that is not a JPEG is an error.
    pub fn push(&mut self, jpeg: &[u8], at: Duration) -> io::Result<bool> {
        if self.full.is_some() {
            return Ok(false);
        }
        let size = jpeg_size(jpeg)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame is not a JPEG"))?;
        if self.end + jpeg.len() as u64 > self.limit {
            self.full = Some(at);
            return Ok(false);
        }
        if self.samples.is_empty() {
            self.size = size;
        }
        self.samples.push(Sample {
            offset: self.end,
            size: u32::try_from(jpeg.len())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?,
            at,
        });
        self.write(jpeg)?;
        Ok(true)
    }

    /// Ends the movie at `end` (or where it filled up), writes its index
    /// and moves it to its path.
    pub fn finish(mut self, end: Duration) -> io::Result<Finished> {
        if self.samples.is_empty() {
            return Err(io::Error::other("no frame arrived; nothing to record"));
        }
        let end = self.full.unwrap_or(end);
        let durations = durations(&self.samples, end);
        let total: u64 = durations.iter().map(|&d| u64::from(d)).sum();
        let moov = moov(&self.samples, self.size, &durations, total, b"jpeg");
        let mdat_size = self.end - self.mdat;
        let mut file = self.file.take().expect("open until finished");
        file.write_all(&moov)?;
        file.seek(SeekFrom::Start(self.mdat + 8))?;
        file.write_all(&mdat_size.to_be_bytes())?;
        let file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
        file.sync_all()?;
        std::fs::rename(&self.partial, &self.path)?;
        self.renamed = true;
        Ok(Finished {
            duration_ms: total,
            frames: self.samples.len() as u64,
            truncated: self.full.is_some(),
        })
    }
}

/// A lossless QuickTime video from the shell's bounded, equal-size RGB PNGs.
/// The returned bytes stay private until the person chooses a new file.
pub fn png_movie<'a>(
    frames: impl Iterator<Item = (&'a [u8], Duration)>,
    last: Duration,
) -> io::Result<Vec<u8>> {
    let mut out = atom(
        b"ftyp",
        &[b"qt  ", &0x200u32.to_be_bytes()[..], b"qt  "].concat(),
    );
    let mdat = out.len();
    out.extend(atom(b"mdat", &[]));
    let mut samples = Vec::new();
    let mut size = None;
    let mut first = None;
    for (png, at) in frames {
        // The target may be offscreen at the start. Playback and APNG
        // both begin at the first captured frame.
        let at = at.saturating_sub(*first.get_or_insert(at));
        let invalid = || io::Error::other("expected equal-size PNG frames");
        if !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
            return Err(invalid());
        }
        let dimension = |offset: usize| {
            let bytes = png.get(offset..offset + 4)?.try_into().ok()?;
            u16::try_from(u32::from_be_bytes(bytes))
                .ok()
                .filter(|n| *n > 0)
        };
        let current = (
            dimension(16).ok_or_else(invalid)?,
            dimension(20).ok_or_else(invalid)?,
        );
        if size
            .replace(current)
            .is_some_and(|previous| previous != current)
        {
            return Err(invalid());
        }
        samples.push(Sample {
            offset: out.len() as u64,
            size: u32::try_from(png.len()).map_err(|_| invalid())?,
            at,
        });
        out.extend_from_slice(png);
    }
    let size = size.ok_or_else(|| io::Error::other("no frames to save"))?;
    let length =
        u32::try_from(out.len() - mdat).map_err(|_| io::Error::other("movie too large"))?;
    out[mdat..mdat + 4].copy_from_slice(&length.to_be_bytes());
    let durations = durations(&samples, samples.last().unwrap().at.saturating_add(last));
    let total = durations.iter().map(|&d| u64::from(d)).sum();
    out.extend(moov(&samples, size, &durations, total, b"png "));
    Ok(out)
}

fn moov(
    samples: &[Sample],
    (w, h): (u16, u16),
    durations: &[u32],
    total: u64,
    codec: &[u8; 4],
) -> Vec<u8> {
    let total = u32::try_from(total).unwrap_or(u32::MAX);
    let count = samples.len() as u32;

    let mut stts = full(0);
    let runs = runs(durations);
    put32(&mut stts, runs.len() as u32);
    for (n, d) in runs {
        put32(&mut stts, n);
        put32(&mut stts, d);
    }
    let mut stsc = full(0);
    for v in [1, 1, 1, 1] {
        put32(&mut stsc, v); // one entry: every chunk holds one sample
    }
    let mut stsz = full(0);
    put32(&mut stsz, 0);
    put32(&mut stsz, count);
    let mut co64 = full(0);
    put32(&mut co64, count);
    for s in samples {
        put32(&mut stsz, s.size);
        co64.extend_from_slice(&s.offset.to_be_bytes());
    }
    let stbl = atom(
        b"stbl",
        &[
            atom(b"stsd", &stsd(w, h, codec)),
            atom(b"stts", &stts),
            atom(b"stsc", &stsc),
            atom(b"stsz", &stsz),
            atom(b"co64", &co64),
        ]
        .concat(),
    );

    let mut vmhd = full(1);
    vmhd.extend_from_slice(&[0; 8]); // copy mode, no opcolor
    let mut dref = full(0);
    put32(&mut dref, 1);
    dref.extend(atom(b"alis", &full(1))); // the data is in this file
    let minf = atom(
        b"minf",
        &[
            atom(b"vmhd", &vmhd),
            atom(b"hdlr", &hdlr(b"dhlr", b"alis", "DataHandler")),
            atom(b"dinf", &atom(b"dref", &dref)),
            stbl,
        ]
        .concat(),
    );
    let mut mdhd = full(0);
    for v in [0, 0, TIMESCALE, total] {
        put32(&mut mdhd, v); // creation, modification, timescale, duration
    }
    mdhd.extend_from_slice(&[0; 4]); // language, quality
    let mdia = atom(
        b"mdia",
        &[
            atom(b"mdhd", &mdhd),
            atom(b"hdlr", &hdlr(b"mhlr", b"vide", "VideoHandler")),
            minf,
        ]
        .concat(),
    );

    let mut tkhd = full(0x3); // enabled, in the movie
    for v in [0, 0, 1, 0, total, 0, 0] {
        put32(&mut tkhd, v); // times, track 1, reserved, duration, reserved
    }
    tkhd.extend_from_slice(&[0; 8]); // layer, group, volume, reserved
    tkhd.extend(MATRIX);
    put32(&mut tkhd, u32::from(w) << 16);
    put32(&mut tkhd, u32::from(h) << 16);
    let trak = atom(b"trak", &[atom(b"tkhd", &tkhd), mdia].concat());

    let mut mvhd = full(0);
    for v in [0, 0, TIMESCALE, total, 0x0001_0000] {
        put32(&mut mvhd, v); // times, timescale, duration, rate 1.0
    }
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0; 10]);
    mvhd.extend(MATRIX);
    mvhd.extend_from_slice(&[0; 24]); // preview, poster, selection, current
    put32(&mut mvhd, 2); // next track id
    atom(b"moov", &[atom(b"mvhd", &mvhd), trak].concat())
}

impl Drop for Movie {
    fn drop(&mut self) {
        if !self.renamed {
            // Closed first: some file systems on Windows keep an open file.
            drop(self.file.take());
            if let Err(e) = std::fs::remove_file(&self.partial) {
                eprintln!("DIAG partial: {e}");
            }
        }
    }
}

/// Identity transform, 16.16 and 2.30 fixed point.
const MATRIX: [u8; 36] = {
    let mut m = [0u8; 36];
    m[1] = 1; // a = 1.0
    m[17] = 1; // d = 1.0
    m[32] = 0x40; // w = 1.0
    m
};

/// How long each frame shows, in milliseconds: until the next frame, the
/// last one until `end`. The first frame shows from the start. Every frame
/// lasts at least 1 ms so none is dropped.
fn durations(samples: &[Sample], end: Duration) -> Vec<u32> {
    let ms = |d: Duration| d.as_millis() as u64;
    let mut starts: Vec<u64> = samples.iter().map(|s| ms(s.at)).collect();
    starts[0] = 0;
    starts.push(ms(end));
    starts
        .windows(2)
        .map(|w| u32::try_from(w[1].saturating_sub(w[0]).max(1)).unwrap_or(u32::MAX))
        .collect()
}

/// Run-length encoding of `stts`: (count, duration).
fn runs(durations: &[u32]) -> Vec<(u32, u32)> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations {
        match runs.last_mut() {
            Some((n, last)) if *last == d => *n += 1,
            _ => runs.push((1, d)),
        }
    }
    runs
}

fn stsd(w: u16, h: u16, codec: &[u8; 4]) -> Vec<u8> {
    let mut entry = Vec::new();
    entry.extend_from_slice(&[0; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes()); // data reference 1
    entry.extend_from_slice(&[0; 4]); // version, revision
    for v in [0, 0, 0x200] {
        put32(&mut entry, v); // vendor, temporal quality, spatial quality
    }
    entry.extend_from_slice(&w.to_be_bytes());
    entry.extend_from_slice(&h.to_be_bytes());
    put32(&mut entry, 72 << 16); // 72 dpi
    put32(&mut entry, 72 << 16);
    put32(&mut entry, 0);
    entry.extend_from_slice(&1u16.to_be_bytes()); // one frame per sample
    let name: &[u8] = if codec == b"png " {
        b"PNG"
    } else {
        b"Photo - JPEG"
    };
    let mut compressor = [0u8; 32];
    compressor[0] = name.len() as u8;
    compressor[1..=name.len()].copy_from_slice(name);
    entry.extend_from_slice(&compressor);
    entry.extend_from_slice(&24u16.to_be_bytes()); // depth
    entry.extend_from_slice(&(-1i16).to_be_bytes()); // no color table
    let mut stsd = full(0);
    put32(&mut stsd, 1);
    stsd.extend(atom(codec, &entry));
    stsd
}

fn hdlr(component: &[u8; 4], subtype: &[u8; 4], name: &str) -> Vec<u8> {
    let mut h = full(0);
    h.extend_from_slice(component);
    h.extend_from_slice(subtype);
    h.extend_from_slice(&[0; 12]); // manufacturer, flags, mask
    h.push(name.len() as u8);
    h.extend_from_slice(name.as_bytes());
    h
}

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut a = Vec::with_capacity(8 + body.len());
    put32(&mut a, 8 + body.len() as u32);
    a.extend_from_slice(kind);
    a.extend_from_slice(body);
    a
}

/// A full atom's version (0) and flags.
fn full(flags: u32) -> Vec<u8> {
    flags.to_be_bytes().to_vec()
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// Width and height from a JPEG's frame header.
pub fn jpeg_size(jpeg: &[u8]) -> Option<(u16, u16)> {
    if !jpeg.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let be16 = |i: usize| Some(u16::from_be_bytes([*jpeg.get(i)?, *jpeg.get(i + 1)?]));
    let mut i = 2;
    loop {
        if *jpeg.get(i)? != 0xFF {
            return None;
        }
        let marker = *jpeg.get(i + 1)?;
        match marker {
            0xFF => i += 1, // fill byte
            // Start of frame, any kind (not DHT, JPG or DAC).
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return Some((be16(i + 7)?, be16(i + 5)?));
            }
            0xDA | 0xD9 => return None, // scan or end before a frame header
            _ => i += 2 + usize::from(be16(i + 2)?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JPEG frame header and nothing else: enough for the movie, which
    /// never decodes its frames.
    fn frame(w: u16, h: u16, tag: u8) -> Vec<u8> {
        let mut f = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, tag, tag];
        f.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        f.extend_from_slice(&h.to_be_bytes());
        f.extend_from_slice(&w.to_be_bytes());
        f.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);
        f
    }

    /// The children of the atom at `path` below the top level.
    fn find<'a>(mut data: &'a [u8], path: &[&[u8; 4]]) -> &'a [u8] {
        for kind in path {
            let mut rest = data;
            data = loop {
                assert!(rest.len() >= 8, "no {:?} atom", std::str::from_utf8(*kind));
                let mut size = u64::from(u32::from_be_bytes(rest[..4].try_into().unwrap()));
                let mut head = 8;
                if size == 1 {
                    size = u64::from_be_bytes(rest[8..16].try_into().unwrap());
                    head = 16;
                }
                let size = size as usize;
                if &rest[4..8] == *kind {
                    break &rest[head..size];
                }
                rest = &rest[size..];
            };
        }
        data
    }

    fn be32(b: &[u8], i: usize) -> u32 {
        u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
    }

    #[test]
    fn png_movie_excludes_the_wait_for_the_first_visible_frame() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x10\0\0\0\x10";
        let frames = [10_000, 10_167]
            .into_iter()
            .map(|ms| (png.as_slice(), Duration::from_millis(ms)));
        let data = png_movie(frames, Duration::from_millis(167)).unwrap();
        let stts = find(
            &data,
            &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stts"],
        );
        assert_eq!((be32(stts, 8), be32(stts, 12)), (2, 167));
        assert_eq!(be32(find(&data, &[b"moov", b"mvhd"]), 16), 334);
    }

    #[test]
    fn frames_keep_their_timing_and_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.mov");
        let mut movie = Movie::create(&path, 1 << 20).unwrap();
        let frames = [frame(640, 480, 1), frame(640, 480, 2), frame(640, 480, 3)];
        // The first frame arrives late and still starts the movie.
        for (f, ms) in frames.iter().zip([30, 500, 1000]) {
            assert!(movie.push(f, Duration::from_millis(ms)).unwrap());
        }
        let done = movie.finish(Duration::from_millis(2000)).unwrap();
        assert_eq!(
            done,
            Finished {
                duration_ms: 2000,
                frames: 3,
                truncated: false
            }
        );
        assert!(!path.with_extension("partial").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }

        let data = std::fs::read(&path).unwrap();
        let mvhd = find(&data, &[b"moov", b"mvhd"]);
        assert_eq!((be32(mvhd, 12), be32(mvhd, 16)), (1000, 2000));
        let tkhd = find(&data, &[b"moov", b"trak", b"tkhd"]);
        assert_eq!((be32(tkhd, 76), be32(tkhd, 80)), (640 << 16, 480 << 16));
        let stbl = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
        let at = |leaf: &[u8; 4]| {
            let mut p = stbl.to_vec();
            p.push(leaf);
            find(&data, &p)
        };
        // 500 ms, then 500 ms, then 1000 ms.
        let stts = at(b"stts");
        assert_eq!(be32(stts, 4), 2);
        assert_eq!((be32(stts, 8), be32(stts, 12)), (2, 500));
        assert_eq!((be32(stts, 16), be32(stts, 20)), (1, 1000));
        let (stsz, co64) = (at(b"stsz"), at(b"co64"));
        assert_eq!(be32(stsz, 8), 3);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(be32(stsz, 12 + 4 * i) as usize, f.len());
            let off = u64::from_be_bytes(co64[8 + 8 * i..16 + 8 * i].try_into().unwrap());
            assert_eq!(&data[off as usize..off as usize + f.len()], f.as_slice());
        }
        // The mdat size covers exactly the frames.
        let mdat = find(&data, &[b"mdat"]);
        assert_eq!(mdat.len(), frames.iter().map(Vec::len).sum::<usize>());
        let stsd = at(b"stsd");
        assert_eq!(&stsd[12..16], b"jpeg");
    }

    #[test]
    fn a_full_movie_ends_where_it_filled_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.mov");
        let f = frame(10, 10, 0);
        let limit = 40 + 2 * f.len() as u64;
        let mut movie = Movie::create(&path, limit).unwrap();
        assert!(movie.push(&f, Duration::ZERO).unwrap());
        assert!(movie.push(&f, Duration::from_millis(100)).unwrap());
        assert!(!movie.push(&f, Duration::from_millis(300)).unwrap());
        assert!(!movie.push(&f, Duration::from_millis(400)).unwrap());
        let done = movie.finish(Duration::from_secs(9)).unwrap();
        assert_eq!(
            done,
            Finished {
                duration_ms: 300,
                frames: 2,
                truncated: true
            }
        );
    }

    #[test]
    fn an_unfinished_or_empty_movie_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.mov");
        let mut movie = Movie::create(&path, 1 << 20).unwrap();
        movie.push(&frame(4, 4, 0), Duration::ZERO).unwrap();
        drop(movie);
        let empty = Movie::create(&path, 1 << 20).unwrap();
        assert!(empty.finish(Duration::from_secs(1)).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let mut movie = Movie::create(&path, 1 << 20).unwrap();
        let err = movie.push(b"not a jpeg", Duration::ZERO).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        drop(movie);

        // A finish that fails at the last step (here the rename, onto a
        // non-empty directory) still removes the partial file.
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("x"), b"").unwrap();
        let mut movie = Movie::create(&path, 1 << 20).unwrap();
        movie.push(&frame(4, 4, 0), Duration::ZERO).unwrap();
        assert!(movie.finish(Duration::from_secs(1)).is_err());
        assert!(!path.with_extension("partial").exists());
    }

    #[test]
    fn jpeg_size_skips_segments_before_the_frame_header() {
        assert_eq!(jpeg_size(&frame(1280, 720, 9)), Some((1280, 720)));
        assert_eq!(jpeg_size(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
        assert_eq!(jpeg_size(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]), None);
    }
}
