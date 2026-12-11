//! Backfill of `media_files.video_codec_tag` (migration 0017) for rows scanned
//! before the probe recorded it.
//!
//! The scanner skips unchanged files, so a row from before 0017 would keep a
//! NULL tag until its file changed, and an hev1-tagged HEVC mp4 (no picture on
//! AVPlayer) would keep direct-playing. This pass re-probes only the rows the
//! direct-play gate can act on: HEVC in an ISO-BMFF container (the only family
//! [`crate::capability::decide`] lets direct-play) whose tag is NULL. Matroska
//! HEVC never direct-plays, so it is not re-probed.
//!
//! It is cheap on the NAS by construction: one ffprobe at a time, a pause
//! between files, and it yields to any running library scan (the shared
//! `scanning` flag) instead of competing with it for the network share. It
//! runs on its own task after a boot delay, so it never blocks startup or the
//! API. A row whose file is gone, has changed size, or fails to probe keeps
//! its NULL tag (today's decision) and is retried on the next boot; the next
//! scan re-probes a changed file with the tag anyway.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::capability::{MOV_FAMILY, is_hev1};
use crate::db::Db;
use crate::probe;

/// Wait after boot before the first probe, so the boot scan claims the share
/// (and the `scanning` flag) first.
pub const BOOT_DELAY: Duration = Duration::from_secs(60);
/// Pause between two probes.
pub const PACE: Duration = Duration::from_millis(250);
/// How often a paused backfill re-checks whether the scan has finished.
pub const SCAN_POLL: Duration = Duration::from_secs(5);

/// Knobs for [`backfill_video_codec_tags`]; tests shrink the waits to zero.
#[derive(Debug, Clone, Copy)]
pub struct BackfillPacing {
    pub pace: Duration,
    pub scan_poll: Duration,
}

impl Default for BackfillPacing {
    fn default() -> Self {
        BackfillPacing {
            pace: PACE,
            scan_poll: SCAN_POLL,
        }
    }
}

/// What one pass did. `candidates` = rows selected; each ends up in exactly
/// one of `tagged` / `skipped` / `failed`. `hev1` counts the tagged rows
/// that came back hev1 (now denied direct play).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BackfillReport {
    pub candidates: u64,
    pub tagged: u64,
    pub hev1: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// HEVC rows in the ISO-BMFF family with no tag yet: `(id, path, size_bytes, mtime)`.
async fn candidates(db: &Db) -> Result<Vec<(i64, String, i64, String)>, sqlx::Error> {
    let placeholders = vec!["?"; MOV_FAMILY.len()].join(", ");
    let sql = format!(
        "SELECT id, path, size_bytes, mtime FROM media_files \
         WHERE video_codec_tag IS NULL \
         AND lower(trim(video_codec)) IN ('hevc', 'h265') \
         AND lower(trim(container)) IN ({placeholders}) \
         ORDER BY id"
    );
    let mut query = sqlx::query_as::<_, (i64, String, i64, String)>(sqlx::AssertSqlSafe(sql));
    for token in MOV_FAMILY {
        query = query.bind(*token);
    }
    query.fetch_all(&db.pool).await
}

