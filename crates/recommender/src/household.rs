//! The household's lists as the gateway last sent them with /score, kept in
//! exchange.db (migration 0011) so the nightly tuner can replay the household
//! from this one file: no other service is asked, nothing leaves the box.
//!
//! They hold what `rolling-eval` reads from a snapshot's library.json,
//! rejections.json and user-feedback.json, in the same shapes.

use serde_json::{Value, json};
use sha2::Digest as _;
use sqlx::SqlitePool;

use crate::Result;
use crate::db::utc_now_iso;

/// A library title the gateway sent no date for counts as always owned.
const UNDATED: &str = "1970-01-01T00:00:00Z";
/// The household-wide lists' `sub`.
const HOUSEHOLD: &str = "";

/// The lists one (validated) /score body carried; an absent one is None.
pub struct Lists {
    sub: String,
    kind: &'static str,
    library: Option<Value>,
    rejections: Option<Value>,
    feedback: Option<Value>,
}

/// Entries by ascending id, so a reordered list is not a changed one.
fn by_id(mut entries: Vec<(i64, Value)>) -> Value {
    entries.sort_by_key(|(id, _)| *id);
    entries.dedup_by_key(|(id, _)| *id);
    entries.into_iter().map(|(_, v)| v).collect()
}

impl Lists {
    pub fn from_score(sub: &str, kind: &'static str, body: &Value) -> Self {
        let library = body["library"].as_array().map(|items| {
            by_id(
                items
                    .iter()
                    .filter_map(|x| {
                        let id = x["tmdb_id"].as_i64()?;
                        let added = x["added"].as_str().unwrap_or(UNDATED);
                        let row = json!({"tmdbId": id, "title": x["title"], "added": added});
                        Some((id, row))
                    })
                    .collect(),
            )
        });
        let id_row = |id: i64| (id, json!({ "id": id }));
        let rejections = body["household_rejections"]
            .as_array()
            .map(|ids| by_id(ids.iter().filter_map(Value::as_i64).map(id_row).collect()));
        let feedback = body["feedback"].as_array().map(|rows| {
            let of = |signal: &str| {
                by_id(
                    rows.iter()
                        .filter(|r| r["signal"] == signal)
                        .filter_map(|r| r["tmdb_id"].as_i64())
                        .map(id_row)
                        .collect(),
                )
            };
            json!({ "liked": of("like"), "disliked": of("dislike") })
        });
        Lists {
            sub: sub.into(),
            kind,
            library,
            rejections,
            feedback,
        }
    }

    /// Store what changed. An unchanged list costs one read.
    pub async fn remember(&self, pool: &SqlitePool) -> Result<()> {
        for (sub, list, value) in [
            (HOUSEHOLD, "library", &self.library),
            (HOUSEHOLD, "rejections", &self.rejections),
            (self.sub.as_str(), "feedback", &self.feedback),
        ] {
            let Some(value) = value else { continue };
            let text = value.to_string();
            let digest: String = sha2::Sha256::digest(text.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT digest FROM household_lists WHERE sub = ? AND kind = ? AND list = ?",
            )
            .bind(sub)
            .bind(self.kind)
            .bind(list)
            .fetch_optional(pool)
            .await?;
            if stored.as_ref() == Some(&digest) {
                continue;
            }
            sqlx::query(
                "INSERT INTO household_lists(sub, kind, list, json, digest, ts)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT(sub, kind, list) DO UPDATE SET
                   json = excluded.json, digest = excluded.digest, ts = excluded.ts",
            )
            .bind(sub)
            .bind(self.kind)
            .bind(list)
            .bind(text)
            .bind(digest)
            .bind(utc_now_iso())
            .execute(pool)
            .await?;
        }
        Ok(())
    }
}

/// A member's lists over both kinds, shaped as the snapshot's files.
pub struct Household {
    pub library: Value,
    /// The member's entry of user-feedback.json.
    pub feedback: Value,
    pub rejections: Value,
}

/// None until the gateway has sent a library.
pub async fn load(pool: &SqlitePool, sub: &str) -> Result<Option<Household>> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT kind, list, json FROM household_lists WHERE sub IN ('', ?)")
            .bind(sub)
            .fetch_all(pool)
            .await?;
    let mut out = Household {
        library: json!({"movie": [], "tv": []}),
        feedback: json!({"movie": {}, "tv": {}}),
        rejections: json!({"movie": [], "tv": []}),
    };
    let mut any_library = false;
    for (kind, list, text) in rows {
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| crate::Error::Invalid(format!("household_lists {kind} {list}: {e}")))?;
        let slot = match list.as_str() {
            "library" => {
                any_library = true;
                &mut out.library
            }
            "feedback" => &mut out.feedback,
            _ => &mut out.rejections,
        };
        slot[kind.as_str()] = value;
    }
    Ok(any_library.then_some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lists_survive_the_round_trip_and_are_written_only_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("exchange.db"))
            .await
            .unwrap();
        assert!(load(&pool, "local:a").await.unwrap().is_none());
        let body = json!({
            "library": [{"tmdb_id": 9, "title": "Nine", "added": "2030-01-02T00:00:00Z"},
                        {"tmdb_id": 3, "title": "Three"}, {"title": "no id"}],
            "feedback": [{"tmdb_id": 5, "signal": "like"}, {"tmdb_id": 6, "signal": "dislike"}],
            "household_rejections": [8, 7],
        });
        let keep = |body: Value| {
            let pool = pool.clone();
            async move {
                Lists::from_score("local:a", "movie", &body)
                    .remember(&pool)
                    .await
                    .unwrap();
                sqlx::query_scalar::<_, String>("SELECT ts FROM household_lists ORDER BY list")
                    .fetch_all(&pool)
                    .await
                    .unwrap()
            }
        };
        let first = keep(body.clone()).await;
        assert_eq!(first.len(), 3);
        // The same lists in another order are the same lists.
        let mut turned = body.clone();
        turned["library"].as_array_mut().unwrap().reverse();
        assert_eq!(keep(turned).await, first);

        let h = load(&pool, "local:a").await.unwrap().unwrap();
        assert_eq!(
            h.library["movie"],
            json!([{"tmdbId": 3, "title": "Three", "added": UNDATED},
                   {"tmdbId": 9, "title": "Nine", "added": "2030-01-02T00:00:00Z"}])
        );
        assert_eq!(h.library["tv"], json!([]));
        assert_eq!(
            h.feedback["movie"],
            json!({"liked": [{"id": 5}], "disliked": [{"id": 6}]})
        );
        assert_eq!(h.rejections["movie"], json!([{"id": 7}, {"id": 8}]));
        // Another member shares the library, not the feedback.
        let other = load(&pool, "local:b").await.unwrap().unwrap();
        assert_eq!(other.library, h.library);
        assert_eq!(other.feedback["movie"], json!({}));

        // A body without lists (stored-rows mode) changes nothing.
        assert_eq!(keep(json!({"library": null})).await, first);
        let grown = keep(json!({"library": [{"tmdb_id": 1}]})).await;
        assert_ne!(grown, first);
    }
}
