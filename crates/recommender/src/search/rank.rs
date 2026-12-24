//! Retrieval and ranking over the in-memory index. Hard filters first, as
//! real filters: a title that breaks one is never scored. The survivors are
//! ranked by a weighted sum of evidence, each piece scaled to roughly 0..1:
//! meaning (the soft text against every title vector), words (title,
//! keywords, overview), "like X" (the anchor's vector, keywords and genres),
//! tone (the lexicon's genre and keyword leanings) and a quality prior so
//! obscure junk does not lead. With no soft evidence at all, quality alone
//! ranks.

use super::hints::Hints;
use super::index::{F_KEYWORD, F_OVERVIEW, F_TITLE, Index, NO_CERT, R_DIRECTOR};
use super::lexicon::{Genre, Kind, genre_mask, severity_label};
use super::parse::{Parsed, Prior, TitleRef};
use super::text;

/// Evidence weights. Meaning and words are peers; an anchor outweighs both
/// (it is the whole point of "like X"); quality settles near-ties.
const W_SEMANTIC: f32 = 1.0;
const W_LEXICAL: f32 = 1.0;
const W_LIKE: f32 = 1.6;
const W_TONE: f32 = 0.7;
/// Quality when the request asks for it ("best", "underrated").
const W_QUALITY_ASKED: f32 = 2.25;
/// Words on more than this share of titles say nothing ("man", "life").
const COMMON_TERM_SHARE: f32 = 0.04;
const MAX_LEXICAL_TERMS: usize = 24;
/// A request that names a title puts it first, whatever else matches.
const W_NAMED: f32 = 4.0;
const W_NAMED_FUZZY: f32 = 3.0;
/// How many standard deviations above the mean similarity count as "1.0".
const Z_FULL: f32 = 6.0;

/// The weights that depend on whose vectors are searched. Search's own say
/// less about genre and era and more about the subject, so the facts beside
/// them count differently. Tuned on half of the practice requests.
struct VectorWeights {
    /// A keyword the encoder matched to the request, at full confidence.
    concept: f32,
    /// The prior is strong on purpose: among titles that fit, people mean the
    /// ones worth watching, and "fits" is cheap in a 120k-title catalog.
    quality: f32,
    /// With an anchor or a long description the fit is fuzzier still.
    quality_fuzzy: f32,
    /// What a title shares with an anchor besides its plot.
    like_keywords: f32,
    like_era: f32,
}
const ON_FEATURES: VectorWeights = VectorWeights {
    concept: 0.8,
    quality: 1.5,
    quality_fuzzy: 2.2,
    like_keywords: 0.8,
    like_era: 0.8,
};
const ON_OWN_VECTORS: VectorWeights = VectorWeights {
    concept: 1.2,
    quality: 1.2,
    quality_fuzzy: 2.8,
    like_keywords: 2.0,
    like_era: 0.4,
};

/// What each piece of evidence is worth for a long description. Fitted on
/// people's own posts (half-remembered plots, calls for recommendations) by
/// maximum likelihood of the right title, on one half of them, for search's
/// own vectors; then divided by [`Z_FULL`] so that meaning weighs 1.
struct DescribedWeights {
    /// Per unit of inverse document frequency of a shared word.
    word: f32,
    /// Taken back when the word is in the title: a post retells a plot, and
    /// titles made of its everyday words are chance.
    title_word: f32,
    popular: f32,
    rated: f32,
    era: f32,
    tone: f32,
    /// A show when the writer says "film", and the other way round.
    wrong_kind: f32,
    /// A show when the writer says neither: most posts are about films.
    unsaid_show: f32,
    like_keywords: f32,
    like_era: f32,
    like_genres: f32,
}
/// One title, half remembered: the plot decides, the era helps, fame little.
const REMEMBERED: DescribedWeights = DescribedWeights {
    word: 0.0135,
    title_word: 0.0145,
    popular: 0.224,
    rated: 0.03,
    era: 0.203,
    tone: 0.054,
    wrong_kind: 0.26,
    unsaid_show: 0.1,
    like_keywords: 0.0,
    like_era: 0.0,
    like_genres: 0.0,
};
/// A call for recommendations: people name well-known, well-liked titles.
const WANTED: DescribedWeights = DescribedWeights {
    word: 0.0107,
    title_word: 0.047,
    popular: 0.865,
    rated: 0.42,
    era: 0.05,
    tone: 0.027,
    wrong_kind: 0.41,
    unsaid_show: 0.15,
    like_keywords: 0.54,
    like_era: 0.073,
    like_genres: 0.196,
};
/// Rarest words of a description that are looked up.
const MAX_DESCRIBED_TERMS: usize = 40;