/// Re-probe every candidate row once, serially, and record its tag. Never
/// errors: a failed probe or write is counted and logged, and the row keeps
/// its NULL tag.
pub async fn backfill_video_codec_tags(
    db: &Db,
    ffprobe_bin: &str,
    scanning: &AtomicBool,
    pacing: BackfillPacing,
) -> BackfillReport {
    let mut report = BackfillReport::default();
    let rows = match candidates(db).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "codec-tag backfill: candidate query failed");
            return report;
        }
    };
    report.candidates = rows.len() as u64;
    if rows.is_empty() {
        return report;
    }
    tracing::info!(
        candidates = report.candidates,
        "codec-tag backfill starting"
    );

    for (i, (id, path, size_bytes, mtime)) in rows.into_iter().enumerate() {
        while scanning.load(Ordering::SeqCst) {
            tokio::time::sleep(pacing.scan_poll).await;
        }
        if i > 0 && !pacing.pace.is_zero() {
            tokio::time::sleep(pacing.pace).await;
        }

        // A missing or resized file is the scanner's to re-index (with the
        // tag); probing it here could stamp the new file's tag on a stale row.
        match tokio::fs::metadata(&path).await {
            Ok(meta) if meta.len() as i64 == size_bytes => {}
            _ => {
                report.skipped += 1;
                continue;
            }
        }

        let tag = match probe::ffprobe_with_bin(ffprobe_bin, Path::new(&path)).await {
            Ok(p) => p.video_codec_tag,
            Err(e) => {
                tracing::debug!(id, path = %path, error = %e, "codec-tag backfill: probe failed");
                report.failed += 1;
                continue;
            }
        };
        let Some(tag) = tag else {
            report.failed += 1;
            continue;
        };

        // Conditional on the row still being the one we probed and untagged,
        // so a scan that re-indexed it meanwhile always wins.
        let written = sqlx::query(
            "UPDATE media_files SET video_codec_tag = ? \
             WHERE id = ? AND size_bytes = ? AND mtime = ? AND video_codec_tag IS NULL",
        )
        .bind(&tag)
        .bind(id)
        .bind(size_bytes)
        .bind(&mtime)
        .execute(&db.pool)
        .await;
        match written {
            Ok(done) if done.rows_affected() == 1 => {
                report.tagged += 1;
                if is_hev1(Some(&tag)) {
                    report.hev1 += 1;
                }
            }
            Ok(_) => report.skipped += 1,
            Err(e) => {
                tracing::warn!(id, error = %e, "codec-tag backfill: write failed");
                report.failed += 1;
            }
        }
    }

    tracing::info!(
        candidates = report.candidates,
        tagged = report.tagged,
        hev1 = report.hev1,
        skipped = report.skipped,
        failed = report.failed,
        "codec-tag backfill complete"
    );
    report
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    const NO_WAIT: BackfillPacing = BackfillPacing {
        pace: Duration::ZERO,
        scan_poll: Duration::from_millis(10),
    };

    /// A stub ffprobe that prints one HEVC stream tagged `tag`.
    fn stub(dir: &Path, tag: &str) -> String {
        let json = format!(
            r#"{{"streams":[{{"codec_type":"video","codec_name":"hevc","codec_tag_string":"{tag}","height":800}}],"format":{{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"1.0"}}}}"#
        );
        let p = dir.join(format!("ffprobe_{tag}.sh"));
        let mut f = std::fs::File::create(&p).unwrap();
        writeln!(f, "#!/bin/sh\ncat <<'EOF'\n{json}\nEOF").unwrap();
        f.sync_all().unwrap();
        drop(f);
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p.to_str().unwrap().to_string()
    }

    /// Insert a media_files row; `on_disk` also writes a 4-byte file at `path`
    /// so the size check passes. Returns the row id.
    async fn seed(
        db: &Db,
        path: &Path,
        on_disk: bool,
        container: &str,
        codec: &str,
        tag: Option<&str>,
    ) -> i64 {
        if on_disk {
            std::fs::write(path, b"mp4!").unwrap();
        }
        sqlx::query(
            "INSERT INTO media_files (path, size_bytes, mtime, container, video_codec, \
             video_codec_tag, audio_tracks_json, subtitle_tracks_json, scanned_at) \
             VALUES (?, 4, 'm', ?, ?, ?, '[]', '[]', 't')",
        )
        .bind(path.to_str().unwrap())
        .bind(container)
        .bind(codec)
        .bind(tag)
        .execute(&db.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn tag_of(db: &Db, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT video_codec_tag FROM media_files WHERE id = ?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn backfill_tags_only_untagged_hevc_mov_rows() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let intern = seed(&db, &d.join("intern.mp4"), true, "mov", "hevc", None).await;
        let mkv = seed(&db, &d.join("show.mkv"), true, "matroska", "hevc", None).await;
        let avc = seed(&db, &d.join("avc.mp4"), true, "mov", "h264", None).await;
        let done = seed(&db, &d.join("done.mp4"), true, "mp4", "hevc", Some("hvc1")).await;
        let gone = seed(&db, &d.join("gone.mp4"), false, "mov", "HEVC", None).await;

        let report =
            backfill_video_codec_tags(&db, &stub(d, "hev1"), &AtomicBool::new(false), NO_WAIT)
                .await;

        assert_eq!(
            report,
            BackfillReport {
                candidates: 2,
                tagged: 1,
                hev1: 1,
                skipped: 1,
                failed: 0,
            }
        );
        assert_eq!(tag_of(&db, intern).await.as_deref(), Some("hev1"));
        assert_eq!(tag_of(&db, mkv).await, None, "matroska is never re-probed");
        assert_eq!(tag_of(&db, avc).await, None, "h264 is never re-probed");
        assert_eq!(
            tag_of(&db, done).await.as_deref(),
            Some("hvc1"),
            "a tagged row is kept"
        );
        assert_eq!(
            tag_of(&db, gone).await,
            None,
            "a missing file is left to the scanner"
        );

        // A second pass finds only the missing file again and changes nothing.
        let again =
            backfill_video_codec_tags(&db, &stub(d, "hvc1"), &AtomicBool::new(false), NO_WAIT)
                .await;
        assert_eq!(again.candidates, 1);
        assert_eq!(again.tagged, 0);
        assert_eq!(tag_of(&db, intern).await.as_deref(), Some("hev1"));
    }

    #[tokio::test]
    async fn backfill_waits_for_a_running_scan() {
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = seed(&db, &dir.path().join("a.mp4"), true, "mov", "hevc", None).await;
        let bin = stub(dir.path(), "hev1");
        let scanning = Arc::new(AtomicBool::new(true));

        let task = {
            let (db, scanning) = (db.clone(), scanning.clone());
            tokio::spawn(
                async move { backfill_video_codec_tags(&db, &bin, &scanning, NO_WAIT).await },
            )
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            tag_of(&db, id).await,
            None,
            "no probe while a scan holds the flag"
        );

        scanning.store(false, Ordering::SeqCst);
        let report = task.await.unwrap();
        assert_eq!(report.tagged, 1);
        assert_eq!(tag_of(&db, id).await.as_deref(), Some("hev1"));
    }

    #[tokio::test]
    async fn backfilled_hev1_row_stops_direct_playing() {
        // End to end over the DB: before the backfill the NULL tag direct-plays
        // (today's behavior); after it the same row is denied.
        use crate::capability::{ClientCaps, decide};
        use crate::models::MediaFileRow;
        let db = Db::connect_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let id = seed(&db, &dir.path().join("a.mp4"), true, "mov", "hevc", None).await;
        let caps = ClientCaps {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            hls_fmp4_hevc: true,
            native_hls: true,
            ..ClientCaps::default()
        };
        let row = |db: Db| async move {
            sqlx::query_as::<_, MediaFileRow>(
                "SELECT id, path, size_bytes, mtime, container, duration_secs, video_codec, \
                 video_height, video_profile, video_codec_tag, hdr_format, audio_tracks_json, \
                 subtitle_tracks_json, scanned_at FROM media_files WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
        };
        assert!(decide(&row(db.clone()).await, &caps).direct_play);
        backfill_video_codec_tags(
            &db,
            &stub(dir.path(), "hev1"),
            &AtomicBool::new(false),
            NO_WAIT,
        )
        .await;
        assert!(!decide(&row(db.clone()).await, &caps).direct_play);
    }
}
