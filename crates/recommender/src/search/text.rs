//! Text plumbing shared by the request parser and the in-memory index:
//! folding, tokens, a light stemmer, title keys and bounded edit distance.
//! Both sides of every lookup go through the same functions, so the rules only
//! have to be consistent, not linguistically right.

/// Lowercase and strip the accents TMDB titles and names commonly carry
/// ("Amélie" is typed "amelie"). Other scripts pass through untouched.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'à'..='å' | 'À'..='Å' | 'ā' | 'ă' | 'ą' => out.push('a'),
            'ç' | 'Ç' | 'ć' | 'č' => out.push('c'),
            'è'..='ë' | 'È'..='Ë' | 'ē' | 'ę' | 'ě' => out.push('e'),
            'ì'..='ï' | 'Ì'..='Ï' | 'ī' | 'ı' => out.push('i'),
            'ñ' | 'Ñ' | 'ń' | 'ň' => out.push('n'),
            'ò'..='ö' | 'Ò'..='Ö' | 'ø' | 'Ø' | 'ō' | 'ő' => out.push('o'),
            'ù'..='ü' | 'Ù'..='Ü' | 'ū' | 'ů' | 'ű' => out.push('u'),
            'ý' | 'ÿ' | 'Ý' => out.push('y'),
            'š' | 'Š' | 'ś' => out.push('s'),
            'ž' | 'Ž' | 'ź' | 'ż' => out.push('z'),
            'ł' | 'Ł' => out.push('l'),
            'ß' => out.push_str("ss"),
            'æ' | 'Æ' => out.push_str("ae"),
            'œ' | 'Œ' => out.push_str("oe"),
            '&' => out.push_str(" and "),
            // Apostrophes vanish so "haven't" and "havent" are one token.
            '\'' | '’' | '‘' | '`' => {}
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// Folded alphanumeric runs.
pub fn words(s: &str) -> Vec<String> {
    fold(s)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// The key a title or person name is looked up by: folded words with no
/// separators and no leading article, so "Spider-Man", "spiderman" and
/// "the spider man" all meet.
pub fn squash(s: &str) -> String {
    let w = words(s);
    let skip = usize::from(w.len() > 1 && matches!(w[0].as_str(), "the" | "a" | "an"));
    w[skip..].concat()
}

/// FNV-1a: the index keeps hashes instead of half a million key strings.
pub fn hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Hashes of `s` and of `s` with each single character removed. Two strings
/// within one edit share at least one of these (the symmetric-delete trick).
pub fn delete_hashes(s: &str) -> Vec<u64> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = vec![hash(s)];
    let mut buf = String::with_capacity(s.len());
    for skip in 0..chars.len() {
        buf.clear();
        buf.extend(
            chars
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != skip)
                .map(|(_, c)| c),
        );
        out.push(hash(&buf));
    }
    out
}

/// Damerau-Levenshtein (adjacent transpositions count once), or None past `max`.
pub fn edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut prev2: Vec<usize> = vec![0; b.len() + 1];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                cur[j] = cur[j].min(prev2[j - 2] + 1);
            }
        }
        if cur.iter().min().is_some_and(|&m| m > max) {
            return None;
        }
        prev2 = prev;
        prev = cur;
    }
    (prev[b.len()] <= max).then_some(prev[b.len()])
}

/// How many typos a word of this length is allowed: short words change
/// meaning with one letter ("war"/"car").
pub fn typo_budget(len: usize) -> usize {
    match len {
        0..=4 => 0,
        5..=8 => 1,
        _ => 2,
    }
}

/// Words that carry no meaning for lexical matching.
pub fn is_stopword(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "the"
            | "and"
            | "or"
            | "of"
            | "to"
            | "in"
            | "on"
            | "at"
            | "for"
            | "with"
            | "by"
            | "from"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "it"
            | "its"
            | "this"
            | "that"
            | "these"
            | "those"
            | "as"
            | "but"
            | "not"
            | "no"
            | "his"
            | "her"
            | "he"
            | "she"
            | "they"
            | "their"
            | "them"
            | "who"
            | "whom"
            | "which"
            | "what"
            | "when"
            | "where"
            | "while"
            | "has"
            | "have"
            | "had"
            | "will"
            | "can"
            | "into"
            | "about"
            | "after"
            | "before"
            | "up"
            | "out"
            | "so"
            | "than"
            | "then"
            | "him"
            | "i"
            | "we"
            | "you"
            | "my"
            | "our"
            | "me"
            | "us"
            | "your"
            | "s"
            | "t"
            | "do"
            | "does"
            | "did"
            | "one"
            | "all"
            | "there"
            | "if"
            | "also"
            | "must"
            | "over"
    )
}

