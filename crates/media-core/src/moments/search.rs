//! Finding a remembered line.
//!
//! 1. The query's keys ([`super::words`]) are looked up rarest first, reading
//!    whole lists while they stay short; longer ones are read only where a
//!    short one already matched. Every passage gets the rarity of the keys it
//!    holds, so one or two wrong words cost a passage only their own keys.
//! 2. The [`READ`] best passages are read and the query is laid against their
//!    words: in order, forgiving a wrong, missing or extra word, and as a bag
//!    of words standing close together. Lines are compared as one run of
//!    words, so one that spans two or three cues is no different.
//!
//! The whole line word for word comes first, then closeness, and rare words
//! weigh more than common ones throughout.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::store::{Cue, OVERLAP_WORDS, PASSAGE_BITS, Store, unpack};
use super::words::{self, Word};

/// Fewer words than this is a title or a name, not a line.
pub const MIN_WORDS: usize = 3;
/// Words of a query that are used.
const MAX_WORDS: usize = 40;
/// Rowids read by step 1 from lists read whole.
const LIST_BUDGET: i64 = 10_000;
/// Longer lists consulted where a short one matched.
const LONG_LISTS: usize = 4;
/// Passages whose text is compared.
const READ: usize = 60;
/// And up to this many while they tie for the best.
const READ_TIED: usize = 300;
/// Two hits this close in one file are one moment.
const SAME_MOMENT_MS: u32 = 20_000;
/// From here up most of the line is there, in place.
const CLOSE_SCORE: f32 = 0.45;
/// Below this the words are elsewhere: better no answer than a wrong one.
/// Both measured on the development questions, alone and among 32,012 files.
const MIN_SCORE: f32 = 0.25;
/// Guesses shown when nothing is close.
const GUESSES: usize = 3;
/// How long a cue may be before its start stops standing for its middle.
const LONG_CUE_MS: u32 = 8_000;

/// How sure a hit is. `Guess` (the gist rather than the words) is given only
/// when nothing better was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Fidelity {
    Guess,
    Close,
    /// Word for word.
    Exact,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub file_id: i64,
    pub start_ms: u32,
    pub end_ms: u32,
    pub text: String,
    /// 0 to 1; 1 is every word in order.
    pub score: f32,
    pub fidelity: Fidelity,
}

struct Term {
    word: Word,
    weight: f32,
}

