//! Search's own title vectors: gte-small over the title, year, plot, genres
//! and keywords, which finds a half-remembered film about three times as
//! often as the recommender's MiniLM vectors. They live in
//! `title_search_vectors` (migration 0010), one int8 row per title with the
//! hash of the text it was made from and the model that made it.
//!
//! [`catch_up`] writes what is missing or out of date and nothing else, a few
//! titles per transaction, so it can stop at any moment and carry on later.
//! Until [`ready`] says the set is complete, search keeps using the
//! recommender's vectors: two models' vectors cannot be compared.

use std::sync::Arc;
use std::time::Duration;

use sqlx::{Row, SqlitePool};

use super::index::quantize;
use super::text;
use crate::embed::{Embedder, SEARCH_MODEL, SEARCH_MODEL_REVISION};
use crate::{Error, Result};

pub const TABLE: &str = "title_search_vectors";
/// `part` of the vector made from the catalog's own text. Other parts are
/// free for further texts about the same title (a fuller plot).
pub const PART_CATALOG: i64 = 0;
/// Bump when [`document`] changes: every vector is then rebuilt.
const TEXT_VERSION: u32 = 1;
/// Search switches to these vectors once this share of titles has one; the
/// few titles added since the last run are found by words until they do.
const READY_SHARE: f64 = 0.98;
const KEYWORDS: i64 = 20;
/// Titles read per scan step.
const SCAN: i64 = 2_000;
/// Titles encoded at a time: a second or two, so a search never waits long
/// and a restart loses nothing worth keeping. Larger batches are no faster.
const BATCH: usize = 8;

/// Which vectors an index is built from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Space {
    /// The recommender's MiniLM vectors in `title_features`.
    Features,
    /// Search's own, in `table` (qualified when it sits in an attached file).
    Search { table: String },
}

/// Model, revision and text recipe: vectors compare only within one identity.
pub fn identity() -> String {
    format!("{SEARCH_MODEL}@{SEARCH_MODEL_REVISION}/text{TEXT_VERSION}")
}

/// TMDB's genre names, spelled the way the catalog text names them.
fn genre_name(id: i64) -> Option<&'static str> {
    Some(match id {
        28 => "Action",
        12 => "Adventure",
        16 => "Animation",
        35 => "Comedy",
        80 => "Crime",
        99 => "Documentary",
        18 => "Drama",
        10751 => "Family",
        14 => "Fantasy",
        36 => "History",
        27 => "Horror",
        10402 => "Music",
        9648 => "Mystery",
        10749 => "Romance",
        878 => "Science Fiction",
        10770 => "TV Movie",
        53 => "Thriller",
        10752 => "War",
        37 => "Western",
        10759 => "Action & Adventure",
        10762 => "Kids",
        10763 => "News",
        10764 => "Reality",
        10765 => "Sci-Fi & Fantasy",
        10766 => "Soap",
        10767 => "Talk",
        10768 => "War & Politics",
        _ => return None,
    })
}

/// The text a title is embedded from.
pub fn document(
    title: &str,
    year: Option<i64>,
    overview: &str,
    genres: &[&str],
    keywords: &[&str],
) -> String {
    let year = year.map(|y| format!(" ({y})")).unwrap_or_default();
    format!(
        "{title}{year} — {overview} Genres: {}. Keywords: {}.",
        genres.join(", "),
        keywords.join(", ")
    )
}

/// (titles with a current vector, titles). Zero vectors where the table does
/// not exist yet.
pub async fn coverage(pool: &SqlitePool, table: &str) -> Result<(i64, i64)> {
    let titles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM titles")
        .fetch_one(pool)
        .await?;
    if table == TABLE && !super::load::has_table(pool, TABLE).await? {
        return Ok((0, titles));
    }
    let sql = format!(
        "SELECT COUNT(*) FROM titles t JOIN {table} v
           ON v.kind = t.kind AND v.tmdb_id = t.tmdb_id AND v.part = {PART_CATALOG}
         WHERE v.model = ?"
    );
    let have = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(identity())
        .fetch_one(pool)
        .await?;
    Ok((have, titles))
}

/// Are there enough vectors to search with?
pub async fn ready(pool: &SqlitePool, table: &str) -> Result<bool> {
    let (have, titles) = coverage(pool, table).await?;
    Ok(have > 0 && have as f64 >= READY_SHARE * titles as f64)
}

