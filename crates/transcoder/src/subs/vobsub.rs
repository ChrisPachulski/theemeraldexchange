//! DVD subtitles (`dvd_subtitle`, VOBSUB): Matroska blocks in, timed RGBA
//! pictures out. Pure: byte slices only.
//!
//! The extraction pass remuxes the one subtitle stream into a small Matroska
//! file (`-c copy`, so nothing is decoded and whatever block compression the
//! source used is undone by ffmpeg). That file is all this module reads:
//!
//! * the track's `CodecPrivate`, the text of a VobSub `.idx` header, for the
//!   frame size and the 16-colour palette;
//! * each block: its timestamp, its duration and one subpicture unit (SPU).
//!
//! An SPU is a 2-bit picture (background, pattern, two emphasis colours) in two
//! interlaced run-length fields, plus a control sequence that maps the four
//! codes to palette entries and alphas, places the picture, and may carry its
//! own start delay and stop time.

use super::pgs::{Bitmap, ImageCue, Region};

/// A cue whose end cannot be found anywhere is shown this long.
pub const OPEN_CUE_MS: u64 = 5_000;
const MAX_PIXELS: usize = 2048 * 1536;

/// One subtitle block from the remuxed Matroska file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block<'a> {
    pub time_ms: u64,
    pub duration_ms: Option<u64>,
    pub data: &'a [u8],
}

/// The parts of a single-track Matroska file this module needs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Mkv<'a> {
    /// `CodecPrivate` of the first track, lossily decoded.
    pub codec_private: String,
    pub blocks: Vec<Block<'a>>,
}

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMECODE_SCALE: u32 = 0x2A_D7B1;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CLUSTER_TIME: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;

/// EBML element id at `pos` (marker bits kept): `(id, bytes used)`.
fn ebml_id(d: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *d.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > d.len() {
        return None;
    }
    let id = d[pos..pos + len]
        .iter()
        .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
    Some((id, len))
}

/// EBML data size at `pos`: `(size, bytes used)`; `None` size means unknown.
fn ebml_size(d: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let first = *d.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > d.len() {
        return None;
    }
    let mut value = u64::from(first) & ((1u64 << (8 - len)) - 1);
    let mut all_ones = value == (1u64 << (8 - len)) - 1;
    for &b in &d[pos + 1..pos + len] {
        value = (value << 8) | u64::from(b);
        all_ones &= b == 0xff;
    }
    Some((if all_ones { None } else { Some(value) }, len))
}

fn uint(d: &[u8]) -> u64 {
    d.iter()
        .take(8)
        .fold(0u64, |acc, &b| (acc << 8) | u64::from(b))
}

