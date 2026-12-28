//! Blu-ray PGS (`hdmv_pgs_subtitle`) parsing: a `.sup` byte stream in, timed
//! RGBA pictures out. Pure: no I/O beyond a `Read`, no child processes.
//!
//! A `.sup` file is a run of segments, each `"PG"`, a 90 kHz PTS, a DTS, a type
//! and a 16-bit payload length. Segments group into display sets (PCS … END):
//!
//! * PCS (0x16) — the composition: video size, epoch state, which palette, and
//!   which objects go where (optionally cropped, optionally forced).
//! * WDS (0x17) — windows; only positions, which the PCS repeats, so ignored.
//! * PDS (0x14) — palette entries (Y, Cr, Cb, alpha).
//! * ODS (0x15) — one object's run-length-coded picture, possibly split over
//!   several segments.
//! * END (0x80) — the display set is complete and takes effect at the PCS's PTS.
//!
//! An *epoch start* PCS discards every palette and object; later sets in the
//! epoch may reuse them. A display set with no composition objects clears the
//! screen and is what ends a cue; a new picture ends the previous one too.
//! Palette-only updates (fades) and repeats of the picture already on screen
//! extend the running cue instead of splitting it.

use std::collections::HashMap;
use std::io::{self, Read};

/// Segment type bytes.
pub const SEG_PDS: u8 = 0x14;
pub const SEG_ODS: u8 = 0x15;
pub const SEG_PCS: u8 = 0x16;
pub const SEG_WDS: u8 = 0x17;
pub const SEG_END: u8 = 0x80;

/// A cue with no clearing display set before the stream ends is shown this long.
pub const OPEN_CUE_MS: u64 = 4_000;
/// Objects larger than this many pixels are refused (a corrupt size field must
/// not allocate gigabytes). 4096 x 2304.
const MAX_OBJECT_PIXELS: usize = 4096 * 2304;

/// A straight-alpha RGBA picture, row-major, 4 bytes per pixel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

impl Bitmap {
    pub fn new(width: usize, height: usize) -> Self {
        Bitmap {
            width,
            height,
            rgba: vec![0; width * height * 4],
        }
    }

    /// Whether any pixel is visible at all.
    pub fn visible(&self) -> bool {
        self.rgba.chunks_exact(4).any(|p| p[3] > 0)
    }

    /// Sum of alpha over the picture; larger means more opaque.
    pub fn opacity(&self) -> u64 {
        self.rgba.chunks_exact(4).map(|p| u64::from(p[3])).sum()
    }
}

/// One picture of a cue and where it sits on the video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub bitmap: Bitmap,
}

/// One on-screen subtitle: when it shows and its pictures, top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageCue {
    pub start_ms: u64,
    pub end_ms: u64,
    /// Marked forced (shown even with subtitles off).
    pub forced: bool,
    pub regions: Vec<Region>,
}

/// One `.sup` segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    /// Presentation time in 90 kHz ticks, as stored (wraps at 2^32).
    pub pts: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// Read the next segment. `Ok(None)` at a clean end of stream and also at a
/// truncated tail (a cut-off file still yields every complete segment).
/// Bytes that are not a segment header are an error.
pub fn read_segment<R: Read>(r: &mut R) -> io::Result<Option<Segment>> {
    let mut head = [0u8; 13];
    if !read_full(r, &mut head)? {
        return Ok(None);
    }
    if &head[0..2] != b"PG" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a PGS segment",
        ));
    }
    let pts = u32::from_be_bytes([head[2], head[3], head[4], head[5]]);
    let len = usize::from(u16::from_be_bytes([head[11], head[12]]));
    let mut payload = vec![0u8; len];
    if !read_full(r, &mut payload)? {
        return Ok(None);
    }
    Ok(Some(Segment {
        pts,
        kind: head[10],
        payload,
    }))
}

/// Fill `buf` completely; `false` when the stream ends first.
fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => return Ok(false),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Decode PGS run-length data into palette indices, `width * height` of them.
/// Short or over-long lines are padded / clipped; a truncated stream leaves the
/// remaining rows at index 0.
pub fn decode_rle(data: &[u8], width: usize, height: usize) -> Vec<u8> {
    let mut out = vec![0u8; width * height];
    let (mut x, mut y, mut i) = (0usize, 0usize, 0usize);
    while i < data.len() && y < height {
        let b = data[i];
        i += 1;
        let (run, color) = if b != 0 {
            (1usize, b)
        } else {
            let Some(&flags) = data.get(i) else { break };
            i += 1;
            if flags == 0 {
                x = 0;
                y += 1;
                continue;
            }
            let mut run = usize::from(flags & 0x3f);
            if flags & 0x40 != 0 {
                let Some(&low) = data.get(i) else { break };
                i += 1;
                run = (run << 8) | usize::from(low);
            }
            let color = if flags & 0x80 != 0 {
                let Some(&c) = data.get(i) else { break };
                i += 1;
                c
            } else {
                0
            };
            (run, color)
        };
        let end = (x + run).min(width);
        if color != 0 && x < end {
            out[y * width + x..y * width + end].fill(color);
        }
        x += run;
    }
    out
}

