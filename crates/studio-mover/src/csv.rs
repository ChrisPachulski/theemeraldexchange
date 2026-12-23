//! A forgiving, streaming reader for delimited text exports.
//!
//! It never loads the whole file: it holds one physical line plus a bounded
//! look-ahead window. It never fails on content: every physical line ends up
//! in exactly one [`Record`] or is counted as blank, so a caller can always
//! account for every line of the file.

use std::collections::VecDeque;
use std::io::{self, Read};

/// How many following physical lines a quoted field may span before the
/// opening quote is treated as a stray character.
pub const MAX_RECORD_LINES: usize = 64;
/// A physical line longer than this is cut into pieces (binary garbage guard).
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const SNIFF_LINES: usize = 40;

/// Text encoding detected for the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    /// UTF-8 (fields that are not valid UTF-8 are decoded as Windows-1252).
    Utf8,
    /// UTF-8 with a byte-order mark.
    Utf8Bom,
    /// UTF-16 little endian with a byte-order mark (Excel "Unicode text").
    Utf16Le,
    /// UTF-16 big endian with a byte-order mark.
    Utf16Be,
}

impl Encoding {
    /// Short name used in reports.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
        }
    }
}

/// How a physical line ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Term {
    Lf,
    CrLf,
    Cr,
    /// End of file with no line terminator.
    Eof,
    /// Cut because the line exceeded [`MAX_LINE_BYTES`].
    Cut,
}

struct Line {
    bytes: Vec<u8>,
    term: Term,
    no: u64,
}

/// One logical record.
#[derive(Debug, Clone, Default)]
pub struct Record {
    /// First physical line (1-based) of the record.
    pub line_start: u64,
    /// Last physical line of the record.
    pub line_end: u64,
    /// Decoded fields.
    pub fields: Vec<String>,
    /// Per field: it was written in quotes that closed cleanly, so its
    /// boundaries are certain.
    pub quoted: Vec<bool>,
    /// At least one field was not valid UTF-8 and was read as Windows-1252.
    pub non_utf8: bool,
    /// A quote character could not be paired; quotes were read literally.
    pub stray_quote: bool,
    /// The file ended inside a quoted field of this record.
    pub unterminated: bool,
    /// This is the last record and the file did not end with a newline.
    pub no_final_newline: bool,
    /// The last field was a quoted field that was properly closed.
    pub last_field_closed: bool,
    /// NUL bytes were removed.
    pub had_nul: bool,
    /// The physical line was cut for length.
    pub overlong: bool,
}

/// Counters that let a caller prove no line was lost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LineStats {
    /// Physical lines seen.
    pub physical_lines: u64,
    /// Lines that were empty or whitespace only.
    pub blank_lines: u64,
    /// `sep=` hint lines.
    pub hint_lines: u64,
    /// Records returned.
    pub records: u64,
    /// Line terminators seen, by kind: LF, CRLF, lone CR.
    pub lf: u64,
    /// CRLF terminators.
    pub crlf: u64,
    /// Lone CR terminators.
    pub cr: u64,
}

struct LineSource<R: Read> {
    inner: R,
    enc: Encoding,
    raw: Vec<u8>,
    carry: Vec<u8>,
    high: Option<u16>,
    buf: VecDeque<u8>,
    eof: bool,
    started: bool,
    next_no: u64,
    /// The file ended with a terminator (so there is no trailing partial line).
    stats: LineStats,
}

impl<R: Read> LineSource<R> {
    fn new(inner: R) -> Self {
        LineSource {
            inner,
            enc: Encoding::Utf8,
            raw: vec![0u8; 64 * 1024],
            carry: Vec::new(),
            high: None,
            buf: VecDeque::new(),
            eof: false,
            started: false,
            next_no: 1,
            stats: LineStats::default(),
        }
    }