/// Walk a Matroska file and collect the first track's `CodecPrivate` and every
/// block. Master elements are entered, everything else is skipped; a truncated
/// file yields what came before the cut.
pub fn parse_mkv(d: &[u8]) -> Mkv<'_> {
    let mut out = Mkv::default();
    let mut scale_ns: u64 = 1_000_000;
    let mut cluster_time: u64 = 0;
    let mut have_private = false;
    // Index of the block a following BlockDuration belongs to.
    let mut group_block: Option<usize> = None;
    let to_ms = |ticks: u64, scale: u64| ticks.saturating_mul(scale) / 1_000_000;
    let mut pos = 0;
    while let Some((id, id_len)) = ebml_id(d, pos) {
        let Some((size, size_len)) = ebml_size(d, pos + id_len) else {
            break;
        };
        let body = pos + id_len + size_len;
        let enter = matches!(
            id,
            ID_SEGMENT | ID_INFO | ID_TRACKS | ID_TRACK_ENTRY | ID_CLUSTER | ID_BLOCK_GROUP
        );
        if enter {
            if id == ID_BLOCK_GROUP {
                group_block = None;
            }
            pos = body;
            continue;
        }
        let Some(size) = size.and_then(|s| usize::try_from(s).ok()) else {
            break;
        };
        let Some(end) = body.checked_add(size).filter(|&e| e <= d.len()) else {
            break;
        };
        let data = &d[body..end];
        match id {
            ID_TIMECODE_SCALE => scale_ns = uint(data).max(1),
            ID_CODEC_PRIVATE if !have_private => {
                out.codec_private = String::from_utf8_lossy(data).into_owned();
                have_private = true;
            }
            ID_CLUSTER_TIME => cluster_time = uint(data),
            ID_SIMPLE_BLOCK | ID_BLOCK => {
                // Track number (a vint), 16-bit relative time, flags, payload.
                if let Some((_, track_len)) = ebml_size(data, 0)
                    && data.len() >= track_len + 3
                {
                    let rel = i16::from_be_bytes([data[track_len], data[track_len + 1]]);
                    let ticks = cluster_time.saturating_add_signed(i64::from(rel));
                    out.blocks.push(Block {
                        time_ms: to_ms(ticks, scale_ns),
                        duration_ms: None,
                        data: &data[track_len + 3..],
                    });
                    group_block = (id == ID_BLOCK).then_some(out.blocks.len() - 1);
                }
            }
            ID_BLOCK_DURATION => {
                if let Some(b) = group_block.and_then(|i| out.blocks.get_mut(i)) {
                    b.duration_ms = Some(to_ms(uint(data), scale_ns));
                }
            }
            _ => {}
        }
        pos = end;
    }
    out
}

/// Frame size and palette from a VobSub `.idx` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdxHeader {
    pub size: Option<(u32, u32)>,
    /// 16 RGB entries; `None` when the header has no usable `palette:` line.
    pub palette: Option<[[u8; 3]; 16]>,
}

pub fn parse_idx(text: &str) -> IdxHeader {
    let mut header = IdxHeader {
        size: None,
        palette: None,
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("size:") {
            if let Some((w, h)) = v.trim().split_once('x')
                && let (Ok(w), Ok(h)) = (w.trim().parse(), h.trim().parse())
            {
                header.size = Some((w, h));
            }
        } else if let Some(v) = line.strip_prefix("palette:") {
            let mut pal = [[0u8; 3]; 16];
            let mut n = 0;
            for (slot, item) in pal.iter_mut().zip(v.split(',')) {
                let Ok(rgb) = u32::from_str_radix(item.trim(), 16) else {
                    break;
                };
                *slot = [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8];
                n += 1;
            }
            if n == 16 {
                header.palette = Some(pal);
            }
        }
    }
    header
}

/// One decoded subpicture unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spu {
    pub x: u32,
    pub y: u32,
    pub bitmap: Bitmap,
    pub forced: bool,
    /// Delay from the block's timestamp to the picture appearing.
    pub start_delay_ms: u64,
    /// Delay from the block's timestamp to the stop command, when it has one.
    pub stop_delay_ms: Option<u64>,
}

struct Nibbles<'a> {
    data: &'a [u8],
    pos: usize, // in nibbles
}

impl Nibbles<'_> {
    fn next(&mut self) -> Option<u16> {
        let byte = *self.data.get(self.pos / 2)?;
        let n = if self.pos.is_multiple_of(2) {
            byte >> 4
        } else {
            byte & 0xf
        };
        self.pos += 1;
        Some(u16::from(n))
    }

    fn align(&mut self) {
        self.pos += self.pos % 2;
    }
}

/// Decode one field's rows (every other line, starting at `first_row`).
fn decode_field(data: &[u8], out: &mut [u8], width: usize, height: usize, first_row: usize) {
    let mut nib = Nibbles { data, pos: 0 };
    let mut y = first_row;
    while y < height {
        let mut x = 0;
        while x < width {
            // Codes are 1 to 4 nibbles; the two low bits are the colour.
            let Some(mut code) = nib.next() else { return };
            if code < 0x4 {
                let Some(n) = nib.next() else { return };
                code = (code << 4) | n;
                if code < 0x10 {
                    let Some(n) = nib.next() else { return };
                    code = (code << 4) | n;
                    if code < 0x40 {
                        let Some(n) = nib.next() else { return };
                        code = (code << 4) | n;
                    }
                }
            }
            let color = (code & 3) as u8;
            let mut run = usize::from(code >> 2);
            if run == 0 || run > width - x {
                run = width - x; // "to end of line", or an overlong run
            }
            out[y * width + x..y * width + x + run].fill(color);
            x += run;
        }
        nib.align();
        y += 2;
    }
}