impl Store {
    /// The best moments for `query`, best first, at most `limit`.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<Hit>, sqlx::Error> {
        let mut said = words::words(query);
        said.truncate(MAX_WORDS);
        if said.len() < MIN_WORDS {
            return Ok(vec![]);
        }
        let (counts, total) = self.counts_of(&words::keys(&said)).await?;
        let best = self.candidates(&counts, total).await?;
        if best.is_empty() {
            return Ok(vec![]);
        }
        let terms: Vec<Term> = said
            .into_iter()
            .map(|word| {
                let n = counts.iter().find(|(k, _)| *k == word.stem).map(|c| c.1);
                let weight = match n {
                    _ if word.common => 0.5,
                    Some(n) => 1.0 + 2.0 * rarity(n, total) / rarity(1, total),
                    None => 1.0,
                };
                Term { word, weight }
            })
            .collect();
        let blocks = self.blocks(&best).await?;
        let hits = tokio::task::spawn_blocking(move || rank(&terms, &best, &blocks, limit)).await;
        Ok(hits.unwrap_or_default())
    }

    /// How many passages hold each key (the unknown ones left out), rarest
    /// first, and how many passages there are.
    async fn counts_of(&self, keys: &[String]) -> Result<(Vec<(String, i64)>, i64), sqlx::Error> {
        let mut counts: Vec<(String, i64)> =
            sqlx::query_as("SELECT key, n FROM keys WHERE key IN (SELECT value FROM json_each(?))")
                .bind(serde_json::to_string(keys).unwrap_or_else(|_| "[]".into()))
                .fetch_all(&self.pool)
                .await?;
        counts.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let blocks: Option<i64> = sqlx::query_scalar("SELECT MAX(id) FROM blocks")
            .fetch_one(&self.pool)
            .await?;
        Ok((counts, (blocks.unwrap_or(0) << PASSAGE_BITS).max(1)))
    }

    /// For each FTS5 expression the rowids of the passages it matches,
    /// ascending.
    async fn passages(&self, expressions: &[String]) -> Result<Vec<Vec<i64>>, sqlx::Error> {
        // One text value a list: a row for each rowid would cost more than
        // the lookup.
        let lists: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT key, (SELECT group_concat(rowid) FROM passages WHERE passages MATCH value) \
             FROM json_each(?)",
        )
        .bind(serde_json::to_string(expressions).unwrap_or_else(|_| "[]".into()))
        .fetch_all(&self.pool)
        .await?;
        let mut out = vec![vec![]; expressions.len()];
        for (at, ids) in lists {
            let ids = ids.unwrap_or_default();
            out[at as usize] = ids.split(',').filter_map(|id| id.parse().ok()).collect();
        }
        Ok(out)
    }

    /// The passages most of the query's rarity is in, best first.
    async fn candidates(
        &self,
        counts: &[(String, i64)],
        total: i64,
    ) -> Result<Vec<i64>, sqlx::Error> {
        // The rarest lists are read whole while they stay short. The first is
        // read whatever its length, and a second to go with it: the rarest
        // key may be the misremembered word.
        let mut read = 0;
        let short = counts
            .iter()
            .enumerate()
            .take_while(|(i, (_, n))| {
                read += n;
                *i == 0 || read <= LIST_BUDGET || (*i == 1 && *n <= 2 * LIST_BUDGET)
            })
            .count();
        let quoted: Vec<String> = counts.iter().map(|(k, _)| format!("\"{k}\"")).collect();
        let near = quoted[..short].join(" OR ");
        let expressions: Vec<String> = quoted
            .iter()
            .enumerate()
            .take(short + LONG_LISTS)
            .map(|(i, key)| match i < short {
                true => key.clone(),
                false => format!("{key} AND ({near})"),
            })
            .collect();
        let mut scores: HashMap<i64, f32> = HashMap::new();
        for (ids, (_, n)) in self.passages(&expressions).await?.iter().zip(counts) {
            for id in ids {
                *scores.entry(*id).or_default() += rarity(*n, total);
            }
        }
        let mut best: Vec<(i64, f32)> = scores.into_iter().collect();
        let by = |a: &(i64, f32), b: &(i64, f32)| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0));
        if best.len() > READ_TIED {
            best.select_nth_unstable_by(READ_TIED, by);
            best.truncate(READ_TIED);
        }
        best.sort_unstable_by(by);
        // A line of common words has all its keys in many passages, and only
        // reading tells which one says it.
        let tied = best.partition_point(|b| b.1 >= best[0].1 * 0.999);
        best.truncate(READ.max(tied));
        Ok(best.into_iter().map(|b| b.0).collect())
    }

    /// The blocks those passages are in, and the next one where a passage
    /// ends its block.
    async fn blocks(&self, passages: &[i64]) -> Result<Blocks, sqlx::Error> {
        let last = (1 << PASSAGE_BITS) - 1;
        let mut ids: HashSet<i64> = HashSet::new();
        for p in passages {
            ids.insert(p >> PASSAGE_BITS);
            if p & last == last {
                ids.insert((p >> PASSAGE_BITS) + 1);
            }
        }
        let ids: Vec<i64> = ids.into_iter().collect();
        let rows: Vec<(i64, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT id, file_id, body FROM blocks WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into()))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|(id, f, b)| (id, (f, b))).collect())
    }
}

type Blocks = HashMap<i64, (i64, Vec<u8>)>;

fn rarity(n: i64, total: i64) -> f32 {
    (1.0 + total as f32 / n.max(1) as f32).ln()
}

fn rank(terms: &[Term], passages: &[i64], blocks: &Blocks, limit: usize) -> Vec<Hit> {
    // By block, so each is inflated once.
    let mut wanted: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
    for p in passages {
        let n = (p & ((1 << PASSAGE_BITS) - 1)) as u8;
        wanted.entry(p >> PASSAGE_BITS).or_default().push(n);
    }
    let mut hits: Vec<Hit> = Vec::new();
    for (id, ns) in wanted {
        let Some((file_id, body)) = blocks.get(&id) else {
            continue;
        };
        let Some(mut cues) = unpack(body) else {
            continue;
        };
        let own = cues.len();
        if ns.contains(&((1 << PASSAGE_BITS) - 1))
            && let Some((next_file, next)) = blocks.get(&(id + 1))
            && next_file == file_id
        {
            cues.extend(unpack(next).unwrap_or_default());
        }
        for n in ns {
            let from = cues[..own].partition_point(|c| c.passage < n);
            let to = cues[..own].partition_point(|c| c.passage <= n);
            hits.extend(judge(terms, *file_id, &cues, from, to));
        }
    }
    hits.retain(|h| h.score >= MIN_SCORE);
    hits.sort_by(|a, b| {
        b.fidelity
            .cmp(&a.fidelity)
            .then(b.score.total_cmp(&a.score))
            // Alone on screen before buried in a speech.
            .then(a.text.len().cmp(&b.text.len()))
            .then(b.file_id.cmp(&a.file_id))
            .then(a.start_ms.cmp(&b.start_ms))
    });
    let limit = match hits.first() {
        Some(best) if best.fidelity == Fidelity::Guess => limit.min(GUESSES),
        _ => {
            hits.retain(|h| h.fidelity > Fidelity::Guess);
            limit
        }
    };
    let mut out: Vec<Hit> = Vec::new();
    for h in hits {
        if out.len() == limit {
            break;
        }
        let same =
            |o: &Hit| o.file_id == h.file_id && o.start_ms.abs_diff(h.start_ms) < SAME_MOMENT_MS;
        if !out.iter().any(same) {
            out.push(h);
        }
    }
    out
}