/// The asking members' side of a request, resolved to index positions.
#[derive(Default)]
pub struct MemberView {
    /// Strictest rating cap among the askers.
    pub cap: Option<u8>,
    /// Per asker, a doc-indexed watched flag.
    pub watched: Vec<(String, Vec<bool>)>,
    /// Doc-indexed "in the library" flag, when the request needs it.
    pub owned: Option<Vec<bool>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub doc: u32,
    pub tmdb_id: i64,
    pub kind: Kind,
    pub title: String,
    pub year: Option<i32>,
    pub runtime: Option<u32>,
    pub score: f32,
    pub why: Vec<String>,
}

/// Does the title satisfy every hard filter and the asker's cap? The single
/// definition: ranking calls it for every candidate, tests call it to prove
/// no result breaks a filter.
pub fn passes(ix: &Index, p: &Parsed, view: &MemberView, doc: u32) -> bool {
    let d = &ix.docs[doc as usize];
    let i = doc as usize;
    // TMDB's adult flag: never surfaced by a household search.
    if d.adult {
        return false;
    }
    // Unknown never satisfies a bound: a missing runtime is not "under 90".
    let within = |v: i64, lo: Option<i64>, hi: Option<i64>| {
        (lo.is_none() && hi.is_none())
            || (v != 0 && lo.is_none_or(|lo| v >= lo) && hi.is_none_or(|hi| v <= hi))
    };
    let cert_max = match (view.cap, p.cert_max) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    if (cert_max.is_some() || p.cert_min.is_some())
        && (d.cert == NO_CERT
            || cert_max.is_some_and(|m| d.cert > m)
            || p.cert_min.is_some_and(|m| d.cert < m))
    {
        return false;
    }
    if !within(
        i64::from(d.runtime),
        p.runtime_min.map(i64::from),
        p.runtime_max.map(i64::from),
    ) || !within(
        i64::from(d.year),
        p.year_min.map(i64::from),
        p.year_max.map(i64::from),
    ) {
        return false;
    }
    if p.kind.is_some_and(|k| k != d.kind) {
        return false;
    }
    if p.genres.iter().any(|&g| d.genres & genre_mask(g) == 0) {
        return false;
    }
    if p.genres_any
        .iter()
        .any(|group| group.iter().all(|&g| d.genres & genre_mask(g) == 0))
    {
        return false;
    }
    if p.genres_not.iter().any(|&g| d.genres & genre_mask(g) != 0) {
        return false;
    }
    let lang = std::str::from_utf8(&d.lang).unwrap_or_default();
    if (!p.langs.is_empty() && !p.langs.contains(&lang)) || p.langs_not.contains(&lang) {
        return false;
    }
    if let Some(want) = p.owned
        && view.owned.as_ref().is_some_and(|o| o[i] != want)
    {
        return false;
    }
    match p.watched {
        // Unwatched: by none of the askers. Rewatch: by at least one.
        Some(false) if view.watched.iter().any(|(_, w)| w[i]) => return false,
        Some(true) if !view.watched.iter().any(|(_, w)| w[i]) => return false,
        _ => {}
    }
    for person in &p.people {
        // Credits are sorted by title.
        if ix
            .person_docs(person.idx)
            .binary_search_by_key(&doc, |&c| Index::credit_doc(c))
            .is_err()
        {
            return false;
        }
    }
    !p.like.iter().any(|a| a.doc == doc)
}

