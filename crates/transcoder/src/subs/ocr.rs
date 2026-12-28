//! Image subtitles (PGS, VOBSUB) read into text cues with Tesseract.
//!
//! Runs at preparation time only, never beside a live stream. One file costs:
//!
//! 1. One niced ffmpeg pass that stream-copies the single subtitle stream out
//!    of the container (`-map 0:<idx> -c copy`): PGS to a raw `.sup`, DVD
//!    subtitles to a one-track Matroska file. No video or audio is decoded;
//!    the cost is reading the file once.
//! 2. Decoding in-process ([`super::pgs`], [`super::vobsub`]) into pictures,
//!    each turned into a clean black-on-white greyscale page ([`prepare`]):
//!    the fill colour becomes ink, outline and shadow become paper, the page
//!    is scaled so capitals are about [`OcrOptions::cap_height`] pixels tall
//!    and padded. Pages are written straight to disk, so memory stays flat no
//!    matter how many cues the track has. Identical pictures share a page.
//! 3. [`OcrTools::threads`] niced `tesseract` processes, each single-threaded
//!    and each given a list file with its share of the pages, so a film's
//!    ~1,500 cues cost a handful of process starts, not 1,500. Output is TSV,
//!    which keeps pages apart and carries per-word confidence.
//!
//! Cue times are the stream's own presentation times as ffmpeg reports them
//! (the same timeline the text-subtitle extraction uses).

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use media_core::launch::{self, Tool};
use tokio::process::Command;

use super::Cue;
use super::background::Background;
use super::pgs::{self, Bitmap, ImageCue};
use super::vobsub;
use crate::keyframes::output_within;

/// Default Tesseract worker processes; the NAS has 6 threads and transcodes
/// come first.
pub const DEFAULT_THREADS: usize = 2;
/// Wall-clock cap for the extraction pass (it reads the whole source file).
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const LIST_LANGS_TIMEOUT: Duration = Duration::from_secs(30);
/// Recognition cap: a floor plus an allowance per page for a starved box.
const ENGINE_TIMEOUT_BASE: Duration = Duration::from_secs(300);
const ENGINE_TIMEOUT_PER_PAGE: Duration = Duration::from_secs(4);
/// Same text again within this gap continues the previous cue.
const MERGE_GAP_MS: u64 = 120;

/// The external programs OCR needs.
#[derive(Debug, Clone)]
pub struct OcrTools {
    pub ffmpeg_bin: String,
    /// `None` leaves OCR unavailable ([`OcrError::Unavailable`]).
    pub tesseract_bin: Option<String>,
    /// Parallel single-threaded Tesseract processes.
    pub threads: usize,
    /// Restraint on the children while somebody is watching; `None` for a
    /// preparation in its own hours.
    pub background: Option<std::sync::Arc<Background>>,
}

impl OcrTools {
    /// `TRANSCODER_TESSERACT_BIN` and `TRANSCODER_OCR_THREADS` (default
    /// [`DEFAULT_THREADS`]); an unset or empty bin leaves OCR unavailable.
    pub fn from_env(ffmpeg_bin: &str) -> Self {
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        OcrTools {
            ffmpeg_bin: ffmpeg_bin.to_string(),
            tesseract_bin: set("TRANSCODER_TESSERACT_BIN"),
            threads: set("TRANSCODER_OCR_THREADS")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(DEFAULT_THREADS)
                .max(1),
            background: None,
        }
    }

    pub fn available(&self) -> bool {
        self.tesseract_bin.is_some()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    /// No Tesseract binary is configured (or it cannot be started).
    #[error("ocr_unavailable: {0}")]
    Unavailable(String),
    /// Not an image subtitle codec this module reads.
    #[error("ocr_unsupported_codec: {0}")]
    UnsupportedCodec(String),
    /// The track's script needs a language pack that is not installed, and no
    /// installed pack can stand in for it.
    #[error("ocr_language_unavailable: {language} needs tesseract pack {pack}")]
    LanguageUnavailable { language: String, pack: String },
    /// The ffmpeg extraction pass failed or timed out.
    #[error("ocr_extract_failed: {0}")]
    Extract(String),
    /// Tesseract failed or timed out.
    #[error("ocr_engine_failed: {0}")]
    Engine(String),
    #[error("ocr_io: {0}")]
    Io(#[from] std::io::Error),
}

/// Knobs of the picture clean-up and the engine call. The defaults are the
/// values tuned on the development fixtures; change them only to experiment.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrOptions {
    /// Capital-letter height, in pixels, pages are scaled to.
    pub cap_height: f32,
    /// White border around the text, in pixels after scaling.
    pub padding: usize,
    /// Tesseract page segmentation mode (6 = one uniform block of text).
    pub psm: u8,
    /// Resolution reported to Tesseract.
    pub dpi: u32,
    /// Words below this confidence (0-100) are dropped; 0 keeps everything.
    pub min_confidence: f32,
    /// Straighten slanted (italic) lettering before recognition.
    pub deslant: bool,
    /// Wrap cues whose lettering was slanted in `<i>…</i>`.
    pub mark_italics: bool,
}

impl Default for OcrOptions {
    fn default() -> Self {
        OcrOptions {
            cap_height: 32.0,
            padding: 16,
            psm: 6,
            dpi: 150,
            min_confidence: 0.0,
            deslant: true,
            mark_italics: true,
        }
    }
}

/// What a track read produced, beyond the cues.
#[derive(Debug, Clone, PartialEq)]
pub struct OcrReport {
    pub cues: Vec<Cue>,
    /// Tesseract language pack used (`eng`, `spa`, …).
    pub pack: String,
    /// True when the track's own pack was missing and another stood in.
    pub fallback: bool,
    /// Subtitle pictures decoded from the stream (before empties and
    /// duplicates were dropped).
    pub pictures: usize,
    /// Distinct pages sent to the engine.
    pub pages: usize,
    /// Mean per-word confidence, 0-100; a track far below ~80 is suspect.
    pub mean_confidence: f32,
    /// Cues the stream marks as forced.
    pub forced: usize,
}

/// Which route reads a codec, by ffprobe's codec name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCodec {
    /// Blu-ray PGS: stream-copied to `.sup`, decoded by [`super::pgs`].
    Pgs,
    /// DVD subtitles: stream-copied to Matroska, decoded by [`super::vobsub`].
    VobSub,
    /// DVB subtitles: ffmpeg converts them to DVD subtitles in the same pass
    /// (subtitle bitmaps only, still no video decode), then as [`Self::VobSub`].
    /// The conversion keeps at most four colours, which is enough for text.
    Dvb,
}

impl ImageCodec {
    pub fn from_name(codec: &str) -> Option<Self> {
        match codec.trim().to_ascii_lowercase().as_str() {
            "hdmv_pgs_subtitle" | "pgssub" | "pgs" => Some(Self::Pgs),
            "dvd_subtitle" | "dvdsub" | "vobsub" => Some(Self::VobSub),
            "dvb_subtitle" | "dvbsub" => Some(Self::Dvb),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ languages

/// Script family of a language, for choosing a stand-in pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Script {
    Latin,
    Other,
}

/// ISO 639-2 (B and T forms) and 639-1 tags to Tesseract pack names, in
/// preference order. The first installed one is used.
const PACKS: &[(&[&str], &[&str], Script)] = &[
    (&["eng", "en"], &["eng"], Script::Latin),
    (&["spa", "es"], &["spa"], Script::Latin),
    (&["fre", "fra", "fr"], &["fra"], Script::Latin),
    (&["ger", "deu", "de"], &["deu"], Script::Latin),
    (&["ita", "it"], &["ita"], Script::Latin),
    (&["por", "pt"], &["por"], Script::Latin),
    (&["dut", "nld", "nl"], &["nld"], Script::Latin),
    (&["swe", "sv"], &["swe"], Script::Latin),
    (&["nor", "nob", "nno", "no", "nb"], &["nor"], Script::Latin),
    (&["dan", "da"], &["dan"], Script::Latin),
    (&["fin", "fi"], &["fin"], Script::Latin),
    (&["pol", "pl"], &["pol"], Script::Latin),
    (&["cze", "ces", "cs"], &["ces"], Script::Latin),
    (&["slo", "slk", "sk"], &["slk"], Script::Latin),
    (&["hun", "hu"], &["hun"], Script::Latin),
    (&["rum", "ron", "ro"], &["ron"], Script::Latin),
    (&["tur", "tr"], &["tur"], Script::Latin),
    (&["hrv", "hr"], &["hrv"], Script::Latin),
    (&["slv", "sl"], &["slv"], Script::Latin),
    (&["cat", "ca"], &["cat"], Script::Latin),
    (&["ice", "isl", "is"], &["isl"], Script::Latin),
    (&["est", "et"], &["est"], Script::Latin),
    (&["lav", "lv"], &["lav"], Script::Latin),
    (&["lit", "lt"], &["lit"], Script::Latin),
    (&["ind", "id"], &["ind"], Script::Latin),
    (&["may", "msa", "ms"], &["msa"], Script::Latin),
    (&["vie", "vi"], &["vie"], Script::Latin),
    (&["lat", "la"], &["lat"], Script::Latin),
    (&["jpn", "ja"], &["jpn"], Script::Other),
    (
        &["chi", "zho", "zh", "cmn"],
        &["chi_sim", "chi_tra"],
        Script::Other,
    ),
    (&["yue"], &["chi_tra", "chi_sim"], Script::Other),
    (&["kor", "ko"], &["kor"], Script::Other),
    (&["rus", "ru"], &["rus"], Script::Other),
    (&["ukr", "uk"], &["ukr"], Script::Other),
    (&["bul", "bg"], &["bul"], Script::Other),
    (&["srp", "sr"], &["srp", "srp_latn"], Script::Other),
    (&["gre", "ell", "el"], &["ell"], Script::Other),
    (&["ara", "ar"], &["ara"], Script::Other),
    (&["per", "fas", "fa"], &["fas"], Script::Other),
    (&["heb", "he", "iw"], &["heb"], Script::Other),
    (&["hin", "hi"], &["hin"], Script::Other),
    (&["tha", "th"], &["tha"], Script::Other),
];

/// The Tesseract packs for a language tag, best first, and its script family.
/// `None` for tags the table does not know (`und`, `mul`, `zxx`, typos).
pub fn tesseract_packs(tag: &str) -> Option<(&'static [&'static str], Script)> {
    let tag = tag.trim().to_ascii_lowercase();
    PACKS
        .iter()
        .find(|(tags, _, _)| tags.contains(&tag.as_str()))
        .map(|(_, packs, script)| (*packs, *script))
}

/// The pack a read will use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackChoice {
    pub pack: String,
    /// The language's own pack was not installed; this one stands in.
    pub fallback: bool,
}

