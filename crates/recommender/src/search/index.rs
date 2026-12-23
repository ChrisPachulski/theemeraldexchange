//! The in-memory search index, built from plain rows with [`Builder`] (or
//! [`Index::from_rows`]) so it needs neither SQLite nor an async runtime:
//! [`super::load`] feeds it from exchange.db. For ~120k titles it is about
//! 150 MB: vectors quantised to i8 (46 MB instead of 184), an inverted index
//! over title / keywords / overview, people postings, and title-key tables
//! kept as sorted hashes.

use std::collections::HashMap;

use super::lexicon::{Kind, genre_bit, severity};
use super::parse::{Catalog, PersonRef, TitleRef};
use super::text;

/// Width of every title and query vector.
pub const DIM: usize = 384;

/// Field bits of a posting.
pub const F_TITLE: u32 = 1;
pub const F_KEYWORD: u32 = 2;
pub const F_OVERVIEW: u32 = 4;
const FIELD_BITS: u32 = 3;

/// Role bits of a person posting.
pub const R_CAST: u32 = 1 << 29;
pub const R_DIRECTOR: u32 = 1 << 30;
pub const R_OTHER: u32 = 1 << 31;
const ROLE_MASK: u32 = R_CAST | R_DIRECTOR | R_OTHER;

/// `cert` of a title with no certification on the parental scale.
pub const NO_CERT: u8 = u8::MAX;

/// Uncued, two ordinary words must not turn into an extra with one credit.
const PERSON_STANDING: f32 = 15.0;
const PERSON_STANDING_CUED: f32 = 3.0;
/// A bare surname means one person only when they tower over the namesakes.
const SURNAME_STANDING: f32 = 120.0;
const SURNAME_DOMINANCE: f32 = 2.5;
/// Typo tolerance for names only reaches people someone would ask for.
const FUZZY_PERSON_STANDING: f32 = 30.0;

#[derive(Clone, Copy, Debug)]
pub struct Doc {
    pub tmdb_id: u32,
    pub votes: u32,
    /// Bit per TMDB genre, see [`super::lexicon::GENRE_IDS`].
    pub genres: u32,
    pub rating: f32,
    /// 0 when unknown.
    pub year: i16,
    /// Minutes; 0 when unknown.
    pub runtime: u16,
    /// ISO 639-1, zeroed when unknown.
    pub lang: [u8; 2],
    pub kind: Kind,
    /// Parental severity 0-4, or [`NO_CERT`].
    pub cert: u8,
    /// Distinct non-stopword terms in the title.
    pub title_terms: u8,
    pub adult: bool,
}

#[derive(Default)]
struct People {
    /// All names in one string; `name_off[i]..name_off[i + 1]` is person i.
    names: String,
    name_off: Vec<u32>,
    standing: Vec<f32>,
    /// `docs[off[i]..off[i + 1]]`: doc | role bits, sorted.
    off: Vec<u32>,
    docs: Vec<u32>,
    /// (low half of the hash of the squashed full name, person), sorted.
    /// A collision only adds a candidate whose name is then compared.
    by_name: Vec<(u32, u32)>,
    by_surname: Vec<(u64, u32)>,
    fuzzy: Vec<(u64, u32)>,
}

#[derive(Default)]
pub struct Index {
    pub docs: Vec<Doc>,
    titles: Vec<Box<str>>,
    /// Row-major `docs.len() x DIM`, each row scaled to fill i8.
    vecs: Vec<i8>,
    /// Multiply a row's i8 dot product by this to undo its scale; 0 when
    /// the title has no vector.
    vec_scale: Vec<f32>,
    vocab: HashMap<Box<str>, u32>,
    term_off: Vec<u32>,
    /// doc << 3 | field bits, sorted by doc within a term.
    postings: Vec<u32>,
    /// Keyword name (folded) -> keyword slot; `kw_docs` are its titles.
    keywords: HashMap<Box<str>, u32>,
    kw_off: Vec<u32>,
    kw_docs: Vec<u32>,
    /// Per title, its keyword slots.
    doc_kw_off: Vec<u32>,
    doc_kws: Vec<u32>,
    /// (hash of squashed title, doc), sorted; original titles included.
    title_keys: Vec<(u64, u32)>,
    /// (low half of the hash of the key minus one character, doc), sorted:
    /// candidates only, every hit is checked by edit distance.
    title_fuzzy: Vec<(u32, u32)>,
    /// (kind, tmdb_id) -> doc.
    by_id: HashMap<(Kind, u32), u32>,
    people: People,
    /// The newest year the catalog really covers: what "recent" counts from.
    pub now_year: i32,
}