/// How widely seen and how well liked a title is, each 0..1.
fn standing(votes: u32, rating: f32) -> (f32, f32) {
    let v = votes as f32;
    let pop = ((1.0 + v).ln() / 20_001f32.ln()).min(1.0);
    // Shrink the average toward 6.0 until ~30 votes back it.
    let bayes = (v * rating + 30.0 * 6.0) / (v + 30.0);
    (pop, ((bayes - 4.5) / 4.0).clamp(0.0, 1.0))
}

/// Popularity and rating folded into 0..1 (can dip below for `Obscure`).
fn quality(votes: u32, rating: f32, prior: Prior) -> f32 {
    let (pop, rated) = standing(votes, rating);
    match prior {
        Prior::Default => 0.55 * pop + 0.45 * rated,
        Prior::Acclaim => 0.35 * pop + 0.65 * rated,
        Prior::Popular => 0.8 * pop + 0.2 * rated,
        Prior::Obscure => rated - 0.8 * (pop - 0.55).max(0.0) - 0.5 * (0.25 - pop).max(0.0),
    }
}

/// Mean and standard deviation of the similarities of titles with a vector.
fn spread(ix: &Index, sims: &[f32]) -> (f32, f32) {
    let (mut n, mut sum, mut sq) = (0f64, 0f64, 0f64);
    for (doc, &s) in sims.iter().enumerate() {
        if ix.has_vector(doc as u32) {
            n += 1.0;
            sum += f64::from(s);
            sq += f64::from(s) * f64::from(s);
        }
    }
    if n < 2.0 {
        return (0.0, 1.0);
    }
    let mean = sum / n;
    let var = (sq / n - mean * mean).max(1e-8);
    (mean as f32, var.sqrt() as f32)
}

/// What the encoder made of the request; empty without a model.
#[derive(Default)]
pub struct Evidence<'a> {
    /// The embedded soft text.
    pub query_vec: Option<&'a [f32]>,
    /// Keywords near the soft text, as (slot, 0..1 weight).
    pub concepts: Vec<(u32, f32)>,
    /// The vectors are search's own, not the recommender's.
    pub own_vectors: bool,
    /// Set when the vectors are search's own and the request is a long
    /// description: it is then scored by [`described`].
    pub hints: Option<Hints>,
}

/// Score every title against a long description: how close its meaning is,
/// the rare words they share, the era, the tone, the titles mentioned, and
/// as much fame as the kind of post calls for.
fn described(
    ix: &Index,
    p: &Parsed,
    hints: &Hints,
    query_vec: &[f32],
    score: &mut [f32],
    seen: &mut [u8],
) {
    let w = if hints.remembered {
        &REMEMBERED
    } else {
        &WANTED
    };
    let mut sims = Vec::new();
    ix.similarities(query_vec, &mut sims);
    let (mean, sd) = spread(ix, &sims);
    for (doc, &s) in sims.iter().enumerate() {
        if ix.has_vector(doc as u32) {
            let z = (s - mean) / sd / Z_FULL;
            score[doc] += z;
            if z > 0.6 {
                seen[doc] |= 2;
            }
        }
    }

    let mut words = text::terms(&p.words);
    words.sort_unstable();
    words.dedup();
    let common = (COMMON_TERM_SHARE * ix.len() as f32).max(50.0);
    let mut terms: Vec<(u32, u32)> = words
        .iter()
        .filter_map(|w| ix.term_id(w))
        .map(|t| (ix.df(t), t))
        .filter(|&(df, _)| df as f32 <= common)
        .collect();
    terms.sort_unstable();
    terms.truncate(MAX_DESCRIBED_TERMS);
    for (df, term) in terms {
        let idf = ix.idf(df);
        for &packed in ix.postings(term) {
            let in_title = packed & F_TITLE != 0;
            score[(packed >> 3) as usize] +=
                idf * (w.word - if in_title { w.title_word } else { 0.0 });
        }
    }

    let strongest = p.lean.iter().map(|l| l.1).fold(0f32, f32::max);
    let tones: Vec<(u32, f32)> = p
        .lean
        .iter()
        .map(|&(g, t)| (genre_mask(g), if t > 0.0 { t / strongest } else { t }))
        .collect();
    let wrong = match (hints.says_film, hints.says_show) {
        (true, false) => (0.0, w.wrong_kind),
        (false, true) => (w.wrong_kind, 0.0),
        _ => (0.0, w.unsaid_show),
    };
    for (doc, d) in ix.docs.iter().enumerate() {
        let tone: f32 = tones
            .iter()
            .filter(|(mask, _)| d.genres & mask != 0)
            .map(|t| t.1)
            .sum();
        score[doc] += w.tone * tone.min(1.0) + w.era * hints.era_fit(i32::from(d.year));
        score[doc] -= match d.kind {
            Kind::Movie => wrong.0,
            Kind::Tv => wrong.1,
        };
        let (pop, rated) = standing(d.votes, d.rating);
        score[doc] += w.popular * pop + w.rated * rated;
    }

    if w.like_keywords > 0.0 {
        let share = 1.0 / p.like.len().max(1) as f32;
        for anchor in &p.like {
            like_facts(
                ix,
                anchor,
                [
                    share * w.like_keywords,
                    share * w.like_era,
                    share * w.like_genres,
                ],
                score,
            );
        }
    }
}