/// The last write to the table: moves when upkeep changed a vector.
pub async fn last_write(pool: &SqlitePool, table: &str) -> Result<String> {
    let sql = format!("SELECT COALESCE(MAX(computed_at), '') FROM {table}");
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await?)
}

struct Pending {
    tmdb_id: i64,
    kind: String,
    text: String,
    hash: i64,
}

/// One scan step after `last`: the next titles whose vector is missing, of
/// another model, or of another text; and where to continue, if anywhere.
async fn scan(pool: &SqlitePool, last: i64) -> Result<(Vec<Pending>, Option<i64>)> {
    let rows = sqlx::query(
        "SELECT t.rowid AS rid, t.tmdb_id, t.kind, t.title, t.year, t.overview,
                (SELECT GROUP_CONCAT(g.genre_id ORDER BY g.genre_id) FROM title_genres g
                 WHERE g.kind = t.kind AND g.tmdb_id = t.tmdb_id) AS genres,
                (SELECT GROUP_CONCAT(k.keyword, char(31)) FROM (
                   SELECT keyword FROM title_keywords
                   WHERE kind = t.kind AND tmdb_id = t.tmdb_id AND keyword IS NOT NULL
                   ORDER BY keyword_id LIMIT ?) k) AS keywords,
                v.text_hash
         FROM titles t
         LEFT JOIN title_search_vectors v
           ON v.kind = t.kind AND v.tmdb_id = t.tmdb_id AND v.part = ? AND v.model = ?
         WHERE t.rowid > ? ORDER BY t.rowid LIMIT ?",
    )
    .bind(KEYWORDS)
    .bind(PART_CATALOG)
    .bind(identity())
    .bind(last)
    .bind(SCAN)
    .fetch_all(pool)
    .await?;
    let next = rows.last().map(|r| r.try_get("rid")).transpose()?;
    let mut out = Vec::new();
    for r in &rows {
        let genres: Option<&str> = r.try_get("genres")?;
        let genres: Vec<&str> = genres
            .unwrap_or_default()
            .split(',')
            .filter_map(|g| genre_name(g.parse().ok()?))
            .collect();
        let keywords: Option<&str> = r.try_get("keywords")?;
        let keywords: Vec<&str> = keywords
            .unwrap_or_default()
            .split('\u{1f}')
            .filter(|k| !k.is_empty())
            .collect();
        let text = document(
            r.try_get("title")?,
            r.try_get("year")?,
            r.try_get::<Option<&str>, _>("overview")?
                .unwrap_or_default(),
            &genres,
            &keywords,
        );
        let hash = text::hash(&text) as i64;
        if r.try_get::<Option<i64>, _>("text_hash")? != Some(hash) {
            out.push(Pending {
                tmdb_id: r.try_get("tmdb_id")?,
                kind: r.try_get("kind")?,
                text,
                hash,
            });
        }
    }
    Ok((out, next))
}

