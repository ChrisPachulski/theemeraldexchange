//! What a long description says about the title without stating a limit:
//! roughly when it was made or seen, whether it was a film or a show, and
//! whether the writer is after one half-remembered title or a list of
//! recommendations. All of it only nudges the ranking; people misremember.

use super::text;

/// "From the late 70s", "saw it in the early 90s", "about 15 years ago".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Era {
    pub from: i32,
    pub to: i32,
    /// The writer saw it then, so it was made then or some time before.
    pub seen: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hints {
    pub eras: Vec<Era>,
    pub says_film: bool,
    pub says_show: bool,
    /// One particular title is meant, not titles of a kind.
    pub remembered: bool,
}

/// Cues of a half-remembered title, and of a call for recommendations.
#[rustfmt::skip]
const REMEMBERED: &[&str] = &[
    "remember", "forgot", "forget", "recall", "tomt", "trailer", "vhs", "childhood",
    "blockbuster", "cable", "watched it", "saw it", "seen it", "i saw", "i watched", "ago",
    "name of", "the name", "what movie", "what film", "what was", "trying to find", "there was",
    "there is this", "theres this", "one scene", "a scene", "ends with", "at the end",
];
#[rustfmt::skip]
const ASKING: &[&str] = &[
    "movies", "films", "recommend", "recommendation", "recommendations", "recommended", "suggest",
    "suggestion", "suggestions", "similar", "something like", "in the mood", "shows",
    "documentaries", "comedies", "thrillers", "dramas", "horrors", "flicks", "anything like",
    "favorite", "favourite",
];
#[rustfmt::skip]
const SHOW: &[&str] = &[
    "show", "shows", "series", "episode", "episodes", "sitcom", "cartoon", "anime", "miniseries",
];
const FILM: &[&str] = &["movie", "movies", "film", "films", "flick"];
/// Words before a date that make it the date of watching.
#[rustfmt::skip]
const SEEN: &[&str] = &[
    "saw", "seen", "watched", "watch", "remember", "rented", "kid", "child", "childhood",
    "younger", "tv", "television", "vhs", "dvd", "when", "school", "aired", "cable", "theater",
    "theaters", "growing",
];
/// ... and that make it the date of the title after all.
const MADE: &[&str] = &["made", "released", "set", "from", "filmed", "produced"];

/// Read the hints out of a description.
pub fn read(query: &str, now_year: i32) -> Hints {
    let flat = format!(" {} ", text::words(query).join(" "));
    let count = |cues: &[&str]| -> usize {
        cues.iter()
            .map(|c| flat.matches(&format!(" {c} ")).count())
            .sum()
    };
    let mut eras = Vec::new();
    for sentence in query.split(['.', '!', '?', '\n']) {
        read_eras(&text::words(sentence), now_year, &mut eras);
    }
    Hints {
        eras,
        says_film: count(FILM) > 0,
        says_show: count(SHOW) > 0,
        remembered: count(REMEMBERED) >= count(ASKING),
    }
}