/// Pick a pack from those installed.
///
/// * The language's own pack when installed.
/// * A Latin-script language without its pack falls back to `eng` (letters
///   read correctly; accented ones may lose their accents), else to any
///   installed Latin-script pack.
/// * An unknown or missing tag is read as `eng` when installed.
/// * A non-Latin language without its pack is an error: reading Cyrillic or
///   kanji with a Latin model only produces garbage.
pub fn choose_pack(language: Option<&str>, installed: &[String]) -> Result<PackChoice, OcrError> {
    let has = |p: &str| installed.iter().any(|i| i == p);
    let known = language.and_then(tesseract_packs);
    if let Some((packs, _)) = known
        && let Some(p) = packs.iter().find(|p| has(p))
    {
        return Ok(PackChoice {
            pack: (*p).to_string(),
            fallback: false,
        });
    }
    let missing = |pack: &str| OcrError::LanguageUnavailable {
        language: language.unwrap_or("und").to_string(),
        pack: pack.to_string(),
    };
    if let Some((packs, Script::Other)) = known {
        return Err(missing(packs[0]));
    }
    let stand_in = if has("eng") {
        Some("eng".to_string())
    } else {
        installed
            .iter()
            .find(|i| {
                PACKS
                    .iter()
                    .any(|(_, packs, s)| *s == Script::Latin && packs.contains(&i.as_str()))
            })
            .cloned()
    };
    match stand_in {
        Some(pack) => Ok(PackChoice {
            pack,
            // An untagged track read as English is the plan, not a fallback.
            fallback: known.is_some(),
        }),
        None => Err(missing(known.map_or("eng", |(p, _)| p[0]))),
    }
}

/// Pack names from `tesseract --list-langs` output (the header line, script
/// packs and `osd` are not languages).
pub fn parse_list_langs(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && *l != "osd"
                && *l != "equ"
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .map(str::to_string)
        .collect()
}

// --------------------------------------------------------------- page clean-up

/// An 8-bit greyscale page, 0 = ink, 255 = paper.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Gray {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Gray {
    /// Binary PGM (`P5`), which Tesseract's image reader takes directly.
    pub fn to_pgm(&self) -> Vec<u8> {
        let mut out = format!("P5\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.extend_from_slice(&self.data);
        out
    }
}

const OPAQUE: u8 = 128;
const CLEAR: u8 = 64;

fn luma(p: &[u8]) -> u8 {
    ((2126 * u32::from(p[0]) + 7152 * u32::from(p[1]) + 722 * u32::from(p[2])) / 10_000) as u8
}

/// Per-pixel ink (0-255) for a subtitle picture: how much each pixel belongs
/// to the letter fill, as opposed to its outline, shadow or the background.
///
/// Opaque pixels are split by brightness into two classes (Otsu). When they
/// separate clearly, the class that borders transparency is the outline and
/// the other is the fill; in-between shades (anti-aliasing) get partial ink.
/// A picture with a single colour is all fill and ink follows alpha.
pub fn ink_map(b: &Bitmap) -> Vec<u8> {
    let (w, h) = (b.width, b.height);
    let px = |x: usize, y: usize| &b.rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
    let mut hist = [0u64; 256];
    let mut total = 0u64;
    for p in b.rgba.chunks_exact(4) {
        if p[3] >= OPAQUE {
            hist[usize::from(luma(p))] += 1;
            total += 1;
        }
    }
    if total == 0 {
        return b.rgba.chunks_exact(4).map(|p| p[3]).collect();
    }
    // Otsu's threshold over the opaque pixels' brightness.
    let sum_all: f64 = hist
        .iter()
        .enumerate()
        .map(|(i, &n)| i as f64 * n as f64)
        .sum();
    let (mut best_t, mut best_var) = (0usize, -1.0f64);
    let (mut n_lo, mut sum_lo) = (0f64, 0f64);
    for (t, &n) in hist.iter().enumerate().take(255) {
        n_lo += n as f64;
        sum_lo += t as f64 * n as f64;
        let n_hi = total as f64 - n_lo;
        if n_lo == 0.0 || n_hi == 0.0 {
            continue;
        }
        let d = sum_lo / n_lo - (sum_all - sum_lo) / n_hi;
        let var = n_lo * n_hi * d * d;
        if var > best_var {
            best_var = var;
            best_t = t;
        }
    }
    let (mut cnt, mut sum) = ([0f64; 2], [0f64; 2]);
    for (i, &n) in hist.iter().enumerate() {
        let k = usize::from(i > best_t);
        cnt[k] += n as f64;
        sum[k] += i as f64 * n as f64;
    }
    let two = cnt[0] >= 0.03 * total as f64
        && cnt[1] >= 0.03 * total as f64
        && sum[1] / cnt[1] - sum[0] / cnt[0] >= 48.0;
    if !two {
        return b.rgba.chunks_exact(4).map(|p| p[3]).collect();
    }
    let mean = [sum[0] / cnt[0], sum[1] / cnt[1]];
    // Share of each class sitting on the picture's transparent edge.
    let mut edge = [0f64; 2];
    for y in 0..h {
        for x in 0..w {
            let p = px(x, y);
            if p[3] < OPAQUE {
                continue;
            }
            let open = x == 0
                || y == 0
                || x + 1 == w
                || y + 1 == h
                || px(x - 1, y)[3] < CLEAR
                || px(x + 1, y)[3] < CLEAR
                || px(x, y - 1)[3] < CLEAR
                || px(x, y + 1)[3] < CLEAR;
            if open {
                edge[usize::from(usize::from(luma(p)) > best_t)] += 1.0;
            }
        }
    }
    let ratio = [edge[0] / cnt[0], edge[1] / cnt[1]];
    // Light letters with a dark outline are the rule; flip only when the dark
    // class is clearly the enclosed one.
    let fill = if ratio[0] < 0.25 * ratio[1] { 0 } else { 1 };
    let (m_fill, m_out) = (mean[fill], mean[1 - fill]);
    b.rgba
        .chunks_exact(4)
        .map(|p| {
            let wgt = ((f64::from(luma(p)) - m_out) / (m_fill - m_out)).clamp(0.0, 1.0);
            (f64::from(p[3]) * wgt).round() as u8
        })
        .collect()
}

/// Typical capital-letter height of the ink, from connected components: the
/// 75th percentile height of the components that are not specks (dots,
/// accents, commas). Independent of how many lines there are.
fn letter_height(ink: &[u8], w: usize, h: usize) -> usize {
    let mut seen = vec![false; w * h];
    let mut heights = Vec::new();
    let mut stack = Vec::new();
    for start in 0..w * h {
        if seen[start] || ink[start] < 128 {
            continue;
        }
        seen[start] = true;
        stack.push(start);
        let (mut top, mut bottom) = (start / w, start / w);
        while let Some(i) = stack.pop() {
            let (x, y) = (i % w, i / w);
            top = top.min(y);
            bottom = bottom.max(y);
            let mut visit = |j: usize| {
                if !seen[j] && ink[j] >= 128 {
                    seen[j] = true;
                    stack.push(j);
                }
            };
            if x > 0 {
                visit(i - 1);
            }
            if x + 1 < w {
                visit(i + 1);
            }
            if y > 0 {
                visit(i - w);
            }
            if y + 1 < h {
                visit(i + w);
            }
        }
        heights.push(bottom - top + 1);
    }
    let tallest = heights.iter().copied().max().unwrap_or(0);
    let mut letters: Vec<usize> = heights.into_iter().filter(|&v| v * 3 >= tallest).collect();
    letters.sort_unstable();
    letters
        .get(letters.len() * 3 / 4)
        .or(letters.last())
        .copied()
        .unwrap_or(0)
}

/// Resample an ink map: bilinear when enlarging, box-averaged when shrinking.
fn resample(src: &[u8], w: usize, h: usize, nw: usize, nh: usize) -> Vec<u8> {
    let mut out = vec![0u8; nw * nh];
    let (sx, sy) = (w as f32 / nw as f32, h as f32 / nh as f32);
    if nw >= w {
        for y in 0..nh {
            let fy = ((y as f32 + 0.5) * sy - 0.5).clamp(0.0, (h - 1) as f32);
            let (y0, ty) = (fy as usize, fy.fract());
            let y1 = (y0 + 1).min(h - 1);
            for x in 0..nw {
                let fx = ((x as f32 + 0.5) * sx - 0.5).clamp(0.0, (w - 1) as f32);
                let (x0, tx) = (fx as usize, fx.fract());
                let x1 = (x0 + 1).min(w - 1);
                let at = |xx: usize, yy: usize| f32::from(src[yy * w + xx]);
                let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
                let bot = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
                out[y * nw + x] = (top * (1.0 - ty) + bot * ty).round() as u8;
            }
        }
    } else {
        for y in 0..nh {
            let y0 = (y as f32 * sy) as usize;
            let y1 = ((((y + 1) as f32) * sy).ceil() as usize).clamp(y0 + 1, h);
            for x in 0..nw {
                let x0 = (x as f32 * sx) as usize;
                let x1 = ((((x + 1) as f32) * sx).ceil() as usize).clamp(x0 + 1, w);
                let mut acc = 0u32;
                for yy in y0..y1 {
                    for xx in x0..x1 {
                        acc += u32::from(src[yy * w + xx]);
                    }
                }
                out[y * nw + x] = (acc / ((y1 - y0) * (x1 - x0)) as u32) as u8;
            }
        }
    }
    out
}

/// Turn one subtitle picture into a page for the engine: fill as black ink on
/// white, cropped to the text, scaled so capitals are `cap_height` tall, with
/// a white border. `None` when the picture holds no ink at all.
pub fn prepare(bitmap: &Bitmap, opts: &OcrOptions) -> Option<Page> {
    let (w, h) = (bitmap.width, bitmap.height);
    if w == 0 || h == 0 {
        return None;
    }
    let ink = ink_map(bitmap);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if ink[y * w + x] >= 96 {
                x0 = x0.min(x);
                x1 = x1.max(x);
                y0 = y0.min(y);
                y1 = y1.max(y);
            }
        }
    }
    if x1 < x0 || y1 < y0 {
        return None;
    }
    // Keep a pixel of context so anti-aliased edges survive the crop.
    let (x0, y0) = (x0.saturating_sub(1), y0.saturating_sub(1));
    let (x1, y1) = ((x1 + 1).min(w - 1), (y1 + 1).min(h - 1));
    let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
    let mut crop = Vec::with_capacity(cw * ch);
    for y in y0..=y1 {
        crop.extend_from_slice(&ink[y * w + x0..y * w + x1 + 1]);
    }
    let letter = letter_height(&crop, cw, ch).max(1);
    let mut scale = (opts.cap_height / letter as f32).clamp(0.25, 4.0);
    if (0.87..=1.15).contains(&scale) {
        scale = 1.0;
    }
    // Never let one page grow absurdly wide or tall.
    scale = scale.min(6000.0 / cw as f32).min(3000.0 / ch as f32);
    let (nw, nh) = (
        ((cw as f32 * scale).round() as usize).max(1),
        ((ch as f32 * scale).round() as usize).max(1),
    );
    let scaled = if (nw, nh) == (cw, ch) {
        crop
    } else {
        resample(&crop, cw, ch, nw, nh)
    };
    // Italics read better upright: undo the slant when there is one.
    let (slant, gain) = if opts.deslant {
        slant_of(&scaled, nw, nh)
    } else {
        (0.0, 1.0)
    };
    let (scaled, nw) = if slant > 0.0 {
        shear(&scaled, nw, nh, slant)
    } else {
        (scaled, nw)
    };
    let pad = opts.padding;
    let (pw, ph) = (nw + 2 * pad, nh + 2 * pad);
    let mut data = vec![255u8; pw * ph];
    for y in 0..nh {
        let row = &mut data[(y + pad) * pw + pad..(y + pad) * pw + pad + nw];
        for (d, &s) in row.iter_mut().zip(&scaled[y * nw..(y + 1) * nw]) {
            *d = 255 - s;
        }
    }
    Some(Page {
        gray: Gray {
            width: pw,
            height: ph,
            data,
        },
        italic: slant >= ITALIC_SLANT || (slant >= 0.1 && gain >= ITALIC_GAIN),
    })
}

