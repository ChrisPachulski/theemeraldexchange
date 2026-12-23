//! exchange.db into the search index: the only place search reads the catalog
//! tables. Nothing is written back. Certificates come from
//! `title_certifications` (migration 0009, filled by the ingest); a snapshot
//! without the table falls back to a `certification` in `raw_json`.
//!
//! Title vectors come from `title_search_vectors` once those are complete
//! ([`super::vectors`]), else from the recommender's `title_features`.

use sqlx::{Row, SqlitePool};

use super::index::{Builder, DIM, Index, TitleRow, quantize};
use super::lexicon::Kind;
use super::vectors::{self, Space};
use crate::Result;
use crate::db::{TableGeneration, table_generation};

/// The crew jobs worth searching by name; the long tail (stunts, makeup)
/// would triple the postings for no query anyone types.
const CREW_JOBS: &str = "'Director','Writer','Screenplay','Story','Creator','Novel',\
                         'Original Music Composer','Director of Photography'";

/// Rows per read: a page of titles carries overviews and 1.5 KB vectors, so
/// small pages keep the load's peak memory near the finished index's size.
const PAGE: i64 = 4_000;

/// The tables whose change means the index is stale.
const WATCHED_TABLES: &[(&str, Option<&str>)] = &[
    ("titles", Some("fetched_at")),
    ("title_features", Some("computed_at")),
    ("title_keywords", None),
    ("title_cast", None),
    ("title_crew", None),
];

/// The catalog fingerprint an index was built from, compared to tell a stale
/// one. Certificates count too (a backfill changes who may see what), where
/// the table exists: a snapshot from before migration 0009 has none.
pub async fn generation(pool: &SqlitePool) -> Result<Vec<TableGeneration>> {
    let mut tables = WATCHED_TABLES.to_vec();
    if has_table(pool, "title_certifications").await? {
        tables.push(("title_certifications", None));
    }
    table_generation(pool, &tables).await
}

pub(super) async fn has_table(pool: &SqlitePool, name: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE name = ?")
            .bind(name)
            .fetch_one(pool)
            .await?
            > 0,
    )
}

/// Read the whole catalog with the title vectors of `space`. A few seconds
/// and one pass per table; the service swaps the result in when
/// [`generation`] moves.
pub async fn load(pool: &SqlitePool, space: &Space) -> Result<Index> {
    // Certifications: the catalog's own table when present, else the
    // `certification` the TMDB payload carries.
    let cert_sql = if has_table(pool, "title_certifications").await? {
        "COALESCE((SELECT c.certification FROM title_certifications c
                   WHERE c.tmdb_id = t.tmdb_id AND c.kind = t.kind),
                  json_extract(t.raw_json, '$.certification'))"
    } else {
        "json_extract(t.raw_json, '$.certification')"
    };
    let (vec_cols, vec_join) = match space {
        Space::Features => (
            "f.embedding, f.feature_json, NULL AS scale",
            format!(
                "LEFT JOIN title_features f ON f.kind = t.kind AND f.tmdb_id = t.tmdb_id
                                           AND f.dim = {DIM}"
            ),
        ),
        Space::Search { table } => (
            "f.embedding, NULL AS feature_json, f.scale",
            format!(
                "LEFT JOIN {table} f ON f.kind = t.kind AND f.tmdb_id = t.tmdb_id
                                    AND f.part = {} AND f.model = '{}'",
                vectors::PART_CATALOG,
                vectors::identity()
            ),
        ),
    };
    let sql = format!(
        "SELECT t.rowid AS rid, t.tmdb_id, t.kind, t.title, t.original_title, t.year,
                t.overview, t.vote_average, t.vote_count, t.runtime, t.original_language, t.adult,
                {cert_sql} AS cert, {vec_cols}
         FROM titles t {vec_join}
         WHERE t.rowid > ? ORDER BY t.rowid LIMIT {PAGE}"
    );
    let mut b = Builder::default();
    let mut last = 0i64;
    loop {
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind(last)
            .fetch_all(pool)
            .await?;
        let Some(tail) = rows.last() else { break };
        last = tail.try_get("rid")?;
        for r in &rows {
            let Some(kind) = Kind::from_name(r.try_get("kind")?) else {
                continue;
            };
            let Ok(tmdb_id) = u32::try_from(r.try_get::<i64, _>("tmdb_id")?) else {
                continue;
            };
            let vector = match (r.try_get::<Option<&[u8]>, _>("embedding")?, space) {
                (Some(blob), Space::Features) if blob.len() == DIM * 4 => {
                    let stored: Vec<f32> = blob
                        .chunks_exact(4)
                        .map(|c| f32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                        .collect();
                    let features: Option<&str> = r.try_get("feature_json")?;
                    Some(quantize(&text_vector(
                        &stored,
                        features.unwrap_or_default(),
                    )))
                }
                (Some(blob), Space::Search { .. }) if blob.len() == DIM => Some((
                    blob.iter().map(|&x| x as i8).collect(),
                    r.try_get::<f64, _>("scale")? as f32,
                )),
                _ => None,
            };
            let int = |col: &str| r.try_get::<Option<i64>, _>(col);
            b.title(TitleRow {
                tmdb_id,
                kind,
                title: r.try_get("title")?,
                original_title: r.try_get("original_title")?,
                overview: r.try_get("overview")?,
                year: int("year")?.map(|y| y.clamp(0, 9999) as i32),
                runtime: int("runtime")?.map(|m| m.clamp(0, 60_000) as u32),
                votes: int("vote_count")?
                    .unwrap_or(0)
                    .clamp(0, i64::from(u32::MAX)) as u32,
                rating: r.try_get::<Option<f64>, _>("vote_average")?.unwrap_or(0.0) as f32,
                lang: r.try_get("original_language")?,
                certification: r.try_get("cert")?,
                adult: r.try_get::<i64, _>("adult")? != 0,
                vector,
            });
        }
    }

    let rows: Vec<(i64, String, i64)> =
        sqlx::query_as("SELECT tmdb_id, kind, genre_id FROM title_genres")
            .fetch_all(pool)
            .await?;
    for (id, kind, genre) in rows {
        if let Some(kind) = Kind::from_name(&kind) {
            b.genre(id, kind, genre);
        }
    }
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT tmdb_id, kind, keyword FROM title_keywords")
            .fetch_all(pool)
            .await?;
    for (id, kind, name) in rows {
        if let (Some(kind), Some(name)) = (Kind::from_name(&kind), name) {
            b.keyword(id, kind, &name);
        }
    }
    load_credits(pool, &mut b).await?;
    Ok(b.finish(chrono::Datelike::year(&chrono::Utc::now())))
}