/// What a title shares with an anchor besides its plot: keywords, era and
/// genres, by the given weights.
fn like_facts(
    ix: &Index,
    anchor: &TitleRef,
    [w_keywords, w_era, w_genres]: [f32; 3],
    score: &mut [f32],
) {
    let kws = ix.doc_keywords(anchor.doc);
    let weight = |kw: u32| ix.idf(ix.keyword_docs(kw).len() as u32);
    let total: f32 = kws.iter().map(|&kw| weight(kw)).sum();
    if total > 0.0 {
        for &kw in kws {
            let w = weight(kw) / total;
            for &doc in ix.keyword_docs(kw) {
                score[doc as usize] += w_keywords * w;
            }
        }
    }
    // People who liked a film mostly liked others of its era.
    if let Some(year) = anchor.year {
        for (doc, d) in ix.docs.iter().enumerate() {
            if d.year != 0 {
                let gap = (i32::from(d.year) - year).abs() as f32;
                score[doc] += w_era * (-gap / 12.0).exp();
            }
        }
    }
    let genres = ix.docs[anchor.doc as usize].genres;
    if genres != 0 {
        for (doc, d) in ix.docs.iter().enumerate() {
            let both = (d.genres & genres).count_ones() as f32;
            let either = (d.genres | genres).count_ones() as f32;
            score[doc] += w_genres * both / either;
        }
    }
}