    fn read_some(&mut self) -> io::Result<usize> {
        loop {
            match self.inner.read(&mut self.raw) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        if !self.started {
            self.started = true;
            // Need up to 3 bytes to see a BOM.
            let mut head = Vec::new();
            while head.len() < 3 {
                let n = self.read_some()?;
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&self.raw[..n]);
            }
            let rest: &[u8] = if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
                self.enc = Encoding::Utf8Bom;
                &head[3..]
            } else if head.starts_with(&[0xFF, 0xFE]) {
                self.enc = Encoding::Utf16Le;
                &head[2..]
            } else if head.starts_with(&[0xFE, 0xFF]) {
                self.enc = Encoding::Utf16Be;
                &head[2..]
            } else {
                &head[..]
            };
            let rest = rest.to_vec();
            if head.len() < 3 {
                self.eof = true;
            }
            self.push(&rest);
            if self.eof {
                self.finish_utf16();
            }
            return Ok(());
        }
        let n = self.read_some()?;
        if n == 0 {
            self.eof = true;
            self.finish_utf16();
            return Ok(());
        }
        let chunk = self.raw[..n].to_vec();
        self.push(&chunk);
        Ok(())
    }

    fn finish_utf16(&mut self) {
        if matches!(self.enc, Encoding::Utf16Le | Encoding::Utf16Be)
            && (!self.carry.is_empty() || self.high.is_some())
        {
            self.carry.clear();
            self.high = None;
            self.buf.extend("\u{FFFD}".as_bytes());
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        match self.enc {
            Encoding::Utf8 | Encoding::Utf8Bom => self.buf.extend(bytes),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let le = self.enc == Encoding::Utf16Le;
                let mut all = std::mem::take(&mut self.carry);
                all.extend_from_slice(bytes);
                let mut i = 0;
                let mut tmp = [0u8; 4];
                while i + 1 < all.len() {
                    let u = if le {
                        u16::from_le_bytes([all[i], all[i + 1]])
                    } else {
                        u16::from_be_bytes([all[i], all[i + 1]])
                    };
                    i += 2;
                    let ch = if let Some(h) = self.high.take() {
                        if (0xDC00..0xE000).contains(&u) {
                            let c = 0x10000 + (((h as u32) - 0xD800) << 10) + ((u as u32) - 0xDC00);
                            char::from_u32(c).unwrap_or('\u{FFFD}')
                        } else {
                            self.buf.extend("\u{FFFD}".as_bytes());
                            if (0xD800..0xDC00).contains(&u) {
                                self.high = Some(u);
                                continue;
                            }
                            char::from_u32(u as u32).unwrap_or('\u{FFFD}')
                        }
                    } else if (0xD800..0xDC00).contains(&u) {
                        self.high = Some(u);
                        continue;
                    } else {
                        char::from_u32(u as u32).unwrap_or('\u{FFFD}')
                    };
                    self.buf.extend(ch.encode_utf8(&mut tmp).as_bytes());
                }
                if i < all.len() {
                    self.carry.push(all[i]);
                }
            }
        }
    }

    fn next_line(&mut self) -> io::Result<Option<Line>> {
        let mut scanned = 0usize;
        loop {
            // Look for a terminator in the unscanned part of the buffer.
            let mut found: Option<(usize, Term)> = None;
            {
                let (a, b) = self.buf.as_slices();
                let total = a.len() + b.len();
                let mut i = scanned;
                while i < total {
                    let c = if i < a.len() { a[i] } else { b[i - a.len()] };
                    if c == b'\n' {
                        found = Some((i, Term::Lf));
                        break;
                    }
                    if c == b'\r' {
                        if i + 1 < total {
                            let d = if i + 1 < a.len() {
                                a[i + 1]
                            } else {
                                b[i + 1 - a.len()]
                            };
                            found = Some((i, if d == b'\n' { Term::CrLf } else { Term::Cr }));
                        } else if self.eof {
                            found = Some((i, Term::Cr));
                        }
                        // else: need one more byte to tell CR from CRLF.
                        break;
                    }
                    if i >= MAX_LINE_BYTES {
                        found = Some((i, Term::Cut));
                        break;
                    }
                    i += 1;
                }
                scanned = i;
            }
            if let Some((pos, term)) = found {
                let bytes: Vec<u8> = self.buf.drain(..pos).collect();
                let skip = match term {
                    Term::Lf | Term::Cr => 1,
                    Term::CrLf => 2,
                    Term::Eof | Term::Cut => 0,
                };
                self.buf.drain(..skip);
                match term {
                    Term::Lf => self.stats.lf += 1,
                    Term::CrLf => self.stats.crlf += 1,
                    Term::Cr => self.stats.cr += 1,
                    _ => {}
                }
                return Ok(Some(self.mk(bytes, term)));
            }
            if self.eof {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                let bytes: Vec<u8> = self.buf.drain(..).collect();
                return Ok(Some(self.mk(bytes, Term::Eof)));
            }
            self.fill()?;
        }
    }

    fn mk(&mut self, bytes: Vec<u8>, term: Term) -> Line {
        let no = self.next_no;
        self.next_no += 1;
        self.stats.physical_lines += 1;
        Line { bytes, term, no }
    }
}

