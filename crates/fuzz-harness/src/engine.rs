//! The stable-toolchain engine: a seeded PRNG, byte-level havoc mutations with
//! a dictionary and corpus splicing. Coverage-blind, so the grammar generators
//! in `gen` do the work of getting an input past a parser's first check.

/// xorshift64*: deterministic for a seed on every platform.
#[derive(Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `0..n` (0 when `n` is 0).
    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    pub fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    pub fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len())]
    }

    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below((hi - lo + 1) as usize) as i64
    }
}

/// Byte strings that break text parsers: boundaries, multi-byte characters,
/// option and protocol prefixes, numeric edges.
pub const NASTY: &[&[u8]] = &[
    b"",
    b"\0",
    b"\n",
    b"\r\n",
    b"\t",
    b" ",
    b"-",
    b"--",
    b"+",
    b"%",
    b"%00",
    b"%2F",
    b"%ZZ",
    b"%E0%A4%A",
    b"\xc3\xa9",
    b"\xe2\x80\x8b",
    b"\xc2\xa0",
    b"\xf0\x9f\x98\x80",
    b"\xef\xbb\xbf",
    b"\xff",
    b"\xc3",
    b"\xed\xa0\x80",
    b"0",
    b"-1",
    b"9223372036854775807",
    b"-9223372036854775808",
    b"18446744073709551616",
    b"99999999999999999999999999",
    b"1e309",
    b"NaN",
    b"inf",
    b"0x7fffffff",
    b"4294967296",
    b"../",
    b"..\\",
    b"/",
    b"\\",
    b"\"",
    b"'",
    b"<",
    b">",
    b"&",
    b"&amp;",
    b"&#x0;",
    b"&#1114112;",
    b"]]>",
    b"<![CDATA[",
    b"<!--",
    b"{",
    b"}",
    b"[",
    b"]",
    b":",
    b",",
    b";",
    b"=",
    b"#",
    b"?",
    b"@",
    b"|",
    b"concat:",
    b"file:",
    b"pipe:0",
    b"-i",
    b"null",
    b"true",
];

