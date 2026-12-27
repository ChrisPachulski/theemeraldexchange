//! Subtitle files that sit beside a video: finding them and reading them.
//!
//! [`discover`] is a cheap, read-only directory scan that pairs files with one
//! video by name; [`read`] turns one of them into cues without running ffmpeg
//! for the common formats (SubRip, WebVTT, ASS/SSA, MicroDVD, SAMI).
//!
//! # Layouts recognised
//!
//! ```text
//! Movie (2019).mkv
//! Movie (2019).srt                 same stem, no tags
//! Movie (2019).en.srt              language (ISO 639-1/2, BCP 47, or a name)
//! Movie (2019).eng.forced.srt      flags: forced / foreign, sdh / cc / hi
//! Movie (2019).es.sdh.ass
//! Movie (2019).pt-BR.vtt
//! Movie (2019).en.Commentary.srt   anything else becomes the title
//! Subs/English.srt                 per-movie folder (Subs, Sub, Subtitles)
//! Subs/2_English.srt               numbered rips
//! Subs/Movie (2019).en.srt
//! Subs/Show S01E02/3_Spanish.srt   per-episode folder named after the video
//! ```
//!
//! A file belongs to the video whose stem is the **longest** one it starts
//! with, so `Show S01E010.en.srt` and `Show S01E01E02.en.srt` are never taken
//! for `Show S01E01.mkv`. Untagged files directly inside `Subs/` are only
//! taken when the folder holds a single video.
//!
//! Not supported: subtitles with unrelated names in the video's own folder
//! (`English.srt` next to `Movie.mkv`), archives, and folders nested deeper
//! than `Subs/<video stem>/`.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use super::{Cue, lang, vtt};

/// Largest subtitle file [`read`] will load.
pub const MAX_FILE_BYTES: u64 = media_core::subtitles::MAX_SUBTITLE_BYTES as u64;
/// Directory entries examined per folder before giving up on it.
const MAX_DIR_ENTRIES: usize = 4000;
/// Frame rate assumed for a MicroDVD file that does not declare one.
const MICRODVD_DEFAULT_FPS: f64 = 23.976;

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "mpg", "mpeg", "wmv", "flv", "ogm",
];
use media_core::subtitle_prep::SUBTITLE_FOLDERS as SUB_DIRS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalKind {
    /// SubRip (`.srt`).
    Srt,
    /// Advanced SubStation / SubStation Alpha (`.ass`, `.ssa`).
    Ass,
    /// WebVTT (`.vtt`).
    Vtt,
    /// MicroDVD text (`.sub` with `{frame}{frame}` lines).
    MicroDvd,
    /// SAMI (`.smi`).
    Sami,
    /// A VobSub `.idx` + `.sub` image pair. Not readable here; reported so the
    /// image-subtitle path can take it. `file` names the `.idx`.
    VobSubPair,
}

/// One subtitle file that belongs to a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFile {
    /// Path relative to the video's directory, `/`-separated.
    pub file: String,
    /// ISO 639-2/B, as ffprobe reports stream languages.
    pub language: Option<String>,
    pub forced: bool,
    /// For the hearing impaired.
    pub sdh: bool,
    /// Whatever else the name says (`Commentary`, `Latin America`).
    pub title: Option<String>,
    pub kind: ExternalKind,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ExternalError {
    #[error("the path leaves the video's directory")]
    OutsideDirectory,
    #[error("subtitle file is larger than {MAX_FILE_BYTES} bytes")]
    TooLarge,
    #[error("image subtitles cannot be read as text")]
    ImageSubtitles,
    #[error("reading the file failed: {0}")]
    Io(String),
    #[error("no cues could be read from the file")]
    Unreadable,
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// Every subtitle file that belongs to `video`, in a stable order: files beside
/// the video first, then subfolders, each sorted by name. Touches only
/// directory listings (plus the first bytes of a bare `.sub` to tell MicroDVD
/// text from VobSub images). Never follows a link out of the video's folder.
pub fn discover(video: &Path) -> Vec<ExternalFile> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(root) = dir.canonicalize() else {
        return Vec::new();
    };
    let top = list(dir);
    let stems: Vec<String> = top
        .iter()
        .filter(|e| !e.is_dir && has_ext(&e.name, VIDEO_EXTS))
        .filter_map(|e| Path::new(&e.name).file_stem()?.to_str().map(str::to_string))
        .collect();
    let mut found = Vec::new();

    // Beside the video: the name must start with this video's stem.
    collect(
        dir,
        &root,
        "",
        &top,
        &stems,
        stem,
        Ownership::ByStem,
        &mut found,
    );

    for sub in top
        .iter()
        .filter(|e| e.is_dir && SUB_DIRS.contains(&e.name.to_lowercase().as_str()))
    {
        let sub_path = dir.join(&sub.name);
        let entries = list(&sub_path);
        // Files directly in Subs/: prefixed with the stem, or (when this is
        // the only video here) any subtitle file.
        let rule = if stems.len() <= 1 {
            Ownership::Any
        } else {
            Ownership::ByStem
        };
        collect(
            &sub_path, &root, &sub.name, &entries, &stems, stem, rule, &mut found,
        );
        // Subs/<video stem>/: everything in it.
        for ep in entries
            .iter()
            .filter(|e| e.is_dir && e.name.eq_ignore_ascii_case(stem))
        {
            let ep_path = sub_path.join(&ep.name);
            let rel = format!("{}/{}", sub.name, ep.name);
            collect(
                &ep_path,
                &root,
                &rel,
                &list(&ep_path),
                &stems,
                stem,
                Ownership::Any,
                &mut found,
            );
        }
    }
    found
}

struct Entry {
    name: String,
    is_dir: bool,
}

/// Sorted directory listing; names that are not UTF-8 are skipped.
fn list(dir: &Path) -> Vec<Entry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Entry> = rd
        .flatten()
        .take(MAX_DIR_ENTRIES)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            // Follows links: where they lead is checked in `inside`.
            let is_dir = std::fs::metadata(e.path()).ok()?.is_dir();
            Some(Entry { name, is_dir })
        })
        .collect();
    out.sort_by_key(|a| natural_key(&a.name));
    out
}

/// Sort key that orders `2_English` before `10_English`.
fn natural_key(name: &str) -> (u64, String) {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    let n = if digits.is_empty() {
        u64::MAX
    } else {
        digits.parse().unwrap_or(u64::MAX)
    };
    (n, name.to_lowercase())
}

fn has_ext(name: &str, exts: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.contains(&e.to_lowercase().as_str()))
}

/// Whether `path` really is a regular file inside `root` once links resolve.
fn inside(root: &Path, path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|p| p.starts_with(root) && p.is_file())
}

#[derive(Clone, Copy, PartialEq)]
enum Ownership {
    /// The name must start with the video's stem and no longer stem may claim it.
    ByStem,
    /// The folder is the video's own: every subtitle file in it counts, unless
    /// its name starts with a different video's stem.
    Any,
}

/// What follows the video's stem in a subtitle's name, when the file is this
/// video's: `Some(".en.forced")` for `Movie.en.forced.srt`.
fn suffix_for<'a>(base: &'a str, stem: &str, stems: &[String]) -> Option<&'a str> {
    let claims = |s: &str| -> bool {
        base.len() >= s.len()
            && base.is_char_boundary(s.len())
            && base[..s.len()].eq_ignore_ascii_case(s)
            && base[s.len()..]
                .chars()
                .next()
                .is_none_or(|c| matches!(c, '.' | '_' | '-' | ' ' | '[' | '('))
    };
    if !claims(stem) {
        return None;
    }
    // A longer stem that also matches owns the file (S01E01 vs S01E01E02).
    if stems.iter().any(|s| s.len() > stem.len() && claims(s)) {
        return None;
    }
    let suffix = &base[stem.len()..];
    // `Show S01E01-E02.en.srt` is a two-episode file, not episode one's, even
    // when no video of that exact name is here to claim it.
    let rest = suffix.trim_start_matches(['-', '_', ' ', '.']);
    let mut chars = rest.chars();
    let continues = match chars.next() {
        Some('e' | 'E') => chars.next().is_some_and(|c| c.is_ascii_digit()),
        Some(c) if c.is_ascii_digit() => suffix.starts_with('-'),
        _ => false,
    };
    (!continues).then_some(suffix)
}

#[allow(clippy::too_many_arguments)]
fn collect(
    dir: &Path,
    root: &Path,
    rel: &str,
    entries: &[Entry],
    stems: &[String],
    stem: &str,
    rule: Ownership,
    out: &mut Vec<ExternalFile>,
) {
    let names: HashSet<String> = entries.iter().map(|e| e.name.to_lowercase()).collect();
    for e in entries.iter().filter(|e| !e.is_dir) {
        let p = Path::new(&e.name);
        let (Some(base), Some(ext)) = (
            p.file_stem().and_then(|s| s.to_str()),
            p.extension().and_then(|x| x.to_str()),
        ) else {
            continue;
        };
        let ext = ext.to_lowercase();
        let tags = match (rule, suffix_for(base, stem, stems)) {
            (_, Some(suffix)) => suffix,
            (Ownership::ByStem, None) => continue,
            (Ownership::Any, None) => {
                // Another video's file that happens to share the folder.
                if stems
                    .iter()
                    .any(|s| !s.eq_ignore_ascii_case(stem) && suffix_for(base, s, &[]).is_some())
                {
                    continue;
                }
                base
            }
        };
        let path = dir.join(&e.name);
        let kind = match ext.as_str() {
            "srt" => ExternalKind::Srt,
            "ass" | "ssa" => ExternalKind::Ass,
            "vtt" => ExternalKind::Vtt,
            "smi" | "sami" => ExternalKind::Sami,
            // The .idx stands for the pair; a lone .idx is useless.
            "idx" if names.contains(&format!("{}.sub", base.to_lowercase())) => {
                ExternalKind::VobSubPair
            }
            "sub" if names.contains(&format!("{}.idx", base.to_lowercase())) => continue,
            "sub" if looks_like_microdvd(&path) => ExternalKind::MicroDvd,
            _ => continue,
        };
        if !inside(root, &path) {
            continue;
        }
        let (language, forced, sdh, title) = parse_tags(tags);
        out.push(ExternalFile {
            file: if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{rel}/{}", e.name)
            },
            language: language.map(str::to_string),
            forced,
            sdh,
            title,
            kind,
        });
    }
}