struct Parsed {
    fields: Vec<Vec<u8>>,
    /// Per field: it was written in quotes and the quotes closed cleanly.
    quoted: Vec<bool>,
    open: bool,
    stray: bool,
    last_closed: bool,
}

/// Split one logical line into fields.
fn parse_fields(input: &[u8], delim: u8, literal: bool) -> Parsed {
    let mut fields: Vec<Vec<u8>> = Vec::new();
    let mut quoted: Vec<bool> = Vec::new();
    let mut i = 0usize;
    let n = input.len();
    let mut stray = false;
    loop {
        // At field start.
        let mut cur: Vec<u8> = Vec::new();
        let mut closed = false;
        if !literal && i < n && input[i] == b'"' {
            i += 1;
            let mut open = true;
            while i < n {
                let c = input[i];
                if c == b'"' {
                    if i + 1 < n && input[i + 1] == b'"' {
                        cur.push(b'"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    open = false;
                    break;
                }
                cur.push(c);
                i += 1;
            }
            if open {
                fields.push(cur);
                quoted.push(false);
                return Parsed {
                    fields,
                    quoted,
                    open: true,
                    stray,
                    last_closed: false,
                };
            }
            closed = true;
            // Text after the closing quote and before the delimiter is kept.
            while i < n && input[i] != delim {
                if !input[i].is_ascii_whitespace() {
                    stray = true;
                    closed = false;
                }
                cur.push(input[i]);
                i += 1;
            }
        } else {
            while i < n && input[i] != delim {
                cur.push(input[i]);
                i += 1;
            }
        }
        fields.push(cur);
        quoted.push(closed);
        if i >= n {
            break;
        }
        i += 1; // delimiter
        if i >= n {
            fields.push(Vec::new());
            quoted.push(false);
            break;
        }
    }
    let last_closed = quoted.last().copied().unwrap_or(false);
    Parsed {
        fields,
        quoted,
        open: false,
        stray,
        last_closed,
    }
}

const CP1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{81}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{8D}', '\u{017D}', '\u{8F}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{9D}', '\u{017E}', '\u{0178}',
];

/// Decode bytes as Windows-1252.
pub fn decode_cp1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9F => CP1252_HIGH[(b - 0x80) as usize],
            _ => b as char,
        })
        .collect()
}

/// Encode text as Windows-1252, or `None` if a character has no mapping.
pub fn encode_cp1252(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let c = ch as u32;
        if c < 0x80 || (0xA0..0x100).contains(&c) {
            out.push(c as u8);
        } else {
            // The five bytes Windows-1252 leaves undefined have no character.
            let p = CP1252_HIGH
                .iter()
                .position(|&h| h == ch && !(0x80..0xA0).contains(&c))?;
            out.push(0x80 + p as u8);
        }
    }
    Some(out)
}

fn decode_field(bytes: Vec<u8>, non_utf8: &mut bool, had_nul: &mut bool) -> String {
    let mut s = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => {
            *non_utf8 = true;
            decode_cp1252(e.as_bytes())
        }
    };
    if s.contains('\0') {
        *had_nul = true;
        s.retain(|c| c != '\0');
    }
    s
}

fn is_blank(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| b.is_ascii_whitespace() || *b == 0)
}

/// Streaming record reader. See the module documentation.
pub struct CsvReader<R: Read> {
    src: LineSource<R>,
    pending: VecDeque<Line>,
    delim: u8,
    sep_hint: bool,
    expected: Option<usize>,
    sniffed: bool,
}

impl<R: Read> CsvReader<R> {
    /// Create a reader. `header_score` rates a candidate header row (number of
    /// recognised column names); it is used to pick the delimiter.
    pub fn new(inner: R, header_score: &dyn Fn(&[String]) -> usize) -> io::Result<Self> {
        let mut r = CsvReader {
            src: LineSource::new(inner),
            pending: VecDeque::new(),
            delim: b',',
            sep_hint: false,
            expected: None,
            sniffed: false,
        };
        r.sniff(header_score)?;
        Ok(r)
    }

    fn peek(&mut self, k: usize) -> io::Result<Option<&Line>> {
        while self.pending.len() <= k {
            match self.src.next_line()? {
                Some(l) => self.pending.push_back(l),
                None => return Ok(None),
            }
        }
        Ok(self.pending.get(k))
    }