/// One havoc step on `data`.
fn step(data: &mut Vec<u8>, rng: &mut Rng, dict: &[Vec<u8>], other: &[u8], max_len: usize) {
    let len = data.len();
    let token = |rng: &mut Rng| -> Vec<u8> {
        if !dict.is_empty() && rng.chance(2) {
            dict[rng.below(dict.len())].clone()
        } else {
            NASTY[rng.below(NASTY.len())].to_vec()
        }
    };
    match rng.below(14) {
        // Flip a bit.
        0 if len > 0 => {
            let i = rng.below(len);
            data[i] ^= 1 << rng.below(8);
        }
        // Overwrite a byte.
        1 if len > 0 => {
            let i = rng.below(len);
            data[i] = rng.next_u64() as u8;
        }
        // Insert a random byte.
        2 => {
            let i = rng.below(len + 1);
            data.insert(i, rng.next_u64() as u8);
        }
        // Delete a range.
        3 if len > 0 => {
            let i = rng.below(len);
            let n = 1 + rng.below((len - i).min(32));
            data.drain(i..i + n);
        }
        // Duplicate a range (once or many times: quadratic parsers show here).
        4 if len > 0 => {
            let i = rng.below(len);
            let n = 1 + rng.below((len - i).min(64));
            let piece = data[i..i + n].to_vec();
            let times = if rng.chance(8) {
                1 + rng.below(256)
            } else {
                1 + rng.below(3)
            };
            let at = rng.below(len + 1);
            let mut ins = Vec::with_capacity(piece.len() * times);
            for _ in 0..times {
                ins.extend_from_slice(&piece);
            }
            data.splice(at..at, ins);
        }
        // Insert a token.
        5 | 6 => {
            let t = token(rng);
            let at = rng.below(len + 1);
            data.splice(at..at, t);
        }
        // Overwrite with a token.
        7 if len > 0 => {
            let t = token(rng);
            let at = rng.below(len);
            let end = (at + t.len()).min(len);
            data.splice(at..end, t);
        }
        // Nudge an ASCII digit, or grow a number.
        8 if len > 0 => {
            let start = rng.below(len);
            if let Some(i) = (start..len).find(|&i| data[i].is_ascii_digit()) {
                if rng.chance(3) {
                    let digits = b"9999999999999999999".to_vec();
                    data.splice(i..i, digits);
                } else {
                    data[i] = b'0' + rng.below(10) as u8;
                }
            }
        }
        // Splice with another corpus entry.
        9 if !other.is_empty() => {
            let cut = rng.below(len + 1);
            let from = rng.below(other.len());
            data.truncate(cut);
            data.extend_from_slice(&other[from..]);
        }
        // Swap two ranges' worth of lines.
        10 if len > 1 => {
            let i = rng.below(len);
            let j = rng.below(len);
            data.swap(i, j);
        }
        // Truncate.
        11 if len > 0 => {
            data.truncate(rng.below(len));
        }
        // Repeat one byte many times.
        12 => {
            let b = if len > 0 {
                data[rng.below(len)]
            } else {
                rng.next_u64() as u8
            };
            let n = 1 + rng.below(512);
            let at = rng.below(len + 1);
            data.splice(at..at, std::iter::repeat_n(b, n));
        }
        // Replace a whole line with a token.
        _ => {
            let t = token(rng);
            let at = rng.below(len + 1);
            let end = data[at..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(len, |p| at + p);
            data.splice(at..end, t);
        }
    }
    if data.len() > max_len {
        data.truncate(max_len);
    }
}

/// Mutate `base` with a stack of 1..=16 havoc steps.
pub fn mutate(
    base: &[u8],
    rng: &mut Rng,
    dict: &[Vec<u8>],
    other: &[u8],
    max_len: usize,
) -> Vec<u8> {
    let mut data = base.to_vec();
    let steps = 1 << rng.below(5);
    for _ in 0..steps {
        step(&mut data, rng, dict, other, max_len);
    }
    data
}

/// A libFuzzer dictionary file: one `"token"` per line with `\xNN`, `\\` and
/// `\"` escapes; `name="token"` and `#` comments allowed.
pub fn parse_dict(text: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(open) = line.find('"') else { continue };
        let Some(close) = line.rfind('"') else {
            continue;
        };
        if close <= open {
            continue;
        }
        let body = &line.as_bytes()[open + 1..close];
        let mut tok = Vec::with_capacity(body.len());
        let mut i = 0;
        while i < body.len() {
            if body[i] == b'\\' && i + 1 < body.len() {
                match body[i + 1] {
                    b'x' if i + 3 < body.len() => {
                        let hex = std::str::from_utf8(&body[i + 2..i + 4]).unwrap_or("");
                        if let Ok(b) = u8::from_str_radix(hex, 16) {
                            tok.push(b);
                            i += 4;
                            continue;
                        }
                        tok.push(b'\\');
                        i += 1;
                    }
                    c @ (b'\\' | b'"') => {
                        tok.push(c);
                        i += 2;
                    }
                    b'n' => {
                        tok.push(b'\n');
                        i += 2;
                    }
                    b'r' => {
                        tok.push(b'\r');
                        i += 2;
                    }
                    b't' => {
                        tok.push(b'\t');
                        i += 2;
                    }
                    _ => {
                        tok.push(b'\\');
                        i += 1;
                    }
                }
            } else {
                tok.push(body[i]);
                i += 1;
            }
        }
        if !tok.is_empty() {
            out.push(tok);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rng_and_mutator_are_deterministic_for_a_seed() {
        let run = |seed| {
            let mut rng = Rng::new(seed);
            (0..50)
                .map(|_| {
                    mutate(
                        b"#EXTM3U\n#EXTINF:4.0,\nseg_00001.ts\n",
                        &mut rng,
                        &[],
                        b"abc",
                        4096,
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(run(7), run(7));
        assert_ne!(run(7), run(8));
    }

    #[test]
    fn mutations_respect_the_length_cap() {
        let mut rng = Rng::new(1);
        let mut data = b"0123456789".to_vec();
        for _ in 0..2000 {
            data = mutate(&data, &mut rng, &[], b"xyz", 64);
            assert!(data.len() <= 64);
        }
    }

    #[test]
    fn dictionaries_parse_escapes() {
        let d = parse_dict("# c\nkw=\"a\\x00b\"\n\"q\\\"\\\\\"\n\n\"\"\n");
        assert_eq!(d, vec![b"a\0b".to_vec(), b"q\"\\".to_vec()]);
    }
}