/// MicroDVD text starts `{123}{456}`; a VobSub `.sub` is an MPEG stream.
fn looks_like_microdvd(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 64];
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let n = f.read(&mut head).unwrap_or(0);
    let text = String::from_utf8_lossy(&head[..n]);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with('{') && text[1..].chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// Read language, flags and title out of the part of a name after the stem
/// (`.eng.forced`, `2_English`, ` - Spanish (Latin America) [SDH]`).
fn parse_tags(tags: &str) -> (Option<&'static str>, bool, bool, Option<String>) {
    // Split on dots and brackets first so `pt-BR` and `zh-Hans` stay whole.
    let coarse: Vec<&str> = tags
        .split(['.', '_', ' ', '(', ')', '[', ']', ','])
        .filter(|t| !t.is_empty() && *t != "-")
        .collect();
    let has_language = |skip: usize| {
        coarse
            .iter()
            .enumerate()
            .any(|(i, t)| i != skip && lang::to_iso639_2b(t).is_some())
    };
    let (mut language, mut forced, mut sdh) = (None, false, false);
    let mut title: Vec<&str> = Vec::new();
    for (i, tok) in coarse.iter().enumerate() {
        let low = tok.to_lowercase();
        match low.as_str() {
            "forced" | "foreign" => forced = true,
            "sdh" | "cc" | "hearing" | "impaired" => sdh = true,
            // `hi` is "hearing impaired" beside a language, Hindi alone.
            "hi" if has_language(i) => sdh = true,
            "default" | "full" | "subs" | "sub" | "subtitles" => {}
            // The track number of a numbered rip.
            _ if i == 0 && low.chars().all(|c| c.is_ascii_digit()) => {}
            _ => match lang::to_iso639_2b(tok) {
                Some(l) if language.is_none() => language = Some(l),
                _ => title.push(tok),
            },
        }
    }
    let title = title.join(" ");
    let title = title.trim_matches(['-', ' ']).to_string();
    (language, forced, sdh, (!title.is_empty()).then_some(title))
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// Read one discovered file into cues on its own timeline: decoded whatever
/// its encoding, markup reduced to what WebVTT allows, positional duplicates
/// merged, adverts and uploader credits removed, sorted by start time.
///
/// No process is started. A dialect these readers do not know stays unread: the
/// file came with the video, and ffmpeg opens a text file as whatever it claims
/// to be, a list of other files or addresses included.
pub async fn read(video_dir: &Path, f: &ExternalFile) -> Result<Vec<Cue>, ExternalError> {
    if f.kind == ExternalKind::VobSubPair {
        return Err(ExternalError::ImageSubtitles);
    }
    let path = confined(video_dir, &f.file)?;
    let io = |e: std::io::Error| ExternalError::Io(e.to_string());
    if std::fs::metadata(&path).map_err(io)?.len() > MAX_FILE_BYTES {
        return Err(ExternalError::TooLarge);
    }
    let bytes = tokio::fs::read(&path).await.map_err(io)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ExternalError::TooLarge);
    }
    // Off the async workers, and a parser that panics on a strange file costs
    // that file, not the whole preparation.
    let kind = f.kind;
    let cues = tokio::task::spawn_blocking(move || {
        let text = decode_text(&bytes);
        match kind {
            ExternalKind::Srt => parse_srt(&text),
            ExternalKind::Vtt => vtt::parse(&text),
            ExternalKind::Ass => parse_ass(&text),
            ExternalKind::MicroDvd => parse_microdvd(&text),
            ExternalKind::Sami => parse_sami(&text),
            ExternalKind::VobSubPair => Vec::new(),
        }
    })
    .await
    .map_err(|_| ExternalError::Unreadable)?;
    if cues.is_empty() {
        return Err(ExternalError::Unreadable);
    }
    Ok(tidy(cues))
}

/// Resolve `rel` under `video_dir`, refusing anything that is not a plain
/// relative path or that resolves (through links) outside the directory.
fn confined(video_dir: &Path, rel: &str) -> Result<PathBuf, ExternalError> {
    let rel_path = Path::new(rel);
    if rel.is_empty()
        || !rel_path
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(ExternalError::OutsideDirectory);
    }
    let root = video_dir
        .canonicalize()
        .map_err(|e| ExternalError::Io(e.to_string()))?;
    let path = root
        .join(rel_path)
        .canonicalize()
        .map_err(|e| ExternalError::Io(e.to_string()))?;
    if !path.starts_with(&root) || !path.is_file() {
        return Err(ExternalError::OutsideDirectory);
    }
    Ok(path)
}

// -- Text encodings ---------------------------------------------------------

/// Windows-1250 for bytes 0x80..=0xFF.
const CP1250: [u16; 128] = [
    0x20AC, 0xFFFD, 0x201A, 0xFFFD, 0x201E, 0x2026, 0x2020, 0x2021, 0xFFFD, 0x2030, 0x0160, 0x2039,
    0x015A, 0x0164, 0x017D, 0x0179, 0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0xFFFD, 0x2122, 0x0161, 0x203A, 0x015B, 0x0165, 0x017E, 0x017A, 0x00A0, 0x02C7, 0x02D8, 0x0141,
    0x00A4, 0x0104, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x015E, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x017B,
    0x00B0, 0x00B1, 0x02DB, 0x0142, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x0105, 0x015F, 0x00BB,
    0x013D, 0x02DD, 0x013E, 0x017C, 0x0154, 0x00C1, 0x00C2, 0x0102, 0x00C4, 0x0139, 0x0106, 0x00C7,
    0x010C, 0x00C9, 0x0118, 0x00CB, 0x011A, 0x00CD, 0x00CE, 0x010E, 0x0110, 0x0143, 0x0147, 0x00D3,
    0x00D4, 0x0150, 0x00D6, 0x00D7, 0x0158, 0x016E, 0x00DA, 0x0170, 0x00DC, 0x00DD, 0x0162, 0x00DF,
    0x0155, 0x00E1, 0x00E2, 0x0103, 0x00E4, 0x013A, 0x0107, 0x00E7, 0x010D, 0x00E9, 0x0119, 0x00EB,
    0x011B, 0x00ED, 0x00EE, 0x010F, 0x0111, 0x0144, 0x0148, 0x00F3, 0x00F4, 0x0151, 0x00F6, 0x00F7,
    0x0159, 0x016F, 0x00FA, 0x0171, 0x00FC, 0x00FD, 0x0163, 0x02D9,
];
/// Windows-1251 for bytes 0x80..=0xBF; 0xC0..=0xFF are U+0410..=U+044F.
const CP1251_LOW: [u16; 64] = [
    0x0402, 0x0403, 0x201A, 0x0453, 0x201E, 0x2026, 0x2020, 0x2021, 0x20AC, 0x2030, 0x0409, 0x2039,
    0x040A, 0x040C, 0x040B, 0x040F, 0x0452, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0xFFFD, 0x2122, 0x0459, 0x203A, 0x045A, 0x045C, 0x045B, 0x045F, 0x00A0, 0x040E, 0x045E, 0x0408,
    0x00A4, 0x0490, 0x00A6, 0x00A7, 0x0401, 0x00A9, 0x0404, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x0407,
    0x00B0, 0x00B1, 0x0406, 0x0456, 0x0491, 0x00B5, 0x00B6, 0x00B7, 0x0451, 0x2116, 0x0454, 0x00BB,
    0x0458, 0x0405, 0x0455, 0x0457,
];
/// Windows-1252 for bytes 0x80..=0x9F; the rest is Latin-1. The five bytes
/// Windows leaves undefined keep their Latin-1 (C1 control) value.
const CP1252_C1: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    /// Also covers ISO 8859-1, which it extends.
    Windows1252,
    Windows1250,
    Windows1251,
}

fn decode_single(bytes: &[u8], cs: Charset) -> String {
    bytes
        .iter()
        .map(|&b| {
            let cp = match (cs, b) {
                (_, 0..=0x7F) => b as u32,
                (Charset::Windows1250, _) => CP1250[(b - 0x80) as usize] as u32,
                (Charset::Windows1251, 0x80..=0xBF) => CP1251_LOW[(b - 0x80) as usize] as u32,
                (Charset::Windows1251, _) => 0x0410 + (b - 0xC0) as u32,
                (_, 0x80..=0x9F) => CP1252_C1[(b - 0x80) as usize] as u32,
                _ => b as u32,
            };
            char::from_u32(cp).unwrap_or('\u{fffd}')
        })
        .collect()
}