/// A deliberately small suffix stripper: plurals, -ing, -ed, -ly. "chefs" and
/// "chef", "cooking" and "cooks" meet; it never has to produce a real word.
pub fn stem(w: &str) -> String {
    if w.len() <= 3 || !w.is_ascii() {
        return w.to_string();
    }
    let mut s = w.to_string();
    if let Some(base) = s.strip_suffix("ies").filter(|b| b.len() >= 2) {
        s = format!("{base}y");
    } else if s.ends_with("sses")
        || s.ends_with("shes")
        || s.ends_with("ches")
        || s.ends_with("xes")
    {
        s.truncate(s.len() - 2);
    } else if s.ends_with('s') && !s.ends_with("ss") && !s.ends_with("us") && !s.ends_with("is") {
        s.pop();
    }
    for suffix in ["ingly", "edly", "ing", "ed", "ly"] {
        if let Some(base) = s.strip_suffix(suffix)
            && base.len() >= 3
            && base.chars().any(|c| "aeiouy".contains(c))
        {
            let mut base = base.to_string();
            // "running" -> "run", but keep "ll"/"ss"/"zz" ("killing" -> "kill").
            let b = base.as_bytes();
            if b.len() >= 2 && b[b.len() - 1] == b[b.len() - 2] && !b"lsz".contains(&b[b.len() - 1])
            {
                base.pop();
            }
            s = base;
            break;
        }
    }
    // "comedy"/"comedies"/"comedi", "dance"/"dancing" -> one form.
    while s.len() > 4 && s.ends_with(['e', 'y', 'i']) {
        s.pop();
    }
    s
}

/// Stemmed, stopword-free terms of free text, in order (duplicates kept).
pub fn terms(s: &str) -> Vec<String> {
    words(s)
        .iter()
        .filter(|w| !is_stopword(w))
        .map(|w| stem(w))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squash_meets_across_punctuation_and_articles() {
        assert_eq!(squash("Spider-Man"), squash("the spiderman"));
        assert_eq!(squash("WALL·E"), "walle");
        assert_eq!(squash("Amélie"), "amelie");
        assert_eq!(squash("The"), "the");
        assert_eq!(squash("Fast & Furious"), "fastandfurious");
    }

    #[test]
    fn stems_meet() {
        for (a, b) in [
            ("chefs", "chef"),
            ("cooking", "cooks"),
            ("comedies", "comedy"),
            ("zombies", "zombie"),
            ("robots", "robot"),
            ("heists", "heist"),
            ("killing", "kills"),
            ("dancing", "dance"),
            ("witches", "witch"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} / {b}");
        }
        assert_eq!(stem("bus"), "bus");
        assert_eq!(stem("boss"), "boss");
    }

    #[test]
    fn edit_distance_is_bounded_and_counts_swaps_once() {
        assert_eq!(edit_distance("matrix", "matrx", 1), Some(1));
        assert_eq!(edit_distance("hanks", "hakns", 1), Some(1));
        assert_eq!(edit_distance("jurassic", "jurasic", 2), Some(1));
        assert_eq!(edit_distance("alien", "aliens", 1), Some(1));
        assert_eq!(edit_distance("comedy", "horror", 2), None);
        assert_eq!(edit_distance("", "ab", 1), None);
    }

    #[test]
    fn delete_hashes_overlap_within_one_edit() {
        let overlap = |a: &str, b: &str| {
            let b = delete_hashes(b);
            delete_hashes(a).iter().any(|h| b.contains(h))
        };
        assert!(overlap("tomhanks", "tomhancks"));
        assert!(overlap("matrix", "matrox"));
        assert!(!overlap("matrix", "martin"));
    }
}