/// One palette entry (limited-range Y, Cr, Cb + alpha) to straight RGBA.
/// `hd` picks BT.709 (video height 600 and up) over BT.601.
pub fn ycbcr_to_rgba(y: u8, cr: u8, cb: u8, alpha: u8, hd: bool) -> [u8; 4] {
    let (kr, kb) = if hd { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let yy = (f64::from(y) - 16.0) * 255.0 / 219.0;
    let pb = (f64::from(cb) - 128.0) * 255.0 / 224.0;
    let pr = (f64::from(cr) - 128.0) * 255.0 / 224.0;
    let r = yy + 2.0 * (1.0 - kr) * pr;
    let b = yy + 2.0 * (1.0 - kb) * pb;
    let g = (yy - kr * r - kb * b) / kg;
    let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    [c(r), c(g), c(b), alpha]
}

type Palette = Box<[[u8; 4]; 256]>;

#[derive(Debug, Clone)]
struct Object {
    width: usize,
    height: usize,
    /// Declared RLE byte count (from the first fragment).
    expected: usize,
    rle: Vec<u8>,
    version: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Placement {
    object: u16,
    forced: bool,
    x: u32,
    y: u32,
    /// (x, y, width, height) inside the object.
    crop: Option<(u32, u32, u32, u32)>,
}

#[derive(Debug, Clone)]
struct Composition {
    pts_ms: u64,
    palette: u8,
    placements: Vec<Placement>,
}

/// What is on screen right now.
#[derive(Debug)]
struct Showing {
    cue: ImageCue,
    /// Placement list plus object versions; equal means "same pictures".
    key: Vec<(Placement, u8)>,
}

/// Streaming PGS decoder: feed segments in order, collect finished cues.
#[derive(Debug, Default)]
pub struct Decoder {
    palettes: HashMap<u8, Palette>,
    objects: HashMap<u16, Object>,
    pending: Option<Composition>,
    showing: Option<Showing>,
    /// Whether the display set being read carried object data.
    redrawn: bool,
    hd: bool,
    /// PTS unwrapping: the last raw PTS and the wraps seen so far.
    last_pts: Option<u32>,
    wraps: u64,
    last_ms: u64,
}

/// Most object pixels one composition may paint: two full 4K planes, where the
/// format allows two objects. A crafted stream may place one large object
/// hundreds of times.
const MAX_RENDER_PIXELS: usize = 2 * 4096 * 2304;

impl Decoder {
    pub fn new() -> Self {
        Decoder {
            hd: true,
            ..Default::default()
        }
    }

    /// 90 kHz ticks to milliseconds on a timeline that does not wrap.
    fn millis(&mut self, pts: u32) -> u64 {
        if let Some(last) = self.last_pts {
            // A drop of more than half the range is a wrap, not a reorder.
            if pts < last && last - pts > u32::MAX / 2 {
                self.wraps += 1;
            }
        }
        self.last_pts = Some(pts);
        let ticks = (self.wraps << 32) + u64::from(pts);
        (ticks + 45) / 90
    }

    /// Feed one segment. Returns the cue this segment finished, if any.
    pub fn push(&mut self, seg: &Segment) -> Option<ImageCue> {
        match seg.kind {
            SEG_PCS => {
                self.begin(seg);
                None
            }
            SEG_PDS => {
                self.palette(&seg.payload);
                None
            }
            SEG_ODS => {
                self.object(&seg.payload);
                None
            }
            SEG_END => self.end(),
            _ => None,
        }
    }

    pub(super) fn unclosed_start_ms(&self) -> Option<u64> {
        let showing = self.showing.as_ref().map(|value| value.cue.start_ms);
        let pending = self.pending.as_ref().map(|value| value.pts_ms);
        showing.into_iter().chain(pending).min()
    }

    /// End of stream: a cue still on screen is closed [`OPEN_CUE_MS`] after
    /// its start (or at the last timestamp seen, if that is later).
    pub fn finish(&mut self) -> Option<ImageCue> {
        let mut showing = self.showing.take()?;
        showing.cue.end_ms = (showing.cue.start_ms + OPEN_CUE_MS).max(self.last_ms);
        Some(showing.cue)
    }

    fn begin(&mut self, seg: &Segment) {
        let p = &seg.payload;
        let pts_ms = self.millis(seg.pts);
        self.last_ms = self.last_ms.max(pts_ms);
        if p.len() < 11 {
            self.pending = None;
            return;
        }
        let height = u16::from_be_bytes([p[2], p[3]]);
        self.hd = height >= 600;
        let state = p[7] & 0xc0;
        if state == 0x80 {
            // Epoch start: nothing carries over.
            self.palettes.clear();
            self.objects.clear();
        }
        self.redrawn = false;
        let palette = p[9];
        let count = usize::from(p[10]);
        let mut placements = Vec::with_capacity(count);
        let mut i = 11;
        for _ in 0..count {
            if i + 8 > p.len() {
                break;
            }
            let object = u16::from_be_bytes([p[i], p[i + 1]]);
            let flags = p[i + 3];
            let x = u32::from(u16::from_be_bytes([p[i + 4], p[i + 5]]));
            let y = u32::from(u16::from_be_bytes([p[i + 6], p[i + 7]]));
            i += 8;
            let crop = if flags & 0x80 != 0 {
                if i + 8 > p.len() {
                    break;
                }
                let f = |o: usize| u32::from(u16::from_be_bytes([p[i + o], p[i + o + 1]]));
                let c = (f(0), f(2), f(4), f(6));
                i += 8;
                Some(c)
            } else {
                None
            };
            placements.push(Placement {
                object,
                forced: flags & 0x40 != 0,
                x,
                y,
                crop,
            });
        }
        self.pending = Some(Composition {
            pts_ms,
            palette,
            placements,
        });
    }

    fn palette(&mut self, p: &[u8]) {
        if p.len() < 2 {
            return;
        }
        let hd = self.hd;
        let pal = self
            .palettes
            .entry(p[0])
            .or_insert_with(|| Box::new([[0u8; 4]; 256]));
        for e in p[2..].chunks_exact(5) {
            pal[usize::from(e[0])] = ycbcr_to_rgba(e[1], e[2], e[3], e[4], hd);
        }
    }

    fn object(&mut self, p: &[u8]) {
        if p.len() < 4 {
            return;
        }
        self.redrawn = true;
        let id = u16::from_be_bytes([p[0], p[1]]);
        let (version, flags) = (p[2], p[3]);
        if flags & 0x80 != 0 {
            // First fragment: 24-bit length (covers width + height + data).
            if p.len() < 11 {
                return;
            }
            let total = (usize::from(p[4]) << 16) | (usize::from(p[5]) << 8) | usize::from(p[6]);
            let width = usize::from(u16::from_be_bytes([p[7], p[8]]));
            let height = usize::from(u16::from_be_bytes([p[9], p[10]]));
            if width == 0 || height == 0 || width * height > MAX_OBJECT_PIXELS {
                self.objects.remove(&id);
                return;
            }
            self.objects.insert(
                id,
                Object {
                    width,
                    height,
                    expected: total.saturating_sub(4),
                    rle: p[11..].to_vec(),
                    version,
                },
            );
        } else if let Some(obj) = self.objects.get_mut(&id) {
            // Continuation; never grow past what the first fragment declared.
            let room = obj.expected.saturating_sub(obj.rle.len());
            let body = &p[4..];
            obj.rle.extend_from_slice(&body[..body.len().min(room)]);
        }
    }

    fn end(&mut self) -> Option<ImageCue> {
        let comp = self.pending.take()?;
        let key: Vec<(Placement, u8)> = comp
            .placements
            .iter()
            .filter_map(|pl| {
                self.objects
                    .get(&pl.object)
                    .map(|o| (pl.clone(), o.version))
            })
            .collect();
        let regions = self.render(&comp);
        let forced = comp.placements.iter().any(|p| p.forced);

        if regions.is_empty() {
            // Cleared (or faded to nothing): the running cue ends here.
            let mut done = self.showing.take()?;
            done.cue.end_ms = comp.pts_ms.max(done.cue.start_ms);
            return Some(done.cue);
        }
        if let Some(showing) = self.showing.as_mut() {
            let same_pictures = !self.redrawn && showing.key == key;
            if same_pictures || showing.cue.regions == regions {
                // A palette update (fade) or a repeat for random access: keep
                // the most opaque rendering, do not split the cue.
                let opacity = |rs: &[Region]| rs.iter().map(|r| r.bitmap.opacity()).sum::<u64>();
                if opacity(&regions) > opacity(&showing.cue.regions) {
                    showing.cue.regions = regions;
                }
                showing.cue.forced |= forced;
                return None;
            }
        }
        let next = Showing {
            cue: ImageCue {
                start_ms: comp.pts_ms,
                end_ms: comp.pts_ms,
                forced,
                regions,
            },
            key,
        };
        let mut done = self.showing.replace(next)?;
        done.cue.end_ms = comp.pts_ms.max(done.cue.start_ms);
        Some(done.cue)
    }

    /// Paint every placed object with the composition's palette. Invisible
    /// results are dropped; regions come back top to bottom, left to right.
    fn render(&self, comp: &Composition) -> Vec<Region> {
        let Some(palette) = self.palettes.get(&comp.palette) else {
            return Vec::new();
        };
        let mut regions = Vec::new();
        let mut budget = MAX_RENDER_PIXELS;
        for pl in &comp.placements {
            let Some(obj) = self.objects.get(&pl.object) else {
                continue;
            };
            let Some(left) = budget.checked_sub(obj.width * obj.height) else {
                break;
            };
            budget = left;
            let indices = decode_rle(&obj.rle, obj.width, obj.height);
            let (cx, cy, cw, ch) = match pl.crop {
                Some((x, y, w, h)) => {
                    let x = (x as usize).min(obj.width);
                    let y = (y as usize).min(obj.height);
                    (
                        x,
                        y,
                        (w as usize).min(obj.width - x),
                        (h as usize).min(obj.height - y),
                    )
                }
                None => (0, 0, obj.width, obj.height),
            };
            if cw == 0 || ch == 0 {
                continue;
            }
            let mut bitmap = Bitmap::new(cw, ch);
            for row in 0..ch {
                let src = &indices[(cy + row) * obj.width + cx..][..cw];
                let dst = &mut bitmap.rgba[row * cw * 4..][..cw * 4];
                for (px, &idx) in dst.chunks_exact_mut(4).zip(src) {
                    px.copy_from_slice(&palette[usize::from(idx)]);
                }
            }
            if bitmap.visible() {
                regions.push(Region {
                    x: pl.x,
                    y: pl.y,
                    bitmap,
                });
            }
        }
        regions.sort_by_key(|r| (r.y, r.x));
        regions
    }
}

/// Decode a whole `.sup` stream. Stops quietly at the first malformed segment
/// header; everything before it is returned.
pub fn decode_all<R: Read>(mut reader: R) -> Vec<ImageCue> {
    let mut decoder = Decoder::new();
    let mut cues = Vec::new();
    while let Ok(Some(seg)) = read_segment(&mut reader) {
        cues.extend(decoder.push(&seg));
    }
    cues.extend(decoder.finish());
    cues
}

#[cfg(test)]
pub(crate) mod testkit {
    //! A tiny PGS writer, the mirror image of the parser, for hermetic tests.

    pub fn seg(pts: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = b"PG".to_vec();
        v.extend_from_slice(&pts.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes());
        v.push(kind);
        v.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// (object id, x, y, forced, crop)
    pub type Place = (u16, u16, u16, bool, Option<(u16, u16, u16, u16)>);

    pub fn pcs(
        pts: u32,
        height: u16,
        state: u8,
        palette_update: bool,
        places: &[Place],
    ) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1920u16.to_be_bytes());
        p.extend_from_slice(&height.to_be_bytes());
        p.push(0x10);
        p.extend_from_slice(&0u16.to_be_bytes());
        p.push(state);
        p.push(if palette_update { 0x80 } else { 0 });
        p.push(0);
        p.push(places.len() as u8);
        for (i, (id, x, y, forced, crop)) in places.iter().enumerate() {
            p.extend_from_slice(&id.to_be_bytes());
            p.push(i as u8);
            p.push((if *forced { 0x40 } else { 0 }) | (if crop.is_some() { 0x80 } else { 0 }));
            p.extend_from_slice(&x.to_be_bytes());
            p.extend_from_slice(&y.to_be_bytes());
            if let Some((a, b, c, d)) = crop {
                for v in [a, b, c, d] {
                    p.extend_from_slice(&v.to_be_bytes());
                }
            }
        }
        seg(pts, super::SEG_PCS, &p)
    }

    /// entries: (index, Y, Cr, Cb, alpha)
    pub fn pds(pts: u32, entries: &[(u8, u8, u8, u8, u8)]) -> Vec<u8> {
        let mut p = vec![0, 0];
        for e in entries {
            p.extend_from_slice(&[e.0, e.1, e.2, e.3, e.4]);
        }
        seg(pts, super::SEG_PDS, &p)
    }

    pub fn rle(indices: &[u8], width: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for row in indices.chunks(width) {
            let mut x = 0;
            while x < row.len() {
                let c = row[x];
                let mut n = 1;
                while x + n < row.len() && row[x + n] == c && n < 16383 {
                    n += 1;
                }
                match (c, n) {
                    (c, n) if c != 0 && n <= 2 => out.extend(std::iter::repeat_n(c, n)),
                    (0, n) if n < 64 => out.extend_from_slice(&[0, n as u8]),
                    (0, n) => out.extend_from_slice(&[0, 0x40 | (n >> 8) as u8, n as u8]),
                    (c, n) if n < 64 => out.extend_from_slice(&[0, 0x80 | n as u8, c]),
                    (c, n) => out.extend_from_slice(&[0, 0xc0 | (n >> 8) as u8, n as u8, c]),
                }
                x += n;
            }
            out.extend_from_slice(&[0, 0]);
        }
        out
    }

    /// One object as `fragments` ODS segments.
    pub fn ods(pts: u32, id: u16, indices: &[u8], width: u16, fragments: usize) -> Vec<u8> {
        let height = (indices.len() / width as usize) as u16;
        let data = rle(indices, width as usize);
        let total = data.len() + 4;
        let per = data.len().div_ceil(fragments.max(1)).max(1);
        let chunks: Vec<&[u8]> = data.chunks(per).collect();
        let mut out = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut p = Vec::new();
            p.extend_from_slice(&id.to_be_bytes());
            p.push(0);
            p.push(
                (if i == 0 { 0x80 } else { 0 }) | (if i + 1 == chunks.len() { 0x40 } else { 0 }),
            );
            if i == 0 {
                p.extend_from_slice(&[(total >> 16) as u8, (total >> 8) as u8, total as u8]);
                p.extend_from_slice(&width.to_be_bytes());
                p.extend_from_slice(&height.to_be_bytes());
            }
            p.extend_from_slice(chunk);
            out.extend(seg(pts, super::SEG_ODS, &p));
        }
        out
    }

    pub fn end(pts: u32) -> Vec<u8> {
        seg(pts, super::SEG_END, &[])
    }

    /// White opaque on index 1, black opaque on index 2 (index 0 transparent).
    pub const WHITE_BLACK: [(u8, u8, u8, u8, u8); 2] =
        [(1, 235, 128, 128, 255), (2, 16, 128, 128, 255)];

    /// A complete epoch-start display set showing one object.
    pub fn show(pts: u32, indices: &[u8], width: u16, x: u16, y: u16) -> Vec<u8> {
        let mut v = pcs(pts, 1080, 0x80, false, &[(0, x, y, false, None)]);
        v.extend(pds(pts, &WHITE_BLACK));
        v.extend(ods(pts, 0, indices, width, 1));
        v.extend(end(pts));
        v
    }

    /// A display set with no objects: clears the screen.
    pub fn clear(pts: u32) -> Vec<u8> {
        let mut v = pcs(pts, 1080, 0x00, false, &[]);
        v.extend(end(pts));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    const W: [u8; 4] = [255, 255, 255, 255];
    const K: [u8; 4] = [0, 0, 0, 255];
    const T: [u8; 4] = [0, 0, 0, 0];

    fn px(b: &Bitmap, x: usize, y: usize) -> [u8; 4] {
        let i = (y * b.width + x) * 4;
        [b.rgba[i], b.rgba[i + 1], b.rgba[i + 2], b.rgba[i + 3]]
    }

    #[test]
    fn reads_segments_and_stops_at_a_truncated_tail() {
        let mut data = seg(90_000, SEG_PCS, &[1, 2, 3]);
        data.extend(seg(180_000, SEG_END, &[]));
        let whole = data.len();
        data.extend_from_slice(&seg(1, SEG_PDS, &[9; 40])[..20]);
        let mut r = &data[..];
        let a = read_segment(&mut r).unwrap().unwrap();
        assert_eq!(
            (a.pts, a.kind, a.payload.as_slice()),
            (90_000, SEG_PCS, &[1u8, 2, 3][..])
        );
        let b = read_segment(&mut r).unwrap().unwrap();
        assert_eq!((b.pts, b.kind, b.payload.len()), (180_000, SEG_END, 0));
        assert!(read_segment(&mut r).unwrap().is_none(), "cut-off payload");
        assert!(
            read_segment(&mut &data[whole..whole + 5])
                .unwrap()
                .is_none()
        );
        assert!(read_segment(&mut &b"XX0000000000000"[..]).is_err());
    }

    #[test]
    fn rle_decodes_every_run_form() {
        // Row 0: literal 5, 3 x colour 0 (short), 70 x colour 0 (long).
        // Row 1: 4 x colour 7 (short), 300 x colour 9 (long), literal 2.
        let data = [
            5, 0, 3, 0, 0x40, 70, 0, 0, //
            0, 0x84, 7, 0, 0xc1, 0x2c, 9, 2, 0, 0,
        ];
        let width = 310;
        let out = decode_rle(&data, width, 2);
        assert_eq!(out[0], 5);
        assert!(out[1..74].iter().all(|&c| c == 0));
        assert!(out[width..width + 4].iter().all(|&c| c == 7));
        assert!(out[width + 4..width + 304].iter().all(|&c| c == 9));
        assert_eq!(out[width + 304], 2);
        assert_eq!(out[width + 305], 0, "rest of the line stays transparent");
    }

    #[test]
    fn rle_survives_overlong_lines_and_truncation() {
        // A run longer than the line is clipped, not wrapped into the next row.
        let out = decode_rle(&[0, 0x8a, 3, 0, 0, 4], 4, 2);
        assert_eq!(out, vec![3, 3, 3, 3, 4, 0, 0, 0]);
        // Data ends mid-code: no panic, remaining pixels stay 0.
        assert_eq!(decode_rle(&[1, 0, 0xc1], 3, 2), vec![1, 0, 0, 0, 0, 0]);
        assert_eq!(decode_rle(&[], 2, 2), vec![0; 4]);
        // More rows than the object has: extra rows are ignored.
        assert_eq!(decode_rle(&[1, 0, 0, 2, 0, 0, 3, 0, 0], 1, 2), vec![1, 2]);
    }

    #[test]
    fn rle_round_trips_through_the_test_writer() {
        let width = 200;
        let indices: Vec<u8> = (0..width * 5)
            .map(|i| match (i / 7) % 4 {
                0 => 0,
                1 => 1,
                2 => ((i % 3) as u8) + 1,
                _ => 2,
            })
            .chain(std::iter::repeat_n(0u8, width))
            .chain(std::iter::repeat_n(6u8, width))
            .collect();
        let coded = rle(&indices, width);
        assert_eq!(decode_rle(&coded, width, 7), indices);
    }

    #[test]
    fn palette_converts_limited_range_ycbcr() {
        assert_eq!(
            ycbcr_to_rgba(235, 128, 128, 255, true),
            [255, 255, 255, 255]
        );
        assert_eq!(ycbcr_to_rgba(16, 128, 128, 200, true), [0, 0, 0, 200]);
        // Pure yellow in BT.709 limited range is Y=219, Cb=16, Cr=138.
        let y709 = ycbcr_to_rgba(219, 138, 16, 255, true);
        assert!(y709[0] > 250 && y709[1] > 250 && y709[2] < 6, "{y709:?}");
        // The same triple read as BT.601 is not yellow-pure: matrices differ.
        let y601 = ycbcr_to_rgba(210, 146, 16, 255, false);
        assert!(y601[0] > 250 && y601[1] > 250 && y601[2] < 6, "{y601:?}");
    }

    #[test]
    fn a_cue_runs_from_its_display_set_to_the_clearing_one() {
        let mut data = show(90_000, &[1, 2, 0, 1], 2, 100, 900);
        data.extend(clear(270_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 1);
        let c = &cues[0];
        assert_eq!((c.start_ms, c.end_ms, c.forced), (1000, 3000, false));
        assert_eq!(c.regions.len(), 1);
        let r = &c.regions[0];
        assert_eq!(
            (r.x, r.y, r.bitmap.width, r.bitmap.height),
            (100, 900, 2, 2)
        );
        assert_eq!(px(&r.bitmap, 0, 0), W);
        assert_eq!(px(&r.bitmap, 1, 0), K);
        assert_eq!(px(&r.bitmap, 0, 1), T);
        assert_eq!(px(&r.bitmap, 1, 1), W);
    }

    #[test]
    fn a_new_picture_ends_the_previous_cue_without_a_clear() {
        let mut data = show(90_000, &[1, 1], 2, 0, 0);
        data.extend(show(180_000, &[2, 2], 2, 0, 0));
        data.extend(clear(450_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 2000));
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (2000, 5000));
        assert_eq!(px(&cues[1].regions[0].bitmap, 0, 0), K);
    }

    #[test]
    fn a_stream_that_ends_mid_cue_closes_it_after_a_default_time() {
        let data = show(90_000, &[1], 1, 0, 0);
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].end_ms, 1000 + OPEN_CUE_MS);
    }

    #[test]
    fn two_objects_in_two_windows_come_back_top_to_bottom() {
        let pts = 900_000;
        // Listed bottom-first on purpose; object 1 is flagged forced.
        let mut data = pcs(
            pts,
            1080,
            0x80,
            false,
            &[(0, 50, 950, false, None), (1, 60, 40, true, None)],
        );
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 0, &[1, 1, 1], 3, 1));
        data.extend(ods(pts, 1, &[2, 2], 1, 1));
        data.extend(end(pts));
        data.extend(clear(pts + 90_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 1);
        let c = &cues[0];
        assert!(c.forced);
        assert_eq!(c.regions.len(), 2);
        assert_eq!((c.regions[0].x, c.regions[0].y), (60, 40));
        assert_eq!(
            (c.regions[0].bitmap.width, c.regions[0].bitmap.height),
            (1, 2)
        );
        assert_eq!(px(&c.regions[0].bitmap, 0, 1), K);
        assert_eq!((c.regions[1].x, c.regions[1].y), (50, 950));
        assert_eq!(px(&c.regions[1].bitmap, 2, 0), W);
    }

    #[test]
    fn a_fragmented_object_is_reassembled() {
        let width = 64u16;
        let indices: Vec<u8> = (0..64 * 16).map(|i| (i % 3) as u8).collect();
        let pts = 90_000;
        let mut data = pcs(pts, 1080, 0x80, false, &[(7, 0, 0, false, None)]);
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 7, &indices, width, 5));
        data.extend(end(pts));
        data.extend(clear(pts * 2));
        let cues = decode_all(&data[..]);
        let b = &cues[0].regions[0].bitmap;
        assert_eq!((b.width, b.height), (64, 16));
        for (i, &idx) in indices.iter().enumerate() {
            let want = [T, W, K][usize::from(idx)];
            assert_eq!(px(b, i % 64, i / 64), want, "pixel {i}");
        }
    }

    #[test]
    fn a_cropped_placement_shows_only_the_crop() {
        let pts = 90_000;
        // 4x2 object: row0 = 1 1 2 2, row1 = 2 2 1 1. Crop x=2,y=0,w=2,h=2.
        let mut data = pcs(
            pts,
            1080,
            0x80,
            false,
            &[(0, 10, 20, false, Some((2, 0, 2, 2)))],
        );
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 0, &[1, 1, 2, 2, 2, 2, 1, 1], 4, 1));
        data.extend(end(pts));
        data.extend(clear(pts * 2));
        let b = &decode_all(&data[..])[0].regions[0].bitmap;
        assert_eq!((b.width, b.height), (2, 2));
        assert_eq!(
            [px(b, 0, 0), px(b, 1, 0), px(b, 0, 1), px(b, 1, 1)],
            [K, K, W, W]
        );
    }

    #[test]
    fn objects_and_palettes_persist_within_an_epoch_but_not_across_one() {
        let mut data = show(90_000, &[1, 1], 2, 0, 0);
        data.extend(clear(180_000));
        // Normal-case set in the same epoch: reuses object 0 and palette 0
        // without resending either, at a new position.
        data.extend(pcs(
            270_000,
            1080,
            0x00,
            false,
            &[(0, 300, 400, false, None)],
        ));
        data.extend(end(270_000));
        data.extend(clear(360_000));
        // A new epoch that references object 0 but never defines it: the old
        // object must be gone, so nothing shows.
        data.extend(pcs(450_000, 1080, 0x80, false, &[(0, 0, 0, false, None)]));
        data.extend(pds(450_000, &WHITE_BLACK));
        data.extend(end(450_000));
        data.extend(clear(540_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 2, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 2000));
        assert_eq!((cues[1].start_ms, cues[1].end_ms), (3000, 4000));
        assert_eq!((cues[1].regions[0].x, cues[1].regions[0].y), (300, 400));
        assert_eq!(cues[1].regions[0].bitmap, cues[0].regions[0].bitmap);
    }

    #[test]
    fn an_acquisition_point_repeat_does_not_split_the_cue() {
        let mut data = show(90_000, &[1, 2], 2, 0, 0);
        // The same picture resent mid-cue so a player can join here.
        let pts = 135_000;
        data.extend(pcs(pts, 1080, 0x40, false, &[(0, 0, 0, false, None)]));
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 0, &[1, 2], 2, 1));
        data.extend(end(pts));
        data.extend(clear(270_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 3000));
    }

    #[test]
    fn a_palette_fade_is_one_cue_kept_at_its_most_opaque() {
        let place = [(0u16, 0u16, 0u16, false, None)];
        let faded = |a: u8| [(1u8, 235u8, 128u8, 128u8, a)];
        // Fade in: alpha 60 -> 255, then fade out to 0 (which ends the cue).
        let mut data = pcs(90_000, 1080, 0x80, false, &place);
        data.extend(pds(90_000, &faded(60)));
        data.extend(ods(90_000, 0, &[1, 1], 2, 1));
        data.extend(end(90_000));
        for (pts, a) in [(93_000, 255u8), (176_000, 90)] {
            data.extend(pcs(pts, 1080, 0x00, true, &place));
            data.extend(pds(pts, &faded(a)));
            data.extend(end(pts));
        }
        data.extend(pcs(180_000, 1080, 0x00, true, &place));
        data.extend(pds(180_000, &faded(0)));
        data.extend(end(180_000));
        data.extend(clear(190_000));
        let cues = decode_all(&data[..]);
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (1000, 2000));
        assert_eq!(px(&cues[0].regions[0].bitmap, 0, 0), W);
    }

    #[test]
    fn timestamps_keep_rising_across_the_32_bit_wrap() {
        let near = u32::MAX - 90_000; // one second before the wrap
        let mut data = show(near, &[1], 1, 0, 0);
        data.extend(clear(90_000)); // one second after it
        let cues = decode_all(&data[..]);
        let start = (u64::from(near) + 45) / 90;
        assert_eq!(cues[0].start_ms, start);
        assert!(
            (1999..=2001).contains(&(cues[0].end_ms - start)),
            "{:?}",
            cues[0]
        );
    }

    #[test]
    fn malformed_input_never_panics_and_never_invents_cues() {
        // Object with an absurd size is refused; the set shows nothing.
        let pts = 90_000;
        let mut data = pcs(pts, 1080, 0x80, false, &[(0, 0, 0, false, None)]);
        data.extend(pds(pts, &WHITE_BLACK));
        let mut ods_payload = vec![0, 0, 0, 0xc0, 0, 0, 10];
        ods_payload.extend_from_slice(&u16::MAX.to_be_bytes());
        ods_payload.extend_from_slice(&u16::MAX.to_be_bytes());
        ods_payload.extend_from_slice(&[1, 1, 1]);
        data.extend(seg(pts, SEG_ODS, &ods_payload));
        data.extend(end(pts));
        // Short PCS, short PDS, short ODS, END with nothing pending, unknown type.
        data.extend(seg(pts, SEG_PCS, &[0; 4]));
        data.extend(seg(pts, SEG_PDS, &[0]));
        data.extend(seg(pts, SEG_ODS, &[0, 0]));
        data.extend(end(pts));
        data.extend(seg(pts, 0x42, &[1, 2, 3]));
        // A continuation fragment for an object that was never started.
        data.extend(seg(pts, SEG_ODS, &[0, 9, 0, 0x40, 1, 2, 3]));
        assert!(decode_all(&data[..]).is_empty());
        // A crop rectangle outside the object clamps to nothing.
        let mut data = pcs(
            pts,
            1080,
            0x80,
            false,
            &[(0, 0, 0, false, Some((50, 50, 9, 9)))],
        );
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 0, &[1, 1], 2, 1));
        data.extend(end(pts));
        assert!(decode_all(&data[..]).is_empty());
        // Random bytes behind a valid header prefix.
        let junk: Vec<u8> = (0..4000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let mut data = Vec::new();
        for (i, chunk) in junk.chunks(37).enumerate() {
            let kind = [SEG_PCS, SEG_PDS, SEG_ODS, SEG_WDS, SEG_END][i % 5];
            data.extend(seg(i as u32 * 1000, kind, chunk));
        }
        let _ = decode_all(&data[..]);
    }

    #[test]
    fn one_large_object_placed_many_times_is_painted_within_the_budget() {
        let pts = 90_000;
        let places: Vec<Place> = (0..200).map(|_| (0, 0, 0, false, None)).collect();
        let mut data = pcs(pts, 1080, 0x80, false, &places);
        data.extend(pds(pts, &WHITE_BLACK));
        data.extend(ods(pts, 0, &vec![1u8; 1920 * 1080], 1920, 1));
        data.extend(end(pts));
        data.extend(pcs(pts * 2, 1080, 0, false, &[]));
        data.extend(end(pts * 2));
        let cues = decode_all(&data[..]);
        let painted: usize = cues
            .iter()
            .flat_map(|c| &c.regions)
            .map(|r| r.bitmap.width * r.bitmap.height)
            .sum();
        assert!(painted > 0 && painted <= MAX_RENDER_PIXELS, "{painted}");
    }
}