/// Fallback when the stream carries no palette: white pattern, black outline.
const DEFAULT_PALETTE: [[u8; 3]; 4] = [[0, 0, 0], [255, 255, 255], [0, 0, 0], [128, 128, 128]];

/// Decode an SPU packet. `None` for packets that are malformed or show nothing.
pub fn decode_spu(d: &[u8], palette: Option<&[[u8; 3]; 16]>) -> Option<Spu> {
    let be16 = |i: usize| -> Option<usize> {
        Some(usize::from(u16::from_be_bytes([
            *d.get(i)?,
            *d.get(i + 1)?,
        ])))
    };
    let ctrl = be16(2)?;
    if ctrl < 4 || ctrl >= d.len() {
        return None;
    }
    let mut colors = [0u8, 1, 2, 3];
    let mut alphas: Option<[u8; 4]> = None;
    let mut have_colors = false;
    let mut rect: Option<(usize, usize, usize, usize)> = None;
    let mut offsets: Option<(usize, usize)> = None;
    let (mut start, mut stop, mut forced) = (None, None, false);
    let mut seq = ctrl;
    // Each control sequence: delay, offset of the next one, commands, 0xff.
    for _ in 0..64 {
        let date = be16(seq)? as u64;
        let next = be16(seq + 2)?;
        let delay_ms = date * 1024 / 90;
        let mut i = seq + 4;
        while let Some(&cmd) = d.get(i) {
            i += 1;
            match cmd {
                0x00 => {
                    forced = true;
                    start.get_or_insert(delay_ms);
                }
                0x01 => {
                    start.get_or_insert(delay_ms);
                }
                0x02 => {
                    stop.get_or_insert(delay_ms);
                }
                0x03 => {
                    // Palette indices for emphasis 2, emphasis 1, pattern, background.
                    let (a, b) = (*d.get(i)?, *d.get(i + 1)?);
                    if !have_colors {
                        colors = [b & 0xf, b >> 4, a & 0xf, a >> 4];
                        have_colors = true;
                    }
                    i += 2;
                }
                0x04 => {
                    let (a, b) = (*d.get(i)?, *d.get(i + 1)?);
                    // Fades change alpha in later sequences; keep the most
                    // opaque setting seen.
                    let cand = [b & 0xf, b >> 4, a & 0xf, a >> 4];
                    let sum = |v: &[u8; 4]| v.iter().map(|&x| u32::from(x)).sum::<u32>();
                    if alphas.is_none_or(|cur| sum(&cand) > sum(&cur)) {
                        alphas = Some(cand);
                    }
                    i += 2;
                }
                0x05 => {
                    let b: Vec<usize> = (0..6)
                        .map(|k| d.get(i + k).copied().map(usize::from))
                        .collect::<Option<_>>()?;
                    let x1 = (b[0] << 4) | (b[1] >> 4);
                    let x2 = ((b[1] & 0xf) << 8) | b[2];
                    let y1 = (b[3] << 4) | (b[4] >> 4);
                    let y2 = ((b[4] & 0xf) << 8) | b[5];
                    if rect.is_none() {
                        rect = Some((x1, y1, x2, y2));
                    }
                    i += 6;
                }
                0x06 => {
                    if offsets.is_none() {
                        offsets = Some((be16(i)?, be16(i + 2)?));
                    }
                    i += 4;
                }
                0x07 => {
                    // Colour/contrast change table: skip it by its own length.
                    let len = be16(i)?;
                    i += len.max(2);
                }
                _ => break, // 0xff, or something unknown: end of this sequence
            }
        }
        if next <= seq || next >= d.len() {
            break;
        }
        seq = next;
    }
    let (x1, y1, x2, y2) = rect?;
    let (top, bottom) = offsets?;
    if x2 < x1 || y2 < y1 || top >= ctrl || bottom >= ctrl {
        return None;
    }
    let (width, height) = (x2 - x1 + 1, y2 - y1 + 1);
    if width * height > MAX_PIXELS {
        return None;
    }
    let mut codes = vec![0u8; width * height];
    decode_field(&d[top..ctrl], &mut codes, width, height, 0);
    decode_field(&d[bottom..ctrl], &mut codes, width, height, 1);
    let alphas = alphas.unwrap_or([0, 15, 15, 15]);
    let mut lut = [[0u8; 4]; 4];
    for (k, entry) in lut.iter_mut().enumerate() {
        let rgb = match palette {
            Some(p) => p[usize::from(colors[k])],
            None => DEFAULT_PALETTE[k],
        };
        *entry = [rgb[0], rgb[1], rgb[2], alphas[k] * 17];
    }
    let mut bitmap = Bitmap::new(width, height);
    for (px, &c) in bitmap.rgba.chunks_exact_mut(4).zip(&codes) {
        px.copy_from_slice(&lut[usize::from(c)]);
    }
    if !bitmap.visible() {
        return None;
    }
    Some(Spu {
        x: x1 as u32,
        y: y1 as u32,
        bitmap,
        forced,
        start_delay_ms: start.unwrap_or(0),
        stop_delay_ms: stop.filter(|&s| s > start.unwrap_or(0)),
    })
}