/// One title as the index takes it in.
#[derive(Clone, Debug, Default)]
pub struct TitleRow {
    pub tmdb_id: u32,
    pub kind: Kind,
    pub title: String,
    pub original_title: Option<String>,
    pub overview: Option<String>,
    pub year: Option<i32>,
    /// Minutes.
    pub runtime: Option<u32>,
    pub votes: u32,
    pub rating: f32,
    /// ISO 639-1.
    pub lang: Option<String>,
    /// US age certificate as written ("PG-13").
    pub certification: Option<String>,
    pub adult: bool,
    /// The title's meaning, as [`quantize`] returns it.
    pub vector: Option<Quantized>,
}

/// One credit. `job` is None for the cast.
#[derive(Clone, Debug, Default)]
pub struct CreditRow {
    pub tmdb_id: i64,
    pub kind: Kind,
    pub person_id: i64,
    pub name: String,
    /// Billing position in the cast.
    pub order: Option<i64>,
    pub job: Option<String>,
}

/// A whole catalog held in memory, for [`Index::from_rows`].
#[derive(Clone, Debug, Default)]
pub struct Rows {
    pub titles: Vec<TitleRow>,
    /// (tmdb_id, kind, TMDB genre id).
    pub genres: Vec<(i64, Kind, i64)>,
    /// (tmdb_id, kind, keyword name).
    pub keywords: Vec<(i64, Kind, String)>,
    pub credits: Vec<CreditRow>,
}

/// A vector scaled to fill i8, with the factor that undoes it.
pub type Quantized = (Vec<i8>, f32);

fn range<'a, T: Copy>(off: &[u32], data: &'a [T], i: u32) -> &'a [T] {
    &data[off[i as usize] as usize..off[i as usize + 1] as usize]
}

/// Group `(key, value)` pairs into CSR arrays over `0..n` keys.
fn csr(mut pairs: Vec<(u32, u32)>, n: usize) -> (Vec<u32>, Vec<u32>) {
    pairs.sort_unstable();
    pairs.dedup();
    let mut off = vec![0u32; n + 1];
    for &(k, _) in &pairs {
        off[k as usize + 1] += 1;
    }
    for i in 0..n {
        off[i + 1] += off[i];
    }
    (off, pairs.into_iter().map(|(_, v)| v).collect())
}

fn lookup<K: Ord + Copy>(table: &[(K, u32)], h: K) -> impl Iterator<Item = u32> + '_ {
    let start = table.partition_point(|&(k, _)| k < h);
    table[start..]
        .iter()
        .take_while(move |&&(k, _)| k == h)
        .map(|&(_, v)| v)
}

/// Takes the catalog in one row at a time, titles first, so a loader can
/// stream it and never hold the text of all titles at once.
#[derive(Default)]
pub struct Builder {
    ix: Index,
    /// (term, doc << 3 | fields).
    term_pairs: Vec<(u32, u32)>,
    fields: HashMap<u32, u32>,
    kw_pairs: Vec<(u32, u32)>,
    /// person_id -> dense slot; names kept from the first row seen.
    slots: HashMap<i64, u32>,
    credits: Vec<(u32, u32)>,
}