/// Rank the catalog for a parsed request.
pub fn rank(ix: &Index, p: &Parsed, view: &MemberView, ev: &Evidence, k: usize) -> Vec<Hit> {
    let query_vec = ev.query_vec;
    let n = ix.len();
    let mut score = vec![0f32; n];
    // Evidence remembered for the `why` list: bit 0 words, 1 meaning,
    // 2 keyword from the lexicon, 3 named title.
    let mut seen = vec![0u8; n];
    let filter_only = p.is_filter_only() && query_vec.is_none();
    if let (Some(hints), Some(q)) = (&ev.hints, query_vec) {
        described(ix, p, hints, q, &mut score, &mut seen);
        return best(ix, p, view, ev, (&score, &seen), 0.0, k);
    }
    let w = if ev.own_vectors {
        &ON_OWN_VECTORS
    } else {
        &ON_FEATURES
    };
    let mut sims: Vec<f32> = Vec::new();

    // ---- meaning ----
    if let Some(q) = query_vec {
        ix.similarities(q, &mut sims);
        let (mean, sd) = spread(ix, &sims);
        for (doc, &s) in sims.iter().enumerate() {
            if ix.has_vector(doc as u32) {
                let z = ((s - mean) / sd / Z_FULL).clamp(-0.5, 1.2);
                score[doc] += W_SEMANTIC * z;
                if z > 0.6 {
                    seen[doc] |= 2;
                }
            }
        }
    }

    // ---- words ----
    let mut words: Vec<String> = text::terms(&p.words);
    if let Some(t) = &p.title {
        words.extend(text::terms(&t.title));
    }
    words.sort();
    words.dedup();
    // A long description: only its rarest words are worth the postings walk.
    if words.len() > MAX_LEXICAL_TERMS {
        let rarity = |w: &String| ix.term_id(w).map_or(u32::MAX, |t| ix.df(t));
        words.retain(|w| ix.term_id(w).is_some());
        words.sort_by_key(rarity);
        words.truncate(MAX_LEXICAL_TERMS);
    }
    if !words.is_empty() {
        let mut total = 0f32;
        let mut title_hits = vec![0u8; n];
        let mut lex = vec![0f32; n];
        for w in &words {
            // A word the catalog never uses is probably a typo of one it does.
            // Typo repair scans the vocabulary: only for short requests.
            let repair = || (words.len() <= 8).then(|| ix.nearest_term(w)).flatten();
            let Some(term) = ix.term_id(w).or_else(repair) else {
                if words.len() <= 8 {
                    total += ix.idf(0);
                }
                continue;
            };
            if p.title.is_none() && ix.df(term) as f32 > (COMMON_TERM_SHARE * n as f32).max(50.0) {
                continue;
            }
            let idf = ix.idf(ix.df(term));
            total += idf;
            for &packed in ix.postings(term) {
                let doc = (packed >> 3) as usize;
                let f = packed & 7;
                let best = if f & F_TITLE != 0 {
                    1.0
                } else if f & F_KEYWORD != 0 {
                    0.9
                } else {
                    0.55
                };
                let extra = 0.15 * (f.count_ones() - 1) as f32;
                lex[doc] += idf * (best + extra);
                if f & F_TITLE != 0 {
                    title_hits[doc] = title_hits[doc].saturating_add(1);
                }
                debug_assert!(f & (F_TITLE | F_KEYWORD | F_OVERVIEW) != 0);
            }
        }
        let total = total.max(1e-6);
        for doc in 0..n {
            if lex[doc] > 0.0 {
                let mut s = lex[doc] / total;
                // The words are (most of) the title itself.
                let hits = f32::from(title_hits[doc]);
                if hits > 0.0 {
                    let span = f32::from(ix.docs[doc].title_terms).max(words.len() as f32);
                    s += 0.4 * (hits / span).powi(2);
                }
                score[doc] += W_LEXICAL * s;
                if lex[doc] / total >= 0.5 {
                    seen[doc] |= 1;
                }
            }
        }
    }
    for term in &p.avoid_terms {
        if let Some(t) = ix.term_id(&text::stem(term)) {
            for &packed in ix.postings(t) {
                score[(packed >> 3) as usize] -= 1.0;
            }
        }
    }

    // ---- the named title ----
    if let Some(t) = &p.title {
        let bonus = if t.exact { W_NAMED } else { W_NAMED_FUZZY };
        for doc in ix.titles_keyed(&text::squash(ix.title_of(t.doc))) {
            score[doc as usize] += bonus;
            seen[doc as usize] |= 8;
        }
        // The very title the parser resolved (by year or by fame) leads its
        // namesakes.
        score[t.doc as usize] += 1.0;
        seen[t.doc as usize] |= 8;
    }

    // ---- like X ----
    for anchor in &p.like {
        // Titles a long description merely mentions are weaker hints.
        let w_like = if p.descriptive { W_LIKE * 0.5 } else { W_LIKE };
        let share = w_like / p.like.len() as f32;
        if let Some(v) = ix.vector(anchor.doc) {
            ix.similarities(&v, &mut sims);
            let (mean, sd) = spread(ix, &sims);
            for (doc, &s) in sims.iter().enumerate() {
                if ix.has_vector(doc as u32) {
                    score[doc] += share * ((s - mean) / sd / Z_FULL).clamp(-0.5, 1.2);
                }
            }
        }
        // Vectors encode plot; shared keywords, era and genres carry the rest.
        like_facts(
            ix,
            anchor,
            [share * w.like_keywords, share * w.like_era, share * 0.9],
            &mut score,
        );
        // A film's company is films, a show's is shows.
        for (doc, d) in ix.docs.iter().enumerate() {
            if d.kind == anchor.kind {
                score[doc] += share * 0.4;
            }
        }
    }

    // ---- tone ----
    let strongest = p.lean.iter().map(|l| l.1).fold(0f32, f32::max);
    if !p.lean.is_empty() {
        let masks: Vec<(u32, f32)> = p.lean.iter().map(|&(g, w)| (genre_mask(g), w)).collect();
        for (doc, d) in ix.docs.iter().enumerate() {
            let (mut pos, mut neg) = (0f32, 0f32);
            for &(mask, w) in &masks {
                if d.genres & mask != 0 {
                    if w > 0.0 {
                        pos += w;
                    } else {
                        neg += w;
                    }
                }
            }
            let pos = if strongest > 0.0 {
                (pos / strongest).min(1.0)
            } else {
                0.0
            };
            score[doc] += W_TONE * (pos + neg);
        }
    }
    if !p.keywords.is_empty() {
        let mut hits = vec![0u8; n];
        for name in &p.keywords {
            if let Some(kw) = ix.keyword(name) {
                for &doc in ix.keyword_docs(kw) {
                    hits[doc as usize] = hits[doc as usize].saturating_add(1);
                }
            }
        }
        for (doc, &h) in hits.iter().enumerate() {
            if h > 0 {
                score[doc] += W_TONE * 0.6 * (f32::from(h) / 2.0).min(1.0);
                seen[doc] |= 4;
            }
        }
    }
    // Keywords the encoder judged near the request: the strongest one a
    // title carries counts, so piling up synonyms does not.
    if !ev.concepts.is_empty() {
        let mut best = vec![0f32; n];
        for &(kw, w) in &ev.concepts {
            for &doc in ix.keyword_docs(kw) {
                best[doc as usize] = best[doc as usize].max(w);
            }
        }
        for (doc, &near) in best.iter().enumerate() {
            if near > 0.0 {
                score[doc] += w.concept * near;
                seen[doc] |= 16;
            }
        }
    }
    for name in &p.keywords_not {
        if let Some(kw) = ix.keyword(name) {
            for &doc in ix.keyword_docs(kw) {
                score[doc as usize] -= W_TONE * 0.3;
            }
        }
    }

    // ---- filter, add the prior, pick the top k ----
    let w_quality = match (filter_only, p.prior) {
        (true, _) => 1.0,
        _ if p.title.is_some() || p.recall => 0.5,
        (false, Prior::Default) if p.descriptive || !p.like.is_empty() => w.quality_fuzzy,
        (false, Prior::Default) => w.quality,
        (false, _) => W_QUALITY_ASKED,
    };
    best(ix, p, view, ev, (&score, &seen), w_quality, k)
}