fn read_eras(words: &[String], now_year: i32, out: &mut Vec<Era>) {
    for (i, w) in words.iter().enumerate() {
        let before = |n: usize| words[i.saturating_sub(n)..i].iter().map(String::as_str);
        if w == "ago" {
            // "15 years ago", "5-6 years ago", "20+ years or so ago".
            if !before(4).any(|b| matches!(b, "years" | "yrs" | "year")) {
                continue;
            }
            let n: Vec<i32> = before(6)
                .filter_map(|b| match b {
                    "ten" => Some(10),
                    "fifteen" => Some(15),
                    "twenty" => Some(20),
                    "thirty" => Some(30),
                    _ => b.parse().ok(),
                })
                .filter(|n| (1..=90).contains(n))
                .collect();
            if let (Some(&a), Some(&b)) = (n.iter().min(), n.iter().max()) {
                out.push(Era {
                    from: now_year - b - 1,
                    to: now_year - a + 1,
                    seen: true,
                });
            }
            continue;
        }
        let plural = w.strip_suffix('s');
        let Ok(number) = plural.unwrap_or(w).parse::<i32>() else {
            continue;
        };
        // "early", "mid" and "late", alone or as in "early to mid".
        let mut thirds: Vec<i32> = Vec::new();
        let mut at = i;
        while at > 0 {
            match words[at - 1].as_str() {
                "early" => thirds.push(0),
                "mid" | "middle" => thirds.push(3),
                "late" => thirds.push(6),
                "to" | "or" | "the" => {}
                _ => break,
            }
            at -= 1;
        }
        let decade = match number {
            // "a man in his 50s" is an age.
            50..=90 if before(3).any(|b| matches!(b, "his" | "her" | "their" | "my")) => continue,
            50..=90 if number % 10 == 0 => plural.map(|_| 1900 + number),
            1920..=2090 if number % 10 == 0 && (plural.is_some() || !thirds.is_empty()) => {
                Some(number)
            }
            _ => None,
        };
        let (from, to) = match decade {
            Some(d) => {
                let first = thirds.iter().min().map_or(0, |&t| t);
                let last = thirds.iter().max().map_or(9, |&t| t + 3);
                (d + first, d + last)
            }
            None if plural.is_none() && (1920..=now_year).contains(&number) => (number, number),
            None => continue,
        };
        let seen = before(10).any(|b| SEEN.contains(&b)) && !before(4).any(|b| MADE.contains(&b));
        out.push(Era { from, to, seen });
    }
}

impl Hints {
    /// How well a year fits the best of the eras, 0..1; 0 without any.
    /// Falls off quickly after an era (nobody saw a film before it was
    /// made), slowly before one that only says when it was seen.
    pub fn era_fit(&self, year: i32) -> f32 {
        if self.eras.is_empty() {
            return 0.0;
        }
        if year == 0 {
            return 0.3;
        }
        let fit = |e: &Era| {
            let early = (e.from - year).max(0) as f32 / if e.seen { 12.0 } else { 4.0 };
            let late = (year - e.to).max(0) as f32 / 2.5;
            (-early - late).exp()
        };
        self.eras.iter().map(fit).fold(0.0, f32::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eras(q: &str) -> Vec<(i32, i32, bool)> {
        read(q, 2026)
            .eras
            .iter()
            .map(|e| (e.from, e.to, e.seen))
            .collect()
    }

    #[test]
    fn dates_of_making_and_of_watching() {
        assert_eq!(
            eras("I saw it in the early 90's on tv"),
            [(1990, 1993, true)]
        );
        assert_eq!(
            eras("a horror film from the late 1970s"),
            [(1976, 1979, false)]
        );
        assert_eq!(eras("early to mid 2000s comedy"), [(2000, 2006, false)]);
        assert_eq!(eras("early/mid 2000 thriller"), [(2000, 2006, false)]);
        assert_eq!(eras("released around 2011"), [(2011, 2011, false)]);
        assert_eq!(
            eras("I watched this about 5-6 years ago"),
            [(2019, 2022, true)]
        );
        assert_eq!(
            eras("My grandmother rented it in the 80s. It was made in the 70s"),
            [(1980, 1989, true), (1970, 1979, false)]
        );
    }

    #[test]
    fn numbers_that_are_not_dates() {
        for q in [
            "a man in his 60s robs a bank",
            "there were 12 of them",
            "in the year 2525",
            "long ago in a galaxy",
            "he pays 500 dollars",
        ] {
            assert_eq!(eras(q), [], "{q}");
        }
    }

    #[test]
    fn era_fit_prefers_older_over_newer_when_only_seen_then() {
        let h = read("saw it as a kid in the early 90s", 2026);
        assert_eq!(h.era_fit(1992), 1.0);
        assert!(h.era_fit(1985) > 0.6);
        assert!(h.era_fit(2000) < 0.1);
        assert_eq!(read("a man and his dog", 2026).era_fit(1990), 0.0);
    }

    #[test]
    fn one_title_or_many() {
        assert!(read("I saw this movie as a kid, a boy finds a robot", 2026).remembered);
        assert!(!read("Recommend me movies similar to Heat", 2026).remembered);
        let h = read("a tv show where a detective solves cases", 2026);
        assert!(h.says_show && !h.says_film);
    }
}
