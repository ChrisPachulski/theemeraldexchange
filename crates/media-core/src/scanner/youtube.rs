//! YouTube archive scanning, sidecar metadata parsing, channel grouping, and video pruning.

use super::*;

// ── YouTube (ytdl-sub) ──────────────────────────────────────────────────

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct YoutubeScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// What the library shows for one video: yt-dlp's `.info.json` beside the
/// file first, then ytdl-sub's file name (`sYYYY.eMMDDNN - Title`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YoutubeMeta {
    pub title: String,
    pub upload_date: Option<String>,
    pub description: Option<String>,
    pub duration_secs: Option<i64>,
}

pub fn classify_youtube(info: Option<&serde_json::Value>, stem: &str) -> YoutubeMeta {
    let text = |k: &str| {
        info.and_then(|v| v.get(k))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (code, name_title) = match stem.split_once(" - ") {
        Some((c, t)) => (c.trim(), t.trim()),
        None => ("", stem.trim()),
    };
    let upload_date = text("upload_date")
        .filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
        .map(|d| format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
        .or_else(|| ytdl_sub_date(code));
    let duration_secs = info
        .and_then(|v| v.get("duration"))
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| d.round() as i64);
    let title = text("title").unwrap_or_else(|| {
        if name_title.is_empty() {
            stem.trim().to_string()
        } else {
            name_title.to_string()
        }
    });
    YoutubeMeta {
        title,
        upload_date,
        description: text("description"),
        duration_secs,
    }
}

/// `s2018.e022201` → `2018-02-22`: ytdl-sub's season is the year and its
/// episode is MMDD plus a per-day index.
pub(super) fn ytdl_sub_date(code: &str) -> Option<String> {
    let rest = code.strip_prefix(['s', 'S'])?;
    let (year, ep) = rest.split_once('.')?;
    let ep = ep.strip_prefix(['e', 'E'])?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if year.len() != 4 || ep.len() < 4 || !digits(year) || !digits(ep) {
        return None;
    }
    let (mm, dd) = (&ep[0..2], &ep[2..4]);
    let (m, d): (u32, u32) = (mm.parse().ok()?, dd.parse().ok()?);
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| format!("{year}-{mm}-{dd}"))
}

/// The channel a video belongs to: the first folder under its root. A file
/// sitting directly in a root has no channel and is skipped.
pub(crate) fn youtube_channel(
    roots: &[std::path::PathBuf],
    path: &std::path::Path,
) -> Option<(String, std::path::PathBuf)> {
    let root = roots.iter().find(|r| path.starts_with(r))?;
    let mut parts = path.strip_prefix(root).ok()?.components();
    let channel = parts.next()?.as_os_str().to_str()?.to_string();
    parts.next()?; // the file itself (or a season folder) must follow
    Some((channel.clone(), root.join(channel)))
}

/// One YouTube scan pass over `roots` (mirrors [`scan_audiobooks_once`]).
pub async fn scan_youtube_once(
    db: &Db,
    roots: &[std::path::PathBuf],
) -> Result<YoutubeScanReport, AppError> {
    scan_youtube_once_with_probe_bin(db, roots, "ffprobe").await
}

pub(super) async fn scan_youtube_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    ffprobe_bin: &str,
) -> Result<YoutubeScanReport, AppError> {
    let mut report = YoutubeScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_video_file, "youtube")
    })
    .await
    .map_err(|e| AppError::Internal(format!("youtube walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
        let Some((channel, channel_dir)) = youtube_channel(roots, &file.path) else {
            continue;
        };
        match existing_stat(db, path_str).await {
            Ok(Some((prev_size, prev_mtime)))
                if prev_size == file.size_bytes && prev_mtime == file.mtime =>
            {
                continue;
            }
            Ok(existing) => {
                let is_update = existing.is_some();
                let probed = match probe::ffprobe_with_bin(ffprobe_bin, &file.path).await {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("ffprobe failed for {path_str}: {e}");
                        report.errors += 1;
                        continue;
                    }
                };
                let sidecar =
                    |suffix: &str| file.path.with_file_name(format!("{}{suffix}", file.stem));
                let info: Option<serde_json::Value> = tokio::fs::read(sidecar(".info.json"))
                    .await
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok());
                let meta = classify_youtube(info.as_ref(), &file.stem);
                let mut thumb_path = None;
                for suffix in ["-thumb.jpg", ".jpg", "-thumb.webp", ".webp"] {
                    let candidate = sidecar(suffix);
                    if tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
                        thumb_path = candidate.to_str().map(str::to_string);
                        break;
                    }
                }
                let index = async {
                    let (file_id, _) =
                        upsert_media_file(db, path_str, file.size_bytes, &file.mtime, &probed)
                            .await?;
                    sqlx::query(
                        "INSERT INTO youtube_videos (media_file_id, channel, channel_dir, title, \
                         upload_date, description, duration_secs, thumb_path) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
                         ON CONFLICT(media_file_id) DO UPDATE SET channel = excluded.channel, \
                         channel_dir = excluded.channel_dir, title = excluded.title, \
                         upload_date = excluded.upload_date, description = excluded.description, \
                         duration_secs = excluded.duration_secs, thumb_path = excluded.thumb_path",
                    )
                    .bind(file_id)
                    .bind(&channel)
                    .bind(channel_dir.to_str())
                    .bind(&meta.title)
                    .bind(&meta.upload_date)
                    .bind(&meta.description)
                    .bind(meta.duration_secs.or(probed.duration_secs))
                    .bind(&thumb_path)
                    .execute(&db.pool)
                    .await?;
                    Ok::<(), AppError>(())
                };
                match index.await {
                    Ok(()) => {
                        if is_update {
                            report.files_updated += 1;
                        } else {
                            report.files_added += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("youtube index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("youtube lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    // Prune vanished videos (cascades youtube_videos), healthy roots only —
    // the same guard as audiobooks.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT mf.id, mf.path FROM media_files mf JOIN youtube_videos y ON y.media_file_id = mf.id",
        )
        .fetch_all(&db.pool)
        .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<i64> =
            tokio::task::spawn_blocking(move || prune::missing(&roots, rows, |_, _| false))
                .await
                .map_err(|e| AppError::Internal(format!("youtube prune task failed: {e}")))?;
        for id in missing {
            report.files_removed += sqlx::query("DELETE FROM media_files WHERE id = ?")
                .bind(id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
        }
    }

    Ok(report)
}

/// [`scan_youtube_once`] isolated on its own task.
pub async fn scan_youtube_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
) -> Result<YoutubeScanReport, AppError> {
    match tokio::spawn(async move { scan_youtube_once(&db, &roots).await }).await {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!(
            "youtube scan task panicked: {e}"
        ))),
    }
}
