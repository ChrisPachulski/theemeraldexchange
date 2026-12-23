//! moments.db: writing and reading the spoken lines. The schema and what each
//! table is for: `moments_migrations/0001_moments.sql`.

use std::io::{Read, Write};
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use super::text::Line;
use super::words::{self, Word};

pub const MIGRATIONS: &[(i64, &str, &str)] = &[(
    1,
    "0001_moments",
    include_str!("../../moments_migrations/0001_moments.sql"),
)];

/// Passages in a block: the low bits of a passage's rowid.
pub(super) const PASSAGE_BITS: i64 = 3;
const PASSAGES: usize = 1 << PASSAGE_BITS;
/// A passage closes at the first cue that takes it here.
const PASSAGE_WORDS: usize = 60;
/// Words of the next passage each one also answers for, so that a line cut by
/// the boundary is still found whole.
pub(super) const OVERLAP_WORDS: usize = 12;

#[derive(Clone)]
pub struct Store {
    pub(super) pool: SqlitePool,
}

/// What became of one file.
#[derive(Debug, Clone, Default)]
pub struct Indexed {
    pub file_id: i64,
    pub size_bytes: i64,
    pub mtime: String,
    pub sidecars: String,
    pub status: &'static str,
    pub source: Option<String>,
    pub language: Option<String>,
    pub error: Option<String>,
}

impl Store {
    pub async fn open(path: &str) -> Result<Self, sqlx::Error> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Rebuildable: a power cut may cost the last file, not the index.
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5))
            // KiB, per connection.
            .pragma("cache_size", "-16384");
        let pool = SqlitePoolOptions::new()
            .max_connections(3)
            .test_before_acquire(false)
            .connect_with(options)
            .await?;
        Self::with(pool).await
    }

    pub async fn open_memory() -> Result<Self, sqlx::Error> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        Self::with(pool).await
    }

    async fn with(pool: SqlitePool) -> Result<Self, sqlx::Error> {
        crate::db::migrate(
            &pool,
            MIGRATIONS,
            crate::db::allow_checksum_mismatch_from_env(),
        )
        .await?;
        Ok(Store { pool })
    }

    /// Replace everything known about a file, in one transaction: a pass cut
    /// short leaves whole files only.
    pub async fn put(&self, file: &Indexed, lines: &[Line]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        drop_lines(&mut tx, file.file_id).await?;
        for block in split(lines) {
            let id: i64 =
                sqlx::query_scalar("INSERT INTO blocks (file_id, body) VALUES (?, ?) RETURNING id")
                    .bind(file.file_id)
                    .bind(pack(&block.cues))
                    .fetch_one(&mut *tx)
                    .await?;
            let mut seen: Vec<&str> = Vec::new();
            for (n, keys) in block.keys.iter().enumerate() {
                sqlx::query("INSERT INTO passages (rowid, keys) VALUES (?, ?)")
                    .bind((id << PASSAGE_BITS) | n as i64)
                    .bind(keys.join(" "))
                    .execute(&mut *tx)
                    .await?;
                seen.extend(keys.iter().map(String::as_str));
            }
            // In key order: neighbours in the table are written together.
            sqlx::query(
                "INSERT INTO keys (key, n) SELECT value, COUNT(*) FROM json_each(?) \
                 WHERE true GROUP BY value ORDER BY value \
                 ON CONFLICT(key) DO UPDATE SET n = n + excluded.n",
            )
            .bind(serde_json::to_string(&seen).unwrap_or_else(|_| "[]".into()))
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT OR REPLACE INTO files \
             (file_id, rule, size_bytes, mtime, sidecars, status, source, language, lines, error, indexed_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(file.file_id)
        .bind(super::RULE)
        .bind(file.size_bytes)
        .bind(&file.mtime)
        .bind(&file.sidecars)
        .bind(file.status)
        .bind(&file.source)
        .bind(&file.language)
        .bind(lines.len() as i64)
        .bind(&file.error)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    /// Forget a file and its lines.
    pub async fn remove(&self, file_id: i64) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        drop_lines(&mut tx, file_id).await?;
        sqlx::query("DELETE FROM files WHERE file_id = ?")
            .bind(file_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }

    /// `(status, files, lines)` for each status.
    pub async fn counts(&self) -> Result<Vec<(String, i64, i64)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT status, COUNT(*), SUM(lines) FROM files GROUP BY status ORDER BY status",
        )
        .fetch_all(&self.pool)
        .await
    }
}