/// The k best titles that pass every filter, with the quality prior added.
fn best(
    ix: &Index,
    p: &Parsed,
    view: &MemberView,
    ev: &Evidence,
    (score, seen): (&[f32], &[u8]),
    w_quality: f32,
    k: usize,
) -> Vec<Hit> {
    let mut top: Vec<(f32, u32)> = Vec::new();
    for doc in 0..ix.len() as u32 {
        if !passes(ix, p, view, doc) {
            continue;
        }
        let d = &ix.docs[doc as usize];
        let mut s = score[doc as usize] + w_quality * quality(d.votes, d.rating, p.prior);
        // Barely-rated titles are mostly noise unless asked for by name.
        if d.votes < 5 && seen[doc as usize] & 8 == 0 {
            s -= 0.3;
        }
        top.push((s, doc));
    }
    let by_score = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
    if top.len() > k {
        top.select_nth_unstable_by(k, by_score);
        top.truncate(k);
    }
    top.sort_unstable_by(by_score);

    top.into_iter()
        .map(|(s, doc)| {
            let d = &ix.docs[doc as usize];
            Hit {
                doc,
                tmdb_id: i64::from(d.tmdb_id),
                kind: d.kind,
                title: ix.title_of(doc).to_string(),
                year: (d.year != 0).then_some(i32::from(d.year)),
                runtime: (d.runtime != 0).then_some(u32::from(d.runtime)),
                score: s,
                why: why(ix, p, view, ev, doc, seen[doc as usize]),
            }
        })
        .collect()
}