/// When one block's picture shows, before its pixels are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Index into [`Mkv::blocks`].
    pub block: usize,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Work out every cue's times, ordered by start. The end of a cue is the
/// SPU's own stop time or the block duration (see below), else the next cue's
/// start, else [`OPEN_CUE_MS`]; it never runs past the next cue's start.
/// Pictures are decoded only to see that they show something, then dropped,
/// so a whole film's worth never sits in memory at once.
pub fn cue_times(mkv: &Mkv<'_>) -> Vec<Timing> {
    cue_times_with_open_end(mkv, true)
}

/// Timings established by the extracted prefix. A final open cue has no
/// known end until the demuxer reaches a later packet.
pub(super) fn prefix_cue_times(mkv: &Mkv<'_>) -> Vec<Timing> {
    cue_times_with_open_end(mkv, false)
}

fn cue_times_with_open_end(mkv: &Mkv<'_>, keep_open_end: bool) -> Vec<Timing> {
    let header = parse_idx(&mkv.codec_private);
    let mut cues: Vec<(Timing, bool)> = Vec::new();
    for (index, block) in mkv.blocks.iter().enumerate() {
        let Some(spu) = decode_spu(block.data, header.palette.as_ref()) else {
            continue;
        };
        let start_ms = block.time_ms + spu.start_delay_ms;
        // The container's duration is exact to the millisecond; the SPU's own
        // stop time is quantised to 1024/90000 s. When they agree, take the
        // container's; when they do not, the SPU knows best.
        let by_stop = spu.stop_delay_ms.map(|s| block.time_ms + s);
        let by_block = block.duration_ms.filter(|&d| d > 0).map(|d| start_ms + d);
        let end = match (by_stop, by_block) {
            (Some(s), Some(b)) if s.abs_diff(b) <= 40 => Some(b),
            (Some(s), _) => Some(s),
            (None, b) => b,
        };
        cues.push((
            Timing {
                block: index,
                start_ms,
                end_ms: end.unwrap_or(start_ms + OPEN_CUE_MS),
            },
            end.is_some(),
        ));
    }
    cues.sort_by_key(|(c, _)| c.start_ms);
    for i in 0..cues.len().saturating_sub(1) {
        let next_start = cues[i + 1].0.start_ms;
        let (cue, known) = &mut cues[i];
        let end = if *known {
            cue.end_ms.min(next_start)
        } else {
            next_start.min(cue.start_ms + 2 * OPEN_CUE_MS)
        };
        cue.end_ms = end.max(cue.start_ms);
    }
    if !keep_open_end && cues.last().is_some_and(|(_, known)| !known) {
        cues.pop();
    }
    cues.into_iter().map(|(c, _)| c).collect()
}