/// Words frequent in subtitles whose spelling uses a letter that Windows-1250
/// and Windows-1252 encode with the same byte as *different* letters. Decoding
/// the file both ways and counting which reading produces real words decides
/// between the two.
const WORDS_1250: &[&str] = &[
    // Polish
    "się",
    "że",
    "jeśli",
    "też",
    "już",
    "może",
    "coś",
    "ktoś",
    "są",
    "będzie",
    "było",
    "był",
    "była",
    "dziękuję",
    "proszę",
    "więc",
    "mną",
    "ją",
    "cię",
    "mogę",
    "muszę",
    "chcę",
    "właśnie",
    "został",
    "miał",
    "żeby",
    "także",
    "później",
    "słuchaj",
    "wszystko",
    "dzięki",
    "mój",
    "był",
    "tę",
    "ale",
    "ją",
    "cześć",
    "bardzo",
    "będę",
    "robić",
    "wiedzieć",
    "powiedzieć",
    "mówić",
    // Czech and Slovak
    "ně",
    "mě",
    "tě",
    "něco",
    "někdo",
    "proč",
    "při",
    "před",
    "přes",
    "teď",
    "řekl",
    "věc",
    "dobře",
    "může",
    "můžu",
    "můj",
    "domů",
    "člověk",
    "čas",
    "ještě",
    "děkuju",
    "děkuji",
    "tři",
    "něj",
    "svůj",
    "tvůj",
    "řekni",
    "příliš",
    "později",
    "třeba",
    "opravdu",
    "prečo",
    "ďakujem",
    "človek",
    "ešte",
    "teraz",
    "pořád",
    "počkej",
    "věřím",
    "vědět",
    "udělat",
    "říct",
    "čekat",
    // Hungarian
    "ő",
    "ők",
    "őt",
    "nő",
    "idő",
    "erő",
    "első",
    "előtt",
    "kettő",
    "jövő",
    "főnök",
    "őket",
    "tűz",
    "egyszerű",
    "gyönyörű",
    "tűnik",
    "bűn",
    "ön",
    "őrült",
    "különös",
    "először",
    "szörnyű",
    // Romanian (cedilla forms, as Windows-1250 has them)
    "şi",
    "că",
    "să",
    "ţi",
    "aşa",
    "mă",
    "eşti",
    "fără",
    "până",
    "după",
    "ăsta",
    "ştiu",
    "puţin",
    "aţi",
    "vă",
    "bună",
    "acum",
    "trebuie",
    "foarte",
    "mulţumesc",
    "ştii",
    "aştept",
    "faţă",
    // Croatian, Bosnian, Serbian (Latin), Slovenian
    "što",
    "će",
    "ću",
    "ćeš",
    "neće",
    "reći",
    "već",
    "znači",
    "čovjek",
    "čekaj",
    "također",
    "između",
    "noć",
    "moći",
    "hoću",
    "hoćeš",
    "večeras",
    "točno",
    "tačno",
    "riječ",
    "kuću",
    "čuo",
    "će",
    "ćemo",
    "doći",
    "naći",
    "kuća",
    "sreća",
    "čemu",
    "česa",
    "več",
    "če",
];
const WORDS_1252: &[&str] = &[
    // French
    "à",
    "où",
    "là",
    "voilà",
    "déjà",
    "très",
    "après",
    "père",
    "mère",
    "frère",
    "être",
    "êtes",
    "même",
    "tête",
    "prêt",
    "arrête",
    "fête",
    "près",
    "dès",
    "problème",
    "première",
    "dernière",
    "derrière",
    "sûr",
    "cœur",
    "sœur",
    "chère",
    "espère",
    "peut-être",
    "bientôt",
    "plutôt",
    "côté",
    "drôle",
    "rêve",
    "forêt",
    "fenêtre",
    "honnête",
    "enquête",
    "ça",
    "français",
    // Spanish
    "señor",
    "señora",
    "señorita",
    "años",
    "año",
    "niño",
    "niña",
    "niños",
    "mañana",
    "español",
    "pequeño",
    "pequeña",
    "compañero",
    "sueño",
    "dueño",
    "baño",
    "daño",
    "extraño",
    "cumpleaños",
    "españa",
    "¿qué",
    "¿por",
    "¿cómo",
    "¿dónde",
    "¿quién",
    "¿no",
    "¿y",
    "¿es",
    "¿te",
    "¿me",
    "¡no",
    "¡qué",
    "¡oh",
    "¡vamos",
    "¡dios",
    "¿cuándo",
    "¿está",
    "¿estás",
    "¿lo",
    "¿en",
    // Portuguese
    "não",
    "são",
    "então",
    "mãe",
    "irmão",
    "irmã",
    "mão",
    "estão",
    "você",
    "vocês",
    "três",
    "às",
    "coração",
    "razão",
    "atenção",
    "questão",
    "situação",
    "amanhã",
    "pão",
    "cão",
    "milhões",
    "põe",
    "vão",
    "dão",
    "está",
    "também",
    "ninguém",
    "português",
    "ele",
    "ela",
    // Italian
    "è",
    "più",
    "così",
    "però",
    "già",
    "può",
    "sì",
    "lì",
    "città",
    "verità",
    "papà",
    "farò",
    "sarà",
    "giù",
    "cioè",
    "caffè",
    "perché",
    "né",
    "sarò",
    "andrò",
    "dirò",
    "avrò",
    "metà",
    // Danish, Norwegian, Swedish, Icelandic
    "på",
    "så",
    "å",
    "når",
    "får",
    "går",
    "også",
    "være",
    "før",
    "først",
    "større",
    "gjøre",
    "gøre",
    "hør",
    "kør",
    "død",
    "høre",
    "prøve",
    "været",
    "måske",
    "måtte",
    "både",
    "från",
    "också",
    "två",
    "få",
    "gå",
    "nå",
    "år",
    "nær",
    "ær",
    "það",
    "þú",
    "ég",
    "við",
];
const WORDS_1251: &[&str] = &[
    "что",
    "не",
    "это",
    "на",
    "ты",
    "он",
    "да",
    "нет",
    "как",
    "мне",
    "меня",
    "там",
    "вы",
    "мы",
    "его",
    "она",
    "все",
    "так",
    "но",
    "за",
    "по",
    "из",
    "от",
    "же",
    "бы",
    "если",
    "тебя",
    "вот",
    "що",
    "це",
    "як",
    "та",
    "він",
    "вона",
    "ні",
    "так",
    "але",
    "мене",
    "тебе",
    "було",
    "ще",
    "не",
    "да",
    "какво",
    "това",
    "той",
    "тя",
    "има",
    "няма",
    "как",
    "защо",
    "добре",
    "със",
    "је",
    "да",
    "не",
    "што",
    "шта",
    "сам",
    "си",
    "ми",
    "ти",
    "он",
    "за",
    "се",
    "то",
];

fn word_hits(text: &str, list: &[&str]) -> usize {
    let set: HashSet<&str> = list.iter().copied().collect();
    text.to_lowercase()
        .split(|c: char| !(c.is_alphabetic() || c == '¿' || c == '¡' || c == '-'))
        .filter(|w| !w.is_ascii() && set.contains(w))
        .count()
}

/// Decide a file's encoding from its bytes: a byte-order mark, then UTF-16
/// without a mark (NUL bytes in every other position), then valid UTF-8, then
/// one of the Windows single-byte pages by which reading yields real words.
fn detect_charset(bytes: &[u8]) -> Charset {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Charset::Utf8;
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return Charset::Utf16Le;
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return Charset::Utf16Be;
    }
    let sample = &bytes[..bytes.len().min(4096)];
    if sample.len() >= 8 {
        let nul = |parity: usize| {
            sample
                .iter()
                .enumerate()
                .filter(|(i, b)| i % 2 == parity && **b == 0)
                .count()
        };
        let half = sample.len() / 2;
        if nul(1) * 10 >= half * 6 && nul(0) * 10 < half {
            return Charset::Utf16Le;
        }
        if nul(0) * 10 >= half * 6 && nul(1) * 10 < half {
            return Charset::Utf16Be;
        }
    }
    if std::str::from_utf8(bytes).is_ok() {
        return Charset::Utf8;
    }
    // Cyrillic text is almost all bytes 0xC0..; Latin text mostly ASCII.
    let high = bytes.iter().filter(|b| **b >= 0xC0).count();
    let ascii = bytes.iter().filter(|b| b.is_ascii_alphabetic()).count();
    if high > ascii && word_hits(&decode_single(bytes, Charset::Windows1251), WORDS_1251) > 0 {
        return Charset::Windows1251;
    }
    let central = word_hits(&decode_single(bytes, Charset::Windows1250), WORDS_1250);
    let western = word_hits(&decode_single(bytes, Charset::Windows1252), WORDS_1252);
    if central > western {
        Charset::Windows1250
    } else {
        Charset::Windows1252
    }
}

