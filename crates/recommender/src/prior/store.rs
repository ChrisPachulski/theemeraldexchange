//! The prior in exchange.db (migration 0011): `load-prior` imports a file,
//! the recipe reads it back as a [`PriorIndex`].

use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

use super::file::{Header, PriorFile, Scalar};
use super::index::{Fold, PriorIndex};
use crate::db::{deserialize_f32, serialize_f32, utc_now_iso};
use crate::{Error, Result};

/// Replace the kind's prior with `file`, atomically. Returns (titles, vectors).
pub async fn load(pool: &SqlitePool, file: &PriorFile) -> Result<(usize, usize)> {
    let h = &file.header;
    if !matches!(h.kind.as_str(), "movie" | "tv") {
        return Err(Error::Invalid(format!(
            "prior of unknown kind {:?}",
            h.kind
        )));
    }
    let digest: String = Sha256::digest(file.to_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM title_prior WHERE kind = ?")
        .bind(&h.kind)
        .execute(&mut *tx)
        .await?;
    let mut next_vec = 0usize;
    for s in &file.scalars {
        let has = file.vec_ids.get(next_vec) == Some(&s.tmdb_id);
        let blob = has.then(|| {
            let v = &file.vectors[next_vec * h.dim..(next_vec + 1) * h.dim];
            next_vec += 1;
            serialize_f32(v)
        });
        sqlx::query(
            "INSERT INTO title_prior(kind, tmdb_id, n_ratings, mean_rating, vector)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&h.kind)
        .bind(s.tmdb_id)
        .bind(i64::from(s.n_ratings))
        .bind(f64::from(s.mean_rating))
        .bind(blob)
        .execute(&mut *tx)
        .await?;
    }
    if next_vec != file.vec_ids.len() {
        return Err(Error::Invalid(
            "prior file: a vector's title has no scalar row".into(),
        ));
    }
    sqlx::query(
        "INSERT INTO title_prior_meta(kind, dataset, dim, n_titles, n_vectors, header_json,
                                      file_sha256, loaded_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(kind) DO UPDATE SET
           dataset = excluded.dataset, dim = excluded.dim, n_titles = excluded.n_titles,
           n_vectors = excluded.n_vectors, header_json = excluded.header_json,
           file_sha256 = excluded.file_sha256, loaded_at = excluded.loaded_at",
    )
    .bind(&h.kind)
    .bind(&h.dataset.name)
    .bind(h.dim as i64)
    .bind(h.n_items as i64)
    .bind(h.n_vectors as i64)
    .bind(serde_json::to_string(h).expect("header serializes"))
    .bind(digest)
    .bind(utc_now_iso())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((file.scalars.len(), file.vec_ids.len()))
}

/// Remove every loaded prior. Returns the rows deleted.
pub async fn unload(pool: &SqlitePool) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM title_prior")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM title_prior_meta")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(n)
}

/// What identifies the kind's loaded prior; None when there is none.
pub async fn generation(pool: &SqlitePool, kind: &str) -> Result<Option<String>> {
    let got = sqlx::query_scalar(
        "SELECT file_sha256 || '@' || loaded_at FROM title_prior_meta WHERE kind = ?",
    )
    .bind(kind)
    .fetch_optional(pool)
    .await;
    match got {
        // A read-only snapshot taken before migration 0011 has no prior.
        Err(sqlx::Error::Database(e)) if e.message().contains("no such table") => Ok(None),
        other => Ok(other?),
    }
}

/// The kind's prior, or None when none is loaded.
pub async fn load_index(pool: &SqlitePool, kind: &str) -> Result<Option<PriorIndex>> {
    let Some(generation) = generation(pool, kind).await? else {
        return Ok(None);
    };
    let header: String =
        sqlx::query_scalar("SELECT header_json FROM title_prior_meta WHERE kind = ?")
            .bind(kind)
            .fetch_one(pool)
            .await?;
    let h: Header = serde_json::from_str(&header)
        .map_err(|e| Error::Invalid(format!("title_prior_meta header: {e}")))?;
    let rows = sqlx::query(
        "SELECT tmdb_id, n_ratings, mean_rating, vector FROM title_prior
         WHERE kind = ? ORDER BY tmdb_id",
    )
    .bind(kind)
    .fetch_all(pool)
    .await?;
    let mut scalars = Vec::with_capacity(rows.len());
    let (mut ids, mut vecs) = (Vec::new(), Vec::new());
    for r in &rows {
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        scalars.push(Scalar {
            tmdb_id,
            n_ratings: r.try_get::<i64, _>("n_ratings")? as u32,
            mean_rating: r.try_get::<f64, _>("mean_rating")? as f32,
        });
        if let Some(blob) = r.try_get::<Option<&[u8]>, _>("vector")? {
            ids.push(tmdb_id);
            vecs.extend(deserialize_f32(blob, Some(h.dim))?);
        }
    }
    let index = tokio::task::spawn_blocking(move || {
        PriorIndex::new(
            h.dim,
            ids,
            vecs,
            &scalars,
            h.global_mean,
            h.method.shrink,
            Fold {
                alpha: h.method.alpha,
                neg_alpha: h.method.neg_alpha,
                reg: h.method.reg,
            },
            h.calibration.as_ref(),
            h.dataset.name.clone(),
            generation,
        )
    })
    .await
    .map_err(|e| Error::Invalid(format!("prior index build panicked: {e}")))?;
    Ok(Some(index))
}