impl Builder {
    pub fn title(&mut self, row: TitleRow) {
        let ix = &mut self.ix;
        let doc = ix.docs.len() as u32;
        self.fields.clear();
        for t in text::terms(&row.title) {
            *self.fields.entry(ix.term(&t)).or_default() |= F_TITLE;
        }
        let title_terms = self.fields.len().min(255) as u8;
        for t in text::terms(row.overview.as_deref().unwrap_or_default()) {
            *self.fields.entry(ix.term(&t)).or_default() |= F_OVERVIEW;
        }
        self.term_pairs.extend(
            self.fields
                .iter()
                .map(|(&t, &f)| (t, doc << FIELD_BITS | f)),
        );

        let key = text::squash(&row.title);
        ix.title_keys.push((text::hash(&key), doc));
        if let Some(o) = row.original_title.as_deref().map(text::squash)
            && o != key
            && !o.is_empty()
        {
            ix.title_keys.push((text::hash(&o), doc));
        }
        if key.len() >= 5 {
            ix.title_fuzzy.extend(
                text::delete_hashes(&key)
                    .into_iter()
                    .map(|h| (h as u32, doc)),
            );
        }
        match row.vector {
            Some((v, scale)) if v.len() == DIM => {
                ix.vecs.extend_from_slice(&v);
                ix.vec_scale.push(scale);
            }
            _ => {
                ix.vecs.resize(ix.vecs.len() + DIM, 0);
                ix.vec_scale.push(0.0);
            }
        }
        let lang = row.lang.map_or([0; 2], |l| {
            let b = l.as_bytes();
            if b.len() == 2 { [b[0], b[1]] } else { [0; 2] }
        });
        ix.by_id.insert((row.kind, row.tmdb_id), doc);
        ix.titles.push(row.title.into_boxed_str());
        ix.docs.push(Doc {
            tmdb_id: row.tmdb_id,
            votes: row.votes,
            genres: 0,
            rating: row.rating,
            year: row.year.map_or(0, |y| y.clamp(0, 9999) as i16),
            runtime: row.runtime.map_or(0, |m| m.min(60_000) as u16),
            lang,
            kind: row.kind,
            cert: row
                .certification
                .as_deref()
                .and_then(severity)
                .unwrap_or(NO_CERT),
            title_terms,
            adult: row.adult,
        });
    }

    fn doc(&self, kind: Kind, tmdb_id: i64) -> Option<u32> {
        self.ix
            .by_id
            .get(&(kind, u32::try_from(tmdb_id).ok()?))
            .copied()
    }

    pub fn genre(&mut self, tmdb_id: i64, kind: Kind, genre: i64) {
        if let Some(doc) = self.doc(kind, tmdb_id) {
            self.ix.docs[doc as usize].genres |= genre_bit(genre);
        }
    }

    /// Whole names for the lexicon, their words for lexical match.
    pub fn keyword(&mut self, tmdb_id: i64, kind: Kind, name: &str) {
        let Some(doc) = self.doc(kind, tmdb_id) else {
            return;
        };
        let name = text::fold(name);
        let next = self.ix.keywords.len() as u32;
        let slot = *self.ix.keywords.entry(name.trim().into()).or_insert(next);
        self.kw_pairs.push((slot, doc));
        for t in text::terms(&name) {
            let t = self.ix.term(&t);
            self.term_pairs.push((t, doc << FIELD_BITS | F_KEYWORD));
        }
    }

    pub fn credit(
        &mut self,
        (tmdb_id, kind): (i64, Kind),
        person_id: i64,
        name: &str,
        order: Option<i64>,
        job: Option<&str>,
    ) {
        let Some(doc) = self.doc(kind, tmdb_id) else {
            return;
        };
        let p = &mut self.ix.people;
        let next = self.slots.len() as u32;
        let person = *self.slots.entry(person_id).or_insert_with(|| {
            p.name_off.push(p.names.len() as u32);
            p.names.push_str(name);
            p.standing.push(0.0);
            next
        });
        let (role, weight) = match job {
            None => (
                R_CAST,
                1.0 / (1.0 + order.unwrap_or(10).max(0) as f32 / 3.0),
            ),
            Some("Director") => (R_DIRECTOR, 1.0),
            Some(_) => (R_OTHER, 0.4),
        };
        let votes = self.ix.docs[doc as usize].votes as f32;
        p.standing[person as usize] += weight * (1.0 + votes).ln();
        self.credits.push((person, doc | role));
    }

