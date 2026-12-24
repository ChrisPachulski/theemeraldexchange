//! How a line, and what a member types, become comparable words, and the
//! keys the index is looked up by.
//!
//! Words are folded for case, accents and punctuation; contractions are
//! written out ("I'm" and "i am" are the same words) and small numbers
//! spelled. The stem drops endings, so "travels" finds "traveling".
//!
//! A key is one stem, or two adjacent ones where either is a [`COMMON`] word.
//! "you", "the" and "is" occur in most minutes of every film: looking them up
//! alone would read half the index to learn nothing, while a pair is rare
//! enough to be fast and says which words stood together.

use std::collections::HashSet;
use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub stem: String,
    pub common: bool,
}

/// Words too frequent in dialogue to look up alone, as stems.
static COMMON: LazyLock<HashSet<String>> = LazyLock::new(|| {
    "i you he she it we they me him her us them my your his our their a an the and or but if of \
     to in on at for with from by as is am are was were be been do did does have has had will \
     would can could should not no yes what who how when where why that this these those there \
     here just so up out about all go get got know like come good one now oh well right okay ok \
     let see think want tel say look back need time take make him gon some mr more too very then \
     than down hey really an off over because into only man way thing"
        .split_whitespace()
        .map(stem)
        .collect()
});

/// "n't" and the like, written out. The apostrophe is already straight.
fn expand(word: &str, out: &mut Vec<String>) {
    let mut two = |a: &str, b: &str| {
        out.push(a.into());
        out.push(b.into());
    };
    match word {
        "won't" | "wont" => return two("will", "not"),
        "can't" | "cant" | "cannot" => return two("can", "not"),
        "shan't" => return two("shall", "not"),
        "ain't" | "aint" => return two("is", "not"),
        "let's" => return two("let", "us"),
        "gonna" => return two("going", "to"),
        "wanna" => return two("want", "to"),
        "gotta" => return two("got", "to"),
        "im" => return two("i", "am"),
        "ive" => return two("i", "have"),
        "youre" => return two("you", "are"),
        "thats" => return two("that", "is"),
        "dont" | "didnt" | "doesnt" | "isnt" | "wasnt" | "havent" | "couldnt" | "wouldnt"
        | "shouldnt" => return two(&word[..word.len() - 2], "not"),
        _ => {}
    }
    if let Some(stem) = word.strip_suffix("n't") {
        return two(stem, "not");
    }
    if let Some((stem, tail)) = word.rsplit_once('\'') {
        match tail {
            "re" => return two(stem, "are"),
            "ll" => return two(stem, "will"),
            "ve" => return two(stem, "have"),
            "m" => return two(stem, "am"),
            "d" => return two(stem, "would"),
            "s" => {
                return match stem {
                    "it" | "that" | "he" | "she" | "what" | "who" | "where" | "there" | "here"
                    | "how" | "when" | "why" | "everything" | "nothing" | "something" => {
                        two(stem, "is")
                    }
                    _ => out.push(stem.into()),
                };
            }
            _ => {}
        }
    }
    let plain = word.replace('\'', "");
    out.push(match plain.parse::<usize>() {
        Ok(n) if n <= 20 && !plain.starts_with('0') || plain == "0" => NUMBERS[n].into(),
        _ => plain,
    });
}

const NUMBERS: [&str; 21] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
];

/// The word without its ending. Both sides go through it, so it only has to
/// be consistent, not right.
fn stem(word: &str) -> String {
    let vowel = |s: &str| s.contains(['a', 'e', 'i', 'o', 'u', 'y']);
    if !word.is_ascii() || word.len() < 4 {
        return word.into();
    }
    let mut w = word;
    if let Some(s) = w.strip_suffix("ies").or_else(|| w.strip_suffix("ied"))
        && s.len() >= 2
    {
        return format!("{s}y");
    }
    if let Some(s) = w.strip_suffix('s')
        && !s.ends_with(['s', 'u', 'i'])
    {
        w = s;
    }
    if let Some(s) = w.strip_suffix("ly")
        && s.len() >= 3
    {
        w = s;
    }
    if let Some(s) = w.strip_suffix("ing").or_else(|| w.strip_suffix("ed"))
        && s.len() >= 2
        && vowel(s)
    {
        w = s;
    }
    if let Some(s) = w.strip_suffix('e')
        && s.len() >= 3
    {
        w = s;
    }
    let b = w.as_bytes();
    if b.len() >= 3 && b[b.len() - 1] == b[b.len() - 2] {
        w = &w[..w.len() - 1];
    }
    w.into()
}