/// Decode a subtitle file's bytes to text, whatever it was saved as.
fn decode_text(bytes: &[u8]) -> String {
    let utf16 = |le: bool| {
        let body = if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
            &bytes[2..]
        } else {
            bytes
        };
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|p| {
                if le {
                    u16::from_le_bytes([p[0], p[1]])
                } else {
                    u16::from_be_bytes([p[0], p[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    };
    let text = match detect_charset(bytes) {
        Charset::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Charset::Utf16Le => utf16(true),
        Charset::Utf16Be => utf16(false),
        cs => decode_single(bytes, cs),
    };
    text.trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "")
}

// -- Formats ----------------------------------------------------------------

/// A SubRip-style timestamp, tolerant of what turns up in the wild:
/// `00:01:02,345`, `0:01:02.34`, `01:02,345`, `00:01:02:345`, `00:01:02`.
fn parse_time(s: &str) -> Option<u64> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let (clock, frac) = match s.rsplit_once([',', '.']) {
        Some((c, f)) => (c.to_string(), f.to_string()),
        None => {
            // `hh:mm:ss:mmm`
            let parts: Vec<&str> = s.split(':').collect();
            if parts.len() == 4 {
                (parts[..3].join(":"), parts[3].to_string())
            } else {
                (s.clone(), "0".to_string())
            }
        }
    };
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac = &frac[..frac.len().min(3)];
    let mut ms: u64 = frac.parse().ok()?;
    for _ in frac.len()..3 {
        ms *= 10;
    }
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut secs = 0u64;
    for p in parts {
        if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        secs = secs * 60 + p.parse::<u64>().ok()?;
    }
    Some(secs * 1000 + ms)
}

/// `start --> end [position…]` on one line.
fn parse_timing_line(line: &str) -> Option<(u64, u64)> {
    let (a, b) = line.split_once("-->")?;
    let start = parse_time(a)?;
    // Anything after the end time (`X1:… Y1:…`, cue settings) is ignored.
    let b = b.trim_start();
    let end_len = b
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, ':' | ',' | '.')))
        .unwrap_or(b.len());
    Some((start, parse_time(&b[..end_len])?))
}

/// SubRip, read line by line rather than block by block so that files with
/// missing blank lines, missing counters, blank lines inside a cue, or stray
/// text before the first cue still parse.
fn parse_srt(text: &str) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut open: Option<(u64, u64, Vec<&str>)> = None;
    let mut after_blank = true;
    let close = |open: &mut Option<(u64, u64, Vec<&str>)>, cues: &mut Vec<Cue>| {
        if let Some((start_ms, end_ms, lines)) = open.take() {
            let text = clean_markup(&lines.join("\n"));
            if end_ms > start_ms && !text.is_empty() {
                cues.push(Cue {
                    start_ms,
                    end_ms,
                    text,
                });
            }
        }
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((start, end)) = parse_timing_line(trimmed) {
            // The counter line above belongs to this cue, not the last one's text.
            if let Some((_, _, lines)) = open.as_mut()
                && lines.last().is_some_and(|l| {
                    l.bytes().all(|b| b.is_ascii_digit()) && (after_blank || lines.len() > 1)
                })
            {
                lines.pop();
            }
            close(&mut open, &mut cues);
            open = Some((start, end, Vec::new()));
            after_blank = false;
        } else if trimmed.is_empty() {
            after_blank = true;
        } else if let Some((_, _, lines)) = open.as_mut() {
            // A counter is only a counter straight after a blank line; track it
            // so a spoken number ("1984") directly under dialogue survives.
            let counter = trimmed.bytes().all(|b| b.is_ascii_digit());
            lines.push(trimmed);
            after_blank = after_blank && counter;
        }
    }
    close(&mut open, &mut cues);
    cues
}

/// Reduce subtitle markup to what a WebVTT cue may carry: `<i>`, `<b>`, `<u>`
/// stay; `<font …>` and unknown tags go; ASS override blocks (`{\an8}`) go;
/// a stray `<`, `>` or `&` becomes an entity. Lines are trimmed and empty
/// lines dropped.
fn clean_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        match c {
            '{' if rest[1..].starts_with('\\') || looks_like_brace_tag(rest) => {
                match rest.find('}') {
                    Some(end) => rest = &rest[end + 1..],
                    None => rest = "",
                }
                continue;
            }
            '<' => {
                if let Some(end) = find_within(rest, '>', MAX_TAG_BYTES) {
                    let tag = rest[1..end].trim().to_lowercase();
                    let name = tag.trim_start_matches('/');
                    if matches!(name, "i" | "b" | "u") {
                        out.push_str(&format!(
                            "<{}{name}>",
                            if tag.starts_with('/') { "/" } else { "" }
                        ));
                        rest = &rest[end + 1..];
                        continue;
                    }
                    let known = name.split([' ', '=']).next().is_some_and(|n| {
                        matches!(
                            n,
                            "font"
                                | "c"
                                | "v"
                                | "ruby"
                                | "rt"
                                | "span"
                                | "br"
                                | "s"
                                | "em"
                                | "strong"
                        )
                    });
                    if known {
                        if name.starts_with("br") {
                            out.push('\n');
                        }
                        rest = &rest[end + 1..];
                        continue;
                    }
                }
                out.push_str("&lt;");
            }
            '>' => out.push_str("&gt;"),
            '&' => {
                let entity = ["&amp;", "&lt;", "&gt;", "&nbsp;", "&lrm;", "&rlm;"]
                    .iter()
                    .any(|e| rest.starts_with(e));
                out.push_str(if entity { "&" } else { "&amp;" });
            }
            _ => out.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
    balance_tags(
        &out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !vtt::plain_text(l).trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Longest `<…>` taken for a tag. A bound keeps a file of nothing but `<`
/// linear to read.
const MAX_TAG_BYTES: usize = 512;

/// `text.find(needle)`, looking no further than byte `limit`.
fn find_within(text: &str, needle: char, limit: usize) -> Option<usize> {
    // Let str::find scan the bounded prefix directly. The limit is on
    // the delimiter's starting byte, including when that delimiter is
    // the last character. Never split a code point at the far edge.
    let end = text.floor_char_boundary(limit.saturating_add(needle.len_utf8()));
    text[..end].find(needle)
}

/// `{y:i}` (MicroDVD) and `{i}`-style one-letter tags.
fn looks_like_brace_tag(rest: &str) -> bool {
    let Some(end) = find_within(rest, '}', 13) else {
        return false;
    };
    let inner = &rest[1..end];
    (inner.len() <= 2 || inner.as_bytes().get(1) == Some(&b':'))
        && inner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '/')
}

/// Close what was left open and drop a closer with no opener, so one cue's
/// italics never leak into the next.
fn balance_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut open: Vec<char> = Vec::new();
    let mut rest = text;
    // Copy text between tags in one operation. Constructing six strings
    // per ordinary character dominated large subtitle imports.
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let tag = match rest.as_bytes() {
            [b'<', name @ (b'i' | b'b' | b'u'), b'>', ..] => Some((char::from(*name), true, 3)),
            [b'<', b'/', name @ (b'i' | b'b' | b'u'), b'>', ..] => {
                Some((char::from(*name), false, 4))
            }
            _ => None,
        };
        match tag {
            Some((t, true, n)) => {
                if !open.contains(&t) {
                    open.push(t);
                    out.push_str(&rest[..n]);
                }
                rest = &rest[n..];
            }
            Some((t, false, n)) => {
                if let Some(pos) = open.iter().rposition(|o| *o == t) {
                    // Close anything opened inside it first.
                    for inner in open.drain(pos..).rev() {
                        out.push_str(&format!("</{inner}>"));
                    }
                }
                rest = &rest[n..];
            }
            None => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    for t in open.into_iter().rev() {
        out.push_str(&format!("</{t}>"));
    }
    out
}

/// ASS / SSA: `Dialogue:` lines of the `[Events]` section, read with the
/// section's own `Format:` line. Override blocks are removed, `{\i1}` becomes
/// `<i>`, and anything drawn in `\p` mode (vector shapes, not words) is dropped.
fn parse_ass(text: &str) -> Vec<Cue> {
    let mut fields: Vec<String> = Vec::new();
    let mut cues = Vec::new();
    let mut in_events = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(f) = strip_prefix_ci(line, "format:") {
            fields = f.split(',').map(|s| s.trim().to_lowercase()).collect();
            continue;
        }
        let Some(body) = strip_prefix_ci(line, "dialogue:") else {
            continue;
        };
        // Without a Format line: ASS v4+ order, ten fields, text last.
        let n = if fields.is_empty() { 10 } else { fields.len() };
        let parts: Vec<&str> = body.splitn(n, ',').collect();
        if parts.len() < n {
            continue;
        }
        let idx =
            |name: &str, default: usize| fields.iter().position(|f| f == name).unwrap_or(default);
        let (Some(start_ms), Some(end_ms)) = (
            parts.get(idx("start", 1)).and_then(|t| parse_time(t)),
            parts.get(idx("end", 2)).and_then(|t| parse_time(t)),
        ) else {
            continue;
        };
        let Some(raw) = parts.get(idx("text", n - 1)) else {
            continue;
        };
        let text = clean_markup(&ass_text(raw));
        if end_ms > start_ms && !text.is_empty() {
            cues.push(Cue {
                start_ms,
                end_ms,
                text,
            });
        }
    }
    cues
}

fn strip_prefix_ci<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    (line.len() >= prefix.len()
        && line.is_char_boundary(prefix.len())
        && line[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &line[prefix.len()..])
}