/// A page ready for the engine, and whether its lettering was slanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub gray: Gray,
    pub italic: bool,
}

/// Slants (horizontal shift per row, i.e. tan of the angle) tried by
/// [`slant_of`]; italic and oblique faces lean 0.15-0.3.
const SLANTS: [f32; 9] = [0.0, 0.05, 0.1, 0.15, 0.2, 0.25, 0.3, 0.35, 0.4];
/// From this slant up the lettering counts as italic.
const ITALIC_SLANT: f32 = 0.15;
/// A slighter slant still counts when the stems sharpen this much.
const ITALIC_GAIN: f64 = 1.12;

/// How sharply the ink piles into columns once row `y` is shifted right by
/// `slant * y` (which stands right-leaning strokes upright): the sum of the
/// squared column sums. Stems that end up vertical fill few columns deeply, so
/// the score peaks at the lettering's true slant.
fn stem_score(ink: &[u8], w: usize, h: usize, slant: f32) -> f64 {
    let extra = (slant * h as f32).ceil() as usize + 1;
    let mut cols = vec![0u32; w + extra];
    for y in 0..h {
        let shift = (slant * y as f32).round() as usize;
        for (x, &v) in ink[y * w..(y + 1) * w].iter().enumerate() {
            cols[x + shift] += u32::from(v);
        }
    }
    cols.iter().map(|&c| f64::from(c) * f64::from(c)).sum()
}

/// Estimated slant of the lettering (0 for upright text) and how much
/// sharper the stems are at that slant than upright.
fn slant_of(ink: &[u8], w: usize, h: usize) -> (f32, f64) {
    let upright = stem_score(ink, w, h, 0.0);
    let (mut best, mut best_score) = (0.0f32, upright);
    for &s in &SLANTS[1..] {
        let score = stem_score(ink, w, h, s);
        if score > best_score {
            best = s;
            best_score = score;
        }
    }
    // A slant has to beat upright clearly, or upright faces would wobble.
    let gain = best_score / upright.max(1.0);
    if gain > SLANT_MARGIN {
        (best, gain)
    } else {
        (0.0, 1.0)
    }
}

const SLANT_MARGIN: f64 = 1.04;

/// Undo a slant: shift row `y` right by `slant * y` with linear blending.
/// Returns the new ink and its width.
fn shear(ink: &[u8], w: usize, h: usize, slant: f32) -> (Vec<u8>, usize) {
    let extra = (slant * h as f32).ceil() as usize + 1;
    let nw = w + extra;
    let mut out = vec![0u8; nw * h];
    for y in 0..h {
        let shift = slant * y as f32;
        let (whole, frac) = (shift as usize, shift.fract());
        let row = &ink[y * w..(y + 1) * w];
        for (x, &v) in row.iter().enumerate() {
            let v = f32::from(v);
            let i = y * nw + x + whole;
            out[i] = (f32::from(out[i]) + v * (1.0 - frac)).min(255.0) as u8;
            out[i + 1] = (f32::from(out[i + 1]) + v * frac).min(255.0) as u8;
        }
    }
    (out, nw)
}

// ------------------------------------------------------------------ engine I/O

/// One recognised page: its lines and the confidence of its words.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PageText {
    pub lines: Vec<String>,
    pub confidence_sum: f32,
    pub words: usize,
}

/// Parse Tesseract TSV output into per-page text, indexed by page number
/// (1-based in the file, 0-based in the result). `pages` is how many pages the
/// run was given, so pages with no words still get an entry.
pub fn parse_tsv(tsv: &str, pages: usize, min_confidence: f32) -> Vec<PageText> {
    let mut out = vec![PageText::default(); pages];
    // (page, block, paragraph, line) of the line being built.
    let mut current: Option<(usize, u32, u32, u32)> = None;
    for row in tsv.lines() {
        let cols: Vec<&str> = row.splitn(12, '\t').collect();
        if cols.len() < 12 || cols[0] != "5" {
            continue;
        }
        let num = |i: usize| cols[i].trim().parse::<u32>().ok();
        let (Some(page), Some(block), Some(par), Some(line)) = (num(1), num(2), num(3), num(4))
        else {
            continue;
        };
        let page = page as usize;
        if page == 0 || page > pages {
            continue;
        }
        let word = cols[11].trim();
        let conf: f32 = cols[10].trim().parse().unwrap_or(-1.0);
        if word.is_empty() || conf < min_confidence {
            continue;
        }
        let entry = &mut out[page - 1];
        let key = (page, block, par, line);
        if current != Some(key) {
            entry.lines.push(String::new());
            current = Some(key);
        }
        let Some(text) = entry.lines.last_mut() else {
            continue;
        };
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);
        entry.confidence_sum += conf.max(0.0);
        entry.words += 1;
    }
    out
}

// ------------------------------------------------------------------- text tidy

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}' | '\u{ff00}'..='\u{ffef}')
}