/// Scripts written without spaces: each character stands as a word.
fn unspaced(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{0E00}'..='\u{0E7F}')
}

/// The words of `text`, in order.
pub fn words(text: &str) -> Vec<Word> {
    let mut raw: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String| {
        let word = cur.trim_matches('\'');
        if !word.is_empty() {
            expand(word, &mut raw);
        }
        cur.clear();
    };
    let mut take = |c: char| match c {
        '\'' | '\u{2018}' | '\u{2019}' | '\u{02BC}' | '`' => cur.push('\''),
        c if c.is_ascii_alphanumeric() => cur.push(c.to_ascii_lowercase()),
        c if unspaced(c) => {
            flush(&mut cur);
            cur.push(c);
            flush(&mut cur);
        }
        c if c.is_alphanumeric() => cur.extend(c.to_lowercase()),
        _ => flush(&mut cur),
    };
    if text.is_ascii() {
        text.chars().for_each(&mut take);
    } else {
        text.nfkd()
            .filter(|c| !is_combining_mark(*c))
            .for_each(&mut take);
    }
    flush(&mut cur);
    raw.into_iter()
        .filter(|w| !w.is_empty())
        .map(|text| {
            let stem = stem(&text);
            let common = COMMON.contains(&stem);
            Word { text, stem, common }
        })
        .collect()
}

/// The distinct index keys of a run of words.
pub fn keys(words: &[Word]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut add = |k: String| {
        if seen.insert(k.clone()) {
            out.push(k);
        }
    };
    for (i, w) in words.iter().enumerate() {
        if !w.common {
            add(w.stem.clone());
        }
        if let Some(next) = words.get(i + 1)
            && (w.common || next.common)
        {
            add(format!("{}_{}", w.stem, next.stem));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stems(s: &str) -> String {
        words(s)
            .into_iter()
            .map(|w| w.stem)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn case_accents_punctuation_and_contractions_fold_together() {
        for (a, b) in [
            ("CAF\u{C9}, d\u{e9}j\u{e0} vu!", "cafe deja vu"),
            (
                "I\u{2019}m gonna go; you\u{2019}re not.",
                "i am going to go you are not",
            ),
            ("Don't", "do not"),
            ("dont", "do not"),
            ("It's 7 o'clock", "it is seven oclock"),
            ("John's traveling", "john travels"),
            ("'Quoted'", "quoted"),
        ] {
            assert_eq!(stems(a), stems(b), "{a}");
        }
    }

    #[test]
    fn endings_meet() {
        for (a, b) in [
            ("making", "makes"),
            ("stopped", "stop"),
            ("falling", "falls"),
            ("hopes", "hoping"),
            ("tries", "tried"),
            ("killed", "kill"),
            ("slowly", "slow"),
        ] {
            assert_eq!(stems(a), stems(b), "{a}");
        }
        assert_eq!(stems("this"), "this");
        assert_eq!(stems("king sing red"), "king sing red");
    }

    #[test]
    fn common_words_are_only_keys_in_pairs() {
        let k = keys(&words("You're a wizard, Harry"));
        assert_eq!(k, ["you_are", "are_a", "a_wizard", "wizard", "harry"]);
    }

    #[test]
    fn unspaced_scripts_split_by_character() {
        assert_eq!(stems("\u{4F60}\u{597D}"), "\u{4F60} \u{597D}");
    }
}