    /// Sort everything into its final shape. `this_year` is today's: a
    /// catalog never counts "recent" from a year that has not happened.
    pub fn finish(self, this_year: i32) -> Index {
        let Builder {
            mut ix,
            mut term_pairs,
            kw_pairs,
            slots,
            credits,
            ..
        } = self;
        let n = ix.docs.len();
        ix.title_keys.sort_unstable();
        ix.title_fuzzy.sort_unstable();
        ix.vecs.shrink_to_fit();

        let flipped: Vec<(u32, u32)> = kw_pairs.iter().map(|&(k, d)| (d, k)).collect();
        (ix.kw_off, ix.kw_docs) = csr(kw_pairs, ix.keywords.len());
        (ix.doc_kw_off, ix.doc_kws) = csr(flipped, n);

        // Postings: OR the field bits of duplicate (term, doc) pairs.
        term_pairs.sort_unstable();
        let mut off = vec![0u32; ix.vocab.len() + 1];
        let mut postings: Vec<u32> = Vec::with_capacity(term_pairs.len());
        let mut prev: Option<(u32, u32)> = None;
        for (t, packed) in term_pairs {
            let doc = packed >> FIELD_BITS;
            if prev == Some((t, doc)) {
                *postings.last_mut().expect("a previous posting") |= packed;
            } else {
                postings.push(packed);
                off[t as usize + 1] += 1;
                prev = Some((t, doc));
            }
        }
        for i in 0..ix.vocab.len() {
            off[i + 1] += off[i];
        }
        postings.shrink_to_fit();
        (ix.term_off, ix.postings) = (off, postings);
        ix.finish_people(slots.len(), credits);

        // "Recent" counts back from the newest year with real coverage, so a
        // stale catalog still has recent titles; never from the future.
        ix.now_year = ix
            .docs
            .iter()
            .filter(|d| d.votes >= 20)
            .map(|d| i32::from(d.year))
            .filter(|&y| y <= this_year)
            .max()
            .unwrap_or(this_year);
        ix
    }
}

impl Index {
    /// The index of a catalog already in memory.
    pub fn from_rows(rows: Rows, this_year: i32) -> Index {
        let mut b = Builder::default();
        rows.titles.into_iter().for_each(|t| b.title(t));
        for (id, kind, genre) in rows.genres {
            b.genre(id, kind, genre);
        }
        for (id, kind, name) in rows.keywords {
            b.keyword(id, kind, &name);
        }
        for c in rows.credits {
            b.credit(
                (c.tmdb_id, c.kind),
                c.person_id,
                &c.name,
                c.order,
                c.job.as_deref(),
            );
        }
        b.finish(this_year)
    }

    fn term(&mut self, t: &str) -> u32 {
        if let Some(&id) = self.vocab.get(t) {
            return id;
        }
        let id = self.vocab.len() as u32;
        self.vocab.insert(t.into(), id);
        id
    }

