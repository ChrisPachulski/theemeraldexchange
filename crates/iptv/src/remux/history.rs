//! Bounded diagnostics after the container's own logs are gone. A completed
//! child contributes one row, with no input from stderr, sessions or users.
use super::Remux;
use sqlx::SqlitePool;
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Run {
    pub ended_ms: i64,
    pub lived_ms: i64,
    /// Launch to the first file being opened (about the end of the probe).
    pub first_segment_ms: Option<i64>,
    /// Launch to the first complete segment in the playlist.
    pub first_listed_ms: Option<i64>,
    pub segments: i64,
    pub clock_warning: bool,
    pub static_picture: bool,
    pub resumed: bool,
    pub retry_spawned: bool,
    pub outcome: &'static str,
    /// What the provider sent before the launch ended (Probe::provider_sent).
    pub provider_sent: &'static str,
    pub http_status: Option<u16>,
}

impl Remux {
    /// The supervisor never waits for SQLite. A single bounded queue
    /// closes when the last owner of this remux registry goes away.
    pub(crate) fn keep_history(&self, pool: &SqlitePool) {
        self.0.history.get_or_init(|| {
            let pool = pool.clone();
            let (tx, mut rx) = mpsc::channel::<Run>(32);
            tokio::spawn(async move {
                while let Some(run) = rx.recv().await {
                    if run.write(&pool).await.is_err() {
                        tracing::warn!("remux summary unavailable");
                    }
                }
            });
            tx
        });
    }
}

impl Run {
    pub(super) async fn write(self, pool: &SqlitePool) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO remux_runs \
             (ended_ms,lived_ms,first_segment_ms,segments,clock_warning,static_picture,resumed,retry_spawned,outcome,provider_sent,http_status,first_listed_ms) \
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(self.ended_ms)
        .bind(self.lived_ms)
        .bind(self.first_segment_ms)
        .bind(self.segments)
        .bind(self.clock_warning)
        .bind(self.static_picture)
        .bind(self.resumed)
        .bind(self.retry_spawned)
        .bind(self.outcome)
        .bind(self.provider_sent)
        .bind(self.http_status)
        .bind(self.first_listed_ms)
        .execute(pool)
        .await?;
        Ok(())
    }
}