/// An ASS event's text with overrides applied or removed.
fn ass_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut drawing = false;
    let mut italic = false;
    let mut rest = raw;
    while let Some(c) = rest.chars().next() {
        if c == '{' {
            let Some(end) = rest.find('}') else {
                break;
            };
            for tag in rest[1..end].split('\\').map(str::trim) {
                // `\p1` (any non-zero scale) starts vector drawing, `\p0` ends
                // it. `\pos`, `\pbo` are different tags.
                if let Some(scale) = tag.strip_prefix('p')
                    && !scale.is_empty()
                    && scale.bytes().all(|b| b.is_ascii_digit())
                {
                    drawing = !scale.trim_start_matches('0').is_empty();
                }
                match tag {
                    "i1" if !italic => {
                        italic = true;
                        out.push_str("<i>");
                    }
                    "i0" | "i" | "r" if italic => {
                        italic = false;
                        out.push_str("</i>");
                    }
                    _ => {}
                }
            }
            rest = &rest[end + 1..];
            continue;
        }
        if c == '\\' {
            match rest[1..].chars().next() {
                Some('N' | 'n') => {
                    if !drawing {
                        out.push('\n');
                    }
                    rest = &rest[2..];
                    continue;
                }
                Some('h') => {
                    if !drawing {
                        out.push(' ');
                    }
                    rest = &rest[2..];
                    continue;
                }
                _ => {}
            }
        }
        if !drawing {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    if italic {
        out.push_str("</i>");
    }
    out
}

/// MicroDVD: `{start frame}{end frame}text|second line`. The frame rate is the
/// file's own `{1}{1}23.976` declaration when present, else 23.976; a wrong
/// guess is a constant time scale, which the sync check downstream corrects.
fn parse_microdvd(text: &str) -> Vec<Cue> {
    let mut fps = MICRODVD_DEFAULT_FPS;
    let mut cues = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix('{') else {
            continue;
        };
        let Some((a, rest)) = rest.split_once("}{") else {
            continue;
        };
        let Some((b, body)) = rest.split_once('}') else {
            continue;
        };
        let (Ok(a), Ok(b)) = (a.trim().parse::<u64>(), b.trim().parse::<u64>()) else {
            continue;
        };
        if cues.is_empty()
            && a <= 1
            && b <= 1
            && let Ok(declared) = body.trim().replace(',', ".").parse::<f64>()
            && (10.0..=120.0).contains(&declared)
        {
            fps = declared;
            continue;
        }
        let ms = |frame: u64| (frame as f64 * 1000.0 / fps).round() as u64;
        let text = clean_markup(&body.replace('|', "\n"));
        if b > a && !text.is_empty() {
            cues.push(Cue {
                start_ms: ms(a),
                end_ms: ms(b),
                text,
            });
        }
    }
    cues
}