/// A run of text words and how well the query fits it.
#[derive(Clone, Copy, Default)]
struct Fit {
    score: f32,
    from: usize,
    to: usize,
}

/// The best moment of one passage: cues `from..to` and the first words after.
fn judge(terms: &[Term], file_id: i64, cues: &[Cue], from: usize, to: usize) -> Option<Hit> {
    let mut text: Vec<(usize, Word)> = Vec::new();
    let mut beyond = 0;
    for (i, c) in cues.iter().enumerate().skip(from) {
        if i >= to && beyond >= OVERLAP_WORDS {
            break;
        }
        for w in words::words(&c.line.text) {
            if i >= to {
                beyond += 1;
            }
            text.push((i, w));
        }
    }
    let total: f32 = terms.iter().map(|t| t.weight).sum();
    // likeness[query word][text word]
    let likeness: Vec<Vec<f32>> = terms
        .iter()
        .map(|t| text.iter().map(|(_, w)| alike(&t.word, w)).collect())
        .collect();
    let exact = (0..(text.len() + 1).saturating_sub(terms.len()))
        .find(|&at| (0..terms.len()).all(|i| terms[i].word.text == text[at + i].1.text));
    let (score, fit) = match exact {
        Some(at) => (
            1.0,
            Fit {
                score: total,
                from: at,
                to: at + terms.len() - 1,
            },
        ),
        None => {
            let ordered = in_order(terms, &likeness, text.len());
            let close = close_together(terms, &likeness, text.len());
            let score = (0.5 * ordered.score + 0.5 * close.score) / total;
            // The run that explains more of the query says where it is.
            let fit = if ordered.score >= 0.8 * close.score {
                ordered
            } else {
                close
            };
            (score, fit)
        }
    };
    if fit.score <= 0.0 {
        return None;
    }
    // One telling word in common is a coincidence, not the gist.
    let telling = terms
        .iter()
        .zip(&likeness)
        .filter(|(t, like)| !t.word.common && like[fit.from..=fit.to].iter().any(|&l| l > 0.0))
        .count();
    if score < CLOSE_SCORE && telling < 2 {
        return None;
    }
    let (first, last) = (text[fit.from].0, text[fit.to].0);
    let cue = &cues[first].line;
    let shown = cue.end_ms - cue.start_ms;
    let start_ms = if shown > LONG_CUE_MS {
        let begins = text.iter().position(|(i, _)| *i == first).unwrap_or(0);
        let words = text.iter().filter(|(i, _)| *i == first).count().max(1);
        cue.start_ms + (shown as u64 * (fit.from - begins) as u64 / words as u64) as u32
    } else {
        cue.start_ms
    };
    Some(Hit {
        file_id,
        start_ms,
        end_ms: cues[last].line.end_ms,
        text: cues[first..=last]
            .iter()
            .map(|c| c.line.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        score,
        fidelity: match exact {
            Some(_) => Fidelity::Exact,
            None if score >= CLOSE_SCORE => Fidelity::Close,
            None => Fidelity::Guess,
        },
    })
}

/// 1 the same word, less for the same stem and for a slip of a letter or two.
fn alike(a: &Word, b: &Word) -> f32 {
    if a.text == b.text {
        return 1.0;
    }
    if a.stem == b.stem {
        return 0.9;
    }
    // A slip in the first letter is rare, and asking for it first spares
    // nearly every comparison.
    if a.text.as_bytes().first() != b.text.as_bytes().first() {
        return 0.0;
    }
    let (la, lb) = (a.text.len(), b.text.len());
    let slips = match la.min(lb) {
        0..5 => return 0.0,
        5..8 => 1,
        _ => 2,
    };
    if la.abs_diff(lb) <= slips && within(a.text.as_bytes(), b.text.as_bytes(), slips) {
        0.7
    } else {
        0.0
    }
}

/// Edit distance at most `max`.
fn within(a: &[u8], b: &[u8], max: usize) -> bool {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let here = (diagonal + usize::from(x != y))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = here;
        }
        if row.iter().all(|&d| d > max) {
            return false;
        }
    }
    row[b.len()] <= max
}