    fn finish_people(&mut self, people: usize, mut pairs: Vec<(u32, u32)>) {
        let p = &mut self.people;
        p.name_off.push(p.names.len() as u32);
        p.names.shrink_to_fit();
        // Merge the role bits of one person's several credits on one title.
        pairs.sort_unstable_by_key(|&(person, packed)| (person, packed & !ROLE_MASK));
        let mut off = vec![0u32; people + 1];
        let mut docs: Vec<u32> = Vec::with_capacity(pairs.len());
        let mut prev: Option<(u32, u32)> = None;
        for (person, packed) in pairs {
            let doc = packed & !ROLE_MASK;
            if prev == Some((person, doc)) {
                *docs.last_mut().expect("a previous credit") |= packed;
            } else {
                docs.push(packed);
                off[person as usize + 1] += 1;
                prev = Some((person, doc));
            }
        }
        for i in 0..people {
            off[i + 1] += off[i];
        }
        (p.off, p.docs) = (off, docs);

        let mut surnames: Vec<(u64, f32, u32)> = Vec::new();
        for i in 0..people as u32 {
            let name =
                &p.names[p.name_off[i as usize] as usize..p.name_off[i as usize + 1] as usize];
            let key = text::squash(name);
            if key.is_empty() {
                continue;
            }
            p.by_name.push((text::hash(&key) as u32, i));
            let standing = p.standing[i as usize];
            if standing >= FUZZY_PERSON_STANDING && key.len() >= 7 {
                p.fuzzy
                    .extend(text::delete_hashes(&key).into_iter().map(|h| (h, i)));
            }
            if standing >= SURNAME_STANDING / SURNAME_DOMINANCE
                && let Some(last) = text::words(name).last()
            {
                surnames.push((text::hash(last), standing, i));
            }
        }
        p.by_name.sort_unstable();
        p.fuzzy.sort_unstable();
        // Keep a surname only for a person who dominates everyone sharing it.
        surnames.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)));
        let mut i = 0;
        while i < surnames.len() {
            let (h, top, person) = surnames[i];
            let next = surnames
                .get(i + 1)
                .filter(|s| s.0 == h)
                .map_or(0.0, |s| s.1);
            if top >= SURNAME_STANDING && top >= next * SURNAME_DOMINANCE {
                p.by_surname.push((h, person));
            }
            while i < surnames.len() && surnames[i].0 == h {
                i += 1;
            }
        }
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    pub fn title_of(&self, doc: u32) -> &str {
        &self.titles[doc as usize]
    }

    pub fn doc_of(&self, kind: &str, tmdb_id: i64) -> Option<u32> {
        self.by_id
            .get(&(Kind::from_name(kind)?, u32::try_from(tmdb_id).ok()?))
            .copied()
    }

    // ---- lexical ----------------------------------------------------------

    pub fn term_id(&self, term: &str) -> Option<u32> {
        self.vocab.get(term).copied()
    }

    /// `doc << 3 | fields` for every title containing the term.
    pub fn postings(&self, term: u32) -> &[u32] {
        range(&self.term_off, &self.postings, term)
    }

    pub fn df(&self, term: u32) -> u32 {
        self.term_off[term as usize + 1] - self.term_off[term as usize]
    }

    /// Smoothed inverse document frequency.
    pub fn idf(&self, df: u32) -> f32 {
        let n = self.docs.len() as f32;
        (1.0 + (n - df as f32 + 0.5) / (df as f32 + 0.5)).ln()
    }

    /// The commonest vocabulary term within a typo of `term`, for a word the
    /// catalog has never seen. A linear scan: only unknown words pay for it.
    pub fn nearest_term(&self, term: &str) -> Option<u32> {
        let budget = text::typo_budget(term.len()).min(1);
        if budget == 0 {
            return None;
        }
        self.vocab
            .iter()
            .filter(|(t, _)| t.len().abs_diff(term.len()) <= budget)
            .filter(|(t, _)| text::edit_distance(t, term, budget).is_some())
            .map(|(_, &id)| id)
            .filter(|&id| self.df(id) >= 5)
            .max_by_key(|&id| (self.df(id), id))
    }

    // ---- keywords ---------------------------------------------------------

    pub fn keyword(&self, name: &str) -> Option<u32> {
        self.keywords.get(name).copied()
    }

    /// Every keyword as (slot, folded name).
    pub fn keyword_names(&self) -> impl Iterator<Item = (u32, &str)> {
        self.keywords.iter().map(|(name, &slot)| (slot, &**name))
    }

    pub fn keyword_name(&self, slot: u32) -> Option<&str> {
        self.keyword_names()
            .find(|&(s, _)| s == slot)
            .map(|(_, name)| name)
    }

    pub fn keyword_docs(&self, slot: u32) -> &[u32] {
        range(&self.kw_off, &self.kw_docs, slot)
    }

    pub fn doc_keywords(&self, doc: u32) -> &[u32] {
        range(&self.doc_kw_off, &self.doc_kws, doc)
    }

    // ---- vectors ----------------------------------------------------------

    pub fn has_vector(&self, doc: u32) -> bool {
        self.vec_scale[doc as usize] != 0.0
    }

    /// The title's vector, de-quantised (unit length to within rounding).
    pub fn vector(&self, doc: u32) -> Option<Vec<f32>> {
        let scale = self.vec_scale[doc as usize];
        (scale != 0.0).then(|| {
            self.row(doc)
                .iter()
                .map(|&x| f32::from(x) * scale)
                .collect()
        })
    }

    fn row(&self, doc: u32) -> &[i8] {
        &self.vecs[doc as usize * DIM..(doc as usize + 1) * DIM]
    }

    /// Cosine of `query` (unit length) with every title, brute force: 46M
    /// byte multiplies, a few milliseconds, no k cap and no recall loss to
    /// an ANN index. Titles without a vector get 0.
    pub fn similarities(&self, query: &[f32], out: &mut Vec<f32>) {
        let (q, q_scale) = quantize(query);
        out.clear();
        out.extend(
            self.vecs
                .chunks_exact(DIM)
                .zip(&self.vec_scale)
                .map(|(row, &scale)| dot_i8(row, &q) as f32 * scale * q_scale),
        );
    }

    // ---- people -----------------------------------------------------------

    pub fn person_name(&self, person: u32) -> &str {
        let p = &self.people;
        &p.names[p.name_off[person as usize] as usize..p.name_off[person as usize + 1] as usize]
    }

    /// `doc | role bits` for each title the person is credited on.
    pub fn person_docs(&self, person: u32) -> &[u32] {
        range(&self.people.off, &self.people.docs, person)
    }

    pub fn credit_doc(packed: u32) -> u32 {
        packed & !ROLE_MASK
    }

    fn person_ref(&self, person: u32) -> PersonRef {
        PersonRef {
            idx: person,
            name: self.person_name(person).to_string(),
        }
    }

    fn best_person(&self, candidates: impl Iterator<Item = u32>, floor: f32) -> Option<u32> {
        candidates
            .filter(|&p| self.people.standing[p as usize] >= floor)
            .max_by(|&a, &b| {
                self.people.standing[a as usize].total_cmp(&self.people.standing[b as usize])
            })
    }

    // ---- titles -----------------------------------------------------------

    /// Every title whose key is exactly `key`.
    pub fn titles_keyed(&self, key: &str) -> impl Iterator<Item = u32> + '_ {
        lookup(&self.title_keys, text::hash(key))
    }

    fn title_ref(&self, doc: u32, exact: bool) -> TitleRef {
        let d = &self.docs[doc as usize];
        TitleRef {
            doc,
            tmdb_id: i64::from(d.tmdb_id),
            kind: d.kind,
            title: self.title_of(doc).to_string(),
            year: (d.year != 0).then_some(i32::from(d.year)),
            runtime: (d.runtime != 0).then_some(u32::from(d.runtime)),
            votes: d.votes,
            exact,
        }
    }
}