/// Decode the picture of one timed cue.
pub fn decode_cue(mkv: &Mkv<'_>, header: &IdxHeader, timing: &Timing) -> Option<ImageCue> {
    let spu = decode_spu(mkv.blocks.get(timing.block)?.data, header.palette.as_ref())?;
    Some(ImageCue {
        start_ms: timing.start_ms,
        end_ms: timing.end_ms,
        forced: spu.forced,
        regions: vec![Region {
            x: spu.x,
            y: spu.y,
            bitmap: spu.bitmap,
        }],
    })
}

/// Every cue with its picture, in start order. Convenient for small inputs;
/// a long track should walk [`cue_times`] and [`decode_cue`] one at a time.
pub fn decode_blocks(mkv: &Mkv<'_>) -> Vec<ImageCue> {
    let header = parse_idx(&mkv.codec_private);
    cue_times(mkv)
        .iter()
        .filter_map(|t| decode_cue(mkv, &header, t))
        .collect()
}

#[cfg(test)]
pub(crate) mod testkit {
    //! SPU and Matroska writers for hermetic tests.

    /// Encode rows of 2-bit codes as one field's RLE (lines byte-aligned).
    fn field(rows: &[&[u8]]) -> Vec<u8> {
        let mut nibbles: Vec<u8> = Vec::new();
        for row in rows {
            let mut x = 0;
            while x < row.len() {
                let c = row[x];
                let mut n = 1;
                while x + n < row.len() && row[x + n] == c {
                    n += 1;
                }
                let to_eol = x + n == row.len();
                let mut left = n;
                while left > 0 {
                    if to_eol && left >= 64 {
                        // 0 run = rest of line (14 zero bits + colour)
                        nibbles.extend_from_slice(&[0, 0, 0, c]);
                        left = 0;
                        continue;
                    }
                    let run = left.min(255);
                    let code = ((run as u16) << 2) | u16::from(c);
                    let digits = match run {
                        1..=3 => 1,
                        4..=15 => 2,
                        16..=63 => 3,
                        _ => 4,
                    };
                    for k in (0..digits).rev() {
                        nibbles.push(((code >> (4 * k)) & 0xf) as u8);
                    }
                    left -= run;
                }
                x += n;
            }
            if nibbles.len() % 2 == 1 {
                nibbles.push(0);
            }
        }
        nibbles.chunks(2).map(|p| (p[0] << 4) | p[1]).collect()
    }