/// Tidy one recognised line. `pack` is the Tesseract pack that read it.
fn clean_line(line: &str, pack: &str) -> String {
    let mut s: String = line
        .chars()
        .map(|c| match c {
            '|' => 'I',
            '\u{2018}' | '\u{2019}' | '\u{201b}' | '`' | '\u{00b4}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' => '"',
            '\u{2014}' | '\u{2013}' | '\u{2012}' | '\u{2212}' => '-',
            '\u{266b}' | '\u{266c}' | '\u{266a}' | '\u{2669}' => '\u{266a}',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    for (from, to) in [
        ("\u{fb03}", "ffi"),
        ("\u{fb04}", "ffl"),
        ("\u{fb01}", "fi"),
        ("\u{fb02}", "fl"),
        ("\u{fb00}", "ff"),
        ("''", "\""),
    ] {
        if s.contains(from) {
            s = s.replace(from, to);
        }
    }
    let mut words: Vec<String> = s.split_whitespace().map(str::to_string).collect();
    let cjk = matches!(pack, "jpn" | "chi_sim" | "chi_tra" | "kor");
    if pack == "eng" {
        for w in &mut words {
            *w = fix_english_word(w);
        }
    }
    let joined = words.join(" ");
    if !cjk {
        return joined;
    }
    // CJK text has no word spaces; the engine inserts them between glyphs.
    let chars: Vec<char> = joined.chars().collect();
    let mut out = String::with_capacity(joined.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == ' '
            && i > 0
            && i + 1 < chars.len()
            && (is_cjk(chars[i - 1]) || is_cjk(chars[i + 1]))
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// English-only repairs for the capital-I / lower-case-L confusion, limited to
/// forms that are never right as read: a lone `l`, and `l` before an
/// apostrophe contraction (`l'm`, `l'll`, `l've`, `l'd`), plus `lt`/`lf`/`ln`
/// /`ls` as whole words (`It`, `If`, `In`, `Is`).
fn fix_english_word(word: &str) -> String {
    let start = word
        .find(|c: char| c.is_alphanumeric())
        .unwrap_or(word.len());
    let end = word
        .rfind(|c: char| c.is_alphanumeric())
        .map_or(start, |i| {
            i + word[i..].chars().next().map_or(1, char::len_utf8)
        });
    let (lead, core, tail) = (&word[..start], &word[start..end], &word[end..]);
    let fixed = match core {
        "l" => "I".to_string(),
        "lt" | "lf" | "ln" | "ls" => format!("I{}", &core[1..]),
        "l'm" | "l'll" | "l've" | "l'd" | "lt's" => format!("I{}", &core[1..]),
        _ => return word.to_string(),
    };
    format!("{lead}{fixed}{tail}")
}

/// Escape the three characters WebVTT cue text cannot carry raw.
fn escape_vtt(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Tidy recognised lines into a cue payload: per-line clean-up, empty and
/// punctuation-only noise lines dropped, line breaks kept, WebVTT-escaped.
pub fn clean_text(lines: &[String], pack: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in lines {
        let cleaned = clean_line(line, pack);
        let meaningful = cleaned
            .chars()
            .any(|c| c.is_alphanumeric() || c == '\u{266a}' || c == '?' || c == '!');
        if !meaningful && cleaned.chars().count() < 3 {
            continue;
        }
        out.push(escape_vtt(&cleaned));
    }
    out.join("\n")
}

/// Symbols a music note is misread as that never stand alone in real text.
fn stray_symbol(c: char) -> bool {
    matches!(
        c,
        ')' | ']'
            | '}'
            | '{'
            | '>'
            | '<'
            | '/'
            | '\\'
            | '+'
            | '$'
            | '\u{a3}'
            | '#'
            | '*'
            | '%'
            | '@'
            | '~'
            | '^'
            | '\u{b0}'
            | '\u{a7}'
            | '\u{b6}'
            | '='
            | '\u{a9}'
            | '\u{ae}'
    )
}

/// How a token at the edge of a cue relates to a music note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoteLike {
    /// Not a misread note.
    No,
    /// Could be one (a stray letter, digit or punctuation mark).
    Maybe,
    /// Nothing else explains it: a lone symbol, or the note itself.
    Surely,
}

/// The engine's models have no note glyph, so a music note comes back as a stray
/// bracket, chevron, slash, digit or letter standing alone at the cue's edge.
fn note_like(token: &str, pack: &str, leading: bool) -> NoteLike {
    if token == "\u{266a}" {
        return NoteLike::Surely;
    }
    let n = token.chars().count();
    if n == 0 || n > 2 {
        return NoteLike::No;
    }
    // French sets `?`, `!`, `:`, `;` and guillemets off with a space, so at
    // the end of a line they are punctuation; so is an opening guillemet at
    // the start.
    let french = pack == "fra";
    let mut verdict = NoteLike::Surely;
    for c in token.chars() {
        let v = match c {
            c if stray_symbol(c) => NoteLike::Surely,
            '\u{bb}' if leading => NoteLike::Surely,
            '\u{ab}' if !leading => NoteLike::Surely,
            '\u{bb}' | '\u{ab}' if french => NoteLike::No,
            '\u{bb}' | '\u{ab}' => NoteLike::Surely,
            '?' | '!' | ':' | ';' if leading => NoteLike::Surely,
            '?' | '!' | ':' | ';' if french => NoteLike::No,
            '?' | '!' | ':' | ';' | '&' | '(' | '[' => NoteLike::Maybe,
            'J' | 'S' | 'D' | 'd' | 'j' | 'f' | 'P' | 'p' | 'b' | 'h' | 'T' | 'l' => {
                NoteLike::Maybe
            }
            // Words in their own right at the start of a line.
            'I' | 'A' | 'a' | 'Y' | 'y' | '\u{e0}' if leading => NoteLike::No,
            'I' | 'A' | 'a' | 'Y' | 'y' | '\u{e0}' | '\u{ff}' => NoteLike::Maybe,
            c if c.is_ascii_digit() => {
                if leading || n > 1 {
                    NoteLike::No
                } else {
                    NoteLike::Maybe
                }
            }
            _ => NoteLike::No,
        };
        verdict = match (verdict, v) {
            (_, NoteLike::No) | (NoteLike::No, _) => NoteLike::No,
            (NoteLike::Maybe, _) | (_, NoteLike::Maybe) => NoteLike::Maybe,
            _ => NoteLike::Surely,
        };
    }
    verdict
}

/// Song lyrics are set between music notes. A cue that opens and closes with
/// tokens a note is misread as gets both notes back; a lone symbol that can
/// be nothing else is replaced on its own side only. A stray letter on one
/// side is left alone: an invented note is worse than a typo.
fn fix_music_notes(text: &str, pack: &str) -> String {
    let note = "\u{266a}";
    let edges = text
        .split_once(' ')
        .and_then(|(first, rest)| rest.rsplit_once(' ').map(|(mid, last)| (first, mid, last)));
    let Some((first, middle, last)) = edges else {
        return text.to_string();
    };
    let lone = |t: &str| !t.contains('\n');
    let opens = if lone(first) {
        note_like(first, pack, true)
    } else {
        NoteLike::No
    };
    let closes = if last == "\u{bb}" && !text.contains('\u{ab}') {
        // A closing guillemet that nothing opened is not a guillemet.
        NoteLike::Surely
    } else if lone(last) {
        note_like(last, pack, false)
    } else {
        NoteLike::No
    };
    let (open, close) = match (opens, closes) {
        (NoteLike::No, NoteLike::Surely) => (false, true),
        (NoteLike::Surely, NoteLike::No) => (true, false),
        (NoteLike::No, _) | (_, NoteLike::No) => (false, false),
        // Hints on both sides confirm each other.
        _ => (true, true),
    };
    format!(
        "{} {middle} {}",
        if open { note } else { first },
        if close { note } else { last }
    )
}

/// Drop empty cues, order by start, and merge a cue into the previous one when
/// it repeats the same text straight after it (fades, re-sent pictures).
pub fn tidy_cues(mut cues: Vec<Cue>) -> Vec<Cue> {
    cues.retain(|c| !c.text.trim().is_empty() && c.end_ms > c.start_ms);
    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
    let mut out: Vec<Cue> = Vec::with_capacity(cues.len());
    for cue in cues {
        if let Some(prev) = out.last_mut()
            && prev.text == cue.text
            && cue.start_ms <= prev.end_ms + MERGE_GAP_MS
        {
            prev.end_ms = prev.end_ms.max(cue.end_ms);
            continue;
        }
        out.push(cue);
    }
    out
}

// ---------------------------------------------------------------- the pipeline

/// ffmpeg arguments for one output of the extraction pass: one subtitle
/// stream, copied (DVB: converted to DVD subtitles), nothing else mapped.
fn output_args(stream_index: i64, codec: ImageCodec, out: &Path) -> Vec<String> {
    let mut args = vec!["-map".to_string(), format!("0:{stream_index}")];
    let (codec_arg, format) = match codec {
        ImageCodec::Pgs => ("copy", "sup"),
        ImageCodec::VobSub => ("copy", "matroska"),
        ImageCodec::Dvb => ("dvdsub", "matroska"),
    };
    for a in ["-c:s", codec_arg, "-f", format] {
        args.push(a.to_string());
    }
    args.push(out.to_string_lossy().into_owned());
    args
}

/// The arguments of [`extract`]: every listed stream into its own file.
pub(crate) fn extract_args(input: &str, outputs: &[(i64, ImageCodec, PathBuf)]) -> Vec<String> {
    let mut args = ["-hide_banner", "-nostdin", "-v", "error", "-y"]
        .map(String::from)
        .to_vec();
    args.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    args.extend(["-i".into(), launch::file_arg(input)]);
    for (index, codec, out) in outputs {
        args.extend(output_args(*index, *codec, out));
    }
    args.extend(crate::args::clock_anchor(input));
    args
}

const PREVIEW_STREAM_BYTES: u64 = 2 * 1024 * 1024;

fn preview_extract_args(
    input: &str,
    outputs: &[(i64, ImageCodec, PathBuf)],
    preview_index: Option<i64>,
) -> Vec<String> {
    let mut args = extract_args(input, outputs);
    if let Some(preview_index) = preview_index
        && let Some((_, codec, destination)) =
            outputs.iter().find(|(index, _, _)| *index == preview_index)
    {
        if *codec == ImageCodec::Pgs {
            if let Some(at) = args
                .iter()
                .position(|arg| arg == destination.to_string_lossy().as_ref())
            {
                args.splice(at..at, ["-flush_packets".into(), "1".into()]);
            }
        } else {
            // Matroska keeps the final picture in an open cluster until the
            // next one arrives. NUT writes each packet as it arrives. Keep
            // the complete Matroska output for its per-packet durations.
            let encoder = if *codec == ImageCodec::Dvb {
                "dvdsub"
            } else {
                "copy"
            };
            args.extend([
                "-map".into(),
                format!("0:{preview_index}"),
                "-c:s".into(),
                encoder.into(),
                "-f".into(),
                "nut".into(),
                "-flush_packets".into(),
                "1".into(),
                "-fs".into(),
                PREVIEW_STREAM_BYTES.to_string(),
                destination
                    .with_extension("nut")
                    .to_string_lossy()
                    .into_owned(),
            ]);
        }
    }
    args
}

async fn remux_picture_preview(
    tools: &OcrTools,
    source: &Path,
    output: &Path,
) -> Result<bool, OcrError> {
    let args = [
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-y",
        "-copyts",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "nut",
        "-f",
        "nut",
        "-i",
        &launch::file_arg(&source.to_string_lossy()),
        "-map",
        "0:s:0",
        "-c:s",
        "copy",
        "-f",
        "matroska",
        &output.to_string_lossy(),
    ];
    let mut cmd = launch::niced(Tool::Ffmpeg, &tools.ffmpeg_bin, &args)?;
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());
    Ok(
        run_within(&tools.background, &mut cmd, Duration::from_secs(2))
            .await
            .is_some_and(|result| result.status.success()),
    )
}

fn tesseract_command(bin: &str) -> Command {
    let mut cmd = crate::langid::niced(bin);
    cmd.stdin(std::process::Stdio::null());
    cmd
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// A private working directory, removed on drop.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::var_os("TRANSCODER_TMP_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = root.join(format!("ocr-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(WorkDir(dir))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A cue waiting for its pages' text.
struct PendingCue {
    start_ms: u64,
    end_ms: u64,
    forced: bool,
    /// Page numbers, top region first.
    pages: Vec<usize>,
    /// Every region's lettering was slanted.
    italic: bool,
}

/// Decode the extracted stream and write one PGM page per distinct picture.
/// Returns the cues (with page references) and the page count.
fn render_pages(
    extracted: &Path,
    codec: ImageCodec,
    dir: &Path,
    opts: &OcrOptions,
    opening_only: bool,
    after_ms: Option<u64>,
) -> std::io::Result<(Vec<PendingCue>, usize, usize)> {
    let mut cues: Vec<PendingCue> = Vec::new();
    // Identical pictures (a repeated line, a chorus) share one page. Keyed by
    // two independent 64-bit hashes so the pages themselves need not be kept.
    let mut by_picture: HashMap<(u64, u64), usize> = HashMap::new();
    let mut pages = 0usize;
    let mut pictures = 0usize;
    let mut add = |cue: ImageCue| -> std::io::Result<()> {
        if after_ms.is_some_and(|previous| cue.start_ms <= previous) {
            return Ok(());
        }
        let mut refs = Vec::new();
        let mut italic = true;
        for region in &cue.regions {
            pictures += 1;
            let Some(Page {
                gray: page,
                italic: slanted,
            }) = prepare(&region.bitmap, opts)
            else {
                continue;
            };
            italic &= slanted;
            let key = (page_hash(&page, 0), page_hash(&page, 1));
            let id = match by_picture.get(&key) {
                Some(&id) => id,
                None => {
                    let id = pages;
                    std::fs::write(page_path(dir, id), page.to_pgm())?;
                    by_picture.insert(key, id);
                    pages += 1;
                    id
                }
            };
            refs.push(id);
        }
        if !refs.is_empty() {
            cues.push(PendingCue {
                start_ms: cue.start_ms,
                end_ms: cue.end_ms,
                forced: cue.forced,
                pages: refs,
                italic,
            });
        }
        Ok(())
    };
    match codec {
        ImageCodec::Pgs => {
            let mut reader = std::io::BufReader::new(std::fs::File::open(extracted)?);
            let mut decoder = pgs::Decoder::new();
            while let Ok(Some(seg)) = pgs::read_segment(&mut reader) {
                if let Some(cue) = decoder.push(&seg) {
                    add(cue)?;
                }
            }
            if !opening_only && let Some(cue) = decoder.finish() {
                add(cue)?;
            }
        }
        ImageCodec::VobSub | ImageCodec::Dvb => {
            let bytes = std::fs::read(extracted)?;
            let mkv = vobsub::parse_mkv(&bytes);
            let header = vobsub::parse_idx(&mkv.codec_private);
            let timings = if opening_only {
                vobsub::prefix_cue_times(&mkv)
            } else {
                vobsub::cue_times(&mkv)
            };
            for timing in timings {
                if let Some(cue) = vobsub::decode_cue(&mkv, &header, &timing) {
                    add(cue)?;
                }
            }
        }
    }
    Ok((cues, pages, pictures))
}

#[cfg(test)]
#[test]
fn pgs_opening_prefix_omits_the_unclosed_last_caption() {
    use crate::subs::pgs::testkit::{clear, show};
    let work = WorkDir::new().unwrap();
    let sup = work.0.join("track.sup");
    let bitmap = [1u8, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0];
    let mut bytes = show(90_000, &bitmap, 4, 10, 10);
    bytes.extend(clear(180_000));
    bytes.extend(show(270_000, &bitmap, 4, 10, 10));
    std::fs::write(&sup, bytes).unwrap();
    let opts = OcrOptions::default();
    let (preview, _, _) = render_pages(&sup, ImageCodec::Pgs, &work.0, &opts, true, None).unwrap();
    assert_eq!(preview.len(), 1);
    assert_eq!((preview[0].start_ms, preview[0].end_ms), (1_000, 2_000));
    let (full, _, _) = render_pages(&sup, ImageCodec::Pgs, &work.0, &opts, false, None).unwrap();
    assert_eq!(full.len(), 2);
    assert_eq!(full[1].start_ms, 3_000);
}

fn page_hash(page: &Gray, salt: u8) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    salt.hash(&mut h);
    page.hash(&mut h);
    h.finish()
}

fn page_path(dir: &Path, id: usize) -> PathBuf {
    dir.join(format!("p{id:06}.pgm"))
}

/// Read an image subtitle stream into text cues.
///
/// `stream_index` is the absolute stream index in `input`, `codec` ffprobe's
/// codec name (`hdmv_pgs_subtitle`, `dvd_subtitle`), `language` the stream's
/// ISO 639-2 tag when it has one. Cue text keeps the picture's line breaks,
/// is WebVTT-escaped and carries no styling. Never panics: every failure is an
/// [`OcrError`].
pub async fn read_image_track(
    tools: &OcrTools,
    input: &Path,
    stream_index: i64,
    codec: &str,
    language: Option<&str>,
) -> Result<Vec<Cue>, OcrError> {
    read_image_track_with(
        tools,
        input,
        stream_index,
        codec,
        language,
        &OcrOptions::default(),
    )
    .await
    .map(|r| r.cues)
}

/// [`read_image_track`] with explicit options and the full [`OcrReport`].
pub async fn read_image_track_with(
    tools: &OcrTools,
    input: &Path,
    stream_index: i64,
    codec: &str,
    language: Option<&str>,
    opts: &OcrOptions,
) -> Result<OcrReport, OcrError> {
    read(tools, input, None, stream_index, codec, language, opts).await
}

/// Image streams copied out of a file by [`extract`]; removed on drop.
pub struct ExtractedStreams {
    opening_only: bool,
    after_ms: Option<u64>,
    dir: WorkDir,
    streams: Vec<(i64, ImageCodec)>,
}

impl ExtractedStreams {
    fn path(&self, index: i64) -> PathBuf {
        let codec = self.streams.iter().find(|(i, _)| *i == index);
        self.dir.0.join(match codec {
            Some((_, ImageCodec::VobSub | ImageCodec::Dvb)) => format!("s{index}.mkv"),
            _ => format!("s{index}.sup"),
        })
    }

    /// Read one of the extracted streams, as [`read_image_track`] would.
    pub async fn read(
        &self,
        tools: &OcrTools,
        index: i64,
        codec: &str,
        language: Option<&str>,
    ) -> Result<Vec<Cue>, OcrError> {
        let opts = OcrOptions::default();
        read(
            tools,
            Path::new(""),
            Some(self),
            index,
            codec,
            language,
            &opts,
        )
        .await
        .map(|r| r.cues)
    }
}

/// Copy every listed image stream out of `input` in ONE pass: a film's
/// subtitles are spread over the whole file, and a disc can carry dozens of
/// tracks, so a pass each would read a 60 GB file dozens of times.
pub async fn extract(
    tools: &OcrTools,
    input: &Path,
    streams: &[(i64, ImageCodec)],
) -> Result<ExtractedStreams, OcrError> {
    let out = ExtractedStreams {
        opening_only: false,
        after_ms: None,
        dir: WorkDir::new()?,
        streams: streams.to_vec(),
    };
    extract_into(tools, input, &out, None, None).await?;
    Ok(out)
}

async fn extract_into(
    tools: &OcrTools,
    input: &Path,
    out: &ExtractedStreams,
    preview_index: Option<i64>,
    clock: Option<&Path>,
) -> Result<(), OcrError> {
    let outputs: Vec<_> = out
        .streams
        .iter()
        .map(|(index, codec)| (*index, *codec, out.path(*index)))
        .collect();
    let mut args = preview_extract_args(&input.to_string_lossy(), &outputs, preview_index);
    if let Some(clock) = clock {
        // The subtitle mux's next packet may be minutes ahead. Inspect the
        // copied video's actual DTS before committing a blank caption interval.
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-c:v".into(),
            "copy".into(),
            "-f".into(),
            "framecrc".into(),
            "-flush_packets".into(),
            "1".into(),
            "-fs".into(),
            "16777216".into(),
            clock.to_string_lossy().into_owned(),
        ]);
    }
    let mut cmd = launch::niced(Tool::Ffmpeg, &tools.ffmpeg_bin, &args)?;
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::piped());
    let done = run_within(&tools.background, &mut cmd, EXTRACT_TIMEOUT)
        .await
        .ok_or_else(|| OcrError::Extract("timeout".into()))?;
    if !done.status.success() {
        return Err(OcrError::Extract(first_line(&done.stderr)));
    }
    Ok(())
}