async fn drop_lines(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    file_id: i64,
) -> Result<(), sqlx::Error> {
    let blocks: Vec<i64> = sqlx::query_scalar("SELECT id FROM blocks WHERE file_id = ?")
        .bind(file_id)
        .fetch_all(&mut **tx)
        .await?;
    for id in blocks {
        for n in 0..PASSAGES as i64 {
            sqlx::query("DELETE FROM passages WHERE rowid = ?")
                .bind((id << PASSAGE_BITS) | n)
                .execute(&mut **tx)
                .await?;
        }
    }
    sqlx::query("DELETE FROM blocks WHERE file_id = ?")
        .bind(file_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A line and the passage of its block it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cue {
    pub passage: u8,
    pub line: Line,
}

struct Block {
    cues: Vec<Cue>,
    /// Per passage.
    keys: Vec<Vec<String>>,
}

fn split(lines: &[Line]) -> Vec<Block> {
    let words: Vec<Vec<Word>> = lines.iter().map(|l| words::words(&l.text)).collect();
    let mut passages: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut from, mut count) = (0, 0);
    for (i, w) in words.iter().enumerate() {
        count += w.len();
        if count >= PASSAGE_WORDS || i + 1 == words.len() {
            passages.push(from..i + 1);
            (from, count) = (i + 1, 0);
        }
    }
    passages
        .chunks(PASSAGES)
        .map(|chunk| Block {
            cues: chunk
                .iter()
                .enumerate()
                .flat_map(|(n, range)| {
                    lines[range.clone()].iter().map(move |line| Cue {
                        passage: n as u8,
                        line: line.clone(),
                    })
                })
                .collect(),
            keys: chunk
                .iter()
                .map(|range| {
                    let mut run: Vec<Word> = words[range.clone()].concat();
                    run.extend(
                        words[range.end..]
                            .iter()
                            .flatten()
                            .take(OVERLAP_WORDS)
                            .cloned(),
                    );
                    words::keys(&run)
                })
                .collect(),
        })
        .collect()
}

/// Per cue: passage, start since the last cue's, length on screen and bytes
/// of text, as varints; then all the text; all of it deflated.
pub(super) fn pack(cues: &[Cue]) -> Vec<u8> {
    let mut raw = Vec::new();
    varint(&mut raw, cues.len() as u32);
    let mut last = 0;
    for c in cues {
        raw.push(c.passage);
        varint(&mut raw, c.line.start_ms - last);
        varint(&mut raw, c.line.end_ms - c.line.start_ms);
        varint(&mut raw, c.line.text.len() as u32);
        last = c.line.start_ms;
    }
    for c in cues {
        raw.extend_from_slice(c.line.text.as_bytes());
    }
    let mut out = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    // Writing to a Vec cannot fail.
    out.write_all(&raw)
        .and_then(|()| out.finish())
        .unwrap_or_default()
}

/// `None` for bytes [`pack`] did not write.
pub(super) fn unpack(body: &[u8]) -> Option<Vec<Cue>> {
    let mut raw = Vec::with_capacity(body.len() * 3);
    flate2::read::DeflateDecoder::new(body)
        .read_to_end(&mut raw)
        .ok()?;
    let mut at = raw.as_slice();
    let n = read_varint(&mut at)? as usize;
    let mut heads = Vec::with_capacity(n.min(raw.len()));
    let mut start = 0u32;
    for _ in 0..n {
        let (&passage, rest) = at.split_first()?;
        at = rest;
        start = start.checked_add(read_varint(&mut at)?)?;
        let end = start.checked_add(read_varint(&mut at)?)?;
        heads.push((passage, start, end, read_varint(&mut at)? as usize));
    }
    heads
        .into_iter()
        .map(|(passage, start_ms, end_ms, len)| {
            let (text, rest) = at.split_at_checked(len)?;
            at = rest;
            Some(Cue {
                passage,
                line: Line {
                    start_ms,
                    end_ms,
                    text: std::str::from_utf8(text).ok()?.to_string(),
                },
            })
        })
        .collect()
}

fn varint(out: &mut Vec<u8>, mut n: u32) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn read_varint(at: &mut &[u8]) -> Option<u32> {
    let mut n = 0u32;
    for shift in (0..32).step_by(7) {
        let (&b, rest) = at.split_first()?;
        *at = rest;
        n |= ((b & 0x7F) as u32) << shift;
        if b < 0x80 {
            return Some(n);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_ms: u32, text: &str) -> Line {
        Line {
            start_ms,
            end_ms: start_ms + 1_500,
            text: text.into(),
        }
    }

    #[test]
    fn a_block_survives_packing_and_rubbish_does_not_panic() {
        let cues: Vec<Cue> = (0..200u32)
            .map(|i| Cue {
                passage: (i / 25) as u8,
                line: line(i * 70_000, &format!("caf\u{e9} number {i}")),
            })
            .collect();
        let body = pack(&cues);
        assert_eq!(unpack(&body).unwrap(), cues);
        assert!(unpack(&body[..body.len() / 2]).is_none());
        assert!(unpack(b"rubbish").is_none());
        assert_eq!(unpack(&pack(&[])).unwrap(), []);
    }

    #[test]
    fn passages_fill_blocks_and_reach_into_the_next() {
        let lines: Vec<Line> = (0..200)
            .map(|i| {
                line(
                    i * 3_000,
                    &format!("zeta{i} alpha beta gamma delta epsilon"),
                )
            })
            .collect();
        let blocks = split(&lines);
        // Ten lines to a passage, eight passages to a block.
        assert_eq!(
            blocks.iter().map(|b| b.keys.len()).collect::<Vec<_>>(),
            [8, 8, 4]
        );
        assert_eq!(blocks[0].cues.len(), 80);
        assert_eq!(blocks[0].cues[79].passage, 7);
        let has = |b: usize, p: usize, k: &str| blocks[b].keys[p].iter().any(|x| x == k);
        assert!(has(0, 7, "zeta80") && has(0, 7, "zeta81") && !has(0, 7, "zeta82"));
        assert!(has(1, 0, "zeta80"));
    }

    #[tokio::test]
    async fn putting_a_file_again_replaces_it_and_removing_leaves_nothing() {
        let store = Store::open_memory().await.unwrap();
        let hits = async |key: &str| -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM passages WHERE passages MATCH ?")
                .bind(format!("\"{key}\""))
                .fetch_one(&store.pool)
                .await
                .unwrap()
        };
        let file = Indexed {
            file_id: 7,
            status: "ok",
            ..Indexed::default()
        };
        store.put(&file, &[line(0, "first words")]).await.unwrap();
        store.put(&file, &[line(0, "second try")]).await.unwrap();
        assert_eq!((hits("first").await, hits("second").await), (0, 1));
        assert_eq!(store.counts().await.unwrap(), [("ok".to_string(), 1, 1)]);
        store.remove(7).await.unwrap();
        assert_eq!(hits("second").await, 0);
        assert!(store.counts().await.unwrap().is_empty());
        let blocks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blocks")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(blocks, 0);
    }
}