/// How good a typo'd title match is: (off-year, edits, change in length,
/// fewer votes), the smallest wins. Same length first: swapped or mistyped
/// letters are likelier than a dropped one ("aliesn" is Aliens, not Alien).
type FuzzyRank = (bool, usize, usize, std::cmp::Reverse<u32>);

impl Catalog for Index {
    fn title(&self, key: &str) -> Option<TitleRef> {
        self.titles_keyed(key)
            .max_by_key(|&d| (self.docs[d as usize].votes, std::cmp::Reverse(d)))
            .map(|d| self.title_ref(d, true))
    }

    fn title_dated(&self, key: &str, year: i32) -> Option<TitleRef> {
        self.titles_keyed(key)
            .filter(|&d| (i32::from(self.docs[d as usize].year) - year).abs() <= 1)
            .max_by_key(|&d| (self.docs[d as usize].votes, std::cmp::Reverse(d)))
            .map(|d| self.title_ref(d, true))
    }

    fn title_fuzzy(&self, key: &str, year: Option<i32>) -> Option<TitleRef> {
        let budget = text::typo_budget(key.len());
        if budget == 0 {
            return None;
        }
        let mut best: Option<(FuzzyRank, u32)> = None;
        let mut hashes: Vec<u32> = text::delete_hashes(key).iter().map(|&h| h as u32).collect();
        hashes.sort_unstable();
        hashes.dedup();
        for h in hashes {
            for doc in lookup(&self.title_fuzzy, h) {
                let d = &self.docs[doc as usize];
                let have = text::squash(self.title_of(doc));
                let Some(dist) = text::edit_distance(&have, key, budget) else {
                    continue;
                };
                let off_year = year.is_some_and(|y| (i32::from(d.year) - y).abs() > 1);
                let rank = (
                    off_year,
                    dist,
                    have.len().abs_diff(key.len()),
                    std::cmp::Reverse(d.votes),
                );
                if best.is_none_or(|(have, _)| rank < have) {
                    best = Some((rank, doc));
                }
            }
        }
        // A year that matches nothing means this is not the title meant.
        best.filter(|((off_year, _, _, _), _)| !off_year)
            .map(|(_, doc)| self.title_ref(doc, false))
    }