/// The best stretch of text holding the query's words in their order
/// (Smith-Waterman): a wrong, missing or extra word costs a little.
fn in_order(terms: &[Term], likeness: &[Vec<f32>], len: usize) -> Fit {
    const SLIP: f32 = 0.25;
    let mut best = Fit::default();
    let mut above = vec![Fit::default(); len + 1];
    for (i, t) in terms.iter().enumerate() {
        let mut row = vec![Fit::default(); len + 1];
        for j in 0..len {
            let like = likeness[i][j];
            let before = above[j];
            let mut here = Fit::default();
            if like > 0.0 {
                here = Fit {
                    score: before.score + like * t.weight,
                    from: if before.score > 0.0 { before.from } else { j },
                    to: j,
                };
            }
            for other in [before, above[j + 1], row[j]] {
                if other.score - SLIP > here.score {
                    here = Fit {
                        score: other.score - SLIP,
                        ..other
                    };
                }
            }
            if here.score > best.score {
                best = here;
            }
            row[j + 1] = here;
        }
        above = row;
    }
    best
}

/// The stretch of about the query's length holding most of its words, in any
/// order.
fn close_together(terms: &[Term], likeness: &[Vec<f32>], len: usize) -> Fit {
    let span = (terms.len() * 3 / 2).max(10);
    let mut best = Fit::default();
    for from in 0..len {
        if likeness.iter().all(|l| l[from] == 0.0) {
            continue;
        }
        let mut score = 0.0;
        let mut to = from;
        for (t, like) in terms.iter().zip(likeness) {
            let window = &like[from..len.min(from + span)];
            let found = window
                .iter()
                .enumerate()
                .fold((0, 0.0), |b, (i, &l)| if l > b.1 { (i, l) } else { b });
            if found.1 > 0.0 {
                score += found.1 * t.weight;
                to = to.max(from + found.0);
            }
        }
        if score > best.score {
            best = Fit { score, from, to };
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moments::store::Indexed;
    use crate::moments::text::Line;

    async fn store(files: &[(i64, &[&str])]) -> Store {
        let store = Store::open_memory().await.unwrap();
        for (file_id, lines) in files {
            let lines: Vec<Line> = lines
                .iter()
                .zip(0..)
                .map(|(text, i)| Line {
                    start_ms: i * 30_000,
                    end_ms: i * 30_000 + 3_000,
                    text: text.to_string(),
                })
                .collect();
            let file = Indexed {
                file_id: *file_id,
                status: "ok",
                ..Indexed::default()
            };
            store.put(&file, &lines).await.unwrap();
        }
        store
    }

    const FILMS: &[(i64, &[&str])] = &[
        (
            1,
            &[
                "You're a fool for traveling alone,",
                "so completely unprepared.",
                "You're lucky your blood's still flowing.",
                "What are you doing here?",
                "I'm looking for someone.",
            ],
        ),
        (
            2,
            &[
                "There is no reason to destroy the world.",
                "You broke my heart!",
                "Do you know what you are doing? Here it is, the caf\u{e9}.",
                "I will be back. Alone.",
            ],
        ),
    ];

    async fn first(store: &Store, q: &str) -> Option<(i64, u32)> {
        let hits = store.search(q, 3).await.unwrap();
        hits.first().map(|h| (h.file_id, h.start_ms / 30_000))
    }

    #[tokio::test]
    async fn a_line_is_found_exact_folded_misremembered_or_across_two_cues() {
        let s = store(FILMS).await;
        for (q, want) in [
            ("you broke my heart", (2, 1)),
            ("YOU BROKE MY HEART!!!", (2, 1)),
            ("you broke my hart", (2, 1)),
            ("she broke my heart", (2, 1)),
            ("the cafe here it is", (2, 2)),
            (
                "a fool for traveling alone so completely unprepared",
                (1, 0),
            ),
            ("only a fool travels alone, completely unprepared", (1, 0)),
            ("no reason for destroying this world", (2, 0)),
            ("what are you doing here", (1, 3)),
            ("i'll be back", (2, 3)),
        ] {
            assert_eq!(first(&s, q).await, Some(want), "{q}");
        }
    }

    #[tokio::test]
    async fn an_exact_line_says_so_and_comes_with_the_cues_it_spans() {
        let s = store(FILMS).await;
        let hits = s.search("traveling alone so completely", 3).await.unwrap();
        assert_eq!(hits[0].fidelity, Fidelity::Exact);
        assert_eq!(
            hits[0].text,
            "You're a fool for traveling alone, so completely unprepared."
        );
        assert_eq!((hits[0].start_ms, hits[0].end_ms), (0, 33_000));
        // "Do you know what you are doing? Here it is" is close, not exact.
        let hits = s.search("what are you doing here", 3).await.unwrap();
        assert_eq!(hits[0].fidelity, Fidelity::Exact);
        assert!(hits[1..].iter().all(|h| h.fidelity == Fidelity::Close));
    }

    #[tokio::test]
    async fn the_gist_is_a_guess_and_only_without_anything_closer() {
        let s = store(FILMS).await;
        let hits = s
            .search(
                "the girl was lucky that none of her blood ran out that night",
                3,
            )
            .await
            .unwrap();
        assert_eq!((hits[0].file_id, hits[0].start_ms), (1, 60_000));
        assert_eq!(hits[0].fidelity, Fidelity::Guess);
        let hits = s.search("you broke my heart", 8).await.unwrap();
        assert!(hits.iter().all(|h| h.fidelity > Fidelity::Guess));
    }

    #[tokio::test]
    async fn too_little_or_nothing_like_it_finds_nothing() {
        let s = store(FILMS).await;
        for q in [
            "",
            "?!",
            "heart",
            "my heart",
            "purple submarine cooking lessons",
            "the purple submarine crew sang of one weary heart",
            "\" OR *",
        ] {
            assert_eq!(s.search(q, 3).await.unwrap(), [], "{q}");
        }
        assert_eq!(
            store(&[])
                .await
                .search("you broke my heart", 3)
                .await
                .unwrap(),
            []
        );
    }

    #[tokio::test]
    async fn one_moment_is_listed_once_and_the_limit_holds() {
        let mut lines = vec!["Hold the door now.", "Hold the door now."];
        lines.extend(["nothing to do with any of it at all"; 20]);
        lines.push("Hold the door now.");
        let s = store(&[(1, &lines)]).await;
        let hits = s.search("hold the door now", 8).await.unwrap();
        let starts: Vec<u32> = hits.iter().map(|h| h.start_ms / 30_000).collect();
        assert_eq!(starts, [0, 22]);
        assert_eq!(s.search("hold the door now", 1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_line_cut_by_the_end_of_a_block_is_found_whole() {
        // Ten lines to a passage, eighty to a block.
        let lines: Vec<String> = (0..200)
            .map(|i| match i {
                79 => "nothing else matters violet submarine".into(),
                80 => "cooking lessons every tuesday morning".into(),
                _ => format!("zeta{i} alpha beta gamma delta epsilon"),
            })
            .collect();
        let s = store(&[(1, &lines.iter().map(String::as_str).collect::<Vec<_>>())]).await;
        let hits = s
            .search("violet submarine cooking lessons", 3)
            .await
            .unwrap();
        assert_eq!(hits[0].fidelity, Fidelity::Exact);
        assert_eq!(hits[0].start_ms, 79 * 30_000);
    }

    #[test]
    fn a_slip_of_a_letter_is_still_the_word() {
        assert!(within(b"heart", b"hart", 1) && !within(b"heart", b"house", 1));
    }

    #[tokio::test]
    async fn a_long_cue_answers_from_where_the_words_are() {
        let s = Store::open_memory().await.unwrap();
        let text = "alpha beta gamma delta epsilon zeta eta theta violet submarine cooking lessons";
        let line = Line {
            start_ms: 10_000,
            end_ms: 34_000,
            text: text.into(),
        };
        let file = Indexed {
            file_id: 1,
            status: "ok",
            ..Indexed::default()
        };
        s.put(&file, &[line]).await.unwrap();
        let hits = s
            .search("violet submarine cooking lessons", 1)
            .await
            .unwrap();
        assert_eq!(hits[0].start_ms, 26_000);
    }
}
