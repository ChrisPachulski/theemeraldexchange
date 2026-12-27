//! Audiobook library scanning, author and title classification, and chapter indexing.

use super::*;

// ── Audiobooks ──────────────────────────────────────────────────────────
//
// Audiobooks ride the music machinery: the same media_files upsert (probed by
// the same ffprobe call, which now also captures container chapters), plus a
// thin `audiobooks` catalog row per file. m4b is the canonical container but
// any audio extension under an AUDIOBOOK_LIBRARY_PATHS root counts.

pub fn is_audiobook_file(name: &str) -> bool {
    is_audio_file(name)
        || name
            .rsplit_once('.')
            .map(|(_, ext)| ext.eq_ignore_ascii_case("m4b"))
            .unwrap_or(false)
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct AudiobookScanReport {
    pub files_seen: usize,
    pub files_added: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub errors: usize,
}

/// Author/title classification for an audiobook file. Tags first (author →
/// album_artist → artist), then the parent directory name, then fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudiobookMeta {
    pub author: String,
    pub title: String,
}

pub fn classify_audiobook(
    tags: &std::collections::BTreeMap<String, String>,
    stem: &str,
    parent_dir: Option<&str>,
) -> AudiobookMeta {
    let get = |k: &str| tags.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
    let author = get("author")
        .or_else(|| get("album_artist"))
        .or_else(|| get("albumartist"))
        .or_else(|| get("artist"))
        .map(str::to_string)
        .or_else(|| {
            parent_dir
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Unknown Author".to_string());
    let title = get("album")
        .or_else(|| get("title"))
        .map(str::to_string)
        .unwrap_or_else(|| {
            let s = stem.trim();
            if s.is_empty() {
                "Unknown Audiobook".to_string()
            } else {
                s.to_string()
            }
        });
    AudiobookMeta { author, title }
}

/// One audiobook scan pass over `roots` (mirrors [`scan_music_once`]),
/// including the cover ([`resolve_art`]) and its removal on prune.
pub async fn scan_audiobooks_once(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
) -> Result<AudiobookScanReport, AppError> {
    scan_audiobooks_once_with_probe_bin(db, roots, art_dir, images, "ffprobe").await
}

pub(super) async fn scan_audiobooks_once_with_probe_bin(
    db: &Db,
    roots: &[std::path::PathBuf],
    art_dir: &Path,
    images: &crate::artwork::Store,
    ffprobe_bin: &str,
) -> Result<AudiobookScanReport, AppError> {
    let mut report = AudiobookScanReport::default();
    if roots.is_empty() {
        return Ok(report);
    }

    let roots_owned = roots.to_vec();
    let walk = tokio::task::spawn_blocking(move || {
        walk_matching_roots(&roots_owned, is_audiobook_file, "audiobook")
    })
    .await
    .map_err(|e| AppError::Internal(format!("audiobook walk task failed: {e}")))?;
    report.files_seen = walk.files.len();
    report.errors = walk.errors;

    for file in &walk.files {
        let path_str = &file.path_str;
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
                let parent_dir = file
                    .path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str());
                let meta = classify_audiobook(&probed.format_tags, &file.stem, parent_dir);
                let index = async {
                    let (file_id, _) =
                        upsert_media_file(db, path_str, file.size_bytes, &file.mtime, &probed)
                            .await?;
                    let chapters_json = serde_json::to_string(&probed.chapters)
                        .unwrap_or_else(|_| "[]".to_string());
                    let book_id: i64 = sqlx::query_scalar(
                        "INSERT INTO audiobooks (media_file_id, author, title, duration_secs, chapters_json) \
                         VALUES (?, ?, ?, ?, ?) \
                         ON CONFLICT(media_file_id) DO UPDATE SET author = excluded.author, \
                         title = excluded.title, duration_secs = excluded.duration_secs, \
                         chapters_json = excluded.chapters_json \
                         RETURNING id",
                    )
                    .bind(file_id)
                    .bind(&meta.author)
                    .bind(&meta.title)
                    .bind(probed.duration_secs)
                    .bind(&chapters_json)
                    .fetch_one(&db.pool)
                    .await?;
                    resolve_art(db, "audiobook", book_id, path_str, art_dir, images).await?;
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
                        tracing::warn!("audiobook index failed for {path_str}: {e}");
                        report.errors += 1;
                    }
                }
            }
            Err(e) => {
                tracing::warn!("audiobook lookup failed for {path_str}: {e}");
                report.errors += 1;
            }
        }
    }

    // Prune media_files rows backing audiobooks whose file vanished (cascades
    // the audiobooks row, then its art), restricted to healthy roots — same
    // guard as music.
    if !walk.prunable_roots.is_empty() {
        let rows: Vec<(i64, String, i64)> = sqlx::query_as(
            "SELECT mf.id, mf.path, a.id FROM media_files mf JOIN audiobooks a ON a.media_file_id = mf.id",
        )
        .fetch_all(&db.pool)
        .await?;
        let roots = walk.prunable_roots.clone();
        let missing: Vec<(i64, i64)> = tokio::task::spawn_blocking(move || {
            prune::missing(
                &roots,
                rows.into_iter()
                    .map(|(file_id, path, book_id)| ((file_id, book_id), path)),
                |_, _| false,
            )
        })
        .await
        .map_err(|e| AppError::Internal(format!("audiobook prune task failed: {e}")))?;
        for (file_id, book_id) in missing {
            let removed = sqlx::query("DELETE FROM media_files WHERE id = ?")
                .bind(file_id)
                .execute(&db.pool)
                .await?
                .rows_affected() as usize;
            if removed > 0 {
                remove_art(db, art_dir, images, "audiobook", book_id).await?;
            }
            report.files_removed += removed;
        }
    }

    Ok(report)
}

/// [`scan_audiobooks_once`] isolated on its own task.
pub async fn scan_audiobooks_isolated(
    db: Db,
    roots: Vec<std::path::PathBuf>,
    art_dir: std::path::PathBuf,
    images: std::sync::Arc<crate::artwork::Store>,
) -> Result<AudiobookScanReport, AppError> {
    match tokio::spawn(async move { scan_audiobooks_once(&db, &roots, &art_dir, &images).await })
        .await
    {
        Ok(result) => result,
        Err(e) => Err(AppError::Internal(format!(
            "audiobook scan task panicked: {e}"
        ))),
    }
}