/// SAMI: `<SYNC Start=ms>` blocks; each shows until the next one, and a block
/// holding only `&nbsp;` clears the screen. When a file carries several
/// language classes, the first class seen is the one read.
fn parse_sami(text: &str) -> Vec<Cue> {
    // ASCII only: full lowercasing can change a letter's length (`İ`), and
    // the offsets found here index the original.
    let lower = text.to_ascii_lowercase();
    let mut blocks: Vec<(u64, String)> = Vec::new();
    let mut class: Option<String> = None;
    let mut at = 0;
    while let Some(pos) = lower[at..].find("<sync") {
        let tag_start = at + pos;
        let Some(tag_len) = lower[tag_start..].find('>') else {
            break;
        };
        let tag = &lower[tag_start..tag_start + tag_len];
        let body_start = tag_start + tag_len + 1;
        let body_end = lower[body_start..]
            .find("<sync")
            .or_else(|| lower[body_start..].find("</body"))
            .map_or(text.len(), |p| body_start + p);
        at = body_end;
        let start: Option<u64> = tag
            .split("start")
            .nth(1)
            .map(|s| s.trim_start_matches([' ', '=', '"', '\'']))
            .and_then(|s| {
                s.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            });
        let Some(start) = start else {
            continue;
        };
        let body = &text[body_start..body_end];
        // Keep one language class.
        let this_class = body.to_lowercase().split("class").nth(1).map(|s| {
            s.trim_start_matches([' ', '=', '"', '\''])
                .chars()
                .take_while(|c| c.is_alphanumeric())
                .collect::<String>()
        });
        if let Some(c) = &this_class {
            if class.is_none() {
                class = Some(c.clone());
            }
            if class.as_ref() != Some(c) {
                continue;
            }
        }
        let mut plain = String::new();
        let mut rest = body;
        while let Some(c) = rest.chars().next() {
            if c == '<' {
                let end = rest.find('>').map_or(rest.len(), |e| e + 1);
                let tag = rest[..end].to_lowercase();
                if tag.starts_with("<br") {
                    plain.push('\n');
                } else if matches!(tag.as_str(), "<i>" | "</i>" | "<b>" | "</b>") {
                    plain.push_str(&tag);
                }
                rest = &rest[end..];
            } else {
                plain.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
        let plain = plain.replace("&nbsp;", " ").replace(['\r', '\t'], " ");
        let plain: Vec<&str> = plain
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        blocks.push((start, clean_markup(&plain.join("\n"))));
    }
    let mut cues = Vec::new();
    for (i, (start, text)) in blocks.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        // Shown until the next block; the last one gets four seconds.
        let end = blocks.get(i + 1).map_or(start + 4000, |n| n.0);
        if end > *start {
            cues.push(Cue {
                start_ms: *start,
                end_ms: end.min(start + 10_000),
                text: text.clone(),
            });
        }
    }
    cues
}

// -- After parsing ----------------------------------------------------------

/// Sort, merge duplicates, and remove adverts.
fn tidy(mut cues: Vec<Cue>) -> Vec<Cue> {
    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
    strip_ads(merge_duplicates(cues))
}

/// The same line shown twice at once or back to back is one line: typesetters
/// layer a line for an outline effect, and some converters emit one cue per
/// frame of a fade. Cues with the same text that overlap or touch (within
/// 80 ms) become one cue spanning both.
fn merge_duplicates(cues: Vec<Cue>) -> Vec<Cue> {
    let key = |c: &Cue| {
        vtt::plain_text(&c.text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let mut out: Vec<Cue> = Vec::with_capacity(cues.len());
    let mut keys: Vec<String> = Vec::with_capacity(cues.len());
    for c in cues {
        let k = key(&c);
        // Look back over everything still on screen when this one starts.
        let twin = (0..out.len())
            .rev()
            .take_while(|i| out[*i].start_ms + 60_000 > c.start_ms)
            .find(|i| keys[*i] == k && c.start_ms <= out[*i].end_ms + 80);
        match twin {
            Some(i) => out[i].end_ms = out[i].end_ms.max(c.end_ms),
            None => {
                out.push(c);
                keys.push(k);
            }
        }
    }
    out
}

/// Drop advert and uploader-credit cues, by the rules media-core applies to
/// downloaded subtitles ([`media_core::subtitles::strip_ads`]): the cues are
/// handed to it as a numbered SubRip document and the numbers that come back
/// are the ones kept.
fn strip_ads(cues: Vec<Cue>) -> Vec<Cue> {
    let srt: String = cues
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let text: Vec<&str> = c.text.lines().filter(|l| !l.trim().is_empty()).collect();
            format!("{i}\n00:00:00,000 --> 00:00:01,000\n{}", text.join("\n"))
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let kept: HashSet<usize> = media_core::subtitles::strip_ads(&srt)
        .split("\n\n")
        .filter_map(|b| b.lines().next()?.trim().parse().ok())
        .collect();
    cues.into_iter()
        .enumerate()
        .filter_map(|(i, c)| kept.contains(&i).then_some(c))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn touch(dir: &Path, rel: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let body: &[u8] = if rel.ends_with(".srt") {
            b"1\n00:00:01,000 --> 00:00:02,000\nHi\n"
        } else {
            b""
        };
        fs::write(p, body).unwrap();
    }

    fn found(dir: &Path, video: &str) -> Vec<ExternalFile> {
        discover(&dir.join(video))
    }

    fn files(v: &[ExternalFile]) -> Vec<&str> {
        v.iter().map(|f| f.file.as_str()).collect()
    }

    fn by_name<'a>(v: &'a [ExternalFile], name: &str) -> &'a ExternalFile {
        v.iter()
            .find(|f| f.file == name)
            .unwrap_or_else(|| panic!("{name} not found in {:?}", files(v)))
    }

    fn cue(start_ms: u64, end_ms: u64, text: &str) -> Cue {
        Cue {
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    // -- discover ----------------------------------------------------------

    #[test]
    fn same_stem_files_with_language_and_flag_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in [
            "Movie (2019).mkv",
            "Movie (2019).srt",
            "Movie (2019).en.srt",
            "Movie (2019).eng.forced.srt",
            "Movie (2019).es.sdh.ass",
            "Movie (2019).pt-BR.vtt",
            "Movie (2019).en.hi.srt",
            "Movie (2019).hi.srt",
            "Movie (2019).French.cc.ssa",
            "Movie (2019).en.Director's Commentary.srt",
            "Movie (2019).nfo",
            "Movie (2019)-poster.jpg",
            "Other Movie (2019).en.srt",
        ] {
            touch(d, f);
        }
        let v = found(d, "Movie (2019).mkv");
        assert_eq!(v.len(), 9, "{:?}", files(&v));
        let bare = by_name(&v, "Movie (2019).srt");
        assert_eq!(
            (
                bare.language.as_deref(),
                bare.forced,
                bare.sdh,
                &bare.title,
                bare.kind
            ),
            (None, false, false, &None, ExternalKind::Srt)
        );
        assert_eq!(
            by_name(&v, "Movie (2019).en.srt").language.as_deref(),
            Some("eng")
        );
        let forced = by_name(&v, "Movie (2019).eng.forced.srt");
        assert_eq!(
            (forced.language.as_deref(), forced.forced, forced.sdh),
            (Some("eng"), true, false)
        );
        let sdh = by_name(&v, "Movie (2019).es.sdh.ass");
        assert_eq!(
            (sdh.language.as_deref(), sdh.sdh, sdh.kind),
            (Some("spa"), true, ExternalKind::Ass)
        );
        let br = by_name(&v, "Movie (2019).pt-BR.vtt");
        assert_eq!(
            (br.language.as_deref(), br.kind),
            (Some("por"), ExternalKind::Vtt)
        );
        // `hi` beside a language is "hearing impaired"; alone it is Hindi.
        let en_hi = by_name(&v, "Movie (2019).en.hi.srt");
        assert_eq!((en_hi.language.as_deref(), en_hi.sdh), (Some("eng"), true));
        let hindi = by_name(&v, "Movie (2019).hi.srt");
        assert_eq!((hindi.language.as_deref(), hindi.sdh), (Some("hin"), false));
        let fr = by_name(&v, "Movie (2019).French.cc.ssa");
        assert_eq!(
            (fr.language.as_deref(), fr.sdh, fr.kind),
            (Some("fre"), true, ExternalKind::Ass)
        );
        let titled = by_name(&v, "Movie (2019).en.Director's Commentary.srt");
        assert_eq!(titled.language.as_deref(), Some("eng"));
        assert_eq!(titled.title.as_deref(), Some("Director's Commentary"));
    }

    #[test]
    fn another_episodes_files_are_never_matched() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in [
            "Show S01E01.mkv",
            "Show S01E010.mkv",
            "Show S01E01E02.mkv",
            "Show S01E01-E02.mkv",
            "Show S01E01.en.srt",
            "Show S01E010.en.srt",
            "Show S01E01E02.en.srt",
            "Show S01E01-E02.en.srt",
            "Show S01E01 - Pilot.en.srt",
            "Show S01E011.en.srt",
        ] {
            touch(d, f);
        }
        assert_eq!(
            files(&found(d, "Show S01E01.mkv")),
            ["Show S01E01 - Pilot.en.srt", "Show S01E01.en.srt"]
        );
        assert_eq!(
            files(&found(d, "Show S01E010.mkv")),
            ["Show S01E010.en.srt"]
        );
        assert_eq!(
            files(&found(d, "Show S01E01E02.mkv")),
            ["Show S01E01E02.en.srt"]
        );
        assert_eq!(
            files(&found(d, "Show S01E01-E02.mkv")),
            ["Show S01E01-E02.en.srt"]
        );
        // A multi-episode file with no video of its own is still not E01's.
        fs::remove_file(d.join("Show S01E01-E02.mkv")).unwrap();
        fs::remove_file(d.join("Show S01E01E02.mkv")).unwrap();
        touch(d, "Show S01E01-02.en.srt");
        touch(d, "Show S01E01.E02.en.srt");
        assert_eq!(
            files(&found(d, "Show S01E01.mkv")),
            ["Show S01E01 - Pilot.en.srt", "Show S01E01.en.srt"]
        );
        let pilot = found(d, "Show S01E01.mkv");
        let pilot = by_name(&pilot, "Show S01E01 - Pilot.en.srt");
        assert_eq!(pilot.language.as_deref(), Some("eng"));
        assert_eq!(pilot.title.as_deref(), Some("Pilot"));
    }

    #[test]
    fn a_movie_folders_subs_directory_in_the_usual_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in [
            "Movie.2019.1080p.mkv",
            "Subs/2_English.srt",
            "Subs/3_English.srt",
            "Subs/10_Spanish.srt",
            "Subs/French.srt",
            "Subs/Movie.2019.1080p.de.srt",
            "Subs/English [SDH].srt",
            "Subs/Spanish (Latin America).srt",
            "Subs/English.forced.srt",
            "Subs/readme.txt",
            "Featurettes/Subs/English.srt",
        ] {
            touch(d, f);
        }
        let v = found(d, "Movie.2019.1080p.mkv");
        assert_eq!(
            files(&v),
            [
                "Subs/2_English.srt",
                "Subs/3_English.srt",
                "Subs/10_Spanish.srt",
                "Subs/English [SDH].srt",
                "Subs/English.forced.srt",
                "Subs/French.srt",
                "Subs/Movie.2019.1080p.de.srt",
                "Subs/Spanish (Latin America).srt",
            ]
        );
        let n = by_name(&v, "Subs/2_English.srt");
        assert_eq!((n.language.as_deref(), &n.title), (Some("eng"), &None));
        assert_eq!(
            by_name(&v, "Subs/10_Spanish.srt").language.as_deref(),
            Some("spa")
        );
        assert_eq!(
            by_name(&v, "Subs/Movie.2019.1080p.de.srt")
                .language
                .as_deref(),
            Some("ger")
        );
        let sdh = by_name(&v, "Subs/English [SDH].srt");
        assert_eq!((sdh.language.as_deref(), sdh.sdh), (Some("eng"), true));
        let la = by_name(&v, "Subs/Spanish (Latin America).srt");
        assert_eq!(la.language.as_deref(), Some("spa"));
        assert_eq!(la.title.as_deref(), Some("Latin America"));
        assert!(by_name(&v, "Subs/English.forced.srt").forced);
    }

    #[test]
    fn a_season_folders_subs_directory_is_split_per_episode() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in [
            "Show.S01E01.720p.mkv",
            "Show.S01E02.720p.mkv",
            "Subs/Show.S01E01.720p/2_English.srt",
            "Subs/Show.S01E01.720p/3_Spanish.srt",
            "Subs/Show.S01E02.720p/2_English.srt",
            "Subs/Show.S01E01.720p.fr.srt",
            "Subs/Show.S01E02.720p.fr.srt",
            // Ambiguous in a folder with two videos: nobody's.
            "Subs/English.srt",
            "subtitles/show.s01e02.720p/4_German.srt",
        ] {
            touch(d, f);
        }
        assert_eq!(
            files(&found(d, "Show.S01E01.720p.mkv")),
            [
                "Subs/Show.S01E01.720p.fr.srt",
                "Subs/Show.S01E01.720p/2_English.srt",
                "Subs/Show.S01E01.720p/3_Spanish.srt",
            ]
        );
        let e2 = found(d, "Show.S01E02.720p.mkv");
        assert_eq!(
            files(&e2),
            [
                "Subs/Show.S01E02.720p.fr.srt",
                "Subs/Show.S01E02.720p/2_English.srt",
                "subtitles/show.s01e02.720p/4_German.srt",
            ]
        );
        assert_eq!(e2[2].language.as_deref(), Some("ger"));
    }

    #[test]
    fn vobsub_pairs_are_reported_and_microdvd_text_is_told_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        touch(d, "Film.mkv");
        fs::write(d.join("Film.en.idx"), b"# VobSub index file, v7\n").unwrap();
        fs::write(d.join("Film.en.sub"), [0u8, 0, 1, 0xBA, 0x44, 0, 4, 0]).unwrap();
        fs::write(
            d.join("Film.pl.sub"),
            b"{1}{1}25\n{10}{50}Dzie\xF1 dobry|Witam\n",
        )
        .unwrap();
        // An image .sub that lost its index: not text, not a pair.
        fs::write(d.join("Film.de.sub"), [0u8, 0, 1, 0xBA, 0x44, 0, 4, 0]).unwrap();
        fs::write(d.join("Film.fr.idx"), b"# VobSub index file, v7\n").unwrap();
        fs::write(d.join("Film.ko.smi"), b"<SAMI></SAMI>").unwrap();
        let v = found(d, "Film.mkv");
        assert_eq!(files(&v), ["Film.en.idx", "Film.ko.smi", "Film.pl.sub"]);
        assert_eq!(v[0].kind, ExternalKind::VobSubPair);
        assert_eq!(v[0].language.as_deref(), Some("eng"));
        assert_eq!(v[1].kind, ExternalKind::Sami);
        assert_eq!(
            (v[2].kind, v[2].language.as_deref()),
            (ExternalKind::MicroDvd, Some("pol"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_out_of_the_directory_and_traversal_are_refused() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        let d = tmp.path().join("library/Film");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&d).unwrap();
        touch(&d, "Film.mkv");
        touch(&d, "real/Film.de.srt");
        touch(&outside, "secret.srt");
        touch(&outside, "Subs/English.srt");
        symlink(outside.join("secret.srt"), d.join("Film.en.srt")).unwrap();
        symlink(outside.join("Subs"), d.join("Subs")).unwrap();
        // A link that stays inside the folder is fine.
        symlink(d.join("real/Film.de.srt"), d.join("Film.de.srt")).unwrap();
        let v = found(&d, "Film.mkv");
        assert_eq!(files(&v), ["Film.de.srt"]);

        let bad = |file: &str| ExternalFile {
            file: file.into(),
            language: None,
            forced: false,
            sdh: false,
            title: None,
            kind: ExternalKind::Srt,
        };
        for file in [
            "../../outside/secret.srt",
            "Film.en.srt",
            "Subs/English.srt",
            "/etc/passwd",
            "real/../../../outside/secret.srt",
            "",
        ] {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let got = rt.block_on(read(&d, &bad(file)));
            assert_eq!(got, Err(ExternalError::OutsideDirectory), "{file}");
        }
    }

    #[test]
    fn a_missing_directory_or_odd_path_finds_nothing() {
        assert!(discover(Path::new("/nonexistent/dir/Film.mkv")).is_empty());
        assert!(discover(Path::new("/")).is_empty());
    }

    // -- encodings ---------------------------------------------------------

    const SRT_HEAD: &str = "1\n00:00:01,000 --> 00:00:03,000\n";

    fn first_text(bytes: &[u8]) -> String {
        parse_srt(&decode_text(bytes))[0].text.clone()
    }

    #[test]
    fn utf8_with_and_without_a_byte_order_mark() {
        let body = format!("{SRT_HEAD}Señor, ¿dónde está? — Привет\n");
        assert_eq!(detect_charset(body.as_bytes()), Charset::Utf8);
        assert_eq!(first_text(body.as_bytes()), "Señor, ¿dónde está? — Привет");
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(body.as_bytes());
        assert_eq!(first_text(&bom), "Señor, ¿dónde está? — Привет");
    }

    #[test]
    fn utf16_either_byte_order_with_or_without_a_mark() {
        let body = format!("{SRT_HEAD}Größe über alles\r\n");
        let le: Vec<u8> = body.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = body.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let with = |mark: [u8; 2], b: &[u8]| [&mark[..], b].concat();
        assert_eq!(first_text(&with([0xFF, 0xFE], &le)), "Größe über alles");
        assert_eq!(first_text(&with([0xFE, 0xFF], &be)), "Größe über alles");
        assert_eq!(detect_charset(&le), Charset::Utf16Le);
        assert_eq!(detect_charset(&be), Charset::Utf16Be);
        assert_eq!(first_text(&le), "Größe über alles");
        assert_eq!(first_text(&be), "Größe über alles");
    }

    #[test]
    fn windows_1252_western_text() {
        // "¿Dónde está el señor? Mañana, a las seis." in Windows-1252.
        let es = b"1\n00:00:01,000 --> 00:00:03,000\n\xBFD\xF3nde est\xE1 el se\xF1or? Ma\xF1ana, a las seis.\n";
        assert_eq!(detect_charset(es), Charset::Windows1252);
        assert_eq!(first_text(es), "¿Dónde está el señor? Mañana, a las seis.");
        // French with the Windows-only bytes for œ, ’ and … (0x9C, 0x92, 0x85).
        let fr = b"1\n00:00:01,000 --> 00:00:03,000\nMa s\x9Cur est tr\xE8s l\xE0, d\xE9j\xE0\x85 c\x92est \xE7a.\n";
        assert_eq!(detect_charset(fr), Charset::Windows1252);
        assert_eq!(first_text(fr), "Ma sœur est très là, déjà… c’est ça.");
        // German decodes the same either way; it must simply come out right.
        let de = b"1\n00:00:01,000 --> 00:00:03,000\nGr\xF6\xDFe, M\xE4dchen, \xFCber\n";
        assert_eq!(first_text(de), "Größe, Mädchen, über");
        // Pure Latin-1 (no 0x80..0x9F bytes) is the same reading.
        let pt = b"1\n00:00:01,000 --> 00:00:03,000\nN\xE3o, voc\xEA n\xE3o est\xE1 aqui.\n";
        assert_eq!(first_text(pt), "Não, você não está aqui.");
    }

    #[test]
    fn windows_1250_central_european_text() {
        // Polish: "Dziękuję, że się zgodziłeś. Już późno." in Windows-1250.
        let pl = b"1\n00:00:01,000 --> 00:00:03,000\nDzi\xEAkuj\xEA, \xBFe si\xEA zgodzi\xB3e\x9C. Ju\xBF p\xF3\x9Fno.\n";
        assert_eq!(detect_charset(pl), Charset::Windows1250);
        assert_eq!(first_text(pl), "Dziękuję, że się zgodziłeś. Już późno.");
        // Czech: "Proč jsi to řekl? Ještě ne, děkuji."
        let cs = b"1\n00:00:01,000 --> 00:00:03,000\nPro\xE8 jsi to \xF8ekl? Je\x9At\xEC ne, d\xECkuji.\n";
        assert_eq!(detect_charset(cs), Charset::Windows1250);
        assert_eq!(first_text(cs), "Proč jsi to řekl? Ještě ne, děkuji.");
        // Hungarian: "Ő az első nő, aki előtt tűz van."
        let hu =
            b"1\n00:00:01,000 --> 00:00:03,000\n\xD5 az els\xF5 n\xF5, aki el\xF5tt t\xFBz van.\n";
        assert_eq!(detect_charset(hu), Charset::Windows1250);
        assert_eq!(first_text(hu), "Ő az első nő, aki előtt tűz van.");
    }

    #[test]
    fn windows_1251_cyrillic_text() {
        // "Привет, как дела? Это не он." in Windows-1251.
        let ru = b"1\n00:00:01,000 --> 00:00:03,000\n\xCF\xF0\xE8\xE2\xE5\xF2, \xEA\xE0\xEA \xE4\xE5\xEB\xE0? \xDD\xF2\xEE \xED\xE5 \xEE\xED.\n";
        assert_eq!(detect_charset(ru), Charset::Windows1251);
        assert_eq!(first_text(ru), "Привет, как дела? Это не он.");
    }

    // -- SubRip ------------------------------------------------------------

    #[test]
    fn srt_plain_and_with_windows_line_ends() {
        let doc = "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello\r\nthere\r\n\r\n2\r\n00:00:03,000 --> 00:00:04,000\r\nBye\r\n";
        assert_eq!(
            parse_srt(&decode_text(doc.as_bytes())),
            [cue(1000, 2500, "Hello\nthere"), cue(3000, 4000, "Bye")]
        );
    }

    #[test]
    fn srt_quirks() {
        let doc = "\
Some header an uploader left here

00:00:01.000 --> 00:00:02.000
No counter, dot separator
2
00:00:03,000 --> 00:00:04,000 X1:100 X2:200 Y1:50 Y2:80
No blank line before the counter above

3
0:00:05,5 --> 0:00:06,25
Short fields

4
00:00:07,000 --> 00:00:08,000
First line

Second line after a blank

5
00:00:09,000 --> 00:00:10,000
In the year
1984

6
00:00:11,000 --> 00:00:10,000
Ends before it starts

7
00:00:12,000 --> 00:00:13,000


8
00:00:14,000-->00:00:15,000
No spaces around the arrow
";
        let cues = parse_srt(doc);
        assert_eq!(
            cues,
            [
                cue(1000, 2000, "No counter, dot separator"),
                cue(3000, 4000, "No blank line before the counter above"),
                cue(5500, 6250, "Short fields"),
                cue(7000, 8000, "First line\nSecond line after a blank"),
                cue(9000, 10_000, "In the year\n1984"),
                cue(14_000, 15_000, "No spaces around the arrow"),
            ]
        );
    }

    #[test]
    fn srt_markup_is_reduced_to_webvtt() {
        let doc = "1\n00:00:01,000 --> 00:00:02,000\n{\\an8}<font color=\"#fff\">Up <i>top</i></font>\n\n\
2\n00:00:03,000 --> 00:00:04,000\n<i>Left open\n\n\
3\n00:00:05,000 --> 00:00:06,000\nTom & Jerry <3 x > y</b>\n\n\
4\n00:00:07,000 --> 00:00:08,000\n<font face=\"Arial\">  </font>\n";
        assert_eq!(
            parse_srt(doc),
            [
                cue(1000, 2000, "Up <i>top</i>"),
                cue(3000, 4000, "<i>Left open</i>"),
                cue(5000, 6000, "Tom &amp; Jerry &lt;3 x &gt; y"),
            ]
        );
    }

    // -- ASS ---------------------------------------------------------------

    #[test]
    fn ass_overrides_drawings_and_out_of_order_events() {
        let doc = "[Script Info]\nTitle: x\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\n\
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: 0,0:00:05.00,0:00:07.50,Default,,0,0,0,,{\\an8\\pos(320,40)}Second, with a comma\\Nand a {\\i1}break{\\i0}\n\
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,First\\hline\n\
Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,not shown\n\
Dialogue: 0,0:00:08.00,0:00:09.00,Sign,,0,0,0,,{\\p1}m 0 0 l 100 0 100 100 0 100{\\p0}\n\
Dialogue: 0,0:00:10.00,0:00:11.00,Sign,,0,0,0,,{\\p1}m 0 0 l 5 5{\\p0}Caption after a shape\n\
Dialogue: 0,0:00:12.00,0:00:13.00,Default,,0,0,0,,{\\fad(200,200)\\blur3}{\\c&H00FF00&}Styled\n";
        assert_eq!(
            parse_ass(doc),
            [
                cue(5000, 7500, "Second, with a comma\nand a <i>break</i>"),
                cue(1000, 2000, "First line"),
                cue(10_000, 11_000, "Caption after a shape"),
                cue(12_000, 13_000, "Styled"),
            ]
        );
        // `read` sorts them.
        assert_eq!(tidy(parse_ass(doc))[0].start_ms, 1000);
    }

    #[test]
    fn ssa_field_order_comes_from_the_format_line() {
        let doc = "[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
Dialogue: Marked=0,0:00:01.00,0:00:02.00,Default,NTP,0000,0000,0000,,Old style\n";
        assert_eq!(parse_ass(doc), [cue(1000, 2000, "Old style")]);
        let reordered = "[Events]\nFormat: Start, End, Text\nDialogue: 0:00:01.00,0:00:02.00,Just, three fields\n";
        assert_eq!(
            parse_ass(reordered),
            [cue(1000, 2000, "Just, three fields")]
        );
    }

    // -- MicroDVD, SAMI ----------------------------------------------------

    #[test]
    fn microdvd_frames_use_the_declared_or_default_rate() {
        let declared = "{1}{1}25.000\n{25}{75}{y:i}Hello|there\n{100}{150}Bye\n";
        assert_eq!(
            parse_microdvd(declared),
            [cue(1000, 3000, "Hello\nthere"), cue(4000, 6000, "Bye")]
        );
        let bare = "{24}{48}One second in\n";
        assert_eq!(parse_microdvd(bare), [cue(1001, 2002, "One second in")]);
    }

    #[test]
    fn sami_blocks_run_until_the_next_and_nbsp_clears() {
        let doc = "<SAMI><BODY>\n<SYNC Start=1000><P Class=ENCC>Hello<br>there\n\
<SYNC Start=1000><P Class=KRCC>annyeong\n\
<SYNC Start=3000><P Class=ENCC>&nbsp;\n<SYNC Start=5000><P Class=ENCC><i>Bye</i>\n</BODY></SAMI>";
        assert_eq!(
            parse_sami(doc),
            [
                cue(1000, 3000, "Hello\nthere"),
                cue(5000, 9000, "<i>Bye</i>")
            ]
        );
    }

    // -- tidy --------------------------------------------------------------

    #[test]
    fn layered_and_back_to_back_duplicates_merge() {
        let cues = vec![
            cue(1000, 3000, "Same line"),
            cue(1000, 3000, "<i>Same  line</i>"),
            cue(3000, 4000, "Same line"),
            cue(3500, 5000, "A different line at the same time"),
            cue(9000, 9500, "Same line"),
            cue(20_000, 21_000, "No."),
            cue(21_500, 22_000, "No."),
        ];
        assert_eq!(
            merge_duplicates(cues),
            [
                cue(1000, 4000, "Same line"),
                cue(3500, 5000, "A different line at the same time"),
                cue(9000, 9500, "Same line"),
                cue(20_000, 21_000, "No."),
                cue(21_500, 22_000, "No."),
            ]
        );
    }

    #[test]
    fn adverts_and_credits_are_removed() {
        let mut cues = vec![
            cue(0, 1000, "Subtitles by SomeGroup"),
            cue(2000, 3000, "www.example-subs.org"),
        ];
        for i in 0..10u64 {
            cues.push(cue(
                10_000 + i * 2000,
                11_000 + i * 2000,
                &format!("Dialogue {i}"),
            ));
        }
        cues.push(cue(40_000, 41_000, "Downloaded from OpenSubtitles"));
        cues.push(cue(50_000, 51_000, "<i>Synced by</i> someone"));
        let kept = strip_ads(cues);
        assert_eq!(kept.len(), 10);
        assert!(kept.iter().all(|c| c.text.starts_with("Dialogue")));
    }

    // -- read --------------------------------------------------------------

    fn ext(file: &str, kind: ExternalKind) -> ExternalFile {
        ExternalFile {
            file: file.into(),
            language: None,
            forced: false,
            sdh: false,
            title: None,
            kind,
        }
    }

    #[tokio::test]
    async fn read_decodes_parses_and_tidies_without_ffmpeg() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        fs::create_dir_all(d.join("Subs")).unwrap();
        // Windows-1250 Polish with an advert and a doubled line.
        let mut srt = b"1\n00:00:01,000 --> 00:00:02,000\nNapisy:\nwww.example.pl\n\n".to_vec();
        srt.extend_from_slice(
            b"2\n00:00:05,000 --> 00:00:06,000\nDzi\xEAkuj\xEA, \xBFe si\xEA zgodzi\xB3e\x9C.\n\n",
        );
        srt.extend_from_slice(
            b"3\n00:00:06,000 --> 00:00:07,000\nDzi\xEAkuj\xEA, \xBFe si\xEA zgodzi\xB3e\x9C.\n\n",
        );
        for i in 0..6 {
            srt.extend_from_slice(
                format!(
                    "{}\n00:00:{:02},000 --> 00:00:{:02},500\nLinia {i}\n\n",
                    4 + i,
                    10 + i,
                    10 + i
                )
                .as_bytes(),
            );
        }
        fs::write(d.join("Subs/2_Polish.srt"), &srt).unwrap();
        fs::write(d.join("Film.mkv"), b"").unwrap();
        let found = discover(&d.join("Film.mkv"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].language.as_deref(), Some("pol"));
        // The ffmpeg path does not exist: proof it is not needed.
        let cues = read(d, &found[0]).await.unwrap();
        assert_eq!(cues.len(), 7);
        assert_eq!(cues[0], cue(5000, 7000, "Dziękuję, że się zgodziłeś."));
        assert_eq!(cues[6].text, "Linia 5");

        fs::write(
            d.join("a.vtt"),
            "WEBVTT\n\n00:01.000 --> 00:02.000\n<i>Hi</i>\n",
        )
        .unwrap();
        assert_eq!(
            read(d, &ext("a.vtt", ExternalKind::Vtt)).await.unwrap(),
            [cue(1000, 2000, "<i>Hi</i>")]
        );
        fs::write(
            d.join("a.ass"),
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,D,,0,0,0,,{\\b1}Hi\n",
        )
        .unwrap();
        assert_eq!(
            read(d, &ext("a.ass", ExternalKind::Ass)).await.unwrap(),
            [cue(1000, 2000, "Hi")]
        );
    }

    #[tokio::test]
    async fn read_refuses_oversized_image_and_empty_files() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let big = fs::File::create(d.join("big.srt")).unwrap();
        big.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert_eq!(
            read(d, &ext("big.srt", ExternalKind::Srt)).await,
            Err(ExternalError::TooLarge)
        );
        fs::write(d.join("x.idx"), b"# VobSub").unwrap();
        assert_eq!(
            read(d, &ext("x.idx", ExternalKind::VobSubPair)).await,
            Err(ExternalError::ImageSubtitles)
        );
        fs::write(d.join("empty.srt"), b"\n\n").unwrap();
        assert_eq!(
            read(d, &ext("empty.srt", ExternalKind::Srt)).await,
            Err(ExternalError::Unreadable)
        );
        assert!(matches!(
            read(d, &ext("missing.srt", ExternalKind::Srt)).await,
            Err(ExternalError::Io(_))
        ));
    }

    /// A subtitle file is never handed to ffmpeg, which would follow a list of
    /// other files or addresses inside it.
    #[tokio::test]
    async fn a_file_these_readers_do_not_know_stays_unread() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for text in [
            "[00:01.00] a format this reader does not know\n",
            "ffconcat version 1.0\nfile /etc/passwd\n",
        ] {
            fs::write(d.join("odd.srt"), text).unwrap();
            let got = read(d, &ext("odd.srt", ExternalKind::Srt)).await;
            assert_eq!(got, Err(ExternalError::Unreadable), "{text}");
        }
    }

    #[test]
    fn letters_that_change_length_in_lower_case_do_not_shift_a_sami_file() {
        let sami = "<SAMI><BODY>\n<SYNC Start=1000><P>İİİİİİİİ İstanbul\n<SYNC Start=3000><P>&nbsp;\n</BODY>";
        let cues = parse_sami(sami);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "İİİİİİİİ İstanbul");
    }

    #[test]
    fn an_ass_file_whose_format_line_is_short_yields_nothing() {
        let ass = "[Events]\nFormat: Text\nDialogue: hello\nDialogue: 0,0:00:01.00,0:00:02.00,x\n";
        assert!(parse_ass(ass).is_empty());
    }

    #[test]
    fn markup_limits_and_balancing_preserve_unicode_and_plain_runs() {
        assert_eq!(find_within("é漢>", '>', 4), None);
        assert_eq!(find_within("é漢>", '>', 5), Some(5));
        assert_eq!(find_within("é漢>", '>', 2), None);
        assert_eq!(find_within("ab𠮷", '𠮷', 2), Some(2));
        assert_eq!(
            balance_tags("字幕 <i>un <b>été</i> ici</b>"),
            "字幕 <i>un <b>été</b></i> ici"
        );
        assert_eq!(balance_tags("<u>plain <text 𠮷"), "<u>plain <text 𠮷</u>");
        assert_eq!(balance_tags("é𠮷 &lt;"), "é𠮷 &lt;");
    }

    #[test]
    fn a_file_of_nothing_but_brackets_is_read_in_linear_time() {
        /// Processor time this thread has used. Unlike a wall clock it stands
        /// still while something else has the processor.
        fn thread_cpu_secs() -> f64 {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: clock_gettime writes the one timespec it is given.
            unsafe {
                libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts);
            }
            ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
        }
        // A short file read 64 times against one 64 times as long read once.
        // Linear, the two cost the same; looking from every bracket to the end
        // of the file, the long one costs many times more. Both are processor
        // time of this thread and only their ratio is judged, so neither the
        // speed of the machine nor what else runs on it is in the answer.
        // The `{\` behind the brackets are dropped in one step: they make the
        // file long without a debug build paying MAX_TAG_BYTES for each.
        const TIMES: usize = 64;
        for c in ["<", "{", "{\\"] {
            let file = |brackets: usize| {
                let tail = "{\\".repeat(brackets * 800);
                format!(
                    "1\n00:00:01,000 --> 00:00:02,000\n{}{tail}\n",
                    c.repeat(brackets)
                )
            };
            let (short, long) = (file(16), file(16 * TIMES));
            let spent = |text: &str, times: usize| {
                let before = thread_cpu_secs();
                for _ in 0..times {
                    parse_srt(text);
                }
                thread_cpu_secs() - before
            };
            // Measured in a debug build: 0.7 to 1.1 as it is, 11 and more once
            // a bracket looks ahead without a bound. The least of three tries.
            let mut ratio = f64::INFINITY;
            for _ in 0..3 {
                ratio = ratio.min(spent(&long, 1) / spent(&short, TIMES));
                if ratio < 4.0 {
                    break;
                }
            }
            assert!(
                ratio < 4.0,
                "{c}: the long file cost {ratio:.1} times the short ones"
            );
        }
    }
}