async fn load_credits(pool: &SqlitePool, b: &mut Builder) -> Result<()> {
    let queries = [
        format!(
            "SELECT rowid AS rid, tmdb_id, kind, person_id, name, order_idx, NULL AS job
             FROM title_cast WHERE rowid > ? ORDER BY rowid LIMIT {}",
            PAGE * 10
        ),
        format!(
            "SELECT rowid AS rid, tmdb_id, kind, person_id, name, NULL AS order_idx, job
             FROM title_crew WHERE rowid > ? AND job IN ({CREW_JOBS})
             ORDER BY rowid LIMIT {}",
            PAGE * 10
        ),
    ];
    for sql in queries {
        let mut last = 0i64;
        loop {
            let rows = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(last)
                .fetch_all(pool)
                .await?;
            let Some(tail) = rows.last() else { break };
            last = tail.try_get("rid")?;
            for r in &rows {
                let (Some(kind), Some(name)) = (
                    Kind::from_name(r.try_get("kind")?),
                    r.try_get::<Option<&str>, _>("name")?,
                ) else {
                    continue;
                };
                b.credit(
                    (r.try_get("tmdb_id")?, kind),
                    r.try_get("person_id")?,
                    name,
                    r.try_get("order_idx")?,
                    r.try_get("job")?,
                );
            }
        }
    }
    Ok(())
}

/// The pure "title — overview" embedding behind a stored feature vector.
///
/// featurize stores `normalize(text + 0.30 genre + 0.15 keyword)`, which
/// clusters titles by genre set: right for taste neighbours, wrong for a
/// typed request, whose vector has no perturbation (measured: clean vectors
/// answer about three times as many plain-text requests). The perturbations
/// are a pure function of the ids `feature_json` records, and the text
/// vector had unit length, so it can be recovered exactly, with no second
/// vector column and no re-encoding: with `s` the stored vector and `p` the
/// perturbation, `text = n s - p` where `|n s - p| = 1`.
fn text_vector(stored: &[f32], feature_json: &str) -> Vec<f32> {
    #[derive(serde::Deserialize)]
    struct Features {
        #[serde(default)]
        genres: Vec<i64>,
        #[serde(default)]
        keywords: Vec<i64>,
    }
    let Ok(f) = serde_json::from_str::<Features>(feature_json) else {
        return stored.to_vec();
    };
    if f.genres.is_empty() && f.keywords.is_empty() {
        return stored.to_vec();
    }
    let g = crate::featurize::genre_perturbation(&f.genres);
    let k = crate::featurize::keyword_perturbation(&f.keywords);
    let p: Vec<f32> = g
        .iter()
        .zip(&k)
        .map(|(g, k)| crate::featurize::GENRE_WEIGHT * g + crate::featurize::KEYWORD_WEIGHT * k)
        .collect();
    let sp: f32 = stored.iter().zip(&p).map(|(s, p)| s * p).sum();
    let pp: f32 = p.iter().map(|p| p * p).sum();
    let disc = sp * sp - pp + 1.0;
    if disc < 0.0 {
        return stored.to_vec();
    }
    let n = sp + disc.sqrt();
    let mut text: Vec<f32> = stored.iter().zip(&p).map(|(s, p)| n * s - p).collect();
    let norm = crate::embed::l2_norm(&text);
    if norm > 0.0 {
        text.iter_mut().for_each(|x| *x /= norm);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_vector_undoes_the_featurize_perturbation() {
        let mut s = 7u32;
        let mut text: Vec<f32> = (0..DIM)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect();
        let n = crate::embed::l2_norm(&text);
        text.iter_mut().for_each(|x| *x /= n);
        let (genres, keywords) = (vec![18i64, 35, 10749], vec![10_000_004i64, 10_000_250, 818]);
        let g = crate::featurize::genre_perturbation(&genres);
        let k = crate::featurize::keyword_perturbation(&keywords);
        let mut stored: Vec<f32> = (0..DIM)
            .map(|i| text[i] + 0.30 * g[i] + 0.15 * k[i])
            .collect();
        let n = crate::embed::l2_norm(&stored);
        stored.iter_mut().for_each(|x| *x /= n);
        let json = r#"{"genres": [18, 35, 10749], "keywords": [818, 10000004, 10000250], "text_norm": 1.0}"#;
        let back = text_vector(&stored, json);
        let worst = back
            .iter()
            .zip(&text)
            .map(|(a, b)| (a - b).abs())
            .fold(0f32, f32::max);
        assert!(worst < 1e-4, "{worst}");
        // No recorded features: the stored vector is the text vector.
        assert_eq!(text_vector(&stored, "{}"), stored);
        assert_eq!(text_vector(&stored, "not json"), stored);
    }
}