    fn sniff(&mut self, header_score: &dyn Fn(&[String]) -> usize) -> io::Result<()> {
        if self.sniffed {
            return Ok(());
        }
        self.sniffed = true;
        // Skip leading blank lines for the purpose of looking at the header.
        let mut k = 0;
        let mut sample: Vec<Vec<u8>> = Vec::new();
        while sample.len() < SNIFF_LINES {
            match self.peek(k)? {
                Some(l) => {
                    if !is_blank(&l.bytes) {
                        sample.push(l.bytes.clone());
                    }
                    k += 1;
                }
                None => break,
            }
        }
        let Some(first) = sample.first() else {
            return Ok(());
        };
        // Excel's "sep=;" hint.
        let trimmed: Vec<u8> = first
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace() || *b == b'\t')
            .collect();
        if trimmed.len() == 5 && trimmed[..4].eq_ignore_ascii_case(b"sep=") {
            self.delim = trimmed[4];
            self.sep_hint = true;
            return Ok(());
        }
        let mut best = (0usize, 0usize, b',');
        for &cand in b",;\t|" {
            let p = parse_fields(first, cand, false);
            let mut nu = false;
            let mut nn = false;
            let names: Vec<String> = p
                .fields
                .into_iter()
                .map(|f| decode_field(f, &mut nu, &mut nn))
                .collect();
            let score = header_score(&names);
            let width = names.len();
            let consistent = sample
                .iter()
                .skip(1)
                .filter(|l| parse_fields(l, cand, false).fields.len() == width)
                .count();
            let key = (score, if width > 1 { consistent + 1 } else { 0 });
            if key > (best.0, best.1) {
                best = (key.0, key.1, cand);
            }
        }
        self.delim = best.2;
        Ok(())
    }

    /// The delimiter in use.
    pub fn delimiter(&self) -> u8 {
        self.delim
    }

    /// Detected encoding.
    pub fn encoding(&self) -> Encoding {
        self.src.enc
    }

    /// Line counters so far.
    pub fn stats(&self) -> LineStats {
        self.src.stats
    }

    /// Tell the reader how many fields a normal row has (the header width).
    pub fn set_expected(&mut self, n: usize) {
        self.expected = Some(n);
    }

    fn finish(&mut self, parsed: Parsed, first: u64, last: &Line, extra: RecExtra) -> Record {
        let mut non_utf8 = false;
        let mut had_nul = false;
        let quoted = parsed.quoted;
        let fields: Vec<String> = parsed
            .fields
            .into_iter()
            .map(|f| decode_field(f, &mut non_utf8, &mut had_nul))
            .collect();
        self.src.stats.records += 1;
        Record {
            line_start: first,
            line_end: last.no,
            fields,
            quoted,
            non_utf8,
            stray_quote: parsed.stray || extra.stray,
            unterminated: extra.unterminated,
            no_final_newline: last.term == Term::Eof,
            last_field_closed: parsed.last_closed,
            had_nul,
            overlong: extra.overlong,
        }
    }

    /// Next record, or `None` at end of file.
    pub fn next_record(&mut self) -> io::Result<Option<Record>> {
        loop {
            self.peek(0)?;
            let Some(line) = self.pending.pop_front() else {
                return Ok(None);
            };
            if is_blank(&line.bytes) {
                self.src.stats.blank_lines += 1;
                continue;
            }
            if self.sep_hint && self.src.stats.records == 0 && self.src.stats.hint_lines == 0 {
                let t: Vec<u8> = line
                    .bytes
                    .iter()
                    .copied()
                    .filter(|b| !b.is_ascii_whitespace() || *b == b'\t')
                    .collect();
                if t.len() == 5 && t[..4].eq_ignore_ascii_case(b"sep=") {
                    self.src.stats.hint_lines += 1;
                    continue;
                }
            }
            let overlong = line.term == Term::Cut;
            let p = parse_fields(&line.bytes, self.delim, false);
            if !p.open {
                let extra = RecExtra {
                    overlong,
                    ..RecExtra::default()
                };
                return Ok(Some(self.finish(p, line.no, &line, extra)));
            }
            // A quoted field is still open: it may span the following lines.
            // Joining lines is how one stray quote can swallow other rows, so
            // a join is accepted only when nothing suggests that happened:
            //  - the quote closes cleanly, within the look-ahead window;
            //  - no line strictly inside the join is a complete row by itself;
            //  - this line alone is not already a complete row, unless the
            //    open field is its last column and the join gives exactly the
            //    header's width.
            let before = p.fields.len() - 1;
            let open_delims = p
                .fields
                .last()
                .map_or(0, |f| f.iter().filter(|b| **b == self.delim).count());
            let alone = before + 1 + open_delims;
            let mut joined = line.bytes.clone();
            let mut candidate: Option<(usize, Parsed)> = None;
            let mut inner_complete = false;
            let mut k = 0usize;
            while k < MAX_RECORD_LINES {
                let Some(nl) = self.peek(k)? else { break };
                let nl_bytes = nl.bytes.clone();
                joined.push(b'\n');
                joined.extend_from_slice(&nl_bytes);
                k += 1;
                let pj = parse_fields(&joined, self.delim, false);
                if !pj.open {
                    candidate = Some((k, pj));
                    break;
                }
                if let Some(e) = self.expected {
                    let alone_inner = parse_fields(&nl_bytes, self.delim, false);
                    if !alone_inner.open && alone_inner.fields.len() >= e {
                        inner_complete = true;
                    }
                }
            }
            let literal = parse_fields(&line.bytes, self.delim, true);
            let fits = |n: usize| match self.expected {
                None => true,
                Some(e) if alone >= e => before + 1 == e && open_delims == 0 && n == e,
                // Wider than the header is padding; narrower is not a row.
                Some(e) => n >= e,
            };
            let inner_ok = !inner_complete;
            match candidate {
                Some((used, pj)) if inner_ok && fits(pj.fields.len()) && !pj.stray => {
                    let mut last_line = line;
                    let first_no = last_line.no;
                    for _ in 0..used {
                        if let Some(l) = self.pending.pop_front() {
                            last_line = l;
                        }
                    }
                    let extra = RecExtra {
                        overlong,
                        ..RecExtra::default()
                    };
                    return Ok(Some(self.finish(pj, first_no, &last_line, extra)));
                }
                other => {
                    // Either nothing closes the quote, or what closes it gives
                    // the wrong number of fields. Read this line on its own
                    // with quotes taken literally; following lines are read
                    // as their own records.
                    let unterminated = other.is_none();
                    let extra = RecExtra {
                        stray: true,
                        unterminated,
                        overlong,
                    };
                    return Ok(Some(self.finish(literal, line.no, &line, extra)));
                }
            }
        }
    }
}