/// Short human reasons, most specific first.
fn why(
    ix: &Index,
    p: &Parsed,
    view: &MemberView,
    ev: &Evidence,
    doc: u32,
    seen: u8,
) -> Vec<String> {
    let d = &ix.docs[doc as usize];
    let mut out: Vec<String> = Vec::new();
    if seen & 8 != 0 {
        out.push("title match".into());
    }
    for a in &p.like {
        out.push(format!("like {}", a.title));
    }
    for person in &p.people {
        let directed = ix
            .person_docs(person.idx)
            .iter()
            .any(|&c| Index::credit_doc(c) == doc && c & R_DIRECTOR != 0);
        out.push(format!(
            "{} {}",
            if directed { "directed by" } else { "with" },
            person.name
        ));
    }
    let has = |g: Genre| d.genres & genre_mask(g) != 0;
    let mut genres: Vec<&str> = p
        .genres
        .iter()
        .filter(|&&g| has(g))
        .map(|g| g.label())
        .collect();
    // The tone's best-matching genre: "funny" shows as "comedy".
    let mut lean: Vec<(Genre, f32)> = p
        .lean
        .iter()
        .copied()
        .filter(|&(g, w)| w > 0.0 && has(g))
        .collect();
    lean.sort_by(|a, b| b.1.total_cmp(&a.1));
    if let Some((g, _)) = lean.first() {
        genres.push(g.label());
    }
    genres.dedup();
    for g in genres {
        if !out.iter().any(|o| o == g) {
            out.push(g.to_string());
        }
    }
    if seen & 4 != 0
        && let Some(name) = p.keywords.iter().find(|name| {
            ix.keyword(name)
                .is_some_and(|kw| ix.doc_keywords(doc).contains(&kw))
        })
    {
        out.push(format!("keyword: {name}"));
    } else if seen & 16 != 0
        && let Some(name) = ev
            .concepts
            .iter()
            .find(|(kw, _)| ix.doc_keywords(doc).contains(kw))
            .and_then(|&(kw, _)| ix.keyword_name(kw))
    {
        out.push(format!("keyword: {name}"));
    } else if seen & 1 != 0 {
        out.push(format!("matches \"{}\"", p.words));
    } else if seen & 2 != 0 {
        out.push("similar plot".into());
    }
    if (p.runtime_min.is_some() || p.runtime_max.is_some()) && d.runtime != 0 {
        out.push(format!("{} min", d.runtime));
    }
    if (p.year_min.is_some() || p.year_max.is_some()) && d.year != 0 {
        out.push(d.year.to_string());
    }
    if (view.cap.is_some() || p.cert_max.is_some() || p.cert_min.is_some()) && d.cert != NO_CERT {
        out.push(format!("rated {}", severity_label(d.cert)));
    }
    if !p.langs.is_empty() || !p.langs_not.is_empty() {
        out.push(format!(
            "language: {}",
            std::str::from_utf8(&d.lang).unwrap_or("?")
        ));
    }
    if let (Some(want), Some(_)) = (p.owned, &view.owned) {
        out.push(if want { "in library" } else { "not in library" }.into());
    }
    match p.watched {
        Some(false) => {
            for (member, _) in &view.watched {
                out.push(format!("not watched by {member}"));
            }
        }
        Some(true) => {
            for (member, w) in &view.watched {
                if w[doc as usize] {
                    out.push(format!("watched by {member}"));
                }
            }
        }
        None => {}
    }
    if out.is_empty() {
        out.push(
            if d.votes >= 1000 {
                "popular"
            } else {
                "well rated"
            }
            .into(),
        );
    }
    out
}