/// Observe the subtitle-only output of the same full extraction. This is
/// useful when the opening prefix did not reach the first forced picture.
pub(crate) async fn extract_with_picture_preview<Fut: std::future::Future<Output = ()> + Send>(
    tools: &OcrTools,
    input: &Path,
    streams: &[(i64, ImageCodec)],
    index: i64,
    language: Option<&str>,
    coverage: Option<&std::sync::atomic::AtomicU64>,
    publish: impl FnMut(Vec<Cue>) -> Fut + Send,
) -> Result<ExtractedStreams, OcrError> {
    let out = ExtractedStreams {
        opening_only: false,
        after_ms: None,
        dir: WorkDir::new()?,
        streams: streams.to_vec(),
    };
    if let Some(&stream) = streams
        .iter()
        .find(|(stream_index, _)| *stream_index == index)
    {
        let clock = coverage.map(|_| out.dir.0.join("picture-clock.crc"));
        let mut extraction = std::pin::pin!(extract_into(
            tools,
            input,
            &out,
            Some(index),
            clock.as_deref()
        ));
        let path = out.path(index);
        let path = if stream.1 == ImageCodec::Pgs {
            path
        } else {
            path.with_extension("nut")
        };
        let preview = preview_growing_pictures(
            tools,
            path,
            stream,
            language,
            coverage.zip(clock.as_deref()),
            publish,
        );
        tokio::select! {
            result = &mut extraction => result?,
            _ = preview => extraction.as_mut().await?,
        }
    } else {
        extract_into(tools, input, &out, None, None).await?;
    }
    Ok(out)
}

async fn scanned_picture_ms(path: &Path) -> Option<u64> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let mut header = Vec::new();
    (&mut file).take(1024).read_to_end(&mut header).await.ok()?;
    let header = std::str::from_utf8(&header).ok()?;
    let timebase = header
        .lines()
        .find_map(|line| line.strip_prefix("#tb 0: "))?;
    let (numerator, denominator) = timebase.split_once('/')?;
    let numerator: u64 = numerator.parse().ok()?;
    let denominator: u64 = denominator.parse().ok()?;
    file.seek(std::io::SeekFrom::Start(len.saturating_sub(4096)))
        .await
        .ok()?;
    let mut tail = Vec::new();
    file.take(4096).read_to_end(&mut tail).await.ok()?;
    let (complete, _) = std::str::from_utf8(&tail).ok()?.rsplit_once('\n')?;
    let dts: u64 = complete
        .lines()
        .next_back()?
        .split(',')
        .nth(1)?
        .trim()
        .parse()
        .ok()?;
    // Keep a margin for packet interleaving between the two mux outputs.
    Some(
        dts.saturating_mul(numerator)
            .saturating_mul(1000)
            .checked_div(denominator)?
            .saturating_sub(2500),
    )
}

async fn preview_growing_pictures<Fut: std::future::Future<Output = ()> + Send>(
    tools: &OcrTools,
    path: PathBuf,
    stream: (i64, ImageCodec),
    language: Option<&str>,
    progress: Option<(&std::sync::atomic::AtomicU64, &Path)>,
    mut publish: impl FnMut(Vec<Cue>) -> Fut + Send,
) -> Result<(), OcrError> {
    use tokio::io::AsyncReadExt;
    const MAX_UPDATES: usize = 64;
    let (index, codec) = stream;
    let mut seen_len = 0;
    let mut last_start = None;
    let mut prepared = Vec::new();
    let mut updates = 0;
    let mut open_from = None;
    let work = WorkDir::new()?;
    while updates < MAX_UPDATES {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let scanned = match progress {
            Some((_, clock)) => scanned_picture_ms(clock).await,
            None => None,
        };
        let Ok(file) = tokio::fs::File::open(&path).await else {
            continue;
        };
        let len = file.metadata().await?.len();
        if len > PREVIEW_STREAM_BYTES {
            return Ok(());
        }
        if len == seen_len {
            if let (Some((coverage, _)), Some(scanned)) = (progress, scanned) {
                coverage.fetch_max(
                    scanned.min(open_from.unwrap_or(u64::MAX)),
                    Ordering::Release,
                );
            }
            continue;
        }
        seen_len = len;
        let mut bytes = Vec::new();
        file.take(len).read_to_end(&mut bytes).await?;
        if codec != ImageCodec::Pgs {
            let source = work.0.join("snapshot.nut");
            let destination = work.0.join("snapshot.mkv");
            tokio::fs::write(&source, bytes).await?;
            if !remux_picture_preview(tools, &source, &destination).await? {
                continue;
            }
            bytes = tokio::fs::read(destination).await?;
        }
        let measure_coverage = progress.is_some();
        let (unclosed, ready) = tokio::task::spawn_blocking(move || {
            let (latest, unclosed) = match codec {
                ImageCodec::Pgs => {
                    let mut decoder = pgs::Decoder::new();
                    let mut input = std::io::Cursor::new(&bytes);
                    let mut latest = last_start;
                    while let Ok(Some(segment)) = pgs::read_segment(&mut input) {
                        if let Some(cue) = decoder.push(&segment) {
                            latest = latest.max(Some(cue.start_ms));
                        }
                    }
                    (latest, decoder.unclosed_start_ms())
                }
                ImageCodec::VobSub | ImageCodec::Dvb => {
                    let mkv = vobsub::parse_mkv(&bytes);
                    let closed = vobsub::prefix_cue_times(&mkv)
                        .last()
                        .map(|cue| cue.start_ms);
                    let final_picture = if measure_coverage {
                        vobsub::cue_times(&mkv).last().map(|cue| cue.start_ms)
                    } else {
                        None
                    };
                    (closed, final_picture.filter(|start| Some(*start) > closed))
                }
            };
            (unclosed, (latest > last_start).then_some((latest, bytes)))
        })
        .await
        .map_err(|error| OcrError::Engine(error.to_string()))?;
        open_from = unclosed;
        if let Some((latest, bytes)) = ready {
            let snapshot = ExtractedStreams {
                opening_only: true,
                after_ms: last_start,
                dir: WorkDir::new()?,
                streams: vec![stream],
            };
            tokio::fs::write(snapshot.path(index), bytes).await?;
            let codec_name = if codec == ImageCodec::Pgs {
                "pgs"
            } else {
                "dvd_subtitle"
            };
            let cues = snapshot.read(tools, index, codec_name, language).await?;
            last_start = latest;
            if !cues.is_empty() {
                prepared.extend(cues);
                publish(prepared.clone()).await;
                updates += 1;
            }
        }
        if let (Some((coverage, _)), Some(scanned)) = (progress, scanned) {
            coverage.fetch_max(
                scanned.min(open_from.unwrap_or(u64::MAX)),
                Ordering::Release,
            );
        }
    }
    Ok(())
}