    fn person(&self, key: &str, cued: bool) -> Option<PersonRef> {
        let floor = if cued {
            PERSON_STANDING_CUED
        } else {
            PERSON_STANDING
        };
        let named = lookup(&self.people.by_name, text::hash(key) as u32)
            .filter(|&p| text::squash(self.person_name(p)) == key);
        self.best_person(named, floor).map(|p| self.person_ref(p))
    }

    fn person_fuzzy(&self, key: &str) -> Option<PersonRef> {
        let budget = text::typo_budget(key.len()).min(1);
        let candidates = text::delete_hashes(key)
            .into_iter()
            .flat_map(|h| lookup(&self.people.fuzzy, h))
            .filter(|&p| {
                text::edit_distance(&text::squash(self.person_name(p)), key, budget).is_some()
            });
        self.best_person(candidates, FUZZY_PERSON_STANDING)
            .map(|p| self.person_ref(p))
    }

    fn surname(&self, token: &str) -> Option<PersonRef> {
        lookup(&self.people.by_surname, text::hash(token))
            .next()
            .map(|p| self.person_ref(p))
    }

    fn word_df(&self, token: &str) -> u32 {
        self.term_id(&text::stem(token)).map_or(0, |t| self.df(t))
    }
}

/// Scale a vector so its largest component is 127, and return the factor
/// that undoes it. Rank order against the f32 original is preserved to well
/// under a percent at 384 dimensions.
pub fn quantize(v: &[f32]) -> Quantized {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    if max == 0.0 || !max.is_finite() {
        return (vec![0; v.len()], 0.0);
    }
    let k = 127.0 / max;
    (v.iter().map(|x| (x * k).round() as i8).collect(), 1.0 / k)
}

/// i8 dot product. Written over fixed-size chunks with i16 products so LLVM
/// turns it into packed multiplies without any target-specific code.
fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    let mut total = 0i32;
    for (x, y) in a.chunks_exact(32).zip(b.chunks_exact(32)) {
        let mut acc = 0i32;
        for i in 0..32 {
            acc += i32::from(i16::from(x[i]) * i16::from(y[i]));
        }
        total += acc;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantised_dot_tracks_the_float_one() {
        // Two deterministic pseudo-random unit vectors.
        let make = |seed: u32| -> Vec<f32> {
            let mut s = seed;
            let mut v: Vec<f32> = (0..DIM)
                .map(|_| {
                    s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (s >> 8) as f32 / (1u32 << 24) as f32 - 0.5
                })
                .collect();
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter_mut().for_each(|x| *x /= n);
            v
        };
        let (a, b) = (make(1), make(2));
        let mut c = a.clone();
        c.iter_mut()
            .zip(&b)
            .for_each(|(x, y)| *x = 0.8 * *x + 0.6 * y);
        for (x, y) in [(&a, &b), (&a, &c), (&b, &c), (&a, &a)] {
            let exact: f32 = x.iter().zip(y.iter()).map(|(p, q)| p * q).sum();
            let ((qx, sx), (qy, sy)) = (quantize(x), quantize(y));
            let approx = dot_i8(&qx, &qy) as f32 * sx * sy;
            assert!((exact - approx).abs() < 0.01, "{exact} vs {approx}");
        }
        assert_eq!(quantize(&[0.0; 4]).1, 0.0);
    }

    #[test]
    fn csr_groups_and_dedups() {
        let (off, data) = csr(vec![(2, 7), (0, 3), (2, 5), (0, 3)], 3);
        assert_eq!(off, vec![0, 1, 1, 3]);
        assert_eq!(data, vec![3, 5, 7]);
    }
}