    pub struct SpuSpec<'a> {
        pub x: usize,
        pub y: usize,
        pub width: usize,
        pub codes: &'a [u8],
        /// Palette index for background, pattern, emphasis 1, emphasis 2.
        pub colors: [u8; 4],
        pub alphas: [u8; 4],
        pub forced: bool,
        /// Stop command delay in SPU date units (1024/90000 s), if any.
        pub stop_date: Option<u16>,
    }

    pub fn spu(s: &SpuSpec<'_>) -> Vec<u8> {
        let rows: Vec<&[u8]> = s.codes.chunks(s.width).collect();
        let top: Vec<&[u8]> = rows.iter().copied().step_by(2).collect();
        let bottom: Vec<&[u8]> = rows.iter().copied().skip(1).step_by(2).collect();
        let (top, bottom) = (field(&top), field(&bottom));
        let mut d = vec![0u8; 4];
        let top_at = d.len();
        d.extend_from_slice(&top);
        let bottom_at = d.len();
        d.extend_from_slice(&bottom);
        let ctrl = d.len();
        d[2..4].copy_from_slice(&(ctrl as u16).to_be_bytes());
        let height = rows.len();
        let (x2, y2) = (s.x + s.width - 1, s.y + height - 1);
        let mut seq = vec![0u8, 0, 0, 0];
        seq.push(if s.forced { 0x00 } else { 0x01 });
        seq.extend_from_slice(&[
            0x03,
            (s.colors[3] << 4) | s.colors[2],
            (s.colors[1] << 4) | s.colors[0],
        ]);
        seq.extend_from_slice(&[
            0x04,
            (s.alphas[3] << 4) | s.alphas[2],
            (s.alphas[1] << 4) | s.alphas[0],
        ]);
        seq.extend_from_slice(&[
            0x05,
            (s.x >> 4) as u8,
            (((s.x & 0xf) << 4) | (x2 >> 8)) as u8,
            x2 as u8,
            (s.y >> 4) as u8,
            (((s.y & 0xf) << 4) | (y2 >> 8)) as u8,
            y2 as u8,
        ]);
        seq.push(0x06);
        seq.extend_from_slice(&(top_at as u16).to_be_bytes());
        seq.extend_from_slice(&(bottom_at as u16).to_be_bytes());
        seq.push(0xff);
        let second = ctrl + seq.len();
        match s.stop_date {
            Some(date) => {
                seq[2..4].copy_from_slice(&(second as u16).to_be_bytes());
                d.extend_from_slice(&seq);
                d.extend_from_slice(&date.to_be_bytes());
                d.extend_from_slice(&(second as u16).to_be_bytes());
                d.extend_from_slice(&[0x02, 0xff]);
            }
            None => {
                seq[2..4].copy_from_slice(&(ctrl as u16).to_be_bytes());
                d.extend_from_slice(&seq);
            }
        }
        let total = d.len() as u16;
        d[0..2].copy_from_slice(&total.to_be_bytes());
        d
    }

    fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        // Always an 8-byte size: simple and valid.
        v.push(0x01);
        v.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(body);
        v
    }

    /// blocks: (time ms, duration ms, payload); `simple` writes SimpleBlocks.
    pub fn mkv(private: &str, blocks: &[(u64, Option<u64>, Vec<u8>)], simple: bool) -> Vec<u8> {
        let header = el(&[0x1a, 0x45, 0xdf, 0xa3], &el(&[0x42, 0x82], b"matroska"));
        let info = el(
            &[0x15, 0x49, 0xa9, 0x66],
            &el(&[0x2a, 0xd7, 0xb1], &[0x0f, 0x42, 0x40]),
        );
        let mut entry = el(&[0xd7], &[1]);
        entry.extend(el(&[0x86], b"S_VOBSUB"));
        entry.extend(el(&[0x63, 0xa2], private.as_bytes()));
        let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &el(&[0xae], &entry));
        let mut body = info;
        body.extend(tracks);
        // One cluster per block keeps the 16-bit relative times trivially valid.
        for (time, duration, payload) in blocks {
            let mut cluster = el(&[0xe7], &time.to_be_bytes());
            let mut block = vec![0x81, 0, 0, 0];
            block.extend_from_slice(payload);
            if simple {
                cluster.extend(el(&[0xa3], &block));
            } else {
                let mut group = el(&[0xa1], &block);
                if let Some(d) = duration {
                    group.extend(el(&[0x9b], &d.to_be_bytes()));
                }
                cluster.extend(el(&[0xa0], &group));
            }
            body.extend(el(&[0x1f, 0x43, 0xb6, 0x75], &cluster));
        }
        let mut file = header;
        file.extend(el(&[0x18, 0x53, 0x80, 0x67], &body));
        file
    }

    pub const IDX: &str = "size: 720x480\npalette: 000000, ffffff, 101010, ffff00, \
        808080, 0000ff, 00ff00, ff0000, 111111, 222222, 333333, 444444, 555555, \
        666666, 777777, 888888\n";
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    fn px(b: &Bitmap, x: usize, y: usize) -> [u8; 4] {
        let i = (y * b.width + x) * 4;
        [b.rgba[i], b.rgba[i + 1], b.rgba[i + 2], b.rgba[i + 3]]
    }

    /// 6x4 picture: an outlined (2) patch of pattern (1) on background (0).
    const CODES: [u8; 24] = [
        0, 2, 2, 2, 2, 0, //
        2, 1, 1, 1, 2, 0, //
        2, 1, 3, 1, 2, 0, //
        0, 2, 2, 2, 2, 0,
    ];

    fn spec(stop_date: Option<u16>) -> SpuSpec<'static> {
        SpuSpec {
            x: 300,
            y: 400,
            width: 6,
            codes: &CODES,
            colors: [0, 3, 2, 4], // background, yellow pattern, dark outline, grey
            alphas: [0, 15, 15, 8],
            forced: false,
            stop_date,
        }
    }

    #[test]
    fn a_prefix_drops_only_an_unclosed_final_picture() {
        let open = spu(&spec(None));
        let fixture = mkv(
            IDX,
            &[(1000, None, open.clone()), (3000, None, open.clone())],
            true,
        );
        let parsed = parse_mkv(&fixture);
        assert_eq!(cue_times(&parsed).len(), 2);
        let prefix = prefix_cue_times(&parsed);
        assert_eq!(prefix.len(), 1);
        assert_eq!((prefix[0].start_ms, prefix[0].end_ms), (1000, 3000));

        let fixture = mkv(IDX, &[(1000, None, spu(&spec(Some(100))))], true);
        assert_eq!(prefix_cue_times(&parse_mkv(&fixture)).len(), 1);
    }

    #[test]
    fn parses_the_idx_header() {
        let h = parse_idx(IDX);
        assert_eq!(h.size, Some((720, 480)));
        let p = h.palette.unwrap();
        assert_eq!(p[1], [255, 255, 255]);
        assert_eq!(p[3], [255, 255, 0]);
        assert_eq!(p[15], [0x88, 0x88, 0x88]);
        // Too few entries, or none: no palette rather than a wrong one.
        assert_eq!(parse_idx("palette: 000000, ffffff\n").palette, None);
        assert_eq!(parse_idx("").size, None);
    }

    #[test]
    fn decodes_an_spu_with_both_fields_palette_and_alpha() {
        let pal = parse_idx(IDX).palette.unwrap();
        let s = decode_spu(&spu(&spec(Some(264))), Some(&pal)).unwrap();
        assert_eq!(
            (s.x, s.y, s.bitmap.width, s.bitmap.height),
            (300, 400, 6, 4)
        );
        assert!(!s.forced);
        assert_eq!(s.start_delay_ms, 0);
        assert_eq!(s.stop_delay_ms, Some(264 * 1024 / 90));
        assert_eq!(
            px(&s.bitmap, 0, 0),
            [0, 0, 0, 0],
            "background is transparent"
        );
        assert_eq!(px(&s.bitmap, 1, 0), [0x10, 0x10, 0x10, 255], "outline");
        assert_eq!(
            px(&s.bitmap, 1, 1),
            [255, 255, 0, 255],
            "pattern, odd field"
        );
        assert_eq!(
            px(&s.bitmap, 2, 2),
            [0x80, 0x80, 0x80, 136],
            "half-alpha emphasis"
        );
        assert_eq!(px(&s.bitmap, 4, 3), [0x10, 0x10, 0x10, 255]);
        assert_eq!(px(&s.bitmap, 5, 3), [0, 0, 0, 0]);
    }

    #[test]
    fn long_runs_and_end_of_line_codes_decode() {
        // 300 wide: 70 background, 200 pattern, 30 outline to the line end.
        let mut row = vec![0u8; 70];
        row.extend(vec![1u8; 200]);
        row.extend(vec![2u8; 30]);
        let codes: Vec<u8> = [row.clone(), vec![0u8; 300], row.clone()].concat();
        let s = SpuSpec {
            x: 0,
            y: 0,
            width: 300,
            codes: &codes,
            ..spec(None)
        };
        let d = decode_spu(&spu(&s), None).unwrap();
        assert_eq!((d.bitmap.width, d.bitmap.height), (300, 3));
        assert_eq!(px(&d.bitmap, 69, 0)[3], 0);
        assert_eq!(
            px(&d.bitmap, 70, 0),
            [255, 255, 255, 255],
            "default palette pattern"
        );
        assert_eq!(px(&d.bitmap, 269, 2), [255, 255, 255, 255]);
        assert_eq!(px(&d.bitmap, 270, 2), [0, 0, 0, 255]);
        assert_eq!(px(&d.bitmap, 299, 2), [0, 0, 0, 255]);
        assert_eq!(px(&d.bitmap, 150, 1)[3], 0);
        assert_eq!(d.stop_delay_ms, None);
    }

    #[test]
    fn forced_and_invisible_and_broken_packets() {
        let forced = SpuSpec {
            forced: true,
            ..spec(None)
        };
        assert!(decode_spu(&spu(&forced), None).unwrap().forced);
        let invisible = SpuSpec {
            alphas: [0; 4],
            ..spec(None)
        };
        assert!(decode_spu(&spu(&invisible), None).is_none());
        let good = spu(&spec(Some(100)));
        for cut in 0..good.len() {
            let _ = decode_spu(&good[..cut], None); // must not panic
        }
        assert!(decode_spu(&[], None).is_none());
        assert!(decode_spu(&[0, 8, 0, 200, 1, 2, 3, 4], None).is_none());
    }

    #[test]
    fn reads_blocks_times_and_durations_from_matroska() {
        let a = spu(&spec(None));
        let file = mkv(
            IDX,
            &[(1500, Some(2000), a.clone()), (7000, None, a.clone())],
            false,
        );
        let m = parse_mkv(&file);
        assert!(m.codec_private.starts_with("size: 720x480"));
        assert_eq!(m.blocks.len(), 2);
        assert_eq!(
            (m.blocks[0].time_ms, m.blocks[0].duration_ms),
            (1500, Some(2000))
        );
        assert_eq!((m.blocks[1].time_ms, m.blocks[1].duration_ms), (7000, None));
        assert_eq!(m.blocks[0].data, &a[..]);
        // SimpleBlocks carry no duration.
        let m2_file = mkv(IDX, &[(42, Some(9), a.clone())], true);
        let m2 = parse_mkv(&m2_file);
        assert_eq!((m2.blocks[0].time_ms, m2.blocks[0].duration_ms), (42, None));
        // Truncation anywhere: no panic, a prefix of the blocks.
        for cut in (0..file.len()).step_by(7) {
            assert!(parse_mkv(&file[..cut]).blocks.len() <= 2);
        }
    }

    #[test]
    fn cue_ends_prefer_the_stop_command_then_the_duration_then_the_next_cue() {
        let stop_ms = 264 * 1024 / 90; // 3003
        let file = mkv(
            IDX,
            &[
                (1000, Some(9000), spu(&spec(Some(264)))), // stop command wins
                (5000, Some(3000), spu(&spec(Some(264)))), // agree: exact duration
                (10_000, Some(2500), spu(&spec(None))),    // block duration
                (20_000, None, spu(&spec(None))),          // next cue's start
                (23_000, Some(60_000), spu(&spec(None))),  // clipped by the next
                (30_000, None, spu(&spec(None))),          // nothing: default
            ],
            false,
        );
        let cues = decode_blocks(&parse_mkv(&file));
        let times: Vec<(u64, u64)> = cues.iter().map(|c| (c.start_ms, c.end_ms)).collect();
        assert_eq!(
            times,
            vec![
                (1000, 1000 + stop_ms),
                (5000, 8000),
                (10_000, 12_500),
                (20_000, 23_000),
                (23_000, 30_000),
                (30_000, 30_000 + OPEN_CUE_MS),
            ]
        );
        assert_eq!(cues[0].regions[0].bitmap.width, 6);
        assert_eq!((cues[0].regions[0].x, cues[0].regions[0].y), (300, 400));
    }
}