/// Read a short, session-local window around a resume point, without
/// scanning from the beginning. A bounded video copy anchors the clock even
/// when the next subtitle packet is far away. No window enters the source cache.
pub(crate) async fn read_resume_images(
    tools: &OcrTools,
    input: &Path,
    index: i64,
    codec_name: &str,
    language: Option<&str>,
    start_secs: u64,
) -> Result<(Vec<Cue>, u64), OcrError> {
    const WINDOW_SECS: u64 = 18;
    let window_arg = WINDOW_SECS.to_string();
    let codec = ImageCodec::from_name(codec_name)
        .ok_or_else(|| OcrError::UnsupportedCodec(codec_name.into()))?;
    let snapshot = ExtractedStreams {
        opening_only: true,
        after_ms: None,
        dir: WorkDir::new()?,
        streams: vec![(index, codec)],
    };
    let file = snapshot.path(index);
    let mut args = ["-hide_banner", "-nostdin", "-v", "error", "-y"]
        .map(String::from)
        .to_vec();
    args.extend(media_core::local_input::LOCAL_INPUT.map(String::from));
    args.extend([
        "-ss".into(),
        start_secs.to_string(),
        "-i".into(),
        launch::file_arg(&input.to_string_lossy()),
    ]);
    let mut subtitle = output_args(index, codec, &file);
    subtitle.splice(
        subtitle.len() - 1..subtitle.len() - 1,
        ["-t".into(), window_arg.clone()],
    );
    args.extend(subtitle);
    args.extend(
        [
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-t",
            window_arg.as_str(),
            "-f",
            "null",
            "-",
        ]
        .map(String::from),
    );
    let mut command = launch::niced(Tool::Ffmpeg, &tools.ffmpeg_bin, &args)?;
    command.stdin(std::process::Stdio::null());
    let result = run_within(&tools.background, &mut command, Duration::from_secs(7)).await;
    if !result.is_some_and(|out| out.status.success()) {
        return Ok((Vec::new(), 0));
    }
    let bytes = tokio::fs::read(file).await?;
    let unclosed = tokio::task::spawn_blocking(move || match codec {
        ImageCodec::Pgs => {
            let mut decoder = pgs::Decoder::new();
            let mut input = std::io::Cursor::new(&bytes);
            while let Ok(Some(segment)) = pgs::read_segment(&mut input) {
                decoder.push(&segment);
            }
            decoder.unclosed_start_ms()
        }
        ImageCodec::VobSub | ImageCodec::Dvb => {
            let mkv = vobsub::parse_mkv(&bytes);
            let closed = vobsub::prefix_cue_times(&mkv)
                .last()
                .map(|cue| cue.start_ms);
            vobsub::cue_times(&mkv)
                .last()
                .filter(|cue| Some(cue.start_ms) > closed)
                .map(|cue| cue.start_ms)
        }
    })
    .await
    .map_err(|error| OcrError::Engine(error.to_string()))?;
    let relative = snapshot.read(tools, index, codec_name, language).await?;
    let offset = start_secs.saturating_mul(1000);
    let covered_ms = offset.saturating_add(unclosed.unwrap_or(u64::MAX).min(WINDOW_SECS * 1000));
    Ok((
        super::vtt::retime(&relative, offset as i64, 1.0),
        covered_ms,
    ))
}

/// Read only closed cues from a bounded Matroska or transport stream prefix. Sparse subtitles
/// can make a time-limited FFmpeg command read all the way to the next cue.
pub(crate) async fn read_opening_images(
    tools: &OcrTools,
    input: &Path,
    index: i64,
    codec_name: &str,
    language: Option<&str>,
) -> Result<Vec<Cue>, OcrError> {
    // A high-bitrate container can need tens of MiB before the first
    // caption's clear packet. Keep this independent of the title's size.
    const OPENING_PREFIX_BYTES: usize = 48 * 1024 * 1024;
    let background = tools
        .background
        .as_ref()
        .ok_or_else(|| OcrError::Unavailable("opening captions require a bounded reader".into()))?;
    let codec = ImageCodec::from_name(codec_name)
        .ok_or_else(|| OcrError::UnsupportedCodec(codec_name.into()))?;
    let extension = input
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let extension = match extension.as_deref() {
        Some(ext @ ("mkv" | "ts" | "m2ts" | "mts")) => ext,
        _ => return Ok(Vec::new()),
    };
    let scratch = WorkDir::new()?;
    let prefix = scratch.0.join(format!("opening.{extension}"));
    background
        .copy_prefix(input, &prefix, OPENING_PREFIX_BYTES)
        .await?;
    let mut extracted = extract(tools, &prefix, &[(index, codec)]).await?;
    extracted.opening_only = true;
    extracted.read(tools, index, codec_name, language).await
}

async fn read(
    tools: &OcrTools,
    input: &Path,
    source: Option<&ExtractedStreams>,
    stream_index: i64,
    codec: &str,
    language: Option<&str>,
    opts: &OcrOptions,
) -> Result<OcrReport, OcrError> {
    let Some(tesseract) = tools.tesseract_bin.as_deref() else {
        return Err(OcrError::Unavailable(
            "no tesseract binary configured (TRANSCODER_TESSERACT_BIN)".into(),
        ));
    };
    let Some(image_codec) = ImageCodec::from_name(codec) else {
        return Err(OcrError::UnsupportedCodec(codec.to_string()));
    };

    // Which packs exist decides everything else, so ask before reading the file.
    let mut list = tesseract_command(tesseract);
    list.arg("--list-langs");
    list.stdout(std::process::Stdio::piped());
    list.stderr(std::process::Stdio::piped());
    let out = output_within(&mut list, LIST_LANGS_TIMEOUT)
        .await
        .ok_or_else(|| OcrError::Unavailable(format!("{tesseract} did not start")))?;
    if !out.status.success() {
        return Err(OcrError::Unavailable(format!(
            "{tesseract} --list-langs: {}",
            first_line(&out.stderr)
        )));
    }
    let mut listing = String::from_utf8_lossy(&out.stdout).into_owned();
    listing.push_str(&String::from_utf8_lossy(&out.stderr));
    let choice = choose_pack(language, &parse_list_langs(&listing))?;

    let single;
    let extracted = match source {
        Some(streams) => streams.path(stream_index),
        None => {
            single = extract(tools, input, &[(stream_index, image_codec)]).await?;
            single.path(stream_index)
        }
    };
    let work = WorkDir::new()?;

    let dir = work.0.clone();
    let page_opts = opts.clone();
    let opening_only = source.is_some_and(|s| s.opening_only);
    let after_ms = source.and_then(|s| s.after_ms);
    let (cues, pages, pictures) = tokio::task::spawn_blocking(move || {
        render_pages(
            &extracted,
            image_codec,
            &dir,
            &page_opts,
            opening_only,
            after_ms,
        )
    })
    .await
    .map_err(|e| OcrError::Engine(format!("page rendering aborted: {e}")))??;

    let texts = recognise(tools, tesseract, &work.0, pages, &choice.pack, opts).await?;

    let (mut conf_sum, mut words) = (0f32, 0usize);
    for t in &texts {
        conf_sum += t.confidence_sum;
        words += t.words;
    }
    let forced = cues.iter().filter(|c| c.forced).count();
    let cues = cues
        .into_iter()
        .map(|c| {
            let parts: Vec<String> = c
                .pages
                .iter()
                .map(|&p| clean_text(&texts[p].lines, &choice.pack))
                .filter(|t| !t.is_empty())
                .collect();
            let mut text = fix_music_notes(&parts.join("\n"), &choice.pack);
            if c.italic && opts.mark_italics && !text.is_empty() {
                text = format!("<i>{text}</i>");
            }
            Cue {
                start_ms: c.start_ms,
                end_ms: c.end_ms,
                text,
            }
        })
        .collect();
    Ok(OcrReport {
        cues: tidy_cues(cues),
        pack: choice.pack,
        fallback: choice.fallback,
        pictures,
        pages,
        mean_confidence: if words > 0 {
            conf_sum / words as f32
        } else {
            0.0
        },
        forced,
    })
}

/// [`output_within`], under the job's restraint when it has one.
async fn run_within(
    background: &Option<std::sync::Arc<Background>>,
    cmd: &mut Command,
    limit: Duration,
) -> Option<std::process::Output> {
    match background {
        Some(b) => b.output_within(cmd, limit).await,
        None => output_within(cmd, limit).await,
    }
}