#[derive(Default)]
struct RecExtra {
    stray: bool,
    unterminated: bool,
    overlong: bool,
}

/// Write one field with RFC 4180 quoting for the given delimiter.
pub fn write_field(out: &mut String, field: &str, delim: char, force_quote: bool) {
    let needs = force_quote
        || field.contains(delim)
        || field.contains('"')
        || field.contains('\n')
        || field.contains('\r')
        || field.starts_with(' ')
        || field.ends_with(' ');
    if needs {
        out.push('"');
        for ch in field.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_all(bytes: &[u8]) -> (Vec<Record>, LineStats, u8) {
        let mut r = CsvReader::new(bytes, &|_| 0).unwrap();
        let mut out = Vec::new();
        let mut first = true;
        while let Some(rec) = r.next_record().unwrap() {
            if first {
                r.set_expected(rec.fields.len());
                first = false;
            }
            out.push(rec);
        }
        (out, r.stats(), r.delimiter())
    }

    #[test]
    fn mixed_newlines_and_embedded() {
        let (recs, st, _) = read_all(b"a,b\r\n1,\"x\ny\"\n2,z\r3,w");
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[1].fields, vec!["1", "x\ny"]);
        assert_eq!((recs[1].line_start, recs[1].line_end), (2, 3));
        assert!(recs[3].no_final_newline);
        assert_eq!(st.physical_lines, 5);
    }

    #[test]
    fn stray_quote_does_not_eat_rows() {
        let (recs, _, _) = read_all(b"a,b\n\"oops,1\n2,z\n3,w\n");
        assert_eq!(recs.len(), 4);
        assert!(recs[1].stray_quote);
        assert_eq!(recs[2].fields, vec!["2", "z"]);
    }

    #[test]
    fn utf16_and_tab() {
        let text = "a\tb\r\n1\t\u{1F600}\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        let (recs, _, d) = read_all(&bytes);
        assert_eq!(d, b'\t');
        assert_eq!(recs[1].fields, vec!["1", "\u{1F600}"]);
    }

    #[test]
    fn cp1252_roundtrip() {
        let s = "Zo\u{eb} \u{20ac}\u{201c}x\u{201d}";
        assert_eq!(decode_cp1252(&encode_cp1252(s).unwrap()), s);
        assert!(encode_cp1252("\u{1F600}").is_none());
    }

    #[test]
    fn sep_hint() {
        let (recs, st, d) = read_all(b"sep=;\na;b\n1;2\n");
        assert_eq!(d, b';');
        assert_eq!(recs.len(), 2);
        assert_eq!(st.hint_lines, 1);
    }
}
