//! Who is asking: what they have watched, what rating cap binds them, what
//! the household owns. This is the one seam between search and the rest of
//! the product, kept to three SQL-backed lookups so both shapes work:
//!
//! - [`MemberSource::Tables`]: a catalog with its own `members(member,
//!   rating_cap)` and `watch_state(member, tmdb_id, kind, watched_at)`.
//! - [`MemberSource::Feedback`]: the product. Watched is `user_feedback`
//!   rows with signal 'watched' under the member's sub, and the older plays
//!   in `watch_history` (migration 0012); owned is the library the gateway
//!   last sent (`household_lists`, migration 0011). The cap is the
//!   gateway's to know (`stores::effective_cap`), so the gateway sends it
//!   with the request and a member it sent none for is refused.
//!
//! The cap rule itself is the gateway's `parental::rating_allowed`: no cap
//! allows all; under a cap a title with no certification on the scale is
//! blocked (fail closed); a cap off the scale cannot be enforced and allows.

use std::collections::HashMap;

use sqlx::SqlitePool;

use super::lexicon::severity;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberSource {
    Tables,
    Feedback,
}

pub struct Household {
    pool: SqlitePool,
    pub source: MemberSource,
}

async fn has_table(pool: &SqlitePool, name: &str) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
    )
    .bind(name)
    .fetch_one(pool)
    .await?
        > 0)
}

impl Household {
    /// Use the catalog's own member tables when both exist.
    pub async fn detect(pool: SqlitePool) -> Result<Self> {
        let tables = has_table(&pool, "members").await? && has_table(&pool, "watch_state").await?;
        Ok(Household {
            pool,
            source: if tables {
                MemberSource::Tables
            } else {
                MemberSource::Feedback
            },
        })
    }

    /// (kind, tmdb_id) of everything the member has watched.
    pub async fn watched(&self, member: &str) -> Result<Vec<(String, i64)>> {
        let sql = match self.source {
            MemberSource::Tables => "SELECT kind, tmdb_id FROM watch_state WHERE member = ?",
            MemberSource::Feedback if has_table(&self.pool, "watch_history").await? => {
                "SELECT kind, tmdb_id FROM user_feedback WHERE sub = ?1 AND signal = 'watched'
                 UNION SELECT kind, tmdb_id FROM watch_history WHERE sub = ?1"
            }
            MemberSource::Feedback => {
                "SELECT kind, tmdb_id FROM user_feedback WHERE sub = ? AND signal = 'watched'"
            }
        };
        Ok(sqlx::query_as(sql)
            .bind(member)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The household's member names, for requests that name one ("that sam
    /// hasn't seen"). The product keys members by opaque sub, which nobody
    /// types: there the asker is always the request's own member.
    pub async fn member_names(&self) -> Result<Vec<String>> {
        match self.source {
            MemberSource::Tables => Ok(sqlx::query_scalar("SELECT member FROM members")
                .fetch_all(&self.pool)
                .await?),
            MemberSource::Feedback => Ok(Vec::new()),
        }
    }

    /// (kind, tmdb_id) of everything in the library.
    pub async fn owned(&self) -> Result<Vec<(String, i64)>> {
        // Nothing fills library_items on a live server.
        let sql = if has_table(&self.pool, "household_lists").await? {
            "SELECT kind, tmdb_id FROM library_items
             UNION SELECT l.kind, json_extract(j.value, '$.tmdbId')
               FROM household_lists l, json_each(l.json) j
              WHERE l.sub = '' AND l.list = 'library'
                AND json_extract(j.value, '$.tmdbId') > 0"
        } else {
            "SELECT kind, tmdb_id FROM library_items"
        };
        Ok(sqlx::query_as(sql).fetch_all(&self.pool).await?)
    }

    /// The strictest cap among `members`, on the severity scale; None when
    /// nobody asking is capped. `sent` is what the caller supplied (the
    /// gateway's view), which wins over the member table.
    pub async fn cap(
        &self,
        members: &[String],
        sent: Option<&HashMap<String, Option<String>>>,
    ) -> Result<Option<u8>> {
        let mut strictest: Option<u8> = None;
        for member in members {
            let cap: Option<String> = match sent.and_then(|caps| caps.get(member)) {
                Some(cap) => cap.clone(),
                None => match self.source {
                    MemberSource::Tables => {
                        sqlx::query_scalar("SELECT rating_cap FROM members WHERE member = ?")
                            .bind(member)
                            .fetch_optional(&self.pool)
                            .await?
                            .flatten()
                    }
                    // Nobody vouched for this member's cap: refuse rather
                    // than guess "uncapped".
                    MemberSource::Feedback => {
                        return Err(Error::Invalid(format!(
                            "no rating cap supplied for member {member:?}"
                        )));
                    }
                },
            };
            if let Some(s) = cap.as_deref().and_then(severity) {
                strictest = Some(strictest.map_or(s, |have| have.min(s)));
            }
        }
        Ok(strictest)
    }
}