/// A spawned worker that ends, with its process, when its owner is dropped; a
/// bare handle would leave both running.
struct Job<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run the engine over pages `0..pages` in `dir` with `workers` processes.
async fn recognise(
    tools: &OcrTools,
    tesseract: &str,
    dir: &Path,
    pages: usize,
    pack: &str,
    opts: &OcrOptions,
) -> Result<Vec<PageText>, OcrError> {
    if pages == 0 {
        return Ok(Vec::new());
    }
    let workers = tools.threads.clamp(1, pages);
    let per = pages.div_ceil(workers);
    let timeout = ENGINE_TIMEOUT_BASE + ENGINE_TIMEOUT_PER_PAGE * per as u32;
    let mut jobs = Vec::new();
    for (n, first) in (0..pages).step_by(per).enumerate() {
        let last = (first + per).min(pages);
        let list = dir.join(format!("list{n}.txt"));
        let mut file = std::fs::File::create(&list)?;
        for id in first..last {
            writeln!(file, "{}", page_path(dir, id).display())?;
        }
        drop(file);
        let base = dir.join(format!("out{n}"));
        let mut cmd = tesseract_command(tesseract);
        cmd.arg(&list).arg(&base);
        cmd.args(["--psm", &opts.psm.to_string(), "-l", pack]);
        cmd.args(["--dpi", &opts.dpi.to_string()]);
        // Pages are already black on white: skip the inverted second look.
        cmd.args(["-c", "tessedit_do_invert=0", "tsv"]);
        // One thread per process; the parallelism is the processes.
        cmd.env("OMP_THREAD_LIMIT", "1");
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::piped());
        let min_conf = opts.min_confidence;
        let background = tools.background.clone();
        jobs.push(Job(tokio::spawn(async move {
            let out = run_within(&background, &mut cmd, timeout)
                .await
                .ok_or_else(|| OcrError::Engine("timeout".into()))?;
            if !out.status.success() {
                return Err(OcrError::Engine(first_line(&out.stderr)));
            }
            let tsv = tokio::fs::read_to_string(base.with_extension("tsv")).await?;
            Ok::<_, OcrError>(parse_tsv(&tsv, last - first, min_conf))
        })));
    }
    let mut texts = Vec::with_capacity(pages);
    let mut failure = None;
    for mut job in jobs {
        match (&mut job.0).await {
            Ok(Ok(part)) => texts.extend(part),
            Ok(Err(e)) => failure = failure.or(Some(e)),
            Err(e) => failure = failure.or(Some(OcrError::Engine(format!("worker aborted: {e}")))),
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(texts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn language_tags_map_to_packs() {
        for (tag, pack) in [
            ("eng", "eng"),
            ("spa", "spa"),
            ("fre", "fra"),
            ("fra", "fra"),
            ("ger", "deu"),
            ("deu", "deu"),
            ("jpn", "jpn"),
            ("chi", "chi_sim"),
            ("zho", "chi_sim"),
            ("kor", "kor"),
            ("rus", "rus"),
            ("ara", "ara"),
            ("en", "eng"),
            (" ENG ", "eng"),
        ] {
            assert_eq!(tesseract_packs(tag).map(|(p, _)| p[0]), Some(pack), "{tag}");
        }
        assert_eq!(tesseract_packs("spa").unwrap().1, Script::Latin);
        assert_eq!(tesseract_packs("rus").unwrap().1, Script::Other);
        assert!(tesseract_packs("und").is_none());
        assert!(tesseract_packs("").is_none());
    }

    #[test]
    fn pack_choice_prefers_the_own_pack_then_falls_back_by_script() {
        let installed = packs(&["eng", "spa", "chi_tra"]);
        let own = choose_pack(Some("spa"), &installed).unwrap();
        assert_eq!((own.pack.as_str(), own.fallback), ("spa", false));
        // Second-choice pack of the same language is not a fallback.
        let zh = choose_pack(Some("chi"), &installed).unwrap();
        assert_eq!((zh.pack.as_str(), zh.fallback), ("chi_tra", false));
        // Latin script without its pack: English stands in, flagged.
        let de = choose_pack(Some("ger"), &installed).unwrap();
        assert_eq!((de.pack.as_str(), de.fallback), ("eng", true));
        // Untagged or unknown: English, and that is not a fallback.
        for lang in [None, Some("und"), Some("xx")] {
            let c = choose_pack(lang, &installed).unwrap();
            assert_eq!((c.pack.as_str(), c.fallback), ("eng", false), "{lang:?}");
        }
        // Non-Latin script without its pack is an error naming the pack.
        match choose_pack(Some("rus"), &installed) {
            Err(OcrError::LanguageUnavailable { language, pack }) => {
                assert_eq!((language.as_str(), pack.as_str()), ("rus", "rus"));
            }
            other => panic!("{other:?}"),
        }
        // No English: another Latin pack stands in; a CJK-only box cannot.
        let fr = choose_pack(Some("ita"), &packs(&["jpn", "fra"])).unwrap();
        assert_eq!((fr.pack.as_str(), fr.fallback), ("fra", true));
        assert!(choose_pack(Some("ita"), &packs(&["jpn"])).is_err());
        assert!(choose_pack(None, &[]).is_err());
    }

    #[test]
    fn list_langs_output_is_parsed() {
        let out = "List of available languages in \"/usr/share/tesseract-ocr/5/tessdata/\" (5):\n\
                   chi_sim\ndeu\neng\nosd\nscript/Latin\n";
        assert_eq!(parse_list_langs(out), packs(&["chi_sim", "deu", "eng"]));
        assert!(parse_list_langs("").is_empty());
    }

    /// A picture from rows of characters: `#` fill, `o` outline, `.` nothing.
    fn picture(rows: &[&str], fill: [u8; 4], outline: [u8; 4]) -> Bitmap {
        let (w, h) = (rows[0].len(), rows.len());
        let mut b = Bitmap::new(w, h);
        for (y, row) in rows.iter().enumerate() {
            for (x, c) in row.bytes().enumerate() {
                let px = match c {
                    b'#' => fill,
                    b'o' => outline,
                    _ => [0, 0, 0, 0],
                };
                b.rgba[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
            }
        }
        b
    }

    const OUTLINED: [&str; 7] = [
        ".ooooooo.",
        "ooooooooo",
        "oo#####oo",
        "oo#####oo",
        "oo#####oo",
        "ooooooooo",
        ".ooooooo.",
    ];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const YELLOW: [u8; 4] = [255, 255, 0, 255];
    const BLACK: [u8; 4] = [16, 16, 16, 255];

    #[test]
    fn ink_is_the_fill_not_the_outline() {
        for fill in [WHITE, YELLOW] {
            let ink = ink_map(&picture(&OUTLINED, fill, BLACK));
            let at = |x: usize, y: usize| ink[y * 9 + x];
            assert_eq!(at(4, 3), 255, "fill is ink");
            assert_eq!(at(1, 1), 0, "outline is paper");
            assert_eq!(at(0, 0), 0, "transparent is paper");
        }
        // Dark letters inside a light outline: the enclosed class still wins.
        let ink = ink_map(&picture(&OUTLINED, BLACK, WHITE));
        assert_eq!(ink[3 * 9 + 4], 255);
        assert_eq!(ink[9 + 1], 0);
    }

    #[test]
    fn a_single_colour_picture_is_all_ink_and_alpha_softens_it() {
        let mut b = picture(&["##.", "##."], WHITE, BLACK);
        b.rgba[3] = 100; // a soft edge pixel
        let ink = ink_map(&b);
        assert_eq!(ink, vec![100, 255, 0, 255, 255, 0]);
        // Nothing opaque at all: ink follows alpha, no panic.
        let ghost = picture(&["##"], [255, 255, 255, 40], BLACK);
        assert_eq!(ink_map(&ghost), vec![40, 40]);
    }

    #[test]
    fn anti_aliased_shades_get_partial_ink() {
        let mut b = picture(&OUTLINED, WHITE, BLACK);
        // A mid-grey pixel between outline and fill.
        b.rgba[(2 * 9 + 2) * 4..(2 * 9 + 2) * 4 + 4].copy_from_slice(&[136, 136, 136, 255]);
        let v = ink_map(&b)[2 * 9 + 2];
        assert!((100..=160).contains(&v), "{v}");
    }

    fn block_letters(letter_h: usize) -> Bitmap {
        // Three upright bars of the given height with gaps, white on nothing.
        let w = 5 * letter_h;
        let mut rows = Vec::new();
        for _ in 0..letter_h {
            let mut row = String::new();
            for x in 0..w {
                row.push(
                    if (x / letter_h).is_multiple_of(2) && x % letter_h < letter_h / 3 + 1 {
                        '#'
                    } else {
                        '.'
                    },
                );
            }
            rows.push(row);
        }
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        picture(&refs, WHITE, BLACK)
    }

    #[test]
    fn pages_are_black_on_white_padded_and_scaled_to_the_target_height() {
        let opts = OcrOptions::default();
        for letter_h in [12usize, 32, 96] {
            let page = prepare(&block_letters(letter_h), &opts).unwrap();
            let g = &page.gray;
            assert!(!page.italic);
            let text_h = g.height - 2 * opts.padding;
            assert!(
                (28..=37).contains(&text_h),
                "letters {letter_h} px tall came out {text_h} px"
            );
            // Border is white, and there is black ink inside it.
            assert!(g.data[..g.width * opts.padding].iter().all(|&v| v == 255));
            assert!(g.data.iter().any(|&v| v < 40));
            let pgm = g.to_pgm();
            let header = format!("P5\n{} {}\n255\n", g.width, g.height);
            assert!(pgm.starts_with(header.as_bytes()));
            assert_eq!(pgm.len(), header.len() + g.width * g.height);
        }
    }

    #[test]
    fn empty_pictures_make_no_page() {
        let opts = OcrOptions::default();
        assert!(prepare(&Bitmap::new(0, 0), &opts).is_none());
        assert!(prepare(&Bitmap::new(8, 8), &opts).is_none());
        // Outline only, no fill colour at all → single class → it is the ink.
        assert!(prepare(&picture(&["ooo"], WHITE, BLACK), &opts).is_some());
    }

    fn slanted_bars(slant: f32) -> Bitmap {
        let (w, h) = (220usize, 40usize);
        let mut b = Bitmap::new(w, h);
        for y in 0..h {
            let lean = (slant * (h - 1 - y) as f32).round() as usize;
            for bar in 0..8 {
                for t in 0..5 {
                    let x = 10 + bar * 24 + t + lean;
                    b.rgba[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&WHITE);
                }
            }
        }
        b
    }

    #[test]
    fn slanted_lettering_is_detected_and_straightened() {
        let opts = OcrOptions::default();
        let upright = prepare(&slanted_bars(0.0), &opts).unwrap();
        assert!(!upright.italic);
        let italic = prepare(&slanted_bars(0.2), &opts).unwrap();
        assert!(italic.italic);
        // Straightened: about as many fully inked columns as the upright page.
        let dark_cols = |g: &Gray| {
            (0..g.width)
                .filter(|&x| {
                    let ink = (0..g.height)
                        .filter(|&y| g.data[y * g.width + x] < 128)
                        .count();
                    ink * 10 >= (g.height - 2 * opts.padding) * 8
                })
                .count()
        };
        let (a, b) = (dark_cols(&upright.gray), dark_cols(&italic.gray));
        assert!(
            a >= 24 && b * 10 >= a * 7,
            "upright {a} columns, deslanted {b}"
        );
        // With straightening off the page is left leaning and unmarked.
        let off = OcrOptions {
            deslant: false,
            ..OcrOptions::default()
        };
        let left = prepare(&slanted_bars(0.2), &off).unwrap();
        assert!(!left.italic);
        assert!(dark_cols(&left.gray) < a / 2);
    }

    #[test]
    fn tsv_is_grouped_into_pages_and_lines() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
            1\t1\t0\t0\t0\t0\t0\t0\t600\t100\t-1\t\n\
            4\t1\t1\t1\t1\t0\t16\t16\t500\t30\t-1\t\n\
            5\t1\t1\t1\t1\t1\t16\t16\t80\t30\t96.5\tHello,\n\
            5\t1\t1\t1\t1\t2\t110\t16\t80\t30\t91.0\tworld.\n\
            5\t1\t1\t1\t2\t1\t16\t60\t80\t30\t88.0\tSecond\n\
            5\t1\t1\t1\t2\t2\t110\t60\t80\t30\t30.0\tline\n\
            1\t2\t0\t0\t0\t0\t0\t0\t600\t100\t-1\t\n\
            1\t3\t0\t0\t0\t0\t0\t0\t600\t100\t-1\t\n\
            5\t3\t1\t1\t1\t1\t16\t16\t80\t30\t80.0\tThird\n\
            5\t3\t2\t1\t1\t1\t16\t16\t80\t30\t80.0\tblock\n\
            5\t9\t1\t1\t1\t1\t16\t16\t80\t30\t80.0\tstray\n\
            garbage row\n";
        let pages = parse_tsv(tsv, 3, 0.0);
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].lines, vec!["Hello, world.", "Second line"]);
        assert_eq!(pages[0].words, 4);
        assert!((pages[0].confidence_sum - 305.5).abs() < 0.01);
        assert!(pages[1].lines.is_empty(), "a page with no words is empty");
        assert_eq!(pages[2].lines, vec!["Third", "block"]);
        // A confidence floor drops the weak word.
        assert_eq!(parse_tsv(tsv, 3, 50.0)[0].lines[1], "Second");
        assert!(parse_tsv("", 0, 0.0).is_empty());
    }

    fn lines(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn text_is_tidied_and_escaped() {
        assert_eq!(
            clean_text(
                &lines(&["  \u{201c}Tom  & Jerry\u{201d} \u{2014} |  ", "", "<3 > 2"]),
                "eng"
            ),
            "\"Tom &amp; Jerry\" - I\n&lt;3 &gt; 2"
        );
        assert_eq!(
            clean_text(&lines(&["e\u{fb03}cient \u{fb01}sh", "."]), "eng"),
            "efficient fish"
        );
        assert_eq!(
            clean_text(&lines(&["It\u{2019}s ''fine''"]), "eng"),
            "It's \"fine\""
        );
        assert_eq!(clean_text(&lines(&["...", "- No!"]), "eng"), "...\n- No!");
        assert_eq!(clean_text(&lines(&[" ", "_"]), "eng"), "");
        assert_eq!(
            clean_text(&lines(&["\u{266b} la la \u{266c}"]), "eng"),
            "\u{266a} la la \u{266a}"
        );
    }

    #[test]
    fn english_capital_i_repairs_are_narrow() {
        assert_eq!(
            clean_text(
                &lines(&["l think l'm late, and l'll go.", "lt's here. \"lf only\""]),
                "eng"
            ),
            "I think I'm late, and I'll go.\nIt's here. \"If only\""
        );
        // Real words and other languages are untouched.
        assert_eq!(
            clean_text(&lines(&["lift the lid, lit by ls"]), "eng"),
            "lift the lid, lit by Is"
        );
        assert_eq!(
            clean_text(&lines(&["l'amour, l'été"]), "fra"),
            "l'amour, l'été"
        );
        assert_eq!(clean_text(&lines(&["l'amour"]), "eng"), "l'amour");
    }

    #[test]
    fn cjk_lines_lose_the_spaces_between_glyphs() {
        assert_eq!(
            clean_text(
                &lines(&["\u{5f7c} \u{306f} \u{3086}\u{3063}\u{304f}\u{308a} OK \u{3067}\u{3059}"]),
                "jpn"
            ),
            "\u{5f7c}\u{306f}\u{3086}\u{3063}\u{304f}\u{308a}OK\u{3067}\u{3059}"
        );
        assert_eq!(clean_text(&lines(&["a b"]), "jpn"), "a b");
    }

    #[test]
    fn misread_music_notes_come_back_as_notes() {
        let n = "\u{266a}";
        for (read, pack) in [
            (") Give him a tug. \u{bb}", "eng"),
            ("J May your year be sweet J", "eng"),
            ("> two lines\nof song >", "eng"),
            ("? Well, perhaps. S", "eng"),
            ("\u{bb} C'est bon, Morty. \u{bb}", "fra"),
        ] {
            let fixed = fix_music_notes(read, pack);
            assert!(
                fixed.starts_with(n) && fixed.ends_with(n),
                "{read:?} -> {fixed:?}"
            );
            assert_eq!(fixed.chars().count(), read.chars().count());
        }
        // A lone symbol on one side only: that side only.
        assert_eq!(
            fix_music_notes("> Only the start here", "eng"),
            format!("{n} Only the start here")
        );
        assert_eq!(
            fix_music_notes("the end only }", "eng"),
            format!("the end only {n}")
        );
        // Real text is left alone.
        for (text, pack) in [
            ("I think so, don't I", "eng"),
            ("I can't believe it !", "eng"),
            ("- Mon P\u{e8}re, enfin !", "fra"),
            ("\u{ab} Bonjour \u{bb}", "fra"),
            ("A boy and a dog J", "eng"),
            ("J Edgar was here", "eng"),
            ("5 of them left at 5", "eng"),
            ("Yes", "eng"),
            ("Oh no", "eng"),
            ("- Hello there.\n- Hi !", "fra"),
        ] {
            assert_eq!(fix_music_notes(text, pack), text, "{text:?}");
        }
        // Already notes: unchanged.
        let song = format!("{n} la la {n}");
        assert_eq!(fix_music_notes(&song, "eng"), song);
    }

    fn cue(start_ms: u64, end_ms: u64, text: &str) -> Cue {
        Cue {
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn cues_are_ordered_deduplicated_and_empties_dropped() {
        let tidy = tidy_cues(vec![
            cue(5000, 6000, "Later"),
            cue(1000, 2000, "Same"),
            cue(2040, 3000, "Same"),  // straight after: merged
            cue(3500, 4000, "Same"),  // after a real gap: its own cue
            cue(4000, 4500, "  "),    // empty
            cue(4600, 4600, "Blink"), // zero length
        ]);
        assert_eq!(
            tidy,
            vec![
                cue(1000, 3000, "Same"),
                cue(3500, 4000, "Same"),
                cue(5000, 6000, "Later")
            ]
        );
    }

    #[tokio::test]
    async fn picture_clock_uses_the_last_complete_video_record() {
        let work = WorkDir::new().unwrap();
        let clock = work.0.join("scan.crc");
        tokio::fs::write(
            &clock,
            "#tb 0: 1/1000\n0, 10000, 10300, 40, 184, 0x0\n0, 22000, 22040, 40, 184, 0x1\n0, 96000",
        )
        .await
        .unwrap();
        assert_eq!(scanned_picture_ms(&clock).await, Some(19_500));
    }

    #[test]
    fn picture_preview_flushes_only_the_observed_output_with_safe_args() {
        for codec in [ImageCodec::VobSub, ImageCodec::Dvb] {
            let args = preview_extract_args(
                "/movies/picture.mkv",
                &[
                    (2, ImageCodec::Pgs, "/scratch/2.sup".into()),
                    (3, codec, "/scratch/3.mkv".into()),
                ],
                Some(3),
            );
            media_core::launch::check(Tool::Ffmpeg, &args).unwrap();
            assert_eq!(
                args.iter().filter(|arg| *arg == "-flush_packets").count(),
                1
            );
            assert!(
                args.join(" ")
                    .ends_with("-f nut -flush_packets 1 -fs 2097152 /scratch/3.nut")
            );
        }
    }

    #[test]
    fn extraction_copies_streams_and_decodes_nothing() {
        let args = |index, codec, out: &str| output_args(index, codec, Path::new(out)).join(" ");
        assert_eq!(
            args(4, ImageCodec::Pgs, "/s/t.sup"),
            "-map 0:4 -c:s copy -f sup /s/t.sup"
        );
        assert_eq!(
            args(2, ImageCodec::VobSub, "/s/t.mkv"),
            "-map 0:2 -c:s copy -f matroska /s/t.mkv"
        );
        assert_eq!(
            args(5, ImageCodec::Dvb, "/s/t.mkv"),
            "-map 0:5 -c:s dvdsub -f matroska /s/t.mkv"
        );
    }

    #[test]
    fn codec_names_are_recognised() {
        assert_eq!(
            ImageCodec::from_name("hdmv_pgs_subtitle"),
            Some(ImageCodec::Pgs)
        );
        assert_eq!(
            ImageCodec::from_name("DVD_SUBTITLE"),
            Some(ImageCodec::VobSub)
        );
        assert_eq!(ImageCodec::from_name("dvb_subtitle"), Some(ImageCodec::Dvb));
        assert_eq!(ImageCodec::from_name("subrip"), None);
    }

    fn tools(tesseract: Option<&str>) -> OcrTools {
        OcrTools {
            ffmpeg_bin: "ffmpeg".into(),
            tesseract_bin: tesseract.map(str::to_string),
            threads: 2,
            background: None,
        }
    }

    #[tokio::test]
    async fn without_tesseract_the_answer_is_unavailable_not_a_panic() {
        let err = read_image_track(
            &tools(None),
            Path::new("/nope.mkv"),
            3,
            "hdmv_pgs_subtitle",
            Some("eng"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OcrError::Unavailable(_)), "{err}");
        assert!(err.to_string().starts_with("ocr_unavailable"));
        // A configured binary that does not exist is unavailable too.
        let err = read_image_track(
            &tools(Some("/nonexistent/tesseract")),
            Path::new("/nope.mkv"),
            3,
            "dvd_subtitle",
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OcrError::Unavailable(_)), "{err}");
    }

    #[tokio::test]
    async fn text_and_unknown_codecs_are_refused() {
        for codec in ["subrip", "ass", ""] {
            let err = read_image_track(
                &tools(Some("tesseract")),
                Path::new("/x.mkv"),
                1,
                codec,
                None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, OcrError::UnsupportedCodec(_)),
                "{codec}: {err}"
            );
        }
    }

    /// Stand-ins for the two programs: `ffmpeg` copies a prepared stream to its
    /// last argument, `tesseract` lists its packs or answers every page of its
    /// list file with that page's number, so the plumbing is checked without
    /// either tool installed.
    #[cfg(unix)]
    fn stub_tools(dir: &Path, stream: &[u8], langs: &str) -> OcrTools {
        use std::os::unix::fs::PermissionsExt;
        let src = dir.join("stream.bin");
        std::fs::write(&src, stream).unwrap();
        let ffmpeg = dir.join("ffmpeg-stub");
        std::fs::write(
            &ffmpeg,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do out=\"$a\"; done\ncp '{}' \"$out\"\n",
                src.display()
            ),
        )
        .unwrap();
        let tesseract = dir.join("tesseract-stub");
        std::fs::write(
            &tesseract,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"--list-langs\" ]; then printf 'List of available languages (2):\\n{langs}\\n'; exit 0; fi\n\
                 n=0\n\
                 while read -r page; do\n\
                   n=$((n+1))\n\
                   [ -s \"$page\" ] || exit 3\n\
                   name=$(basename \"$page\" .pgm)\n\
                   printf '5\\t%s\\t1\\t1\\t1\\t1\\t0\\t0\\t9\\t9\\t90\\t%s\\n' \"$n\" \"$name\" >> \"$2.tsv\"\n\
                   printf '5\\t%s\\t1\\t1\\t1\\t2\\t0\\t0\\t9\\t9\\t80\\t%s\\n' \"$n\" \"$4-$6\" >> \"$2.tsv\"\n\
                 done < \"$1\"\n"
            ),
        )
        .unwrap();
        for p in [&ffmpeg, &tesseract] {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        OcrTools {
            ffmpeg_bin: ffmpeg.to_string_lossy().into_owned(),
            tesseract_bin: Some(tesseract.to_string_lossy().into_owned()),
            threads: 2,
            background: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pgs_stream_goes_through_both_tools_and_keeps_its_times() {
        use crate::subs::pgs::testkit::{clear, show};
        let dir = tempfile::tempdir().unwrap();
        // Three pictures; the first and third are the same picture.
        let a = [1u8, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0];
        let b = [1u8, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0];
        let mut sup = show(90_000, &a, 4, 10, 10);
        sup.extend(clear(180_000));
        sup.extend(show(270_000, &b, 4, 10, 10));
        sup.extend(clear(360_000));
        sup.extend(show(450_000, &a, 4, 10, 10));
        sup.extend(clear(540_000));
        let tools = stub_tools(dir.path(), &sup, "eng\\nspa");
        let report = read_image_track_with(
            &tools,
            Path::new("/media/film.mkv"),
            3,
            "hdmv_pgs_subtitle",
            Some("spa"),
            &OcrOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!((report.pack.as_str(), report.fallback), ("spa", false));
        assert_eq!(
            (report.pictures, report.pages),
            (3, 2),
            "identical pictures share a page"
        );
        assert!((report.mean_confidence - 85.0).abs() < 0.01);
        let got: Vec<(u64, u64, &str)> = report
            .cues
            .iter()
            .map(|c| (c.start_ms, c.end_ms, c.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (1000, 2000, "p000000 6-spa"),
                (3000, 4000, "p000001 6-spa"),
                (5000, 6000, "p000000 6-spa"),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_non_latin_pack_fails_before_the_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let tools = stub_tools(dir.path(), b"", "eng\\nspa");
        let err = read_image_track(
            &tools,
            Path::new("/media/film.mkv"),
            3,
            "hdmv_pgs_subtitle",
            Some("jpn"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, OcrError::LanguageUnavailable { .. }), "{err}");
        // A Latin-script track falls back to English and says so.
        let report = read_image_track_with(
            &tools,
            Path::new("/media/film.mkv"),
            3,
            "hdmv_pgs_subtitle",
            Some("ger"),
            &OcrOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!((report.pack.as_str(), report.fallback), ("eng", true));
        assert!(report.cues.is_empty(), "an empty stream has no cues");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dvd_stream_goes_through_the_matroska_route() {
        use crate::subs::vobsub::testkit::{IDX, SpuSpec, mkv, spu};
        let dir = tempfile::tempdir().unwrap();
        let codes = [1u8, 1, 1, 1, 0, 1, 1, 1, 1, 0, 1, 1];
        let spec = SpuSpec {
            x: 100,
            y: 400,
            width: 4,
            codes: &codes,
            colors: [0, 1, 2, 3],
            alphas: [0, 15, 15, 15],
            forced: true,
            stop_date: None,
        };
        let file = mkv(IDX, &[(2500, Some(1500), spu(&spec))], false);
        let tools = stub_tools(dir.path(), &file, "eng");
        let report = read_image_track_with(
            &tools,
            Path::new("/media/dvd.mkv"),
            2,
            "dvd_subtitle",
            None,
            &OcrOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.forced, 1);
        assert_eq!(report.cues, vec![cue(2500, 4000, "p000000 6-eng")]);
    }
}