async fn persist(pool: &SqlitePool, batch: &[Pending], vecs: &[Vec<f32>]) -> Result<()> {
    let (model, now) = (identity(), crate::db::utc_now_iso());
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for (p, v) in batch.iter().zip(vecs) {
        let (q, scale) = quantize(v);
        let blob: Vec<u8> = q.iter().map(|&x| x as u8).collect();
        sqlx::query(
            "INSERT INTO title_search_vectors
               (tmdb_id, kind, part, model, text_hash, scale, embedding, computed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(tmdb_id, kind, part) DO UPDATE SET
               model=excluded.model, text_hash=excluded.text_hash, scale=excluded.scale,
               embedding=excluded.embedding, computed_at=excluded.computed_at",
        )
        .bind(p.tmdb_id)
        .bind(&p.kind)
        .bind(PART_CATALOG)
        .bind(&model)
        .bind(p.hash)
        .bind(f64::from(scale))
        .bind(blob)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Bring every title's vector up to date, `limit` titles at most; returns
/// how many were written. After each batch `rest` says how long to stay off
/// the CPU, given how long the batch took.
pub async fn catch_up(
    pool: &SqlitePool,
    embedder: Arc<Embedder>,
    limit: Option<usize>,
    rest: impl Fn(Duration) -> Duration,
) -> Result<usize> {
    let (have, titles) = coverage(pool, TABLE).await?;
    let limit = limit.unwrap_or(usize::MAX);
    let t0 = std::time::Instant::now();
    let (mut done, mut last, mut told) = (0usize, 0i64, 0usize);
    while done < limit {
        let (mut pending, next) = scan(pool, last).await?;
        let Some(next) = next else { break };
        last = next;
        pending.truncate(limit - done);
        // Texts of one length share a batch, so little of it is padding.
        pending.sort_by_key(|p| p.text.len());
        for batch in pending.chunks(BATCH) {
            let t = std::time::Instant::now();
            let texts: Vec<String> = batch.iter().map(|p| p.text.clone()).collect();
            let e = embedder.clone();
            let vecs = tokio::task::spawn_blocking(move || e.encode(&texts))
                .await
                .map_err(|e| Error::Embed(e.to_string()))??;
            persist(pool, batch, &vecs).await?;
            done += batch.len();
            tokio::time::sleep(rest(t.elapsed())).await;
        }
        if done >= told + 1_000 {
            told = done;
            tracing::info!(
                "search vectors: {} of {titles} titles, {:.1} per second",
                (have + done as i64).min(titles),
                done as f64 / t0.elapsed().as_secs_f64()
            );
        }
    }
    if done > 0 {
        tracing::info!(
            "search vectors: {done} written in {:.0}s",
            t0.elapsed().as_secs_f64()
        );
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_reads_like_the_measured_recipe() {
        assert_eq!(
            document(
                "Alien",
                Some(1979),
                "A crew is hunted.",
                &["Horror", "Science Fiction"],
                &["spacecraft"]
            ),
            "Alien (1979) — A crew is hunted. Genres: Horror, Science Fiction. Keywords: spacecraft."
        );
        assert_eq!(
            document("Untitled", None, "", &[], &[]),
            "Untitled —  Genres: . Keywords: ."
        );
    }

    /// A stand-in for the encoder: one axis per title.
    async fn write(pool: &SqlitePool, pending: &[Pending]) {
        let vecs: Vec<Vec<f32>> = (0..pending.len())
            .map(|i| (0..384).map(|j| f32::from(u8::from(j == i))).collect())
            .collect();
        persist(pool, pending, &vecs).await.unwrap();
    }

    #[tokio::test]
    async fn only_missing_changed_or_foreign_vectors_are_pending() {
        let (_dir, pool) = super::super::tests::fixture(true).await;
        let (all, next) = scan(&pool, 0).await.unwrap();
        let titles = all.len();
        assert_eq!(coverage(&pool, TABLE).await.unwrap(), (0, titles as i64));
        assert!(next.is_some());
        assert!(scan(&pool, next.unwrap()).await.unwrap().1.is_none());

        // Stopped half way: the rest is what remains.
        write(&pool, &all[..10]).await;
        assert!(!ready(&pool, TABLE).await.unwrap());
        let (left, _) = scan(&pool, 0).await.unwrap();
        assert_eq!(left.len(), titles - 10);
        write(&pool, &left).await;
        assert!(ready(&pool, TABLE).await.unwrap());
        assert!(scan(&pool, 0).await.unwrap().0.is_empty());

        // A new keyword changes the text; a vote count does not.
        sqlx::query("UPDATE titles SET vote_count = 1")
            .execute(&pool)
            .await
            .unwrap();
        assert!(scan(&pool, 0).await.unwrap().0.is_empty());
        sqlx::query("INSERT INTO title_keywords VALUES (1, 'movie', 999999999999, 'hacker')")
            .execute(&pool)
            .await
            .unwrap();
        let (changed, _) = scan(&pool, 0).await.unwrap();
        assert_eq!(changed.len(), 1);
        assert!(changed[0].text.ends_with("hacker."), "{}", changed[0].text);

        // Another model's vectors are no vectors, and are replaced in place.
        sqlx::query("UPDATE title_search_vectors SET model = 'other'")
            .execute(&pool)
            .await
            .unwrap();
        let (all, _) = scan(&pool, 0).await.unwrap();
        assert_eq!(all.len(), titles);
        assert!(!ready(&pool, TABLE).await.unwrap());
        write(&pool, &all).await;
        assert_eq!(
            coverage(&pool, TABLE).await.unwrap(),
            (titles as i64, titles as i64)
        );
    }
}
